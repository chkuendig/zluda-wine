// SPDX-License-Identifier: MIT OR Apache-2.0
//! Native CUDA array adapters for the shared Vulkan flag and return timeline.
use super::{graphics_memory::{stream_is_capturing, Hip, ImportLog, ReturnEvent}, graphics_gate::Gate, native_vk::Pair, *};
use crate::{cuda::{CUDA_MEMCPY2D, CUmemorytype, CUerror}, graphics_metrics::{measure, CopyKind, Metrics, Span, WriteEvidence}, graphics_relay_protocol as relay};
use std::{
    collections::BTreeMap, os::fd::AsRawFd, sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const FAILED: i32 = 999;
const DEVICE_MEMORY: CUmemorytype = CUmemorytype(2);
type Stream = (u64, std::thread::ThreadId);

#[cfg(test)]
fn order_stream_change(previous: Option<Stream>, next: Stream, synchronize: impl FnOnce() -> Answer) -> Answer {
    track_stream_change(previous, next, None, synchronize)
}

fn track_stream_change(previous: Option<Stream>, next: Stream, metrics: Option<&Metrics>,
                       synchronize: impl FnOnce() -> Answer) -> Answer {
    if let Some((stream, owner)) = previous {
        if stream != next.0 {
            measure(metrics, Span::StreamChange, synchronize)?;
        } else if stream == 2 && owner != next.1 {
            measure(metrics, Span::PtdsOwnerChange, synchronize)?;
        }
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
    metrics: Option<&'static Metrics>,
    audit: ArrayAudit,
}

static RESOURCES: Mutex<BTreeMap<u64, Resource>> = Mutex::new(BTreeMap::new());
static WRITE_AUDIT: AtomicBool = AtomicBool::new(false);
static OPAQUE_ACCESS: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct ArrayAudit {
    mapped: Option<(u64, u64)>,
    explicit_write: bool,
    surface_exposed: bool,
    opaque_alias: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum ArrayAccess { Write, Surface, Alias }

impl ArrayAudit {
    fn map(&mut self, launches: u64, opaque: u64) {
        self.mapped = Some((launches, opaque));
        self.explicit_write = false;
    }

    fn observe(&mut self, access: ArrayAccess) {
        // Surface aliases can outlive a map. Keep the indication until unregister.
        match access {
            ArrayAccess::Surface => self.surface_exposed = true,
            ArrayAccess::Alias => self.opaque_alias = true,
            ArrayAccess::Write => self.explicit_write |= self.mapped.is_some(),
        }
    }

    fn classify(&self, launches: u64, opaque: u64) -> WriteEvidence {
        let Some((start_launches, start_opaque)) = self.mapped else {
            return WriteEvidence::Unresolved;
        };
        if self.explicit_write {
            WriteEvidence::Explicit
        } else if start_opaque != opaque || self.opaque_alias || self.surface_exposed && start_launches != launches {
            WriteEvidence::Unresolved
        } else {
            WriteEvidence::NoneObserved
        }
    }
}

pub(crate) fn write_audit_enabled() -> bool {
    WRITE_AUDIT.load(Ordering::Acquire)
}

pub(crate) fn opaque_array_access() {
    OPAQUE_ACCESS.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn observe_array_access(array: u64, access: ArrayAccess) {
    if !write_audit_enabled() { return; }
    // A contended or unusually large registry makes the observation uncertain.
    // The diagnostic never waits for this lock or allocates on a tracked call.
    match RESOURCES.try_lock() {
        Ok(mut resources) if resources.len() <= 256 => {
            if let Some(resource) = resources.values_mut().find(|resource| resource.array == array) {
                resource.audit.observe(access);
            }
        }
        _ => opaque_array_access(),
    }
}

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
            oracle:graphics_oracle(), log, metrics: crate::unix_stats::graphics_metrics(),
            audit: ArrayAudit::default() };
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
        let (span, kind) = if upload {
            (Span::ArrayUpload, CopyKind::ArrayUpload)
        } else {
            (Span::ArrayDownload, CopyKind::ArrayDownload)
        };
        measure(self.metrics, span, || native("cuMemcpy2DAsync_v2", &[address(&copy), stream]))?;
        if let Some(metrics) = self.metrics { metrics.copy(kind, self.bytes() as u64); }
        Ok(())
    }

    unsafe fn upload(&mut self, stream: u64, reference: u64) -> Answer {
        self.stream = Some((stream, std::thread::current().id()));
        let gate = self.gate.as_mut().ok_or(FAILED)?;
        if self.epoch == 1 && self.seed_available {
            measure(self.metrics, Span::SeedCopySubmit, || gate.seed_on(self.input.1, stream))?;
            if let Some(metrics) = self.metrics {
                metrics.copy(CopyKind::Seed, u64::from(self.width) * u64::from(self.height) * 16);
            }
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
        if self.metrics.is_some() {
            self.audit.map(crate::unix_stats::direct_launches(), OPAQUE_ACCESS.load(Ordering::Relaxed));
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
        let evidence = self.metrics.map(|_| self.audit.classify(
            crate::unix_stats::direct_launches(), OPAQUE_ACCESS.load(Ordering::Relaxed)));
        let mapped = self.stream.ok_or(INVALID)?;
        let current = (stream, std::thread::current().id());
        track_stream_change(Some(mapped), current, self.metrics, || native("cuCtxSynchronize", &[]))?;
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
        let measured = self.metrics.map(|metrics| super::native_vk::MeasuredReturn {
            metrics, recorded: Instant::now(), bytes: u64::from(self.width) * u64::from(self.height) * 16, publish,
        });
        ReturnEvent::record(token, device, stream as usize)?;
        self.pair.post_measured(self.epoch, token, gate.poll_record(self.epoch, true), measured)?;
        if self.oracle { self.pair.check(self.epoch, token)?; }
        if let (Some(metrics), Some(evidence)) = (self.metrics, evidence) {
            metrics.unmap_write(publish, evidence);
            self.audit.mapped = None;
        }
        self.previous_stream = Some(current);
        self.stream = None;
        Ok(token)
    }

    unsafe fn close(&mut self) -> Answer {
        if self.epoch != 0 { measure(self.metrics, Span::Teardown, || native("cuCtxSynchronize", &[]))?; }
        self.pair.drain()?;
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
        Ok(())
    }
}

unsafe fn operate(call: &mut unixlib::Call) -> Answer {
    let [operation, id, a, b, ..] = call.args;
    match operation {
        relay::BEGIN_BATCH => return super::native_vk::begin_batch(),
        relay::END_BATCH => return super::native_vk::end_batch(),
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
        call.args[2] = resource.metrics.map_or(0, |metrics| metrics as *const Metrics as u64);
        resources.insert(id_out, resource);
        if call.args[2] != 0 { WRITE_AUDIT.store(true, Ordering::Release); }
        call.args[1] = id_out;
        return Ok(());
    }
    let resource = resources.get_mut(&id).ok_or(INVALID_HANDLE)?;
    if current_context()? != resource.context { return Err(INVALID_CONTEXT); }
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
                return Ok(());
            }
            // A miss may restore a snapshot written by the preceding stream.
            // Order a stream or per-thread owner change before releasing Vulkan.
            track_stream_change(resource.previous_stream, (a, std::thread::current().id()),
                resource.metrics, || native("cuCtxSynchronize", &[]))?;
            let epoch = resource.epoch.checked_add(1).ok_or(FAILED)?;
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
            Ok(())
        }
        relay::UPLOAD | relay::ACQUIRE if resource.pair.lost() => Ok(()),
        relay::UPLOAD => resource.upload(a, b),
        relay::RETURN => resource.return_epoch(a, b != 0).map(|token| call.args[4] = u64::from(token)),
        relay::ACQUIRE => resource.pair.acquire(resource.epoch, a != 0),
        relay::COMPARE_OUTPUT => resource.compare(a),
        relay::CLOSE => {
            if resource.pair.lost() {
                resource.pair.quarantine();
                call.args[2] = 1;
                Ok(())
            } else {
                resource.close()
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

    #[test]
    fn array_write_audit_is_per_map_and_conservative_for_surface_launches() {
        let mut audit = ArrayAudit::default();
        audit.observe(ArrayAccess::Write);
        audit.map(1, 0);
        assert_eq!(audit.classify(2, 0), WriteEvidence::NoneObserved);
        audit.observe(ArrayAccess::Write);
        assert_eq!(audit.classify(2, 0), WriteEvidence::Explicit);
        audit.observe(ArrayAccess::Surface);
        audit.map(3, 0);
        assert_eq!(audit.classify(3, 0), WriteEvidence::NoneObserved);
        assert_eq!(audit.classify(4, 0), WriteEvidence::Unresolved);
        assert_eq!(audit.classify(3, 1), WriteEvidence::Unresolved);
        audit.observe(ArrayAccess::Alias);
        audit.map(5, 1);
        assert_eq!(audit.classify(5, 1), WriteEvidence::Unresolved);
    }
}
