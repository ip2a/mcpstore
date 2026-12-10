//! Scope management never accepts an output path or adopts an existing directory.
use super::super::ScopeArg;
use super::*;

fn plain_if_present(path: &Path, directory: bool) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(m) if !platform::is_link(&m) && (if directory { m.is_dir() } else { m.is_file() }) => {
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(format!(
            "{} is not a plain {}",
            path.display(),
            if directory { "directory" } else { "file" }
        )),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn paths(scope: &ScopeRef) -> Result<(PathBuf, PathBuf), String> {
    let data = mcpstore::config::resolver::default_user_data_dir();
    let root = default_out(scope);
    let registry = data.join("fs");
    for dir in [
        &data,
        &registry,
        &registry.join("locks"),
        root.parent().unwrap(),
    ] {
        plain_if_present(dir, true)?;
    }
    plain_if_present(&registry.join("bindings.json"), false)?;
    plain_if_present(&root, true)?;
    // The publisher records a canonical parent but never resolves the root itself.
    let root = if !absent(root.parent().unwrap())? {
        located(&root).map_err(|e| e.to_string())?
    } else {
        root
    };
    Ok((data, root))
}

fn owned(
    scope: &ScopeRef,
    root: &Path,
    entries: &[Binding],
) -> Result<Option<(Binding, Manifest)>, String> {
    let mut matches = entries.iter().filter(|b| b.root == root);
    let Some(b) = matches.next() else {
        return if absent(root)? {
            Ok(None)
        } else {
            Err(format!("{} exists without a registration", root.display()))
        };
    };
    if matches.next().is_some()
        || entries.iter().filter(|entry| entry.id == b.id).count() != 1
        || b.id.len() != 32
        || !b.id.bytes().all(|c| c.is_ascii_hexdigit())
        || &b.binding.scope != scope
        || b.generation == 0
        || b.pending.is_some()
    {
        return Err(format!(
            "{} has a conflicting or incomplete registration",
            root.display()
        ));
    }
    let manifest = read_manifest(root)?;
    if manifest.binding != b.binding
        || manifest.binding_id != b.id
        || manifest.generation != b.generation
    {
        return Err(format!(
            "{} does not match its registration",
            root.display()
        ));
    }
    Ok(Some((b.clone(), manifest)))
}

pub(crate) fn management_status(scope: &ScopeRef) -> Result<Value, String> {
    let (data, root) = paths(scope)?;
    let generation =
        owned(scope, &root, &Registry::read_only(&data).read()?)?.map(|(b, _)| b.generation);
    Ok(
        serde_json::json!({"published": generation.is_some(), "path":root.to_string_lossy(), "generation":generation}),
    )
}

pub(crate) async fn manage_scope(
    scope: ScopeRef,
    action: &str,
    mount: Option<String>,
) -> Result<(), String> {
    let (data, root) = paths(&scope)?;
    let registry = Registry::at(&data)?;
    match action {
        "publish" => {
            let mount = mount.ok_or("publish requires a mount URL")?;
            if owned(&scope, &root, &registry.read()?)?.is_some() {
                return Err("scope is already published".into());
            }
            let (scope, agent) = match scope {
                ScopeRef::Store => (ScopeArg::Store, None),
                ScopeRef::Agent { agent_id } => (ScopeArg::Agent, Some(agent_id)),
            };
            publish_inner(
                PublishArgs {
                    scope,
                    agent,
                    mount,
                    out: None,
                    resources: vec![],
                    max_resource_bytes: None,
                    max_total_bytes: None,
                    token_env: None,
                },
                &registry,
                true,
            )
            .await
            .map_err(|e| e.to_string())
        }
        "refresh" | "reset" | "delete" => manage_existing(&registry, &scope, &root, action).await,
        _ => Err(format!("unknown filesystem action: {action}")),
    }
}

#[cfg(test)]
#[tokio::test]
async fn management_refuses_conflicts_and_only_removes_the_verified_generation() {
    use super::tests::{fixed_generation, registration, scratch};
    let data = scratch("management");
    let registry = Registry::at(&data).unwrap();
    let root = data.join("store");
    let scope = ScopeRef::Store;
    let mut b = registration(&root);
    b.generation = 1;
    write(&root, &fixed_generation(&root, &b, 1, "old")).unwrap();
    assert!(owned(&scope, &root, &[]).is_err());
    let mut stale = b.clone();
    stale.generation += 1;
    assert!(owned(&scope, &root, &[stale]).is_err());
    registry.write(&[b.clone()]).unwrap();
    let user_file = root.join("notes");
    fs::write(&user_file, "keep me").unwrap();
    for action in ["reset", "delete"] {
        assert!(manage_existing(&registry, &scope, &root, action)
            .await
            .is_err());
        assert_eq!(fs::read_to_string(&user_file).unwrap(), "keep me");
        assert_eq!(registry.read().unwrap(), [b.clone()]);
    }
    fs::remove_file(user_file).unwrap();
    #[cfg(unix)]
    {
        let metadata = root.join(MANIFEST_DIR);
        let outside = data.join("outside");
        fs::rename(&metadata, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &metadata).unwrap();
        assert!(manage_existing(&registry, &scope, &root, "delete")
            .await
            .is_err());
        fs::remove_file(&metadata).unwrap();
        fs::rename(outside, metadata).unwrap();
    }
    manage_existing(&registry, &scope, &root, "delete")
        .await
        .unwrap();
    assert!(absent(&root).unwrap());
    assert!(registry.read().unwrap().is_empty());
    fs::remove_dir_all(data).unwrap();
}

async fn manage_existing(
    registry: &Registry,
    scope: &ScopeRef,
    root: &Path,
    action: &str,
) -> Result<(), String> {
    let _root_lock = registry.lock(&lock_name(root)).await?;
    let (b, manifest) =
        owned(scope, root, &registry.read()?)?.ok_or("scope has not been published")?;
    verify(root, &manifest)?;
    let locations = Locations::of(&b)?;
    if !absent(&locations.staging)? || !absent(&locations.backup)? {
        return Err("staging or backup directory already exists; refusing to overwrite it".into());
    }
    if action != "delete" {
        return rebuild_locked(root.to_owned(), registry, b, locations)
            .await
            .map_err(|e| e.to_string());
    }
    let _registry_lock = registry.lock("bindings").await?;
    let mut entries = registry.read()?;
    let index = entries
        .iter()
        .position(|entry| entry == &b)
        .ok_or("registration changed during deletion")?;
    platform::rename_no_replace(root, &locations.backup).map_err(|e| e.to_string())?;
    entries.remove(index);
    let removed = read_manifest(&locations.backup).and_then(|m| {
        if m != manifest {
            return Err("directory changed during deletion".into());
        }
        verify(&locations.backup, &m)?;
        registry.write(&entries)
    });
    if let Err(error) = removed {
        platform::rename_no_replace(&locations.backup, root).map_err(|e| {
            format!(
                "{error}; restoring {} from {} failed: {e}",
                root.display(),
                locations.backup.display()
            )
        })?;
        return Err(error);
    }
    discard(&locations.backup).map_err(|e| {
        format!(
            "directory unregistered; cleanup of {} failed: {e}",
            locations.backup.display()
        )
    })
}
