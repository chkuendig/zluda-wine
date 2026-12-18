// Compile this harness with the unmodified production ordered_batch body.
// Only its Vulkan/COM/Unix-call boundaries are modeled here.
use std::cell::RefCell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CUerror { Unknown }
impl CUerror { const UNKNOWN: Self = Self::Unknown; }
type CUresult = Result<(), CUerror>;

mod relay {
    pub const CALL: u64 = 0;
    pub const ORDERED_BEGIN: u64 = 1;
    pub const ORDERED_ABORT: u64 = 2;
    pub const ORDERED_SEAL: u64 = 3;
    pub const ORDERED_ADMISSION: u64 = 4;
    pub const ORDERED_DECLINED: i32 = 5;
    pub const BUSY: i32 = 0x8007_00aa_u32 as i32;
    #[derive(PartialEq, Eq)]
    pub enum ExternalAdmission { Accepted, LockedFallback, Rejected }
    pub fn admission(status: i32) -> ExternalAdmission {
        match status {
            0 => ExternalAdmission::Accepted,
            BUSY => ExternalAdmission::LockedFallback,
            _ => ExternalAdmission::Rejected,
        }
    }
}

mod unixlib {
    pub struct Call { pub args: [u64; 8] }
    impl Call {
        pub fn new(_: u64) -> Self { Self { args: [0; 8] } }
    }
}

mod com {
    pub mod vk {
        #[derive(Clone, Copy)]
        #[repr(C)]
        pub struct ExternalBatch {
            pub size: u32, pub version: u32, pub flags: u32, pub reserved: u32,
            pub payload: usize, pub submit: unsafe extern "system" fn(usize, u64) -> i32,
            pub retire: unsafe extern "system" fn(usize, i32),
        }
    }
}
use com::vk::ExternalBatch;

#[derive(Default)]
struct State {
    next: usize,
    accepted: Option<ExternalBatch>,
    in_flight: Option<ExternalBatch>,
    events: Vec<(&'static str, usize)>,
    retirements: Vec<usize>,
    busy: usize,
    path_ack: usize,
    staged: bool,
    locked: bool,
    reject_next: bool,
}

thread_local! { static STATE: RefCell<State> = RefCell::new(State::default()); }

struct Resource { interop: Interop }
struct Interop;
impl Interop {
    fn flush_producer(&self) {
        STATE.with_borrow_mut(|s| s.events.push(("flush", 0)));
    }
    fn enqueue(&self, descriptor: &ExternalBatch, depth: &mut u32) -> i32 {
        assert_eq!((descriptor.version, descriptor.flags, descriptor.reserved), (2, 0, 0));
        STATE.with_borrow_mut(|s| {
            if s.reject_next { s.reject_next = false; return -1; }
            *depth = 1;
            if s.accepted.is_some() || s.in_flight.is_some() {
                s.events.push(("busy", descriptor.payload));
                return relay::BUSY;
            }
            s.accepted = Some(*descriptor);
            s.events.push(("accept", descriptor.payload));
            0
        })
    }
    unsafe fn with_queue_lock<T>(&self, operation: impl FnOnce() -> T) -> T {
        // The retained lock drains queued submissions, not finish.
        submit_fifo();
        STATE.with_borrow_mut(|s| {
            assert!(s.in_flight.is_some() && !s.locked);
            s.locked = true;
        });
        let result = operation();
        STATE.with_borrow_mut(|s| s.locked = false);
        result
    }
}

unsafe fn submit_fifo() {
    let pending = STATE.with_borrow_mut(|s| s.accepted.take());
    if let Some(entry) = pending {
        STATE.with_borrow_mut(|s| { assert!(s.in_flight.is_none()); s.in_flight = Some(entry); });
        assert_eq!((entry.submit)(entry.payload, 0), 0);
    }
}

unsafe fn finish() {
    submit_fifo();
    let entry = STATE.with_borrow_mut(|s| s.in_flight.take()).unwrap();
    (entry.retire)(entry.payload, 0);
}

fn ordered_stats() -> bool { false }
fn call(operation: u64, _: u64, _: u64, _: u64) -> Result<unixlib::Call, CUerror> {
    let mut result = unixlib::Call::new(0);
    STATE.with_borrow_mut(|s| {
        match operation {
            relay::ORDERED_BEGIN => {
                assert!(!s.staged);
                s.staged = true;
                s.next += 1;
            }
            relay::ORDERED_SEAL => {
                assert!(s.staged);
                s.staged = false;
                result.args[4] = s.next as u64;
                result.args[5] = s.next as u64;
            }
            relay::ORDERED_ABORT => s.staged = false,
            _ => panic!("unexpected Unix operation"),
        }
    });
    Ok(result)
}
fn stage() -> CUresult {
    STATE.with_borrow_mut(|s| {
        assert!(s.staged);
        s.events.push(("stage", s.next));
    });
    Ok(())
}
fn safety(depth: u32, result: i32, fallback: bool) {
    assert_eq!(fallback, result == relay::BUSY);
    if fallback {
        assert_eq!(depth, 1);
        STATE.with_borrow_mut(|s| s.busy += 1);
    }
}
fn submit(_: &mut unixlib::Call) -> CUresult { panic!("stats must stay off") }
fn record_path(active: bool) {
    assert!(active);
    STATE.with_borrow_mut(|s| s.path_ack += 1);
}
unsafe extern "system" fn execute(payload: usize, _: u64) -> i32 {
    STATE.with_borrow_mut(|s| {
        if s.locked {
            assert!(s.in_flight.is_some());
            s.events.push(("locked_submit", payload));
        } else {
            assert_eq!(s.in_flight.unwrap().payload, payload);
            s.events.push(("fifo_submit", payload));
        }
    });
    0
}
unsafe extern "system" fn retire(payload: usize, status: i32) {
    STATE.with_borrow_mut(|s| {
        assert!(!s.locked && !s.retirements.contains(&payload));
        if status == 0 { s.events.push(("retire", payload)); }
        else { assert_eq!(status, -4); s.events.push(("real_error", payload)); }
        s.retirements.push(payload);
    });
}

fn main() {
    let resource = Resource {interop: Interop};
    unsafe {
        assert_eq!(ordered_batch(&resource, 1, false, stage), Ok(()));
        assert_eq!(ordered_batch(&resource, 1, true, stage), Ok(()));
        finish();
        assert_eq!(ordered_batch(&resource, 1, false, stage), Ok(()));
        finish();
        STATE.with_borrow_mut(|s| s.reject_next = true);
        assert_eq!(ordered_batch(&resource, 1, true, stage), Err(CUerror::UNKNOWN));
    }
    STATE.with_borrow(|s| {
        assert_eq!(s.busy, 1);
        assert_eq!(s.path_ack, 2);
        assert_eq!(s.retirements, [2, 1, 3, 4]);
        assert_eq!(s.events, [
            ("flush",0), ("stage",1), ("accept",1),
            ("flush",0), ("stage",2), ("busy",2),
            ("fifo_submit",1), ("locked_submit",2), ("retire",2), ("retire",1),
            ("flush",0), ("stage",3), ("accept",3), ("fifo_submit",3), ("retire",3),
            ("flush",0), ("stage",4), ("real_error",4),
        ]);
    });
    println!("PASS cap=1: actual ordered_batch busy fallback, single stage/submit/retire, resume, real rejection");
}
