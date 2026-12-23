//! Writer for `DMROMFS1` container images (used for `b-<chain>.img` shader libraries)
//! and RomFS identity computation matching `dm/tools/romfs_image.py` and `ShellHost/RomfsIdentity.swift`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use nxb_romfs::image::{Header, MAGIC};

/// Packs a flat map of `(filename, bytes)` into a valid `DMROMFS1` image at `dest`.
/// Layout matches `dm/tools/romfs_image.py` and `nxb_romfs::image`:
/// - 32-byte header (`DMROMFS1`, index_offset, index_len, entry_count)
/// - file payload bytes
/// - index table: `entry_count * 24` bytes (entry 0 is root directory, entries 1..N are sorted files)
/// - UTF-8 name table
pub fn write_flat_image(dest: &Path, files: &BTreeMap<String, Vec<u8>>) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let tmp = dest.with_extension("img.tmp");
    let mut f = File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;

    // Placeholder 32-byte header
    f.write_all(&[0u8; 32])
        .map_err(|e| format!("write header {}: {e}", tmp.display()))?;

    let mut offsets: Vec<(u64, u64, &str)> = Vec::with_capacity(files.len());
    let mut cursor: u64 = 32;
    for (name, data) in files {
        f.write_all(data)
            .map_err(|e| format!("write {name} into {}: {e}", tmp.display()))?;
        offsets.push((cursor, data.len() as u64, name.as_str()));
        cursor += data.len() as u64;
    }

    let index_offset = cursor;
    let entry_count = 1 + offsets.len() as u64;

    // Build index entries + name table
    let mut names = Vec::<u8>::new();
    let mut table = Vec::<u8>::with_capacity((entry_count as usize) * 24);

    // Entry 0: root directory (a = first child = 1, b = child count, name = "", kind = 1 dir, damaged = 0)
    let first_child: u64 = if offsets.is_empty() { 0 } else { 1 };
    let child_count: u64 = offsets.len() as u64;
    table.extend_from_slice(&first_child.to_le_bytes());
    table.extend_from_slice(&child_count.to_le_bytes());
    table.extend_from_slice(&0u32.to_le_bytes()); // name_off
    table.extend_from_slice(&0u16.to_le_bytes()); // name_len
    table.push(1u8); // kind = dir
    table.push(0u8); // damaged = 0

    for (off, sz, name) in offsets {
        let name_bytes = name.as_bytes();
        let name_off = names.len() as u32;
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| format!("filename too long for DMROMFS1: {name}"))?;
        names.extend_from_slice(name_bytes);

        table.extend_from_slice(&off.to_le_bytes());
        table.extend_from_slice(&sz.to_le_bytes());
        table.extend_from_slice(&name_off.to_le_bytes());
        table.extend_from_slice(&name_len.to_le_bytes());
        table.push(0u8); // kind = file
        table.push(0u8); // damaged = 0
    }

    let index_len = (table.len() + names.len()) as u64;
    f.write_all(&table)
        .map_err(|e| format!("write index {}: {e}", tmp.display()))?;
    f.write_all(&names)
        .map_err(|e| format!("write names {}: {e}", tmp.display()))?;

    let hdr = Header {
        index_offset,
        index_len,
        entries: entry_count,
    };
    f.seek(SeekFrom::Start(0))
        .map_err(|e| format!("seek {}: {e}", tmp.display()))?;
    f.write_all(&hdr.bytes())
        .map_err(|e| format!("write final header {}: {e}", tmp.display()))?;
    f.flush()
        .map_err(|e| format!("flush {}: {e}", tmp.display()))?;
    drop(f);

    std::fs::rename(&tmp, dest)
        .map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), dest.display()))?;
    Ok(())
}

fn fnv1a_mix_words(mut h: u64, bytes: &[u8]) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut i = 0usize;
    while i < bytes.len() {
        let mut word = 0u64;
        for k in 0..8 {
            if i + k < bytes.len() {
                word |= u64::from(bytes[i + k]) << (8 * k);
            }
        }
        h = (h ^ word).wrapping_mul(PRIME);
        i += 8;
    }
    h
}

/// Computes the `romfs_identity` string matching `dm/tools/romfs_image.py --identity` and
/// `ShellHost/RomfsIdentity.swift`:
/// `DMROMFSID1 title=<id> version=<disp> build=<pkg> size=<bytes> index=<16 hex>`
pub fn romfs_identity(
    img_path: &Path,
    title_id: &str,
    display_version: &str,
    package_version: &str,
) -> Result<String, String> {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    let mut f = File::open(img_path).map_err(|e| format!("open {}: {e}", img_path.display()))?;
    let meta = f
        .metadata()
        .map_err(|e| format!("stat {}: {e}", img_path.display()))?;
    let mut hdr_buf = [0u8; 32];
    f.read_exact(&mut hdr_buf)
        .map_err(|e| format!("read header {}: {e}", img_path.display()))?;
    if &hdr_buf[..8] != MAGIC {
        return Err(format!("{}: not a DMROMFS1 image", img_path.display()));
    }
    let hdr = Header::parse(&hdr_buf).map_err(|e| e.to_string())?;
    let mut h = fnv1a_mix_words(OFFSET_BASIS, &hdr_buf);
    f.seek(SeekFrom::Start(hdr.index_offset))
        .map_err(|e| format!("seek index {}: {e}", img_path.display()))?;
    let mut left = hdr.index_len as usize;
    let mut buf = vec![0u8; left.min(1 << 20)];
    while left > 0 {
        let want = left.min(buf.len());
        f.read_exact(&mut buf[..want])
            .map_err(|e| format!("read index {}: {e}", img_path.display()))?;
        h = fnv1a_mix_words(h, &buf[..want]);
        left -= want;
    }
    let pkg = if package_version.is_empty() {
        "v0"
    } else {
        package_version
    };
    let disp = if display_version.is_empty() {
        "1.0"
    } else {
        display_version
    };
    Ok(format!(
        "DMROMFSID1 title={} version={} build={} size={} index={:016x}",
        title_id.to_uppercase(),
        disp,
        pkg,
        meta.len(),
        h
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_flat_image() {
        let dir = std::env::temp_dir().join("nxbuilder_romfs_test");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("test.img");
        let mut map = BTreeMap::new();
        map.insert("inputs.tsv".to_string(), b"game\t010015100B514000\n".to_vec());
        map.insert("abcd_b.metal".to_string(), b"#include <metal_stdlib>\n".to_vec());
        write_flat_image(&p, &map).unwrap();

        let raw = std::fs::read(&p).unwrap();
        let hdr = Header::parse(&raw[..32]).unwrap();
        assert_eq!(hdr.entries, 3);
        let id = romfs_identity(&p, "010015100B514000", "1.0.0", "v0").unwrap();
        assert!(id.starts_with("DMROMFSID1 title=010015100B514000 version=1.0.0 build=v0 size="));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
