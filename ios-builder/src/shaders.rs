//! Stages 3 & 4: Shader splitting (`nxb-extract::split`) + Maxwell/Ampere translation to MSL
//! (`nxb-xlate`) + guard tables (`c1_full.tsv`, `cb_extent.tsv`) + packing `b-<chain>.img`
//! (`DMROMFS1` holding `<key><suffix>.metal` and `<key>_b.json` for on-device Apple Metal
//! compilation via `MTLDevice.newLibraryWithSource:`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use nxb_extract::Counter;
use nxb_extract::split::{SplitOutputs, SplitRequest, split};
use nxb_pyjson::{Value, dumps_indent, parse as parse_pyjson};
use nxb_shader::chain;
use nxb_shader::guards::{c1_unproven, cb_row};
use nxb_shader::job::{JobOptions, job_for};
use nxb_xlate::job::Job as XlateJob;
use nxb_xlate::msl::{Context, StageInputs, translate};

use crate::romfs_pack::write_flat_image;

pub struct ShaderBuildOutput {
    pub chain: String,
    pub inputs_digest: String,
    pub shader_img_path: PathBuf,
    pub translated_count: usize,
    pub failed_count: usize,
    pub notes: Vec<String>,
}

/// Reads `shader_facts.tsv` (`<key>\t<json>` lines) into a lookup map.
fn load_shader_facts(path: &Path) -> HashMap<String, Value> {
    let mut map = HashMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return map;
    };
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, json_str)) = line.split_once('\t') {
            if let Ok(val) = parse_pyjson(json_str) {
                map.insert(key.trim().to_string(), val);
            }
        }
    }
    map
}

fn load_key_set(path: &Path) -> HashSet<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return HashSet::new();
    };
    text.lines()
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

/// Scans a `*_rdb.bin` shader package file (`BTCDBTCD` record markers, key at +0x08..+0x10).
fn scan_rdb_records(bytes: &[u8]) -> Vec<(String, usize, usize)> {
    const MAGIC: &[u8; 8] = b"BTCDBTCD";
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 16 <= bytes.len() {
        if &bytes[i..i + 8] == MAGIC {
            starts.push(i);
            i += 8;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let s = starts[idx];
        let e = if idx + 1 < starts.len() {
            starts[idx + 1]
        } else {
            bytes.len()
        };
        if s + 16 <= bytes.len() {
            let key = nxb_model::to_hex(&bytes[s + 8..s + 16]);
            out.push((key, s, e));
        }
    }
    out
}

/// Reads `shader_map.tsv` to map `<ctl_key> -> (<source>, <pc_paired>)`.
fn load_shader_map_meta(path: &Path) -> HashMap<String, (String, String)> {
    let mut map = HashMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return map;
    };
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        // shader_map.tsv columns: hash, stage, source, dm_ctl_sha16, pc_paired, ...
        if cols.len() >= 4 {
            let key = cols[3].trim().to_string();
            let src = cols[2].trim().to_string();
            let paired = cols.get(4).map(|s| s.trim().to_string()).unwrap_or_default();
            if !key.is_empty() {
                map.entry(key).or_insert((src, paired));
            }
        }
    }
    map
}

/// Runs shader splitting + Maxwell/Ampere-to-MSL translation + packs `b-<chain>.img`.
pub fn split_and_translate_shaders<F>(
    version_dirs: &[PathBuf],
    profile_dir: &Path,
    work_dir: &Path,
    game_id: &str,
    chain_override: Option<&str>,
    threads: usize,
    is_cancelled: &dyn Fn() -> bool,
    mut on_progress: F,
) -> Result<ShaderBuildOutput, String>
where
    F: FnMut(&str, u64, u64, &str) + Send,
{
    let sh_dir = work_dir.join("shader");
    let pkg_dir = sh_dir.join("pkg");
    let out_profile = work_dir.join("profile_tables");
    fs::create_dir_all(&pkg_dir).map_err(|e| format!("create {}: {e}", pkg_dir.display()))?;
    fs::create_dir_all(&out_profile)
        .map_err(|e| format!("create {}: {e}", out_profile.display()))?;

    // Copy base profile tables (game.tsv, bf_want.tsv, dual_want.tsv, pso_manifest.tsv, etc.)
    if profile_dir.is_dir() {
        if let Ok(rd) = fs::read_dir(profile_dir) {
            for ent in rd.flatten() {
                let src = ent.path();
                if src.is_file() {
                    let dst = out_profile.join(ent.file_name());
                    let _ = fs::copy(&src, &dst);
                }
            }
        }
    }
    let game_tsv = out_profile.join("game.tsv");
    if !game_tsv.is_file() {
        // Minimal provisional game.tsv when no built-in profile exists
        fs::write(
            &game_tsv,
            format!("id\t{game_id}\npackage\tv0\nmodules\trtld main sdk\nromfs_marker\t.\n"),
        )
        .map_err(|e| format!("write provisional game.tsv: {e}"))?;
    }

    // --- Stage 3: Shader Split ---
    on_progress("shaders", 0, 100, "Scanning RomFS for Switch shaders");
    let split_counter = Arc::new(Counter::default());
    let split_done = Arc::new(AtomicBool::new(false));
    let sc_watch = Arc::clone(&split_counter);
    let sd_watch = Arc::clone(&split_done);

    let split_outputs = SplitOutputs {
        pkg: pkg_dir.clone(),
        map: out_profile.join("shader_map.tsv"),
        facts: out_profile.join("shader_facts.tsv"),
        pairs: out_profile.join("shader_pairs.tsv"),
        pso_pairs: out_profile.join("pso_pairs.tsv"),
    };

    let split_req = SplitRequest {
        versions: version_dirs.to_vec(),
        game_tsv: game_tsv.clone(),
        outputs: split_outputs,
        threads: threads.clamp(1, 4),
        progress: Some(Arc::clone(&split_counter)),
        captured_nros: Vec::new(),
    };

    let mut notes: Vec<String> = Vec::new();
    let split_notes = thread::scope(|s| {
        let worker = s.spawn(|| split(&split_req));
        while !sd_watch.load(Ordering::Relaxed) && !worker.is_finished() {
            let d = sc_watch.done.load(Ordering::Relaxed);
            let t = sc_watch.total.load(Ordering::Relaxed);
            if t > 0 {
                on_progress("shaders", d, t, "Splitting shaders from RomFS");
            }
            thread::sleep(Duration::from_millis(250));
        }
        split_done.store(true, Ordering::Relaxed);
        match worker.join() {
            Ok(Ok((_outputs, log_notes))) => Ok(log_notes),
            Ok(Err(e)) => Err(format!("Shader split failed: {e}")),
            Err(_) => Err("Shader split panicked".to_string()),
        }
    })?;
    notes.extend(split_notes);

    if is_cancelled() {
        return Err("Build cancelled".into());
    }

    // --- Stage 4: Translate Maxwell/Ampere shaders to MSL ---
    let chain_ver = chain_override
        .filter(|s| !s.is_empty())
        .map(|s| s.strip_prefix("b-").unwrap_or(s).to_string())
        .unwrap_or_else(chain::standalone_version);
    let inputs_digest = chain::inputs(&out_profile).unwrap_or_else(|_| "000000000000".to_string());

    let facts_map = load_shader_facts(&out_profile.join("shader_facts.tsv"));
    let dual_want = load_key_set(&out_profile.join("dual_want.tsv"));
    let bf_want = load_key_set(&out_profile.join("bf_want.tsv"));
    let map_meta = load_shader_map_meta(&out_profile.join("shader_map.tsv"));

    // Collect all *_rdb.bin files (process pixel shaders first so vs_pad can read partner varyings)
    let mut rdb_files: Vec<PathBuf> = fs::read_dir(&pkg_dir)
        .map_err(|e| format!("read {}: {e}", pkg_dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with("_rdb.bin"))
        })
        .collect();
    // Order: ps first, then vs, cs, gs, others
    rdb_files.sort_by_key(|p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let rank = if name.starts_with("ps") {
            0
        } else if name.starts_with("vs") {
            1
        } else if name.starts_with("cs") {
            2
        } else {
            3
        };
        (rank, name.to_string())
    });

    // Count total records across all package files
    let mut total_shaders: u64 = 0;
    let mut loaded_rdbs: Vec<(String, Vec<u8>, Vec<(String, usize, usize)>)> = Vec::new();
    for path in &rdb_files {
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let recs = scan_rdb_records(&bytes);
        total_shaders += recs.len() as u64;
        loaded_rdbs.push((fname, bytes, recs));
    }

    let mut img_files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let stamp_text = format!(
        "game\t{}\nchain\tb-{}\ninputs\t{}\nmode\tmsl-source-ios\n",
        game_id.to_uppercase(),
        chain_ver,
        inputs_digest
    );
    img_files.insert("inputs.tsv".to_string(), stamp_text.into_bytes());

    let mut ps_inputs: HashMap<String, StageInputs> = HashMap::new();
    let mut c1_full_keys: Vec<String> = Vec::new();
    let mut cb_extent_rows: Vec<(String, String)> = Vec::new();

    let mut done_shaders: u64 = 0;
    let mut translated_count: usize = 0;
    let mut failed_count: usize = 0;
    let job_opts = JobOptions::default();

    for (fname, bytes, recs) in &loaded_rdbs {
        for (key, start, end) in recs {
            if is_cancelled() {
                return Err("Build cancelled".into());
            }
            done_shaders += 1;
            if done_shaders == 1 || done_shaders % 25 == 0 || done_shaders == total_shaders {
                on_progress(
                    "shaders",
                    done_shaders,
                    total_shaders.max(1),
                    &format!("Translating shaders ({done_shaders}/{total_shaders})"),
                );
            }

            let rec = &bytes[*start..*end];
            let fact = facts_map.get(key);
            let job_res = job_for(key, fname, rec, fact, "", job_opts);
            let built_job = match job_res {
                Ok(j) => j,
                Err(_) => {
                    failed_count += 1;
                    continue;
                }
            };
            let xjob = match XlateJob::from_value(&built_job.json) {
                Ok(j) => j,
                Err(_) => {
                    failed_count += 1;
                    continue;
                }
            };

            let (src_label, pc_paired) = map_meta
                .get(key)
                .cloned()
                .unwrap_or_else(|| (format!("{fname}#0"), String::new()));

            let partner_slice: Vec<StageInputs> = if xjob.stage == "vs" && !pc_paired.is_empty() {
                ps_inputs.get(&pc_paired).cloned().into_iter().collect()
            } else {
                Vec::new()
            };

            let ctx = Context {
                chain: &chain_ver,
                source: src_label,
                pc_paired: &pc_paired,
                partners: &partner_slice,
                no_facts: fact.is_none(),
                dual_source: dual_want.contains(key),
                fetch_outputs_only: bf_want.contains(key),
            };

            match translate(&xjob, &built_job.code, &ctx) {
                Ok(tr) => {
                    if tr.stage == "ps" {
                        ps_inputs.insert(key.clone(), tr.inputs.clone());
                    }
                    for lib in &tr.libraries {
                        let msl_name = format!("{key}{}.metal", lib.suffix);
                        img_files.insert(msl_name, lib.msl.as_bytes().to_vec());

                        if let Some(ref refl) = lib.reflection {
                            let val = refl.to_value();
                            if lib.suffix == "_b" {
                                if c1_unproven(&lib.msl, Some(&val)) {
                                    c1_full_keys.push(key.clone());
                                }
                                if let Some(row) = cb_row(&lib.msl, &val) {
                                    cb_extent_rows.push((key.clone(), row));
                                }
                            }
                            let json_text = dumps_indent(&val, 1);
                            let json_name = format!("{key}{}.json", lib.suffix);
                            img_files.insert(json_name, json_text.into_bytes());
                        }
                    }
                    translated_count += 1;
                }
                Err(_) => {
                    failed_count += 1;
                }
            }
        }
    }

    // Write c1_full.tsv and cb_extent.tsv with matching chain/inputs stamp header
    let header_line = format!(
        "# chain b-{} inputs {} shaders {}\n",
        chain_ver, inputs_digest, translated_count
    );

    c1_full_keys.sort();
    c1_full_keys.dedup();
    let mut c1_text = header_line.clone();
    for k in &c1_full_keys {
        c1_text.push_str(k);
        c1_text.push('\n');
    }
    fs::write(out_profile.join("c1_full.tsv"), c1_text)
        .map_err(|e| format!("write c1_full.tsv: {e}"))?;

    cb_extent_rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut cb_text = header_line;
    for (k, row) in &cb_extent_rows {
        cb_text.push_str(k);
        cb_text.push('\t');
        cb_text.push_str(row);
        cb_text.push('\n');
    }
    fs::write(out_profile.join("cb_extent.tsv"), cb_text)
        .map_err(|e| format!("write cb_extent.tsv: {e}"))?;

    // Pack b-<chain>.img (DMROMFS1)
    on_progress("shaders", total_shaders.max(1), total_shaders.max(1), "Packing shader library image");
    let img_path = sh_dir.join(format!("b-{chain_ver}.img"));
    write_flat_image(&img_path, &img_files)?;

    notes.push(format!(
        "Translated {translated_count} shaders to MSL ({failed_count} skipped)."
    ));

    Ok(ShaderBuildOutput {
        chain: format!("b-{chain_ver}"),
        inputs_digest,
        shader_img_path: img_path,
        translated_count,
        failed_count,
        notes,
    })
}
