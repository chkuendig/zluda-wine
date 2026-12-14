// SPDX-License-Identifier: MIT OR Apache-2.0
// ZLUDA_WINE_GRAPHICS_RELAY_TIMING=1 logs per-phase D3D10 relay durations to the ZLUDA_WINE_CALL_LOG file (stderr if none).
pub fn timing() -> bool {
    static TIMING: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TIMING.get_or_init(|| std::env::var_os("ZLUDA_WINE_GRAPHICS_RELAY_TIMING").is_some_and(|value| value=="1"))
}
