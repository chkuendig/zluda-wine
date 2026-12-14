// SPDX-License-Identifier: MIT OR Apache-2.0
//! PE32 D3D10 pointer exchange through the shared graphics relay.
use crate::{d3d10_copy::{self,Layout},pe_sync::Mutex,wow64_pe::{call,now_us,trace_open,trace_text,traced},wow64_protocol::*};
use std::ffi::c_void;
type Answer<T=()> = Result<T,i32>;
const UNKNOWN:i32=999;
const ALREADY_MAPPED:i32=208;
const NOT_MAPPED:i32=211;
extern "system" {fn GetCurrentThreadId()->u32;fn GetTickCount64()->u64;fn Sleep(ms:u32);
    fn GetStdHandle(which:u32)->*mut c_void;
    fn WriteFile(file:*mut c_void,data:*const c_void,bytes:u32,written:*mut u32,overlapped:*mut c_void)->i32;}

pub(super) mod com {
    use super::*;
    #[derive(PartialEq,Eq)] #[repr(C)] pub struct Guid {pub a:u32,pub b:u16,pub c:u16,pub d:[u8;8]}
    pub const IDENTITY:Guid=Guid{a:0,b:0,c:0,d:[0xc0,0,0,0,0,0,0,0x46]};
    pub const DEVICE:Guid=Guid{a:0xdb6f6ddb,b:0xac77,c:0x4e88,d:[0x82,0x53,0x81,0x9d,0xf9,0xbb,0xf1,0x40]};
    pub const TEXTURE:Guid=Guid{a:0x6f15aaf2,b:0xd208,c:0x4e89,d:[0x9a,0xb4,0x48,0x95,0x35,0xd3,0x4f,0x9c]};
    pub const BUFFER:Guid=Guid{a:0x48570b85,b:0xd1ee,c:0x4fcd,d:[0xa2,0x50,0xeb,0x35,0x07,0x22,0xb0,0x37]};
    pub const VK_SURFACE: Guid = Guid { a:0x5546cf8c,b:0x77e7,c:0x4341,d:[0xb0,0x5d,0x8d,0x4d,0x50,0x00,0xe7,0x7d] };
    pub const VK_DEVICE1: Guid = Guid { a:0xe2ef5fa5,b:0xdc21,c:0x4af7,d:[0x90,0xc4,0xf6,0x7e,0xf6,0xa0,0x93,0x24] };
    pub const MULTITHREAD:Guid=Guid{a:0x9b7e4e00,b:0x342c,c:0x4106,d:[0xa1,0x9f,0x4f,0x27,0x04,0xf6,0x89,0xf0]};
    #[derive(Default)] #[repr(C)] pub struct Texture {pub width:u32,pub height:u32,pub mips:u32,pub arrays:u32,pub format:u32,pub samples:u32,pub quality:u32,pub usage:u32,pub bind:u32,pub cpu:u32,pub misc:u32}
    #[derive(Default)] #[repr(C)] pub struct Buffer {pub bytes:u32,pub usage:u32,pub bind:u32,pub cpu:u32,pub misc:u32,pub stride:u32}
    #[repr(C)] pub struct Mapped {pub data:*mut u8,pub row:u32,pub depth:u32}
    impl Default for Mapped {fn default()->Self {Self{data:std::ptr::null_mut(),row:0,depth:0}}}
    unsafe fn slot(object:usize,index:usize)->*const c_void {(*(*(object as *const *const usize)).add(index)) as *const c_void}
    macro_rules! invoke {($o:expr,$s:expr,($($t:ty),*)->$r:ty,$($a:expr),*)=>{{
        let f:unsafe extern "system" fn(usize,$($t),*)->$r=std::mem::transmute(slot($o,$s));f($o,$($a),*)
    }};}
    pub unsafe fn query(object:usize,iid:&Guid)->Answer<Owned> {
        if object==0{return Err(INVALID);}let mut out=0;
        let hr=invoke!(object,0,(*const Guid,*mut usize)->i32,iid,&mut out);
        if hr<0||out==0{Err(UNSUPPORTED)}else{Ok(Owned(out))}
    }
    pub struct Owned(pub usize);
    impl Drop for Owned {fn drop(&mut self){if self.0!=0{unsafe{invoke!(self.0,2,()->u32,);}}}}
    pub unsafe fn device(object:usize)->Answer<Owned>{let mut out=0;invoke!(object,3,(*mut usize)->(),&mut out);if out==0{Err(UNKNOWN)}else{Ok(Owned(out))}}
    pub unsafe fn texture_desc(object:usize)->Texture{let mut d=Texture::default();invoke!(object,10,(*mut Texture)->(),&mut d);d}
    pub unsafe fn buffer_desc(object:usize)->Buffer{let mut d=Buffer::default();invoke!(object,10,(*mut Buffer)->(),&mut d);d}
    pub unsafe fn flags(device:usize)->u32{invoke!(device,38,()->u32,)}
    pub unsafe fn immediate(device:usize)->Answer<Owned>{let mut out=0;invoke!(device,40,(*mut usize)->(),&mut out);if out==0{Err(UNKNOWN)}else{Ok(Owned(out))}}
    pub unsafe fn staging(device:usize,source:usize,texture:bool)->Answer<Owned>{
        let mut out=0;
        let hr=if texture {let mut d=texture_desc(source);d.usage=3;d.bind=0;d.cpu=0x30000;d.misc=0;
            invoke!(device,5,(*const Texture,*const c_void,*mut usize)->i32,&d,std::ptr::null(),&mut out)
        }else{let mut d=buffer_desc(source);d.usage=3;d.bind=0;d.cpu=0x30000;d.misc=0;
            invoke!(device,3,(*const Buffer,*const c_void,*mut usize)->i32,&d,std::ptr::null(),&mut out)};
        if hr<0||out==0{Err(UNKNOWN)}else{Ok(Owned(out))}
    }
    pub unsafe fn ready(device:usize)->Answer<Owned>{let desc=[0u32;2];let mut out=0;
        let hr=invoke!(device,24,(*const u32,*mut usize)->i32,desc.as_ptr(),&mut out);
        if hr<0||out==0{Err(UNKNOWN)}else{Ok(Owned(out))}}
    pub unsafe fn protect(object:usize)->Answer{invoke!(object,5,(i32)->i32,1);if invoke!(object,6,()->i32,)==0{Err(UNSUPPORTED)}else{Ok(())}}
    pub unsafe fn enter(object:usize){if object!=0{invoke!(object,3,()->(),);}}
    pub unsafe fn leave(object:usize){if object!=0{invoke!(object,4,()->(),);}}
    pub unsafe fn copy(context:usize,dst:usize,src:usize){invoke!(context,47,(usize,usize)->(),dst,src)}
    pub unsafe fn map(context:usize,resource:usize,input:bool,out:&mut Mapped)->i32{invoke!(context,14,(usize,u32,u32,u32,*mut Mapped)->i32,resource,0,if input{1}else{2},0x100000,out)}
    pub unsafe fn unmap(context:usize,resource:usize){invoke!(context,15,(usize,u32)->(),resource,0)}
    pub unsafe fn end(context:usize,query:usize){invoke!(context,28,(usize)->(),query)}
    pub unsafe fn flush(context:usize){invoke!(context,111,()->(),)}
    pub unsafe fn data(context:usize,query:usize)->i32{invoke!(context,29,(usize,*mut c_void,u32,u32)->i32,query,std::ptr::null_mut(),0,1)}
    pub unsafe fn vk_device(surface: usize) -> Answer<Owned> {
        let mut device = 0;
        let hr = invoke!(surface,3,(*mut usize)->i32,&mut device);
        if hr != 0 || device == 0 { return Err(UNSUPPORTED); }
        let device = Owned(device);
        query(device.0, &VK_DEVICE1)
    }

    pub unsafe fn vk_handles(device: usize) -> Answer<[u32; 6]> {
        let (mut instance, mut physical, mut logical, mut queue) = (0u32, 0u32, 0u32, 0u32);
        let (mut index, mut family) = (u32::MAX, u32::MAX);
        invoke!(device,3,(*mut u32,*mut u32,*mut u32)->(),&mut instance,&mut physical,&mut logical);
        invoke!(device,9,(*mut u32,*mut u32,*mut u32)->(),&mut queue,&mut index,&mut family);
        let handles = [instance, physical, logical, queue, family, index];
        if handles[..4].contains(&0) || family == u32::MAX || index == u32::MAX { return Err(UNSUPPORTED); }
        Ok(handles)
    }

    pub unsafe fn vk_image(surface: usize, layout: Layout) -> Answer<VkRelayImage> {
        // VkImageCreateInfo on PE32 has seventeen 32-bit words, including
        // the two nullable pointers. VkImage itself is a 64-bit handle.
        let mut info = [0u32; 17];
        info[0] = 14; // VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO
        let (mut handle, mut vk_layout) = (0u64, 0u32);
        let hr = invoke!(surface,4,(*mut u64,*mut u32,*mut u32)->i32,&mut handle,&mut vk_layout,info.as_mut_ptr());
        if hr != 0 || handle == 0 || vk_layout == 0 || info[3] != 1 || // VK_IMAGE_TYPE_2D
            (info[5], info[6], info[7]) != (layout.width, layout.height, 1) ||
            info[8..=10] != [1, 1, 1] || info[12] & 3 != 3 || info[13] != 0
        { return Err(UNSUPPORTED); }
        Ok(VkRelayImage { handle:[handle as u32,(handle >> 32) as u32],
            layout:vk_layout,format:info[4],width:layout.width,height:layout.height })
    }

    pub unsafe fn vk_handoff_layout(device: usize, surface: usize, layout: u32) {
        let color_subresource = [1u32, 0, 1, 0, 1];
        // A distinct, defined hint tells DXVK to normalize its tracked
        // subresource. Shared images also end the flush in this layout.
        let old_hint = if layout == 1 { 6 } else { 1 }; // TRANSFER_SRC_OPTIMAL or GENERAL
        invoke!(device,5,(usize,*const u32,u32,u32)->(),surface,
            color_subresource.as_ptr(),old_hint,layout);
    }

    pub unsafe fn vk_submit(device: usize, submit: impl FnOnce() -> Answer) -> Answer {
        invoke!(device,6,()->(),); // Flush and synchronize DXVK's command thread.
        invoke!(device,7,()->(),);
        let result = submit();
        invoke!(device,8,()->(),);
        result
    }

    const _:()={assert!(std::mem::size_of::<Guid>()==16);assert!(std::mem::size_of::<Texture>()==44);
        assert!(std::mem::size_of::<Buffer>()==24);assert!(std::mem::size_of::<Mapped>()==12);};
}
struct Binding {ctx:u32,device:com::Owned,thread:u32}
struct SharedStage {
    epoch: u32,
    checked_epoch: u32,
    output_epoch: u32,
    output_index: u32,
    output_offset: u32,
    native: NativeVkStage,
    return_token: u32,
}
struct NativeVkStage {
    device: com::Owned,
    surfaces: [com::Owned; 2],
    layouts: [u32; 2],
    separate_output: bool,
}
struct Resource {identity:com::Owned,source:com::Owned,staging:com::Owned,context:com::Owned,
    multithread:com::Owned,ready:com::Owned,ctx:u32,layout:Layout,allocation:u32,device:u32,index:u32,
    host:Vec<u8>,flags:u32,mapped:bool,poisoned:bool,
    shared: Option<SharedStage>, active: bool}
struct Registry {owner:u32,bindings:Vec<Binding>,resources:Vec<Box<Resource>>}
static REGISTRY:Mutex<Registry>=Mutex::new(Registry{owner:0,bindings:Vec::new(),resources:Vec::new()});
// ZLUDA_WINE_GRAPHICS_RELAY_TIMING=1 appends one line per relay leg to the ZLUDA_WINE_CALL_LOG file (stderr when
// no call log is open), keeping the call-trace prefix `<us> <tid:x> <name>` with decimal microseconds.
// Tools reading that file must skip rows named d3d10_timing, whose fields are not `r=`/`dt=` call fields:
// `<us> <tid> d3d10_timing op=<map|unmap|sync|register> [i=<index>] ph=<phase>
// dt=<us> b=<bytes> p=<pitch> [f=<flags>] [w=.. h=.. tex=..] [batch=<id>
// [n=<call>]] [polls=<Sleep(1) count> sleep_us=<us> spin_polls=<count> yield_polls=<count> yield_us=<us>]`. Map phases: copy_in gpu_wait stage_map row_copy h2d; unmap
// phases: d2h stage_map row_copy publish publish_wait (legs skipped by
// READONLY/WRITE_DISCARD flags are absent). batch identifies each Map/Unmap
// API call, including its sync and all resources. It is not a frame counter.
// n numbers a resource's map/unmap call; i is the registration index reported by
// op=register together with the layout (w/h/tex).
mod timing {
    use super::*;
    use std::sync::atomic::{AtomicU32,AtomicUsize,Ordering::Relaxed};
    static CALLS:AtomicU32=AtomicU32::new(0);
    static BATCHES:AtomicU32=AtomicU32::new(0);
    static NEXT:AtomicU32=AtomicU32::new(0);
    static STDERR:AtomicUsize=AtomicUsize::new(0);
    static LOST:AtomicU32=AtomicU32::new(0);
    #[derive(Clone,Copy)] pub(super) struct Leg{pub on:bool,pub index:u32,pub unmap:bool,pub batch:u32,pub call:u32,
        pub bytes:u32,pub pitch:u32,pub flags:u32}
    impl Leg {
        pub(super) fn phase(self,phase:&str,start:u64){self.phase_with_polls(phase,start,None);}
        pub(super) fn phase_with_polls(self,phase:&str,start:u64,polls:Option<PollStats>){if self.on{
            let dt=now_us().saturating_sub(start);
            let mut fields=format!(
                "i={} ph={phase} dt={dt} b={} p={} f={} batch={} n={}",
                self.index,self.bytes,self.pitch,self.flags,self.batch,self.call);
            if let Some(polls)=polls{
                fields.push_str(&format!(" polls={} sleep_us={} spin_polls={} yield_polls={} yield_us={}",
                    polls.count,polls.sleep_us,polls.spin_polls,polls.yield_polls,polls.yield_us));
            }
            line(start,if self.unmap{"unmap"}else{"map"},&fields);
        }}
    }
    pub(super) fn next_index()->u32{NEXT.fetch_add(1,Relaxed)+1}
    pub(super) fn call()->u32{CALLS.fetch_add(1,Relaxed)}
    pub(super) fn batch()->u32{BATCHES.fetch_add(1,Relaxed)+1}
    pub(super) fn sync(batch:u32,start:u64){
        line(start,"sync",&format!("ph=ctx_sync dt={} batch={batch}",now_us().saturating_sub(start)));}
    pub(super) fn registered(index:u32,layout:&Layout,start:u64){
        line(start,"register",&format!("i={index} ph=register dt={} b={} p={} w={} h={} tex={}",
            now_us().saturating_sub(start),layout.bytes,layout.pitch,layout.width,layout.height,
            if layout.texture{1}else{0}));}
    fn line(start:u64,op:&str,fields:&str){unsafe{
        let text=format!("{start} {:x} d3d10_timing op={op} {fields}\n",GetCurrentThreadId());
        // Same file and QPC clock as the call log (ZLUDA_WINE_CALL_LOG), so every leg is ordered against
        // the cuLaunchGridAsync and Map/Unmap rows. If the log is open but the write fails or is short, the
        // line falls back to stderr and LOST counts it; the next successful write reports `op=lost n=<count>`
        // so a gap is visible in the log. With no call log open the line goes to stderr only.
        if trace_open(){
            if trace_text(text.as_bytes()){
                let lost=LOST.swap(0,Relaxed);
                if lost>0{let note=format!("{start} {:x} d3d10_timing op=lost n={lost}\n",GetCurrentThreadId());
                    if !trace_text(note.as_bytes()){LOST.fetch_add(lost,Relaxed);}}
                return;
            }
            LOST.fetch_add(1,Relaxed);
        }
        let handle=match STDERR.load(Relaxed){0=>{let handle=GetStdHandle(-12i32 as u32);
            STDERR.store(if handle.is_null()||handle as isize==-1{usize::MAX}else{handle as usize},Relaxed);STDERR.load(Relaxed)}h=>h};
        if handle!=usize::MAX{
            let mut written=0;
            WriteFile(handle as *mut c_void,text.as_ptr().cast(),text.len() as u32,&mut written,std::ptr::null_mut());
        }}}
}
const SPIN_POLLS: u32 = 8;
const YIELD_POLLS: u32 = 16;
const QUERY_FAST_WAIT_US: u64 = 1_000;

#[derive(Clone,Copy,Default)]
struct PollStats {
    spin_polls: u32,
    yield_polls: u32,
    count: u32,
    sleep_us: u64,
    yield_us: u64,
}

impl PollStats {
    fn spin(&mut self) {
        self.spin_polls += 1;
        std::hint::spin_loop();
    }

    unsafe fn pending(&mut self, timing: bool) {
        if self.spin_polls < SPIN_POLLS {
            self.spin();
            return;
        }
        self.pause(self.yield_polls < YIELD_POLLS, timing);
    }

    unsafe fn pause(&mut self, should_yield: bool, timing: bool) {
        // The caller drops the D3D multithread guard before retrying.
        let delay = if should_yield { 0 } else { 1 };
        if should_yield {
            self.yield_polls += 1;
        }
        let start = if timing { now_us() } else { 0 };
        Sleep(delay);
        if timing {
            let elapsed = now_us().saturating_sub(start);
            if should_yield {
                self.yield_us += elapsed;
            } else {
                self.count += 1;
                self.sleep_us += elapsed;
            }
        }
    }
}
unsafe fn timed<T>(t:timing::Leg,phase:&str,body:impl FnOnce()->Answer<T>)->Answer<T>{
    let start=now_us();let result=body();t.phase(phase,start);result}
struct Lease;
impl Lease {
    unsafe fn acquire()->Answer<Self>{let thread=GetCurrentThreadId();let start=GetTickCount64();loop{
        {let mut s=REGISTRY.lock();if s.owner==0{s.owner=thread;return Ok(Self);}if s.owner==thread{return Err(800);}}
        if GetTickCount64().wrapping_sub(start)>=30000{return Err(UNKNOWN);}Sleep(1);
    }}
}
impl Drop for Lease {fn drop(&mut self){REGISTRY.lock().owner=0;}}
unsafe fn cuda(op:u32,args:&[u32])->Answer{match call(op,args){0=>Ok(()),n=>Err(n)}}
unsafe fn current()->Answer<u32>{let mut ctx=0u32;cuda(C32_CTX_CURRENT,&[pointer(&mut ctx)])?;if ctx==0{Err(INVALID_CONTEXT)}else{Ok(ctx)}}
fn binding(ctx:u32)->Answer<(usize,u32)>{let s=REGISTRY.lock();let b=s.bindings.iter().find(|b|b.ctx==ctx).ok_or(INVALID_CONTEXT)?;
    if b.thread!=0&&b.thread!=unsafe{GetCurrentThreadId()}{return Err(UNSUPPORTED);}Ok((b.device.0,b.thread))}
unsafe fn find(resource:usize,ctx:u32)->Answer<*mut Resource>{binding(ctx)?;let identity=com::query(resource,&com::IDENTITY)?;
    let s=REGISTRY.lock();let r=s.resources.iter().find(|r|r.identity.0==identity.0).ok_or(INVALID_HANDLE)?;
    if r.ctx!=ctx{return Err(INVALID_CONTEXT);}Ok((&**r as *const Resource).cast_mut())}
unsafe fn guarded<T>(r:&Resource,f:impl FnOnce()->T)->T{
    struct Exit(usize);impl Drop for Exit{fn drop(&mut self){unsafe{com::leave(self.0);}}}
    com::enter(r.multithread.0);let _exit=Exit(r.multithread.0);f()
}
unsafe fn wait(r:&Resource,t:timing::Leg)->Answer{
    wait_for_query(r, t, None)
}
unsafe fn wait_for_query(r:&Resource,t:timing::Leg, receipt: Option<OracleStep>)->Answer{
    let start=now_us();let mut polls=PollStats::default();let result=drain(r,t.on,&mut polls,receipt);
    t.phase_with_polls(if t.unmap{"publish_wait"}else{"gpu_wait"},start,Some(polls));result}
unsafe fn drain(r:&Resource,on:bool,polls:&mut PollStats, receipt: Option<OracleStep>)->Answer {
    let query_start = guarded(r, || {
        let start = now_us();
        com::end(r.context.0,r.ready.0);
        com::flush(r.context.0);
        start
    });
    let start = GetTickCount64();
    let mut fast = query_start != 0;
    loop {
        let hr = guarded(r, || com::data(r.context.0,r.ready.0));
        if hr == 0 {
            if let Some(step) = receipt { step.record(hr, 0); }
            return Ok(());
        }
        let elapsed_ms = GetTickCount64().wrapping_sub(start);
        if hr != 1 || elapsed_ms >= 30000 {
            if let Some(step) = receipt { step.record(hr, u32::from(hr == 1)); }
            return Err(UNKNOWN);
        }
        // Use the coarse clock as a backstop if QPC stalls. Once the budget
        // expires, each pending poll uses Sleep(1) until the query completes.
        fast = fast && elapsed_ms < 2
            && now_us().checked_sub(query_start).is_some_and(|us| us < QUERY_FAST_WAIT_US);
        if fast && polls.spin_polls / SPIN_POLLS <= polls.yield_polls {
            polls.spin();
        } else {
            polls.pause(fast, on);
        }
    }
}
unsafe fn stage_rows(r:&mut Resource,input:bool,t:timing::Leg)->Answer{
    stage_rows_recorded(r,input,t,None)
}
unsafe fn stage_rows_recorded(r:&mut Resource,input:bool,t:timing::Leg, oracle_epoch:Option<u32>)->Answer{
    let mut mapped=com::Mapped::default();let start=GetTickCount64();let map_start=now_us();let mut polls=PollStats::default();
    let resource = r.index;
    let record = |name, status, detail| {
        if let Some(epoch) = oracle_epoch { OracleStep { resource, epoch, name }.record(status,detail); }
    };
    loop{let hr=guarded(r,||com::map(r.context.0,r.staging.0,input,&mut mapped));
        if hr as u32!=0x887a000a{
            record("d3d10_relay_output_map", hr, u32::from(input));
            if hr<0{return Err(UNKNOWN);}break;
        }
        if GetTickCount64().wrapping_sub(start)>=30000{
            record("d3d10_relay_output_map_timeout", hr, u32::from(input));
            return Err(UNKNOWN);
        }polls.pending(t.on);
    }
    t.phase_with_polls("stage_map",map_start,Some(polls));
    let copy_start=now_us();
    let copy=r.layout.copy(mapped.data,mapped.row as usize,&mut r.host,input);
    record("d3d10_relay_output_row_copy", copy.as_ref().err().copied().unwrap_or(0), u32::from(input));
    t.phase("row_copy",copy_start);
    guarded(r,||com::unmap(r.context.0,r.staging.0));
    // D3D Unmap has no return value. This receipt means it was issued.
    record("d3d10_relay_output_unmap_issued", 0, u32::from(input));
    copy
}
unsafe fn transfer(r:&mut Resource,input:bool,t:timing::Leg)->Answer{
    stage_rows(r, input, t)?;
    if input{timed(t,"h2d",||cuda(C32_HTOD,&[r.device,pointer(r.host.as_ptr()),r.layout.bytes]))}else{Ok(())}
}
unsafe fn register(resource:usize,flags:u32)->Answer{
    if resource==0{return Err(INVALID);}if flags!=0{return Err(if flags==1{UNSUPPORTED}else{INVALID});}
    let on=crate::interop::timing();let start=now_us();
    let _lease=Lease::acquire()?;let ctx=current()?;let (expected,single_thread)=binding(ctx)?;
    let identity=com::query(resource,&com::IDENTITY)?;
    if REGISTRY.lock().resources.iter().any(|r|r.identity.0==identity.0){return Err(INVALID_HANDLE);}
    let (source,texture)=match com::query(resource,&com::TEXTURE){Ok(r)=>(r,true),Err(_)=>(com::query(resource,&com::BUFFER)?,false)};
    let device=com::device(source.0)?;let device_identity=com::query(device.0,&com::IDENTITY)?;
    if device_identity.0!=expected{return Err(INVALID_CONTEXT);}
    let mut alignment=256u32;let mut pitch_alignment=256u32;
    if texture{let mut ordinal=0;cuda(C32_CTX_DEVICE,&[pointer(&mut ordinal)])?;
        cuda(C32_DEVICE_ATTR,&[pointer(&mut alignment),14,ordinal])?;
        cuda(C32_DEVICE_ATTR,&[pointer(&mut pitch_alignment),51,ordinal])?;
        if !alignment.is_power_of_two()||!pitch_alignment.is_power_of_two(){return Err(UNSUPPORTED);}}
    let layout=if texture{let d=com::texture_desc(source.0);
        if d.mips!=1||d.arrays!=1||d.samples!=1{return Err(UNSUPPORTED);}
        Layout::texture(d.width,d.height,d.format,pitch_alignment.max(256))?
    }else{Layout::buffer(com::buffer_desc(source.0).bytes)?};
    let multithread=if single_thread!=0{com::Owned(0)}else{let m=com::query(device.0,&com::MULTITHREAD)?;com::protect(m.0)?;m};
    let context=com::immediate(device.0)?;let staging=com::staging(device.0,source.0,texture)?;let ready=com::ready(device.0)?;
    let mut host=Vec::new();host.try_reserve_exact(layout.bytes as usize).map_err(|_|OOM)?;host.resize(layout.bytes as usize,0);
    REGISTRY.lock().resources.try_reserve(1).map_err(|_|OOM)?;
    let bytes=layout.bytes.checked_add(alignment-1).ok_or(INVALID)?;let mut allocation=0;
    cuda(C32_ALLOC,&[pointer(&mut allocation),bytes,4])?;
    let device=d3d10_copy::align(allocation,alignment)?;
    let index=timing::next_index();
    let r=Resource{identity,source,staging,context,multithread,ready,ctx,layout,allocation,device,index,host,
        flags:0,mapped:false,poisoned:false,shared:None,active:false};
    REGISTRY.lock().resources.push(Box::new(r));
    if on{timing::registered(index,&layout,start);}
    Ok(())
}
fn paired_texture_layout(layout: Layout) -> bool {
    layout.texture && (layout.width, layout.height, layout.row, layout.pitch, layout.bytes)
        == (640, 400, 2560, 2560, 1024000)
}

fn shared_read_write(r: &Resource) -> bool {
    r.flags == 0 && r.layout.texture &&
        matches!((r.layout.width, r.layout.height, r.layout.row, r.layout.pitch, r.layout.bytes),
            (512, 512, 8192, 8192, 4194304) | (256, 256, 4096, 4096, 1048576))
}

fn paired_texture_output(input: &Resource) -> Answer<*const Resource> {
    let output = if shared_read_write(input) {
        std::ptr::from_ref(input)
    } else {
        let registry = REGISTRY.lock();
        let mut matching = registry.resources.iter().filter(|r| r.index!=input.index && r.ctx==input.ctx &&
            r.mapped && !r.poisoned && r.flags==0 && r.layout.texture && r.layout.width==640 &&
            r.layout.height==400 && r.layout.pitch==2560 && r.layout.bytes==1024000);
        let output = matching.next().ok_or(UNSUPPORTED)?;
        if matching.next().is_some() { return Err(UNSUPPORTED); }
        &**output as *const Resource
    };
    Ok(output)
}

unsafe fn prepare_native_vk(input: &mut Resource, read_write: bool) -> Answer {
    let output = paired_texture_output(input)?;
    let source = com::query((*output).source.0, &com::TEXTURE)?;
    let surfaces = [com::query(input.source.0, &com::VK_SURFACE)?, com::query(source.0, &com::VK_SURFACE)?];
    let device = com::vk_device(surfaces[0].0)?;
    let other = com::vk_device(surfaces[1].0)?;
    let client = com::vk_handles(device.0)?;
    if com::vk_handles(other.0)? != client || (input.index == (*output).index) != read_write {
        return Err(UNSUPPORTED);
    }
    let request = guarded(input, || -> Answer<VkPairRequest> {
        Ok(VkPairRequest { client, images: [
            com::vk_image(surfaces[0].0, input.layout)?,
            com::vk_image(surfaces[1].0, (*output).layout)?,
        ], bytes:input.layout.bytes, output_offset:(*output).device })
    })?;
    let mut pci = 0;
    cuda(C32_NATIVE_VK_PAIR, &[input.device, NATIVE_VK_PREPARE, pointer(&request), pointer(&mut pci)])?;
    if trace_open() {
        let incoming = com::texture_desc(input.source.0);
        let outgoing = com::texture_desc(source.0);
        let _ = trace_text(format!(
            "{} {:x} d3d10_native_surface i={} output={} input_misc={:#x} output_misc={:#x} input_layout={} output_layout={}\n",
            now_us(), GetCurrentThreadId(), input.index, (*output).index, incoming.misc,
            outgoing.misc, request.images[0].layout, request.images[1].layout,
        ).as_bytes());
    }
    traced("d3d10_relay_output_import", &[input.index, (*output).index, pci, input.layout.bytes], || 0);
    input.shared = Some(SharedStage {
        epoch: 0, checked_epoch: 0, output_epoch: 0, output_index: (*output).index,
        output_offset: (*output).device, return_token: 0,
        native: NativeVkStage { device, surfaces, layouts: request.images.map(|image| image.layout),
            separate_output: !read_write },
    });
    Ok(())
}

fn marker_resource(r: &Resource) -> bool {
    (r.flags == 1 || shared_read_write(r)) && r.shared.is_some()
}

unsafe fn map_shared_input(r: &mut Resource) -> Answer {
    let stage = r.shared.as_ref().ok_or(UNKNOWN)?;
    let epoch = stage.epoch.checked_add(1).ok_or(UNKNOWN)?;
    guarded(r, || {
        // Retain a same-generation legacy input for the correctness oracle.
        // It is mapped only after the existing return fence.
        if graphics_oracle() { com::copy(r.context.0, r.staging.0, r.source.0); }
        let native = &stage.native;
        com::vk_handoff_layout(native.device.0, native.surfaces[0].0, native.layouts[0]);
        if epoch == 1 && native.separate_output {
            com::vk_handoff_layout(native.device.0, native.surfaces[1].0, native.layouts[1]);
        }
        com::vk_submit(native.device.0, || cuda(C32_NATIVE_VK_PAIR,
            &[r.device, NATIVE_VK_RELEASE, epoch]))
    })?;
    let status = traced("d3d10_relay_arm", &[r.index, epoch],
        || call(C32_GRAPHICS_ARM, &[r.device, epoch]));
    if status != 0 { return Err(status); }
    r.shared.as_mut().ok_or(UNKNOWN)?.epoch = epoch;
    r.active = true;
    Ok(())
}

unsafe fn compare_shared_input(r: &mut Resource) -> Answer {
    let stage = r.shared.as_ref().ok_or(UNKNOWN)?;
    let epoch = stage.epoch;
    if stage.checked_epoch == epoch { return Ok(()); }
    stage_rows(r, true, timing::Leg { on: false, index: r.index, unmap: true,
        batch: 0, call: 0, bytes: r.layout.bytes, pitch: r.layout.pitch, flags: r.flags })?;
    let args = [r.device, pointer(r.host.as_ptr())];
    let status = traced("d3d10_relay_input_equal", &[r.index, epoch, r.layout.bytes],
        || call(C32_GRAPHICS_COMPARE, &args));
    if status != 0 { return Err(status); }
    r.shared.as_mut().ok_or(UNKNOWN)?.checked_epoch = epoch;
    Ok(())
}

unsafe fn finish_shared_input(r: &mut Resource) -> Answer {
    if !r.active { return Ok(()); }
    let stage = r.shared.as_ref().ok_or(UNKNOWN)?;
    let epoch = stage.epoch;
    let mut used = 0;
    static RETURN_TOKEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    use std::sync::atomic::Ordering::Relaxed;
    let token = RETURN_TOKEN.fetch_update(Relaxed, Relaxed, |value| value.checked_add(1)).map_err(|_| UNKNOWN)?;
    cuda(C32_GRAPHICS_RETURN, &[r.device, pointer(&mut used), epoch, stage.output_offset, token])?;
    if let Err(error) = cuda(C32_NATIVE_VK_PAIR, &[r.device, NATIVE_VK_POST, epoch, token]) {
        let _ = call(C32_GRAPHICS_WAIT_RETURN, &[token]);
        return Err(error);
    }
    traced("d3d10_relay_return", &[r.index, epoch, used, token], || 0);
    r.shared.as_mut().ok_or(UNKNOWN)?.return_token = token;
    r.active = false;
    Ok(())
}

#[derive(Clone, Copy)]
struct OracleStep { resource:u32, epoch:u32, name:&'static str }

impl OracleStep {
    unsafe fn record(self, status:i32, detail:u32) {
        traced(self.name, &[self.resource, self.epoch, detail], || status);
    }
}

fn paired_input(ctx: u32, output: u32) -> Option<*mut Resource> {
    REGISTRY.lock().resources.iter().find(|input| input.ctx == ctx &&
        input.shared.as_ref().is_some_and(|stage| stage.output_index == output))
        .map(|input| (&**input as *const Resource).cast_mut())
}

unsafe fn publish_shared_output(r: &mut Resource, t: timing::Leg) -> Answer<bool> {
    if r.flags != 0 || !(paired_texture_layout(r.layout) || shared_read_write(r)) {
        return Ok(false);
    }
    let Some(input_ptr) = paired_input(r.ctx, r.index) else { return Ok(false); };
    let same = std::ptr::eq(input_ptr, r);
    let input = if same { &*r } else { &*input_ptr };
    let stage = input.shared.as_ref().ok_or(UNKNOWN)?;
    let epoch = stage.epoch;
    if epoch == 0 { return Ok(false); } // Initial legacy Map/Unmap.
    let oracle = graphics_oracle();
    let index = r.index;
    let step = |name| OracleStep { resource:index, epoch, name };
    if input.active || stage.output_epoch >= epoch || oracle && stage.checked_epoch != epoch {
        step("d3d10_relay_output_precondition").record(UNKNOWN, stage.checked_epoch);
        return Err(UNKNOWN);
    }
    let origin = input.device;
    let token = stage.return_token;
    let native = &stage.native;
    let (device, surface, layout) = (native.device.0, native.surfaces[1].0, native.layouts[1]);
    if oracle {
        cuda(C32_NATIVE_VK_PAIR, &[origin, NATIVE_VK_CHECK, epoch, token])?;
        let status = traced("d3d10_relay_output_dtoh", &[r.index,epoch,r.layout.bytes],
            || call(C32_DTOH, &[pointer(r.host.as_mut_ptr()),r.device,r.layout.bytes]));
        if status != 0 { return Err(status); }
    }
    guarded(r, || {
        com::vk_handoff_layout(device, surface, layout);
        com::vk_submit(device, || cuda(C32_NATIVE_VK_PAIR, &[origin, NATIVE_VK_ACQUIRE, epoch]))
    })?;
    step("d3d10_relay_output_copy_to_texture_issued").record(0, r.layout.bytes);
    if oracle {
        let mut expected = Vec::new();
        expected.try_reserve_exact(r.host.len()).map_err(|_| OOM)?;
        expected.extend_from_slice(&r.host);
        guarded(r, || com::copy(r.context.0, r.staging.0, r.source.0));
        wait_for_query(r, t, Some(step("d3d10_relay_output_query_readback")))?;
        stage_rows_recorded(r, true, t, Some(epoch))?;
        let status = if r.host == expected { 0 } else { UNKNOWN };
        traced("d3d10_relay_output_equal", &[r.index, epoch, r.layout.bytes], || status);
        if status != 0 { return Err(status); }
    }
    let input = if same { r } else { &mut *input_ptr };
    input.shared.as_mut().ok_or(UNKNOWN)?.output_epoch = epoch;
    Ok(true)
}

unsafe fn batch(count:u32,resources:*mut *mut c_void,unmap:bool)->Answer{
    if count==0{return Ok(());}if count>32||resources.is_null()||
        resources as usize as u64+count as u64*4>1u64<<32{return Err(INVALID);}
    let _lease=Lease::acquire()?;let ctx=current()?;let mut found=Vec::with_capacity(count as usize);
    for i in 0..count as usize{let r=find(std::ptr::read_unaligned(resources.add(i)) as usize,ctx)?;
        if found.contains(&r){return Err(INVALID_HANDLE);}let rref=&*r;
        if rref.poisoned{return Err(UNKNOWN);}if rref.mapped!=unmap{return Err(if unmap{NOT_MAPPED}else{ALREADY_MAPPED});}found.push(r);}
    let on=crate::interop::timing();let batch=if on{timing::batch()}else{0};
    let companions = found.iter().map(|&resource| paired_input(ctx, (*resource).index)).collect::<Vec<_>>();
    let owns_shared_resources = found.iter().zip(&companions).all(|(&resource, companion)| {
        let input = &*companion.unwrap_or(resource);
        marker_resource(input) && input.shared.as_ref().is_some_and(|stage| !unmap || stage.epoch != 0)
    });
    let skip_sync = owns_shared_resources && (!unmap || !graphics_oracle());
    let mut active = Vec::new();
    if unmap && graphics_oracle() {
        for (&resource, companion) in found.iter().zip(&companions) {
            let input = companion.unwrap_or(resource);
            if (*input).active && marker_resource(&*input) && !active.contains(&input) {
                active.push(input);
            }
        }
    }
    if !skip_sync && (unmap || found.iter().any(|&p| !marker_resource(&*p))) {
        let sync_start=now_us();
        if let Err(error) = cuda(C32_CTX_SYNC,&[]) {
            for &p in active.iter().chain(&found) { (*p).poisoned = true; }
            return Err(error);
        }
        if on{timing::sync(batch,sync_start);}
    }
    for &input in &active {
        if let Err(error) = compare_shared_input(&mut *input) {
            for &p in active.iter().chain(&found) { (*p).poisoned = true; }
            return Err(error);
        }
    }
    for (&p, companion) in found.iter().zip(companions){let r=&mut *p;
        let t=timing::Leg{on,index:r.index,unmap,batch,call:if on{timing::call()}else{0},
            bytes:r.layout.bytes,pitch:r.layout.pitch,flags:r.flags};
        let result=if unmap{
        if let Err(error) = finish_shared_input(r) {
            for &p in &found { (*p).poisoned = true; }
            return Err(error);
        }
        let checked_output = match publish_shared_output(r,t) {
            Ok(value) => value,
            Err(error) => { for &p in &found { (*p).poisoned=true; } return Err(error); }
        };
        if !checked_output && d3d10_copy::output(r.flags){timed(t,"d2h",||cuda(C32_DTOH,&[pointer(r.host.as_mut_ptr()),r.device,r.layout.bytes]))
            .and_then(|()|transfer(r,false,t))
            .and_then(|()|timed(t,"publish",||{guarded(r,||com::copy(r.context.0,r.source.0,r.staging.0));Ok(())}))
            .and_then(|()|wait(r,t))}else{Ok(())}
    }else if marker_resource(r) {
        map_shared_input(r)
    }else if companion.is_some() {
        Ok(()) // A separate companion is wholly overwritten by the compute dispatch.
    }else{
        if d3d10_copy::input(r.flags){let _=timed(t,"copy_in",||{guarded(r,||com::copy(r.context.0,r.staging.0,r.source.0));Ok(())});}
        wait(r,t).and_then(|()|if d3d10_copy::input(r.flags){transfer(r,true,t)}else{Ok(())})
            .and_then(|()| {
                let read_write = shared_read_write(r);
                if r.shared.is_none() && (read_write || r.flags == 1 && paired_texture_layout(r.layout)) {
                    prepare_native_vk(r, read_write)?;
                }
                Ok(())
            })
    };if let Err(e)=result{for &p in &found{(*p).poisoned=true;}return Err(e);}}
    for p in found{(*p).mapped=!unmap;}Ok(())
}
unsafe fn property(resource:usize,sub:u32,kind:u32,out:[*mut u32;3])->Answer{
    let _lease=Lease::acquire()?;let r=&*find(resource,current()?)?;
    if sub!=0{return Err(INVALID);}if r.poisoned{return Err(UNKNOWN);}
    if kind<2&&out[0].is_null(){return Err(INVALID);}
    if kind!=3&&!r.mapped{return Err(NOT_MAPPED);}
    let values=match kind{
        0 if !out[0].is_null()=>[r.device,0,0],
        1 if !out[0].is_null()=>[r.layout.bytes,0,0],
        2 if r.layout.texture=>[r.layout.pitch,r.layout.bytes,0],
        3 if r.layout.texture=>[r.layout.width,r.layout.height,0],
        _=>return Err(INVALID_HANDLE),
    };for (p,n) in out.into_iter().zip(values){if !p.is_null(){std::ptr::write_unaligned(p,n);}}Ok(())
}
unsafe fn set_flags(resource:usize,flags:u32)->Answer{
    let _lease=Lease::acquire()?;let r=&mut *find(resource,current()?)?;
    if flags>2{return Err(INVALID);}if r.mapped{return Err(ALREADY_MAPPED);}if r.poisoned{return Err(UNKNOWN);}r.flags=flags;Ok(())
}
unsafe fn unregister(resource:usize)->Answer{
    let _lease=Lease::acquire()?;let ctx=current()?;let r=find(resource,ctx)?;
    if (*r).mapped && !(*r).poisoned{return Err(ALREADY_MAPPED);}let on=crate::interop::timing();let start=now_us();
    cuda(C32_CTX_SYNC,&[])?;
    if on{timing::sync(timing::batch(),start);}
    if (*r).shared.is_some() {
        cuda(C32_GRAPHICS_CLOSE, &[(*r).device])?;
        (*r).shared = None;
    }
    cuda(C32_FREE,&[(*r).allocation])?;
    let removed={let mut s=REGISTRY.lock();let i=s.resources.iter().position(|p|std::ptr::eq(&**p,r)).ok_or(INVALID_HANDLE)?;s.resources.swap_remove(i)};
    drop(removed);Ok(())
}
pub(super) unsafe fn destroyed(ctx:u32){let Ok(_lease)=Lease::acquire()else{return;};
    let (resources,bindings)={let mut s=REGISTRY.lock();let mut r=Vec::new();let mut b=Vec::new();
        let mut i=0;while i<s.resources.len(){if s.resources[i].ctx==ctx{r.push(s.resources.swap_remove(i));}else{i+=1;}}
        let mut i=0;while i<s.bindings.len(){if s.bindings[i].ctx==ctx{b.push(s.bindings.swap_remove(i));}else{i+=1;}}(r,b)};
    drop(resources);drop(bindings);
}
#[no_mangle]
pub unsafe extern "system" fn cuD3D10CtxCreate(out:*mut *mut c_void,device:*mut i32,flags:u32,graphics:*mut c_void)->i32{
    traced("cuD3D10CtxCreate",&[pointer(out),pointer(device),flags,pointer(graphics)],||(||{
        if out.is_null()||device.is_null()||graphics.is_null(){return Err(INVALID);}
        let _lease=Lease::acquire()?;let d=com::query(graphics as usize,&com::DEVICE)?;
        let identity=com::query(d.0,&com::IDENTITY)?;let thread=if com::flags(d.0)&1!=0{GetCurrentThreadId()}else{0};
        REGISTRY.lock().bindings.try_reserve(1).map_err(|_|OOM)?;
        let mut ordinal=0;cuda(C32_DEVICE_GET,&[pointer(&mut ordinal),0])?;let mut ctx=0;
        cuda(C32_CTX_CREATE,&[pointer(&mut ctx),flags,ordinal])?;
        REGISTRY.lock().bindings.push(Binding{ctx,device:identity,thread});
        std::ptr::write_unaligned(out,ptr(ctx));std::ptr::write_unaligned(device,ordinal as i32);Ok(())
    })().err().unwrap_or(0))
}
macro_rules! entry {($name:ident($($arg:ident:$ty:ty),*)[$($word:expr),*]=>$body:expr)=>{
    #[no_mangle]pub unsafe extern "system" fn $name($($arg:$ty),*)->i32{traced(stringify!($name),&[$($word),*],||($body).err().unwrap_or(0))}
};}
entry!(cuD3D10RegisterResource(resource:*mut c_void,flags:u32)[pointer(resource),flags]=>register(resource as usize,flags));
entry!(cuD3D10UnregisterResource(resource:*mut c_void)[pointer(resource)]=>unregister(resource as usize));
entry!(cuD3D10MapResources(count:u32,resources:*mut *mut c_void)[count,pointer(resources)]=>batch(count,resources,false));
entry!(cuD3D10UnmapResources(count:u32,resources:*mut *mut c_void)[count,pointer(resources)]=>batch(count,resources,true));
entry!(cuD3D10ResourceSetMapFlags(resource:*mut c_void,flags:u32)[pointer(resource),flags]=>set_flags(resource as usize,flags));
entry!(cuD3D10ResourceGetMappedPointer(out:*mut u32,resource:*mut c_void,sub:u32)[pointer(out),pointer(resource),sub]=>property(resource as usize,sub,0,[out,std::ptr::null_mut(),std::ptr::null_mut()]));
entry!(cuD3D10ResourceGetMappedSize(out:*mut u32,resource:*mut c_void,sub:u32)[pointer(out),pointer(resource),sub]=>property(resource as usize,sub,1,[out,std::ptr::null_mut(),std::ptr::null_mut()]));
entry!(cuD3D10ResourceGetMappedPitch(pitch:*mut u32,slice:*mut u32,resource:*mut c_void,sub:u32)[pointer(pitch),pointer(slice),pointer(resource),sub]=>property(resource as usize,sub,2,[pitch,slice,std::ptr::null_mut()]));
entry!(cuD3D10ResourceGetSurfaceDimensions(width:*mut u32,height:*mut u32,depth:*mut u32,resource:*mut c_void,sub:u32)[pointer(width),pointer(height),pointer(depth),pointer(resource),sub]=>property(resource as usize,sub,3,[width,height,depth]));
