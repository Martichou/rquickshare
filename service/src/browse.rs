//! Finding the devices that receive with Quick Share, over mDNS and, when it is
//! on, over Bluetooth, where an advertisement makes Android devices show up.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rqs_lib::{
    endpoint_tag, BleAdvertiser, BluetoothDiscovery, DeviceType, EndpointInfo, MDnsDiscovery,
};
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::dbus::Signal;

/// The longest a browse lasts without being asked again, in seconds.
const MAX_SECONDS: u32 = 120;
/// How often to look whether Bluetooth can be used by now.
const BLUETOOTH_RETRY: Duration = Duration::from_secs(1);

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
    /// The devices found, by medium: the same one may be found on both, and is
    /// then a peer over the network, which is faster.
    found: HashMap<String, (String, Peer)>,
}

impl Inner {
    /// Follows `found`: the ids that are peers no longer, and the new ones.
    fn update(&mut self) -> (Vec<String>, Vec<(String, Peer)>) {
        let on_network: Vec<&str> = self
            .found
            .iter()
            .filter(|(id, _)| !is_bluetooth(id))
            .map(|(_, (tag, _))| tag.as_str())
            .collect();
        let now: HashMap<String, Peer> = self
            .found
            .iter()
            .filter(|(id, (tag, _))| !is_bluetooth(id) || !on_network.contains(&tag.as_str()))
            .map(|(id, (_, peer))| (id.clone(), peer.clone()))
            .collect();
        let gone = self.peers.keys().filter(|id| !now.contains_key(*id));
        let gone = gone.cloned().collect();
        let new = now
            .iter()
            .filter(|(id, peer)| self.peers.get(*id) != Some(peer))
            .map(|(id, peer)| (id.clone(), peer.clone()))
            .collect();
        self.peers = now;
        (gone, new)
    }
}

fn is_bluetooth(id: &str) -> bool {
    id.starts_with("bt:")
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
            let discovery = MDnsDiscovery::new(sender.clone())?;
            let ctk = CancellationToken::new();
            for (id, _) in inner.peers.drain() {
                let _ = self.signals.send(Signal::PeerLost { id });
            }
            inner.found.clear();
            inner.clients.clear();
            inner.run = Some(ctk.clone());
            tokio::spawn(discovery.run(ctk.clone()));
            tokio::spawn(BluetoothDiscovery::new(sender).run(ctk.clone()));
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
        if endpoint.present == Some(true) {
            let peer = Peer {
                name: endpoint.name.unwrap_or_default(),
                kind: kind(endpoint.rtype.as_ref()),
            };
            let tag = endpoint_tag(&endpoint.fullname).to_owned();
            inner.found.insert(id, (tag, peer));
        } else {
            inner.found.remove(&id);
        }
        let (gone, new) = inner.update();
        for id in gone {
            let _ = self.signals.send(Signal::PeerLost { id });
        }
        for (id, peer) in new {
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
/// found without it. It may be turned on a moment later, by the program that
/// browses or by the user.
async fn advertise(ctk: CancellationToken) {
    let mut last = String::new();
    while !ctk.is_cancelled() {
        let result = match BleAdvertiser::if_powered().await {
            Ok(advertiser) => advertiser.run(ctk.clone()).await,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            let problem = e.to_string();
            if problem != last {
                info!("no Bluetooth advertisement: {problem}");
                last = problem;
            }
        }
        tokio::select! {
            () = ctk.cancelled() => {}
            () = tokio::time::sleep(BLUETOOTH_RETRY) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_found_twice_is_one_peer() {
        let peer = |name: &str| Peer {
            name: name.into(),
            kind: "phone",
        };
        let mut inner = Inner::default();
        let ids =
            |list: Vec<(String, Peer)>| list.into_iter().map(|(id, _)| id).collect::<Vec<_>>();

        inner.found.insert("bt:1".into(), ("a".into(), peer("A")));
        let (gone, new) = inner.update();
        assert!(gone.is_empty());
        assert_eq!(ids(new), ["bt:1"]);

        // Over the network too: that one takes its place.
        inner.found.insert("ip:1".into(), ("a".into(), peer("A")));
        let (gone, new) = inner.update();
        assert_eq!((gone, ids(new)), (vec!["bt:1".into()], vec!["ip:1".into()]));

        // Another with the same name is another device.
        inner.found.insert("bt:2".into(), ("b".into(), peer("A")));
        assert_eq!(ids(inner.update().1), ["bt:2"]);

        inner.found.remove("ip:1");
        let (gone, new) = inner.update();
        assert_eq!((gone, ids(new)), (vec!["ip:1".into()], vec!["bt:1".into()]));
    }
}
