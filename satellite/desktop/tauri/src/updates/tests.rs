use super::*;

fn downloading() -> State {
    let mut state = State::default();
    state.view.phase = Phase::Downloading;
    state.view.release = Some(ReleaseInfo {
        version: "3.0.0".into(),
        notes_en: vec![],
        notes_zh: vec![],
        published_at: None,
        manual_url: String::new(),
        mirror_url: None,
    });
    state.cancel = Some(oneshot::channel().0);
    state.job = 2;
    state
}

#[test]
fn checks_coalesce_and_only_success_can_report_latest() {
    let mut s = State::default();
    assert!(matches!(s.reserve(UpdateAction::Check), Ok(Work::Check)));
    assert!(matches!(s.reserve(UpdateAction::Check), Ok(Work::None)));
    assert_eq!(s.job, 1);
    s.checked(Err(Failure::Timeout));
    assert_eq!(s.view.phase, Phase::Failed);
    assert_eq!(s.view.saved.last_success_ms, None);
    s.reserve(UpdateAction::Check).unwrap();
    s.checked(Ok(None));
    assert_eq!(s.view.phase, Phase::Latest);
    assert!(s.view.saved.last_success_ms.is_some());
    assert!(s.bytes.is_none());
}

#[test]
fn manual_check_and_dismissed_version_never_auto_download() {
    let mut s = downloading();
    s.view.phase = Phase::Available;
    assert!(!s.view.automatic_download(true));
    s.view.saved.preferences.auto_download = true;
    assert!(!s.view.automatic_download(false));
    assert!(s.view.automatic_download(true));
    s.reserve(UpdateAction::Later {
        version: "3.0.0".into(),
    })
    .unwrap();
    assert!(!s.view.automatic_download(true));
    s.view.release.as_mut().unwrap().version = "3.0.1".into();
    assert!(s.view.automatic_download(true));
    assert!(s
        .reserve(UpdateAction::Later {
            version: "3.0.0".into()
        })
        .is_err());
}

#[test]
fn verification_is_not_readiness_and_failure_keeps_no_bytes() {
    let mut s = downloading();
    s.view.verifying = true;
    assert!(s
        .reserve(UpdateAction::Install {
            version: "3.0.0".into()
        })
        .is_err());
    s.downloaded(2, Err(Failure::Signature));
    assert_eq!(s.view.phase, Phase::Failed);
    assert_eq!(s.view.saved.error, Some(Failure::Signature));
    assert!(s.bytes.is_none());
}

#[test]
fn cancellation_and_late_results_cannot_resurrect_a_package() {
    let mut s = downloading();
    s.downloaded(1, Ok(vec![1]));
    assert!(s.bytes.is_none());
    assert!(s.reserve(UpdateAction::Check).is_err());
    s.reserve(UpdateAction::Cancel).unwrap();
    s.downloaded(2, Ok(vec![1]));
    assert_eq!(s.view.phase, Phase::Available);
    assert!(s.bytes.is_none());
}

#[test]
fn successful_download_waits_for_install_and_survives_offline_recheck() {
    let mut s = downloading();
    s.downloaded(2, Ok(vec![42]));
    assert_eq!(s.view.phase, Phase::Ready);
    assert!(s
        .reserve(UpdateAction::Install {
            version: "2.0.0".into()
        })
        .is_err());
    s.reserve(UpdateAction::Check).unwrap();
    s.checked(Err(Failure::Offline));
    assert_eq!(s.view.phase, Phase::Ready);
    assert_eq!(s.bytes.as_deref().unwrap(), &[42]);
    s.checked(Ok(None));
    assert!(s.bytes.is_none());
}

#[test]
fn ipc_does_not_accept_install_material_or_confirmation() {
    for field in ["url", "bytes", "confirmed", "pid", "automatic"] {
        let action = serde_json::json!({"kind":"install", "version":"3.0.0", (field):true});
        assert!(serde_json::from_value::<UpdateAction>(action).is_err());
    }
    let view = serde_json::to_value(UpdateSnapshot::default()).unwrap();
    assert_eq!(view["phase"], "idle");
    assert_eq!(view["preferences"]["autoCheck"], true);
    assert_eq!(view["preferences"]["autoDownload"], false);
    assert!(view.get("lastSuccessMs").is_some());
    assert!(view.get("bytes").is_none());
}

#[tokio::test]
async fn preferences_replace_atomically_without_persisting_installer() {
    let dir = tempfile::tempdir().unwrap();
    let manager = UpdateManager {
        state: Mutex::new(downloading()),
        path: dir.path().join("state.json"),
        writer: Default::default(),
        origin: Default::default(),
    };
    manager.persist().await.unwrap();
    {
        let mut state = manager.state.lock().unwrap();
        state.downloaded(2, Ok(vec![1]));
        state
            .reserve(UpdateAction::Later {
                version: "3.0.0".into(),
            })
            .unwrap();
    }
    manager.persist().await.unwrap();
    let raw: serde_json::Value =
        serde_json::from_slice(&std::fs::read(manager.path).unwrap()).unwrap();
    assert_eq!(raw["dismissedVersion"], "3.0.0");
    for key in ["phase", "bytes", "release"] {
        assert!(raw.get(key).is_none());
    }
}

#[test]
fn only_retry_the_failed_stage_for_the_same_candidate() {
    for error in [Failure::Timeout, Failure::Offline, Failure::Download] {
        let mut s = downloading();
        s.downloaded(2, Err(error));
        assert!(s.view.allows(Retry::Download, "3.0.0"));
        assert!(!s.view.allows(Retry::Download, "2.9.0"));
        assert!(!s.view.allows(Retry::Install, "3.0.0"));
        assert_eq!(serde_json::to_value(&s.view).unwrap()["retry"], "download");
        s.reserve(UpdateAction::Check).unwrap();
        assert_eq!(s.view.retry, None);
    }
    for error in [Failure::Signature, Failure::Manifest] {
        let mut s = downloading();
        s.downloaded(2, Err(error));
        assert_eq!(s.view.retry, None);
        assert!(!s.view.allows(Retry::Download, "3.0.0"));
    }
    let mut s = downloading();
    s.downloaded(2, Ok(vec![42]));
    s.installed(Err(Failure::Backend));
    assert_eq!(s.view.phase, Phase::Failed);
    assert_eq!(serde_json::to_value(&s.view).unwrap()["retry"], "install");
    assert!(s.view.allows(Retry::Install, "3.0.0"));
    assert!(!s.view.allows(Retry::Download, "3.0.0"));
    s.installed(Ok(()));
    assert_eq!(s.view.retry, None);
    assert_eq!(s.view.phase, Phase::Ready);
}
