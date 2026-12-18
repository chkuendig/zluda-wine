// SPDX-License-Identifier: MIT OR Apache-2.0
//! Native CUDA array adapters for the shared Vulkan flag and return timeline.
use super::{graphics_memory::{stream_is_capturing, Hip, ImportLog, ReturnEvent}, graphics_gate::Gate, native_vk::Pair, *};
use crate::{cuda::{CUDA_MEMCPY2D, CUmemorytype, CUerror}, graphics_relay_protocol as relay};
use std::{
    collections::BTreeMap, os::fd::AsRawFd, sync::atomic::{AtomicU32, AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const FAILED: i32 = 999;
const DEVICE_MEMORY: CUmemorytype = CUmemorytype(2);
type Stream = (u64, std::thread::ThreadId);

fn order_stream_change(previous: Option<Stream>, next: Stream, synchronize: impl FnOnce() -> Answer) -> Answer {
    if previous.is_some_and(|(stream, owner)| stream != next.0 || stream == 2 && owner != next.1) {
        synchronize()?;
    }
    Ok(())
}

struct Resource {
    pair: Pair,
    hip: Hip,
    gate: Option<Gate>,
    input: (usize, u64),
    output: (usize, u64),
    context: usize,
    scratch: u64,
    array: u64,
    width: u32,
    height: u32,
    epoch: u32,
    stream: Option<Stream>,
    previous_stream: Option<Stream>,
    suspended: bool,
    seed_available: bool,
    oracle: bool,
    log: ImportLog,
}

static RESOURCES: Mutex<BTreeMap<u64, Resource>> = Mutex::new(BTreeMap::new());
static NEXT_RESOURCE: Mutex<u64> = Mutex::new(1);
static TOKEN: AtomicU32 = AtomicU32::new(1);
static POLL_MATCHED: AtomicU64 = AtomicU64::new(0);
static POLL_MISSED: AtomicU64 = AtomicU64::new(0);
static POLL_MAX_MATCHED_TICKS: AtomicU64 = AtomicU64::new(0);
static RETURN_WATCHDOGS: AtomicU64 = AtomicU64::new(0);
static RETURN_ABANDONED: AtomicU64 = AtomicU64::new(0);
static RETURN_COMPLETED: AtomicU64 = AtomicU64::new(0);
static REGISTRATION_SEED_FALLBACK: AtomicU64 = AtomicU64::new(0);
static TIMING: Mutex<Timing> = Mutex::new(Timing { uploads: 0, deliveries: 0, last: None });

pub(super) fn record_poll(matched: bool, elapsed_ticks: u64) {
    let counter = if matched { &POLL_MATCHED } else { &POLL_MISSED };
    counter.fetch_add(1, Ordering::Relaxed);
    if !matched { crate::unix_stats::record_marker_miss(); }
    if matched { POLL_MAX_MATCHED_TICKS.fetch_max(elapsed_ticks, Ordering::Relaxed); }
}

pub(super) fn record_return_watchdog() {
    RETURN_WATCHDOGS.fetch_add(1, Ordering::Relaxed);
}

pub(super) fn record_return(completed: bool) {
    let counter = if completed { &RETURN_COMPLETED } else { &RETURN_ABANDONED };
    counter.fetch_add(1, Ordering::Relaxed);
    if !completed { crate::unix_stats::record_return_failure(); }
}

pub(super) fn poll_totals() -> (u64, u64) {
    (POLL_MATCHED.load(Ordering::Relaxed), POLL_MISSED.load(Ordering::Relaxed))
}

struct Timing {
    uploads: u64,
    deliveries: u64,
    last: Option<Instant>,
}

fn sample_timing(operation: u64, log: &ImportLog) {
    if !log.enabled() { return; }
    let Ok(mut timing) = TIMING.lock() else { return; };
    match operation {
        relay::UPLOAD => timing.uploads += 1,
        relay::ACQUIRE => timing.deliveries += 1,
        _ => return,
    }
    let now = Instant::now();
    if timing.last.is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1)) {
        timing.last = Some(now);
        if let Ok(epoch) = SystemTime::now().duration_since(UNIX_EPOCH) {
            let (ready, missed) = poll_totals();
            log.record("array.sample", 0, format_args!(
                "realtime_ns={} uploads={} deliveries={} marker_ready={} marker_timeout={} marker_max_ticks={} return_watchdogs={} return_abandoned={} return_completed={} seed_fallback={}",
                epoch.as_nanos(), timing.uploads, timing.deliveries, ready, missed,
                POLL_MAX_MATCHED_TICKS.load(Ordering::Relaxed), RETURN_WATCHDOGS.load(Ordering::Relaxed),
                RETURN_ABANDONED.load(Ordering::Relaxed), RETURN_COMPLETED.load(Ordering::Relaxed),
                REGISTRATION_SEED_FALLBACK.load(Ordering::Relaxed)));
        }
    }
}

unsafe fn current_context() -> Result<usize, i32> {
    let mut context = 0usize;
    native("cuCtxGetCurrent", &[mutable(&mut context)])?;
    if context == 0 { return Err(INVALID_CONTEXT); }
    Ok(context)
}

impl Resource {
    fn bytes(&self) -> usize {
        self.width as usize * self.height as usize * 16
    }

    unsafe fn new(request: &relay::ArrayRequest) -> Result<Self, i32> {
        let image = request.image;
        // The accepted view is a single non-multisampled colour image. PE
        // checked the public descriptor and those transfer usages.
        let bytes = usize::try_from(u64::from(image.width) * u64::from(image.height))
            .ok().and_then(|pixels| pixels.checked_mul(16))
            .filter(|&bytes| bytes >= 16 && u32::try_from(bytes / 4).is_ok()).ok_or(INVALID)?;
        if image.format != 109 || image.image() == 0 || image.layout == 0 || request.array == 0 {
            return Err(UNSUPPORTED);
        }
        let context = current_context()?;
        let log = ImportLog::open();
        let hip = Hip::load(&log)?;
        let extent = (bytes as u64).div_ceil(65536) * 65536;
        let (pair, [(input, input_size), (output, output_size), flag], pci) = Pair::new(&request.client, [image; 2], extent, image.width)?;
        hip.verify_device(pci, Some(&log))?;
        let mut resource = Self { pair, hip, gate:None, input:(0,0), output:(0,0), context,
            scratch:0, array:request.array, width:image.width, height:image.height, epoch:0, stream:None,
            previous_stream:None, suspended: false, seed_available: false,
            oracle:graphics_oracle(), log };
        let result = (|| {
            native("cuMemAlloc_v2", &[mutable(&mut resource.scratch), bytes as u64])?;
            resource.input = hip.import_external(input.as_raw_fd(), input_size, "payload", &resource.log)?;
            resource.output = hip.import_external(output.as_raw_fd(), output_size, "output", &resource.log)?;
            resource.gate = Some(Gate::import(&flag, resource.scratch, hip, bytes, true, false, true, &resource.log)?);
            Ok(())
        })();
        if let Err(error) = result {
            let _ = resource.close();
            return Err(error);
        }
        Ok(resource)
    }

    unsafe fn array_copy(&self, stream: u64, upload: bool) -> Answer {
        // CUDA_MEMCPY2D is a same-process POD record, with every unnamed
        // reserved field and unused union representation zero-initialized.
        let mut copy: CUDA_MEMCPY2D = std::mem::zeroed();
        copy.WidthInBytes = self.width as usize * 16;
        copy.Height = self.height as usize;
        if upload {
            copy.srcMemoryType = DEVICE_MEMORY;
            copy.srcDevice = crate::unixlib::unpack(self.scratch);
            copy.srcPitch = copy.WidthInBytes;
            copy.dstMemoryType = CUmemorytype(3);
            copy.dstArray = self.array as _;
        } else {
            copy.srcMemoryType = CUmemorytype(3);
            copy.srcArray = self.array as _;
            copy.dstMemoryType = DEVICE_MEMORY;
            copy.dstDevice = crate::unixlib::unpack(self.scratch);
            copy.dstPitch = copy.WidthInBytes;
        }
        native("cuMemcpy2DAsync_v2", &[address(&copy), stream])
    }

    unsafe fn upload(&mut self, stream: u64, reference: u64) -> Answer {
        self.stream = Some((stream, std::thread::current().id()));
        let gate = self.gate.as_mut().ok_or(FAILED)?;
        if self.epoch == 1 && self.seed_available {
            gate.seed_on(self.input.1, stream)?;
        }
        gate.arm(self.epoch)?;
        gate.bind()?;
        gate.enqueue_on(self.input.1 + self.pair.input_offset(self.epoch), stream as usize)?;
        self.array_copy(stream, true)?;
        if self.oracle {
            self.array_copy(stream, false)?;
            native("cuStreamSynchronize", &[stream])?;
            self.gate.as_mut().ok_or(FAILED)?.verify_after_sync()?;
            self.compare(reference)?;
            self.gate.as_mut().ok_or(FAILED)?.compared();
        }
        Ok(())
    }

    unsafe fn compare(&self, reference: u64) -> Answer {
        if !self.oracle || reference == 0 || reference.checked_add(self.bytes() as u64).is_none() {
            return Err(INVALID);
        }
        let mut actual = vec![0u8; self.bytes()];
        native("cuMemcpyDtoH_v2", &[actual.as_mut_ptr() as u64, self.scratch, self.bytes() as u64])?;
        let expected = std::slice::from_raw_parts(reference as *const u8, self.bytes());
        if actual == expected { Ok(()) } else { Err(FAILED) }
    }

    unsafe fn return_epoch(&mut self, stream: u64, publish: bool) -> Result<u32, i32> {
        let mapped = self.stream.ok_or(INVALID)?;
        let current = (stream, std::thread::current().id());
        order_stream_change(Some(mapped), current, || native("cuCtxSynchronize", &[]))?;
        if publish { self.array_copy(stream, false)?; }
        let gate = self.gate.as_mut().ok_or(FAILED)?;
        if publish {
            gate.publish_on(self.epoch, self.scratch, self.output.1, self.oracle, stream as usize)?;
        } else {
            gate.finish_read_only(self.epoch)?;
        }
        let token = TOKEN.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
            |token| token.checked_add(1)).map_err(|_| OOM)?;
        let mut device = -1i32;
        native("cuCtxGetDevice", &[mutable(&mut device)])?;
        ReturnEvent::record(token, device, stream as usize)?;
        let polls = gate.poll_record(self.epoch, true).map(|mut record| {
            if ordered_stats() { record.diagnostics_clock_khz = gate.clock_khz(); }
            record
        });
        self.pair.post(self.epoch, token, polls)?;
        if self.oracle { self.pair.check(self.epoch, token)?; }
        self.previous_stream = Some(current);
        self.stream = None;
        Ok(token)
    }

    unsafe fn suspend_external(&mut self, stage: &'static str, status: i32) {
        let polls = self.gate.as_ref().and_then(|gate| gate.poll_record(self.epoch, true));
        self.pair.fail_external(polls);
        self.suspended = true;
        super::native_vk::ordered_failure(stage, self.epoch, status);
    }

    unsafe fn close(&mut self) -> Result<bool, i32> {
        // The FIFO bound measures Vulkan/retirement time after ordering HIP.
        let finish = finish_ordered_resource(
            || if self.epoch != 0 { native("cuCtxSynchronize", &[]) } else { Ok(()) },
            || self.pair.drain_external(),
        );
        if let Err(status) = finish {
            if !self.pair.used_external() { return Err(status); }
            self.log.record("ordered.close_quarantine", status, format_args!("epoch={}", self.epoch));
            self.suspend_external("ordered.close_quarantine", status);
            return Ok(true);
        }
        if let Err(status) = self.pair.drain() {
            if !self.pair.used_external() { return Err(status); }
            self.log.record("ordered.close_quarantine", status, format_args!("epoch={}", self.epoch));
            self.suspend_external("ordered.close_quarantine", status);
            return Ok(true);
        }
        if let Some(gate) = &mut self.gate {
            gate.abandon_after_context_sync();
            gate.close()?;
            self.gate = None;
        }
        for (import, mapped) in [&mut self.output, &mut self.input] {
            if *mapped != 0 {
                if (self.hip.free)(*mapped) != 0 { return Err(FAILED); }
                *mapped = 0;
            }
            if *import != 0 {
                if (self.hip.destroy)(*import) != 0 { return Err(FAILED); }
                *import = 0;
            }
        }
        if self.scratch != 0 {
            native("cuMemFree_v2", &[self.scratch])?;
            self.scratch = 0;
        }
        Ok(false)
    }
}

fn finish_ordered_resource(sync_hip: impl FnOnce() -> Answer, drain_fifo: impl FnOnce() -> Answer) -> Answer {
    sync_hip()?;
    drain_fifo()
}

fn ordered_stats() -> bool {
    static STATS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *STATS.get_or_init(|| std::env::var_os("ZLUDA_WINE_B3_STATS").is_some_and(|value| value == "1"))
}

// The DXVK worker must never take RESOURCES, consult the current CUDA context,
// or initialize HIP. It only submits the sealed native descriptors.
pub(crate) unsafe fn submit_ordered(call: &mut unixlib::Call) {
    call.args[4] = u64::from(super::native_vk::submit_external(call.args[1] as usize, call.args[2]) as u32);
    call.result = 0;
}

unsafe fn operate(call: &mut unixlib::Call) -> Answer {
    let [operation, id, a, b, ..] = call.args;
    match operation {
        relay::BEGIN_BATCH => return super::native_vk::begin_batch(),
        relay::END_BATCH => return super::native_vk::end_batch(),
        relay::ORDERED_BEGIN => return super::native_vk::begin_external(a != 0, b as usize),
        relay::ORDERED_ABORT => {
            super::native_vk::abort_external();
            return Ok(());
        }
        relay::ORDERED_SEAL => {
            let (payload, sequence) = super::native_vk::seal_external(a != 0)?;
            call.args[4] = payload as u64;
            call.args[5] = sequence;
            return Ok(());
        }
        relay::ORDERED_RETIRE => {
            super::native_vk::retire_external(id as usize, a as i32);
            return Ok(());
        }
        relay::ORDERED_PATH => {
            super::native_vk::ordered_path(id != 0);
            return Ok(());
        }
        relay::ORDERED_SAFETY => {
            super::native_vk::ordered_safety(id, a, b, call.args[4], call.args[5], call.args[6]);
            return Ok(());
        }
        relay::ORDERED_ADMISSION => {
            super::native_vk::ordered_metric("ordered.admission", id != 0, a, b as i32, call.args[4], 0, call.args[5]);
            return Ok(());
        }
        _ => (),
    }
    if operation == relay::REGISTER_REFUSED {
        ImportLog::open().record("array.register_refused", id as i32, format_args!("width={a} height={b}"));
        return Ok(());
    }
    let mut resources = RESOURCES.lock().map_err(|_| FAILED)?;
    if operation == relay::PREPARE {
        if id == 0 { return Err(INVALID); }
        let mut next = NEXT_RESOURCE.lock().map_err(|_| FAILED)?;
        let id_out = *next;
        *next = next.checked_add(1).ok_or(OOM)?;
        let request = std::ptr::read_unaligned(id as *const relay::ArrayRequest);
        let resource = Resource::new(&request)?;
        resource.log.record("array.register", 0, format_args!(
            "resource={id_out} bytes={} width={} height={}", resource.bytes(), resource.width, resource.height));
        resources.insert(id_out, resource);
        call.args[1] = id_out;
        return Ok(());
    }
    let resource = resources.get_mut(&id).ok_or(INVALID_HANDLE)?;
    if current_context()? != resource.context { return Err(INVALID_CONTEXT); }
    if operation == relay::ORDERED_QUARANTINE {
        resource.suspend_external("ordered.quarantine", FAILED);
        return Ok(());
    }
    let result = match operation {
        relay::SEED => {
            resource.seed_available = resource.pair.seed_input()?;
            if !resource.seed_available {
                REGISTRATION_SEED_FALLBACK.fetch_add(1, Ordering::Relaxed);
                resource.log.record("array.seed_timeout", 0, format_args!("resource={id}"));
            }
            Ok(())
        }
        relay::RELEASE => {
            if resource.pair.lost() || stream_is_capturing(a as usize)? { resource.suspended = true; }
            if resource.suspended {
                call.args[2] = 0;
                call.args[4] = u64::from(resource.pair.lost());
                return Ok(());
            }
            // A miss may restore a snapshot written by the preceding stream.
            // Order a stream or per-thread owner change before releasing Vulkan.
            order_stream_change(resource.previous_stream, (a, std::thread::current().id()),
                || native("cuCtxSynchronize", &[]))?;
            let epoch = resource.epoch.checked_add(1).ok_or(FAILED)?;
            resource.pair.track_external(resource.gate.as_ref().and_then(|gate| gate.poll_record(epoch, true)))?;
            if resource.pair.release(epoch)? {
                resource.epoch = epoch;
                call.args[2] = u64::from(epoch);
            } else {
                resource.suspended = true;
                call.args[2] = 0;
            }
            Ok(())
        }
        relay::RETURN if resource.suspended || resource.pair.lost() => {
            call.args[4] = 0;
            call.args[5] = u64::from(resource.pair.lost());
            Ok(())
        }
        relay::UPLOAD | relay::ACQUIRE if resource.pair.lost() => {
            call.args[4] = 1;
            Ok(())
        },
        relay::UPLOAD => match resource.upload(a, b) {
            Err(error) if resource.pair.used_external() && !resource.oracle => {
                resource.log.record("ordered.resource_suspended", error, format_args!("resource={id} operation=upload"));
                resource.suspend_external("ordered.resource_suspended", error);
                call.args[4] = 1;
                Ok(())
            }
            result => result,
        },
        relay::RETURN => match resource.return_epoch(a, b != 0) {
            Err(error) if resource.pair.used_external() && !resource.oracle => {
                resource.log.record("ordered.resource_suspended", error, format_args!("resource={id} operation=return"));
                resource.suspend_external("ordered.resource_suspended", error);
                call.args[4] = 0;
                call.args[5] = 1;
                Ok(())
            }
            result => result.map(|token| call.args[4] = u64::from(token)),
        },
        relay::ACQUIRE => {
            resource.pair.track_external(resource.gate.as_ref().and_then(|gate| gate.poll_record(resource.epoch, true)))?;
            resource.pair.acquire(resource.epoch, a != 0)
        }
        relay::COMPARE_OUTPUT => resource.compare(a),
        relay::CLOSE => {
            if resource.pair.lost() {
                resource.pair.quarantine();
                call.args[2] = 1;
                Ok(())
            } else {
                resource.close().map(|quarantined| call.args[2] = u64::from(quarantined))
            }
        }
        _ => Err(INVALID),
    };
    if resource.oracle || result.is_err() {
        resource.log.record("array.operation", result.as_ref().err().copied().unwrap_or(0), format_args!(
            "resource={id} operation={operation} epoch={} publish={} verified_bytes={} token={}",
            resource.epoch, b != 0, if result.is_ok() && resource.oracle &&
                matches!(operation, relay::UPLOAD | relay::COMPARE_OUTPUT) { resource.bytes() } else { 0 },
            call.args[4]));
    } else {
        sample_timing(operation, &resource.log);
    }
    if operation == relay::CLOSE && result.is_ok() { resources.remove(&id); }
    result
}

pub(crate) unsafe fn dispatch(call: &mut unixlib::Call) -> Result<(), CUerror> {
    if let Err(code) = operate(call) { return unixlib::result(code as u32); }
    call.result = 0;
    Ok(())
}

// A live pair holds a HIP event and Vulkan buffers owned by this CUDA context.
// Refuse teardown until the registered resources have been unregistered.
pub(crate) fn blocks_context_destroy(call: &unixlib::Call) -> bool {
    const DESTROY: u64 = unixlib::function_id("cuCtxDestroy");
    const DESTROY_V2: u64 = unixlib::function_id("cuCtxDestroy_v2");
    const DETACH: u64 = unixlib::function_id("cuCtxDetach");
    const PRIMARY_RELEASE: u64 = unixlib::function_id("cuDevicePrimaryCtxRelease");
    const PRIMARY_RELEASE_V2: u64 = unixlib::function_id("cuDevicePrimaryCtxRelease_v2");
    const PRIMARY_RESET: u64 = unixlib::function_id("cuDevicePrimaryCtxReset");
    const PRIMARY_RESET_V2: u64 = unixlib::function_id("cuDevicePrimaryCtxReset_v2");
    match call.function {
        DESTROY | DESTROY_V2 | DETACH => RESOURCES.lock().map_or(true, |resources|
            resources.values().any(|resource| resource.context == call.args[0] as usize)),
        PRIMARY_RELEASE | PRIMARY_RELEASE_V2 | PRIMARY_RESET | PRIMARY_RESET_V2 =>
            RESOURCES.lock().map_or(true, |resources| !resources.is_empty()),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn hip_sync_precedes_fifo_drain_and_drain_timeout_propagates() {
        let synced = Cell::new(false);
        let calls = Cell::new(0);
        assert_eq!(finish_ordered_resource(
            || { synced.set(true); Ok(()) },
            || { assert!(synced.get()); calls.set(calls.get() + 1); Err(FAILED) },
        ), Err(FAILED));
        assert_eq!(calls.get(), 1);
        assert_eq!(finish_ordered_resource(|| Err(FAILED), || panic!("unsynchronized FIFO drain")), Err(FAILED));
    }

    #[test]
    fn only_stream_or_per_thread_owner_changes_wait() {
        let this = std::thread::current().id();
        let other = std::thread::spawn(|| std::thread::current().id()).join().unwrap();
        let waits = Cell::new(0);
        let sync = || { waits.set(waits.get() + 1); Ok(()) };
        order_stream_change(None, (2, this), sync).unwrap();
        order_stream_change(Some((0, this)), (0, other), sync).unwrap();
        order_stream_change(Some((2, this)), (2, this), sync).unwrap();
        assert_eq!(waits.get(), 0);
        order_stream_change(Some((0, this)), (44, this), sync).unwrap();
        order_stream_change(Some((2, this)), (2, other), sync).unwrap();
        assert_eq!(waits.get(), 2);
    }
}
