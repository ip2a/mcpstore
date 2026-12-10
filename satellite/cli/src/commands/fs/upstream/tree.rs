// Vendored from openai/mcpfs (Apache-2.0), vfs/src/tree.rs. See UPSTREAM.md.
// `bounded`, `component`, `encode_bytes`, `uri_path`, `MAX_PROJECTED_NODES` and
// the two path tests are upstream's rules, unchanged apart from the error type.
// `portable` adds the Windows name rules. `layout` re-expresses the placement
// rules of `Tree::build` and `Tree::merge` for a real directory tree, where
// every remote entry is a file, except a resource advertised as
// `inode/directory`, which is a directory.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::ops::Bound::{Excluded, Unbounded};

use sha2::{Digest, Sha256};

use super::{bail, ensure, Result};

/// Namespaces every service view shares with the merged root.
pub(crate) const NAMESPACES: [&str; 3] = ["tools", "resources", "skills"];
/// mcpstore extension: prompt definitions, a fourth merged namespace.
pub(crate) const PROMPTS: &str = "prompts";
/// mcpstore extension: the directory of the published manifest.
pub(crate) const MANIFEST_DIR: &str = ".mcpstore";
const SEARCH: &str = "search";
/// The search entry's name on Windows, reserved on every platform so that one
/// catalog lays out the same directory everywhere.
const SEARCH_PS1: &str = "search.ps1";

fn bounded(s: String) -> String {
    if s.len() <= 255 {
        s
    } else {
        format!("~sha256-{:x}", Sha256::digest(s.as_bytes()))
    }
}

/// Encode a remote name as one path component. Tilde is reserved for driver markers.
pub(crate) fn component(s: &str) -> String {
    if s.is_empty() {
        return "~empty".into();
    }
    let mut out = String::new();
    if s.len() <= 255 {
        encode_bytes(s.as_bytes(), s != "." && s != "..", &mut out);
        return bounded(out);
    }
    // Percent encoding cannot shorten a component. Hash its original encoding
    // in fixed-sized chunks to preserve the on-disk name with bounded scratch.
    let mut hash = Sha256::new();
    for chunk in s.as_bytes().chunks(256) {
        out.clear();
        encode_bytes(chunk, true, &mut out);
        hash.update(out.as_bytes());
    }
    format!("~sha256-{:x}", hash.finalize())
}

fn encode_bytes(bytes: &[u8], allow_dot: bool, out: &mut String) {
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-') || (b == b'.' && allow_dot) {
            out.push(b as char);
        } else {
            write!(out, "%{b:02X}").unwrap();
        }
    }
}

/// Preserve URI spelling, authority, empty segments, query and fragment without URL normalization.
pub(crate) fn uri_path(uri: &str) -> Vec<String> {
    let Some((scheme, rest)) = uri.split_once(':') else {
        return vec!["~raw".into(), component(uri)];
    };
    let mut path = vec![component(scheme)];
    let rest = match rest.strip_prefix("//") {
        Some(s) => s,
        None => {
            path.push("~opaque".into());
            rest
        }
    };
    let (base, suffix) = rest.split_at(rest.find(['?', '#']).unwrap_or(rest.len()));
    let mut length = path.iter().map(|part| part.len() + 1).sum::<usize>();
    let mut segments = base.split('/').peekable();
    while let Some(segment) = segments.next() {
        let mut part = component(segment);
        if segments.peek().is_none() && !suffix.is_empty() {
            part = bounded(format!("{part}~suffix{}", component(suffix)));
        }
        length += part.len() + 1;
        if length > 3000 {
            // Stop before allocating every segment of an oversized URI.
            path.truncate(1);
            path.push(format!("~uri-{:x}", Sha256::digest(uri.as_bytes())));
            break;
        }
        path.push(part);
    }
    path
}

/// Apply the Windows rules to an upstream component on every platform, so one
/// catalog yields the same tree everywhere: a device name is reserved with any
/// extension, and a trailing dot is dropped.
pub(crate) fn portable(component: String) -> String {
    const DEVICES: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let mut out = component;
    let stem = out
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    if DEVICES.contains(&stem.as_str()) {
        // Encode the first byte so that Windows no longer sees the device.
        let encoded = format!("%{:02X}", out.as_bytes()[0]);
        out.replace_range(..1, &encoded);
    }
    if out.ends_with('.') {
        out.pop();
        out.push_str("%2E");
    }
    out
}

/// Upstream's bound on projected path components.
const MAX_PROJECTED_NODES: usize = 262_144;
/// Passes a catalog gets to settle; one that keeps colliding is an error.
const SETTLE_PASSES: usize = 16;

/// Which root an entry is published below.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum View {
    /// `<service>/…`: one directory per visible service.
    Service,
    /// Merged root shared by every service: `tools/…`, `resources/…`, `skills/…`, `prompts/…`.
    Merged,
}

/// One entry placed below a view root.
pub(crate) struct Placement {
    /// Display service that owns the entry. `None` for a merged entry that no
    /// single service owns, such as a tool served by several services.
    pub service: Option<usize>,
    pub view: View,
    /// Path below the view root, components encoded by `component`/`uri_path`.
    pub path: Vec<String>,
    /// Public key of the entry. Disambiguation digests derive from it, so
    /// they stay the same across refreshes.
    pub key: String,
    pub item: usize,
    /// The entry is a directory, not a file: upstream's `Kind::Directory`,
    /// a resource advertised as `inode/directory`. It is never moved under
    /// `~value` and nothing is read for it.
    pub directory: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Layout {
    /// Directory of every visible service, in `services` order, empty ones included.
    pub service_dirs: Vec<String>,
    /// On-disk path below the published root → index into the placements.
    pub files: BTreeMap<Vec<String>, usize>,
    /// Directory resources, below the published root → the placement that is
    /// the resource. Every other directory is the ancestor of a file or a
    /// service directory.
    pub directories: BTreeMap<Vec<String>, usize>,
}

/// One placement occupying a path while conflicts are resolved.
#[derive(Clone, Copy)]
struct Slot {
    placement: usize,
    item: usize,
    /// Service whose label names the entry in a merged-view conflict.
    label: Option<usize>,
    directory: bool,
    renamed: bool,
    digested: bool,
    folded: bool,
}

type Files = BTreeMap<Vec<String>, Vec<Slot>>;

fn show(path: &[String]) -> String {
    path.join("/")
}

/// Short digest that tells entries sharing a name apart.
fn digest(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex()[..8].to_owned()
}

/// Number of distinct entries among the slots.
fn owners(items: impl Iterator<Item = usize>) -> usize {
    let mut items: Vec<usize> = items.collect();
    items.sort_unstable();
    items.dedup();
    items.len()
}

/// Directory of each service below the published root (upstream `Tree::merge`).
fn service_directories(services: &[String], labels: &[String]) -> Result<Vec<String>> {
    // The merged namespaces, the search script and the manifest own their root
    // names, on case-insensitive filesystems as well.
    let reserved = |name: &str| {
        let lower = name.to_ascii_lowercase();
        NAMESPACES.contains(&lower.as_str())
            || [PROMPTS, MANIFEST_DIR, SEARCH, SEARCH_PS1].contains(&lower.as_str())
    };
    let mut directories: Vec<String> = services
        .iter()
        .zip(labels)
        .map(|(name, label)| {
            if reserved(name) {
                portable(format!("~server-{name}"))
            } else {
                label.clone()
            }
        })
        .collect();
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, directory) in directories.iter().enumerate() {
        groups
            .entry(directory.to_ascii_lowercase())
            .or_default()
            .push(index);
    }
    for indices in groups.into_values() {
        match indices.as_slice() {
            [_] => {}
            _ => {
                let names: BTreeSet<&str> = indices
                    .iter()
                    .map(|&index| services[index].as_str())
                    .collect();
                ensure!(
                    names.len() == indices.len(),
                    "duplicate service name: {}",
                    names.first().copied().unwrap_or_default()
                );
                for index in indices {
                    directories[index].push('~');
                    directories[index].push_str(&digest(&services[index]));
                }
            }
        }
    }
    Ok(directories)
}

/// A file that prefixes a longer path of the same service keeps both by moving
/// under `~value` (upstream `Tree::build`, which runs on each service before
/// the merge). A path that only another service extends is a merge conflict.
/// A directory keeps its place: the entries below it are its children.
fn relocate_prefix_files(files: &mut Files) -> bool {
    let mut moved = false;
    for path in files.keys().cloned().collect::<Vec<_>>() {
        // Paths are ordered, so the entries below follow the prefix directly.
        let extended: BTreeSet<Option<usize>> = files
            .range((Excluded(path.clone()), Unbounded::<Vec<String>>))
            .take_while(|(below, _)| below.starts_with(&path))
            .flat_map(|(_, slots)| slots.iter().map(|slot| slot.label))
            .collect();
        let Some(slots) = files.get_mut(&path) else {
            continue;
        };
        let (relocated, kept): (Vec<Slot>, Vec<Slot>) = slots
            .iter()
            .cloned()
            .partition(|slot| !slot.directory && extended.contains(&slot.label));
        *slots = kept;
        let empty = slots.is_empty();
        if relocated.is_empty() {
            continue;
        }
        if empty {
            files.remove(&path);
        }
        let mut value = path;
        value.push("~value".into());
        files.entry(value).or_default().extend(relocated);
        moved = true;
    }
    moved
}

/// A merged name that several services provide is a conflict when one of them
/// is a file, or a skill directory with its own `SKILL.md`. Every service then
/// takes its label as a prefix, so a skill keeps its files (upstream
/// `Tree::merge` writes `{label}:{name}`; `:` is `%3A` on disk). A name that
/// no single service owns keeps the plain name. A directory that several
/// services share without a conflict merges.
fn label_conflicts(files: &mut Files, labels: &[String]) -> bool {
    let mut conflicts: Vec<Vec<String>> = Vec::new();
    {
        let mut providers: BTreeMap<Vec<String>, BTreeSet<Option<usize>>> = BTreeMap::new();
        for (path, slots) in files.iter() {
            for depth in 1..=path.len() {
                providers
                    .entry(path[..depth].to_vec())
                    .or_default()
                    .extend(slots.iter().map(|slot| slot.label));
            }
        }
        for (prefix, providers) in &providers {
            if providers.len() < 2 {
                continue;
            }
            // Top-down: a directory that takes labels owns everything below it.
            if conflicts
                .iter()
                .any(|directory| prefix.starts_with(directory))
            {
                continue;
            }
            let mut manifest = prefix.clone();
            manifest.push("SKILL.md".into());
            let skill = prefix.first().is_some_and(|part| part == "skills")
                && files.contains_key(&manifest);
            if files.contains_key(prefix) || skill {
                conflicts.push(prefix.clone());
            }
        }
    }
    let moved = !conflicts.is_empty();
    for directory in conflicts {
        let depth = directory.len();
        let name = directory[depth - 1].clone();
        if let Some(slots) = files.remove(&directory) {
            let mut parent = directory.clone();
            parent.pop();
            for slot in slots {
                let mut target = parent.clone();
                match slot.label.filter(|_| !slot.renamed) {
                    Some(label) => {
                        target.push(bounded(format!("{}%3A{name}", labels[label])));
                        files.entry(target).or_default().push(Slot {
                            renamed: true,
                            ..slot
                        });
                    }
                    None => files.entry(directory.clone()).or_default().push(slot),
                }
            }
        }
        let below: Vec<Vec<String>> = files
            .range((Excluded(directory.clone()), Unbounded::<Vec<String>>))
            .take_while(|(path, _)| path.starts_with(&directory))
            .map(|(path, _)| path.clone())
            .collect();
        for path in below {
            let slots = files.remove(&path).expect("occupied path");
            for slot in slots {
                let mut target = path.clone();
                if let Some(label) = slot.label {
                    target[depth - 1] = bounded(format!("{}%3A{name}", labels[label]));
                }
                files.entry(target).or_default().push(slot);
            }
        }
    }
    moved
}

/// Files that still share a path take a digest of their public key.
/// Directories at one path name the same directory and stay (upstream: only
/// files are hard-linked inodes; directories are per name).
fn digest_conflicts(files: &mut Files, placements: &[Placement]) -> Result<bool> {
    let paths: Vec<Vec<String>> = files
        .iter()
        .filter(|(_, slots)| {
            owners(
                slots
                    .iter()
                    .filter(|slot| !slot.directory)
                    .map(|slot| slot.item),
            ) > 1
        })
        .map(|(path, _)| path.clone())
        .collect();
    let moved = !paths.is_empty();
    for path in paths {
        let slots = files.remove(&path).expect("occupied path");
        let mut targets = BTreeSet::new();
        for slot in slots {
            if slot.directory {
                files.entry(path.clone()).or_default().push(slot);
                continue;
            }
            let mut target = path.clone();
            if !slot.digested {
                let leaf = target.pop().expect("non-empty path");
                target.push(format!(
                    "{leaf}~{}",
                    digest(&placements[slot.placement].key)
                ));
            }
            ensure!(
                targets.insert(target.clone()),
                "catalog keys collide below {}",
                show(&path)
            );
            files.entry(target).or_default().push(Slot {
                digested: true,
                ..slot
            });
        }
    }
    Ok(moved)
}

enum Member {
    File(Vec<String>),
    Directory(Vec<String>),
}

/// Names that differ only by case would merge on case-insensitive filesystems.
/// On-disk names are ASCII, because `component` percent-encodes every other
/// byte: the ASCII fold is the whole case fold, and canonically equivalent
/// names never share a name. Files take a digest of their key, directories
/// one of their path. Directory resources are directories here too.
fn fold_names(
    files: &mut Files,
    placements: &[Placement],
    folded: &mut BTreeSet<Vec<String>>,
) -> bool {
    let mut groups: BTreeMap<(Vec<String>, String), Vec<Member>> = BTreeMap::new();
    let mut directories = BTreeSet::new();
    let mut group = |path: &[String], member: Member| {
        let (parent, [name]) = path.split_at(path.len() - 1) else {
            unreachable!("non-empty path")
        };
        groups
            .entry((parent.to_vec(), name.to_ascii_lowercase()))
            .or_default()
            .push(member);
    };
    for (path, slots) in files.iter() {
        let directory = slots.iter().all(|slot| slot.directory);
        for depth in 1..path.len() {
            if directories.insert(path[..depth].to_vec()) {
                group(&path[..depth], Member::Directory(path[..depth].to_vec()));
            }
        }
        if directory {
            directories.insert(path.clone());
            group(path, Member::Directory(path.clone()));
        } else {
            group(path, Member::File(path.clone()));
        }
    }
    let mut leaves: BTreeMap<Vec<String>, BTreeMap<usize, String>> = BTreeMap::new();
    let mut renamed: BTreeMap<Vec<String>, String> = BTreeMap::new();
    for (_, members) in groups {
        if members.len() < 2 {
            continue;
        }
        for member in members {
            match member {
                Member::File(path) => {
                    for slot in &files[&path] {
                        if !slot.folded {
                            let name = path.last().expect("non-empty path");
                            leaves.entry(path.clone()).or_default().insert(
                                slot.item,
                                format!("{name}~{}", digest(&placements[slot.placement].key)),
                            );
                        }
                    }
                }
                Member::Directory(path) => {
                    if folded.insert(path.clone()) {
                        let name = path.last().expect("non-empty path");
                        renamed.insert(path.clone(), format!("{name}~{}", digest(&show(&path))));
                    }
                }
            }
        }
    }
    if leaves.is_empty() && renamed.is_empty() {
        return false;
    }
    for (path, slots) in std::mem::take(files) {
        let mut moved = path.clone();
        for depth in 1..path.len() {
            if let Some(name) = renamed.get(&path[..depth]) {
                moved[depth - 1] = name.clone();
            }
        }
        for slot in slots {
            let mut target = moved.clone();
            let leaf = leaves
                .get(&path)
                .and_then(|by_item| by_item.get(&slot.item));
            if let Some(leaf) = leaf {
                *target.last_mut().expect("non-empty path") = leaf.clone();
            }
            files.entry(target).or_default().push(Slot {
                folded: leaf.is_some() || slot.folded,
                ..slot
            });
        }
    }
    true
}

fn finish(files: Files, service_dirs: Vec<String>, node_limit: usize) -> Result<Layout> {
    // Lowercased path prefix -> whether it is a file. Service directories are
    // directories; every other prefix must keep one kind.
    let mut kinds: BTreeMap<String, bool> = service_dirs
        .iter()
        .map(|directory| (directory.to_ascii_lowercase(), false))
        .collect();
    let mut nodes = 1 + service_dirs.len();
    // A service directory is counted once, also when a path names it as an ancestor.
    let mut directories: BTreeSet<Vec<String>> =
        service_dirs.iter().map(|name| vec![name.clone()]).collect();
    let mut resources: BTreeMap<Vec<String>, usize> = BTreeMap::new();
    let mut out = BTreeMap::new();
    for (path, slots) in files {
        // A directory resource and a file never share a path: one of them
        // took a label or a digest above, or this is not resolved.
        ensure!(
            slots
                .iter()
                .all(|slot| slot.directory == slots[0].directory),
            "path conflict is not resolved: {}",
            show(&path)
        );
        let directory = slots[0].directory;
        ensure!(
            path.iter().all(|part| {
                !part.is_empty()
                    && part != "."
                    && part != ".."
                    && part.is_ascii()
                    && !part.contains(['/', '\0'])
            }),
            "unsafe catalog path: {}",
            show(&path)
        );
        for depth in 1..path.len() {
            if directories.insert(path[..depth].to_vec()) {
                nodes += 1;
            }
        }
        if directory {
            if directories.insert(path.clone()) {
                nodes += 1;
            }
            // Several services may name one directory; it is one entry.
            resources.entry(path.clone()).or_insert(slots[0].placement);
        } else {
            nodes += 1;
        }
        // Directories and files share one namespace on case-insensitive filesystems.
        for depth in 1..=path.len() {
            let name = path[..depth]
                .iter()
                .map(|part| part.to_ascii_lowercase())
                .collect::<Vec<_>>()
                .join("/");
            let is_file = depth == path.len() && !directory;
            if let Some(previous) = kinds.insert(name, is_file) {
                ensure!(
                    previous == is_file,
                    "path conflict is not resolved: {}",
                    show(&path[..depth])
                );
            }
        }
        if directory {
            continue;
        }
        let [slot] = slots.as_slice() else {
            bail!("path conflict is not resolved: {}", show(&path));
        };
        out.insert(path, slot.placement);
    }
    ensure!(nodes <= node_limit, "catalog exceeds projected node limit");
    Ok(Layout {
        service_dirs,
        files: out,
        directories: resources,
    })
}

/// Resolve every placement to one on-disk path with the upstream rules: a file
/// that prefixes a longer path of its own service moves under `~value`; a
/// merged name that several services provide takes their service labels; a
/// skill directory shared by services is split per service; whatever still
/// collides, or differs only by case, takes a digest. A directory resource is
/// a directory whose entries below it are its children.
pub(crate) fn layout(services: &[String], placements: &[Placement]) -> Result<Layout> {
    layout_with_limit(services, placements, MAX_PROJECTED_NODES)
}

fn layout_with_limit(
    services: &[String],
    placements: &[Placement],
    node_limit: usize,
) -> Result<Layout> {
    let labels: Vec<String> = services
        .iter()
        .map(|name| portable(component(name)))
        .collect();
    let service_dirs = service_directories(services, &labels)?;
    let mut files = Files::new();
    for (index, placement) in placements.iter().enumerate() {
        let (mut path, label) = match placement.view {
            View::Service => {
                let service = placement.service.expect("a service view needs a service");
                (vec![service_dirs[service].clone()], Some(service))
            }
            View::Merged => (Vec::new(), placement.service),
        };
        ensure!(!placement.path.is_empty(), "empty catalog path");
        path.extend(placement.path.iter().map(|part| portable(part.clone())));
        let slots = files.entry(path).or_default();
        if !slots.iter().any(|slot| slot.item == placement.item) {
            slots.push(Slot {
                placement: index,
                item: placement.item,
                label,
                directory: placement.directory,
                renamed: false,
                digested: false,
                folded: false,
            });
        }
    }
    let mut folded = BTreeSet::new();
    for _ in 0..SETTLE_PASSES {
        let mut moved = relocate_prefix_files(&mut files);
        moved |= label_conflicts(&mut files, &labels);
        moved |= digest_conflicts(&mut files, placements)?;
        moved |= fold_names(&mut files, placements, &mut folded);
        if !moved {
            return finish(files, service_dirs, node_limit);
        }
    }
    bail!("catalog paths do not settle within {SETTLE_PASSES} passes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_unique_and_confined() {
        assert_eq!(uri_path("foo://a/b/c"), ["foo", "a", "b", "c"]);
        let uris = [
            "x://a/b",
            "x:a/b",
            "x:///a/b",
            "x://a//b",
            "x://a/b/",
            "x://a/b?q/a",
            "x://a/b%3Fq/a",
            "x://a/b#q/a",
            "x://a/../b",
            "x://a/%2E%2E/b",
            "x://a/~empty/b",
            "x://a/雪",
            "raw",
            "x://a/./b",
        ];
        let paths: BTreeSet<_> = uris.iter().map(|s| uri_path(s)).collect();
        assert_eq!(paths.len(), uris.len());
        for p in paths.into_iter().flatten() {
            assert!(!["", ".", ".."].contains(&p.as_str()) && !p.contains('/'));
        }
        assert!(component(&"x".repeat(300)).len() <= 255);
        assert!(uri_path(&format!("x://{}", "abc/".repeat(1500))).len() <= 2);
        assert_eq!(component("a/b"), "a%2Fb");
    }

    #[test]
    fn bounded_names_preserve_the_encoded_component_and_original_uri_hashes() {
        let name = "á.".repeat(90);
        let encoded = "%C3%A1.".repeat(90);
        assert_eq!(
            component(&name),
            format!("~sha256-{:x}", Sha256::digest(encoded.as_bytes()))
        );
        let uri = format!("docs://library/{}?revision=one", "section/".repeat(390));
        assert_eq!(
            uri_path(&uri),
            [
                "docs".to_owned(),
                format!("~uri-{:x}", Sha256::digest(uri.as_bytes()))
            ]
        );
    }

    fn path(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| part.to_string()).collect()
    }

    fn at(item: usize, service: Option<usize>, view: View, path: Vec<String>) -> Placement {
        Placement {
            service,
            view,
            path,
            key: format!("key{item}"),
            item,
            directory: false,
        }
    }

    /// A resource advertised as `inode/directory`.
    fn directory(item: usize, service: usize, view: View, path: Vec<String>) -> Placement {
        Placement {
            directory: true,
            ..at(item, Some(service), view, path)
        }
    }

    /// Both views of one resource, plus the skill views of a `skill://` file
    /// (upstream `add_resource`).
    fn add(placements: &mut Vec<Placement>, item: usize, service: usize, uri: &str) {
        let parts = uri_path(uri);
        let mut resources = vec!["resources".to_owned()];
        resources.extend(parts.iter().cloned());
        for view in [View::Service, View::Merged] {
            placements.push(at(item, Some(service), view, resources.clone()));
            if uri.starts_with("skill://") {
                let mut skills = vec!["skills".to_owned()];
                skills.extend(parts[1..].iter().cloned());
                placements.push(at(item, Some(service), view, skills));
            }
        }
    }

    fn paths(layout: &Layout, prefix: &str) -> Vec<String> {
        layout
            .files
            .keys()
            .map(|path| show(path))
            .filter(|path| path == prefix || path.starts_with(&format!("{prefix}/")))
            .collect()
    }

    #[test]
    fn prefix_collisions_keep_both_files() {
        let placements = [
            at(
                0,
                None,
                View::Merged,
                path(&["resources", "foo", "a", "b", "c"]),
            ),
            at(1, None, View::Merged, path(&["resources", "foo", "a", "b"])),
            at(
                2,
                None,
                View::Merged,
                path(&["resources", "foo", "a", "b", "%7Evalue"]),
            ),
        ];
        let layout = layout(&[], &placements).unwrap();
        assert_eq!(
            paths(&layout, "resources/foo/a/b"),
            [
                "resources/foo/a/b/%7Evalue",
                "resources/foo/a/b/c",
                "resources/foo/a/b/~value"
            ]
        );
        assert_eq!(
            layout.files[&path(&["resources", "foo", "a", "b", "~value"])],
            1
        );
    }

    #[test]
    fn a_prefix_of_another_service_takes_labels_instead_of_value() {
        // Upstream: `alpha` serves `docs://a` as a file and `beta` extends the
        // same directory, so the merged directory splits per service.
        let services = ["alpha", "beta"].map(String::from);
        let placements = [
            at(0, Some(0), View::Merged, path(&["resources", "docs", "a"])),
            at(
                1,
                Some(1),
                View::Merged,
                path(&["resources", "docs", "a", "b"]),
            ),
        ];
        let layout = layout(&services, &placements).unwrap();
        assert_eq!(
            paths(&layout, "resources/docs"),
            ["resources/docs/alpha%3Aa", "resources/docs/beta%3Aa/b"]
        );
    }

    #[test]
    fn a_service_prefix_takes_value_inside_a_shared_directory() {
        // Only a service's own extension moves its file; `beta` joins the
        // directory without a conflict.
        let services = ["alpha", "beta"].map(String::from);
        let placements = [
            at(0, Some(0), View::Merged, path(&["resources", "docs", "a"])),
            at(
                1,
                Some(0),
                View::Merged,
                path(&["resources", "docs", "a", "c"]),
            ),
            at(
                2,
                Some(1),
                View::Merged,
                path(&["resources", "docs", "a", "b"]),
            ),
        ];
        let layout = layout(&services, &placements).unwrap();
        assert_eq!(
            paths(&layout, "resources/docs"),
            [
                "resources/docs/a/b",
                "resources/docs/a/c",
                "resources/docs/a/~value"
            ]
        );
    }

    #[test]
    fn merge_names_conflicts_after_services_and_splits_skill_directories() {
        // Upstream vector: two services expose the same three URIs; one is named `tools`.
        let services: Vec<String> = ["alpha", "tools"]
            .iter()
            .map(|name| name.to_string())
            .collect();
        let mut placements = Vec::new();
        for service in 0..2 {
            for (index, uri) in [
                "notes://shared",
                "notes://shared/guide",
                "skill://guide/SKILL.md",
            ]
            .iter()
            .enumerate()
            {
                add(&mut placements, service * 3 + index, service, uri);
            }
        }
        let layout = layout(&services, &placements).unwrap();
        let expected: BTreeMap<Vec<String>, usize> = [
            // Each service keeps its own view; `tools` is a reserved root name.
            (&["alpha", "resources", "notes", "shared", "~value"][..], 0),
            (&["alpha", "resources", "notes", "shared", "guide"][..], 1),
            (&["alpha", "resources", "skill", "guide", "SKILL.md"][..], 2),
            (&["alpha", "skills", "guide", "SKILL.md"][..], 2),
            (
                &["~server-tools", "resources", "notes", "shared", "~value"][..],
                3,
            ),
            (
                &["~server-tools", "resources", "notes", "shared", "guide"][..],
                4,
            ),
            (
                &["~server-tools", "resources", "skill", "guide", "SKILL.md"][..],
                5,
            ),
            (&["~server-tools", "skills", "guide", "SKILL.md"][..], 5),
            // The merged view names conflicting files after their service.
            (&["resources", "notes", "shared", "alpha%3A~value"][..], 0),
            (&["resources", "notes", "shared", "tools%3A~value"][..], 3),
            (&["resources", "notes", "shared", "alpha%3Aguide"][..], 1),
            (&["resources", "notes", "shared", "tools%3Aguide"][..], 4),
            (&["resources", "skill", "guide", "alpha%3ASKILL.md"][..], 2),
            (&["resources", "skill", "guide", "tools%3ASKILL.md"][..], 5),
            // A skill directory is split per service so SKILL.md keeps its files.
            (&["skills", "alpha%3Aguide", "SKILL.md"][..], 2),
            (&["skills", "tools%3Aguide", "SKILL.md"][..], 5),
        ]
        .into_iter()
        .map(|(parts, item)| (path(parts), item))
        .collect();
        // A path maps to the placement that owns it; compare by the item it publishes.
        let files: BTreeMap<Vec<String>, usize> = layout
            .files
            .iter()
            .map(|(path, &placement)| (path.clone(), placements[placement].item))
            .collect();
        assert_eq!(layout.service_dirs, ["alpha", "~server-tools"]);
        assert_eq!(files, expected);
    }

    #[test]
    fn a_tool_without_a_single_service_keeps_the_merged_name() {
        let services: Vec<String> = ["alpha", "tools"]
            .iter()
            .map(|name| name.to_string())
            .collect();
        let placements = [
            at(0, Some(0), View::Merged, path(&["tools", "search"])),
            at(1, Some(1), View::Merged, path(&["tools", "search"])),
            at(2, None, View::Merged, path(&["tools", "search"])),
        ];
        let layout = layout(&services, &placements).unwrap();
        assert_eq!(
            paths(&layout, "tools"),
            [
                "tools/alpha%3Asearch",
                "tools/search",
                "tools/tools%3Asearch"
            ]
        );
        assert_eq!(layout.files[&path(&["tools", "search"])], 2);
    }

    #[test]
    fn same_service_duplicates_and_case_folds_take_digests() {
        // Two instances of one display service list the same URI.
        let services = vec!["alpha".to_owned()];
        let placements = [
            at(
                0,
                Some(0),
                View::Service,
                path(&["resources", "x", "today"]),
            ),
            at(
                1,
                Some(0),
                View::Service,
                path(&["resources", "x", "today"]),
            ),
            at(2, None, View::Merged, path(&["resources", "Report"])),
            at(3, None, View::Merged, path(&["resources", "report"])),
            at(4, None, View::Merged, path(&["resources", "A", "f"])),
            at(5, None, View::Merged, path(&["resources", "a", "g"])),
        ];
        let layout = layout(&services, &placements).unwrap();
        assert_eq!(layout.files.len(), 6);
        assert_eq!(
            layout.files[&path(&[
                "alpha",
                "resources",
                "x",
                &format!("today~{}", digest("key0"))
            ])],
            0
        );
        assert_eq!(
            layout.files[&path(&[
                "alpha",
                "resources",
                "x",
                &format!("today~{}", digest("key1"))
            ])],
            1
        );
        assert_eq!(
            layout.files[&path(&["resources", &format!("Report~{}", digest("key2"))])],
            2
        );
        assert_eq!(
            layout.files[&path(&["resources", &format!("report~{}", digest("key3"))])],
            3
        );
        assert_eq!(
            layout.files[&path(&["resources", &format!("A~{}", digest("resources/A")), "f"])],
            4
        );
        assert_eq!(
            layout.files[&path(&["resources", &format!("a~{}", digest("resources/a")), "g"])],
            5
        );
    }

    #[test]
    fn directory_resources_keep_their_place_and_own_what_is_below() {
        // Upstream `native_skill_file_keeps_one_inode_across_prefix_relocation`,
        // without the Skills extension: `repo://manual` is advertised as a
        // directory; `SKILL.md` has a child below it.
        let services = ["alpha"].map(String::from);
        let mut placements = Vec::new();
        for view in [View::Service, View::Merged] {
            placements.push(directory(
                0,
                0,
                view,
                path(&["resources", "repo", "manual"]),
            ));
            placements.push(at(
                1,
                Some(0),
                view,
                path(&["resources", "repo", "manual", "SKILL.md"]),
            ));
            placements.push(at(
                2,
                Some(0),
                view,
                path(&["resources", "repo", "manual", "SKILL.md", "revision"]),
            ));
        }
        let layout = layout(&services, &placements).unwrap();
        for prefix in ["resources/repo/manual", "alpha/resources/repo/manual"] {
            assert_eq!(
                paths(&layout, prefix),
                [
                    format!("{prefix}/SKILL.md/revision"),
                    format!("{prefix}/SKILL.md/~value")
                ],
                "{prefix}"
            );
        }
        assert_eq!(
            layout.directories.keys().cloned().collect::<BTreeSet<_>>(),
            [
                path(&["alpha", "resources", "repo", "manual"]),
                path(&["resources", "repo", "manual"])
            ]
            .into_iter()
            .collect()
        );
        // Root and the service directory, then resources/repo/manual (the
        // directory resource), SKILL.md and its two entries, in both views.
        assert!(layout_with_limit(&services, &placements, 14).is_ok());
        assert!(layout_with_limit(&services, &placements, 13).is_err());
    }

    #[test]
    fn directory_resources_take_labels_in_a_merge_conflict() {
        // Upstream: a name from several services conflicts when one of them is
        // a file or a directory that is itself a resource.
        let services = ["alpha", "beta"].map(String::from);
        let placements = [
            directory(0, 0, View::Merged, path(&["resources", "docs", "a"])),
            at(
                1,
                Some(0),
                View::Merged,
                path(&["resources", "docs", "a", "c"]),
            ),
            at(2, Some(1), View::Merged, path(&["resources", "docs", "a"])),
            directory(3, 1, View::Merged, path(&["resources", "shared"])),
            directory(4, 0, View::Merged, path(&["resources", "shared"])),
            at(
                5,
                Some(0),
                View::Merged,
                path(&["resources", "shared", "x"]),
            ),
        ];
        let layout = layout(&services, &placements).unwrap();
        assert_eq!(
            paths(&layout, "resources/docs"),
            ["resources/docs/alpha%3Aa/c", "resources/docs/beta%3Aa"]
        );
        // Two directory resources of one name are each a resource: both
        // take labels. Neither is a file; `x` follows its service.
        assert_eq!(
            paths(&layout, "resources"),
            [
                "resources/alpha%3Ashared/x",
                "resources/docs/alpha%3Aa/c",
                "resources/docs/beta%3Aa"
            ]
        );
        let directories: BTreeSet<Vec<String>> = layout.directories.keys().cloned().collect();
        assert_eq!(
            directories,
            [
                path(&["resources", "alpha%3Ashared"]),
                path(&["resources", "beta%3Ashared"]),
                path(&["resources", "docs", "alpha%3Aa"]),
            ]
            .into_iter()
            .collect()
        );
    }

    #[test]
    fn windows_names_are_portable_on_every_platform() {
        for (remote, on_disk) in [
            ("con", "%63on"),
            ("CON.txt", "%43ON.txt"),
            ("nul", "%6Eul"),
            ("com1", "%63om1"),
            ("LPT9.tar", "%4CPT9.tar"),
            ("com10", "com10"),
            ("console", "console"),
            ("trailing.", "trailing%2E"),
            ("...", "..%2E"),
        ] {
            assert_eq!(portable(component(remote)), on_disk, "{remote}");
        }
        let services: Vec<String> = ["con", "Tools"]
            .iter()
            .map(|name| name.to_string())
            .collect();
        let placements = [at(0, Some(0), View::Service, path(&["tools", "nul."]))];
        let layout = layout(&services, &placements).unwrap();
        assert_eq!(layout.service_dirs, ["%63on", "~server-Tools"]);
        assert_eq!(paths(&layout, "%63on"), ["%63on/tools/%6Eul%2E"]);
    }

    #[test]
    fn percent_encoding_keeps_normalization_variants_apart_on_every_filesystem() {
        // On-disk names are ASCII, so APFS and NTFS find nothing to merge in
        // two names that differ only by Unicode normalization.
        let composed = "caf\u{e9}";
        let decomposed = "cafe\u{301}";
        assert_eq!(component(composed), "caf%C3%A9");
        assert_eq!(component(decomposed), "cafe%CC%81");
        let placements = [
            at(
                0,
                None,
                View::Merged,
                path(&["tools", &component(composed)]),
            ),
            at(
                1,
                None,
                View::Merged,
                path(&["tools", &component(decomposed)]),
            ),
        ];
        let published = layout(&[], &placements).unwrap();
        assert_eq!(
            paths(&published, "tools"),
            ["tools/caf%C3%A9", "tools/cafe%CC%81"]
        );
        // A caller that put the raw name on a path is refused, not published.
        let error = layout(&[], &[at(0, None, View::Merged, path(&["tools", "café"]))])
            .unwrap_err()
            .to_string();
        assert!(error.contains("unsafe catalog path"), "{error}");
    }

    #[test]
    fn service_directories_that_differ_only_by_case_take_digests() {
        let services: Vec<String> = ["Weather", "weather"]
            .iter()
            .map(|name| name.to_string())
            .collect();
        assert_eq!(
            service_directories(&services, &services.clone()).unwrap(),
            [
                format!("Weather~{}", digest("Weather")),
                format!("weather~{}", digest("weather"))
            ]
        );
        assert!(layout(&["dup".to_owned(), "dup".to_owned()], &[]).is_err());
    }

    #[test]
    fn node_limit_counts_directories_and_files() {
        let entry = || at(0, None, View::Merged, path(&["resources", "a", "b"]));
        // Root, resources, resources/a and the file.
        let error = layout_with_limit(&[], &[entry()], 3)
            .unwrap_err()
            .to_string();
        assert!(error.contains("projected node limit"), "{error}");
        assert!(layout_with_limit(&[], &[entry()], 4).is_ok());
        // The root and an empty service directory count as well.
        assert!(layout_with_limit(&["alpha".to_owned()], &[], 2).is_ok());
        assert!(layout_with_limit(&["alpha".to_owned()], &[], 1).is_err());
    }
}
