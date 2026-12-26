//! Quick Share over D-Bus.
//!
//! Serves `dev.mandre.rquickshare.Service` on the session bus, for programs
//! that have an interface of their own. Nothing listens on the network until
//! a client asks to be visible.

#[macro_use]
extern crate log;

mod browse;
mod dbus;
mod receive;
mod send;

use std::sync::Arc;

use futures_util::StreamExt;
use tokio::signal::unix::{signal, SignalKind};
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};

use crate::browse::Browsing;
use crate::receive::Receiving;
use crate::send::Sending;

const BUS_NAME: &str = "dev.mandre.rquickshare.Service";
const OBJECT_PATH: &str = "/dev/mandre/rquickshare/Service";

#[tokio::main]
async fn main() -> Result<(), anyhow::Error> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info,rqs_lib=warn,mdns_sd=error,bluez_async=error".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .without_time()
        .init();

    let connection = zbus::Connection::session().await?;
    let (signals, mut to_emit) = tokio::sync::mpsc::unbounded_channel();
    let browsing = Browsing::new(signals.clone());
    let receiving = Receiving::new(signals.clone());
    let sending = Sending::new(signals);
    connection
        .object_server()
        .at(
            OBJECT_PATH,
            dbus::Service {
                browsing: browsing.clone(),
                receiving: receiving.clone(),
                sending: sending.clone(),
            },
        )
        .await?;
    let reply = connection
        .request_name_with_flags(BUS_NAME, RequestNameFlags::DoNotQueue.into())
        .await?;
    if reply != RequestNameReply::PrimaryOwner {
        return Err(anyhow::anyhow!("{BUS_NAME} is already running"));
    }

    let emitter = connection
        .object_server()
        .interface::<_, dbus::Service>(OBJECT_PATH)
        .await?;
    tokio::spawn(async move {
        while let Some(signal) = to_emit.recv().await {
            if let Err(e) = dbus::emit(emitter.signal_emitter(), signal).await {
                warn!("cannot emit a signal: {e}");
            }
        }
    });

    // What a client asked for ends when it leaves the bus, even if it crashed.
    let mut left = DBusProxy::new(&connection)
        .await?
        .receive_name_owner_changed()
        .await?;
    let clients = (browsing.clone(), receiving.clone(), sending.clone());
    let bus_gone = async move {
        while let Some(change) = left.next().await {
            let Ok(args) = change.args() else { continue };
            if args.new_owner().is_none() {
                let (browsing, receiving, sending) = &clients;
                browsing.leave(args.name());
                sending.leave(args.name());
                Arc::clone(receiving).leave(args.name()).await;
            }
        }
    };
    info!("serving {BUS_NAME}");

    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
        // Nobody could stop being visible any more.
        () = bus_gone => warn!("the session bus went away"),
    }
    sending.cancel_all();
    receiving.stop().await;
    Ok(())
}
