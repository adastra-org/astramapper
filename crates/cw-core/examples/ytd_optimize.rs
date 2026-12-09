//! Texture recompression for loose `.ytd` files, with the same safety net as
//! `yft_optimize`: plan, verify a candidate by re-reading it, back up with
//! sha256 + manifest, replace atomically, roll back.
//!
//! The recompressor itself is *not* in this crate: cw-core is read-only and
//! there is no RAGE texture writer or `texconv` in this environment. So the
//! flow is split at the seam the issue names:
//!
//! 1. `plan` audits the dictionary and writes the downscale plan (body
//!    textures to 2048, interior to 1024) with an estimated saving. Nothing
//!    is touched.
//! 2. The candidate is produced outside (extract DDS, downscale + recompress
//!    BC1/BC3/BC7 with texconv, regenerate mips, repack) — the manual step
//!    until a writer lands, documented in `docs/vehicle-tools.md`.
//! 3. `optimize --candidate <file> --apply` re-reads the candidate with
//!    cw-core, checks every planned texture is present and no texture grew,
//!    and only then backs up + replaces + manifests. `rollback` restores.
//!
//! ```text
//! ytd_optimize plan car.ytd --out-dir out [--body-max 2048] [--interior-max 1024]
//! ytd_optimize optimize car.ytd --candidate car-small.ytd --out-dir out \
//!     --backup-dir backups --apply
//! ytd_optimize rollback backups/car.<ts>.manifest.json [--force]
//! ```
//!
//! Without `--apply` nothing outside `--out-dir` is touched. Without
//! `--candidate`, `optimize` is the plan and says so: it will not invent a
//! recompressor, and `--apply` without a candidate is an error.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cw_core::filetype::FileKind;
use cw_core::loose::load_loose;
use cw_core::resources::{read_textures, Texture};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

type Res<T> = Result<T, String>;

const DEFAULT_BODY_MAX: u16 = 2048;
const DEFAULT_INTERIOR_MAX: u16 = 1024;

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn atomic_replace(dest: &Path, bytes: &[u8]) -> Res<()> {
    let tmp = dest.with_extension("ytd.tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, dest).map_err(|e| format!("replace {}: {e}", dest.display()))
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn load_ytd(path: &Path) -> Res<(Vec<u8>, Vec<Texture>)> {
    let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let (data, system) = load_loose(path).map_err(|(_, m)| m)?;
    let dict = read_textures(FileKind::Texture, &data, system)
        .map_err(|e| format!("{} does not read as a .ytd: {e}", path.display()))?;
    Ok((bytes, dict.textures))
}

// --------------------------------------------------------------------- plan

/// Which downscale cap a texture gets, by name. Interior/meticulous surfaces
/// (cabin, dash, seats) hide at 1024; bodywork and everything else at 2048.
/// Name tokens, not shader data: the dictionary alone does not say which part
/// of the car a texture belongs to, and guessing from the name is the same
/// classification the rest of the audit tooling makes.
fn part_of(name: &str) -> &'static str {
    let n = name.to_lowercase();
    const INTERIOR: &[&str] = &[
        "interior",
        "_int_",
        "int_",
        "_in_",
        "cabin",
        "cockpit",
        "dashboard",
        "dash_",
        "_dash",
        "seat",
        "inside",
    ];
    if INTERIOR.iter().any(|t| n.contains(t)) {
        "interior"
    } else {
        "body"
    }
}

/// Target dimensions for a `w`x`h` texture under a largest-side cap, aspect
/// preserved. At or under the cap, unchanged. Never below one 4x4 block.
fn target_dims(w: u16, h: u16, cap: u16) -> (u16, u16) {
    let max_side = w.max(h);
    if max_side == 0 || max_side <= cap {
        return (w, h);
    }
    let scale = cap as f64 / max_side as f64;
    let tw = ((w as f64 * scale).round() as u32)
        .max(4)
        .min(u16::MAX as u32) as u16;
    let th = ((h as f64 * scale).round() as u32)
        .max(4)
        .min(u16::MAX as u32) as u16;
    (tw, th)
}

#[derive(Clone)]
struct PlanRow {
    name: String,
    part: &'static str,
    w: u16,
    h: u16,
    target_w: u16,
    target_h: u16,
    format: String,
    levels: u8,
    bytes: usize,
    est_bytes_after: usize,
}

fn plan_rows(textures: &[Texture], body_max: u16, interior_max: u16) -> Vec<PlanRow> {
    textures
        .iter()
        .map(|t| {
            let name = t
                .name
                .clone()
                .unwrap_or_else(|| format!("{:08x}", t.name_hash));
            let part = part_of(&name);
            let cap = if part == "interior" {
                interior_max
            } else {
                body_max
            };
            let (target_w, target_h) = target_dims(t.width, t.height, cap);
            let est = if t.width == 0 || t.height == 0 {
                t.data.len()
            } else {
                (t.data.len() as f64 * (target_w as f64 * target_h as f64)
                    / (t.width as f64 * t.height as f64))
                    .round() as usize
            };
            PlanRow {
                name,
                part,
                w: t.width,
                h: t.height,
                target_w,
                target_h,
                format: t
                    .format
                    .map(|f| f.label().to_string())
                    .unwrap_or_else(|| format!("raw:{:#x}", t.format_raw)),
                levels: t.levels,
                bytes: t.data.len(),
                est_bytes_after: est,
            }
        })
        .collect()
}

struct Report<'a> {
    out_dir: &'a Path,
    name: &'a str,
    input: &'a Path,
    sha_before: &'a str,
    sha_after: Option<&'a str>,
    bytes_before: usize,
    bytes_after: Option<usize>,
    rows: &'a [PlanRow],
    problems: &'a [String],
    params: Value,
}

fn write_report(rep: &Report<'_>) -> Res<()> {
    let Report {
        out_dir,
        name,
        input,
        sha_before,
        sha_after,
        bytes_before,
        bytes_after,
        rows,
        problems,
        params,
    } = rep;
    let (name, input, sha_before, bytes_before, rows, problems, params) = (
        *name,
        *input,
        *sha_before,
        *bytes_before,
        *rows,
        *problems,
        params.clone(),
    );
    let sha_after = *sha_after;
    let bytes_after = *bytes_after;
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let ok = problems.is_empty();
    let json_rows: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "name": r.name, "part": r.part,
                "w": r.w, "h": r.h, "targetW": r.target_w, "targetH": r.target_h,
                "format": r.format, "levels": r.levels, "bytes": r.bytes,
                "estBytesAfter": r.est_bytes_after,
                "action": if (r.target_w, r.target_h) == (r.w, r.h) { "keep" } else { "downscale" },
            })
        })
        .collect();
    let total_before: usize = rows.iter().map(|r| r.bytes).sum();
    let total_est: usize = rows.iter().map(|r| r.est_bytes_after).sum();
    let report = json!({
        "tool": "ytd_optimize 0.1",
        "input": input.display().to_string(),
        "sha256_before": sha_before,
        "sha256_after": sha_after,
        "bytes_before": bytes_before,
        "bytes_after": bytes_after,
        "params": params,
        "texture_bytes_before": total_before,
        "texture_bytes_est_after": total_est,
        "rows": json_rows,
        "verification": { "ok": ok, "problems": problems },
    });
    std::fs::write(
        out_dir.join(format!("{name}.report.json")),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .map_err(|e| e.to_string())?;

    let mut md = format!(
        "# {name}\n\nfile {bytes_before} bytes -> {} bytes  |  verification: {}\n\n| texture | part | size | target | format | bytes | est. after |\n|---|---|---|---|---|---:|---:|\n",
        bytes_after.map(|b| b.to_string()).unwrap_or_else(|| "?".into()),
        if ok { "ok" } else { "FAILED" },
    );
    for r in rows {
        md.push_str(&format!(
            "| {} | {} | {}x{} | {}x{} | {} | {} | {} |\n",
            r.name, r.part, r.w, r.h, r.target_w, r.target_h, r.format, r.bytes, r.est_bytes_after
        ));
    }
    if !problems.is_empty() {
        md.push_str("\nProblems:\n");
        for p in problems {
            md.push_str(&format!("- {p}\n"));
        }
    }
    std::fs::write(out_dir.join(format!("{name}.report.md")), &md).map_err(|e| e.to_string())?;
    println!("{md}");
    Ok(())
}

// ------------------------------------------------------------------ verify

/// Re-read verification: the candidate must carry the same texture names and
/// no texture may be larger, in either dimension, than the original. A
/// candidate that fails here is never applied.
fn verify_candidate(original: &[Texture], candidate: &[Texture]) -> Vec<String> {
    let mut problems = Vec::new();
    if original.len() != candidate.len() {
        problems.push(format!(
            "texture count {} -> {}",
            original.len(),
            candidate.len()
        ));
    }
    let mut by_name: BTreeMap<String, &Texture> = BTreeMap::new();
    for t in candidate {
        let key = t
            .name
            .clone()
            .unwrap_or_else(|| format!("{:08x}", t.name_hash));
        by_name.insert(key.to_lowercase(), t);
    }
    for t in original {
        let key = t
            .name
            .clone()
            .unwrap_or_else(|| format!("{:08x}", t.name_hash));
        match by_name.get(&key.to_lowercase()) {
            None => problems.push(format!("{key}: missing from the candidate")),
            Some(c) => {
                if c.width > t.width || c.height > t.height {
                    problems.push(format!(
                        "{key}: grew {}x{} -> {}x{}",
                        t.width, t.height, c.width, c.height
                    ));
                }
                if !c.is_decodable() {
                    // A kept texture that no longer decodes would render grey;
                    // refuse rather than discover that in game.
                    problems.push(format!("{key}: candidate texture is not decodable"));
                }
            }
        }
    }
    problems
}

// ------------------------------------------------------- backup and rollback

/// Back the target up, manifest it, and atomically install the candidate.
/// The manifest is the rollback contract, same shape as `yft_optimize`'s:
/// target, backup, sha256 before/after. Returns without touching the target
/// if the backup (just written or already present) does not hash back to the
/// original.
fn install_candidate(
    target: &Path,
    candidate_bytes: &[u8],
    backup_dir: &Path,
    report_path: &Path,
) -> Res<PathBuf> {
    let original = std::fs::read(target).map_err(|e| format!("read {}: {e}", target.display()))?;
    let sha_before = sha256_hex(&original);
    let sha_after = sha256_hex(candidate_bytes);
    let name = target
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("texture")
        .to_string();

    std::fs::create_dir_all(backup_dir).map_err(|e| e.to_string())?;
    let backup_path = backup_dir.join(format!("{name}.{}.orig.ytd", &sha_before[..12]));
    if !backup_path.exists() {
        std::fs::write(&backup_path, &original).map_err(|e| e.to_string())?;
    }
    let readback = std::fs::read(&backup_path).map_err(|e| e.to_string())?;
    if sha256_hex(&readback) != sha_before {
        return Err("backup does not match the original: original left untouched".into());
    }

    let manifest = json!({
        "version": 1,
        "created": now_secs(),
        "target": target.canonicalize().unwrap_or_else(|_| target.to_path_buf()).display().to_string(),
        "backup": backup_path.canonicalize().unwrap_or_else(|_| backup_path.clone()).display().to_string(),
        "sha256_before": sha_before,
        "sha256_after": sha_after,
        "report": report_path.display().to_string(),
    });
    let manifest_path = backup_dir.join(format!("{name}.{}.manifest.json", now_secs()));
    std::fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .map_err(|e| e.to_string())?;

    atomic_replace(target, candidate_bytes)?;
    println!(
        "applied. backup {}\nrollback: ytd_optimize rollback \"{}\"",
        backup_path.display(),
        manifest_path.display()
    );
    Ok(manifest_path)
}

/// Restore the original from a manifest. Refuses when the backup no longer
/// matches its hash, or the target changed since the optimization (`--force`
/// overrides the second, never narrow the first).
fn rollback_manifest(manifest_path: &Path, force: bool) -> Res<()> {
    let m: Value =
        serde_json::from_slice(&std::fs::read(manifest_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let target = PathBuf::from(m["target"].as_str().ok_or("manifest has no target")?);
    let backup = PathBuf::from(m["backup"].as_str().ok_or("manifest has no backup")?);
    let want_before = m["sha256_before"]
        .as_str()
        .ok_or("manifest has no sha256_before")?;
    let want_after = m["sha256_after"]
        .as_str()
        .ok_or("manifest has no sha256_after")?;

    let saved = std::fs::read(&backup).map_err(|e| format!("backup missing or unreadable: {e}"))?;
    if sha256_hex(&saved) != want_before {
        return Err("backup file no longer matches its recorded hash: refusing to restore".into());
    }
    let current = std::fs::read(&target).map_err(|e| format!("target unreadable: {e}"))?;
    let cur = sha256_hex(&current);
    if cur == want_before {
        println!("already at the original version");
        return Ok(());
    }
    if cur != want_after && !force {
        return Err(format!(
            "{} changed since the optimization (sha256 {}): use --force to overwrite",
            target.display(),
            &cur[..12]
        ));
    }
    atomic_replace(&target, &saved)?;
    let restored = sha256_hex(&std::fs::read(&target).map_err(|e| e.to_string())?);
    if restored != want_before {
        return Err("restored file does not match the original hash".into());
    }
    println!("restored {} from {}", target.display(), backup.display());
    Ok(())
}

// ---------------------------------------------------------------------- CLI

fn caps(args: &[String]) -> Res<(u16, u16)> {
    let parse = |flag: &str, fallback: u16| -> Res<u16> {
        match arg_value(args, flag) {
            Some(v) => v.parse().map_err(|_| format!("bad {flag}")),
            None => Ok(fallback),
        }
    };
    Ok((
        parse("--body-max", DEFAULT_BODY_MAX)?,
        parse("--interior-max", DEFAULT_INTERIOR_MAX)?,
    ))
}

fn plan(args: &[String]) -> Res<()> {
    let input = PathBuf::from(args.first().ok_or("missing <file.ytd>")?);
    let out_dir = PathBuf::from(arg_value(args, "--out-dir").unwrap_or_else(|| ".".into()));
    let (body_max, interior_max) = caps(args)?;
    let name = input
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("bad file name")?
        .to_string();

    let (bytes, textures) = load_ytd(&input)?;
    let rows = plan_rows(&textures, body_max, interior_max);
    let params = json!({ "body_max": body_max, "interior_max": interior_max });
    write_report(&Report {
        out_dir: &out_dir,
        name: &name,
        input: &input,
        sha_before: &sha256_hex(&bytes),
        sha_after: None,
        bytes_before: bytes.len(),
        bytes_after: None,
        rows: &rows,
        problems: &[],
        params,
    })?;
    println!("plan only: produce a candidate (see docs/vehicle-tools.md), then `ytd_optimize optimize ... --candidate <file> --apply`");
    Ok(())
}

fn optimize(args: &[String]) -> Res<()> {
    let input = PathBuf::from(args.first().ok_or("missing <file.ytd>")?);
    let out_dir = PathBuf::from(arg_value(args, "--out-dir").ok_or("--out-dir is required")?);
    let (body_max, interior_max) = caps(args)?;
    let apply = args.iter().any(|a| a == "--apply");
    let name = input
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("bad file name")?
        .to_string();

    let (bytes, textures) = load_ytd(&input)?;
    let sha_before = sha256_hex(&bytes);
    let rows = plan_rows(&textures, body_max, interior_max);
    let params = json!({ "body_max": body_max, "interior_max": interior_max });

    let Some(candidate_arg) = arg_value(args, "--candidate") else {
        write_report(&Report {
            out_dir: &out_dir,
            name: &name,
            input: &input,
            sha_before: &sha_before,
            sha_after: None,
            bytes_before: bytes.len(),
            bytes_after: None,
            rows: &rows,
            problems: &[],
            params,
        })?;
        if apply {
            return Err(
                "--apply needs --candidate: this build has no recompressor (no YTD writer or texconv); produce the candidate first (docs/vehicle-tools.md). Original untouched."
                    .into(),
            );
        }
        println!("no --candidate: plan written, nothing to apply");
        return Ok(());
    };

    let candidate_path = PathBuf::from(candidate_arg);
    let (candidate_bytes, candidate_textures) = load_ytd(&candidate_path)?;
    if sha256_hex(&candidate_bytes) == sha_before {
        return Err("candidate is byte-identical to the original: nothing to apply".into());
    }
    let problems = verify_candidate(&textures, &candidate_textures);
    let ok = problems.is_empty();
    let report_path = out_dir.join(format!("{name}.report.json"));
    let sha_after = sha256_hex(&candidate_bytes);
    write_report(&Report {
        out_dir: &out_dir,
        name: &name,
        input: &input,
        sha_before: &sha_before,
        sha_after: Some(&sha_after),
        bytes_before: bytes.len(),
        bytes_after: Some(candidate_bytes.len()),
        rows: &rows,
        problems: &problems,
        params,
    })?;

    if !apply {
        println!(
            "not applied: candidate verified={ok} at {}",
            candidate_path.display()
        );
        return if ok {
            Ok(())
        } else {
            Err("verification failed".into())
        };
    }
    if !ok {
        return Err("verification failed: original left untouched".into());
    }
    let backup_dir =
        PathBuf::from(arg_value(args, "--backup-dir").ok_or("--apply needs --backup-dir")?);
    install_candidate(&input, &candidate_bytes, &backup_dir, &report_path)?;
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("plan") => plan(&args[1..]),
        Some("optimize") => optimize(&args[1..]),
        Some("rollback") => match args.get(1) {
            Some(manifest) => rollback_manifest(
                &PathBuf::from(manifest),
                args.iter().any(|a| a == "--force"),
            ),
            None => Err("missing <manifest.json>".into()),
        },
        _ => Err(
            "usage: ytd_optimize plan <file.ytd> [--out-dir dir] | optimize <file.ytd> --candidate <file> --out-dir <dir> [--backup-dir <dir> --apply] | rollback <manifest.json> [--force]"
                .into(),
        ),
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cw_core::resources::{Texture, TextureFormat, TextureUsage};

    fn tex(name: &str, w: u16, h: u16, bytes: usize) -> Texture {
        // Enough payload for mip 0 to exist, so `is_decodable` is about the
        // format and sizes, not about this helper's byte count.
        let (_, slice_pitch) = TextureFormat::Dxt1.compute_pitch(w as usize, h as usize);
        Texture {
            name: Some(name.into()),
            name_hash: 0,
            width: w,
            height: h,
            depth: 1,
            stride: w,
            format: Some(TextureFormat::Dxt1),
            format_raw: 0,
            levels: 1,
            usage: TextureUsage(0),
            usage_flags: 0,
            extra_flags: 0,
            data: vec![0u8; bytes.max(slice_pitch)],
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cw-ytd-opt-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn caps_follow_the_part() {
        assert_eq!(part_of("adder_body"), "body");
        assert_eq!(part_of("adder_interior_dash"), "interior");
        assert_eq!(part_of("vehicle_seat_leather"), "interior");
        assert_eq!(target_dims(4096, 2048, 2048), (2048, 1024));
        assert_eq!(target_dims(1024, 512, 2048), (1024, 512));
        assert_eq!(target_dims(4096, 4096, 1024), (1024, 1024));
    }

    #[test]
    fn a_shrunk_candidate_verifies_and_a_grown_one_does_not() {
        let original = vec![tex("body", 4096, 4096, 100), tex("glass", 512, 512, 10)];
        let shrunk = vec![tex("body", 2048, 2048, 25), tex("glass", 512, 512, 10)];
        assert!(verify_candidate(&original, &shrunk).is_empty());

        let missing = vec![tex("body", 2048, 2048, 25)];
        assert!(!verify_candidate(&original, &missing).is_empty());

        let grown = vec![tex("body", 8192, 4096, 25), tex("glass", 512, 512, 10)];
        assert!(
            verify_candidate(&original, &grown)
                .iter()
                .any(|p| p.contains("grew")),
            "{:?}",
            verify_candidate(&original, &grown)
        );
    }

    #[test]
    fn apply_then_rollback_restores_the_original_bytes() {
        let dir = scratch("round-trip");
        let target = dir.join("car.ytd");
        let backups = dir.join("backups");
        std::fs::write(&target, b"original ytd bytes").unwrap();

        let manifest = install_candidate(
            &target,
            b"recompressed ytd bytes",
            &backups,
            &dir.join("car.report.json"),
        )
        .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"recompressed ytd bytes");

        rollback_manifest(&manifest, false).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"original ytd bytes");
        // Rolling back twice is a no-op, not an error.
        rollback_manifest(&manifest, false).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_refuses_a_target_that_moved_without_force() {
        let dir = scratch("moved");
        let target = dir.join("car.ytd");
        std::fs::write(&target, b"v1").unwrap();
        let manifest =
            install_candidate(&target, b"v2", &dir.join("backups"), &dir.join("r.json")).unwrap();

        std::fs::write(&target, b"v3 someone else edited this").unwrap();
        assert!(rollback_manifest(&manifest, false).is_err());
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"v3 someone else edited this"
        );

        rollback_manifest(&manifest, true).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"v1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_refuses_a_tampered_backup() {
        let dir = scratch("tampered");
        let target = dir.join("car.ytd");
        std::fs::write(&target, b"v1").unwrap();
        let manifest =
            install_candidate(&target, b"v2", &dir.join("backups"), &dir.join("r.json")).unwrap();
        let m: Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        std::fs::write(m["backup"].as_str().unwrap(), b"not the backup").unwrap();

        assert!(rollback_manifest(&manifest, true).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"v2");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
