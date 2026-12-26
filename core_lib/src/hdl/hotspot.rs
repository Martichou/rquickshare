//! Joining the Wi-Fi network another device opens for a transfer, through
//! NetworkManager.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::anyhow;
use tokio::net::{TcpSocket, TcpStream};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, Value};
use zbus::{Connection, Proxy};

use crate::location_nearby_connections::bandwidth_upgrade_negotiation_frame::upgrade_path_info::WifiHotspotCredentials;

const NM: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const DEVICE: &str = "org.freedesktop.NetworkManager.Device";
const ACTIVE: &str = "org.freedesktop.NetworkManager.Connection.Active";

/// NM_DEVICE_TYPE_WIFI, NM_DEVICE_STATE_DISCONNECTED, and _ACTIVATED.
const WIFI: u32 = 2;
const DISCONNECTED: u32 = 30;
const CONNECTED: u32 = 100;
/// NM_ACTIVE_CONNECTION_STATE_ACTIVATED, and _DEACTIVATED.
const ACTIVATED: u32 = 2;
const DEACTIVATED: u32 = 4;

/// Finding the network, joining it, and getting an address.
const JOIN_TIMEOUT: Duration = Duration::from_secs(25);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const CONNECT_TRY: Duration = Duration::from_secs(3);

/// The interface added beside one in use, by a unit of the system that whoever
/// sits at the computer may start.
const EXTRA: &str = "rqswifi0";
const EXTRA_TIMEOUT: Duration = Duration::from_secs(8);

const SYSTEMD: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";

/// The network, left when this is dropped.
#[derive(Debug)]
pub struct Hotspot {
    bus: Connection,
    active: Option<OwnedObjectPath>,
    adapter: Adapter,
}

#[derive(Debug)]
struct Adapter {
    device: OwnedObjectPath,
    interface: String,
    /// The unit that added it.
    unit: Option<String>,
    /// The connection to go back to.
    before: Option<OwnedObjectPath>,
}

impl Drop for Hotspot {
    fn drop(&mut self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (bus, active) = (self.bus.clone(), self.active.take());
        let (unit, before) = (self.adapter.unit.take(), self.adapter.before.take());
        let device = self.adapter.device.clone();
        runtime.spawn(async move {
            if let (Some(active), Ok(nm)) = (active, Proxy::new(&bus, NM, NM_PATH, NM).await) {
                let _ = nm.call_method("DeactivateConnection", &(active,)).await;
            }
            if let Some(unit) = unit {
                if let Err(e) = unit_job(&bus, "StopUnit", &unit).await {
                    warn!("cannot remove the second Wi-Fi interface: {e}");
                }
            }
            if let Some(before) = before {
                if let Err(e) = activate(&bus, &before, &device).await {
                    warn!("cannot go back to the Wi-Fi network: {e}");
                }
            }
        });
    }
}

async fn activate(
    bus: &Connection,
    connection: &OwnedObjectPath,
    device: &OwnedObjectPath,
) -> zbus::Result<()> {
    let nm = Proxy::new(bus, NM, NM_PATH, NM).await?;
    let any = ObjectPath::try_from("/")?;
    nm.call_method("ActivateConnection", &(connection, device, any))
        .await?;
    Ok(())
}

pub(super) async fn unit_job(bus: &Connection, method: &str, unit: &str) -> zbus::Result<()> {
    let manager = Proxy::new(bus, SYSTEMD, SYSTEMD_PATH, MANAGER).await?;
    manager.call_method(method, &(unit, "replace")).await?;
    Ok(())
}

async fn iw(arg: &str) -> std::io::Result<String> {
    let output = tokio::process::Command::new("iw").arg(arg).output().await?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Whether the unit is installed, and the card can be on two networks.
async fn can_add_beside(bus: &Connection) -> bool {
    unit_installed(bus, "rquickshare-wifi@.service").await
        && iw("list").await.is_ok_and(|list| takes_two(&list))
}

pub(super) async fn unit_installed(bus: &Connection, unit: &str) -> bool {
    let installed = async {
        let manager = Proxy::new(bus, SYSTEMD, SYSTEMD_PATH, MANAGER).await?;
        manager.call_method("GetUnitFileState", &(unit,)).await
    };
    installed.await.is_ok()
}

/// Waits for a channel to be free: a program that used one, as for AirDrop, may
/// just have been told to stop.
async fn channel_free() -> bool {
    for _ in 0..20 {
        if iw("dev").await.is_ok_and(|dev| channels_in_use(&dev) < 2) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    false
}

/// Whether a card can be on two networks, on channels of their own.
fn takes_two(iw_list: &str) -> bool {
    let limit = |text: &str| -> u32 {
        let digits = text.trim_start().trim_start_matches("<=").trim_start();
        let end = digits.find(|c: char| !c.is_ascii_digit());
        digits[..end.unwrap_or(digits.len())].parse().unwrap_or(0)
    };
    let Some((_, combinations)) = iw_list.split_once("valid interface combinations:") else {
        return false;
    };
    // Each starts with a star, and goes on over several lines.
    combinations.split("* ").skip(1).any(|combination| {
        let stations = combination.split("#{").skip(1).any(|set| {
            set.split_once('}').is_some_and(|(modes, rest)| {
                modes.split(',').any(|m| m.trim() == "managed") && limit(rest) >= 2
            })
        });
        let channels = combination.split_once("#channels");
        stations && channels.is_some_and(|(_, rest)| limit(rest) >= 2)
    })
}

fn channels_in_use(iw_dev: &str) -> usize {
    let channels = iw_dev.lines().filter_map(|line| {
        let channel = line.trim().strip_prefix("channel ")?;
        channel.split_whitespace().next()
    });
    channels.collect::<std::collections::HashSet<_>>().len()
}

/// Adds an interface beside `interface`, for a second network.
async fn add_beside(bus: &Connection, interface: &str) -> Result<Adapter, anyhow::Error> {
    let unit = format!("rquickshare-wifi@{interface}.service");
    unit_job(bus, "StartUnit", &unit).await?;
    let appeared = tokio::time::timeout(EXTRA_TIMEOUT, async {
        let nm = Proxy::new(bus, NM, NM_PATH, NM).await?;
        loop {
            let found: zbus::Result<OwnedObjectPath> =
                nm.call("GetDeviceByIpIface", &(EXTRA,)).await;
            if let Ok(path) = found {
                let device = Proxy::new(bus, NM, path.clone(), DEVICE).await?;
                // Not for the networks NetworkManager knows.
                let _ = device.set_property("Autoconnect", false).await;
                if device.get_property::<u32>("State").await? >= DISCONNECTED {
                    return Ok::<_, zbus::Error>(path);
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    match appeared {
        Ok(Ok(device)) => Ok(Adapter {
            device,
            interface: EXTRA.into(),
            unit: Some(unit),
            before: None,
        }),
        other => {
            let _ = unit_job(bus, "StopUnit", &unit).await;
            Err(match other {
                Ok(Err(e)) => e.into(),
                _ => anyhow!("the second Wi-Fi interface did not appear"),
            })
        }
    }
}

/// The adapter to join with: a free one, else one beside that in use, else,
/// if it may leave its network, that one.
async fn adapter(bus: &Connection, leave_wifi: bool) -> Result<Adapter, anyhow::Error> {
    if let Some((device, interface)) = wifi_device(bus, DISCONNECTED).await? {
        return Ok(Adapter {
            device,
            interface,
            unit: None,
            before: None,
        });
    }
    let (device, interface) = wifi_device(bus, CONNECTED)
        .await?
        .ok_or_else(|| anyhow!("no Wi-Fi adapter can be used"))?;
    if can_add_beside(bus).await && channel_free().await {
        match add_beside(bus, &interface).await {
            Ok(adapter) => return Ok(adapter),
            Err(e) => info!("No second Wi-Fi interface: {e}"),
        }
    }
    if !leave_wifi {
        return Err(anyhow!("the Wi-Fi adapter is in use"));
    }
    let active: OwnedObjectPath = Proxy::new(bus, NM, device.clone(), DEVICE)
        .await?
        .get_property("ActiveConnection")
        .await?;
    let before = Proxy::new(bus, NM, active, ACTIVE)
        .await?
        .get_property("Connection")
        .await?;
    Ok(Adapter {
        device,
        interface,
        unit: None,
        before: Some(before),
    })
}

/// The first Wi-Fi adapter in this state, and its interface.
async fn wifi_device(
    bus: &Connection,
    state: u32,
) -> zbus::Result<Option<(OwnedObjectPath, String)>> {
    let nm = Proxy::new(bus, NM, NM_PATH, NM).await?;
    if !nm.get_property::<bool>("WirelessEnabled").await? {
        return Ok(None);
    }
    let devices: Vec<OwnedObjectPath> = nm.call("GetDevices", &()).await?;
    for path in devices {
        let device = Proxy::new(bus, NM, path.clone(), DEVICE).await?;
        if device.get_property::<u32>("DeviceType").await? == WIFI
            && device.get_property::<u32>("State").await? == state
        {
            return Ok(Some((path, device.get_property("Interface").await?)));
        }
    }
    Ok(None)
}

/// Whether another network can be joined now without leaving one.
pub async fn can_join() -> bool {
    let look = async {
        let bus = Connection::system().await?;
        Ok::<_, zbus::Error>(
            wifi_device(&bus, DISCONNECTED).await?.is_some()
                || (wifi_device(&bus, CONNECTED).await?.is_some() && can_add_beside(&bus).await),
        )
    };
    look.await.unwrap_or(false)
}

/// Whether one can be joined by leaving the network in use.
pub async fn could_leave() -> bool {
    let look = async { wifi_device(&Connection::system().await?, CONNECTED).await };
    matches!(look.await, Ok(Some(_)))
}

/// Joins the network and connects to the device that opened it.
pub async fn join(
    credentials: &WifiHotspotCredentials,
    leave_wifi: bool,
) -> Result<(TcpStream, Hotspot), anyhow::Error> {
    let port = u16::try_from(credentials.port())
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(|| anyhow!("no port was given"))?;
    let gateway: IpAddr = credentials.gateway().parse()?;
    let bus = Connection::system().await?;
    // Dropping it leaves the network, on every way out.
    let mut hotspot = Hotspot {
        adapter: adapter(&bus, leave_wifi).await?,
        active: None,
        bus: bus.clone(),
    };
    info!("Joining the other device's Wi-Fi network");

    let active: OwnedObjectPath = {
        let nm = Proxy::new(&bus, NM, NM_PATH, NM).await?;
        // Neither kept, nor used for anything else.
        let options = HashMap::from([
            ("persist", Value::from("volatile")),
            ("bind-activation", Value::from("dbus-client")),
        ]);
        let (_, active, _): (
            OwnedObjectPath,
            OwnedObjectPath,
            HashMap<String, zbus::zvariant::OwnedValue>,
        ) = nm
            .call(
                "AddAndActivateConnection2",
                &(
                    settings(credentials, gateway.is_ipv4()),
                    &hotspot.adapter.device,
                    ObjectPath::try_from("/")?,
                    options,
                ),
            )
            .await?;
        active
    };
    hotspot.active = Some(active.clone());
    tokio::time::timeout(JOIN_TIMEOUT, async {
        let active = Proxy::new(&bus, NM, active, ACTIVE).await?;
        loop {
            // It is gone from the bus once it failed.
            match active.get_property::<u32>("State").await {
                Ok(ACTIVATED) => return Ok(()),
                Ok(state) if state < DEACTIVATED => {}
                _ => return Err(anyhow!("the network could not be joined")),
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("joining the network took too long"))??;

    let address = SocketAddr::new(gateway, port);
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, async {
        loop {
            let socket = if gateway.is_ipv4() {
                TcpSocket::new_v4()?
            } else {
                TcpSocket::new_v6()?
            };
            // The address is what the other device says: only on its own
            // network.
            socket.bind_device(Some(hotspot.adapter.interface.as_bytes()))?;
            // Again, soon: one from before all was set up would never get there.
            match tokio::time::timeout(CONNECT_TRY, socket.connect(address)).await {
                Ok(Ok(stream)) => return Ok::<_, std::io::Error>(stream),
                Ok(Err(e)) => debug!("not reached yet: {e}"),
                Err(_) => debug!("not reached yet"),
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .map_err(|_| anyhow!("the device can't be reached on its Wi-Fi network"))??;
    info!("Connected over the other device's Wi-Fi network");
    Ok((stream, hotspot))
}

type Settings<'a> = HashMap<&'static str, HashMap<&'static str, Value<'a>>>;

fn settings(credentials: &WifiHotspotCredentials, by_ipv4: bool) -> Settings<'_> {
    let mut wifi = HashMap::from([
        ("ssid", Value::from(credentials.ssid().as_bytes().to_vec())),
        ("mode", Value::from("infrastructure")),
        // Two interfaces of a card can't share an address.
        ("assigned-mac-address", Value::from("random")),
        // Asked for by name: it may not be in the list of networks yet.
        ("hidden", Value::from(true)),
    ]);
    let mut settings = HashMap::from([
        (
            "connection",
            HashMap::from([
                ("id", Value::from("Quick Share")),
                ("type", Value::from("802-11-wireless")),
                ("autoconnect", Value::from(false)),
            ]),
        ),
        // No way to the Internet, nor names.
        (
            "ipv4",
            HashMap::from([
                ("method", Value::from("auto")),
                ("never-default", Value::from(true)),
                ("ignore-auto-dns", Value::from(true)),
                // Else it is active with an IPv6 address alone, too early to
                // reach the other device.
                ("may-fail", Value::from(!by_ipv4)),
            ]),
        ),
        (
            "ipv6",
            HashMap::from([("method", Value::from("link-local"))]),
        ),
    ]);
    if !credentials.password().is_empty() {
        wifi.insert("security", Value::from("802-11-wireless-security"));
        settings.insert(
            "802-11-wireless-security",
            HashMap::from([
                ("key-mgmt", Value::from("wpa-psk")),
                ("psk", Value::from(credentials.password())),
            ]),
        );
    }
    settings.insert("802-11-wireless", wifi);
    settings
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "\tvalid interface combinations:
\t\t * #{ managed } <= 2, #{ P2P-client, P2P-GO } <= 1, #{ P2P-device } <= 1,
\t\t   total <= 4, #channels <= 2
\t\t * #{ managed } <= 1, #{ NAN } <= 1,
\t\t   total <= 4, #channels <= 3
\tHT Capability overrides:";

    #[test]
    fn two_networks_need_two_stations_and_two_channels() {
        assert!(takes_two(LIST));
        assert!(!takes_two(
            &LIST.replace("managed } <= 2", "managed } <= 1")
        ));
        assert!(!takes_two(
            &LIST.replace("#channels <= 2", "#channels <= 1")
        ));
        assert!(!takes_two(""));
    }

    #[test]
    fn the_address_the_device_is_reached_by_is_waited_for() {
        let credentials = WifiHotspotCredentials::default();
        let may_fail = |by_ipv4| settings(&credentials, by_ipv4)["ipv4"]["may-fail"].clone();
        assert_eq!(may_fail(true), Value::from(false));
        assert_eq!(may_fail(false), Value::from(true));
    }

    #[test]
    fn a_channel_counts_once() {
        let dev = "\t\tchannel 6 (2437 MHz)\n\t\tchannel 100 (5500 MHz)\n\t\tchannel 6 (2437 MHz)";
        assert_eq!(channels_in_use(dev), 2);
        assert_eq!(channels_in_use("\tInterface wlan0"), 0);
    }
}
