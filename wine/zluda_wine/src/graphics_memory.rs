// SPDX-License-Identifier: MIT OR Apache-2.0
//! Vulkan memory imported by the D3D10 and D3D11 graphics relays.
use super::{graphics_gate::Gate, *};
use std::{fmt, fs::{File, OpenOptions}, io::Write, os::unix::fs::OpenOptionsExt};
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::{Duration, Instant};

const FAILED: i32 = 999;

pub(super) struct ReturnEvent {
    token: u32,
    device: i32,
    event: usize,
    set_device: unsafe extern "C" fn(i32) -> i32,
    query: unsafe extern "C" fn(usize) -> i32,
    destroy: unsafe extern "C" fn(usize) -> i32,
}

static RETURN_EVENTS: Mutex<Vec<ReturnEvent>> = Mutex::new(Vec::new());
pub(super) const HIP_EVENT_SYSTEM_RELEASE: u32 = 0x8000_0002; // HIP 7.2.4 ReleaseToSystem | DisableTiming
const HIP_ERROR_NOT_READY: i32 = 600;

impl ReturnEvent {
    pub(super) unsafe fn record(token: u32, device: i32, stream: usize) -> Answer {
        let mut pending = RETURN_EVENTS.lock().map_err(|_| FAILED)?;
        if token == 0 || pending.iter().any(|job| job.token==token) {
            return Err(INVALID);
        }
        pending.try_reserve(1).map_err(|_| OOM)?;
        macro_rules! hip_fn {
            ($name:literal) => {
                std::mem::transmute(crate::unix_wrappers::symbol(concat!($name, "\0").as_bytes())
                    .map_err(|_| UNSUPPORTED)?)
            };
        }
        let create: unsafe extern "C" fn(*mut usize, u32) -> i32 = hip_fn!("hipEventCreateWithFlags");
        let record: unsafe extern "C" fn(usize, usize) -> i32 = hip_fn!("hipEventRecord");
        let mut job = Self { token, device, event: 0, set_device: hip_fn!("hipSetDevice"),
            query: hip_fn!("hipEventQuery"), destroy: hip_fn!("hipEventDestroy") };
        if create(&mut job.event, HIP_EVENT_SYSTEM_RELEASE) != 0 || job.event == 0 { return Err(FAILED); }
        if record(job.event, stream) != 0 {
            (job.destroy)(job.event);
            return Err(FAILED);
        }
        pending.push(job);
        Ok(())
    }
}

fn take_return_event(token: u32) -> Result<ReturnEvent, i32> {
    let mut pending = RETURN_EVENTS.lock().map_err(|_| FAILED)?;
    let slot = pending.iter().position(|job| job.token == token).ok_or(INVALID)?;
    Ok(pending.swap_remove(slot))
}

pub(super) unsafe fn wait_native_return(token: u32, timed_out: impl FnOnce()) -> Answer {
    let job = take_return_event(token)?;
    let status = (job.set_device)(job.device);
    if status != 0 { return Err(status); }
    wait_for_producer(|| (job.query)(job.event), timed_out,
        Duration::from_millis(250), Duration::from_secs(10))?;
    // Completion authorizes this handoff even if the driver refuses cleanup.
    (job.destroy)(job.event);
    Ok(())
}

pub(super) fn wait_for_producer(
    mut query: impl FnMut() -> i32, timed_out: impl FnOnce(), soft: Duration, hard: Duration,
) -> Answer {
    let start = Instant::now();
    let mut timed_out = Some(timed_out);
    loop {
        match query() {
            0 => return Ok(()),
            HIP_ERROR_NOT_READY => {
                let elapsed = start.elapsed();
                if elapsed >= soft {
                    if let Some(announce) = timed_out.take() { announce(); }
                }
                if elapsed >= hard { return Err(HIP_ERROR_NOT_READY); }
                std::thread::sleep(Duration::from_micros(50));
            }
            error => return Err(error),
        }
    }
}

pub(super) fn abandon_return(token: u32) {
    // A recorded event may still be pending. Keep the driver handle until
    // process exit instead of destroying it without confirmed completion.
    let _ = take_return_event(token);
}

pub(super) unsafe fn stream_is_capturing(stream: usize) -> Result<bool, i32> {
    let query: unsafe extern "C" fn(usize, *mut i32) -> i32 =
        std::mem::transmute(crate::unix_wrappers::symbol(b"hipStreamIsCapturing\0").map_err(|_| UNSUPPORTED)?);
    let mut state = 0;
    let status = query(stream, &mut state);
    // The legacy stream has an implicit capture dependency when a
    // blocking stream is captured elsewhere in the same context.
    const HIP_ERROR_STREAM_CAPTURE_IMPLICIT: i32 = 906;
    if status == HIP_ERROR_STREAM_CAPTURE_IMPLICIT { return Ok(true); }
    if status != 0 { return Err(status); }
    Ok(state != 0)
}

pub(super) struct ImportLog(Option<File>);

impl ImportLog {
    pub(super) fn open() -> Self {
        let path = std::env::var_os("ZLUDA_WINE_GRAPHICS_RELAY_LOG");
        Self(path.and_then(|mut path| {
            if !std::path::Path::new(&path).is_absolute() { return None; }
            path.push(format!(".{}", std::process::id()));
            OpenOptions::new().create(true).append(true).mode(0o600).open(path).ok()
        }))
    }

    pub(super) fn enabled(&self) -> bool { self.0.is_some() }

    pub(super) fn record(&self, stage: &str, status: i32, fields: fmt::Arguments<'_>) {
        if let Some(mut file) = self.0.as_ref() {
            let row = format!("GRAPHICS_RELAY stage={stage} status={status} {fields}\n");
            let _ = file.write(row.as_bytes());
        }
    }

    pub(super) fn result<T>(&self, stage: &str, result: Result<T, i32>) -> Result<T, i32> {
        self.record(stage, result.as_ref().err().copied().unwrap_or(0), format_args!(""));
        result
    }
}

#[repr(C)]
struct HipHandleDesc {
    kind: i32,
    handle: [usize; 2],
    size: u64,
    flags: u32,
    reserved: [u32; 16],
}

#[repr(C)]
struct HipBufferDesc {
    offset: u64,
    size: u64,
    flags: u32,
    reserved: [u32; 16],
}

const _: () = {
    assert!(std::mem::size_of::<HipHandleDesc>() == 104);
    assert!(std::mem::offset_of!(HipHandleDesc, handle) == 8);
    assert!(std::mem::offset_of!(HipHandleDesc, size) == 24);
    assert!(std::mem::size_of::<HipBufferDesc>() == 88);
};

#[derive(Clone, Copy)]
pub(super) struct Hip {
    import: unsafe extern "C" fn(*mut usize, *const HipHandleDesc) -> i32,
    map: unsafe extern "C" fn(*mut u64, usize, *const HipBufferDesc) -> i32,
    read: unsafe extern "C" fn(*mut u8, u64, usize, i32) -> i32,
    pub(super) free: unsafe extern "C" fn(u64) -> i32,
    pub(super) destroy: unsafe extern "C" fn(usize) -> i32,
    get_device: unsafe extern "C" fn(*mut i32) -> i32,
    bus_id: unsafe extern "C" fn(*mut c_char, i32, i32) -> i32,
}

impl Hip {
    pub(super) unsafe fn load(log: &ImportLog) -> Result<Self, i32> {
        // Resolve from the same backend library's dependency closure as
        // ordinary CUDA calls. A second ROCm loader would split device state.
        macro_rules! symbol {
            ($name:literal) => {
                std::mem::transmute(crate::unix_wrappers::symbol(concat!($name, "\0").as_bytes())
                    .map_err(|error| {
                        log.record("hip.symbol", error.0.get() as i32, format_args!("name={}", $name));
                        UNSUPPORTED
                    })?)
            };
        }
        Ok(Self {
            import: symbol!("hipImportExternalMemory"),
            map: symbol!("hipExternalMemoryGetMappedBuffer"),
            read: symbol!("hipMemcpy"),
            free: symbol!("hipFree"),
            destroy: symbol!("hipDestroyExternalMemory"),
            get_device: symbol!("hipGetDevice"),
            bus_id: symbol!("hipDeviceGetPCIBusId"),
        })
    }

    pub(super) unsafe fn import_external(
        &self, fd: i32, bytes: u64, label: &str, log: &ImportLog,
    ) -> Result<(usize, u64), i32> {
        let desc = HipHandleDesc {
            kind: 1, // hipExternalMemoryHandleTypeOpaqueFd
            handle: [fd as usize, 0],
            size: bytes,
            flags: 1, // hipExternalMemoryDedicated
            reserved: [0; 16],
        };
        let mut imported = 0;
        // Pinned CLR borrows the caller-owned fd for this call.
        let status = (self.import)(&mut imported, &desc);
        log.record(&format!("{label}.hipImportExternalMemory"), status, format_args!(
            "fd={} kind={} bytes={} flags={} nonnull={}", fd, desc.kind, desc.size, desc.flags, imported != 0));
        if status != 0 || imported == 0 {
            return Err(UNSUPPORTED);
        }
        let desc = HipBufferDesc { offset: 0, size: bytes, flags: 0, reserved: [0; 16] };
        let mut mapped = 0;
        let status = (self.map)(&mut mapped, imported, &desc);
        log.record(&format!("{label}.hipExternalMemoryGetMappedBuffer"), status, format_args!(
            "bytes={} offset={} nonnull={}", desc.size, desc.offset, mapped != 0));
        if status != 0 || mapped == 0 {
            (self.destroy)(imported);
            return Err(UNSUPPORTED);
        }
        Ok((imported, mapped))
    }

    pub(super) unsafe fn verify_device(&self, expected_pci: u32, log: Option<&ImportLog>) -> Answer {
        let mut active: i32 = -1;
        let mut cuda: i32 = -1;
        let context_device = native("cuCtxGetDevice", &[mutable(&mut cuda)]);
        if let Some(log) = log {
            log.record("device.cuCtxGetDevice", context_device.as_ref().err().copied().unwrap_or(0),
                format_args!("cuda={cuda}"));
        }
        context_device?;
        let mut bus_id = [0i8; 32];
        let domain = expected_pci >> 16;
        let bus = (expected_pci >> 8) & 0xff;
        let device = (expected_pci >> 3) & 0x1f;
        let function = expected_pci & 7;
        let expected = format!("{domain:04x}:{bus:02x}:{device:02x}.{function}");
        let get_device = (self.get_device)(&mut active);
        if let Some(log) = log {
            log.record("device.hipGetDevice", get_device, format_args!("cuda={cuda} hip={active} expected={expected}"));
        }
        if get_device != 0 || active < 0 || active != cuda {
            return Err(UNSUPPORTED);
        }
        let status = (self.bus_id)(bus_id.as_mut_ptr(), bus_id.len() as i32, active);
        let actual = std::slice::from_raw_parts(bus_id.as_ptr().cast::<u8>(), bus_id.len());
        let matches = status == 0 && bus_id[12] == 0 && actual[..12].eq_ignore_ascii_case(expected.as_bytes());
        if let Some(log) = log {
            let end = actual.iter().position(|&byte| byte == 0).unwrap_or(actual.len());
            log.record("device.hipDeviceGetPCIBusId", status, format_args!(
                "expected={expected} actual={:?} match={matches}", String::from_utf8_lossy(&actual[..end])));
        }
        if !matches {
            return Err(UNSUPPORTED);
        }
        Ok(())
    }
}

pub(super) struct Alias {
    hip: Hip,
    imported: usize,
    mapped: u64,
    pub(super) offset: u32,
    pci: u32,
    bytes: usize,
    pitch: u32,
    row_bytes: u32,
    readback: Vec<u8>,
    pub(super) gate: Option<Gate>,
    output: Option<Output>,
    native_vk: Option<native_vk::Pair>,
    suspended: bool,
}

struct Output { offset: u32, imported: usize, mapped: u64 }

impl Alias {
    unsafe fn import(fd: OwnedFd, offset: u32, pci: u32, bytes: usize, extent: u64,
        pitch: u32, row_bytes: u32, log: &ImportLog) -> Result<Self, i32> {
        let hip = log.result("payload.resolve", Hip::load(log))?;
        log.result("device.verify", hip.verify_device(pci, Some(log)))?;
        let mut readback = Vec::new();
        if graphics_oracle() {
            log.result("payload.readback", readback.try_reserve_exact(bytes).map_err(|_| OOM))?;
            readback.resize(bytes, 0);
        }
        let (imported, mapped) = hip.import_external(fd.as_raw_fd(), extent, "payload", log)?;
        Ok(Self {
            hip, imported, mapped, offset, pci, bytes, pitch, row_bytes,
            readback, gate: None, output: None, native_vk: None, suspended: false,
        })
    }

    unsafe fn compare(&mut self, reference: u32) -> Answer {
        if !graphics_oracle() || reference == 0 || reference.checked_add(self.bytes as u32).is_none() {
            return Err(INVALID);
        }
        self.hip.verify_device(self.pci, None)?;
        let gate = self.gate.as_mut().ok_or(INVALID)?;
        let source = gate.comparison_address()?;
        let expected = std::slice::from_raw_parts(ptr::<u8>(reference), self.bytes);
        if (self.hip.read)(self.readback.as_mut_ptr(), source, self.bytes, 2) != 0 ||
            !crate::d3d10_copy::rows_equal(expected, &self.readback, self.pitch, self.row_bytes)
        {
            return Err(FAILED);
        }
        gate.compared();
        Ok(())
    }

    fn bypass(&self) -> bool {
        self.suspended || self.native_vk.as_ref().is_some_and(native_vk::Pair::lost)
    }

    fn uses_default_stream(&self) -> bool {
        !self.bypass() && self.gate.as_ref().is_some_and(|gate| gate.active())
    }

    pub(super) unsafe fn close(&mut self) -> Answer {
        self.hip.verify_device(self.pci, None)?;
        if let Some(pair) = &mut self.native_vk {
            // Early teardown can leave a released epoch without an acquire.
            // The bounded gate must finish before its mappings are freed.
            native("cuCtxSynchronize", &[])?;
            pair.drain()?;
            if let Some(gate) = &mut self.gate { gate.abandon_after_context_sync(); }
        }
        if let Some(output) = &mut self.output {
            if output.mapped != 0 {
                if (self.hip.free)(output.mapped) != 0 { return Err(FAILED); }
                output.mapped = 0;
            }
            if (self.hip.destroy)(output.imported) != 0 { return Err(FAILED); }
            self.output = None;
        }
        if let Some(gate) = &mut self.gate { gate.close()?; }
        if self.mapped != 0 {
            if (self.hip.free)(self.mapped) != 0 {
                return Err(FAILED);
            }
            self.mapped = 0;
        }
        if (self.hip.destroy)(self.imported) != 0 {
            return Err(FAILED);
        }
        self.imported = 0;
        Ok(())
    }
}

impl State {
    pub(super) unsafe fn order_graphics_launch(&mut self, stream: usize) -> Answer {
        if stream == 0 {
            return self.complete_nondefault_graphics();
        }
        if self.context().graphics_memory.iter().any(Alias::uses_default_stream) {
            // The old graphics API arms Map work on the legacy stream. Finish
            // that input before letting a different stream consume it.
            native("cuCtxSynchronize", &[])?;
            self.context_mut().graphics_nondefault_work = true;
        }
        Ok(())
    }

    unsafe fn complete_nondefault_graphics(&mut self) -> Answer {
        if self.context().graphics_nondefault_work {
            if self.context().graphics_memory.iter().any(Alias::uses_default_stream) {
                native("cuCtxSynchronize", &[])?;
            }
            self.context_mut().graphics_nondefault_work = false;
        }
        Ok(())
    }

    pub(super) unsafe fn native_vk_pair(&mut self, args: &[u32; 16]) -> Answer {
        self.prepare()?;
        self.current_context()?;
        let offset = args[0];
        match args[1] {
            NATIVE_VK_BEGIN_BATCH => return native_vk::begin_batch(),
            NATIVE_VK_END_BATCH => return native_vk::end_batch(),
            _ => (),
        }
        if args[1] == NATIVE_VK_PREPARE {
            if args[2] == 0 || args[2].checked_add(std::mem::size_of::<VkPairRequest>() as u32).is_none() ||
                args[3] == 0 || args[3].checked_add(4).is_none() { return Err(INVALID); }
            let request = std::ptr::read_unaligned(ptr::<VkPairRequest>(args[2]));
            return self.prepare_native_pair(offset, request, args[3]);
        }
        let alias = self.context_mut().graphics_memory.iter_mut().find(|alias| alias.offset == offset)
            .ok_or(INVALID_HANDLE)?;
        let pair = alias.native_vk.as_mut().ok_or(INVALID_HANDLE)?;
        let epoch = args[2];
        match args[1] {
            NATIVE_VK_RELEASE => {
                if pair.lost() || stream_is_capturing(0)? {
                    alias.suspended = true;
                }
                if !alias.suspended && !pair.release(epoch)? { alias.suspended = true; }
                Ok(())
            }
            NATIVE_VK_POST => {
                if alias.suspended || args[3] == 0 { return Ok(()); }
                let polls = alias.gate.as_ref().and_then(|gate| gate.poll_record(epoch, !graphics_oracle()));
                pair.post(epoch, args[3], polls)
            }
            NATIVE_VK_LOST if args[2] != 0 => {
                write32(args[2], u32::from(pair.lost()));
                Ok(())
            }
            NATIVE_VK_ACQUIRE if alias.suspended || pair.lost() => Ok(()),
            NATIVE_VK_ACQUIRE => pair.acquire(epoch, args[3] != 0),
            NATIVE_VK_CHECK if graphics_oracle() => pair.check(epoch, args[3]),
            _ => Err(INVALID),
        }
    }

    unsafe fn prepare_native_pair(&mut self, offset: u32, request: VkPairRequest, pci_out: u32) -> Answer {
        let [input, output] = request.images;
        let bytes = request.bytes as usize;
        let extent = (bytes as u64).div_ceil(65536) * 65536;
        let row_texels = native_vk::row_texels(input, request.pitch, request.bytes)?;
        let read_write = request.publish != 0;
        if bytes == 0 || input.image() == 0 || output.image() == 0 ||
            (input.image() == output.image()) != (offset == request.output_offset) ||
            (input.format, input.width, input.height) != (output.format, output.width, output.height) ||
            input.layout == 0 || output.layout == 0
        { return Err(UNSUPPORTED); }
        let destination = self.translate(offset, bytes as u32)?;
        self.translate(request.output_offset, bytes as u32)?;
        let aliases = &mut self.context_mut().graphics_memory;
        if aliases.iter().any(|alias| alias.offset == offset) {
            return Err(UNSUPPORTED);
        }
        aliases.try_reserve(1).map_err(|_| OOM)?;
        let log = ImportLog::open();
        let (pair, [(input, input_size), (output, output_size), flag], pci) = log.result("native.prepare",
            native_vk::Pair::new(&request.client.map(u64::from), request.images, extent, row_texels))?;
        let row_bytes = request.images[0].width * (request.pitch / row_texels);
        let mut alias = Alias::import(input, offset, pci, bytes, input_size,
            request.pitch, row_bytes, &log)?;
        let result = (|| {
            alias.gate = Some(Gate::import(&flag, destination, alias.hip, bytes, read_write, true, true, &log)?);
            let (imported, mapped) = alias.hip.import_external(output.as_raw_fd(), output_size, "output", &log)?;
            alias.output = Some(Output { offset: request.output_offset, imported, mapped });
            Ok(())
        })();
        if let Err(error) = result {
            let _ = alias.close();
            return Err(error);
        }
        alias.native_vk = Some(pair);
        aliases.push(alias);
        write32(pci_out, pci);
        Ok(())
    }

    pub(super) unsafe fn graphics_operation(&mut self, op: u32, args: &[u32; 16]) -> Answer {
        let index = self.context().graphics_memory.iter().position(|alias| alias.offset == args[0])
            .ok_or(INVALID_HANDLE)?;
        let bytes = self.context().graphics_memory[index].bytes as u32;
        let output_source = if op == C32_GRAPHICS_RETURN { self.translate(args[3], bytes)? } else { 0 };
        if op == C32_GRAPHICS_RETURN && !self.context().graphics_memory[index].bypass() {
            self.complete_nondefault_graphics()?;
        }
        let context = self.context_mut();
        let alias = &mut context.graphics_memory[index];
        match op {
            C32_GRAPHICS_ARM => {
                if alias.bypass() { return Ok(()); }
                alias.hip.verify_device(alias.pci, None)?;
                let gate = alias.gate.as_mut().ok_or(INVALID)?;
                gate.arm(args[1])?;
                // D3D10 Map has no stream argument. Enqueue once on the
                // legacy stream before returning any mapped data. A pause or
                // an Unmap with no texture bind or game kernel stays valid.
                gate.bind()?;
                let offset = alias.native_vk.as_ref().ok_or(INVALID)?.input_offset(args[1]);
                gate.enqueue(alias.mapped + offset, 0)

            }
            C32_GRAPHICS_COMPARE => alias.compare(args[1]),
            C32_GRAPHICS_RETURN if args[1] != 0 && args[2] != 0 && args[4] != 0 => {
                if alias.bypass() { write32(args[1], 0); return Ok(()); }
                let output = alias.output.as_ref().filter(|out| out.offset == args[3]).ok_or(INVALID_HANDLE)?;
                let gate = alias.gate.as_mut().ok_or(INVALID)?;
                if args[5] != 0 {
                    gate.publish(args[2], output_source, output.mapped, graphics_oracle())?;
                } else {
                    gate.finish_read_only(args[2])?;
                }
                let mut device = -1;
                if (alias.hip.get_device)(&mut device) != 0 || device < 0 { return Err(FAILED); }
                ReturnEvent::record(args[4], device, 0)?;
                write32(args[1], 1);
                Ok(())
            }
            C32_GRAPHICS_CLOSE => {
                if let Some(pair) = alias.native_vk.as_mut().filter(|pair| pair.lost()) {
                    pair.quarantine();
                } else {
                    alias.close()?;
                }
                context.graphics_memory.swap_remove(index);
                Ok(())
            }
            _ => Err(INVALID),
        }
    }
}

#[cfg(test)]
mod stream_order_tests {
    use super::*;
    use super::super::graphics_gate::unused_graphics_fn;
    use crate::cuda::CUresult;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static WAITS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn synchronize() -> CUresult {
        WAITS.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    unsafe fn resolve(name: *const c_char) -> *mut c_void {
        assert_eq!(CStr::from_ptr(name), c"cuCtxSynchronize");
        synchronize as *const () as *mut c_void
    }

    #[test]
    fn legacy_launch_orders_stream_changes_and_skips_wait_on_legacy_path() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "wow64_unix::graphics_memory::stream_order_tests::stream_order_child", "--ignored"])
            .status().unwrap();
        assert!(status.success());
    }

    #[test]
    #[ignore = "requires a fresh bridge loader and fixture environment"]
    fn stream_order_child() {
        let path = std::env::temp_dir().join(format!("zluda-stream-backend-{}.so", std::process::id()));
        let mut elf = [0; 20];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[16..20].copy_from_slice(&[3, 0, 62, 0]);
        std::fs::write(&path, elf).unwrap();
        std::env::set_var("PROTON_ENABLE_ZLUDA", "1");
        std::env::set_var("ZLUDA_WINE_BACKEND_PATH", &path);
        crate::unix_wrappers::with_fixture_loader(resolve, || unsafe {
            let hip = Hip {
                import: unused_graphics_fn!(*mut usize, *const HipHandleDesc),
                map: unused_graphics_fn!(*mut u64, usize, *const HipBufferDesc),
                read: unused_graphics_fn!(*mut u8, u64, usize, i32),
                free: unused_graphics_fn!(u64),
                destroy: unused_graphics_fn!(usize),
                get_device: unused_graphics_fn!(*mut i32),
                bus_id: unused_graphics_fn!(*mut c_char, i32, i32),
            };
            let mut state = State::default();
            state.active = Some(0);
            state.context_mut().graphics_memory.push(Alias {
                hip, imported: 0, mapped: 0, offset: 0, pci: 0, bytes: 0, pitch: 0, row_bytes: 0,
                readback: Vec::new(), gate: Some(Gate::armed_fixture(hip)), output: None,
                native_vk: None, suspended: false,
            });
            assert_eq!(state.order_graphics_launch(0), Ok(()));
            assert_eq!(WAITS.load(Ordering::Relaxed), 0);
            assert_eq!(state.order_graphics_launch(44), Ok(()));
            assert_eq!(WAITS.load(Ordering::Relaxed), 1);
            assert_eq!(state.order_graphics_launch(0), Ok(()));
            assert_eq!(WAITS.load(Ordering::Relaxed), 2);
            assert_eq!(state.order_graphics_launch(0), Ok(()));
            state.context_mut().graphics_memory[0].suspended = true;
            assert_eq!(state.order_graphics_launch(44), Ok(()));
            assert_eq!(WAITS.load(Ordering::Relaxed), 2);
        });
        std::fs::remove_file(path).unwrap();
    }
}
