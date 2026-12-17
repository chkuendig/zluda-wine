// SPDX-License-Identifier: MIT OR Apache-2.0
//! Recording counters: real PE64 dispatch with a fake backend, in fresh child
//! processes so that the per-process ZLUDA_WINE_STATS choice is the real one.
use super::*;
use crate::cuda::{CUerror, CUresult};
use std::{process::Command, sync::atomic::{AtomicBool, AtomicUsize}};

static CALLS: AtomicUsize = AtomicUsize::new(0);
static LOOKUPS: AtomicUsize = AtomicUsize::new(0);
static FAIL: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn launch(_: usize, _: u32, _: u32, _: u32, _: u32, _: u32, _: u32, _: u32, _: usize,
                            _: *mut *mut c_void, _: *mut *mut c_void) -> CUresult {
    CALLS.fetch_add(1, Relaxed); Ok(())
}
unsafe extern "C" fn alloc(out: *mut u64, bytes: usize) -> CUresult {
    CALLS.fetch_add(1, Relaxed);
    if FAIL.load(Relaxed) { return Err(CUerror::INVALID_VALUE); }
    *out = 0x7000_0000 + bytes as u64; Ok(())
}
unsafe extern "C" fn free(_: u64) -> CUresult { CALLS.fetch_add(1, Relaxed); Ok(()) }
unsafe extern "C" fn host_to_device(_: u64, _: *const c_void, _: usize) -> CUresult { CALLS.fetch_add(1, Relaxed); Ok(()) }
unsafe extern "C" fn copy_2d(_: *const c_void) -> CUresult { CALLS.fetch_add(1, Relaxed); Ok(()) }
unsafe extern "C" fn map(_: u32, _: *mut c_void, _: *mut c_void) -> CUresult { CALLS.fetch_add(1, Relaxed); Ok(()) }
unsafe extern "C" fn array_create(out: *mut u64, _: *const c_void) -> CUresult {
    CALLS.fetch_add(1, Relaxed); *out = 0xa000; Ok(())
}
unsafe extern "C" fn array_destroy(_: u64) -> CUresult { CALLS.fetch_add(1, Relaxed); Ok(()) }

unsafe fn resolve(id: u64) -> usize {
    LOOKUPS.fetch_add(1, Relaxed);
    let functions: [(&str, usize); 9] = [
        ("cuLaunchKernel", launch as *const () as usize), ("cuMemAlloc_v2", alloc as *const () as usize),
        ("cuMemFree_v2", free as *const () as usize), ("cuMemcpyHtoD_v2", host_to_device as *const () as usize),
        ("cuMemcpy2D_v2", copy_2d as *const () as usize), ("cuMemcpy3D_v2", copy_2d as *const () as usize),
        ("cuGraphicsMapResources", map as *const () as usize),
        ("cuArrayCreate_v2", array_create as *const () as usize), ("cuArrayDestroy", array_destroy as *const () as usize),
    ];
    functions.iter().find(|(name, _)| unixlib::function_id(name) == id).map_or(0, |(_, f)| *f)
}

/// Exactly one backend lookup and one backend call per request, on or off.
unsafe fn request(name: &str, args: &[u64]) -> u32 {
    let (calls, lookups) = (CALLS.load(Relaxed), LOOKUPS.load(Relaxed));
    let mut call = Call::new(unixlib::function_id(name));
    call.args[..args.len()].copy_from_slice(args);
    assert_eq!(crate::unix_wrappers::dispatch((&mut call as *mut Call).cast()), 0);
    assert_eq!((CALLS.load(Relaxed) - calls, LOOKUPS.load(Relaxed) - lookups), (1, 1), "{name}");
    call.result
}

/// The same request sequence in both children.
unsafe fn workload() {
    crate::unix_thunks::with_symbols(resolve, || {
        for _ in 0..3 { assert_eq!(request("cuLaunchKernel", &[0x1000]), 0); }
        let mut device = 0u64;
        assert_eq!(request("cuMemAlloc_v2", &[&mut device as *mut u64 as u64, 4096]), 0);
        FAIL.store(true, Relaxed);
        let mut failed = 0u64;
        assert_ne!(request("cuMemAlloc_v2", &[&mut failed as *mut u64 as u64, 8192]), 0);
        FAIL.store(false, Relaxed);
        assert_eq!(request("cuMemcpyHtoD_v2", &[device, 0x5000, 1000]), 0);
        let copy = Memcpy2D { src_type: 1, dst_type: 2, width: 64, height: 4, ..Default::default() };
        assert_eq!(request("cuMemcpy2D_v2", &[&copy as *const Memcpy2D as u64]), 0);
        // A backend may report success without reading the descriptor; an
        // unreadable descriptor must neither fault nor count.
        let guard = mmap(std::ptr::null_mut(), 4096, 0, 0x22, -1, 0);
        assert!(guard as usize != usize::MAX);
        assert_eq!(request("cuMemcpy2D_v2", &[guard as u64]), 0);
        // A zero depth copies nothing.
        let flat = Memcpy3D { src_type: 1, dst_type: 2, width: 64, height: 2, depth: 0, ..Default::default() };
        assert_eq!(request("cuMemcpy3D_v2", &[&flat as *const Memcpy3D as u64]), 0);
        assert_eq!(request("cuGraphicsMapResources", &[3, 0x6000, 0]), 0);
        let descriptor = ArrayDescriptor { width: 16, height: 8, format: 0x20, channels: 4 };
        let mut array = 0u64;
        assert_eq!(request("cuArrayCreate_v2", &[&mut array as *mut u64 as u64, &descriptor as *const _ as u64]), 0);
        if enabled() { assert_eq!((value_of(Counter::DeviceBytes), value_of(Counter::ArrayBytes)), (4096, 2048)); }
        assert_eq!(request("cuArrayDestroy", &[array]), 0);
        assert_eq!(request("cuMemFree_v2", &[device]), 0);
    });
}

fn value_of(counter: Counter) -> u64 { block().map_or(0, |block| block.values[counter as usize].load(Relaxed)) }

fn memfds() -> Vec<std::path::PathBuf> {
    std::fs::read_dir("/proc/self/fd").unwrap().filter_map(|entry| entry.ok()).map(|entry| entry.path())
        .filter(|path| std::fs::read_link(path).is_ok_and(|target| target.to_string_lossy().starts_with("/memfd:zluda-wine-stats")))
        .collect()
}

fn child(name: &str, stats: Option<&str>) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", name, "--ignored", "--nocapture", "--test-threads=1"]).env_remove("ZLUDA_WINE_STATS");
    if let Some(value) = stats { command.env("ZLUDA_WINE_STATS", value); }
    let output = command.output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success() && text.contains("STATS CHILD PASS"), "{name} {stats:?}: {text}");
}

#[test]
fn counters_are_off_unless_set_to_one_and_never_add_backend_calls() {
    child("unix_stats::tests::stats_off_child", None);
    child("unix_stats::tests::stats_off_child", Some("0"));
    child("unix_stats::tests::stats_on_child", Some("1"));
}

#[test]
#[ignore]
fn stats_off_child() { unsafe {
    workload();
    record_wow64(crate::wow64_protocol::C32_LAUNCH, &[0; 16], true, || unreachable!());
    record_interop(Interop { maps: 1, bytes: 4096 });
    record_marker_miss();
    record_return_failure();
    assert!(!enabled());
    assert!(BLOCK.load(Acquire).is_null());
    assert!(memfds().is_empty());
    assert!(LIVE.lock().unwrap().is_none());
    println!("STATS CHILD PASS");
}}

#[test]
#[ignore]
fn stats_on_child() { unsafe {
    workload();
    assert!(enabled());
    use crate::wow64_protocol::{C32_ALLOC, C32_DTOH_ASYNC, C32_HOST_REGISTER, C32_HOST_UNREGISTER, C32_LEGACY_LAUNCH,
        C32_MODULE_UNLOAD};
    let mut a = [0u32; 16];
    record_wow64(C32_LEGACY_LAUNCH, &a, true, || unreachable!());
    record_wow64(C32_LEGACY_LAUNCH, &a, false, || unreachable!());
    a[2] = 300;
    record_wow64(C32_DTOH_ASYNC, &a, true, || unreachable!());
    record_wow64(C32_ALLOC, &a, true, || 512);
    // Range-changing operations refresh the pool total, also when they fail.
    record_wow64(C32_MODULE_UNLOAD, &a, false, || 128);
    a[0] = 0x2000; a[1] = 64;
    record_wow64(C32_HOST_REGISTER, &a, true, || unreachable!());
    assert_eq!(value_of(Counter::HostBytes), 64);
    record_wow64(C32_HOST_UNREGISTER, &a, true, || unreachable!());

    // Host allocations and registrations at one address have separate lifetimes.
    track(Kind::HostAllocation, 0x3000, 10);
    track(Kind::HostRegistration, 0x3000, 20);
    let free_host = Call::new(unixlib::function_id("cuMemFreeHost"));
    let mut host_call = free_host; host_call.args[0] = 0x3000;
    let pending = before(&host_call);
    after(&host_call, pending, true);
    assert_eq!(value_of(Counter::HostBytes), 20);
    assert_eq!(take(Kind::HostRegistration, 0x3000), Some(20));

    // A free that is recorded late cannot erase a reuse of its address.
    let mut free = Call::new(unixlib::function_id("cuMemFree_v2"));
    free.args[0] = 0x9000;
    track(Kind::Device, 0x9000, 100);
    let pending = before(&free);           // thread A, before its native free
    track(Kind::Device, 0x9000, 777);      // thread B reuses the address
    after(&free, pending, true);           // thread A records late
    assert_eq!(value_of(Counter::DeviceBytes), 777);
    // A free that reports an error is final too, and a reuse of the
    // address in between survives it.
    let pending = before(&free);
    assert_eq!(value_of(Counter::DeviceBytes), 0);
    track(Kind::Device, 0x9000, 55);
    after(&free, pending, false);
    assert_eq!(value_of(Counter::DeviceBytes), 55);
    assert_eq!(take(Kind::Device, 0x9000), Some(55));

    // The array size comes from the descriptor before the call, even when
    // the returned handle overwrites the descriptor's storage.
    let mut overlapped = ArrayDescriptor { width: 16, height: 8, format: 0x20, channels: 4 };
    let handle = std::ptr::addr_of_mut!(overlapped.width).cast::<u64>() as u64;
    crate::unix_thunks::with_symbols(resolve, || {
        assert_eq!(request("cuArrayCreate_v2", &[handle, &overlapped as *const _ as u64]), 0);
    });
    assert_eq!(value_of(Counter::ArrayBytes), 2048);
    assert_eq!(take(Kind::Array, 0xa000), Some(2048));

    // Shared D3D10/D3D11 resources: an accepted batch with one map and its
    // image copies, then one marker miss and one failed return.
    record_interop(Interop { maps: 1, bytes: 3 * 1024 });
    record_marker_miss();
    record_return_failure();

    // Unreadable caller memory is reported, so that a reader can mark the
    // affected totals as partial.
    assert_eq!(value_of(Counter::ReadFailures), 1);

    let expected = [
        (Counter::Kernels, 4), (Counter::MappedResources, 4), (Counter::HostToDevice, 1000 + 256),
        (Counter::DeviceToHost, 300), (Counter::DeviceToDevice, 0), (Counter::UnknownCopy, 0),
        (Counter::DeviceBytes, 0), (Counter::HostBytes, 0), (Counter::ArrayBytes, 0), (Counter::Pe32DeviceBytes, 128),
        (Counter::ReadFailures, 1), (Counter::InteropBytes, 3072), (Counter::MarkerMisses, 1),
        (Counter::ReturnFailures, 1),
    ];
    // Read the block the way an outside reader does: through /proc.
    let files = memfds();
    assert_eq!(files.len(), 1);
    let bytes = std::fs::read(&files[0]).unwrap();
    assert_eq!(bytes.len(), 4096);
    let word = |offset: usize| u64::from_ne_bytes(bytes[offset..offset + 8].try_into().unwrap());
    assert_eq!(word(0), MAGIC);
    assert_eq!(word(8), u64::from(VERSION) | (u64::from(std::process::id()) << 32));
    assert_eq!(word(16) & 0xffff_ffff, BLOCK_COUNTERS as u64);
    for (counter, value) in expected { assert_eq!(word(24 + 8 * counter as usize), value, "{counter:?}"); }
    println!("STATS CHILD PASS");
}}

#[test]
fn copy_directions_and_array_sizes() {
    use Counter::*;
    assert_eq!([direction(1, 2), direction(1, 3), direction(2, 1), direction(3, 1)],
               [HostToDevice, HostToDevice, DeviceToHost, DeviceToHost]);
    assert_eq!([direction(2, 2), direction(2, 3), direction(3, 3)], [DeviceToDevice; 3]);
    assert_eq!([direction(1, 1), direction(4, 2), direction(2, 4), direction(0, 0)], [UnknownCopy; 4]);
    assert_eq!(array_bytes(16, 8, 0, 0x20, 4), 2048);
    assert_eq!(array_bytes(16, 0, 0, 0x10, 1), 32);
    assert_eq!(array_bytes(4, 4, 4, 0x01, 1), 64);
    assert_eq!(array_bytes(16, 8, 0, 0xb0, 1), 0);
    assert_eq!(array_bytes(usize::MAX, usize::MAX, 0, 0x20, 4), u64::MAX);
    assert_eq!([copy_bytes(&[64, 4]), copy_bytes(&[64, 2, 0]), copy_bytes(&[64, 0]), copy_bytes(&[8, 2, 3])], [256, 0, 0, 48]);
}

#[test]
fn every_table_name_is_a_forwarded_declaration() {
    // A name the bridge never forwards could never be counted.
    let forwarded = include_str!(concat!(env!("OUT_DIR"), "/unix_declarations.rs"));
    for name in ["cuLaunchKernel", "cuLaunchKernelEx", "cuMemAlloc_v2", "cuMemFree_v2", "cuMemcpyHtoD_v2",
                 "cuMemcpyDtoH_v2", "cuMemcpyDtoD_v2", "cuMemcpy2D_v2", "cuMemcpy3D_v2", "cuGraphicsMapResources",
                 "cuArrayCreate_v2", "cuArray3DCreate_v2", "cuArrayDestroy", "cuMemHostAlloc", "cuMemFreeHost",
                 "cuMemHostRegister_v2", "cuMemHostUnregister", "cuMemAllocPitch_v2"] {
        // quote! output separates tokens with spaces.
        assert!(forwarded.contains(&format!("fn {name} (")) || forwarded.contains(&format!("fn {name}(")), "{name}");
        assert!(table().contains_key(&unixlib::function_id(name)), "{name}");
    }
}

#[test]
fn abi_mirrors_match_the_generated_cuda_types() {
    use crate::cuda::*;
    use std::mem::{offset_of, size_of};
    assert_eq!(size_of::<Memcpy2D>(), size_of::<CUDA_MEMCPY2D>());
    assert_eq!(offset_of!(Memcpy2D, src_type), offset_of!(CUDA_MEMCPY2D, srcMemoryType));
    assert_eq!(offset_of!(Memcpy2D, dst_type), offset_of!(CUDA_MEMCPY2D, dstMemoryType));
    assert_eq!(offset_of!(Memcpy2D, width), offset_of!(CUDA_MEMCPY2D, WidthInBytes));
    assert_eq!(offset_of!(Memcpy2D, height), offset_of!(CUDA_MEMCPY2D, Height));
    assert_eq!(size_of::<Memcpy3D>(), size_of::<CUDA_MEMCPY3D>());
    assert_eq!(offset_of!(Memcpy3D, src_type), offset_of!(CUDA_MEMCPY3D, srcMemoryType));
    assert_eq!(offset_of!(Memcpy3D, dst_type), offset_of!(CUDA_MEMCPY3D, dstMemoryType));
    assert_eq!(offset_of!(Memcpy3D, width), offset_of!(CUDA_MEMCPY3D, WidthInBytes));
    assert_eq!(offset_of!(Memcpy3D, depth), offset_of!(CUDA_MEMCPY3D, Depth));
    assert_eq!(size_of::<ArrayDescriptor>(), size_of::<CUDA_ARRAY_DESCRIPTOR>());
    assert_eq!(offset_of!(ArrayDescriptor, format), offset_of!(CUDA_ARRAY_DESCRIPTOR, Format));
    assert_eq!(offset_of!(ArrayDescriptor, channels), offset_of!(CUDA_ARRAY_DESCRIPTOR, NumChannels));
    assert_eq!(size_of::<Array3DDescriptor>(), size_of::<CUDA_ARRAY3D_DESCRIPTOR>());
    assert_eq!(offset_of!(Array3DDescriptor, depth), offset_of!(CUDA_ARRAY3D_DESCRIPTOR, Depth));
    assert_eq!(offset_of!(Array3DDescriptor, channels), offset_of!(CUDA_ARRAY3D_DESCRIPTOR, NumChannels));
}
