//! The message bounds of phase B (docs/proposal-rpc-redesign.md 4.2;
//! docs/rpc-methods.md, "Key types"). Every message type on the command
//! queue is below [`MAX_MESSAGE`] by construction: each is of fixed shape,
//! or a list filled item by item where the largest item plus its envelope
//! fits. The bounds below are checked, and texts cut, where data enter the
//! stack, never by cutting a message. The packages that check a bound use
//! these constants; the size test (`chibio-cq`, `tests/message_sizes.rs`)
//! measures the encodings against them.
//!
//! The values are the proposed ones (proposal 14) until the size test of
//! WP13b3 has settled them.

use std::time::Duration;

/// The largest message on the command queue, header included (one page).
///
/// Phase B's value. The transport still allows phase A's 64 KiB
/// (`chibio_cq::wire::MAX_MESSAGE`) until WP13b3 switches it to this
/// constant, once every message fits.
pub const MAX_MESSAGE: usize = 4 * 1024;

/// One encoded value (MessagePack, [`PlainValue::encoded_len`](crate::stream::PlainValue::encoded_len)):
/// checked by `set_value`, `manual_set` (`InvalidArgument`) and a script's
/// write (a script error).
pub const MAX_VALUE_BYTES: usize = 2 * 1024;

/// One key (`var/…`, `script/…/…`, `run/…`, `status/…`, …), in bytes:
/// checked where the key is created (at load for declared keys, at run
/// time for dynamic ones).
pub const MAX_KEY_BYTES: usize = 128;

/// A key's metadata free texts together
/// ([`Meta::text_bytes`](crate::stream::Meta::text_bytes)): checked where
/// declared (a script error at load).
pub const MAX_META_TEXT: usize = 512;

/// Every free text, cut where it is made: event texts, error texts in
/// replies, the texts in health and info. An event's texts together are at
/// most this ([`EventRecord::text_bytes`](crate::stream::EventRecord::text_bytes)).
pub const MAX_EVENT_TEXT: usize = 1024;

/// The keys of one script: its `script/` fields and its `run/` keys
/// (timers, last runs).
pub const MAX_KEYS_PER_SCRIPT: usize = 256;

/// Pending one-shots and queued events of one script, in memory only
/// (proposal 8: not keys, not sent, not resumed).
pub const MAX_PENDING_PER_SCRIPT: usize = 100;

/// Scripts of one reactor: checked by the manager (`validate_config`,
/// create, `add_device`), together with the encoded size of `join` and the
/// run configuration.
pub const MAX_SCRIPTS_PER_REACTOR: usize = 16;

/// A lease holder's name, in bytes (`acquire`: `InvalidArgument`).
pub const MAX_HOLDER_NAME: usize = 64;

/// Completions in one HAL `wait_events` answer; the rest come with the
/// next call, at once (it continues after the last `seq`).
pub const MAX_EVENTS_PER_WAIT: usize = 16;

/// Active simulated faults (`fault_inject` refuses more; sim and tests
/// only).
pub const MAX_ACTIVE_FAULTS: usize = 16;

/// The devices listed in a datalogger `FlushReport`; the rest are counted.
/// Also the number of devices a `ListenRequest` is sized for.
pub const MAX_BOARD_DEVICES: usize = 32;

/// The unsent events a data-stream sender keeps while it can't send, in
/// encoded bytes (per sender). Beyond it new events are dropped and
/// counted (`records_lost`).
pub const MAX_UNSENT_EVENT_BYTES: usize = 256 * 1024;

/// The datalogger's one byte bound: its queue, every device's held items
/// and everything not yet committed. When full it stops reading the
/// senders.
pub const MAX_HELD_BYTES: usize = 4 * 1024 * 1024;

/// The longest time from a change of a reactor's state to the checkpoint
/// after it.
pub const CHECKPOINT_DELAY: Duration = Duration::from_secs(1);

/// A bound that a value, key or text exceeds.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{what} is {len} bytes, at most {max} allowed")]
pub struct BoundError {
    /// What was measured (`"key"`, `"value"`, `"metadata texts"`, …).
    pub what: &'static str,
    /// Its size.
    pub len: usize,
    /// The bound.
    pub max: usize,
}

impl BoundError {
    /// `Ok` if `len <= max`.
    pub fn check(what: &'static str, len: usize, max: usize) -> Result<(), BoundError> {
        if len <= max { Ok(()) } else { Err(BoundError { what, len, max }) }
    }
}

/// Cuts `s` to at most `max` bytes, at a character boundary. Returns
/// whether it cut. For the texts bounded by [`MAX_EVENT_TEXT`], cut where
/// they are made.
pub fn cut_text(s: &mut String, max: usize) -> bool {
    if s.len() <= max {
        return false;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_text_at_char_boundary() {
        let mut s = "aä".to_string(); // 1 + 2 bytes
        assert!(cut_text(&mut s, 2));
        assert_eq!(s, "a");
        let mut s = "abc".to_string();
        assert!(!cut_text(&mut s, 3));
        assert_eq!(s, "abc");
        assert!(BoundError::check("key", 129, MAX_KEY_BYTES).is_err());
        assert!(BoundError::check("key", 128, MAX_KEY_BYTES).is_ok());
    }
}
