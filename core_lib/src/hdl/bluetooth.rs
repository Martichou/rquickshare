//! Quick Share over Bluetooth, for devices that share no network: receivers
//! show their endpoint in their Bluetooth name, and accept connections over
//! RFCOMM, with the same frames as over TCP.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::anyhow;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use bluer::adv::{Advertisement, AdvertisementHandle, SecondaryChannel};
use bluer::agent::{Agent, ReqError};
use bluer::rfcomm::{ConnectRequest, Profile, ProfileHandle, Stream};
use bluer::UuidExt;
use bluer::{Adapter, AdapterEvent, Address, DiscoveryFilter, DiscoveryTransport, Session};
use futures::StreamExt;
use once_cell::sync::Lazy;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

use super::EndpointInfo;
use crate::channel::ChannelMessage;
use crate::device_name;
use crate::utils::{parse_mdns_endpoint_info, DeviceType, RemoteDeviceInfo};

/// What the address of a device found over Bluetooth starts with.
pub const BLUETOOTH_PREFIX: &str = "bt:";

/// Derived from the service's name, "NearbySharing", as version 3 UUIDs are.
const SERVICE: Uuid = Uuid::from_u128(0xa82efa21_ae5c_3dde_9bbc_f16da7b16c5a);
/// The start of the SHA-256 of the same name.
const SERVICE_HASH: [u8; 3] = [0xfc, 0x9f, 0x5e];

/// The version and topology, the endpoint's id, the hash, and 7 bytes unused.
const HEADER: usize = 15;

/// Connecting looks up the service first, which takes a few seconds.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long after it was last seen a device is gone: an inquiry takes 10 s.
const LOST_AFTER: Duration = Duration::from_secs(40);
/// How long to wait before looking again whether Bluetooth can be used.
const RETRY: Duration = Duration::from_secs(1);

/// The connections being made or in use: looking for devices slows them down.
static CONNECTIONS: Lazy<watch::Sender<usize>> = Lazy::new(|| watch::channel(0).0);

struct Connecting;

impl Connecting {
    fn new() -> Self {
        CONNECTIONS.send_modify(|n| *n += 1);
        Self
    }
}

impl Drop for Connecting {
    fn drop(&mut self) {
        CONNECTIONS.send_modify(|n| *n -= 1);
    }
}

async fn when(connections: &mut watch::Receiver<usize>, is: fn(&usize) -> bool) {
    // The sender is static: it is never gone.
    let _ = connections.wait_for(is).await;
}

/// The service, registered with BlueZ. It takes a service once only, so this is
/// shared by all that connect or are connected to, and lasts as long as they do.
struct Registration {
    session: Session,
    routes: Arc<Mutex<Routes>>,
    _stop: DropGuard,
}

/// Where new connections go. The others are turned away.
#[derive(Default)]
struct Routes {
    /// Those asked for here.
    expected: HashMap<Address, oneshot::Sender<Stream>>,
    /// The server, while there is one.
    server: Option<mpsc::UnboundedSender<ConnectRequest>>,
    /// Bluetooth went away: another registration is needed.
    gone: bool,
}

static REGISTRATION: Lazy<tokio::sync::Mutex<Weak<Registration>>> = Lazy::new(Default::default);

impl Registration {
    async fn get() -> Result<Arc<Self>, anyhow::Error> {
        let mut current = REGISTRATION.lock().await;
        if let Some(registration) = current.upgrade() {
            if !registration.routes.lock().unwrap().gone {
                return Ok(registration);
            }
        }
        let session = Session::new().await?;
        // The last one may be on its way out.
        let mut tries = 0;
        let profile = loop {
            let profile = Profile {
                uuid: SERVICE,
                name: Some("NearbySharing".into()),
                // Any that is free, for the server.
                channel: Some(0),
                // As the service is open to any device nearby: the user is
                // asked about each transfer. The frames are encrypted by
                // themselves.
                require_authentication: Some(false),
                require_authorization: Some(false),
                auto_connect: Some(false),
                ..Default::default()
            };
            match session.register_profile(profile).await {
                Ok(profile) => break profile,
                Err(e) if tries == 10 => return Err(e.into()),
                Err(_) => tries += 1,
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let routes = Arc::new(Mutex::new(Routes::default()));
        let stop = CancellationToken::new();
        tokio::spawn(route(profile, routes.clone(), stop.clone()));
        let registration = Arc::new(Self {
            session,
            routes,
            _stop: stop.drop_guard(),
        });
        *current = Arc::downgrade(&registration);
        Ok(registration)
    }
}

async fn route(mut profile: ProfileHandle, routes: Arc<Mutex<Routes>>, stop: CancellationToken) {
    loop {
        let request = tokio::select! {
            () = stop.cancelled() => return,
            request = profile.next() => request,
        };
        let mut routes = routes.lock().unwrap();
        let Some(request) = request else {
            // Whoever waits hears of it.
            *routes = Routes {
                gone: true,
                ..Default::default()
            };
            return;
        };
        let expected = routes.expected.remove(&request.device());
        // One given up isn't expected any more.
        if let Some(expected) = expected.filter(|sender| !sender.is_closed()) {
            match request.accept() {
                Ok(stream) => drop(expected.send(stream)),
                Err(e) => warn!("cannot accept a connection over Bluetooth: {e}"),
            }
        } else if let Some(server) = &routes.server {
            if let Err(e) = server.send(request) {
                e.0.reject(bluer::rfcomm::ReqError::Rejected);
            }
        } else {
            request.reject(bluer::rfcomm::ReqError::Rejected);
        }
    }
}

/// A connection, which ends when this is dropped.
pub struct BluetoothSocket {
    pub(super) stream: Stream,
    /// BlueZ closes it with the profile.
    _registration: Arc<Registration>,
    _connecting: Connecting,
}

impl std::fmt::Debug for BluetoothSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.stream.fmt(f)
    }
}

async fn adapter(session: &Session) -> Result<Adapter, anyhow::Error> {
    let adapter = session.default_adapter().await?;
    if !adapter.is_powered().await? {
        return Err(anyhow!("Bluetooth is off"));
    }
    Ok(adapter)
}

impl BluetoothSocket {
    /// Connects to `address`, without the prefix.
    pub async fn connect(address: &str) -> Result<Self, anyhow::Error> {
        let connecting = Connecting::new();
        let address: Address = address.parse()?;
        let registration = Registration::get().await?;
        let device = adapter(&registration.session).await?.device(address)?;
        let (sender, mut stream) = oneshot::channel();
        {
            let mut routes = registration.routes.lock().unwrap();
            // Of one given up.
            routes.expected.retain(|_, sender| !sender.is_closed());
            if routes.expected.contains_key(&address) {
                return Err(anyhow!("Already connecting to the device"));
            }
            routes.expected.insert(address, sender);
        }
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, async {
            let connect = device.connect_profile(&SERVICE);
            tokio::pin!(connect);
            let mut connected = false;
            loop {
                tokio::select! {
                    result = &mut connect, if !connected => {
                        result?;
                        connected = true;
                    }
                    stream = &mut stream => {
                        return stream.map_err(|_| anyhow!("Bluetooth went away"));
                    }
                }
            }
        })
        .await
        .map_err(|_| anyhow!("The device did not answer over Bluetooth"))??;
        info!("Connected over Bluetooth to {address}");
        Ok(Self {
            stream,
            _registration: registration,
            _connecting: connecting,
        })
    }
}

/// The start of the name a device has on every medium, in mDNS too: the same
/// for the same endpoint.
pub fn endpoint_tag(fullname: &str) -> &str {
    fullname.get(..10).unwrap_or(fullname)
}

/// The endpoint a Bluetooth name shows, if it is one of Quick Share and it
/// shows a name.
fn parse_name(address: Address, name: &str) -> Option<EndpointInfo> {
    let bytes = URL_SAFE_NO_PAD.decode(name.trim_end_matches('=')).ok()?;
    if bytes.len() <= HEADER || bytes[0] >> 5 != 1 || bytes[5..8] != SERVICE_HASH {
        return None;
    }
    let length = bytes[HEADER] as usize;
    let info = bytes.get(HEADER + 1..HEADER + 1 + length)?;
    let (kind, name) = parse_mdns_endpoint_info(&URL_SAFE_NO_PAD.encode(info)).ok()?;
    Some(EndpointInfo {
        fullname: URL_SAFE_NO_PAD.encode(&bytes[..HEADER]),
        id: format!("{BLUETOOTH_PREFIX}{address}"),
        name: Some(name),
        rtype: Some(kind),
        present: Some(true),
        ..Default::default()
    })
}

pub struct BluetoothDiscovery {
    sender: broadcast::Sender<EndpointInfo>,
}

impl BluetoothDiscovery {
    pub fn new(sender: broadcast::Sender<EndpointInfo>) -> Self {
        Self { sender }
    }

    /// Looks for devices until `ctk` is cancelled, whenever Bluetooth is on
    /// and no connection uses it. Never turns it on.
    pub async fn run(self, ctk: CancellationToken) {
        // When each device was last seen.
        let mut seen = HashMap::new();
        let mut last = String::new();
        while !ctk.is_cancelled() {
            if let Err(e) = self.look(&ctk, &mut seen).await {
                let problem = e.to_string();
                if problem != last {
                    info!("not looking for devices over Bluetooth: {problem}");
                    last = problem;
                }
            }
            tokio::select! {
                _ = ctk.cancelled() => {}
                _ = tokio::time::sleep(RETRY) => {}
            }
        }
    }

    /// Returns when a connection needs Bluetooth, once it is over.
    async fn look(
        &self,
        ctk: &CancellationToken,
        seen: &mut HashMap<Address, tokio::time::Instant>,
    ) -> Result<(), anyhow::Error> {
        let mut connections = CONNECTIONS.subscribe();
        tokio::select! {
            _ = ctk.cancelled() => return Ok(()),
            () = when(&mut connections, |n| *n == 0) => {}
        }
        let session = Session::new().await?;
        let adapter = adapter(&session).await?;
        adapter
            .set_discovery_filter(DiscoveryFilter {
                transport: DiscoveryTransport::BrEdr,
                duplicate_data: true,
                ..Default::default()
            })
            .await?;
        let mut events = std::pin::pin!(adapter.discover_devices_with_changes().await?);
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        debug!("looking for devices over Bluetooth");
        loop {
            tokio::select! {
                _ = ctk.cancelled() => return Ok(()),
                () = when(&mut connections, |n| *n > 0) => return Ok(()),
                _ = tick.tick() => {
                    let now = tokio::time::Instant::now();
                    seen.retain(|address, at| {
                        let near = now - *at < LOST_AFTER;
                        if !near {
                            let _ = self.sender.send(EndpointInfo {
                                id: format!("{BLUETOOTH_PREFIX}{address}"),
                                ..Default::default()
                            });
                        }
                        near
                    });
                }
                event = events.next() => {
                    let address = match event {
                        Some(AdapterEvent::DeviceAdded(address)) => address,
                        Some(_) => continue,
                        None => return Err(anyhow!("Bluetooth went away")),
                    };
                    let device = adapter.device(address)?;
                    // Without a signal, it is only one that is remembered.
                    let (Ok(Some(name)), Ok(Some(_))) = (device.name().await, device.rssi().await)
                    else {
                        continue;
                    };
                    if let Some(endpoint) = parse_name(address, &name) {
                        if seen.insert(address, tokio::time::Instant::now()).is_none() {
                            info!("Found over Bluetooth: {endpoint:?}");
                        }
                        let _ = self.sender.send(endpoint);
                    }
                }
            }
        }
    }
}

/// The Bluetooth name that shows an endpoint.
fn endpoint_name(endpoint_id: [u8; 4]) -> String {
    let info = RemoteDeviceInfo {
        name: device_name(),
        device_type: DeviceType::Laptop,
    }
    .serialize();
    let mut bytes = vec![0x23];
    bytes.extend(endpoint_id);
    bytes.extend(SERVICE_HASH);
    bytes.resize(HEADER, 0);
    // At most 128 bytes of name, and 18 more.
    bytes.push(info.len() as u8);
    bytes.extend(info);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// What a receiver advertises over Bluetooth LE.
const LE_SERVICE: u16 = 0xFEF3;

/// Says that the receiver is found by its Bluetooth name: senders that look over
/// Bluetooth LE don't look for names before. The same for every device.
const LE_FOUND_BY_NAME: &[u8] = b"QCAAABACAAADAAAAAAAAAAA";

/// The endpoint, and the Bluetooth address to connect to.
fn le_endpoint(endpoint_id: [u8; 4], address: Address, token: [u8; 2]) -> Vec<u8> {
    let info = RemoteDeviceInfo {
        name: device_name(),
        device_type: DeviceType::Laptop,
    }
    .serialize();
    let mut endpoint = vec![0x23];
    endpoint.extend(SERVICE_HASH);
    endpoint.extend(endpoint_id);
    endpoint.push(info.len() as u8);
    endpoint.extend(info);
    endpoint.extend(address.0);
    // No ultra-wideband address, nor WebRTC.
    endpoint.extend([0, 0]);

    // Version 2, of the connections too.
    let mut data = vec![0x48];
    data.extend(SERVICE_HASH);
    data.extend((endpoint.len() as u32).to_be_bytes());
    data.extend(endpoint);
    data.extend(token);
    data
}

/// Advertises the endpoint over Bluetooth LE, until the handles are dropped.
async fn advertise_le(adapter: &Adapter, endpoint_id: [u8; 4]) -> Vec<AdvertisementHandle> {
    let Ok(address) = adapter.address().await else {
        return Vec::new();
    };
    let advertisement = |data: Vec<u8>, secondary_channel| Advertisement {
        advertisement_type: bluer::adv::Type::Peripheral,
        service_data: [(Uuid::from_u16(LE_SERVICE), data)].into(),
        secondary_channel,
        ..Default::default()
    };
    let token = rand::random();
    let mut handles = Vec::new();
    for (what, advertisement) in [
        ("name", advertisement(LE_FOUND_BY_NAME.to_vec(), None)),
        (
            "endpoint",
            // Too long without a second channel, which old adapters lack.
            advertisement(
                le_endpoint(endpoint_id, address, token),
                Some(SecondaryChannel::OneM),
            ),
        ),
    ] {
        match adapter.advertise(advertisement).await {
            Ok(handle) => handles.push(handle),
            Err(e) => warn!("cannot advertise the {what} over Bluetooth LE: {e}"),
        }
    }
    handles
}

/// Whether a Bluetooth name shows an endpoint, of any device.
fn is_endpoint_name(name: &str) -> bool {
    URL_SAFE_NO_PAD
        .decode(name.trim_end_matches('='))
        .is_ok_and(|b| b.len() > HEADER && b[0] == 0x23 && b[5..8] == SERVICE_HASH)
}

/// Answers for the user while receiving: a device that isn't paired has to be let
/// in before it can connect. Only to `SERVICE`, where the user is asked about
/// each transfer, and without a pairing that lasts: the adapter isn't pairable.
fn agent(adapter: &Adapter) -> Agent {
    let adapter = adapter.clone();
    Agent {
        request_default: true,
        request_authorization: Some(Box::new(move |request| {
            let adapter = adapter.clone();
            Box::pin(async move {
                if adapter.is_pairable().await.unwrap_or(true) {
                    warn!("{} not let in: it would stay paired", request.device);
                    return Err(ReqError::Rejected);
                }
                info!("Letting {} connect", request.device);
                Ok(())
            })
        })),
        // A number to compare: nobody is asked here.
        request_confirmation: Some(Box::new(|request| {
            Box::pin(async move {
                info!("{} asks to pair: declined", request.device);
                Err(ReqError::Rejected)
            })
        })),
        authorize_service: Some(Box::new(|request| {
            Box::pin(async move {
                if request.service == SERVICE {
                    return Ok(());
                }
                warn!("{} not let to {}", request.device, request.service);
                Err(ReqError::Rejected)
            })
        })),
        ..Default::default()
    }
}

/// Sets something, again while the adapter is busy with a change.
async fn settled<F: Future<Output = bluer::Result<()>>>(set: impl Fn() -> F) -> bluer::Result<()> {
    let mut tries = 0;
    loop {
        match set().await {
            Err(_) if tries < 15 => tries += 1,
            result => return result,
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Receives over Bluetooth.
pub struct BluetoothServer {
    endpoint_id: [u8; 4],
    sender: broadcast::Sender<ChannelMessage>,
}

impl BluetoothServer {
    pub fn new(endpoint_id: [u8; 4], sender: broadcast::Sender<ChannelMessage>) -> Self {
        Self {
            endpoint_id,
            sender,
        }
    }

    /// Can be found and connected to until `ctk` is cancelled, whenever
    /// Bluetooth is on. Never turns it on.
    pub async fn run(self, ctk: CancellationToken) {
        let mut last = String::new();
        while !ctk.is_cancelled() {
            if let Err(e) = self.serve(&ctk).await {
                let problem = e.to_string();
                if problem != last {
                    info!("not receiving over Bluetooth: {problem}");
                    last = problem;
                }
            }
            tokio::select! {
                _ = ctk.cancelled() => {}
                _ = tokio::time::sleep(RETRY) => {}
            }
        }
    }

    async fn serve(&self, ctk: &CancellationToken) -> Result<(), anyhow::Error> {
        let registration = Registration::get().await?;
        let session = &registration.session;
        let adapter = adapter(session).await?;
        let (sender, mut requests) = mpsc::unbounded_channel();
        registration.routes.lock().unwrap().server = Some(sender);
        // One left behind by a crash isn't a name to go back to: an empty one
        // is the computer's own.
        let before = Some(adapter.alias().await?).filter(|name| !is_endpoint_name(name));
        let (discoverable, timeout) = (
            adapter.is_discoverable().await?,
            adapter.discoverable_timeout().await?,
        );
        let pairable = adapter.is_pairable().await?;
        let shown = async {
            settled(|| adapter.set_alias(endpoint_name(self.endpoint_id))).await?;
            settled(|| adapter.set_discoverable_timeout(0)).await?;
            settled(|| adapter.set_discoverable(true)).await
        }
        .await;
        let agent = session.register_agent(agent(&adapter)).await;
        if let Err(e) = &agent {
            warn!("only paired devices can connect over Bluetooth: {e}");
        }
        // After the agent, which turns it on.
        if let Err(e) = settled(|| adapter.set_pairable(false)).await {
            warn!("cannot turn pairing off: {e}");
        }
        let advertised = advertise_le(&adapter, self.endpoint_id).await;
        info!("receiving over Bluetooth");

        let mut transfers = JoinSet::new();
        let mut power = tokio::time::interval(Duration::from_secs(5));
        let result = loop {
            if let Err(e) = shown {
                break Err(e.into());
            }
            tokio::select! {
                _ = ctk.cancelled() => break Ok(()),
                _ = power.tick() => {
                    if !adapter.is_powered().await.unwrap_or(false) {
                        break Err(anyhow!("Bluetooth is off"));
                    }
                }
                Some(_) = transfers.join_next() => {}
                request = requests.recv() => {
                    let Some(request) = request else {
                        break Err(anyhow!("Bluetooth went away"));
                    };
                    let id = format!("{BLUETOOTH_PREFIX}{}", request.device());
                    let stream = match request.accept() {
                        Ok(stream) => stream,
                        Err(e) => {
                            warn!("cannot accept {id}: {e}");
                            continue;
                        }
                    };
                    info!("Connection over Bluetooth from {id}");
                    let socket = BluetoothSocket {
                        stream,
                        _registration: registration.clone(),
                        _connecting: Connecting::new(),
                    };
                    transfers.spawn(crate::manager::receive(
                        super::Socket::Bluetooth(socket),
                        id,
                        self.sender.clone(),
                    ));
                }
            }
        };
        drop((advertised, agent));
        let _ = settled(|| adapter.set_pairable(pairable)).await;
        let _ = settled(|| adapter.set_discoverable(discoverable)).await;
        let _ = settled(|| adapter.set_discoverable_timeout(timeout)).await;
        let before = before.unwrap_or_default();
        if let Err(e) = settled(|| adapter.set_alias(before.clone())).await {
            warn!("cannot set the Bluetooth name back: {e}");
        }
        registration.routes.lock().unwrap().server = None;
        // The transfers go on.
        transfers.detach_all();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::gen_mdns_name;

    fn name(info: &[u8]) -> String {
        let mut bytes = vec![0x23];
        bytes.extend(b"AB12");
        bytes.extend(SERVICE_HASH);
        bytes.extend([0; 7]);
        bytes.push(info.len() as u8);
        bytes.extend(info);
        URL_SAFE_NO_PAD.encode(bytes)
    }

    #[test]
    fn a_name_says_who_it_is() {
        let info = RemoteDeviceInfo {
            name: "Zoë's phone".into(),
            device_type: DeviceType::Phone,
        }
        .serialize();
        let found = parse_name(Address::new([1, 2, 3, 4, 5, 6]), &name(&info)).unwrap();
        assert_eq!(found.name.as_deref(), Some("Zoë's phone"));
        assert_eq!(found.id, "bt:01:02:03:04:05:06");
        // The same device over Wi-Fi.
        assert_eq!(
            endpoint_tag(&found.fullname),
            endpoint_tag(&gen_mdns_name(*b"AB12"))
        );
        assert_ne!(
            endpoint_tag(&found.fullname),
            endpoint_tag(&gen_mdns_name(*b"AB13"))
        );
    }

    #[test]
    fn our_own_name_is_understood() {
        let name = endpoint_name(*b"AB12");
        assert!(name.len() <= 248, "too long for Bluetooth");
        assert!(is_endpoint_name(&name));
        assert!(!is_endpoint_name("MyLaptop"));
        let found = parse_name(Address::any(), &name).unwrap();
        assert_eq!(found.name, Some(device_name()));
    }

    #[test]
    fn the_le_endpoint_has_its_parts_in_place() {
        let address = Address::new([1, 2, 3, 4, 5, 6]);
        let data = le_endpoint(*b"AB12", address, [8, 9]);
        assert_eq!(data[..4], [0x48, 0xfc, 0x9f, 0x5e]);
        let len = u32::from_be_bytes(data[4..8].try_into().unwrap()) as usize;
        assert_eq!(data.len(), 8 + len + 2);
        let endpoint = &data[8..8 + len];
        assert_eq!(endpoint[..8], *b"\x23\xfc\x9f\x5eAB12");
        let info = 9 + endpoint[8] as usize;
        assert_eq!(endpoint[info..], [1, 2, 3, 4, 5, 6, 0, 0]);
        assert_eq!(data[8 + len..], [8, 9]);
    }

    #[test]
    fn other_names_are_left_out() {
        let hidden = name(&[0x32; 17]);
        let mut cut = name(&[0x22; 40]);
        cut.truncate(40);
        for name in [
            "",
            "[TV] Living room",
            "SGVhZHBob25lcyBvZiBzb21lb25l",
            &hidden,
            &cut,
        ] {
            assert!(parse_name(Address::any(), name).is_none(), "{name}");
        }
    }
}
