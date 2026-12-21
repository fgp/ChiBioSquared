//! The bounds of the command queue and the data stream (docs/design.md,
//! "Limits"; docs/rpc-methods.md). There are no per-field bounds: a
//! message that doesn't fit [`MAX_MESSAGE`] fails where it is encoded (a
//! call gets a local `TooLarge` error, a one-way message is dropped with a
//! warning, a reply that doesn't fit drops the connection). Lists that
//! really exceed it (a reactor's state, resume chunks, `wait_events`,
//! the manager's pages) are split. Free texts are cut where they are made
//! ([`MAX_EVENT_TEXT`]).

use std::time::Duration;

/// The largest message on the command queue, header included (one page).
///
/// The transport's limit (`chibio_cq::wire::MAX_MESSAGE` is this
/// constant).
pub const MAX_MESSAGE: usize = 4 * 1024;

/// Every free text, cut where it is made: event texts, error texts in
/// replies, the texts in health and info.
pub const MAX_EVENT_TEXT: usize = 1024;

/// Active simulated faults (`fault_inject` refuses more; sim and tests
/// only).
pub const MAX_ACTIVE_FAULTS: usize = 16;

/// The unsent events a data-stream sender keeps while it can't send, in
/// encoded bytes (per sender). Beyond it new events are dropped and
/// counted (docs/datasink.md 4, 5.4).
pub const MAX_UNSENT_EVENT_BYTES: usize = 32 * 1024;

/// The datalogger's one byte bound: its queue, every device's held items
/// and everything not yet committed. When full it keeps reading the
/// senders, drops new events and history rows and counts them
/// (`records_lost`); a connection's held values replace each other.
pub const MAX_HELD_BYTES: usize = 4 * 1024 * 1024;

/// The longest time from a change of a reactor's state to the checkpoint
/// after it.
pub const CHECKPOINT_DELAY: Duration = Duration::from_secs(1);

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
    }
}
