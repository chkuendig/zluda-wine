// SPDX-License-Identifier: MIT OR Apache-2.0
//! Bounded Vulkan-to-HIP hand-off for the private Bokeh witness.
use super::*;
use super::bokeh::ImportLog;
use std::os::fd::AsRawFd;

const FLAG_SIZE: usize = 65536;
const FLAG_OFFSET: u64 = 4096;
const HOST_FAILURE: i32 = 999;
const DECK_HIP_WALLCLOCK_KHZ: i32 = 10017; // HIP 7.2.4 hipDeviceAttributeWallClockRate.
const SOURCE: &CStr = unsafe { CStr::from_bytes_with_nul_unchecked(concat!(
    include_str!("wow64_bokeh_gate.hip"), "\0").as_bytes()) };

#[repr(C)]
struct Location {
    kind: i32,
    device: i32,
}

#[repr(C)]
struct Access {
    location: Location,
    flags: i32,
}

// CLR 7.2.4 hipMemAllocationProp on the x86_64 Unix side.
#[repr(C)]
struct AllocationProps {
    kind: i32,
    handle_type: i32,
    location: Location,
    win32_metadata: *mut c_void,
    flags: [u16; 2],
}

const _: () = {
    assert!(std::mem::size_of::<AllocationProps>() == 32);
    assert!(std::mem::offset_of!(AllocationProps, win32_metadata) == 16);
    assert!(std::mem::offset_of!(AllocationProps, flags) == 24);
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
    import: unsafe extern "C" fn(*mut usize, usize, i32) -> i32,
    reserve: unsafe extern "C" fn(*mut u64, usize, usize, u64, u64) -> i32,
    map: unsafe extern "C" fn(u64, usize, usize, usize, u64) -> i32,
    set_access: unsafe extern "C" fn(u64, usize, *const Access, usize) -> i32,
    get_access: unsafe extern "C" fn(*mut u64, *const Location, u64) -> i32,
    range: unsafe extern "C" fn(*mut u64, *mut usize, u64) -> i32,
    retain: unsafe extern "C" fn(*mut usize, u64) -> i32,
    unmap: unsafe extern "C" fn(u64, usize) -> i32,
    address_free: unsafe extern "C" fn(u64, usize) -> i32,
    release: unsafe extern "C" fn(usize) -> i32,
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
            import: hip_symbol!(log, "hipMemImportFromShareableHandle"),
            reserve: hip_symbol!(log, "hipMemAddressReserve"),
            map: hip_symbol!(log, "hipMemMap"),
            set_access: hip_symbol!(log, "hipMemSetAccess"),
            get_access: hip_symbol!(log, "hipMemGetAccess"),
            range: hip_symbol!(log, "hipMemGetAddressRange"),
            retain: hip_symbol!(log, "hipMemRetainAllocationHandle"),
            unmap: hip_symbol!(log, "hipMemUnmap"),
            address_free: hip_symbol!(log, "hipMemAddressFree"),
            release: hip_symbol!(log, "hipMemRelease"),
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

unsafe fn log_granularity(log: &ImportLog, device: i32) {
    let symbol = match crate::unix_wrappers::symbol(b"hipMemGetAllocationGranularity\0") {
        Ok(symbol) => symbol,
        Err(error) => {
            log.record("flag.granularity.resolve", error.0.get() as i32, format_args!(""));
            return;
        }
    };
    let query: unsafe extern "C" fn(*mut usize, *const AllocationProps, i32) -> i32 =
        std::mem::transmute(symbol);
    let props = AllocationProps {
        kind: 1, // hipMemAllocationTypePinned
        handle_type: 1, // hipMemHandleTypePosixFileDescriptor
        location: Location { kind: 1, device },
        win32_metadata: std::ptr::null_mut(),
        flags: [0; 2],
    };
    for (option, mode) in [(0, "minimum"), (1, "recommended")] {
        let mut granularity = 0;
        let status = query(&mut granularity, &props, option);
        log.record("flag.hipMemGetAllocationGranularity", status, format_args!(
            "mode={mode} device={device} handle_type={} bytes={FLAG_SIZE} granularity={granularity}",
            props.handle_type));
    }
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
    Launched(u32),
    Verified(u32),
    Compared(u32),
}

pub(super) struct Gate {
    api: Api,
    handle: usize,
    flag: u64,
    mapped: bool,
    completion: u64,
    module: usize,
    kernel: usize,
    destination: u64,
    max_ticks: u64,
    last_epoch: u32,
    epoch: Epoch,
}

impl Gate {
    pub(super) unsafe fn import(fd: &impl AsRawFd, destination: u64, log: &ImportLog) -> Result<Self, i32> {
        let mut this = Self {
            api: log.result("flag.resolve", Api::resolve(log))?, handle: 0, flag: 0, mapped: false, completion: 0,
            module: 0, kernel: 0, destination, max_ticks: 0, last_epoch: 0, epoch: Epoch::Idle,
        };
        let result = log.result("flag.init", this.init(fd, log));
        if let Err(error) = result {
            let _ = this.close();
            return Err(error);
        }
        Ok(this)
    }

    unsafe fn init(&mut self, fd: &impl AsRawFd, log: &ImportLog) -> Answer {
        let mut device = -1i32;
        log.result("flag.cuCtxGetDevice", native("cuCtxGetDevice", &[mutable(&mut device)]))?;
        let mut khz = 0;
        let status = (self.api.attribute)(&mut khz, DECK_HIP_WALLCLOCK_KHZ, device);
        checked(log, "flag.hipDeviceGetAttribute", status, format_args!(
            "device={device} attribute={DECK_HIP_WALLCLOCK_KHZ} khz={khz} expected_khz=100000"))?;
        if khz != 100000 { return Err(UNSUPPORTED); }
        self.max_ticks = u64::try_from(khz).map_err(|_| UNSUPPORTED)? * 50;
        let image = log.result("compiler.compile", compile(log))?;
        let status = (self.api.load)(&mut self.module, image.as_ptr());
        checked(log, "compiler.hipModuleLoadData", status, format_args!("bytes={}", image.len()))?;
        let status = (self.api.function)(&mut self.kernel, self.module, c"copy_bokeh_after_epoch".as_ptr());
        checked(log, "compiler.hipModuleGetFunction", status, format_args!("name=copy_bokeh_after_epoch"))?;

        // CLR 7.2.4 takes a POSIX FD by value and borrows it for the import.
        if log.enabled() {
            log_granularity(log, device);
        }
        let status = (self.api.import)(&mut self.handle, fd.as_raw_fd() as usize, 1);
        checked(log, "flag.hipMemImportFromShareableHandle", status, format_args!(
            "fd={} handle_type=1 bytes={FLAG_SIZE} nonnull={}", fd.as_raw_fd(), self.handle != 0))?;
        let status = (self.api.reserve)(&mut self.flag, FLAG_SIZE, FLAG_SIZE, 0, 0);
        checked(log, "flag.hipMemAddressReserve", status, format_args!("bytes={FLAG_SIZE} align={FLAG_SIZE} nonnull={}", self.flag != 0))?;
        if self.flag == 0 || self.flag % FLAG_SIZE as u64 != 0 { return Err(UNSUPPORTED); }
        checked(log, "flag.hipMemMap", (self.api.map)(self.flag, FLAG_SIZE, 0, self.handle, 0),
            format_args!("bytes={FLAG_SIZE} offset=0 word_offset={FLAG_OFFSET}"))?;
        self.mapped = true;
        let access = Access { location: Location { kind: 1, device }, flags: 3 };
        checked(log, "flag.hipMemSetAccess", (self.api.set_access)(self.flag, FLAG_SIZE, &access, 1),
            format_args!("device={device} flags={}", access.flags))?;
        let mut rights = 0;
        let mut base = 0;
        let mut size = 0;
        let mut allocation = 0;
        let status = (self.api.get_access)(&mut rights, &access.location, self.flag);
        checked(log, "flag.hipMemGetAccess", status, format_args!("rights={rights}"))?;
        let status = (self.api.range)(&mut base, &mut size, self.flag + FLAG_OFFSET);
        checked(log, "flag.hipMemGetAddressRange", status, format_args!("bytes={size} base_matches={}", base == self.flag))?;
        // This CLR lookup does not add a reference.
        let status = (self.api.retain)(&mut allocation, self.flag);
        checked(log, "flag.hipMemRetainAllocationHandle", status, format_args!("handle_matches={}", allocation == self.handle))?;
        if rights != 3 || base != self.flag || size != FLAG_SIZE || allocation != self.handle {
            return Err(UNSUPPORTED);
        }
        log.result("flag.cuMemAlloc_v2", native("cuMemAlloc_v2", &[mutable(&mut self.completion), 4]))?;
        log.result("flag.cuMemsetD8_v2", native("cuMemsetD8_v2", &[self.completion, 0, 4]))?;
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
        let Epoch::Armed(epoch, true) = self.epoch else { return Err(INVALID); };
        // This witness has only the measured legacy Bokeh default stream.
        if stream != 0 { return Err(UNSUPPORTED); }
        let args = [
            self.flag + FLAG_OFFSET, u64::from(epoch), self.max_ticks, source, self.destination,
            self.completion,
        ];
        let mut pointers: [*mut c_void; 6] = args.each_ref()
            .map(|arg| std::ptr::from_ref(arg).cast_mut().cast());
        self.epoch = Epoch::Queued(epoch);
        check((self.api.launch)(self.kernel, 1, 1, 1, 256, 1, 1, 0, stream,
            pointers.as_mut_ptr(), std::ptr::null_mut()))
    }

    pub(super) fn submitted(&mut self) {
        if let Epoch::Queued(epoch) = self.epoch { self.epoch = Epoch::Launched(epoch); }
    }

    pub(super) unsafe fn verify_after_sync(&mut self) -> Answer {
        let Epoch::Launched(epoch) = self.epoch else {
            return if matches!(self.epoch, Epoch::Idle | Epoch::Armed(..) | Epoch::Verified(_) | Epoch::Compared(_)) {
                Ok(())
            } else { Err(HOST_FAILURE) };
        };
        let mut completed = 0u32;
        native("cuMemcpyDtoH_v2", &[mutable(&mut completed), self.completion, 4])?;
        if completed != epoch { return Err(HOST_FAILURE); }
        self.epoch = Epoch::Verified(epoch);
        Ok(())
    }

    pub(super) fn comparison_address(&self) -> Result<u64, i32> {
        if matches!(self.epoch, Epoch::Verified(_)) { Ok(self.destination) } else { Err(INVALID) }
    }

    pub(super) fn compared(&mut self) {
        if let Epoch::Verified(epoch) = self.epoch { self.epoch = Epoch::Compared(epoch); }
    }

    pub(super) fn finish(&mut self) -> Answer {
        if !matches!(self.epoch, Epoch::Compared(_)) { return Err(INVALID); }
        self.epoch = Epoch::Idle;
        Ok(())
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
        if self.mapped {
            check((self.api.unmap)(self.flag, FLAG_SIZE))?;
            self.mapped = false;
        }
        if self.flag != 0 {
            check((self.api.address_free)(self.flag, FLAG_SIZE))?;
            self.flag = 0;
        }
        if self.handle != 0 {
            check((self.api.release)(self.handle))?;
            self.handle = 0;
        }
        Ok(())
    }
}
