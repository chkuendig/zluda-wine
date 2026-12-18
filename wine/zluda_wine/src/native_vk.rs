// SPDX-License-Identifier: MIT OR Apache-2.0
//! Shared staging and submissions on DXVK’s graphics queue.
use super::{graphics_memory::{abandon_return, wait_native_return, ImportLog}, graphics_gate::{PollRecord, RING}, *};
use ash::{vk::{self, Handle}, Device, Instance};
use crate::unix_stats::{record_interop, Interop};
use std::{
    cell::RefCell,
    io::Write,
    os::fd::{FromRawFd, OwnedFd},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{atomic::{AtomicBool, AtomicU32, Ordering}, mpsc, Arc, OnceLock},
    thread::{self, JoinHandle},
    time::Instant,
};

const FAILED: i32 = 999;
const FLAG_BYTES: u64 = 65536;
const FLAG_OFFSET: u64 = 4096;
const ORACLE_NS: u64 = 50_000_000;
const REGISTRATION_SEED_NS: u64 = 250_000_000;
const RING_WAIT_NS: u64 = 10_250_000_000;
const CLOSE_NS: u64 = 1_000_000_000;
const OPAQUE_FD: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD;
const EXTERNAL: u32 = vk::QUEUE_FAMILY_EXTERNAL;

#[repr(C)]
struct PhdrName {
    base: usize,
    name: *const c_char,
}

extern "C" {
    fn dl_iterate_phdr(callback: unsafe extern "C" fn(*const PhdrName, usize, *mut c_void) -> i32,
        data: *mut c_void) -> i32;
    fn dlopen(name: *const c_char, flags: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> i32;
}

unsafe extern "C" fn locate_win32u(info: *const PhdrName, size: usize, out: *mut c_void) -> i32 {
    if size < std::mem::size_of::<PhdrName>() || (*info).name.is_null() {
        return 0;
    }
    let name = CStr::from_ptr((*info).name);
    if name.to_bytes().starts_with(b"/") && name.to_bytes().ends_with(b"/x86_64-unix/win32u.so") {
        *out.cast::<Option<CString>>() = Some(name.to_owned());
        return 1;
    }
    0
}

type WineQuery = unsafe extern "C" fn(u32, *const u64, *mut u64) -> i32;

unsafe fn wine_query(client: &[u64; 6], log: &ImportLog) -> Result<[u64; 5], i32> {
    // Proton loads win32u from its architecture-specific Unix payload.
    // Keep the module reference only after a compatible ABI has answered.
    static QUERY: Mutex<Option<WineQuery>> = Mutex::new(None);
    let mut cached = QUERY.lock().map_err(|_| FAILED)?;
    let mut module = std::ptr::null_mut();
    let query = if let Some(query) = *cached {
        query
    } else {
        let mut path: Option<CString> = None;
        dl_iterate_phdr(locate_win32u, std::ptr::from_mut(&mut path).cast());
        if let Some(path) = path { module = dlopen(path.as_ptr(), 2 | 4); } // RTLD_NOW | RTLD_NOLOAD
        if module.is_null() {
            log.record("native.wine_module_missing", UNSUPPORTED, format_args!(""));
            return Err(UNSUPPORTED);
        }
        let symbol = dlsym(module, c"__wine_get_vulkan_host_handles".as_ptr());
        if symbol.is_null() {
            dlclose(module);
            log.record("native.wine_symbol_missing", UNSUPPORTED, format_args!(""));
            return Err(UNSUPPORTED);
        }
        std::mem::transmute::<*mut c_void, WineQuery>(symbol)
    };
    let mut native = [0; 5];
    let status = query(1, client.as_ptr(), native.as_mut_ptr());
    if status != 0 || native.contains(&0) {
        if !module.is_null() { dlclose(module); }
        let stage = match status {
            0 => "native.wine_null_host_handle",
            1 => "native.wine_version_mismatch",
            _ => "native.wine_unsupported_device",
        };
        log.record(stage, UNSUPPORTED, format_args!("abi=1 status={status}"));
        return Err(UNSUPPORTED);
    }
    *cached = Some(query);
    Ok(native)
}

fn vk_result<T>(result: Result<T, vk::Result>) -> Result<T, i32> {
    result.map_err(|_| FAILED)
}

struct NativeDevice {
    device: Device,
    instance: Instance,
    physical: vk::PhysicalDevice,
    queue: vk::Queue,
    family: u32,
    pci: u32,
}

impl NativeDevice {
    unsafe fn load(client: &[u64; 6], log: &ImportLog) -> Result<Self, i32> {
        let native = log.result("native.wine_query", wine_query(client, log))?;
        let static_fn = ash::StaticFn {
            get_instance_proc_addr: std::mem::transmute::<u64, vk::PFN_vkGetInstanceProcAddr>(native[4]),
        };
        let instance = Instance::load(&static_fn, vk::Instance::from_raw(native[0]));
        let physical = vk::PhysicalDevice::from_raw(native[1]);
        let device_handle = vk::Device::from_raw(native[2]);
        let mut bus = vk::PhysicalDevicePCIBusInfoPropertiesEXT::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut bus);
        instance.get_physical_device_properties2(physical, &mut properties);
        if bus.pci_domain > 0xffff || bus.pci_bus > 255 || bus.pci_device > 31 || bus.pci_function > 7 {
            return Err(UNSUPPORTED);
        }
        let pci = (bus.pci_domain << 16) | (bus.pci_bus << 8) | (bus.pci_device << 3) | bus.pci_function;
        if pci == 0 { return Err(UNSUPPORTED); }
        for entry in [c"vkGetMemoryFdKHR", c"vkSignalSemaphore", c"vkWaitSemaphores"] {
            if (instance.fp_v1_0().get_device_proc_addr)(device_handle, entry.as_ptr()).is_none() {
                return Err(UNSUPPORTED);
            }
        }
        let device = Device::load(instance.fp_v1_0(), device_handle);
        let queue = vk::Queue::from_raw(native[3]);
        log.record("native.device", 0, format_args!("pci={pci:08x} family={} index={} opaque_fd=1",
            client[4], client[5]));
        Ok(Self { device, instance, physical, queue, family: u32::try_from(client[4]).map_err(|_| INVALID)?, pci })
    }

    unsafe fn shared(&self, bytes: u64, zero_flag: bool, buffer: &mut Buffer, log: &ImportLog)
        -> Result<(OwnedFd, u64), i32>
    {
        let usage = vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST;
        let mut external_properties = vk::ExternalBufferProperties::default();
        let external_info = vk::PhysicalDeviceExternalBufferInfo::default().usage(usage).handle_type(OPAQUE_FD);
        self.instance.get_physical_device_external_buffer_properties(
            self.physical, &external_info, &mut external_properties);
        let properties = external_properties.external_memory_properties;
        if !properties.compatible_handle_types.contains(OPAQUE_FD) ||
            !properties.external_memory_features.contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
        {
            return Err(UNSUPPORTED);
        }
        let mut external = vk::ExternalMemoryBufferCreateInfo::default().handle_types(OPAQUE_FD);
        let info = vk::BufferCreateInfo::default().size(bytes).usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE).push_next(&mut external);
        buffer.buffer = vk_result(self.device.create_buffer(&info, None))?;
        let required = self.device.get_buffer_memory_requirements(buffer.buffer);
        let memory = self.instance.get_physical_device_memory_properties(self.physical);
        let local = vk::MemoryPropertyFlags::DEVICE_LOCAL;
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let required_flags = if zero_flag { host } else { vk::MemoryPropertyFlags::empty() };
        let types = || (0..memory.memory_type_count).filter(|&i| required.memory_type_bits & (1 << i) != 0);
        let choose = |flags| types().find(|&i| memory.memory_types[i as usize].property_flags.contains(flags));
        let index = choose(required_flags | local).or_else(|| choose(required_flags)).ok_or(UNSUPPORTED)?;
        let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(OPAQUE_FD);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer.buffer);
        let allocation = vk::MemoryAllocateInfo::default().allocation_size(required.size).memory_type_index(index)
            .push_next(&mut export).push_next(&mut dedicated);
        buffer.memory = vk_result(self.device.allocate_memory(&allocation, None))?;
        vk_result(self.device.bind_buffer_memory(buffer.buffer, buffer.memory, 0))?;
        if zero_flag {
            let host = vk_result(self.device.map_memory(buffer.memory, FLAG_OFFSET, (RING * 4) as u64, vk::MemoryMapFlags::empty()))?;
            std::ptr::write_bytes(host.cast::<u32>(), 0, RING);
            self.device.unmap_memory(buffer.memory);
        }
        let fd_api = ash::khr::external_memory_fd::Device::new(&self.instance, &self.device);
        let fd = vk_result(fd_api.get_memory_fd(&vk::MemoryGetFdInfoKHR::default()
            .memory(buffer.memory).handle_type(OPAQUE_FD)))?;
        if fd < 0 { return Err(FAILED); }
        log.record("native.export", 0, format_args!("bytes={bytes} allocation_bytes={} memory_type={index} bits={:x}",
            required.size, required.memory_type_bits));
        Ok((OwnedFd::from_raw_fd(fd), required.size))
    }
}

#[derive(Default)]
struct Buffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
}

impl Buffer {
    unsafe fn destroy(&self, device: &Device) {
        device.destroy_buffer(self.buffer, None);
        device.free_memory(self.memory, None);
    }
}

#[derive(Default)]
struct Slot {
    commands: [vk::CommandBuffer; 3],
    epoch: u32,
    delivery_submitted: bool,
}

struct Submission {
    command: vk::CommandBuffer,
    wait: Option<(vk::Semaphore, u64)>,
    signal: Option<(vk::Semaphore, u64)>,
}

impl Submission {
    fn new(command: vk::CommandBuffer, wait: Option<(vk::Semaphore, u64)>,
        signal: Option<(vk::Semaphore, u64)>) -> Self {
        Self { command, wait, signal }
    }
}

struct QueueBatch {
    device: Device,
    queue: vk::Queue,
    commands: Vec<Submission>,
    interop: Interop,
}

thread_local! {
    static QUEUE_BATCH: RefCell<Option<Option<QueueBatch>>> = const { RefCell::new(None) };
    static EXTERNAL_USES: RefCell<Option<ExternalUses>> = const { RefCell::new(None) };
}

pub(super) fn begin_batch() -> Answer {
    QUEUE_BATCH.with_borrow_mut(|batch| {
        if batch.is_some() { return Err(INVALID); }
        *batch = Some(None);
        Ok(())
    })
}

pub(super) unsafe fn end_batch() -> Answer {
    let batch = QUEUE_BATCH.with_borrow_mut(Option::take).ok_or(INVALID)?;
    if let Some(batch) = batch {
        submit_counted(batch.interop, || submit_queue(&batch.device, batch.queue, &batch.commands),
            record_interop)?;
    }
    Ok(())
}

struct ExternalRef {
    state: Arc<WorkerState>,
    polls: PollRecord,
    commands: usize,
    interop: Interop,
}

impl ExternalRef {
    fn failed(&self) -> bool {
        self.state.failed.load(Ordering::Acquire)
    }

    fn fail(&self) {
        self.state.external_failed.store(true, Ordering::Release);
        self.state.failed.store(true, Ordering::Release);
        // Pending references keep the mapped host words alive until retirement.
        unsafe { self.polls.revoke(); }
    }
}

struct ExternalUses {
    resources: Vec<ExternalRef>,
    acquire: bool,
}

impl ExternalUses {
    fn fail(&self) {
        for resource in &self.resources { resource.fail(); }
    }
}

fn select_healthy<T: Copy>(uses: &ExternalUses, commands: &[T], selected: &mut Vec<T>) -> Interop {
    let mut commands = commands;
    let mut interop = Interop::default();
    for resource in &uses.resources {
        let (batch, rest) = commands.split_at(resource.commands);
        commands = rest;
        if resource.failed() {
            resource.fail();
        } else {
            selected.extend_from_slice(batch);
            interop.add(resource.interop);
        }
    }
    debug_assert!(commands.is_empty());
    interop
}

impl Drop for ExternalUses {
    fn drop(&mut self) {
        for resource in &self.resources {
            resource.state.external_pending.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

// The arrays and each Submission's fields are heap-owned. These raw references
// remain stable as the batch is handed across to DXVK's single submit worker.
struct PreparedExternalBatch {
    batch: QueueBatch,
    _timelines: Box<[vk::TimelineSemaphoreSubmitInfo<'static>]>,
    submits: Box<[vk::SubmitInfo<'static>]>,
    selected: Vec<vk::SubmitInfo<'static>>,
    submitted_interop: Interop,
    local_decline: bool,
    uses: ExternalUses,
    measure: bool,
    lock_wait_ns: u64,
    sequence: u64,
    service_ns: u128,
}

impl PreparedExternalBatch {
    fn new(batch: QueueBatch, uses: ExternalUses, measure: bool) -> Self {
        static TRANSFER: vk::PipelineStageFlags = vk::PipelineStageFlags::TRANSFER;
        let mut timelines = vec![vk::TimelineSemaphoreSubmitInfo::default(); batch.commands.len()].into_boxed_slice();
        let mut submits = vec![vk::SubmitInfo::default(); batch.commands.len()].into_boxed_slice();
        for ((entry, timeline), info) in batch.commands.iter().zip(timelines.iter_mut()).zip(submits.iter_mut()) {
            if let Some((semaphore, value)) = &entry.wait {
                timeline.wait_semaphore_value_count = 1;
                timeline.p_wait_semaphore_values = value;
                info.wait_semaphore_count = 1;
                info.p_wait_semaphores = semaphore;
                info.p_wait_dst_stage_mask = &TRANSFER;
            }
            if let Some((semaphore, value)) = &entry.signal {
                timeline.signal_semaphore_value_count = 1;
                timeline.p_signal_semaphore_values = value;
                info.signal_semaphore_count = 1;
                info.p_signal_semaphores = semaphore;
            }
            info.command_buffer_count = 1;
            info.p_command_buffers = &entry.command;
            info.p_next = std::ptr::from_ref(timeline).cast();
        }
        let selected = Vec::with_capacity(submits.len());
        Self { batch, _timelines: timelines, submits, selected, submitted_interop: Interop::default(),
            local_decline: false, uses, measure, lock_wait_ns: 0, sequence: 0, service_ns: 0 }
    }
}

pub(super) fn begin_external(acquire: bool, count: usize) -> Answer {
    if count == 0 || count > crate::graphics_relay_protocol::ORDERED_MAX_RESOURCES {
        return Err(INVALID);
    }
    begin_batch()?;
    EXTERNAL_USES.with_borrow_mut(|uses| {
        *uses = Some(ExternalUses { resources: Vec::with_capacity(count), acquire });
    });
    Ok(())
}

pub(super) fn abort_external() {
    QUEUE_BATCH.with_borrow_mut(Option::take);
    if let Some(uses) = EXTERNAL_USES.with_borrow_mut(Option::take) { uses.fail(); }
}

pub(super) fn seal_external(measure: bool) -> Result<(usize, u64), i32> {
    let uses = EXTERNAL_USES.with_borrow_mut(Option::take).ok_or(INVALID)?;
    let Some(batch) = QUEUE_BATCH.with_borrow_mut(Option::take).ok_or(INVALID)? else {
        return Ok((0, 0));
    };
    static NEXT_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let sequence = if measure { NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed) } else { 0 };
    let mut prepared = Box::new(PreparedExternalBatch::new(batch, uses, measure));
    prepared.sequence = sequence;
    Ok((Box::into_raw(prepared) as usize, sequence))
}

pub(super) unsafe fn submit_external(pointer: usize, lock_wait_ns: u64) -> i32 {
    let prepared = &mut *(pointer as *mut PreparedExternalBatch);
    prepared.lock_wait_ns = lock_wait_ns;
    if prepared.measure { prepared.service_ns = realtime_ns(); }
    let submits = if prepared.uses.resources.iter().any(ExternalRef::failed) {
        // Each resource owns a contiguous release/marker or acquire span.
        // Keep the healthy spans in their original order, without allocating.
        prepared.submitted_interop = select_healthy(&prepared.uses, &prepared.submits, &mut prepared.selected);
        if prepared.selected.is_empty() {
            prepared.local_decline = true;
            return crate::graphics_relay_protocol::ORDERED_DECLINED;
        }
        prepared.selected.as_slice()
    } else {
        prepared.submitted_interop = prepared.batch.interop;
        &prepared.submits
    };
    prepared.batch.device.queue_submit(prepared.batch.queue, submits, vk::Fence::null())
        .map_or_else(vk::Result::as_raw, |()| 0)
}

pub(super) unsafe fn retire_external(pointer: usize, status: i32) {
    let prepared = Box::from_raw(pointer as *mut PreparedExternalBatch);
    if status == 0 {
        record_interop(prepared.submitted_interop);
    } else if !prepared.local_decline {
        prepared.uses.fail();
        log_default_event("ordered.quarantine", 0, 0, status);
    }
    if prepared.measure {
        ordered_metric("ordered.worker", prepared.uses.acquire, prepared.lock_wait_ns, status,
            prepared.sequence, prepared.service_ns, 0);
    }
}

pub(super) fn ordered_path(active: bool) {
    log_default_event(if active { "ordered.v2_active" } else { "ordered.stock_fallback" }, 0, 0, 0);
}

pub(super) fn ordered_metric(stage: &str, acquire: bool, elapsed_ns: u64, status: i32,
    sequence: u64, service_ns: u128, flush_ns: u64,
) {
    ordered_log(stage, status, format_args!(
        "phase={} elapsed_ns={elapsed_ns} sequence={sequence} service_ns={service_ns} flush_ns={flush_ns}", if acquire { "unmap" } else { "map" }));
}

fn ordered_log(stage: &str, status: i32, fields: std::fmt::Arguments<'_>) {
    use std::sync::atomic::AtomicUsize;
    static SAMPLES: AtomicUsize = AtomicUsize::new(0);
    static LOG: OnceLock<ImportLog> = OnceLock::new();
    const LIMIT: usize = 250_000;
    let sample = SAMPLES.fetch_add(1, Ordering::Relaxed);
    if sample > LIMIT { return; }
    let log = LOG.get_or_init(ImportLog::open);
    if sample == LIMIT {
        log.record("ordered.sample_limit", FAILED, format_args!("limit={LIMIT}"));
        return;
    }
    log.record(stage, status, format_args!("realtime_ns={} {fields}", realtime_ns()));
}

fn realtime_ns() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()
}

// Recording counters travel with their commands and count only once Vulkan
// has accepted them.
fn submit_counted(interop: Interop, submit: impl FnOnce() -> Answer, record: impl FnOnce(Interop)) -> Answer {
    submit()?;
    record(interop);
    Ok(())
}

unsafe fn queue_commands<const N: usize>(vk: &NativeDevice, commands: [Submission; N], interop: Interop) -> Answer {
    QUEUE_BATCH.with_borrow_mut(|batch| match batch {
        None => submit_counted(interop, || submit_queue(&vk.device, vk.queue, &commands), record_interop),
        Some(active) => {
            let batch = active.get_or_insert_with(|| QueueBatch {
                device: vk.device.clone(), queue: vk.queue, commands: Vec::new(), interop: Interop::default(),
            });
            if batch.queue != vk.queue || batch.device.handle() != vk.device.handle() { return Err(INVALID); }
            EXTERNAL_USES.with_borrow_mut(|uses| {
                if let Some(uses) = uses {
                    let resource = uses.resources.last_mut().ok_or(INVALID)?;
                    resource.commands += N;
                    resource.interop.add(interop);
                }
                Ok::<(), i32>(())
            })?;
            batch.commands.extend(commands);
            batch.interop.add(interop);
            Ok(())
        }
    })
}

// One map per accepted release: the input image, and on the first epoch also
// the output image. A publishing acquire copies the output image back.
fn release_interop(epoch: u32, image_bytes: u64) -> Interop {
    Interop { maps: 1, bytes: if epoch == 1 { 2 * image_bytes } else { image_bytes } }
}

fn acquire_interop(published: bool, image_bytes: u64) -> Interop {
    Interop { maps: 0, bytes: if published { image_bytes } else { 0 } }
}

unsafe fn submit_queue(device: &Device, queue: vk::Queue, commands: &[Submission]) -> Answer {
    let mut timelines = commands.iter().map(|entry| {
        let waits = entry.wait.as_ref().map_or(&[][..], |(_, value)| std::slice::from_ref(value));
        let signals = entry.signal.as_ref().map_or(&[][..], |(_, value)| std::slice::from_ref(value));
        vk::TimelineSemaphoreSubmitInfo::default().wait_semaphore_values(waits).signal_semaphore_values(signals)
    }).collect::<Vec<_>>();
    let stages = [vk::PipelineStageFlags::TRANSFER];
    let submits = commands.iter().zip(&mut timelines).map(|(entry, timeline)| {
        let waits = entry.wait.as_ref().map_or(&[][..], |(semaphore, _)| std::slice::from_ref(semaphore));
        let signals = entry.signal.as_ref().map_or(&[][..], |(semaphore, _)| std::slice::from_ref(semaphore));
        let wait_stages = if waits.is_empty() { &[][..] } else { stages.as_slice() };
        vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&entry.command))
            .wait_semaphores(waits).wait_dst_stage_mask(wait_stages).signal_semaphores(signals).push_next(timeline)
    }).collect::<Vec<_>>();
    vk_result(device.queue_submit(queue, &submits, vk::Fence::null()))
}

struct ReturnJob {
    epoch: u32,
    token: u32,
    polls: Option<PollRecord>,
}

#[derive(Default)]
struct WorkerState {
    failed: AtomicBool,
    completed: AtomicU32,
    external_pending: AtomicU32,
    external_failed: AtomicBool,
    external_used: AtomicBool,
}

fn finish_return(
    already_lost: bool, wait: impl FnOnce() -> Answer, abandon: impl FnOnce(i32),
    signal: impl FnOnce() -> Answer,
) -> Answer {
    let completion = if already_lost { Err(FAILED) } else {
        catch_unwind(AssertUnwindSafe(wait)).unwrap_or(Err(FAILED))
    };
    if let Err(status) = completion { abandon(status); }
    signal()
}

enum Notice {
    Event(&'static str, u32, u32, i32),
    Safety([u64; 6]),
}

// A blocked diagnostic sink must never delay the queue or the next timeline signal.
fn log_notice(notice: Notice) {
    static NOTICES: OnceLock<Option<mpsc::SyncSender<Notice>>> = OnceLock::new();
    let log = NOTICES.get_or_init(|| {
        let (send, receive) = mpsc::sync_channel::<Notice>(16);
        thread::Builder::new().name("zluda-vk-diagnostics".into()).spawn(move || {
            for notice in receive {
                let mut log = std::io::stderr().lock();
                match notice {
                    Notice::Event(stage, epoch, token, status) => {
                        let _ = writeln!(log, "zluda-wine graphics: {stage} epoch={epoch} token={token} status={status}");
                    }
                    Notice::Safety([tick, wall, admissions, cap, fallback, depth]) => {
                        let _ = writeln!(log, "zluda-wine graphics: ordered.safety tick_ms={tick} wall_ns={wall} admissions={admissions} cap_hits={cap} locked_fallbacks={fallback} max_depth={depth}");
                    }
                }
            }
        }).ok().map(|_| send)
    });
    if let Some(log) = log { let _ = log.try_send(notice); }
}

fn log_default_event(stage: &'static str, epoch: u32, token: u32, status: i32) {
    log_notice(Notice::Event(stage, epoch, token, status));
}

pub(super) fn ordered_failure(stage: &'static str, epoch: u32, status: i32) {
    log_default_event(stage, epoch, 0, status);
}

pub(super) fn ordered_safety(tick_ms: u64, wall_ns: u64, admissions: u64,
    cap_hits: u64, locked_fallbacks: u64, depth: u64) {
    log_notice(Notice::Safety([tick_ms, wall_ns, admissions, cap_hits, locked_fallbacks, depth]));
}

struct Worker {
    send: Option<mpsc::SyncSender<ReturnJob>>,
    thread: Option<JoinHandle<()>>,
    state: Arc<WorkerState>,
}

impl Worker {
    fn start(device: &Device, returned: vk::Semaphore) -> Result<Self, i32> {
        let (send, receive) = mpsc::sync_channel::<ReturnJob>(RING);
        let state = Arc::new(WorkerState::default());
        let shared = Arc::clone(&state);
        let device = device.clone();
        let thread = thread::Builder::new().name("zluda-vk-return".into()).spawn(move || {
            let log = ImportLog::open();
            for job in receive {
                let mut abandoned = None;
                let mut poll_receipt = None;
                let result = finish_return(
                    shared.failed.load(Ordering::Acquire),
                    || unsafe {
                        wait_native_return(job.token, super::graphics_relay::record_return_watchdog)?;
                        if let Some(polls) = job.polls {
                            let [epoch, count, begin, ready, matched] = polls.read();
                            let same_epoch = epoch == u64::from(polls.epoch);
                            let marker_matched = same_epoch && matched == 1;
                            super::graphics_relay::record_poll(marker_matched, ready.wrapping_sub(begin));
                            poll_receipt = Some((polls.count_only, same_epoch, marker_matched,
                                epoch, count, begin, ready, matched, polls.diagnostics_clock_khz));
                            if !same_epoch || matched > 1 { return Err(FAILED); }
                        }
                        shared.completed.store(job.epoch, Ordering::Release);
                        Ok(())
                    },
                    |status| {
                        if let Some(polls) = job.polls { unsafe { polls.revoke(); } }
                        shared.failed.store(true, Ordering::Release);
                        abandon_return(job.token);
                        abandoned = Some(status);
                    },
                    || {
                        let signal = vk::SemaphoreSignalInfo::default().semaphore(returned)
                            .value(u64::from(job.epoch));
                        unsafe { device.signal_semaphore(&signal) }.map_err(vk::Result::as_raw)
                    },
                );
                super::graphics_relay::record_return(abandoned.is_none() && result.is_ok());
                // No diagnostic file I/O can delay a graphics signal.
                if let Some((count_only, same_epoch, marker_matched, epoch, count, begin, ready, matched, clock_khz)) = poll_receipt {
                    if clock_khz != 0 {
                        ordered_log("ordered.poll", i32::from(!same_epoch), format_args!(
                            "epoch={epoch} token={} matched={} ticks={} clock_khz={clock_khz}",
                            job.token, u8::from(marker_matched), ready.wrapping_sub(begin)));
                    }
                    if !marker_matched {
                        if !log.enabled() {
                            log_default_event("native.marker_timeout", job.epoch, job.token, FAILED);
                        }
                        log.record("native.marker_timeout", FAILED, format_args!(
                            "epoch={} token={} read_epoch={epoch} matched={matched} polls={count} begin_ticks={begin} ready_ticks={ready}",
                            job.epoch, job.token));
                    }
                    if !count_only {
                        log.record("native.poll", i32::from(!same_epoch), format_args!(
                            "epoch={epoch} token={} polls={count} begin_ticks={begin} ready_ticks={ready} matched={matched}",
                            job.token));
                    } else if log.enabled() && (job.epoch == 1 || job.epoch % 256 == 0) {
                        let (ready, missed) = super::graphics_relay::poll_totals();
                        log.record("native.poll_totals", 0, format_args!(
                            "epoch={} token={} marker_ready={ready} marker_timeout={missed}",
                            job.epoch, job.token));
                    }
                }
                if let Some(status) = abandoned {
                    if !log.enabled() {
                        log_default_event("native.return_abandoned", job.epoch, job.token, status);
                    }
                    log.record("native.return_abandoned", status,
                        format_args!("epoch={} token={}", job.epoch, job.token));
                }
                if let Err(status) = result {
                    if let Some(polls) = job.polls { unsafe { polls.revoke(); } }
                    shared.failed.store(true, Ordering::Release);
                    if !log.enabled() {
                        log_default_event("native.return_signal_failed", job.epoch, job.token, status);
                    }
                    log.record("native.return_signal_failed", status,
                        format_args!("epoch={} token={}", job.epoch, job.token));
                }
            }
        }).map_err(|_| FAILED)?;
        Ok(Self { send: Some(send), thread: Some(thread), state })
    }

    fn post(&self, job: ReturnJob) -> Result<(), i32> {
        self.send.as_ref().ok_or(FAILED)?.send(job).map_err(|_| FAILED)
    }

    fn close(&mut self) -> Result<(), i32> {
        self.send.take();
        if let Some(thread) = self.thread.take() {
            thread.join().map_err(|_| FAILED)?;
        }
        Ok(())
    }
}

pub(super) struct Pair {
    vk: NativeDevice,
    input: Buffer,
    input_stride: u64,
    output: Buffer,
    flag: Buffer,
    ready: vk::Semaphore,
    returned: vk::Semaphore,
    released: vk::Semaphore,
    delivered: vk::Semaphore,
    seed_fence: vk::Fence,
    commands: vk::CommandPool,
    slots: [Slot; RING],
    images: [VkRelayImage; 2],
    row_texels: u32,
    image_bytes: u64,
    worker: Option<Worker>,
    epoch: u32,
    posted: u32,
    acquired: u32,
    safe_to_destroy: bool,
    seed_submitted: bool,
    log: ImportLog,
}

// Uncompressed colour texel block sizes used by the D3D10 linear relay.
fn colour_pixel_bytes(format: vk::Format) -> Option<u32> {
    match format.as_raw() {
        9..=15 => Some(1), // R8
        16..=22 | 70..=76 => Some(2), // RG8, R16
        37..=69 | 77..=83 | 98..=100 => Some(4), // RGBA8, packed 10/10/10/2, RG16, R32
        91..=97 | 101..=103 => Some(8), // RGBA16, RG32
        107..=109 => Some(16), // RGBA32
        _ => None,
    }
}

pub(super) fn row_texels(image: VkRelayImage, pitch: u32, bytes: u32) -> Result<u32, i32> {
    let pixel = colour_pixel_bytes(vk::Format::from_raw(image.format as i32)).ok_or(UNSUPPORTED)?;
    if image.width == 0 || image.height == 0 || pitch % pixel != 0
        || pitch / pixel < image.width || pitch.checked_mul(image.height) != Some(bytes)
        || bytes % 4 != 0
    {
        return Err(UNSUPPORTED);
    }
    Ok(pitch / pixel)
}

// Bytes one image copy moves; both callers accept only colour formats.
fn image_bytes(image: VkRelayImage, extent: u64) -> u64 {
    colour_pixel_bytes(vk::Format::from_raw(image.format as i32)).map_or(extent,
        |pixel| u64::from(image.width) * u64::from(image.height) * u64::from(pixel))
}

impl Pair {
    pub(super) unsafe fn new(client: &[u64; 6], images: [VkRelayImage; 2], extent: u64, row_texels: u32)
        -> Result<(Self, [(OwnedFd, u64); 3], u32), i32>
    {
        let log = ImportLog::open();
        let vk = NativeDevice::load(client, &log)?;
        let pci = vk.pci;
        let image_bytes = image_bytes(images[0], extent);
        let mut pair = Self { vk, input: Buffer::default(), input_stride: extent, output: Buffer::default(),
            flag: Buffer::default(), ready: vk::Semaphore::null(), returned: vk::Semaphore::null(),
            released: vk::Semaphore::null(), delivered: vk::Semaphore::null(), seed_fence: vk::Fence::null(),
            commands: vk::CommandPool::null(), slots: Default::default(), images, row_texels, image_bytes,
            worker: None, epoch: 0, posted: 0, acquired: 0, safe_to_destroy: true, seed_submitted: false, log };
        // Do not let a queued release overwrite the input of an abandoned
        // epoch. Retain each slot until its ordinary delivery fence finishes.
        let input_bytes = extent.checked_mul(RING as u64).ok_or(OOM)?;
        let input = pair.vk.shared(input_bytes, false, &mut pair.input, &pair.log)?;
        let output = pair.vk.shared(extent, false, &mut pair.output, &pair.log)?;
        let flag = pair.vk.shared(FLAG_BYTES, true, &mut pair.flag, &pair.log)?;
        let timeline = |this: &Self| {
            let mut timeline = vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
            vk_result(this.vk.device.create_semaphore(&vk::SemaphoreCreateInfo::default().push_next(&mut timeline), None))
        };
        pair.ready = timeline(&pair)?;
        pair.returned = timeline(&pair)?;
        pair.released = timeline(&pair)?;
        pair.delivered = timeline(&pair)?;
        let device = &pair.vk.device;
        pair.commands = vk_result(device.create_command_pool(&vk::CommandPoolCreateInfo::default()
            .queue_family_index(pair.vk.family).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None))?;
        let commands = vk_result(device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default()
            .command_pool(pair.commands).command_buffer_count((RING * 3) as u32)))?;
        for (slot, commands) in pair.slots.iter_mut().zip(commands.chunks_exact(3)) {
            slot.commands.copy_from_slice(commands);
        }
        pair.seed_fence = vk_result(device.create_fence(&vk::FenceCreateInfo::default(), None))?;
        pair.worker = Some(Worker::start(device, pair.returned)?);
        Ok((pair, [input, output, flag], pci))
    }

    pub(super) fn track_external(&self, polls: Option<PollRecord>) -> Answer {
        EXTERNAL_USES.with_borrow_mut(|uses| {
            if let Some(uses) = uses {
                if uses.resources.len() == uses.resources.capacity() { return Err(INVALID); }
                let state = &self.worker.as_ref().ok_or(FAILED)?.state;
                let polls = polls.ok_or(FAILED)?;
                state.external_pending.fetch_add(1, Ordering::AcqRel);
                state.external_used.store(true, Ordering::Relaxed);
                uses.resources.push(ExternalRef { state: Arc::clone(state), polls,
                    commands: 0, interop: Interop::default() });
            }
            Ok(())
        })
    }

    pub(super) fn used_external(&self) -> bool {
        self.worker.as_ref().is_some_and(|worker| worker.state.external_used.load(Ordering::Relaxed))
    }

    fn external_failed(&self) -> bool {
        self.worker.as_ref().is_some_and(|worker| worker.state.external_failed.load(Ordering::Acquire))
    }

    pub(super) unsafe fn fail_external(&mut self, polls: Option<PollRecord>) {
        if let Some(worker) = &self.worker {
            worker.state.external_failed.store(true, Ordering::Release);
            worker.state.failed.store(true, Ordering::Release);
        }
        if let Some(polls) = polls { polls.revoke(); }
        self.quarantine();
    }

    pub(super) fn drain_external(&self) -> Answer {
        let Some(worker) = &self.worker else { return Ok(()); };
        let start = Instant::now();
        while worker.state.external_pending.load(Ordering::Acquire) != 0 {
            if self.external_failed() || start.elapsed().as_nanos() >= u128::from(CLOSE_NS) {
                return Err(FAILED);
            }
            thread::sleep(std::time::Duration::from_millis(1));
        }
        if self.external_failed() { return Err(FAILED); }
        Ok(())
    }

    pub(super) fn lost(&self) -> bool {
        self.worker.as_ref().is_some_and(|worker| worker.state.failed.load(Ordering::Acquire))
    }

    pub(super) fn quarantine(&mut self) {
        // The worker may still drain accepted jobs. Keep raw GPU objects alive,
        // but let the worker exit after the last accepted token is handled.
        self.safe_to_destroy = false;
        if let Some(worker) = &mut self.worker {
            worker.send.take();
        }
    }

    fn healthy(&self) -> Answer {
        if self.lost() { Err(FAILED) } else { Ok(()) }
    }

    unsafe fn begin(&self, command: vk::CommandBuffer) -> Answer {
        let device = &self.vk.device;
        vk_result(device.reset_command_buffer(command, vk::CommandBufferResetFlags::empty()))?;
        vk_result(device.begin_command_buffer(command, &vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)))
    }

    fn slot(epoch: u32) -> usize { epoch as usize % RING }

    pub(super) fn input_offset(&self, epoch: u32) -> u64 {
        Self::slot(epoch) as u64 * self.input_stride
    }

    unsafe fn image_copy(&self, command: vk::CommandBuffer, image: VkRelayImage, buffer: vk::Buffer,
        buffer_offset: u64, input: bool) {
        let device = &self.vk.device;
        let image_handle = vk::Image::from_raw(image.image());
        let handoff_layout = vk::ImageLayout::from_raw(image.layout as i32);
        let (transfer_layout, access) = if input {
            (vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::TRANSFER_READ)
        } else {
            (vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE)
        };
        let subresources = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1).layer_count(1);
        let barrier = vk::ImageMemoryBarrier::default().image(image_handle).subresource_range(subresources)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED).dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED);
        let any_access = vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE;
        device.cmd_pipeline_barrier(command, vk::PipelineStageFlags::ALL_COMMANDS,
            vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[],
            &[barrier.old_layout(handoff_layout).new_layout(transfer_layout).src_access_mask(any_access).dst_access_mask(access)]);
        let region = vk::BufferImageCopy::default().buffer_offset(buffer_offset).buffer_row_length(self.row_texels).image_subresource(vk::ImageSubresourceLayers::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
            .image_extent(vk::Extent3D { width: image.width, height: image.height, depth: 1 });
        if input {
            device.cmd_copy_image_to_buffer(command, image_handle, transfer_layout, buffer, &[region]);
        } else {
            device.cmd_copy_buffer_to_image(command, buffer, image_handle, transfer_layout, &[region]);
        }
        device.cmd_pipeline_barrier(command, vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::ALL_COMMANDS, vk::DependencyFlags::empty(), &[], &[],
            &[barrier.old_layout(transfer_layout).new_layout(handoff_layout).src_access_mask(access).dst_access_mask(any_access)]);
    }

    fn ownership(&self, buffer: &Buffer, offset: u64, bytes: u64, release: bool) -> vk::BufferMemoryBarrier<'static> {
        let transfer = vk::AccessFlags::TRANSFER_READ | vk::AccessFlags::TRANSFER_WRITE;
        let (src, dst, src_access, dst_access) = if release {
            (self.vk.family, EXTERNAL, transfer, vk::AccessFlags::empty())
        } else {
            (EXTERNAL, self.vk.family, vk::AccessFlags::empty(), transfer)
        };
        vk::BufferMemoryBarrier::default().buffer(buffer.buffer).offset(offset).size(bytes)
            .src_queue_family_index(src).dst_queue_family_index(dst)
            .src_access_mask(src_access).dst_access_mask(dst_access)
    }

    // Registration is the only opportunity to seed the first PE64 snapshot.
    // Map performs the device-side seed on its actual CUDA stream if this
    // bounded copy completed. Slot zero remains reserved until the first return.
    pub(super) unsafe fn seed_input(&mut self) -> Result<bool, i32> {
        if self.epoch != 0 || self.seed_submitted { return Err(INVALID); }
        let device = &self.vk.device;
        let slot = &self.slots[0];
        let command = slot.commands[0];
        self.begin(command)?;
        self.image_copy(command, self.images[0], self.input.buffer, 0, true);
        device.cmd_pipeline_barrier(command, vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::DependencyFlags::empty(), &[],
            &[self.ownership(&self.input, 0, self.input_stride, true)], &[]);
        vk_result(device.end_command_buffer(command))?;
        let commands = [command];
        let submit = vk::SubmitInfo::default().command_buffers(&commands);
        // The copy may still run after a fence timeout below, so it counts once submitted.
        submit_counted(Interop { maps: 0, bytes: self.image_bytes },
            || vk_result(device.queue_submit(self.vk.queue, &[submit], self.seed_fence)), record_interop)?;
        self.safe_to_destroy = false;
        self.seed_submitted = true;
        match device.wait_for_fences(&[self.seed_fence], true, REGISTRATION_SEED_NS) {
            Ok(()) => Ok(true),
            Err(vk::Result::TIMEOUT) => Ok(false),
            Err(error) => Err(error.as_raw()),
        }
    }

    // The caller stages a sealed FIFO batch or holds the DXVK queue lock.
    pub(super) unsafe fn release(&mut self, epoch: u32) -> Result<bool, i32> {
        if self.lost() { return Ok(false); }
        if self.epoch.checked_add(1) != Some(epoch) || self.acquired != self.epoch {
            return Err(INVALID);
        }
        let device = &self.vk.device;
        let i = Self::slot(epoch);
        if i == 0 && self.seed_submitted {
            // A registration seed may have timed out without cancelling
            // its submitted command. Slot zero cannot reset it while live.
            if !vk_result(device.get_fence_status(self.seed_fence))? {
                vk_result(device.wait_for_fences(&[self.seed_fence], true, RING_WAIT_NS))?;
            }
            self.seed_submitted = false;
        }
        let slot = &self.slots[i];
        if slot.epoch != 0 {
            if !slot.delivery_submitted { return Err(INVALID); }
            let value = u64::from(slot.epoch);
            if vk_result(device.get_semaphore_counter_value(self.delivered))? < value {
                self.log.record("native.ring_back_pressure", 0, format_args!("epoch={epoch} slot_epoch={}", slot.epoch));
                let info = vk::SemaphoreWaitInfo::default().semaphores(std::slice::from_ref(&self.delivered))
                    .values(std::slice::from_ref(&value));
                if let Err(status) = device.wait_semaphores(&info, RING_WAIT_NS) {
                    if self.lost() { return Ok(false); }
                    return Err(status.as_raw());
                }
            }
            // A synthetic abandon signal can release the fence without
            // finishing HIP. Never reuse that epoch's input storage.
            let worker = self.worker.as_ref().ok_or(FAILED)?;
            if self.lost() || worker.state.completed.load(Ordering::Acquire) < slot.epoch {
                return Ok(false);
            }
        }
        let [copy, mark, _] = slot.commands;
        self.slots[i].delivery_submitted = false;
        self.begin(copy)?;
        let input_offset = self.input_offset(epoch);
        let flag_offset = FLAG_OFFSET + (4 * i) as u64;
        self.image_copy(copy, self.images[0], self.input.buffer, input_offset, true);
        if epoch == 1 { self.image_copy(copy, self.images[1], self.output.buffer, 0, true); }
        device.cmd_pipeline_barrier(copy, vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::DependencyFlags::empty(), &[],
            &[self.ownership(&self.input, input_offset, self.input_stride, true),
              self.ownership(&self.output, 0, vk::WHOLE_SIZE, true)], &[]);
        vk_result(device.end_command_buffer(copy))?;
        self.begin(mark)?;
        device.cmd_fill_buffer(mark, self.flag.buffer, flag_offset, 4, epoch);
        device.cmd_pipeline_barrier(mark, vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::DependencyFlags::empty(), &[],
            &[self.ownership(&self.flag, flag_offset, 4, true)], &[]);
        vk_result(device.end_command_buffer(mark))?;
        let value = u64::from(epoch);
        self.safe_to_destroy = false;
        queue_commands(&self.vk, [
            Submission::new(copy, None, Some((self.ready, value))),
            Submission::new(mark, Some((self.ready, value)), Some((self.released, value))),
        ], release_interop(epoch, self.image_bytes))?;
        self.slots[i].epoch = epoch;
        self.epoch = epoch;
        Ok(true)
    }

    pub(super) fn post(&mut self, epoch: u32, token: u32, polls: Option<PollRecord>) -> Answer {
        let result = if self.epoch != epoch || self.posted.checked_add(1) != Some(epoch) || token == 0 {
            Err(INVALID)
        } else {
            self.worker.as_ref().ok_or(FAILED).and_then(|worker| worker.post(ReturnJob { epoch, token, polls }))
        };
        if result.is_err() {
            // No queue wait was submitted for this unaccepted token. Revoke
            // and quarantine its backing without blocking the caller on HIP.
            if let Some(polls) = polls { unsafe { polls.revoke(); } }
            if let Some(worker) = &self.worker { worker.state.failed.store(true, Ordering::Release); }
            self.safe_to_destroy = false;
            abandon_return(token);
            return result;
        }
        self.posted = epoch;
        Ok(())
    }

    pub(super) unsafe fn check(&self, epoch: u32, token: u32) -> Answer {
        self.healthy()?;
        if self.posted != epoch { return Err(INVALID); }
        let semaphores = [self.returned];
        let values = [u64::from(epoch)];
        let start = Instant::now();
        let wait = self.vk.device.wait_semaphores(&vk::SemaphoreWaitInfo::default()
            .semaphores(&semaphores).values(&values), ORACLE_NS);
        let status = wait.as_ref().err().map_or(0, |error| error.as_raw());
        self.log.record("native.return_wait", status, format_args!(
            "epoch={epoch} token={token} waited_us={}", start.elapsed().as_micros()));
        vk_result(wait)?;
        self.healthy()?;
        if self.worker.as_ref().ok_or(FAILED)?.state.completed.load(Ordering::Acquire) < epoch {
            return Err(FAILED);
        }
        Ok(())
    }

    // Only an epoch accepted by the worker can add a queue wait.
    pub(super) unsafe fn acquire(&mut self, epoch: u32, publish: bool) -> Answer {
        if self.posted != epoch || self.acquired.checked_add(1) != Some(epoch) { return Err(INVALID); }
        let i = Self::slot(epoch);
        let slot = &self.slots[i];
        if slot.epoch != epoch { return Err(INVALID); }
        let command = slot.commands[2];
        self.begin(command)?;
        let device = &self.vk.device;
        let input_offset = self.input_offset(epoch);
        let flag_offset = FLAG_OFFSET + (4 * i) as u64;
        let barriers = [self.ownership(&self.input, input_offset, self.input_stride, false),
            self.ownership(&self.output, 0, vk::WHOLE_SIZE, false),
            self.ownership(&self.flag, flag_offset, 4, false),
            self.ownership(&self.input, 0, self.input_stride, false)];
        let count = if epoch == 1 && self.seed_submitted { 4 } else { 3 };
        device.cmd_pipeline_barrier(command, vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &barriers[..count], &[]);
        let published = publish && !self.lost();
        if published {
            self.image_copy(command, self.images[1], self.output.buffer, 0, false);
        }
        vk_result(device.end_command_buffer(command))?;
        let value = u64::from(epoch);
        queue_commands(&self.vk, [Submission::new(command, Some((self.returned, value)),
            Some((self.delivered, value)))], acquire_interop(published, self.image_bytes))?;
        self.slots[i].delivery_submitted = true;
        self.acquired = epoch;
        Ok(())
    }

    pub(super) unsafe fn drain(&mut self) -> Answer {
        if let Some(worker) = &mut self.worker { worker.close()?; }
        let device = &self.vk.device;
        let semaphores = [self.released, self.delivered];
        let values = [u64::from(self.epoch), u64::from(self.acquired)];
        let wait = vk::SemaphoreWaitInfo::default().semaphores(&semaphores).values(&values);
        vk_result(device.wait_semaphores(&wait, CLOSE_NS))?;
        if self.seed_submitted {
            vk_result(device.wait_for_fences(&[self.seed_fence], true, CLOSE_NS))?;
        }
        self.safe_to_destroy = true;
        Ok(())
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        if !self.safe_to_destroy { return; }
        if let Some(worker) = &mut self.worker {
            if worker.close().is_err() { return; }
        }
        unsafe {
            let device = &self.vk.device;
            device.destroy_fence(self.seed_fence, None);
            device.destroy_semaphore(self.released, None);
            device.destroy_semaphore(self.delivered, None);
            device.destroy_command_pool(self.commands, None);
            device.destroy_semaphore(self.returned, None);
            device.destroy_semaphore(self.ready, None);
            self.flag.destroy(device);
            self.output.destroy(device);
            self.input.destroy(device);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::graphics_memory::wait_for_producer;
    use std::time::Duration;

    #[test]
    fn ordered_descriptors_keep_semaphore_values_and_commands_after_move() {
        let commands = vec![
            Submission::new(vk::CommandBuffer::from_raw(3), None, Some((vk::Semaphore::from_raw(9), 21))),
            Submission::new(vk::CommandBuffer::from_raw(4), Some((vk::Semaphore::from_raw(9), 21)), None),
        ];
        let uses = ExternalUses { resources: Vec::new(), acquire: false };
        let batch = QueueBatch {
            // Only construction is tested. No Vulkan entry point is called.
            device: unsafe { Device::load_with(|_| std::ptr::null(), vk::Device::null()) },
            queue: vk::Queue::null(), commands, interop: Interop::default(),
        };
        let prepared = Box::new(PreparedExternalBatch::new(batch, uses, false));
        let token = Box::into_raw(prepared);
        let prepared = unsafe { Box::from_raw(token) };
        let first = &prepared.submits[0];
        let second = &prepared.submits[1];
        unsafe {
            assert_eq!((*first.p_command_buffers).as_raw(), 3);
            assert_eq!((*second.p_command_buffers).as_raw(), 4);
            assert_eq!((*first.p_signal_semaphores).as_raw(), 9);
            assert_eq!((*second.p_wait_semaphores).as_raw(), 9);
            assert_eq!(*first.p_next.cast::<vk::TimelineSemaphoreSubmitInfo>().as_ref().unwrap()
                .p_signal_semaphore_values, 21);
            assert_eq!(*second.p_next.cast::<vk::TimelineSemaphoreSubmitInfo>().as_ref().unwrap()
                .p_wait_semaphore_values, 21);
        }
    }

    #[test]
    fn ordered_resource_failure_revokes_and_retires_once() {
        let state = Arc::new(WorkerState::default());
        let revoked = AtomicU32::new(0);
        state.external_pending.store(1, Ordering::Release);
        let uses = ExternalUses { resources: vec![ExternalRef {
            state: Arc::clone(&state), polls: PollRecord::test_record(&revoked),
            commands: 1, interop: Interop { maps: 1, bytes: 10 },
        }], acquire: true };
        assert!(!uses.resources[0].failed());
        uses.fail();
        assert!(uses.resources[0].failed());
        assert!(state.external_failed.load(Ordering::Acquire));
        assert_eq!(state.external_pending.load(Ordering::Acquire), 1);
        assert_eq!(revoked.load(Ordering::Acquire), 1);
        drop(uses);
        assert_eq!(state.external_pending.load(Ordering::Acquire), 0);
    }

    #[test]
    fn ordered_decline_keeps_other_resource_spans_in_order() {
        let states: Vec<_> = (0..3).map(|_| Arc::new(WorkerState::default())).collect();
        let revocations = [const { AtomicU32::new(0) }; 3];
        let uses = ExternalUses {
            resources: states.iter().zip(&revocations).map(|(state, revocation)| {
                state.external_pending.store(1, Ordering::Relaxed);
                ExternalRef { state: Arc::clone(state), polls: PollRecord::test_record(revocation),
                    commands: 2, interop: Interop { maps: 1, bytes: 10 } }
            }).collect(),
            acquire: false,
        };
        states[1].failed.store(true, Ordering::Release);
        let mut selected = Vec::with_capacity(6);
        let interop = select_healthy(&uses, &[1, 2, 3, 4, 5, 6], &mut selected);
        assert_eq!(selected, [1, 2, 5, 6]);
        assert_eq!(interop, Interop { maps: 2, bytes: 20 });
        assert_eq!(revocations.iter().map(|v| v.load(Ordering::Acquire)).collect::<Vec<_>>(), [0, 1, 0]);
        for state in &states { state.failed.store(true, Ordering::Release); }
        selected.clear();
        assert_eq!(select_healthy(&uses, &[1, 2, 3, 4, 5, 6], &mut selected), Interop::default());
        assert!(selected.is_empty());
        drop(uses);
        assert!(states.iter().all(|state| state.external_pending.load(Ordering::Acquire) == 0));
    }

    #[test]
    fn interop_counts_only_accepted_submissions() {
        let recorded = std::cell::RefCell::new(Vec::new());
        let record = |interop| recorded.borrow_mut().push(interop);
        // A batch of two resources: a first release, a later one and a
        // publishing return, staged and then rejected or accepted whole.
        let mut staged = Interop::default();
        staged.add(release_interop(1, 100));
        staged.add(release_interop(2, 50));
        staged.add(acquire_interop(true, 50));
        staged.add(acquire_interop(false, 100));
        assert_eq!(staged, Interop { maps: 2, bytes: 200 + 50 + 50 });
        assert_eq!(submit_counted(staged, || Err(FAILED), record), Err(FAILED));
        assert!(recorded.borrow().is_empty());
        assert_eq!(submit_counted(staged, || Ok(()), record), Ok(()));
        assert_eq!(*recorded.borrow(), [staged]);
    }

    #[test]
    fn image_bytes_count_texels_not_the_padded_extent() {
        let image = |format, width, height| VkRelayImage { handle: [1, 0], layout: 1, format, width, height };
        assert_eq!(image_bytes(image(109, 640, 360), 4 << 20), 640 * 360 * 16); // RGBA32F
        assert_eq!(image_bytes(image(37, 1280, 720), 4 << 20), 1280 * 720 * 4); // RGBA8
        assert_eq!(image_bytes(image(0, 8, 8), 65536), 65536);
    }

    // The no-oracle worker runs this path after Vulkan has queued its wait.
    // Completing the fake producer is deliberately held past the soft limit.
    #[test]
    fn delayed_producer_keeps_copy_blocked_through_timeout() {
        const PENDING: i32 = 600;
        let (timed_out, timeout_notice) = mpsc::channel();
        let payload = AtomicU32::new(0);
        let delivered = AtomicU32::new(0);

        thread::scope(|scope| {
            let worker = scope.spawn(|| finish_return(false,
                || wait_for_producer(
                    || if payload.load(Ordering::Acquire) == 17 { 0 } else { PENDING },
                    || timed_out.send(()).unwrap(),
                    Duration::ZERO, Duration::from_secs(5)),
                |_| panic!("soft watchdog must not abandon a healthy producer"),
                || {
                    delivered.store(payload.load(Ordering::Acquire), Ordering::Release);
                    Ok(())
                },
            ));
            timeout_notice.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(delivered.load(Ordering::Acquire), 0);
            payload.store(17, Ordering::Release);
            assert_eq!(worker.join().unwrap(), Ok(()));
        });

        assert_eq!(delivered.load(Ordering::Acquire), 17);
    }

    #[test]
    fn linear_colour_shapes_support_padded_rows_and_reject_other_planes() {
        for (format, width, height, pitch, row) in [
            (44, 640, 360, 2560, 640),
            (109, 127, 19, 2048, 128),
            (9, 13, 17, 256, 256),
            (70, 65, 2, 256, 128),
            (97, 5, 3, 256, 32),
        ] {
            let image = VkRelayImage { format, width, height, ..Default::default() };
            assert_eq!(row_texels(image, pitch, pitch * height), Ok(row));
            assert_eq!(row_texels(image, pitch, pitch * height - 1), Err(UNSUPPORTED));
            assert_eq!(row_texels(VkRelayImage { format: 126, ..image },
                pitch, pitch * height), Err(UNSUPPORTED));
        }
    }

    #[test]
    fn expired_and_failed_jobs_revoke_before_the_only_signal() {
        for status in [600, 719] {
            let revoked = AtomicBool::new(false);
            let signalled = AtomicU32::new(0);
            let result = finish_return(false,
                || wait_for_producer(|| status, || (), Duration::ZERO, Duration::ZERO),
                |error| { assert_eq!(error, status); revoked.store(true, Ordering::Release); },
                || {
                    assert!(revoked.load(Ordering::Acquire));
                    assert_eq!(signalled.fetch_add(1, Ordering::Relaxed), 0);
                    Ok(())
                },
            );
            assert_eq!(result, Ok(()));
            assert_eq!(signalled.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn abandoned_return_only_releases_the_queued_input_into_its_own_slot() {
        let abandoned_epoch = 1;
        let queued_epoch = 2;
        let producer_slot = Pair::slot(abandoned_epoch);
        let queued_slot = Pair::slot(queued_epoch);
        assert_ne!(producer_slot, queued_slot);

        let mut snapshots = [0; RING];
        snapshots[producer_slot] = 17;
        let revoked = AtomicBool::new(false);
        assert_eq!(finish_return(false, || Err(600),
            |_| revoked.store(true, Ordering::Release),
            || {
                assert!(revoked.load(Ordering::Acquire));
                snapshots[queued_slot] = 23;
                Ok(())
            },
        ), Ok(()));
        assert_eq!(snapshots[producer_slot], 17);
        assert_eq!(snapshots[queued_slot], 23);
    }

    #[test]
    fn loss_and_panic_still_drain_one_signal_per_job() {
        for already_lost in [false, true] {
            let revoked = AtomicBool::new(false);
            assert_eq!(finish_return(already_lost,
                || panic!("worker must contain producer failure"),
                |_| revoked.store(true, Ordering::Release),
                || { assert!(revoked.load(Ordering::Acquire)); Ok(()) },
            ), Ok(()));
        }
    }
}
