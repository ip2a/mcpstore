//! Only endpoints embedded in the signed desktop build are eligible.
use super::{download, publish, updater_error, Failure, Result};
use semver::Version;
use std::time::Duration;
use tauri::{
    utils::{config::BundleType, platform::bundle_type},
    AppHandle, Url,
};
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::time::{sleep, timeout_at, Instant};

const GITHUB: &str = "https://github.com/ip2a/mcpstore/releases/latest/download/latest.json";
const GITEE: &str = "https://gitee.com/ip2a/mcpstore/raw/updater/latest.json";
const CHECK_TIMEOUT: Duration = Duration::from_secs(8);

fn endpoints(app: &AppHandle) -> Result<Vec<Url>> {
    let config = app
        .config()
        .plugins
        .0
        .get("updater")
        .ok_or(Failure::Manifest)?;
    let sources: Vec<Url> =
        serde_json::from_value(config["endpoints"].clone()).map_err(|_| Failure::Manifest)?;
    if !(1..=2).contains(&sources.len()) || sources[0].as_str() != GITHUB {
        return Err(Failure::Manifest);
    }
    if let Some(mirror) = sources.get(1) {
        // A custom distribution domain (R2) serves latest.json at its root.
        if mirror.as_str() != GITEE
            && (matches!(mirror.host_str(), Some("github.com" | "gitee.com"))
                || mirror.as_str()
                    != format!(
                        "https://{}/latest.json",
                        mirror.host_str().unwrap_or_default()
                    ))
        {
            return Err(Failure::Manifest);
        }
    }
    Ok(sources)
}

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
    let base = match source.as_str() {
        GITHUB => "https://github.com/ip2a/mcpstore".into(),
        GITEE if target.ends_with("-appimage") => "https://github.com/ip2a/mcpstore".into(),
        GITEE => "https://gitee.com/ip2a/mcpstore".into(),
        _ => source.origin().ascii_serialization(),
    };
    if !parsed.pre.is_empty()
        || !parsed.build.is_empty()
        || url.as_str() != format!("{base}/releases/download/v{version}/{name}")
    {
        return Err(Failure::Manifest);
    }
    Ok(())
}

// Only called for a validated target. Never use arbitrary links from release notes.
pub(super) fn manual_links(update: &Update) -> (String, Option<String>) {
    let version = &update.version;
    let name = if update.target == "darwin-aarch64" {
        format!("mcpstore_{version}_aarch64.dmg")
    } else {
        asset_name(&update.target, version).expect("validated installer target")
    };
    let official = format!("https://github.com/ip2a/mcpstore/releases/download/v{version}/{name}");
    let mirror = (update.download_url.host_str() == Some("gitee.com")
        && update.target != "darwin-aarch64")
        .then(|| update.download_url.to_string());
    (official, mirror)
}

async fn probe(app: &AppHandle, source: &Url) -> Result<Update> {
    let target = installer_target()?;
    let updater = app
        .updater_builder()
        .target(target.clone())
        // Compare actual versions before filtering out non-updates. A stale mirror
        // must not look like an authoritative withdrawal of an existing candidate.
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

fn compare(primary: &Version, signature: &str, mirror: &Version, other: &str) -> Result<()> {
    match mirror.cmp(primary) {
        std::cmp::Ordering::Greater => Err(Failure::Manifest),
        std::cmp::Ordering::Equal if signature != other => Err(Failure::Signature),
        _ => Ok(()),
    }
}

fn version(update: &Update) -> Result<Version> {
    Version::parse(&update.version).map_err(|_| Failure::Manifest)
}

fn network(error: Failure) -> bool {
    matches!(error, Failure::Offline | Failure::Timeout)
}

async fn select_release(
    app: &AppHandle,
    sources: &[Url],
    known: Option<&Version>,
) -> Result<Update> {
    let deadline = Instant::now() + CHECK_TIMEOUT;
    let timed = |source| async move {
        timeout_at(deadline, probe(app, source))
            .await
            .unwrap_or(Err(Failure::Timeout))
    };
    let primary = timed(&sources[0]);
    let Some(mirror) = sources.get(1) else {
        return primary.await;
    };
    tokio::pin!(primary);
    let (first, second) = tokio::select! {
        biased;
        result = &mut primary => match result {
            Err(e) if network(e) => (Err(e), timed(mirror).await),
            result => return result,
        },
        _ = sleep(Duration::from_millis(500)) => tokio::join!(primary, timed(mirror)),
    };
    match (first, second) {
        (Err(e), _) if !network(e) => Err(e),
        (_, Err(e)) if !network(e) => Err(e),
        (Ok(a), Ok(b)) => {
            compare(&version(&a)?, &a.signature, &version(&b)?, &b.signature)?;
            Ok(a)
        }
        (Ok(a), Err(_)) => Ok(a),
        (Err(error), Ok(b)) => {
            let remote = version(&b)?;
            if known.is_some_and(|v| v > &remote) {
                return Err(error);
            }
            Ok(b)
        }
        (Err(error), Err(_)) => Err(error),
    }
}

pub(super) async fn check_release(app: &AppHandle, known: Option<&str>) -> Result<Option<Update>> {
    let known = known
        .map(Version::parse)
        .transpose()
        .map_err(|_| Failure::Manifest)?;
    let update = select_release(app, &endpoints(app)?, known.as_ref()).await?;
    Ok((version(&update)? > app.package_info().version).then_some(update))
}

pub(super) async fn fetch(app: &AppHandle, job: u64, update: &Update) -> Result<Vec<u8>> {
    let error = match download(app, job, update).await {
        Err(e @ (Failure::Timeout | Failure::Download)) => e,
        result => return result,
    };
    let Some(source) = endpoints(app)?.into_iter().find(|url| {
        url.origin() != update.download_url.origin()
            && !(url.as_str() == GITEE && update.target.ends_with("-appimage"))
    }) else {
        return Err(error);
    };
    let other = probe(app, &source).await?;
    if other.version != update.version || other.target != update.target {
        return Err(Failure::Manifest);
    }
    if other.signature != update.signature {
        return Err(Failure::Signature);
    }
    if other.download_url == update.download_url {
        return Err(error);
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
    fn mirror_only_distributes_five_of_seven_targets() {
        let github = Url::parse(GITHUB).unwrap();
        let gitee = Url::parse(GITEE).unwrap();
        let r2 = Url::parse("https://mirror.example/latest.json").unwrap();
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
            let mirror = gitee.join(primary.path()).unwrap();
            let valid = |src: &Url, url: &Url| validate_asset(src, url, "2.3.4", target).is_ok();
            assert!(valid(&github, &primary));
            assert!(!valid(&github, &mirror));
            assert_eq!(valid(&gitee, &primary), name.ends_with(".AppImage"));
            assert_eq!(valid(&gitee, &mirror), !name.ends_with(".AppImage"));
            assert!(valid(&r2, &r2.join(&path).unwrap()));
            assert!(!valid(&r2, &primary));
        }
    }

    #[test]
    fn reject_untrusted_or_mismatched_assets() {
        let source = Url::parse(GITEE).unwrap();
        let base =
            "https://gitee.com/ip2a/mcpstore/releases/download/v2.3.4/mcpstore_2.3.4_amd64.deb";
        for bad in [
            base.replace("ip2a", "other"),
            base.replace("https", "http"),
            base.replace("gitee", "user@gitee"),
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

    #[test]
    fn mirror_can_lag_but_not_lead_or_change_signatures() {
        let v = Version::new(2, 3, 4);
        assert_eq!(compare(&v, "a", &Version::new(2, 3, 3), "b"), Ok(()));
        assert_eq!(compare(&v, "a", &v, "a"), Ok(()));
        assert_eq!(compare(&v, "a", &v, "b"), Err(Failure::Signature));
        assert_eq!(
            compare(&v, "a", &Version::new(2, 3, 5), "b"),
            Err(Failure::Manifest)
        );
    }
}
