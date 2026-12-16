mod install;
mod source;
#[cfg(test)]
mod tests;

use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{menu::MenuItem, AppHandle, Emitter, Manager, WebviewWindow, Wry};
use tauri_plugin_updater::{Error, Update};
use tokio::sync::oneshot;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Idle,
    Checking,
    Latest,
    Available,
    Downloading,
    Ready,
    Installing,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Failure {
    Offline,
    Timeout,
    Manifest,
    Download,
    Signature,
    Busy,
    Backend,
    Install,
    Storage,
    Unsupported,
    Incomplete,
    Mismatch,
}

type Result<T> = std::result::Result<T, Failure>;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Preferences {
    auto_check: bool,
    auto_download: bool,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            auto_check: true,
            auto_download: false,
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    preferences: Preferences,
    dismissed_version: Option<String>,
    last_attempt_ms: Option<u64>,
    last_success_ms: Option<u64>,
    error: Option<Failure>,
    pending_target: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReleaseInfo {
    version: String,
    notes_zh: Vec<String>,
    notes_en: Vec<String>,
    published_at: Option<String>,
    manual_url: String,
    mirror_url: Option<String>,
}

impl ReleaseInfo {
    fn from_update(update: &Update) -> Self {
        let (manual_url, mirror_url) = source::manual_links(update);
        let json = &update.raw_json;
        let notes = |lang: &str| {
            json["notes_i18n"][lang]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str())
                .filter(|s| s.chars().count() <= 140)
                .take(5)
                .map(str::to_owned)
                .collect()
        };
        Self {
            version: update.version.clone(),
            manual_url,
            mirror_url,
            notes_zh: notes("zh"),
            notes_en: notes("en"),
            published_at: json["pub_date"].as_str().map(str::to_owned),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Retry {
    Download,
    Install,
}

#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateSnapshot {
    revision: u64,
    phase: Phase,
    retry: Option<Retry>,
    current: String,
    release: Option<ReleaseInfo>,
    received: u64,
    total: Option<u64>,
    verifying: bool,
    switched_source: bool,
    panel_version: Option<String>,
    daemon_version: Option<String>,
    #[serde(flatten)]
    saved: Saved,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum UpdateAction {
    Check,
    Download { version: String },
    Cancel,
    Later { version: String },
    Install { version: String },
    Preferences { value: Preferences },
}

impl UpdateSnapshot {
    fn busy(&self) -> bool {
        matches!(
            self.phase,
            Phase::Downloading | Phase::Installing | Phase::Checking
        )
    }
    fn matches(&self, version: &str) -> bool {
        self.release.as_ref().is_some_and(|r| r.version == version)
    }
    fn allows(&self, stage: Retry, version: &str) -> bool {
        self.matches(version)
            && match self.phase {
                Phase::Available => stage == Retry::Download,
                Phase::Ready => stage == Retry::Install,
                Phase::Failed => self.retry == Some(stage),
                _ => false,
            }
    }
    fn automatic_download(&self, automatic: bool) -> bool {
        automatic
            && self.phase == Phase::Available
            && self.saved.preferences.auto_check
            && self.saved.preferences.auto_download
            && !self.dismissed()
    }
    fn dismissed(&self) -> bool {
        self.saved
            .dismissed_version
            .as_deref()
            .is_some_and(|v| self.matches(v))
    }
    fn reset_progress(&mut self) {
        self.received = 0;
        self.total = None;
        self.verifying = false;
        self.switched_source = false;
    }
    fn tray_title(&self) -> &'static str {
        let labels = match self.phase {
            Phase::Checking => ("正在检查更新…", "Checking for updates…"),
            Phase::Available if !self.dismissed() => ("发现新版本", "Update available"),
            Phase::Downloading => ("正在下载更新…", "Downloading update…"),
            Phase::Ready if !self.dismissed() => ("更新已就绪", "Update ready"),
            Phase::Installing => ("正在准备安装…", "Preparing installation…"),
            _ if self.saved.error.is_some() => ("查看更新状态", "Review update status"),
            _ => ("应用更新", "App updates"),
        };
        if chinese() {
            labels.0
        } else {
            labels.1
        }
    }
}

pub(crate) fn chinese() -> bool {
    sys_locale::get_locale().is_some_and(|l| l.to_ascii_lowercase().starts_with("zh"))
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Default)]
struct State {
    view: UpdateSnapshot,
    candidate: Option<Update>,
    bytes: Option<Arc<Vec<u8>>>,
    cancel: Option<oneshot::Sender<()>>,
    job: u64,
}

impl State {
    fn reserve(&mut self, action: UpdateAction) -> Result<Work> {
        let view = &mut self.view;
        if matches!(action, UpdateAction::Cancel) {
            let cancel = self.cancel.take().ok_or(Failure::Busy)?;
            let _ = cancel.send(());
            return Ok(Work::None);
        }
        if view.busy()
            && !(matches!(action, UpdateAction::Preferences { .. })
                && view.phase != Phase::Installing)
        {
            return if matches!(action, UpdateAction::Check) && view.phase == Phase::Checking {
                Ok(Work::None)
            } else {
                Err(Failure::Busy)
            };
        }
        let work = match action {
            UpdateAction::Check => {
                view.phase = Phase::Checking;
                view.saved.last_attempt_ms = Some(now());
                Work::Check
            }
            UpdateAction::Download { version } if view.allows(Retry::Download, &version) => {
                let update = self.candidate.clone().ok_or(Failure::Manifest)?;
                let (tx, rx) = oneshot::channel();
                self.cancel = Some(tx);
                view.reset_progress();
                view.phase = Phase::Downloading;
                Work::Download(Box::new(update), rx)
            }
            UpdateAction::Install { version } if view.allows(Retry::Install, &version) => {
                if cfg!(debug_assertions) {
                    return Err(Failure::Unsupported);
                }
                let update = self.candidate.clone().ok_or(Failure::Manifest)?;
                let bytes = self.bytes.clone().ok_or(Failure::Signature)?;
                view.phase = Phase::Installing;
                Work::Install(Box::new(update), bytes)
            }
            UpdateAction::Later { version }
                if matches!(view.phase, Phase::Ready | Phase::Available)
                    && view.matches(&version) =>
            {
                view.saved.dismissed_version = Some(version);
                return Ok(Work::Save);
            }
            UpdateAction::Preferences { mut value } => {
                value.auto_download &= value.auto_check;
                view.saved.preferences = value;
                return Ok(Work::Save);
            }
            _ => return Err(Failure::Busy),
        };
        self.job += 1;
        view.retry = None;
        view.saved.error = None;
        Ok(work)
    }

    fn checked(&mut self, result: Result<Option<Update>>) {
        let view = &mut self.view;
        match result {
            Ok(update) => {
                if let (Some(old), Some(new)) = (&self.candidate, &update) {
                    if Version::parse(&old.version).ok() > Version::parse(&new.version).ok() {
                        return self.checked(Err(Failure::Manifest));
                    }
                    if old.version == new.version && old.signature != new.signature {
                        self.bytes = None;
                        self.candidate = None;
                        view.release = None;
                        return self.checked(Err(Failure::Signature));
                    }
                    if old.version != new.version {
                        self.bytes = None;
                    }
                }
                if update.is_none() {
                    self.bytes = None;
                }
                view.release = update.as_ref().map(ReleaseInfo::from_update);
                self.candidate = update;
                view.saved.last_success_ms = Some(now());
                view.saved.error = None;
                view.phase = if self.bytes.is_some() {
                    Phase::Ready
                } else if view.release.is_some() {
                    Phase::Available
                } else {
                    Phase::Latest
                };
            }
            Err(error) => {
                if !matches!(error, Failure::Offline | Failure::Timeout) {
                    self.bytes = None;
                }
                view.saved.error = Some(error);
                view.phase = if self.bytes.is_some() {
                    Phase::Ready
                } else {
                    Phase::Failed
                };
            }
        }
        if self.bytes.is_none() {
            view.reset_progress();
        }
    }

    fn installed(&mut self, result: Result<()>) {
        // A successful installation exits the process. Ok here means the user declined.
        self.view.saved.pending_target = None;
        self.view.saved.error = result.err();
        self.view.phase = if result.is_ok() {
            Phase::Ready
        } else {
            Phase::Failed
        };
        self.view.retry = match result {
            Err(Failure::Backend | Failure::Install | Failure::Storage) if self.bytes.is_some() => {
                Some(Retry::Install)
            }
            _ => None,
        };
    }

    fn downloaded(&mut self, job: u64, result: Result<Vec<u8>>) {
        if self.job != job || self.view.phase != Phase::Downloading {
            return;
        }
        self.view.verifying = false;
        if self.cancel.take().is_none() {
            self.view.reset_progress();
            self.view.phase = Phase::Available;
            return;
        }
        match result {
            Ok(bytes) => {
                self.view.received = bytes.len() as u64;
                self.bytes = Some(Arc::new(bytes));
                self.view.phase = Phase::Ready;
            }
            Err(error) => {
                if matches!(
                    error,
                    Failure::Download | Failure::Timeout | Failure::Offline
                ) {
                    self.view.retry = Some(Retry::Download);
                }
                self.view.phase = Phase::Failed;
                self.view.saved.error = Some(error);
            }
        }
    }
}

enum Work {
    None,
    Save,
    Check,
    Download(Box<Update>, oneshot::Receiver<()>),
    Install(Box<Update>, Arc<Vec<u8>>),
}

pub(crate) struct UpdateManager {
    state: Mutex<State>,
    path: PathBuf,
    writer: tokio::sync::Mutex<()>,
    pub(crate) origin: Mutex<String>,
}

impl UpdateManager {
    pub(crate) fn new(app: &AppHandle) -> tauri::Result<Self> {
        let path = app.path().app_config_dir()?.join("desktop-update.json");
        let saved = match std::fs::read(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Saved::default(),
            data => data
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_else(|| Saved {
                    preferences: Preferences {
                        auto_check: false,
                        auto_download: false,
                    },
                    error: Some(Failure::Storage),
                    ..Default::default()
                }),
        };
        let view = UpdateSnapshot {
            saved,
            current: app.package_info().version.to_string(),
            ..Default::default()
        };
        Ok(Self {
            path,
            state: Mutex::new(State {
                view,
                ..Default::default()
            }),
            writer: Default::default(),
            origin: Default::default(),
        })
    }
    fn snapshot(&self) -> UpdateSnapshot {
        self.state.lock().unwrap().view.clone()
    }
    pub(crate) fn tray_title(&self) -> &'static str {
        self.snapshot().tray_title()
    }
    pub(crate) fn installing(&self) -> bool {
        self.state.lock().unwrap().view.phase == Phase::Installing
    }
    fn authorize(&self, window: &WebviewWindow) -> Result<()> {
        if window.label() != "main"
            || window
                .url()
                .map_err(|_| Failure::Unsupported)?
                .origin()
                .ascii_serialization()
                != *self.origin.lock().unwrap()
        {
            return Err(Failure::Unsupported);
        }
        Ok(())
    }
    async fn persist(&self) -> Result<()> {
        let _guard = self.writer.lock().await;
        let saved = self.snapshot().saved;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let dir = path.parent().expect("application config directory");
            std::fs::create_dir_all(dir)?;
            let mut file = tempfile::NamedTempFile::new_in(dir)?;
            serde_json::to_writer(&mut file, &saved)?;
            file.as_file().sync_all()?;
            file.persist(path)?;
            Ok(())
        })
        .await
        .map_err(|_| Failure::Storage)?
        .map_err(|_| Failure::Storage)
    }
}

pub(crate) struct UpdateMenu(pub MenuItem<Wry>);

fn publish(app: &AppHandle, change: impl FnOnce(&mut State)) -> UpdateSnapshot {
    let manager = app.state::<UpdateManager>();
    let (view, refresh) = {
        let mut state = manager.state.lock().unwrap();
        let previous = state.view.phase;
        change(&mut state);
        state.view.revision += 1;
        (
            state.view.clone(),
            previous != state.view.phase
                || state.view.phase != Phase::Downloading
                || state.view.received == 0,
        )
    };
    let _ = app.emit_to("main", "desktop-update-changed", &view);
    if refresh {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let title = handle.state::<UpdateManager>().snapshot().tray_title();
            let _ = handle.state::<UpdateMenu>().0.set_text(title);
        });
    }
    view
}

#[tauri::command]
pub(crate) async fn update_snapshot(
    window: WebviewWindow,
    state: tauri::State<'_, UpdateManager>,
) -> Result<UpdateSnapshot> {
    state.authorize(&window)?;
    Ok(state.snapshot())
}

#[tauri::command]
pub(crate) async fn update_action(
    window: WebviewWindow,
    app: AppHandle,
    action: UpdateAction,
) -> Result<UpdateSnapshot> {
    app.state::<UpdateManager>().authorize(&window)?;
    dispatch(&app, action, false)
}

fn dispatch(app: &AppHandle, action: UpdateAction, automatic: bool) -> Result<UpdateSnapshot> {
    let manager = app.state::<UpdateManager>();
    let (job, work) = {
        let mut state = manager.state.lock().unwrap();
        if automatic
            && (!state.view.saved.preferences.auto_check
                || (matches!(action, UpdateAction::Download { .. })
                    && !state.view.automatic_download(true)))
        {
            return Ok(state.view.clone());
        }
        let work = state.reserve(action)?;
        if matches!(work, Work::None) {
            return Ok(state.view.clone());
        }
        (state.job, work)
    };
    let view = publish(app, |_| {});
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let manager = app.state::<UpdateManager>();
        match work {
            Work::Check => {
                let known = manager.snapshot().release;
                let result =
                    source::check_release(&app, known.as_ref().map(|info| info.version.as_str()))
                        .await;
                let snapshot = publish(&app, |s| s.checked(result));
                if snapshot.automatic_download(automatic) {
                    if let Some(info) = snapshot.release {
                        let _ = dispatch(
                            &app,
                            UpdateAction::Download {
                                version: info.version,
                            },
                            true,
                        );
                    }
                }
            }
            Work::Download(update, mut cancel) => {
                let result = tokio::select! {
                    biased;
                    _ = &mut cancel => Err(Failure::Download),
                    result = source::fetch(&app, job, &update) => result,
                };
                publish(&app, |s| s.downloaded(job, result));
            }
            Work::Install(update, bytes) => {
                let result = install::run(&app, *update, bytes).await;
                publish(&app, |s| s.installed(result));
            }
            Work::Save => (),
            Work::None => unreachable!(),
        }
        if manager.persist().await.is_err() {
            publish(&app, |s| s.view.saved.error = Some(Failure::Storage));
        }
    });
    Ok(view)
}

fn updater_error(error: Error) -> Failure {
    match error {
        Error::Minisign(_) | Error::SignatureUtf8(_) | Error::Base64(_) => Failure::Signature,
        Error::Reqwest(e) if e.is_timeout() => Failure::Timeout,
        Error::Reqwest(e) if e.is_connect() || e.is_body() => Failure::Offline,
        // The plugin collapses non-success HTTP responses into ReleaseNotFound.
        // Do not mistake missing release metadata for a transport outage.
        Error::ReleaseNotFound => Failure::Manifest,
        Error::Network(_) => Failure::Download,
        Error::TargetsNotFound(_)
        | Error::TargetNotFound(_)
        | Error::UnsupportedArch
        | Error::UnsupportedOs => Failure::Unsupported,
        _ => Failure::Manifest,
    }
}

async fn download(app: &AppHandle, job: u64, update: &Update) -> Result<Vec<u8>> {
    let mut received = 0;
    let mut last = Instant::now();
    update
        .download(
            |chunk, total| {
                received += chunk as u64;
                if last.elapsed() >= Duration::from_millis(200) || total == Some(received) {
                    last = Instant::now();
                    publish(app, |s| {
                        if s.job == job && s.cancel.is_some() {
                            s.view.received = received;
                            s.view.total = total.filter(|n| *n > 0);
                        }
                    });
                }
            },
            || {
                publish(app, |s| {
                    if s.job == job && s.cancel.is_some() {
                        s.view.verifying = true;
                    }
                });
            },
        )
        .await
        .map_err(|e| match updater_error(e) {
            Failure::Offline => Failure::Download,
            other => other,
        })
}

pub(crate) fn start_scheduler(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        if let Ok(panel) = crate::panel_base() {
            install::reconcile(&app, &panel).await;
        }
        if cfg!(debug_assertions) {
            return;
        }
        tokio::time::sleep(Duration::from_secs(60 + now() % 31)).await;
        let mut failures = 0;
        loop {
            let snapshot = app.state::<UpdateManager>().snapshot();
            if !snapshot.saved.preferences.auto_check || snapshot.busy() {
                tokio::time::sleep(Duration::from_secs(60)).await;
                continue;
            }
            if dispatch(&app, UpdateAction::Check, true).is_err() {
                continue;
            }
            while app.state::<UpdateManager>().snapshot().phase == Phase::Checking {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            let saved = app.state::<UpdateManager>().snapshot().saved;
            let delay = if saved.last_success_ms < saved.last_attempt_ms {
                failures += 1;
                match failures {
                    1 => 900,
                    2 => 3600,
                    _ => 21600,
                }
            } else {
                failures = 0;
                43200
            };
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    });
}
