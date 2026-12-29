use bytes::{BufMut, BytesMut};
use tokio_util::codec::{Decoder, Encoder};
use tracing::{debug, error};

use crate::{
    Error, Result,
    schema::{JSONRPCMessage, MalformedMessage},
};

/// Maximum frame length in bytes, in either direction.
///
/// A peer that streams data without ever sending a newline would otherwise
/// grow the receive buffer without bound. The bound is a guard against that
/// runaway peer, not a payload budget: a local session can carry an image
/// result, and 16 MiB was low enough that one ordinary screenshot response
/// crossed it.
pub const MAX_FRAME_LENGTH: usize = 64 * 1024 * 1024;

/// One decoded frame from the wire.
///
/// Malformed lines are surfaced as a frame rather than a decoder error
/// because `tokio_util::codec::Framed` permanently terminates the stream
/// after a decoder error; a single garbage line must not sever the session.
#[derive(Debug)]
pub enum Frame {
    /// A successfully parsed JSON-RPC message.
    Message(JSONRPCMessage),
    /// A line that was not a JSON-RPC message, already consumed from the
    /// buffer.
    Malformed(MalformedMessage),
}

/// JSON-RPC codec for encoding/decoding messages over a stream.
///
/// Uses newline-delimited JSON format. A line that fails to parse is consumed
/// and yielded as [`Frame::Malformed`], so callers can answer it and keep the
/// connection alive; framing stays consistent because
/// resynchronization happens at the next newline. A frame exceeding
/// [`MAX_FRAME_LENGTH`] is reported as [`Error::InvalidMessageFormat`] in
/// either direction. The error is fatal for the decoder, which cannot find the
/// next frame. The encoder refuses an oversized message before any of it
/// reaches the wire, so only that message fails, the connection goes on, and
/// the sender learns the size it tried to write. Without that check the peer's
/// decoder is the only guard, and the sender observes nothing but a closed
/// connection.
#[derive(Default)]
pub struct JsonRpcCodec {
    /// Index from which to resume scanning for the next newline, so
    /// fragmented delivery is not rescanned from the start each time.
    next_scan_index: usize,
}

impl Decoder for JsonRpcCodec {
    type Error = Error;
    type Item = Frame;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>> {
        loop {
            // Look for the newline delimiter, resuming where the last scan
            // left off.
            let Some(offset) = src[self.next_scan_index..].iter().position(|b| *b == b'\n') else {
                if src.len() > MAX_FRAME_LENGTH {
                    return Err(Error::InvalidMessageFormat {
                        message: format!(
                            "Incoming frame reached {} bytes with no newline, over the {MAX_FRAME_LENGTH} byte maximum",
                            src.len()
                        ),
                    });
                }
                self.next_scan_index = src.len();
                return Ok(None);
            };
            let newline = self.next_scan_index + offset;
            self.next_scan_index = 0;

            // Split off the line including the newline
            let line = src.split_to(newline + 1);

            // Skip empty lines
            if line.len() <= 1 {
                continue;
            }

            // Parse JSON, excluding the trailing newline
            let json_bytes = &line[..line.len() - 1];

            return match JSONRPCMessage::from_slice(json_bytes) {
                Ok(message) => {
                    debug!(
                        "Decoded JSON-RPC {} ({} bytes)",
                        message.summary(),
                        json_bytes.len()
                    );
                    Ok(Some(Frame::Message(message)))
                }
                Err(malformed) => {
                    error!(
                        "Failed to decode a JSON-RPC message ({} bytes): {malformed}",
                        json_bytes.len(),
                    );
                    Ok(Some(Frame::Malformed(malformed)))
                }
            };
        }
    }
}

/// Refuse `message`, whose JSON has `length` bytes, when its frame would be
/// over `limit` bytes with the newline.
///
/// The error is all that a log line or a caller has of the message, so it
/// tells which one it was, and nothing of its payload.
pub fn check_length(message: &JSONRPCMessage, length: usize, limit: usize) -> Result<()> {
    if length < limit {
        return Ok(());
    }
    Err(Error::InvalidMessageFormat {
        message: format!(
            "Outgoing {} is {length} bytes, over the {limit} byte frame maximum",
            message.summary()
        ),
    })
}

impl Encoder<JSONRPCMessage> for JsonRpcCodec {
    type Error = Error;

    fn encode(&mut self, item: JSONRPCMessage, dst: &mut BytesMut) -> Result<()> {
        let json = serde_json::to_vec(&item)?;
        // Refuse here rather than let the peer's decoder sever the session.
        // The sender is the only side that can name what it tried to write.
        check_length(&item, json.len(), MAX_FRAME_LENGTH)?;
        dst.reserve(json.len() + 1);
        dst.put_slice(&json);
        dst.put_u8(b'\n');
        debug!("Encoded JSON-RPC {} ({} bytes)", item.summary(), json.len());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{JSONRPC_VERSION, JSONRPCRequest, Request, RequestId, RequestParams};

    #[test]
    fn test_encode_decode_request() {
        let mut codec = JsonRpcCodec::default();
        let mut buf = BytesMut::new();

        let request = JSONRPCRequest {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: RequestId::String("test-1".to_string()),
            request: Request {
                method: "initialize".to_string(),
                params: None,
            },
        };

        // Encode
        codec
            .encode(JSONRPCMessage::Request(request), &mut buf)
            .unwrap();

        // Decode
        let decoded = codec.decode(&mut buf).unwrap().unwrap();

        match decoded {
            Frame::Message(JSONRPCMessage::Request(req)) => {
                assert_eq!(req.id, RequestId::String("test-1".to_string()));
                assert_eq!(req.request.method, "initialize");
            }
            _ => panic!("Expected request message"),
        }
    }

    #[test]
    fn summaries_bound_peer_strings() {
        let method = "m".repeat(500);
        let message = JSONRPCMessage::Request(JSONRPCRequest {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: RequestId::Number(1),
            request: Request {
                method,
                params: None,
            },
        });
        let summary = message.summary().to_string();
        assert!(summary.len() < 100, "{summary}");
        assert!(summary.ends_with("..."), "{summary}");
    }

    #[test]
    fn test_decode_skips_empty_lines() {
        let mut codec = JsonRpcCodec::default();
        // Buffer with leading newline and a valid message
        let mut buf = BytesMut::from("\n{\"jsonrpc\":\"2.0\",\"method\":\"ping\"}\n");

        // Should skip the first newline and return the message
        let decoded = codec.decode(&mut buf).unwrap();
        assert!(decoded.is_some(), "Should decode message after empty line");
    }

    #[test]
    fn malformed_line_is_consumed_and_decoding_resumes() {
        let mut codec = JsonRpcCodec::default();
        let mut buf =
            BytesMut::from("this is not json\n{\"jsonrpc\":\"2.0\",\"method\":\"ping\"}\n");

        let frame = codec.decode(&mut buf).unwrap().unwrap();
        assert!(matches!(frame, Frame::Malformed(_)));

        // The bad line was consumed; the next decode yields the valid message.
        let frame = codec.decode(&mut buf).unwrap().unwrap();
        assert!(
            matches!(frame, Frame::Message(_)),
            "decoding resumes after a malformed line"
        );
    }

    #[test]
    fn fragmented_input_is_not_rescanned_from_start() {
        let mut codec = JsonRpcCodec::default();
        let mut buf = BytesMut::from("{\"jsonrpc\":\"2.0\",");

        assert!(codec.decode(&mut buf).unwrap().is_none());
        assert_eq!(codec.next_scan_index, buf.len());

        buf.extend_from_slice(b"\"method\":\"ping\"}\n");
        let decoded = codec.decode(&mut buf).unwrap();
        assert!(decoded.is_some());
        assert_eq!(codec.next_scan_index, 0);
    }

    #[test]
    fn oversized_frame_without_newline_is_fatal() {
        let mut codec = JsonRpcCodec::default();
        let mut buf = BytesMut::new();
        buf.resize(MAX_FRAME_LENGTH + 1, b'a');

        let error = codec.decode(&mut buf).expect_err("oversized frame");
        assert!(matches!(error, Error::InvalidMessageFormat { .. }));
        assert!(
            error
                .to_string()
                .contains(&(MAX_FRAME_LENGTH + 1).to_string()),
            "decode error should name the observed size: {error}"
        );
    }

    /// Build a request whose serialized form exceeds one frame.
    fn oversized_request() -> JSONRPCMessage {
        let mut params = serde_json::Map::new();
        params.insert(
            "payload".to_string(),
            serde_json::Value::String("a".repeat(MAX_FRAME_LENGTH)),
        );
        JSONRPCMessage::Request(JSONRPCRequest {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: RequestId::String("oversized".to_string()),
            request: Request {
                method: "tools/call".to_string(),
                params: Some(RequestParams {
                    _meta: None,
                    other: params,
                }),
            },
        })
    }

    #[test]
    fn oversized_message_fails_the_sender_instead_of_the_peer() {
        // Without this check the peer's decoder is the only guard, and the
        // sender sees nothing but a closed connection.
        let mut codec = JsonRpcCodec::default();
        let mut buf = BytesMut::new();

        let error = codec
            .encode(oversized_request(), &mut buf)
            .expect_err("oversized message");

        assert!(matches!(error, Error::InvalidMessageFormat { .. }));
        assert!(
            error.to_string().contains("frame maximum"),
            "encode error should name the frame maximum: {error}"
        );
        assert!(
            error
                .to_string()
                .contains("request \"oversized\" \"tools/call\""),
            "encode error should name the message"
        );
        assert!(error.to_string().len() < 200, "and not hold its payload");
        assert!(buf.is_empty(), "a refused message must not reach the wire");
    }
}
