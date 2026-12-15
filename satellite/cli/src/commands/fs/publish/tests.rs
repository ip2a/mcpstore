use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{header::AUTHORIZATION, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use mcpstore::ScopeRef;
use serde_json::{json, Value};

use super::super::binding::Registry;
use super::super::ScopeArg;
use super::*;
use crate::gateway::{catalog_digest, encode_fs_binding, FS_BINDING_HEADER};

const README: &str = "Read me.\n";

pub(super) fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mcpstore-fs-publish-{tag}-{}-{:x}",
        std::process::id(),
        rand::Rng::gen::<u64>(&mut rand::thread_rng())
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Every entry below `root`; a directory ends with `/`.
fn tree(root: &Path) -> Vec<String> {
    fn walk(root: &Path, prefix: &str, out: &mut Vec<String>) {
        for entry in fs::read_dir(root).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = format!("{prefix}{name}");
            if entry.file_type().unwrap().is_dir() {
                out.push(format!("{path}/"));
                walk(&entry.path(), &format!("{path}/"), out);
            } else {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, "", &mut out);
    out.sort();
    out
}

fn item(kind: FsKind, key: &str, services: &[&str], layout_key: &str, descriptor: Value) -> FsItem {
    FsItem {
        kind,
        key: key.to_string(),
        display_services: services.iter().map(|service| service.to_string()).collect(),
        layout_key: layout_key.to_string(),
        descriptor,
    }
}

fn store_binding() -> FsBinding {
    FsBinding {
        scope: ScopeRef::Store,
        client_id: None,
    }
}

/// The name a tool entry has on disk: a PowerShell script on Windows.
fn tool(path: &str) -> String {
    format!("{path}{TOOL_SUFFIX}")
}

/// `alpha` serves a tool, a shared tool, a readme, a template and a prompt;
/// `beta` the shared tool, a directory resource and a skill file; `gamma`
/// nothing. Catalog order: by kind, then key.
fn catalog(binding: FsBinding, readme_description: &str) -> FsCatalog {
    let items = vec![
        item(
            FsKind::Tool,
            "greet",
            &["alpha"],
            "greet",
            json!({
                "name": "greet",
                "description": "Greet a caller.",
                "inputSchema": { "type": "object", "properties": { "name": { "type": "string" } } },
            }),
        ),
        item(
            FsKind::Tool,
            "shared",
            &["alpha", "beta"],
            "shared",
            json!({
                "name": "shared",
                "inputSchema": { "type": "object", "properties": {} },
            }),
        ),
        item(
            FsKind::Resource,
            "mcpstore://gateway/alpha__1/docs/readme",
            &["alpha"],
            "docs://readme",
            json!({ "uri": "docs://readme", "description": readme_description, "mimeType": "text/plain" }),
        ),
        item(
            FsKind::Resource,
            "mcpstore://gateway/beta__2/dir/tree",
            &["beta"],
            "dir://tree",
            json!({ "uri": "dir://tree", "mimeType": "inode/directory" }),
        ),
        item(
            FsKind::ResourceTemplate,
            "mcpstore://gateway/alpha__1/template/docs:%2F%2Fguide%2F%7Btopic%7D",
            &["alpha"],
            "docs://guide/{topic}",
            json!({ "uriTemplate": "mcpstore://gateway/alpha__1/template/docs:%2F%2Fguide%2F%7Btopic%7D" }),
        ),
        item(
            FsKind::Prompt,
            "summarize",
            &["alpha"],
            "summarize",
            json!({
                "name": "summarize",
                "description": "Summarize a topic.",
                "arguments": [{ "name": "topic", "required": true }],
            }),
        ),
        item(
            FsKind::SkillFile,
            "mcpstore://gateway/beta__2/skill:%2F%2Fdemo%2FSKILL.md",
            &["beta"],
            "skill://demo/SKILL.md",
            json!({ "uri": "skill://demo/SKILL.md", "description": "Demo skill", "mimeType": "text/markdown" }),
        ),
    ];
    let services = vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()];
    let digest = catalog_digest(&binding, &services, &items).unwrap();
    FsCatalog {
        binding,
        digest,
        services,
        items,
        degraded: Vec::new(),
    }
}

pub(super) fn registration(root: &Path) -> Binding {
    Binding {
        id: new_id(),
        root: root.to_path_buf(),
        origin: "http://127.0.0.1:1830".to_string(),
        mount: "/mcp".to_string(),
        binding: store_binding(),
        token_env: None,
        resources: vec!["docs://guide/intro".to_string()],
        limits: Limits {
            max_resource_bytes: 1 << 20,
            max_total_bytes: 8 << 20,
        },
        generation: 0,
        pending: None,
    }
}

/// What the mount answers for every concrete resource.
fn read_contents(catalog: &FsCatalog, readme: &str) -> HashMap<usize, (Rc<[u8]>, Option<String>)> {
    catalog
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            matches!(item.kind, FsKind::Resource | FsKind::SkillFile) && !is_directory(item)
        })
        .map(|(index, item)| {
            let text = if item.layout_key == "docs://readme" {
                readme.to_string()
            } else {
                format!("Content of {}\n", item.layout_key)
            };
            (
                index,
                (Rc::from(text.into_bytes()), Some("text/plain".to_string())),
            )
        })
        .collect()
}

/// Generation `number` of the fixed catalog, with the template instance the
/// registration names; nothing is written.
pub(super) fn fixed_generation(
    root: &Path,
    registration: &Binding,
    number: u64,
    readme: &str,
) -> Generation {
    let (catalog, instances) =
        with_resources(catalog(store_binding(), "readme"), &registration.resources).unwrap();
    let plan = Plan::of(&catalog, root).unwrap();
    let contents = read_contents(&catalog, readme);
    generation(
        &Loaded {
            catalog: &catalog,
            plan,
            contents,
            instances,
        },
        registration,
        number,
        Path::new("/opt/bin/mcpstore"),
    )
    .unwrap()
}

#[test]
fn a_fixed_catalog_becomes_the_tree_upstream_rules_derive() {
    let dir = scratch("tree");
    let root = dir.join("scope-fs");
    let registration = registration(&root);
    let generation = fixed_generation(&root, &registration, 1, README);
    write(&root, &generation).unwrap();

    let mut expected: Vec<String> = [
        ".mcpstore/",
        ".mcpstore/fs.json",
        // The service view of everything one service owns.
        "alpha/",
        "alpha/prompts/",
        "alpha/prompts/summarize.json",
        "alpha/resources/",
        "alpha/resources/docs/",
        "alpha/resources/docs/guide/",
        "alpha/resources/docs/guide/intro",
        "alpha/resources/docs/readme",
        "alpha/tools/",
        // A skill file is a resource and a skill file.
        "beta/",
        "beta/resources/",
        "beta/resources/dir/",
        "beta/resources/dir/tree/",
        "beta/resources/skill/",
        "beta/resources/skill/demo/",
        "beta/resources/skill/demo/SKILL.md",
        "beta/skills/",
        "beta/skills/demo/",
        "beta/skills/demo/SKILL.md",
        // A service without entries is still a directory.
        "gamma/",
        // The merged view.
        "prompts/",
        "prompts/summarize.json",
        "resources/",
        "resources/dir/",
        "resources/dir/tree/",
        "resources/docs/",
        "resources/docs/guide/",
        "resources/docs/guide/intro",
        "resources/docs/readme",
        "resources/skill/",
        "resources/skill/demo/",
        "resources/skill/demo/SKILL.md",
        "skills/",
        "skills/demo/",
        "skills/demo/SKILL.md",
        "tools/",
    ]
    .into_iter()
    .map(String::from)
    // The entries, named as the platform runs them.
    .chain([
        tool("alpha/tools/greet"),
        SEARCH.to_string(),
        tool("tools/greet"),
        // Two services serve it: no single service's view claims it.
        tool("tools/shared"),
    ])
    .collect();
    expected.sort_unstable();
    assert_eq!(tree(&root), expected);
    // A destination that exists is never written over.
    let error = write(&root, &generation).unwrap_err();
    assert!(error.contains(&root.display().to_string()), "{error}");

    let manifest = read_manifest(&root).unwrap();
    assert_eq!(manifest.format, MANIFEST_FORMAT);
    assert_eq!(manifest.generation, 1);
    assert_eq!(manifest.binding_id, registration.id);
    assert_eq!(manifest.binding, store_binding());
    assert_eq!(manifest.services, ["alpha", "beta", "gamma"]);
    assert_eq!(
        manifest.catalog_digest,
        catalog(store_binding(), "readme").digest
    );
    assert_eq!(
        manifest.directories,
        [
            "alpha",
            "beta",
            "gamma",
            "beta/resources/dir/tree",
            "resources/dir/tree"
        ]
    );
    assert_eq!(manifest.items.len(), 8);

    // The manifest states every file as it is on disk.
    assert_eq!(manifest.paths.len(), 14);
    for (name, entry) in &manifest.paths {
        let bytes = fs::read(root.join(name)).unwrap();
        assert_eq!(entry.size, bytes.len() as u64, "{name}");
        assert_eq!(
            entry.digest,
            blake3::hash(&bytes).to_hex().to_string(),
            "{name}"
        );
    }
    assert_eq!(manifest.paths[tool("tools/greet").as_str()].item, Some(0));
    assert!(manifest.paths[tool("tools/greet").as_str()].executable);
    assert_eq!(manifest.paths[SEARCH].item, None);
    assert_eq!(manifest.paths["resources/docs/readme"].executable, false);
    assert!(manifest.paths.contains_key(tool("tools/shared").as_str()));
    assert!(!manifest.paths.contains_key("alpha/tools/shared"));
    assert!(!manifest.paths.contains_key("beta/tools/shared"));
    // A template is a definition, not a file; its instance names it.
    assert!(!manifest.paths.keys().any(|path| path.contains("%7B")));
    let template = manifest
        .items
        .iter()
        .position(|item| item.kind == FsKind::ResourceTemplate)
        .unwrap();
    assert!(!manifest
        .paths
        .values()
        .any(|entry| entry.item == Some(template)));
    let instance = manifest
        .items
        .iter()
        .position(|item| item.template.is_some())
        .unwrap();
    assert_eq!(manifest.items[instance].template, Some(template));
    assert_eq!(manifest.items[instance].descriptor, Value::Null);
    assert_eq!(
        manifest.paths["resources/docs/guide/intro"].item,
        Some(instance)
    );
    assert_eq!(
        manifest.items[instance].mime_type.as_deref(),
        Some("text/plain")
    );

    // A tool entry is the script of its platform, ending in the trusted driver.
    let greet = fs::read_to_string(root.join(tool("tools/greet"))).unwrap();
    #[cfg(unix)]
    {
        assert!(greet.starts_with("#!/bin/bash\n"));
        assert!(greet.contains("\ndriver='/opt/bin/mcpstore'\n"));
        assert!(greet.contains("\nargs=(fs invoke \"$0\" --entry --)\n"));
        assert!(greet.ends_with("exec \"$driver\" \"${args[@]}\"\n"));
    }
    #[cfg(windows)]
    {
        assert!(greet.starts_with('\u{feff}'));
        assert!(
            greet.contains("# mcpstore tool entry for Windows PowerShell 5.1 and PowerShell 7.")
        );
        assert!(greet.contains("# --- Executable logic ---\n"));
        assert!(greet.ends_with("exit $process.ExitCode\n"));
    }

    // The search index covers the merged namespaces, directory resources
    // included, and `prompts` like any other.
    let search = fs::read_to_string(root.join(SEARCH)).unwrap();
    #[cfg(unix)]
    assert!(search.starts_with(
        "#!/bin/bash\n# Search published MCP names and descriptions. Run with --help for \
         usage.\nexec '/opt/bin/mcpstore' fs search \"$0\" -- \"$@\"\n\n# Catalog snapshot\n"
    ));
    #[cfg(windows)]
    {
        assert!(search.starts_with('\u{feff}'));
        assert!(
            search.contains("# mcpstore search entry for Windows PowerShell 5.1 and PowerShell 7.")
        );
        assert!(search.contains("$command = 'fs search --pipe'\n"));
        assert!(search.contains("\n# Catalog snapshot\n"));
    }
    let rows: Vec<&str> = search
        .lines()
        .filter(|line| line.starts_with("#["))
        .collect();
    // A tool row is searched under the name its file has on disk and under
    // the tool's own name; the two differ where entries are PowerShell scripts.
    let tool_rows: [&str; 2] = if cfg!(windows) {
        [
            "#[\"tools/greet.ps1\",\"greet.ps1\\u0000greet\\u0000greet a caller.\"]",
            "#[\"tools/shared.ps1\",\"shared.ps1\\u0000shared\"]",
        ]
    } else {
        [
            "#[\"tools/greet\",\"greet\\u0000greet a caller.\"]",
            "#[\"tools/shared\",\"shared\"]",
        ]
    };
    assert_eq!(
        rows,
        [
            tool_rows.as_slice(),
            &[
                "#[\"resources/dir/tree\",\"tree\\u0000dir://tree\"]",
                "#[\"resources/docs/guide/intro\",\"intro\\u0000docs://guide/intro\"]",
                "#[\"resources/docs/readme\",\"readme\\u0000docs://readme\\u0000readme\"]",
                "#[\"resources/skill/demo/SKILL.md\",\"skill.md\\u0000skill://demo/skill.md\\u0000demo \
                 skill\"]",
                "#[\"skills/demo/SKILL.md\",\"demo\\u0000demo skill\"]",
                "#[\"prompts/summarize.json\",\"summarize\\u0000summarize a topic.\"]",
            ],
        ]
        .concat()
    );

    // A prompt is its definition; a resource is its content.
    let prompt: Value =
        serde_json::from_slice(&fs::read(root.join("prompts/summarize.json")).unwrap()).unwrap();
    assert_eq!(prompt["name"], "summarize");
    assert_eq!(prompt["arguments"][0]["name"], "topic");
    assert_eq!(
        fs::read(root.join("resources/docs/readme")).unwrap(),
        README.as_bytes()
    );
    verify(&root, &manifest).unwrap();
    assert_eq!(state(&root, &registration.id), "holds generation 1 intact");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let mode = |relative: &str| {
            let path = if relative.is_empty() {
                root.clone()
            } else {
                root.join(relative)
            };
            fs::metadata(path).unwrap().permissions().mode() & 0o777
        };
        assert_eq!(mode(""), 0o700);
        assert_eq!(mode("tools"), 0o700);
        assert_eq!(mode("tools/greet"), 0o700);
        assert_eq!(mode("search"), 0o700);
        assert_eq!(mode("resources/docs/readme"), 0o600);
        assert_eq!(mode("prompts/summarize.json"), 0o600);
        assert_eq!(mode(".mcpstore/fs.json"), 0o600);
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn verify_refuses_every_change_a_user_could_make() {
    struct Change {
        name: &'static str,
        apply: fn(&Path),
        /// `None` when the manifest itself is what no longer reads.
        verify: Option<String>,
        state: &'static str,
    }
    let mut changes = Vec::new();
    changes.extend([
        Change {
            name: "inserted file",
            apply: |root| fs::write(root.join("notes.txt"), "mine").unwrap(),
            verify: Some("notes.txt is not in the manifest".into()),
            state: "holds generation 1, but notes.txt is not in the manifest",
        },
        Change {
            name: "removed tool",
            apply: |root| fs::remove_file(root.join(tool("tools/greet"))).unwrap(),
            verify: Some(format!("{} is missing", tool("tools/greet"))),
            state: "holds generation 1, but tools/greet",
        },
        Change {
            name: "edited resource",
            apply: |root| fs::write(root.join("resources/docs/readme"), "Short!\n").unwrap(),
            verify: Some("resources/docs/readme is 7 bytes; the manifest states 9".into()),
            state: "holds generation 1, but resources/docs/readme is 7 bytes",
        },
        Change {
            name: "inserted directory",
            apply: |root| fs::create_dir(root.join("tools/extra")).unwrap(),
            verify: Some("tools/extra is a directory the manifest does not state".into()),
            state: "holds generation 1, but tools/extra is a directory",
        },
        Change {
            name: "removed empty service directory",
            apply: |root| fs::remove_dir(root.join("gamma")).unwrap(),
            verify: Some("gamma is missing".into()),
            state: "holds generation 1, but gamma is missing",
        },
        Change {
            name: "same-size edit",
            apply: |root| fs::write(root.join("resources/docs/readme"), "Read me!\n").unwrap(),
            verify: Some(
                "resources/docs/readme no longer holds the bytes the manifest states".into(),
            ),
            state: "holds generation 1, but resources/docs/readme no longer holds",
        },
        Change {
            name: "replaced manifest",
            apply: |root| {
                fs::write(root.join(".mcpstore/fs.json"), "{}").unwrap();
            },
            verify: None,
            state: ".mcpstore/fs.json is not a manifest",
        },
    ]);
    #[cfg(unix)]
    changes.extend([
        Change {
            name: "widened tool",
            apply: |root| {
                use std::os::unix::fs::PermissionsExt as _;

                fs::set_permissions(root.join("tools/greet"), fs::Permissions::from_mode(0o600))
                    .unwrap();
            },
            verify: Some("tools/greet no longer has the mode the manifest states".into()),
            state: "holds generation 1, but tools/greet no longer has the mode",
        },
        Change {
            name: "linked entry",
            apply: |root| {
                std::os::unix::fs::symlink("/etc/hosts", root.join("tools/alias")).unwrap();
            },
            verify: Some("tools/alias is a link".into()),
            state: "holds generation 1, but tools/alias is a link",
        },
    ]);

    for change in changes {
        let dir = scratch("verify");
        let root = dir.join("scope-fs");
        let registration = registration(&root);
        write(&root, &fixed_generation(&root, &registration, 1, README)).unwrap();
        (change.apply)(&root);
        let manifest = read_manifest(&root);
        match (change.verify, manifest) {
            (Some(expected), Ok(manifest)) => {
                let error = verify(&root, &manifest).unwrap_err();
                assert!(error.contains(&expected), "{}: {error}", change.name);
            }
            (None, Err(error)) => {
                assert!(error.contains("not a manifest"), "{}: {error}", change.name)
            }
            (expected, _) => panic!("{}: manifest read is {expected:?}", change.name),
        }
        let state = state(&root, &registration.id);
        assert!(state.contains(change.state), "{}: {state}", change.name);
        assert!(!complete(&root, &registration.id, 1), "{}", change.name);
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// What an interrupted run left: the root, the staging and the backup
/// directories, each holding a generation or nothing.
fn scene(
    root: &Path,
    locations: &Locations,
    root_generation: Option<&Generation>,
    staging: Option<&Generation>,
    backup: Option<&Generation>,
) {
    // Whatever the scene before left in place is removed first.
    let place = |path: &Path, generation: Option<&Generation>| {
        discard(path).unwrap();
        if let Some(generation) = generation {
            write(path, generation).unwrap();
        }
    };
    place(root, root_generation);
    place(&locations.staging, staging);
    place(&locations.backup, backup);
}

fn journal(registration: &Binding, generation: u64, pending: Option<u64>) -> Binding {
    Binding {
        generation,
        pending: pending.map(|generation| Pending { generation }),
        ..registration.clone()
    }
}

async fn settles(
    registry: &Registry,
    journal: &Binding,
    locations: &Locations,
) -> Result<Binding, String> {
    registry.write(&[journal.clone()]).unwrap();
    settle(registry, journal, locations).await
}

#[tokio::test]
async fn an_interrupted_run_recovers_from_what_is_on_disk() {
    let dir = scratch("recover");
    let registry = Registry::at(&dir.join("registry")).unwrap();
    let root = dir.join("scope-fs");
    let registration = registration(&root);
    let locations = Locations::of(&registration).unwrap();
    let old = fixed_generation(&root, &registration, 1, README);
    let new = fixed_generation(&root, &registration, 2, "Read me again.\n");
    let held = |generation: u64| {
        let bindings = registry.read().unwrap();
        bindings.len() == 1
            && bindings[0].id == registration.id
            && bindings[0].generation == generation
            && bindings[0].pending.is_none()
    };

    // Journaled, then interrupted before the root was set aside.
    scene(&root, &locations, Some(&old), Some(&new), None);
    let settled = settles(&registry, &journal(&registration, 1, Some(2)), &locations)
        .await
        .unwrap();
    assert_eq!((settled.generation, settled.pending), (1, None));
    assert_eq!(read_manifest(&root).unwrap().generation, 1);
    assert!(absent(&locations.staging).unwrap());
    assert!(held(1));

    // Interrupted between the two renames: the new generation is complete
    // beside the root and is moved into place.
    scene(&root, &locations, None, Some(&new), Some(&old));
    let settled = settles(&registry, &journal(&registration, 1, Some(2)), &locations)
        .await
        .unwrap();
    assert_eq!((settled.generation, settled.pending), (2, None));
    assert_eq!(read_manifest(&root).unwrap().generation, 2);
    assert!(absent(&locations.backup).unwrap());
    assert!(held(2));

    // Interrupted after the second rename: the backup is removed.
    scene(&root, &locations, Some(&new), Some(&new), Some(&old));
    let settled = settles(&registry, &journal(&registration, 1, Some(2)), &locations)
        .await
        .unwrap();
    assert_eq!(settled.generation, 2);
    assert_eq!(read_manifest(&root).unwrap().generation, 2);
    assert!(absent(&locations.backup).unwrap());
    assert!(absent(&locations.staging).unwrap());
    assert!(held(2));

    // Interrupted with an incomplete new generation: the previous one is put back.
    scene(&root, &locations, None, None, Some(&old));
    let settled = settles(&registry, &journal(&registration, 1, Some(2)), &locations)
        .await
        .unwrap();
    assert_eq!(settled.generation, 1);
    assert_eq!(read_manifest(&root).unwrap().generation, 1);

    // A first publication interrupted right after its rename.
    scene(&root, &locations, None, Some(&old), None);
    let settled = settles(&registry, &journal(&registration, 0, Some(1)), &locations)
        .await
        .unwrap();
    assert_eq!(settled.generation, 1);
    assert_eq!(read_manifest(&root).unwrap().generation, 1);

    // A first publication that never got as far as a complete generation.
    scene(&root, &locations, None, None, None);
    fs::create_dir_all(locations.staging.join("tools")).unwrap();
    let error = settles(&registry, &journal(&registration, 0, Some(1)), &locations)
        .await
        .unwrap_err();
    assert!(error.contains("nothing was ever published"), "{error}");
    assert!(absent(&locations.staging).unwrap());
    assert!(registry.read().unwrap()[0].pending.is_none());

    // No journal and a root that is exactly the published generation: only
    // the leftovers of a run that stopped before it wrote one are removed.
    scene(&root, &locations, Some(&old), Some(&new), None);
    let settled = settles(&registry, &journal(&registration, 1, None), &locations)
        .await
        .unwrap();
    assert_eq!(settled.generation, 1);
    assert!(absent(&locations.staging).unwrap());
    assert!(held(1));

    // A root the user changed is neither replaced nor cleaned up around: the
    // run stops and says what it found.
    scene(&root, &locations, Some(&old), Some(&new), None);
    fs::write(root.join("notes.txt"), "mine").unwrap();
    let pending = journal(&registration, 1, Some(2));
    let error = settles(&registry, &pending, &locations).await.unwrap_err();
    assert!(
        error.contains("left no complete generation in place"),
        "{error}"
    );
    assert!(
        error.contains("notes.txt is not in the manifest"),
        "{error}"
    );
    assert!(error.contains("mcpstore fs refresh --root"), "{error}");
    assert_eq!(fs::read_to_string(root.join("notes.txt")).unwrap(), "mine");
    assert!(locations.staging.is_dir());
    assert_eq!(registry.read().unwrap()[0].pending, pending.pending);

    scene(&root, &locations, Some(&old), None, None);
    fs::write(root.join("notes.txt"), "mine").unwrap();
    let error = settles(&registry, &journal(&registration, 1, None), &locations)
        .await
        .unwrap_err();
    assert!(
        error.contains("Refresh replaces only the exact generation it published"),
        "{error}"
    );
    assert!(
        error.contains("notes.txt is not in the manifest"),
        "{error}"
    );
    assert_eq!(fs::read_to_string(root.join("notes.txt")).unwrap(), "mine");

    fs::remove_dir_all(&dir).unwrap();
}

/// What the test mount serves: the store scope at `/mcp`, and one agent's
/// scope at `/moved`.
struct Serve {
    catalog: FsCatalog,
    moved: FsCatalog,
    readme: String,
    reads: usize,
    /// Move the served surface once, right after the next resource is read.
    change_after_read: bool,
    authorization: Option<String>,
}

/// The gateway's binding guard: another surface's assertion is refused before
/// the request is served.
fn served(catalog: FsCatalog, headers: &HeaderMap) -> Response {
    match headers
        .get(FS_BINDING_HEADER)
        .and_then(|value| value.to_str().ok())
    {
        Some(asserted) if asserted != encode_fs_binding(&catalog.binding).unwrap() => (
            StatusCode::PRECONDITION_FAILED,
            Json(json!({ "error": {
                "code": "fs_binding_mismatch",
                "message": "this request is bound to another surface",
            }})),
        )
            .into_response(),
        _ => Json(catalog).into_response(),
    }
}

async fn catalog_route(State(serve): State<Arc<Mutex<Serve>>>, headers: HeaderMap) -> Response {
    served(serve.lock().unwrap().catalog.clone(), &headers)
}

async fn moved_route(State(serve): State<Arc<Mutex<Serve>>>, headers: HeaderMap) -> Response {
    served(serve.lock().unwrap().moved.clone(), &headers)
}

async fn read_route(
    State(serve): State<Arc<Mutex<Serve>>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let mut serve = serve.lock().unwrap();
    assert_eq!(request["method"], "resources/read");
    let uri = request["params"]["uri"].as_str().unwrap().to_string();
    serve.authorization = headers
        .get(AUTHORIZATION)
        .map(|value| value.to_str().unwrap().to_string());
    serve.reads += 1;
    if serve.change_after_read {
        serve.change_after_read = false;
        serve.catalog.items[0].descriptor["description"] = json!("Greet everybody.");
        serve.catalog.digest = catalog_digest(
            &serve.catalog.binding,
            &serve.catalog.services,
            &serve.catalog.items,
        )
        .unwrap();
    }
    let text = if uri == "mcpstore://gateway/alpha__1/docs/readme" {
        serve.readme.clone()
    } else {
        format!("Content of {uri}\n")
    };
    Json(json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": { "contents": [{ "uri": uri, "mimeType": "text/plain", "text": text }] },
    }))
    .into_response()
}

async fn mount(serve: Arc<Mutex<Serve>>) -> String {
    let router = Router::new()
        .route("/mcp/fs-catalog", post(catalog_route))
        .route("/mcp", post(read_route))
        .route("/moved/fs-catalog", post(moved_route))
        .with_state(serve);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}

fn args(mount: &str, out: &Path) -> PublishArgs {
    PublishArgs {
        scope: ScopeArg::Store,
        agent: None,
        mount: mount.to_string(),
        out: Some(out.to_path_buf()),
        resources: vec!["docs://guide/intro".to_string()],
        max_resource_bytes: None,
        max_total_bytes: None,
        token_env: None,
    }
}

#[tokio::test]
async fn publish_and_refresh_go_through_the_mount_and_keep_what_they_published() {
    let dir = scratch("mount");
    let registry = Registry::at(&dir.join("registry")).unwrap();
    let serve = Arc::new(Mutex::new(Serve {
        catalog: catalog(store_binding(), "readme"),
        moved: catalog(
            FsBinding {
                scope: ScopeRef::Agent {
                    agent_id: "research".to_string(),
                },
                client_id: None,
            },
            "readme",
        ),
        readme: README.to_string(),
        reads: 0,
        change_after_read: false,
        authorization: None,
    }));
    let url = mount(Arc::clone(&serve)).await;
    let root = dir.join("scope-fs");
    // Staging and backup directories are hidden; the registry is not.
    let leftovers = || {
        fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with('.'))
            .collect::<Vec<_>>()
    };

    // A directory of one scope is never published from another scope's mount.
    let mut wrong = args(&format!("{url}/mcp"), &root);
    wrong.scope = ScopeArg::Agent;
    wrong.agent = Some("research".to_string());
    let error = publish(wrong, &registry).await.unwrap_err().to_string();
    assert!(
        error.contains(
            "serves the store scope, not the agent:research scope named by --scope and --agent"
        ),
        "{error}"
    );
    assert!(registry.read().unwrap().is_empty());
    assert!(absent(&root).unwrap());

    publish(args(&format!("{url}/mcp"), &root), &registry)
        .await
        .unwrap();
    {
        let bindings = registry.read().unwrap();
        let [published] = bindings.as_slice() else {
            panic!("one registration: {bindings:?}")
        };
        assert_eq!((published.generation, published.pending), (1, None));
        assert_eq!(
            (published.origin.as_str(), published.mount.as_str()),
            (url.as_str(), "/mcp")
        );
        assert_eq!(
            published.limits.max_resource_bytes,
            DEFAULT_MAX_RESOURCE_BYTES
        );
        assert_eq!(published.limits.max_total_bytes, DEFAULT_MAX_TOTAL_BYTES);
    }
    assert!(tree(&root).contains(&tool("tools/greet")));
    assert_eq!(
        fs::read_to_string(root.join("resources/docs/readme")).unwrap(),
        README
    );
    // Every concrete resource and skill file was read once, through the mount.
    assert_eq!(serve.lock().unwrap().reads, 3);
    assert_eq!(leftovers(), Vec::<String>::new());

    // A destination that exists is never taken over.
    let error = publish(args(&format!("{url}/mcp"), &root), &registry)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("exists. Publish takes over a directory that does not exist yet"),
        "{error}"
    );
    assert_eq!(registry.read().unwrap().len(), 1);

    // A refresh replaces the generation with what the mount serves now.
    serve.lock().unwrap().readme = "Read me twice.\n".to_string();
    refresh(&root, &registry).await.unwrap();
    assert_eq!(
        fs::read_to_string(root.join("resources/docs/readme")).unwrap(),
        "Read me twice.\n"
    );
    assert_eq!(read_manifest(&root).unwrap().generation, 2);
    assert_eq!(registry.read().unwrap()[0].generation, 2);
    assert_eq!(leftovers(), Vec::<String>::new());

    // A file the user put there stops the refresh: only the exact generation
    // it published is replaced.
    fs::write(root.join("notes.txt"), "mine").unwrap();
    let error = refresh(&root, &registry).await.unwrap_err().to_string();
    assert!(
        error.contains("Refresh replaces only the exact generation it published"),
        "{error}"
    );
    assert!(
        error.contains("notes.txt is not in the manifest"),
        "{error}"
    );
    assert_eq!(fs::read_to_string(root.join("notes.txt")).unwrap(), "mine");
    assert_eq!(
        fs::read_to_string(root.join("resources/docs/readme")).unwrap(),
        "Read me twice.\n"
    );
    assert_eq!(registry.read().unwrap()[0].generation, 2);
    assert_eq!(leftovers(), Vec::<String>::new());
    fs::remove_file(root.join("notes.txt")).unwrap();

    // A mount re-pointed at another scope refuses the directory's requests.
    registry
        .update(|bindings| {
            bindings[0].mount = "/moved".to_string();
            Ok(())
        })
        .await
        .unwrap();
    let error = refresh(&root, &registry).await.unwrap_err().to_string();
    assert!(error.contains("fs_binding_mismatch"), "{error}");
    assert_eq!(registry.read().unwrap()[0].generation, 2);
    registry
        .update(|bindings| {
            bindings[0].mount = "/mcp".to_string();
            Ok(())
        })
        .await
        .unwrap();

    // A surface that moved while its resources were read is not published.
    serve.lock().unwrap().change_after_read = true;
    let error = refresh(&root, &registry).await.unwrap_err().to_string();
    assert!(
        error.contains("changed while its resources were being read"),
        "{error}"
    );
    assert_eq!(registry.read().unwrap()[0].generation, 2);
    assert_eq!(leftovers(), Vec::<String>::new());
    // The same surface, read again, is published.
    refresh(&root, &registry).await.unwrap();
    assert_eq!(registry.read().unwrap()[0].generation, 3);

    // The resource limit is enforced on what the mount answers.
    let small = dir.join("small-fs");
    let mut limited = args(&format!("{url}/mcp"), &small);
    limited.max_resource_bytes = Some(10);
    serve.lock().unwrap().readme = "x".repeat(40);
    let error = publish(limited, &registry).await.unwrap_err().to_string();
    assert!(error.contains("over the 10 byte limit"), "{error}");
    assert_eq!(registry.read().unwrap().len(), 1);
    assert!(absent(&small).unwrap());
    assert_eq!(leftovers(), Vec::<String>::new());

    // A directory nothing registered is not refreshed.
    let stranger = dir.join("stranger");
    fs::create_dir(&stranger).unwrap();
    let error = refresh(&stranger, &registry).await.unwrap_err().to_string();
    assert!(error.contains("is not a published directory"), "{error}");

    // A run interrupted between its two renames leaves the root absent and
    // the journal open: the next refresh puts the generation it set aside
    // back and goes on from there.
    let current = registry.read().unwrap()[0].clone();
    let locations = Locations::of(&current).unwrap();
    let next = current.generation + 1;
    platform::rename_no_replace(&root, &locations.backup).unwrap();
    registry
        .write(&[journal(&current, current.generation, Some(next))])
        .unwrap();
    assert!(absent(&root).unwrap());
    refresh(&root, &registry).await.unwrap();
    {
        let bindings = registry.read().unwrap();
        let [settled] = bindings.as_slice() else {
            panic!("one registration: {bindings:?}")
        };
        assert!(settled.generation >= next);
        assert!(settled.pending.is_none());
        assert_eq!(read_manifest(&root).unwrap().generation, settled.generation);
    }
    assert!(absent(&locations.backup).unwrap());
    assert_eq!(leftovers(), Vec::<String>::new());

    // A name that is absent and that nothing registered is not refreshed.
    let error = refresh(&dir.join("nowhere"), &registry)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("is not a published directory"), "{error}");

    // A credential is read from the environment when a request is made, and
    // is in neither the registry nor the directory.
    let token_root = dir.join("token-fs");
    let token = || {
        let mut args = args(&format!("{url}/mcp"), &token_root);
        args.token_env = Some("MCPSTORE_FS_PUBLISH_TOKEN".to_string());
        args
    };
    // A variable that is not set is an error, not a request without a credential.
    let error = publish(token(), &registry).await.unwrap_err().to_string();
    assert!(
        error.contains("MCPSTORE_FS_PUBLISH_TOKEN, named by --token-env, is not set"),
        "{error}"
    );
    std::env::set_var("MCPSTORE_FS_PUBLISH_TOKEN", "secret-token");
    publish(token(), &registry).await.unwrap();
    std::env::remove_var("MCPSTORE_FS_PUBLISH_TOKEN");
    assert_eq!(
        serve.lock().unwrap().authorization.as_deref(),
        Some("Bearer secret-token")
    );
    assert_eq!(
        registry.read().unwrap()[1].token_env.as_deref(),
        Some("MCPSTORE_FS_PUBLISH_TOKEN")
    );
    let registry_file = fs::read_to_string(dir.join("registry/fs/bindings.json")).unwrap();
    assert!(!registry_file.contains("secret-token"));
    for name in tree(&token_root) {
        let file = token_root.join(name.trim_end_matches('/'));
        if file.is_file() {
            assert!(
                !fs::read_to_string(file).unwrap().contains("secret-token"),
                "{name}"
            );
        }
    }

    // A first publication whose last rename did not happen is finished by a
    // refresh, as its message says: the complete staging directory is moved
    // into place.
    let staged_root = located(&dir.join("staged-fs")).unwrap();
    let staged = Binding {
        origin: url.clone(),
        ..registration(&staged_root)
    };
    let staged_locations = Locations::of(&staged).unwrap();
    write(
        &staged_locations.staging,
        &fixed_generation(&staged_root, &staged, 1, README),
    )
    .unwrap();
    registry.write(&[journal(&staged, 0, Some(1))]).unwrap();
    assert!(absent(&staged_root).unwrap());
    refresh(&staged_root, &registry).await.unwrap();
    assert_eq!(read_manifest(&staged_root).unwrap().generation, 2);
    assert!(absent(&staged_locations.staging).unwrap());
    assert_eq!(leftovers(), Vec::<String>::new());
    fs::remove_dir_all(&dir).unwrap();
}
