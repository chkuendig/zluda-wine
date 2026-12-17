// SPDX-License-Identifier: MIT OR Apache-2.0
//! Fixed-width native graphics requests shared by the PE and Unix bridge.

use crate::{unixlib::function_id, wow64_protocol::VkRelayImage};

pub const CALL: u64 = function_id("zludaWineGraphicsRelay");
pub const PREPARE: u64 = 0;
pub const RELEASE: u64 = 1;
pub const UPLOAD: u64 = 2;
pub const RETURN: u64 = 3;
pub const ACQUIRE: u64 = 4;
pub const COMPARE_OUTPUT: u64 = 6;
pub const CLOSE: u64 = 7;
pub const REGISTER_REFUSED: u64 = 8;
pub const SEED: u64 = 9;
pub const BEGIN_BATCH: u64 = 10;
pub const END_BATCH: u64 = 11;

// Private diagnostic operations. Only SUBMIT and DISCARD run on the PE
// release worker. They operate on a sealed Vulkan batch, with no CUDA context.
pub const ASYNC_CHECK: u64 = 12;
pub const ASYNC_RECORD: u64 = 13;
pub const ASYNC_SEAL: u64 = 14;
pub const ASYNC_ABORT: u64 = 15;
pub const ASYNC_SUBMIT: u64 = 16;
pub const ASYNC_DISCARD: u64 = 17;
pub const ASYNC_QUARANTINE: u64 = 18;
pub const ASYNC_SAMPLE: u64 = 19;
pub const ASYNC_MAP_WORKER_LOCK: u64 = 4;
pub const ASYNC_MAP_SYNC_LOCK: u64 = 5;
pub const ASYNC_UNMAP_LOCK: u64 = 6;
pub const ASYNC_UNMAP_TICKET: u64 = 7;
pub const ASYNC_BATCH_LIMIT: usize = 4;
pub const ASYNC_RESOURCE_LIMIT: usize = 64;

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct ArrayRequest {
    pub client: [u64; 6],
    pub image: VkRelayImage,
    pub array: u64,
}

const _: () = assert!(std::mem::size_of::<ArrayRequest>() == 80);
