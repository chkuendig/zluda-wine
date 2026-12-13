// SPDX-License-Identifier: MIT OR Apache-2.0
//! Diagnostic Map and Unmap coverage for a host-bracketed Knight benchmark.

use crate::{cuda::{CUerror, CUresult}, pe_sync::{Mutex, Once}};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

type Window = (u128, u128);

// Serializes completion timestamps against samples, including the final count.
// Never held across COM or CUDA work. Only the opted-in process uses this lock.
static WINDOW: Mutex<Option<Window>> = Mutex::new(None);
// Map skipped, Map normal, Unmap skipped, Unmap normal.
static TOTALS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static IN_WINDOW: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn now() -> Result<u128, CUerror> {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|time| time.as_nanos()).map_err(|_| CUerror::UNKNOWN)
}

fn log_path() -> Result<&'static Path, CUerror> {
    static PATH: Once<Option<PathBuf>> = Once::new();
    PATH.get_or_init(|| std::env::var_os("ZLUDA_WINE_D3D11_CEILING_LOG").map(PathBuf::from))
        .as_deref().ok_or(CUerror::INVALID_VALUE)
}

fn append(row: &str) -> CUresult {
    OpenOptions::new().create(true).append(true).open(log_path()?)
        .and_then(|mut file| file.write_all(row.as_bytes())).map_err(|_| CUerror::UNKNOWN)
}

pub(super) fn receipt(row: impl FnOnce(u128) -> String) -> CUresult {
    let _lock = WINDOW.lock();
    append(&row(now()?))
}

pub(super) fn count(unmap: bool, skipped: bool) {
    let window = WINDOW.lock();
    let index = usize::from(unmap) * 2 + usize::from(!skipped);
    TOTALS[index].fetch_add(1, Relaxed);
    if let Some((start, end)) = *window {
        if now().is_ok_and(|time| start <= time && time < end) {
            IN_WINDOW[index].fetch_add(1, Relaxed);
        }
    }
}

fn window_at(time: u128) -> Result<Option<Window>, CUerror> {
    let path = log_path()?.with_extension("window");
    let value = match fs::read_to_string(path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(CUerror::UNKNOWN),
    };
    let (start, end) = value.trim().split_once(' ').ok_or(CUerror::INVALID_VALUE)?;
    let start = start.parse::<u128>().map_err(|_| CUerror::INVALID_VALUE)?;
    let end = end.parse::<u128>().map_err(|_| CUerror::INVALID_VALUE)?;
    if time >= start || start >= end { return Err(CUerror::INVALID_VALUE); }
    Ok(Some((start, end)))
}

pub(crate) fn sample() -> CUresult {
    let mut window = WINDOW.lock();
    let time = now()?;
    if window.is_none() {
        *window = window_at(time)?;
    }
    let (start, end) = window.unwrap_or_default();
    let [ms, mn, us, un] = TOTALS.each_ref().map(|count| count.load(Relaxed));
    let [wms, wmn, wus, wun] = IN_WINDOW.each_ref().map(|count| count.load(Relaxed));
    append(&format!(
        "KNIGHT_CEILING mode=full event=coverage pid={} epoch_ns={time} start_ns={start} end_ns={end} \
         map_skipped={ms} map_normal={mn} unmap_skipped={us} unmap_normal={un} \
         window_map_skipped={wms} window_map_normal={wmn} window_unmap_skipped={wus} window_unmap_normal={wun}\n",
        std::process::id(),
    ))
}

pub(super) fn start() -> CUresult {
    static STARTED: Once<CUresult> = Once::new();
    *STARTED.get_or_init(|| {
        std::thread::Builder::new().name("knight-ceiling".into()).spawn(|| {
            while sample().is_ok() {
                std::thread::sleep(Duration::from_secs(4));
            }
        }).map(|_| ()).map_err(|_| CUerror::UNKNOWN)
    })
}
