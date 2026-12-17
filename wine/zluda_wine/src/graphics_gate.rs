// SPDX-License-Identifier: MIT OR Apache-2.0
//! Bounded Vulkan-to-HIP hand-off for shared graphics resources.
use super::*;
use super::graphics_memory::{Hip, ImportLog};
use std::{collections::BTreeMap, os::fd::{AsRawFd, OwnedFd}, sync::atomic::{AtomicU32, Ordering}};

const FLAG_OFFSET: u64 = 4096;
const HOST_FAILURE: i32 = 999;
const HIP_DEVICE_ATTRIBUTE_WALL_CLOCK_RATE: i32 = 10017; // HIP 7.2.4
const INPUT_POLL_MS: u64 = 250;
const SOURCE: &CStr = unsafe { CStr::from_bytes_with_nul_unchecked(concat!(
    include_str!("graphics_gate.hip"), "\0").as_bytes()) };

// Pinned HIP 7.2.4 hipPointerAttribute_t on x86_64.
#[repr(C)]
#[derive(Default)]
struct PointerAttributes {
    kind: i32,
    device: i32,
    device_pointer: u64,
    host_pointer: u64,
    managed: i32,
    flags: u32,
}

const _: () = {
    assert!(std::mem::size_of::<PointerAttributes>() == 32);
    assert!(std::mem::offset_of!(PointerAttributes, device_pointer) == 8);
};

macro_rules! hip_symbol {
    ($log:ident, $name:literal) => {
        std::mem::transmute(crate::unix_wrappers::symbol(concat!($name, "\0").as_bytes())
            .map_err(|error| {
                $log.record("flag.symbol", error.0.get() as i32, format_args!("name={}", $name));
                UNSUPPORTED
            })?)
    };
}

struct Api {
    range: unsafe extern "C" fn(*mut u64, *mut usize, u64) -> i32,
    pointer: unsafe extern "C" fn(*mut PointerAttributes, u64) -> i32,
    attribute: unsafe extern "C" fn(*mut i32, i32, i32) -> i32,
    load: unsafe extern "C" fn(*mut usize, *const u8) -> i32,
    function: unsafe extern "C" fn(*mut usize, usize, *const c_char) -> i32,
    unload: unsafe extern "C" fn(usize) -> i32,
    launch: unsafe extern "C" fn(usize, u32, u32, u32, u32, u32, u32, u32, usize,
        *mut *mut c_void, *mut *mut c_void) -> i32,
}

impl Api {
    unsafe fn resolve(log: &ImportLog) -> Result<Self, i32> {
        Ok(Self {
            range: hip_symbol!(log, "hipMemGetAddressRange"),
            pointer: hip_symbol!(log, "hipPointerGetAttributes"),
            attribute: hip_symbol!(log, "hipDeviceGetAttribute"),
            load: hip_symbol!(log, "hipModuleLoadData"),
            function: hip_symbol!(log, "hipModuleGetFunction"),
            unload: hip_symbol!(log, "hipModuleUnload"),
            launch: hip_symbol!(log, "hipModuleLaunchKernel"),
        })
    }
}

fn check(code: i32) -> Answer {
    if code == 0 { Ok(()) } else { Err(HOST_FAILURE) }
}

fn checked(log: &ImportLog, stage: &str, code: i32, fields: std::fmt::Arguments<'_>) -> Answer {
    log.record(stage, code, fields);
    check(code)
}

unsafe fn compiler_log_tail(compiler: &crate::unix_wrappers::HipRtcCompiler, program: usize)
    -> Result<String, i32>
{
    let size: unsafe extern "C" fn(usize, *mut usize) -> i32 =
        std::mem::transmute(compiler.symbol(b"hiprtcGetProgramLogSize\0")?);
    let read: unsafe extern "C" fn(usize, *mut u8) -> i32 =
        std::mem::transmute(compiler.symbol(b"hiprtcGetProgramLog\0")?);
    let mut bytes = 0;
    let status = size(program, &mut bytes);
    if status != 0 { return Err(status); }
    if bytes == 0 { return Ok(String::new()); }
    if bytes > 64 * 1024 { return Ok(format!("<log omitted: {bytes} bytes>")); }
    let mut buffer = vec![0; bytes];
    let status = read(program, buffer.as_mut_ptr());
    if status != 0 { return Err(status); }
    let content = buffer.strip_suffix(&[0]).unwrap_or(&buffer);
    Ok(String::from_utf8_lossy(&content[content.len().saturating_sub(512)..]).into_owned())
}

unsafe fn compile(log: &ImportLog) -> Result<Vec<u8>, i32> {
    let compiler = log.result("compiler.open",
        crate::unix_wrappers::graphics_compiler(|stage, status, fields| log.record(stage, status, fields)))?;
    macro_rules! rtc {
        ($name:literal) => {
            std::mem::transmute(compiler.symbol(concat!($name, "\0").as_bytes()).map_err(|status| {
                log.record("compiler.symbol", status, format_args!("name={}", $name));
                status
            })?)
        };
    }
    let create: unsafe extern "C" fn(*mut usize, *const c_char, *const c_char, i32,
        *const *const c_char, *const *const c_char) -> i32 = rtc!("hiprtcCreateProgram");
    let build: unsafe extern "C" fn(usize, i32, *const *const c_char) -> i32 = rtc!("hiprtcCompileProgram");
    let size: unsafe extern "C" fn(usize, *mut usize) -> i32 = rtc!("hiprtcGetCodeSize");
    let code: unsafe extern "C" fn(usize, *mut u8) -> i32 = rtc!("hiprtcGetCode");
    let destroy: unsafe extern "C" fn(*mut usize) -> i32 = rtc!("hiprtcDestroyProgram");
    let mut program = 0;
    let status = create(&mut program, SOURCE.as_ptr(), c"copy_shared_input.hip".as_ptr(), 0,
        std::ptr::null(), std::ptr::null());
    checked(log, "compiler.hiprtcCreateProgram", status, format_args!(""))?;
    let result = (|| {
        // With no target option, HIPRTC gets the active device's GCN target
        // and feature flags from HIP. The caller has matched this to Vulkan.
        let status = build(program, 0, std::ptr::null());
        if log.enabled() {
            let tail = compiler_log_tail(compiler, program);
            log.record("compiler.hiprtcCompileProgram", status, format_args!("target=active_device log_tail={tail:?}"));
        }
        check(status)?;
        let mut count = 0;
        let status = size(program, &mut count);
        checked(log, "compiler.hiprtcGetCodeSize", status, format_args!("bytes={count}"))?;
        if !(64..=1 << 20).contains(&count) { return Err(HOST_FAILURE); }
        let mut elf = vec![0; count];
        let status = code(program, elf.as_mut_ptr());
        checked(log, "compiler.hiprtcGetCode", status, format_args!(""))?;
        if !elf.starts_with(b"\x7fELF") { return Err(HOST_FAILURE); }
        Ok(elf)
    })();
    let cleanup = checked(log, "compiler.hiprtcDestroyProgram", destroy(&mut program), format_args!(""));
    let image = result?;
    cleanup?;
    Ok(image)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Epoch {
    #[default]
    Idle,
    Armed(u32, bool),
    Launched(u32),
    Verified(u32),
    Compared(u32),
}

impl Epoch {
    fn finish_read_only(&mut self, epoch: u32) -> Answer {
        if !matches!(*self, Self::Launched(value) | Self::Verified(value) | Self::Compared(value)
            if value == epoch) { return Err(INVALID); }
        *self = Self::Idle;
        Ok(())
    }
}

pub(super) const RING: usize = 8;
const STATS_WORDS: usize = 5;
const REVOKED_OFFSET: usize = RING * STATS_WORDS * std::mem::size_of::<u64>();

struct PollStats {
    host: usize,
    device: u64,
    free: unsafe extern "C" fn(usize) -> i32,
}

impl PollStats {
    unsafe fn allocate(log: &ImportLog) -> Result<Self, i32> {
        let allocate: unsafe extern "C" fn(*mut usize, usize, u32) -> i32 =
            hip_symbol!(log, "hipHostMalloc");
        let pointer: unsafe extern "C" fn(*mut u64, usize, u32) -> i32 =
            hip_symbol!(log, "hipHostGetDevicePointer");
        let free: unsafe extern "C" fn(usize) -> i32 = hip_symbol!(log, "hipHostFree");
        let mut host = 0;
        let bytes = REVOKED_OFFSET + std::mem::size_of::<u32>();
        check(allocate(&mut host, bytes, 2))?; // hipHostMallocMapped
        if host == 0 { return Err(HOST_FAILURE); }
        std::ptr::write_bytes(host as *mut u8, 0, bytes);
        let mut device = 0;
        if pointer(&mut device, host, 0) != 0 || device == 0 {
            free(host);
            return Err(HOST_FAILURE);
        }
        Ok(Self { host, device, free })
    }

    fn offset(epoch: u32) -> usize {
        (epoch as usize % RING) * STATS_WORDS * std::mem::size_of::<u64>()
    }
}

#[derive(Clone, Copy)]
pub(super) struct PollRecord {
    pub(super) address: usize,
    revoked: usize,
    pub(super) epoch: u32,
    pub(super) count_only: bool,
    pub(super) diagnostics_clock_khz: u64,
}

impl PollRecord {
    #[cfg(test)]
    pub(super) fn test_record(revoked: &AtomicU32) -> Self {
        Self { address: 0, revoked: std::ptr::from_ref(revoked) as usize, epoch: 1,
            count_only: true, diagnostics_clock_khz: 0 }
    }

    // The worker observes HIP's system-release event before reading this slot.
    // The next Vulkan marker for the same slot cannot precede that observation.
    pub(super) unsafe fn read(self) -> [u64; STATS_WORDS] {
        std::ptr::read_volatile(self.address as *const [u64; STATS_WORDS])
    }

    pub(super) unsafe fn revoke(self) {
        // hipHostMallocMapped gives CLR system-scope atomic coherence.
        AtomicU32::from_ptr(self.revoked as *mut u32).store(1, Ordering::Release);
    }
}

fn verify_input_epoch(epoch: u32, [observed, _, _, _, matched]: [u64; STATS_WORDS]) -> Answer {
    if observed == u64::from(epoch) && matched == 1 { Ok(()) } else { Err(HOST_FAILURE) }
}

#[derive(Debug, PartialEq, Eq)]
enum InputDispatch { Poll, Copy }

fn kernel_arguments<const N: usize>(values: &[u64; N]) -> [*mut c_void; N] {
    values.each_ref().map(|arg| std::ptr::from_ref(arg).cast_mut().cast())
}

fn queue_input(mut launch: impl FnMut(InputDispatch) -> Answer) -> Answer {
    launch(InputDispatch::Poll)?;
    launch(InputDispatch::Copy)
}

pub(super) struct Gate {
    api: Api,
    handle: usize,
    flag: u64,
    hip: Hip,
    completion: u64,
    module: usize,
    poll_kernel: usize,
    copy_kernel: usize,
    publish_kernel: usize,
    destination: u64,
    bytes: usize,
    snapshot: u64,
    max_ticks: u64,
    last_epoch: u32,
    epoch: Epoch,
    polls: Option<PollStats>,
}

#[cfg(test)]
macro_rules! unused_graphics_fn {
    ($($parameter:ty),*) => {{
        unsafe extern "C" fn unused($(_: $parameter),*) -> i32 { 801 }
        unused
    }};
}

#[cfg(test)]
pub(super) use unused_graphics_fn;

impl Gate {
    #[cfg(test)]
    pub(super) fn armed_fixture(hip: Hip) -> Self {
        Self {
            api: Api {
                range: unused_graphics_fn!(*mut u64, *mut usize, u64),
                pointer: unused_graphics_fn!(*mut PointerAttributes, u64),
                attribute: unused_graphics_fn!(*mut i32, i32, i32),
                load: unused_graphics_fn!(*mut usize, *const u8),
                function: unused_graphics_fn!(*mut usize, usize, *const c_char),
                unload: unused_graphics_fn!(usize),
                launch: unused_graphics_fn!(usize, u32, u32, u32, u32, u32, u32, u32,
                    usize, *mut *mut c_void, *mut *mut c_void),
            },
            handle: 0, flag: 0, hip, completion: 0, module: 0, poll_kernel: 0,
            copy_kernel: 0, publish_kernel: 0, destination: 0, bytes: 0, snapshot: 0,
            max_ticks: 0, last_epoch: 1, epoch: Epoch::Armed(1, false), polls: None,
        }
    }

    pub(super) unsafe fn import(
        fd: &(OwnedFd, u64), destination: u64, hip: Hip, bytes: usize, writable_input: bool, seed_from_destination: bool,
        publication: bool, log: &ImportLog,
    ) -> Result<Self, i32> {
        let mut this = Self {
            api: log.result("flag.resolve", Api::resolve(log))?, handle: 0, flag: 0, hip, completion: 0,
            module: 0, poll_kernel: 0, copy_kernel: 0, publish_kernel: 0, destination, bytes, snapshot: 0,
            max_ticks: 0, last_epoch: 0, epoch: Epoch::Idle, polls: None,
        };
        let result = log.result("flag.init", this.init(fd, publication, log)).and_then(|()| {
            if writable_input {
                log.result("flag.input_snapshot", native("cuMemAlloc_v2",
                    &[mutable(&mut this.snapshot), bytes as u64]))?;
                if seed_from_destination {
                    native("cuMemcpyDtoD_v2", &[this.snapshot, destination, bytes as u64])?;
                } else {
                    // The first PE64 Map has no earlier upload to retain.
                    native("cuMemsetD8_v2", &[this.snapshot, 0, bytes as u64])?;
                }
            }
            Ok(())
        });
        if let Err(error) = result {
            let _ = this.close();
            return Err(error);
        }
        Ok(this)
    }

    unsafe fn init(&mut self, fd: &(OwnedFd, u64), publication: bool, log: &ImportLog) -> Answer {
        let mut device = -1i32;
        log.result("flag.cuCtxGetDevice", native("cuCtxGetDevice", &[mutable(&mut device)]))?;
        let mut khz = 0;
        let status = (self.api.attribute)(&mut khz, HIP_DEVICE_ATTRIBUTE_WALL_CLOCK_RATE, device);
        checked(log, "flag.hipDeviceGetAttribute", status, format_args!(
            "device={device} attribute={HIP_DEVICE_ATTRIBUTE_WALL_CLOCK_RATE} khz={khz}"))?;
        if khz <= 0 { return Err(UNSUPPORTED); }
        self.max_ticks = (khz as u64) * INPUT_POLL_MS;
        // HIPRTC's default architecture is device-specific. Keep separate code
        // objects for each ordinal even when two GPUs share this process.
        static IMAGES: Mutex<BTreeMap<i32, Vec<u8>>> = Mutex::new(BTreeMap::new());
        let mut images = IMAGES.lock().map_err(|_| HOST_FAILURE)?;
        let image = match images.entry(device) {
            std::collections::btree_map::Entry::Occupied(found) => found.into_mut(),
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(log.result("compiler.compile", compile(log))?)
            }
        };
        let status = (self.api.load)(&mut self.module, image.as_ptr());
        checked(log, "compiler.hipModuleLoadData", status, format_args!("bytes={} device={device}", image.len()))?;
        drop(images);
        let status = (self.api.function)(&mut self.poll_kernel, self.module, c"poll_shared_input".as_ptr());
        checked(log, "compiler.hipModuleGetFunction", status, format_args!("name=poll_shared_input"))?;
        let status = (self.api.function)(&mut self.copy_kernel, self.module, c"copy_shared_input".as_ptr());
        checked(log, "compiler.hipModuleGetFunction", status, format_args!("name=copy_shared_input"))?;
        if publication {
            let status = (self.api.function)(&mut self.publish_kernel, self.module, c"publish_shared_output".as_ptr());
            checked(log, "compiler.hipModuleGetFunction", status, format_args!("name=publish_shared_output"))?;
        }

        (self.handle, self.flag) = self.hip.import_external(fd.0.as_raw_fd(), fd.1, "flag", log)?;
        if self.flag % std::mem::align_of::<u32>() as u64 != 0 {
            return Err(UNSUPPORTED);
        }
        let flag_word = self.flag.checked_add(FLAG_OFFSET).ok_or(UNSUPPORTED)?;
        let mut base = 0;
        let mut bytes = 0;
        let status = (self.api.range)(&mut base, &mut bytes, flag_word);
        checked(log, "flag.hipMemGetAddressRange", status, format_args!(
            "bytes={bytes} base_matches={} base_null={}", base == self.flag, base == 0))?;
        let mut attributes = PointerAttributes::default();
        let status = (self.api.pointer)(&mut attributes, flag_word);
        checked(log, "flag.hipPointerGetAttributes", status, format_args!(
            "device={} expected={device} pointer_matches={}", attributes.device,
            attributes.device_pointer == flag_word))?;
        // Pinned CLR's external-buffer view may have a null SVM base and
        // reports ordinal zero even for another GPU. The import device was
        // already verified against Vulkan by PCI identity before import.
        if bytes as u64 != fd.1 || (base != 0 && base != self.flag) ||
            attributes.device_pointer != flag_word
        {
            return Err(UNSUPPORTED);
        }
        log.result("flag.cuMemAlloc_v2", native("cuMemAlloc_v2", &[mutable(&mut self.completion), 4]))?;
        log.result("flag.cuMemsetD8_v2", native("cuMemsetD8_v2", &[self.completion, 0, 4]))?;
        self.polls = Some(PollStats::allocate(log)?);
        Ok(())
    }

    pub(super) unsafe fn seed_on(&self, source: u64, stream: u64) -> Answer {
        if self.snapshot == 0 { return Err(INVALID); }
        native("cuMemcpyDtoDAsync_v2", &[self.snapshot, source, self.bytes as u64, stream])
    }

    pub(super) fn active(&self) -> bool { self.epoch != Epoch::Idle }

    pub(super) fn arm(&mut self, epoch: u32) -> Answer {
        if self.active() || self.last_epoch.checked_add(1) != Some(epoch) { return Err(INVALID); }
        self.epoch = Epoch::Armed(epoch, false);
        self.last_epoch = epoch;
        Ok(())
    }

    pub(super) fn bind(&mut self) -> Answer {
        let Epoch::Armed(epoch, _) = self.epoch else { return Err(INVALID); };
        self.epoch = Epoch::Armed(epoch, true);
        Ok(())
    }

    pub(super) unsafe fn enqueue(&mut self, source: u64, stream: usize) -> Answer {
        if stream != 0 { return Err(UNSUPPORTED); }
        self.enqueue_on(source, stream)
    }

    pub(super) unsafe fn enqueue_on(&mut self, source: u64, stream: usize) -> Answer {
        let Epoch::Armed(epoch, true) = self.epoch else { return Err(INVALID); };
        let flag = self.flag + FLAG_OFFSET + (4 * (epoch as usize % RING)) as u64;
        let words = (self.bytes / 4) as u32;
        let polls = self.polls.as_ref().ok_or(HOST_FAILURE)?;
        let stats = polls.device + PollStats::offset(epoch) as u64;
        let plan = [flag, u64::from(epoch), self.max_ticks, self.completion, stats];
        let copy = [flag, self.completion, u64::from(epoch), source, self.destination,
            u64::from(words), self.snapshot];
        let mut poll_args = kernel_arguments(&plan);
        let mut copy_args = kernel_arguments(&copy);
        queue_input(
            |leg| {
                let (function, blocks, threads, arguments) = match leg {
                    InputDispatch::Poll => (self.poll_kernel, 1, 1, poll_args.as_mut_slice()),
                    InputDispatch::Copy => (self.copy_kernel, words.div_ceil(256), 256, copy_args.as_mut_slice()),
                };
                check((self.api.launch)(function, blocks, 1, 1, threads, 1, 1, 0, stream,
                    arguments.as_mut_ptr(), std::ptr::null_mut()))
            },
        )?;
        self.epoch = Epoch::Launched(epoch);
        Ok(())
    }

    pub(super) unsafe fn verify_after_sync(&mut self) -> Answer {
        let Epoch::Launched(epoch) = self.epoch else { return Ok(()); };
        if !graphics_oracle() { return Ok(()); }
        let poll = self.poll_record(epoch, false).ok_or(HOST_FAILURE)?;
        verify_input_epoch(epoch, poll.read())?;
        self.epoch = Epoch::Verified(epoch);
        Ok(())
    }

    pub(super) fn comparison_address(&self) -> Result<u64, i32> {
        if !matches!(self.epoch, Epoch::Verified(_)) { return Err(INVALID); }
        Ok(if self.snapshot != 0 { self.snapshot } else { self.destination })
    }

    pub(super) fn compared(&mut self) {
        if let Epoch::Verified(epoch) = self.epoch { self.epoch = Epoch::Compared(epoch); }
    }

    pub(super) unsafe fn publish(&mut self, epoch: u32, source: u64, output: u64, oracle: bool) -> Answer {
        self.publish_on(epoch, source, output, oracle, 0)
    }

    pub(super) unsafe fn publish_on(&mut self, epoch: u32, source: u64, output: u64, oracle: bool, stream: usize) -> Answer {
        let ready = if oracle { self.epoch == Epoch::Compared(epoch) } else {
            self.epoch == Epoch::Launched(epoch)
        };
        if self.publish_kernel == 0 || !ready { return Err(INVALID); }
        let words = (self.bytes / 4) as u32;
        let polls = self.polls.as_ref().ok_or(HOST_FAILURE)?;
        let revoked = polls.device + REVOKED_OFFSET as u64;
        let args = [self.completion, u64::from(epoch), source, output, u64::from(words), revoked];
        let mut pointers = args.each_ref().map(|arg| std::ptr::from_ref(arg).cast_mut().cast::<c_void>());
        check((self.api.launch)(self.publish_kernel, words.div_ceil(256), 1, 1, 256, 1, 1, 0, stream,
            pointers.as_mut_ptr(), std::ptr::null_mut()))?;
        self.epoch = Epoch::Idle;
        Ok(())
    }

    pub(super) fn finish_read_only(&mut self, epoch: u32) -> Answer {
        self.epoch.finish_read_only(epoch)
    }

    pub(super) fn poll_record(&self, epoch: u32, count_only: bool) -> Option<PollRecord> {
        self.polls.as_ref().map(|polls| PollRecord {
            address: polls.host + PollStats::offset(epoch), revoked: polls.host + REVOKED_OFFSET, epoch,
            count_only, diagnostics_clock_khz: 0,
        })
    }

    pub(super) fn clock_khz(&self) -> u64 { self.max_ticks / INPUT_POLL_MS }

    pub(super) fn abandon_after_context_sync(&mut self) {
        self.epoch = Epoch::Idle;
    }

    pub(super) unsafe fn close(&mut self) -> Answer {
        if self.active() { return Err(HOST_FAILURE); }
        if self.module != 0 {
            check((self.api.unload)(self.module))?;
            self.module = 0;
        }
        if self.completion != 0 {
            native("cuMemFree_v2", &[self.completion])?;
            self.completion = 0;
        }
        if self.snapshot != 0 {
            native("cuMemFree_v2", &[self.snapshot])?;
            self.snapshot = 0;
        }
        if let Some(polls) = &self.polls {
            check((polls.free)(polls.host))?;
            self.polls = None;
        }
        if self.flag != 0 {
            check((self.hip.free)(self.flag))?;
            self.flag = 0;
        }
        if self.handle != 0 {
            check((self.hip.destroy)(self.handle))?;
            self.handle = 0;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matched_input_path_only_enqueues_gpu_work() {
        let mut calls = Vec::new();
        let result = queue_input(|dispatch| { calls.push(dispatch); Ok(()) });
        assert_eq!(result, Ok(()));
        assert_eq!(calls, [InputDispatch::Poll, InputDispatch::Copy]);
    }

    #[test]
    fn read_only_map_can_finish_without_an_application_kernel() {
        // Map enqueues the input gate and leaves this state. A pause-menu
        // Unmap may follow immediately, or after an optional oracle check.
        for mut state in [Epoch::Launched(8), Epoch::Verified(8), Epoch::Compared(8)] {
            assert_eq!(state.finish_read_only(7), Err(INVALID));
            assert_eq!(state.finish_read_only(8), Ok(()));
            assert!(state == Epoch::Idle);
            assert_eq!(state.finish_read_only(8), Err(INVALID));
        }
    }

    #[test]
    fn oracle_requires_an_exact_matched_input_epoch() {
        assert_eq!(verify_input_epoch(4, [4, 128, 0, 20, 1]), Ok(()));
        assert_eq!(verify_input_epoch(4, [4, 200000, 0, 5000000, 0]), Err(HOST_FAILURE));
        assert_eq!(verify_input_epoch(4, [3, 20, 0, 2, 1]), Err(HOST_FAILURE));
    }
}
