// SPDX-License-Identifier: MIT OR Apache-2.0
//! Diagnostic-only bounded recorder. The lane creates the file before launch.
use std::{
    ffi::c_void,
    fs::{File, OpenOptions},
    mem::size_of,
    sync::{Once, atomic::{AtomicPtr, AtomicU64, Ordering}},
};

const REGION_BYTES: usize = 16 * 1024 * 1024;
const TRACE_BYTES: u64 = 4 * REGION_BYTES as u64;
const MAGIC: u64 = 0x3145434152544a4b;
#[cfg(windows)]
const REGION: u64 = 0;
#[cfg(unix)]
const REGION: u64 = 1;

#[repr(C)]
struct Header {
    magic: AtomicU64,
    region: u64,
    pid: u64,
    frequency: u64,
    claimed: AtomicU64,
    dropped: AtomicU64,
    origin: u64,
    capture: AtomicU64,
}

#[repr(C)]
struct Record {
    commit: AtomicU64,
    kind: u64,
    tid: u64,
    object: u64,
    begin: u64,
    end: u64,
    arg0: u64,
    arg1: u64,
}

const _: () = {
    assert!(size_of::<Header>() == 64);
    assert!(size_of::<Record>() == 64);
};
const CAPACITY: u64 = ((REGION_BYTES - size_of::<Header>()) / size_of::<Record>()) as u64;
static OUTPUT: AtomicPtr<Header> = AtomicPtr::new(std::ptr::null_mut());
static CONTROL: AtomicPtr<Header> = AtomicPtr::new(std::ptr::null_mut());

pub fn initialize() {
    static START: Once = Once::new();
    START.call_once(|| {
        #[cfg(unix)]
        let key = "ZLUDA_WINE_JOINT_TRACE";
        #[cfg(windows)]
        let key = "ZLUDA_WINE_JOINT_TRACE_PE";
        let Some(path) = std::env::var_os(key) else { return };
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        configure(&mut options);
        let Ok(file) = options.open(path) else { return };
        let Ok(stat) = file.metadata() else { return };
        if !stat.is_file() || stat.len() != TRACE_BYTES { return; }
        let freq = frequency();
        if freq == 0 { return; }
        let header = unsafe { map(&file, REGION).cast::<Header>() };
        let control = if REGION == 0 { header } else { unsafe { map(&file, 0).cast::<Header>() } };
        if header.is_null() || control.is_null() { return; }
        unsafe {
            let magic = &*std::ptr::addr_of!((*header).magic);
            if magic.compare_exchange(0, u64::MAX, Ordering::AcqRel, Ordering::Relaxed).is_err() {
                return;
            }
            std::ptr::addr_of_mut!((*header).region).write(REGION);
            std::ptr::addr_of_mut!((*header).pid).write(std::process::id().into());
            std::ptr::addr_of_mut!((*header).frequency).write(freq);
            std::ptr::addr_of_mut!((*header).origin).write(clock());
            magic.store(MAGIC, Ordering::Release);
        }
        CONTROL.store(control, Ordering::Release);
        OUTPUT.store(header, Ordering::Release);
    });
}

pub fn enabled() -> bool {
    !OUTPUT.load(Ordering::Relaxed).is_null()
}

pub fn now() -> u64 {
    let control = CONTROL.load(Ordering::Acquire);
    if !control.is_null() && unsafe { (*control).capture.load(Ordering::Relaxed) } == 1 {
        clock()
    } else {
        0
    }
}

pub fn emit(kind: u64, object: u64, begin: u64, end: u64, arg0: u64, arg1: u64) {
    if begin == 0 { return; }
    let Some(header) = (unsafe { OUTPUT.load(Ordering::Acquire).as_ref() }) else { return };
    let index = header.claimed.fetch_add(1, Ordering::Relaxed);
    if index >= CAPACITY {
        header.dropped.fetch_add(1, Ordering::Relaxed);
        return;
    }
    unsafe {
        let row = (std::ptr::from_ref(header).add(1) as *mut Record).add(index as usize);
        std::ptr::addr_of_mut!((*row).kind).write(kind);
        std::ptr::addr_of_mut!((*row).tid).write(tid());
        std::ptr::addr_of_mut!((*row).object).write(object);
        std::ptr::addr_of_mut!((*row).begin).write(begin);
        std::ptr::addr_of_mut!((*row).end).write(end);
        std::ptr::addr_of_mut!((*row).arg0).write(arg0);
        std::ptr::addr_of_mut!((*row).arg1).write(arg1);
        (*row).commit.store(index + 1, Ordering::Release);
    }
}

#[cfg(unix)]
fn configure(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(0x20000); // O_NOFOLLOW
}
#[cfg(windows)]
fn configure(options: &mut OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt;
    options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
}

#[cfg(unix)]
unsafe fn map(file: &File, region: u64) -> *mut c_void {
    use std::os::fd::AsRawFd;
    let address = mmap(std::ptr::null_mut(), REGION_BYTES, 3, 1,
        file.as_raw_fd(), (region * REGION_BYTES as u64) as i64);
    if address as usize == usize::MAX { std::ptr::null_mut() } else { address }
}
#[cfg(windows)]
unsafe fn map(file: &File, region: u64) -> *mut c_void {
    use std::os::windows::io::AsRawHandle;
    let handle = CreateFileMappingW(file.as_raw_handle(), std::ptr::null_mut(),
        4, 0, 0, std::ptr::null());
    if handle.is_null() { return std::ptr::null_mut(); }
    let address = MapViewOfFile(handle, 2, 0, (region * REGION_BYTES as u64) as u32, REGION_BYTES);
    CloseHandle(handle);
    address
}

#[cfg(unix)]
fn frequency() -> u64 { 1_000_000_000 }
#[cfg(unix)]
fn clock() -> u64 {
    let mut value = [0i64; 2];
    if unsafe { clock_gettime(1, value.as_mut_ptr()) } != 0 { return 0; }
    value[0] as u64 * frequency() + value[1] as u64
}
#[cfg(unix)]
fn tid() -> u64 {
    thread_local! { static TID: u64 = unsafe { gettid() } as u64; }
    TID.with(|id| *id)
}
#[cfg(unix)]
extern "C" {
    fn mmap(address: *mut c_void, length: usize, protection: i32, flags: i32, fd: i32,
        offset: i64) -> *mut c_void;
    fn clock_gettime(clock: i32, value: *mut i64) -> i32;
    fn gettid() -> i32;
}

#[cfg(windows)]
fn frequency() -> u64 {
    let mut value = 0i64;
    unsafe { QueryPerformanceFrequency(&mut value); }
    value as u64
}
#[cfg(windows)]
fn clock() -> u64 {
    let mut value = 0i64;
    unsafe { QueryPerformanceCounter(&mut value); }
    value as u64
}
#[cfg(windows)]
fn tid() -> u64 { unsafe { crate::pe_platform::GetCurrentThreadId() }.into() }
#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn QueryPerformanceCounter(value: *mut i64) -> i32;
    fn QueryPerformanceFrequency(value: *mut i64) -> i32;
    fn CreateFileMappingW(file: *mut c_void, attributes: *mut c_void, protection: u32,
        maximum_high: u32, maximum_low: u32, name: *const u16) -> *mut c_void;
    fn MapViewOfFile(mapping: *mut c_void, access: u32, offset_high: u32,
        offset_low: u32, bytes: usize) -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
}
