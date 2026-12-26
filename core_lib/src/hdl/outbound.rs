use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;
#[cfg(all(feature = "experimental", target_os = "linux"))]
use std::time::Instant;

use anyhow::anyhow;
use bytes::Bytes;
use futures::FutureExt;
use hmac::{Hmac, Mac};
use p256::ecdh::diffie_hellman;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use prost::Message;
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::broadcast::{Receiver, Sender};
use ts_rs::TS;

#[cfg(all(feature = "experimental", target_os = "linux"))]
use super::host::{Host, Hosting};
use super::info::{InternalFileInfo, TransferMetadata};
use super::plain::skip_plain_frame;
use super::socket::write_frame;
#[cfg(all(feature = "experimental", target_os = "linux"))]
use super::upgrade::{event, event_of, negotiation, read_frame, say_goodbye};
use super::{InnerState, Socket, State, TextPayloadInfo};
use crate::channel::{ChannelAction, ChannelDirection, ChannelMessage};
use crate::location_nearby_connections::bandwidth_upgrade_negotiation_frame::upgrade_path_info::Medium;
#[cfg(all(feature = "experimental", target_os = "linux"))]
use crate::location_nearby_connections::bandwidth_upgrade_negotiation_frame::{
    ClientIntroduction, EventType, UpgradePathInfo,
};
use crate::location_nearby_connections::connection_response_frame::ResponseStatus;
use crate::location_nearby_connections::payload_transfer_frame::{
    payload_header, PacketType, PayloadChunk, PayloadHeader,
};
#[cfg(all(feature = "experimental", target_os = "linux"))]
use crate::location_nearby_connections::BandwidthUpgradeNegotiationFrame;
use crate::location_nearby_connections::{
    KeepAliveFrame, MediumMetadata, OfflineFrame, PayloadTransferFrame,
};
use crate::securegcm::ukey2_alert::AlertType;
use crate::securegcm::ukey2_client_init::CipherCommitment;
use crate::securegcm::{
    ukey2_message, DeviceToDeviceMessage, GcmMetadata, Type, Ukey2Alert, Ukey2ClientFinished,
    Ukey2ClientInit, Ukey2HandshakeCipher, Ukey2Message, Ukey2ServerInit,
};
use crate::securemessage::{
    EcP256PublicKey, EncScheme, GenericPublicKey, Header, HeaderAndBody, PublicKeyType,
    SecureMessage, SigScheme,
};
use crate::sharing_nearby::{
    file_metadata, paired_key_result_frame, text_metadata, FileMetadata, IntroductionFrame,
    TextMetadata,
};
use crate::utils::{
    aes_decrypt, aes_encrypt, decode_public_key, encode_point, gen_ecdsa_keypair, gen_random,
    hkdf_extract_expand, stream_read_exact, to_four_digit_string, DeviceType, RemoteDeviceInfo,
};
use crate::{device_name, location_nearby_connections, sharing_nearby};

type HmacSha256 = Hmac<Sha256>;

const SANE_FRAME_LENGTH: i32 = 5 * 1024 * 1024;
/// Each step of moving to another medium.
#[cfg(all(feature = "experimental", target_os = "linux"))]
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(10);
const SANITY_DURATION: Duration = Duration::from_micros(10);

#[derive(Debug, Deserialize, Serialize, TS)]
#[ts(export)]
pub enum OutboundPayload {
    Files(Vec<String>),
    /// A web link, which opens in the receiver's browser.
    Url(String),
}

#[derive(Debug)]
pub struct OutboundRequest {
    endpoint_id: [u8; 4],
    socket: Socket,
    pub state: InnerState,
    sender: Sender<ChannelMessage>,
    receiver: Receiver<ChannelMessage>,
    payload: OutboundPayload,
    /// Whether the receiver may offer its own Wi-Fi network.
    can_upgrade: bool,
    /// Whether the network in use may be left for it.
    #[cfg_attr(not(feature = "experimental"), allow(dead_code))]
    leave_wifi: bool,
    deferred: VecDeque<OfflineFrame>,
    /// On the receiver's own Wi-Fi network, if it said so there when it offered
    /// it, over the encrypted connection: frames aren't encrypted by themselves
    /// any more. The network is, with a password for this transfer.
    plain: bool,
    /// The receiver's Wi-Fi network, once the connection is there.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    hotspot: Option<super::hotspot::Hotspot>,
    /// Or the one opened here: what happens there, and then the network.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    hosting: Option<tokio::sync::mpsc::Receiver<Hosting>>,
    /// Whether the receiver has offered its own.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    offered: bool,
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    host: Option<Host>,
}

/// How long the receiver has to offer its Wi-Fi network, before one is opened
/// here.
#[cfg(all(feature = "experimental", target_os = "linux"))]
const OFFER_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether the receiver takes its consent back.
fn is_cancel(offline: &OfflineFrame) -> bool {
    let transfer = offline
        .v1
        .as_ref()
        .and_then(|v1| v1.payload_transfer.as_ref());
    let Some(transfer) = transfer else {
        return false;
    };
    let bytes = transfer
        .payload_header
        .as_ref()
        .is_some_and(|header| header.r#type() == payload_header::PayloadType::Bytes);
    let body = transfer.payload_chunk.as_ref().map(|chunk| chunk.body());
    bytes
        && body
            .and_then(|body| sharing_nearby::Frame::decode(body).ok())
            .and_then(|frame| frame.v1)
            .is_some_and(|v1| v1.r#type() == sharing_nearby::v1_frame::FrameType::Cancel)
}

impl OutboundRequest {
    pub fn new(
        endpoint_id: [u8; 4],
        socket: Socket,
        id: String,
        sender: Sender<ChannelMessage>,
        payload: OutboundPayload,
        rdi: RemoteDeviceInfo,
        can_upgrade: bool,
        leave_wifi: bool,
    ) -> Self {
        let receiver = sender.subscribe();
        let files = match &payload {
            OutboundPayload::Files(files) => Some(files.to_owned()),
            OutboundPayload::Url(_) => None,
        };

        Self {
            endpoint_id,
            socket,
            state: InnerState {
                id,
                server_seq: 0,
                client_seq: 0,
                state: State::Initial,
                encryption_done: true,
                transfer_metadata: Some(TransferMetadata {
                    id: String::from(""),
                    source: Some(rdi),
                    files,
                    ..Default::default()
                }),
                ..Default::default()
            },
            sender,
            receiver,
            payload,
            can_upgrade,
            leave_wifi,
            deferred: VecDeque::new(),
            plain: false,
            #[cfg(all(feature = "experimental", target_os = "linux"))]
            hotspot: None,
            #[cfg(all(feature = "experimental", target_os = "linux"))]
            hosting: None,
            #[cfg(all(feature = "experimental", target_os = "linux"))]
            offered: false,
            #[cfg(all(feature = "experimental", target_os = "linux"))]
            host: None,
        }
    }

    pub async fn handle(&mut self) -> Result<(), anyhow::Error> {
        // Buffer for the 4-byte length
        let mut length_buf = [0u8; 4];
        let mut waiting = [0u8; 1];

        tokio::select! {
            i = self.receiver.recv() => {
                match i {
                    Ok(channel_msg) => {
                        if channel_msg.direction == ChannelDirection::LibToFront {
                            return Ok(());
                        }

                        if channel_msg.id != self.state.id {
                            return Ok(());
                        }

                        debug!("outbound: got: {:?}", channel_msg);
                        match channel_msg.action {
                            Some(ChannelAction::CancelTransfer) => {
                                self.update_state(
                                    |e| {
                                        e.state = State::Cancelled;
                                    },
                                    true,
                                ).await;
                                self.disconnection().await?;
                                return Err(anyhow!(crate::errors::AppError::NotAnError));
                            },
                            None => {
                                trace!("inbound: nothing to do")
                            },
                            _ => {}
                        }
                    }
                    Err(e) => {
                        error!("inbound: channel error: {}", e);
                    }
                }
            },
            // Only waits here: a read dropped halfway, when a message comes on
            // the channel, would lose the bytes it had already taken.
            r = self.socket.peek(&mut waiting) => {
                r?;
                stream_read_exact(&mut self.socket, &mut length_buf).await?;

                self._handle(length_buf).await?
            }
        }

        Ok(())
    }

    pub async fn _handle(&mut self, length_buf: [u8; 4]) -> Result<(), anyhow::Error> {
        let msg_length = u32::from_be_bytes(length_buf) as usize;
        // Ensure the message length is not unreasonably big to avoid allocation attacks
        if msg_length > SANE_FRAME_LENGTH as usize {
            error!("Message length too big");
            return Err(anyhow!("value"));
        }

        // Allocate buffer for the actual message and read it
        let mut frame_data = vec![0u8; msg_length];
        stream_read_exact(&mut self.socket, &mut frame_data).await?;

        let current_state = &self.state;
        // Now determine what will be the request type based on current state
        match current_state.state {
            State::SentUkeyClientInit => {
                debug!("Handling State::SentUkeyClientInit frame");
                let msg = Ukey2Message::decode(&*frame_data)?;
                self.update_state(
                    |e| {
                        e.server_init_data = Some(frame_data);
                    },
                    false,
                )
                .await;
                self.process_ukey2_server_init(&msg).await?;

                // Advance current state
                self.update_state(
                    |e: &mut InnerState| {
                        e.state = State::SentUkeyClientFinish;
                        e.encryption_done = true;
                    },
                    false,
                )
                .await;
            }
            State::SentUkeyClientFinish => {
                debug!("Handling State::SentUkeyClientFinish frame");
                let frame = location_nearby_connections::OfflineFrame::decode(&*frame_data)?;
                self.process_connection_response(&frame).await?;

                // Advance current state
                self.update_state(
                    |e: &mut InnerState| {
                        e.state = State::SentPairedKeyEncryption;
                        e.server_init_data = Some(frame_data);
                        e.encryption_done = true;
                    },
                    false,
                )
                .await;
            }
            _ => {
                debug!("Handling SecureMessage frame");
                if let Some(offline) = self.plain_frame(&frame_data) {
                    return self.process_offline_frame(offline).await;
                }
                match SecureMessage::decode(&*frame_data) {
                    Ok(smsg) => self.decrypt_and_process_secure_message(&smsg).await?,
                    Err(e) => skip_plain_frame(&frame_data, e)?,
                }
            }
        }

        Ok(())
    }

    pub async fn send_connection_request(&mut self) -> Result<(), anyhow::Error> {
        let device_name = device_name();
        let mut mediums = vec![if self.socket.is_bluetooth() {
            Medium::Bluetooth.into()
        } else {
            Medium::WifiLan.into()
        }];
        let mut medium_metadata = None;
        if self.can_upgrade {
            mediums.push(Medium::WifiHotspot.into());
            medium_metadata = Some(MediumMetadata {
                supports_5_ghz: Some(true),
                ..Default::default()
            });
        }
        let request = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::ConnectionRequest.into(),
                ),
                connection_request: Some(location_nearby_connections::ConnectionRequestFrame {
                    endpoint_id: Some(String::from_utf8_lossy(&self.endpoint_id).to_string()),
                    endpoint_name: Some(device_name.clone().into()),
                    endpoint_info: Some(
                        RemoteDeviceInfo {
                            name: device_name,
                            device_type: DeviceType::Laptop,
                        }
                        .serialize(),
                    ),
                    mediums,
                    medium_metadata,
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };

        self.send_frame(request.encode_to_vec()).await?;

        Ok(())
    }

    pub async fn send_ukey2_client_init(&mut self) -> Result<(), anyhow::Error> {
        let (secret_key, public_key) = gen_ecdsa_keypair();

        let encoded_point = public_key.to_encoded_point(false);
        let x = encoded_point.x().unwrap();
        let y = encoded_point.y().unwrap();

        let pkey = GenericPublicKey {
            r#type: PublicKeyType::EcP256.into(),
            ec_p256_public_key: Some(EcP256PublicKey {
                x: encode_point(Bytes::from(x.to_vec()))?,
                y: encode_point(Bytes::from(y.to_vec()))?,
            }),
            ..Default::default()
        };

        let finish_frame = Ukey2Message {
            message_type: Some(ukey2_message::Type::ClientFinish.into()),
            message_data: Some(
                Ukey2ClientFinished {
                    public_key: Some(pkey.encode_to_vec()),
                }
                .encode_to_vec(),
            ),
        };

        let sha512 = Sha512::digest(finish_frame.encode_to_vec());
        let frame = Ukey2Message {
            message_type: Some(ukey2_message::Type::ClientInit.into()),
            message_data: Some(
                Ukey2ClientInit {
                    version: Some(1),
                    random: Some(gen_random(32)),
                    next_protocol: Some(String::from("AES_256_CBC-HMAC_SHA256")),
                    cipher_commitments: vec![CipherCommitment {
                        handshake_cipher: Some(Ukey2HandshakeCipher::P256Sha512.into()),
                        commitment: Some(sha512.to_vec()),
                    }],
                }
                .encode_to_vec(),
            ),
        };

        self.send_frame(frame.encode_to_vec()).await?;

        self.update_state(
            |e| {
                e.state = State::SentUkeyClientInit;
                e.private_key = Some(secret_key);
                e.public_key = Some(public_key);
                e.client_init_msg_data = Some(frame.encode_to_vec());
                e.ukey_client_finish_msg_data = Some(finish_frame.encode_to_vec());
            },
            false,
        )
        .await;

        Ok(())
    }

    async fn process_ukey2_server_init(&mut self, msg: &Ukey2Message) -> Result<(), anyhow::Error> {
        if msg.message_type() != ukey2_message::Type::ServerInit {
            self.send_ukey2_alert(AlertType::BadMessageType).await?;
            return Err(anyhow!(
                "UKey2: message_type({:?}) != ServerInit",
                msg.message_type
            ));
        }

        let server_init = match Ukey2ServerInit::decode(msg.message_data()) {
            Ok(uk2si) => uk2si,
            Err(e) => {
                return Err(anyhow!("UKey2: Ukey2ClientFinished::decode: {}", e));
            }
        };

        if server_init.version() != 1 {
            self.send_ukey2_alert(AlertType::BadVersion).await?;
            return Err(anyhow!("UKey2: server_init.version != 1"));
        }

        if server_init.random().len() != 32 {
            self.send_ukey2_alert(AlertType::BadRandom).await?;
            return Err(anyhow!("UKey2: server_init.random.len != 32"));
        }

        if server_init.handshake_cipher() != Ukey2HandshakeCipher::P256Sha512 {
            self.send_ukey2_alert(AlertType::BadHandshakeCipher).await?;
            return Err(anyhow!("UKey2: handshake_cipher != P256Sha512"));
        }

        let server_public_key = match GenericPublicKey::decode(server_init.public_key()) {
            Ok(spk) => spk,
            Err(e) => {
                return Err(anyhow!("UKey2: GenericPublicKey::decode: {}", e));
            }
        };

        self.finalize_key_exchange(server_public_key).await?;
        self.send_frame(self.state.ukey_client_finish_msg_data.clone().unwrap())
            .await?;

        let frame = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::ConnectionResponse.into(),
                ),
                connection_response: Some(location_nearby_connections::ConnectionResponseFrame {
					response: Some(location_nearby_connections::connection_response_frame::ResponseStatus::Accept.into()),
					os_info: Some(location_nearby_connections::OsInfo {
						r#type: Some(location_nearby_connections::os_info::OsType::Linux.into())
					}),
					..Default::default()
				}),
                ..Default::default()
            }),
        };

        self.send_frame(frame.encode_to_vec()).await?;

        Ok(())
    }

    async fn process_connection_response(
        &mut self,
        frame: &location_nearby_connections::OfflineFrame,
    ) -> Result<(), anyhow::Error> {
        let v1_frame = frame
            .v1
            .as_ref()
            .ok_or_else(|| anyhow!("Missing required fields"))?;

        if v1_frame.r#type() != location_nearby_connections::v1_frame::FrameType::ConnectionResponse
        {
            return Err(anyhow!(format!(
                "Unexpected frame type: {:?}",
                v1_frame.r#type()
            )));
        }

        if v1_frame.connection_response.is_none() {
            return Err(anyhow!(format!("Unexpected None connection_response",)));
        }

        if v1_frame.connection_response.as_ref().unwrap().response() != ResponseStatus::Accept {
            return Err(anyhow!(format!("Connection rejected by third party",)));
        }

        let paired_encryption = sharing_nearby::Frame {
            version: Some(sharing_nearby::frame::Version::V1.into()),
            v1: Some(sharing_nearby::V1Frame {
                r#type: Some(sharing_nearby::v1_frame::FrameType::PairedKeyEncryption.into()),
                paired_key_encryption: Some(sharing_nearby::PairedKeyEncryptionFrame {
                    secret_id_hash: Some(gen_random(6)),
                    signed_data: Some(gen_random(72)),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };

        self.send_encrypted_frame(&paired_encryption).await?;

        Ok(())
    }

    async fn decrypt_and_process_secure_message(
        &mut self,
        smsg: &SecureMessage,
    ) -> Result<(), anyhow::Error> {
        let offline = self.decrypt(smsg).await?;
        self.process_offline_frame(offline).await?;
        // Those that came while the connection moved to another medium.
        while let Some(offline) = self.deferred.pop_front() {
            self.process_offline_frame(offline).await?;
        }

        Ok(())
    }

    async fn decrypt(&mut self, smsg: &SecureMessage) -> Result<OfflineFrame, anyhow::Error> {
        let mut hmac = HmacSha256::new_from_slice(self.state.recv_hmac_key.as_ref().unwrap())?;
        hmac.update(&smsg.header_and_body);
        if !hmac
            .finalize()
            .into_bytes()
            .as_slice()
            .eq(smsg.signature.as_slice())
        {
            return Err(anyhow!("hmac!=signature"));
        }

        let header_and_body = HeaderAndBody::decode(&*smsg.header_and_body)?;

        let msg_data = header_and_body.body;
        let key = self.state.decrypt_key.as_ref().unwrap();

        let decrypted = aes_decrypt(key, header_and_body.header.iv(), msg_data)?;

        let d2d_msg = DeviceToDeviceMessage::decode(&*decrypted)?;

        let seq = self.get_client_seq_inc().await;
        if d2d_msg.sequence_number() != seq {
            return Err(anyhow!(
                "Error d2d_msg.sequence_number invalid ({} vs {})",
                d2d_msg.sequence_number(),
                seq
            ));
        }

        Ok(OfflineFrame::decode(d2d_msg.message())?)
    }

    async fn process_offline_frame(&mut self, offline: OfflineFrame) -> Result<(), anyhow::Error> {
        let v1_frame = offline
            .v1
            .as_ref()
            .ok_or_else(|| anyhow!("Missing required fields"))?;
        match v1_frame.r#type() {
            location_nearby_connections::v1_frame::FrameType::PayloadTransfer => {
                trace!("Received FrameType::PayloadTransfer");
                let payload_transfer = v1_frame
                    .payload_transfer
                    .as_ref()
                    .ok_or_else(|| anyhow!("Missing required fields"))?;

                let header = payload_transfer
                    .payload_header
                    .as_ref()
                    .ok_or_else(|| anyhow!("Missing required fields"))?;
                let chunk = payload_transfer
                    .payload_chunk
                    .as_ref()
                    .ok_or_else(|| anyhow!("Missing required fields"))?;

                match header.r#type() {
                    payload_header::PayloadType::Bytes => {
                        info!("Processing PayloadType::Bytes");
                        let payload_id = header.id();

                        if header.total_size() > SANE_FRAME_LENGTH.into() {
                            self.state.payload_buffers.remove(&payload_id);
                            return Err(anyhow!(
                                "Payload too large: {} bytes",
                                header.total_size()
                            ));
                        }

                        self.state
                            .payload_buffers
                            .entry(payload_id)
                            .or_insert_with(|| Vec::with_capacity(header.total_size() as usize));

                        // Get the current length of the buffer, if it exists, without holding a mutable borrow.
                        let buffer_len = self.state.payload_buffers.get(&payload_id).unwrap().len();
                        if chunk.offset() != buffer_len as i64 {
                            self.state.payload_buffers.remove(&payload_id);
                            return Err(anyhow!(
                                "Unexpected chunk offset: {}, expected: {}",
                                chunk.offset(),
                                buffer_len
                            ));
                        }

                        let buffer = self.state.payload_buffers.get_mut(&payload_id).unwrap();
                        if let Some(body) = &chunk.body {
                            buffer.extend(body);
                        }

                        if (chunk.flags() & 1) == 1 {
                            debug!("Chunk flags & 1 == 1 ?? End of data ??");

                            let innner_frame = sharing_nearby::Frame::decode(buffer.as_slice())?;
                            self.process_transfer_setup(&innner_frame).await?;
                        }
                    }
                    payload_header::PayloadType::File => {
                        error!("Unhandled PayloadType::File: {:?}", header.r#type())
                    }
                    payload_header::PayloadType::Stream => {
                        error!("Unhandled PayloadType::Stream: {:?}", header.r#type())
                    }
                    payload_header::PayloadType::UnknownPayloadType => {
                        error!(
                            "Invalid PayloadType::UnknownPayloadType: {:?}",
                            header.r#type()
                        )
                    }
                }
            }
            location_nearby_connections::v1_frame::FrameType::KeepAlive => {
                trace!("Sending keepalive");
                self.send_keepalive(true).await?;
            }
            #[cfg(all(feature = "experimental", target_os = "linux"))]
            location_nearby_connections::v1_frame::FrameType::BandwidthUpgradeNegotiation => {
                let info = v1_frame
                    .bandwidth_upgrade_negotiation
                    .as_ref()
                    .filter(|n| n.event_type() == EventType::UpgradePathAvailable)
                    .and_then(|n| n.upgrade_path_info.clone());
                debug!("Negotiation: {:?}", event_of(&offline));
                match (info, event_of(&offline)) {
                    (Some(info), _) => {
                        // Instead of the one opened here, if any: both would be
                        // in each other's way.
                        self.hosting = None;
                        self.offered = true;
                        self.upgrade(info).await?;
                    }
                    (_, Some(EventType::UpgradeFailure)) => {
                        info!("Staying on this connection: the receiver could not join");
                        // Closes the network.
                        self.hosting = None;
                    }
                    _ => {}
                }
            }
            _ => {
                // Never its content: it may hold the password of a network.
                debug!("Unhandled frame of type {:?}", v1_frame.r#type);
            }
        }

        Ok(())
    }

    /// A frame that isn't encrypted, where that is how it goes. Not to move
    /// anywhere else: only an encrypted one may say that.
    fn plain_frame(&self, data: &[u8]) -> Option<OfflineFrame> {
        use location_nearby_connections::v1_frame::FrameType;

        let offline = OfflineFrame::decode(data).ok().filter(|_| self.plain)?;
        let kind = offline.v1.as_ref()?.r#type();
        (kind != FrameType::BandwidthUpgradeNegotiation && kind != FrameType::Disconnection)
            .then_some(offline)
    }

    /// Handles what came while a file is sent. False once the receiver has
    /// cancelled.
    async fn hear(&mut self) -> Result<bool, anyhow::Error> {
        let mut waiting = [0u8; 1];
        while let Some(ready) = self.socket.peek(&mut waiting).now_or_never() {
            ready?;
            let mut length = [0u8; 4];
            stream_read_exact(&mut self.socket, &mut length).await?;
            let length = u32::from_be_bytes(length);
            if length > SANE_FRAME_LENGTH as u32 {
                return Err(anyhow!("Message length too big"));
            }
            let mut data = vec![0u8; length as usize];
            stream_read_exact(&mut self.socket, &mut data).await?;
            let offline = match self.plain_frame(&data) {
                Some(offline) => offline,
                None => match SecureMessage::decode(&*data) {
                    Ok(smsg) => self.decrypt(&smsg).await?,
                    Err(e) => {
                        skip_plain_frame(&data, e)?;
                        continue;
                    }
                },
            };
            if is_cancel(&offline) {
                return Ok(false);
            }
            let kind = offline.v1.as_ref().map(|v1| v1.r#type());
            if kind == Some(location_nearby_connections::v1_frame::FrameType::PayloadTransfer) {
                // For after the files.
                self.deferred.push_back(offline);
            } else {
                Box::pin(self.process_offline_frame(offline)).await?;
            }
        }
        Ok(true)
    }

    /// Opens a Wi-Fi network for a transfer that is still on Bluetooth.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    async fn start_hosting(&mut self) {
        let left = self.state.transferred_files.values();
        let left: i64 = left.map(|f| f.total_size - f.bytes_transferred).sum();
        if (left as u64) < super::host::WORTH_IT || !super::host::available().await {
            return;
        }
        info!("The receiver offers no Wi-Fi network: opening one");
        let (sender, events) = tokio::sync::mpsc::channel(2);
        self.hosting = Some(events);
        // Which of its media the receiver has isn't known, nor its id here.
        tokio::spawn(super::host::host(Medium::WifiDirect, None, sender));
    }

    #[cfg(all(feature = "experimental", target_os = "linux"))]
    async fn on_hosting(&mut self) -> Result<(), anyhow::Error> {
        let Some(events) = self.hosting.as_mut() else {
            return Ok(());
        };
        match events.try_recv() {
            Ok(Hosting::Open(info)) => {
                let offer = negotiation(BandwidthUpgradeNegotiationFrame {
                    event_type: Some(EventType::UpgradePathAvailable.into()),
                    upgrade_path_info: Some(info),
                    ..Default::default()
                });
                self.encrypt_and_send(&offer).await?;
            }
            Ok(Hosting::Joined(socket, host)) => {
                self.hosting = None;
                self.switch_to(socket).await?;
                self.host = Some(host);
                info!("The transfer goes on over Wi-Fi");
            }
            Ok(Hosting::Failed(e)) => {
                info!("Staying on this connection: {e}");
                self.hosting = None;
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => self.hosting = None,
        }
        Ok(())
    }

    /// Moves the connection to the Wi-Fi network that the receiver opened for
    /// it, if it can be joined. It goes on where it is otherwise.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    async fn upgrade(&mut self, info: UpgradePathInfo) -> Result<(), anyhow::Error> {
        let joined = match (&info.wifi_hotspot_credentials, self.can_upgrade) {
            (Some(credentials), true) => super::hotspot::join(credentials, self.leave_wifi).await,
            _ => Err(anyhow!("medium {:?} was not asked for", info.medium())),
        };
        let introduced = match joined {
            Ok((stream, hotspot)) => self
                .introduce(stream.into(), &info)
                .await
                .map(|socket| (socket, hotspot)),
            Err(e) => Err(e),
        };
        let (socket, hotspot) = match introduced {
            Ok(introduced) => introduced,
            Err(e) => {
                info!("Staying on this connection: {e}");
                let failure = negotiation(BandwidthUpgradeNegotiationFrame {
                    event_type: Some(EventType::UpgradeFailure.into()),
                    // Which one, without its password.
                    upgrade_path_info: Some(UpgradePathInfo {
                        medium: info.medium,
                        ..Default::default()
                    }),
                    ..Default::default()
                });
                return self.encrypt_and_send(&failure).await;
            }
        };

        self.switch_to(socket).await?;
        self.plain = info.supports_disabling_encryption();
        debug!("Frames are encrypted by themselves: {}", !self.plain);
        self.hotspot = Some(hotspot);
        info!("The transfer goes on over Wi-Fi");
        Ok(())
    }

    /// Goes on with `socket`, once all that was sent on the current connection
    /// has been read.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    async fn switch_to(&mut self, mut socket: Socket) -> Result<(), anyhow::Error> {
        // Both sides say that nothing more comes here, then that they know.
        self.encrypt_and_send(&event(EventType::LastWriteToPriorChannel))
            .await?;
        tokio::time::timeout(UPGRADE_TIMEOUT, self.drain())
            .await
            .map_err(|_| anyhow!("The device did not follow to its Wi-Fi network"))??;
        say_goodbye(&mut self.socket).await;
        std::mem::swap(&mut self.socket, &mut socket);
        Ok(())
    }

    /// Says on the new connection whose it is. Not encrypted, unlike what
    /// follows.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    async fn introduce(
        &self,
        mut socket: Socket,
        info: &UpgradePathInfo,
    ) -> Result<Socket, anyhow::Error> {
        let introduction = negotiation(BandwidthUpgradeNegotiationFrame {
            event_type: Some(EventType::ClientIntroduction.into()),
            client_introduction: Some(ClientIntroduction {
                endpoint_id: Some(String::from_utf8_lossy(&self.endpoint_id).to_string()),
                // It is the receiver's choice: it goes by its own offer.
                supports_disabling_encryption: Some(info.supports_disabling_encryption()),
            }),
            ..Default::default()
        });
        tokio::time::timeout(UPGRADE_TIMEOUT, async {
            write_frame(&mut socket, &introduction.encode_to_vec()).await?;
            if info.supports_client_introduction_ack() {
                let frame = OfflineFrame::decode(&*read_frame(&mut socket).await?)?;
                if event_of(&frame) != Some(EventType::ClientIntroductionAck) {
                    return Err(anyhow!("the introduction was not understood"));
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| anyhow!("no answer to the introduction"))??;
        Ok(socket)
    }

    /// Reads what is left on the connection, for later.
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    async fn drain(&mut self) -> Result<(), anyhow::Error> {
        let (mut last, mut safe) = (false, false);
        while !(last && safe) {
            let data = read_frame(&mut self.socket).await?;
            let smsg = match SecureMessage::decode(&*data) {
                Ok(smsg) => smsg,
                Err(e) => {
                    skip_plain_frame(&data, e)?;
                    continue;
                }
            };
            let offline = self.decrypt(&smsg).await?;
            match event_of(&offline) {
                Some(EventType::LastWriteToPriorChannel) => {
                    last = true;
                    self.encrypt_and_send(&event(EventType::SafeToClosePriorChannel))
                        .await?;
                }
                Some(EventType::SafeToClosePriorChannel) => safe = true,
                _ => self.deferred.push_back(offline),
            }
        }
        Ok(())
    }

    async fn process_transfer_setup(
        &mut self,
        frame: &sharing_nearby::Frame,
    ) -> Result<(), anyhow::Error> {
        let v1_frame = frame
            .v1
            .as_ref()
            .ok_or_else(|| anyhow!("Missing required fields"))?;

        if v1_frame.r#type() == sharing_nearby::v1_frame::FrameType::Cancel {
            info!("Transfer canceled");
            self.update_state(
                |e| {
                    e.state = State::Cancelled;
                },
                true,
            )
            .await;
            self.disconnection().await?;
            return Err(anyhow!(crate::errors::AppError::NotAnError));
        }

        match self.state.state {
            State::SentPairedKeyEncryption => {
                debug!("Processing State::SentPairedKeyEncryption");
                self.process_paired_key_encryption_frame(v1_frame).await?;
                self.update_state(
                    |e| {
                        e.state = State::SentPairedKeyResult;
                    },
                    false,
                )
                .await;
            }
            State::SentPairedKeyResult => {
                debug!("Processing State::SentPairedKeyResult");
                self.process_paired_key_result(v1_frame).await?;
                self.update_state(
                    |e| {
                        e.state = State::SentIntroduction;
                    },
                    true,
                )
                .await;
            }
            State::SentIntroduction => {
                debug!("Processing State::SentIntroduction");
                self.process_consent(v1_frame).await?;
            }
            State::SendingFiles => {}
            _ => {
                info!(
                    "Unhandled connection state in process_transfer_setup: {:?}",
                    self.state.state
                );
            }
        }

        Ok(())
    }

    async fn process_paired_key_encryption_frame(
        &mut self,
        v1_frame: &sharing_nearby::V1Frame,
    ) -> Result<(), anyhow::Error> {
        if v1_frame.paired_key_encryption.is_none() {
            return Err(anyhow!("Missing required fields"));
        }

        let paired_result = sharing_nearby::Frame {
            version: Some(sharing_nearby::frame::Version::V1.into()),
            v1: Some(sharing_nearby::V1Frame {
                r#type: Some(sharing_nearby::v1_frame::FrameType::PairedKeyResult.into()),
                paired_key_result: Some(sharing_nearby::PairedKeyResultFrame {
                    status: Some(paired_key_result_frame::Status::Unable.into()),
                }),
                ..Default::default()
            }),
        };

        self.send_encrypted_frame(&paired_result).await?;

        Ok(())
    }

    async fn process_paired_key_result(
        &mut self,
        v1_frame: &sharing_nearby::V1Frame,
    ) -> Result<(), anyhow::Error> {
        if v1_frame.paired_key_result.is_none() {
            return Err(anyhow!("Missing required fields"));
        }

        let mut file_metadata: Vec<FileMetadata> = vec![];
        let mut transferred_files: HashMap<i64, InternalFileInfo> = HashMap::new();
        let mut text_metadata: Vec<TextMetadata> = vec![];
        let mut text_payload = None;
        let mut total_to_send = 0;
        match &self.payload {
            OutboundPayload::Files(files) => {
                for f in files {
                    let path = Path::new(f);
                    if !path.is_file() {
                        warn!("Path is not a file: {}", f);
                        continue;
                    }

                    let file = match File::open(f) {
                        Ok(_f) => _f,
                        Err(e) => {
                            error!("Failed to open file: {f}: {:?}", e);
                            continue;
                        }
                    };
                    let fmetadata = match file.metadata() {
                        Ok(_fm) => _fm,
                        Err(e) => {
                            error!("Failed to get metadata for: {f}: {:?}", e);
                            continue;
                        }
                    };

                    let ftype = mime_guess::from_path(path)
                        .first_or_octet_stream()
                        .to_string();

                    let meta_type = if ftype.starts_with("image/") {
                        file_metadata::Type::Image
                    } else if ftype.starts_with("video/") {
                        file_metadata::Type::Video
                    } else if ftype.starts_with("audio/") {
                        file_metadata::Type::Audio
                    } else if path.extension().unwrap_or_default() == "apk" {
                        file_metadata::Type::App
                    } else {
                        file_metadata::Type::Unknown
                    };

                    info!("File type to send: {}", ftype);
                    let fname = path
                        .file_name()
                        .ok_or_else(|| anyhow!("Failed to get file_name for {f}"))?;
                    let fmeta = FileMetadata {
                        payload_id: Some(rand::rng().random::<i64>()),
                        name: Some(fname.to_os_string().into_string().unwrap()),
                        size: Some(fmetadata.size() as i64),
                        mime_type: Some(ftype),
                        r#type: Some(meta_type.into()),
                        ..Default::default()
                    };
                    transferred_files.insert(
                        fmeta.payload_id(),
                        InternalFileInfo {
                            payload_id: fmeta.payload_id(),
                            file_url: path.to_path_buf(),
                            bytes_transferred: 0,
                            total_size: fmeta.size(),
                            file: Some(file),
                        },
                    );
                    file_metadata.push(fmeta);
                    total_to_send += fmetadata.size();
                }
            }
            OutboundPayload::Url(url) => {
                let payload_id = rand::rng().random::<i64>();
                total_to_send = url.len() as u64;
                text_payload = Some(TextPayloadInfo::Url(payload_id));
                text_metadata.push(TextMetadata {
                    text_title: Some(url.clone()),
                    r#type: Some(text_metadata::Type::Url.into()),
                    payload_id: Some(payload_id),
                    size: Some(url.len() as i64),
                    ..Default::default()
                });
            }
        }

        self.update_state(
            |e| {
                if let Some(tmd) = e.transfer_metadata.as_mut() {
                    tmd.total_bytes = total_to_send;
                }
                e.transferred_files = transferred_files;
                e.text_payload = text_payload;
            },
            false,
        )
        .await;

        let introduction = sharing_nearby::Frame {
            version: Some(sharing_nearby::frame::Version::V1.into()),
            v1: Some(sharing_nearby::V1Frame {
                r#type: Some(sharing_nearby::v1_frame::FrameType::Introduction.into()),
                introduction: Some(IntroductionFrame {
                    file_metadata,
                    text_metadata,
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };

        self.send_encrypted_frame(&introduction).await?;

        Ok(())
    }

    async fn process_consent(
        &mut self,
        v1_frame: &sharing_nearby::V1Frame,
    ) -> Result<(), anyhow::Error> {
        if v1_frame.r#type() != sharing_nearby::v1_frame::FrameType::Response
            || v1_frame.connection_response.is_none()
        {
            return Err(anyhow!("Missing required fields"));
        }

        match v1_frame.connection_response.as_ref().unwrap().status() {
            sharing_nearby::connection_response_frame::Status::Accept => {
                info!("State is now State::SendingFiles");
                self.update_state(
                    |e| {
                        e.state = State::SendingFiles;
                    },
                    true,
                )
                .await;

                if let OutboundPayload::Url(url) = &self.payload {
                    let url = url.clone();
                    self.send_text(url).await?;
                }

                let ids: Vec<i64> = self.state.transferred_files.keys().cloned().collect();
                info!("We are sending: {:?}", ids);
                let mut ids_iter = ids.into_iter();

                #[cfg(all(feature = "experimental", target_os = "linux"))]
                let mut offer_until = (self.can_upgrade || self.socket.is_bluetooth())
                    .then(|| Instant::now() + OFFER_TIMEOUT);

                // Loop through all files
                'send_all_files: loop {
                    let current = match ids_iter.next() {
                        Some(i) => i,
                        None => {
                            info!("All files have been transferred");
                            self.update_state(
                                |e| {
                                    e.state = State::Finished;
                                },
                                true,
                            )
                            .await;
                            self.disconnection().await?;
                            // Breaking instead of NotAnError to allow peacefull termination
                            break;
                        }
                    };

                    // Loop until we reached end of file
                    loop {
                        // Since this task's runtime is blocked with the outer loop,
                        // OutboundRequest::handle() will not be called again.
                        // Thus, we need to check for cancellation here.
                        match self.receiver.try_recv() {
                            Ok(channel_msg) => {
                                if channel_msg.direction == ChannelDirection::FrontToLib
                                    && channel_msg.id == self.state.id
                                {
                                    debug!("outbound: got: {:?}", channel_msg);
                                    match channel_msg.action {
                                        Some(ChannelAction::CancelTransfer) => {
                                            self.update_state(
                                                |e| {
                                                    e.state = State::Cancelled;
                                                },
                                                true,
                                            )
                                            .await;
                                            self.disconnection().await?;
                                            break 'send_all_files;
                                        }
                                        None => {
                                            trace!("inbound: nothing to do")
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            Err(e) => {
                                match e {
                                    TryRecvError::Empty => {}
                                    e => {
                                        error!("inbound: channel error: {}", e)
                                    }
                                };
                            }
                        };

                        if !self.hear().await? {
                            info!("Transfer canceled");
                            self.update_state(
                                |e| {
                                    e.state = State::Cancelled;
                                },
                                true,
                            )
                            .await;
                            self.disconnection().await?;
                            break 'send_all_files;
                        }
                        #[cfg(all(feature = "experimental", target_os = "linux"))]
                        {
                            if offer_until.is_some_and(|until| until < Instant::now()) {
                                offer_until = None;
                                // One that couldn't be joined is offered again.
                                if self.socket.is_bluetooth() && !self.offered {
                                    self.start_hosting().await;
                                }
                            }
                            self.on_hosting().await?;
                        }

                        // Workaround to limit scope of the immutable borrow on self
                        let (curr_state, buffer, bytes_read) = {
                            let curr_state = match self.state.transferred_files.get(&current) {
                                Some(s) => s,
                                None => break,
                            };

                            info!("> Currently sending {:?}", curr_state.file_url);
                            // An empty file still needs its last chunk.
                            if curr_state.total_size > 0
                                && curr_state.bytes_transferred == curr_state.total_size
                            {
                                debug!("File {current} finished");
                                self.update_state(
                                    |e| {
                                        e.transferred_files.remove(&current);
                                    },
                                    false,
                                )
                                .await;
                                break;
                            }

                            if curr_state.file.is_none() {
                                warn!("File {current} is none");
                                break;
                            }

                            // Bluetooth takes seconds for more, and what comes is heard
                            // in between.
                            let chunk = if self.socket.is_bluetooth() { 64 } else { 512 } * 1024;
                            // Only as much as was announced, even if the file grew.
                            let left = curr_state.total_size - curr_state.bytes_transferred;
                            let mut buffer = vec![0u8; left.min(chunk) as usize];
                            let bytes_read = curr_state.file.as_ref().unwrap().read(&mut buffer)?;
                            if bytes_read == 0 && left > 0 {
                                return Err(anyhow!(
                                    "{:?} got shorter while it was sent",
                                    curr_state.file_url
                                ));
                            }

                            (
                                InternalFileInfo {
                                    payload_id: curr_state.payload_id,
                                    file_url: curr_state.file_url.clone(),
                                    bytes_transferred: curr_state.bytes_transferred,
                                    total_size: curr_state.total_size,
                                    file: None,
                                },
                                buffer,
                                bytes_read,
                            )
                        };

                        let sending_buffer = buffer[..bytes_read].to_vec();
                        info!(
                            "> File ready: {bytes_read} bytes && {} && left to send: {} with current offset: {}",
                            sending_buffer.len(),
                            curr_state.total_size - curr_state.bytes_transferred,
							curr_state.bytes_transferred
                        );

                        let payload_header = PayloadHeader {
                            id: Some(current),
                            r#type: Some(payload_header::PayloadType::File.into()),
                            total_size: Some(curr_state.total_size),
                            is_sensitive: Some(false),
                            file_name: curr_state
                                .file_url
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned()),
                            ..Default::default()
                        };

                        let wrapper = location_nearby_connections::OfflineFrame {
							version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
							v1: Some(location_nearby_connections::V1Frame {
								r#type: Some(
									location_nearby_connections::v1_frame::FrameType::PayloadTransfer.into(),
								),
								payload_transfer: Some(PayloadTransferFrame {
									packet_type: Some(PacketType::Data.into()),
									payload_chunk: Some(PayloadChunk {
										offset: Some(curr_state.bytes_transferred),
										flags: Some(0),
										body: Some(buffer[..bytes_read].to_vec()),
									}),
									payload_header: Some(payload_header.clone()),
									..Default::default()
								}),
								..Default::default()
							}),
						};

                        self.encrypt_and_send(&wrapper).await?;
                        self.update_state(
                            |e| {
                                if let Some(mu) = e.transferred_files.get_mut(&current) {
                                    mu.bytes_transferred += bytes_read as i64;
                                }

                                if let Some(tmd) = e.transfer_metadata.as_mut() {
                                    tmd.ack_bytes += bytes_read as u64;
                                }
                            },
                            true,
                        )
                        .await;

                        // If we just sent the last bytes of the file, mark it as finished
                        if curr_state.bytes_transferred + bytes_read as i64 == curr_state.total_size
                        {
                            debug!(
                                "File {current} finished, curr offset: {} over total: {}",
                                curr_state.bytes_transferred + bytes_read as i64,
                                curr_state.total_size
                            );

                            let wrapper = location_nearby_connections::OfflineFrame {
								version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
								v1: Some(location_nearby_connections::V1Frame {
									r#type: Some(
										location_nearby_connections::v1_frame::FrameType::PayloadTransfer.into(),
									),
									payload_transfer: Some(PayloadTransferFrame {
										packet_type: Some(PacketType::Data.into()),
										payload_chunk: Some(PayloadChunk {
											offset: Some(curr_state.total_size),
											flags: Some(1), // lastChunk
											body: Some(vec![]),
										}),
										payload_header: Some(payload_header),
										..Default::default()
									}),
									..Default::default()
								}),
							};

                            self.encrypt_and_send(&wrapper).await?;
                            break;
                        }
                    }
                }
            }
            sharing_nearby::connection_response_frame::Status::Reject
            | sharing_nearby::connection_response_frame::Status::NotEnoughSpace
            | sharing_nearby::connection_response_frame::Status::UnsupportedAttachmentType
            | sharing_nearby::connection_response_frame::Status::TimedOut => {
                warn!(
                    "Cannot process: consent denied: {:?}",
                    v1_frame.connection_response.as_ref().unwrap().status()
                );
                self.update_state(
                    |e| {
                        e.state = State::Rejected;
                    },
                    true,
                )
                .await;
                self.disconnection().await?;
                return Err(anyhow!(crate::errors::AppError::NotAnError));
            }
            sharing_nearby::connection_response_frame::Status::Unknown => {
                error!("Unknown consent type: aborting");
                self.update_state(
                    |e| {
                        e.state = State::Disconnected;
                    },
                    true,
                )
                .await;
                self.disconnection().await?;
                return Err(anyhow!(crate::errors::AppError::NotAnError));
            }
        }

        Ok(())
    }

    /// Sends the text announced in the introduction: its bytes, then the empty
    /// chunk that ends the payload.
    async fn send_text(&mut self, text: String) -> Result<(), anyhow::Error> {
        let payload_id = self
            .state
            .text_payload
            .as_ref()
            .ok_or_else(|| anyhow!("No text was announced"))?
            .get_i64_value();
        let size = text.len() as i64;

        for (offset, flags, body) in [(0, 0, text.into_bytes()), (size, 1, vec![])] {
            let frame = OfflineFrame {
                version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
                v1: Some(location_nearby_connections::V1Frame {
                    r#type: Some(
                        location_nearby_connections::v1_frame::FrameType::PayloadTransfer.into(),
                    ),
                    payload_transfer: Some(PayloadTransferFrame {
                        packet_type: Some(PacketType::Data.into()),
                        payload_chunk: Some(PayloadChunk {
                            offset: Some(offset),
                            flags: Some(flags),
                            body: Some(body),
                        }),
                        payload_header: Some(PayloadHeader {
                            id: Some(payload_id),
                            r#type: Some(payload_header::PayloadType::Bytes.into()),
                            total_size: Some(size),
                            is_sensitive: Some(false),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            };
            self.encrypt_and_send(&frame).await?;
        }

        self.update_state(
            |e| {
                if let Some(tmd) = e.transfer_metadata.as_mut() {
                    tmd.ack_bytes = size as u64;
                }
            },
            true,
        )
        .await;

        Ok(())
    }

    async fn disconnection(&mut self) -> Result<(), anyhow::Error> {
        let frame = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::Disconnection.into(),
                ),
                disconnection: Some(location_nearby_connections::DisconnectionFrame {
                    ..Default::default()
                }),
                ..Default::default()
            }),
        };

        if self.state.encryption_done {
            self.encrypt_and_send(&frame).await
        } else {
            self.send_frame(frame.encode_to_vec()).await
        }
    }

    async fn finalize_key_exchange(
        &mut self,
        raw_peer_key: GenericPublicKey,
    ) -> Result<(), anyhow::Error> {
        let peer_p256_key = raw_peer_key
            .ec_p256_public_key
            .ok_or_else(|| anyhow!("Missing required fields"))?;

        let peer_key = decode_public_key(&peer_p256_key.x, &peer_p256_key.y)?;
        let priv_key = self.state.private_key.as_ref().unwrap();

        let dhs = diffie_hellman(priv_key.to_nonzero_scalar(), peer_key.as_affine());
        let derived_secret = Sha256::digest(dhs.raw_secret_bytes());

        let mut ukey_info: Vec<u8> = vec![];
        ukey_info.extend_from_slice(self.state.client_init_msg_data.as_ref().unwrap());
        ukey_info.extend_from_slice(self.state.server_init_data.as_ref().unwrap());

        let auth_label = "UKEY2 v1 auth".as_bytes();
        let next_label = "UKEY2 v1 next".as_bytes();

        let auth_string = hkdf_extract_expand(auth_label, &derived_secret, &ukey_info, 32)?;
        let next_secret = hkdf_extract_expand(next_label, &derived_secret, &ukey_info, 32)?;

        let salt_hex = "82AA55A0D397F88346CA1CEE8D3909B95F13FA7DEB1D4AB38376B8256DA85510";
        let salt =
            hex::decode(salt_hex).map_err(|e| anyhow!("Failed to decode salt_hex: {}", e))?;

        let d2d_client = hkdf_extract_expand(&salt, &next_secret, "client".as_bytes(), 32)?;
        let d2d_server = hkdf_extract_expand(&salt, &next_secret, "server".as_bytes(), 32)?;

        let key_salt_hex = "BF9D2A53C63616D75DB0A7165B91C1EF73E537F2427405FA23610A4BE657642E";
        let key_salt = hex::decode(key_salt_hex)
            .map_err(|e| anyhow!("Failed to decode key_salt_hex: {}", e))?;

        let client_key = hkdf_extract_expand(&key_salt, &d2d_client, "ENC:2".as_bytes(), 32)?;
        let client_hmac_key = hkdf_extract_expand(&key_salt, &d2d_client, "SIG:1".as_bytes(), 32)?;
        let server_key = hkdf_extract_expand(&key_salt, &d2d_server, "ENC:2".as_bytes(), 32)?;
        let server_hmac_key = hkdf_extract_expand(&key_salt, &d2d_server, "SIG:1".as_bytes(), 32)?;

        self.update_state(
            |e| {
                e.decrypt_key = Some(server_key);
                e.recv_hmac_key = Some(server_hmac_key);
                e.encrypt_key = Some(client_key);
                e.send_hmac_key = Some(client_hmac_key);
                e.pin_code = Some(to_four_digit_string(&auth_string));
                e.encryption_done = true;

                if let Some(ref mut tm) = e.transfer_metadata {
                    tm.pin_code = Some(to_four_digit_string(&auth_string));
                }
            },
            true,
        )
        .await;

        info!("Pin code: {:?}", self.state.pin_code);

        Ok(())
    }

    async fn send_ukey2_alert(&mut self, atype: AlertType) -> Result<(), anyhow::Error> {
        let alert = Ukey2Alert {
            r#type: Some(atype.into()),
            error_message: None,
        };

        let data = Ukey2Message {
            message_type: Some(atype.into()),
            message_data: Some(alert.encode_to_vec()),
        };

        self.send_frame(data.encode_to_vec()).await
    }

    async fn send_encrypted_frame(
        &mut self,
        frame: &sharing_nearby::Frame,
    ) -> Result<(), anyhow::Error> {
        let frame_data = frame.encode_to_vec();
        let body_size = frame_data.len();

        let payload_header = PayloadHeader {
            id: Some(rand::rng().random_range(i64::MIN..i64::MAX)),
            r#type: Some(payload_header::PayloadType::Bytes.into()),
            total_size: Some(body_size as i64),
            is_sensitive: Some(false),
            ..Default::default()
        };

        let transfer = PayloadTransferFrame {
            packet_type: Some(PacketType::Data.into()),
            payload_chunk: Some(PayloadChunk {
                offset: Some(0),
                flags: Some(0),
                body: Some(frame_data),
            }),
            payload_header: Some(payload_header.clone()),
            ..Default::default()
        };

        let wrapper = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::PayloadTransfer.into(),
                ),
                payload_transfer: Some(transfer),
                ..Default::default()
            }),
        };

        // Encrypt and send offline
        self.encrypt_and_send(&wrapper).await?;

        // Send lastChunk
        let transfer = PayloadTransferFrame {
            packet_type: Some(PacketType::Data.into()),
            payload_chunk: Some(PayloadChunk {
                offset: Some(body_size as i64),
                flags: Some(1), // lastChunk
                body: Some(vec![]),
            }),
            payload_header: Some(payload_header),
            ..Default::default()
        };

        let wrapper = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(
                    location_nearby_connections::v1_frame::FrameType::PayloadTransfer.into(),
                ),
                payload_transfer: Some(transfer),
                ..Default::default()
            }),
        };

        // Encrypt and send offline
        self.encrypt_and_send(&wrapper).await?;

        Ok(())
    }

    async fn encrypt_and_send(&mut self, frame: &OfflineFrame) -> Result<(), anyhow::Error> {
        if self.plain {
            return self.send_frame(frame.encode_to_vec()).await;
        }
        let d2d_msg = DeviceToDeviceMessage {
            sequence_number: Some(self.get_server_seq_inc().await),
            message: Some(frame.encode_to_vec()),
        };

        let key = self.state.encrypt_key.as_ref().unwrap();
        let msg_data = d2d_msg.encode_to_vec();
        let iv = gen_random(16);

        let encrypted = aes_encrypt(key, &iv, msg_data)?;

        let hb = HeaderAndBody {
            body: encrypted,
            header: Header {
                encryption_scheme: EncScheme::Aes256Cbc.into(),
                signature_scheme: SigScheme::HmacSha256.into(),
                iv: Some(iv),
                public_metadata: Some(
                    GcmMetadata {
                        r#type: Type::DeviceToDeviceMessage.into(),
                        version: Some(1),
                    }
                    .encode_to_vec(),
                ),
                ..Default::default()
            },
        };

        let mut hmac = HmacSha256::new_from_slice(self.state.send_hmac_key.as_ref().unwrap())?;
        let header_and_body = hb.encode_to_vec();
        hmac.update(&header_and_body);
        let result = hmac.finalize();

        let smsg = SecureMessage {
            header_and_body,
            signature: result.into_bytes().to_vec(),
        };

        self.send_frame(smsg.encode_to_vec()).await?;

        Ok(())
    }

    async fn send_keepalive(&mut self, ack: bool) -> Result<(), anyhow::Error> {
        let ack_frame = location_nearby_connections::OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(location_nearby_connections::v1_frame::FrameType::KeepAlive.into()),
                keep_alive: Some(KeepAliveFrame { ack: Some(ack) }),
                ..Default::default()
            }),
        };

        if self.state.encryption_done {
            self.encrypt_and_send(&ack_frame).await
        } else {
            self.send_frame(ack_frame.encode_to_vec()).await
        }
    }

    async fn send_frame(&mut self, data: Vec<u8>) -> Result<(), anyhow::Error> {
        write_frame(&mut self.socket, &data).await?;

        Ok(())
    }

    async fn get_server_seq_inc(&mut self) -> i32 {
        self.update_state(
            |e| {
                e.server_seq += 1;
            },
            false,
        )
        .await;

        self.state.server_seq
    }

    async fn get_client_seq_inc(&mut self) -> i32 {
        self.update_state(
            |e| {
                e.client_seq += 1;
            },
            false,
        )
        .await;

        self.state.client_seq
    }

    async fn update_state<F>(&mut self, f: F, inform: bool)
    where
        F: FnOnce(&mut InnerState),
    {
        f(&mut self.state);

        if !inform {
            return;
        }

        let _ = self.sender.send(ChannelMessage {
            id: self.state.id.clone(),
            direction: ChannelDirection::LibToFront,
            rtype: Some(crate::channel::TransferType::Outbound),
            state: Some(self.state.state.clone()),
            meta: self.state.transfer_metadata.clone(),
            ..Default::default()
        });
        // Add a small sleep timer to allow the Tokio runtime to have
        // some spare time to process channel's message. Otherwise it
        // get spammed by new requests. Currently set to 10 micro secs.
        tokio::time::sleep(SANITY_DURATION).await;
    }
}

#[cfg(all(test, feature = "experimental", target_os = "linux"))]
mod tests {
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    async fn pair() -> (Socket, Socket) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let connect = TcpStream::connect(listener.local_addr().unwrap());
        let (a, b) = tokio::join!(connect, listener.accept());
        (a.unwrap().into(), b.unwrap().0.into())
    }

    /// One side of a connection after the key exchange, with these keys.
    fn side(socket: Socket, sends: u8, receives: u8) -> OutboundRequest {
        let rdi = RemoteDeviceInfo {
            name: String::new(),
            device_type: DeviceType::Unknown,
        };
        let mut side = OutboundRequest::new(
            *b"AB12",
            socket,
            "test".into(),
            tokio::sync::broadcast::channel(16).0,
            OutboundPayload::Files(vec![]),
            rdi,
            true,
            false,
        );
        side.state.encrypt_key = Some(vec![sends; 32]);
        side.state.send_hmac_key = Some(vec![sends + 1; 32]);
        side.state.decrypt_key = Some(vec![receives; 32]);
        side.state.recv_hmac_key = Some(vec![receives + 1; 32]);
        side
    }

    async fn receive(side: &mut OutboundRequest) -> OfflineFrame {
        let data = read_frame(&mut side.socket).await.unwrap();
        side.decrypt(&SecureMessage::decode(&*data).unwrap())
            .await
            .unwrap()
    }

    fn keep_alive() -> OfflineFrame {
        OfflineFrame {
            version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
            v1: Some(location_nearby_connections::V1Frame {
                r#type: Some(location_nearby_connections::v1_frame::FrameType::KeepAlive.into()),
                keep_alive: Some(KeepAliveFrame { ack: Some(false) }),
                ..Default::default()
            }),
        }
    }

    #[tokio::test]
    async fn a_connection_moves_without_losing_a_frame() {
        let offer = UpgradePathInfo {
            supports_client_introduction_ack: Some(true),
            ..Default::default()
        };
        let (old, phone_old) = pair().await;
        let (new, mut phone_new) = pair().await;
        let mut computer = side(old, 1, 3);
        let mut phone = side(phone_old, 3, 1);

        let phone = async {
            let intro = OfflineFrame::decode(&*read_frame(&mut phone_new).await.unwrap()).unwrap();
            assert_eq!(event_of(&intro), Some(EventType::ClientIntroduction));
            let ack = event(EventType::ClientIntroductionAck).encode_to_vec();
            write_frame(&mut phone_new, &ack).await.unwrap();
            // On its way when the connection moves.
            phone.encrypt_and_send(&keep_alive()).await.unwrap();
            for (says, hears) in [
                (
                    EventType::LastWriteToPriorChannel,
                    EventType::LastWriteToPriorChannel,
                ),
                (
                    EventType::SafeToClosePriorChannel,
                    EventType::SafeToClosePriorChannel,
                ),
            ] {
                phone.encrypt_and_send(&event(says)).await.unwrap();
                assert_eq!(event_of(&receive(&mut phone).await), Some(hears));
            }
            // Not encrypted.
            let goodbye = read_frame(&mut phone.socket).await.unwrap();
            assert!(OfflineFrame::decode(&*goodbye).is_ok());

            phone.socket = phone_new;
            phone.encrypt_and_send(&keep_alive()).await.unwrap();
            receive(&mut phone).await
        };
        let computer = async {
            let new = computer.introduce(new, &offer).await.unwrap();
            computer.switch_to(new).await.unwrap();
            assert_eq!(computer.deferred.len(), 1);
            // The numbers of the frames go on.
            assert_eq!(receive(&mut computer).await, keep_alive());
            computer.encrypt_and_send(&keep_alive()).await.unwrap();
        };
        let (got, ()) = tokio::join!(phone, computer);
        assert_eq!(got, keep_alive());
    }

    #[tokio::test]
    async fn frames_are_plain_only_where_the_receiver_said_so() {
        let (ours, mut phone) = pair().await;
        let mut computer = side(ours, 1, 3);
        let data = keep_alive().encode_to_vec();
        assert!(computer.plain_frame(&data).is_none());
        computer.encrypt_and_send(&keep_alive()).await.unwrap();
        let sent = read_frame(&mut phone).await.unwrap();
        assert!(OfflineFrame::decode(&*sent).is_err());

        computer.plain = true;
        assert_eq!(computer.plain_frame(&data), Some(keep_alive()));
        computer.encrypt_and_send(&keep_alive()).await.unwrap();
        assert_eq!(read_frame(&mut phone).await.unwrap(), data);
        // Whatever comes so can't move the connection.
        let offer = event(EventType::UpgradePathAvailable).encode_to_vec();
        assert!(computer.plain_frame(&offer).is_none());
        // Nor is an encrypted one taken for it.
        assert!(computer.plain_frame(&sent).is_none());
    }

    #[tokio::test]
    async fn an_offer_that_was_not_asked_for_is_declined() {
        let (ours, theirs) = pair().await;
        let mut computer = side(ours, 1, 3);
        let mut phone = side(theirs, 3, 1);
        computer.can_upgrade = false;
        computer.upgrade(UpgradePathInfo::default()).await.unwrap();
        let answer = receive(&mut phone).await;
        assert_eq!(event_of(&answer), Some(EventType::UpgradeFailure));
    }
}

#[cfg(test)]
mod cancel_tests {
    use payload_header::PayloadType;
    use sharing_nearby::v1_frame::FrameType;

    use super::*;

    fn offline(frame: FrameType, payload: PayloadType) -> OfflineFrame {
        let frame = sharing_nearby::Frame {
            version: Some(sharing_nearby::frame::Version::V1.into()),
            v1: Some(sharing_nearby::V1Frame {
                r#type: Some(frame.into()),
                ..Default::default()
            }),
        };
        OfflineFrame {
            v1: Some(location_nearby_connections::V1Frame {
                payload_transfer: Some(PayloadTransferFrame {
                    payload_header: Some(PayloadHeader {
                        r#type: Some(payload.into()),
                        ..Default::default()
                    }),
                    payload_chunk: Some(PayloadChunk {
                        body: Some(frame.encode_to_vec()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_cancel_is_told_from_the_rest() {
        assert!(is_cancel(&offline(FrameType::Cancel, PayloadType::Bytes)));
        assert!(!is_cancel(&offline(
            FrameType::Response,
            PayloadType::Bytes
        )));
        assert!(!is_cancel(&offline(FrameType::Cancel, PayloadType::File)));
        assert!(!is_cancel(&OfflineFrame::default()));
    }
}
