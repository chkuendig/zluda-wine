// SPDX-License-Identifier: MIT OR Apache-2.0
//! Opt-in CUDA activity counters for screen recordings: `ZLUDA_WINE_STATS=1`.
//!
//! Off, the default, costs one load per counted call and creates nothing. On,
//! the first counted call maps one 4 KiB anonymous memfd named
//! `zluda-wine-stats`. It has no path in /dev/shm or anywhere else; it ends
//! when the last process holding it ends (forked children inherit it). A reader
//! opens it through `/proc/<pid>/fd`. Counting never calls CUDA, never changes
//! a result, and reads caller memory only through `process_vm_readv`, so an
//! unreadable address is skipped instead of faulting. Not for timed runs.
//!
//! Coverage: direct kernel launches, copies, mapped graphics resources and the
//! memory the game allocated and has not yet freed through the API. For the
//! D3D10 and D3D11 resources that the bridge shares with CUDA itself, each
//! release that Vulkan accepted counts one map, and `InteropBytes` the image
//! bytes copied on the GPU between the game's image and the shared buffer.
//! `MarkerMisses` and `ReturnFailures` count per-resource hand-offs whose
//! readiness marker was missed or invalid, or whose return failed. A free
//! that reports an error is treated as released: the backend can release the
//! storage before it reports a cleanup error. `ReadFailures` counts caller
//! memory that could not be read (unreadable, or the syscall was refused);
//! when it is non-zero, copy and memory totals that need such reads are partial. Not
//! covered: graph launches and stream capture, memory released implicitly by
//! context teardown, v1 2D/3D copy descriptors and v1 arrays, and the shared
//! buffers the bridge allocates for graphics resources.
use crate::{graphics_metrics::{self, Metrics}, unixlib::{self, Call}};
use crate::wow64_unix::graphics_relay::{self as array_audit, ArrayAccess};
use std::{collections::HashMap, ffi::{c_char, c_void, CStr}, sync::{Mutex, OnceLock,
    atomic::{fence, AtomicPtr, AtomicU64, AtomicU8, Ordering::{Acquire, Relaxed, Release}}}};

pub const MAGIC: u64 = u64::from_le_bytes(*b"ZWSTATS\0");
pub const VERSION: u32 = 1;
const BYTES: usize = 4096;

/// Counter slots. Append only: a reader checks `version` and `counters`.
/// Totals only grow; the four `*Bytes` memory slots are live amounts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Counter {
    Kernels = 0,
    MappedResources,
    HostToDevice,
    DeviceToHost,
    DeviceToDevice,
    UnknownCopy,
    DeviceBytes,
    HostBytes,
    ArrayBytes,
    Pe32DeviceBytes,
    ReadFailures,
    InteropBytes,
    MarkerMisses,
    ReturnFailures,
}
pub const COUNTERS: usize = 14;
pub const BLOCK_COUNTERS: usize = COUNTERS + graphics_metrics::SLOTS;

#[repr(C)]
pub struct Block {
    pub magic: u64,
    pub version: u32,
    pub pid: u32,
    pub counters: u32,
    pub reserved: u32,
    pub values: [AtomicU64; COUNTERS],
    metrics: Metrics,
}
const _: () = assert!(std::mem::size_of::<Block>() <= BYTES);
const _: () = assert!(std::mem::offset_of!(Block, values) == 24);
const _: () = assert!(std::mem::size_of::<Block>() == 24 + 8 * BLOCK_COUNTERS);

const UNDECIDED: u8 = 0;
const OFF: u8 = 1;
const ON: u8 = 2;
static STATE: AtomicU8 = AtomicU8::new(UNDECIDED);
static BLOCK: AtomicPtr<Block> = AtomicPtr::new(std::ptr::null_mut());
static START: Mutex<()> = Mutex::new(());

/// One load once the process has decided. The acquire pairs with the
/// release that publishes ON after the block; on x86-64 it is a plain load.
#[inline]
pub fn enabled() -> bool {
    match STATE.load(Acquire) { OFF => false, ON => true, _ => start() }
}

#[cold]
fn start() -> bool {
    let _once = START.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    match STATE.load(Acquire) { OFF => return false, ON => return true, _ => {} }
    // getenv does not allocate; the value is only compared.
    let on = unsafe {
        let value = getenv(b"ZLUDA_WINE_STATS\0".as_ptr().cast());
        !value.is_null() && CStr::from_ptr(value).to_bytes() == b"1" && map_block()
    };
    STATE.store(if on { ON } else { OFF }, Release);
    on
}

#[repr(C)]
struct IoVec { base: *mut c_void, length: usize }
extern "C" {
    fn getenv(name: *const c_char) -> *const c_char;
    fn getpid() -> i32;
    fn memfd_create(name: *const c_char, flags: u32) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn mmap(address: *mut c_void, length: usize, protection: i32, flags: i32, fd: i32, offset: i64) -> *mut c_void;
    fn close(fd: i32) -> i32;
    fn process_vm_readv(pid: i32, local: *const IoVec, local_count: u64, remote: *const IoVec, remote_count: u64,
                        flags: u64) -> isize;
}

unsafe fn map_block() -> bool {
    // MFD_CLOEXEC. The descriptor stays open so that a reader finds it in /proc.
    let fd = memfd_create(b"zluda-wine-stats\0".as_ptr().cast(), 1);
    if fd < 0 { return false; }
    // PROT_READ | PROT_WRITE, MAP_SHARED.
    let memory = if ftruncate(fd, BYTES as i64) == 0 { mmap(std::ptr::null_mut(), BYTES, 3, 1, fd, 0) }
                 else { usize::MAX as *mut c_void };
    if memory as usize == usize::MAX { close(fd); return false; }
    // New memfd pages are zero, so every counter starts at zero.
    let block = memory.cast::<Block>();
    std::ptr::addr_of_mut!((*block).version).write(VERSION);
    std::ptr::addr_of_mut!((*block).pid).write(std::process::id());
    std::ptr::addr_of_mut!((*block).counters).write(BLOCK_COUNTERS as u32);
    fence(Release);
    std::ptr::addr_of_mut!((*block).magic).write(MAGIC);
    BLOCK.store(block, Release);
    true
}

fn block() -> Option<&'static Block> { unsafe { BLOCK.load(Acquire).as_ref() } }

pub(super) fn direct_launches() -> u64 {
    block().map_or(0, |block| block.values[Counter::Kernels as usize].load(Relaxed))
}

pub(crate) fn graphics_metrics() -> Option<&'static Metrics> {
    if enabled() { block().map(|block| &block.metrics) } else { None }
}
fn add(counter: Counter, value: u64) {
    if let Some(block) = block() { block.values[counter as usize].fetch_add(value, Relaxed); }
}
fn sub(counter: Counter, value: u64) {
    if let Some(block) = block() {
        let slot = &block.values[counter as usize];
        let mut old = slot.load(Relaxed);
        while let Err(actual) = slot.compare_exchange_weak(old, old.saturating_sub(value), Relaxed, Relaxed) { old = actual; }
    }
}
fn set(counter: Counter, value: u64) {
    if let Some(block) = block() { block.values[counter as usize].store(value, Relaxed); }
}

/// Live-memory lifetimes. Host allocations and registrations are kept apart
/// and shown together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind { Device, HostAllocation, HostRegistration, Array }
impl Kind {
    fn gauge(self) -> Counter {
        match self {
            Kind::Device => Counter::DeviceBytes,
            Kind::HostAllocation | Kind::HostRegistration => Counter::HostBytes,
            Kind::Array => Counter::ArrayBytes,
        }
    }
}
static LIVE: Mutex<Option<HashMap<(u8, u64), u64>>> = Mutex::new(None);
/// The map and its gauge change together under one lock.
fn with_live<R>(change: impl FnOnce(&mut HashMap<(u8, u64), u64>) -> R) -> R {
    change(LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get_or_insert_with(HashMap::new))
}
fn track(kind: Kind, address: u64, bytes: u64) {
    if address == 0 || bytes == 0 { return; }
    with_live(|live| {
        if let Some(old) = live.insert((kind as u8, address), bytes) { sub(kind.gauge(), old); }
        add(kind.gauge(), bytes);
    });
}
fn take(kind: Kind, address: u64) -> Option<u64> {
    with_live(|live| {
        let removed = live.remove(&(kind as u8, address));
        if let Some(bytes) = removed { sub(kind.gauge(), bytes); }
        removed
    })
}

/// How a counted function is read. `narrow` marks the 32-bit v1 signatures.
#[derive(Clone, Copy)]
enum Op {
    Launch,
    MultiDeviceLaunch,
    Map,
    Copy { counter: Counter, bytes: u8, narrow: bool },
    ArrayCopy { counter: Counter, bytes: u8, narrow: bool },
    Copy2D,
    Copy3D,
    SurfaceDescriptor,
    SurfaceRef,
    ArrayAlias,
    OpaqueArrayAccess,
    DeviceAlloc { narrow: bool },
    PitchAlloc { narrow: bool },
    HostAlloc { narrow: bool },
    HostRegister,
    Array { three: bool },
    Free { kind: Kind, narrow: bool },
}

fn table() -> &'static HashMap<u64, Op> {
    static TABLE: OnceLock<HashMap<u64, Op>> = OnceLock::new();
    TABLE.get_or_init(|| {
        use Counter::*;
        let mut table = HashMap::new();
        let mut put = |names: &[&str], op: Op| for name in names { table.insert(unixlib::function_id(name), op); };
        put(&["cuLaunchKernel", "cuLaunchKernel_ptsz", "cuLaunchKernelEx", "cuLaunchKernelEx_ptsz",
              "cuLaunchCooperativeKernel", "cuLaunchCooperativeKernel_ptsz",
              "cuLaunch", "cuLaunchGrid", "cuLaunchGridAsync"], Op::Launch);
        put(&["cuLaunchCooperativeKernelMultiDevice"], Op::MultiDeviceLaunch);
        put(&["cuGraphicsMapResources", "cuGraphicsMapResources_ptsz"], Op::Map);
        let copies: [(&[&str], Counter, u8, bool); 15] = [
            (&["cuMemcpyHtoD_v2", "cuMemcpyHtoD_v2_ptds", "cuMemcpyHtoDAsync_v2", "cuMemcpyHtoDAsync_v2_ptsz"], HostToDevice, 2, false),
            (&["cuMemcpyHtoD", "cuMemcpyHtoDAsync"], HostToDevice, 2, true),
            (&["cuMemcpyHtoA_v2", "cuMemcpyHtoA_v2_ptds", "cuMemcpyHtoAAsync_v2", "cuMemcpyHtoAAsync_v2_ptsz"], HostToDevice, 3, false),
            (&["cuMemcpyHtoA", "cuMemcpyHtoAAsync"], HostToDevice, 3, true),
            (&["cuMemcpyDtoH_v2", "cuMemcpyDtoH_v2_ptds", "cuMemcpyDtoHAsync_v2", "cuMemcpyDtoHAsync_v2_ptsz"], DeviceToHost, 2, false),
            (&["cuMemcpyDtoH", "cuMemcpyDtoHAsync"], DeviceToHost, 2, true),
            (&["cuMemcpyAtoH_v2", "cuMemcpyAtoH_v2_ptds", "cuMemcpyAtoHAsync_v2", "cuMemcpyAtoHAsync_v2_ptsz"], DeviceToHost, 3, false),
            (&["cuMemcpyAtoH", "cuMemcpyAtoHAsync"], DeviceToHost, 3, true),
            (&["cuMemcpyDtoD_v2", "cuMemcpyDtoD_v2_ptds", "cuMemcpyDtoDAsync_v2", "cuMemcpyDtoDAsync_v2_ptsz"], DeviceToDevice, 2, false),
            (&["cuMemcpyDtoD", "cuMemcpyDtoDAsync"], DeviceToDevice, 2, true),
            (&["cuMemcpyDtoA_v2", "cuMemcpyDtoA_v2_ptds", "cuMemcpyAtoD_v2", "cuMemcpyAtoD_v2_ptds"], DeviceToDevice, 3, false),
            (&["cuMemcpyDtoA", "cuMemcpyAtoD"], DeviceToDevice, 3, true),
            (&["cuMemcpyAtoA"], DeviceToDevice, 4, true),
            (&["cuMemcpyAtoA_v2", "cuMemcpyAtoA_v2_ptds",
               "cuMemcpyPeer", "cuMemcpyPeer_ptds", "cuMemcpyPeerAsync", "cuMemcpyPeerAsync_ptsz"], DeviceToDevice, 4, false),
            (&["cuMemcpy", "cuMemcpy_ptds", "cuMemcpyAsync", "cuMemcpyAsync_ptsz"], UnknownCopy, 2, false),
        ];
        for (names, counter, bytes, narrow) in copies { put(names, Op::Copy { counter, bytes, narrow }); }
        put(&["cuMemcpyHtoA", "cuMemcpyHtoAAsync"], Op::ArrayCopy { counter: HostToDevice, bytes: 3, narrow: true });
        put(&["cuMemcpyHtoA_v2", "cuMemcpyHtoA_v2_ptds", "cuMemcpyHtoAAsync_v2", "cuMemcpyHtoAAsync_v2_ptsz"],
            Op::ArrayCopy { counter: HostToDevice, bytes: 3, narrow: false });
        put(&["cuMemcpyDtoA"], Op::ArrayCopy { counter: DeviceToDevice, bytes: 3, narrow: true });
        put(&["cuMemcpyDtoA_v2", "cuMemcpyDtoA_v2_ptds"], Op::ArrayCopy { counter: DeviceToDevice, bytes: 3, narrow: false });
        put(&["cuMemcpyAtoA"], Op::ArrayCopy { counter: DeviceToDevice, bytes: 4, narrow: true });
        put(&["cuMemcpyAtoA_v2", "cuMemcpyAtoA_v2_ptds"],
            Op::ArrayCopy { counter: DeviceToDevice, bytes: 4, narrow: false });
        put(&["cuMemcpy2D_v2", "cuMemcpy2D_v2_ptds", "cuMemcpy2DUnaligned_v2", "cuMemcpy2DUnaligned_v2_ptds",
              "cuMemcpy2DAsync_v2", "cuMemcpy2DAsync_v2_ptsz"], Op::Copy2D);
        put(&["cuMemcpy3D_v2", "cuMemcpy3D_v2_ptds", "cuMemcpy3DAsync_v2", "cuMemcpy3DAsync_v2_ptsz"], Op::Copy3D);
        put(&["cuSurfObjectCreate"], Op::SurfaceDescriptor);
        put(&["cuSurfRefSetArray"], Op::SurfaceRef);
        put(&["cuArrayGetPlane"], Op::ArrayAlias);
        put(&["cuGraphLaunch", "cuGraphLaunch_ptsz",
              "cuMemcpy2D", "cuMemcpy2DAsync", "cuMemcpy2DUnaligned", "cuMemcpy3D", "cuMemcpy3DAsync",
              "cuMemcpy3DPeer", "cuMemcpy3DPeer_ptds", "cuMemcpy3DPeerAsync", "cuMemcpy3DPeerAsync_ptsz",
              "cuMemcpy3DBatchAsync", "cuMemcpy3DBatchAsync_ptsz", "cuMemcpy3DBatchAsync_v2",
              "cuMemcpy3DBatchAsync_v2_ptsz", "cuMemcpy3DWithAttributesAsync", "cuMemcpy3DWithAttributesAsync_ptsz"],
            Op::OpaqueArrayAccess);
        put(&["cuMemAlloc_v2", "cuMemAllocManaged", "cuMemAllocAsync", "cuMemAllocAsync_ptsz",
              "cuMemAllocFromPoolAsync", "cuMemAllocFromPoolAsync_ptsz"], Op::DeviceAlloc { narrow: false });
        put(&["cuMemAlloc"], Op::DeviceAlloc { narrow: true });
        put(&["cuMemAllocPitch_v2"], Op::PitchAlloc { narrow: false });
        put(&["cuMemAllocPitch"], Op::PitchAlloc { narrow: true });
        put(&["cuMemAllocHost_v2", "cuMemHostAlloc"], Op::HostAlloc { narrow: false });
        put(&["cuMemAllocHost"], Op::HostAlloc { narrow: true });
        put(&["cuMemHostRegister", "cuMemHostRegister_v2"], Op::HostRegister);
        put(&["cuArrayCreate_v2"], Op::Array { three: false });
        put(&["cuArray3DCreate_v2"], Op::Array { three: true });
        put(&["cuMemFree_v2", "cuMemFreeAsync", "cuMemFreeAsync_ptsz"], Op::Free { kind: Kind::Device, narrow: false });
        put(&["cuMemFree"], Op::Free { kind: Kind::Device, narrow: true });
        put(&["cuMemFreeHost"], Op::Free { kind: Kind::HostAllocation, narrow: false });
        put(&["cuMemHostUnregister"], Op::Free { kind: Kind::HostRegistration, narrow: false });
        put(&["cuArrayDestroy"], Op::Free { kind: Kind::Array, narrow: false });
        table
    })
}

// Mirrors of the CUDA ABI; the tests check them against the generated types.
#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Memcpy2D {
    src_x: usize, src_y: usize, src_type: u32, src_host: usize, src_device: u64, src_array: usize, src_pitch: usize,
    dst_x: usize, dst_y: usize, dst_type: u32, dst_host: usize, dst_device: u64, dst_array: usize, dst_pitch: usize,
    width: usize, height: usize,
}
#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Memcpy3D {
    src_x: usize, src_y: usize, src_z: usize, src_lod: usize, src_type: u32, src_host: usize, src_device: u64,
    src_array: usize, reserved0: usize, src_pitch: usize, src_height: usize,
    dst_x: usize, dst_y: usize, dst_z: usize, dst_lod: usize, dst_type: u32, dst_host: usize, dst_device: u64,
    dst_array: usize, reserved1: usize, dst_pitch: usize, dst_height: usize,
    width: usize, height: usize, depth: usize,
}
#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ArrayDescriptor { width: usize, height: usize, format: u32, channels: u32 }
#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Array3DDescriptor { width: usize, height: usize, depth: usize, format: u32, channels: u32, flags: u32 }

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SurfaceResourcePrefix { kind: u32, array: u64 }
const _: () = assert!(std::mem::offset_of!(SurfaceResourcePrefix, array)
    == std::mem::offset_of!(crate::cuda::CUDA_RESOURCE_DESC, res));

/// CU_MEMORYTYPE: host 1, device 2, array 3, unified 4.
fn direction(source: u32, destination: u32) -> Counter {
    let gpu = |kind: u32| kind == 2 || kind == 3;
    if source == 1 && gpu(destination) { Counter::HostToDevice }
    else if gpu(source) && destination == 1 { Counter::DeviceToHost }
    else if gpu(source) && gpu(destination) { Counter::DeviceToDevice }
    else { Counter::UnknownCopy }
}

/// Array allocation size; CUDA treats a zero height or depth as 1 here.
fn array_bytes(width: usize, height: usize, depth: usize, format: u32, channels: u32) -> u64 {
    let element: u64 = match format {
        0x01 | 0x08 => 1,        // UNSIGNED_INT8, SIGNED_INT8
        0x02 | 0x09 | 0x10 => 2, // UNSIGNED_INT16, SIGNED_INT16, HALF
        0x03 | 0x0a | 0x20 => 4, // UNSIGNED_INT32, SIGNED_INT32, FLOAT
        _ => return 0,           // Other formats are not counted.
    };
    (width as u64).saturating_mul(height.max(1) as u64).saturating_mul(depth.max(1) as u64)
        .saturating_mul(u64::from(channels)).saturating_mul(element)
}
/// Copy extents are exact: a zero height or depth copies nothing.
fn copy_bytes(extents: &[usize]) -> u64 {
    extents.iter().fold(1u64, |total, &extent| total.saturating_mul(extent as u64))
}

fn value(raw: u64, narrow: bool) -> u64 { if narrow { raw & 0xffff_ffff } else { raw } }
/// Copies caller memory without dereferencing it: an unreadable or partly
/// readable address yields None instead of a fault.
unsafe fn read<T: Copy + Default>(address: u64) -> Option<T> {
    if address == 0 { return None; }
    let mut result = T::default();
    let length = std::mem::size_of::<T>();
    let local = IoVec { base: (&mut result as *mut T).cast(), length };
    let remote = IoVec { base: address as usize as *mut c_void, length };
    let complete = process_vm_readv(getpid(), &local, 1, &remote, 1, 0) == length as isize;
    if !complete { add(Counter::ReadFailures, 1); }
    complete.then_some(result)
}
unsafe fn output(address: u64, narrow: bool) -> u64 {
    if narrow { read::<u32>(address).map_or(0, u64::from) } else { read::<u64>(address).unwrap_or(0) }
}

/// State carried from `before` to `after` for one forwarded call.
pub enum Pending {
    Nothing,
    /// Retired before forwarding, so that a reuse of the address by another
    /// thread after the native free cannot be erased. Final either way.
    Freed,
    /// Descriptor read before forwarding; counted only on success.
    Copy { counter: Counter, bytes: u64, array_dst: Option<u64> },
    UnreadableCopy,
    Surface(Option<u64>),
    /// Array size read before forwarding: the returned handle may overlap
    /// the caller's descriptor.
    Array { bytes: u64 },
}

/// Prepare one PE64 call. The caller checked `enabled()`.
pub unsafe fn before(call: &Call) -> Pending {
    let Some(&op) = table().get(&call.function) else { return Pending::Nothing };
    let a = &call.args;
    match op {
        Op::Free { kind, narrow } => { take(kind, value(a[0], narrow)); Pending::Freed }
        Op::Copy2D => read::<Memcpy2D>(a[0]).map_or(Pending::UnreadableCopy, |c| Pending::Copy {
            counter: direction(c.src_type, c.dst_type), bytes: copy_bytes(&[c.width, c.height]),
            array_dst: (c.dst_type == 3).then_some(c.dst_array as u64) }),
        Op::Copy3D => read::<Memcpy3D>(a[0]).map_or(Pending::UnreadableCopy, |c| Pending::Copy {
            counter: direction(c.src_type, c.dst_type), bytes: copy_bytes(&[c.width, c.height, c.depth]),
            array_dst: (c.dst_type == 3).then_some(c.dst_array as u64) }),
        Op::SurfaceDescriptor if array_audit::write_audit_enabled() =>
            Pending::Surface(read::<SurfaceResourcePrefix>(a[1]).filter(|desc| desc.kind == 0).map(|desc| desc.array)),
        Op::Array { three } => Pending::Array { bytes: if three {
            read::<Array3DDescriptor>(a[1]).map_or(0, |d| array_bytes(d.width, d.height, d.depth, d.format, d.channels))
        } else {
            read::<ArrayDescriptor>(a[1]).map_or(0, |d| array_bytes(d.width, d.height, 0, d.format, d.channels))
        } },
        _ => Pending::Nothing,
    }
}

/// Finish one PE64 call. `success` means the call and CUDA both succeeded.
pub unsafe fn after(call: &Call, pending: Pending, success: bool) {
    match pending {
        Pending::Freed => return,
        Pending::Copy { counter, bytes, array_dst } => {
            if success {
                add(counter, bytes);
                if let Some(array) = array_dst.filter(|_| bytes != 0) {
                    array_audit::observe_array_access(array, ArrayAccess::Write);
                }
            }
            return;
        }
        Pending::UnreadableCopy => {
            if success && array_audit::write_audit_enabled() { array_audit::opaque_array_access(); }
            return;
        }
        Pending::Surface(array) => {
            if success {
                if let Some(array) = array {
                    array_audit::observe_array_access(array, ArrayAccess::Surface);
                } else { array_audit::opaque_array_access(); }
            }
            return;
        }
        Pending::Array { bytes } => { if success { track(Kind::Array, output(call.args[0], false), bytes); } return; }
        Pending::Nothing => {}
    }
    if !success { return; }
    let Some(&op) = table().get(&call.function) else { return };
    let a = &call.args;
    match op {
        Op::Launch => add(Counter::Kernels, 1),
        Op::MultiDeviceLaunch => add(Counter::Kernels, value(a[1], true)),
        Op::Map => add(Counter::MappedResources, value(a[0], true)),
        Op::Copy { counter, bytes, narrow } => add(counter, value(a[bytes as usize], narrow)),
        Op::ArrayCopy { counter, bytes, narrow } => {
            let len = value(a[bytes as usize], narrow);
            add(counter, len);
            if len != 0 { array_audit::observe_array_access(a[0], ArrayAccess::Write); }
        }
        Op::SurfaceRef => array_audit::observe_array_access(a[1], ArrayAccess::Surface),
        Op::ArrayAlias => array_audit::observe_array_access(a[1], ArrayAccess::Alias),
        Op::OpaqueArrayAccess if array_audit::write_audit_enabled() => array_audit::opaque_array_access(),
        Op::DeviceAlloc { narrow } => track(Kind::Device, output(a[0], narrow), value(a[1], narrow)),
        Op::PitchAlloc { narrow } => {
            let pitch = output(a[1], narrow);
            track(Kind::Device, output(a[0], narrow), pitch.saturating_mul(value(a[3], narrow)));
        }
        Op::HostAlloc { narrow } => track(Kind::HostAllocation, output(a[0], false), value(a[1], narrow)),
        Op::HostRegister => track(Kind::HostRegistration, a[0], a[1]),
        // Frees, descriptor copies and arrays were handled through `before`.
        Op::Free { .. } | Op::Copy2D | Op::Copy3D | Op::Array { .. } | Op::SurfaceDescriptor
        | Op::OpaqueArrayAccess => {}
    }
}

/// Record one PE32 operation, under the WoW64 state lock. Totals count only
/// successful operations. PE32 device memory is a range of the bridge's
/// per-context pool, so after any operation that can change ranges (also a
/// failed one) `pool_bytes` re-reads the live total. The caller checked
/// `enabled()`.
pub fn record_wow64(op: u32, a: &[u32; 16], success: bool, pool_bytes: impl FnOnce() -> u64) {
    use crate::wow64_protocol::{C32_ALLOC, C32_CTX_DESTROY, C32_CTX_DETACH, C32_DTOD, C32_DTOD_ASYNC, C32_DTOH,
        C32_DTOH_ASYNC, C32_FREE, C32_HOST_REGISTER, C32_HOST_UNREGISTER, C32_HTOD, C32_HTOD_ASYNC, C32_LAUNCH,
        C32_LEGACY_LAUNCH, C32_MODULE_LOAD, C32_MODULE_LOAD_EX, C32_MODULE_UNLOAD};
    if matches!(op, C32_ALLOC | C32_FREE | C32_MODULE_LOAD | C32_MODULE_LOAD_EX | C32_MODULE_UNLOAD
                    | C32_CTX_DETACH | C32_CTX_DESTROY) {
        set(Counter::Pe32DeviceBytes, pool_bytes());
    }
    if !success { return; }
    match op {
        C32_LAUNCH | C32_LEGACY_LAUNCH => add(Counter::Kernels, 1),
        C32_HTOD | C32_HTOD_ASYNC => add(Counter::HostToDevice, a[2].into()),
        C32_DTOH | C32_DTOH_ASYNC => add(Counter::DeviceToHost, a[2].into()),
        C32_DTOD | C32_DTOD_ASYNC => add(Counter::DeviceToDevice, a[2].into()),
        C32_HOST_REGISTER => track(Kind::HostRegistration, a[0].into(), a[1].into()),
        C32_HOST_UNREGISTER => { take(Kind::HostRegistration, a[0].into()); }
        _ => {}
    }
}

/// Shared D3D10/D3D11 resources mapped and image bytes copied on the GPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Interop {
    pub maps: u64,
    pub bytes: u64,
}

impl Interop {
    pub fn add(&mut self, other: Self) {
        self.maps += other.maps;
        self.bytes += other.bytes;
    }
}

/// Call only after Vulkan accepted the commands that do this work.
pub fn record_interop(interop: Interop) {
    if !enabled() { return; }
    add(Counter::MappedResources, interop.maps);
    add(Counter::InteropBytes, interop.bytes);
}

/// A resource hand-off whose readiness marker was missed or invalid.
pub fn record_marker_miss() {
    if enabled() { add(Counter::MarkerMisses, 1); }
}

/// A resource hand-off whose return failed.
pub fn record_return_failure() {
    if enabled() { add(Counter::ReturnFailures, 1); }
}

#[cfg(test)] #[path = "../tests/stats.rs"] mod tests;
