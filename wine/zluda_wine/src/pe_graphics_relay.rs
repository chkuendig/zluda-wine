// SPDX-License-Identifier: MIT OR Apache-2.0
//! D3D11 texture arrays using the shared Vulkan/HIP graphics handoff.
use super::*;
use crate::{graphics_relay_protocol as relay, pe_wrappers::submit};
pub(super) use crate::wow64_protocol::graphics_oracle as oracle;
#[path = "pe_async_release.rs"]
mod asynchronous;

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
        asynchronous::drain(false, false)?;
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

    pub(super) unsafe fn close(&self) -> Result<bool, CUerror> {
        asynchronous::drain(true, false)?;
        call(relay::CLOSE,self.id,0,0).map(|reply| reply.args[2] == 1)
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

pub(super) unsafe fn transfer_batch(resources: &[&super::Resource], stream: CUstream, ptsz: bool,
    unmap: bool) -> CUresult {
    let start = asynchronous::stats().then(std::time::Instant::now);
    let result = transfer(resources, stream, ptsz, unmap);
    asynchronous::sample(u64::from(unmap), start, 0);
    result
}

unsafe fn try_async_map(resources: &[&super::Resource], stream: u64) -> Result<bool, CUerror> {
    if resources.is_empty() || resources.len() > relay::ASYNC_RESOURCE_LIMIT { return Ok(false); }
    let first = resources[0].shared.as_ref().ok_or(CUerror::INVALID_HANDLE)?;
    let key = first.interop.device_key();
    let mut ids = Vec::with_capacity(resources.len());
    for texture in resources {
        let resource = texture.shared.as_ref().ok_or(CUerror::INVALID_HANDLE)?;
        if resource.interop.device_key() != key ||
            call(relay::ASYNC_CHECK, resource.id, 0, 0)?.args[2] == 0 {
            return Ok(false);
        }
        ids.push(resource.id);
    }
    if !asynchronous::can_admit()? { return Ok(false); }

    protected(resources[0], || {
        for texture in resources {
            let resource = texture.shared.as_ref().unwrap();
            resource.interop.prepare_layout(resource.layout);
        }
        first.interop.flush_rendering();
    });
    call(relay::BEGIN_BATCH, 0, 0, 0)?;
    let result = (|| {
        let mut ready = Vec::with_capacity(ids.len());
        for &id in &ids {
            if call(relay::ASYNC_RECORD, id, stream, 0)?.args[2] != 0 {
                ready.push(id);
            }
        }
        let batch = call(relay::ASYNC_SEAL, 0, 0, 0)?.args[1];
        if batch != 0 {
            asynchronous::enqueue(first, batch, &ready)?;
        }
        for id in ready { call(relay::UPLOAD, id, stream, 0)?; }
        Ok(true)
    })();
    if result.is_err() {
        let _ = call(relay::ASYNC_ABORT, 0, 0, 0);
        asynchronous::quarantine(&ids);
    }
    result
}

unsafe fn transfer(resources: &[&super::Resource], stream: CUstream, ptsz: bool,
    unmap: bool) -> CUresult {
    let stream = match unixlib::pack(stream) {
        0 if ptsz => 2,
        0 | 1 => 0,
        stream => stream,
    };
    let oracle = oracle();
    if asynchronous::enabled() {
        if !unmap && !oracle && try_async_map(resources, stream)? { return Ok(()); }
        // An earlier release for another resource may feed this CUDA stream.
        // Drain all accepted releases before any synchronous queue wait.
        asynchronous::drain(false, unmap)?;
    }
    let mut groups = std::collections::BTreeMap::<usize, Vec<_>>::new();
    for t in resources {
        let resource = t.shared.as_ref().ok_or(CUerror::INVALID_HANDLE)?;
        let publish = u64::from(t.flags != 1);
        if unmap && call(relay::RETURN,resource.id,stream,publish)?.args[4] == 0 { continue; }
        if !unmap && oracle { snapshot(t,true); }
        groups.entry(resource.interop.device_key()).or_default().push((*t, resource, publish));
    }
    for group in groups.values() {
        let (first, main, _) = group[0];
        let mut ready = Vec::with_capacity(group.len());
        let (submitted, lock_wait) = protected(first, || {
            for (_, resource, _) in group {
                resource.interop.prepare_layout(resource.layout);
            }
            let (submitted, lock_wait) = main.interop.observe_submit_group(asynchronous::stats(), || {
                call(relay::BEGIN_BATCH,0,0,0)?;
                let staged: CUresult = (|| {
                    for (t, resource, publish) in group {
                        if unmap {
                            call(relay::ACQUIRE,resource.id,*publish,0)?;
                            ready.push((*t, resource, *publish));
                        } else if call(relay::RELEASE,resource.id,stream,0)?.args[2] != 0 {
                            ready.push((*t, resource, *publish));
                        }
                    }
                    Ok(())
                })();
                let submitted = call(relay::END_BATCH,0,0,0).map(|_| ());
                staged.and(submitted)
            });
            (submitted, lock_wait)
        });
        asynchronous::sample_duration(
            if unmap { relay::ASYNC_UNMAP_LOCK } else { relay::ASYNC_MAP_SYNC_LOCK }, lock_wait, 0);
        submitted?;
        for (t, resource, publish) in ready {
            if !unmap {
                if oracle { reference(t)?; }
                call(relay::UPLOAD,resource.id,stream,if oracle { t.pixels as u64 } else { 0 })?;
            } else if oracle && publish != 0 {
                snapshot(t,true);
                reference(t)?;
                call(relay::COMPARE_OUTPUT,resource.id,t.pixels as u64,0)?;
            }
        }
    }
    Ok(())
}
