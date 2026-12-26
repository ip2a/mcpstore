//! The official plugin catalog and the operations that consume it.
//!
//! Official sources: `config.toml [plugins].market_urls` lists market base
//! URLs in preference order. Optional `[plugins].proxy` (HTTP(S)/SOCKS)
//! applies only to those market fetches and zip downloads — never to gateway,
//! MCP upstreams, or the MCP services registry. A refresh tries the cached
//! `base_url` first (sticky), then the configured sources in order; the first
//! source whose index fetches and validates (spec 4, versions, digests
//! present) wins and is persisted whole to `.market-catalog.json` — that file
//! plus its fetch time is the daemon's catalog, and every listing surface
//! (CLI, RPC, panel, UI) reads it. Nothing fetches on list. Installs and
//! updates resolve their entry from the catalog, so a round of operations
//! cannot mix snapshots. User intent (the enabled list in `config.toml`, the
//! uninstall tombstones in `.detections`) lives outside the catalog: clearing
//! the cache changes no intent, and uninstalling never edits the catalog.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::manifest_setup::{valid_plugin_version, ManifestSetup};
use super::registry::{
    current_enabled, load_trace, now_rfc3339, plugins_dir, reload, save_trace, set_enabled,
    DetectedClient, DetectionTrace,
};
use super::{detect_by_discovery, ClientSetup, DetectedBy};
use crate::{Error, FailureCode, Result};

/// Trim and drop blank proxy values from config / settings.
pub(crate) fn normalize_market_proxy(proxy: Option<&str>) -> Option<String> {
    proxy
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn validate_market_proxy_url(proxy: &str) -> Result<()> {
    let parsed = url::Url::parse(proxy).map_err(|error| {
        Error::new(
            FailureCode::Internal,
            format!("invalid plugins.proxy {proxy}: {error}"),
        )
    })?;
    match parsed.scheme() {
        "http" | "https" | "socks5" | "socks5h" | "socks4" | "socks4a" => {}
        other => {
            return Err(Error::new(
                FailureCode::Internal,
                format!("invalid plugins.proxy {proxy}: unsupported scheme `{other}`"),
            ));
        }
    }
    if parsed.host_str().is_none() {
        return Err(Error::new(
            FailureCode::Internal,
            format!("invalid plugins.proxy {proxy}: missing host"),
        ));
    }
    Ok(())
}

/// HTTP client used only for plugin-market index fetch and zip download.
/// `proxy` is an optional `http(s)://` or `socks5://` URL; blank means direct.
pub(crate) fn build_market_client(proxy: Option<&str>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(15));
    if let Some(proxy_url) = normalize_market_proxy(proxy) {
        validate_market_proxy_url(&proxy_url)?;
        let proxy = reqwest::Proxy::all(&proxy_url).map_err(|error| {
            Error::new(
                FailureCode::Internal,
                format!("invalid plugins.proxy {proxy_url}: {error}"),
            )
        })?;
        builder = builder.proxy(proxy);
    }
    builder.build().map_err(|error| {
        Error::new(
            FailureCode::Internal,
            format!("market http client: {error}"),
        )
    })
}

fn configured_market_proxy() -> Option<String> {
    crate::config::ConfigManager::new()
        .load_app_config_or_default()
        .ok()
        .and_then(|config| normalize_market_proxy(config.plugins.proxy.as_deref()))
}

fn market_http_client() -> Result<reqwest::Client> {
    build_market_client(configured_market_proxy().as_deref())
}

/// Protocol version this engine speaks. Anything else is an error, never a
/// compatibility path.
pub const SPEC_VERSION: u32 = 4;

/// One entry of the market index.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MarketEntry {
    pub id: String,
    pub label: String,
    pub plugin_version: String,
    pub spec_version: u32,
    #[serde(default)]
    pub description: Option<String>,
    /// Repo-relative zip path, e.g. `dist/claude.zip`.
    pub download: String,
    /// blake3 of the zip, hex encoded.
    pub digest: String,
    /// Brand icon file inside the plugin directory. Only rendered when the
    /// upstream ships one; absent means no icon, never a guess.
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub icon_source: Option<String>,
    /// Repo-relative browse path for the shipped icon (e.g. `clients/claude/icon.svg`).
    /// Resolve against the catalog `base_url` for pre-install rendering.
    #[serde(default)]
    pub icon_url: Option<String>,
    /// Detection evidence: where this client leaves traces. The writable MCP
    /// documents are not here — they come from the manifest's `documents`.
    #[serde(default)]
    pub discover: Option<super::manifest_setup::DiscoverSection>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MarketIndex {
    pub spec_version: u32,
    pub plugins: Vec<MarketEntry>,
}

/// The verified index as cached on disk, with when and where it came from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Catalog {
    pub fetched_at: String,
    pub base_url: String,
    pub index: MarketIndex,
}

fn catalog_path() -> PathBuf {
    plugins_dir().join(".market-catalog.json")
}

/// The daemon's cached catalog. A missing cache is an explicit error, not an
/// empty listing: the caller (first start, offline) must see the gap.
pub fn load_catalog() -> Result<Catalog> {
    let path = catalog_path();
    let source = std::fs::read_to_string(&path).map_err(|_| {
        Error::new(
            FailureCode::Internal,
            format!(
                "no cached plugin catalog at {}; refresh once while the market is reachable",
                path.display()
            ),
        )
    })?;
    let mut catalog: Catalog = serde_json::from_str(&source).map_err(|error| {
        Error::new(
            FailureCode::Internal,
            format!("cached catalog {} is corrupt: {error}", path.display()),
        )
    })?;
    if crate::config::PluginsConfig::retired_market(&catalog.base_url) {
        catalog.base_url = crate::config::PluginsConfig::default()
            .market_urls
            .remove(0);
    }
    Ok(catalog)
}

fn save_catalog(catalog: &Catalog) -> Result<()> {
    let path = catalog_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            Error::new(
                FailureCode::Internal,
                format!("failed to create {}: {error}", parent.display()),
            )
        })?;
    }
    let body = serde_json::to_string_pretty(catalog).map_err(|error| {
        Error::new(
            FailureCode::Internal,
            format!("failed to encode catalog: {error}"),
        )
    })?;
    std::fs::write(&path, body).map_err(|error| {
        Error::new(
            FailureCode::Internal,
            format!("failed to write {}: {error}", path.display()),
        )
    })
}

/// Drop the cached catalog. User intent is untouched: enabled stays in
/// `config.toml`, uninstall tombstones stay in `.detections`.
pub fn clear_catalog() -> Result<()> {
    let path = catalog_path();
    if path.exists() {
        std::fs::remove_file(&path).map_err(|error| {
            Error::new(
                FailureCode::Internal,
                format!("failed to remove {}: {error}", path.display()),
            )
        })?;
    }
    Ok(())
}

/// One catalog entry as the UI sees it: its version, the on-disk install
/// state, whether the catalog is ahead, and where its discovery rules matched
/// this machine right now. Every entry is re-probed, installed or not.
#[derive(Debug, Serialize)]
pub struct CatalogListing {
    pub id: String,
    pub label: String,
    pub plugin_version: String,
    pub description: Option<String>,
    /// Version read from the on-disk manifest; `None` when not installed.
    pub installed: Option<String>,
    pub update_available: bool,
    /// Live detection hit; `None` when the rules match nothing on this
    /// machine (including for installed entries whose agent is gone).
    pub detect: Option<DetectHit>,
    /// Unexpanded discover template from the plugin rules (e.g. `~/.codex/config.toml`).
    /// Used by the UI when `detect` is absent.
    pub discover_path: Option<String>,
    /// Icon file name when the upstream ships one; served from disk once installed.
    pub icon: Option<String>,
    /// Absolute browse URL for the market icon (resolved from `icon_url` + base).
    /// Present when the catalog ships an icon; used before install.
    pub icon_url: Option<String>,
}

/// A client found on this machine.
#[derive(Debug, Serialize)]
pub struct DetectHit {
    pub id: String,
    pub label: String,
    /// Config file or directory that matched.
    pub path: String,
    pub by: DetectedBy,
}

/// Fetch and parse `index.json` from one market base, validating every entry.
/// The base URL is returned for resolving `download` paths. Validation
/// failures use the unreachable code: from the caller's perspective an
/// out-of-date or incompatible source is as unusable as a dead one.
async fn fetch_index(url: &str) -> Result<(MarketIndex, String)> {
    let base = normalize_base(url);
    let index_url = format!("{base}index.json");
    let client = market_http_client()?;
    let response = client.get(&index_url).send().await.map_err(|error| {
        Error::new(
            FailureCode::MarketUnreachable,
            format!("market unreachable: {index_url}: {error}"),
        )
    })?;
    let response = response.error_for_status().map_err(|error| {
        Error::new(
            FailureCode::MarketUnreachable,
            format!("market unreachable: {index_url}: {error}"),
        )
    })?;
    let index: MarketIndex = response.json().await.map_err(|error| {
        Error::new(
            FailureCode::MarketUnreachable,
            format!("invalid market index from {index_url}: {error}"),
        )
    })?;
    validate_index(&index, &index_url)?;
    Ok((index, base))
}

fn validate_index(index: &MarketIndex, source: &str) -> Result<()> {
    if index.spec_version != SPEC_VERSION {
        return Err(Error::new(
            FailureCode::Internal,
            format!(
                "{source}: unsupported index spec_version {}, want {SPEC_VERSION}",
                index.spec_version
            ),
        ));
    }
    let mut seen = HashSet::new();
    for entry in &index.plugins {
        if entry.id.is_empty() || entry.download.is_empty() || entry.digest.is_empty() {
            return Err(Error::new(
                FailureCode::Internal,
                format!(
                    "{source}: entry {:?} is missing id, download, or digest",
                    entry.id
                ),
            ));
        }
        if entry.spec_version != SPEC_VERSION {
            return Err(Error::new(
                FailureCode::Internal,
                format!(
                    "{source}: plugin {} declares spec_version {}, want {SPEC_VERSION}",
                    entry.id, entry.spec_version
                ),
            ));
        }
        if !valid_plugin_version(&entry.plugin_version) {
            return Err(Error::new(
                FailureCode::Internal,
                format!(
                    "{source}: plugin {} has invalid plugin_version {:?}",
                    entry.id, entry.plugin_version
                ),
            ));
        }
        if !seen.insert(entry.id.clone()) {
            return Err(Error::new(
                FailureCode::Internal,
                format!("{source}: duplicate plugin id {}", entry.id),
            ));
        }
    }
    Ok(())
}

fn normalize_base(url: &str) -> String {
    let trimmed = url.trim_end();
    if trimmed.ends_with('/') {
        trimmed.to_string()
    } else {
        format!("{trimmed}/")
    }
}

/// Fetch, validate, and persist the catalog. This is the only writer.
/// Source order: the cached `base_url` first (sticky), then every configured
/// source in preference order, skipping duplicates. A source counts only when
/// its index fetches AND validates; the winner is recorded for downloads and
/// icons.
pub async fn refresh_catalog(urls: &[String]) -> Result<Catalog> {
    let mut candidates: Vec<String> = load_catalog()
        .ok()
        .map(|catalog| vec![catalog.base_url.clone()])
        .unwrap_or_default();
    for url in urls {
        let base = normalize_base(url);
        if !candidates.contains(&base) {
            candidates.push(base);
        }
    }
    if candidates.is_empty() {
        return Err(Error::new(
            FailureCode::InvalidInput,
            "plugins.market_urls must not be empty",
        ));
    }
    let mut failures = Vec::new();
    for base in &candidates {
        match fetch_index(base).await {
            Ok((index, base_url)) => {
                let catalog = Catalog {
                    fetched_at: now_rfc3339(),
                    base_url,
                    index,
                };
                save_catalog(&catalog)?;
                return Ok(catalog);
            }
            Err(error) => failures.push(error.to_string()),
        }
    }
    Err(Error::new(
        FailureCode::MarketUnreachable,
        failures.join("; "),
    ))
}

/// Segment-wise numeric semver compare; callers validate the triplet shape.
pub(crate) fn version_gt(candidate: &str, installed: &str) -> bool {
    let parse = |version: &str| -> [u64; 3] {
        let mut segments = [0u64; 3];
        for (index, part) in version.split('.').take(3).enumerate() {
            segments[index] = part.parse().unwrap_or(0);
        }
        segments
    };
    let (candidate, installed) = (parse(candidate), parse(installed));
    candidate > installed
}

fn installed_version(id: &str) -> Option<String> {
    let source = std::fs::read_to_string(plugins_dir().join(id).join("plugin.toml")).ok()?;
    ManifestSetup::from_toml(&source)
        .ok()
        .map(|setup| setup.plugin_version().to_string())
}

/// Re-probe one entry against this machine and record the hit in the trace.
/// Installed entries are probed too: the listing reflects this machine now,
/// not at install time. Read-only on the filesystem.
fn detect_entry(entry: &MarketEntry, trace: &mut DetectionTrace) -> Option<DetectHit> {
    let discover = entry.discover.as_ref()?;
    let detection = detect_by_discovery(
        discover.platform_config_paths(),
        discover.platform_config_dirs(),
        discover.cli_commands.clone(),
    )?;
    trace
        .clients
        .entry(entry.id.clone())
        .or_insert_with(|| DetectedClient {
            first_detected: now_rfc3339(),
            config_path: Some(detection.path.display().to_string()),
        });
    Some(DetectHit {
        id: entry.id.clone(),
        label: entry.label.clone(),
        path: detection.path.display().to_string(),
        by: detection.by,
    })
}

fn installed_ids() -> HashSet<String> {
    super::registry::registry_report()
        .into_iter()
        .map(|report| report.id)
        .collect()
}

/// List the catalog. Purely a read of the daemon's cache plus live detection;
/// never fetches, never writes user MCP config. `stale` is not a concept
/// here: the fetch time travels with the cache.
pub fn list() -> Result<Vec<CatalogListing>> {
    let catalog = load_catalog()?;
    Ok(listings_from(&catalog))
}

fn resolve_market_url(base: &str, relative_or_absolute: &str) -> String {
    let trimmed = relative_or_absolute.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    format!(
        "{}{}",
        normalize_base(base),
        trimmed.trim_start_matches('/')
    )
}

pub fn listings_from(catalog: &Catalog) -> Vec<CatalogListing> {
    let mut trace = load_trace();
    let mut listings = Vec::new();
    for entry in &catalog.index.plugins {
        let on_disk = installed_version(&entry.id);
        let update_available = on_disk
            .as_deref()
            .map(|installed| version_gt(&entry.plugin_version, installed))
            .unwrap_or(false);
        let detect = detect_entry(entry, &mut trace);
        let discover_path = entry
            .discover
            .as_ref()
            .and_then(|discover| discover.primary_template());
        let icon_url = entry
            .icon_url
            .as_deref()
            .map(|path| resolve_market_url(&catalog.base_url, path));
        listings.push(CatalogListing {
            id: entry.id.clone(),
            label: entry.label.clone(),
            plugin_version: entry.plugin_version.clone(),
            description: entry.description.clone(),
            installed: on_disk,
            update_available,
            detect,
            discover_path,
            icon: entry.icon.clone(),
            icon_url,
        });
    }
    // Detection records are a cache of hits; a save failure must not break
    // the listing itself.
    let _ = save_trace(&trace);
    listings
}

/// Run the catalog's discovery rules and report every matched entry, with the
/// snapshot the hits were computed from so a round of installs can pin it.
fn detect_with_snapshot(catalog: &Catalog) -> Vec<DetectHit> {
    let installed = installed_ids();
    let mut trace = load_trace();
    trace.last_detect = Some(now_rfc3339());
    let mut hits = Vec::new();
    for entry in &catalog.index.plugins {
        if installed.contains(&entry.id) {
            continue;
        }
        if let Some(hit) = detect_entry(entry, &mut trace) {
            hits.push(hit);
        }
    }
    let _ = save_trace(&trace);
    hits
}

/// Detect uninstalled clients on this machine using the cached catalog's
/// discovery rules. Never installs anything.
pub fn detect() -> Result<Vec<DetectHit>> {
    let catalog = load_catalog()?;
    Ok(detect_with_snapshot(&catalog))
}

/// What [`bootstrap_detected`] did on one daemon start.
#[derive(Debug, Default)]
pub struct BootstrapReport {
    /// Ids installed from the market and enabled this start.
    pub enabled: Vec<String>,
    /// Ids deferred, with the reason: a hit whose install or enable failed,
    /// or the market itself being unreachable. The next start retries.
    pub failed: Vec<(String, String)>,
}

/// Daemon startup bootstrap: refresh the catalog from the market sources, then
/// install and enable every uninstalled hit. One snapshot drives the whole
/// round: each install uses the entry and digest it was detected with. The
/// app bundles no plugins; the market is their only source.
pub async fn bootstrap_detected(urls: &[String]) -> BootstrapReport {
    let mut report = BootstrapReport::default();
    let catalog = match refresh_catalog(urls).await {
        Ok(catalog) => catalog,
        Err(error) => {
            report
                .failed
                .push(("<market>".to_string(), error.to_string()));
            return report;
        }
    };
    for hit in detect_with_snapshot(&catalog) {
        // An explicit uninstall is honored: the client stays detected, but
        // bootstrap never brings the plugin back on its own.
        if load_trace().uninstalled.contains_key(&hit.id) {
            continue;
        }
        let Some(entry) = catalog
            .index
            .plugins
            .iter()
            .find(|entry| entry.id == hit.id)
        else {
            continue;
        };
        match install_entry(&hit.id, entry, &catalog.base_url).await {
            Ok(()) => match super::registry::enable(&hit.id) {
                Ok(()) => report.enabled.push(hit.id.clone()),
                // Installed but not enabled: a manual `plugin enable` fixes it.
                Err(error) => report
                    .failed
                    .push((hit.id.clone(), format!("enable failed: {error}"))),
            },
            Err(error) => report.failed.push((hit.id.clone(), error.to_string())),
        }
    }
    report
}

fn catalog_entry<'a>(catalog: &'a Catalog, id: &str) -> Result<&'a MarketEntry> {
    catalog
        .index
        .plugins
        .iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| Error::new(FailureCode::Internal, format!("catalog has no plugin {id}")))
}

/// Install one plugin from the catalog: download, verify, stage, validate the
/// manifest (id and spec), then swap into place. Lands disabled — enablement
/// is a separate act. The entry comes from the daemon's cached catalog, never
/// a refetch that could have changed underneath.
pub async fn install(id: &str) -> Result<()> {
    let catalog = load_catalog()?;
    let entry = catalog_entry(&catalog, id)?;
    install_entry(id, entry, &catalog.base_url).await
}

async fn download_verified(entry: &MarketEntry, base: &str) -> Result<Vec<u8>> {
    let client = market_http_client()?;
    let zip_url = format!("{base}{}", entry.download);
    // plugin zips run larger than API bodies; the digest check below still
    // pins correctness, the cap only bounds the read
    let bytes = crate::http_limit::read_body_capped(
        client
            .get(&zip_url)
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .map_err(|error| Error::new(FailureCode::Internal, format!("{zip_url}: {error}")))?,
        64 * 1024 * 1024,
        "market plugin download",
    )
    .await?;
    let digest = blake3::hash(&bytes).to_hex();
    if digest.as_str() != entry.digest {
        return Err(Error::new(
            FailureCode::Internal,
            format!(
                "plugin {}: download digest {digest} does not match index {}",
                entry.id, entry.digest
            ),
        ));
    }
    Ok(bytes)
}

/// Stage a verified download: unpack, read the root manifest, require the
/// declared id and spec. The staged path is returned for the caller to swap.
async fn stage_download(id: &str, bytes: &[u8]) -> Result<PathBuf> {
    let staging = plugins_dir().join(format!(".staging-{id}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    if let Err(error) = unpack_zip(bytes, &staging) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }
    let manifest_source = match std::fs::read_to_string(staging.join("plugin.toml")) {
        Ok(source) => source,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(Error::new(
                FailureCode::Internal,
                format!("plugin {id}: archive has no plugin.toml at its root: {error}"),
            ));
        }
    };
    match ManifestSetup::from_toml(&manifest_source) {
        Ok(setup) if setup.id() == id => Ok(staging),
        Ok(setup) => {
            let _ = std::fs::remove_dir_all(&staging);
            Err(Error::new(
                FailureCode::Internal,
                format!("plugin {id}: archive manifest declares id {}", setup.id()),
            ))
        }
        Err(error) => {
            let _ = std::fs::remove_dir_all(&staging);
            Err(Error::new(
                FailureCode::Internal,
                format!("plugin {id}: {error}"),
            ))
        }
    }
}

async fn install_entry(id: &str, entry: &MarketEntry, base: &str) -> Result<()> {
    let target = plugins_dir().join(id);
    if target.exists() {
        return Err(Error::new(
            FailureCode::Internal,
            format!("plugin {id} is already installed; uninstall it first"),
        ));
    }
    let bytes = download_verified(entry, base).await?;
    let staging = stage_download(id, &bytes).await?;
    std::fs::rename(&staging, &target).map_err(|error| {
        let _ = std::fs::remove_dir_all(&staging);
        Error::new(
            FailureCode::Internal,
            format!(
                "plugin {id}: failed to move into {}: {error}",
                target.display()
            ),
        )
    })?;
    // A manual install overrides an earlier uninstall: the choice is the
    // user's to change.
    let mut trace = load_trace();
    trace.uninstalled.remove(id);
    save_trace(&trace)?;
    reload();
    Ok(())
}

/// Update one installed plugin in place. The catalog entry must be a valid
/// newer version of the same id; the archive is verified and staged before
/// anything moves, and the swap restores the previous directory if the rename
/// fails — a failed update always keeps the old plugin. Enabled/disabled is
/// user state and is left exactly as it was. An active mount is unaffected.
pub async fn update(id: &str) -> Result<String> {
    let target = plugins_dir().join(id);
    let Some(installed) = installed_version(id) else {
        return Err(Error::new(
            FailureCode::Internal,
            format!("plugin {id} is not installed"),
        ));
    };
    let catalog = load_catalog()?;
    let entry = catalog_entry(&catalog, id)?;
    if !version_gt(&entry.plugin_version, &installed) {
        return Err(Error::new(
            FailureCode::Internal,
            format!("plugin {id} is already at {installed}; catalog has no newer version"),
        ));
    }
    let bytes = download_verified(entry, &catalog.base_url).await?;
    let staging = stage_download(id, &bytes).await?;

    let retired = plugins_dir().join(format!(".retired-{id}-{}", std::process::id()));
    std::fs::rename(&target, &retired).map_err(|error| {
        let _ = std::fs::remove_dir_all(&staging);
        Error::new(
            FailureCode::Internal,
            format!("plugin {id}: cannot move the old install aside: {error}"),
        )
    })?;
    if let Err(error) = std::fs::rename(&staging, &target) {
        // Roll back: the old plugin is still fully intact one rename away.
        let _ = std::fs::rename(&retired, &target);
        let _ = std::fs::remove_dir_all(&staging);
        return Err(Error::new(
            FailureCode::Internal,
            format!("plugin {id}: swap failed, old install restored: {error}"),
        ));
    }
    let _ = std::fs::remove_dir_all(&retired);
    reload();
    Ok(entry.plugin_version.clone())
}

/// Remove the client's dedicated scope and plugin, tombstoning the choice
/// so bootstrap does not reinstall it. Callers revoke the live mount first.
pub async fn uninstall(store: &crate::MCPStore, id: &str) -> Result<()> {
    if Path::new(id).file_name() != Some(std::ffi::OsStr::new(id)) || id.is_empty() {
        return Err(Error::new(FailureCode::InvalidInput, "Invalid plugin id"));
    }
    let target = plugins_dir().join(id);
    if !target.join("plugin.toml").is_file() {
        return Err(Error::new(
            FailureCode::Internal,
            format!("plugin {id} is not installed"),
        ));
    }
    crate::client_agent::delete_client_scope(store, id).await?;
    let mut trace = load_trace();
    trace.uninstalled.insert(id.to_string(), now_rfc3339());
    save_trace(&trace)?;

    let mut enabled = current_enabled();
    enabled.retain(|enabled_id| enabled_id != id);
    set_enabled(&enabled)?;
    std::fs::remove_dir_all(&target).map_err(|error| {
        Error::new(
            FailureCode::Internal,
            format!(
                "plugin {id}: failed to remove {}: {error}",
                target.display()
            ),
        )
    })?;

    reload();
    Ok(())
}

/// The installed plugin's brand icon, read from disk. Only serves files the
/// manifest declares (`icon`), so an installed plugin without one 404s and
/// the UI renders nothing. Browsing an uninstalled plugin never downloads.
pub fn icon_path(id: &str) -> Result<(PathBuf, String)> {
    let dir = plugins_dir().join(id);
    let source = std::fs::read_to_string(dir.join("plugin.toml")).map_err(|error| {
        Error::new(
            FailureCode::Internal,
            format!("plugin {id} is not installed: {error}"),
        )
    })?;
    let setup = ManifestSetup::from_toml(&source)?;
    let icon = setup
        .icon_file()
        .ok_or_else(|| Error::new(FailureCode::Internal, format!("plugin {id} ships no icon")))?;
    // The declared icon is a file name inside the plugin directory; nothing
    // that escapes it is served.
    if icon.contains('/') || icon.contains('\\') || icon.starts_with('.') {
        return Err(Error::new(
            FailureCode::Internal,
            format!("plugin {id}: icon must be a plain file name, got {icon:?}"),
        ));
    }
    let path = dir.join(&icon);
    if !path.is_file() {
        return Err(Error::new(
            FailureCode::Internal,
            format!("plugin {id}: icon {icon:?} is missing from the plugin directory"),
        ));
    }
    Ok((path, icon.to_string()))
}

fn unpack_zip(bytes: &[u8], target: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|error| {
        Error::new(
            FailureCode::Internal,
            format!("invalid zip archive: {error}"),
        )
    })?;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).map_err(|error| {
            Error::new(FailureCode::Internal, format!("invalid zip entry: {error}"))
        })?;
        // enclosed_name rejects paths escaping the archive root (zip slip).
        let Some(relative) = file.enclosed_name() else {
            continue;
        };
        let out = target.join(relative);
        if file.is_dir() {
            std::fs::create_dir_all(&out).map_err(|error| {
                Error::new(
                    FailureCode::Internal,
                    format!("failed to create {}: {error}", out.display()),
                )
            })?;
        } else {
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    Error::new(
                        FailureCode::Internal,
                        format!("failed to create {}: {error}", parent.display()),
                    )
                })?;
            }
            let mut out_file = std::fs::File::create(&out).map_err(|error| {
                Error::new(
                    FailureCode::Internal,
                    format!("failed to create {}: {error}", out.display()),
                )
            })?;
            std::io::copy(&mut file, &mut out_file).map_err(|error| {
                Error::new(
                    FailureCode::Internal,
                    format!("failed to extract {}: {error}", out.display()),
                )
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_gt_compares_segment_wise() {
        assert!(version_gt("1.2.10", "1.2.9"));
        assert!(version_gt("2.0.0", "1.9.9"));
        assert!(!version_gt("1.0.0", "1.0.0"));
        assert!(!version_gt("0.9.9", "1.0.0"));
    }

    #[test]
    fn normalize_base_keeps_trailing_slash() {
        assert_eq!(normalize_base("https://x/y/"), "https://x/y/");
        assert_eq!(normalize_base("https://x/y"), "https://x/y/");
    }

    #[test]
    fn resolve_market_url_joins_relative_and_keeps_absolute() {
        assert_eq!(
            resolve_market_url("https://example.com/m/", "clients/claude/icon.svg"),
            "https://example.com/m/clients/claude/icon.svg"
        );
        assert_eq!(
            resolve_market_url("https://example.com/m/", "https://cdn.example/claude.svg"),
            "https://cdn.example/claude.svg"
        );
    }

    #[test]
    fn build_market_client_accepts_http_and_socks_proxy() {
        build_market_client(None).expect("direct client");
        build_market_client(Some("http://127.0.0.1:7890")).expect("http proxy");
        build_market_client(Some("socks5://127.0.0.1:1080")).expect("socks proxy");
        build_market_client(Some("  ")).expect("blank proxy is direct");
    }

    #[test]
    fn build_market_client_rejects_unsupported_proxy() {
        let error = build_market_client(Some("ftp://127.0.0.1:21")).expect_err("ftp");
        assert!(
            error.to_string().contains("plugins.proxy"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn normalize_market_proxy_trims_and_clears_blank() {
        assert_eq!(
            normalize_market_proxy(Some("  http://127.0.0.1:7890 ")).as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(normalize_market_proxy(Some("")), None);
        assert_eq!(normalize_market_proxy(None), None);
    }
}
