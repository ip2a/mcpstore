//! Publishing a catalog as a directory, and replacing it with a newer one.
//!
//! A generation is built in a private staging directory beside its destination
//! and verified in full before anything is renamed. The registration's
//! `pending` field is the journal: it is written before the first rename and
//! cleared after the last, so a run that finds it recovers from what the root,
//! the backup and the staging directory hold, and stops when none of them is a
//! complete generation.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::binding::{
    lock_name, new_id, Binding, Limits, Pending, Registry, DEFAULT_MAX_RESOURCE_BYTES,
    DEFAULT_MAX_TOTAL_BYTES,
};
use super::mount::{split_url, Mount};
use super::platform;
use super::upstream::search::SearchEntry;
use super::upstream::tree::{
    component, layout, uri_path, Layout, Placement, View, MANIFEST_DIR, NAMESPACES, PROMPTS,
};
use super::upstream::{search, tool, CatalogBudget};
use super::PublishArgs;
use crate::gateway::{project_template_instance, FsBinding, FsCatalog, FsItem, FsKind};
use crate::BoxErr;
use mcpstore::ScopeRef;

mod management;
pub(crate) use management::{manage_scope, management_status};

fn require_directory(path: &Path) -> Result<(), String> {
    let metadata =
        fs::symlink_metadata(path).map_err(|cause| format!("{}: {cause}", path.display()))?;
    if !metadata.is_dir() || platform::is_link(&metadata) {
        return Err(format!("{} is not a plain directory", path.display()));
    }
    Ok(())
}

const MANIFEST: &str = "fs.json";
const MANIFEST_FORMAT: u32 = 1;
/// A tool entry is a Bash script; on Windows it is a PowerShell script.
pub(super) const TOOL_SUFFIX: &str = if cfg!(windows) { ".ps1" } else { "" };
pub(super) const SEARCH: &str = if cfg!(windows) {
    "search.ps1"
} else {
    "search"
};
/// Most resource reads in flight at once.
const CONCURRENCY: usize = 4;

/// `.mcpstore/fs.json`: everything a later run needs to recognize the
/// directory as the generation it published. No credential is in it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Manifest {
    format: u32,
    /// The registration that published the directory.
    pub(super) binding_id: String,
    /// The surface every request from the directory asserts.
    pub(super) binding: FsBinding,
    /// Digest of the mount catalog this generation was published from.
    catalog_digest: String,
    generation: u64,
    /// Public services of the scope, with or without entries.
    services: Vec<String>,
    pub(super) items: Vec<Item>,
    /// Every directory that is a service directory or a directory resource,
    /// `/`-separated; the directories above the files are implied.
    directories: Vec<String>,
    /// On-disk path below the root, `/`-separated` → what it holds.
    pub(super) paths: BTreeMap<String, PathEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Item {
    pub(super) kind: FsKind,
    /// The public key a call, a read or a render names.
    pub(super) key: String,
    services: Vec<String>,
    layout_key: String,
    /// MIME type of a published resource's bytes, else the advertised one.
    mime_type: Option<String>,
    /// The template item a `--resource` instance was materialized from.
    template: Option<usize>,
    /// The list handler's descriptor; `null` for a template instance.
    pub(super) descriptor: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PathEntry {
    /// The item the file publishes; `None` for the search script.
    pub(super) item: Option<usize>,
    pub(super) executable: bool,
    size: u64,
    /// BLAKE3 of the file's bytes.
    digest: String,
}

impl Manifest {
    /// Every path the generation states: its files, the manifest, and every
    /// directory above or at a stated directory.
    fn expected(&self) -> Expected {
        let files: BTreeSet<Vec<String>> = self
            .paths
            .keys()
            .map(|path| split(path))
            .chain([vec![MANIFEST_DIR.to_string(), MANIFEST.to_string()]])
            .collect();
        let directories: BTreeSet<Vec<String>> = self
            .directories
            .iter()
            .flat_map(|path| {
                let path = split(path);
                std::iter::once(path.clone()).chain(above(&path))
            })
            .chain(files.iter().flat_map(|path| above(path)))
            .collect();
        Expected { files, directories }
    }
}

/// One complete directory, ready to be written.
struct Generation {
    manifest: Manifest,
    /// Every file below the root except the manifest itself.
    files: BTreeMap<Vec<String>, File>,
}

struct File {
    bytes: Rc<[u8]>,
    executable: bool,
}

/// What one generation is made of: the catalog, where its entries go, and
/// the bytes read from the mount.
struct Loaded<'a> {
    catalog: &'a FsCatalog,
    plan: Plan,
    contents: HashMap<usize, (Rc<[u8]>, Option<String>)>,
    /// Template instance item → template item.
    instances: HashMap<usize, usize>,
}

/// The paths a manifest states, component-wise.
struct Expected {
    files: BTreeSet<Vec<String>>,
    directories: BTreeSet<Vec<String>>,
}

/// Where a root's staging and backup directories are: beside it.
struct Locations {
    root: PathBuf,
    staging: PathBuf,
    backup: PathBuf,
}

impl Locations {
    /// Named after the root and after the registration, so the run that
    /// owns the root finds them again and no other registration does.
    fn of(registration: &Binding) -> Result<Self, String> {
        let name = registration
            .root
            .file_name()
            .ok_or_else(|| format!("{} names no directory", registration.root.display()))?;
        let beside = |kind: &str| {
            let mut staging = OsString::from(".");
            staging.push(name);
            staging.push(format!(".mcpstore-{kind}-{}", registration.id));
            registration.root.with_file_name(staging)
        };
        Ok(Self {
            root: registration.root.clone(),
            staging: beside("staging"),
            backup: beside("backup"),
        })
    }
}

/// A staging directory, removed when dropped unless it was moved into place.
struct Staging {
    path: PathBuf,
    keep: bool,
}

impl Staging {
    fn at(path: PathBuf) -> Self {
        // Cleanup is armed only once this run creates the staging directory.
        Self { path, keep: true }
    }

    /// Move the staged generation to `root`.
    fn publish(&mut self, root: &Path) -> io::Result<()> {
        platform::rename_no_replace(&self.path, root)?;
        self.keep = true;
        Ok(())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.keep {
            let _ = discard(&self.path);
        }
    }
}

/// What the catalog becomes on disk, resolved by the upstream rules.
struct Plan {
    layout: Layout,
    /// Placement index → catalog item.
    entries: Vec<usize>,
    /// Per item, the files it is published as, in layout order.
    paths: Vec<Vec<Vec<String>>>,
}

impl Plan {
    fn of(catalog: &FsCatalog, root: &Path) -> Result<Self, BoxErr> {
        let placements = placements(catalog);
        let layout = layout(&catalog.services, &placements)?;
        let mut paths = vec![Vec::new(); catalog.items.len()];
        for (path, placement) in &layout.files {
            paths[placements[*placement].item].push(path.clone());
        }
        // Refused before anything is read or written when the platform could
        // not address the longest path.
        let directories: Vec<&[String]> = layout
            .service_dirs
            .iter()
            .map(|name| std::slice::from_ref(name))
            .chain(layout.files.keys().map(Vec::as_slice))
            .chain(layout.directories.keys().map(Vec::as_slice))
            .collect();
        for path in directories {
            platform::check_path(root, &show(path))?;
        }
        platform::check_path(root, &format!("{MANIFEST_DIR}/{MANIFEST}"))?;
        Ok(Self {
            entries: placements.iter().map(|placement| placement.item).collect(),
            paths,
            layout,
        })
    }
}

/// Both views of every item (upstream `add_tool`, `insert_resource`): the
/// merged entry, and the entry of the one service that owns it. A tool served
/// by several services, or a mount-wide helper, has no service entry: the path
/// would claim a fixed backend. A `skill://` resource is a resource and a
/// skill file.
fn placements(catalog: &FsCatalog) -> Vec<Placement> {
    let mut placements = Vec::new();
    for (item_index, item) in catalog.items.iter().enumerate() {
        let owner = match item.display_services.as_slice() {
            [service] => catalog.services.iter().position(|listed| listed == service),
            _ => None,
        };
        let directory = is_directory(item);
        let mut place = |namespace: &str, below: Vec<String>| {
            let mut path = vec![namespace.to_string()];
            path.extend(below);
            for view in [View::Merged, View::Service] {
                if view == View::Service && owner.is_none() {
                    continue;
                }
                placements.push(Placement {
                    service: owner,
                    view,
                    path: path.clone(),
                    key: item.key.clone(),
                    item: item_index,
                    directory,
                });
            }
        };
        match item.kind {
            FsKind::Tool => place(
                NAMESPACES[0],
                vec![format!("{}{TOOL_SUFFIX}", component(&item.layout_key))],
            ),
            FsKind::Prompt => place(
                PROMPTS,
                vec![component(&format!("{}.json", item.layout_key))],
            ),
            FsKind::Resource => place(NAMESPACES[1], uri_path(&item.layout_key)),
            FsKind::SkillFile => {
                let parts = uri_path(&item.layout_key);
                place(NAMESPACES[1], parts.clone());
                place(NAMESPACES[2], parts[1..].to_vec());
            }
            // A template is a definition in the manifest, not a file.
            FsKind::ResourceTemplate => {}
        }
    }
    placements
}

/// The bytes of every concrete resource and skill file the catalog lists, read
/// through the mount once per public URI. The generation limit is checked as
/// the bytes arrive, over every alias they are published as.
async fn read_resources(
    mount: &Mount,
    catalog: &FsCatalog,
    plan: &Plan,
    limits: Limits,
) -> Result<HashMap<usize, (Rc<[u8]>, Option<String>)>, BoxErr> {
    let listed = catalog
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            matches!(item.kind, FsKind::Resource | FsKind::SkillFile) && !is_directory(item)
        })
        .map(|(index, item)| (index, item.key.as_str(), item.layout_key.as_str()));
    let mut reads = stream::iter(listed)
        .map(|(index, key, public)| async move {
            (
                index,
                public,
                mount.read_resource(key, limits.max_resource_bytes).await,
            )
        })
        .buffered(CONCURRENCY);
    let mut contents = HashMap::new();
    let mut total = 0usize;
    while let Some((index, public, read)) = reads.next().await {
        let (bytes, mime) = read.map_err(|error| format!("reading {public}: {error}"))?;
        total += bytes.len() * plan.paths[index].len();
        within(total, &format!("resource {public}"), limits.max_total_bytes)?;
        contents.insert(index, (Rc::from(bytes), mime));
    }
    Ok(contents)
}

/// The search index: every entry under a merged namespace, in tree order. A
/// directory resource is a row like any other resource, as upstream's
/// `add_search` walks it.
fn search_rows<'a>(catalog: &'a FsCatalog, plan: &Plan) -> Vec<(String, SearchEntry<'a>)> {
    let mut rows: BTreeMap<Vec<String>, usize> = plan
        .layout
        .files
        .iter()
        .map(|(path, placement)| (path.clone(), plan.entries[*placement]))
        .collect();
    for (path, placement) in &plan.layout.directories {
        rows.entry(path.clone()).or_insert(plan.entries[*placement]);
    }
    rows.into_iter()
        .map(|(path, index)| {
            let item = &catalog.items[index];
            let entry = match item.kind {
                FsKind::Tool | FsKind::Prompt => SearchEntry {
                    name: Some(&item.layout_key),
                    description: item.descriptor["description"].as_str(),
                    ..Default::default()
                },
                _ => SearchEntry {
                    uri: Some(&item.layout_key),
                    description: item.descriptor["description"].as_str(),
                    ..Default::default()
                },
            };
            (show(&path), entry)
        })
        .collect()
}

/// A prompt definition as a readable file.
fn prompt_file(descriptor: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec_pretty(descriptor).expect("a prompt descriptor serializes");
    bytes.push(b'\n');
    bytes
}

fn generation(
    loaded: &Loaded<'_>,
    registration: &Binding,
    number: u64,
    executable: &Path,
) -> Result<Generation, BoxErr> {
    let catalog = loaded.catalog;
    let plan = &loaded.plan;
    let budget = CatalogBudget::default();
    let mut files = BTreeMap::new();
    let mut paths = BTreeMap::new();
    let mut items = Vec::with_capacity(catalog.items.len());
    let mut total = 0usize;
    for (index, item) in catalog.items.iter().enumerate() {
        let (content, executable_file, read_mime) = match item.kind {
            FsKind::Tool => (
                Some(Rc::<[u8]>::from(if cfg!(windows) {
                    tool::powershell::script(executable, &item.key, &item.descriptor)
                } else {
                    tool::script(executable, &item.key, &item.descriptor)
                })),
                true,
                None,
            ),
            FsKind::Prompt => (Some(Rc::from(prompt_file(&item.descriptor))), false, None),
            FsKind::Resource | FsKind::SkillFile if is_directory(item) => (None, false, None),
            FsKind::Resource | FsKind::SkillFile => {
                let Some((bytes, mime)) = loaded.contents.get(&index) else {
                    return Err(format!("resource {} was not read", item.key).into());
                };
                (Some(Rc::clone(bytes)), false, mime.clone())
            }
            FsKind::ResourceTemplate => (None, false, None),
        };
        items.push(Item {
            kind: item.kind,
            key: item.key.clone(),
            services: item.display_services.clone(),
            layout_key: item.layout_key.clone(),
            mime_type: read_mime
                .or_else(|| item.descriptor["mimeType"].as_str().map(str::to_string)),
            template: loaded.instances.get(&index).copied(),
            descriptor: item.descriptor.clone(),
        });
        let Some(bytes) = content else {
            continue;
        };
        // Every alias shares one content; the catalog budget is charged once.
        budget.charge(bytes.len())?;
        for path in &plan.paths[index] {
            total += bytes.len();
            within(total, &show(path), registration.limits.max_total_bytes)?;
            files.insert(
                path.clone(),
                File {
                    bytes: Rc::clone(&bytes),
                    executable: executable_file,
                },
            );
            paths.insert(
                show(path),
                PathEntry {
                    item: Some(index),
                    executable: executable_file,
                    size: bytes.len() as u64,
                    digest: blake3::hash(&bytes).to_hex().to_string(),
                },
            );
        }
    }
    let rows = search_rows(catalog, plan);
    let script = if cfg!(windows) {
        search::powershell(executable, &rows, &budget)?
    } else {
        search::script(executable, &rows, &budget)?
    };
    total += script.len();
    within(total, SEARCH, registration.limits.max_total_bytes)?;
    files.insert(
        vec![SEARCH.to_string()],
        File {
            bytes: Rc::from(script.clone()),
            executable: true,
        },
    );
    paths.insert(
        SEARCH.to_string(),
        PathEntry {
            item: None,
            executable: true,
            size: script.len() as u64,
            digest: blake3::hash(&script).to_hex().to_string(),
        },
    );
    let mut directories: Vec<String> = plan.layout.service_dirs.clone();
    directories.extend(plan.layout.directories.keys().map(|path| show(path)));
    Ok(Generation {
        manifest: Manifest {
            format: MANIFEST_FORMAT,
            binding_id: registration.id.clone(),
            binding: catalog.binding.clone(),
            catalog_digest: catalog.digest.clone(),
            generation: number,
            services: catalog.services.clone(),
            items,
            directories,
            paths,
        },
        files,
    })
}

/// Whether a generation may still grow to `total` bytes, once `name` is added.
fn within(total: usize, name: &str, limit: usize) -> Result<(), BoxErr> {
    if total > limit {
        return Err(format!(
            "the generation is over the {limit} byte limit of this directory once {name} is \
             added; publish again with --max-total-bytes"
        )
        .into());
    }
    Ok(())
}

/// Write a generation to a directory that does not exist yet, then read it
/// back: what is written is what verifies.
#[cfg(test)]
fn write(dir: &Path, generation: &Generation) -> Result<(), String> {
    platform::create_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    write_contents(dir, generation)
}

fn write_contents(dir: &Path, generation: &Generation) -> Result<(), String> {
    let failed = |path: &Path, cause: io::Error| format!("{}: {cause}", path.display());
    let expected = generation.manifest.expected();
    for directory in &expected.directories {
        let path = join(dir, directory);
        platform::create_dir(&path).map_err(|cause| failed(&path, cause))?;
    }
    for (path, file) in &generation.files {
        let path = join(dir, path);
        platform::create_file(&path, &file.bytes, file.executable)
            .map_err(|cause| failed(&path, cause))?;
    }
    let manifest = serde_json::to_vec_pretty(&generation.manifest)
        .map_err(|cause| format!("serializing the manifest: {cause}"))?;
    let path = dir.join(MANIFEST_DIR).join(MANIFEST);
    platform::create_file(&path, &manifest, false).map_err(|cause| failed(&path, cause))?;
    verify(dir, &generation.manifest).map_err(|difference| {
        format!(
            "the generation written to {} does not match its manifest: {difference}",
            dir.display()
        )
    })
}

/// Everything below `dir`, in component order, with the metadata of the entry
/// itself: links are listed, not followed.
fn entries(dir: &Path) -> io::Result<Vec<(Vec<String>, fs::Metadata)>> {
    fn walk(
        prefix: &[String],
        dir: &Path,
        out: &mut Vec<(Vec<String>, fs::Metadata)>,
    ) -> io::Result<()> {
        let mut children: Vec<_> = fs::read_dir(dir)?.collect::<io::Result<_>>()?;
        children.sort_by_key(|child| child.file_name());
        for child in children {
            let metadata = child.metadata()?;
            let mut path = prefix.to_vec();
            path.push(child.file_name().into_string().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected non-UTF-8 entry name",
                )
            })?);
            if metadata.is_dir() && !platform::is_link(&metadata) {
                out.push((path.clone(), metadata));
                walk(&path, &child.path(), out)?;
            } else {
                out.push((path, metadata));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(&[], dir, &mut out)?;
    Ok(out)
}

/// Whether `root` is exactly the generation `manifest` states: nothing
/// inserted, removed, replaced, re-permissioned or linked.
fn verify(root: &Path, manifest: &Manifest) -> Result<(), String> {
    let expected = manifest.expected();
    let manifest_path = format!("{MANIFEST_DIR}/{MANIFEST}");
    let found =
        entries(root).map_err(|cause| format!("{} cannot be read: {cause}", root.display()))?;
    let mut found_files = BTreeSet::new();
    let mut found_directories = BTreeSet::new();
    let mut problems = Vec::new();
    for (path, metadata) in &found {
        let name = show(path);
        if platform::is_link(metadata) {
            problems.push(format!("{name} is a link"));
        } else if metadata.is_dir() {
            found_directories.insert(path.clone());
            if !expected.directories.contains(path) {
                problems.push(format!("{name} is a directory the manifest does not state"));
            }
        } else if !metadata.is_file() {
            problems.push(format!("{name} is not a regular file"));
        } else {
            found_files.insert(path.clone());
            match manifest.paths.get(&name) {
                None if name == manifest_path => {}
                None => problems.push(format!("{name} is not in the manifest")),
                Some(entry) => match fs::read(join(root, path)) {
                    Err(cause) => problems.push(format!("{name} cannot be read: {cause}")),
                    Ok(bytes) if bytes.len() as u64 != entry.size => problems.push(format!(
                        "{name} is {} bytes; the manifest states {}",
                        bytes.len(),
                        entry.size
                    )),
                    Ok(_) if !platform::mode_matches(metadata, entry.executable) => {
                        problems.push(format!("{name} no longer has the mode the manifest states"))
                    }
                    Ok(bytes) if blake3::hash(&bytes).to_hex().as_str() != entry.digest => problems
                        .push(format!(
                            "{name} no longer holds the bytes the manifest states"
                        )),
                    Ok(_) => {}
                },
            }
        }
    }
    for path in expected.files.difference(&found_files) {
        problems.push(format!("{} is missing", show(path)));
    }
    for path in expected.directories.difference(&found_directories) {
        problems.push(format!("{} is missing", show(path)));
    }
    match problems.first() {
        Some(first) => Err(match problems.len() {
            1 => first.clone(),
            _ => format!("{first} (and {} more)", problems.len() - 1),
        }),
        None => Ok(()),
    }
}

/// The manifest of the directory published at `root`.
pub(super) fn read_manifest(root: &Path) -> Result<Manifest, String> {
    let name = format!("{MANIFEST_DIR}/{MANIFEST}");
    let path = root.join(MANIFEST_DIR).join(MANIFEST);
    let refused = |reason: &str| format!("{name} is not a manifest: {reason}");
    require_directory(root)?;
    require_directory(&root.join(MANIFEST_DIR))?;
    let metadata = fs::symlink_metadata(&path).map_err(|_| format!("has no {name}"))?;
    if platform::is_link(&metadata) || !metadata.is_file() {
        return Err(refused("it is not a regular file"));
    }
    let manifest: Manifest =
        serde_json::from_slice(&fs::read(&path).map_err(|cause| refused(&cause.to_string()))?)
            .map_err(|cause| refused(&cause.to_string()))?;
    if manifest.format != MANIFEST_FORMAT {
        return Err(format!(
            "{name} has format {}; this mcpstore reads format {MANIFEST_FORMAT}",
            manifest.format
        ));
    }
    Ok(manifest)
}

/// How `dir` stands in the eyes of registration `id`.
fn state(dir: &Path, id: &str) -> String {
    match absent(dir) {
        Ok(true) => return "is absent".to_string(),
        Ok(false) => {}
        Err(cause) => return cause,
    }
    match read_manifest(dir) {
        Err(error) => error,
        Ok(manifest) if manifest.binding_id != id => {
            format!(
                "was published by another registration ({})",
                manifest.binding_id
            )
        }
        Ok(manifest) => match verify(dir, &manifest) {
            Ok(()) => format!("holds generation {} intact", manifest.generation),
            Err(difference) => {
                format!("holds generation {}, but {difference}", manifest.generation)
            }
        },
    }
}

/// Whether `dir` holds exactly generation `number` of registration `id`.
fn complete(dir: &Path, id: &str, number: u64) -> bool {
    read_manifest(dir).is_ok_and(|manifest| {
        manifest.binding_id == id && manifest.generation == number && verify(dir, &manifest).is_ok()
    })
}

fn settled(registration: &Binding, generation: u64) -> Binding {
    Binding {
        generation,
        pending: None,
        ..registration.clone()
    }
}

/// Whether nothing is at `path`; a dangling link is something.
fn absent(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(format!("{} cannot be examined: {error}", path.display())),
        Ok(_) => Ok(false),
    }
}

/// Remove a staging or backup directory of this tool, or a link in its place.
fn discard(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(metadata) if platform::is_link(&metadata) => fs::remove_file(path),
        Ok(_) => fs::remove_dir_all(path),
        Err(error) => Err(error),
    }
}

/// Remove the staging and the backup directories; a removal that fails is
/// reported, not retried.
fn clear(locations: &Locations) -> Vec<String> {
    [&locations.staging, &locations.backup]
        .into_iter()
        .filter_map(|path| {
            discard(path)
                .err()
                .map(|cause| format!("{} could not be removed: {cause}", path.display()))
        })
        .collect()
}

/// How an interrupted run ended.
enum Recovery {
    /// The root holds a complete generation of this registration.
    Settled(Binding),
    /// The first publication did not complete; the root is absent.
    NothingPublished,
}

/// Finish or undo what an interrupted run left, from the journal, the
/// manifests and the bytes on disk. Nothing outside the staging and backup
/// directories is ever removed.
fn recover(registration: &Binding, locations: &Locations) -> Result<Recovery, String> {
    let id = registration.id.as_str();
    let root = &locations.root;
    if let Some(pending) = registration.pending {
        let pending = pending.generation;
        // The root is where the last rename goes: complete, it is the end state.
        if complete(root, id, pending) {
            return Ok(Recovery::Settled(settled(registration, pending)));
        }
        if absent(root)? {
            let moved = |from: &Path, number: u64| {
                platform::rename_no_replace(from, root)
                    .map(|()| Recovery::Settled(settled(registration, number)))
                    .map_err(|cause| {
                        format!("{} could not be moved into place: {cause}", from.display())
                    })
            };
            if complete(&locations.staging, id, pending) {
                return moved(&locations.staging, pending);
            }
            if pending > 1 && complete(&locations.backup, id, pending - 1) {
                // The old generation was set aside and the new one was not
                // completed: the old one goes back.
                return moved(&locations.backup, pending - 1);
            }
            if pending == 1 && absent(&locations.backup)? {
                discard(&locations.staging).map_err(|cause| {
                    format!(
                        "{} could not be removed: {cause}",
                        locations.staging.display()
                    )
                })?;
                return Ok(Recovery::NothingPublished);
            }
        } else if pending > 1 && complete(root, id, pending - 1) {
            // Interrupted before the root was set aside: it still holds the
            // generation it published.
            return Ok(Recovery::Settled(settled(registration, pending - 1)));
        }
        return Err(report(
            registration,
            locations,
            "an interrupted publication left no complete generation in place",
        ));
    }
    let generation = registration.generation;
    if generation == 0 {
        // The first publication did not get as far as the journal.
        clear(locations);
        return Ok(Recovery::NothingPublished);
    }
    if complete(root, id, generation) {
        return Ok(Recovery::Settled(settled(registration, generation)));
    }
    if absent(root)? && complete(&locations.backup, id, generation) {
        platform::rename_no_replace(&locations.backup, root).map_err(|cause| {
            format!(
                "{} could not be restored: {cause}",
                locations.backup.display()
            )
        })?;
        return Ok(Recovery::Settled(settled(registration, generation)));
    }
    Err(format!(
        "{}: {}. Refresh replaces only the exact generation it published. Restore it, or move \
         the entries you want to keep out of the way, delete it and publish it again with \
         `mcpstore fs publish`",
        root.display(),
        state(root, id)
    ))
}

/// Whether a directory holds a complete generation of this registration,
/// whichever number it is.
fn holds_a_generation(registration: &Binding, dir: &Path) -> bool {
    read_manifest(dir).is_ok_and(|manifest| {
        manifest.binding_id == registration.id && verify(dir, &manifest).is_ok()
    })
}

/// Why nothing can go on, and what the user can do about it.
fn report(registration: &Binding, locations: &Locations, what: &str) -> String {
    let root = locations.root.display();
    let mut text = format!("{what}; nothing was deleted.");
    for (part, dir) in [
        ("root", &locations.root),
        ("backup", &locations.backup),
        ("staging", &locations.staging),
    ] {
        text.push_str(&format!(
            "\n  {part} {}: {}",
            dir.display(),
            state(dir, &registration.id)
        ));
    }
    // A complete generation beside an unusable root is moved into place by a
    // refresh once the root is gone; anything else is published anew.
    text.push_str(&if holds_a_generation(registration, &locations.staging) {
        format!(
            "\nMove the entries you want to keep out of {root}, delete it, then run `mcpstore fs \
             refresh --root {root}` to finish the publication."
        )
    } else {
        format!(
            "\nMove the entries you want to keep out of {root}, delete it, then publish the \
             directory again with `mcpstore fs publish`."
        )
    });
    text
}

/// Bring a registration in line with what is on disk before anything new is
/// written: finish or undo an interrupted run, and refuse a root that is not
/// the exact generation it published.
async fn settle(
    registry: &Registry,
    registration: &Binding,
    locations: &Locations,
) -> Result<Binding, String> {
    let settled = match recover(registration, locations)? {
        Recovery::Settled(settled) => settled,
        Recovery::NothingPublished => {
            // The journal is spent: what it recorded has been undone.
            registry
                .update(|bindings| record(bindings, &registration.id, 0, None))
                .await?;
            return Err(format!(
                "nothing was ever published at {}; run `mcpstore fs publish` again",
                locations.root.display()
            ));
        }
    };
    for warning in clear(locations) {
        eprintln!("[Warn] {warning}");
    }
    if settled != *registration {
        registry
            .update(|bindings| restore(bindings, &settled))
            .await?;
    }
    Ok(settled)
}

/// Set `settled` in place of its entry.
fn restore(bindings: &mut Vec<Binding>, settled: &Binding) -> Result<(), String> {
    let entry = find(bindings, &settled.id)?;
    *entry = settled.clone();
    Ok(())
}

/// Journal or settle the publication of generation `pending` (journal) or
/// `None` (settled) of registration `id`.
fn record(
    bindings: &mut Vec<Binding>,
    id: &str,
    generation: u64,
    pending: Option<u64>,
) -> Result<(), String> {
    let entry = find(bindings, id)?;
    entry.generation = generation;
    entry.pending = pending.map(|generation| Pending { generation });
    Ok(())
}

fn find<'a>(bindings: &'a mut [Binding], id: &str) -> Result<&'a mut Binding, String> {
    bindings
        .iter_mut()
        .find(|entry| entry.id == id)
        .ok_or_else(|| format!("the registration of this directory is no longer in the registry; publish the directory again"))
}

/// Replace whatever is registered at the root with this publication, and
/// remove what a publication that never completed left beside it.
async fn register(registry: &Registry, registration: &Binding) -> Result<(), BoxErr> {
    // The root's own lock is held, so no other run registers at this root.
    let stale: Vec<Binding> = registry
        .read()?
        .into_iter()
        .filter(|entry| entry.root == registration.root)
        .collect();
    registry
        .update(|bindings| {
            bindings.retain(|entry| entry.root != registration.root);
            bindings.push(registration.clone());
            Ok(())
        })
        .await?;
    for entry in stale {
        for warning in clear(&Locations::of(&entry)?) {
            eprintln!("[Warn] {warning}");
        }
    }
    Ok(())
}

/// Remove the registration of a publication that did not happen.
async fn forget(registry: &Registry, id: &str) -> Result<(), BoxErr> {
    registry
        .update(|bindings| {
            bindings.retain(|entry| entry.id != id);
            Ok(())
        })
        .await?;
    Ok(())
}

/// The directory a publication names: absolute, under a parent that exists,
/// and with its own name unresolved, so a link is seen as one.
fn located(out: &Path) -> Result<PathBuf, BoxErr> {
    let absolute = if out.is_absolute() {
        out.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|cause| format!("the current directory cannot be read: {cause}"))?
            .join(out)
    };
    let name = absolute
        .file_name()
        .ok_or_else(|| format!("{} names no directory", out.display()))?;
    let parent = absolute
        .parent()
        .ok_or_else(|| format!("{} names no directory", out.display()))?
        .canonicalize()
        .map_err(|cause| format!("{}: its parent cannot be read: {cause}", out.display()))?;
    Ok(parent.join(name))
}

/// The directory a first publication takes over: located, nonexistent, and
/// short enough for the platform to address the paths below it. A dangling
/// link is not a free name.
fn new_root(out: &Path) -> Result<PathBuf, BoxErr> {
    let root = located(out)?;
    platform::check_path(&root, &format!("{MANIFEST_DIR}/{MANIFEST}"))?;
    match fs::symlink_metadata(&root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(root),
        Err(error) => Err(format!("{}: {error}", root.display()).into()),
        Ok(_) => Err(taken(&root).into()),
    }
}

/// Where a publication lands when `--out` is absent: one directory per scope
/// under the user's data directory, beside the registry (`fs/`) it is recorded
/// in. `store` names the whole store's directory; an agent's directory carries
/// its id through the on-disk name rules, prefixed to stay apart from it.
fn default_out(scope: &ScopeRef) -> PathBuf {
    let name = match scope {
        ScopeRef::Store => "store".to_string(),
        ScopeRef::Agent { agent_id } => format!("agent-{}", component(agent_id)),
    };
    mcpstore::config::resolver::default_user_data_dir()
        .join("mcpfs")
        .join(name)
}

/// One listing of the published directory, shaped exactly like the panel's
/// `/filesystem/directories` answer but sourced from the publish manifest:
/// subdirectories *and* files, and `parent` stops at the published root so a
/// browser rooted here never climbs out of the scope.
pub(crate) fn snapshot_listing(scope: &ScopeRef, requested: Option<&str>) -> Result<Value, String> {
    let root = default_out(scope);
    let entries = Registry::open()?.read()?;
    let binding = entries
        .iter()
        .filter(|b| &b.binding.scope == scope && b.generation > 0)
        .find(|b| b.root == root)
        .ok_or_else(|| {
            "no directory published for this scope under ~/.mcpstore/mcpfs".to_string()
        })?;
    let manifest = read_manifest(&binding.root)?;
    if manifest.binding_id != binding.id || manifest.binding != binding.binding {
        return Err("Published directory does not match its registration".into());
    }

    let mut segments: Vec<String> = Vec::new();
    if let Some(path) = requested.map(str::trim).filter(|path| !path.is_empty()) {
        // The panel navigates with the display paths this endpoint hands out:
        // `~/.mcpstore/mcpfs/<name>` (the literal `~`), or the real absolute
        // root. Both resolve to the same manifest segments; the bare root is
        // the empty segment list, not an error.
        let scope_name = match scope {
            ScopeRef::Store => "store",
            ScopeRef::Agent { agent_id } => &format!("agent-{agent_id}"),
        };
        let display_root = format!("~/.mcpstore/mcpfs/{scope_name}");
        let root_str = root.to_string_lossy();
        let stripped = path
            .strip_prefix(&display_root)
            .or_else(|| path.strip_prefix(root_str.as_ref()));
        let Some(rest) = stripped else {
            return Err(format!("{path} is outside the published directory"));
        };
        segments = rest
            .trim_matches('/')
            .split('/')
            .filter(|segment| !segment.is_empty())
            .map(str::to_string)
            .collect();
    }
    let prefix = segments
        .is_empty()
        .then(String::new)
        .unwrap_or_else(|| format!("{}/", segments.join("/")));
    if !prefix.is_empty()
        && !manifest
            .directories
            .iter()
            .chain(manifest.paths.keys())
            .any(|path| path.starts_with(&prefix))
    {
        return Err(format!(
            "{prefix} does not exist in the published directory"
        ));
    }

    let mut children: Vec<(String, bool)> = Vec::new();
    for path in manifest.directories.iter().chain(manifest.paths.keys()) {
        let Some(rest) = path.strip_prefix(&prefix) else {
            continue;
        };
        match rest.find('/') {
            // A deeper path proves the name is a directory even when the
            // manifest only lists files below it.
            Some(slash) => children.push((rest[..slash].to_string(), true)),
            None if !prefix.is_empty() => children.push((rest.to_string(), false)),
            None => {}
        }
    }
    children.sort_by(|left, right| {
        right.1.cmp(&left.1).then_with(|| {
            left.0
                .to_lowercase()
                .cmp(&right.0.to_lowercase())
                .then_with(|| left.0.cmp(&right.0))
        })
    });
    children.dedup_by(|left, right| left.0 == right.0);

    // Paths the panel sees are display paths rooted at `~`; navigation sends
    // them back verbatim and they are re-resolved against the real root.
    let display_root = format!(
        "~/.mcpstore/mcpfs/{}",
        match scope {
            ScopeRef::Store => "store".to_string(),
            ScopeRef::Agent { agent_id } => format!("agent-{agent_id}"),
        }
    );
    let shown = if prefix.is_empty() {
        display_root.clone()
    } else {
        format!("{display_root}/{prefix}")
            .trim_end_matches('/')
            .to_string()
    };
    Ok(serde_json::json!({
        "path": shown,
        "parent": (!segments.is_empty()).then(|| {
            if segments.len() == 1 {
                display_root.clone()
            } else {
                format!("{display_root}/{}", segments[..segments.len() - 1].join("/"))
            }
        }),
        "directories": children
            .into_iter()
            .map(|(name, directory)| {
                let path = if prefix.is_empty() {
                    format!("{display_root}/{name}")
                } else {
                    format!("{display_root}/{prefix}{name}")
                };
                serde_json::json!({ "name": name, "path": path, "directory": directory })
            })
            .collect::<Vec<_>>(),
    }))
}

fn taken(root: &Path) -> String {
    format!(
        "{} exists. Publish takes over a directory that does not exist yet; refresh an existing \
         one with `mcpstore fs refresh --root {}`",
        root.display(),
        root.display()
    )
}

/// Add a file for each concrete URI named with `--resource`: an instance of
/// the first listed template it matches, read through the mount by its public
/// URI. A URI the catalog already lists is not an instance.
fn with_resources(
    catalog: FsCatalog,
    uris: &[String],
) -> Result<(FsCatalog, HashMap<usize, usize>), BoxErr> {
    let templates: Vec<(usize, String)> = catalog
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.kind == FsKind::ResourceTemplate)
        .map(|(index, item)| (index, item.key.clone()))
        .collect();
    let mut added = Vec::new();
    for uri in uris {
        if catalog
            .items
            .iter()
            .any(|item| item.layout_key == *uri || item.key == *uri)
        {
            continue;
        }
        let instance = templates.iter().find_map(|(index, projected)| {
            project_template_instance(&catalog.items[*index].layout_key, projected, uri)
                .map(|public| (index, public))
        });
        let Some((template, public)) = instance else {
            return Err(format!(
                "--resource {uri} matches none of the resource templates this mount lists"
            )
            .into());
        };
        added.push((
            FsItem {
                kind: FsKind::Resource,
                key: public,
                display_services: catalog.items[*template].display_services.clone(),
                layout_key: uri.clone(),
                descriptor: Value::Null,
            },
            *template,
        ));
    }
    let mut items = catalog.items.clone();
    items.extend(added.iter().map(|(item, _)| item.clone()));
    items.sort_unstable_by(|left, right| (&left.kind, &left.key).cmp(&(&right.kind, &right.key)));
    let instances = added
        .iter()
        .map(|(item, template)| {
            let index = |item: &FsItem| {
                items
                    .iter()
                    .position(|other| other == item)
                    .expect("an item of this catalog")
            };
            (index(item), index(&catalog.items[*template]))
        })
        .collect();
    Ok((FsCatalog { items, ..catalog }, instances))
}

/// Read a generation from the mount and write it to `staging`.
async fn build(
    mount: &Mount,
    catalog: &FsCatalog,
    instances: HashMap<usize, usize>,
    staging: &mut Staging,
    registration: &Binding,
    number: u64,
) -> Result<Generation, BoxErr> {
    let plan = Plan::of(catalog, &staging.path)?;
    let contents = read_resources(mount, catalog, &plan, registration.limits).await?;
    // The catalog is read again once the resources are in: a surface that
    // moved underneath makes the generation a mix, which is not published.
    if mount.catalog().await?.digest != catalog.digest {
        return Err(
            "the mount's surface changed while its resources were being read; nothing was \
             published. Run the command again"
                .into(),
        );
    }
    let loaded = Loaded {
        catalog,
        plan,
        contents,
        instances,
    };
    let generation = generation(&loaded, registration, number, &std::env::current_exe()?)?;
    platform::create_dir(&staging.path)?;
    staging.keep = false;
    write_contents(&staging.path, &generation)?;
    Ok(generation)
}

fn summary(verb: &str, root: &Path, manifest: &Manifest) {
    let count = |kind| {
        manifest
            .items
            .iter()
            .filter(|item| item.kind == kind)
            .count()
    };
    let bytes: u64 = manifest.paths.values().map(|entry| entry.size).sum();
    println!(
        "{verb} {} (generation {}): {} tools, {} resources, {} skill files, {} prompts, {} \
         resource templates in {} files, {bytes} bytes",
        root.display(),
        manifest.generation,
        count(FsKind::Tool),
        count(FsKind::Resource),
        count(FsKind::SkillFile),
        count(FsKind::Prompt),
        count(FsKind::ResourceTemplate),
        manifest.paths.len()
    );
}

/// Publish a mount's surface as a directory that does not exist yet.
pub(crate) async fn publish(args: PublishArgs, registry: &Registry) -> Result<(), BoxErr> {
    publish_inner(args, registry, false).await
}

async fn publish_inner(
    args: PublishArgs,
    registry: &Registry,
    managed: bool,
) -> Result<(), BoxErr> {
    let scope = args.scope()?;
    let (origin, path) = split_url(&args.mount)?;
    // An explicit --out keeps the strict rules (the parent must exist); a
    // default path creates its parent, since nothing else was there to do it.
    let out = match &args.out {
        Some(out) => out.clone(),
        None => {
            let out = default_out(&scope);
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|cause| format!("{}: {cause}", parent.display()))?;
            }
            out
        }
    };
    let root = new_root(&out)?;
    let mut mount = Mount::new(&args.mount, args.token_env.as_deref())?;
    let catalog = mount.catalog().await?;
    let expected = FsBinding {
        scope,
        client_id: None,
    };
    if catalog.binding.scope != expected.scope {
        return Err(format!(
            "--mount {} serves the {}, not the {expected} named by --scope and --agent; name the \
             mount of that scope with --mount",
            args.mount, catalog.binding
        )
        .into());
    }
    let (catalog, instances) = with_resources(catalog, &args.resources)?;
    let registration = Binding {
        id: new_id(),
        root: root.clone(),
        origin,
        mount: path,
        binding: catalog.binding.clone(),
        token_env: args.token_env.clone(),
        resources: args.resources.clone(),
        limits: Limits {
            max_resource_bytes: args
                .max_resource_bytes
                .unwrap_or(DEFAULT_MAX_RESOURCE_BYTES),
            max_total_bytes: args.max_total_bytes.unwrap_or(DEFAULT_MAX_TOTAL_BYTES),
        },
        generation: 0,
        pending: None,
    };
    let locations = Locations::of(&registration)?;
    eprintln!(
        "Publishing the {} from {} to {}.",
        registration.binding,
        args.mount,
        root.display()
    );
    for (service, category) in &catalog.degraded {
        eprintln!(
            "[Warn] {service} {category}s could not be listed, so its {category} entries are \
             absent from this publication; a refresh after it recovers adds them"
        );
    }
    eprintln!(
        "The directory is a copy of what the mount serves now: access revoked afterwards does \
         not recall it."
    );
    let _guard = registry.lock(&lock_name(&root)).await?;
    // Taken since the first check, by anything: the lock only excludes this tool.
    if !absent(&root)? {
        return Err(taken(&root).into());
    }
    if managed && registry.read()?.iter().any(|entry| entry.root == root) {
        return Err("default directory already has a registration".into());
    }
    register(registry, &registration).await?;
    mount.assert(&catalog.binding)?;
    let mut staging = Staging::at(locations.staging.clone());
    let generation = match build(&mount, &catalog, instances, &mut staging, &registration, 1).await
    {
        Ok(generation) => generation,
        Err(error) => {
            forget(registry, &registration.id).await?;
            return Err(error);
        }
    };
    registry
        .update(|bindings| record(bindings, &registration.id, 0, Some(1)))
        .await?;
    if let Err(error) = staging.publish(&root) {
        // Kept whole: a refresh moves it into place once the cause is gone.
        staging.keep = true;
        return Err(format!(
            "the new directory could not be moved into place at {}: {error}. Run `mcpstore fs \
             refresh --root {}` to finish the publication",
            root.display(),
            root.display()
        )
        .into());
    }
    registry
        .update(|bindings| record(bindings, &registration.id, 1, None))
        .await
        .map_err(|error| {
            format!(
                "{} was published, but its registration could not be recorded: {error}. Run \
                 `mcpstore fs refresh --root {}` before using the directory",
                root.display(),
                root.display()
            )
        })?;
    summary("Published", &root, &generation.manifest);
    Ok(())
}

/// Replace a published directory with what its mount serves now.
pub(crate) async fn refresh(root: &Path, registry: &Registry) -> Result<(), BoxErr> {
    let root = located(root)?;
    // A run interrupted between its two renames leaves the root absent. The
    // registration's journal then says what is beside it; only a link is
    // refused here.
    match fs::symlink_metadata(&root) {
        Ok(metadata) if platform::is_link(&metadata) => {
            return Err(format!("{} is a link, not a published directory", root.display()).into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("{}: {error}", root.display()).into()),
    }
    let _guard = registry.lock(&lock_name(&root)).await?;
    let registration = registry
        .read()?
        .into_iter()
        .find(|entry| entry.root == root)
        .ok_or_else(|| {
            format!(
                "{} is not a published directory: no registration of this machine names it. A \
                 directory copied from another machine is published again with `mcpstore fs \
                 publish`",
                root.display()
            )
        })?;
    let locations = Locations::of(&registration)?;
    let registration = settle(registry, &registration, &locations).await?;
    rebuild_locked(root, registry, registration, locations).await
}

async fn rebuild_locked(
    root: PathBuf,
    registry: &Registry,
    registration: Binding,
    locations: Locations,
) -> Result<(), BoxErr> {
    let previous = registration.generation;
    previous
        .checked_add(1)
        .ok_or("generation counter exhausted")?;
    let mut mount = Mount::new(&registration.url(), registration.token_env.as_deref())?;
    mount.assert(&registration.binding)?;
    let catalog = mount.catalog().await?;
    let (catalog, instances) = with_resources(catalog, &registration.resources)?;
    eprintln!(
        "Refreshing the {} from {} to {}.",
        registration.binding,
        registration.url(),
        root.display()
    );
    for (service, category) in &catalog.degraded {
        eprintln!(
            "[Warn] {service} {category}s could not be listed, so its {category} entries are \
             absent from this generation; a later refresh after it recovers adds them"
        );
    }
    let mut staging = Staging::at(locations.staging.clone());
    let generation = build(
        &mount,
        &catalog,
        instances,
        &mut staging,
        &registration,
        previous + 1,
    )
    .await?;
    // The root is checked again under the lock, right before it is set aside:
    // only the exact generation it published is replaced.
    let manifest = read_manifest(&root).map_err(|error| format!("{}: {error}", root.display()))?;
    if manifest.binding_id != registration.id
        || manifest.binding != registration.binding
        || manifest.generation != previous
    {
        return Err("published directory changed during rebuild; nothing was replaced".into());
    }
    if let Err(difference) = verify(&root, &manifest) {
        return Err(format!(
            "{} holds generation {previous}, but {difference}. Refresh replaces only the exact \
             generation it published; nothing was changed",
            root.display()
        )
        .into());
    }
    registry
        .update(|bindings| record(bindings, &registration.id, previous, Some(previous + 1)))
        .await?;
    if let Err(error) = platform::rename_no_replace(&root, &locations.backup) {
        return Err(format!(
            "{} could not be set aside: {error}. The directory is unchanged; run `mcpstore fs \
             refresh --root {}` again",
            root.display(),
            root.display()
        )
        .into());
    }
    // Two renames are not one exchange: from here to the next rename the root
    // is absent. A failure restores the previous generation.
    if let Err(error) = staging.publish(&root) {
        staging.keep = true;
        return match platform::rename_no_replace(&locations.backup, &root) {
            Ok(()) => Err(format!(
                "the new generation could not replace {}: {error}. The previous generation is \
                 unchanged",
                root.display()
            )
            .into()),
            Err(rollback) => Err(format!(
                "the new generation could not replace {}: {error}, and restoring the previous \
                 generation failed too: {rollback}. Nothing was deleted; run `mcpstore fs \
                 refresh --root {}` to finish",
                root.display(),
                root.display()
            )
            .into()),
        };
    }
    // Only the backup this run created, still the generation it set aside, is
    // removed; one a user changed in between is kept.
    if complete(&locations.backup, &registration.id, previous) {
        if let Err(cause) = discard(&locations.backup) {
            eprintln!(
                "[Warn] {} could not be removed: {cause}; delete it by hand",
                locations.backup.display()
            );
        }
    } else {
        eprintln!(
            "[Warn] {} is no longer the generation it replaced; it was kept",
            locations.backup.display()
        );
    }
    registry
        .update(|bindings| record(bindings, &registration.id, previous + 1, None))
        .await
        .map_err(|error| {
            format!(
                "{} now holds generation {}, but its registration could not be recorded: {error}. \
                 Run `mcpstore fs refresh --root {}` before using the directory",
                root.display(),
                previous + 1,
                root.display()
            )
        })?;
    summary("Refreshed", &root, &generation.manifest);
    Ok(())
}

fn show(path: &[String]) -> String {
    path.join("/")
}

fn join(root: &Path, path: &[String]) -> PathBuf {
    path.iter()
        .fold(root.to_path_buf(), |full, part| full.join(part))
}

fn split(path: &str) -> Vec<String> {
    path.split('/').map(str::to_string).collect()
}

/// Every directory above `path`: `a/b/c` has `a` and `a/b`.
fn above(path: &[String]) -> Vec<Vec<String>> {
    (1..path.len()).map(|end| path[..end].to_vec()).collect()
}

/// A resource advertised as `inode/directory`: upstream's `Kind::Directory`.
fn is_directory(item: &FsItem) -> bool {
    item.descriptor["mimeType"] == "inode/directory"
}

#[cfg(test)]
mod tests;
