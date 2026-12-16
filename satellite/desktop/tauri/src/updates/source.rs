//! Only endpoints embedded in the signed desktop build are eligible.
use super::{download, publish, updater_error, Failure, Result};
use semver::Version;
use std::time::Duration;
use tauri::{
    utils::{config::BundleType, platform::bundle_type},
    AppHandle, Url,
};
use tauri_plugin_updater::{Update, UpdaterExt};

fn endpoints(app: &AppHandle) -> Result<Vec<Url>> {
    let config = app
        .config()
        .plugins
        .0
        .get("updater")
        .ok_or(Failure::Manifest)?;
    let sources: Vec<Url> =
        serde_json::from_value(config["endpoints"].clone()).map_err(|_| Failure::Manifest)?;
    if !(1..=2).contains(&sources.len()) || sources.iter().any(|url| url.scheme() != "https") {
        return Err(Failure::Manifest);
    }
    Ok(sources)
}

fn installer() -> Result<(&'static str, &'static str)> {
    match bundle_type() {
        Some(BundleType::App) => Ok(("", ".app.tar.gz")),
        Some(BundleType::Deb) => Ok(("-deb", ".deb")),
        Some(BundleType::AppImage) => Ok(("-appimage", ".AppImage")),
        Some(BundleType::Msi) => Ok(("-msi", ".msi")),
        Some(BundleType::Nsis) => Ok(("-nsis", ".exe")),
        _ => Err(Failure::Unsupported),
    }
}

fn validate_asset(source: &Url, url: &Url, version: &str, suffix: &str) -> Result<()> {
    let version = Version::parse(version).map_err(|_| Failure::Manifest)?;
    let repo = if source.host_str() == Some("github.com") {
        "/ip2a/mcpstore"
    } else {
        ""
    };
    let prefix = format!("{repo}/releases/download/v{version}/");
    if !version.pre.is_empty()
        || !version.build.is_empty()
        || url.scheme() != "https"
        || source.origin() != url.origin()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url
            .path()
            .strip_prefix(&prefix)
            .is_some_and(|name| !name.contains('/') && name.ends_with(suffix))
    {
        return Err(Failure::Manifest);
    }
    Ok(())
}

async fn probe(app: &AppHandle, source: &Url) -> Result<Option<Update>> {
    let (format, suffix) = installer()?;
    let platform = tauri_plugin_updater::target().ok_or(Failure::Unsupported)?;
    let updater = app
        .updater_builder()
        .target(format!("{platform}{format}"))
        .endpoints(vec![source.clone()])
        .map_err(updater_error)?
        .timeout(Duration::from_secs(8))
        .configure_client(|client| client.read_timeout(Duration::from_secs(45)))
        .build()
        .map_err(updater_error)?;
    let Some(mut update) = updater.check().await.map_err(updater_error)? else {
        return Ok(None);
    };
    validate_asset(source, &update.download_url, &update.version, suffix)?;
    if update.signature.trim().is_empty() {
        return Err(Failure::Signature);
    }
    update.timeout = Some(Duration::from_secs(900));
    Ok(Some(update))
}

pub(super) async fn check_release(app: &AppHandle) -> Result<Option<Update>> {
    let sources = endpoints(app)?;
    match probe(app, &sources[0]).await {
        Err(Failure::Timeout | Failure::Offline) if sources.len() == 2 => {
            probe(app, &sources[1]).await
        }
        result => result,
    }
}

pub(super) async fn fetch(app: &AppHandle, job: u64, update: &Update) -> Result<Vec<u8>> {
    let error = match download(app, job, update).await {
        Err(e @ (Failure::Timeout | Failure::Download)) => e,
        result => return result,
    };
    let Some(source) = endpoints(app)?
        .into_iter()
        .find(|url| url.origin() != update.download_url.origin())
    else {
        return Err(error);
    };
    let other = probe(app, &source).await?.ok_or(Failure::Manifest)?;
    if other.version != update.version || other.target != update.target {
        return Err(Failure::Manifest);
    }
    if other.signature != update.signature {
        return Err(Failure::Signature);
    }
    publish(app, |s| {
        s.view.reset_progress();
        s.view.switched_source = true;
    });
    download(app, job, &other).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_version_and_installer_must_match() {
        let source =
            Url::parse("https://github.com/ip2a/mcpstore/releases/latest/download/latest.json")
                .unwrap();
        let asset =
            Url::parse("https://github.com/ip2a/mcpstore/releases/download/v2.3.4/MCPStore.exe")
                .unwrap();
        assert!(validate_asset(&source, &asset, "2.3.4", ".exe").is_ok());
        assert!(validate_asset(&source, &asset, "2.3.4", ".msi").is_err());
        assert!(validate_asset(&source, &asset, "2.3.5", ".exe").is_err());
        let mirror = Url::parse("https://mirror.example/latest.json").unwrap();
        assert!(validate_asset(&mirror, &asset, "2.3.4", ".exe").is_err());
        let mirrored = mirror
            .join("/releases/download/v2.3.4/MCPStore.exe")
            .unwrap();
        assert!(validate_asset(&mirror, &mirrored, "2.3.4", ".exe").is_ok());
    }
}
