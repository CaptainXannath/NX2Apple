//! Stage 1: Extract Switch 1 NSP/XCI/NSZ or Switch 2 NUP containers on-device using `nxb-extract`
//! with iOS-tuned memory limits (streaming RomFS.img writes so peak RSS stays well inside the
//! iOS Increased Memory Limit budget).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use nxb_extract::nup::{NupRequest, extract_nup, is_nup};
use nxb_extract::{Counter, Request, extract};

pub struct ExtractedGame {
    pub title_id: String,
    pub name: String,
    pub display_version: String,
    pub package_version: String,
    pub version_dirs: Vec<PathBuf>,
    pub latest_dir: PathBuf,
    pub romfs_img: PathBuf,
    pub exefs_dir: PathBuf,
    pub icon_path: Option<PathBuf>,
    pub nacp_path: Option<PathBuf>,
    pub aoc_dir: Option<PathBuf>,
}

/// Parses the English (or first non-empty) title name and display version from `control.nacp`.
/// NACP layout: 16 language entries of 0x300 bytes each (0x200 title + 0x100 publisher),
/// display version string (16 bytes) at offset 0x3060.
pub fn parse_nacp(path: &Path) -> Option<(String, String)> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() < 0x3070 {
        return None;
    }
    let mut name = String::new();
    for lang in 0..16 {
        let base = lang * 0x300;
        let slice = &bytes[base..base + 0x200];
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        if let Ok(s) = std::str::from_utf8(&slice[..end]) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                name = trimmed.to_string();
                break;
            }
        }
    }
    let ver_slice = &bytes[0x3060..0x3070];
    let ver_end = ver_slice.iter().position(|&b| b == 0).unwrap_or(ver_slice.len());
    let version = std::str::from_utf8(&ver_slice[..ver_end])
        .unwrap_or("")
        .trim()
        .to_string();
    Some((name, version))
}

/// Runs extraction for either a Switch 2 `.nup` or Switch 1 NSP/XCI/NSZ package set.
/// Caps in-flight memory to 128 MiB and block cache to 64 MiB for iOS jetsam safety.
pub fn extract_game<F>(
    base_file: &Path,
    update_files: &[PathBuf],
    keys_path: Option<&Path>,
    work_dir: &Path,
    title_id: &str,
    fallback_name: &str,
    threads: usize,
    mut on_progress: F,
) -> Result<ExtractedGame, String>
where
    F: FnMut(u64, u64, &str) + Send,
{
    let extract_root = work_dir.join("extract");
    fs::create_dir_all(&extract_root)
        .map_err(|e| format!("create {}: {e}", extract_root.display()))?;

    let counter = Arc::new(Counter::default());
    let done_flag = Arc::new(AtomicBool::new(false));
    let c_watch = Arc::clone(&counter);
    let d_watch = Arc::clone(&done_flag);

    // Memory-safe defaults for iOS (128 MiB write buffer, 64 MiB block cache)
    let ios_threads = threads.clamp(1, 4);
    let ios_mem_limit: u64 = 128 << 20;

    if is_nup(base_file) {
        on_progress(0, 0, "Extracting Switch 2 NUP container");
        let req = NupRequest {
            nup: base_file.to_path_buf(),
            version: None,
            work: work_dir.to_path_buf(),
            threads: ios_threads,
            mem_limit: ios_mem_limit,
            discard_images: false,
            digests: None,
            skip_images: false,
            progress: Some(Arc::clone(&counter)),
        };

        let result = thread::scope(|s| {
            let worker = s.spawn(|| extract_nup(&req));
            while !d_watch.load(Ordering::Relaxed) && !worker.is_finished() {
                let d = c_watch.done.load(Ordering::Relaxed);
                let t = c_watch.total.load(Ordering::Relaxed);
                if t > 0 {
                    on_progress(d, t, "Writing RomFS.img from NUP");
                }
                thread::sleep(Duration::from_millis(250));
            }
            done_flag.store(true, Ordering::Relaxed);
            worker.join().map_err(|_| "NUP extraction panicked".to_string())?
                .map_err(|e| format!("NUP extraction failed: {e}"))
        })?;
        let _ = result;
    } else {
        let keys = keys_path
            .ok_or_else(|| "prod.keys is required to decrypt Switch 1 packages".to_string())?;
        on_progress(0, 0, "Decrypting and extracting Switch package");

        let out_v0 = extract_root.join("v0");
        let mut updates: Vec<(PathBuf, PathBuf)> = Vec::new();
        for (idx, upd) in update_files.iter().enumerate() {
            updates.push((upd.clone(), extract_root.join(format!("upd_{idx}"))));
        }

        let req = Request {
            keys: keys.to_path_buf(),
            base: base_file.to_path_buf(),
            out_base: out_v0,
            updates,
            threads: ios_threads,
            mem_limit: ios_mem_limit,
            cache_chunks: 64,
            digests: None,
            base_outputs: true,
            html: false,
            split: None,
            app: u64::from_str_radix(title_id, 16).ok(),
            program: None,
            discard_images: false,
            allow_damaged: false,
            manifest: false,
            progress: Some(Arc::clone(&counter)),
            empty_romfs: true,
        };

        let summary = thread::scope(|s| {
            let worker = s.spawn(|| extract(&req));
            while !d_watch.load(Ordering::Relaxed) && !worker.is_finished() {
                let d = c_watch.done.load(Ordering::Relaxed);
                let t = c_watch.total.load(Ordering::Relaxed);
                if t > 0 {
                    on_progress(d, t, "Writing RomFS.img");
                }
                thread::sleep(Duration::from_millis(250));
            }
            done_flag.store(true, Ordering::Relaxed);
            worker.join().map_err(|_| "NSP extraction panicked".to_string())?
                .map_err(|e| format!("Extraction failed: {e}"))
        })?;
        let _ = summary.closing.wait();
    }

    // Discover extracted version directories (v0, v65536, upd_0, etc.)
    let mut ver_dirs: Vec<PathBuf> = fs::read_dir(&extract_root)
        .map_err(|e| format!("list {}: {e}", extract_root.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.join("ExeFS").is_dir())
        .collect();
    ver_dirs.sort();
    if ver_dirs.is_empty() {
        return Err(format!(
            "Extraction completed but produced no ExeFS directory under {}",
            extract_root.display()
        ));
    }

    let latest_dir = ver_dirs.last().unwrap().clone();
    let package_version = latest_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("v0")
        .to_string();
    let exefs_dir = latest_dir.join("ExeFS");
    let romfs_img = if latest_dir.join("RomFS.img").is_file() {
        latest_dir.join("RomFS.img")
    } else {
        ver_dirs[0].join("RomFS.img")
    };
    let nacp_path = [latest_dir.join("control.nacp"), ver_dirs[0].join("control.nacp")]
        .into_iter()
        .find(|p| p.is_file());
    let icon_path = [latest_dir.join("icon.jpg"), ver_dirs[0].join("icon.jpg")]
        .into_iter()
        .find(|p| p.is_file());
    let aoc_dir = Some(work_dir.join("aoc")).filter(|p| p.is_dir());

    let (mut name, mut display_version) = (fallback_name.to_string(), "1.0.0".to_string());
    if let Some(ref np) = nacp_path {
        if let Some((n, v)) = parse_nacp(np) {
            if !n.is_empty() {
                name = n;
            }
            if !v.is_empty() {
                display_version = v;
            }
        }
    }

    Ok(ExtractedGame {
        title_id: title_id.to_uppercase(),
        name,
        display_version,
        package_version,
        version_dirs: ver_dirs,
        latest_dir,
        romfs_img,
        exefs_dir,
        icon_path,
        nacp_path,
        aoc_dir,
    })
}
