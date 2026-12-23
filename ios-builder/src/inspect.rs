//! Inspects Switch 1 (NSP/XCI/NSZ/XCZ) and Switch 2 (NUP/dump folder) inputs to identify
//! the title ID, version, console, display name, whether `prod.keys` is required, and
//! whether an engine profile exists in `profiles_dir`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nxb_extract::cache::BlockCache;
use nxb_extract::keys::KeySet;
use nxb_extract::meta::{APPLICATION, PATCH, metas};
use nxb_extract::nca::open_package;
use nxb_extract::nup::{Nup, is_nup, scan as scan_nup};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub struct InspectRequest {
    pub input_path: String,
    #[serde(default)]
    pub keys_path: Option<String>,
    #[serde(default)]
    pub profiles_dir: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct InspectResult {
    pub title_id: String,
    pub name: String,
    pub display_version: String,
    pub package_version: String,
    pub console: String,
    pub input_kind: String,
    pub needs_keys: bool,
    pub has_profile: bool,
    pub profile_dir: Option<String>,
    pub base_file: Option<String>,
    pub update_files: Vec<String>,
    pub dlc_files: Vec<String>,
    pub notes: Vec<String>,
}

fn find_profile(profiles_dir: Option<&str>, title_id: &str) -> Option<PathBuf> {
    let root = Path::new(profiles_dir?);
    let upper = title_id.to_uppercase();
    let lower = title_id.to_lowercase();
    for cand in [root.join(&upper), root.join(&lower)] {
        if cand.join("game.tsv").is_file() {
            return Some(cand);
        }
    }
    None
}

fn read_game_tsv_value(profile_dir: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(profile_dir.join("game.tsv")).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, '\t');
        if parts.next().map(str::trim) == Some(key) {
            return parts.next().map(|v| v.trim().to_string());
        }
    }
    None
}

fn collect_package_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if root.is_file() {
        files.push(root.to_path_buf());
        return files;
    }
    if let Ok(rd) = fs::read_dir(root) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file() {
                if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                    let lower = ext.to_ascii_lowercase();
                    if matches!(lower.as_str(), "nsp" | "xci" | "nsz" | "xcz" | "nup") {
                        files.push(p);
                    }
                }
            }
        }
    }
    files.sort();
    files
}

fn console_for_title(title_id: &str) -> &'static str {
    if title_id.to_uppercase().starts_with("04") {
        "switch2"
    } else {
        "switch1"
    }
}

pub fn inspect(req: &InspectRequest) -> Result<InspectResult, String> {
    let input = Path::new(&req.input_path);
    if !input.exists() {
        return Err(format!("Input path does not exist: {}", req.input_path));
    }

    // 1. Check for Switch 2 NUP file (either direct file or inside folder)
    let files = collect_package_files(input);
    if let Some(nup_path) = files.iter().find(|p| is_nup(p)) {
        let nup = Nup::open(nup_path).map_err(|e| format!("open NUP: {e}"))?;
        let info = scan_nup(&nup).map_err(|e| format!("scan NUP: {e}"))?;
        let title_id = format!("{:016X}", info.app);
        let prof = find_profile(req.profiles_dir.as_deref(), &title_id);
        let name = prof
            .as_ref()
            .and_then(|d| read_game_tsv_value(d, "name"))
            .unwrap_or_else(|| {
                nup_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&title_id)
                    .to_string()
            });
        let latest_ver = info.updates.keys().copied().max().unwrap_or(0);
        return Ok(InspectResult {
            title_id: title_id.clone(),
            name,
            display_version: "1.0.0".into(),
            package_version: format!("v{latest_ver}"),
            console: console_for_title(&title_id).into(),
            input_kind: "nup".into(),
            needs_keys: false,
            has_profile: prof.is_some(),
            profile_dir: prof.map(|p| p.to_string_lossy().into_owned()),
            base_file: Some(nup_path.to_string_lossy().into_owned()),
            update_files: Vec::new(),
            dlc_files: Vec::new(),
            notes: vec!["Switch 2 NUP container detected (no prod.keys required).".into()],
        });
    }

    // 2. Check for unpacked dump folder (base/exefs or base/ExeFS)
    if input.is_dir() && (input.join("base").is_dir() || input.join("ExeFS").is_dir()) {
        let folder_name = input
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Unknown")
            .to_string();
        let tid = if folder_name.len() == 16 && folder_name.chars().all(|c| c.is_ascii_hexdigit()) {
            folder_name.to_uppercase()
        } else {
            "0000000000000000".to_string()
        };
        let prof = find_profile(req.profiles_dir.as_deref(), &tid);
        let name = prof
            .as_ref()
            .and_then(|d| read_game_tsv_value(d, "name"))
            .unwrap_or(folder_name);
        return Ok(InspectResult {
            title_id: tid.clone(),
            name,
            display_version: "1.0.0".into(),
            package_version: "v0".into(),
            console: console_for_title(&tid).into(),
            input_kind: "dump".into(),
            needs_keys: false,
            has_profile: prof.is_some(),
            profile_dir: prof.map(|p| p.to_string_lossy().into_owned()),
            base_file: Some(input.to_string_lossy().into_owned()),
            update_files: Vec::new(),
            dlc_files: Vec::new(),
            notes: vec!["Unpacked dump folder detected (no prod.keys required).".into()],
        });
    }

    // 3. Switch 1 NSP / XCI / NSZ / XCZ packages
    if files.is_empty() {
        return Err("No .nsp, .xci, .nsz, .xcz, or .nup files found at the selected path.".into());
    }

    let mut notes = Vec::new();
    let Some(keys_path) = req.keys_path.as_deref().filter(|s| !s.is_empty()) else {
        return Ok(InspectResult {
            title_id: String::new(),
            name: files[0]
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Switch Game")
                .to_string(),
            display_version: String::new(),
            package_version: "v0".into(),
            console: "switch1".into(),
            input_kind: "nsp".into(),
            needs_keys: true,
            has_profile: false,
            profile_dir: None,
            base_file: Some(files[0].to_string_lossy().into_owned()),
            update_files: Vec::new(),
            dlc_files: Vec::new(),
            notes: vec!["Select prod.keys to inspect and decrypt this package.".into()],
        });
    };

    let ks = KeySet::load(Path::new(keys_path)).map_err(|e| format!("load prod.keys: {e}"))?;
    let cache = Arc::new(BlockCache::new(32));

    let mut base_file: Option<PathBuf> = None;
    let mut base_tid: Option<u64> = None;
    let mut update_files: Vec<(u32, PathBuf)> = Vec::new();
    let mut dlc_files: Vec<PathBuf> = Vec::new();

    for path in &files {
        match open_package(&ks, path, &cache) {
            Ok(ncas) => match metas(&ks, &ncas, &cache) {
                Ok(cm_list) => {
                    let mut saw_any = false;
                    for cm in cm_list {
                        if cm.kind == APPLICATION {
                            base_tid = Some(cm.title);
                            base_file = Some(path.clone());
                            saw_any = true;
                        } else if cm.kind == PATCH {
                            let app_tid = cm.title & !0x800u64;
                            if base_tid.is_none() {
                                base_tid = Some(app_tid);
                            }
                            update_files.push((cm.version, path.clone()));
                            saw_any = true;
                        } else if cm.kind == 0x82 {
                            dlc_files.push(path.clone());
                            saw_any = true;
                        }
                    }
                    if !saw_any && base_file.is_none() {
                        base_file = Some(path.clone());
                    }
                }
                Err(e) => notes.push(format!("{}: {e}", path.display())),
            },
            Err(e) => notes.push(format!("{}: {e}", path.display())),
        }
    }

    let tid_u64 = base_tid.ok_or_else(|| {
        format!(
            "Could not read Application Title ID from package(s). {}",
            notes.join("; ")
        )
    })?;
    let title_id = format!("{tid_u64:016X}");
    update_files.sort_by_key(|(v, _)| *v);
    let latest_ver = update_files.last().map(|(v, _)| *v).unwrap_or(0);
    let prof = find_profile(req.profiles_dir.as_deref(), &title_id);
    let name = prof
        .as_ref()
        .and_then(|d| read_game_tsv_value(d, "name"))
        .unwrap_or_else(|| {
            base_file
                .as_ref()
                .and_then(|p| p.file_stem())
                .and_then(|s| s.to_str())
                .unwrap_or(&title_id)
                .to_string()
        });

    Ok(InspectResult {
        title_id: title_id.clone(),
        name,
        display_version: "1.0.0".into(),
        package_version: format!("v{latest_ver}"),
        console: console_for_title(&title_id).into(),
        input_kind: "nsp".into(),
        needs_keys: true,
        has_profile: prof.is_some(),
        profile_dir: prof.map(|p| p.to_string_lossy().into_owned()),
        base_file: base_file.map(|p| p.to_string_lossy().into_owned()),
        update_files: update_files
            .into_iter()
            .map(|(_, p)| p.to_string_lossy().into_owned())
            .collect(),
        dlc_files: dlc_files
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        notes,
    })
}
