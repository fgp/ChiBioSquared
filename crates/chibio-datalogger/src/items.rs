//! Stream items as the board hands them to subscribers: shared, encoded at
//! most once, and split so that each stays well below the command queue's
//! message limit (docs/proposal-rpc-redesign.md, 6.1, "Item size").

use std::sync::{Arc, OnceLock};

use chibio_api::data::Record;
use chibio_api::ids::DeviceId;
use chibio_store_read::{StatePublish, StreamItem};
use serde::Serialize;

/// The command queue's message limit (64 KiB, decided without fragments).
pub const MAX_MESSAGE: usize = 64 * 1024;

/// Target size of one encoded item: half the message limit, which leaves
/// room for the header and for the estimate being off.
pub const MAX_ITEM_BYTES: usize = MAX_MESSAGE / 2;

/// Fixed part of an item's encoding beyond its records or variables (the
/// variant name, the device id, map and array headers), generously.
const ITEM_OVERHEAD: usize = 256;

/// The size of `v` in the command queue's codec (MessagePack with named
/// fields, decision Q4). Unencodable values count as zero: they will fail in
/// the transport anyway.
pub fn encoded_len<T: Serialize + ?Sized>(v: &T) -> usize {
    rmp_serde::to_vec_named(v).map_or(0, |b| b.len())
}

/// One stream item, shared by every subscriber it goes to. The transport
/// encodes it once ([`encoded`](Self::encoded)); the same bytes go to every
/// subscriber.
#[derive(Debug)]
pub struct Item {
    item: StreamItem,
    encoded: OnceLock<Vec<u8>>,
}

impl Item {
    pub fn new(item: StreamItem) -> Arc<Item> {
        Arc::new(Item { item, encoded: OnceLock::new() })
    }

    pub fn get(&self) -> &StreamItem {
        &self.item
    }

    /// The item's encoding, made by `encode` on the first call only.
    pub fn encoded(&self, encode: impl FnOnce(&StreamItem) -> Vec<u8>) -> &[u8] {
        self.encoded.get_or_init(|| encode(&self.item))
    }

    /// The device the item is about (`None` for `Start` and `System`).
    pub fn device(&self) -> Option<&DeviceId> {
        match &self.item {
            StreamItem::Start { .. } | StreamItem::System(_) => None,
            StreamItem::State(s) => Some(&s.device),
            StreamItem::Records { device, .. }
            | StreamItem::Committed { device, .. }
            | StreamItem::Connection { device, .. }
            | StreamItem::Gone { device } => Some(device),
        }
    }
}

/// `Records` items for `records` (in `seq` order), each below
/// [`MAX_ITEM_BYTES`]. A single record above that limit goes alone (the
/// reactor's own message limit bounds it).
pub fn records_items(device: &DeviceId, records: &[Record]) -> Vec<StreamItem> {
    chunks(records, MAX_ITEM_BYTES)
        .into_iter()
        .map(|c| StreamItem::Records { device: device.clone(), records: c.to_vec() })
        .collect()
}

/// `State` items for `state`, each below [`MAX_ITEM_BYTES`]. The first one
/// carries `full` and the status; the rest are deltas of the same version,
/// so a client applying them in order ends with the whole state.
pub fn state_items(state: StatePublish) -> Vec<StreamItem> {
    if encoded_len(&state) + ITEM_OVERHEAD <= MAX_ITEM_BYTES {
        return vec![StreamItem::State(Box::new(state))];
    }
    let StatePublish { device, version, full, variables, status, script_states } = state;
    let budget = MAX_ITEM_BYTES.saturating_sub(encoded_len(&status));
    let mut parts: Vec<(Vec<_>, Vec<_>)> = chunks(&variables, budget).into_iter().map(|c| (c.to_vec(), Vec::new())).collect();
    parts.extend(chunks(&script_states, budget).into_iter().map(|c| (Vec::new(), c.to_vec())));
    if parts.is_empty() {
        parts.push((Vec::new(), Vec::new()));
    }
    let mut status = status;
    parts
        .into_iter()
        .enumerate()
        .map(|(i, (variables, script_states))| {
            StreamItem::State(Box::new(StatePublish {
                device: device.clone(),
                version,
                full: full && i == 0,
                variables,
                status: status.take(),
                script_states,
            }))
        })
        .collect()
}

/// Splits `xs` into runs whose encoded size plus [`ITEM_OVERHEAD`] stays
/// within `budget` (each run has at least one element).
fn chunks<T: Serialize>(xs: &[T], budget: usize) -> Vec<&[T]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut size = ITEM_OVERHEAD;
    for (i, x) in xs.iter().enumerate() {
        let n = encoded_len(x);
        if i > start && size + n > budget {
            out.push(&xs[start..i]);
            start = i;
            size = ITEM_OVERHEAD;
        }
        size += n;
    }
    if start < xs.len() {
        out.push(&xs[start..]);
    }
    out
}

/// What a subscriber's [`deliver`](Subscriber::deliver) reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Taken (sent or queued).
    Sent,
    /// The subscriber's buffer is full (`EAGAIN`): the datalogger drops it
    /// (the client reconnects and listens again with what it has).
    Full,
    /// The client is gone.
    Closed,
}

/// The transport's end of one subscription. The board calls
/// [`deliver`](Self::deliver) for every item in order, under the board's
/// lock: it must not block (a non-blocking send, or a push into a bounded
/// queue). Anything but [`Delivery::Sent`] ends the subscription: the board
/// drops the subscriber, which closes the connection.
pub trait Subscriber: Send {
    fn deliver(&mut self, item: &Arc<Item>) -> Delivery;
}
