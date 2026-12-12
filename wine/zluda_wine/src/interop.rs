// SPDX-License-Identifier: MIT OR Apache-2.0
// ZLUDA_WINE_INTEROP=1 enables D3D10 and D3D11 CPU-copy interop; default off.
pub fn enabled()->bool {std::env::var_os("ZLUDA_WINE_INTEROP").is_some_and(|v|v=="1")}
// ZLUDA_WINE_INTEROP_TIMING=1 logs per-phase D3D10 relay durations to the ZLUDA_WINE_CALL_LOG file (stderr if none).
pub fn timing()->bool {std::env::var_os("ZLUDA_WINE_INTEROP_TIMING").is_some_and(|v|v=="1")}
