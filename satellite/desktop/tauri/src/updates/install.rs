use super::{chinese, publish, Failure, Result, UpdateManager};
use crate::{active_child, OwnedChildren};
use mcpstore_cli::daemon::{
    client::{connect_admin, KernelClient},
    protocol,
};
use std::{
    process::Child,
    sync::{Arc, Mutex},
    time::Duration,
};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
use tauri_plugin_updater::Update;
use tokio::time::{sleep, timeout};

async fn daemon() -> Result<(KernelClient, u32, String)> {
    let mut client = connect_admin(None).await.map_err(|_| Failure::Backend)?;
    let status = client.status_host().await.map_err(|_| Failure::Backend)?;
    let pid = status["pid"]
        .as_u64()
        .and_then(|id| u32::try_from(id).ok())
        .ok_or(Failure::Backend)?;
    let version = status["version"].as_str().ok_or(Failure::Backend)?;
    Ok((client, pid, version.to_owned()))
}

async fn panel_version(base: &str) -> Option<String> {
    let reply = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()
        .ok()?
        .get(format!("{base}/api/v1/meta"))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json::<serde_json::Value>()
        .await
        .ok()?;
    reply["data"]["version"].as_str().map(str::to_owned)
}

pub(super) async fn reconcile(app: &AppHandle, panel: &str) {
    let pending = app.state::<UpdateManager>().snapshot().saved.pending_target;
    let (daemon, panel) = tokio::join!(
        timeout(Duration::from_secs(5), daemon()),
        panel_version(panel)
    );
    let daemon = daemon
        .ok()
        .and_then(Result::ok)
        .map(|(_, _, version)| version);
    let snapshot = publish(app, |state| {
        let view = &mut state.view;
        view.daemon_version = daemon;
        view.panel_version = panel;
        let aligned = view.daemon_version.as_ref() == Some(&view.current)
            && view.panel_version.as_ref() == Some(&view.current);
        if view.saved.pending_target != pending || view.phase == super::Phase::Installing {
            return;
        }
        if let Some(target) = &view.saved.pending_target {
            if target != &view.current {
                view.saved.error = Some(Failure::Incomplete);
                view.saved.pending_target = None;
            } else if aligned {
                view.saved.pending_target = None;
                view.saved.error = None;
            } else {
                view.saved.error = Some(Failure::Mismatch);
            }
        } else if !aligned && view.saved.error.is_none() {
            view.saved.error = Some(Failure::Mismatch);
        } else if aligned && view.saved.error == Some(Failure::Mismatch) {
            view.saved.error = None;
        }
    });
    if pending.is_some()
        && matches!(
            snapshot.saved.error,
            Some(Failure::Incomplete | Failure::Mismatch)
        )
    {
        app.dialog().message(if chinese() { "上次更新未完成，或本地后台版本与桌面端不一致。请检查本地服务并重新打开应用。" } else { "The previous update was incomplete or the local backend version differs. Check local services and reopen the application." }).show(|_|{});
    }
    if app.state::<UpdateManager>().persist().await.is_err() {
        publish(app, |s| s.view.saved.error = Some(Failure::Storage));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Plan {
    daemon: Option<u32>,
    panel: u32,
}

fn active(slot: &Mutex<Option<Child>>) -> Result<Option<u32>> {
    active_child(slot).map_err(|_| Failure::Backend)
}

fn require_owner(owner: Option<u32>, reported: u32) -> Result<()> {
    if owner == Some(reported) {
        Ok(())
    } else {
        Err(Failure::Backend)
    }
}

// An installation is requested from the visible panel. A missing handle is
// never a reason to terminate an independently started panel.
async fn inspect(children: &OwnedChildren) -> Result<(Plan, Option<KernelClient>)> {
    let panel = active(&children.panel)?.ok_or(Failure::Backend)?;
    let owned = active(&children.daemon)?;
    #[cfg(unix)]
    let endpoint = protocol::default_socket_path();
    #[cfg(not(unix))]
    let endpoint = protocol::default_endpoint_path();
    if owned.is_none()
        && endpoint.try_exists().is_ok_and(|exists| !exists)
        && protocol::default_pid_path()
            .try_exists()
            .is_ok_and(|exists| !exists)
    {
        return Ok((
            Plan {
                daemon: None,
                panel,
            },
            None,
        ));
    }
    let (client, pid, _) = daemon().await?;
    require_owner(owned, pid)?;
    Ok((
        Plan {
            daemon: owned,
            panel,
        },
        Some(client),
    ))
}

async fn exited(slot: &Mutex<Option<Child>>, seconds: u64) -> Result<()> {
    timeout(Duration::from_secs(seconds), async {
        while active(slot)?.is_some() {
            sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    })
    .await
    .map_err(|_| Failure::Backend)?
}

#[derive(Default)]
struct Stopped {
    daemon: bool,
    panel: bool,
}

async fn stop(children: &OwnedChildren, plan: Plan, stopped: &mut Stopped) -> Result<()> {
    timeout(Duration::from_secs(5), async {
        let (actual, client) = inspect(children).await?;
        if actual != plan {
            return Err(Failure::Backend);
        }
        if let Some(mut client) = client {
            // Do not reconnect after checking PID. The endpoint can change hands.
            stopped.daemon = true;
            client.stop_host().await.map_err(|_| Failure::Backend)?;
        }
        Ok(())
    })
    .await
    .map_err(|_| Failure::Backend)??;
    exited(&children.daemon, 10).await?;
    require_owner(active(&children.panel)?, plan.panel)?;
    children
        .panel
        .lock()
        .unwrap()
        .as_mut()
        .ok_or(Failure::Backend)?
        .kill()
        .map_err(|_| Failure::Backend)?;
    stopped.panel = true;
    exited(&children.panel, 5).await
}

async fn restore(
    app: &AppHandle,
    children: &OwnedChildren,
    stopped: Stopped,
) -> anyhow::Result<()> {
    if stopped.daemon
        && active_child(&children.daemon)?.is_none()
        && !mcpstore_cli::daemon::ensure::is_daemon_ready().await
    {
        crate::start_daemon(app)?;
        mcpstore_cli::daemon::ensure::wait_daemon_ready(Duration::from_secs(30)).await?;
    }
    if stopped.panel && active_child(&children.panel)?.is_none() {
        let panel = crate::ensure_panel_ready(app).await?;
        if let Some(window) = app.get_webview_window("main") {
            let url = crate::desktop_url(app, panel, "/settings?desktopUpdate=1")?;
            window.navigate(url.parse()?)?;
        }
    }
    Ok(())
}

pub(super) async fn run(app: &AppHandle, update: Update, bytes: Arc<Vec<u8>>) -> Result<()> {
    let children = app.state::<OwnedChildren>();
    let plan = {
        let _gate = children.lifecycle.lock().await;
        match timeout(Duration::from_secs(5), inspect(&children)).await {
            Ok(Ok((plan, _))) => plan,
            _ => {
                app.dialog().message(if chinese() { "无法确认后台归属。请在原终端或服务管理器中停止独立运行的本地服务，重新打开桌面应用后再试。" } else { "Cannot verify local service ownership. Stop independently launched local services from their terminal or service manager, then reopen the desktop app and retry." }).show(|_|{});
                return Err(Failure::Backend);
            }
        }
    };
    let version = &update.version;
    let message = if chinese() {
        format!(
            "安装 MCPStore {version} 并重启？请先保存工作。{}",
            if plan.daemon.is_some() {
                "后台服务将重启，MCP 连接和正在执行的调用可能中断。"
            } else {
                "本地面板将重启。"
            }
        )
    } else {
        format!(
            "Install MCPStore {version} and restart? Save your work first. {}",
            if plan.daemon.is_some() {
                "Restarting the local backend may interrupt MCP connections and in-flight calls."
            } else {
                "The local panel will restart."
            }
        )
    };
    let (send, answer) = tokio::sync::oneshot::channel();
    app.dialog()
        .message(message)
        .buttons(MessageDialogButtons::OkCancel)
        .show(move |accepted| {
            let _ = send.send(accepted);
        });
    if !answer.await.unwrap_or(false) {
        return Ok(());
    }
    let _gate = children.lifecycle.lock().await;
    publish(app, |s| {
        s.view.saved.pending_target = Some(update.version.clone())
    });
    app.state::<UpdateManager>().persist().await?;
    let mut stopped = Stopped::default();
    let result = async {
        stop(&children, plan, &mut stopped).await?;
        // Windows may exit inside install. The recovery marker is durable by now.
        tokio::task::spawn_blocking(move || update.install(bytes.as_slice()))
            .await
            .map_err(|_| Failure::Install)?
            .map_err(|_| Failure::Install)?;
        app.restart()
    }
    .await;
    if !matches!(
        timeout(Duration::from_secs(40), restore(app, &children, stopped)).await,
        Ok(Ok(()))
    ) {
        app.dialog()
            .message(if chinese() {
                "更新中止，未能恢复本地服务。请从托盘重新启动服务。"
            } else {
                "Update aborted. Failed to restore local services. Restart them from the tray."
            })
            .show(|_| {});
        return Err(Failure::Backend);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_external_or_replaced_daemon_is_not_owned() {
        assert!(require_owner(None, 7).is_err());
        assert!(require_owner(Some(8), 7).is_err());
        assert!(require_owner(Some(7), 7).is_ok());
    }
}
