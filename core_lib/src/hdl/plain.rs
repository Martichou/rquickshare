use anyhow::anyhow;
use prost::Message;

use crate::location_nearby_connections;

/// What to do with a frame that isn't encrypted, once the others are: it is
/// never acted upon, as anyone could have sent it. The connection goes on
/// without it, unless it says that the other side is gone.
pub(super) fn skip_plain_frame(
    data: &[u8],
    error: prost::DecodeError,
) -> Result<(), anyhow::Error> {
    use location_nearby_connections::v1_frame::FrameType;

    let frame = location_nearby_connections::OfflineFrame::decode(data).ok();
    // The number: phones send types that this protocol file doesn't have.
    let Some((v1, number)) = frame
        .and_then(|frame| frame.v1)
        .and_then(|v1| v1.r#type.map(|number| (v1, number)))
    else {
        return Err(error.into());
    };
    if v1.r#type() == FrameType::Disconnection {
        return Err(anyhow!("The other device disconnected: {:?}", v1));
    }
    warn!("Skipping an unencrypted frame of type {number}");
    debug!("The frame: {:?}", v1);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::securemessage::SecureMessage;

    /// As a phone sends it: version 1, and a frame of this type.
    fn plain(kind: u8) -> Vec<u8> {
        vec![0x08, 0x01, 0x12, 0x02, 0x08, kind]
    }

    fn handle(data: &[u8]) -> Result<(), anyhow::Error> {
        skip_plain_frame(data, SecureMessage::decode(data).unwrap_err())
    }

    #[test]
    fn unencrypted_frames_are_skipped() {
        // Keep alive, and a type that is newer than the protocol file.
        for kind in [5, 12] {
            assert!(handle(&plain(kind)).is_ok(), "{kind} ended the connection");
        }
    }

    #[test]
    fn an_unencrypted_disconnection_ends_the_connection() {
        assert!(handle(&plain(6)).is_err());
    }

    #[test]
    fn anything_else_is_an_error() {
        assert!(handle(&[0x08, 0x01]).is_err());
        assert!(handle(&[0xff, 0xff]).is_err());
    }
}
