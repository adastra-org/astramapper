# Vehicle tools

Audit and optimize loose vehicle streaming assets (`.yft` / `.ytd`) of a FiveM server, and index them for the in-game debug resource. CLIs under `crates/cw-core/examples/` plus one writer under `tools/yft-writer/`. None of them touches a file unless you pass `--apply`.

## 1. Audit: `vehicle_audit`

```bash
cargo build --release -p cw-core --example vehicle_audit
./target/release/examples/vehicle_audit.exe "E:/FiveM/Astra/resources" --out audit.json
```

Reads every `.yft`/`.ytd` (parallel), groups them by (resource, model) and writes one JSON: textures (size, format), triangles per LOD, YTD size, flags. Flags:

| Flag | Meaning |
|---|---|
| `damaged` | Claims to be RSC7 but does not decode: bad deflate, invalid resource pointers, parser panic |
| `unsupported-format` | Another container (Gen9, unknown magic). Not proof of damage |
| `empty-mesh` | Fragment parses but has no high-LOD triangles |
| `ytd-over-16mb` | Texture dictionaries add up to more than 16 MB. `ytd_class` also buckets every model: `none`, `<=4MB`, `4-8MB`, `8-16MB`, `>16MB` |
| `low-res` | Largest texture is 512 px or less |
| `heavy-tris` | More than 100k high-LOD triangles |
| `no-lods` | More than 20k high triangles and no medium or low LOD |
| `missing-lods` | More than 5k high triangles and at least one of medium/low/very-low missing (what `--lods` fills) |
| `no-textures` | `.ytd` decodes to zero textures |

The scan covers everything under the folder, not only cars: road and map props show up in the `>16MB` bucket too, so filter by resource.

## 2. Optimize: `yft_optimize`

```bash
cargo build --release -p cw-core --example yft_optimize
tools/yft-writer/build.cmd          # once; needs CodeWalker.Core built (net48 Release)

# try it: result and report go to --out-dir, the original is not touched
yft_optimize optimize car.yft --out-dir out --lods --high-ratio 0.75

# replace the original, with a backup next to the manifest
yft_optimize optimize car.yft --out-dir out --backup-dir backups --lods --high-ratio 0.75 --apply

# undo
yft_optimize rollback backups/car.<ts>.manifest.json
```

- `--high-ratio r` simplifies the high LOD to share `r` of its triangles (default 1: untouched). meshoptimizer edge collapse, attributes (normals, UV) weighted, vertex cache reordered. A per-part error cap (1% of the part's extent for the high LOD) is a limit, not a goal: when it binds, the result is bigger than the target (compare tris before/after in the report). The reported error is that of the mesh actually kept.
- `--lods` creates the medium, low and very-low LODs that are missing, at 50%, 25% and 10% of the (new) high LOD, with error caps of 2%, 5% and 15%. Existing LODs are never replaced.
- `--lock-border` keeps open borders fixed (windows, thin shells).
- `--lod-dist h,m,l,v` sets the LOD switch distances (four increasing numbers, e.g. `20,50,120,300`) of the drawables that gain a LOD. Without it the distances are left alone, and many vehicles ship with `9998` on all four, which means the generated LODs are never chosen in game: the report then carries a `warnings` entry per drawable. Check the current values with `YftWriter info file.yft`.
- Every drawable of the fragment is processed, in the same order `read_named_fragments` uses (main, cloth, array, physics-LOD children: doors, wheels).

Safety net:

1. The result is re-read with `cw-core` (a different reader from the one that wrote it): triangle counts per LOD must equal the plan, indices must stay inside the vertex buffer, the high LOD's bounding box must not move more than 1%.
2. `--apply` only runs if verification passed. It copies the original to `<name>.<sha256>.orig.yft`, re-reads the copy and checks its hash, writes a manifest (target, backup, sha256 before and after), then replaces the file through a temp file.
3. `rollback` refuses if the backup no longer matches its hash, or if the target changed since the optimization (`--force` overrides). It restores and re-checks the hash.
4. Comparison: `<name>.report.json` and `<name>.report.md` with triangles and vertices per LOD before/after, mean and max geometric error (share of each part's extent), file size change.

What is not verified: the optimized file loading in FiveM, and how it looks. Check a sample in game or in CodeWalker before running it over a folder. Adding LODs makes the file larger (about +75% on the sample) in exchange for a lighter draw at distance; the size change is in the report.

## 3. Writer: `tools/yft-writer`

`cw-core` has no RAGE writer. `YftWriter.exe` (C#, built with the `csc` that ships with .NET Framework, no SDK) loads a `.yft` with CodeWalker.Core, applies a plan of index buffers, compacts the vertex buffers and saves. Plan format is documented at the top of `YftWriter.cs`. `YftWriter info file.yft` prints triangles, vertices and LOD distances per drawable.

## 4. Experiment: `yft_simplify`

Decimation sweep (75/50/25/10%) on one file, with the error per ratio. Kept as the reference for the settings above.

## 5. Inspect: `yft_glass`

Read-only dump of a `.yft`'s collision material types (polygons per type) and its vehicle glass-window table. Used to study armored glass; see [the findings in astra-dev](https://github.com/adastra-org/astra-dev/blob/dev/docs/vehiculos/flags-y-cristal.md).

`--json` prints one JSON object per file (materials of the first physics LOD with a bound, window count) for scripts. `bun scripts/glass-audit.ts <resources dir> [--out audit.json]` uses it to cross every `vehicles.meta` entry (glass flags) with the glass materials of its `.yft`; results in [the glass audit in astra-dev](https://github.com/adastra-org/astra-dev/blob/dev/docs/vehiculos/auditoria-de-cristal.md).

## 6. Extract game data: `rpf_extract`

Writes plain files out of the game's archives by name (`rpf_extract <out_dir> materials.dat ...`). Reads the install at `ASTRAMAPPER_GTA_PATH` (default `E:\SteamLibrary\steamapps\common\Grand Theft Auto V`); every archive holding a match is written, tagged with the archive path. Used to get `materials.dat`, see [the material table in astra-dev](https://github.com/adastra-org/astra-dev/blob/dev/docs/materiales/materiales-de-colision.md). Output is not committed.

## 7. Index for the in-game debug: `asset_index`

```bash
cargo build --release -p cw-core --example asset_index
./target/release/examples/asset_index.exe "E:/FiveM/Astra/resources" --out E:/Proyectos/_scratch/asset-index.json [--pretty] [--min] [--only-resources "[astra]/[cochesfacciones]"]
```

Scans every `.yft`, `.ydr` and `.ydd` (and the `.ytd` that go with them) in parallel and writes one JSON keyed by lowercase model name: triangles per LOD, high-LOD vertices, LOD distances, bytes on disk of model and textures, texture count and largest side, and the same flags as the audit. The `astra_debug` resource loads it to show polygons per LOD and MiB of the entity being looked at, since no native gives that. The shared parts (loading loose files, model and resource naming, flag thresholds) live in `cw_core::loose`, which `vehicle_audit` uses too; its output is unchanged.

Rules worth knowing before using it, all in [asset-index.md](asset-index.md):

- `hash` is the joaat as **unsigned** 32 bits; FiveM Lua returns `GetEntityModel` **signed**, so mask with `& 0xFFFFFFFF` before comparing.
- `.ytd` of a model = the same-name `.ytd` plus `+hi`, in the same resource. Shared or differently named dictionaries are not counted.
- A name provided by two resources is kept once (first by resource path) and listed in `duplicates`, because load order is in the server config, which is not read.
- `bytes` is size on disk. `_hi` files raise `tris.high` and add to `bytes.model`. A fragment's damaged-part drawables are not counted, so triangles are lower than the audit's.

## 8. Optimize textures: `ytd_optimize`

```bash
cargo build --release -p cw-core --example ytd_optimize

# plan only: audit + downscale targets, nothing touched
ytd_optimize plan car.ytd --out-dir out [--body-max 2048] [--interior-max 1024]

# apply an externally recompressed candidate, with backup + manifest
ytd_optimize optimize car.ytd --candidate car-small.ytd --out-dir out --backup-dir backups --apply

# undo
ytd_optimize rollback backups/car.<ts>.manifest.json [--force]
```

The split is deliberate: cw-core is read-only and this environment has no RAGE texture writer or `texconv`, so the recompressor is not invented here. `plan` classifies each texture by name (interior/cabin/dash/seat tokens at the interior cap, everything else at the body cap), preserves aspect, and reports the estimated saving. The candidate is produced outside the repo tooling: extract each DDS (`CodeWalker.Core` writer, like `tools/yft-writer`), downscale by part, recompress BC1/BC3/BC7 with texconv (DirectXTex), regenerate mips, repack as `.ytd`.

`optimize` then does the safety half, same contract as `yft_optimize`: the candidate is re-read with cw-core (same texture names, none larger, all decodable), the report lands in `--out-dir` (`.report.json` / `.report.md` with before/after sizes and the plan), and `--apply` copies the original to `<name>.<sha256>.orig.ytd`, re-reads the copy, writes the manifest and replaces the file atomically. `rollback` refuses a tampered backup or a target that changed since (`--force` overrides only the second). `--apply` without `--candidate` is an error, not a no-op that looks applied.

Not verified: a candidate produced by the external pipeline loading in FiveM. Check a sample in game before running it over a folder; the audit flags (`ytd-over-8mb` and friends) say which files are worth the trip.

## Not done yet

- `vehicle_flags`: report and fix unknown flags in `vehicles.meta` against the official list.
- Glass audit and setter: read the flag and the glass material per vehicle, report mismatches, change the material type of the window polygons (needs the writer to handle bounds, which it does not yet).

- Texture side: re-downloading originals for over-compressed textures, versioning, and an in-repo recompressor. `ytd_optimize` (section 8) plans and safely applies an externally produced candidate with backup/rollback; the BC recompression itself (writer + texconv) is not in this repo yet. The audit only finds them.
- Gen9 files (`unsupported-format`) are skipped.
- Skinned meshes (peds) are untested.
- Blender/Sollumz path: Blender 5.3 has Sollumz 2.9.1 installed, but Sollumz works on CodeWalker XML, not binary `.yft`, so it is a manual path for now.
