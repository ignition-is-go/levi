//! HubSession lifetime (lv-10ea). Every `?` in the sync legs returns
//! without reaching `close()`, so teardown has to happen on drop: a leaked
//! session keeps its socket and reconnect loop alive, and dropping its
//! runtime from sync context blocks. In the 2026-07-21 hub flood that kept
//! a dead process transmitting for half an hour.

mod common;

use std::sync::mpsc;
use std::time::Duration;

use common::start_hub_exclusive;
use levi::hub_client::HubSession;

/// Run `f` on a worker thread, failing if it doesn't finish in `limit`.
fn within<F: FnOnce() + Send + 'static>(limit: Duration, what: &str, f: F) {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        f();
        let _ = tx.send(());
    });
    assert!(
        rx.recv_timeout(limit).is_ok(),
        "{what} did not finish in {limit:?}"
    );
}

#[test]
fn dropped_session_tears_down_promptly() {
    let __hub = start_hub_exclusive();
    let port = __hub.port;
    let addr = format!("127.0.0.1:{port}");
    within(
        Duration::from_secs(15),
        "dropping a connected HubSession",
        move || {
            let session = HubSession::connect(&addr, Duration::from_secs(10)).expect("connects");
            // No close(): exactly the shape of an error path returning via `?`.
            drop(session);
        },
    );
}

#[test]
fn dropped_session_survives_a_vanished_hub() {
    // Worst case from the incident: the client is mid-reconnect when it's
    // dropped, so teardown must not wait on the socket coming back.
    let __hub = start_hub_exclusive();
    let port = __hub.port;
    let addr = format!("127.0.0.1:{port}");
    within(
        Duration::from_secs(15),
        "dropping a reconnecting HubSession",
        move || {
            let session = HubSession::connect(&addr, Duration::from_secs(10)).expect("connects");
            drop(session);
        },
    );
}

#[test]
fn explicit_close_still_works() {
    let __hub = start_hub_exclusive();
    let port = __hub.port;
    let addr = format!("127.0.0.1:{port}");
    within(Duration::from_secs(15), "close()", move || {
        let session = HubSession::connect(&addr, Duration::from_secs(10)).expect("connects");
        session.close();
    });
}

#[test]
fn levi_hub_env_overrides_repo_config_for_sync() {
    let hub = start_hub_exclusive();
    let repo = common::TestRepo::new();
    // Point committed repo config at an unreachable host; LEVI_HUB must win.
    let levi_dir = repo.path().join(".levi");
    std::fs::create_dir_all(&levi_dir).unwrap();
    std::fs::write(
        levi_dir.join("config.toml"),
        "[hub]\naddress = \"unreachable.invalid:7377\"\n",
    )
    .unwrap();
    repo.init();
    repo.levi_ok(&["add", "reachable via env override"]);

    let out = repo
        .levi_syncing(repo.path().to_path_buf(), &["sync", "--no-git"])
        .env("LEVI_HUB", format!("127.0.0.1:{}", hub.port))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected sync via LEVI_HUB override to succeed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Also verify http://.../myko/mcp form works directly in LEVI_HUB.
    let list = repo
        .levi_syncing(
            repo.path().to_path_buf(),
            &["ls", "--all-projects", "--json"],
        )
        .env(
            "LEVI_HUB",
            format!("http://127.0.0.1:{}/myko/mcp", hub.port),
        )
        .output()
        .unwrap();
    assert!(
        list.status.success(),
        "expected ls --all-projects via http LEVI_HUB to succeed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&list.stdout),
        String::from_utf8_lossy(&list.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert!(
        parsed["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|task| task["title"] == "reachable via env override"),
        "expected synced task from hub, got: {parsed}"
    );
}
