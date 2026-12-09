//! Read-only audit of loose map/MLO streaming assets (`.ydr` / `.ydd` /
//! `.ybn` / `.ymap` / `.ytd`) of a FiveM server: what each model costs in
//! bytes, texture bytes, triangles per LOD and collision triangles, which
//! LODs are missing, and which textures are duplicated across resources.
//!
//! The sibling of `vehicle_audit` for the ~5,200 map files it does not cover,
//! in the same report shape, so one budget gate (`scripts/asset-budget.ts`)
//! can judge both. Damage vs unreadable is told apart the same way:
//! `damaged` is an RSC7 file that does not decode, `unsupported-format` is
//! another container. Duplicate textures are *candidates*: same texture
//! name, dimensions and format in more than one file — the pixels are not
//! compared, so a re-export at the same size reads as a duplicate.
//!
//! ```text
//! cargo run --release -p cw-core --example map_model_audit -- <resources dir> [--out map-model-audit.json]
//! ```

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use cw_core::filetype::FileKind;
use cw_core::loose::{flags, load_loose, model_of, resource_of, walk, Cause, Fail, FlagInput, MB};
use cw_core::mesh::MeshBundle;
use cw_core::resources::{read_bounds, read_named_drawables, read_textures};
use rayon::prelude::*;
use serde::Serialize;

/// The budget example from the issue: a streamed `.ytd` over this is flagged
/// here and failed by the CI gate. Kept in step with `asset-budgets.json`.
const YTD_BUDGET_BYTES: u64 = 8 * MB;

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
struct Lods {
    high: usize,
    medium: usize,
    low: usize,
    very_low: usize,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Problem {
    file: String,
    cause: &'static str,
    message: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct TexOccurrence {
    name: String,
    w: u16,
    h: u16,
    format: String,
    bytes: usize,
    file: String,
    resource: String,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
struct Model {
    name: String,
    resource: String,
    files: Vec<String>,
    model_files: usize,
    ybn_files: usize,
    ymap_files: usize,
    ytd_files: usize,
    bytes_total: u64,
    ybn_bytes: u64,
    ymap_bytes: u64,
    ytd_bytes: u64,
    texture_bytes: u64,
    textures: usize,
    max_texture_dim: u16,
    triangles: Lods,
    collision_triangles: usize,
    ymap_entities: usize,
    mlo_instances: usize,
    flags: Vec<String>,
    problems: Vec<Problem>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct DuplicateTexture {
    name: String,
    w: u16,
    h: u16,
    format: String,
    bytes_each: usize,
    copies: usize,
    wasted_bytes: u64,
    files: Vec<String>,
    resources: Vec<String>,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct ResourceTotals {
    models: usize,
    bytes_total: u64,
    texture_bytes: u64,
    triangles_high: usize,
}

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct Totals {
    models: usize,
    files: usize,
    ydr_files: usize,
    ydd_files: usize,
    ybn_files: usize,
    ymap_files: usize,
    ytd_files: usize,
    damaged_files: usize,
    unsupported_files: usize,
    flagged: usize,
    texture_bytes: u64,
    duplicate_texture_wasted_bytes: u64,
    by_flag: BTreeMap<String, usize>,
    by_resource: BTreeMap<String, ResourceTotals>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    generated_with: &'static str,
    root: String,
    budgets: BTreeMap<String, u64>,
    totals: Totals,
    duplicate_textures: Vec<DuplicateTexture>,
    models: Vec<Model>,
}

enum Kind {
    Model(Result<(usize, Lods), Fail>),
    Bounds(Result<usize, Fail>),
    Ymap(Result<(usize, usize), Fail>),
    Tex(Result<Vec<TexOccurrence>, Fail>),
}

struct Scanned {
    path: PathBuf,
    file_bytes: u64,
    ext: String,
    kind: Kind,
}

fn scan_model(path: &Path) -> Result<(usize, Lods), Fail> {
    let (data, system) = load_loose(path)?;
    let kind = FileKind::from_name(&path.to_string_lossy().to_lowercase());
    let drawables =
        read_named_drawables(kind, &data, system).map_err(|e| (Cause::Corrupt, e.to_string()))?;
    let mut lods = Lods::default();
    for d in &drawables {
        for bundle in MeshBundle::all(&d.drawable) {
            match bundle.lod {
                "high" => lods.high += bundle.triangle_count,
                "medium" => lods.medium += bundle.triangle_count,
                "low" => lods.low += bundle.triangle_count,
                _ => lods.very_low += bundle.triangle_count,
            }
        }
    }
    Ok((drawables.len(), lods))
}

fn scan_bounds(path: &Path) -> Result<usize, Fail> {
    let (data, system) = load_loose(path)?;
    let bounds = read_bounds(FileKind::Bounds, &data, system)
        .map_err(|e| (Cause::Corrupt, e.to_string()))?;
    Ok(bounds
        .triangle_mesh()
        .map(|m| m.triangle_count)
        .unwrap_or(0))
}

fn scan_ymap(path: &Path) -> Result<(usize, usize), Fail> {
    let (data, system) = load_loose(path)?;
    let meta = cw_core::meta::read_meta(FileKind::Meta, &data, Some(system))
        .map_err(|e| (Cause::Corrupt, e.to_string()))?;
    let cw_core::meta::MetaFile::Rsc(meta) = meta else {
        return Err((Cause::UnsupportedFormat, "not an RSC ymap".into()));
    };
    let ymap = cw_core::filetypes::read_ymap(&meta).map_err(|e| (Cause::Corrupt, e.to_string()))?;
    Ok((ymap.entities.len(), ymap.mlo_entities.len()))
}

/// Group texture occurrences into duplicate candidates: same name, pixel
/// dimensions and format in more than one distinct file. `wastedBytes` is
/// what keeping one copy would save, assuming the copies are identical.
fn duplicate_textures(occurrences: &[TexOccurrence]) -> Vec<DuplicateTexture> {
    let mut groups: BTreeMap<(String, u16, u16, String), Vec<&TexOccurrence>> = BTreeMap::new();
    for occ in occurrences {
        groups
            .entry((occ.name.to_lowercase(), occ.w, occ.h, occ.format.clone()))
            .or_default()
            .push(occ);
    }
    let mut out: Vec<DuplicateTexture> = Vec::new();
    for ((name, w, h, format), occs) in groups {
        let mut files: Vec<String> = occs.iter().map(|o| o.file.clone()).collect();
        files.sort();
        files.dedup();
        if files.len() < 2 {
            continue;
        }
        let mut resources: Vec<String> = occs.iter().map(|o| o.resource.clone()).collect();
        resources.sort();
        resources.dedup();
        let bytes_each = occs.first().map(|o| o.bytes).unwrap_or(0);
        out.push(DuplicateTexture {
            name,
            w,
            h,
            format,
            bytes_each,
            copies: files.len(),
            wasted_bytes: bytes_each as u64 * (files.len() as u64 - 1),
            files,
            resources,
        });
    }
    out.sort_by_key(|d| std::cmp::Reverse(d.wasted_bytes));
    out
}

/// The audit flags of one model: the shared vehicle thresholds (heavy tris,
/// no/missing LODs, low-res, over 16 MB of YTD) plus this audit's 8 MB YTD
/// budget line, which is what the CI gate fails on.
fn model_flags(m: &Model) -> Vec<String> {
    let mut f = flags(&FlagInput {
        yft_files: m.model_files,
        ytd_files: m.ytd_files,
        ytd_bytes: m.ytd_bytes,
        textures: m.textures,
        max_texture_dim: m.max_texture_dim,
        tris: [
            m.triangles.high,
            m.triangles.medium,
            m.triangles.low,
            m.triangles.very_low,
        ],
        corrupt: m.problems.iter().any(|p| p.cause == Cause::Corrupt.label()),
        unsupported: m
            .problems
            .iter()
            .any(|p| p.cause == Cause::UnsupportedFormat.label()),
        no_problems: m.problems.is_empty(),
        problems_only_ytd: m.problems.iter().all(|p| p.file.ends_with(".ytd")),
    });
    if m.ytd_files > 0 && m.ytd_bytes > YTD_BUDGET_BYTES {
        f.push("ytd-over-8mb".into());
    }
    // `flags` gates `empty-mesh` on a `.yft`; a model file that parsed to no
    // triangles at all is the same smell here.
    if m.model_files > 0 && m.problems.is_empty() && m.triangles.high == 0 {
        f.push("empty-mesh".into());
    }
    f
}

fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn main() {
    let mut args = std::env::args().skip(1);
    let root = PathBuf::from(
        args.next()
            .unwrap_or_else(|| r"E:\FiveM\Astra\resources".into()),
    );
    let mut out_path = PathBuf::from("map-model-audit.json");
    while let Some(a) = args.next() {
        if a == "--out" {
            out_path = PathBuf::from(args.next().expect("--out needs a path"));
        }
    }

    let mut files = Vec::new();
    walk(&root, &["ydr", "ydd", "ybn", "ymap", "ytd"], &mut files);
    eprintln!("{} files under {}", files.len(), root.display());

    let scanned: Vec<Scanned> = files
        .par_iter()
        .map(|path| {
            let file_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
                .to_lowercase();
            let kind = match ext.as_str() {
                "ytd" => Kind::Tex(
                    catch_unwind(AssertUnwindSafe(|| {
                        let (data, system) = load_loose(path)?;
                        let dict = read_textures(FileKind::Texture, &data, system)
                            .map_err(|e| (Cause::Corrupt, e.to_string()))?;
                        Ok(dict
                            .textures
                            .iter()
                            .map(|t| TexOccurrence {
                                name: t.name.clone().unwrap_or_default(),
                                w: t.width,
                                h: t.height,
                                format: t
                                    .format
                                    .map(|f| f.label().to_string())
                                    .unwrap_or_else(|| format!("raw:{:#x}", t.format_raw)),
                                bytes: t.data.len(),
                                file: rel(&root, path),
                                resource: resource_of(&root, path),
                            })
                            .collect::<Vec<_>>())
                    }))
                    .unwrap_or_else(|_| Err((Cause::Corrupt, "parser panicked".into()))),
                ),
                "ybn" => Kind::Bounds(
                    catch_unwind(AssertUnwindSafe(|| scan_bounds(path)))
                        .unwrap_or_else(|_| Err((Cause::Corrupt, "parser panicked".into()))),
                ),
                "ymap" => Kind::Ymap(
                    catch_unwind(AssertUnwindSafe(|| scan_ymap(path)))
                        .unwrap_or_else(|_| Err((Cause::Corrupt, "parser panicked".into()))),
                ),
                _ => Kind::Model(
                    catch_unwind(AssertUnwindSafe(|| scan_model(path)))
                        .unwrap_or_else(|_| Err((Cause::Corrupt, "parser panicked".into()))),
                ),
            };
            Scanned {
                path: path.clone(),
                file_bytes,
                ext,
                kind,
            }
        })
        .collect();

    let mut models: BTreeMap<(String, String), Model> = BTreeMap::new();
    let mut occurrences: Vec<TexOccurrence> = Vec::new();
    let mut totals = Totals::default();

    for s in &scanned {
        totals.files += 1;
        match s.ext.as_str() {
            "ydr" => totals.ydr_files += 1,
            "ydd" => totals.ydd_files += 1,
            "ybn" => totals.ybn_files += 1,
            "ymap" => totals.ymap_files += 1,
            "ytd" => totals.ytd_files += 1,
            _ => {}
        }
        let key = (resource_of(&root, &s.path), model_of(&s.path));
        let m = models.entry(key.clone()).or_insert_with(|| Model {
            name: key.1.clone(),
            resource: key.0.clone(),
            ..Default::default()
        });
        m.files.push(rel(&root, &s.path));
        let problem = |m: &mut Model, totals: &mut Totals, e: &Fail| {
            let (cause, message) = e;
            match cause {
                Cause::Corrupt => totals.damaged_files += 1,
                Cause::UnsupportedFormat => totals.unsupported_files += 1,
            }
            m.problems.push(Problem {
                file: s.path.file_name().unwrap().to_string_lossy().to_string(),
                cause: cause.label(),
                message: message.clone(),
            });
        };
        match &s.kind {
            Kind::Model(r) => {
                m.model_files += 1;
                m.bytes_total += s.file_bytes;
                match r {
                    Ok((_, lods)) => {
                        m.triangles.high += lods.high;
                        m.triangles.medium += lods.medium;
                        m.triangles.low += lods.low;
                        m.triangles.very_low += lods.very_low;
                    }
                    Err(e) => problem(m, &mut totals, e),
                }
            }
            Kind::Bounds(r) => {
                m.ybn_files += 1;
                m.ybn_bytes += s.file_bytes;
                m.bytes_total += s.file_bytes;
                match r {
                    Ok(tris) => m.collision_triangles += tris,
                    Err(e) => problem(m, &mut totals, e),
                }
            }
            Kind::Ymap(r) => {
                m.ymap_files += 1;
                m.ymap_bytes += s.file_bytes;
                m.bytes_total += s.file_bytes;
                match r {
                    Ok((entities, mlos)) => {
                        m.ymap_entities += entities;
                        m.mlo_instances += mlos;
                    }
                    Err(e) => problem(m, &mut totals, e),
                }
            }
            Kind::Tex(r) => {
                m.ytd_files += 1;
                m.ytd_bytes += s.file_bytes;
                m.bytes_total += s.file_bytes;
                match r {
                    Ok(texs) => {
                        for t in texs {
                            m.textures += 1;
                            m.texture_bytes += t.bytes as u64;
                            m.max_texture_dim = m.max_texture_dim.max(t.w.max(t.h));
                        }
                        occurrences.extend(texs.iter().cloned());
                    }
                    Err(e) => problem(m, &mut totals, e),
                }
            }
        }
    }

    let duplicates = duplicate_textures(&occurrences);
    totals.duplicate_texture_wasted_bytes = duplicates.iter().map(|d| d.wasted_bytes).sum();

    let mut list: Vec<Model> = models.into_values().collect();
    for m in &mut list {
        m.files.sort();
        m.flags = model_flags(m);
        if !m.flags.is_empty() {
            totals.flagged += 1;
        }
        for f in &m.flags {
            *totals.by_flag.entry(f.clone()).or_default() += 1;
        }
        totals.texture_bytes += m.texture_bytes;
        let r = totals.by_resource.entry(m.resource.clone()).or_default();
        r.models += 1;
        r.bytes_total += m.bytes_total;
        r.texture_bytes += m.texture_bytes;
        r.triangles_high += m.triangles.high;
    }
    totals.models = list.len();

    println!(
        "models {}  files {} (ydr {} ydd {} ybn {} ymap {} ytd {})  damaged {}  unsupported {}  flagged {}",
        totals.models,
        totals.files,
        totals.ydr_files,
        totals.ydd_files,
        totals.ybn_files,
        totals.ymap_files,
        totals.ytd_files,
        totals.damaged_files,
        totals.unsupported_files,
        totals.flagged
    );
    println!(
        "texture bytes {}  duplicate candidates {} (wasted {})",
        totals.texture_bytes,
        duplicates.len(),
        totals.duplicate_texture_wasted_bytes
    );
    for (f, n) in &totals.by_flag {
        println!("  {f}: {n}");
    }

    let report = Report {
        generated_with: "cw-core map_model_audit 0.1",
        root: root.display().to_string(),
        budgets: BTreeMap::from([("ytdBytes".into(), YTD_BUDGET_BYTES)]),
        totals,
        duplicate_textures: duplicates,
        models: list,
    };
    std::fs::write(&out_path, serde_json::to_vec(&report).unwrap()).expect("write report");
    eprintln!("wrote {}", out_path.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn occ(name: &str, bytes: usize, file: &str, resource: &str) -> TexOccurrence {
        TexOccurrence {
            name: name.into(),
            w: 1024,
            h: 1024,
            format: "D3DFMT_DXT5".into(),
            bytes,
            file: file.into(),
            resource: resource.into(),
        }
    }

    #[test]
    fn duplicates_need_two_files_and_report_the_waste() {
        let occs = vec![
            occ("rock", 100, "a/x.ytd", "map-a"),
            occ("rock", 100, "b/y.ytd", "map-b"),
            occ("rock", 100, "a/x.ytd", "map-a"),
            occ("solo", 50, "a/x.ytd", "map-a"),
            // Same name, different size: not the same candidate.
            TexOccurrence {
                w: 512,
                ..occ("rock", 25, "c/z.ytd", "map-c")
            },
        ];
        let dupes = duplicate_textures(&occs);
        assert_eq!(dupes.len(), 1);
        assert_eq!(dupes[0].copies, 2);
        assert_eq!(dupes[0].wasted_bytes, 100);
        assert_eq!(dupes[0].resources, ["map-a", "map-b"]);
    }

    #[test]
    fn the_8mb_line_is_a_flag() {
        let m = Model {
            ytd_files: 1,
            ytd_bytes: YTD_BUDGET_BYTES + 1,
            textures: 3,
            max_texture_dim: 2048,
            triangles: Lods {
                high: 30_000,
                medium: 0,
                low: 0,
                very_low: 0,
            },
            ..Default::default()
        };
        let f = model_flags(&m);
        assert!(f.contains(&"ytd-over-8mb".to_string()), "{f:?}");
        assert!(f.contains(&"no-lods".to_string()), "{f:?}");
        assert!(f.contains(&"missing-lods".to_string()), "{f:?}");
    }
}
