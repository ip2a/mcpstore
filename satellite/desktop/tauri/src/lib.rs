mod updates;

use anyhow::{anyhow, Result};
use reqwest::Client;
use std::collections::HashSet;
use std::ffi::OsString;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tauri::Emitter;
use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::TrayIconBuilder,
    AppHandle, LogicalSize, Manager, PhysicalSize, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    WindowEvent,
};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_window_state::{AppHandleExt, StateFlags};
use updates::UpdateManager;

// Mirrors `web/src/App.tsx` shell: max-w-[1200px] + px-3 (12*2).
const WEB_CONTENT_MAX_WIDTH: f64 = 1200.0;
const WEB_CONTENT_HORIZONTAL_PADDING: f64 = 24.0;

/// Minimum width as a fraction of the 1200px content boundary (below the boundary is OK).
/// Effective min window width ≈ 1200 * ratio + 24. Tune while checking list/header layout.
const MIN_CONTENT_WIDTH_RATIO: f64 = 0.70;

/// Hard floor so ultra-narrow monitors still stay usable.
const ABSOLUTE_MIN_INNER_WIDTH: f64 = 720.0;

/// Height can shrink more aggressively than width; list pages scroll internally.
const DESIGN_MIN_INNER_HEIGHT: f64 = 480.0;

/// Default size targets Services 3×3 card grid with equal L/R insets.
/// Sidebar 160 + shell 24 + list px-4 32 + pr-1 4 + 3×254.7 + 2×16 gap
/// ≈ 1016; content area right of the sidebar stays 856px, matching the
/// pre-resize design (was 1048 with a 192px sidebar).
/// height ≈ chrome + 3×152 card rows (no 4th row peek).
const DEFAULT_INNER_WIDTH: f64 = 1016.0;
const DEFAULT_INNER_HEIGHT: f64 = 720.0;

/// Loopback hosts that must bypass HTTP(S)_PROXY. The desktop shell and its
/// sidecar talk to the local panel/daemon over 127.0.0.1; a user-wide proxy
/// (Clash/Surge/etc.) that also captures loopback makes health checks and the
/// WebView look "blank" even though the panel is fine. External hosts (GitHub,
/// plugin marketplaces, remote MCP) stay on the user's proxy.
const LOOPBACK_NO_PROXY_HOSTS: &[&str] = &["127.0.0.1", "localhost", "::1"];

/// Guard against infinite recursion: `sanitize_restored_window` calls
/// `set_size`/`center` which fire `Resized`/`Moved` events that would
/// re-enter the sanitizer.
static SANITIZING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct MinInnerSize {
    width: f64,
    height: f64,
}

#[derive(Clone, Copy)]
struct WindowState {
    width: u32,
    height: u32,
}

/// The desktop loads the standalone web panel process (`mcpstore web`), which
/// owns the /api face and the static frontend. The daemon is only attached or
/// started first because the panel forwards every resource request to it.
fn panel_url(app: &AppHandle) -> Result<String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(ensure_backend_ready(app))
}

/// Daemon + panel readiness without needing a window (tray "Start services").
fn ensure_services_started(app: &AppHandle) {
    // Menu events run on the main thread; never block it on 30s waits.
    let app = app.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let result = match runtime {
            Ok(runtime) => runtime.block_on(ensure_backend_ready(&app)),
            Err(error) => Err(anyhow!("failed to build async runtime: {error}")),
        };
        if let Err(error) = result {
            eprintln!("tray: failed to start services: {error}");
        }
    });
}

async fn ensure_backend_ready(app: &AppHandle) -> Result<String> {
    let children = app.state::<OwnedChildren>();
    let _gate = children.lifecycle.lock().await;
    if app.state::<UpdateManager>().installing() {
        return Err(anyhow!("installation in progress"));
    }
    if !mcpstore_cli::daemon::ensure::is_daemon_ready().await {
        start_daemon(app)?;
        mcpstore_cli::daemon::ensure::wait_daemon_ready(Duration::from_secs(30)).await?;
    }

    ensure_panel_ready(app).await
}

fn configured_panel_port() -> Result<u16> {
    // Same precedence as the panel itself: config.toml [web], default port.
    // run_debug.sh overrides the port via MCPSTORE_PANEL_PORT when it starts
    // the panel itself (desktop dev mode), so honor it here too.
    let web = mcpstore_cli::ConfigManager::new()
        .load_app_config_or_default()
        .map_err(|error| anyhow!("failed to load config.toml: {error}"))?
        .web;
    let port = std::env::var("MCPSTORE_PANEL_PORT")
        .ok()
        .and_then(|raw| raw.trim().parse::<u16>().ok())
        .unwrap_or(web.port);
    Ok(port)
}

// The Vite entry document names the hashed JS and CSS that will actually run.
// A healthy API (or even a matching daemon version) cannot identify those files.
async fn panel_matches(client: &Client, url: &str) -> bool {
    if !client
        .get(format!("{url}/api/health"))
        .send()
        .await
        .is_ok_and(|response| response.status().is_success())
    {
        return false;
    }
    if cfg!(debug_assertions)
        && !cfg!(test)
        && (std::env::var_os("MCPSTORE_PANEL_PORT").is_some()
            || std::env::var_os("MCPSTORE_TAURI_DEV_URL").is_some())
    {
        return true;
    }
    let Ok(response) = client.get(format!("{url}/")).send().await else {
        return false;
    };
    let Some((expected, _)) = mcpstore_cli::commands::web_assets::find("index.html") else {
        return false;
    };
    response.status().is_success()
        && response
            .bytes()
            .await
            .is_ok_and(|body| body.as_ref() == expected)
}

async fn ensure_panel_ready(app: &AppHandle) -> Result<String> {
    let children = app.state::<OwnedChildren>();
    let client = Client::builder()
        .timeout(Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?;
    let configured = configured_panel_port()?;
    // Reuse the same origin after lightweight mode or a failed installation.
    let mut port = children.panel_port.lock().unwrap().unwrap_or(configured);
    let mut url = format!("http://127.0.0.1:{port}");
    if panel_matches(&client, &url).await {
        return Ok(url);
    }

    // Leave an independently running panel alone. Only the desktop sidecar
    // moves to a free loopback port, and subsequent window opens reuse it.
    if active_child(&children.panel)?.is_none() {
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
            port = std::net::TcpListener::bind(("127.0.0.1", 0))?
                .local_addr()?
                .port();
            url = format!("http://127.0.0.1:{port}");
        }
        let child = spawn_sidecar(
            app,
            "web",
            "desktop-panel.out",
            Some((port, port != configured)),
        )?;
        *children.panel.lock().unwrap() = Some(child);
        *children.panel_port.lock().unwrap() = Some(port);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if active_child(&children.panel)?.is_none() {
            return Err(anyhow!("desktop panel exited before becoming ready"));
        }
        if panel_matches(&client, &url).await {
            return Ok(url);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow!("matching web panel did not become ready"));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn sidecar_binary() -> Result<std::path::PathBuf> {
    // tauri-build copies the externalBin sidecar (built as
    // binaries/mcpstore-<target-triple>) next to the compiled app binary with
    // the triple stripped: target/debug/mcpstore in dev, Contents/MacOS/mcpstore
    // in a packaged .app. It does NOT live under resource_dir().
    std::env::current_exe()?
        .parent()
        .map(|dir| {
            dir.join(if cfg!(windows) {
                "mcpstore.exe"
            } else {
                "mcpstore"
            })
        })
        .filter(|path| path.is_file())
        .ok_or_else(|| anyhow!("packaged mcpstore daemon binary is missing"))
}

fn spawn_sidecar(
    _app: &AppHandle,
    arg: &'static str,
    log_name: &str,
    panel: Option<(u16, bool)>,
) -> Result<Child> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("home directory is unavailable"))?;
    let log_path = home.join(".mcpstore").join("logs").join(log_name);
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    let mut command = Command::new(sidecar_binary()?);
    command.arg(arg);
    if let Some((port, fallback)) = panel {
        if fallback {
            command.args(["--host", "127.0.0.1"]);
        }
        command.arg("--port").arg(port.to_string());
        if !cfg!(debug_assertions) {
            command.env_remove("MCPSTORE_WEB_ASSETS_DIR");
        }
    }
    // Re-assert on the child even though the parent already primed env: some
    // launch paths (Finder vs terminal) inherit different proxy settings.
    apply_loopback_no_proxy_to_command(&mut command);
    // The sidecars are console-subsystem binaries; without CREATE_NO_WINDOW
    // each spawn opens a visible terminal window on Windows.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    Ok(command
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()?)
}

fn start_daemon(app: &AppHandle) -> Result<()> {
    // Plugins are not bundled with the app; the daemon bootstraps them from
    // the market on start. No special cwd needed.
    let children = app.state::<OwnedChildren>();
    if active_child(&children.daemon)?.is_none() {
        let child = spawn_sidecar(app, "start", "desktop-daemon.out", None)?;
        *children.daemon.lock().unwrap() = Some(child);
    }
    Ok(())
}

#[derive(Default)]
struct OwnedChildren {
    lifecycle: tokio::sync::Mutex<()>,
    daemon: Mutex<Option<Child>>,
    panel: Mutex<Option<Child>>,
    panel_port: Mutex<Option<u16>>,
}

// A successful spawn is not proof of ownership: a competing start can win.
fn active_child(slot: &Mutex<Option<Child>>) -> std::io::Result<Option<u32>> {
    let mut guard = slot.lock().unwrap();
    if let Some(child) = guard.as_mut() {
        if child.try_wait()?.is_none() {
            return Ok(Some(child.id()));
        }
        *guard = None;
    }
    Ok(None)
}

/// Lightweight mode: no UI at all. The main window is destroyed and the panel
/// process we own is stopped; the daemon keeps running. The only way back is
/// through the tray (exit lightweight, or Settings which exits it implicitly).
#[derive(Default)]
struct LightweightMode(Mutex<bool>);

fn lightweight_active(app: &AppHandle) -> bool {
    *app.state::<LightweightMode>()
        .0
        .lock()
        .expect("lightweight lock")
}

fn compute_min_inner_size(window: &WebviewWindow) -> MinInnerSize {
    let boundary_width =
        WEB_CONTENT_MAX_WIDTH * MIN_CONTENT_WIDTH_RATIO + WEB_CONTENT_HORIZONTAL_PADDING;
    let mut min_width = boundary_width.max(ABSOLUTE_MIN_INNER_WIDTH);

    if let Ok(Some(monitor)) = window.current_monitor() {
        let scale_factor = monitor.scale_factor();
        if scale_factor > 0.0 {
            let area_width = (monitor.work_area().size.width as f64) / scale_factor;
            // Do not require a min wider than the usable desktop area.
            min_width = min_width.min(area_width * 0.94);
        }
    }

    MinInnerSize {
        width: min_width,
        height: DESIGN_MIN_INNER_HEIGHT,
    }
}

fn compute_max_inner_size(window: &WebviewWindow) -> Option<LogicalSize<f64>> {
    // Max size should not exceed the current monitor's work area.
    if let Ok(Some(monitor)) = window.current_monitor() {
        let scale_factor = monitor.scale_factor();
        if scale_factor > 0.0 {
            let area = monitor.work_area().size;
            let max_width = (area.width as f64) / scale_factor;
            let max_height = (area.height as f64) / scale_factor;
            return Some(LogicalSize::new(max_width, max_height));
        }
    }
    None
}

fn apply_min_inner_size(window: &WebviewWindow) {
    let min_size = compute_min_inner_size(window);
    let _ = window.set_min_size(Some(LogicalSize::new(min_size.width, min_size.height)));
}

fn apply_max_inner_size(window: &WebviewWindow) {
    if let Some(max_size) = compute_max_inner_size(window) {
        let _ = window.set_max_size(Some(max_size));
    }
}

/// A restored window state is considered **abnormal** when any of these
/// conditions hold:
///
/// 1. **Size exceeds any visible monitor** – e.g. the user had a 5 K
///    external display, maximised / stretched the window to 5416 × 2160,
///    then unplugged it. The saved state is perfectly valid on that display
///    but absurd on a laptop screen.
/// 2. **Window is fully off-screen** – neither the window origin nor its
///    centre falls inside any monitor's work area (all monitors were
///    disconnected, or the OS moved the window far away).
/// 3. **Less than 50 % of the window's horizontal or vertical span is
///    visible** – the user dragged the window so far that most content is
///    hidden and unreachable.
///
/// When any condition is true the function resets size to
/// [`DEFAULT_INNER_WIDTH`] × [`DEFAULT_INNER_HEIGHT`] and centres the
/// window, then persists the corrected state.
fn sanitize_restored_window(window: &WebviewWindow) {
    // Prevent re-entrance: our own set_size/center fires Resized/Moved
    // which would call us again.
    if SANITIZING.swap(true, Ordering::AcqRel) {
        return;
    }

    let monitors = match window.available_monitors() {
        Ok(m) if !m.is_empty() => m,
        _ => {
            SANITIZING.store(false, Ordering::Release);
            return; // no monitors — can't judge, leave as-is
        }
    };

    let scale = monitors
        .iter()
        .map(|m| m.scale_factor())
        .find(|&s| s > 0.0)
        .unwrap_or(1.0);

    let (outer_size, outer_pos) = match (window.outer_size(), window.outer_position()) {
        (Ok(s), Ok(p)) => (s, p),
        _ => {
            SANITIZING.store(false, Ordering::Release);
            return;
        }
    };

    // --- anomaly 1: size exceeds every monitor --------------------------
    let size_too_large = monitors.iter().all(|m| {
        let area = m.size();
        outer_size.width > area.width || outer_size.height > area.height
    });

    // --- anomaly 2 / 3: position check ----------------------------------
    let (position_offscreen, position_mostly_hidden) = {
        let right = outer_pos.x + outer_size.width as i32;
        let bottom = outer_pos.y + outer_size.height as i32;

        let fully_off = !monitors.iter().any(|m| {
            let a = m.position();
            let a_right = a.x + m.size().width as i32;
            let a_bottom = a.y + m.size().height as i32;
            // Overlap on both axes (strict inequality – touching edge
            // doesn't count as visible).
            outer_pos.x < a_right && right > a.x && outer_pos.y < a_bottom && bottom > a.y
        });

        let visible_width: i32 = monitors
            .iter()
            .map(|m| {
                let a = m.position();
                let a_right = a.x + m.size().width as i32;
                let overlap_left = outer_pos.x.max(a.x);
                let overlap_right = right.min(a_right);
                (overlap_right - overlap_left).max(0)
            })
            .sum();

        let visible_height: i32 = monitors
            .iter()
            .map(|m| {
                let a = m.position();
                let a_bottom = a.y + m.size().height as i32;
                let overlap_top = outer_pos.y.max(a.y);
                let overlap_bottom = bottom.min(a_bottom);
                (overlap_bottom - overlap_top).max(0)
            })
            .sum();

        let mostly_hidden = !fully_off
            && (visible_width * 2 < outer_size.width as i32
                || visible_height * 2 < outer_size.height as i32);

        (fully_off, mostly_hidden)
    };

    if !size_too_large && !position_offscreen && !position_mostly_hidden {
        SANITIZING.store(false, Ordering::Release);
        return; // state looks healthy
    }

    eprintln!(
        "[window-state] restored window is abnormal \
         (size_too_large={size_too_large}, offscreen={position_offscreen}, \
         mostly_hidden={position_mostly_hidden}) \
         — {}x{} at ({},{}) — resetting to defaults",
        outer_size.width, outer_size.height, outer_pos.x, outer_pos.y,
    );

    // Reset to design defaults and centre.
    let _ = window.set_size(PhysicalSize::new(
        (DEFAULT_INNER_WIDTH * scale) as u32,
        (DEFAULT_INNER_HEIGHT * scale) as u32,
    ));
    let _ = window.center();

    // Persist the corrected state so the bad values don't survive.
    let _ = window.app_handle().save_window_state(StateFlags::all());

    SANITIZING.store(false, Ordering::Release);
}

fn prime_desktop_environment() {
    ensure_loopback_no_proxy();

    #[cfg(not(target_os = "windows"))]
    {
        if let Some(shell_path) = read_login_shell_path() {
            let current = std::env::var_os("PATH");
            if let Some(merged) = merge_path_values(&shell_path, current) {
                std::env::set_var("PATH", merged);
            }
        }
    }
}

/// Merge loopback bypass hosts into NO_PROXY / no_proxy without wiping the
/// caller's existing exceptions (corp domains, etc.).
fn merge_no_proxy_value(existing: Option<&str>) -> String {
    let mut merged = Vec::new();
    let mut seen = HashSet::new();

    for host in LOOPBACK_NO_PROXY_HOSTS.iter().copied().chain(
        existing
            .into_iter()
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .filter(|part| !part.is_empty()),
    ) {
        let key = host.to_ascii_lowercase();
        if seen.insert(key) {
            merged.push(host.to_string());
        }
    }

    merged.join(",")
}

fn ensure_loopback_no_proxy() {
    for key in ["NO_PROXY", "no_proxy"] {
        let current = std::env::var(key).ok();
        let merged = merge_no_proxy_value(current.as_deref());
        std::env::set_var(key, merged);
    }
}

fn apply_loopback_no_proxy_to_command(command: &mut Command) {
    for key in ["NO_PROXY", "no_proxy"] {
        let current = std::env::var(key).ok();
        command.env(key, merge_no_proxy_value(current.as_deref()));
    }
}

#[cfg(not(target_os = "windows"))]
fn read_login_shell_path() -> Option<String> {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "/bin/sh".to_string());
    let mut candidates = vec![
        shell,
        "/bin/zsh".to_string(),
        "/bin/bash".to_string(),
        "/bin/sh".to_string(),
    ];
    candidates.dedup();

    for program in candidates {
        let Ok(output) = Command::new(&program)
            .args(["-lc", "printf %s \"$PATH\""])
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !value.is_empty() {
            return Some(value);
        }
    }

    None
}

fn merge_path_values(preferred: &str, current: Option<OsString>) -> Option<OsString> {
    let mut merged = Vec::new();
    let mut seen = HashSet::new();

    for value in [Some(OsString::from(preferred)), current]
        .into_iter()
        .flatten()
    {
        for path in std::env::split_paths(&value) {
            if path.as_os_str().is_empty() {
                continue;
            }
            if seen.insert(path.clone()) {
                merged.push(path);
            }
        }
    }

    std::env::join_paths(merged).ok()
}

/// Resize the main window to the design default and persist via window-state.
#[tauri::command]
fn reset_default_window_size(app: AppHandle) -> std::result::Result<(), String> {
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "main window is unavailable".to_string())?;

    if window.is_fullscreen().map_err(|error| error.to_string())? {
        window
            .set_fullscreen(false)
            .map_err(|error| error.to_string())?;
    }
    if window.is_maximized().map_err(|error| error.to_string())? {
        window.unmaximize().map_err(|error| error.to_string())?;
    }

    window
        .set_size(LogicalSize::new(DEFAULT_INNER_WIDTH, DEFAULT_INNER_HEIGHT))
        .map_err(|error| error.to_string())?;
    window.center().map_err(|error| error.to_string())?;
    apply_min_inner_size(&window);
    apply_max_inner_size(&window);

    app.save_window_state(StateFlags::all())
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// The window normally loads the panel. During frontend dev (run_debug.sh menu
/// 2), MCPSTORE_TAURI_DEV_URL points the window at the Vite dev server so UI
/// edits hot-reload inside the app; the panel still runs behind it because Vite
/// proxies /api to the panel.
fn window_url(app: &AppHandle, path: &str) -> Result<String> {
    desktop_url(app, panel_url(app)?, path)
}

fn desktop_url(app: &AppHandle, panel: String, path: &str) -> Result<String> {
    let base = match std::env::var("MCPSTORE_TAURI_DEV_URL") {
        Ok(dev) if cfg!(debug_assertions) && !dev.trim().is_empty() => {
            dev.trim().trim_end_matches('/').to_string()
        }
        _ => panel,
    };
    let origin = tauri::Url::parse(&base)?.origin().ascii_serialization();
    *app.state::<UpdateManager>().origin.lock().unwrap() = origin;
    let mut url = tauri::Url::parse(&format!("{base}{path}"))?;
    url.query_pairs_mut()
        .append_pair("desktopVersion", env!("CARGO_PKG_VERSION"));
    Ok(url.to_string())
}

fn build_main_window(app: &AppHandle, url: String) -> Result<WebviewWindow> {
    let initial_state = WindowState {
        width: DEFAULT_INNER_WIDTH as u32,
        height: DEFAULT_INNER_HEIGHT as u32,
    };
    let mut builder = WebviewWindowBuilder::new(
        app,
        "main",
        WebviewUrl::External(url.parse().expect("desktop URL is valid")),
    )
    .title("mcpstore");
    #[cfg(target_os = "macos")]
    {
        builder = builder.hidden_title(true);
    }
    // Windows/Linux taskbar (and the window chrome icon) use this handle.
    // Config `app.windows` is empty — we create the window at runtime — so
    // Tauri does not auto-apply bundle.icon; without this, Windows shows the
    // generic executable glyph on the taskbar even though tray/exe icons exist.
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone())?;
    }
    let window = builder
        .inner_size(initial_state.width as f64, initial_state.height as f64)
        .min_inner_size(ABSOLUTE_MIN_INNER_WIDTH, DESIGN_MIN_INNER_HEIGHT)
        .zoom_hotkeys_enabled(false)
        .center()
        .build()?;

    // NOTE: The window-state plugin restores saved size/position in its
    // on_window_ready hook, which fires *after* build() returns.  A
    // synchronous sanitize call here would always see the builder's initial
    // (healthy) size and be a no-op.  Instead we let the Resized / Moved /
    // ScaleFactorChanged event handlers below do the checking — the plugin's
    // set_size / set_position fire those events, and sanitize_restored_window
    // is guarded by an atomic flag to prevent recursion.

    apply_min_inner_size(&window);
    apply_max_inner_size(&window);

    let event_window = window.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::Moved(_) => {
            apply_min_inner_size(&event_window);
            apply_max_inner_size(&event_window);
            // Re-sanitize when window moves to a different monitor.
            sanitize_restored_window(&event_window);
        }
        WindowEvent::Resized(_) => {
            apply_min_inner_size(&event_window);
            apply_max_inner_size(&event_window);
            // The window-state plugin calls set_size during on_window_ready
            // which fires this event — sanitize the restored state here.
            sanitize_restored_window(&event_window);
        }
        WindowEvent::ScaleFactorChanged { .. } => {
            apply_min_inner_size(&event_window);
            apply_max_inner_size(&event_window);
            // Scale factor change often means monitor change (HiDPI switch).
            sanitize_restored_window(&event_window);
        }
        // Closing the window keeps the app alive in the tray; reopen from there.
        // In lightweight mode the window must really go away, so allow close.
        WindowEvent::CloseRequested { api, .. } => {
            if lightweight_active(event_window.app_handle()) {
                return;
            }
            api.prevent_close();
            let _ = event_window.hide();
        }
        _ => {}
    });

    Ok(window)
}

/// Bring the UI up at `path`, deferring to a background thread: resolving the
/// URL may wait seconds (daemon/panel ensure, e.g. after lightweight mode
/// stopped the panel) and must never run on the main thread. Window creation
/// itself is handed back to the main event loop.
fn spawn_open_main_window(app: &AppHandle, path: &'static str) {
    let app = app.clone();
    std::thread::spawn(move || {
        let url = match window_url(&app, path) {
            Ok(url) => url,
            Err(error) => {
                eprintln!("tray: failed to resolve panel URL: {error}");
                return;
            }
        };
        let _ = app.run_on_main_thread({
            let app = app.clone();
            move || {
                match app.get_webview_window("main") {
                    Some(window) => {
                        // Plain "open" preserves the view the user was on;
                        // explicit targets (Settings) navigate there.
                        if path != "/" {
                            if let Ok(parsed) = url.parse() {
                                let _ = window.navigate(parsed);
                            }
                        }
                        let _ = window.show();
                        let _ = window.set_focus();
                    }
                    None => {
                        let _ = build_main_window(&app, url);
                    }
                }
            }
        });
    });
}

fn show_main_window(app: &AppHandle) {
    spawn_open_main_window(app, "/");
}

/// Open (or refocus) the window on the panel's Settings view. Exits
/// lightweight mode first — the caller is responsible for that contract.
fn open_settings(app: &AppHandle) {
    spawn_open_main_window(app, "/settings");
}

/// Kill only the panel process we spawned, if any.
fn kill_owned_panel(app: &AppHandle) {
    let children = app.state::<OwnedChildren>();
    let mut guard = children.panel.lock().unwrap();
    if let Some(child) = guard.as_mut() {
        if child.kill().is_ok() {
            let mut child = guard.take().unwrap();
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

fn stop_services(app: &AppHandle) {
    std::thread::spawn({
        let app = app.clone();
        move || {
            let children = app.state::<OwnedChildren>();
            let _gate = children.lifecycle.blocking_lock();
            if app.state::<UpdateManager>().installing() {
                return;
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| anyhow!("failed to build async runtime: {error}"));
            let daemon_result = runtime.and_then(|runtime| {
                runtime
                    .block_on(mcpstore_cli::daemon::client::stop_daemon())
                    .map(|_| ())
                    .map_err(|error| anyhow!("daemon stop request failed: {error}"))
            });
            if let Err(error) = daemon_result {
                eprintln!("tray: daemon stop failed (already stopped?): {error}");
            }
            kill_owned_panel(&app);
        }
    });
}

/// Tray labels follow the web i18n rule (web/src/lib/i18n-core.ts):
/// zh system locale → Chinese, otherwise English. Menu IDs stay English keys.
struct TrayLabels {
    open: &'static str,
    /// Label shown (disabled) on "open" while lightweight mode is active.
    open_blocked: &'static str,
    settings: &'static str,
    lightweight: &'static str,
    lightweight_tooltip: &'static str,
    /// Submenu grouping the backend control items (▸ chevron is native).
    gateway: &'static str,
    start: &'static str,
    stop: &'static str,
    quit: &'static str,
}

fn tray_labels() -> TrayLabels {
    let zh = sys_locale::get_locale()
        .map(|locale| locale.to_ascii_lowercase().starts_with("zh"))
        .unwrap_or(false);
    if zh {
        TrayLabels {
            open: "打开 mcpstore",
            open_blocked: "退出轻量模式后可打开界面",
            settings: "设置",
            lightweight: "轻量模式",
            lightweight_tooltip: "mcpstore（轻量模式）",
            gateway: "网关",
            start: "启动服务",
            stop: "停止服务",
            quit: "退出",
        }
    } else {
        TrayLabels {
            open: "Open mcpstore",
            open_blocked: "Exit lightweight mode to open the UI",
            settings: "Settings",
            lightweight: "Lightweight mode",
            lightweight_tooltip: "mcpstore (lightweight)",
            gateway: "Gateway",
            start: "Start services",
            stop: "Stop services",
            quit: "Quit",
        }
    }
}

/// Apply the lightweight-mode state: flag, menu affordances, and the actual
/// window/panel lifecycle. Menu item mutation happens on the main thread only
/// (menu event context). Entering destroys the window and stops our panel;
/// exiting brings the UI back. Light weight still keeps the daemon running.
fn set_lightweight(
    app: &AppHandle,
    enabled: bool,
    open_item: &MenuItem<tauri::Wry>,
    light_item: &CheckMenuItem<tauri::Wry>,
) {
    *app.state::<LightweightMode>()
        .0
        .lock()
        .expect("lightweight lock") = enabled;
    let labels = tray_labels();
    let _ = open_item.set_enabled(!enabled);
    let _ = open_item.set_text(if enabled {
        labels.open_blocked
    } else {
        labels.open
    });
    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_tooltip(Some(if enabled {
            labels.lightweight_tooltip
        } else {
            "mcpstore"
        }));
    }

    if enabled {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.destroy();
        }
        kill_owned_panel(app);
    } else {
        let _ = light_item.set_checked(false);
        // UI restore is the caller's job (show_main_window / open_settings),
        // which also handles the daemon/panel warm-up off the main thread.
    }
}

fn build_tray(app: &AppHandle) -> Result<()> {
    let labels = tray_labels();
    let open = MenuItem::with_id(app, "tray-open", labels.open, true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "tray-settings", labels.settings, true, None::<&str>)?;
    let update = MenuItem::with_id(
        app,
        "tray-update",
        app.state::<UpdateManager>().tray_title(),
        true,
        None::<&str>,
    )?;
    app.manage(updates::UpdateMenu(update.clone()));
    let lightweight = CheckMenuItem::with_id(
        app,
        "tray-lightweight",
        labels.lightweight,
        false,
        true,
        None::<&str>,
    )?;
    let start = MenuItem::with_id(app, "tray-start", labels.start, true, None::<&str>)?;
    let stop = MenuItem::with_id(app, "tray-stop", labels.stop, true, None::<&str>)?;
    let gateway = Submenu::with_items(app, labels.gateway, true, &[&start, &stop])?;
    let quit = MenuItem::with_id(app, "tray-quit", labels.quit, true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &open,
            &settings,
            &update,
            &PredefinedMenuItem::separator(app)?,
            &lightweight,
            &PredefinedMenuItem::separator(app)?,
            &gateway,
            &PredefinedMenuItem::separator(app)?,
            &quit,
        ],
    )?;

    let tray = TrayIconBuilder::with_id("main")
        .tooltip("mcpstore")
        .menu(&menu)
        // Baseline mark (satellite/web/src/assets/mark.svg) rendered on a
        // transparent canvas — not the boxed app icon. Template mode lets the
        // menu bar recolor it for light/dark appearance.
        .icon(tauri::include_image!("icons/tray.png"))
        .icon_as_template(true)
        .on_menu_event(move |app, event| {
            if app.state::<UpdateManager>().installing() {
                let _ = lightweight.set_checked(lightweight_active(app));
                return;
            }
            match event.id().as_ref() {
                // While lightweight mode is active the item is disabled and its
                // label explains why; this guard is just defense in depth.
                "tray-open" => {
                    if !lightweight_active(app) {
                        show_main_window(app);
                    }
                }
                // Settings implicitly exits lightweight mode (user contract).
                "tray-settings" => {
                    set_lightweight(app, false, &open, &lightweight);
                    open_settings(app);
                }
                "tray-update" => {
                    set_lightweight(app, false, &open, &lightweight);
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.show();
                        let _ = window.set_focus();
                        let _ = window.emit("desktop-update-open", ());
                    } else {
                        spawn_open_main_window(app, "/settings?desktopUpdate=1");
                    }
                }
                "tray-lightweight" => {
                    let children = app.state::<OwnedChildren>();
                    let Ok(_gate) = children.lifecycle.try_lock() else {
                        let _ = lightweight.set_checked(lightweight_active(app));
                        return;
                    };
                    let enabled = lightweight.is_checked().unwrap_or(false);
                    set_lightweight(app, enabled, &open, &lightweight);
                    if !enabled {
                        show_main_window(app);
                    }
                }
                "tray-start" => ensure_services_started(app),
                "tray-stop" => stop_services(app),
                "tray-quit" => app.exit(0),
                _ => {}
            }
        });
    tray.build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // Persists size/position/maximized/fullscreen per window label and
        // restores on next launch — the cross-platform standard from
        // docs/调研文档-成熟保存窗口大小方案v1.md. Registered before setup so the
        // state applies to the window created below.
        .plugin(tauri_plugin_window_state::Builder::default().build())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![reset_default_window_size, updates::update_snapshot, updates::update_action])
        .setup(|app| {
            prime_desktop_environment();
            if let Some(home) = dirs::home_dir() {
                let _ = std::env::set_current_dir(home);
            }

            app.manage(OwnedChildren::default());
            app.manage(UpdateManager::new(app.handle())?);
            app.manage(LightweightMode::default());
            build_tray(app.handle())?;
            // Cold start: blocking here while daemon/panel warm up is expected.
            if let Err(error) = window_url(app.handle(), "/").and_then(|url| build_main_window(app.handle(), url)) {
                    eprintln!("desktop startup: {error}");
                    app.dialog().message(if updates::chinese() {
                        "无法打开本地面板，请从托盘重试或查看桌面日志。"
                    } else {
                        "MCPStore could not open the local panel. Retry from the tray or check desktop logs."
                    }).show(|_| {});
            }
            updates::start_scheduler(app.handle().clone());

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building mcpstore tauri app")
        .run(|app, event| {
            if let tauri::RunEvent::ExitRequested { code: None, api, .. } = event {
                if lightweight_active(app) || app.state::<UpdateManager>().installing() {
                    api.prevent_exit();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::merge_no_proxy_value;

    #[tokio::test]
    async fn healthy_old_panel_must_not_supply_the_desktop_ui() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for body in [
                r#"{"status":"ok"}"#,
                "<script src='/assets/old.js'></script>",
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                let mut buffer = [0; 2048];
                socket.read(&mut buffer).unwrap();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert!(!super::panel_matches(&client, &url).await);
        server.join().unwrap();
    }

    #[test]
    fn merge_no_proxy_adds_loopback_hosts() {
        assert_eq!(merge_no_proxy_value(None), "127.0.0.1,localhost,::1");
    }

    #[test]
    fn merge_no_proxy_preserves_existing_entries() {
        assert_eq!(
            merge_no_proxy_value(Some("*.corp.example, localhost, github.com")),
            "127.0.0.1,localhost,::1,*.corp.example,github.com"
        );
    }
}
