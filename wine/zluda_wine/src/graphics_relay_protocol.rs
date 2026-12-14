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

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct ArrayRequest {
    pub client: [u64; 6],
    pub image: VkRelayImage,
    pub array: u64,
}

const _: () = assert!(std::mem::size_of::<ArrayRequest>() == 80);
