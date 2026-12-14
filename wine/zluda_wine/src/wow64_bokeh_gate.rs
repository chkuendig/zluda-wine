// SPDX-License-Identifier: MIT OR Apache-2.0
//! Bounded Vulkan-to-HIP hand-off for the private Bokeh witness.
use super::*;
use super::bokeh::{Hip, ImportLog, HIP_EVENT_SYSTEM_RELEASE, wait_for_producer};
use std::os::fd::AsRawFd;
use std::time::Duration;

const FLAG_SIZE: usize = 65536;
const FLAG_OFFSET: u64 = 4096;
const HOST_FAILURE: i32 = 999;
const DECK_HIP_WALLCLOCK_KHZ: i32 = 10017; // HIP 7.2.4 hipDeviceAttributeWallClockRate.
const SOURCE: &CStr = unsafe { CStr::from_bytes_with_nul_unchecked(concat!(
    include_str!("wow64_bokeh_gate.hip"), "\0").as_bytes()) };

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

unsafe fn compiler_log_tail(compiler: &crate::unix_wrappers::BokehCompiler, program: usize)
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
        crate::unix_wrappers::bokeh_compiler(|stage, status, fields| log.record(stage, status, fields)))?;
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
    let status = create(&mut program, SOURCE.as_ptr(), c"copy_bokeh_after_epoch.hip".as_ptr(), 0,
        std::ptr::null(), std::ptr::null());
    checked(log, "compiler.hiprtcCreateProgram", status, format_args!(""))?;
    let result = (|| {
        let options = [c"--offload-arch=gfx1030".as_ptr()];
        let status = build(program, 1, options.as_ptr());
        if log.enabled() {
            let tail = compiler_log_tail(compiler, program);
            log.record("compiler.hiprtcCompileProgram", status, format_args!("target=gfx1030 log_tail={tail:?}"));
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
    Queued(u32),
    Verified(u32),
    Compared(u32),
}

pub(super) const RING: usize = 8;
const STATS_WORDS: usize = 5;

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
        let bytes = RING * STATS_WORDS * std::mem::size_of::<u64>();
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
    pub(super) epoch: u32,
    pub(super) count_only: bool,
}

impl PollRecord {
    // The worker observes HIP's system-release event before reading this slot.
    // The next Vulkan marker for the same slot cannot precede that observation.
    pub(super) unsafe fn read(self) -> [u64; STATS_WORDS] {
        std::ptr::read_volatile(self.address as *const [u64; STATS_WORDS])
    }
}

struct InputEvent {
    handle: usize,
    record: unsafe extern "C" fn(usize, usize) -> i32,
    query: unsafe extern "C" fn(usize) -> i32,
    destroy: unsafe extern "C" fn(usize) -> i32,
}

impl InputEvent {
    unsafe fn create(log: &ImportLog) -> Result<Self, i32> {
        let create: unsafe extern "C" fn(*mut usize, u32) -> i32 =
            hip_symbol!(log, "hipEventCreateWithFlags");
        let mut event = Self {
            handle: 0,
            record: hip_symbol!(log, "hipEventRecord"),
            query: hip_symbol!(log, "hipEventQuery"),
            destroy: hip_symbol!(log, "hipEventDestroy"),
        };
        check(create(&mut event.handle, HIP_EVENT_SYSTEM_RELEASE))?;
        if event.handle == 0 { return Err(HOST_FAILURE); }
        Ok(event)
    }
}

fn verify_input_epoch(epoch: u32, [observed, _, _, _, matched]: [u64; STATS_WORDS]) -> Answer {
    if observed == u64::from(epoch) && matched == 1 { Ok(()) } else { Err(HOST_FAILURE) }
}

pub(super) struct Gate {
    api: Api,
    handle: usize,
    flag: u64,
    hip: Hip,
    completion: u64,
    module: usize,
    kernel: usize,
    publish_kernel: usize,
    destination: u64,
    bytes: usize,
    snapshot: u64,
    max_ticks: u64,
    last_epoch: u32,
    epoch: Epoch,
    polls: Option<PollStats>,
    input_event: Option<InputEvent>,
}

impl Gate {
    pub(super) unsafe fn import(
        fd: &impl AsRawFd, destination: u64, hip: Hip, bytes: usize, snapshot: bool,
        publication: bool, log: &ImportLog,
    ) -> Result<Self, i32> {
        let mut this = Self {
            api: log.result("flag.resolve", Api::resolve(log))?, handle: 0, flag: 0, hip, completion: 0,
            module: 0, kernel: 0, publish_kernel: 0, destination, bytes, snapshot: 0,
            max_ticks: 0, last_epoch: 0, epoch: Epoch::Idle, polls: None, input_event: None,
        };
        let result = log.result("flag.init", this.init(fd, publication, log)).and_then(|()| {
            if snapshot {
                log.result("flag.oracle_snapshot", native("cuMemAlloc_v2",
                    &[mutable(&mut this.snapshot), bytes as u64]))?;
            }
            Ok(())
        });
        if let Err(error) = result {
            let _ = this.close();
            return Err(error);
        }
        Ok(this)
    }

    unsafe fn init(&mut self, fd: &impl AsRawFd, publication: bool, log: &ImportLog) -> Answer {
        let mut device = -1i32;
        log.result("flag.cuCtxGetDevice", native("cuCtxGetDevice", &[mutable(&mut device)]))?;
        let mut khz = 0;
        let status = (self.api.attribute)(&mut khz, DECK_HIP_WALLCLOCK_KHZ, device);
        checked(log, "flag.hipDeviceGetAttribute", status, format_args!(
            "device={device} attribute={DECK_HIP_WALLCLOCK_KHZ} khz={khz} expected_khz=100000"))?;
        if khz != 100000 { return Err(UNSUPPORTED); }
        self.max_ticks = u64::try_from(khz).map_err(|_| UNSUPPORTED)? * 50;
        static IMAGE: OnceLock<Vec<u8>> = OnceLock::new();
        let image = if let Some(image) = IMAGE.get() {
            image
        } else {
            let image = log.result("compiler.compile", compile(log))?;
            IMAGE.get_or_init(|| image)
        };
        let status = (self.api.load)(&mut self.module, image.as_ptr());
        checked(log, "compiler.hipModuleLoadData", status, format_args!("bytes={}", image.len()))?;
        let status = (self.api.function)(&mut self.kernel, self.module, c"copy_bokeh_after_epoch".as_ptr());
        checked(log, "compiler.hipModuleGetFunction", status, format_args!("name=copy_bokeh_after_epoch"))?;
        if publication {
            let status = (self.api.function)(&mut self.publish_kernel, self.module, c"publish_bokeh_epoch".as_ptr());
            checked(log, "compiler.hipModuleGetFunction", status, format_args!("name=publish_bokeh_epoch"))?;
        }

        (self.handle, self.flag) = self.hip.import_external(fd.as_raw_fd(), FLAG_SIZE as u64, "flag", log)?;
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
        // The external-buffer view may have a null SVM base in pinned CLR.
        if bytes != FLAG_SIZE || (base != 0 && base != self.flag) ||
            attributes.device != device || attributes.device_pointer != flag_word
        {
            return Err(UNSUPPORTED);
        }
        log.result("flag.cuMemAlloc_v2", native("cuMemAlloc_v2", &[mutable(&mut self.completion), 4]))?;
        log.result("flag.cuMemsetD8_v2", native("cuMemsetD8_v2", &[self.completion, 0, 4]))?;
        self.polls = Some(PollStats::allocate(log)?);
        self.input_event = Some(InputEvent::create(log)?);
        Ok(())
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
        let args = [
            self.flag + FLAG_OFFSET, u64::from(epoch), self.max_ticks, source, self.destination,
            self.completion, (self.bytes / 4) as u64, self.snapshot,
            self.polls.as_ref().map_or(0, |polls| polls.device + PollStats::offset(epoch) as u64),
        ];
        let mut pointers: [*mut c_void; 9] = args.each_ref()
            .map(|arg| std::ptr::from_ref(arg).cast_mut().cast());
        self.epoch = Epoch::Queued(epoch);
        check((self.api.launch)(self.kernel, 1, 1, 1, 256, 1, 1, 0, stream,
            pointers.as_mut_ptr(), std::ptr::null_mut()))
    }

    pub(super) unsafe fn confirm_input(&mut self, stream: usize) -> Answer {
        let Epoch::Queued(epoch) = self.epoch else { return Err(INVALID); };
        let event = self.input_event.as_ref().ok_or(HOST_FAILURE)?;
        check((event.record)(event.handle, stream))?;
        if let Err(status) = wait_for_producer(|| (event.query)(event.handle), || (),
            Duration::from_millis(250), Duration::from_millis(250))
        {
            ImportLog::open().record("native.input_event_failed", status, format_args!("epoch={epoch}"));
            return Err(status);
        }
        // A successful HIP event orders both the device marker record and the
        // gated copy. Do not submit the game's consumer on a stale or missed epoch.
        let record = self.poll_record(epoch).ok_or(HOST_FAILURE)?.read();
        if let Err(status) = verify_input_epoch(epoch, record) {
            let [read_epoch, polls, begin, ready, matched] = record;
            ImportLog::open().record("native.marker_timeout", status, format_args!(
                "epoch={epoch} read_epoch={read_epoch} polls={polls} begin_ticks={begin} ready_ticks={ready} matched={matched}"));
            return Err(status);
        }
        self.epoch = Epoch::Verified(epoch);
        Ok(())
    }

    pub(super) fn verify_after_sync(&self) -> Answer {
        if matches!(self.epoch, Epoch::Queued(_)) { Err(HOST_FAILURE) } else { Ok(()) }
    }

    pub(super) fn comparison_address(&self) -> Result<u64, i32> {
        if !matches!(self.epoch, Epoch::Verified(_)) { return Err(INVALID); }
        Ok(if self.snapshot != 0 { self.snapshot } else { self.destination })
    }

    pub(super) fn compared(&mut self) {
        if let Epoch::Verified(epoch) = self.epoch { self.epoch = Epoch::Compared(epoch); }
    }

    pub(super) fn finish(&mut self, require_comparison: bool) -> Answer {
        match self.epoch {
            Epoch::Compared(_) => (),
            Epoch::Verified(_) if !require_comparison => (),
            _ => return Err(INVALID),
        }
        self.epoch = Epoch::Idle;
        Ok(())
    }

    pub(super) unsafe fn publish(&mut self, epoch: u32, source: u64, output: u64, oracle: bool) -> Answer {
        self.publish_on(epoch, source, output, oracle, 0)
    }

    pub(super) unsafe fn publish_on(&mut self, epoch: u32, source: u64, output: u64, oracle: bool, stream: usize) -> Answer {
        let ready = if oracle { self.epoch == Epoch::Compared(epoch) } else { self.epoch == Epoch::Verified(epoch) };
        if self.publish_kernel == 0 || !ready { return Err(INVALID); }
        let words = (self.bytes / 4) as u32;
        let args = [self.completion, u64::from(epoch), source, output, u64::from(words)];
        let mut pointers = args.each_ref().map(|arg| std::ptr::from_ref(arg).cast_mut().cast::<c_void>());
        check((self.api.launch)(self.publish_kernel, words.div_ceil(256), 1, 1, 256, 1, 1, 0, stream,
            pointers.as_mut_ptr(), std::ptr::null_mut()))?;
        self.epoch = Epoch::Idle;
        Ok(())
    }

    pub(super) fn finish_read_only(&mut self, epoch: u32) -> Answer {
        if !matches!(self.epoch, Epoch::Verified(value) | Epoch::Compared(value)
            if value == epoch) { return Err(INVALID); }
        self.epoch = Epoch::Idle;
        Ok(())
    }

    pub(super) fn poll_record(&self, epoch: u32) -> Option<PollRecord> {
        self.polls.as_ref().map(|polls| PollRecord {
            address: polls.host + PollStats::offset(epoch), epoch,
            count_only: crate::graphics_relay_protocol::enabled(),
        })
    }

    pub(super) fn abandon_after_context_sync(&mut self) {
        self.epoch = Epoch::Idle;
    }

    pub(super) unsafe fn close(&mut self) -> Answer {
        if self.active() { return Err(HOST_FAILURE); }
        if let Some(event) = &self.input_event {
            check((event.destroy)(event.handle))?;
            self.input_event = None;
        }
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
    fn only_matching_input_authorizes_consumer() {
        assert_eq!(verify_input_epoch(4, [4, 128, 0, 20, 1]), Ok(()));
        assert_eq!(verify_input_epoch(4, [4, 200000, 0, 5000000, 0]), Err(HOST_FAILURE));
        assert_eq!(verify_input_epoch(4, [3, 20, 0, 2, 1]), Err(HOST_FAILURE));
    }
}
