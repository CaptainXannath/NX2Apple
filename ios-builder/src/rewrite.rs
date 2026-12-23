//! Stage 2: Rewrite Switch ARM64 NSO/NRO executable modules on-device using `nxb-rewrite`.

use std::fs;
use std::path::Path;

use nxb_rewrite::patches::PatchTable;
use nxb_rewrite::{Options, rewrite};

/// Standard Horizon module load order matching `nxnative` (`rtld`, `main`, `subsdk0..9`, `sdk`).
fn ordered_modules(exefs_dir: &Path) -> Result<Vec<String>, String> {
    let mut found: Vec<String> = fs::read_dir(exefs_dir)
        .map_err(|e| format!("read {}: {e}", exefs_dir.display()))?
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.is_file() {
                return None;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if name == "main.npdm" || name.starts_with('.') {
                return None;
            }
            // Verify NSO0 magic
            let mut buf = [0u8; 4];
            if let Ok(mut f) = fs::File::open(&p) {
                use std::io::Read;
                if f.read_exact(&mut buf).is_ok() && &buf == b"NSO0" {
                    return Some(name);
                }
            }
            None
        })
        .collect();

    found.sort_by_key(|name| match name.as_str() {
        "rtld" => (0u8, String::new()),
        "main" => (1, String::new()),
        s if s.starts_with("subsdk") => (2, s.to_string()),
        "sdk" => (3, String::new()),
        s => (4, s.to_string()),
    });

    if found.is_empty() {
        return Err(format!("No NSO0 modules found in {}", exefs_dir.display()));
    }
    Ok(found)
}

/// Rewrites every NSO module in `exefs_dir` into `out_patched_dir`.
/// Returns the ordered list of rewritten module names.
pub fn rewrite_modules<F>(
    exefs_dir: &Path,
    out_patched_dir: &Path,
    profile_id: &str,
    patch_table_path: Option<&Path>,
    mut on_progress: F,
) -> Result<Vec<String>, String>
where
    F: FnMut(u64, u64, &str),
{
    fs::create_dir_all(out_patched_dir)
        .map_err(|e| format!("create {}: {e}", out_patched_dir.display()))?;

    let table = if let Some(tp) = patch_table_path.filter(|p| p.is_file()) {
        let text = fs::read_to_string(tp)
            .map_err(|e| format!("read patch table {}: {e}", tp.display()))?;
        PatchTable::parse(&text).map_err(|e| format!("parse patch table: {e}"))?
    } else {
        PatchTable::default()
    };

    let modules = ordered_modules(exefs_dir)?;
    let total = modules.len() as u64;

    for (idx, name) in modules.iter().enumerate() {
        on_progress(idx as u64, total, &format!("Rewriting {name}"));
        let src_path = exefs_dir.join(name);
        let raw = fs::read(&src_path)
            .map_err(|e| format!("read {}: {e}", src_path.display()))?;

        let opts = Options {
            name: name.clone(),
            patch_front: None,
            profile: profile_id.to_string(),
            layers: Vec::new(),
            source_hashes: Vec::new(),
            snowdrop_words: Vec::new(),
            snowdrop_from: String::new(),
        };

        let out = rewrite(&raw, &opts, &table)
            .map_err(|e| format!("rewrite {name}: {e}"))?;

        for (fname, bytes) in out.files {
            let dst = out_patched_dir.join(&fname);
            fs::write(&dst, &bytes)
                .map_err(|e| format!("write {}: {e}", dst.display()))?;
        }
    }

    on_progress(total, total, "Module rewriting complete");
    Ok(modules)
}
