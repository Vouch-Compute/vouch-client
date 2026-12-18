//! T-336: a device removed on the server (on the web, by an old install's uninstaller, by Vouch Compute) is forgotten
//! here only when the account server says so, over its own authenticated connection:
//! * `status: "revoked"` for this very device: the identity goes as with "Keep downloaded models and settings" (device
//!   id, key, sign-in, consent), the settings and the models stay, and the app shows the signed-out note;
//! * the device still exists (active, suspended): kept;
//! * no proof (not signed in, sign-in expired, server error, network down, 404, an answer about another device, a
//!   non-https account server in a release build): kept, and the session is retried as before.

mod common;

use std::sync::atomic::Ordering;

use common::*;
use pool_core::agent::{DeviceCheck, SignIn};
use pool_core::config::State;
use pool_core::governor::Settings;
use pool_core::status::Connection;
use serde_json::json;

/// Enrolled agent with non-default settings and a downloaded model on disk.
async fn setup(
    dir: &std::path::Path,
) -> (
    std::sync::Arc<V>,
    std::sync::Arc<pool_core::agent::Agent>,
    String,
) {
    let (v, agent) = enrolled(dir).await;
    agent.set_settings(Settings {
        power_pct: 42,
        ..agent.settings()
    });
    let model = dir.join("models").join("bge-m3");
    std::fs::create_dir_all(&model).unwrap();
    std::fs::write(model.join("model.onnx"), "weights").unwrap();
    let id = agent.device_id().unwrap();
    (v, agent, id)
}

fn list(v: &V, id: &str, status: &str) {
    *v.listed.lock().unwrap() = vec![
        json!({"device_id": id, "name": "PC", "os": pool_core::platform::os_name(), "status": status}),
    ];
}

fn assert_kept(agent: &pool_core::agent::Agent, id: &str, kid: &str) {
    assert_eq!(agent.device_id().as_deref(), Some(id), "device id kept");
    assert_eq!(agent.key().device_key_id(), kid, "device key kept");
    assert!(!agent.state_snapshot().removed_by_server);
    assert_eq!(agent.snapshot()["device_removed"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removed_device_is_forgotten_keeping_settings_and_models() {
    let data = tempfile::tempdir().unwrap();
    let (v, agent, id) = setup(data.path()).await;
    let old_kid = agent.key().device_key_id();
    let before = agent.state_snapshot();
    list(&v, &id, "revoked");

    assert_eq!(
        agent.check_device_with_server(&id).await,
        DeviceCheck::Removed
    );
    assert!(
        agent.forget_if_removed(&id).await,
        "removed on the server: forgotten"
    );
    // asked with the account's bearer token, never anything else
    assert!(
        v.device_read_tokens
            .lock()
            .unwrap()
            .iter()
            .all(|t| t.starts_with("at-")),
        "{:?}",
        v.device_read_tokens.lock().unwrap()
    );

    // identity gone, as keep_settings_only does; the settings and the KeySet floor stay
    let mut want = before.settings_only();
    want.removed_by_server = true;
    assert_eq!(agent.state_snapshot(), want);
    assert_eq!(State::load(data.path()), want, "saved on disk");
    assert_eq!(agent.settings().power_pct, 42);
    assert!(agent.device_id().is_none());
    assert_ne!(
        agent.key().device_key_id(),
        old_kid,
        "a fresh key for the next registration"
    );
    assert!(
        data.path().join("models/bge-m3/model.onnx").is_file(),
        "downloaded models stay"
    );
    let state = std::fs::read_to_string(data.path().join("state.json")).unwrap();
    assert!(
        !state.contains(&id) && !state.contains("refresh_token_sealed\": \""),
        "{state}"
    );

    // the app shows the signed-out screen with the note, and the session loop has nothing to retry
    assert_eq!(agent.status.get().connection, Connection::NotSignedIn);
    let snap = agent.snapshot();
    assert_eq!(
        (
            snap["signed_in"].as_bool(),
            snap["device_removed"].as_bool()
        ),
        (Some(false), Some(true))
    );
    assert!(snap["device_id"].is_null());
    assert_eq!(agent.signin_state(), SignIn::Idle);

    // a second refusal for the old id changes nothing
    assert!(!agent.forget_if_removed(&id).await);

    // signing in again clears the note and registers this computer as a new device
    consent(&agent, true).await;
    agent.signin_start().await.unwrap();
    assert!(
        !agent.state_snapshot().removed_by_server,
        "the note goes when the user signs in again"
    );
    *v.listed.lock().unwrap() = vec![];
    wait_signin(&agent, |s| matches!(s, SignIn::Done)).await;
    let new_id = agent.device_id().unwrap();
    assert_ne!(new_id, id);
    assert!(v
        .registered
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .get("replaces_device_id")
        .is_none());
    assert_eq!(agent.snapshot()["device_removed"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_device_that_still_exists_is_kept() {
    let data = tempfile::tempdir().unwrap();
    let (v, agent, id) = setup(data.path()).await;
    let kid = agent.key().device_key_id();
    for status in ["active", "probation", "suspended"] {
        list(&v, &id, status);
        assert_eq!(
            agent.check_device_with_server(&id).await,
            DeviceCheck::Present(status.into())
        );
        assert!(!agent.forget_if_removed(&id).await, "{status}");
        assert_kept(&agent, &id, &kid);
    }
    assert!(
        agent.state_snapshot().refresh_token_sealed.is_some(),
        "sign-in kept"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_that_prove_nothing_keep_the_device() {
    let data = tempfile::tempdir().unwrap();
    let (v, agent, id) = setup(data.path()).await;
    let kid = agent.key().device_key_id();
    let cases: Vec<(&str, Option<(u16, serde_json::Value)>)> = vec![
        // not this account's device, or unknown: vault's 404 is not a removal
        ("404", None),
        (
            "server error",
            Some((
                503,
                json!({"error": {"code": "unavailable", "message": "down"}}),
            )),
        ),
        (
            "proxy page",
            Some((200, json!("<html>captive portal</html>"))),
        ),
        (
            "another device",
            Some((
                200,
                json!({"device_id": "00000000-0000-4000-8000-000000000000", "status": "revoked"}),
            )),
        ),
        ("no status", Some((200, json!({"device_id": id})))),
        (
            "token refused",
            Some((
                401,
                json!({"error": {"code": "unauthorized", "message": "no"}}),
            )),
        ),
    ];
    for (what, answer) in cases {
        *v.device_answer.lock().unwrap() = answer;
        assert!(
            matches!(
                agent.check_device_with_server(&id).await,
                DeviceCheck::Unknown(_)
            ),
            "{what}"
        );
        assert!(!agent.forget_if_removed(&id).await, "{what}");
        assert_kept(&agent, &id, &kid);
    }
    assert!(
        agent.state_snapshot().refresh_token_sealed.is_some(),
        "sign-in kept"
    );
}

/// Vault review of T-336: a redirect from the account server is never followed, so another host can't answer
/// "revoked" for this device. The identity stays and the other host is never asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_to_another_host_keeps_the_device() {
    use axum::extract::Path as AxPath;
    let data = tempfile::tempdir().unwrap();
    let (v, agent, id) = setup(data.path()).await;
    let kid = agent.key().device_key_id();
    // the other host says "revoked" for whatever device it is asked about
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let h = hits.clone();
    let other = axum::Router::new().route(
        "/v1/devices/{id}",
        axum::routing::get(move |AxPath(id): AxPath<String>| {
            let h = h.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({"device_id": id, "status": "revoked"}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, other).await.unwrap() });
    *v.device_redirect.lock().unwrap() = Some(format!("http://{addr}"));

    let reads = v.device_reads.load(Ordering::SeqCst);
    assert!(matches!(agent.check_device_with_server(&id).await, DeviceCheck::Unknown(_)));
    assert!(!agent.forget_if_removed(&id).await);
    assert_eq!(hits.load(Ordering::SeqCst), 0, "the redirect was not followed");
    assert_eq!(v.device_reads.load(Ordering::SeqCst), reads + 2, "the account server itself was asked");
    assert_kept(&agent, &id, &kid);
    assert!(agent.state_snapshot().refresh_token_sealed.is_some(), "sign-in kept");
}

/// A network blip: the account server can't be reached at all. Nothing is dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_network_keeps_the_device() {
    let data = tempfile::tempdir().unwrap();
    let (_v, agent, id) = setup(data.path()).await;
    let kid = agent.key().device_key_id();
    drop(agent);
    // same identity and sign-in on disk, the account server unreachable (nothing listens on port 9)
    let agent = new_agent(data.path(), "http://127.0.0.1:9");
    assert!(matches!(
        agent.check_device_with_server(&id).await,
        DeviceCheck::Unknown(_)
    ));
    assert!(!agent.forget_if_removed(&id).await);
    assert_kept(&agent, &id, &kid);
    assert!(
        agent.state_snapshot().refresh_token_sealed.is_some(),
        "a network error never drops the sign-in"
    );
}

/// Signed out on a registered computer: the server can't be asked, so nothing is decided until the user signs in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn not_signed_in_keeps_the_device_and_asks_nothing() {
    let data = tempfile::tempdir().unwrap();
    let (v, agent, id) = setup(data.path()).await;
    let kid = agent.key().device_key_id();
    list(&v, &id, "revoked");
    agent.sign_out();
    let reads = v.device_reads.load(Ordering::SeqCst);
    assert!(matches!(
        agent.check_device_with_server(&id).await,
        DeviceCheck::Unknown(_)
    ));
    assert!(!agent.forget_if_removed(&id).await);
    assert_eq!(
        v.device_reads.load(Ordering::SeqCst),
        reads,
        "no request without a sign-in"
    );
    assert_kept(&agent, &id, &kid);
}

/// The saved sign-in is refused (`invalid_grant`): the sign-in is forgotten so the app offers "Sign in", but the device
/// registration stays, because nobody said the device is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_sign_in_keeps_the_device() {
    let data = tempfile::tempdir().unwrap();
    let (v, url) = spawn_vault().await;
    *v.access_ttl_s.lock().unwrap() = Some(0); // every read refreshes
    let agent = new_agent(data.path(), &url);
    consent(&agent, true).await;
    agent.signin_start().await.unwrap();
    wait_signin(&agent, |s| matches!(s, SignIn::Done)).await;
    let id = agent.device_id().unwrap();
    let kid = agent.key().device_key_id();
    list(&v, &id, "revoked");
    v.refresh_refused.store(true, Ordering::SeqCst);
    assert!(matches!(
        agent.check_device_with_server(&id).await,
        DeviceCheck::Unknown(_)
    ));
    assert!(!agent.forget_if_removed(&id).await);
    assert_kept(&agent, &id, &kid);
    assert!(
        agent.state_snapshot().refresh_token_sealed.is_none(),
        "the refused sign-in is forgotten"
    );
    assert_eq!(agent.snapshot()["signed_in"], false);
}

/// A release build only trusts the account server over https (endpoints are pinned to it); a plain-http answer never
/// removes anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_build_needs_https_to_decide() {
    let data = tempfile::tempdir().unwrap();
    let (v, agent, id) = setup(data.path()).await;
    let kid = agent.key().device_key_id();
    list(&v, &id, "revoked");
    let url = agent.cfg.vault_url.clone();
    drop(agent);
    let agent = release_mode_agent(data.path(), &url);
    let reads = v.device_reads.load(Ordering::SeqCst);
    assert!(matches!(
        agent.check_device_with_server(&id).await,
        DeviceCheck::Unknown(_)
    ));
    assert!(!agent.forget_if_removed(&id).await);
    assert_eq!(v.device_reads.load(Ordering::SeqCst), reads);
    assert_kept(&agent, &id, &kid);
}

/// The check is about one device id: a refusal reported for an id this computer no longer has (registered again
/// meanwhile) touches nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_device_id_touches_nothing() {
    let data = tempfile::tempdir().unwrap();
    let (v, agent, id) = setup(data.path()).await;
    let kid = agent.key().device_key_id();
    let old = "1b0e8f0e-5c3a-4b52-9b8e-1f2a3b4c5d6e";
    list(&v, old, "revoked");
    assert_eq!(
        agent.check_device_with_server(old).await,
        DeviceCheck::Removed
    );
    assert!(!agent.forget_if_removed(old).await);
    assert_kept(&agent, &id, &kid);
}
