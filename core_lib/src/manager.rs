use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::Sender;
use tokio::sync::mpsc::Receiver;
use tokio_util::sync::CancellationToken;
use ts_rs::TS;

use crate::channel::{ChannelDirection, ChannelMessage, TransferType};
use crate::errors::AppError;
use crate::hdl::{InboundRequest, OutboundPayload, OutboundRequest, Socket, State};
use crate::utils::RemoteDeviceInfo;

const INNER_NAME: &str = "TcpServer";

/// How long a sender may stay silent.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a device has to accept the connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct SendInfo {
    pub id: String,
    pub name: String,
    pub addr: String,
    pub ob: OutboundPayload,
}

pub struct TcpServer {
    endpoint_id: [u8; 4],
    tcp_listener: TcpListener,
    sender: Sender<ChannelMessage>,
    connect_receiver: Receiver<SendInfo>,
}

impl TcpServer {
    pub fn new(
        endpoint_id: [u8; 4],
        tcp_listener: TcpListener,
        sender: Sender<ChannelMessage>,
        connect_receiver: Receiver<SendInfo>,
    ) -> Result<Self, anyhow::Error> {
        Ok(Self {
            endpoint_id,
            tcp_listener,
            sender,
            connect_receiver,
        })
    }

    pub async fn run(&mut self, ctk: CancellationToken) -> Result<(), anyhow::Error> {
        info!("{INNER_NAME}: service starting");

        loop {
            let cctk = ctk.clone();

            tokio::select! {
                _ = ctk.cancelled() => {
                    info!("{INNER_NAME}: tracker cancelled, breaking");
                    break;
                }
                Some(i) = self.connect_receiver.recv() => {
                    info!("{INNER_NAME}: connect_receiver: got {:?}", i);
                    // In a task of its own: a transfer must not hold back the
                    // others, nor what is being received.
                    let (endpoint_id, sender) = (self.endpoint_id, self.sender.clone());
                    tokio::spawn(async move {
                        let id = i.id.clone();
                        if let Err(e) = Self::connect(endpoint_id, sender.clone(), cctk, i).await {
                            error!("{INNER_NAME}: error sending: {e}");
                            // Nothing else says that the transfer is over.
                            let _ = sender.send(ChannelMessage {
                                id,
                                direction: ChannelDirection::LibToFront,
                                rtype: Some(TransferType::Outbound),
                                state: Some(State::Disconnected),
                                ..Default::default()
                            });
                        }
                    });
                }
                r = self.tcp_listener.accept() => {
                    match r {
                        Ok((socket, remote_addr)) => {
                            trace!("{INNER_NAME}: new client: {remote_addr}");
                            let esender = self.sender.clone();
                            let csender = self.sender.clone();

                            tokio::spawn(async move {
                                let mut ir = InboundRequest::new(socket.into(), remote_addr.to_string(), csender);

                                loop {
                                    // A device that went away without a word would
                                    // otherwise be waited for forever. While the user
                                    // is asked, the sender decides how long it waits.
                                    let handled = if ir.state.state == State::WaitingForUserConsent {
                                        ir.handle().await
                                    } else {
                                        tokio::time::timeout(IDLE_TIMEOUT, ir.handle())
                                            .await
                                            .unwrap_or_else(|e| Err(e.into()))
                                    };
                                    match handled {
                                        Ok(_) => {},
                                        Err(e) => match e.downcast_ref() {
                                            Some(AppError::NotAnError) => break,
                                            None => {
                                                if ir.state.state == State::Initial {
                                                    break;
                                                }

                                                if ir.state.state != State::Finished {
                                                    let _ = esender.send(ChannelMessage {
                                                        id: remote_addr.to_string(),
                                                        direction: ChannelDirection::LibToFront,
                                                        rtype: Some(TransferType::Inbound),
                                                        state: Some(State::Disconnected),
                                                        ..Default::default()
                                                    });
                                                }
                                                error!("{INNER_NAME}: error while handling client: {e} ({:?})", ir.state.state);
                                                break;
                                            }
                                        },
                                    }
                                }
                                ir.remove_incomplete_files();
                            });
                        },
                        Err(err) => {
                            error!("{INNER_NAME}: error accepting: {}", err);
                            break;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// `addr` is as discovery gave it: `ip:port`, or `bt:` and an address.
    async fn open(addr: &str) -> Result<Socket, anyhow::Error> {
        #[cfg(all(feature = "experimental", target_os = "linux"))]
        if let Some(address) = addr.strip_prefix(crate::hdl::PREFIX) {
            return Ok(Socket::Bluetooth(
                crate::hdl::BluetoothSocket::connect(address).await?,
            ));
        }
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await??;
        Ok(stream.into())
    }

    /// Sends `si`, and returns once the transfer is over. Its progress and its
    /// outcome go to `sender`, but for a failure, which is returned. It needs no
    /// running server.
    pub async fn connect(
        endpoint_id: [u8; 4],
        sender: Sender<ChannelMessage>,
        ctk: CancellationToken,
        si: SendInfo,
    ) -> Result<(), anyhow::Error> {
        debug!("{INNER_NAME}: Connecting to: {}", si.addr);
        let socket = Self::open(&si.addr).await?;

        let mut or = OutboundRequest::new(
            endpoint_id,
            socket,
            si.id,
            sender,
            si.ob,
            RemoteDeviceInfo {
                device_type: crate::DeviceType::Unknown,
                name: si.name,
            },
        );

        // Send connection request
        or.send_connection_request().await?;
        // Send UKEY init
        or.send_ukey2_client_init().await?;

        loop {
            tokio::select! {
                _ = ctk.cancelled() => {
                    info!("{INNER_NAME}: tracker cancelled, breaking");
                    break;
                },
                r = or.handle() => {
                    if let Err(e) = r {
                        match e.downcast_ref() {
                            Some(AppError::NotAnError) => break,
                            None => {
                                if matches!(
                                    or.state.state,
                                    State::Finished | State::Cancelled | State::Rejected
                                ) {
                                    debug!("{INNER_NAME}: closed after {:?}: {e}", or.state.state);
                                    break;
                                }
                                return Err(e);
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }
}
