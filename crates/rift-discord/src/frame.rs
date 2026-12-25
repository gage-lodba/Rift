//! Discord RPC wire framing.
//!
//! The official RPC reference documents the IPC frame as an opcode, a length and
//! a JSON body; both numbers are 32-bit little-endian (`[00 00 00 00]` for the
//! handshake opcode, followed by `[2D 00 00 00]` for a 45-byte body in the
//! reference's example).

use std::io::{Read, Write};

use serde_json::Value;

use crate::Error;

/// The RPC opcodes Rift sends or answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Opcode {
    /// Starts the session; the body carries `{"v": 1, "client_id": "..."}`.
    Handshake = 0,
    /// Commands, replies and dispatched events.
    Frame = 1,
    /// Closes the session.
    Close = 2,
    /// Keepalive request; the peer expects the same payload back as a PONG.
    Ping = 3,
    /// Keepalive answer; no action needed beyond acknowledging it.
    Pong = 4,
}

/// Ceiling on a frame body read from Discord.
///
/// Replies and events are small JSON objects; this bound keeps a corrupt or
/// hostile local socket from making Rift allocate an arbitrary buffer from an
/// 8-byte header alone.
pub(crate) const MAX_FRAME_BYTES: u32 = 1024 * 1024;

/// Write one frame: opcode and body length (both `u32` little-endian) followed by
/// the JSON body, then flush.
pub(crate) fn write(writer: &mut impl Write, opcode: Opcode, payload: &Value) -> Result<(), Error> {
    write_raw(writer, opcode, &serde_json::to_vec(payload)?)
}

/// Write one frame whose body is already encoded. Used to send a `PING`'s
/// payload back unchanged, whatever it was.
///
/// Header and body go out in a single write. Discord requires it ("The pipe
/// expects for frames to be written in a single byte array", its
/// `hard-mode.md`): a peer that wakes up between two writes sees a frame with a
/// piece missing, and may never answer it.
pub(crate) fn write_raw(writer: &mut impl Write, opcode: Opcode, body: &[u8]) -> Result<(), Error> {
    let length = u32::try_from(body.len())
        .map_err(|_| Error::Protocol("outgoing frame body is larger than u32".to_owned()))?;
    if length > MAX_FRAME_BYTES {
        return Err(Error::Protocol(format!(
            "outgoing frame body is {length} bytes, over the {MAX_FRAME_BYTES}-byte limit"
        )));
    }

    let mut frame = Vec::with_capacity(8 + body.len());
    frame.extend_from_slice(&(opcode as u32).to_le_bytes());
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(body);
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

/// One frame as it came off the wire: the opcode and the body, not yet decoded.
///
/// The body is decoded by whoever knows the opcode calls for JSON
/// ([`RawFrame::json`]). Decoding it here, before the opcode was looked at,
/// made every frame's body a JSON document by fiat: a keepalive with an empty
/// payload or an opcode from a newer protocol revision failed the read, and
/// with it a connection that had nothing wrong with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawFrame {
    /// The raw opcode. Not an [`Opcode`], because Discord may send opcodes this
    /// client does not know; callers match the ones they expect.
    pub(crate) opcode: u32,
    /// The body bytes, at most [`MAX_FRAME_BYTES`].
    pub(crate) body: Vec<u8>,
}

impl RawFrame {
    /// Decode the body as JSON.
    pub(crate) fn json(&self) -> Result<Value, Error> {
        Ok(serde_json::from_slice(&self.body)?)
    }
}

/// Read one frame: its opcode and its undecoded body.
pub(crate) fn read(reader: &mut impl Read) -> Result<RawFrame, Error> {
    let mut header = [0u8; 8];
    reader.read_exact(&mut header)?;

    let opcode = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    if length > MAX_FRAME_BYTES {
        return Err(Error::Protocol(format!(
            "reply frame body is {length} bytes, over the {MAX_FRAME_BYTES}-byte limit"
        )));
    }

    let mut body = vec![0u8; length as usize];
    reader.read_exact(&mut body)?;
    Ok(RawFrame { opcode, body })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_frame_is_an_opcode_then_a_length_then_the_json_body() {
        let payload = json!({ "v": 1, "client_id": "123" });
        let body = serde_json::to_vec(&payload).expect("serialize");
        let mut wire = Vec::new();
        write(&mut wire, Opcode::Handshake, &payload).expect("write");

        assert_eq!(
            &wire[0..4],
            &[0, 0, 0, 0],
            "HANDSHAKE opcode, little-endian"
        );
        assert_eq!(
            &wire[4..8],
            &(body.len() as u32).to_le_bytes(),
            "body length, little-endian"
        );
        assert_eq!(&wire[8..], body.as_slice(), "UTF-8 JSON body");

        let frame = read(&mut wire.as_slice()).expect("read");
        assert_eq!(frame.opcode, Opcode::Handshake as u32);
        assert_eq!(frame.json().expect("a JSON body"), payload);
    }

    /// Discord's own rule for the pipe: one frame, one write.
    #[test]
    fn a_frame_is_sent_in_a_single_write() {
        struct Writes(Vec<Vec<u8>>);
        impl Write for Writes {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.push(bytes.to_vec());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let payload = json!({ "cmd": "SET_ACTIVITY" });
        let mut writes = Writes(Vec::new());
        write(&mut writes, Opcode::Frame, &payload).expect("write");
        assert_eq!(writes.0.len(), 1, "header and body must not be split");
        let frame = read(&mut writes.0[0].as_slice()).expect("a whole frame");
        assert_eq!(frame.json().expect("a JSON body"), payload);
    }

    #[test]
    fn a_reply_body_over_the_size_limit_is_rejected_before_allocating() {
        let mut header = Vec::new();
        header.extend_from_slice(&1u32.to_le_bytes());
        header.extend_from_slice(&(MAX_FRAME_BYTES + 1).to_le_bytes());
        let error = read(&mut header.as_slice()).expect_err("oversized frame must be rejected");
        assert!(
            format!("{error}").contains("over the"),
            "the error must name the limit: {error}"
        );
    }

    #[test]
    fn a_truncated_frame_is_an_io_error_not_a_partial_parse() {
        let payload = json!({ "opcode": true });
        let mut wire = Vec::new();
        write(&mut wire, Opcode::Frame, &payload).expect("write");
        wire.truncate(wire.len() - 1);
        let error = read(&mut wire.as_slice()).expect_err("truncated frame must fail");
        assert!(
            format!("{error}").contains("I/O") || format!("{error}").contains("io"),
            "the error must mention I/O: {error}"
        );
    }

    #[test]
    fn an_invalid_json_body_is_a_parse_error() {
        let mut wire = Vec::new();
        wire.extend_from_slice(&1u32.to_le_bytes());
        wire.extend_from_slice(&4u32.to_le_bytes());
        wire.extend_from_slice(b"nope");
        // Reading the frame succeeds — the framing is intact — and decoding the
        // body is what fails, for the caller that asked for JSON.
        let frame = read(&mut wire.as_slice()).expect("the frame itself is well-formed");
        assert_eq!(frame.body, b"nope");
        let error = frame.json().expect_err("invalid JSON must fail");
        assert!(
            format!("{error}").to_lowercase().contains("json"),
            "the error must mention JSON: {error}"
        );
    }
}
