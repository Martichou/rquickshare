//! Finding the devices that receive with Quick Share, over mDNS. A Bluetooth
//! advertisement, when Bluetooth is on, makes Android devices show up.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rqs_lib::{BleAdvertiser, DeviceType, EndpointInfo, MDnsDiscovery};
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::dbus::Signal;

/// The longest a browse lasts without being asked again, in seconds.
const MAX_SECONDS: u32 = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub name: String,
    /// `phone`, `tablet`, `computer`, or empty when unknown.
    pub kind: &'static str,
}

/// The kind of a device, as the D-Bus API says it.
pub fn kind(device: Option<&DeviceType>) -> &'static str {
    match device {
        Some(DeviceType::Phone) => "phone",
        Some(DeviceType::Tablet) => "tablet",
        Some(DeviceType::Laptop) => "computer",
        Some(DeviceType::Unknown) | None => "",
    }
}

pub struct Browsing {
    signals: mpsc::UnboundedSender<Signal>,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// When each client, by its D-Bus name, is done.
    clients: HashMap<String, Instant>,
    run: Option<CancellationToken>,
    /// By id: the address and port, as `ip:port`. Kept after browsing, so
    /// that they can be sent to.
    peers: HashMap<String, Peer>,
}

impl Browsing {
    pub fn new(signals: mpsc::UnboundedSender<Signal>) -> Arc<Self> {
        Arc::new(Self {
            signals,
            inner: Mutex::default(),
        })
    }

    pub fn peer(&self, id: &str) -> Option<Peer> {
        self.inner.lock().unwrap().peers.get(id).cloned()
    }

    pub fn peers(&self) -> Vec<(String, Peer)> {
        let inner = self.inner.lock().unwrap();
        inner
            .peers
            .iter()
            .map(|(id, p)| (id.clone(), p.clone()))
            .collect()
    }

    /// Browses for `seconds` on behalf of `client`, until the latest end asked
    /// for by any client.
    pub fn browse(self: &Arc<Self>, client: &str, seconds: u32) -> Result<(), anyhow::Error> {
        if seconds == 0 {
            self.leave(client);
            return Ok(());
        }
        let end = Instant::now() + Duration::from_secs(seconds.min(MAX_SECONDS).into());
        let mut inner = self.inner.lock().unwrap();
        if inner.run.is_none() {
            let (sender, found) = broadcast::channel(64);
            let discovery = MDnsDiscovery::new(sender)?;
            let ctk = CancellationToken::new();
            for (id, _) in inner.peers.drain() {
                let _ = self.signals.send(Signal::PeerLost { id });
            }
            inner.clients.clear();
            inner.run = Some(ctk.clone());
            tokio::spawn(discovery.run(ctk.clone()));
            tokio::spawn(advertise(ctk.clone()));
            tokio::spawn(self.clone().run(found, ctk));
            info!("browsing");
        }
        inner.clients.insert(client.to_owned(), end);
        Ok(())
    }

    /// `client` is done browsing.
    pub fn leave(&self, client: &str) {
        let mut inner = self.inner.lock().unwrap();
        if inner.clients.remove(client).is_some() && inner.clients.is_empty() {
            stop(&mut inner);
        }
    }

    async fn run(
        self: Arc<Self>,
        mut found: broadcast::Receiver<EndpointInfo>,
        ctk: CancellationToken,
    ) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                () = ctk.cancelled() => return,
                _ = tick.tick() => {
                    let mut inner = self.inner.lock().unwrap();
                    if ctk.is_cancelled() {
                        return;
                    }
                    let now = Instant::now();
                    inner.clients.retain(|_, end| *end > now);
                    if inner.clients.is_empty() {
                        stop(&mut inner);
                        return;
                    }
                }
                event = found.recv() => match event {
                    Ok(endpoint) => self.on_endpoint(endpoint),
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        warn!("discovery ended by itself");
                        let mut inner = self.inner.lock().unwrap();
                        if !ctk.is_cancelled() {
                            stop(&mut inner);
                        }
                        return;
                    }
                }
            }
        }
    }

    fn on_endpoint(&self, endpoint: EndpointInfo) {
        let id = endpoint.id;
        let mut inner = self.inner.lock().unwrap();
        if endpoint.present != Some(true) {
            if inner.peers.remove(&id).is_some() {
                let _ = self.signals.send(Signal::PeerLost { id });
            }
            return;
        }
        let peer = Peer {
            name: endpoint.name.unwrap_or_default(),
            kind: kind(endpoint.rtype.as_ref()),
        };
        if inner.peers.insert(id.clone(), peer.clone()).as_ref() != Some(&peer) {
            let _ = self.signals.send(Signal::PeerFound { id, peer });
        }
    }
}

fn stop(inner: &mut Inner) {
    if let Some(ctk) = inner.run.take() {
        ctk.cancel();
        info!("browsing stopped");
    }
}

/// Bluetooth is a help, not a need: a device whose Quick Share page is open is
/// found without it.
async fn advertise(ctk: CancellationToken) {
    let result = match BleAdvertiser::if_powered().await {
        Ok(advertiser) => advertiser.run(ctk).await,
        Err(e) => Err(e),
    };
    if let Err(e) = result {
        info!("no Bluetooth advertisement: {e}");
    }
}
