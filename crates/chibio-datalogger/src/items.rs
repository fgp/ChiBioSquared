//! Stream items as the board hands them to subscribers: shared and encoded
//! at most once (design.md 7.7). The splitting below the message limit is
//! `chibio_cq::batch` (`values_items`, `events_items`).

use std::sync::{Arc, OnceLock};

use chibio_api::ids::DeviceId;
use chibio_api::stream::StreamItem;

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

    /// The device the item is about (`None` for the system's items and the
    /// stream's own).
    pub fn device(&self) -> Option<&DeviceId> {
        match &self.item {
            StreamItem::Reset | StreamItem::Start { .. } => None,
            StreamItem::Values { device, .. } | StreamItem::Events { device, .. } => device.as_ref(),
            StreamItem::DeviceStart(d) => Some(&d.device),
            StreamItem::Checkpoint(c) => Some(&c.device),
            StreamItem::History(h) => Some(&h.device),
            StreamItem::Committed { device, .. }
            | StreamItem::Connection { device, .. }
            | StreamItem::Cleared { device, .. } => Some(device),
        }
    }
}

/// What a subscriber's [`deliver`](Subscriber::deliver) reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Taken (sent or queued).
    Sent,
    /// The subscriber's buffer is full (`EAGAIN`): the datalogger drops it
    /// (the client listens again with what it has).
    Full,
    /// The client is gone.
    Closed,
}

/// The transport's end of one subscription. The board calls
/// [`deliver`](Self::deliver) for every live item in order, under the
/// board's lock: it must not block. Anything but [`Delivery::Sent`] ends
/// the subscription: the board drops the subscriber, which closes the
/// connection. [`deliver_start`](Self::deliver_start) sends an item of the
/// stream's start, outside the lock, with retries.
pub trait Subscriber: Send {
    fn deliver(&mut self, item: &Arc<Item>) -> Delivery;

    /// An item of the start: may wait (design.md 7.7: on `EAGAIN` sleep
    /// 10 ms and send again, give up after 5 s without progress), but not
    /// past `deadline`, the end of the whole start's time.
    fn deliver_start(&mut self, item: &Arc<Item>, deadline: std::time::Instant) -> Delivery {
        let _ = deadline;
        self.deliver(item)
    }
}
