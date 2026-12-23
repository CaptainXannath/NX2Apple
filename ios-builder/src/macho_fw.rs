//! Pure-Rust ARM64 iOS `MH_DYLIB` synthesizer for `DmGame<TitleID>.framework`.
//!
//! Produces a valid, dyld4-loadable, Apple ITMS-90999 compliant iOS dynamic library without
//! `clang`, `ld64.lld`, or an iPhoneOS SDK:
//! - One executable `__TEXT` segment (vmprot r-x) containing the Mach-O header page followed by
//!   16 KB-aligned game code sections (`__dm<mod>x0`, `__dm<mod>x1`, optional `__dm<mod>x2`,
//!   and packed NRO sections `__dm_nro_x0` / `__dm_nro_x1`).
//! - One RW segment (`__DM<mod>W`, section `__img`, vmprot rw-) per module (plus `__DM_NRO_W`).
//! - One `__DATA` segment (vmprot rw-) containing `__data` (with the exported
//!   `_dmgame_image_marker` symbol) and optional `__dm_nro_tab`.
//! - `__LINKEDIT` holding a dyld4 `LC_DYLD_EXPORTS_TRIE` exporting `_dmgame_image_marker`,
//!   `LC_SYMTAB`, `LC_DYSYMTAB`, and an ad-hoc `LC_CODE_SIGNATURE` via `nxb-pack`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use nxb_model::Sha256;
use nxb_pack::macho_sign::{Identifier, SignParams, sign_macho};

const PAGE: u64 = 0x4000;
const MH_MAGIC_64: u32 = 0xfeed_facf;
const CPU_TYPE_ARM64: u32 = 0x0100_000c;
const MH_DYLIB: u32 = 6;
const MH_FLAGS: u32 = 0x0010_0085; // NOUNDEFS | DYLDLINK | TWOLEVEL | NO_REEXPORTED_DYLIBS

const LC_SEGMENT_64: u32 = 0x19;
const LC_SYMTAB: u32 = 0x02;
const LC_DYSYMTAB: u32 = 0x0b;
const LC_LOAD_DYLIB: u32 = 0x0c;
const LC_ID_DYLIB: u32 = 0x0d;
const LC_UUID: u32 = 0x1b;
const LC_BUILD_VERSION: u32 = 0x32;
const LC_DYLD_EXPORTS_TRIE: u32 = 0x8000_0033;

const PLATFORM_IOS: u32 = 2;
const IOS_26_0: u32 = (26 << 16) | (0 << 8) | 0;

const S_REGULAR: u32 = 0x0;
const S_ATTR_PURE_INSTRUCTIONS: u32 = 0x8000_0000;
const S_ATTR_SOME_INSTRUCTIONS: u32 = 0x0000_0400;

fn round16k(v: u64) -> u64 {
    (v + PAGE - 1) & !(PAGE - 1)
}

fn pad16(name: &str) -> Result<[u8; 16], String> {
    if name.len() > 16 || !name.is_ascii() {
        return Err(format!("Mach-O name {:?} exceeds 16 ASCII bytes", name));
    }
    let mut b = [0u8; 16];
    b[..name.len()].copy_from_slice(name.as_bytes());
    Ok(b)
}

fn encode_uleb128(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

/// Builds a minimal dyld4 export trie exporting a single symbol `sym_name` at `image_offset`.
fn build_single_symbol_export_trie(sym_name: &str, image_offset: u64) -> Vec<u8> {
    // Terminal node for the single symbol:
    //   terminal_size (uleb) | flags (0 = regular) | address (uleb offset from image base) | child_count (0)
    let mut term_payload = Vec::new();
    encode_uleb128(0, &mut term_payload); // EXPORT_SYMBOL_FLAGS_KIND_REGULAR
    encode_uleb128(image_offset, &mut term_payload);

    let mut term_node = Vec::new();
    encode_uleb128(term_payload.len() as u64, &mut term_node);
    term_node.extend_from_slice(&term_payload);
    term_node.push(0); // 0 children

    // Root node:
    //   terminal_size = 0 | child_count = 1 | edge_label (cstr) | child_offset (uleb)
    // Compute child offset iteratively since its ULEB length depends on the offset value.
    let mut child_off_len = 1usize;
    let root_bytes = loop {
        let mut root = Vec::new();
        root.push(0); // terminal_size = 0
        root.push(1); // 1 child
        root.extend_from_slice(sym_name.as_bytes());
        root.push(0); // NUL terminator
        let child_off = (root.len() + child_off_len) as u64;
        let mut off_buf = Vec::new();
        encode_uleb128(child_off, &mut off_buf);
        if off_buf.len() == child_off_len {
            root.extend_from_slice(&off_buf);
            break root;
        }
        child_off_len = off_buf.len();
    };

    let mut trie = root_bytes;
    trie.extend_from_slice(&term_node);
    while trie.len() % 8 != 0 {
        trie.push(0);
    }
    trie
}

struct ModulePieces {
    x0: Vec<u8>,
    w: Vec<u8>,
    x1: Vec<u8>,
    x2: Option<Vec<u8>>,
}

fn parse_fixups_header(path: &Path) -> Result<HashMap<String, i64>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut map = HashMap::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# ") {
            let mut parts = rest.split_whitespace();
            if let (Some(k), Some(v)) = (parts.next(), parts.next()) {
                let parsed = if let Some(neg) = v.strip_prefix('-') {
                    let hex = neg.strip_prefix("0x").or_else(|| neg.strip_prefix("0X")).unwrap_or(neg);
                    i64::from_str_radix(hex, 16).ok().map(|n| -n)
                } else {
                    let hex = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")).unwrap_or(v);
                    i64::from_str_radix(hex, 16).ok()
                };
                if let Some(val) = parsed {
                    map.insert(k.to_string(), val);
                }
            }
        }
    }
    Ok(map)
}

fn slice_padded_16k(bin: &[u8], lo: usize, hi: usize) -> Vec<u8> {
    let len = hi.saturating_sub(lo);
    let mut out = vec![0u8; round16k(len as u64) as usize];
    if lo < bin.len() {
        let avail = (bin.len() - lo).min(len);
        out[..avail].copy_from_slice(&bin[lo..lo + avail]);
    }
    out
}

/// Splits `<patched_dir>/<mod>.patched.bin` into `(x0, W, x1[, x2])` exactly like `dm/ios/tools/gen_embed.py`.
fn read_module_pieces(patched_dir: &Path, name: &str) -> Result<ModulePieces, String> {
    let fixups = parse_fixups_header(&patched_dir.join(format!("{name}.fixups.tsv")))?;
    let bin = fs::read(patched_dir.join(format!("{name}.patched.bin")))
        .map_err(|e| format!("read {name}.patched.bin: {e}"))?;

    let te = *fixups
        .get("TEXT_END")
        .ok_or_else(|| format!("{name}.fixups.tsv missing TEXT_END"))? as u64;
    let po = *fixups
        .get("PATCH_OFF")
        .ok_or_else(|| format!("{name}.fixups.tsv missing PATCH_OFF"))?;
    let sz = bin.len() as u64;
    let a = round16k(te) as usize;
    let end = round16k(sz) as usize;

    if po < 0 {
        let fl = *fixups
            .get("FILE_IMAGE_LEN")
            .ok_or_else(|| format!("{name}.fixups.tsv missing FILE_IMAGE_LEN"))? as usize;
        let bl = fixups.get("BACK_LEN").copied().unwrap_or(0) as usize;
        let x0 = slice_padded_16k(&bin, 0, a);
        let w = slice_padded_16k(&bin, a, fl);
        let x1 = slice_padded_16k(&bin, fl, end.saturating_sub(bl));
        let x2 = if bl > 0 {
            Some(slice_padded_16k(&bin, end.saturating_sub(bl), end))
        } else {
            None
        };
        Ok(ModulePieces { x0, w, x1, x2 })
    } else {
        let po_u = po as usize;
        let x0 = slice_padded_16k(&bin, 0, a);
        let w = slice_padded_16k(&bin, a, po_u);
        let x1 = slice_padded_16k(&bin, po_u, end);
        Ok(ModulePieces { x0, w, x1, x2: None })
    }
}

struct SectionSpec {
    sectname: String,
    segname: String,
    data: Vec<u8>,
    align_pow2: u32,
    flags: u32,
}

struct SegmentSpec {
    segname: String,
    initprot: u32,
    maxprot: u32,
    sections: Vec<SectionSpec>,
    has_header_page: bool,
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn dylib_cmd(cmd: u32, name: &str) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let raw_len = 24 + name_bytes.len() + 1;
    let cmdsize = (raw_len + 7) & !7;
    let mut c = Vec::with_capacity(cmdsize);
    push_u32(&mut c, cmd);
    push_u32(&mut c, cmdsize as u32);
    push_u32(&mut c, 24); // name offset
    push_u32(&mut c, 2); // timestamp
    push_u32(&mut c, 0x0001_0000); // current_version 1.0.0
    push_u32(&mut c, 0x0001_0000); // compatibility_version 1.0.0
    c.extend_from_slice(name_bytes);
    c.resize(cmdsize, 0);
    c
}

/// Synthesizes an ad-hoc signed ARM64 iOS `MH_DYLIB` executable for `DmGame<TitleID>.framework`
/// at `out_dylib_path`.
pub fn synthesize_game_dylib(
    patched_dir: &Path,
    modules: &[String],
    framework_name: &str,
    bundle_id: &str,
    out_dylib_path: &Path,
) -> Result<usize, String> {
    let mut text_sections: Vec<SectionSpec> = Vec::new();
    let mut rw_segments: Vec<SegmentSpec> = Vec::new();

    for m in modules {
        let p = read_module_pieces(patched_dir, m)?;
        text_sections.push(SectionSpec {
            sectname: format!("__dm{m}x0"),
            segname: "__TEXT".into(),
            data: p.x0,
            align_pow2: 14,
            flags: S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS,
        });
        text_sections.push(SectionSpec {
            sectname: format!("__dm{m}x1"),
            segname: "__TEXT".into(),
            data: p.x1,
            align_pow2: 14,
            flags: S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS,
        });
        if let Some(x2) = p.x2 {
            text_sections.push(SectionSpec {
                sectname: format!("__dm{m}x2"),
                segname: "__TEXT".into(),
                data: x2,
                align_pow2: 14,
                flags: S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS,
            });
        }
        let seg_name = format!("__DM{m}W");
        rw_segments.push(SegmentSpec {
            segname: seg_name.clone(),
            initprot: 3,
            maxprot: 3,
            sections: vec![SectionSpec {
                sectname: "__img".into(),
                segname: seg_name,
                data: p.w,
                align_pow2: 14,
                flags: S_REGULAR,
            }],
            has_header_page: false,
        });
    }

    // Optional packed NRO sections (nro.tsv)
    let mut data_sections: Vec<SectionSpec> = vec![SectionSpec {
        sectname: "__data".into(),
        segname: "__DATA".into(),
        data: 0x444D_4741_4D45_3031u64.to_le_bytes().to_vec(), // dmgame_image_marker
        align_pow2: 3,
        flags: S_REGULAR,
    }];

    let nro_tsv = patched_dir.join("nro.tsv");
    if nro_tsv.is_file() {
        let text = fs::read_to_string(&nro_tsv)
            .map_err(|e| format!("read {}: {e}", nro_tsv.display()))?;
        let nros: Vec<String> = text
            .lines()
            .filter_map(|ln| {
                let s = ln.trim();
                if s.is_empty() || s.starts_with('#') || s.starts_with("refused\t") {
                    None
                } else {
                    s.split('\t').next().map(|n| n.to_string())
                }
            })
            .collect();

        if !nros.is_empty() {
            let mut nro_x0 = Vec::new();
            let mut nro_w = Vec::new();
            let mut nro_x1 = Vec::new();
            let mut tab = Vec::new();

            for name in &nros {
                let p = read_module_pieces(patched_dir, name)?;
                if p.x2.is_some() {
                    return Err(format!("NRO {name} has a back patch area (unsupported)"));
                }
                let o0 = nro_x0.len() as u64;
                let z0 = p.x0.len() as u64;
                nro_x0.extend_from_slice(&p.x0);

                let ow = nro_w.len() as u64;
                let zw = p.w.len() as u64;
                nro_w.extend_from_slice(&p.w);

                let o1 = nro_x1.len() as u64;
                let z1 = p.x1.len() as u64;
                nro_x1.extend_from_slice(&p.x1);

                let mut name_buf = [0u8; 32];
                let nb = name.as_bytes();
                let nlen = nb.len().min(31);
                name_buf[..nlen].copy_from_slice(&nb[..nlen]);
                tab.extend_from_slice(&name_buf);
                for v in [o0, z0, ow, zw, o1, z1] {
                    tab.extend_from_slice(&v.to_le_bytes());
                }
            }

            text_sections.push(SectionSpec {
                sectname: "__dm_nro_x0".into(),
                segname: "__TEXT".into(),
                data: nro_x0,
                align_pow2: 14,
                flags: S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS,
            });
            text_sections.push(SectionSpec {
                sectname: "__dm_nro_x1".into(),
                segname: "__TEXT".into(),
                data: nro_x1,
                align_pow2: 14,
                flags: S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS,
            });
            rw_segments.push(SegmentSpec {
                segname: "__DM_NRO_W".into(),
                initprot: 3,
                maxprot: 3,
                sections: vec![SectionSpec {
                    sectname: "__img".into(),
                    segname: "__DM_NRO_W".into(),
                    data: nro_w,
                    align_pow2: 14,
                    flags: S_REGULAR,
                }],
                has_header_page: false,
            });
            data_sections.push(SectionSpec {
                sectname: "__dm_nro_tab".into(),
                segname: "__DATA".into(),
                data: tab,
                align_pow2: 3,
                flags: S_REGULAR,
            });
        }
    }

    let mut segments: Vec<SegmentSpec> = Vec::new();
    segments.push(SegmentSpec {
        segname: "__TEXT".into(),
        initprot: 5,
        maxprot: 5,
        sections: text_sections,
        has_header_page: true,
    });
    segments.extend(rw_segments);
    segments.push(SegmentSpec {
        segname: "__DATA".into(),
        initprot: 3,
        maxprot: 3,
        sections: data_sections,
        has_header_page: false,
    });

    // Assign vmaddrs and file offsets (16 KB page aligned for every segment and 16 KB sections).
    let mut cur_vm: u64 = 0;
    let mut cur_off: u64 = 0;
    let mut data_seg_vm: u64 = 0;
    let mut marker_sect_index: u8 = 0;
    let mut total_sect_count: u8 = 0;

    struct PlacedSection {
        sectname: [u8; 16],
        segname: [u8; 16],
        addr: u64,
        size: u64,
        offset: u32,
        align: u32,
        flags: u32,
        data: Vec<u8>,
    }
    struct PlacedSegment {
        segname: [u8; 16],
        vmaddr: u64,
        vmsize: u64,
        fileoff: u64,
        filesize: u64,
        initprot: u32,
        maxprot: u32,
        sections: Vec<PlacedSection>,
    }

    let mut placed: Vec<PlacedSegment> = Vec::new();
    for seg in segments {
        cur_vm = round16k(cur_vm);
        cur_off = round16k(cur_off);
        let seg_vm = cur_vm;
        let seg_off = cur_off;

        if seg.has_header_page {
            // Reserve first 16 KB page for mach_header_64 + load commands
            cur_vm += PAGE;
            cur_off += PAGE;
        }
        if seg.segname == "__DATA" {
            data_seg_vm = seg_vm;
        }

        let mut psects = Vec::with_capacity(seg.sections.len());
        for s in seg.sections {
            total_sect_count = total_sect_count
                .checked_add(1)
                .ok_or("Mach-O section count exceeded 255")?;
            let align_bytes = 1u64 << s.align_pow2;
            cur_vm = (cur_vm + align_bytes - 1) & !(align_bytes - 1);
            cur_off = (cur_off + align_bytes - 1) & !(align_bytes - 1);

            if seg.segname == "__DATA" && s.sectname == "__data" {
                marker_sect_index = total_sect_count;
                data_seg_vm = cur_vm;
            }

            let sz = s.data.len() as u64;
            if cur_off > u64::from(u32::MAX) {
                return Err("Mach-O file offset exceeded 4 GiB".into());
            }
            psects.push(PlacedSection {
                sectname: pad16(&s.sectname)?,
                segname: pad16(&s.segname)?,
                addr: cur_vm,
                size: sz,
                offset: cur_off as u32,
                align: s.align_pow2,
                flags: s.flags,
                data: s.data,
            });
            cur_vm += sz;
            cur_off += sz;
        }

        let seg_end_vm = round16k(cur_vm.max(seg_vm + PAGE));
        let seg_end_off = round16k(cur_off.max(seg_off + PAGE));
        cur_vm = seg_end_vm;
        cur_off = seg_end_off;

        placed.push(PlacedSegment {
            segname: pad16(&seg.segname)?,
            vmaddr: seg_vm,
            vmsize: seg_end_vm - seg_vm,
            fileoff: seg_off,
            filesize: seg_end_off - seg_off,
            initprot: seg.initprot,
            maxprot: seg.maxprot,
            sections: psects,
        });
    }

    // Build __LINKEDIT payload: export trie + nlist_64 symtab + strtab
    let linkedit_vm = round16k(cur_vm);
    let linkedit_off = round16k(cur_off);

    let sym_name = "_dmgame_image_marker";
    let export_trie = build_single_symbol_export_trie(sym_name, data_seg_vm);
    let export_off = linkedit_off;
    let export_size = export_trie.len() as u32;

    let sym_off = export_off + export_trie.len() as u64;
    // 1 nlist_64 entry (16 bytes): n_strx=1, n_type=N_SECT(0x0e)|N_EXT(0x01)=0x0f, n_sect=marker_sect_index, n_desc=0, n_value=data_seg_vm
    let mut symtab = Vec::with_capacity(16);
    push_u32(&mut symtab, 1); // n_strx
    symtab.push(0x0f); // N_SECT | N_EXT
    symtab.push(marker_sect_index);
    symtab.extend_from_slice(&0u16.to_le_bytes()); // n_desc
    push_u64(&mut symtab, data_seg_vm);

    let str_off = sym_off + symtab.len() as u64;
    let mut strtab = Vec::new();
    strtab.push(0); // index 0 = empty string
    strtab.extend_from_slice(sym_name.as_bytes());
    strtab.push(0);
    while strtab.len() % 8 != 0 {
        strtab.push(0);
    }

    let mut linkedit_data = Vec::new();
    linkedit_data.extend_from_slice(&export_trie);
    linkedit_data.extend_from_slice(&symtab);
    linkedit_data.extend_from_slice(&strtab);

    let linkedit_filesize = linkedit_data.len() as u64;
    let linkedit_vmsize = round16k(linkedit_filesize.max(PAGE));

    // Deterministic UUID from framework name + section sizes
    let mut uuid_h = Sha256::new();
    uuid_h.update(framework_name.as_bytes());
    for seg in &placed {
        uuid_h.update(&seg.segname);
        uuid_h.update(&seg.filesize.to_le_bytes());
    }
    let uuid_digest = uuid_h.finalize().0;
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&uuid_digest[..16]);

    // Assemble load commands
    let mut cmds: Vec<Vec<u8>> = Vec::new();

    for seg in &placed {
        let cmdsize = 72 + seg.sections.len() * 80;
        let mut c = Vec::with_capacity(cmdsize);
        push_u32(&mut c, LC_SEGMENT_64);
        push_u32(&mut c, cmdsize as u32);
        c.extend_from_slice(&seg.segname);
        push_u64(&mut c, seg.vmaddr);
        push_u64(&mut c, seg.vmsize);
        push_u64(&mut c, seg.fileoff);
        push_u64(&mut c, seg.filesize);
        push_u32(&mut c, seg.maxprot);
        push_u32(&mut c, seg.initprot);
        push_u32(&mut c, seg.sections.len() as u32);
        push_u32(&mut c, 0);
        for s in &seg.sections {
            c.extend_from_slice(&s.sectname);
            c.extend_from_slice(&s.segname);
            push_u64(&mut c, s.addr);
            push_u64(&mut c, s.size);
            push_u32(&mut c, s.offset);
            push_u32(&mut c, s.align);
            push_u32(&mut c, 0); // reloff
            push_u32(&mut c, 0); // nreloc
            push_u32(&mut c, s.flags);
            push_u32(&mut c, 0); // reserved1
            push_u32(&mut c, 0); // reserved2
            push_u32(&mut c, 0); // reserved3
        }
        cmds.push(c);
    }

    // __LINKEDIT segment command
    {
        let mut c = Vec::with_capacity(72);
        push_u32(&mut c, LC_SEGMENT_64);
        push_u32(&mut c, 72);
        c.extend_from_slice(&pad16("__LINKEDIT")?);
        push_u64(&mut c, linkedit_vm);
        push_u64(&mut c, linkedit_vmsize);
        push_u64(&mut c, linkedit_off);
        push_u64(&mut c, linkedit_filesize);
        push_u32(&mut c, 1); // maxprot r--
        push_u32(&mut c, 1); // initprot r--
        push_u32(&mut c, 0); // nsects
        push_u32(&mut c, 0); // flags
        cmds.push(c);
    }

    // LC_DYLD_EXPORTS_TRIE
    {
        let mut c = Vec::with_capacity(16);
        push_u32(&mut c, LC_DYLD_EXPORTS_TRIE);
        push_u32(&mut c, 16);
        push_u32(&mut c, export_off as u32);
        push_u32(&mut c, export_size);
        cmds.push(c);
    }

    // LC_SYMTAB
    {
        let mut c = Vec::with_capacity(24);
        push_u32(&mut c, LC_SYMTAB);
        push_u32(&mut c, 24);
        push_u32(&mut c, sym_off as u32);
        push_u32(&mut c, 1); // nsyms
        push_u32(&mut c, str_off as u32);
        push_u32(&mut c, strtab.len() as u32);
        cmds.push(c);
    }

    // LC_DYSYMTAB (80 bytes: 0 local, 1 extdef at index 0, 0 undef)
    {
        let mut c = Vec::with_capacity(80);
        push_u32(&mut c, LC_DYSYMTAB);
        push_u32(&mut c, 80);
        push_u32(&mut c, 0); // ilocalsym
        push_u32(&mut c, 0); // nlocalsym
        push_u32(&mut c, 0); // iextdefsym
        push_u32(&mut c, 1); // nextdefsym
        push_u32(&mut c, 1); // iundefsym
        push_u32(&mut c, 0); // nundefsym
        for _ in 0..12 {
            push_u32(&mut c, 0);
        }
        cmds.push(c);
    }

    // LC_ID_DYLIB
    cmds.push(dylib_cmd(
        LC_ID_DYLIB,
        &format!("@rpath/{framework_name}.framework/{framework_name}"),
    ));

    // LC_UUID
    {
        let mut c = Vec::with_capacity(24);
        push_u32(&mut c, LC_UUID);
        push_u32(&mut c, 24);
        c.extend_from_slice(&uuid);
        cmds.push(c);
    }

    // LC_BUILD_VERSION (iOS 26.0)
    {
        let mut c = Vec::with_capacity(24);
        push_u32(&mut c, LC_BUILD_VERSION);
        push_u32(&mut c, 24);
        push_u32(&mut c, PLATFORM_IOS);
        push_u32(&mut c, IOS_26_0);
        push_u32(&mut c, IOS_26_0);
        push_u32(&mut c, 0); // ntools
        cmds.push(c);
    }

    // LC_LOAD_DYLIB (/usr/lib/libSystem.B.dylib)
    cmds.push(dylib_cmd(LC_LOAD_DYLIB, "/usr/lib/libSystem.B.dylib"));

    let sizeofcmds: usize = cmds.iter().map(Vec::len).sum();
    // Leave at least 16 bytes for nxb-pack::macho_sign to insert LC_CODE_SIGNATURE
    if 32 + sizeofcmds + 16 > PAGE as usize {
        return Err(format!(
            "Mach-O load commands ({} bytes) exceed first 16 KB header page",
            32 + sizeofcmds
        ));
    }

    // Build complete Mach-O buffer
    let total_size = (linkedit_off + linkedit_filesize) as usize;
    let mut buf = vec![0u8; total_size];

    // Write mach_header_64
    let mut hdr = Vec::with_capacity(32);
    push_u32(&mut hdr, MH_MAGIC_64);
    push_u32(&mut hdr, CPU_TYPE_ARM64);
    push_u32(&mut hdr, 0); // CPU_SUBTYPE_ARM64_ALL
    push_u32(&mut hdr, MH_DYLIB);
    push_u32(&mut hdr, cmds.len() as u32);
    push_u32(&mut hdr, sizeofcmds as u32);
    push_u32(&mut hdr, MH_FLAGS);
    push_u32(&mut hdr, 0);
    buf[..32].copy_from_slice(&hdr);

    let mut cmd_off = 32usize;
    for c in &cmds {
        buf[cmd_off..cmd_off + c.len()].copy_from_slice(c);
        cmd_off += c.len();
    }

    for seg in &placed {
        for s in &seg.sections {
            let start = s.offset as usize;
            let end = start + s.data.len();
            buf[start..end].copy_from_slice(&s.data);
        }
    }

    let le_start = linkedit_off as usize;
    buf[le_start..le_start + linkedit_data.len()].copy_from_slice(&linkedit_data);

    // Ad-hoc sign the dylib using nxb-pack (inserts LC_CODE_SIGNATURE + CodeDirectory)
    let params = SignParams {
        identifier: Identifier::Explicit(bundle_id.to_string()),
        info_plist: None,
        code_resources: None,
        entitlements: None,
        runtime: false,
    };
    let signed = sign_macho(&buf, &params).map_err(|e| format!("ad-hoc sign {framework_name}: {e}"))?;

    if let Some(parent) = out_dylib_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    fs::write(out_dylib_path, &signed.data)
        .map_err(|e| format!("write {}: {e}", out_dylib_path.display()))?;

    Ok(signed.data.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesizes_signed_ios_game_dylib() {
        let dir = std::env::temp_dir().join("nxbuilder_macho_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let fixups = "\
# TEXT_END\t0x4000
# RO_OFF\t0x4000
# DATA_OFF\t0x4000
# KEY_PAGE_OFF\t0x8000
# KEY_PAGE_SIZE\t0x4000
# PATCH_OFF\t0xc000
";
        fs::write(dir.join("main.fixups.tsv"), fixups).unwrap();
        let mut img = vec![0u8; 0x10000];
        img[0..4].copy_from_slice(&0xd65f_03c0u32.to_le_bytes()); // ret
        img[0xc000..0xc004].copy_from_slice(&0xd503_201fu32.to_le_bytes()); // nop
        fs::write(dir.join("main.patched.bin"), &img).unwrap();

        let out = dir.join("DmGame010015100B514000");
        let sz = synthesize_game_dylib(
            &dir,
            &["main".to_string()],
            "DmGame010015100B514000",
            "org.nxnative.010015100b514000.DmGame",
            &out,
        )
        .unwrap();
        assert!(sz > 0x10000);

        let bytes = fs::read(&out).unwrap();
        assert_eq!(&bytes[..4], &MH_MAGIC_64.to_le_bytes());
        assert!(bytes.windows(8).any(|w| w == b"__dmmain"));
        assert!(bytes.windows(20).any(|w| w == b"_dmgame_image_marker"));
        let _ = fs::remove_dir_all(&dir);
    }
}
