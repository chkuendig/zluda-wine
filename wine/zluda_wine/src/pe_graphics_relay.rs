// SPDX-License-Identifier: MIT OR Apache-2.0
//! D3D11 texture arrays using the shared Vulkan/HIP graphics handoff.
use super::*;
use crate::{graphics_relay_protocol as relay, pe_wrappers::submit};
pub(super) use crate::wow64_protocol::graphics_oracle as oracle;

pub(super) struct Resource {
    interop: com::vk::Interop,
    layout: u32,
    id: u64,
}

unsafe fn call(operation: u64, id: u64, a: u64, b: u64) -> Result<unixlib::Call, CUerror> {
    let mut call = unixlib::Call::new(relay::CALL);
    call.args[..4].copy_from_slice(&[operation,id,a,b]);
    submit(&mut call)?;
    Ok(call)
}

impl Resource {
    pub(super) unsafe fn open(t: &super::Resource) -> Result<Self, CUerror> {
        let (interop, client, image) = protected(t, || com::vk::Interop::surface(t.texture,t.width,t.height))?;
        let request = relay::ArrayRequest {client,image,array:t.array as u64};
        let response = call(relay::PREPARE, unixlib::pack(&request as *const _), 0, 0)?;
        let id = response.args[1];
        if id == 0 { return Err(CUerror::UNKNOWN); }
        let resource = Self {interop,layout:image.layout,id};
        if let Err(error) = protected(t, || resource.interop.submit(resource.layout, || call(relay::SEED,id,0,0))) {
            let _ = resource.close();
            return Err(error);
        }
        Ok(resource)
    }

    pub(super) unsafe fn close(&self) -> CUresult {
        call(relay::CLOSE,self.id,0,0).map(|_| ())
    }
}

pub(super) unsafe fn registration_refused(t: &super::Resource, error: CUerror) {
    let _ = call(relay::REGISTER_REFUSED, u64::from(error.0.get()), u64::from(t.width), u64::from(t.height));
}

unsafe fn reference(t: &super::Resource) -> CUresult {
    protected(t,||com::flush(t.context));
    let mapped = stage(t,true)?;
    let row = t.width as usize * 16;
    for y in 0..t.height as usize {
        std::ptr::copy_nonoverlapping(mapped.data.add(y * mapped.row as usize),
            (t.pixels as *mut u8).add(y * row),row);
    }
    unstage(t);
    Ok(())
}

pub(super) unsafe fn transfer(t: &super::Resource, stream: CUstream, ptsz: bool, unmap: bool) -> CUresult {
    let resource = t.shared.as_ref().ok_or(CUerror::INVALID_HANDLE)?;
    let stream = match unixlib::pack(stream) {
        0 if ptsz => 2,
        0 | 1 => 0,
        stream => stream,
    };
    let oracle = oracle();
    let id = resource.id;
    if !unmap {
        if oracle { snapshot(t,true); }
        let result = protected(t, || resource.interop.submit(resource.layout, || call(relay::RELEASE,id,stream,0)))?;
        if result.args[2] == 0 { return Ok(()); }
        if oracle { reference(t)?; }
        call(relay::UPLOAD,id,stream,if oracle { t.pixels as u64 } else { 0 })?;
    } else {
        let publish = u64::from(t.flags != 1);
        let result = call(relay::RETURN,id,stream,publish)?;
        if result.args[4] == 0 { return Ok(()); }
        protected(t, || resource.interop.submit(resource.layout, || call(relay::ACQUIRE,id,publish,0)))?;
        if oracle && publish != 0 {
            snapshot(t,true);
            reference(t)?;
            call(relay::COMPARE_OUTPUT,id,t.pixels as u64,0)?;
        }
    }
    Ok(())
}
