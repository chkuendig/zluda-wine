// SPDX-License-Identifier: MIT OR Apache-2.0
//! Process-wide diagnostic write issuance. This module never orders CUDA work.
use crate::{joint_trace as trace, unixlib};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

include!("joint_coverage_ids.rs");

const UNKNOWN_CALL: u64 = 1;
const OPAQUE_TABLE_OR_CALLBACK: u64 = 2;
const WOW64: u64 = 4;
const COUNTER_OVERFLOW: u64 = 8;

static SEQUENCE: AtomicU64 = AtomicU64::new(0);
static ACTIVE: AtomicU64 = AtomicU64::new(0);
static UNPROVEN: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
pub(super) struct Snapshot {
    sequence: u64,
    quiet: bool,
    unproven: u64,
}

pub(super) fn snapshot() -> Option<Snapshot> {
    if !trace::enabled() { return None; }
    let sequence = SEQUENCE.load(SeqCst);
    let active_before = ACTIVE.load(SeqCst);
    let unproven = UNPROVEN.load(SeqCst);
    let active_after = ACTIVE.load(SeqCst);
    let latest = SEQUENCE.load(SeqCst);
    Some(Snapshot { sequence, quiet: sequence == latest && active_before == 0 && active_after == 0, unproven })
}

fn taint(reason: u64, id: u64) {
    let old = UNPROVEN.fetch_or(reason, SeqCst);
    if old & reason == 0 {
        let time = trace::now();
        trace::emit(44, id, time, time, reason, 0);
    }
}

pub(super) struct Issuer;
impl Drop for Issuer {
    fn drop(&mut self) { ACTIVE.fetch_sub(1, SeqCst); }
}

fn enter() -> Issuer {
    ACTIVE.fetch_add(1, SeqCst);
    Issuer
}

pub(super) fn wow64(opcode: u32) -> Option<Issuer> {
    if !trace::enabled() { return None; }
    let issuer = enter();
    taint(WOW64, u64::from(opcode));
    Some(issuer)
}

pub(super) fn before(call: &unixlib::Call) -> Option<Issuer> {
    use crate::{callback_protocol, context_protocol, dark_protocol, graphics_relay_protocol, luid_protocol};
    if !trace::enabled() { return None; }
    let id = call.function;
    if matches!(id, 0 | unixlib::HAS_SYMBOL | graphics_relay_protocol::CALL | luid_protocol::UUID |
        context_protocol::INITIALIZE | dark_protocol::GET | dark_protocol::LEGACY_QUERY) ||
        DECLARED_NON_WRITES.binary_search(&id).is_ok() {
        return None;
    }

    let issuer = enter();
    if KNOWN_WRITES.binary_search(&id).is_ok() {
        if SEQUENCE.fetch_update(SeqCst, SeqCst, |value| value.checked_add(1)).is_err() {
            taint(COUNTER_OVERFLOW, id);
        }
    } else if id == dark_protocol::CALL || (callback_protocol::ALLOC..=callback_protocol::REENTER).contains(&id) {
        taint(OPAQUE_TABLE_OR_CALLBACK, id);
    } else {
        taint(UNKNOWN_CALL, id);
    }
    Some(issuer)
}

pub(super) const PUBLISH: u64 = 1;
pub(super) const WRITE_DISCARD: u64 = 2;
pub(super) const LOST_OR_FAILED: u64 = 4;
pub(super) const AMBIGUOUS: u64 = 8;
pub(super) const WRITE_ISSUED: u64 = 16;
pub(super) const COVERAGE_VETO: u64 = 32;

pub(super) fn verdict(
    map: Option<Snapshot>, decision: Option<Snapshot>, after: Option<Snapshot>, same_owner: bool,
) -> u64 {
    let (Some(map), Some(decision), Some(after)) = (map, decision, after) else { return AMBIGUOUS };
    let mut flags = 0;
    if !same_owner || !map.quiet || !decision.quiet || !after.quiet { flags |= AMBIGUOUS; }
    if map.sequence != decision.sequence || decision.sequence != after.sequence { flags |= WRITE_ISSUED; }
    let unproven = map.unproven | decision.unproven | after.unproven;
    if unproven != 0 { flags |= COVERAGE_VETO | (unproven << 6); }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covered_and_uncovered_windows() {
        let clean = Some(Snapshot { sequence: 42, quiet: true, unproven: 0 });
        let write = clean.map(|mut value| { value.sequence += 1; value });
        let busy = clean.map(|mut value| { value.quiet = false; value });
        let unproven = clean.map(|mut value| { value.unproven = UNKNOWN_CALL; value });
        assert_eq!(verdict(clean, clean, clean, true), 0);
        assert_eq!(verdict(clean, clean, write, true), WRITE_ISSUED);
        assert_eq!(verdict(clean, busy, clean, true), AMBIGUOUS);
        assert_eq!(verdict(clean, unproven, clean, true), COVERAGE_VETO | (UNKNOWN_CALL << 6));
        assert_eq!(verdict(clean, clean, clean, false), AMBIGUOUS);
        assert_eq!(verdict(None, clean, clean, true), AMBIGUOUS);
    }

    #[test]
    fn known_write_prefixes_are_classified() {
        for name in ["cuLaunchKernel", "cuLaunchKernel_ptsz", "cuGraphLaunch", "cuMemcpy2DAsync_v2", "cuMemsetD32_v2"] {
            assert!(KNOWN_WRITES.binary_search(&unixlib::function_id(name)).is_ok(), "{name}");
        }
        assert!(DECLARED_NON_WRITES.binary_search(&unixlib::function_id("cuMemAllocManaged")).is_err());
    }
}
