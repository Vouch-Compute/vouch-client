//! Local mock of the account server (vault) and the job server (engine) for the packaged-app end-to-end suite
//! (`client/e2e`, T-337). The installed e2e test build of the app talks to this process only: its endpoints are pinned
//! to loopback addresses and it trusts only the KeySet roots this process prints at start.
//!
//! It speaks the same contracts as the integration-test mocks in `crates/pool-core/tests` (`common/mod.rs`,
//! `mock_server/mod.rs`): vault API 3.11.0 (`DeviceView.replaceable`, `409 replace_not_allowed`, `revoked` is final),
//! RFC 8628 sign-in with one-time refresh tokens, COSE `DeviceControl` self-revoke, node protocol 1.2.0 sessions
//! (Challenge, Hello, Welcome, ServerError AUTH_FAILED for a removed device) and the signed benchmark workload.
//!
//!   pool-e2e-mock            prints one JSON line {vault, engine_ws, web, control, roots}, then serves until killed
//!
//! The harness drives it through the control listener:
//!   GET  /state                  devices, the event log and the scenario
//!   POST /scenario               merge settings into the scenario (see [`Scenario`])
//!   POST /vault/down, /vault/up  the account server stops answering (connections refused and cut) or comes back
//!   POST /seed-device            add a device of the account that this computer never had (an owner node, say)
//!   POST /device-status          set a device's status (e.g. "revoked": removed on the web)
//!   POST /events/clear
//!
//! Nothing here is secret: every key is generated at start and lives in memory only.

use std::collections::{HashMap, HashSet};
use std::future::IntoFuture;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;


use axum::extract::ws::{Message as AxMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use p256::ecdsa::VerifyingKey;
use pool_proto::objects::{BenchmarkResult, BenchmarkWorkload, DeviceControl, HelloClaims};
use pool_proto::pb::{self, node_message::Body as NB, server_message::Body as SB};
use pool_proto::testkit::FakeVault;
use pool_proto::{cose, keys, now_ms, object_types as ot, sha256};
use prost::Message as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::net::TcpListener;

/// What the servers do. Every field has a default, and `POST /scenario` merges the fields it is given.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Scenario {
    /// The device-code sign-in: "approve" (after `approve_after_polls` polls), "deny" or "pending" (never approved).
    signin: String,
    approve_after_polls: u32,
    /// The refresh grant: "ok" (one-time refresh tokens, reuse revokes the sign-in) or "invalid_grant" (an expired
    /// sign-in: every refresh is refused).
    refresh: String,
    /// Lifetime of the access tokens.
    access_ttl_s: u64,
    /// When > 0, every connected device that has not finished a benchmark gets a signed workload of this length.
    benchmark_s: u64,
    /// A forced refusal of `POST /v1/devices`: `{status, code}` (e.g. 409 hardware_in_use).
    refuse_enroll: Option<Refusal>,
    /// Every replacement is refused with `409 replace_not_allowed`, as when the chosen device does not match this
    /// computer's hardware.
    refuse_replace: bool,
    /// The answer to a refused replacement (default `409 replace_not_allowed`); `{status: 409, code: "conflict"}` is
    /// what vault answers when the chosen device does not match this machine (T-338, the owner's reinstall).
    replace_refusal: Option<Refusal>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Refusal {
    status: u16,
    code: String,
}

impl Default for Scenario {
    fn default() -> Self {
        Self { signin: "approve".into(), approve_after_polls: 1, refresh: "ok".into(), access_ttl_s: 600, benchmark_s: 0, refuse_enroll: None, refuse_replace: false, replace_refusal: None }
    }
}

#[derive(Debug, Clone)]
struct Device {
    id: String,
    key: Option<VerifyingKey>,
    name: String,
    os: String,
    status: String,
    trust_ceiling: String,
    /// 3.11.0 `DeviceView.replaceable` (None: the field is left out, as a server before 3.11.0 does)
    replaceable: Option<bool>,
    /// Only for the "older server" check: a field the app must also honour when present.
    owner_node: Option<bool>,
    created_ms: u64,
}

impl Device {
    fn view(&self) -> Value {
        let mut v = json!({
            "device_id": self.id, "name": self.name, "os": self.os, "arch": "x86_64", "hw_summary": "test hardware",
            "status": self.status, "tier": "probation", "benchmark_date": null, "eligible_models": [],
            "last_seen_day": "2026-12-17", "trust_ceiling": self.trust_ceiling,
        });
        if let Some(r) = self.replaceable {
            v["replaceable"] = json!(r);
        }
        if let Some(o) = self.owner_node {
            v["owner_node"] = json!(o);
        }
        v
    }
}

struct Fixture {
    keyset: Vec<u8>,
    manifest_cose: Vec<u8>,
    files: Vec<(String, Vec<u8>)>,
    model_id: String,
    model_hash: [u8; 32],
    bench_bundle: Vec<u8>,
}

struct S {
    fake: &'static FakeVault,
    fx: Fixture,
    scenario: Mutex<Scenario>,
    devices: Mutex<Vec<Device>>,
    /// access token -> expiry (ms)
    access: Mutex<HashMap<String, u64>>,
    /// refresh tokens issued and not yet used
    refresh: Mutex<HashSet<String>>,
    /// device code -> polls so far
    codes: Mutex<HashMap<String, u32>>,
    /// the device name each device code was started with
    code_names: Mutex<HashMap<String, String>>,
    last_device_name: Mutex<String>,
    /// challenge id -> nonce
    challenges: Mutex<HashMap<String, Vec<u8>>>,
    control_nonces: Mutex<HashSet<Vec<u8>>>,
    benchmarks_done: Mutex<HashSet<String>>,
    events: Mutex<Vec<Value>>,
    counter: AtomicU64,
    vault_up: tokio::sync::watch::Sender<bool>,
}

impl S {
    fn event(&self, kind: &str, mut extra: Value) {
        if !extra.is_object() {
            extra = json!({});
        }
        extra["kind"] = json!(kind);
        extra["at_ms"] = json!(now_ms());
        eprintln!("[mock] {extra}");
        self.events.lock().unwrap().push(extra);
    }
    fn next(&self) -> u64 {
        self.counter.fetch_add(1, Ordering::SeqCst) + 1
    }
    fn scenario(&self) -> Scenario {
        self.scenario.lock().unwrap().clone()
    }
    fn issue_tokens(&self) -> Value {
        let n = self.next();
        let (at, rt) = (format!("at-{n}"), format!("rt-{n}"));
        let ttl = self.scenario().access_ttl_s;
        self.access.lock().unwrap().insert(at.clone(), now_ms() + ttl * 1000);
        self.refresh.lock().unwrap().insert(rt.clone());
        json!({"access_token": at, "token_type": "Bearer", "expires_in": ttl, "refresh_token": rt, "scope": "earnings:read devices:read devices:enroll"})
    }
    fn bearer_ok(&self, h: &HeaderMap) -> bool {
        let t = h.get("authorization").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("");
        self.access.lock().unwrap().get(t).is_some_and(|exp| *exp > now_ms())
    }
    fn device(&self, id: &str) -> Option<Device> {
        self.devices.lock().unwrap().iter().find(|d| d.id == id).cloned()
    }
}

fn err(status: u16, code: &str) -> Response {
    (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST), Json(json!({"error": {"code": code, "message": code, "request_id": "e2e"}})))
        .into_response()
}

fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn rand_bytes(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut b);
    b
}

// ------------------------------------------------------------------ vault: sign-in

async fn device_authorization(State(s): State<Arc<S>>, Form(f): Form<HashMap<String, String>>) -> Response {
    let code = format!("dc-{}", s.next());
    s.codes.lock().unwrap().insert(code.clone(), 0);
    let name = f.get("device_name").cloned().unwrap_or_default();
    s.code_names.lock().unwrap().insert(code.clone(), name.clone());
    s.event("device_authorization", json!({"scope": f.get("scope"), "device_name": name, "os": f.get("os"), "agent_version": f.get("agent_version")}));
    Json(json!({"device_code": code, "user_code": "WDJB-MJHT", "verification_uri": "http://127.0.0.1:9/app/link",
        "verification_uri_complete": "http://127.0.0.1:9/app/link?user_code=WDJB-MJHT", "expires_in": 600, "interval": 1}))
    .into_response()
}

async fn token(State(s): State<Arc<S>>, Form(f): Form<HashMap<String, String>>) -> Response {
    let sc = s.scenario();
    match f.get("grant_type").map(String::as_str) {
        Some("refresh_token") => {
            let rt = f.get("refresh_token").cloned().unwrap_or_default();
            if sc.refresh == "invalid_grant" {
                s.event("refresh", json!({"answer": "invalid_grant", "reason": "expired"}));
                return (StatusCode::BAD_REQUEST, Json(json!({"error": "invalid_grant", "error_description": "session_expired"}))).into_response();
            }
            if !s.refresh.lock().unwrap().remove(&rt) {
                s.event("refresh", json!({"answer": "invalid_grant", "reason": "unknown or reused"}));
                return err(400, "invalid_grant");
            }
            s.event("refresh", json!({"answer": "ok"}));
            Json(s.issue_tokens()).into_response()
        }
        Some("urn:ietf:params:oauth:grant-type:device_code") => {
            let code = f.get("device_code").cloned().unwrap_or_default();
            let polls = {
                let mut c = s.codes.lock().unwrap();
                let Some(p) = c.get_mut(&code) else { return err(400, "invalid_grant") };
                *p += 1;
                *p
            };
            match sc.signin.as_str() {
                "deny" => err(400, "access_denied"),
                "approve" if polls > sc.approve_after_polls => {
                    s.codes.lock().unwrap().remove(&code);
                    if let Some(n) = s.code_names.lock().unwrap().remove(&code) {
                        *s.last_device_name.lock().unwrap() = n;
                    }
                    s.event("signin_approved", json!({}));
                    Json(s.issue_tokens()).into_response()
                }
                _ => err(400, "authorization_pending"),
            }
        }
        _ => err(400, "unsupported_grant_type"),
    }
}

// ------------------------------------------------------------------ vault: devices

async fn enrollment_challenge(State(s): State<Arc<S>>, h: HeaderMap) -> Response {
    if !s.bearer_ok(&h) {
        return err(401, "unauthorized");
    }
    let id = uuid();
    let nonce = rand_bytes(32);
    s.challenges.lock().unwrap().insert(id.clone(), nonce.clone());
    s.event("enrollment_challenge", json!({}));
    (StatusCode::CREATED, Json(json!({"challenge_id": id, "nonce": keys::b64(&nonce), "expires_at": "2099-01-01T00:00:00Z"}))).into_response()
}

fn verify_cose(bytes: &[u8], key: &VerifyingKey, ty: &str) -> Result<pool_proto::cbor::Value, String> {
    let s = cose::parse_sign1(bytes, ty).map_err(|e| e.to_string())?;
    if s.kid != keys::device_key_id(key) {
        return Err("kid is not the device key id".into());
    }
    s.verify(key).map_err(|e| e.to_string())?;
    Ok(s.claims)
}

async fn register(State(s): State<Arc<S>>, h: HeaderMap, Json(b): Json<Value>) -> Response {
    if !s.bearer_ok(&h) {
        return err(401, "unauthorized");
    }
    let spki = keys::b64_decode(b["public_key"].as_str().unwrap_or("")).unwrap_or_default();
    let Ok(key) = keys::parse_spki(&spki) else { return err(422, "invalid_public_key") };
    let ch = b["challenge_id"].as_str().unwrap_or("").to_string();
    let Some(_nonce) = s.challenges.lock().unwrap().remove(&ch) else { return err(422, "challenge_invalid") };
    if let Err(e) = verify_cose(&keys::b64_decode(b["nonce_sig"].as_str().unwrap_or("")).unwrap_or_default(), &key, ot::ENROLL) {
        s.event("problem", json!({"what": format!("nonce_sig: {e}")}));
        return err(422, "signature_invalid");
    }
    if b.get("hw_consent").is_none() || b.get("hw_ids").is_none() {
        return err(422, "consent_required");
    }
    let os = b["os"].as_str().unwrap_or("").to_string();
    let replaces = b["replaces_device_id"].as_str().map(str::to_string);
    s.event("register", json!({"os": os, "attestation": b["key_attestation"]["format"], "replaces": replaces}));
    if let Some(r) = s.scenario().refuse_enroll {
        return err(r.status, &r.code);
    }
    // vault: `409 conflict` "Key already registered" (a key belongs to one device, removed or not)
    let kid = keys::device_key_id(&key);
    if s.devices.lock().unwrap().iter().any(|d| d.key.as_ref().is_some_and(|k| keys::device_key_id(k) == kid)) {
        s.event("key_reused", json!({"device_key_id": kid}));
        return err(409, "conflict");
    }
    let (refuse_replace, replace_refusal) = { let sc = s.scenario(); (sc.refuse_replace, sc.replace_refusal) };
    if let Some(r) = &replaces {
        let mut devs = s.devices.lock().unwrap();
        match devs.iter_mut().find(|d| &d.id == r) {
            None => return err(404, "not_found"),
            Some(d) if refuse_replace || d.status == "revoked" || d.replaceable == Some(false) || d.owner_node == Some(true) => {
                drop(devs);
                let (status, code) = replace_refusal.map_or((409, "replace_not_allowed".to_string()), |r| (r.status, r.code));
                s.event("replace_refused", json!({"device_id": r, "status": status, "code": code}));
                return err(status, &code);
            }
            Some(d) => d.status = "revoked".into(),
        }
    }
    let name = { s.last_device_name.lock().unwrap().clone() };
    let d = Device {
        id: uuid(),
        key: Some(key),
        name: if name.is_empty() { "This computer".into() } else { name },
        os,
        status: "probation".into(),
        trust_ceiling: "capped".into(),
        replaceable: Some(true),
        owner_node: None,
        created_ms: now_ms(),
    };
    let out = json!({"device_id": d.id, "device_key_id": keys::device_key_id(&key), "tier": "probation", "trust_ceiling": "capped"});
    s.event("registered", json!({"device_id": d.id, "replaces": replaces}));
    s.devices.lock().unwrap().push(d);
    (StatusCode::CREATED, Json(out)).into_response()
}

async fn list_devices(State(s): State<Arc<S>>, h: HeaderMap) -> Response {
    if !s.bearer_ok(&h) {
        return err(401, "unauthorized");
    }
    let data: Vec<Value> = s.devices.lock().unwrap().iter().map(Device::view).collect();
    s.event("list_devices", json!({"count": data.len()}));
    Json(json!({ "data": data })).into_response()
}

async fn get_device(State(s): State<Arc<S>>, Path(id): Path<String>, h: HeaderMap) -> Response {
    if !s.bearer_ok(&h) {
        s.event("device_read", json!({"device_id": id, "answer": 401}));
        return err(401, "unauthorized");
    }
    match s.device(&id) {
        Some(d) => {
            s.event("device_read", json!({"device_id": id, "answer": 200, "status": d.status}));
            Json(d.view()).into_response()
        }
        None => {
            s.event("device_read", json!({"device_id": id, "answer": 404}));
            err(404, "not_found")
        }
    }
}

async fn device_control(State(s): State<Arc<S>>, Path(id): Path<String>, Json(b): Json<Value>) -> Response {
    let Some(key) = s.device(&id).and_then(|d| d.key) else { return err(404, "not_found") };
    let raw = keys::b64_decode(b["control"].as_str().unwrap_or("")).unwrap_or_default();
    let claims = match verify_cose(&raw, &key, ot::DEVICE_CONTROL) {
        Ok(c) => c,
        Err(e) => {
            s.event("problem", json!({"what": format!("control: {e}")}));
            return err(422, "signature_invalid");
        }
    };
    let Ok(dc) = DeviceControl::from_value(&claims) else { return err(422, "invalid") };
    if dc.device_id != id || dc.ts.abs_diff(now_ms()) > 60_000 {
        return err(422, "stale");
    }
    if !s.control_nonces.lock().unwrap().insert(dc.nonce.to_vec()) {
        return err(409, "nonce_used");
    }
    s.event("device_control", json!({"device_id": id, "action": dc.action}));
    if dc.action == "self_revoke" {
        if let Some(d) = s.devices.lock().unwrap().iter_mut().find(|d| d.id == id) {
            d.status = "revoked".into();
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn hw_ids(State(s): State<Arc<S>>, Path(id): Path<String>) -> Response {
    s.event("hw_ids", json!({"device_id": id}));
    if s.device(&id).is_none() {
        return err(404, "not_found");
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn authed(s: &S, h: &HeaderMap, body: Value) -> Response {
    if !s.bearer_ok(h) {
        return err(401, "unauthorized");
    }
    Json(body).into_response()
}

fn estimate() -> Value {
    json!({
        "low_usd": "9.000000000", "high_usd": "24.000000000", "period": "month",
        "base": {"low_usd": "3.500000000", "high_usd": "9.000000000"},
        "multiplier": 3, "multiplier_end": "2027-03-01T00:00:00Z",
        "assumptions": {"utilization": 0.35, "hours_per_day": 14, "electricity_usd_per_kwh": 0.15, "avg_watts": 180,
                        "electricity_cost_usd": "4.100000000"},
        "rate_card_version": 1
    })
}

fn earnings() -> Value {
    json!({
        "as_of": "2026-12-17",
        "totals": {"pending": "0.000000000", "in_escrow": "0.000000000", "in_review": "0.000000000", "releasable": "0.000000000",
                   "sent": "0.000000000", "clawed_back": "0.000000000"},
        "this_week_verified_usd": "0.000000000",
        "probation": {"active": true, "escrow_days": 21, "ends_on": "2027-01-08"},
        "alerts": []
    })
}

fn vault_router(s: Arc<S>) -> Router {
    Router::new()
        .route("/oauth2/device_authorization", post(device_authorization))
        .route("/oauth2/token", post(token))
        .route("/v1/devices/enrollment-challenges", post(enrollment_challenge))
        .route("/v1/devices", post(register).get(list_devices))
        .route("/v1/devices/{id}", get(get_device))
        .route("/v1/devices/{id}/control", post(device_control))
        .route("/v1/devices/{id}/hw-ids", post(hw_ids))
        .route("/v1/me", get(|State(s): State<Arc<S>>, h: HeaderMap| async move { authed(&s, &h, json!({"account_id": "e2e-account", "username": "e2e"})).await }))
        .route("/v1/estimate", get(|State(s): State<Arc<S>>, h: HeaderMap| async move { authed(&s, &h, estimate()).await }))
        .route("/v1/wallets", get(|State(s): State<Arc<S>>, h: HeaderMap| async move { authed(&s, &h, json!({"data": []})).await }))
        .route("/v1/earnings/summary", get(|State(s): State<Arc<S>>, h: HeaderMap| async move { authed(&s, &h, earnings()).await }))
        .route("/v1/keys", get(|State(s): State<Arc<S>>| async move { ([("content-type", "application/cose")], s.fx.keyset.clone()) }))
        .with_state(s)
}

// ------------------------------------------------------------------ engine

struct Hub {
    ws: WebSocket,
    seq: u64,
}

impl Hub {
    async fn send(&mut self, body: SB) -> Result<(), String> {
        self.seq += 1;
        let bytes = pb::ServerMessage { seq: self.seq, body: Some(body) }.encode_to_vec();
        self.ws.send(AxMsg::Binary(bytes.into())).await.map_err(|e| e.to_string())
    }
    /// Next node message other than a heartbeat (unless `heartbeats`).
    async fn recv(&mut self, heartbeats: bool, limit: Duration) -> Result<NB, String> {
        loop {
            let m = tokio::time::timeout(limit, self.ws.recv())
                .await
                .map_err(|_| "timeout waiting for the node".to_string())?
                .ok_or("connection closed")?
                .map_err(|e| e.to_string())?;
            let AxMsg::Binary(b) = m else { continue };
            let msg = pb::NodeMessage::decode(&b[..]).map_err(|e| e.to_string())?;
            let body = msg.body.ok_or("empty body")?;
            if matches!(body, NB::Heartbeat(_)) && !heartbeats {
                continue;
            }
            return Ok(body);
        }
    }
}

async fn ws_route(ws: WebSocketUpgrade, State(s): State<Arc<S>>) -> impl IntoResponse {
    ws.protocols(["pool.node.v1"]).on_upgrade(move |socket| async move {
        let r = session(Hub { ws: socket, seq: 0 }, s.clone()).await;
        s.event("session_end", json!({"result": r.err()}));
    })
}

async fn session(mut hub: Hub, s: Arc<S>) -> Result<(), String> {
    let nonce = rand_bytes(32);
    hub.send(SB::Challenge(pb::Challenge { nonce: nonce.clone(), server_time_ms: now_ms() as i64, protocol_version: "pool.node.v1".into() }))
        .await?;
    let NB::Hello(h) = hub.recv(false, Duration::from_secs(30)).await? else { return Err("expected Hello".into()) };
    // the device is looked up by the key id it names; the signature, nonce and clock are checked like the server does
    let claimed = h.device_key_id.clone();
    let dev = s.devices.lock().unwrap().iter().find(|d| d.key.as_ref().is_some_and(|k| keys::device_key_id(k) == claimed)).cloned();
    let verdict = match &dev {
        None => Err("unknown device key".to_string()),
        Some(d) if d.status == "revoked" => Err("device removed".to_string()),
        Some(d) => {
            let key = d.key.as_ref().unwrap();
            cose::verify_sign1(&h.hello_sig, key, ot::HELLO)
                .map_err(|e| format!("hello signature: {e}"))
                .and_then(|sig| HelloClaims::from_value(&sig.claims).map_err(|e| e.to_string()))
                .and_then(|hc| {
                    if hc.nonce.to_vec() != nonce || hc.device_id != d.id {
                        Err("hello nonce or device id".into())
                    } else if hc.ts.abs_diff(now_ms()) > 60_000 {
                        Err("hello timestamp".into())
                    } else {
                        Ok(())
                    }
                })
        }
    };
    if let Err(why) = verdict {
        s.event("hello_refused", json!({"device_key_id": claimed, "device_id": dev.as_ref().map(|d| d.id.clone()), "why": why}));
        hub.send(SB::Error(pb::ServerError { code: pb::ErrorCode::AuthFailed as i32, message: "authentication failed".into() })).await?;
        let _ = hub.ws.send(AxMsg::Close(None)).await;
        return Ok(());
    }
    let dev = dev.unwrap();
    hub.send(SB::Welcome(pb::Welcome { session_id: uuid(), session_expires_ms: (now_ms() + 3_600_000) as i64, heartbeat_interval_s: 15, server_time_ms: now_ms() as i64 }))
        .await?;
    s.event("hello_ok", json!({"device_id": dev.id}));
    let bench_s = s.scenario().benchmark_s;
    if bench_s > 0 && !s.benchmarks_done.lock().unwrap().contains(&dev.id) {
        benchmark(&mut hub, &s, &dev, bench_s).await?;
    }
    // hold the session; heartbeats keep coming until the app closes it
    loop {
        hub.recv(true, Duration::from_secs(3600)).await?;
    }
}

async fn benchmark(hub: &mut Hub, s: &Arc<S>, dev: &Device, duration_s: u64) -> Result<(), String> {
    let fx = &s.fx;
    hub.send(SB::ModelHint(pb::ModelHint { model_id: fx.model_id.clone(), version: "1".into(), manifest_url: format!("/node/v1/manifests/{}/1", fx.model_id) }))
        .await?;
    loop {
        if let NB::Heartbeat(hb) = hub.recv(true, Duration::from_secs(300)).await? {
            if hb.cached_models.iter().any(|m| m.model_hash == fx.model_hash) {
                break;
            }
        }
    }
    s.event("model_cached", json!({"device_id": dev.id}));
    let key_id = keys::device_key_id(dev.key.as_ref().unwrap());
    // offered until accepted: the app's governor may hold it until the user asks for the benchmark
    for _attempt in 0..120 {
        let w = BenchmarkWorkload {
            benchmark_id: uuid(),
            device_id: dev.id.clone(),
            device_key_id: key_id.clone(),
            model_id: fx.model_id.clone(),
            model_hash: fx.model_hash,
            bundle_sha256: sha256(&fx.bench_bundle),
            nonce: rand_bytes(32).try_into().unwrap(),
            min_duration_s: duration_s,
            issued_at: now_ms(),
            expires_at: now_ms() + 900_000,
        };
        let wbytes = s.fake.sign_workload(&w);
        hub.send(SB::BenchmarkOffer(pb::BenchmarkOffer { benchmark_id: w.benchmark_id.clone(), workload: wbytes.clone(), bundle_url: "/bench/bundle".into(), est_duration_s: duration_s as u32 }))
            .await?;
        match hub.recv(false, Duration::from_secs(60)).await? {
            NB::BenchmarkResponse(r) if r.accept => {}
            NB::BenchmarkResponse(r) => {
                s.event("benchmark_declined", json!({"device_id": dev.id, "reason": r.reason}));
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            other => return Err(format!("expected BenchmarkResponse, got {other:?}")),
        }
        s.event("benchmark_accepted", json!({"device_id": dev.id, "duration_s": duration_s}));
        let r = match hub.recv(false, Duration::from_secs(duration_s + 300)).await? {
            NB::BenchmarkResult(r) => r,
            NB::BenchmarkResponse(r) => {
                s.event("benchmark_stopped", json!({"device_id": dev.id, "reason": r.reason}));
                continue;
            }
            other => return Err(format!("expected BenchmarkResult, got {other:?}")),
        };
        let sig = cose::verify_sign1(&r.result_sig, dev.key.as_ref().unwrap(), ot::BENCHMARK_RESULT).map_err(|e| format!("benchmark signature: {e}"))?;
        let b = BenchmarkResult::from_value(&sig.claims).map_err(|e| e.to_string())?;
        let ok = b.workload_sha256 == sha256(&wbytes) && b.nonce == w.nonce && !b.segments.is_empty() && b.device_key_id == key_id;
        let ran_ms = b.t_end.saturating_sub(b.t_start);
        s.event("benchmark_result", json!({"device_id": dev.id, "valid": ok, "segments": b.segments.len(), "ran_ms": ran_ms, "backend": b.backend}));
        hub.send(SB::BenchmarkReceipt(pb::BenchmarkReceipt { benchmark_id: w.benchmark_id.clone(), status: if ok { 1 } else { 2 } })).await?;
        if ok {
            s.benchmarks_done.lock().unwrap().insert(dev.id.clone());
        }
        return Ok(());
    }
    Err("benchmark never accepted".into())
}

fn engine_router(s: Arc<S>) -> Router {
    Router::new()
        .route("/node/v1/connect", get(ws_route))
        .route("/node/v1/manifests/{m}/{v}", get(|State(s): State<Arc<S>>| async move { s.fx.manifest_cose.clone() }))
        .route(
            "/node/v1/bundles/{m}/{v}/{*p}",
            get(|State(s): State<Arc<S>>, Path((_m, _v, p)): Path<(String, String, String)>| async move {
                match s.fx.files.iter().find(|(n, _)| *n == p) {
                    Some((_, b)) => (StatusCode::OK, b.clone()).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }),
        )
        .route("/bench/bundle", get(|State(s): State<Arc<S>>| async move { s.fx.bench_bundle.clone() }))
        .with_state(s)
}

// ------------------------------------------------------------------ control

fn merge(base: &mut Value, patch: &Value) {
    if let (Some(b), Some(p)) = (base.as_object_mut(), patch.as_object()) {
        for (k, v) in p {
            b.insert(k.clone(), v.clone());
        }
    }
}

async fn ctl_scenario(State(s): State<Arc<S>>, Json(patch): Json<Value>) -> Response {
    let mut cur = serde_json::to_value(s.scenario()).unwrap_or(Value::Null);
    merge(&mut cur, &patch);
    match serde_json::from_value::<Scenario>(cur) {
        Ok(sc) => {
            s.event("scenario", serde_json::to_value(&sc).unwrap_or(Value::Null));
            *s.scenario.lock().unwrap() = sc.clone();
            Json(sc).into_response()
        }
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn ctl_seed(State(s): State<Arc<S>>, Json(b): Json<Value>) -> Response {
    let d = Device {
        id: uuid(),
        // a key this computer never had: the device can never sign in from here
        key: Some(pool_proto::keys::SoftwareKey::generate().verifying_key()),
        name: b["name"].as_str().unwrap_or("Another computer").into(),
        os: b["os"].as_str().unwrap_or("windows").into(),
        status: b["status"].as_str().unwrap_or("active").into(),
        trust_ceiling: "capped".into(),
        replaceable: b["replaceable"].as_bool(),
        owner_node: b["owner_node"].as_bool(),
        created_ms: now_ms(),
    };
    let v = d.view();
    s.devices.lock().unwrap().push(d);
    s.event("seeded", v.clone());
    Json(v).into_response()
}

async fn ctl_status(State(s): State<Arc<S>>, Json(b): Json<Value>) -> Response {
    let id = b["device_id"].as_str().unwrap_or("");
    let status = b["status"].as_str().unwrap_or("revoked");
    let mut devs = s.devices.lock().unwrap();
    match devs.iter_mut().find(|d| d.id == id) {
        Some(d) => {
            d.status = status.into();
            StatusCode::NO_CONTENT.into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn ctl_state(State(s): State<Arc<S>>) -> Response {
    let devices: Vec<Value> = s
        .devices
        .lock()
        .unwrap()
        .iter()
        .map(|d| {
            let mut v = d.view();
            v["device_key_id"] = json!(d.key.as_ref().map(keys::device_key_id));
            v["created_ms"] = json!(d.created_ms);
            v
        })
        .collect();
    Json(json!({"devices": devices, "events": s.events.lock().unwrap().clone(), "scenario": s.scenario(), "vault_up": *s.vault_up.borrow()}))
        .into_response()
}

fn control_router(s: Arc<S>) -> Router {
    Router::new()
        .route("/state", get(ctl_state))
        .route("/scenario", post(ctl_scenario))
        .route("/seed-device", post(ctl_seed))
        .route("/device-status", post(ctl_status))
        .route("/events/clear", post(|State(s): State<Arc<S>>| async move { s.events.lock().unwrap().clear(); StatusCode::NO_CONTENT }))
        .route("/vault/down", post(|State(s): State<Arc<S>>| async move { s.vault_up.send_replace(false); s.event("vault_down", json!({})); StatusCode::NO_CONTENT }))
        .route("/vault/up", post(|State(s): State<Arc<S>>| async move { s.vault_up.send_replace(true); s.event("vault_up", json!({})); StatusCode::NO_CONTENT }))
        .with_state(s)
}

// ------------------------------------------------------------------ the account server's on/off switch

/// A TCP relay in front of the account server. While "down" its port is closed (connections refused) and every
/// relayed connection is cut, as when the server or the network is gone; "up" opens the same port again.
async fn relay(public: SocketAddr, target: SocketAddr, mut up: tokio::sync::watch::Receiver<bool>) {
    loop {
        while !*up.borrow_and_update() {
            if up.changed().await.is_err() {
                return;
            }
        }
        let listener = loop {
            match TcpListener::bind(public).await {
                Ok(l) => break l,
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        };
        let mut conns = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                a = listener.accept() => {
                    let Ok((mut inbound, _)) = a else { continue };
                    conns.spawn(async move {
                        if let Ok(mut outbound) = tokio::net::TcpStream::connect(target).await {
                            let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                        }
                    });
                }
                _ = up.changed() => {
                    if !*up.borrow() {
                        break;
                    }
                }
            }
        }
        drop(listener);
        conns.abort_all();
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let fake = pool_runner::testutil::vault();
    let bert = pool_runner::testutil::bundle_fixture(&pool_runner::testutil::tiny_bert_files());
    let files = bert.manifest.files.iter().map(|f| Ok((f.path.clone(), std::fs::read(bert.dir.path().join(&f.path))?))).collect::<anyhow::Result<Vec<_>>>()?;
    let fx = Fixture {
        keyset: fake.keyset_bytes(3),
        manifest_cose: bert.manifest_cose.clone(),
        files,
        model_id: bert.manifest.model_id.clone(),
        model_hash: bert.model_hash,
        bench_bundle: br#"{"inputs":["the cat sat on the mat","vouch embed this text","we pay for verified work only"]}"#.to_vec(),
    };
    let (vault_up, up_rx) = tokio::sync::watch::channel(true);
    let s = Arc::new(S {
        fake,
        fx,
        scenario: Mutex::new(Scenario::default()),
        devices: Mutex::default(),
        access: Mutex::default(),
        refresh: Mutex::default(),
        codes: Mutex::default(),
        code_names: Mutex::default(),
        last_device_name: Mutex::default(),
        challenges: Mutex::default(),
        control_nonces: Mutex::default(),
        benchmarks_done: Mutex::default(),
        events: Mutex::default(),
        counter: AtomicU64::new(0),
        vault_up,
    });
    let port = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u16>().ok()).unwrap_or(0);
    let bind = |p: u16| TcpListener::bind(("127.0.0.1", p));
    let vault_inner = bind(0).await?;
    let vault_inner_addr = vault_inner.local_addr()?;
    // the public vault port: reserved once, then owned by the relay
    let vault_public_addr = { bind(port("E2E_VAULT_PORT")).await?.local_addr()? };
    let engine = bind(port("E2E_ENGINE_PORT")).await?;
    let control = bind(port("E2E_CONTROL_PORT")).await?;
    let (engine_addr, control_addr) = (engine.local_addr()?, control.local_addr()?);
    tokio::spawn(axum::serve(vault_inner, vault_router(s.clone())).into_future());
    tokio::spawn(axum::serve(engine, engine_router(s.clone())).into_future());
    tokio::spawn(axum::serve(control, control_router(s.clone())).into_future());
    tokio::spawn(relay(vault_public_addr, vault_inner_addr, up_rx));
    println!(
        "{}",
        json!({
            "vault": format!("http://{vault_public_addr}"),
            "engine_ws": format!("ws://{engine_addr}/node/v1/connect"),
            "web": format!("http://{control_addr}/web"),
            "control": format!("http://{control_addr}"),
            "roots": fake.roots_env(),
            "model_id": s.fx.model_id,
        })
    );
    // keep the model fixture's folder for the life of the process
    let _keep = bert;
    tokio::signal::ctrl_c().await?;
    Ok(())
}
