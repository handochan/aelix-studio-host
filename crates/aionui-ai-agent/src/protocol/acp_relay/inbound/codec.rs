use std::sync::Arc;
use tokio_util::{
    bytes::BytesMut,
    codec::{Decoder, LinesCodec, LinesCodecError},
};

use super::super::{RelayConnection, STDIO_LINE_LIMIT, check_stdio_line, stdio_codec};

/// The legacy reader adopts the negotiated limit on the next frame. LinesCodec
/// drains an overlong line through its delimiter before yielding the next one.
pub(crate) struct PeerLines {
    relay: Arc<RelayConnection>,
    legacy: LinesCodec,
    bounded: LinesCodec,
}

impl PeerLines {
    pub(crate) fn new(relay: Arc<RelayConnection>) -> Self {
        Self {
            relay,
            legacy: LinesCodec::new(),
            bounded: stdio_codec(true),
        }
    }

    fn read(&mut self, buf: &mut BytesMut, eof: bool) -> Result<Option<String>, LinesCodecError> {
        let aelix = self.relay.aelix_admission() || !self.relay.peer_identified();
        let codec = if aelix || self.relay.candidate {
            &mut self.bounded
        } else {
            &mut self.legacy
        };
        let item = if eof { codec.decode_eof(buf) } else { codec.decode(buf) };
        match item {
            Ok(Some(line)) if aelix && line.len() > STDIO_LINE_LIMIT => Ok(Some(String::new())),
            Err(LinesCodecError::MaxLineLengthExceeded) if aelix => Ok(Some(String::new())),
            Err(LinesCodecError::Io(e)) if aelix && e.kind() == std::io::ErrorKind::InvalidData => {
                Ok(Some(String::new()))
            }
            Ok(Some(line)) if self.relay.candidate => check_stdio_line(line).map(Some),
            other => other,
        }
    }
}

impl Decoder for PeerLines {
    type Item = String;
    type Error = LinesCodecError;
    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<String>, LinesCodecError> {
        self.read(buf, false)
    }
    fn decode_eof(&mut self, buf: &mut BytesMut) -> Result<Option<String>, LinesCodecError> {
        self.read(buf, true)
    }
}
