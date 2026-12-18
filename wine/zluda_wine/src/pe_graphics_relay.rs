// SPDX-License-Identifier: MIT OR Apache-2.0
//! D3D11 texture arrays using the shared Vulkan/HIP graphics handoff.
use super::*;
use crate::{graphics_relay_protocol as relay, pe_wrappers::{direct, submit}};
use std::sync::atomic::{AtomicBool, Ordering};
pub(super) use crate::wow64_protocol::graphics_oracle as oracle;

pub(super) struct Resource {
    interop: com::vk::Interop,
    layout: u32,
    id: u64,
    suspended: std::cell::Cell<bool>,
}

unsafe fn call(operation: u64, id: u64, a: u64, b: u64) -> Result<unixlib::Call, CUerror> {
    let mut call = unixlib::Call::new(relay::CALL);
    call.args[..4].copy_from_slice(&[operation,id,a,b]);
    submit(&mut call)?;
    Ok(call)
}

fn ordered_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("ZLUDA_WINE_B3_FIFO").is_some_and(|value| value == "1")
        && unsafe { os::pin(execute as *const ()) })
}

fn ordered_stats() -> bool {
    static STATS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *STATS.get_or_init(|| std::env::var_os("ZLUDA_WINE_B3_STATS").is_some_and(|value| value == "1"))
}

unsafe extern "system" fn execute(payload: usize, lock_wait_ns: u64) -> i32 {
    let mut call = unixlib::Call::new(relay::CALL);
    call.args[..3].copy_from_slice(&[relay::ORDERED_SUBMIT, payload as u64, lock_wait_ns]);
    if direct(&mut call) == 0 && call.result == 0 {
        call.args[4] as i32
    } else {
        relay::ORDERED_DECLINED
    }
}

unsafe extern "system" fn retire(payload: usize, status: i32) {
    let mut call = unixlib::Call::new(relay::CALL);
    call.args[..3].copy_from_slice(&[relay::ORDERED_RETIRE, payload as u64, u64::from(status as u32)]);
    let _ = direct(&mut call);
}

#[derive(Default)]
struct SafetyBucket {
    tick_ms: u64,
    wall_ns: u64,
    admissions: u64,
    cap_hits: u64,
    locked_fallbacks: u64,
    max_depth: u32,
}

static SAFETY_BUCKET: std::sync::Mutex<SafetyBucket> =
    std::sync::Mutex::new(SafetyBucket {
        tick_ms: 0, wall_ns: 0, admissions: 0, cap_hits: 0, locked_fallbacks: 0, max_depth: 0,
    });

impl SafetyBucket {
    fn record(&mut self, depth: u32, status: i32, locked: bool) {
        self.admissions += u64::from(!locked || status == relay::ORDERED_QUEUE_BUSY);
        self.cap_hits += u64::from(status == relay::ORDERED_QUEUE_BUSY);
        self.locked_fallbacks += u64::from(locked);
        self.max_depth = self.max_depth.max(depth);
    }

    unsafe fn emit(self) {
        if self.wall_ns == 0 { return; }
        let mut row = unixlib::Call::new(relay::CALL);
        row.args[..7].copy_from_slice(&[relay::ORDERED_SAFETY, self.tick_ms, self.wall_ns,
            self.admissions, self.cap_hits, self.locked_fallbacks, u64::from(self.max_depth)]);
        let _ = submit(&mut row);
    }
}

unsafe fn safety(depth: u32, status: i32, locked: bool) {
    // GetTickCount64 uses Wine's shared clock. The expensive timestamp and
    // Unix log handoff happen only on bucket rotation or final unregister.
    let tick_ms = os::GetTickCount64() / 1_000 * 1_000;
    let previous = {
        let mut bucket = SAFETY_BUCKET.lock().unwrap_or_else(|e| e.into_inner());
        let previous = if bucket.wall_ns == 0 || tick_ms > bucket.tick_ms {
            let wall_ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default().as_nanos() as u64;
            Some(std::mem::replace(&mut *bucket, SafetyBucket {tick_ms, wall_ns, ..Default::default()}))
        } else { None };
        bucket.record(depth, status, locked);
        previous
    };
    if let Some(previous) = previous { previous.emit(); }
}

unsafe fn flush_safety() {
    let previous = {
        let mut bucket = SAFETY_BUCKET.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *bucket)
    };
    previous.emit();
}

unsafe fn ordered_batch(main: &Resource, count: usize, unmap: bool, stage: impl FnOnce() -> CUresult) -> CUresult {
    let stats = ordered_stats();
    let flush_start = stats.then(std::time::Instant::now);
    main.interop.flush_producer();
    let flush_ns = flush_start.map_or(0, |start| start.elapsed().as_nanos() as u64);
    call(relay::ORDERED_BEGIN,0,u64::from(unmap),count as u64)?;
    if let Err(error) = stage() {
        let _ = call(relay::ORDERED_ABORT,0,0,0);
        return Err(error);
    }
    let (payload, sequence) = match call(relay::ORDERED_SEAL,0,u64::from(stats),0) {
        Ok(sealed) => (sealed.args[4] as usize, sealed.args[5]),
        Err(error) => {
            let _ = call(relay::ORDERED_ABORT,0,0,0);
            return Err(error);
        }
    };
    if payload == 0 { return Ok(()); }
    let descriptor = com::vk::ExternalBatch {
        size: std::mem::size_of::<com::vk::ExternalBatch>() as u32,
        version: 2, reserved: 0, flags: u32::from(stats), payload, submit: execute, retire,
    };
    let start = stats.then(std::time::Instant::now);
    let mut depth = 0;
    let status = main.interop.enqueue(&descriptor, &mut depth);
    let disposition = relay::admission(status);
    safety(depth, status, disposition == relay::ExternalAdmission::LockedFallback);
    if let Some(start) = start {
        let ns = start.elapsed().as_nanos() as u64;
        let mut row = unixlib::Call::new(relay::CALL);
        row.args[..6].copy_from_slice(&[
            relay::ORDERED_ADMISSION, u64::from(unmap), ns, u64::from(status as u32), sequence, flush_ns,
        ]);
        let _ = submit(&mut row);
    }
    if disposition == relay::ExternalAdmission::LockedFallback {
        // The epoch has already been staged. Reuse the sealed descriptors
        // instead of trying to post the same HIP return or epoch again.
        // The stock DXVK lock drains earlier FIFO submissions before its
        // queue mutex is acquired. It does not wait for GPU retirement.
        let result = main.interop.with_queue_lock(|| execute(payload, 0));
        retire(payload, result);
        return if result == 0 || result == relay::ORDERED_DECLINED {
            Ok(())
        } else {
            Err(CUerror::UNKNOWN)
        };
    }
    if disposition == relay::ExternalAdmission::Rejected {
        retire(payload, -4);
        return Err(CUerror::UNKNOWN);
    }
    record_path(true);
    Ok(())
}

unsafe fn record_path(active: bool) {
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static FALLBACK: AtomicBool = AtomicBool::new(false);
    let emitted = if active { &ACTIVE } else { &FALLBACK };
    if !emitted.load(Ordering::Relaxed) && !emitted.swap(true, Ordering::Relaxed) {
        let _ = call(relay::ORDERED_PATH,u64::from(active),0,0);
    }
}

impl Resource {
    pub(super) unsafe fn open(t: &super::Resource) -> Result<Self, CUerror> {
        let requested = ordered_enabled();
        let (interop, client, image) = protected(t, || com::vk::Interop::surface(t.texture,t.width,t.height,requested))?;
        if requested && !interop.has_ordered_submission() { record_path(false); }
        let request = relay::ArrayRequest {client,image,array:t.array as u64};
        let response = call(relay::PREPARE, unixlib::pack(&request as *const _), 0, 0)?;
        let id = response.args[1];
        if id == 0 { return Err(CUerror::UNKNOWN); }
        let resource = Self {interop, layout:image.layout, id, suspended: std::cell::Cell::new(false)};
        if let Err(error) = protected(t, || resource.interop.submit(resource.layout, || call(relay::SEED,id,0,0))) {
            let _ = resource.close();
            return Err(error);
        }
        Ok(resource)
    }

    pub(super) unsafe fn close(&self) -> Result<bool, CUerror> {
        if self.interop.has_ordered_submission() { flush_safety(); }
        call(relay::CLOSE,self.id,0,0).map(|reply| reply.args[2] == 1)
    }
}

pub(super) unsafe fn registration_refused(t: &super::Resource, error: CUerror) {
    let _ = call(relay::REGISTER_REFUSED, u64::from(error.0.get()), u64::from(t.width), u64::from(t.height));
}

unsafe fn reference(t: &super::Resource) -> CUresult {
    protected(t,||com::flush(t.context));
    let mapped = stage(t,true)?;
    let row = t.width as usize * 16;
    for y in 0..t.height as usize {
        std::ptr::copy_nonoverlapping(mapped.data.add(y * mapped.row as usize),
            (t.pixels as *mut u8).add(y * row),row);
    }
    unstage(t);
    Ok(())
}

pub(super) unsafe fn transfer_batch(resources: &[&super::Resource], stream: CUstream, ptsz: bool,
    unmap: bool) -> CUresult {
    let stream = match unixlib::pack(stream) {
        0 if ptsz => 2,
        0 | 1 => 0,
        stream => stream,
    };
    let oracle = oracle();
    let oversized = !relay::permits_ordered_batch(resources.len());
    let mut groups = std::collections::BTreeMap::<(usize, bool), Vec<_>>::new();
    for t in resources {
        let resource = t.shared.as_ref().ok_or(CUerror::INVALID_HANDLE)?;
        let publish = u64::from(t.flags != 1);
        if unmap {
            let reply = call(relay::RETURN, resource.id, stream, publish)?;
            if reply.args[5] != 0 { resource.suspended.set(true); }
            if reply.args[4] == 0 { continue; }
        }
        if !unmap && oracle { snapshot(t,true); }
        groups.entry((resource.interop.device_key(), resource.suspended.get()))
            .or_default().push((*t, resource, publish));
    }
    for group in groups.values() {
        let (first, main, _) = group[0];
        let mut ready = Vec::with_capacity(group.len());
        let capable = main.interop.has_ordered_submission();
        let ordered = capable && !oversized && !main.suspended.get();
        let stage = || {
            for (t, resource, publish) in group {
                if unmap {
                    call(relay::ACQUIRE,resource.id,*publish,0)?;
                    ready.push((*t, resource, *publish));
                } else {
                    let reply = call(relay::RELEASE, resource.id, stream, 0)?;
                    if reply.args[4] != 0 { resource.suspended.set(true); }
                    if reply.args[2] != 0 { ready.push((*t, resource, *publish)); }
                }
            }
            Ok(())
        };
        let result = protected(first, || {
            for (_, resource, _) in group {
                resource.interop.prepare_layout(resource.layout);
            }
            if ordered {
                ordered_batch(main, group.len(), unmap, stage)
            } else {
                if capable { safety(0, 0, true); }
                main.interop.submit_group(|| {
                    call(relay::BEGIN_BATCH,0,0,0)?;
                    let mut stage = stage;
                    let staged = stage();
                    let submitted = call(relay::END_BATCH,0,0,0).map(|_| ());
                    staged.and(submitted)
                })
            }
        }).and_then(|()| {
            for (t, resource, publish) in ready {
                if !unmap {
                    if oracle { reference(t)?; }
                    let reply = call(relay::UPLOAD, resource.id, stream, if oracle { t.pixels as u64 } else { 0 })?;
                    if reply.args[4] != 0 { resource.suspended.set(true); }
                } else if oracle && publish != 0 {
                    snapshot(t,true);
                    reference(t)?;
                    call(relay::COMPARE_OUTPUT,resource.id,t.pixels as u64,0)?;
                }
            }
            Ok(())
        });
        if ordered && result.is_err() {
            for (_, resource, _) in group {
                let _ = call(relay::ORDERED_QUARANTINE,resource.id,0,0);
            }
        }
        result?;
    }
    Ok(())
}
