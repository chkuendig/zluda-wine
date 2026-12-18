// SPDX-License-Identifier: MIT OR Apache-2.0
//! D3D11 COM types and vtable calls.
use std::ffi::c_void;
#[repr(C)] pub struct Guid {a:u32,b:u16,c:u16,d:[u8;8]}
pub const TEXTURE:Guid=Guid{a:0x6f15aaf2,b:0xd208,c:0x4e89,d:[0x9a,0xb4,0x48,0x95,0x35,0xd3,0x4f,0x9c]};
pub const UNKNOWN:Guid=Guid{a:0,b:0,c:0,d:[0xc0,0,0,0,0,0,0,0x46]};
pub const MULTITHREAD:Guid=Guid{a:0x9b7e4e00,b:0x342c,c:0x4106,d:[0xa1,0x9f,0x4f,0x27,0x04,0xf6,0x89,0xf0]};
#[derive(Default)] #[repr(C)] pub struct Description {pub width:u32,pub height:u32,pub mips:u32,pub arrays:u32,pub format:u32,pub samples:u32,pub quality:u32,pub usage:u32,pub bind:u32,pub cpu:u32,pub misc:u32}
#[repr(C)] pub struct Query {pub kind:u32,pub misc:u32}
#[repr(C)] pub struct Mapped {pub data:*mut u8,pub row:u32,pub depth:u32}
impl Default for Mapped {fn default()->Self {Self{data:std::ptr::null_mut(),row:0,depth:0}}}
unsafe fn slot(object:usize,index:usize)->*const c_void {let vtable=*(object as *const *const usize);*vtable.add(index) as *const c_void}
macro_rules! invoke {($object:expr,$slot:expr,($($ty:ty),*)->$ret:ty,$($arg:expr),*)=>{{let f:unsafe extern "win64" fn(*mut c_void,$($ty),*)->$ret=std::mem::transmute(slot($object,$slot));f($object as *mut c_void,$($arg),*)}};}
pub unsafe fn query(object:usize,iid:&Guid,out:*mut usize)->i32 {invoke!(object,0,(*const Guid,*mut usize)->i32,iid,out)}
pub unsafe fn release(object:usize){if object!=0{invoke!(object,2,()->u32,);}}
pub unsafe fn device(object:usize,out:*mut usize){invoke!(object,3,(*mut usize)->(),out)}
pub unsafe fn description(object:usize,out:*mut Description){invoke!(object,10,(*mut Description)->(),out)}
pub unsafe fn creation(object:usize)->u32 {invoke!(object,38,()->u32,)}
pub unsafe fn immediate(object:usize,out:*mut usize){invoke!(object,40,(*mut usize)->(),out)}
pub unsafe fn texture(object:usize,desc:&Description,out:*mut usize)->i32 {invoke!(object,5,(*const Description,*const c_void,*mut usize)->i32,desc,std::ptr::null(),out)}
pub unsafe fn create_query(object:usize,out:*mut usize)->i32 {let desc=Query{kind:0,misc:0};invoke!(object,24,(*const Query,*mut usize)->i32,&desc,out)}
pub unsafe fn protected(object:usize)->bool {invoke!(object,6,()->i32,)!=0}
pub unsafe fn protect(object:usize){invoke!(object,5,(i32)->i32,1);}
pub unsafe fn enter(object:usize){invoke!(object,3,()->(),)}
pub unsafe fn leave(object:usize){invoke!(object,4,()->(),)}
pub unsafe fn copy(object:usize,dst:usize,src:usize){invoke!(object,47,(*mut c_void,*mut c_void)->(),dst as *mut c_void,src as *mut c_void)}
pub unsafe fn map(object:usize,resource:usize,read:bool,out:*mut Mapped)->i32 {invoke!(object,14,(*mut c_void,u32,u32,u32,*mut Mapped)->i32,resource as *mut c_void,0,if read{1}else{2},0x100000,out)}
pub unsafe fn unmap(object:usize,resource:usize){invoke!(object,15,(*mut c_void,u32)->(),resource as *mut c_void,0)}
pub unsafe fn end(object:usize,query:usize){invoke!(object,28,(*mut c_void)->(),query as *mut c_void)}
pub unsafe fn flush(object:usize){invoke!(object,111,()->(),)}
pub unsafe fn data(object:usize,query:usize)->i32 {invoke!(object,29,(*mut c_void,*mut c_void,u32,u32)->i32,query as *mut c_void,std::ptr::null_mut(),0,1)}
const _:()={assert!(std::mem::size_of::<Description>()==44);assert!(std::mem::size_of::<Mapped>()==16);assert!(std::mem::size_of::<Guid>()==16);};

const _:()={
    assert!(std::mem::align_of::<Guid>()==4);
    assert!(std::mem::offset_of!(Guid,d)==8);
    assert!(std::mem::align_of::<Description>()==4);
    assert!(std::mem::offset_of!(Description,usage)==28);
    assert!(std::mem::size_of::<Query>()==8);
    assert!(std::mem::align_of::<Query>()==4);
    assert!(std::mem::align_of::<Mapped>()==8);
    assert!(std::mem::offset_of!(Mapped,row)==8);
    assert!(std::mem::offset_of!(Mapped,depth)==12);
};

#[cfg(windows)]
pub mod vk {
    use super::*;
    use crate::{cuda::CUerror, wow64_protocol::VkRelayImage};

    const SURFACE: Guid = Guid {a:0x5546cf8c,b:0x77e7,c:0x4341,d:[0xb0,0x5d,0x8d,0x4d,0x50,0x00,0xe7,0x7d]};
    const DEVICE1: Guid = Guid {a:0xe2ef5fa5,b:0xdc21,c:0x4af7,d:[0x90,0xc4,0xf6,0x7e,0xf6,0xa0,0x93,0x24]};

    const ORDERED_SUBMISSION: Guid = Guid {a:0x8bb9b0d2,b:0x7145,c:0x4c37,d:[0xb1,0xac,0x97,0xd5,0x43,0x2c,0xc4,0x23]};

    #[repr(C)]
    pub struct ExternalBatch {
        pub size: u32,
        pub version: u32,
        pub flags: u32,
        pub reserved: u32,
        pub payload: usize,
        pub submit: unsafe extern "system" fn(usize, u64) -> i32,
        pub retire: unsafe extern "system" fn(usize, i32),
    }

    const _: () = {
        assert!(std::mem::size_of::<ExternalBatch>() == 40);
        assert!(std::mem::offset_of!(ExternalBatch, payload) == 16);
        assert!(std::mem::offset_of!(ExternalBatch, retire) == 32);
    };

    #[repr(C)]
    #[derive(Default)]
    struct ImageInfo {
        kind: u32,
        next: usize,
        flags: u32,
        image_type: u32,
        format: u32,
        width: u32,
        height: u32,
        depth: u32,
        levels: u32,
        layers: u32,
        samples: u32,
        tiling: u32,
        usage: u32,
        sharing: u32,
        families: u32,
        family_indices: usize,
        initial_layout: u32,
    }

    const _: () = assert!(std::mem::size_of::<ImageInfo>() == 88);
    const _: () = assert!(std::mem::offset_of!(ImageInfo, usage) == 56);
    const _: () = assert!(std::mem::offset_of!(ImageInfo, family_indices) == 72);

    struct Owned(usize);

    impl Drop for Owned {
        fn drop(&mut self) {
            unsafe { release(self.0); }
        }
    }

    pub struct Interop {
        device: Owned,
        surface: Owned,
        ordered: Owned,
    }

    impl Interop {
        pub unsafe fn surface(texture: usize, width: u32, height: u32, ordered_opt_in: bool)
            -> Result<(Self, [u64; 6], VkRelayImage), CUerror>
        {
            let mut surface = Owned(0);
            if query(texture, &SURFACE, &mut surface.0) != 0 || surface.0 == 0 {
                return Err(CUerror::NOT_SUPPORTED);
            }
            let mut base = Owned(0);
            if invoke!(surface.0,3,(*mut usize)->i32,&mut base.0) != 0 || base.0 == 0 {
                return Err(CUerror::NOT_SUPPORTED);
            }
            let mut device = Owned(0);
            if query(base.0, &DEVICE1, &mut device.0) != 0 || device.0 == 0 {
                return Err(CUerror::NOT_SUPPORTED);
            }
            let (mut instance, mut physical, mut logical, mut queue) = (0u64, 0u64, 0u64, 0u64);
            let (mut index, mut family) = (u32::MAX, u32::MAX);
            invoke!(device.0,3,(*mut u64,*mut u64,*mut u64)->(),&mut instance,&mut physical,&mut logical);
            invoke!(device.0,9,(*mut u64,*mut u32,*mut u32)->(),&mut queue,&mut index,&mut family);
            if [instance, physical, logical, queue].contains(&0) || index == u32::MAX || family == u32::MAX {
                return Err(CUerror::NOT_SUPPORTED);
            }
            let mut info = ImageInfo {kind:14, ..ImageInfo::default()};
            let (mut handle, mut layout) = (0u64, 0u32);
            let hr = invoke!(surface.0,4,(*mut u64,*mut u32,*mut ImageInfo)->i32,&mut handle,&mut layout,&mut info);
            if hr != 0 || handle == 0 || layout == 0 || info.image_type != 1 || info.depth != 1 ||
                (info.width,info.height) != (width,height) || (info.levels,info.layers,info.samples) != (1,1,1)
                || info.usage & 3 != 3 || info.sharing != 0
            {
                return Err(CUerror::NOT_SUPPORTED);
            }
            let image = VkRelayImage {handle:[handle as u32, (handle >> 32) as u32],
                layout, format:info.format, width, height};
            let mut ordered = Owned(0);
            if ordered_opt_in && query(base.0, &ORDERED_SUBMISSION, &mut ordered.0) != 0 {
                ordered = Owned(0);
            }
            Ok((Self {device, surface, ordered}, [instance, physical, logical, queue, u64::from(family), u64::from(index)], image))
        }

        pub fn device_key(&self) -> usize { self.device.0 }

        pub unsafe fn prepare_layout(&self, layout: u32) {
            let color = [1u32, 0, 1, 0, 1];
            let hint = if layout == 1 { 6 } else { 1 };
            invoke!(self.device.0,5,(usize,*const u32,u32,u32)->(),self.surface.0,color.as_ptr(),hint,layout);
        }

        pub fn has_ordered_submission(&self) -> bool { self.ordered.0 != 0 }

        pub unsafe fn flush_producer(&self) {
            invoke!(self.device.0,6,()->(),);
        }

        pub unsafe fn enqueue(&self, batch: &ExternalBatch, depth: &mut u32) -> i32 {
            invoke!(self.ordered.0,11,(*const ExternalBatch,*mut u32)->i32,batch,depth)
        }

        pub unsafe fn submit_group<T>(&self, submit: impl FnOnce() -> T) -> T {
            self.flush_producer();
            self.with_queue_lock(submit)
        }

        pub unsafe fn with_queue_lock<T>(&self, submit: impl FnOnce() -> T) -> T {
            let device = self.device.0;
            invoke!(device,7,()->(),);
            let result = submit();
            invoke!(device,8,()->(),);
            result
        }

        pub unsafe fn submit<T>(&self, layout: u32, submit: impl FnOnce() -> T) -> T {
            self.prepare_layout(layout);
            self.submit_group(submit)
        }
    }
}
