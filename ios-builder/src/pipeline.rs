//! End-to-end on-device build pipeline for iOS / iPadOS 26+.
//!
//! Produces:
//! - RomFS placed at `<documents>/games/<title_id>/romfs.img` (plus optional `aoc/`)
//! - Either:
//!   - `mode == "jit"`: Direct-run bundle at `<documents>/BuiltGames/<title_id>/` (`loader: "JIT"`)
//!     playable immediately in `DmShell` whenever JIT (StikDebug / TrollStore) is active.
//!   - `mode == "framework"` or `"hybrid"`: Synthesizes a signed-ready ARM64 iOS Mach-O
//!     `DmGame<title_id>.framework` (`loader: "FR"`) under `<documents>/BuiltFrameworks/`
//!     ready for on-device IPA packing & SideStore / LiveContainer installation.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::extract::extract_game;
use crate::inspect::{InspectRequest, inspect};
use crate::macho_fw::synthesize_game_dylib;
use crate::rewrite::rewrite_modules;
use crate::romfs_pack::romfs_identity;
use crate::shaders::split_and_translate_shaders;

#[derive(Debug, Deserialize)]
pub struct BuildRequest {
    pub input_path: String,
    #[serde(default)]
    pub keys_path: Option<String>,
    #[serde(default)]
    pub update_paths: Vec<String>,
    #[serde(default)]
    pub profiles_dir: Option<String>,
    #[serde(default)]
    pub patch_table_path: Option<String>,
    /// Output root: typically the app's `Documents/` folder.
    pub documents_dir: String,
    /// Temporary scratch/work root (e.g., `Library/Caches/NXBuilder/<id>`).
    pub work_dir: String,
    /// Running shell's `DMSH_CHAIN` (e.g. `b-1a2b3c4d` or `1a2b3c4d`).
    #[serde(default)]
    pub chain: Option<String>,
    /// Execution mode: `"jit"`, `"framework"`, or `"hybrid"` (writes both JIT bundle and FR framework).
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub threads: Option<usize>,
}

fn default_mode() -> String {
    "hybrid".to_string()
}

#[derive(Debug, Serialize)]
pub struct BuildResult {
    pub title_id: String,
    pub name: String,
    pub display_version: String,
    pub package_version: String,
    pub console: String,
    pub chain: String,
    pub loader: String,
    pub romfs_path: String,
    pub romfs_identity: String,
    pub jit_bundle_dir: Option<String>,
    pub framework_dir: Option<String>,
    pub shader_img_path: String,
    pub shaders_translated: usize,
    pub shaders_failed: usize,
    pub notes: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct SynthesizeFrameworkRequest {
    pub patched_dir: String,
    pub modules: Vec<String>,
    pub title_id: String,
    pub name: String,
    pub display_version: String,
    pub package_version: String,
    pub chain: String,
    pub romfs_marker: String,
    pub romfs_identity: String,
    pub console: String,
    pub profile_tables_dir: String,
    pub shader_img_path: String,
    #[serde(default)]
    pub icon_path: Option<String>,
    pub out_framework_dir: String,
}

#[derive(Debug, Serialize)]
pub struct SynthesizeFrameworkResult {
    pub framework_dir: String,
    pub dylib_path: String,
    pub dylib_bytes: usize,
}

#[derive(Debug, Serialize)]
pub struct ProgressEvent<'a> {
    pub stage: &'a str,
    pub step: &'a str,
    pub done: u64,
    pub total: u64,
    pub fraction: f64,
    pub message: &'a str,
}

fn read_tsv_key(tsv: &Path, key: &str) -> Option<String> {
    let text = fs::read_to_string(tsv).ok()?;
    for line in text.lines() {
        let s = line.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        let mut parts = s.splitn(2, '\t');
        if parts.next().map(str::trim) == Some(key) {
            return parts.next().map(|v| v.trim().to_string());
        }
    }
    None
}

fn write_default_launcher_json(dst: &Path, title_id: &str, name: &str) -> Result<(), String> {
    let payload = serde_json::json!({
        "game": title_id,
        "name": name,
        "language": "en-US",
        "settings": [
            {
                "section": "Display",
                "env": "DM_OPMODE",
                "label": "Console mode",
                "kind": "choice",
                "default": "1",
                "options": [
                    { "value": "1", "label": "Docked" },
                    { "value": "0", "label": "Handheld" }
                ]
            },
            {
                "section": "Display",
                "env": "DM_FPS_TARGET",
                "label": "Frame rate",
                "kind": "choice",
                "default": "0",
                "options": [
                    { "value": "0", "label": "Default" },
                    { "value": "30", "label": "30 fps" },
                    { "value": "60", "label": "60 fps" }
                ]
            },
            {
                "section": "Display",
                "env": "DM_SHOW_FPS",
                "label": "Show FPS",
                "kind": "toggle",
                "default": "0",
                "on": "1",
                "off": "0"
            }
        ]
    });
    let text = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
    fs::write(dst, text).map_err(|e| format!("write {}: {e}", dst.display()))
}

fn write_framework_info_plist(dst: &Path, fw_name: &str, bundle_id: &str, name: &str, version: &str) -> Result<(), String> {
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>{name}</string>
	<key>CFBundleExecutable</key>
	<string>{fw_name}</string>
	<key>CFBundleIdentifier</key>
	<string>{bundle_id}</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>{fw_name}</string>
	<key>CFBundlePackageType</key>
	<string>FMWK</string>
	<key>CFBundleShortVersionString</key>
	<string>{version}</string>
	<key>CFBundleSupportedPlatforms</key>
	<array>
		<string>iPhoneOS</string>
	</array>
	<key>CFBundleVersion</key>
	<string>{version}</string>
	<key>MinimumOSVersion</key>
	<string>26.0</string>
	<key>UIDeviceFamily</key>
	<array>
		<integer>1</integer>
		<integer>2</integer>
	</array>
</dict>
</plist>
"#
    );
    fs::write(dst, xml).map_err(|e| format!("write {}: {e}", dst.display()))
}

fn copy_dm_tables(patched_dir: &Path, profile_tables_dir: &Path, dm_dst: &Path, include_bins: bool) -> Result<(), String> {
    fs::create_dir_all(dm_dst).map_err(|e| format!("create {}: {e}", dm_dst.display()))?;
    if let Ok(rd) = fs::read_dir(patched_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            if !p.is_file() {
                continue;
            }
            let name = ent.file_name().to_string_lossy().into_owned();
            let wanted = name.ends_with(".fixups.tsv")
                || name.ends_with(".gates.tsv")
                || name.ends_with(".cuts.tsv")
                || name.ends_with(".obs.tsv")
                || name == "nro.tsv"
                || (include_bins && name.ends_with(".patched.bin"));
            if wanted {
                fs::copy(&p, dm_dst.join(&name))
                    .map_err(|e| format!("copy {}: {e}", p.display()))?;
            }
        }
    }
    for tbl in [
        "shader_map.tsv",
        "pso_manifest.tsv",
        "c1_full.tsv",
        "cb_extent.tsv",
        "shader_pairs.tsv",
        "pso_pairs.tsv",
    ] {
        let src = profile_tables_dir.join(tbl);
        if src.is_file() {
            fs::copy(&src, dm_dst.join(tbl))
                .map_err(|e| format!("copy {}: {e}", src.display()))?;
        }
    }
    Ok(())
}

fn write_game_manifest(
    dst: &Path,
    title_id: &str,
    name: &str,
    display_version: &str,
    package_version: &str,
    modules: &[String],
    chain: &str,
    loader: &str,
    fw_name: &str,
    romfs_marker: &str,
    romfs_id: &str,
    console: &str,
) -> Result<(), String> {
    let manifest = serde_json::json!({
        "schema": 1,
        "title_id": title_id,
        "name": name,
        "display_version": display_version,
        "package_version": package_version,
        "modules": modules,
        "nro_count": 0,
        "chain": chain,
        "loader": loader,
        "framework": format!("{fw_name}.framework"),
        "framework_executable": fw_name,
        "image_marker": "dmgame_image_marker",
        "profile": "profile.tsv",
        "shader_map": "dm/shader_map.tsv",
        "launcher": "dm/launcher.json",
        "romfs_marker": romfs_marker,
        "romfs_identity": romfs_id,
        "min_os": "26.0",
        "console": console,
        "built_by": "NX2Apple iOS On-Device Builder"
    });
    let text = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
    fs::write(dst, text).map_err(|e| format!("write {}: {e}", dst.display()))
}

pub fn synthesize_framework(req: &SynthesizeFrameworkRequest) -> Result<SynthesizeFrameworkResult, String> {
    let tid = req.title_id.to_uppercase();
    let fw_name = format!("DmGame{tid}");
    let fw_dir = PathBuf::from(&req.out_framework_dir).join(format!("{fw_name}.framework"));
    let _ = fs::remove_dir_all(&fw_dir);
    fs::create_dir_all(&fw_dir).map_err(|e| format!("create {}: {e}", fw_dir.display()))?;

    let bundle_id = format!("org.nxnative.{}.DmGame", tid.to_lowercase());
    let dylib_path = fw_dir.join(&fw_name);
    let dylib_bytes = synthesize_game_dylib(
        Path::new(&req.patched_dir),
        &req.modules,
        &fw_name,
        &bundle_id,
        &dylib_path,
    )?;

    let dm_dst = fw_dir.join("dm");
    copy_dm_tables(
        Path::new(&req.patched_dir),
        Path::new(&req.profile_tables_dir),
        &dm_dst,
        false,
    )?;

    let prof_src = Path::new(&req.profile_tables_dir).join("game.tsv");
    if prof_src.is_file() {
        fs::copy(&prof_src, fw_dir.join("profile.tsv"))
            .map_err(|e| format!("copy profile.tsv: {e}"))?;
    }

    let launcher_src = Path::new(&req.profile_tables_dir).join("launcher.json");
    if launcher_src.is_file() {
        fs::copy(&launcher_src, dm_dst.join("launcher.json"))
            .map_err(|e| format!("copy launcher.json: {e}"))?;
    } else {
        write_default_launcher_json(&dm_dst.join("launcher.json"), &tid, &req.name)?;
    }

    let msl_dst = fw_dir.join("msl");
    fs::create_dir_all(&msl_dst).map_err(|e| format!("create {}: {e}", msl_dst.display()))?;
    let shader_src = Path::new(&req.shader_img_path);
    if shader_src.is_file() {
        let img_name = shader_src
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("shaders.img");
        fs::copy(shader_src, msl_dst.join(img_name))
            .map_err(|e| format!("copy shader img: {e}"))?;
    }

    if let Some(ref icon_p) = req.icon_path {
        let p = Path::new(icon_p);
        if p.is_file() {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("jpg");
            let _ = fs::copy(p, fw_dir.join(format!("icon.{ext}")));
        }
    }

    write_framework_info_plist(&fw_dir.join("Info.plist"), &fw_name, &bundle_id, &req.name, &req.display_version)?;
    write_game_manifest(
        &fw_dir.join("game.manifest.json"),
        &tid,
        &req.name,
        &req.display_version,
        &req.package_version,
        &req.modules,
        &req.chain,
        "FR",
        &fw_name,
        &req.romfs_marker,
        &req.romfs_identity,
        &req.console,
    )?;

    Ok(SynthesizeFrameworkResult {
        framework_dir: fw_dir.to_string_lossy().into_owned(),
        dylib_path: dylib_path.to_string_lossy().into_owned(),
        dylib_bytes,
    })
}

pub fn run_build<F>(
    req: &BuildRequest,
    is_cancelled: &dyn Fn() -> bool,
    mut emit: F,
) -> Result<BuildResult, String>
where
    F: FnMut(ProgressEvent<'_>) + Send,
{
    let mut notes = Vec::new();
    let threads = req.threads.unwrap_or(2).clamp(1, 4);

    // 0. Inspect input
    emit(ProgressEvent {
        stage: "extract",
        step: "inspect",
        done: 0,
        total: 100,
        fraction: 0.02,
        message: "Inspecting game package",
    });
    let inspected = inspect(&InspectRequest {
        input_path: req.input_path.clone(),
        keys_path: req.keys_path.clone(),
        profiles_dir: req.profiles_dir.clone(),
    })?;
    notes.extend(inspected.notes.clone());

    let base_file = PathBuf::from(
        inspected
            .base_file
            .as_deref()
            .unwrap_or(&req.input_path),
    );
    let mut updates: Vec<PathBuf> = inspected.update_files.iter().map(PathBuf::from).collect();
    for extra in &req.update_paths {
        let p = PathBuf::from(extra);
        if p.is_file() && !updates.contains(&p) {
            updates.push(p);
        }
    }

    let work_dir = PathBuf::from(&req.work_dir).join(&inspected.title_id);
    fs::create_dir_all(&work_dir).map_err(|e| format!("create {}: {e}", work_dir.display()))?;

    // 1. Extract
    let extracted = extract_game(
        &base_file,
        &updates,
        req.keys_path.as_deref().map(Path::new),
        &work_dir,
        &inspected.title_id,
        &inspected.name,
        threads,
        |done, total, msg| {
            let frac = if total > 0 {
                (done as f64 / total as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            emit(ProgressEvent {
                stage: "extract",
                step: "extract",
                done,
                total,
                fraction: frac,
                message: msg,
            });
        },
    )?;

    if is_cancelled() {
        return Err("Build cancelled".into());
    }

    // 2. Rewrite ARM64 NSO modules
    let patched_dir = work_dir.join(format!("patched_{}", extracted.package_version));
    let modules = rewrite_modules(
        &extracted.exefs_dir,
        &patched_dir,
        &extracted.title_id,
        req.patch_table_path.as_deref().map(Path::new),
        |done, total, msg| {
            let frac = if total > 0 {
                (done as f64 / total as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            emit(ProgressEvent {
                stage: "rewrite",
                step: "rewrite",
                done,
                total,
                fraction: frac,
                message: msg,
            });
        },
    )?;

    if is_cancelled() {
        return Err("Build cancelled".into());
    }

    // 3 & 4. Split + translate shaders to MSL & pack b-<chain>.img
    let profile_dir = inspected
        .profile_dir
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| work_dir.join("profile_empty"));

    let shader_out = split_and_translate_shaders(
        &extracted.version_dirs,
        &profile_dir,
        &work_dir,
        &extracted.title_id,
        req.chain.as_deref(),
        threads,
        is_cancelled,
        |stage, done, total, msg| {
            let frac = if total > 0 {
                (done as f64 / total as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            emit(ProgressEvent {
                stage,
                step: "shaders",
                done,
                total,
                fraction: frac,
                message: msg,
            });
        },
    )?;
    notes.extend(shader_out.notes.clone());

    let profile_tables_dir = work_dir.join("profile_tables");
    let romfs_marker = read_tsv_key(&profile_tables_dir.join("game.tsv"), "romfs_marker")
        .unwrap_or_else(|| ".".to_string());

    // 5. Place RomFS.img into Documents/games/<title_id>/romfs.img
    let docs = PathBuf::from(&req.documents_dir);
    let game_data_dir = docs.join("games").join(&extracted.title_id);
    fs::create_dir_all(&game_data_dir)
        .map_err(|e| format!("create {}: {e}", game_data_dir.display()))?;
    let final_romfs = game_data_dir.join("romfs.img");
    if extracted.romfs_img.is_file() {
        emit(ProgressEvent {
            stage: "pack",
            step: "romfs",
            done: 0,
            total: 1,
            fraction: 0.2,
            message: "Installing romfs.img into game data folder",
        });
        // Prefer rename (O(1) on same APFS volume), fall back to copy
        if fs::rename(&extracted.romfs_img, &final_romfs).is_err() {
            fs::copy(&extracted.romfs_img, &final_romfs)
                .map_err(|e| format!("copy romfs.img: {e}"))?;
        }
    }

    let romfs_id = if final_romfs.is_file() {
        romfs_identity(
            &final_romfs,
            &extracted.title_id,
            &extracted.display_version,
            &extracted.package_version,
        )
        .unwrap_or_default()
    } else {
        String::new()
    };

    // 6. Write JIT direct-run bundle (Documents/BuiltGames/<title_id>/) and/or FR Mach-O framework
    let mode_lower = req.mode.to_ascii_lowercase();
    let want_jit = matches!(mode_lower.as_str(), "jit" | "hybrid");
    let want_fw = matches!(mode_lower.as_str(), "framework" | "hybrid");

    let mut jit_bundle_dir_out: Option<String> = None;
    let mut framework_dir_out: Option<String> = None;

    if want_jit {
        emit(ProgressEvent {
            stage: "pack",
            step: "jit-bundle",
            done: 0,
            total: 1,
            fraction: 0.5,
            message: "Writing JIT direct-run game bundle",
        });
        let bundle_dir = docs.join("BuiltGames").join(&extracted.title_id);
        let fw_name = format!("DmGame{}", extracted.title_id);
        let fw_stub = bundle_dir.join(format!("{fw_name}.framework"));
        let _ = fs::remove_dir_all(&bundle_dir);
        fs::create_dir_all(&fw_stub)
            .map_err(|e| format!("create {}: {e}", fw_stub.display()))?;

        let dm_dst = fw_stub.join("dm");
        copy_dm_tables(&patched_dir, &profile_tables_dir, &dm_dst, true)?;
        if profile_tables_dir.join("game.tsv").is_file() {
            fs::copy(profile_tables_dir.join("game.tsv"), fw_stub.join("profile.tsv"))
                .map_err(|e| format!("copy profile.tsv: {e}"))?;
        }
        let launcher_src = profile_tables_dir.join("launcher.json");
        if launcher_src.is_file() {
            fs::copy(&launcher_src, dm_dst.join("launcher.json"))
                .map_err(|e| format!("copy launcher.json: {e}"))?;
        } else {
            write_default_launcher_json(&dm_dst.join("launcher.json"), &extracted.title_id, &extracted.name)?;
        }

        let msl_dst = fw_stub.join("msl");
        fs::create_dir_all(&msl_dst).map_err(|e| format!("create msl: {e}"))?;
        if shader_out.shader_img_path.is_file() {
            let fname = shader_out
                .shader_img_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("shaders.img");
            fs::copy(&shader_out.shader_img_path, msl_dst.join(fname))
                .map_err(|e| format!("copy shader img: {e}"))?;
        }
        if let Some(ref icon_p) = extracted.icon_path {
            let ext = icon_p.extension().and_then(|e| e.to_str()).unwrap_or("jpg");
            let _ = fs::copy(icon_p, bundle_dir.join(format!("icon.{ext}")));
            let _ = fs::copy(icon_p, fw_stub.join(format!("icon.{ext}")));
        }
        write_game_manifest(
            &bundle_dir.join("game.manifest.json"),
            &extracted.title_id,
            &extracted.name,
            &extracted.display_version,
            &extracted.package_version,
            &modules,
            &shader_out.chain,
            "JIT",
            &fw_name,
            &romfs_marker,
            &romfs_id,
            &inspected.console,
        )?;
        jit_bundle_dir_out = Some(bundle_dir.to_string_lossy().into_owned());
    }

    if want_fw {
        emit(ProgressEvent {
            stage: "framework",
            step: "macho",
            done: 0,
            total: 1,
            fraction: 0.75,
            message: "Synthesizing ARM64 iOS game framework (no-JIT)",
        });
        let fw_root = docs.join("BuiltFrameworks");
        let syn = synthesize_framework(&SynthesizeFrameworkRequest {
            patched_dir: patched_dir.to_string_lossy().into_owned(),
            modules: modules.clone(),
            title_id: extracted.title_id.clone(),
            name: extracted.name.clone(),
            display_version: extracted.display_version.clone(),
            package_version: extracted.package_version.clone(),
            chain: shader_out.chain.clone(),
            romfs_marker: romfs_marker.clone(),
            romfs_identity: romfs_id.clone(),
            console: inspected.console.clone(),
            profile_tables_dir: profile_tables_dir.to_string_lossy().into_owned(),
            shader_img_path: shader_out.shader_img_path.to_string_lossy().into_owned(),
            icon_path: extracted
                .icon_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            out_framework_dir: fw_root.to_string_lossy().into_owned(),
        })?;
        framework_dir_out = Some(syn.framework_dir);
    }

    emit(ProgressEvent {
        stage: "pack",
        step: "done",
        done: 1,
        total: 1,
        fraction: 1.0,
        message: "Build complete",
    });

    Ok(BuildResult {
        title_id: extracted.title_id,
        name: extracted.name,
        display_version: extracted.display_version,
        package_version: extracted.package_version,
        console: inspected.console,
        chain: shader_out.chain,
        loader: if want_jit { "JIT".into() } else { "FR".into() },
        romfs_path: final_romfs.to_string_lossy().into_owned(),
        romfs_identity: romfs_id,
        jit_bundle_dir: jit_bundle_dir_out,
        framework_dir: framework_dir_out,
        shader_img_path: shader_out.shader_img_path.to_string_lossy().into_owned(),
        shaders_translated: shader_out.translated_count,
        shaders_failed: shader_out.failed_count,
        notes,
    })
}
