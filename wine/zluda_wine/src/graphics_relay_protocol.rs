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

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct ArrayRequest {
    pub client: [u64; 6],
    pub image: VkRelayImage,
    pub array: u64,
}

const _: () = assert!(std::mem::size_of::<ArrayRequest>() == 80);

pub fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("SteamAppId").is_some_and(|value| value == "208650") &&
            std::env::var_os("ZLUDA_WINE_GRAPHICS_RELAY").is_some_and(|value| value == "1")
    })
}

pub fn oracle() -> bool {
    std::env::var_os("ZLUDA_WINE_GRAPHICS_RELAY_ORACLE").is_some_and(|value| value == "1")
}
