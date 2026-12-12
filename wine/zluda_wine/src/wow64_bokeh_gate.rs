// SPDX-License-Identifier: MIT OR Apache-2.0
//! Bounded Vulkan-to-HIP hand-off for the private Bokeh witness.
use super::*;
use std::os::fd::AsRawFd;

const FLAG_SIZE: usize = 65536;
const FLAG_OFFSET: u64 = 4096;
const HOST_FAILURE: i32 = 999;
const DECK_HIP_WALLCLOCK_KHZ: i32 = 10016;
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

macro_rules! hip_symbol {
    ($name:literal) => {
        std::mem::transmute(crate::unix_wrappers::symbol(concat!($name, "\0").as_bytes())
            .map_err(|_| UNSUPPORTED)?)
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
    unsafe fn resolve() -> Result<Self, i32> {
        Ok(Self {
            import: hip_symbol!("hipMemImportFromShareableHandle"),
            reserve: hip_symbol!("hipMemAddressReserve"),
            map: hip_symbol!("hipMemMap"),
            set_access: hip_symbol!("hipMemSetAccess"),
            get_access: hip_symbol!("hipMemGetAccess"),
            range: hip_symbol!("hipMemGetAddressRange"),
            retain: hip_symbol!("hipMemRetainAllocationHandle"),
            unmap: hip_symbol!("hipMemUnmap"),
            address_free: hip_symbol!("hipMemAddressFree"),
            release: hip_symbol!("hipMemRelease"),
            attribute: hip_symbol!("hipDeviceGetAttribute"),
            load: hip_symbol!("hipModuleLoadData"),
            function: hip_symbol!("hipModuleGetFunction"),
            unload: hip_symbol!("hipModuleUnload"),
            launch: hip_symbol!("hipModuleLaunchKernel"),
        })
    }
}

fn check(code: i32) -> Answer {
    if code == 0 { Ok(()) } else { Err(HOST_FAILURE) }
}

unsafe fn compile() -> Result<Vec<u8>, i32> {
    let compiler = crate::unix_wrappers::bokeh_compiler()?;
    macro_rules! rtc {
        ($name:literal) => {
            std::mem::transmute(compiler.symbol(concat!($name, "\0").as_bytes())?)
        };
    }
    let create: unsafe extern "C" fn(*mut usize, *const c_char, *const c_char, i32,
        *const *const c_char, *const *const c_char) -> i32 = rtc!("hiprtcCreateProgram");
    let build: unsafe extern "C" fn(usize, i32, *const *const c_char) -> i32 = rtc!("hiprtcCompileProgram");
    let size: unsafe extern "C" fn(usize, *mut usize) -> i32 = rtc!("hiprtcGetCodeSize");
    let code: unsafe extern "C" fn(usize, *mut u8) -> i32 = rtc!("hiprtcGetCode");
    let destroy: unsafe extern "C" fn(*mut usize) -> i32 = rtc!("hiprtcDestroyProgram");
    let mut program = 0;
    check(create(&mut program, SOURCE.as_ptr(), c"copy_bokeh_after_epoch.hip".as_ptr(), 0,
        std::ptr::null(), std::ptr::null()))?;
    let result = (|| {
        let options = [c"--offload-arch=gfx1030".as_ptr()];
        check(build(program, 1, options.as_ptr()))?;
        let mut count = 0;
        check(size(program, &mut count))?;
        if !(64..=1 << 20).contains(&count) { return Err(HOST_FAILURE); }
        let mut elf = vec![0; count];
        check(code(program, elf.as_mut_ptr()))?;
        if !elf.starts_with(b"\x7fELF") { return Err(HOST_FAILURE); }
        Ok(elf)
    })();
    let cleanup = check(destroy(&mut program));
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
    pub(super) unsafe fn import(fd: &impl AsRawFd, destination: u64) -> Result<Self, i32> {
        let mut this = Self {
            api: Api::resolve()?, handle: 0, flag: 0, mapped: false, completion: 0,
            module: 0, kernel: 0, destination, max_ticks: 0, last_epoch: 0, epoch: Epoch::Idle,
        };
        let result = this.init(fd);
        if let Err(error) = result {
            let _ = this.close();
            return Err(error);
        }
        Ok(this)
    }

    unsafe fn init(&mut self, fd: &impl AsRawFd) -> Answer {
        let mut device = -1i32;
        native("cuCtxGetDevice", &[mutable(&mut device)])?;
        let mut khz = 0;
        check((self.api.attribute)(&mut khz, DECK_HIP_WALLCLOCK_KHZ, device))?;
        if khz != 100000 { return Err(UNSUPPORTED); }
        self.max_ticks = u64::try_from(khz).map_err(|_| UNSUPPORTED)? * 50;
        let image = compile()?;
        check((self.api.load)(&mut self.module, image.as_ptr()))?;
        check((self.api.function)(&mut self.kernel, self.module, c"copy_bokeh_after_epoch".as_ptr()))?;

        // CLR 7.2.4 takes a POSIX FD by value and borrows it for the import.
        check((self.api.import)(&mut self.handle, fd.as_raw_fd() as usize, 1))?;
        check((self.api.reserve)(&mut self.flag, FLAG_SIZE, FLAG_SIZE, 0, 0))?;
        if self.flag == 0 || self.flag % FLAG_SIZE as u64 != 0 { return Err(UNSUPPORTED); }
        check((self.api.map)(self.flag, FLAG_SIZE, 0, self.handle, 0))?;
        self.mapped = true;
        let access = Access { location: Location { kind: 1, device }, flags: 3 };
        check((self.api.set_access)(self.flag, FLAG_SIZE, &access, 1))?;
        let mut rights = 0;
        let mut base = 0;
        let mut size = 0;
        let mut allocation = 0;
        check((self.api.get_access)(&mut rights, &access.location, self.flag))?;
        check((self.api.range)(&mut base, &mut size, self.flag + FLAG_OFFSET))?;
        // This CLR lookup does not add a reference.
        check((self.api.retain)(&mut allocation, self.flag))?;
        if rights != 3 || base != self.flag || size != FLAG_SIZE || allocation != self.handle {
            return Err(UNSUPPORTED);
        }
        native("cuMemAlloc_v2", &[mutable(&mut self.completion), 4])?;
        native("cuMemsetD8_v2", &[self.completion, 0, 4])?;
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
