// SPDX-License-Identifier: MIT OR Apache-2.0
//! Opt-in census of rejected PE32 legacy fat binaries. Never submits a module.
use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Result, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::PathBuf;

const TABLE_LIMIT: usize = 256;
const PAYLOAD_LIMIT: usize = 4 * 1024 * 1024;

fn read<const N: usize>(memory: &File, address: u32) -> Result<[u8; N]> {
    if u64::from(address) + N as u64 > 1 << 32 {
        return Err(Error::from(ErrorKind::InvalidInput));
    }
    let mut bytes = [0; N];
    memory.read_exact_at(&mut bytes, u64::from(address))?;
    Ok(bytes)
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn text_bytes(memory: &File, address: u32, limit: usize) -> Option<usize> {
    let mut buffer = [0; 4096];
    let mut checked = 0;
    let limit = limit.min(((1u64 << 32) - u64::from(address)) as usize);
    while checked < limit {
        let offset = u64::from(address) + checked as u64;
        let count = (limit - checked).min(buffer.len());
        let read = memory.read_at(&mut buffer[..count], offset).ok()?;
        if read == 0 { break; }
        if let Some(end) = buffer[..read].iter().position(|&byte| byte == 0) {
            return Some(checked + end);
        }
        checked += read;
    }
    None
}

fn signature(head: &[u8]) -> &'static str {
    if head.starts_with(b"\x7fELF") { "elf" }
    else if head.starts_with(b"\x50\xed\x55\xba") { "nested-fatbin" }
    else if head.starts_with(b"\x1f\x8b") { "gzip" }
    else if head.starts_with(b"\x28\xb5\x2f\xfd") { "zstd" }
    else if head.len() >= 2 && head[0] == 0x78 &&
        u16::from_be_bytes([head[0], head[1]]) % 31 == 0 { "zlib" }
    else if head.windows(8).any(|bytes| bytes == b".version") { "ptx-text" }
    else if !head.is_empty() && head.iter().all(|byte| byte.is_ascii_graphic() || byte.is_ascii_whitespace()) { "text" }
    else { "unknown" }
}

fn table(memory: &File, log: &mut File, kind: &str, mut address: u32,
         linked: bool, text_budget: &mut usize) -> Result<()> {
    for index in 0..TABLE_LIMIT {
        if address == 0 {
            writeln!(log, "legacy_fatbin table={kind} entries={index} complete=true")?;
            return Ok(());
        }
        let (profile, payload, next, reported_size) = if linked {
            let entry = read::<16>(memory, address)?;
            (word(&entry, 0), word(&entry, 4), word(&entry, 8), Some(word(&entry, 12) as usize))
        } else {
            let entry = read::<8>(memory, address)?;
            let next = address.checked_add(8).ok_or(Error::from(ErrorKind::InvalidInput))?;
            (word(&entry, 0), word(&entry, 4), next, None)
        };
        if profile == 0 && payload == 0 {
            writeln!(log, "legacy_fatbin table={kind} entries={index} complete=true")?;
            return Ok(());
        }
        if profile == 0 || payload == 0 || next == address {
            writeln!(log, "legacy_fatbin table={kind} index={index} invalid_entry=true")?;
            return Ok(());
        }
        let name = read::<32>(memory, profile)?;
        let name_end = name.iter().position(|&byte| byte == 0).unwrap_or(name.len());
        let name = String::from_utf8_lossy(&name[..name_end]);
        let mut prefix = [0; 128];
        let capacity = (((1u64 << 32) - u64::from(payload)) as usize).min(prefix.len());
        let count = reported_size.unwrap_or(capacity).min(capacity);
        let read = memory.read_at(&mut prefix[..count], u64::from(payload))?;
        let form = signature(&prefix[..read]);
        let size = reported_size.or_else(|| {
            if !matches!(form, "ptx-text" | "text") || *text_budget == 0 { return None; }
            let limit = PAYLOAD_LIMIT.min(*text_budget);
            let size = text_bytes(memory, payload, limit);
            *text_budget -= size.map_or(limit, |n| n + 1);
            size
        });
        let head = prefix[..read.min(24)].iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        writeln!(log, "legacy_fatbin table={kind} index={index} profile={name:?} size={size:?} form={form} first_bytes={head} ptx_table={}", kind == "ptx")?;
        address = next;
    }
    writeln!(log, "legacy_fatbin table={kind} complete=false entry_limit={TABLE_LIMIT}")
}

fn census(memory: &File, log: &mut File, image: u32) -> Result<()> {
    let header = read::<44>(memory, image)?;
    let version = word(&header, 4);
    writeln!(log, "legacy_fatbin image={image:#010x} magic={:#010x} version={version} flags={:#010x}",
             word(&header, 0), word(&header, 40))?;
    if version != 4 { return Ok(()); }
    // The PE32 v4 ABI adds characteristic and an ELF list after the v3 fields.
    let header = read::<64>(memory, image)?;
    writeln!(log, "legacy_fatbin characteristic={:#010x} dependency={:#010x}",
             word(&header, 56), word(&header, 52))?;
    let mut text_budget = 16 * 1024 * 1024;
    for (kind, offset, linked) in [("ptx", 24, false), ("cubin", 28, false), ("elf", 60, true), ("debug", 32, true)] {
        if let Err(error) = table(memory, log, kind, word(&header, offset), linked, &mut text_budget) {
            writeln!(log, "legacy_fatbin table={kind} complete=false error={error:?}")?;
        }
    }
    Ok(())
}

pub(super) fn record(image: u32) {
    let Some(path) = std::env::var_os("ZLUDA_WINE_LEGACY_FATBIN_LOG").map(PathBuf::from) else { return; };
    if !path.is_absolute() { return; }
    let mut path = path.into_os_string();
    path.push(format!(".{}", std::process::id()));
    let Ok(mut log) = OpenOptions::new().create(true).append(true).mode(0o600).open(path) else { return; };
    // The kernel copies the bytes on demand. A bad descriptor cannot fault the Wine process.
    let result = File::open("/proc/self/mem").and_then(|memory| census(&memory, &mut log, image));
    if let Err(error) = result { let _ = writeln!(log, "legacy_fatbin complete=false error={error:?}"); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn census_distinguishes_v4_text_compressed_and_elf_entries() {
        let path = std::env::temp_dir().join(format!("legacy-fatbin-{}.fixture", std::process::id()));
        let mut bytes = [0; 512];
        for (offset, value) in [(16, 0x1ee55a01), (20, 4), (40, 96), (56, 2), (76, 128),
            (96, 160), (100, 256), (104, 160), (108, 288), (128, 160), (132, 320), (140, 8)] {
            bytes[offset..offset + 4].copy_from_slice(&u32::to_le_bytes(value));
        }
        bytes[160..165].copy_from_slice(b"sm_20");
        bytes[256..269].copy_from_slice(b".version 2.3\n");
        bytes[288..291].copy_from_slice(b"\x1f\x8b\x08");
        bytes[320..324].copy_from_slice(b"\x7fELF");
        std::fs::write(&path, bytes).unwrap();
        let log_path = path.with_extension("log");
        census(&File::open(&path).unwrap(), &mut File::create(&log_path).unwrap(), 16).unwrap();
        let log = std::fs::read_to_string(&log_path).unwrap();
        assert!(log.contains("version=4 flags=0x00000002"));
        assert!(log.contains("table=ptx index=0 profile=\"sm_20\" size=Some(13) form=ptx-text"));
        assert!(log.contains("table=ptx index=1 profile=\"sm_20\" size=None form=gzip"));
        assert!(log.contains("table=ptx entries=2 complete=true"));
        assert!(log.contains("table=elf index=0 profile=\"sm_20\" size=Some(8) form=elf"));
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(log_path).unwrap();
    }
}
