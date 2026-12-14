// SPDX-License-Identifier: MIT OR Apache-2.0
//! Shared staging and submissions on DXVK’s graphics queue.
use super::{graphics_memory::{abandon_return, wait_native_return, ImportLog}, graphics_gate::{PollRecord, RING}, *};
use ash::{vk::{self, Handle}, Device, Instance};
use std::{
    os::fd::{FromRawFd, OwnedFd},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{atomic::{AtomicBool, AtomicU32, Ordering}, mpsc, Arc},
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
        -> Result<OwnedFd, i32>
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
        if required.size != bytes { return Err(UNSUPPORTED); }
        let memory = self.instance.get_physical_device_memory_properties(self.physical);
        let want = vk::MemoryPropertyFlags::DEVICE_LOCAL | vk::MemoryPropertyFlags::HOST_VISIBLE |
            vk::MemoryPropertyFlags::HOST_COHERENT;
        let index = (0..memory.memory_type_count).find(|&i| {
            required.memory_type_bits & (1 << i) != 0 &&
                memory.memory_types[i as usize].property_flags.contains(want)
        }).ok_or(UNSUPPORTED)?;
        let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(OPAQUE_FD);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer.buffer);
        let allocation = vk::MemoryAllocateInfo::default().allocation_size(bytes).memory_type_index(index)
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
        log.record("native.export", 0, format_args!("bytes={bytes} memory_type={index} bits={:x}",
            required.memory_type_bits));
        Ok(OwnedFd::from_raw_fd(fd))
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
    release: vk::Fence,
    delivery: vk::Fence,
    epoch: u32,
    release_submitted: bool,
    delivery_submitted: bool,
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
                                epoch, count, begin, ready, matched));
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
                if let Some((count_only, same_epoch, marker_matched, epoch, count, begin, ready, matched)) = poll_receipt {
                    if !marker_matched {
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
                    log.record("native.return_abandoned", status,
                        format_args!("epoch={} token={}", job.epoch, job.token));
                }
                if let Err(status) = result {
                    if let Some(polls) = job.polls { unsafe { polls.revoke(); } }
                    shared.failed.store(true, Ordering::Release);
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
    commands: vk::CommandPool,
    slots: [Slot; RING],
    images: [VkRelayImage; 2],
    row_texels: u32,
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

impl Pair {
    pub(super) unsafe fn new(client: &[u64; 6], images: [VkRelayImage; 2], extent: u64, row_texels: u32)
        -> Result<(Self, [OwnedFd; 3], u32), i32>
    {
        let log = ImportLog::open();
        let vk = NativeDevice::load(client, &log)?;
        let pci = vk.pci;
        let mut pair = Self { vk, input: Buffer::default(), input_stride: extent, output: Buffer::default(),
            flag: Buffer::default(), ready: vk::Semaphore::null(), returned: vk::Semaphore::null(),
            commands: vk::CommandPool::null(), slots: Default::default(), images, row_texels,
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
        let device = &pair.vk.device;
        pair.commands = vk_result(device.create_command_pool(&vk::CommandPoolCreateInfo::default()
            .queue_family_index(pair.vk.family).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None))?;
        let commands = vk_result(device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default()
            .command_pool(pair.commands).command_buffer_count((RING * 3) as u32)))?;
        for (slot, commands) in pair.slots.iter_mut().zip(commands.chunks_exact(3)) {
            slot.commands.copy_from_slice(commands);
            slot.release = vk_result(device.create_fence(&vk::FenceCreateInfo::default(), None))?;
            slot.delivery = vk_result(device.create_fence(&vk::FenceCreateInfo::default(), None))?;
        }
        pair.worker = Some(Worker::start(device, pair.returned)?);
        Ok((pair, [input, output, flag], pci))
    }

    pub(super) fn lost(&self) -> bool {
        self.worker.as_ref().is_some_and(|worker| worker.state.failed.load(Ordering::Acquire))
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
            vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::DependencyFlags::empty(), &[], &[],
            &[self.ownership(&self.input, 0, self.input_stride, true)], &[]);
        vk_result(device.end_command_buffer(command))?;
        let commands = [command];
        let submit = vk::SubmitInfo::default().command_buffers(&commands);
        vk_result(device.queue_submit(self.vk.queue, &[submit], slot.release))?;
        self.safe_to_destroy = false;
        self.seed_submitted = true;
        match device.wait_for_fences(&[slot.release], true, REGISTRATION_SEED_NS) {
            Ok(()) => Ok(true),
            Err(vk::Result::TIMEOUT) => Ok(false),
            Err(error) => Err(error.as_raw()),
        }
    }

    // The PE caller holds the public DXVK submission-queue lock for this call.
    pub(super) unsafe fn release(&mut self, epoch: u32) -> Result<bool, i32> {
        if self.lost() { return Ok(false); }
        if self.epoch.checked_add(1) != Some(epoch) || self.acquired != self.epoch {
            return Err(INVALID);
        }
        let device = &self.vk.device;
        let i = Self::slot(epoch);
        let slot = &self.slots[i];
        if slot.epoch != 0 {
            if !slot.delivery_submitted { return Err(INVALID); }
            if !vk_result(device.get_fence_status(slot.delivery))? {
                self.log.record("native.ring_back_pressure", 0, format_args!("epoch={epoch} slot_epoch={}", slot.epoch));
                if let Err(status) = device.wait_for_fences(&[slot.delivery], true, RING_WAIT_NS) {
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
        let release_fence = slot.release;
        let [copy, mark, _] = slot.commands;
        if i == 0 { self.seed_submitted = false; }
        vk_result(device.reset_fences(&[slot.release, slot.delivery]))?;
        self.slots[i].release_submitted = false;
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
        let value = [u64::from(epoch)];
        let semaphores = [self.ready];
        let copies = [copy];
        let markers = [mark];
        let stages = [vk::PipelineStageFlags::TRANSFER];
        let mut signal = vk::TimelineSemaphoreSubmitInfo::default().signal_semaphore_values(&value);
        let mut wait = vk::TimelineSemaphoreSubmitInfo::default().wait_semaphore_values(&value);
        let submits = [
            vk::SubmitInfo::default().command_buffers(&copies).signal_semaphores(&semaphores).push_next(&mut signal),
            vk::SubmitInfo::default().command_buffers(&markers).wait_semaphores(&semaphores)
                .wait_dst_stage_mask(&stages).push_next(&mut wait),
        ];
        self.safe_to_destroy = false;
        vk_result(device.queue_submit(self.vk.queue, &submits, release_fence))?;
        self.slots[i].epoch = epoch;
        self.slots[i].release_submitted = true;
        self.epoch = epoch;
        Ok(true)
    }

    pub(super) fn post(&mut self, epoch: u32, token: u32, polls: Option<PollRecord>) -> Answer {
        if self.epoch != epoch || self.posted.checked_add(1) != Some(epoch) || token == 0 {
            return Err(INVALID);
        }
        self.worker.as_ref().ok_or(FAILED)?.post(ReturnJob { epoch, token, polls })?;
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
        let semaphores = [self.returned];
        let values = [u64::from(epoch)];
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
            vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &barriers[..count], &[]);
        if publish && !self.lost() {
            self.image_copy(command, self.images[1], self.output.buffer, 0, false);
        }
        vk_result(device.end_command_buffer(command))?;
        let commands = [command];
        let stages = [vk::PipelineStageFlags::TRANSFER];
        let mut timeline = vk::TimelineSemaphoreSubmitInfo::default().wait_semaphore_values(&values);
        let submit = vk::SubmitInfo::default().command_buffers(&commands)
            .wait_semaphores(&semaphores).wait_dst_stage_mask(&stages).push_next(&mut timeline);
        vk_result(device.queue_submit(self.vk.queue, &[submit], slot.delivery))?;
        self.slots[i].delivery_submitted = true;
        self.acquired = epoch;
        Ok(())
    }

    pub(super) unsafe fn drain(&mut self) -> Answer {
        if let Some(worker) = &mut self.worker { worker.close()?; }
        let device = &self.vk.device;
        let fences: Vec<_> = self.slots.iter().flat_map(|slot| [
            slot.release_submitted.then_some(slot.release),
            slot.delivery_submitted.then_some(slot.delivery),
        ]).flatten().chain(self.seed_submitted.then_some(self.slots[0].release)).collect();
        if !fences.is_empty() {
            vk_result(device.wait_for_fences(&fences, true, CLOSE_NS))?;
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
            for slot in &self.slots {
                device.destroy_fence(slot.delivery, None);
                device.destroy_fence(slot.release, None);
            }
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
