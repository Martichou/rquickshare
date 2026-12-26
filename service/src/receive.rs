//! Receiving: visible on the network until the time is up, or the client that
//! asked for it stops or leaves.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rqs_lib::channel::{ChannelAction, ChannelDirection, ChannelMessage, TransferType};
use rqs_lib::{State, TextPayloadType, TransferMetadata, Visibility, RQS};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc};
use tokio::task::AbortHandle;

use crate::dbus::Signal;

/// The port to receive on, so that a firewall can let it in. Another one is
/// taken when it is in use.
const PORT: u32 = 8772;

/// How long a request waits for an answer.
const ASK_TIMEOUT: Duration = Duration::from_secs(30);

/// The most requests waiting at once: others are declined.
const MAX_WAITING: usize = 8;

/// The file a text is saved to.
const TEXT_FILE: &str = "Text.txt";

/// A request, for the person at the computer. Every string is the sender's.
#[derive(Debug)]
pub struct Offer {
    pub sender: String,
    pub kind: &'static str,
    /// Name, and size in bytes, 0 if unknown.
    pub files: Vec<(String, u64)>,
    pub urls: Vec<String>,
    /// Shown on both devices, to check that they talk to each other.
    pub pin: String,
}

pub struct Receiving {
    signals: mpsc::UnboundedSender<Signal>,
    run: tokio::sync::Mutex<Option<Run>>,
    /// When visibility ends, in seconds since the epoch. `None`: not visible;
    /// 0: until stopped.
    until: Mutex<Option<u64>>,
    next: AtomicU64,
    /// The requests under way, by id.
    requests: Mutex<HashMap<u64, Request>>,
}

struct Run {
    rqs: RQS,
    client: String,
    folder: PathBuf,
    timer: Option<AbortHandle>,
}

struct Request {
    /// The library's id for it: the sender's address.
    lib_id: String,
    to_lib: broadcast::Sender<ChannelMessage>,
    accepted: bool,
    /// In bytes, all together.
    size: u64,
}

impl Request {
    fn answer(&self, action: ChannelAction) {
        let _ = self.to_lib.send(ChannelMessage {
            id: self.lib_id.clone(),
            direction: ChannelDirection::FrontToLib,
            action: Some(action),
            ..Default::default()
        });
    }
}

impl Receiving {
    pub fn new(signals: mpsc::UnboundedSender<Signal>) -> Arc<Self> {
        Arc::new(Self {
            signals,
            run: tokio::sync::Mutex::new(None),
            until: Mutex::new(None),
            next: AtomicU64::new(1),
            requests: Mutex::default(),
        })
    }

    pub fn until(&self) -> Option<u64> {
        *self.until.lock().unwrap()
    }

    /// Becomes visible for `seconds`, 0 meaning until stopped, and receives
    /// into `folder`. When already visible there, only the end changes.
    pub async fn set_visible(
        self: &Arc<Self>,
        client: &str,
        seconds: u32,
        folder: &Path,
    ) -> Result<(), anyhow::Error> {
        let mut run = self.run.lock().await;
        if run.as_ref().is_some_and(|r| r.folder != folder) {
            self.end(&mut run).await;
        }
        let mut current = match run.take() {
            Some(current) => current,
            None => self.start(client, folder).await?,
        };
        client.clone_into(&mut current.client);
        if let Some(timer) = current.timer.take() {
            timer.abort();
        }
        let mut until = 0;
        if seconds > 0 {
            let duration = Duration::from_secs(seconds.into());
            until = (SystemTime::now() + duration)
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let this = self.clone();
            let task = tokio::spawn(async move {
                tokio::time::sleep(duration).await;
                // In a task of its own: `stop` aborts this one.
                tokio::spawn(async move { this.stop().await });
            });
            current.timer = Some(task.abort_handle());
        }
        *run = Some(current);
        self.set_until(Some(until));
        Ok(())
    }

    async fn start(self: &Arc<Self>, client: &str, folder: &Path) -> Result<Run, anyhow::Error> {
        let new =
            |port| RQS::new(Visibility::Visible, port, Some(folder.to_path_buf())).with_bluetooth();
        let mut rqs = new(Some(PORT));
        let mut events = rqs.message_sender.subscribe();
        if let Err(e) = rqs.run().await {
            info!("not on port {PORT} ({e}): taking another one");
            rqs.stop().await;
            rqs = new(None);
            events = rqs.message_sender.subscribe();
            if let Err(e) = rqs.run().await {
                rqs.stop().await;
                return Err(e);
            }
        }
        // Weak: the task ends with the last transfer once no longer visible.
        let to_lib = rqs.message_sender.downgrade();
        let this = self.clone();
        let into = folder.to_path_buf();
        tokio::spawn(async move {
            // The library's ids to ours.
            let mut ids = HashMap::new();
            loop {
                match events.recv().await {
                    Ok(message) => this.on_message(message, &to_lib, &into, &mut ids),
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                }
            }
        });
        info!("visible, receiving into {}", folder.display());
        Ok(Run {
            rqs,
            client: client.to_owned(),
            folder: folder.to_path_buf(),
            timer: None,
        })
    }

    /// Stops being visible, and declines what waits for an answer. Transfers
    /// already accepted go on.
    pub async fn stop(&self) {
        let mut run = self.run.lock().await;
        self.end(&mut run).await;
    }

    /// `client` left the bus.
    pub async fn leave(self: Arc<Self>, client: &str) {
        let mut run = self.run.lock().await;
        if run.as_ref().is_some_and(|r| r.client == client) {
            self.end(&mut run).await;
        }
    }

    async fn end(&self, run: &mut Option<Run>) {
        let Some(mut run) = run.take() else { return };
        if let Some(timer) = run.timer {
            timer.abort();
        }
        let waiting: Vec<u64> = {
            let requests = self.requests.lock().unwrap();
            let waiting = requests.iter().filter(|(_, r)| !r.accepted);
            waiting.map(|(id, _)| *id).collect()
        };
        for id in waiting {
            self.withdraw(id);
        }
        run.rqs.stop().await;
        self.set_until(None);
        info!("no longer visible");
    }

    fn set_until(&self, until: Option<u64>) {
        *self.until.lock().unwrap() = until;
        let _ = self.signals.send(Signal::VisibilityChanged);
    }

    /// Whether request `id` came over Bluetooth, and its size. `None`: it isn't
    /// there any more.
    pub fn over_bluetooth(&self, id: u64) -> Option<(bool, u64)> {
        let requests = self.requests.lock().unwrap();
        let request = requests.get(&id)?;
        let bluetooth = request.lib_id.starts_with(rqs_lib::BLUETOOTH_PREFIX);
        Some((bluetooth, request.size))
    }

    /// Answers request `id`. False if it isn't waiting any more.
    pub fn answer(&self, id: u64, accept: bool) -> bool {
        let mut requests = self.requests.lock().unwrap();
        match requests.get_mut(&id).filter(|r| !r.accepted) {
            None => return false,
            Some(request) if accept => {
                request.accepted = true;
                request.answer(ChannelAction::AcceptTransfer);
            }
            Some(request) => {
                request.answer(ChannelAction::RejectTransfer);
                requests.remove(&id);
            }
        }
        true
    }

    fn withdraw(&self, id: u64) {
        if self.answer(id, false) {
            let _ = self.signals.send(Signal::RequestWithdrawn { id });
        }
    }

    fn on_message(
        self: &Arc<Self>,
        message: ChannelMessage,
        to_lib: &broadcast::WeakSender<ChannelMessage>,
        folder: &Path,
        ids: &mut HashMap<String, u64>,
    ) {
        if message.direction != ChannelDirection::LibToFront
            || message.rtype != Some(TransferType::Inbound)
        {
            return;
        }
        let Some(state) = message.state else { return };
        let known = ids.get(&message.id).copied();
        match (state, known) {
            (State::WaitingForUserConsent, None) => {
                let (Some(meta), Some(to_lib)) = (message.meta, to_lib.upgrade()) else {
                    return;
                };
                let request = Request {
                    lib_id: message.id.clone(),
                    to_lib,
                    accepted: false,
                    size: meta.total_bytes,
                };
                let mut requests = self.requests.lock().unwrap();
                let waiting = requests.values().filter(|r| !r.accepted).count();
                let offer = offer(meta);
                let Some(offer) = offer.filter(|_| waiting < MAX_WAITING) else {
                    request.answer(ChannelAction::RejectTransfer);
                    return;
                };
                let id = self.next.fetch_add(1, Ordering::Relaxed);
                info!("request {id}: waiting for an answer");
                ids.insert(message.id, id);
                requests.insert(id, request);
                let _ = self.signals.send(Signal::IncomingRequest { id, offer });
                let this = Arc::downgrade(self);
                tokio::spawn(async move {
                    tokio::time::sleep(ASK_TIMEOUT).await;
                    if let Some(this) = this.upgrade() {
                        this.withdraw(id);
                    }
                });
            }
            (
                state
                @ (State::Finished | State::Rejected | State::Cancelled | State::Disconnected),
                Some(id),
            ) => {
                ids.remove(&message.id);
                // None: declined, and already said.
                let Some(request) = self.requests.lock().unwrap().remove(&id) else {
                    return;
                };
                let signal = match state {
                    State::Finished => match received(message.meta.unwrap_or_default(), folder) {
                        Ok(Received::Files(paths)) => Signal::TransferDone { id, paths },
                        Ok(Received::Url(url)) => Signal::UrlsReceived {
                            id,
                            urls: vec![url],
                        },
                        Err(reason) => Signal::TransferFailed { id, reason },
                    },
                    _ if !request.accepted => Signal::RequestWithdrawn { id },
                    State::Cancelled => Signal::TransferFailed {
                        id,
                        reason: "Cancelled by the sender.".into(),
                    },
                    _ => Signal::TransferFailed {
                        id,
                        reason: "The connection was closed.".into(),
                    },
                };
                info!("request {id}: {state:?}");
                let _ = self.signals.send(signal);
            }
            _ => {}
        }
    }
}

/// What a request offers. `None`: a Wi-Fi network's password, or nothing.
fn offer(meta: TransferMetadata) -> Option<Offer> {
    let (files, urls) = match meta.text_type {
        Some(TextPayloadType::Url) => (vec![], vec![meta.text_description.unwrap_or_default()]),
        Some(TextPayloadType::Text) => (vec![(TEXT_FILE.to_owned(), 0)], vec![]),
        Some(TextPayloadType::Wifi) => return None,
        None => {
            let sizes = meta.sizes.unwrap_or_default().into_iter();
            let sizes = sizes.chain(std::iter::repeat(0));
            (meta.files?.into_iter().zip(sizes).collect(), vec![])
        }
    };
    let source = meta.source;
    Some(Offer {
        kind: crate::browse::kind(source.as_ref().map(|s| &s.device_type)),
        sender: source.map(|s| s.name).unwrap_or_default(),
        files,
        urls,
        pin: meta.pin_code.unwrap_or_default(),
    })
}

enum Received {
    Files(Vec<String>),
    Url(String),
}

/// `Text.txt` in `folder`, or `1_Text.txt` and so on when it is taken.
fn new_text_file(folder: &Path) -> std::io::Result<(std::fs::File, PathBuf)> {
    let mut path = folder.join(TEXT_FILE);
    let mut number = 0;
    loop {
        match std::fs::File::create_new(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                number += 1;
                path = folder.join(format!("{number}_{TEXT_FILE}"));
            }
            created => return created.map(|file| (file, path)),
        }
    }
}

fn received(meta: TransferMetadata, folder: &Path) -> Result<Received, String> {
    match (meta.text_type, meta.text_payload) {
        (Some(TextPayloadType::Url), Some(url)) => Ok(Received::Url(url)),
        (Some(_), Some(text)) => {
            use std::io::Write;
            let (mut file, path) = new_text_file(folder).map_err(|e| e.to_string())?;
            file.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
            Ok(Received::Files(vec![path.to_string_lossy().into_owned()]))
        }
        _ => Ok(Received::Files(meta.paths.unwrap_or_default())),
    }
}
