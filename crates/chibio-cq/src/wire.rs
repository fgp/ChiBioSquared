//! The message format (docs/proposal-rpc-redesign.md 5.2). All integers are
//! little-endian.
//!
//! Two header layouts:
//!
//! * **request** (kinds 1 request, 2 one-way, 5 hello), 32 bytes:
//!   `total_len u32, kind u8, flags u8, command u16, sender u32,
//!   request_id u64, deadline i64, data_len u32`;
//! * **reply** (kinds 3 reply, 4 stream item), 24 bytes:
//!   `total_len u32, kind u8, status u8, command u16, sender u32,
//!   request_id u64, data_len u32`.
//!
//! The `kind` byte is at the same offset in both, so a receiver can tell
//! them apart. `total_len` must equal the received length: with
//! `SOCK_SEQPACKET` it is a check, not the framing.
//!
//! The transport's own bodies (hello, hello answer, refusal) are MessagePack
//! with named fields, like every service body.

use serde::{Deserialize, Serialize};

/// The largest message, header included. A unix datagram up to about 64 KiB
/// lives in page fragments; anything larger needs one contiguous kernel
/// allocation (proposal, section 3). There is no fragmentation.
///
/// Phase A's value. Phase B's is [`chibio_api::limits::MAX_MESSAGE`]
/// (4 KiB), which [`crate::batch`] and the size test already use; WP13b1
/// sets this constant to it once every message fits.
pub const MAX_MESSAGE: usize = 64 * 1024;
/// Size of the request header (kinds 1, 2 and 5).
pub const REQUEST_HEADER: usize = 32;
/// Size of the reply header (kinds 3 and 4).
pub const REPLY_HEADER: usize = 24;
/// The largest request body.
pub const MAX_REQUEST_BODY: usize = MAX_MESSAGE - REQUEST_HEADER;
/// The largest reply or stream item body.
pub const MAX_REPLY_BODY: usize = MAX_MESSAGE - REPLY_HEADER;

/// What a message is.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MsgKind {
    /// A call; the server answers with a [`MsgKind::Reply`].
    Request = 1,
    /// No answer (also the `listen` command of a subscription).
    OneWay = 2,
    /// The answer to a request (or, with request id 0, to the hello).
    Reply = 3,
    /// One item of a subscription stream.
    StreamItem = 4,
    /// The client's first message on a connection.
    Hello = 5,
}

impl MsgKind {
    fn from_u8(b: u8) -> Option<MsgKind> {
        Some(match b {
            1 => MsgKind::Request,
            2 => MsgKind::OneWay,
            3 => MsgKind::Reply,
            4 => MsgKind::StreamItem,
            5 => MsgKind::Hello,
            _ => return None,
        })
    }

    fn has_request_layout(self) -> bool {
        matches!(self, MsgKind::Request | MsgKind::OneWay | MsgKind::Hello)
    }
}

/// The status byte of a reply.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    /// The body is the method's result.
    Ok = 0,
    /// The body is the method's domain error.
    DomainError = 1,
    /// The queue refused the request; the body is a [`Refusal`].
    Refused = 2,
}

impl Status {
    fn from_u8(b: u8) -> Option<Status> {
        Some(match b {
            0 => Status::Ok,
            1 => Status::DomainError,
            2 => Status::Refused,
            _ => return None,
        })
    }
}

/// The header of a request, one-way message or hello.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestHeader {
    /// [`MsgKind::Request`], [`MsgKind::OneWay`] or [`MsgKind::Hello`].
    pub kind: MsgKind,
    /// Reserved, 0.
    pub flags: u8,
    /// Method id within the service.
    pub command: u16,
    /// The sender's pid, for logs.
    pub sender: u32,
    /// Chosen by the client, unique per connection; 0 for one-way and hello.
    pub request_id: u64,
    /// Absolute `CLOCK_MONOTONIC` ns; 0 = none.
    pub deadline: i64,
}

/// The header of a reply or stream item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyHeader {
    /// [`MsgKind::Reply`] or [`MsgKind::StreamItem`].
    pub kind: MsgKind,
    /// See [`Status`]; always `Ok` for stream items.
    pub status: Status,
    /// Echoed from the request.
    pub command: u16,
    /// The server's pid.
    pub sender: u32,
    /// Echoed from the request; for stream items the item's number, from 1.
    pub request_id: u64,
}

/// A parsed message; the body borrows from the receive buffer.
#[derive(Debug)]
pub enum Message<'a> {
    /// Kinds 1, 2 and 5.
    Request(RequestHeader, &'a [u8]),
    /// Kinds 3 and 4.
    Reply(ReplyHeader, &'a [u8]),
}

/// Why a received message is malformed. A protocol error closes the
/// connection.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WireError {
    /// Shorter than its header.
    #[error("message too short ({0} bytes)")]
    Short(usize),
    /// Unknown kind byte.
    #[error("unknown message kind {0}")]
    Kind(u8),
    /// Unknown status byte.
    #[error("unknown reply status {0}")]
    Status(u8),
    /// `total_len` or `data_len` doesn't match the received length.
    #[error("length mismatch: received {received} bytes, header says total {total_len}, data {data_len}")]
    Length {
        /// Bytes received.
        received: usize,
        /// The header's `total_len`.
        total_len: u32,
        /// The header's `data_len`.
        data_len: u32,
    },
    /// Larger than [`MAX_MESSAGE`].
    #[error("message of {0} bytes is larger than the maximum")]
    TooLarge(usize),
}

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(b[i..i + 2].try_into().unwrap())
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

/// Encodes a request, one-way message or hello. The caller checks the size
/// against [`MAX_MESSAGE`].
pub fn encode_request(h: &RequestHeader, body: &[u8]) -> Vec<u8> {
    let total = REQUEST_HEADER + body.len();
    let mut m = Vec::with_capacity(total);
    m.extend_from_slice(&(total as u32).to_le_bytes());
    m.push(h.kind as u8);
    m.push(h.flags);
    m.extend_from_slice(&h.command.to_le_bytes());
    m.extend_from_slice(&h.sender.to_le_bytes());
    m.extend_from_slice(&h.request_id.to_le_bytes());
    m.extend_from_slice(&h.deadline.to_le_bytes());
    m.extend_from_slice(&(body.len() as u32).to_le_bytes());
    m.extend_from_slice(body);
    m
}

/// Encodes a reply or stream item. The caller checks the size against
/// [`MAX_MESSAGE`].
pub fn encode_reply(h: &ReplyHeader, body: &[u8]) -> Vec<u8> {
    let total = REPLY_HEADER + body.len();
    let mut m = Vec::with_capacity(total);
    m.extend_from_slice(&(total as u32).to_le_bytes());
    m.push(h.kind as u8);
    m.push(h.status as u8);
    m.extend_from_slice(&h.command.to_le_bytes());
    m.extend_from_slice(&h.sender.to_le_bytes());
    m.extend_from_slice(&h.request_id.to_le_bytes());
    m.extend_from_slice(&(body.len() as u32).to_le_bytes());
    m.extend_from_slice(body);
    m
}

/// Parses one received message (exactly the bytes of one `recv`).
pub fn parse(buf: &[u8]) -> Result<Message<'_>, WireError> {
    if buf.len() > MAX_MESSAGE {
        return Err(WireError::TooLarge(buf.len()));
    }
    if buf.len() < 5 {
        return Err(WireError::Short(buf.len()));
    }
    let kind = MsgKind::from_u8(buf[4]).ok_or(WireError::Kind(buf[4]))?;
    let header = if kind.has_request_layout() { REQUEST_HEADER } else { REPLY_HEADER };
    if buf.len() < header {
        return Err(WireError::Short(buf.len()));
    }
    let total_len = u32_at(buf, 0);
    let data_len = u32_at(buf, header - 4);
    if total_len as usize != buf.len() || data_len as usize != buf.len() - header {
        return Err(WireError::Length { received: buf.len(), total_len, data_len });
    }
    let body = &buf[header..];
    if kind.has_request_layout() {
        Ok(Message::Request(
            RequestHeader {
                kind,
                flags: buf[5],
                command: u16_at(buf, 6),
                sender: u32_at(buf, 8),
                request_id: u64_at(buf, 12),
                deadline: u64_at(buf, 20) as i64,
            },
            body,
        ))
    } else {
        let status = Status::from_u8(buf[5]).ok_or(WireError::Status(buf[5]))?;
        Ok(Message::Reply(
            ReplyHeader {
                kind,
                status,
                command: u16_at(buf, 6),
                sender: u32_at(buf, 8),
                request_id: u64_at(buf, 12),
            },
            body,
        ))
    }
}

/// The body of the client's hello.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Hello {
    /// The service the client expects (e.g. `hal`).
    pub service: String,
    /// The client's build version; must equal the server's.
    pub version: String,
    /// The client's name, for logs (`reactor-M0/adapters`, …).
    pub client: String,
    /// The client process's own instance id (random per process start):
    /// the datalogger tells a restarted reactor from a reconnecting thread
    /// by it.
    #[serde(default)]
    pub instance_id: u64,
}

/// The body of the server's answer to a hello (a reply with request id 0).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HelloReply {
    /// The server's build version.
    pub version: String,
    /// Random per process start: a change tells the client the server
    /// restarted.
    pub instance_id: u64,
}

/// Why the queue refused a request (the body of a reply with status
/// [`Status::Refused`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefuseReason {
    /// The deadline passed before the request was dispatched or its turn
    /// came; it was not run.
    Expired,
    /// The server is overloaded (for handlers that bound their queues).
    Busy,
    /// The request or the reply is larger than [`MAX_MESSAGE`].
    TooLarge,
    /// The service has no such command.
    UnknownCommand,
    /// Malformed message, wrong message kind for the command, or a hello
    /// mismatch (then the connection is closed).
    ProtocolError,
    /// The server is shutting down; the request was not run.
    ShuttingDown,
    /// A newer request on the same lease was already applied (per-lease
    /// sequence number, proposal 12.1).
    Stale,
    /// The handler dropped its responder without answering (or panicked).
    /// The outcome is unknown.
    Dropped,
}

/// A refusal: the reason and a human-readable detail.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// Why.
    pub reason: RefuseReason,
    /// Details for logs; may be empty.
    pub detail: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.reason)?;
        if !self.detail.is_empty() {
            write!(f, ": {}", self.detail)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip() {
        let h = RequestHeader {
            kind: MsgKind::Request,
            flags: 0,
            command: 0x1234,
            sender: 42,
            request_id: u64::MAX - 1,
            deadline: -5,
        };
        let m = encode_request(&h, b"abc");
        assert_eq!(m.len(), REQUEST_HEADER + 3);
        match parse(&m).unwrap() {
            Message::Request(h2, b) => {
                assert_eq!(h2, h);
                assert_eq!(b, b"abc");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn reply_round_trip_and_checks() {
        let h = ReplyHeader {
            kind: MsgKind::Reply,
            status: Status::DomainError,
            command: 7,
            sender: 1,
            request_id: 9,
        };
        let mut m = encode_reply(&h, b"xy");
        match parse(&m).unwrap() {
            Message::Reply(h2, b) => {
                assert_eq!(h2, h);
                assert_eq!(b, b"xy");
            }
            other => panic!("{other:?}"),
        }
        m.push(0);
        assert!(matches!(parse(&m), Err(WireError::Length { .. })));
        m.pop();
        m[5] = 9;
        assert_eq!(parse(&m).unwrap_err(), WireError::Status(9));
        m[4] = 77;
        assert_eq!(parse(&m).unwrap_err(), WireError::Kind(77));
        assert_eq!(parse(&m[..3]).unwrap_err(), WireError::Short(3));
    }
}
