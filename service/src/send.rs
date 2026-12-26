//! Sending files or a link to a device found by browsing.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rand::distr::Alphanumeric;
use rand::Rng;
use rqs_lib::channel::{ChannelAction, ChannelDirection, ChannelMessage};
use rqs_lib::{OutboundPayload, SendInfo, State, TcpServer};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::dbus::Signal;

/// The most transfers at once.
const MAX_TRANSFERS: usize = 16;

/// How long the receiver has to accept.
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(120);

/// How long an upload may stay without progress.
const STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the receiver has to close the connection once all is sent, or to
/// be told of a cancel.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// The shortest time between two progress signals.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

/// The id the library knows a transfer by: each has a channel of its own.
const LIB_ID: &str = "send";

pub struct Sending {
    signals: mpsc::UnboundedSender<Signal>,
    next: AtomicU64,
    /// The client that asked for each transfer, and what cancels it.
    running: Mutex<HashMap<u64, (String, CancellationToken)>>,
    /// The clients whose next transfer may leave the Wi-Fi network in use.
    leaving: Mutex<HashSet<String>>,
}

pub enum Content {
    Files(Staged),
    Url(String),
}

/// The files of a transfer, opened by the client. The library takes paths:
/// each file has a link, under its name, to `/proc/self/fd/N`.
pub struct Staged {
    /// Kept open for the links.
    _files: Vec<File>,
    /// Removed, with the links, when the transfer ends.
    _dir: tempfile::TempDir,
    paths: Vec<String>,
}

impl Sending {
    pub fn new(signals: mpsc::UnboundedSender<Signal>) -> Arc<Self> {
        Arc::new(Self {
            signals,
            next: AtomicU64::new(1),
            running: Mutex::default(),
            leaving: Mutex::default(),
        })
    }

    pub fn may_leave_wifi(&self, client: &str) {
        self.leaving.lock().unwrap().insert(client.to_owned());
    }

    /// Starts sending to the device at `addr`. `None`: too many transfers.
    pub fn send(
        self: &Arc<Self>,
        client: &str,
        content: Content,
        addr: &str,
        name: String,
    ) -> Option<u64> {
        let leave_wifi = self.leaving.lock().unwrap().remove(client);
        let mut running = self.running.lock().unwrap();
        if running.len() >= MAX_TRANSFERS {
            return None;
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        running.insert(id, (client.to_owned(), cancel.clone()));
        info!("transfer {id}: sending to {addr}");
        let info = SendInfo {
            id: LIB_ID.into(),
            name,
            addr: addr.to_owned(),
            leave_wifi,
            ob: match &content {
                Content::Files(staged) => OutboundPayload::Files(staged.paths.clone()),
                Content::Url(url) => OutboundPayload::Url(url.clone()),
            },
        };
        let this = self.clone();
        tokio::spawn(async move {
            let outcome = this.run(id, info, cancel).await;
            // Until now, for the links to the files.
            drop(content);
            this.running.lock().unwrap().remove(&id);
            let _ = this.signals.send(outcome);
        });
        Some(id)
    }

    /// False if `client` has no such transfer.
    pub fn cancel(&self, id: u64, client: &str) -> bool {
        match self.running.lock().unwrap().get(&id) {
            Some((owner, cancel)) if owner == client => {
                cancel.cancel();
                true
            }
            _ => false,
        }
    }

    pub fn leave(&self, client: &str) {
        for (owner, cancel) in self.running.lock().unwrap().values() {
            if owner == client {
                cancel.cancel();
            }
        }
    }

    pub fn cancel_all(&self) {
        for (_, cancel) in self.running.lock().unwrap().values() {
            cancel.cancel();
        }
    }

    async fn run(&self, id: u64, info: SendInfo, cancel: CancellationToken) -> Signal {
        let failed = |reason: String| {
            warn!("transfer {id}: {reason}");
            Signal::SendFailed { id, reason }
        };
        let (sender, mut events) = broadcast::channel(1024);
        let endpoint: Vec<u8> = rand::rng().sample_iter(Alphanumeric).take(4).collect();
        let endpoint = endpoint.try_into().expect("4 bytes were taken");
        let to_lib = sender.clone();
        let mut task = tokio::spawn(TcpServer::connect(
            endpoint,
            sender,
            CancellationToken::new(),
            info,
        ));

        let mut deadline = Instant::now() + ACCEPT_TIMEOUT;
        let mut accepted = false;
        let mut last_progress = None;
        let mut last_sent = 0;
        let state = loop {
            tokio::select! {
                // In order: what the transfer said before it ended comes first.
                biased;
                () = cancel.cancelled() => {
                    let _ = to_lib.send(ChannelMessage {
                        id: LIB_ID.into(),
                        direction: ChannelDirection::FrontToLib,
                        action: Some(ChannelAction::CancelTransfer),
                        ..Default::default()
                    });
                    end(task).await;
                    return failed("Cancelled.".into());
                }
                event = events.recv() => {
                    let message = match event {
                        Ok(message) => message,
                        Err(RecvError::Lagged(_)) => continue,
                        Err(RecvError::Closed) => break None,
                    };
                    let (total, sent) =
                        message.meta.map_or((0, 0), |m| (m.total_bytes, m.ack_bytes));
                    match message.state {
                        Some(State::SendingFiles) => {
                            if !accepted {
                                accepted = true;
                                deadline = Instant::now() + STALL_TIMEOUT;
                                let _ = self.signals.send(Signal::SendAccepted { id });
                            }
                            if sent > last_sent {
                                last_sent = sent;
                                let now = Instant::now();
                                deadline = now + STALL_TIMEOUT;
                                if sent >= total
                                    || last_progress.is_none_or(|t| now - t >= PROGRESS_INTERVAL)
                                {
                                    last_progress = Some(now);
                                    let _ = self.signals.send(Signal::SendProgress { id, sent, total });
                                }
                            }
                        }
                        Some(
                            state @ (State::Finished
                            | State::Rejected
                            | State::Cancelled
                            | State::Disconnected),
                        ) => break Some(state),
                        _ => {}
                    }
                }
                result = &mut task => {
                    return failed(match result {
                        Ok(Ok(())) => "The connection was closed.".into(),
                        Ok(Err(e)) => e.to_string(),
                        Err(e) => e.to_string(),
                    });
                }
                () = tokio::time::sleep_until(deadline) => {
                    task.abort();
                    return failed(if accepted {
                        "The connection was lost: timed out.".into()
                    } else {
                        "The receiver did not answer in time.".into()
                    });
                }
            }
        };
        // Everything is in the socket: the receiver closes once it has it.
        end(task).await;
        match state {
            Some(State::Finished) => {
                info!("transfer {id}: sent");
                Signal::SendDone { id }
            }
            Some(State::Rejected) => {
                info!("transfer {id}: declined");
                Signal::SendDeclined { id }
            }
            Some(State::Cancelled) => failed("Cancelled by the receiver.".into()),
            _ => failed("The connection was closed.".into()),
        }
    }
}

async fn end(mut task: tokio::task::JoinHandle<Result<(), anyhow::Error>>) {
    if tokio::time::timeout(CLOSE_TIMEOUT, &mut task)
        .await
        .is_err()
    {
        task.abort();
    }
}

/// Checks the files, before the receiver is asked, and links them.
pub fn stage(files: Vec<(String, OwnedFd)>) -> Result<Staged, String> {
    if files.is_empty() {
        return Err("No file to send.".into());
    }
    let mut names = HashSet::new();
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut opened = Vec::with_capacity(files.len());
    let mut paths = Vec::with_capacity(files.len());
    for (name, fd) in files {
        if matches!(name.as_str(), "" | "." | "..")
            || name.contains('/')
            || name.chars().any(char::is_control)
        {
            return Err(format!("{name:?} is not a file name."));
        }
        if !names.insert(name.clone()) {
            return Err(format!("Two files are called {name:?}."));
        }
        let file = File::from(fd);
        let meta = file.metadata().map_err(|e| format!("{name:?}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{name:?} is not a file."));
        }
        // Fails on a file opened for writing only, or with O_PATH.
        file.read_at(&mut [0], 0)
            .map_err(|e| format!("{name:?} can't be read: {e}"))?;
        let path = dir.path().join(&name);
        std::os::unix::fs::symlink(format!("/proc/self/fd/{}", file.as_raw_fd()), &path)
            .map_err(|e| format!("{name:?}: {e}"))?;
        paths.push(path.to_string_lossy().into_owned());
        opened.push(file);
    }
    Ok(Staged {
        _files: opened,
        _dir: dir,
        paths,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(content: &[u8]) -> OwnedFd {
        use std::io::Write;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(content).unwrap();
        file.into()
    }

    #[test]
    fn files_are_linked_under_their_names() {
        let staged = stage(vec![("a.txt".into(), file(b"hello"))]).unwrap();
        assert!(staged.paths[0].ends_with("/a.txt"));
        assert_eq!(std::fs::read(&staged.paths[0]).unwrap(), b"hello");
        let path = staged.paths[0].clone();
        drop(staged);
        assert!(!std::path::Path::new(&path).exists());
    }

    #[test]
    fn bad_files_are_refused() {
        assert!(stage(vec![]).is_err());
        for name in ["", "..", "a/b", "a\nb"] {
            assert!(stage(vec![(name.into(), file(b"x"))]).is_err(), "{name:?}");
        }
        assert!(stage(vec![("a".into(), file(b"x")), ("a".into(), file(b"y"))]).is_err());
        let folder = File::open("/").unwrap();
        assert!(stage(vec![("a".into(), folder.into())]).is_err());
    }
}
