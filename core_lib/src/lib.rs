#[macro_use]
extern crate log;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::anyhow;
use channel::ChannelMessage;
use once_cell::sync::Lazy;
use rand::distr::Alphanumeric;
use rand::Rng;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

#[cfg(feature = "experimental")]
use crate::hdl::BleListener;
use crate::hdl::MDnsServer;

pub mod channel;
mod errors;
mod hdl;
mod manager;
mod utils;

#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use hdl::{endpoint_tag, BleAdvertiser, BluetoothDiscovery, BLUETOOTH_PREFIX};
pub use hdl::{
    EndpointInfo, MDnsDiscovery, OutboundPayload, State, TextPayloadType, TransferMetadata,
    Visibility,
};
pub use manager::{SendInfo, TcpServer};
pub use utils::DeviceType;

pub mod sharing_nearby {
    include!(concat!(env!("OUT_DIR"), "/sharing.nearby.rs"));
}

pub mod securemessage {
    include!(concat!(env!("OUT_DIR"), "/securemessage.rs"));
}

pub mod securegcm {
    include!(concat!(env!("OUT_DIR"), "/securegcm.rs"));
}

pub mod location_nearby_connections {
    include!(concat!(env!("OUT_DIR"), "/location.nearby.connections.rs"));
}

static CUSTOM_DOWNLOAD: Lazy<RwLock<Option<PathBuf>>> = Lazy::new(|| RwLock::new(None));

static DEVICE_NAME: Lazy<RwLock<Option<String>>> = Lazy::new(|| RwLock::new(None));

/// The most bytes of a device's name: its length is sent in one byte, and an
/// mDNS TXT entry holds 255 bytes, with the name in base64 among others.
const DEVICE_NAME_MAX_BYTES: usize = 128;

/// The name other devices show: the one set, else the host's.
pub(crate) fn device_name() -> String {
    let set = DEVICE_NAME.read().unwrap().clone();
    set.or_else(|| sys_metrics::host::get_hostname().ok())
        .unwrap_or_else(|| "Unknown device".into())
}

#[derive(Debug)]
pub struct RQS {
    tracker: Option<TaskTracker>,
    ctoken: Option<CancellationToken>,
    // Discovery token is different than ctoken because he is on his own
    // - can be cancelled while the ctoken is still active
    discovery_ctk: Option<CancellationToken>,

    // Used to trigger a change in the mDNS visibility (and later on, BLE)
    pub visibility_sender: Arc<Mutex<watch::Sender<Visibility>>>,
    visibility_receiver: watch::Receiver<Visibility>,

    // Only used to send the info "a nearby device is sharing"
    ble_sender: broadcast::Sender<()>,

    port_number: Option<u32>,

    /// Whether to receive over Bluetooth too.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    bluetooth: bool,

    pub message_sender: broadcast::Sender<ChannelMessage>,
}

impl Default for RQS {
    fn default() -> Self {
        Self::new(Visibility::Visible, None, None)
    }
}

/// How a transfer to a device found over Bluetooth can get faster.
#[cfg(all(feature = "experimental", target_os = "linux"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FasterRoute {
    /// Over a Wi-Fi network of the receiver's, without leaving another.
    Hotspot,
    /// The same, but the network in use has to be left meanwhile.
    LeavingWifi,
    /// Not at all.
    None,
}

#[cfg(all(feature = "experimental", target_os = "linux"))]
pub async fn faster_route() -> FasterRoute {
    if hdl::hotspot::can_join().await {
        FasterRoute::Hotspot
    } else if hdl::hotspot::could_leave().await {
        FasterRoute::LeavingWifi
    } else {
        FasterRoute::None
    }
}

/// Whether a Wi-Fi network is opened here for a transfer of `size` bytes that
/// comes over Bluetooth, if the sender takes it.
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub async fn hosts_for(size: u64) -> bool {
    size >= hdl::host::WORTH_IT && hdl::host::available().await
}

impl RQS {
    fn receives_over_bluetooth(&self) -> bool {
        #[cfg(all(feature = "experimental", target_os = "linux"))]
        return self.bluetooth;
        #[cfg(not(all(feature = "experimental", target_os = "linux")))]
        false
    }

    pub fn new(
        visibility: Visibility,
        port_number: Option<u32>,
        download_path: Option<PathBuf>,
    ) -> Self {
        let mut guard = CUSTOM_DOWNLOAD.write().unwrap();
        *guard = download_path;

        let (message_sender, _) = broadcast::channel(1024);
        let (ble_sender, _) = broadcast::channel(5);

        // Define default visibility as per the args inside the new()
        let (visibility_sender, visibility_receiver) = watch::channel(Visibility::Invisible);
        let _ = visibility_sender.send(visibility);

        Self {
            tracker: None,
            ctoken: None,
            discovery_ctk: None,
            visibility_sender: Arc::new(Mutex::new(visibility_sender)),
            visibility_receiver,
            ble_sender,
            port_number,
            #[cfg(all(feature = "experimental", target_os = "linux"))]
            bluetooth: false,
            message_sender,
        }
    }

    /// Receives over Bluetooth too, whenever it is on: the computer then shows
    /// its endpoint in its Bluetooth name, until it stops.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    pub fn with_bluetooth(mut self) -> Self {
        self.bluetooth = true;
        self
    }

    pub async fn run(
        &mut self,
    ) -> Result<(mpsc::Sender<SendInfo>, broadcast::Receiver<()>), anyhow::Error> {
        let tracker = TaskTracker::new();
        let ctoken = CancellationToken::new();
        self.tracker = Some(tracker.clone());
        self.ctoken = Some(ctoken.clone());

        let endpoint_id: Vec<u8> = rand::rng()
            .sample_iter(Alphanumeric)
            .take(4)
            .map(u8::from)
            .collect();
        let tcp_listener =
            TcpListener::bind(format!("0.0.0.0:{}", self.port_number.unwrap_or(0))).await?;
        let binded_addr = tcp_listener.local_addr()?;
        info!("TcpListener on: {}", binded_addr);

        // MPSC for the TcpServer
        let send_channel = mpsc::channel(10);
        // Start TcpServer in own "task"
        let mut server = TcpServer::new(
            endpoint_id[..4].try_into()?,
            tcp_listener,
            self.message_sender.clone(),
            send_channel.1,
        )?;
        let ctk = ctoken.clone();
        tracker.spawn(async move { server.run(ctk).await });

        // Its scan takes airtime from the Wi-Fi network that a transfer may move
        // to. Who receives over Bluetooth is visible, and needs no hint.
        #[cfg(feature = "experimental")]
        if !self.receives_over_bluetooth() {
            if let Ok(ble) = BleListener::new(self.ble_sender.clone())
                .await
                .inspect_err(|err| warn!("BleListener: {}", err))
            {
                let ctk = ctoken.clone();
                tracker.spawn(async move { ble.run(ctk).await });
            }
        }

        #[cfg(all(feature = "experimental", target_os = "linux"))]
        if self.bluetooth {
            let server = hdl::BluetoothServer::new(
                endpoint_id[..4].try_into()?,
                self.message_sender.clone(),
            );
            let ctk = ctoken.clone();
            tracker.spawn(async move { server.run(ctk).await });
        }

        // Start MDnsServer in own "task"
        let mut mdns = MDnsServer::new(
            endpoint_id[..4].try_into()?,
            binded_addr.port(),
            self.ble_sender.subscribe(),
            self.visibility_sender.clone(),
            self.visibility_receiver.clone(),
        )?;
        let ctk = ctoken.clone();
        tracker.spawn(async move { mdns.run(ctk).await });

        tracker.close();

        Ok((send_channel.0, self.ble_sender.subscribe()))
    }

    pub fn discovery(
        &mut self,
        sender: broadcast::Sender<EndpointInfo>,
    ) -> Result<(), anyhow::Error> {
        let tracker = self
            .tracker
            .as_ref()
            .ok_or_else(|| anyhow!("The service wasn't first started"))?;

        let ctk = CancellationToken::new();
        self.discovery_ctk = Some(ctk.clone());

        #[cfg(all(feature = "experimental", target_os = "linux"))]
        {
            let ctk_blea = ctk.clone();
            tracker.spawn(async move {
                let blea = match BleAdvertiser::new().await {
                    Ok(b) => b,
                    Err(e) => {
                        error!("Couldn't init BleAdvertiser: {}", e);
                        return;
                    }
                };

                if let Err(e) = blea.run(ctk_blea).await {
                    error!("Couldn't start BleAdvertiser: {}", e);
                }
            });
        }

        let discovery = MDnsDiscovery::new(sender)?;
        tracker.spawn(async move { discovery.run(ctk.clone()).await });

        Ok(())
    }

    pub fn stop_discovery(&mut self) {
        if let Some(discovert_ctk) = &self.discovery_ctk {
            discovert_ctk.cancel();
            self.discovery_ctk = None;
        }
    }

    pub fn change_visibility(&mut self, nv: Visibility) {
        self.visibility_sender
            .lock()
            .unwrap()
            .send_modify(|state| *state = nv);
    }

    pub async fn stop(&mut self) {
        self.stop_discovery();

        if let Some(ctoken) = &self.ctoken {
            ctoken.cancel();
        }

        if let Some(tracker) = &self.tracker {
            tracker.wait().await;
        }

        self.ctoken = None;
        self.tracker = None;
    }

    /// Sets the name other devices show, from the next `run` on. `None`: the
    /// host's name.
    pub fn set_device_name(name: Option<String>) {
        let name = name.map(|mut n| {
            while n.len() > DEVICE_NAME_MAX_BYTES {
                n.pop();
            }
            n
        });
        *DEVICE_NAME.write().unwrap() = name;
    }

    // Setting None here will resume the default settings
    pub fn set_download_path(&self, p: Option<PathBuf>) {
        debug!("Setting the download path to {:?}", p);
        let mut guard = CUSTOM_DOWNLOAD.write().unwrap();
        *guard = p;
    }
}
