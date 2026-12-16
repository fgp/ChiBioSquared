//! Splitting lists of entries, events and records into messages below
//! phase B's `MAX_MESSAGE` (docs/proposal-rpc-redesign.md 4.2): every list
//! message is filled item by item up to the limit, split between any two
//! items, at least one item per message.
//!
//! The budgets use [`chibio_api::limits::MAX_MESSAGE`] (4 KiB), the
//! transport's [`wire::MAX_MESSAGE`](crate::wire::MAX_MESSAGE).

use chibio_api::ids::DeviceId;
use chibio_api::limits::MAX_MESSAGE;
use chibio_api::stream::{Entry, EventBatch, EventRecord, Record, StreamItem, ValueBatch};
use serde::Serialize;

use crate::codec::{CodecError, encode};
use crate::wire::{REPLY_HEADER, REQUEST_HEADER};

/// The largest request or one-way body under phase B's `MAX_MESSAGE`.
pub const REQUEST_BUDGET: usize = MAX_MESSAGE - REQUEST_HEADER;
/// The largest reply or stream-item body under phase B's `MAX_MESSAGE`.
pub const ITEM_BUDGET: usize = MAX_MESSAGE - REPLY_HEADER;

/// What the `service!` macro's request struct adds around a method's only
/// argument, at most: a one-field map (1 byte) and the argument's name as
/// a short string (at most 31 bytes plus 1).
pub const ONE_ARG_WRAPPER: usize = 33;

/// The most a MessagePack array header grows from the empty list's
/// (1 byte) to any length (5 bytes).
const ARRAY_HEADER_GROWTH: usize = 4;

/// Splits `items` into messages built by `make`, each encoding to at most
/// `budget` bytes, in order, filled greedily. Every message holds at least
/// one item; an item too large to fit even alone gets a message of its own
/// (whose send then fails with `TooLarge`: by construction this doesn't
/// happen, the bounds of [`chibio_api::limits`] make every item fit). No
/// items, no messages.
///
/// `make(Vec::new())` is the envelope; the items must be encoded inside it
/// as one MessagePack array, each exactly as encoded alone (true for a
/// `Vec<T>` field).
pub fn split_into<T: Serialize, M: Serialize>(
    items: Vec<T>,
    budget: usize,
    make: impl Fn(Vec<T>) -> M,
) -> Result<Vec<M>, CodecError> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let envelope = encode(&make(Vec::new()))?.len() + ARRAY_HEADER_GROWTH;
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut used = envelope;
    for item in items {
        let len = encode(&item)?.len();
        if !cur.is_empty() && used + len > budget {
            out.push(make(std::mem::take(&mut cur)));
            used = envelope;
        }
        used += len;
        cur.push(item);
    }
    out.push(make(cur));
    Ok(out)
}

/// `value` messages: a sender's entries in slices, each below phase B's
/// `MAX_MESSAGE` as a one-way request with one argument.
pub fn value_batches(entries: Vec<Entry>) -> Result<Vec<ValueBatch>, CodecError> {
    split_into(entries, REQUEST_BUDGET - ONE_ARG_WRAPPER, |entries| ValueBatch { entries })
}

/// `event` messages: a sender's events in order, each message below phase
/// B's `MAX_MESSAGE` as a one-way request with one argument.
pub fn event_batches(records: Vec<EventRecord>) -> Result<Vec<EventBatch>, CodecError> {
    split_into(records, REQUEST_BUDGET - ONE_ARG_WRAPPER, |records| EventBatch { records })
}

/// `Values` stream items for one device (`None`: the system state).
pub fn values_items(device: Option<DeviceId>, entries: Vec<Entry>) -> Result<Vec<StreamItem>, CodecError> {
    split_into(entries, ITEM_BUDGET, |entries| StreamItem::Values { device: device.clone(), entries })
}

/// `Events` stream items for one device (`None`: the `system` events), in
/// `seq` order.
pub fn events_items(device: Option<DeviceId>, records: Vec<Record>) -> Result<Vec<StreamItem>, CodecError> {
    split_into(records, ITEM_BUDGET, |records| StreamItem::Events { device: device.clone(), records })
}

/// The `resume` chunks of `entries` (proposal 8), in order and numbered
/// from 0, each a request below `MAX_MESSAGE` and at most `max` bytes
/// encoded (at least one entry each).
pub fn resume_chunks(
    experiment: &str,
    generation: u64,
    entries: Vec<Entry>,
    max: usize,
) -> Result<Vec<chibio_api::control::ResumeChunk>, CodecError> {
    use chibio_api::control::ResumeChunk;
    // (The envelope is measured with index 0: up to 4 bytes more later.)
    let budget = max.min(REQUEST_BUDGET - ONE_ARG_WRAPPER) - 4;
    let make = |entries| ResumeChunk { experiment: experiment.to_string(), generation, index: 0, entries };
    let mut chunks = split_into(entries, budget, make)?;
    for (i, c) in chunks.iter_mut().enumerate() {
        c.index = i as u32;
    }
    Ok(chunks)
}

/// The encoded size of `join` with `request` (its argument and the
/// request's wrapper), and whether it fits in one message: the manager's
/// check of a reactor's set of scripts (`validate_config`, create,
/// `add_device`), together with
/// [`MAX_SCRIPTS_PER_REACTOR`](chibio_api::limits::MAX_SCRIPTS_PER_REACTOR).
pub fn join_size(request: &chibio_api::control::JoinRequest) -> Result<usize, CodecError> {
    Ok(encode(request)?.len() + ONE_ARG_WRAPPER)
}

/// Whether [`join_size`] is within [`REQUEST_BUDGET`].
pub fn join_fits(request: &chibio_api::control::JoinRequest) -> bool {
    join_size(request).is_ok_and(|n| n <= REQUEST_BUDGET)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chibio_api::stream::PlainValue;

    #[test]
    fn splits_greedily_and_keeps_order() {
        let entries: Vec<Entry> =
            (0..200).map(|i| Entry::set(format!("var/s.v{i}"), PlainValue::String("x".repeat(100)))).collect();
        let batches = value_batches(entries.clone()).unwrap();
        assert!(batches.len() > 1);
        let mut all = Vec::new();
        for b in &batches {
            assert!(!b.entries.is_empty());
            assert!(encode(b).unwrap().len() + ONE_ARG_WRAPPER <= REQUEST_BUDGET);
            all.extend(b.entries.iter().cloned());
        }
        assert_eq!(all, entries);
        // Greedy: no message could take the next message's first entry.
        for w in batches.windows(2) {
            let mut more = w[0].entries.clone();
            more.push(w[1].entries[0].clone());
            assert!(encode(&ValueBatch { entries: more }).unwrap().len() + ONE_ARG_WRAPPER > REQUEST_BUDGET - 4);
        }
    }

    #[test]
    fn empty_gives_no_message_and_oversized_goes_alone() {
        assert!(value_batches(Vec::new()).unwrap().is_empty());
        let big = Entry::set("var/a.b", PlainValue::String("x".repeat(5000)));
        let small = Entry::set("var/a.c", 1.0);
        let b = value_batches(vec![small.clone(), big.clone(), small.clone()]).unwrap();
        assert_eq!(b.len(), 3);
        assert_eq!(b[1].entries, vec![big]);
    }
}
