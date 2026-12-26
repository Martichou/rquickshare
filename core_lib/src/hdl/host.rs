//! Opening a Wi-Fi Direct network for the device that sends, beside the network
//! in use, by a unit of the system.

use std::time::Duration;

use anyhow::anyhow;
use prost::Message;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use zbus::Connection;

use super::hotspot::{unit_installed, unit_job};
use super::socket::write_frame;
use super::upgrade::{event, event_of, read_frame};
use super::Socket;
use crate::location_nearby_connections::bandwidth_upgrade_negotiation_frame::upgrade_path_info::{
    Medium, WifiDirectCredentials, WifiHotspotCredentials,
};
use crate::location_nearby_connections::bandwidth_upgrade_negotiation_frame::{
    EventType, UpgradePathInfo,
};
use crate::location_nearby_connections::OfflineFrame;

const TEMPLATE: &str = "rquickshare-hotspot@.service";
const RUN_DIR: &str = "/run/rquickshare-hotspot";

/// Less than this is there before the network would be.
pub const WORTH_IT: u64 = 512 * 1024;

/// Until the network is open.
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);
/// Until the other device has joined and connected.
const JOIN_TIMEOUT: Duration = Duration::from_secs(60);
const INTRODUCTION_TIMEOUT: Duration = Duration::from_secs(10);

/// The network, closed when this is dropped.
#[derive(Debug)]
pub struct Host {
    bus: Connection,
    unit: String,
}

impl Drop for Host {
    fn drop(&mut self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (bus, unit) = (self.bus.clone(), std::mem::take(&mut self.unit));
        runtime.spawn(async move {
            if let Err(e) = unit_job(&bus, "StopUnit", &unit).await {
                warn!("cannot close the Wi-Fi network: {e}");
            }
        });
    }
}

/// What happens while the other device moves here.
#[derive(Debug)]
pub enum Hosting {
    /// The network is open: to offer.
    Open(UpgradePathInfo),
    /// The device is there.
    Joined(Socket, Host),
    /// It won't be.
    Failed(anyhow::Error),
}

/// The media to be reached by that can be opened here, of those a device takes.
pub fn medium(offered: &[Medium]) -> Option<Medium> {
    // The same network: phones can join it as any other.
    [Medium::WifiDirect, Medium::WifiHotspot]
        .into_iter()
        .find(|medium| offered.contains(medium))
}

/// Whether a network can be opened here.
pub async fn available() -> bool {
    match Connection::system().await {
        Ok(bus) => unit_installed(&bus, TEMPLATE).await,
        Err(_) => false,
    }
}

/// As the unit writes them.
#[derive(Debug, PartialEq)]
struct Network {
    ssid: String,
    password: String,
    frequency: i32,
    address: String,
    port: u16,
}

impl Network {
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines().map(str::to_owned);
        Some(Self {
            ssid: lines.next().filter(|s| !s.is_empty())?,
            password: lines.next().filter(|s| !s.is_empty())?,
            frequency: lines.next()?.parse().ok()?,
            address: lines.next()?,
            port: lines.next()?.parse().ok()?,
        })
    }

    fn offer(&self, medium: Medium) -> UpgradePathInfo {
        let mut info = UpgradePathInfo {
            medium: Some(medium.into()),
            supports_client_introduction_ack: Some(true),
            supports_disabling_encryption: Some(false),
            ..Default::default()
        };
        let (ssid, password) = (Some(self.ssid.clone()), Some(self.password.clone()));
        let (port, gateway) = (Some(self.port.into()), Some(self.address.clone()));
        let frequency = Some(self.frequency);
        if medium == Medium::WifiDirect {
            info.wifi_direct_credentials = Some(WifiDirectCredentials {
                ssid,
                password,
                port,
                frequency,
                gateway,
            });
        } else {
            info.wifi_hotspot_credentials = Some(WifiHotspotCredentials {
                ssid,
                password,
                port,
                gateway,
                frequency,
            });
        }
        info
    }
}

/// Opens the network, and waits there for the device `endpoint_id`, or for any
/// if that isn't known. Ends when `events` is dropped.
pub async fn host(medium: Medium, endpoint_id: Option<String>, events: mpsc::Sender<Hosting>) {
    let run = async {
        if let Err(e) = serve(medium, endpoint_id.as_deref(), &events).await {
            let _ = events.send(Hosting::Failed(e)).await;
        }
    };
    tokio::select! {
        () = run => {}
        () = events.closed() => {}
    }
}

async fn serve(
    medium: Medium,
    endpoint_id: Option<&str>,
    events: &mpsc::Sender<Hosting>,
) -> Result<(), anyhow::Error> {
    let user = std::env::var("USER")?;
    let file = format!("{RUN_DIR}/network");
    let bus = Connection::system().await?;
    let unit = format!("rquickshare-hotspot@{user}.service");
    // One left behind would show an old network.
    let _ = unit_job(&bus, "StopUnit", &unit).await;
    for _ in 0..50 {
        if !std::path::Path::new(&file).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let host = Host { bus, unit };
    unit_job(&host.bus, "StartUnit", &host.unit).await?;
    let network = tokio::time::timeout(OPEN_TIMEOUT, async {
        loop {
            let text = tokio::fs::read_to_string(&file).await.unwrap_or_default();
            if let Some(network) = Network::parse(&text) {
                return network;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the Wi-Fi network did not open"))?;

    let listener = TcpListener::bind((network.address.as_str(), network.port)).await?;
    info!("Opened a Wi-Fi network at {} MHz", network.frequency);
    events.send(Hosting::Open(network.offer(medium))).await?;

    let socket = tokio::time::timeout(JOIN_TIMEOUT, async {
        loop {
            let (stream, address) = listener.accept().await?;
            match introduced(stream.into(), endpoint_id).await {
                Ok(socket) => return Ok::<_, anyhow::Error>(socket),
                Err(e) => warn!("{address} on the Wi-Fi network: {e}"),
            }
        }
    })
    .await
    .map_err(|_| anyhow!("the device did not come to the Wi-Fi network"))??;
    events.send(Hosting::Joined(socket, host)).await?;
    Ok(())
}

/// Hears whose connection it is, which isn't encrypted. Only that device can go
/// on with it: what follows is, with the keys it has.
async fn introduced(
    mut socket: Socket,
    endpoint_id: Option<&str>,
) -> Result<Socket, anyhow::Error> {
    tokio::time::timeout(INTRODUCTION_TIMEOUT, async {
        let frame = OfflineFrame::decode(&*read_frame(&mut socket).await?)?;
        if event_of(&frame) != Some(EventType::ClientIntroduction) {
            return Err(anyhow!("no introduction"));
        }
        let negotiation = frame.v1.and_then(|v1| v1.bandwidth_upgrade_negotiation);
        let introduction = negotiation.and_then(|n| n.client_introduction);
        if introduction.is_none_or(|i| endpoint_id.is_some_and(|id| i.endpoint_id() != id)) {
            return Err(anyhow!("another device"));
        }
        let ack = event(EventType::ClientIntroductionAck).encode_to_vec();
        write_frame(&mut socket, &ack).await?;
        Ok(())
    })
    .await
    .map_err(|_| anyhow!("no introduction in time"))??;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_network_is_read_and_offered() {
        let text = "DIRECT-ab\nsecret12\n2437\n192.168.49.1\n8773\n";
        let network = Network::parse(text).unwrap();
        let offer = network.offer(Medium::WifiDirect);
        let direct = offer.wifi_direct_credentials.unwrap();
        assert_eq!(
            (direct.ssid(), direct.password()),
            ("DIRECT-ab", "secret12")
        );
        assert_eq!((direct.gateway(), direct.port()), ("192.168.49.1", 8773));
        assert!(network
            .offer(Medium::WifiHotspot)
            .wifi_hotspot_credentials
            .is_some());
        // Not all there yet.
        assert!(Network::parse("").is_none());
        assert!(Network::parse("DIRECT-ab\nsecret12\n").is_none());
    }

    #[tokio::test]
    async fn only_the_sender_is_let_in() {
        use crate::location_nearby_connections::bandwidth_upgrade_negotiation_frame::ClientIntroduction;
        use crate::location_nearby_connections::BandwidthUpgradeNegotiationFrame;

        for (says, let_in) in [("ABCD", true), ("EFGH", false)] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let sender = tokio::spawn(async move {
                let mut socket = Socket::from(tokio::net::TcpStream::connect(address).await?);
                let hello = super::super::upgrade::negotiation(BandwidthUpgradeNegotiationFrame {
                    event_type: Some(EventType::ClientIntroduction.into()),
                    client_introduction: Some(ClientIntroduction {
                        endpoint_id: Some(says.into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                write_frame(&mut socket, &hello.encode_to_vec()).await?;
                let answer = OfflineFrame::decode(&*read_frame(&mut socket).await?)?;
                Ok::<_, anyhow::Error>(event_of(&answer))
            });
            let (stream, _) = listener.accept().await.unwrap();
            let socket = introduced(stream.into(), Some("ABCD")).await;
            assert_eq!(socket.is_ok(), let_in);
            drop(socket);
            let answer = sender.await.unwrap().ok().flatten();
            assert_eq!(answer == Some(EventType::ClientIntroductionAck), let_in);
        }
    }

    #[test]
    fn wifi_direct_comes_first() {
        let both = [Medium::Bluetooth, Medium::WifiHotspot, Medium::WifiDirect];
        assert_eq!(medium(&both), Some(Medium::WifiDirect));
        assert_eq!(medium(&both[..2]), Some(Medium::WifiHotspot));
        assert_eq!(medium(&both[..1]), None);
    }
}
