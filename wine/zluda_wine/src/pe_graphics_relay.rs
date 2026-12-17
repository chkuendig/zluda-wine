// SPDX-License-Identifier: MIT OR Apache-2.0
//! D3D11 texture arrays using the shared Vulkan/HIP graphics handoff.
use super::*;
use crate::{graphics_metrics::{measure, Metrics, Span}, graphics_relay_protocol as relay, pe_wrappers::submit};
pub(super) use crate::wow64_protocol::graphics_oracle as oracle;

pub(super) struct Resource {
    interop: com::vk::Interop,
    layout: u32,
    id: u64,
    metrics: Option<&'static Metrics>,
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
        // The Unix stats block is mapped in this PE64 process and
        // stays alive until process exit. Zero means stats are off.
        let metrics = (response.args[2] as *const Metrics).as_ref();
        let resource = Self {interop,layout:image.layout,id,metrics};
        if let Err(error) = protected(t, || resource.interop.submit(resource.layout, resource.metrics, || call(relay::SEED,id,0,0))) {
            let _ = resource.close();
            return Err(error);
        }
        Ok(resource)
    }

    pub(super) unsafe fn close(&self) -> Result<bool, CUerror> {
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
    let metrics = resources.first().and_then(|resource| resource.shared.as_ref()?.metrics);
    if let Some(metrics) = metrics { metrics.batch(unmap, resources.len()); }
    measure(metrics, if unmap { Span::UnmapBatch } else { Span::MapBatch },
        || transfer(resources, stream, ptsz, unmap))
}

unsafe fn transfer(resources: &[&super::Resource], stream: CUstream, ptsz: bool, unmap: bool) -> CUresult {
    let stream = match unixlib::pack(stream) {
        0 if ptsz => 2,
        0 | 1 => 0,
        stream => stream,
    };
    let oracle = oracle();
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
        protected(first, || {
            for (_, resource, _) in group {
                resource.interop.prepare_layout(resource.layout);
            }
            let access = if unmap { com::vk::QueueAccess::Unmap } else { com::vk::QueueAccess::Map };
            main.interop.submit_group(main.metrics.map(|metrics| (metrics, access)), || {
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
            })
        })?;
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
