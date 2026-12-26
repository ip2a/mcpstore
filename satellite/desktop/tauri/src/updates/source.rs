//! Only endpoints embedded in the signed desktop build are eligible.
use super::{updater_error, Failure, Result};
use semver::Version;
use std::time::Duration;
use tauri::{
    utils::{config::BundleType, platform::bundle_type},
    AppHandle, Url,
};
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::time::timeout;

const GITHUB: &str = "https://github.com/ip2a/mcpstore/releases/latest/download/latest.json";
const CHECK_TIMEOUT: Duration = Duration::from_secs(8);

fn installer_target() -> Result<String> {
    let format = match bundle_type() {
        Some(BundleType::App) => "",
        Some(BundleType::Deb) => "-deb",
        Some(BundleType::AppImage) => "-appimage",
        Some(BundleType::Msi) => "-msi",
        Some(BundleType::Nsis) => "-nsis",
        _ => return Err(Failure::Unsupported),
    };
    let platform = tauri_plugin_updater::target().ok_or(Failure::Unsupported)?;
    Ok(format!("{platform}{format}"))
}

fn asset_name(target: &str, version: &str) -> Result<String> {
    let suffix = match target {
        "darwin-aarch64" => return Ok("mcpstore.app.tar.gz".into()),
        "windows-x86_64-msi" => "x64_en-US.msi",
        "windows-x86_64-nsis" => "x64-setup.exe",
        "linux-x86_64-deb" => "amd64.deb",
        "linux-aarch64-deb" => "arm64.deb",
        "linux-x86_64-appimage" => "amd64.AppImage",
        "linux-aarch64-appimage" => "aarch64.AppImage",
        _ => return Err(Failure::Unsupported),
    };
    Ok(format!("mcpstore_{version}_{suffix}"))
}

fn validate_asset(source: &Url, url: &Url, version: &str, target: &str) -> Result<()> {
    let parsed = Version::parse(version).map_err(|_| Failure::Manifest)?;
    let name = asset_name(target, version)?;
    if source.as_str() != GITHUB {
        return Err(Failure::Manifest);
    }
    let base = "https://github.com/ip2a/mcpstore";
    if !parsed.pre.is_empty()
        || !parsed.build.is_empty()
        || url.as_str() != format!("{base}/releases/download/v{version}/{name}")
    {
        return Err(Failure::Manifest);
    }
    Ok(())
}

// Only called for a validated target. Never use arbitrary links from release notes.
pub(super) fn manual_link(update: &Update) -> String {
    let version = &update.version;
    let name = if update.target == "darwin-aarch64" {
        format!("mcpstore_{version}_aarch64.dmg")
    } else {
        asset_name(&update.target, version).expect("validated installer target")
    };
    format!("https://github.com/ip2a/mcpstore/releases/download/v{version}/{name}")
}

async fn probe(app: &AppHandle, source: &Url) -> Result<Update> {
    let target = installer_target()?;
    let updater = app
        .updater_builder()
        .target(target.clone())
        .version_comparator(|_, _| true)
        .endpoints(vec![source.clone()])
        .map_err(updater_error)?
        .timeout(CHECK_TIMEOUT)
        .configure_client(|client| {
            client
                .https_only(true)
                .read_timeout(Duration::from_secs(45))
        })
        .build()
        .map_err(updater_error)?;
    let mut update = updater
        .check()
        .await
        .map_err(updater_error)?
        .ok_or(Failure::Manifest)?;
    validate_asset(source, &update.download_url, &update.version, &target)?;
    let entry = &update.raw_json["platforms"][&target];
    if entry["url"].as_str() != Some(update.download_url.as_str()) {
        return Err(Failure::Manifest);
    }
    if update.signature.trim().is_empty() {
        return Err(Failure::Signature);
    }
    update.timeout = Some(Duration::from_secs(900));
    Ok(update)
}

pub(super) async fn check_release(app: &AppHandle) -> Result<Option<Update>> {
    let source = Url::parse(GITHUB).map_err(|_| Failure::Manifest)?;
    let update = timeout(CHECK_TIMEOUT, probe(app, &source))
        .await
        .map_err(|_| Failure::Timeout)??;
    let version = Version::parse(&update.version).map_err(|_| Failure::Manifest)?;
    Ok((version > app.package_info().version).then_some(update))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_distributes_all_seven_targets() {
        let github = Url::parse(GITHUB).unwrap();
        let other = Url::parse("https://mirror.example/latest.json").unwrap();
        for (target, name) in [
            ("darwin-aarch64", "mcpstore.app.tar.gz"),
            ("windows-x86_64-msi", "mcpstore_2.3.4_x64_en-US.msi"),
            ("windows-x86_64-nsis", "mcpstore_2.3.4_x64-setup.exe"),
            ("linux-x86_64-deb", "mcpstore_2.3.4_amd64.deb"),
            ("linux-aarch64-deb", "mcpstore_2.3.4_arm64.deb"),
            ("linux-x86_64-appimage", "mcpstore_2.3.4_amd64.AppImage"),
            ("linux-aarch64-appimage", "mcpstore_2.3.4_aarch64.AppImage"),
        ] {
            let path = format!("/releases/download/v2.3.4/{name}");
            let primary = github.join(&format!("/ip2a/mcpstore{path}")).unwrap();
            assert!(validate_asset(&github, &primary, "2.3.4", target).is_ok());
            assert!(validate_asset(&other, &primary, "2.3.4", target).is_err());
            assert!(validate_asset(&github, &other.join(&path).unwrap(), "2.3.4", target).is_err());
        }
    }

    #[test]
    fn reject_untrusted_or_mismatched_assets() {
        let source = Url::parse(GITHUB).unwrap();
        let base =
            "https://github.com/ip2a/mcpstore/releases/download/v2.3.4/mcpstore_2.3.4_amd64.deb";
        for bad in [
            base.replace("ip2a", "other"),
            base.replace("https", "http"),
            base.replace("github", "user@github"),
            base.replace("amd64", "arm64"),
            base.replace("2.3.4", "2.3.3"),
            base.replace(".deb", ".exe"),
            format!("{base}?redirect"),
            format!("{base}#fragment"),
        ] {
            assert_eq!(
                validate_asset(
                    &source,
                    &Url::parse(&bad).unwrap(),
                    "2.3.4",
                    "linux-x86_64-deb"
                ),
                Err(Failure::Manifest)
            );
        }
    }
}
