// SPDX-License-Identifier: MIT OR Apache-2.0
//! Stock DXVK release submission on a bridge-owned PE thread.
use super::{call, relay, Resource};
use crate::{
    async_release::{submit_if_live, Disposition, Ticket},
    cuda::{CUerror, CUresult},
    d3d11::vk::SubmissionDevice,
    pe_platform as os,
};
use std::{
    sync::{mpsc, Arc, Mutex, OnceLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const DISPOSITION_LIMIT: Duration = Duration::from_secs(10);
static WORKER: Mutex<Option<Worker>> = Mutex::new(None);

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("ZLUDA_WINE_B1_ASYNC").as_deref() == Ok("1"))
}

pub(super) fn stats() -> bool {
    static STATS: OnceLock<bool> = OnceLock::new();
    enabled() && *STATS.get_or_init(|| std::env::var("ZLUDA_WINE_B1_STATS").as_deref() == Ok("1"))
}

pub(super) unsafe fn sample(kind: u64, start: Option<Instant>, backlog: usize) {
    if let Some(start) = start {
        let ns = start.elapsed().as_nanos() as u64;
        let _ = call(relay::ASYNC_SAMPLE, kind, ns, backlog as u64);
    }
}

struct Batch(u64);

impl Drop for Batch {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe { let _ = call(relay::ASYNC_DISCARD, self.0, 0, 0); }
        }
    }
}

struct Job {
    device: SubmissionDevice,
    batch: Batch,
    ticket: Arc<Ticket>,
    queued_at: Option<Instant>,
}

impl Job {
    unsafe fn run(self) {
        let Self { device, mut batch, ticket, queued_at } = self;
        sample(3, queued_at, 0);
        let result = if ticket.cancelled() {
            Disposition::Cancelled
        } else {
            device.lock(|| submit_if_live(&ticket, || {
                let result = call(relay::ASYNC_SUBMIT, batch.0, 0, 0);
                if result.is_ok() { batch.0 = 0; }
                result.is_ok()
            }))
        };
        drop(batch);
        drop(device);
        // Observing Submitted also proves the stock queue has been unlocked.
        ticket.finish(result);
    }
}

struct Pending {
    ticket: Arc<Ticket>,
    resources: Vec<u64>,
}

struct Worker {
    sender: Option<mpsc::SyncSender<Job>>,
    thread: JoinHandle<()>,
    pending: Vec<Pending>,
    failed: bool,
}

impl Worker {
    unsafe fn start() -> Option<Self> {
        if os::zluda_wine_worker_allowed() == 0 ||
            !os::pin(Worker::start as *const ()) {
            return None;
        }
        let (sender, receiver) = mpsc::sync_channel::<Job>(relay::ASYNC_BATCH_LIMIT);
        let thread = thread::Builder::new().name("zluda-release".into()).spawn(move || {
            for job in receiver { unsafe { job.run(); } }
        }).ok()?;
        Some(Self { sender: Some(sender), thread, pending: Vec::with_capacity(relay::ASYNC_BATCH_LIMIT), failed: false })
    }

    unsafe fn settle(&mut self, deadline: Option<Instant>) -> CUresult {
        self.pending.retain(|pending| {
            let result = match deadline {
                Some(deadline) => Some(pending.ticket.wait(deadline)),
                None => pending.ticket.disposition(),
            };
            match result {
                None => true,
                Some(Disposition::Submitted) => false,
                Some(Disposition::Failed | Disposition::Cancelled) => {
                    quarantine(&pending.resources);
                    self.failed = true;
                    false
                }
            }
        });
        if self.failed {
            for pending in self.pending.drain(..) {
                pending.ticket.finish(Disposition::Cancelled);
                quarantine(&pending.resources);
            }
            // If DXVK is stuck, the running job retains its references until
            // the stock lock returns. Closing the sender lets it then exit.
            self.sender.take();
            Err(CUerror::UNKNOWN)
        } else {
            Ok(())
        }
    }
}

pub(super) unsafe fn quarantine(resources: &[u64]) {
    for &id in resources {
        let _ = call(relay::ASYNC_QUARANTINE, id, 0, 0);
    }
}

// The caller owns the PE registry lease. A worker never acquires that lease,
// touches its nodes, or borrows any of the caller's argument storage.
pub(super) unsafe fn can_admit() -> Result<bool, CUerror> {
    let mut slot = WORKER.lock().map_err(|_| CUerror::UNKNOWN)?;
    if slot.is_none() { *slot = Worker::start(); }
    let Some(worker) = slot.as_mut() else { return Ok(false); };
    worker.settle(None)?;
    Ok(worker.pending.len() < relay::ASYNC_BATCH_LIMIT)
}

pub(super) unsafe fn enqueue(device: &Resource, batch: u64, resources: &[u64]) -> CUresult {
    let batch = Batch(batch);
    let mut slot = WORKER.lock().map_err(|_| CUerror::UNKNOWN)?;
    let worker = slot.as_mut().ok_or(CUerror::UNKNOWN)?;
    let ticket = Arc::new(Ticket::new());
    let queued_at = stats().then(Instant::now);
    let job = Job { device: device.interop.submission_device(), batch, ticket: Arc::clone(&ticket), queued_at };
    worker.sender.as_ref().ok_or(CUerror::UNKNOWN)?.try_send(job).map_err(|_| CUerror::UNKNOWN)?;
    worker.pending.push(Pending { ticket, resources: resources.to_vec() });
    sample(2, queued_at, worker.pending.len());
    Ok(())
}

pub(super) unsafe fn drain(stop_worker: bool) -> CUresult {
    if !enabled() { return Ok(()); }
    let mut slot = WORKER.lock().map_err(|_| CUerror::UNKNOWN)?;
    let Some(worker) = slot.as_mut() else { return Ok(()); };
    if os::zluda_wine_worker_allowed() == 0 { return Err(CUerror::NOT_SUPPORTED); }
    worker.settle(Some(Instant::now() + DISPOSITION_LIMIT))?;
    if stop_worker {
        let Some(Worker { sender, thread, .. }) = slot.take() else { return Ok(()); };
        drop(sender);
        let deadline = Instant::now() + DISPOSITION_LIMIT;
        while !thread.is_finished() {
            if Instant::now() >= deadline { return Err(CUerror::UNKNOWN); }
            thread::sleep(Duration::from_millis(1));
        }
        thread.join().map_err(|_| CUerror::UNKNOWN)?;
    }
    Ok(())
}
