//! The registry of published directories, in the user's private mcpstore
//! data directory. One entry per published root: where it is, which mount and
//! scope it asserts, its limits and the generation it holds. No credential is
//! kept here.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::platform;
use crate::gateway::FsBinding;

pub(crate) const DEFAULT_MAX_RESOURCE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_TOTAL_BYTES: usize = 512 * 1024 * 1024;

/// Longest a run waits for a lock that another run holds.
const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_POLL: Duration = Duration::from_millis(50);
const FORMAT: u32 = 1;

/// Largest resource and largest generation a directory materializes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Limits {
    pub max_resource_bytes: usize,
    pub max_total_bytes: usize,
}

/// A publication that began and did not end: the generation being published.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pending {
    pub generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Binding {
    /// Random 128-bit hex id, also in the directory's manifest and in the
    /// names of its staging and backup directories.
    pub id: String,
    /// Absolute path of the published directory.
    pub root: PathBuf,
    /// `scheme://host[:port]` a credential may be sent to.
    pub origin: String,
    /// Mount path below the origin.
    pub mount: String,
    /// The surface every request from the directory asserts.
    pub binding: FsBinding,
    /// Environment variable a credential is read from at request time.
    pub token_env: Option<String>,
    /// Concrete template URIs the directory materializes.
    pub resources: Vec<String>,
    pub limits: Limits,
    /// Generation the directory holds; 0 until the first publication ends.
    pub generation: u64,
    pub pending: Option<Pending>,
}

impl Binding {
    pub(crate) fn url(&self) -> String {
        format!("{}{}", self.origin, self.mount)
    }
}

#[derive(Serialize, Deserialize)]
struct Document {
    format: u32,
    bindings: Vec<Binding>,
}

/// An exclusive lock, released when dropped.
#[derive(Debug)]
pub(crate) struct Guard(File);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

pub(crate) struct Registry {
    dir: PathBuf,
}

impl Registry {
    /// The registry in the user's data directory.
    pub(crate) fn open() -> Result<Self, String> {
        Self::at(&mcpstore::config::resolver::default_user_data_dir())
    }

    pub(crate) fn read_only(user_data: &Path) -> Self {
        Self {
            dir: user_data.join("fs"),
        }
    }

    pub(crate) fn at(user_data: &Path) -> Result<Self, String> {
        let dir = user_data.join("fs");
        platform::create_dir_all(&dir).map_err(|cause| format!("{}: {cause}", dir.display()))?;
        Ok(Self { dir })
    }

    fn file(&self) -> PathBuf {
        self.dir.join("bindings.json")
    }

    /// Wait for the exclusive lock named `name`.
    pub(crate) async fn lock(&self, name: &str) -> Result<Guard, String> {
        self.lock_within(name, LOCK_WAIT).await
    }

    async fn lock_within(&self, name: &str, wait: Duration) -> Result<Guard, String> {
        let locks = self.dir.join("locks");
        platform::create_dir_all(&locks)
            .map_err(|cause| format!("{}: {cause}", locks.display()))?;
        let path = locks.join(format!("{name}.lock"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|cause| format!("{}: {cause}", path.display()))?;
        let started = Instant::now();
        loop {
            match fs2::FileExt::try_lock_exclusive(&file) {
                Ok(()) => return Ok(Guard(file)),
                Err(error) if started.elapsed() < wait => {
                    tokio::time::sleep(LOCK_POLL).await;
                    let _ = error;
                }
                Err(error) => {
                    return Err(format!(
                        "another publish or refresh holds this directory's lock ({error})"
                    ));
                }
            }
        }
    }

    pub(crate) fn read(&self) -> Result<Vec<Binding>, String> {
        let bytes = match fs::read(self.file()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("{}: {error}", self.file().display())),
        };
        let document: Document = serde_json::from_slice(&bytes).map_err(|cause| {
            format!(
                "{} is not a binding registry: {cause}",
                self.file().display()
            )
        })?;
        if document.format != FORMAT {
            return Err(format!(
                "{} has format {}; this mcpstore reads format {FORMAT}",
                self.file().display(),
                document.format
            ));
        }
        Ok(document.bindings)
    }

    /// Replace the registry under its lock.
    pub(crate) fn write(&self, bindings: &[Binding]) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(&Document {
            format: FORMAT,
            bindings: bindings.to_vec(),
        })
        .map_err(|cause| format!("serializing the binding registry: {cause}"))?;
        // The lock makes a leftover of an interrupted write stale.
        let staging = self.file().with_extension("new");
        let _ = fs::remove_file(&staging);
        platform::create_file(&staging, &bytes, false)
            .and_then(|()| fs::rename(&staging, self.file()))
            .map_err(|cause| format!("{}: {cause}", self.file().display()))
    }

    /// Read, change and replace the registry under its lock.
    pub(crate) async fn update(
        &self,
        change: impl FnOnce(&mut Vec<Binding>) -> Result<(), String>,
    ) -> Result<(), String> {
        let _guard = self.lock("bindings").await?;
        let mut bindings = self.read()?;
        change(&mut bindings)?;
        self.write(&bindings)
    }
}

/// The lock of one published directory: its path, so two runs that name the
/// same directory exclude each other and no other directory does.
pub(crate) fn lock_name(root: &Path) -> String {
    blake3::hash(root.as_os_str().as_encoded_bytes())
        .to_hex()
        .to_string()
}

/// A random id for a registration.
pub(crate) fn new_id() -> String {
    use rand::RngCore as _;

    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mcpstore-fs-registry-{tag}-{}-{:x}",
            std::process::id(),
            rand::Rng::gen::<u64>(&mut rand::thread_rng())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn binding(root: &Path) -> Binding {
        Binding {
            id: new_id(),
            root: root.to_path_buf(),
            origin: "http://127.0.0.1:1830".to_string(),
            mount: "/mcp".to_string(),
            binding: FsBinding {
                scope: mcpstore::ScopeRef::Store,
                client_id: None,
            },
            token_env: None,
            resources: Vec::new(),
            limits: Limits {
                max_resource_bytes: DEFAULT_MAX_RESOURCE_BYTES,
                max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            },
            generation: 1,
            pending: None,
        }
    }

    #[tokio::test]
    async fn the_registry_round_trips_and_refuses_what_it_does_not_know() {
        let user_data = scratch("round-trip");
        let registry = Registry::at(&user_data).unwrap();
        assert_eq!(registry.read().unwrap(), Vec::new());

        let entry = binding(&user_data.join("published"));
        registry
            .update(|bindings| {
                bindings.push(entry.clone());
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(registry.read().unwrap(), vec![entry.clone()]);
        assert_eq!(new_id().len(), 32);
        assert_ne!(new_id(), entry.id);

        // Unknown fields of a future format are an error, not a silent drop.
        std::fs::write(registry.file(), r#"{"format":2,"bindings":[]}"#).unwrap();
        let error = registry.read().unwrap_err();
        assert!(error.contains("format 2"), "{error}");

        std::fs::write(registry.file(), "{").unwrap();
        assert!(registry
            .read()
            .unwrap_err()
            .contains("not a binding registry"));
        std::fs::remove_dir_all(&user_data).unwrap();
    }

    #[tokio::test]
    async fn one_run_holds_a_lock_at_a_time() {
        let user_data = scratch("lock");
        let registry = Registry::at(&user_data).unwrap();

        let held = registry.lock("abc").await.unwrap();
        let refused = registry.lock_within("abc", Duration::ZERO).await;
        assert!(refused.unwrap_err().contains("holds this directory's lock"));
        // Another name is another lock.
        drop(registry.lock("def").await.unwrap());
        drop(held);
        drop(registry.lock("abc").await.unwrap());
        // The name of a directory is not the directory.
        assert_eq!(lock_name(&user_data).len(), 64);
        assert_ne!(lock_name(&user_data), lock_name(&user_data.join("x")));

        std::fs::remove_dir_all(&user_data).unwrap();
    }
}
