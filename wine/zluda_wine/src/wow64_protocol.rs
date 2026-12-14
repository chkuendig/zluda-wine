// SPDX-License-Identifier: MIT OR Apache-2.0
//! Fixed-width PE32 submission, including a schema check before interpretation.
//! Pointers in args are zero-extended PE addresses; native handles never cross.
#![allow(dead_code)]
include!(concat!(env!("OUT_DIR"), "/wow64_contract.rs"));
include!(concat!(env!("OUT_DIR"), "/schema.rs"));
pub const MAGIC: u64 = 0x32454e4957414443;
pub const VERSION: u32 = 16;
// Protocol rule: append new operations and bump VERSION for schema
// changes. Retired IDs stay reserved forever. ID 59 (formerly C32_DEVICE_UUID)
// is reserved and returns UNSUPPORTED without accessing its argument words.
pub const HELLO: u32 = u32::MAX;
pub const INVALID: i32 = 1;
pub const OOM: i32 = 2;
pub const INVALID_CONTEXT: i32 = 201;
pub const INVALID_HANDLE: i32 = 400;
pub const UNSUPPORTED: i32 = 801;

#[repr(C, align(8))]
pub struct Call32 {
    pub magic: u64,
    pub version: u32,
    pub size: u32,
    pub api_hash: u64,
    pub opcode: u32,
    pub result: i32,
    pub args: [u32; 16],
}
impl Call32 {
    pub fn new(opcode: u32, args: &[u32]) -> Self {
        let mut request = Self { magic: MAGIC, version: VERSION,
            size: std::mem::size_of::<Self>() as u32, api_hash: API_HASH,
            opcode, result: UNSUPPORTED, args: [0; 16] };
        request.args[..args.len()].copy_from_slice(args);
        request
    }
    pub fn valid(&self) -> bool {
        self.magic == MAGIC && self.version == VERSION &&
            self.size as usize == std::mem::size_of::<Self>() && self.api_hash == API_HASH
    }
}
const _: () = assert!(std::mem::size_of::<Call32>() == 96);
const _: () = assert!(std::mem::offset_of!(Call32, args) == 32);
pub fn pointer<T>(value: *const T) -> u32 { value as usize as u32 }
pub fn ptr<T>(value: u32) -> *mut T { value as usize as *mut T }

pub const NATIVE_VK_PREPARE: u32 = 0;
pub const NATIVE_VK_RELEASE: u32 = 1;
pub const NATIVE_VK_POST: u32 = 2;
pub const NATIVE_VK_ACQUIRE: u32 = 3;
pub const NATIVE_VK_CHECK: u32 = 4;
pub const NATIVE_VK_BEGIN_BATCH: u32 = 5;
pub const NATIVE_VK_END_BATCH: u32 = 6;
pub const NATIVE_VK_LOST: u32 = 7;

// Handles in this request belong to Wine's PE API. The Unix query unwraps
// only dispatchable objects. VkImage is an unwrapped 64-bit handle on Wine.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VkPairRequest {
    pub client: [u32; 6],
    pub images: [VkRelayImage; 2],
    pub bytes: u32,
    pub pitch: u32,
    pub publish: u32,
    pub output_offset: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VkRelayImage {
    pub handle: [u32; 2],
    pub layout: u32,
    pub format: u32,
    pub width: u32,
    pub height: u32,
}

impl VkRelayImage {
    pub fn image(self) -> u64 {
        u64::from(self.handle[0]) | (u64::from(self.handle[1]) << 32)
    }
}

const _: () = assert!(std::mem::size_of::<VkPairRequest>() == 88);
const _: () = assert!(std::mem::size_of::<VkRelayImage>() == 24);

pub fn graphics_oracle() -> bool {
    static ORACLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ORACLE.get_or_init(|| std::env::var_os("ZLUDA_WINE_GRAPHICS_RELAY_ORACLE")
        .is_some_and(|value| value == "1"))
}
