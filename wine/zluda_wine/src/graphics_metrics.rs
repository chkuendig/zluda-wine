// SPDX-License-Identifier: MIT OR Apache-2.0
//! Diagnostic-only slots appended to the opt-in stats block.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

// Slot order is part of the diagnostic reader ABI.
#[derive(Clone, Copy)]
pub(crate) enum Span {
    StreamChange, PtdsOwnerChange, Teardown, MapLockWait, MapLockHold,
    UnmapLockWait, UnmapLockHold, Flush, RingWait, SeedFenceWait,
    ReturnEventToSignal, MapBatch, UnmapBatch, ArrayUpload, ArrayDownload, SeedCopySubmit,
    SeedLockWait, SeedLockHold,
}
#[derive(Clone, Copy)]
pub(crate) enum CopyKind { ArrayUpload, ArrayDownload, Scratch, Snapshot, Publish, Seed }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteEvidence { Explicit, Unresolved, NoneObserved }

const SPANS: usize = Span::SeedLockHold as usize + 1;
const COPIES: usize = CopyKind::Seed as usize + 1;
const BUCKETS: usize = 8;
pub(crate) const SLOTS: usize = 3 * (SPANS + COPIES) + 2 * BUCKETS + 6;

#[repr(C)]
struct Aggregate {
    count: AtomicU64,
    total: AtomicU64,
    max: AtomicU64,
}

impl Aggregate {
    fn add(&self, value: u64) {
        self.total.fetch_add(value, Relaxed);
        self.max.fetch_max(value, Relaxed);
        self.count.fetch_add(1, Relaxed);
    }
}

#[repr(C)]
pub(crate) struct Metrics {
    spans: [Aggregate; SPANS],
    copies: [Aggregate; COPIES],
    batches: [[AtomicU64; BUCKETS]; 2],
    unmap_writes: [[AtomicU64; 3]; 2],
}

const _: () = assert!(std::mem::size_of::<Metrics>() == SLOTS * 8);

impl Metrics {
    pub(crate) fn finish(&self, span: Span, started: Instant) {
        let ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.record_ns(span, ns);
    }

    pub(crate) fn record_ns(&self, span: Span, ns: u64) {
        self.spans[span as usize].add(ns);
    }

    pub(crate) fn copy(&self, kind: CopyKind, bytes: u64) {
        self.copies[kind as usize].add(bytes);
    }

    pub(crate) fn batch(&self, unmap: bool, resources: usize) {
        // Exact counts through four, then 5–8, 9–16, and 17+.
        let bucket = match resources {
            0..=4 => resources, 5..=8 => 5, 9..=16 => 6, _ => 7,
        };
        self.batches[usize::from(unmap)][bucket].fetch_add(1, Relaxed);
    }

    pub(crate) fn unmap_write(&self, publish: bool, evidence: WriteEvidence) {
        self.unmap_writes[usize::from(publish)][evidence as usize].fetch_add(1, Relaxed);
    }
}

pub(crate) fn measure<T>(metrics: Option<&Metrics>, span: Span, call: impl FnOnce() -> T) -> T {
    let Some(metrics) = metrics else { return call(); };
    let started = Instant::now();
    let result = call();
    metrics.finish(span, started);
    result
}
