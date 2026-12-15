//! Scanning and routing (docs/hal.md, "Scan"; docs/design.md, "Reactor identity").

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chibio_api::backend::{Backend, BackendError, SlotBackend};
use chibio_api::hal::{FaultReason, HalError, HalResult, ReactorState, SlotStatus};
use chibio_api::limits::{MAX_EVENT_TEXT, cut_text};
use chibio_api::{DeviceId, Slot};

use crate::Inner;
use crate::oneshot::OneShot;
use crate::state::{Device, SlotKind};

/// What a scan should do.
#[derive(Clone, Debug, Default)]
pub(crate) struct ScanReq {
    /// Only these slots (`None`: all).
    pub only: Option<Vec<Slot>>,
    /// Probe these quarantined slots even if their back-off has not elapsed.
    pub force_probe: Vec<Slot>,
    /// Re-initialise every device found, even Ready ones in the same slot
    /// (after the watchdog was stopped: every reactor lost power).
    pub force_reinit: bool,
    /// Run even while bus traffic is paused (the re-initialisation scan
    /// after the watchdog resumed).
    pub ignore_pause: bool,
    /// Trust the first probe: a Ready reactor that answers "empty" is
    /// declared gone at once. Otherwise (the default)
    /// it must stay silent for `scan_confirm_probes` more probes spaced
    /// `scan_confirm_delay` apart, so one bad millisecond during the
    /// periodic scan cannot pause a running reactor. The jam path (`BusJam`)
    /// is never delayed.
    pub immediate: bool,
}

impl ScanReq {
    pub fn all() -> Self {
        ScanReq::default()
    }
}

/// Result of probing one slot.
#[derive(Debug)]
enum Probe {
    Empty,
    Id(DeviceId),
    Unidentified(String),
    Jam(String),
    Failed(BackendError),
}

/// A slot's detail text, cut to `MAX_EVENT_TEXT` where it is made.
fn text(mut s: String) -> String {
    cut_text(&mut s, MAX_EVENT_TEXT);
    s
}

fn probe<S: SlotBackend>(sb: &mut S) -> Probe {
    match sb.probe() {
        Ok(false) | Err(BackendError::NoDevice { .. }) => Probe::Empty,
        Ok(true) => match sb.read_device_id() {
            Ok(id) => Probe::Id(id),
            Err(BackendError::BusJam { detail }) => Probe::Jam(detail),
            Err(e @ BackendError::Mux { .. }) => Probe::Failed(e),
            Err(e) => Probe::Unidentified(text(format!("device id unreadable: {e}"))),
        },
        Err(BackendError::BusJam { detail }) => Probe::Jam(detail),
        Err(e) => Probe::Failed(e),
    }
}

/// Ends the running scan when dropped: clears `st.scan` and releases anyone
/// who joined it (with an error if no result was set).
struct ScanGuard<'a, B: Backend> {
    inner: &'a Inner<B>,
    os: Arc<OneShot<HalResult<Vec<SlotStatus>>>>,
}

impl<B: Backend> Drop for ScanGuard<'_, B> {
    fn drop(&mut self) {
        self.inner.lock().scan = None;
        self.os.set(Err(HalError::Internal {
            message: "scan aborted".into(),
        }));
    }
}

impl<B: Backend> Inner<B> {
    /// Runs a scan. With `coalesce`, a call made while another scan runs
    /// returns that scan's result; otherwise it waits and runs its own.
    pub(crate) fn run_scan(
        self: &Arc<Self>,
        req: ScanReq,
        coalesce: bool,
    ) -> HalResult<Vec<SlotStatus>> {
        loop {
            let mine = {
                let mut st = self.lock();
                if st.shutting_down {
                    return Err(HalError::Unavailable {
                        message: "HAL is shutting down".into(),
                    });
                }
                if st.paused && !req.ignore_pause {
                    return Err(crate::paused_error());
                }
                match st.scan.clone() {
                    Some(running) => Err(running),
                    None => {
                        let os = OneShot::new();
                        st.scan = Some(os.clone());
                        Ok(os)
                    }
                }
            };
            match mine {
                Err(running) => {
                    let r = running.wait_clone(&*self.clock);
                    if coalesce {
                        return r;
                    }
                }
                Ok(os) => {
                    // The guard clears `st.scan` even if `do_scan` unwinds
                    // else every later scan would join a
                    // scan that never ends.
                    let guard = ScanGuard { inner: self, os };
                    let r = self.do_scan(&req);
                    guard.os.set(r.clone());
                    return r;
                }
            }
        }
    }

    fn do_scan(self: &Arc<Self>, req: &ScanReq) -> HalResult<Vec<SlotStatus>> {
        let now = self.now();
        let targets: Vec<Slot> = {
            let st = self.lock();
            st.slots
                .iter()
                .filter(|(s, _)| req.only.as_ref().is_none_or(|o| o.contains(s)))
                .filter(|(s, k)| match k {
                    SlotKind::Jammed { next_probe, .. } => {
                        req.force_probe.contains(s) || *next_probe <= now
                    }
                    _ => true,
                })
                .map(|(s, _)| *s)
                .collect()
        };
        // 1. Probe in parallel on the executors.
        let mut results = self.probe_slots(&targets)?;
        // 1a. Another ID than the slot's device had may be a misread: read it
        // two more times (the last answer counts, the old ID at once).
        for _ in 0..2 {
            let changed: Vec<(Slot, DeviceId, DeviceId)> = {
                let st = self.lock();
                results
                    .iter()
                    .filter_map(|(s, p)| match (p, st.slots.get(s)) {
                        (Probe::Id(new), Some(SlotKind::Device(old))) if new != old => Some((*s, old.clone(), new.clone())),
                        _ => None,
                    })
                    .collect()
            };
            if changed.is_empty() {
                break;
            }
            for (slot, old, new) in &changed {
                tracing::warn!(%slot, %old, %new, "the device ID changed: reading it again");
            }
            let slots: Vec<Slot> = changed.iter().map(|c| c.0).collect();
            for (s, p) in self.probe_slots(&slots)? {
                if let Some(r) = results.iter_mut().find(|(x, _)| *x == s) {
                    r.1 = p;
                }
            }
        }
        // 1b. A Ready reactor that did not answer is probed again after a
        // short delay before it is declared gone.
        // Whatever answers later replaces the first result; only silence on
        // every probe leaves it `Empty`.
        if !req.immediate {
            for _ in 0..self.opts.scan_confirm_probes {
                let suspects: Vec<Slot> = {
                    let st = self.lock();
                    // A device that answered in another slot has moved, it
                    // is not missing: nothing to confirm.
                    let seen: Vec<&DeviceId> = results
                        .iter()
                        .filter_map(|(_, p)| if let Probe::Id(id) = p { Some(id) } else { None })
                        .collect();
                    results
                        .iter()
                        .filter(|(s, p)| {
                            matches!(p, Probe::Empty)
                                && matches!(st.slots.get(s), Some(SlotKind::Device(id))
                                    if !seen.contains(&id)
                                        && st.devices.get(id).is_some_and(|d| d.is_ready()))
                        })
                        .map(|(s, _)| *s)
                        .collect()
                };
                if suspects.is_empty() {
                    break;
                }
                tracing::info!(?suspects, "Ready reactor did not answer the probe: confirming");
                self.clock.sleep(self.opts.scan_confirm_delay);
                {
                    let st = self.lock();
                    if st.shutting_down {
                        return Err(HalError::Unavailable {
                            message: "HAL is shutting down".into(),
                        });
                    }
                    if st.paused && !req.ignore_pause {
                        return Err(crate::paused_error());
                    }
                }
                for (s, p) in self.probe_slots(&suspects)? {
                    if let Some(r) = results.iter_mut().find(|(x, _)| *x == s) {
                        r.1 = p;
                    }
                }
            }
        }

        // 2.–4. Update the routing table.
        let mut waits = Vec::new();
        {
            let mut st = self.lock();
            let now = self.now();
            let mut found: BTreeMap<DeviceId, Vec<Slot>> = BTreeMap::new();
            for (s, k) in &st.slots {
                if !targets.contains(s) {
                    if let SlotKind::Device(id) = k {
                        found.entry(id.clone()).or_default().push(*s);
                    }
                }
            }
            let mut kept: BTreeSet<Slot> = BTreeSet::new();
            for (s, p) in results {
                match p {
                    Probe::Empty => {
                        st.slots.insert(s, SlotKind::Empty);
                    }
                    Probe::Id(id) => {
                        // Identified again, but its init may still fail
                        // (jam again): only a successful init confirms the
                        // off.
                        found.entry(id).or_default().push(s)
                    }
                    Probe::Unidentified(detail) => {
                        tracing::warn!(slot = %s, detail, "unidentified reactor");
                        st.slots.insert(s, SlotKind::Unidentified(detail));
                    }
                    Probe::Jam(_) => {
                        // Already quarantined by the probe job (`on_jam`).
                        kept.insert(s);
                    }
                    Probe::Failed(e) => {
                        kept.insert(s);
                        let prev = st.slots.get(&s).cloned();
                        match (&e, prev) {
                            (BackendError::Mux { .. }, _) => {
                                st.bus_unusable_since.get_or_insert(now);
                            }
                            (_, Some(SlotKind::Jammed { .. })) => {
                                st.jam_slot(
                                    s,
                                    &e.to_string(),
                                    now,
                                    &self.opts.jam_backoff,
                                    &self.cfg.safety,
                                );
                            }
                            (_, Some(SlotKind::Device(id))) => {
                                if let Some(d) = st.devices.get_mut(&id) {
                                    d.consecutive_failures += 1;
                                    if d.is_ready()
                                        && d.consecutive_failures >= self.cfg.fault_after_failures
                                    {
                                        let hazard = d
                                            .fault(
                                                FaultReason::OperationFailures {
                                                    consecutive: d.consecutive_failures,
                                                    last_error: e.to_string(),
                                                },
                                                now,
                                            )
                                            .hazard(now, &self.cfg.safety);
                                        if let Some(g) = hazard {
                                            st.mark_unconfirmed(s, now, g, "probe failures");
                                        }
                                        waits.push(self.all_off_job(s));
                                    }
                                }
                            }
                            _ => {
                                st.slots.insert(
                                    s,
                                    SlotKind::Unidentified(text(format!("probe failed: {e}"))),
                                );
                            }
                        }
                    }
                }
            }
            // Duplicates: fault the device, mark every slot involved.
            for (id, slots) in found.iter().filter(|(_, v)| v.len() > 1) {
                tracing::warn!(device = %id, ?slots, "duplicate device id");
                for s in slots {
                    st.slots.insert(*s, SlotKind::Duplicate(id.clone()));
                    waits.push(self.all_off_job(*s));
                }
                let d = st
                    .devices
                    .entry(id.clone())
                    .or_insert_with(|| Device::new(id.clone(), self.hub.clone()));
                let reason = FaultReason::DuplicateId {
                    slots: slots.clone(),
                };
                let mut hazard = None;
                if d.state
                    != (ReactorState::Faulted {
                        reason: reason.clone(),
                    })
                {
                    hazard = d.fault(reason, now).hazard(now, &self.cfg.safety).zip(d.slot);
                }
                d.slot = None;
                d.init_pending = false;
                // The all-off jobs above cover every slot involved.
                if let Some((g, old)) = hazard {
                    st.mark_unconfirmed(old, now, g, "duplicate device id");
                }
            }
            // Devices no longer found → Absent (leases kept until they
            // expire). A probe can miss a powered reactor (NACKs, a dead ID
            // chip): hazardous outputs need a confirmed off, else a power
            // cycle (docs/hal.md, "Dropped output bookkeeping needs a confirmed off").
            let mut gone = Vec::new();
            for d in st.devices.values_mut() {
                if let Some(s) = d.slot {
                    if targets.contains(&s) && !kept.contains(&s) && !found.contains_key(&d.id) {
                        tracing::info!(device = %d.id, slot = %s, "reactor gone");
                        d.state = ReactorState::Absent;
                        d.slot = None;
                        gone.push((s, d.reset_outputs().hazard(now, &self.cfg.safety)));
                        d.complete_pending(None, now);
                        d.init_pending = false;
                        d.pass_pending = false;
                    }
                }
            }
            for (s, hazard) in gone {
                if let Some(g) = hazard {
                    st.mark_unconfirmed(s, now, g, "reactor gone with outputs on");
                    waits.push(self.all_off_job(s));
                }
            }
            // Unique IDs: route; initialise if new, moved or not Ready. Jobs
            // are queued while the lock is held, so they run before any
            // operation routed to the new slot afterwards.
            for (id, slots) in found.iter().filter(|(_, v)| v.len() == 1) {
                let s = slots[0];
                if !targets.contains(&s) {
                    continue;
                }
                st.slots.insert(s, SlotKind::Device(id.clone()));
                let d = st
                    .devices
                    .entry(id.clone())
                    .or_insert_with(|| Device::new(id.clone(), self.hub.clone()));
                let needs = !d.is_ready() || d.slot != Some(s) || req.force_reinit;
                if d.slot.is_some_and(|old| old != s) {
                    tracing::info!(device = %id, from = ?d.slot, to = %s, "reactor moved");
                }
                d.slot = Some(s);
                if needs {
                    d.init_pending = true;
                    // `init` zeroes every channel and confirms the off; if it
                    // fails, the fault path tries an all-off.
                    if let Some(g) = d.reset_outputs().hazard(now, &self.cfg.safety) {
                        st.mark_unconfirmed(s, now, g, "re-initialisation");
                    }
                    let id2 = id.clone();
                    waits.push(self.submit_slot(s, "init", false, move |inner, sb| {
                        inner.init_device(sb, s, &id2).map_err(|e| match e {
                            crate::OpError::Hal(h) => h,
                            crate::OpError::Backend(b) => HalError::Bus {
                                message: b.to_string(),
                            },
                            crate::OpError::Fault(r) => HalError::Faulted {
                                device_id: id2.clone(),
                                reason: r,
                            },
                        })
                    }));
                }
            }
        }
        for w in waits {
            if let Err(HalError::Unavailable { message }) = self.wait(&w) {
                return Err(HalError::Unavailable { message });
            }
        }
        let now = self.now();
        Ok(self.lock().slot_statuses(now))
    }

    /// Probes `slots` in parallel on their executors.
    fn probe_slots(self: &Arc<Self>, slots: &[Slot]) -> HalResult<Vec<(Slot, Probe)>> {
        let jobs: Vec<_> = slots
            .iter()
            .map(|s| {
                let s = *s;
                let was_jammed = self.slot_jammed(s);
                (
                    s,
                    self.submit_slot(s, "probe", false, move |inner, sb| {
                        // A job ahead of this one may have jammed the slot
                        // since the scan chose it: do not select it again
                        // unless this probe was meant for a quarantined slot.
                        if !was_jammed && inner.slot_jammed(s) {
                            return Ok(Probe::Jam("quarantined while the probe was queued".into()));
                        }
                        let p = probe(sb);
                        if let Probe::Jam(detail) = &p {
                            // Handled here, on the executor: the emergency
                            // off needs the slot backend.
                            inner.on_jam(s, detail, sb);
                        }
                        if !matches!(p, Probe::Failed(_) | Probe::Jam(_)) {
                            inner.lock().bus_works();
                        }
                        Ok(p)
                    }),
                )
            })
            .collect();
        let mut results = Vec::new();
        for (s, j) in jobs {
            results.push((s, self.wait(&j)?));
        }
        Ok(results)
    }

    fn all_off_job(self: &Arc<Self>, slot: Slot) -> Arc<OneShot<HalResult<()>>> {
        // The caller marked a hazardous slot `unconfirmed_off` already.
        self.submit_slot(slot, "all_off", true, move |inner, sb| {
            // Not a quarantined slot; the jam path covers it.
            if inner.slot_jammed(slot) {
                return Ok(());
            }
            if let Err(BackendError::BusJam { detail }) = inner.off_or_escalate(sb, slot, None, "scan") {
                inner.on_jam(slot, &detail, sb);
            }
            Ok(())
        })
    }
}
