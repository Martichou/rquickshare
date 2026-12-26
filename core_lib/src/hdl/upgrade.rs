//! Moving a connection to another medium: what both sides say.

use std::time::Duration;

use anyhow::anyhow;
use prost::Message;

use super::socket::write_frame;
use super::Socket;
use crate::location_nearby_connections::bandwidth_upgrade_negotiation_frame::EventType;
use crate::location_nearby_connections::{self, BandwidthUpgradeNegotiationFrame, OfflineFrame};
use crate::utils::stream_read_exact;

/// More than any frame of a negotiation, or of a transfer.
const FRAME_MAX: u32 = 5 * 1024 * 1024;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) fn negotiation(frame: BandwidthUpgradeNegotiationFrame) -> OfflineFrame {
    OfflineFrame {
        version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
        v1: Some(location_nearby_connections::V1Frame {
            r#type: Some(
                location_nearby_connections::v1_frame::FrameType::BandwidthUpgradeNegotiation
                    .into(),
            ),
            bandwidth_upgrade_negotiation: Some(frame),
            ..Default::default()
        }),
    }
}

pub(super) fn event(event: EventType) -> OfflineFrame {
    negotiation(BandwidthUpgradeNegotiationFrame {
        event_type: Some(event.into()),
        ..Default::default()
    })
}

pub(super) fn event_of(frame: &OfflineFrame) -> Option<EventType> {
    let negotiation = frame.v1.as_ref()?.bandwidth_upgrade_negotiation.as_ref()?;
    Some(negotiation.event_type())
}

pub(super) async fn read_frame(socket: &mut Socket) -> Result<Vec<u8>, anyhow::Error> {
    let mut length = [0; 4];
    stream_read_exact(socket, &mut length).await?;
    let length = u32::from_be_bytes(length);
    if length > FRAME_MAX {
        return Err(anyhow!("Message length too big"));
    }
    let mut data = vec![0; length as usize];
    stream_read_exact(socket, &mut data).await?;
    Ok(data)
}

/// The last frame on the connection that is left. It may be closed already.
pub(super) async fn say_goodbye(socket: &mut Socket) {
    let goodbye = OfflineFrame {
        version: Some(location_nearby_connections::offline_frame::Version::V1.into()),
        v1: Some(location_nearby_connections::V1Frame {
            r#type: Some(location_nearby_connections::v1_frame::FrameType::Disconnection.into()),
            disconnection: Some(Default::default()),
            ..Default::default()
        }),
    };
    let _ = write_frame(socket, &goodbye.encode_to_vec()).await;
    // Closing at once could take back what the other side hasn't read yet, over
    // Bluetooth: it closes too, or says something, once it has.
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, read_frame(socket)).await;
}
