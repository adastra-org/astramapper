//! `CMapParentTxds`: the parent texture-dictionary chain.
//!
//! Port of `YmtFile.LoadMapParentTxds` / `GtxdFile.LoadTxdRelationships` from
//! `CodeWalker.Core/GameFiles/FileTypes/`, plus the `textureParents` map
//! `GameFileCache.InitGtxds` builds from them (child hash -> parent hash,
//! first entry wins, names lowercased before hashing).
//!
//! The relationship names a *dictionary*, not a texture: a child TXD that
//! does not hold a wanted texture defers to its parent, recursively — the
//! walk `GameFileCache.TryFindTextureInParent` does. Terrain layer textures
//! (`cs_rsn_tf_mntscrubs002` and friends) live in other maps' `.ytd`s and are
//! only reachable this way; without the chain they blend as flat grey.
//!
//! Three sources carry the same `txdRelationships/item/{parent,child}` shape:
//! the RBF `_manifest.ymf` / `gtxd.ymt` files, an RSC/PSO manifest read
//! through the generic tree, and the XML `gtxd.meta`. All three funnel into
//! one map keyed by Jenkins hash of the normalized dictionary name (basename,
//! `.ytd` stripped, lowercased) — the same key `RpfManager::ytd_by_hash`
//! uses, so a parent hash resolves straight to a file.

use std::collections::HashMap;

use crate::filetype::FileKind;
use crate::rpf::RpfManager;
use crate::utils::{gen_hash, GtaKeys};

use super::rbf::{RbfEntry, RbfStructure, RbfValue};
use super::tree::MetaNode;
use super::MetaFile;

/// Child TXD hash -> parent TXD hash.
pub type ParentTxds = HashMap<u32, u32>;

/// Normalize a dictionary name the way the lookup keys are made: basename
/// (either separator), `.ytd` suffix dropped, lowercased, NULs and padding
/// gone. Accepts a bare name, a path, or a name still carrying its extension.
pub fn normalize_txd_name(raw: &str) -> String {
    let name = raw.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    let base = name
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(name)
        .trim_matches(|c: char| c == '\0' || c.is_whitespace());
    let stem = match base.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("ytd") && !stem.is_empty() => stem,
        _ => base,
    };
    stem.to_lowercase()
}

fn add(map: &mut ParentTxds, child_raw: &str, parent_raw: &str) {
    let child = normalize_txd_name(child_raw);
    let parent = normalize_txd_name(parent_raw);
    if child.is_empty() || parent.is_empty() || child == parent {
        return;
    }
    // First relationship wins, as in the reference's `ContainsKey` guard.
    map.entry(gen_hash(&child))
        .or_insert_with(|| gen_hash(&parent));
}

fn merge_into(dst: &mut ParentTxds, src: ParentTxds) {
    for (child, parent) in src {
        dst.entry(child).or_insert(parent);
    }
}

/// The text a `parent`/`child` element carries: its first value child, as
/// bytes (the RBF shape) or as a string. NULs are stripped by
/// [`normalize_txd_name`] downstream.
fn rbf_text(entry: &RbfEntry) -> Option<String> {
    match &entry.value {
        RbfValue::String(s) => Some(s.clone()),
        RbfValue::Structure(structure) => structure
            .children
            .first()
            .and_then(|first| match &first.value {
                RbfValue::Bytes(bytes) => {
                    Some(bytes.iter().map(|&b| b as char).collect::<String>())
                }
                RbfValue::String(s) => Some(s.clone()),
                _ => None,
            })
            .or_else(|| structure.attributes.first().and_then(rbf_text)),
        _ => None,
    }
}

/// `LoadMapParentTxds` over a parsed RBF root. A root that is not
/// `CMapParentTxds` yields an empty map, not an error: most RBF files are not
/// this, and the caller scans candidates rather than naming one.
pub fn parent_txds_from_rbf(root: &RbfStructure) -> ParentTxds {
    let mut map = ParentTxds::new();
    if !root.name.eq_ignore_ascii_case("CMapParentTxds") {
        return map;
    }
    for rel in &root.children {
        let RbfValue::Structure(rels) = &rel.value else {
            continue;
        };
        if !rel.name.eq_ignore_ascii_case("txdRelationships") {
            continue;
        }
        for item in &rels.children {
            let RbfValue::Structure(item_struct) = &item.value else {
                continue;
            };
            if !item.name.eq_ignore_ascii_case("item") {
                continue;
            }
            let mut parent = None;
            let mut child = None;
            for field in &item_struct.children {
                match field.name.to_ascii_lowercase().as_str() {
                    "parent" => parent = rbf_text(field),
                    "child" => child = rbf_text(field),
                    _ => {}
                }
            }
            if let (Some(child), Some(parent)) = (child, parent) {
                add(&mut map, &child, &parent);
            }
        }
    }
    map
}

/// The same relationships read out of a generic meta tree — the shape the
/// RSC/PSO encodings produce, and a fallback for an RBF tree already walked.
pub fn parent_txds_from_tree(root: &MetaNode) -> ParentTxds {
    let mut map = ParentTxds::new();
    walk_tree(root, &mut map);
    map
}

fn walk_tree(node: &MetaNode, map: &mut ParentTxds) {
    if node.name.eq_ignore_ascii_case("txdRelationships") {
        for item in &node.children {
            if !item.name.eq_ignore_ascii_case("item") {
                continue;
            }
            let text = |want: &str| {
                item.children
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(want))
                    .and_then(|c| c.value.clone())
            };
            if let (Some(child), Some(parent)) = (text("child"), text("parent")) {
                add(map, &child, &parent);
            }
        }
        return;
    }
    for child in &node.children {
        walk_tree(child, map);
    }
}

/// `GtxdFile.LoadTxdRelationships(xml)` for a `gtxd.meta`: `item` elements
/// holding `parent` and `child` text. Deliberately a tag scanner, not an XML
/// parser — the file is machine-written with exactly this shape, and a
/// malformed item is skipped the way the reference skips an empty one.
pub fn parent_txds_from_xml(text: &str) -> ParentTxds {
    let mut map = ParentTxds::new();
    let lower = text.to_ascii_lowercase();
    let mut rest = 0usize;
    while let Some(start) = find_tag(&lower, rest, "item") {
        let Some(inner_start) = lower[start..].find('>').map(|i| start + i + 1) else {
            break;
        };
        let Some(close) = find_tag(&lower, inner_start, "/item") else {
            break;
        };
        let inner = &text[inner_start..close];
        let inner_lower = &lower[inner_start..close];
        let field = |tag: &str| -> Option<String> {
            let open_at = find_tag(inner_lower, 0, tag)?;
            let value_start = inner_lower[open_at..].find('>')? + open_at + 1;
            let close_at = find_tag(inner_lower, value_start, &format!("/{tag}"))?;
            Some(inner[value_start..close_at].to_string())
        };
        if let (Some(child), Some(parent)) = (field("child"), field("parent")) {
            add(&mut map, &child, &parent);
        }
        rest = close + "/item".len();
    }
    map
}

/// Absolute offset of `<tag` (followed by `>`, whitespace or `/`) at or after
/// `from` in `haystack`.
fn find_tag(haystack: &str, from: usize, tag: &str) -> Option<usize> {
    let needle = format!("<{tag}");
    let mut at = from;
    while let Some(found) = haystack[at..].find(&needle) {
        let start = at + found;
        let after = start + needle.len();
        let boundary = haystack[after..]
            .chars()
            .next()
            .is_none_or(|c| c == '>' || c == '/' || c.is_whitespace());
        if boundary {
            return Some(start);
        }
        at = after;
    }
    None
}

/// The relationships one decoded meta file carries, whichever encoding it is.
pub fn parent_txds_from_meta_file(file: &MetaFile) -> ParentTxds {
    match file {
        MetaFile::Rbf(root) => parent_txds_from_rbf(root),
        other => parent_txds_from_tree(&other.to_tree()),
    }
}

/// The parent chain above `start`, nearest parent first, `start` itself
/// excluded. A cycle stops the walk rather than looping: stock mappings are
/// trees, but a modded manifest is under no obligation to stay one.
pub fn chain(start: u32, parents: &ParentTxds) -> Vec<u32> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::from([start]);
    let mut current = start;
    while let Some(&next) = parents.get(&current) {
        if !seen.insert(next) {
            break;
        }
        out.push(next);
        current = next;
        if out.len() >= 128 {
            break;
        }
    }
    out
}

/// Whether an entry can carry `CMapParentTxds`: the global `gtxd` files the
/// reference reads, and the per-map `_manifest.ymf` files. Every `.ymf` is
/// admitted — they are small, and a name convention is a worse gate than the
/// root-name check inside [`parent_txds_from_rbf`].
pub fn is_parent_txds_entry(name_lower: &str) -> bool {
    matches!(name_lower, "gtxd.ymt" | "gtxd.meta" | "mph4_gtxd.ymt") || name_lower.ends_with(".ymf")
}

/// Index every parent relationship in the install, first wins.
///
/// One pass over the candidate entries (RBF manifests and `gtxd.meta`
/// texts). An entry that fails to extract or parse costs its own
/// relationships and not the pass, like the archetype index.
pub fn index_parent_txds(manager: &RpfManager, keys: &GtaKeys) -> ParentTxds {
    let mut map = ParentTxds::new();
    for archive in &manager.archives {
        for entry in &archive.entries {
            if !is_parent_txds_entry(&entry.name_lower) {
                continue;
            }
            let Some(reference) = manager.find(&entry.path) else {
                continue;
            };
            let Ok(data) = manager.extract(reference, keys) else {
                continue;
            };
            let found = if entry.name_lower.ends_with(".meta") {
                parent_txds_from_xml(&String::from_utf8_lossy(&data))
            } else {
                let system_size = entry.resource_segments().map(|(system, _)| system);
                match super::read_meta(FileKind::Meta, &data, system_size) {
                    Ok(file) => parent_txds_from_meta_file(&file),
                    Err(_) => ParentTxds::new(),
                }
            };
            merge_into(&mut map, found);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::rbf::{RbfEntry, RbfStructure, RbfValue};

    fn entry(name: &str, value: RbfValue) -> RbfEntry {
        RbfEntry {
            name: name.into(),
            value,
        }
    }

    fn bytes_entry(text: &str) -> RbfEntry {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        entry("", RbfValue::Bytes(bytes))
    }

    fn field(name: &str, text: &str) -> RbfEntry {
        entry(
            name,
            RbfValue::Structure(RbfStructure {
                name: name.into(),
                attributes: Vec::new(),
                children: vec![bytes_entry(text)],
            }),
        )
    }

    /// `<CMapParentTxds><txdRelationships><item><parent>..\</parent><child>..\</child>…`
    fn synthetic_rbf() -> RbfStructure {
        RbfStructure {
            name: "CMapParentTxds".into(),
            attributes: Vec::new(),
            children: vec![entry(
                "txdRelationships",
                RbfValue::Structure(RbfStructure {
                    name: "txdRelationships".into(),
                    attributes: Vec::new(),
                    children: vec![
                        entry(
                            "item",
                            RbfValue::Structure(RbfStructure {
                                name: "item".into(),
                                attributes: Vec::new(),
                                children: vec![
                                    field("parent", "mapdetail"),
                                    field("child", "cs1_terrain_txd"),
                                ],
                            }),
                        ),
                        entry(
                            "item",
                            RbfValue::Structure(RbfStructure {
                                name: "item".into(),
                                attributes: Vec::new(),
                                children: vec![
                                    field("parent", "cs1_terrain_txd"),
                                    field("child", "ch1_05_land5_txd"),
                                ],
                            }),
                        ),
                        // A duplicate child loses to the first relationship.
                        entry(
                            "item",
                            RbfValue::Structure(RbfStructure {
                                name: "item".into(),
                                attributes: Vec::new(),
                                children: vec![
                                    field("parent", "vehshare"),
                                    field("child", "cs1_terrain_txd"),
                                ],
                            }),
                        ),
                        // An empty parent is skipped, not mapped to hash 0.
                        entry(
                            "item",
                            RbfValue::Structure(RbfStructure {
                                name: "item".into(),
                                attributes: Vec::new(),
                                children: vec![field("parent", ""), field("child", "orphan_txd")],
                            }),
                        ),
                    ],
                }),
            )],
        }
    }

    #[test]
    fn reads_child_to_parent_from_rbf_bytes() {
        let map = parent_txds_from_rbf(&synthetic_rbf());
        assert_eq!(
            map.get(&gen_hash("cs1_terrain_txd")),
            Some(&gen_hash("mapdetail"))
        );
        assert_eq!(
            map.get(&gen_hash("ch1_05_land5_txd")),
            Some(&gen_hash("cs1_terrain_txd"))
        );
        assert!(!map.contains_key(&gen_hash("orphan_txd")));
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn a_non_parent_rbf_root_yields_nothing() {
        let mut root = synthetic_rbf();
        root.name = "CScenarioPointRegion".into();
        assert!(parent_txds_from_rbf(&root).is_empty());
    }

    #[test]
    fn reads_relationships_from_gtxd_xml() {
        let map = parent_txds_from_xml(
            "<CMapParentTxds><txdRelationships>\
             <item><parent>mapdetail</parent><child>DT1_00_Txd</child></item>\
             <Item><parent>vehshare</parent><child>dt1_01_txd</child></Item>\
             </txdRelationships></CMapParentTxds>",
        );
        assert_eq!(
            map.get(&gen_hash("dt1_00_txd")),
            Some(&gen_hash("mapdetail"))
        );
        assert_eq!(
            map.get(&gen_hash("dt1_01_txd")),
            Some(&gen_hash("vehshare"))
        );
    }

    #[test]
    fn normalizes_paths_extensions_and_case() {
        assert_eq!(normalize_txd_name("Foo\\Bar.ytd\0"), "bar");
        assert_eq!(normalize_txd_name("a/b/Baz.YTD"), "baz");
        assert_eq!(normalize_txd_name("  plain_txd "), "plain_txd");
        assert_eq!(normalize_txd_name("weird.name_txd"), "weird.name_txd");
    }

    #[test]
    fn chain_walks_nearest_first_and_stops_on_a_cycle() {
        let map = parent_txds_from_rbf(&synthetic_rbf());
        assert_eq!(
            chain(gen_hash("ch1_05_land5_txd"), &map),
            vec![gen_hash("cs1_terrain_txd"), gen_hash("mapdetail")]
        );
        let mut cyclic = ParentTxds::new();
        cyclic.insert(1, 2);
        cyclic.insert(2, 1);
        assert_eq!(chain(1, &cyclic), vec![2]);
        assert!(chain(99, &cyclic).is_empty());
    }

    #[test]
    fn candidate_names_cover_the_manifests() {
        assert!(is_parent_txds_entry("gtxd.ymt"));
        assert!(is_parent_txds_entry("gtxd.meta"));
        assert!(is_parent_txds_entry("cs1_05_manifest.ymf"));
        assert!(!is_parent_txds_entry("cs1_05.ymap"));
        assert!(!is_parent_txds_entry("x64a.rpf"));
    }
}
