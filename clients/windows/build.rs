//! Embed Freefall's Windows icon (`RT_GROUP_ICON` + `RT_ICON`) and application
//! manifest (`RT_MANIFEST`, ID 1) into `freefall-app.exe` on `windows-msvc`
//! targets using a pure-Rust Win32 `.res` writer (zero extra crates, no
//! `rc.exe` lookup required).

use std::env;
use std::fs;
use std::path::PathBuf;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_MANIFEST: u16 = 24;

const MEMORY_FLAGS_ICON: u16 = 0x1010; // MOVEABLE | DISCARDABLE
const MEMORY_FLAGS_GROUP_ICON: u16 = 0x1030; // MOVEABLE | PURE | DISCARDABLE
const MEMORY_FLAGS_MANIFEST: u16 = 0x0030; // MOVEABLE | PURE
const LANG_NEUTRAL: u16 = 0x0000;

fn main() {
    println!("cargo:rerun-if-changed=packaging/Freefall.ico");
    println!("cargo:rerun-if-changed=packaging/freefall-app.manifest");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let ico_path = manifest_dir.join("packaging/Freefall.ico");
    let app_manifest_path = manifest_dir.join("packaging/freefall-app.manifest");

    let ico_bytes = fs::read(&ico_path).unwrap_or_else(|err| panic!("failed to read {}: {err}", ico_path.display()));
    let manifest_bytes = fs::read(&app_manifest_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", app_manifest_path.display()));

    let res_bytes = build_win32_res(&ico_bytes, &manifest_bytes);

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set"));
    let res_path = out_dir.join("freefall-app.res");
    fs::write(&res_path, &res_bytes).unwrap_or_else(|err| panic!("failed to write {}: {err}", res_path.display()));

    println!("cargo:rustc-link-arg-bin=freefall-app={}", res_path.display());
}

/// Build a 32-bit Win32 `.res` file containing all icon frames (`RT_ICON`),
/// their group directory (`RT_GROUP_ICON` ID 1), and the application manifest
/// (`RT_MANIFEST` ID 1).
fn build_win32_res(ico: &[u8], manifest: &[u8]) -> Vec<u8> {
    assert!(ico.len() >= 6, "Freefall.ico is too short for ICONDIR");
    let reserved = read_u16_le(ico, 0);
    let icon_type = read_u16_le(ico, 2);
    let count = read_u16_le(ico, 4);
    assert_eq!(reserved, 0, "Freefall.ico idReserved must be 0");
    assert_eq!(icon_type, 1, "Freefall.ico idType must be 1 (ICO)");
    assert!(count >= 1, "Freefall.ico must contain at least one image");

    let dir_end = 6usize + usize::from(count) * 16;
    assert!(
        ico.len() >= dir_end,
        "Freefall.ico is truncated inside ICONDIRENTRY table"
    );

    let mut out = Vec::with_capacity(ico.len() + manifest.len() + 512);
    // Standard 32-byte empty Win32 .res sentinel header.
    write_resource_header(&mut out, 0, 0, 0, 0, 0);

    // GRPICONDIR (6 bytes) + count * GRPICONDIRENTRY (14 bytes each).
    let mut group_icon = Vec::with_capacity(6 + usize::from(count) * 14);
    group_icon.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group_icon.extend_from_slice(&1u16.to_le_bytes()); // idType (ICO)
    group_icon.extend_from_slice(&count.to_le_bytes()); // idCount

    for index in 0..count {
        let entry_off = 6usize + usize::from(index) * 16;
        let width = ico[entry_off];
        let height = ico[entry_off + 1];
        let color_count = ico[entry_off + 2];
        let planes_raw = read_u16_le(ico, entry_off + 4);
        let bit_count_raw = read_u16_le(ico, entry_off + 6);
        let bytes_in_res = read_u32_le(ico, entry_off + 8);
        let image_offset = read_u32_le(ico, entry_off + 12);

        let start = usize::try_from(image_offset).expect("icon offset fits usize");
        let len = usize::try_from(bytes_in_res).expect("icon length fits usize");
        let end = start.checked_add(len).expect("icon offset + length overflow");
        assert!(end <= ico.len(), "Freefall.ico entry {index} extends past end of file");

        let n_id = index + 1;
        let planes = if planes_raw == 0 { 1 } else { planes_raw };
        let bit_count = if bit_count_raw == 0 { 32 } else { bit_count_raw };

        append_resource(
            &mut out,
            RT_ICON,
            n_id,
            MEMORY_FLAGS_ICON,
            LANG_NEUTRAL,
            &ico[start..end],
        );

        group_icon.push(width);
        group_icon.push(height);
        group_icon.push(color_count);
        group_icon.push(0); // bReserved
        group_icon.extend_from_slice(&planes.to_le_bytes());
        group_icon.extend_from_slice(&bit_count.to_le_bytes());
        group_icon.extend_from_slice(&bytes_in_res.to_le_bytes());
        group_icon.extend_from_slice(&n_id.to_le_bytes());
    }

    append_resource(
        &mut out,
        RT_GROUP_ICON,
        1,
        MEMORY_FLAGS_GROUP_ICON,
        LANG_NEUTRAL,
        &group_icon,
    );

    append_resource(&mut out, RT_MANIFEST, 1, MEMORY_FLAGS_MANIFEST, LANG_NEUTRAL, manifest);

    out
}

fn append_resource(out: &mut Vec<u8>, res_type: u16, res_id: u16, memory_flags: u16, language_id: u16, data: &[u8]) {
    debug_assert_eq!(out.len() % 4, 0);
    let data_size = u32::try_from(data.len()).expect("resource payload fits u32");
    write_resource_header(out, data_size, res_type, res_id, memory_flags, language_id);
    out.extend_from_slice(data);
    let pad = (4 - (data.len() % 4)) % 4;
    out.resize(out.len() + pad, 0);
}

fn write_resource_header(
    out: &mut Vec<u8>,
    data_size: u32,
    res_type: u16,
    res_id: u16,
    memory_flags: u16,
    language_id: u16,
) {
    const HEADER_SIZE: u32 = 32;
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&HEADER_SIZE.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes());
    out.extend_from_slice(&language_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
}

fn read_u16_le(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn read_u32_le(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([buf[offset], buf[offset + 1], buf[offset + 2], buf[offset + 3]])
}
