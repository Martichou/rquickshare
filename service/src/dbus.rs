//! The D-Bus API, `dev.mandre.rquickshare.Share1`.

use std::path::Path;
use std::sync::Arc;

use rqs_lib::{FasterRoute, RQS};
use zbus::interface;
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedFd;

use crate::browse::{Browsing, Peer};
use crate::receive::{Offer, Receiving};
use crate::send::{self, Content, Sending};

pub struct Service {
    pub browsing: Arc<Browsing>,
    pub receiving: Arc<Receiving>,
    pub sending: Arc<Sending>,
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "dev.mandre.rquickshare.Error")]
pub enum Error {
    #[zbus(error)]
    ZBus(zbus::Error),
    /// Too many transfers are running.
    Busy(String),
    /// No file, or one that can't be read or sent under its name.
    InvalidFiles(String),
    /// Not a web link.
    InvalidUrl(String),
    /// Not an absolute path to a folder.
    InvalidFolder(String),
    /// No device with this id was found by browsing.
    UnknownPeer(String),
    /// No transfer of this client has this id.
    UnknownTransfer(String),
    /// No request with this id waits for an answer.
    UnknownRequest(String),
    Failed(String),
}

/// What the service announces.
#[derive(Debug)]
pub enum Signal {
    IncomingRequest { id: u64, offer: Offer },
    RequestWithdrawn { id: u64 },
    TransferDone { id: u64, paths: Vec<String> },
    UrlsReceived { id: u64, urls: Vec<String> },
    TransferFailed { id: u64, reason: String },
    PeerFound { id: String, peer: Peer },
    PeerLost { id: String },
    SendAccepted { id: u64 },
    SendProgress { id: u64, sent: u64, total: u64 },
    SendDeclined { id: u64 },
    SendDone { id: u64 },
    SendFailed { id: u64, reason: String },
    VisibilityChanged,
}

fn client(header: &Header<'_>) -> String {
    header.sender().map(|s| s.to_string()).unwrap_or_default()
}

impl Service {
    fn start(&self, client: &str, content: Content, receiver: &str) -> Result<u64, Error> {
        let peer = self
            .browsing
            .peer(receiver)
            .ok_or_else(|| Error::UnknownPeer(format!("No device {receiver:?} was found.")))?;
        self.sending
            .send(client, content, receiver, peer.name)
            .ok_or_else(|| Error::Busy("Too many transfers are running.".into()))
    }
}

#[interface(name = "dev.mandre.rquickshare.Share1")]
impl Service {
    /// Sets the name other devices show, empty for the host's. While visible,
    /// it is used from the next time on.
    fn set_name(&self, name: String) {
        RQS::set_device_name(Some(name).filter(|n| !n.is_empty()));
    }

    /// Becomes visible for `seconds`, 0 meaning until `Stop`, and receives
    /// into `folder`. Ends as well when the caller leaves the bus.
    async fn set_visible(
        &self,
        #[zbus(header)] header: Header<'_>,
        seconds: u32,
        folder: String,
    ) -> Result<(), Error> {
        let path = Path::new(&folder);
        if !path.is_absolute() || !path.is_dir() {
            return Err(Error::InvalidFolder(format!("{folder:?} is not a folder.")));
        }
        self.receiving
            .set_visible(&client(&header), seconds, path)
            .await
            .map_err(|e| Error::Failed(e.to_string()))
    }

    /// Stops being visible. Transfers already accepted go on.
    async fn stop(&self) {
        self.receiving.stop().await;
    }

    /// Looks for devices for `seconds`, 120 at most, 0 meaning that the caller
    /// is done. Lasts until the latest end asked for by any caller.
    fn browse(&self, #[zbus(header)] header: Header<'_>, seconds: u32) -> Result<(), Error> {
        self.browsing
            .browse(&client(&header), seconds)
            .map_err(|e| Error::Failed(e.to_string()))
    }

    /// The devices found, as `PeerFound` gives them.
    fn peers(&self) -> Vec<(String, String, String)> {
        let peers = self.browsing.peers().into_iter();
        peers
            .map(|(id, p)| (id, p.name, p.kind.to_owned()))
            .collect()
    }

    /// How a transfer to a device goes: `network`, over that shared with it;
    /// `hotspot`, over a Wi-Fi network that it opens; `leaving-wifi`, the same
    /// if `MayLeaveWifi` is called, else over Bluetooth, which is slow;
    /// `bluetooth`.
    async fn route(&self, receiver: &str) -> Result<&'static str, Error> {
        if self.browsing.peer(receiver).is_none() {
            return Err(Error::UnknownPeer(format!(
                "No device {receiver:?} was found."
            )));
        }
        if !receiver.starts_with(rqs_lib::BLUETOOTH_PREFIX) {
            return Ok("network");
        }
        Ok(match rqs_lib::faster_route().await {
            FasterRoute::Hotspot => "hotspot",
            FasterRoute::LeavingWifi => "leaving-wifi",
            FasterRoute::None => "bluetooth",
        })
    }

    /// Lets the caller's next transfer leave the Wi-Fi network in use, until
    /// it ends.
    fn may_leave_wifi(&self, #[zbus(header)] header: Header<'_>) {
        self.sending.may_leave_wifi(&client(&header));
    }

    /// Sends files, each a name and a file opened for reading, to a device
    /// found by browsing. Returns the transfer's id.
    fn send(
        &self,
        #[zbus(header)] header: Header<'_>,
        files: Vec<(String, OwnedFd)>,
        receiver: &str,
    ) -> Result<u64, Error> {
        let files = files.into_iter().map(|(n, fd)| (n, fd.into())).collect();
        let staged = send::stage(files).map_err(Error::InvalidFiles)?;
        self.start(&client(&header), Content::Files(staged), receiver)
    }

    /// Sends a web link, as `Send` does files.
    fn send_url(
        &self,
        #[zbus(header)] header: Header<'_>,
        url: String,
        receiver: &str,
    ) -> Result<u64, Error> {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(Error::InvalidUrl(format!("{url:?} is not a web link.")));
        }
        self.start(&client(&header), Content::Url(url), receiver)
    }

    /// Cancels a transfer of the caller, which ends with `SendFailed`.
    fn cancel(&self, #[zbus(header)] header: Header<'_>, id: u64) -> Result<(), Error> {
        if self.sending.cancel(id, &client(&header)) {
            Ok(())
        } else {
            Err(Error::UnknownTransfer(format!("No transfer {id} runs.")))
        }
    }

    /// How a request's transfer comes if accepted, as `Route`: `network`;
    /// `hotspot`, over a Wi-Fi network opened here beside the one in use, if
    /// the sender takes it; `bluetooth`. A card has few channels: a program
    /// that uses one more can free it before it accepts a `hotspot`.
    async fn request_route(&self, id: u64) -> Result<&'static str, Error> {
        match self.receiving.over_bluetooth(id) {
            None => Err(Error::UnknownRequest(format!("No request {id} waits."))),
            Some((false, _)) => Ok("network"),
            Some((true, size)) if rqs_lib::hosts_for(size).await => Ok("hotspot"),
            Some(_) => Ok("bluetooth"),
        }
    }

    /// Accepts or declines a request. It is declined by itself after 30 s.
    fn answer(&self, id: u64, accept: bool) -> Result<(), Error> {
        if self.receiving.answer(id, accept) {
            Ok(())
        } else {
            Err(Error::UnknownRequest(format!("No request {id} waits.")))
        }
    }

    /// A device wants to send `files` (name, and size in bytes, 0 if unknown)
    /// or `urls`. A text comes as a file. `kind` is `phone`, `tablet`,
    /// `computer` or empty. Every string is the sender's: escape it. `pin` is
    /// what the sender shows too.
    #[zbus(signal)]
    async fn incoming_request(
        emitter: &SignalEmitter<'_>,
        id: u64,
        sender: &str,
        kind: &str,
        files: Vec<(String, u64)>,
        urls: Vec<String>,
        pin: &str,
    ) -> zbus::Result<()>;

    /// The request ended before an answer.
    #[zbus(signal)]
    async fn request_withdrawn(emitter: &SignalEmitter<'_>, id: u64) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn transfer_done(
        emitter: &SignalEmitter<'_>,
        id: u64,
        paths: Vec<String>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn urls_received(
        emitter: &SignalEmitter<'_>,
        id: u64,
        urls: Vec<String>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn transfer_failed(
        emitter: &SignalEmitter<'_>,
        id: u64,
        reason: &str,
    ) -> zbus::Result<()>;

    /// Sent again if the name or the kind changes.
    #[zbus(signal)]
    async fn peer_found(
        emitter: &SignalEmitter<'_>,
        id: &str,
        name: &str,
        kind: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn peer_lost(emitter: &SignalEmitter<'_>, id: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn send_accepted(emitter: &SignalEmitter<'_>, id: u64) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn send_progress(
        emitter: &SignalEmitter<'_>,
        id: u64,
        sent: u64,
        total: u64,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn send_declined(emitter: &SignalEmitter<'_>, id: u64) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn send_done(emitter: &SignalEmitter<'_>, id: u64) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn send_failed(emitter: &SignalEmitter<'_>, id: u64, reason: &str) -> zbus::Result<()>;

    #[zbus(property)]
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    #[zbus(property)]
    fn visible(&self) -> bool {
        self.receiving.until().is_some()
    }

    /// When visibility ends, in seconds since the epoch. 0 when not visible,
    /// or until `Stop`.
    #[zbus(property)]
    fn visible_until(&self) -> u64 {
        self.receiving.until().unwrap_or(0)
    }
}

pub async fn emit(to: &SignalEmitter<'_>, signal: Signal) -> zbus::Result<()> {
    match signal {
        Signal::IncomingRequest { id, offer: o } => {
            Service::incoming_request(to, id, &o.sender, o.kind, o.files, o.urls, &o.pin).await
        }
        Signal::RequestWithdrawn { id } => Service::request_withdrawn(to, id).await,
        Signal::TransferDone { id, paths } => Service::transfer_done(to, id, paths).await,
        Signal::UrlsReceived { id, urls } => Service::urls_received(to, id, urls).await,
        Signal::TransferFailed { id, reason } => Service::transfer_failed(to, id, &reason).await,
        Signal::PeerFound { id, peer } => Service::peer_found(to, &id, &peer.name, peer.kind).await,
        Signal::PeerLost { id } => Service::peer_lost(to, &id).await,
        Signal::SendAccepted { id } => Service::send_accepted(to, id).await,
        Signal::SendProgress { id, sent, total } => {
            Service::send_progress(to, id, sent, total).await
        }
        Signal::SendDeclined { id } => Service::send_declined(to, id).await,
        Signal::SendDone { id } => Service::send_done(to, id).await,
        Signal::SendFailed { id, reason } => Service::send_failed(to, id, &reason).await,
        Signal::VisibilityChanged => {
            let server = to.connection().object_server();
            let service = server.interface::<_, Service>(crate::OBJECT_PATH).await?;
            let service = service.get().await;
            service.visible_changed(to).await?;
            service.visible_until_changed(to).await
        }
    }
}
