// SPDX-License-Identifier: MIT OR Apache-2.0
//! Verification path for one read-only D3D10 texture. Only the pitched
//! texture setter may see the HIP-managed alias.
use super::{bokeh_gate::Gate, ops::ArrayDescriptor, *};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const BYTES: usize = 640 * 400 * 4;
const PITCH: u32 = 640 * 4;
const EXTENT: u64 = 1 << 20;
const FAILED: i32 = 999;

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

struct Hip {
    import: unsafe extern "C" fn(*mut usize, *const HipHandleDesc) -> i32,
    map: unsafe extern "C" fn(*mut u64, usize, *const HipBufferDesc) -> i32,
    read: unsafe extern "C" fn(*mut u8, u64, usize, i32) -> i32,
    free: unsafe extern "C" fn(u64) -> i32,
    destroy: unsafe extern "C" fn(usize) -> i32,
    get_device: unsafe extern "C" fn(*mut i32) -> i32,
    bus_id: unsafe extern "C" fn(*mut c_char, i32, i32) -> i32,
}

impl Hip {
    unsafe fn load() -> Result<Self, i32> {
        // Resolve from the same backend library's dependency closure as
        // ordinary CUDA calls. A second ROCm loader would split device state.
        macro_rules! symbol {
            ($name:literal) => {
                std::mem::transmute(crate::unix_wrappers::symbol(concat!($name, "\0").as_bytes())
                    .map_err(|_| UNSUPPORTED)?)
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

    unsafe fn verify_device(&self, expected_pci: u32) -> Answer {
        let mut active: i32 = -1;
        let mut cuda: i32 = -1;
        native("cuCtxGetDevice", &[mutable(&mut cuda)])?;
        let mut bus_id = [0i8; 32];
        if (self.get_device)(&mut active) != 0 || active < 0 || active != cuda
            || (self.bus_id)(bus_id.as_mut_ptr(), bus_id.len() as i32, active) != 0
            || bus_id[12] != 0
        {
            return Err(UNSUPPORTED);
        }
        let actual = std::slice::from_raw_parts(bus_id.as_ptr().cast::<u8>(), 12);
        let domain = expected_pci >> 16;
        let bus = (expected_pci >> 8) & 0xff;
        let device = (expected_pci >> 3) & 0x1f;
        let function = expected_pci & 7;
        let expected = format!("{domain:04x}:{bus:02x}:{device:02x}.{function}");
        if !actual.eq_ignore_ascii_case(expected.as_bytes()) {
            return Err(UNSUPPORTED);
        }
        Ok(())
    }
}

struct Binding {
    texture: u64,
    descriptor: ArrayDescriptor,
    original: u64,
}

pub(super) struct Alias {
    hip: Hip,
    imported: usize,
    mapped: u64,
    offset: u32,
    pci: u32,
    compared: bool,
    used: bool,
    binding: Option<Binding>,
    readback: Vec<u8>,
    pub(super) gate: Option<Gate>,
}

impl Alias {
    unsafe fn import(fd: OwnedFd, offset: u32, pci: u32) -> Result<Self, i32> {
        let hip = Hip::load()?;
        hip.verify_device(pci)?;
        let mut readback = Vec::new();
        readback.try_reserve_exact(BYTES).map_err(|_| OOM)?;
        readback.resize(BYTES, 0);
        let desc = HipHandleDesc {
            kind: 1, // hipExternalMemoryHandleTypeOpaqueFd
            handle: [fd.as_raw_fd() as usize, 0],
            size: EXTENT,
            flags: 1, // hipExternalMemoryDedicated
            reserved: [0; 16],
        };
        let mut imported = 0;
        // Pinned CLR borrows the FD for this call. OwnedFd closes it on exit.
        if (hip.import)(&mut imported, &desc) != 0 || imported == 0 {
            return Err(UNSUPPORTED);
        }
        let desc = HipBufferDesc { offset: 0, size: EXTENT, flags: 0, reserved: [0; 16] };
        let mut mapped = 0;
        if (hip.map)(&mut mapped, imported, &desc) != 0 || mapped == 0 {
            (hip.destroy)(imported);
            return Err(UNSUPPORTED);
        }
        Ok(Self {
            hip, imported, mapped, offset, pci, compared: false, used: false,
            binding: None, readback, gate: None,
        })
    }

    unsafe fn compare(&mut self, reference: u32) -> Answer {
        if self.compared || self.binding.is_some() || reference == 0
            || reference.checked_add(BYTES as u32).is_none()
        {
            return Err(INVALID);
        }
        self.hip.verify_device(self.pci)?;
        let source = match &self.gate {
            Some(gate) => gate.comparison_address()?,
            None => self.mapped,
        };
        if (self.hip.read)(self.readback.as_mut_ptr(), source, BYTES, 2) != 0 {
            return Err(FAILED);
        }
        // The saved relay rows and the copied GPU input use identical packed
        // four-byte pixels. Compare every channel and every pixel.
        if std::slice::from_raw_parts(ptr::<u8>(reference), BYTES) != self.readback.as_slice() {
            return Err(FAILED);
        }
        if let Some(gate) = &mut self.gate {
            gate.compared();
        } else {
            self.compared = true;
            self.used = false;
        }
        Ok(())
    }

    pub(super) fn note_gated_binding(&mut self, offset: u32, pitch: u32, row: usize, span: usize) -> Answer {
        if offset == self.offset {
            if let Some(gate) = self.gate.as_mut().filter(|gate| gate.active()) {
                if pitch != PITCH || row != PITCH as usize || span != BYTES { return Err(UNSUPPORTED); }
                return gate.bind();
            }
        }
        Ok(())
    }

    pub(super) unsafe fn enqueue_gate(&mut self, stream: usize) -> Answer {
        self.gate.as_mut().ok_or(INVALID)?.enqueue(self.mapped, stream)
    }

    pub(super) unsafe fn bind(
        &mut self, texture: u64, offset: u32, pitch: u32, row: usize, span: usize,
        descriptor: &ArrayDescriptor, original: u64,
    ) -> Result<bool, i32> {
        if !self.compared || offset != self.offset {
            return Ok(false);
        }
        if pitch != PITCH || row != PITCH as usize || span != BYTES
            || self.binding.as_ref().is_some_and(|bound| bound.texture != texture)
        {
            return Err(UNSUPPORTED);
        }
        native("cuTexRefSetAddress2D_v3", &[texture, address(descriptor), self.mapped, pitch as u64])?;
        self.binding = Some(Binding { texture, descriptor: *descriptor, original });
        self.used = true;
        Ok(true)
    }

    pub(super) fn unbound(&mut self, texture: u64) {
        if self.binding.as_ref().is_some_and(|bound| bound.texture == texture) {
            self.binding = None;
        }
    }

    unsafe fn return_to_producer(&mut self) -> Result<bool, i32> {
        if let Some(gate) = &mut self.gate {
            gate.finish()?;
            return Ok(true);
        }
        if !self.compared { return Err(INVALID); }
        native("cuCtxSynchronize", &[])?;
        if let Some(bound) = &self.binding {
            native("cuTexRefSetAddress2D_v3", &[
                bound.texture, address(&bound.descriptor), bound.original, PITCH as u64,
            ])?;
        }
        self.binding = None;
        self.compared = false;
        Ok(std::mem::take(&mut self.used))
    }

    pub(super) unsafe fn close(&mut self) -> Answer {
        if self.compared || self.binding.is_some() {
            return Err(FAILED);
        }
        self.hip.verify_device(self.pci)?;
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
    pub(super) unsafe fn import_bokeh(&mut self, op: u32, args: &[u32; 16]) -> Answer {
        if std::env::var_os("ZLUDA_WINE_BOKEH_SHARE").is_none_or(|value| value != "1") ||
            op == C32_BOKEH_IMPORT_GATE && (
                !std::env::var_os("ZLUDA_WINE_BOKEH_FLAG").is_some_and(|value| value == "1") ||
                !std::env::var_os("SteamAppId").is_some_and(|value| value == "8190"))
        {
            return Err(UNSUPPORTED);
        }
        let owned_fd = |value| i32::try_from(value).ok().filter(|&fd| fd >= 3)
            .map(|fd| OwnedFd::from_raw_fd(fd));
        let payload = owned_fd(args[0]);
        let flag = if op == C32_BOKEH_IMPORT_GATE && args[3] != args[0] {
            owned_fd(args[3])
        } else { None };
        if op == C32_BOKEH_IMPORT_GATE && (flag.is_none() || args[2] == 0) {
            return Err(UNSUPPORTED);
        }
        self.prepare()?;
        self.current_context()?;
        let offset = args[1];
        let destination = self.translate(offset, BYTES as u32)?;
        // One resource and one CUDA context in this experiment.
        if self.contexts.iter().any(|context| context.bokeh.is_some()) {
            return Err(UNSUPPORTED);
        }
        let mut alias = Alias::import(payload.ok_or(INVALID)?, offset, args[2])?;
        if let Some(fd) = flag {
            match Gate::import(&fd, destination) {
                Ok(gate) => alias.gate = Some(gate),
                Err(error) => {
                    let _ = alias.close();
                    return Err(error);
                }
            }
        }
        self.context_mut().bokeh = Some(alias);
        Ok(())
    }

    pub(super) unsafe fn bokeh_operation(&mut self, op: u32, args: &[u32; 16]) -> Answer {
        let context = self.context_mut();
        let alias = context.bokeh.as_mut().filter(|alias| alias.offset == args[0])
            .ok_or(INVALID_HANDLE)?;
        match op {
            C32_BOKEH_ARM => {
                alias.hip.verify_device(alias.pci)?;
                alias.gate.as_mut().ok_or(INVALID)?.arm(args[1])
            }
            C32_BOKEH_COMPARE => alias.compare(args[1]),
            C32_BOKEH_RETURN if args[1] != 0 => {
                write32(args[1], u32::from(alias.return_to_producer()?));
                Ok(())
            }
            C32_BOKEH_CLOSE => {
                alias.close()?;
                context.bokeh = None;
                Ok(())
            }
            _ => Err(INVALID),
        }
    }
}
