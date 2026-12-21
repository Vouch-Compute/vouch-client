//! The agent: ties identity, sign-in/enrollment, KeySet trust, the governor loop and the session loop
//! (with reconnect backoff) together, and serves the app's control requests.
//!
//! Contract 2.1.0 / node protocol 1.2.0 (M9-C):
//! * hardware identifiers only after the in-app consent; sent at enrollment and weekly ([`crate::hwids`]);
//! * the `tpm2` v2 attestation (credential activation) outside dev mode;
//! * device-key-signed `DeviceControl` (pause, resume, "Remove this device" with key and token wipe), "Replace existing
//!   device", "Recover my account" (`RecoveryProof`), "Repair device identity" (vouched key rotation).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use pool_proto::{now_ms, trust};
use rand_core::RngCore;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::config::{Config, HwConsent, State};
use crate::governor::{Decision, Governor, Settings};
use crate::hwids;
use crate::identity::{self, DeviceKey, KeyStorage};
use crate::jobs::NodeIdentity;
use crate::lease::NonceBook;
use crate::platform::{self, Readings};
use crate::registry::Registry;
use crate::runner_client::RunnerClient;
use crate::session::{self, SessionEnd};
use crate::status::{ConnectProblem, Connection, Status, StatusHub};
use crate::vault::{DeviceCode, TokenPoll, VaultClient, VaultError};

/// An own device the user may be reinstalling ("Replace '<name>'").
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ReplaceCandidate {
    pub device_id: String,
    pub name: String,
    pub last_seen_day: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SignIn {
    Idle,
    Pending { user_code: String, verification_uri: String, verification_uri_complete: String, expires_at_ms: u64 },
    /// Signed in; the hardware-identifier consent is needed before this computer can be registered.
    ConsentRequired,
    /// Signed in; the account has devices of this OS: the user says whether this is one of them (a reinstall).
    ChooseReplace { candidates: Vec<ReplaceCandidate> },
    Enrolling,
    Done,
    /// Enrollment refused for a reason the user can act on (`code` is the server's error code). The app shows a
    /// translated text chosen by `code` (a generic one for a code it does not know); `message` is English, for logs and
    /// older apps, and is never shown (T-340).
    Blocked { code: String, message: String },
    /// `code` chooses the translated text the app shows (`signin_expired`, `signin_code_expired`, `signin_declined`,
    /// `signin_failed`, `no_answer`, `key_changed`, `enrollment_failed`; a generic one otherwise). `message` is English,
    /// for logs only, and is never shown (T-340).
    Error {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
}

impl SignIn {
    pub fn error_code(code: &str, message: &str) -> Self {
        SignIn::Error { message: message.into(), code: Some(code.into()) }
    }
}

pub struct Agent {
    pub data_dir: PathBuf,
    pub cfg: Config,
    state: Mutex<State>,
    key: RwLock<Arc<dyn DeviceKey>>,
    vault: VaultClient,
    http: reqwest::Client,
    registry: Arc<Registry>,
    runner: Arc<RunnerClient>,
    pub status: Arc<StatusHub>,
    decision_tx: watch::Sender<Decision>,
    settings_tx: watch::Sender<Settings>,
    /// Bumped to end the live session at once (the device identity was wiped or rotated).
    stop_tx: watch::Sender<u64>,
    access: Mutex<Option<(String, u64)>>,
    signin: Mutex<SignIn>,
    platform: Arc<dyn Fn() -> Readings + Send + Sync>,
    hw_collector: Mutex<hwids::Collector>,
    seen_nonces: Arc<Mutex<VecDeque<Vec<u8>>>>,
    lease_nonces: Arc<NonceBook>,
    worked_ms: Arc<AtomicU64>,
    wake: tokio::sync::Notify,
    /// Dev builds in dev mode only: an idle-time override for headless e2e tests (`dev.simulate`), so "the user
    /// came back" can be driven without a keyboard. `None` = the real OS reading.
    sim_idle_s: Arc<Mutex<Option<u64>>>,
    /// The current enrollment attempt. A new attempt, "Cancel" or "Start over" bumps it: an older attempt stops before it
    /// sends anything more and never overwrites the newer sign-in state.
    enroll_gen: watch::Sender<u64>,
    /// One enrollment at a time, so a retry never registers this computer twice.
    enroll_lock: tokio::sync::Mutex<()>,
    /// One token refresh at a time (see [`Agent::access_token`]).
    refresh_lock: tokio::sync::Mutex<()>,
    /// When the last refresh failed and why, for the reads that waited on it.
    refresh_failure: Mutex<Option<(u64, String)>>,
}

/// The time limit of the enrollment steps before the registration request (refresh, device list, challenge,
/// attestation). The request itself is bounded by the HTTP client's timeout and is never cut short, so a registration
/// the server made is always saved. The app stops showing a spinner after 60 s whatever happens.
pub const ENROLL_STEP_TIMEOUT: Duration = Duration::from_secs(40);

pub const NO_ANSWER: &str = "The account server did not answer in time. Check your internet connection and try again.";
pub const KEY_CHANGED: &str = "This computer's key changed since it was registered. Choose Try again to register it again.";

/// An enrollment step ran past [`ENROLL_STEP_TIMEOUT`].
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
#[error("{}", NO_ANSWER)]
struct NoAnswer;

/// The saved sign-in can no longer be used (expired, revoked, or unreadable): the user signs in again.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
#[error("Your sign-in has expired. Sign in again.")]
pub struct SignInExpired;

/// The sign-in code from `signin.start` ran out before the user approved it on the web.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
#[error("the sign-in code expired, start again")]
struct SignInCodeExpired;

/// The user (or the account server) declined the sign-in on the web.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
#[error("sign-in was declined")]
struct SignInDeclined;

/// The sign-in state after a failed device-code sign-in. Every failure carries a code the app translates; the
/// English message is for logs only (T-340).
fn signin_failed(e: &anyhow::Error) -> SignIn {
    let code = if e.downcast_ref::<SignInCodeExpired>().is_some() {
        "signin_code_expired"
    } else if e.downcast_ref::<SignInDeclined>().is_some() {
        "signin_declined"
    } else {
        "signin_failed"
    };
    SignIn::error_code(code, &e.to_string())
}

/// The server's KeySet did not verify against the roots built into this app: no session is attempted.
#[derive(Debug, thiserror::Error)]
#[error("the server's signing keys did not verify against this app's built-in keys: {0}")]
struct UntrustedKeySet(pool_proto::Error);

/// The enrollment attempt was cancelled or replaced by a newer one.
#[derive(Debug, Clone, Copy, PartialEq, thiserror::Error)]
#[error("cancelled")]
struct EnrollCancelled;

/// An enrollment request ready to send: everything is computed, nothing is registered yet.
struct PreparedEnrollment {
    key: Arc<dyn DeviceKey>,
    unused_tpm_key: Option<Arc<dyn DeviceKey>>,
    token: String,
    body: Value,
}

fn local_day() -> u64 {
    // days since epoch shifted by the local UTC offset is not needed precisely: a "day" boundary at local
    // midnight is approximated with the local minute-of-day reading.
    let (_, minute) = platform::local_time();
    (now_ms() / 60_000 - u64::from(minute)) / (24 * 60)
}

/// The HTTP client for the account server (vault review of T-336): redirects are never followed, so only the configured
/// host answers (a 3xx is an error, never another host's `status: "revoked"`), and plain http is refused by release
/// builds (dev-trust builds may use a local http stack; release endpoints are pinned to https anyway, and the device
/// check itself also needs https unless dev mode is on). The app's account calls never rely on redirects (vault
/// redirects only the browser login).
pub fn vault_http_client(builder: reqwest::ClientBuilder) -> anyhow::Result<reqwest::Client> {
    Ok(builder
        .redirect(reqwest::redirect::Policy::none())
        // the e2e test build talks to loopback mock servers only (Config::pinned_to_loopback)
        .https_only(!cfg!(feature = "dev-trust") && !cfg!(feature = "e2e"))
        .user_agent(concat!("vouch-core/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

/// The "Is this a reinstall?" candidates in a `GET /v1/devices` answer: own devices of this OS that are not removed and
/// that the server could let this computer replace. An owner node (`owner_node: true`, registered by an admin) or a
/// device marked `replaceable: false` is left out (vault would refuse to let this computer replace it).
pub fn replace_candidates_from(v: &Value, os: &str) -> Vec<ReplaceCandidate> {
    v.get("data")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|d| d.get("os").and_then(Value::as_str) == Some(os) && d.get("status").and_then(Value::as_str) != Some("revoked"))
                .filter(|d| d.get("owner_node").and_then(Value::as_bool) != Some(true) && d.get("replaceable").and_then(Value::as_bool) != Some(false))
                .filter_map(|d| {
                    Some(ReplaceCandidate {
                        device_id: d.get("device_id")?.as_str()?.to_string(),
                        name: d.get("name").and_then(Value::as_str).unwrap_or("").chars().take(40).collect(),
                        last_seen_day: d.get("last_seen_day").and_then(Value::as_str).map(str::to_string),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// T-336: what the account server says about this registered device after the job server refused its session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceCheck {
    /// `GET /v1/devices/{id}` (this account's own device, over the account server's TLS connection) answered with this
    /// device id and `status: "revoked"`: removed on the web, by the app or by Vouch Compute. Final on the server.
    Removed,
    /// The server knows the device and it is not removed (active, probation, suspended...): the identity is kept.
    Present(String),
    /// No answer that proves anything (not signed in, sign-in expired, network or server error, a 404, an answer
    /// about another device): the identity is kept and the session is retried as before.
    Unknown(String),
}

/// The enrollment challenge with the key attestation computed for it.
struct EnrollmentAttestation {
    challenge: crate::vault::EnrollmentChallenge,
    nonce: [u8; 32],
    format: String,
    blob: Option<String>,
}

/// The enrollment stop older versions saved when the server refused a replacement (T-338: never saved or shown now).
const REPLACE_NOT_CONFIRMED_STOP: &str = "replace_not_confirmed";

/// A refused replacement that is not a refusal of this computer (T-338): `404` (the chosen device is gone or revoked) or
/// `409` (its hardware does not match), without one of the refusal codes that apply to any registration
/// (`hardware_in_use`, `device_limit`, `enrollment_refused`...). This computer then registers as a new device.
pub fn replace_refused(e: &anyhow::Error) -> bool {
    e.downcast_ref::<VaultError>()
        .is_some_and(|v| (v.status == 404 || v.status == 409) && enrollment_refusal_message(&v.code).is_none())
}

/// Plain words for the server's enrollment refusals. Never more than the server says.
pub fn enrollment_refusal_message(code: &str) -> Option<&'static str> {
    Some(match code {
        "hardware_in_use" => "This computer is already registered to another Vouch Compute account. Remove it from that account first (Devices on the web, signed in to the other account), then try again here. Only one account can use a computer.",
        "device_limit" => "Your account has reached its device limit. Verify your identity on the web, or remove a device you no longer use, then try again.",
        "enrollment_refused" => "Vouch Compute can't register this computer. If you think this is a mistake, contact support.",
        "consent_required" => hwids::REFUSED_MESSAGE,
        // vault 422 (T-213): a macOS/Windows software key reported fewer than two medium identifiers
        "hw_ids_required" => "This computer did not report enough hardware details to register.",
        // vault 422: this computer type cannot be registered yet (server setting), or a malformed hardware blob
        "attestation_invalid" => "This computer can't be registered for paid work right now.",
        _ => return None,
    })
}

impl Agent {
    pub fn new(data_dir: PathBuf, cfg: Config) -> anyhow::Result<Arc<Self>> {
        Self::with_platform(data_dir, cfg, Arc::new(platform::read))
    }

    /// `platform` supplies OS readings (tests inject fakes).
    pub fn with_platform(
        data_dir: PathBuf,
        cfg: Config,
        platform: Arc<dyn Fn() -> Readings + Send + Sync>,
    ) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(&data_dir)?;
        let sim_idle_s: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
        let platform: Arc<dyn Fn() -> Readings + Send + Sync> = if cfg.allow_insecure_dev() {
            let sim = sim_idle_s.clone();
            Arc::new(move || {
                let mut r = platform();
                if let Some(idle) = *sim.lock().unwrap() {
                    r.idle_s = Some(idle);
                }
                r
            })
        } else {
            platform
        };
        let state = State::load(&data_dir);
        let key = identity::load_or_create(&data_dir, cfg.prefer_tpm && !state.software_key, state.tpm_key_name.as_deref())?;
        if state.device_key_id.as_deref().is_some_and(|k| k != key.device_key_id()) {
            tracing::warn!("device key changed since enrollment: re-enrollment needed");
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            // Servers close idle keep-alive connections (uvicorn after 5 s, the device-code poll interval): drop
            // pooled connections first so a request never goes out on a socket the server already closed.
            .pool_idle_timeout(Duration::from_secs(4))
            .user_agent(concat!("vouch-core/", env!("CARGO_PKG_VERSION")))
            .build()?;
        // The account server's own client: its answers decide sign-in and, since T-336, whether this device's identity
        // is forgotten, so they must come from that host only (no redirects, https outside dev builds).
        let vault_http = vault_http_client(
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(120))
                .pool_idle_timeout(Duration::from_secs(4)),
        )?;
        let registry = Arc::new(Registry::new(data_dir.join("models"), cfg.model_cache_gb));
        // Windows: a job's read access to its directories ends with the job; remove any that a crash left behind
        if cfg!(windows) {
            let mut dirs: Vec<PathBuf> =
                std::fs::read_dir(data_dir.join("models")).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
            dirs.extend(cfg.ort_pack_dir());
            if !dirs.is_empty() {
                pool_sandbox::revoke_stale_grants(&dirs);
            }
        }
        let runner = Arc::new(RunnerClient {
            exe: cfg.runner_exe(),
            memory_limit_bytes: 8 << 30,
            ort_pack_dir: cfg.ort_pack_dir(),
            // macOS: only when the runner itself reports a Metal build (pool-runner's `metal` feature is the one switch)
            metal_gpu: cfg.use_gpu && crate::runner_client::runner_supports_metal(&cfg.runner_exe()),
            warm: Default::default(),
        });
        let (decision_tx, _) = watch::channel(Decision::Pause(crate::governor::PauseReason::UserActive));
        let (settings_tx, _) = watch::channel(state.settings.clone());
        let (stop_tx, _) = watch::channel(0u64);
        let status = Arc::new(StatusHub::default());
        let connection = if state.device_id.is_some() && state.device_key_id.as_deref() == Some(&key.device_key_id()) {
            Connection::Connecting
        } else if state.refresh_token_sealed.is_some() {
            Connection::NotEnrolled
        } else {
            Connection::NotSignedIn
        };
        status.update(|s| s.connection = connection);
        Ok(Arc::new(Self {
            vault: VaultClient::new(&cfg.vault_url, &cfg.oauth_client_id, vault_http),
            data_dir,
            cfg,
            state: Mutex::new(state),
            key: RwLock::new(key),
            http,
            registry,
            runner,
            status,
            decision_tx,
            settings_tx,
            stop_tx,
            access: Mutex::new(None),
            signin: Mutex::new(SignIn::Idle),
            platform,
            hw_collector: Mutex::new(hwids::os_collector()),
            seen_nonces: Arc::new(Mutex::new(VecDeque::new())),
            lease_nonces: Arc::new(NonceBook::default()),
            worked_ms: Arc::new(AtomicU64::new(0)),
            wake: tokio::sync::Notify::new(),
            sim_idle_s,
            enroll_gen: watch::channel(0u64).0,
            enroll_lock: tokio::sync::Mutex::new(()),
            refresh_lock: tokio::sync::Mutex::new(()),
            refresh_failure: Mutex::new(None),
        }))
    }

    /// Replace the hardware-identifier collector (tests use fixtures with sentinel values).
    pub fn set_hw_collector(&self, c: hwids::Collector) {
        *self.hw_collector.lock().unwrap() = c;
    }

    pub fn key_storage(&self) -> KeyStorage {
        self.key().storage()
    }

    pub fn key(&self) -> Arc<dyn DeviceKey> {
        self.key.read().unwrap().clone()
    }

    pub fn device_id(&self) -> Option<String> {
        let s = self.state.lock().unwrap();
        match (&s.device_id, &s.device_key_id) {
            (Some(id), Some(k)) if *k == self.key().device_key_id() => Some(id.clone()),
            _ => None,
        }
    }

    fn save(&self) {
        let _ = self.try_save();
    }

    /// Save the state; `false` (logged) when it could not be written.
    fn try_save(&self) -> bool {
        match self.state.lock().unwrap().save(&self.data_dir) {
            Ok(()) => true,
            Err(e) => {
                tracing::error!("saving state: {e}");
                false
            }
        }
    }

    pub fn state_snapshot(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    pub fn settings(&self) -> Settings {
        self.state.lock().unwrap().settings.clone()
    }

    pub fn set_settings(&self, s: Settings) -> Settings {
        let s = s.sanitized();
        self.state.lock().unwrap().settings = s.clone();
        self.save();
        self.settings_tx.send_replace(s.clone());
        s
    }

    /// Mark this device as enrolled (used by tests and after registration).
    pub fn set_enrollment(&self, device_id: &str, trust_ceiling: &str) {
        {
            let mut st = self.state.lock().unwrap();
            st.device_id = Some(device_id.into());
            st.device_key_id = Some(self.key().device_key_id());
            st.trust_ceiling = Some(trust_ceiling.into());
            st.removed_by_server = false;
        }
        self.save();
        self.status.update(|s| s.connection = Connection::Connecting);
        self.wake.notify_waiters();
    }

    // ------------------------------------------------------------------ governor

    async fn governor_loop(self: Arc<Self>) {
        let mut g = Governor::new();
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        loop {
            tick.tick().await;
            let r = (self.platform)();
            let day = local_day();
            let worked_s = {
                let mut st = self.state.lock().unwrap();
                let add = self.worked_ms.swap(0, Ordering::Relaxed) / 1000;
                if st.worked_day != day {
                    st.worked_day = day;
                    st.worked_today_s = 0;
                }
                st.worked_today_s += add;
                st.worked_today_s
            };
            let settings = self.settings_tx.borrow().clone();
            let d = g.decide(&settings, &platform::to_inputs(&r, now_ms(), worked_s));
            if *self.decision_tx.borrow() != d {
                tracing::info!("governor: {d:?}");
                self.decision_tx.send_replace(d);
            }
            self.status.update(|s| s.decision = d);
        }
    }

    // ------------------------------------------------------------------ trust + session loop

    async fn trusted_keyset(&self) -> anyhow::Result<trust::TrustedKeySet> {
        let bytes = self.vault.keyset().await?;
        let roots = trust::trust_roots().map_err(|e| anyhow::anyhow!("{e}"))?;
        let min = self.state.lock().unwrap().keyset_max_version;
        let ks = trust::verify_keyset(&bytes, &roots, min).map_err(|e| match e {
            // signed, but by no root this app has: an update brings the right keys
            pool_proto::Error::BadSignature => anyhow::Error::new(UntrustedKeySet(e)),
            // unreadable (a captive portal, a proxy, a cut download) or a rollback: not fixed by an update
            other => anyhow::anyhow!("the server's KeySet was refused: {other}"),
        })?;
        if ks.keyset.version > min {
            self.state.lock().unwrap().keyset_max_version = ks.keyset.version;
            self.save();
        }
        Ok(ks)
    }

    async fn session_loop(self: Arc<Self>) {
        let mut attempt: u32 = 0;
        loop {
            let Some(device_id) = self.device_id() else {
                self.wake.notified().await;
                continue;
            };
            self.status.update(|s| {
                s.connection = Connection::Connecting;
                s.reconnect_in_s = None;
            });
            // this attempt's own failure, for the log line below (`last_error` may still hold an older one)
            let mut failure: Option<String> = None;
            let end = match self.trusted_keyset().await {
                Err(e) => {
                    let untrusted = e.downcast_ref::<UntrustedKeySet>().is_some();
                    tracing::warn!("job server not contacted: fetching or checking the signing keys failed: {e:#}");
                    failure = Some(e.to_string());
                    self.status.update(|s| {
                        s.last_error = Some(e.to_string());
                        s.connect_problem = untrusted.then_some(ConnectProblem::UntrustedKeys);
                    });
                    SessionEnd::Reconnect(None)
                }
                Ok(ks) => {
                    self.status.update(|s| s.connect_problem = None);
                    self.registry.load_index(&ks);
                    match session::connect(&self.cfg).await {
                        Err(e) => {
                            tracing::warn!("could not connect to the job server at {}: {e:#}", self.cfg.engine_ws_url);
                            failure = Some(format!("connect: {e}"));
                            self.status.update(|s| s.last_error = Some(format!("connect: {e}")));
                            SessionEnd::Reconnect(None)
                        }
                        Ok((ws, edge)) => {
                            let key = self.key();
                            let deps = Arc::new(session::Deps {
                                cfg: self.cfg.clone(),
                                me: NodeIdentity { device_id: device_id.clone(), device_key_id: key.device_key_id() },
                                key,
                                keyset: ks,
                                registry: self.registry.clone(),
                                runner: self.runner.clone(),
                                http: self.http.clone(),
                                status: self.status.clone(),
                                decision_rx: self.decision_tx.subscribe(),
                                settings_rx: self.settings_tx.subscribe(),
                                stop_rx: self.stop_tx.subscribe(),
                                seen_nonces: self.seen_nonces.clone(),
                                lease_nonces: self.lease_nonces.clone(),
                                platform: self.platform.clone(),
                                worked_ms: self.worked_ms.clone(),
                                perf: {
                                    let me = Arc::downgrade(&self);
                                    Arc::new(move |u| {
                                        if let Some(a) = me.upgrade() {
                                            a.record_performance(u);
                                        }
                                    })
                                },
                            });
                            let end = session::run(deps, ws, edge).await;
                            // Only a session that reached Welcome resets the backoff. A server that
                            // closes before the Challenge (1013 "busy") now gets exponential backoff instead of a
                            // reconnect every 1-2 s.
                            if self.status.get().connection == Connection::Connected {
                                attempt = 0;
                            }
                            end
                        }
                    }
                }
            };
            match failure {
                Some(err) => tracing::info!("session ended: {end:?}; reason: {err}"),
                None => tracing::info!("session ended: {end:?}"),
            }
            // T-336: a refused session is only a trigger; the account server decides whether the device is gone. If it
            // is, the dead identity is forgotten and this loop waits for a new registration instead of retrying forever.
            if matches!(end, SessionEnd::AuthFailed | SessionEnd::Revoked) && self.forget_if_removed(&device_id).await {
                attempt = 0;
                continue;
            }
            let wait = match end {
                SessionEnd::Reconnect(Some(d)) => d,
                SessionEnd::Reconnect(None) | SessionEnd::ProtocolError(_) => {
                    if let SessionEnd::ProtocolError(e) = &end {
                        self.status.update(|s| s.last_error = Some(e.clone()));
                    }
                    attempt = attempt.saturating_add(1);
                    backoff(attempt)
                }
                SessionEnd::AuthFailed => {
                    self.status.update(|s| s.connection = Connection::AuthFailed);
                    attempt = attempt.saturating_add(1);
                    backoff(attempt).max(Duration::from_secs(60))
                }
                SessionEnd::UpdateRequired => {
                    self.status.update(|s| s.connection = Connection::UpdateRequired);
                    self.wake.notified().await;
                    continue;
                }
                SessionEnd::Revoked => {
                    // 2.1.0: a pause by Vouch Compute also ends sessions and can be lifted later, so a revoked
                    // session is retried slowly; a really revoked key is refused at Hello (AUTH_FAILED).
                    self.status.update(|s| s.connection = Connection::Revoked);
                    attempt = attempt.saturating_add(1);
                    backoff(attempt).max(Duration::from_secs(600))
                }
                SessionEnd::DoNotReconnect => {
                    self.status.update(|s| s.connection = Connection::Offline);
                    self.wake.notified().await;
                    continue;
                }
                SessionEnd::Stopped => continue,
            };
            if !matches!(self.status.get().connection, Connection::AuthFailed | Connection::Revoked) {
                self.status.update(|s| s.connection = Connection::Offline);
            }
            self.status.update(|s| {
                s.reconnect_in_s = Some(wait.as_secs());
                s.reconnect_attempts = attempt;
            });
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = self.wake.notified() => {}
            }
        }
    }

    /// Weekly hardware-identifier reports: checked every 15 minutes; the schedule is in `state.json`, so it
    /// survives restarts.
    async fn hw_report_loop(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(15 * 60));
        loop {
            tick.tick().await;
            if let Err(e) = self.hw_report_tick().await {
                tracing::warn!("hardware identifier report: {e}");
            }
        }
    }

    pub async fn run(self: Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move { me.resume_enrollment().await });
        let g = tokio::spawn(self.clone().governor_loop());
        let s = tokio::spawn(self.clone().session_loop());
        let h = tokio::spawn(self.clone().hw_report_loop());
        let _ = tokio::join!(g, s, h);
    }

    // ------------------------------------------------------------------ sign-in and enrollment

    /// A valid access token for the account reads (estimate, earnings, wallets, device view). The node session never
    /// needs it: it signs in with the device key.
    pub async fn access_token(&self) -> anyhow::Result<String> {
        if let Some(t) = self.cached_access_token() {
            return Ok(t);
        }
        let waited_from = now_ms();
        let signed_in_before = self.state.lock().unwrap().refresh_token_sealed.is_some();
        // One refresh at a time. vault rotates the refresh token on every use and treats a used one coming back as
        // theft (the whole sign-in is revoked), so two concurrent refreshes with the same token sign the user out.
        let _one = self.refresh_lock.lock().await;
        if let Some(t) = self.cached_access_token() {
            return Ok(t); // refreshed by the caller we waited for
        }
        // the caller we waited for failed: share its answer instead of trying again one after the other
        if let Some((at, msg)) = self.refresh_failure.lock().unwrap().clone() {
            if at >= waited_from {
                return Err(anyhow::anyhow!(msg));
            }
        }
        let Some(sealed) = self.state.lock().unwrap().refresh_token_sealed.clone() else {
            // forgotten by the caller we waited for (refused): the same typed answer for every waiting read
            return Err(if signed_in_before { SignInExpired.into() } else { anyhow::anyhow!("not signed in") });
        };
        // A token that can't be unsealed: kept (a passing failure, e.g. the Windows profile not loaded yet, must not
        // delete a good sign-in); signing in again replaces it.
        let Some(rt) = unseal_b64(&sealed).ok().and_then(|b| String::from_utf8(b).ok()) else {
            tracing::warn!("the saved sign-in can't be read on this computer right now");
            return Err(SignInExpired.into());
        };
        let tokens = match self.vault.refresh(&rt).await {
            Ok(t) => t,
            // RFC 6749 section 5.2: an expired, revoked or unknown refresh token is `invalid_grant` (400, some servers
            // 401). Other refusals (`invalid_client`, `invalid_request`: a server or proxy problem) keep the sign-in.
            Err(e) if e.downcast_ref::<VaultError>().is_some_and(|v| (v.status == 400 || v.status == 401) && v.code == "invalid_grant") => {
                let detail = e.downcast_ref::<VaultError>().map(|v| v.message.clone()).unwrap_or_default();
                tracing::warn!("the saved sign-in was refused ({e}; {detail}): sign in again");
                // Forget it, so the app offers "Sign in" instead of failing every read; a registered device keeps its
                // registration and its node session (those use the device key, never this token). Only if it is still
                // the saved one: a sign-in that finished meanwhile is never erased.
                self.forget_sign_in_if(&sealed);
                *self.refresh_failure.lock().unwrap() = Some((now_ms(), SignInExpired.to_string()));
                return Err(SignInExpired.into());
            }
            Err(e) => {
                *self.refresh_failure.lock().unwrap() = Some((now_ms(), e.to_string()));
                return Err(e);
            }
        };
        // a sign-out or a new sign-in while this refresh ran wins: its result is not saved
        if self.state.lock().unwrap().refresh_token_sealed.as_deref() != Some(sealed.as_str()) {
            anyhow::bail!("the sign-in changed while it was being renewed");
        }
        self.store_tokens(&tokens);
        Ok(tokens.access_token)
    }

    /// [`Self::forget_sign_in`], only while `sealed` is still the saved refresh token.
    fn forget_sign_in_if(&self, sealed: &str) {
        if self.state.lock().unwrap().refresh_token_sealed.as_deref() == Some(sealed) {
            self.forget_sign_in();
        }
    }

    fn cached_access_token(&self) -> Option<String> {
        self.access.lock().unwrap().clone().filter(|(_, exp)| *exp > now_ms() + 30_000).map(|(t, _)| t)
    }

    fn store_tokens(&self, t: &crate::vault::Tokens) {
        *self.access.lock().unwrap() = Some((t.access_token.clone(), now_ms() + t.expires_in * 1000));
        if let Some(rt) = &t.refresh_token {
            if let Ok(sealed) = seal_b64(rt.as_bytes()) {
                self.state.lock().unwrap().refresh_token_sealed = Some(sealed);
                self.save();
            }
        }
    }

    pub fn signin_state(&self) -> SignIn {
        self.signin.lock().unwrap().clone()
    }

    fn set_signin(&self, s: SignIn) {
        *self.signin.lock().unwrap() = s;
    }

    /// Start the RFC 8628 flow; the app shows the code and opens the browser (sign-in and second factor there).
    pub async fn signin_start(self: &Arc<Self>) -> anyhow::Result<SignIn> {
        // an enrollment still running (resumed at start) must not overwrite the new sign-in's code
        self.enroll_gen.send_modify(|g| *g += 1);
        self.clear_removed_note();
        let dc: DeviceCode = self.vault.device_authorization(&crate::vault::DeviceLinkInfo::this_device()).await?;
        let st = SignIn::Pending {
            user_code: dc.user_code.clone(),
            verification_uri: dc.verification_uri.clone(),
            verification_uri_complete: dc.verification_uri_complete.clone(),
            expires_at_ms: now_ms() + dc.expires_in * 1000,
        };
        self.set_signin(st.clone());
        let me = self.clone();
        tokio::spawn(async move {
            let mut interval = dc.interval.max(1);
            let deadline = now_ms() + dc.expires_in * 1000;
            let result: anyhow::Result<()> = async {
                loop {
                    tokio::time::sleep(Duration::from_secs(interval)).await;
                    if now_ms() > deadline {
                        return Err(SignInCodeExpired.into());
                    }
                    // a transient network error (the server restarting, a dropped connection) is not a failed sign-in:
                    // keep polling until the code expires
                    let poll = match me.vault.poll_token(&dc.device_code).await {
                        Ok(p) => p,
                        Err(e) if e.downcast_ref::<reqwest::Error>().is_some() => {
                            tracing::warn!("device-code poll failed, retrying: {e}");
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    match poll {
                        TokenPoll::Pending => {}
                        TokenPoll::SlowDown => interval += 5,
                        TokenPoll::Denied => return Err(SignInDeclined.into()),
                        TokenPoll::Expired => return Err(SignInCodeExpired.into()),
                        TokenPoll::Ok(t) => {
                            me.store_tokens(&t);
                            break;
                        }
                    }
                }
                me.status.update(|s| s.connection = Connection::NotEnrolled);
                Ok(())
            }
            .await;
            match result {
                Ok(()) => {
                    // T-336: a registered device whose session is being refused is checked again now that the
                    // account server can be asked (the session loop is sleeping out its back-off)
                    me.wake.notify_waiters();
                    me.continue_enrollment(None).await
                }
                Err(e) => {
                    tracing::warn!("sign-in failed: {e:#}");
                    me.set_signin(signin_failed(&e))
                }
            }
        });
        Ok(st)
    }

    fn consent_given(&self) -> bool {
        self.state.lock().unwrap().hw_consent.as_ref().is_some_and(|c| c.accepted)
    }

    /// The next enrollment step after sign-in or a user choice: consent, then "is this a reinstall?", then register.
    /// `choice`: `None` = not asked yet; `Some(None)` = a new computer; `Some(Some(id))` = replaces that device.
    ///
    /// A new call supersedes an attempt still running. Every outcome is a state the app can show, never a silent wait:
    /// the steps before the registration request have a time limit, the request itself is bounded by the HTTP client's
    /// timeout, and a sign-in the server no longer accepts sends the user back to sign-in.
    pub async fn continue_enrollment(&self, choice: Option<Option<String>>) {
        let mut my = 0;
        self.enroll_gen.send_modify(|g| {
            *g += 1;
            my = *g;
        });
        let _one = self.enroll_lock.lock().await;
        if *self.enroll_gen.borrow() != my {
            return; // superseded while the previous attempt finished
        }
        // an attempt the user (or a sign-in, or the consent) started: the saved stop no longer applies
        self.set_enroll_stop(None);
        if self.device_id().is_some() {
            return self.set_signin_if(my, SignIn::Done);
        }
        if !self.consent_given() {
            return self.set_signin_if(my, SignIn::ConsentRequired);
        }
        if self.state.lock().unwrap().refresh_token_sealed.is_none() {
            self.status.update(|s| s.connection = Connection::NotSignedIn);
            return self.set_signin_if(my, SignIn::Idle);
        }
        self.set_signin_if(my, SignIn::Enrolling);
        let prepared = self
            .guarded(my, async {
                self.access_token().await?;
                let replaces = match choice {
                    Some(c) => c,
                    None => match self.replace_candidates().await {
                        Ok(c) if !c.is_empty() => return Ok(Err(c)),
                        Ok(_) => None,
                        Err(e) => {
                            tracing::warn!("could not list this account's devices: {e}");
                            None
                        }
                    },
                };
                let p = self.prepare_enrollment(replaces.as_deref()).await?;
                Ok(Ok((p, replaces)))
            })
            .await;
        let (prepared, replaces) = match prepared {
            Ok(Ok(p)) => p,
            Ok(Err(candidates)) => return self.set_signin_if(my, SignIn::ChooseReplace { candidates }),
            Err(e) => return self.enrollment_failed(my, &e),
        };
        if *self.enroll_gen.borrow() != my {
            return; // cancelled after the last step: nothing was sent
        }
        // From here the request goes out and runs to its end (the HTTP client's own timeout), so a registration the
        // server made is always saved. "Start over" waits for it (`reset_signin`).
        let result = match self.submit_enrollment(prepared).await {
            // T-338: the server did not accept this computer as the chosen device (a revoked device, or one whose
            // hardware does not match). It is still this user's computer, so it registers as a new device at once,
            // without asking: the server still refuses a true duplicate with `hardware_in_use`. Once per attempt.
            Err(e) if replaces.is_some() && replace_refused(&e) => {
                tracing::info!("the server did not accept this computer as the chosen device ({e}): registering it as a new device");
                match self.guarded(my, self.prepare_enrollment(None)).await {
                    Ok(p) if *self.enroll_gen.borrow() == my => self.submit_enrollment(p).await,
                    Ok(_) => return, // cancelled after the last step: nothing more was sent
                    Err(e) => Err(e),
                }
            }
            r => r,
        };
        match result {
            Ok(()) => self.set_signin_if(my, SignIn::Done),
            Err(e) => self.enrollment_failed(my, &e),
        }
    }

    /// Run `fut` (the steps before anything is registered) unless attempt `my` is cancelled or superseded, within
    /// [`ENROLL_STEP_TIMEOUT`].
    async fn guarded<T>(&self, my: u64, fut: impl std::future::Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
        let mut rx = self.enroll_gen.subscribe();
        let cancelled = async move {
            while *rx.borrow_and_update() == my {
                if rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            r = tokio::time::timeout(ENROLL_STEP_TIMEOUT, fut) => r.unwrap_or_else(|_| Err(NoAnswer.into())),
            () = cancelled => Err(EnrollCancelled.into()),
        }
    }

    /// Set the sign-in state only while attempt `my` is the current one. The check and the write happen under the
    /// sign-in lock, and [`Self::cancel_enrollment`] bumps the attempt before it takes that lock, so a cancelled attempt
    /// can never leave "enrolling" behind.
    fn set_signin_if(&self, my: u64, s: SignIn) {
        let mut cur = self.signin.lock().unwrap();
        if *self.enroll_gen.borrow() == my {
            *cur = s;
        }
    }

    /// The saved reason enrollment stopped (`state.enroll_stop`): "cancelled" or a server refusal code.
    fn set_enroll_stop(&self, stop: Option<&str>) {
        let changed = {
            let mut st = self.state.lock().unwrap();
            let new = stop.map(str::to_string);
            let changed = st.enroll_stop != new;
            st.enroll_stop = new;
            changed
        };
        if changed {
            self.save();
        }
    }

    /// The state an enrollment failure leaves, in plain words.
    fn enrollment_failed(&self, my: u64, e: &anyhow::Error) {
        if e.downcast_ref::<EnrollCancelled>().is_some() || *self.enroll_gen.borrow() != my {
            return;
        }
        if e.downcast_ref::<SignInExpired>().is_some() {
            // this computer has no device id here, so nothing of a registered device is touched
            self.forget_sign_in();
            return self.set_signin_if(my, SignIn::error_code("signin_expired", &SignInExpired.to_string()));
        }
        tracing::warn!("enrollment failed: {e:#}");
        let s = match e.downcast_ref::<VaultError>() {
            Some(v) if enrollment_refusal_message(&v.code).is_some() => {
                SignIn::Blocked { code: v.code.clone(), message: enrollment_refusal_message(&v.code).unwrap_or_default().into() }
            }
            _ if e.downcast_ref::<NoAnswer>().is_some() => SignIn::error_code("no_answer", NO_ANSWER),
            _ => SignIn::error_code("enrollment_failed", &e.to_string()),
        };
        // a refusal is remembered, so the next start shows it instead of asking the server again on its own
        if let SignIn::Blocked { code, .. } = &s {
            self.set_enroll_stop(Some(code));
        }
        self.set_signin_if(my, s);
    }

    /// At start: a computer that is signed in but not registered picks up where it stopped. The sign-in state in memory
    /// does not survive a restart, so without this the app would show a step as running that nothing runs (T-225: an
    /// update over a 0.1.0 install whose enrollment the server refused before Macs could enroll).
    /// * nothing saved (an older version, or the app closed mid-way): enrollment runs again;
    /// * the user cancelled: nothing is sent, the app offers "Register this computer";
    /// * the server refused: the refusal is shown again, with "Try again"; nothing is sent on its own;
    /// * a refused replacement saved by an older version (`replace_not_confirmed`, T-338): not a refusal of this
    ///   computer, so it is cleared and enrollment runs again with a fresh list of devices.
    pub async fn resume_enrollment(&self) {
        let (signed_in, registered_before, stop) = {
            let st = self.state.lock().unwrap();
            (st.refresh_token_sealed.is_some(), st.device_id.is_some(), st.enroll_stop.clone())
        };
        if !signed_in || self.device_id().is_some() || !matches!(self.signin_state(), SignIn::Idle) {
            return;
        }
        if registered_before {
            // registered with a key this computer no longer has: the user decides, nothing is sent on its own
            return self.set_signin(SignIn::error_code("key_changed", KEY_CHANGED));
        }
        match stop.as_deref() {
            None => {
                tracing::info!("signed in but not registered: resuming enrollment");
                self.continue_enrollment(None).await;
            }
            Some("cancelled") => {}
            Some(REPLACE_NOT_CONFIRMED_STOP) => {
                tracing::info!("an older version saved a refused replacement: enrolling this computer again");
                self.set_enroll_stop(None);
                self.continue_enrollment(None).await;
            }
            Some(code) => self.set_signin(SignIn::Blocked {
                code: code.into(),
                message: enrollment_refusal_message(code).unwrap_or("").into(),
            }),
        }
    }

    /// "Cancel" or "Back" while registering: the running attempt stops before it sends anything more, and its late result
    /// is ignored. A registration request already sent still completes, so a device the server registered is never lost.
    /// Remembered, so the next start does not register on its own.
    pub fn cancel_enrollment(&self) -> SignIn {
        self.enroll_gen.send_modify(|g| *g += 1);
        let was_running = {
            let mut cur = self.signin.lock().unwrap();
            let running = matches!(*cur, SignIn::Enrolling | SignIn::ChooseReplace { .. });
            if running {
                *cur = SignIn::Idle;
            }
            running
        };
        if was_running && self.device_id().is_none() {
            self.set_enroll_stop(Some("cancelled"));
        }
        self.signin_state()
    }

    /// "Start over" on a computer that is not registered: forget the saved sign-in and the enrollment progress, so the
    /// user signs in again (possibly to another account). A registration request already sent is waited for first: if
    /// the server registered this computer, it keeps everything and this is refused ("Sign out" and "Remove this device"
    /// are the actions there). The device key and the hardware consent stay.
    pub async fn reset_signin(&self) -> anyhow::Result<()> {
        self.cancel_enrollment();
        let _one = self.enroll_lock.lock().await;
        if self.device_id().is_some() {
            anyhow::bail!("This computer is registered, so it keeps its sign-in. Use Sign out or Remove this device in Settings.");
        }
        self.forget_sign_in();
        self.set_enroll_stop(None);
        self.set_signin(SignIn::Idle);
        tracing::info!("start over: the saved sign-in of this unregistered computer was cleared");
        Ok(())
    }

    /// Drop the access token and the saved refresh token.
    fn forget_sign_in(&self) {
        *self.access.lock().unwrap() = None;
        self.state.lock().unwrap().refresh_token_sealed = None;
        self.save();
        if self.device_id().is_none() {
            self.status.update(|s| s.connection = Connection::NotSignedIn);
        }
    }

    /// Own, non-revoked devices with this OS: the ones this computer may be a reinstall of (the server confirms by a
    /// strong hardware match, so a wrong choice is refused, never applied). T-336: devices the server can never let an
    /// app registration replace are not offered ([`replace_candidates_from`]). With no candidate left, this computer
    /// registers as a new device directly.
    async fn replace_candidates(&self) -> anyhow::Result<Vec<ReplaceCandidate>> {
        let token = self.access_token().await?;
        let v = self.vault.devices(&token).await?;
        Ok(replace_candidates_from(&v, platform::os_name()))
    }

    // ------------------------------------------------------------------ hardware identifiers

    /// The consent text the app shows, its version and hash, and what the user decided.
    pub fn hw_consent_view(&self) -> Value {
        let c = self.state.lock().unwrap().hw_consent.clone();
        json!({
            "kind": "hw_identifiers",
            "version": hwids::CONSENT_VERSION,
            "text": hwids::CONSENT_TEXT,
            "text_sha256": hwids::consent_text_sha256(),
            "decision": c.map(|c| if c.accepted { "accepted" } else { "refused" }),
            "refused_message": hwids::REFUSED_MESSAGE,
        })
    }

    /// Record the user's decision. `text_sha256` must be the hash of the text the app showed (this exact version).
    /// Refusing (or withdrawing) stops all reports; enrollment stays blocked until the user accepts.
    pub async fn hw_consent_set(&self, accept: bool, text_sha256: &str) -> anyhow::Result<Value> {
        if text_sha256 != hwids::consent_text_sha256() {
            anyhow::bail!("the consent text changed; show the current text again");
        }
        self.state.lock().unwrap().hw_consent =
            Some(HwConsent { accepted: accept, version: hwids::CONSENT_VERSION.into(), text_sha256: text_sha256.into(), at_ms: now_ms() });
        self.save();
        if !accept && matches!(self.signin_state(), SignIn::ConsentRequired) {
            self.set_signin(SignIn::Blocked { code: "consent_refused".into(), message: hwids::REFUSED_MESSAGE.into() });
        }
        if accept && matches!(self.signin_state(), SignIn::ConsentRequired | SignIn::Blocked { .. }) && self.device_id().is_none() {
            self.continue_enrollment(None).await;
        }
        Ok(self.hw_consent_view())
    }

    /// Collect and sign `HwIdentifiers` for `device_id` with `key` (raw values stay in this function's memory).
    fn signed_hw_ids(&self, device_id: &str, key: &dyn DeviceKey) -> anyhow::Result<String> {
        if !self.consent_given() {
            anyhow::bail!("no hardware-identifier consent");
        }
        let collector = self.hw_collector.lock().unwrap().clone();
        let raw = collector();
        let ek = key.tpm().and_then(|t| t.ek_public().ok()).map(|ek| identity::attest::ek_pub_sha256(&ek));
        let ids = hwids::build(&raw, device_id, ek, crate::clock::server_now_ms());
        tracing::info!("hardware identifiers: {} NIC(s), {} GPU(s), {} VM indicator(s)", ids.nics.len(), ids.gpu_uuids.len(), ids.vm_indicators.len());
        hwids::sign(&ids, key)
    }

    /// Send the weekly report when it is due. Returns whether a report was sent.
    pub async fn hw_report_tick(&self) -> anyhow::Result<bool> {
        let (last_sent, last_attempt) = {
            let st = self.state.lock().unwrap();
            (st.hw_report_last_sent_ms, st.hw_report_last_attempt_ms)
        };
        let Some(device_id) = self.device_id() else { return Ok(false) };
        if !hwids::report_due(self.consent_given(), true, last_sent, last_attempt, now_ms()) {
            return Ok(false);
        }
        self.state.lock().unwrap().hw_report_last_attempt_ms = Some(now_ms());
        self.save();
        let key = self.key();
        let hw = self.signed_hw_ids(&device_id, key.as_ref())?;
        self.vault.report_hw_ids(&device_id, &hw).await?;
        self.state.lock().unwrap().hw_report_last_sent_ms = Some(now_ms());
        self.save();
        tracing::info!("weekly hardware identifier report sent");
        Ok(true)
    }

    /// Register this device's key with the server. Needs the hardware-identifier consent.
    pub async fn enroll(&self, replaces_device_id: Option<&str>) -> anyhow::Result<()> {
        let p = self.prepare_enrollment(replaces_device_id).await?;
        self.submit_enrollment(p).await
    }

    /// Everything up to the registration request: challenge, key attestation, signed hardware identifiers. Nothing is
    /// registered and nothing is saved, so this part can be cancelled at any point.
    async fn prepare_enrollment(&self, replaces_device_id: Option<&str>) -> anyhow::Result<PreparedEnrollment> {
        if !self.consent_given() {
            return Err(VaultError { status: 0, code: "consent_required".into(), details: Value::Null, message: String::new() }.into());
        }
        let mut key = self.key();
        let token = self.access_token().await?;
        let dev = self.cfg.allow_insecure_dev();
        let mut att = self.enrollment_attestation(key.as_ref(), &token, dev).await?;
        // The TPM key that could not attest: deleted once the server has accepted the software key instead.
        let mut unused_tpm_key: Option<Arc<dyn DeviceKey>> = None;
        // CR-T213-01: never `tpm2` without a blob. A TPM that cannot attest enrolls this computer with a software
        // key and `none` instead: a capped device in Probation for good.
        if identity::needs_software_fallback(&att.format, att.blob.as_deref(), dev) {
            tracing::warn!("this TPM gave no tpm2 attestation: enrolling with a software key (capped, Probation tier)");
            // in memory only: the choice is saved once the server has accepted this key
            unused_tpm_key = Some(key.clone());
            key = identity::software_key(&self.data_dir)?;
            att = self.enrollment_attestation(key.as_ref(), &token, dev).await?;
        }
        let (ch, att_format, att_blob) = (att.challenge, att.format, att.blob);
        let sig = enroll_nonce_sig(&ch.challenge_id, &att.nonce, key.as_ref())?;
        let hw = platform::hw_claims();
        let mut hw_json = json!({ "os": hw.os, "arch": hw.arch, "cpu": hw.cpu, "ram_mb": hw.ram_mb,
            "key_storage": match key.storage() { KeyStorage::Tpm => "tpm2-platform", KeyStorage::SoftwareDev => "software-dev" } });
        if let Some(g) = hw.gpu {
            hw_json["gpu"] = json!(g);
        }
        if let Some(v) = hw.vram_mb {
            hw_json["vram_mb"] = json!(v);
        }
        // The device id is not known before registration: HwIdentifiers at enrollment carries the challenge id in
        // `device_id`; the weekly reports carry the real device id.
        let hw_ids = self.signed_hw_ids(&ch.challenge_id, key.as_ref())?;
        let mut body = json!({
            "challenge_id": ch.challenge_id,
            "public_key": pool_proto::keys::b64(&key.spki_der()),
            "key_attestation": { "format": att_format, "blob": att_blob },
            "nonce_sig": pool_proto::keys::b64(&sig),
            "hw_claims": hw_json,
            "agent_version": env!("CARGO_PKG_VERSION"),
            "os": platform::os_name(),
            "arch": platform::arch(),
            "hw_ids": hw_ids,
            "hw_consent": { "version": hwids::CONSENT_VERSION, "text_sha256": hwids::consent_text_sha256() },
        });
        if let Some(r) = replaces_device_id {
            body["replaces_device_id"] = json!(r);
        }
        Ok(PreparedEnrollment { key, unused_tpm_key, token, body })
    }

    /// Send the registration and save its result.
    async fn submit_enrollment(&self, p: PreparedEnrollment) -> anyhow::Result<()> {
        let PreparedEnrollment { key, unused_tpm_key, token, body } = p;
        let reg = self.vault.register_device(&token, &body).await?;
        if reg.device_key_id != key.device_key_id() {
            anyhow::bail!("vault registered a different key id");
        }
        {
            let mut st = self.state.lock().unwrap();
            st.hw_report_last_sent_ms = Some(now_ms());
            st.hw_report_last_attempt_ms = None;
            st.tpm_key_name = key.key_name().filter(|n| n.as_str() != crate::identity::TPM_KEY_NAME);
            // The key the server now knows decides which key loads at start: a software key (the TPM fallback above, or
            // a TPM that failed to open in `load_or_create`) keeps the TPM skipped from now on (CR-T213-01).
            st.software_key = key.storage() == KeyStorage::SoftwareDev;
        }
        *self.key.write().unwrap() = key.clone();
        self.set_enrollment(&reg.device_id, &reg.trust_ceiling);
        // Housekeeping (vault follow-up to CR-T215-01): the TPM is skipped from now on, so its unused key is deleted,
        // but only once `software_key` is safely on disk (else the next start would look for the TPM key again).
        if let Some(unused) = unused_tpm_key {
            if self.try_save() {
                identity::discard_unused_key(unused.as_ref(), key.as_ref());
            }
        }
        Ok(())
    }

    /// One enrollment challenge and the key attestation for `key` (contract 2.1.0; `tpm2` v2 for a TPM key).
    async fn enrollment_attestation(&self, key: &dyn DeviceKey, token: &str, dev: bool) -> anyhow::Result<EnrollmentAttestation> {
        // tpm2 v2: ask for a credential bound to this TPM's EK and AIK
        let publics = match identity::tpm_request(key, dev) {
            Some(Ok(p)) => Some(p),
            Some(Err(e)) => {
                tracing::warn!("this TPM cannot give its EK/AIK: {e}");
                None
            }
            None => None,
        };
        let ch = self.vault.enrollment_challenge(token, publics.as_ref().map(|p| (&p.ek_public[..], &p.aik_public[..]))).await?;
        let nonce: [u8; 32] = pool_proto::keys::b64_decode(&ch.nonce)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .try_into()
            .map_err(|_| anyhow::anyhow!("enrollment nonce must be 32 bytes"))?;
        let activation = match &ch.tpm_activation {
            Some(a) => Some(identity::attest::TpmActivation {
                credential_blob: pool_proto::keys::b64_decode(&a.credential_blob).map_err(|e| anyhow::anyhow!("{e}"))?,
                encrypted_secret: pool_proto::keys::b64_decode(&a.encrypted_secret).map_err(|e| anyhow::anyhow!("{e}"))?,
            }),
            None => None,
        };
        let att_ch = identity::ChallengeForAttestation { challenge_id: &ch.challenge_id, nonce: &nonce, tpm_activation: activation.as_ref() };
        let (format, blob) = identity::attestation(key, platform::os_name(), &att_ch, publics.as_ref(), dev);
        Ok(EnrollmentAttestation { challenge: ch, nonce, format: format.to_string(), blob })
    }

    pub fn sign_out(&self) {
        self.cancel_enrollment();
        *self.access.lock().unwrap() = None;
        {
            let mut st = self.state.lock().unwrap();
            st.refresh_token_sealed = None;
        }
        self.save();
        self.set_signin(SignIn::Idle);
        if self.device_id().is_none() {
            self.status.update(|s| s.connection = Connection::NotSignedIn);
        }
    }

    // ------------------------------------------------------------------ device control

    /// Sign a `DeviceControl` (fresh 16-byte nonce, current time) with the device's current key.
    pub fn device_control_cose(&self, action: &str) -> anyhow::Result<(String, Vec<u8>)> {
        let device_id = self.device_id().ok_or_else(|| anyhow::anyhow!("this computer is not registered"))?;
        let cose = sign_device_control(self.key().as_ref(), &device_id, action)?;
        Ok((device_id, cose))
    }

    /// "Pause on the server" / "Resume" / "Remove this device" from the app (no web session needed).
    pub async fn device_control(&self, action: &str) -> anyhow::Result<Value> {
        let (device_id, cose) = self.device_control_cose(action)?;
        match self.vault.device_control(&device_id, &cose).await {
            Ok(()) => {}
            Err(e) => {
                if let Some(v) = e.downcast_ref::<VaultError>() {
                    if v.code == "paused_by_tally" {
                        anyhow::bail!("This device was paused by Vouch Compute. Contact support to resume it.");
                    }
                }
                return Err(e);
            }
        }
        if action == "self_revoke" {
            self.wipe_local_identity()?;
        }
        Ok(json!({ "action": action, "done": true }))
    }

    /// After "Remove this device": delete the device key (TPM key / sealed file) and the device-link token, forget the
    /// enrollment, end the session, and start over with a fresh key (a later enrollment is a new device).
    pub fn wipe_local_identity(&self) -> anyhow::Result<()> {
        let old = self.key();
        old.destroy()?;
        *self.access.lock().unwrap() = None;
        {
            let mut st = self.state.lock().unwrap();
            st.device_id = None;
            st.device_key_id = None;
            st.trust_ceiling = None;
            st.refresh_token_sealed = None;
            st.hw_report_last_sent_ms = None;
            st.hw_report_last_attempt_ms = None;
            st.tpm_key_name = None;
            st.software_key = false;
            st.benchmark = None;
            st.performance.clear();
        }
        self.save();
        let fresh = identity::load_or_create(&self.data_dir, self.cfg.prefer_tpm, None)?;
        *self.key.write().unwrap() = fresh;
        self.stop_tx.send_modify(|n| *n += 1);
        self.set_signin(SignIn::Idle);
        self.status.update(|s| {
            s.connection = Connection::NotSignedIn;
            s.notices = Default::default();
        });
        self.wake.notify_waiters();
        tracing::info!("device removed: key and device-link token wiped");
        Ok(())
    }

    // ------------------------------------------------------------------ T-336: a device removed elsewhere

    /// Ask the account server whether `device_id` still exists. Only a positive answer about this very device counts:
    /// the request is the account's own authenticated read (`GET /v1/devices/{id}`, bearer token from the saved
    /// sign-in) over the account server's TLS connection. Nothing local and nothing from the job server decides it.
    pub async fn check_device_with_server(&self, device_id: &str) -> DeviceCheck {
        // belt and braces: release builds are pinned to the https host (`Config::pinned_to_release`)
        if !self.cfg.vault_url.starts_with("https://") && !self.cfg.allow_loopback_plaintext() {
            return DeviceCheck::Unknown("the account server is not reached over https".into());
        }
        let token = match self.access_token().await {
            Ok(t) => t,
            // not signed in, or the sign-in expired (`access_token` forgets a refused one, the device stays)
            Err(e) => return DeviceCheck::Unknown(format!("no sign-in to ask the account server with: {e}")),
        };
        match self.vault.device(&token, device_id).await {
            Ok(v) => {
                if v.get("device_id").and_then(Value::as_str) != Some(device_id) {
                    return DeviceCheck::Unknown("the account server answered about another device".into());
                }
                match v.get("status").and_then(Value::as_str) {
                    Some("revoked") => DeviceCheck::Removed,
                    Some(s) => DeviceCheck::Present(s.to_string()),
                    None => DeviceCheck::Unknown("the account server's answer has no status".into()),
                }
            }
            Err(e) => DeviceCheck::Unknown(e.to_string()),
        }
    }

    /// After a refused session (`AUTH_FAILED` at Hello, or a `REVOKED` goodbye): if the account server confirms
    /// that this device was removed, forget its identity ([`Self::forget_removed_device`]) and return `true`.
    pub async fn forget_if_removed(&self, device_id: &str) -> bool {
        match self.check_device_with_server(device_id).await {
            DeviceCheck::Removed => match self.forget_removed_device(device_id) {
                Ok(done) => done,
                Err(e) => {
                    tracing::error!("this device was removed on the server, but its identity could not be forgotten: {e:#}");
                    false
                }
            },
            DeviceCheck::Present(status) => {
                tracing::info!("session refused, but the account server lists this device as {status}: keeping it");
                false
            }
            DeviceCheck::Unknown(why) => {
                tracing::info!("session refused; the device's status could not be confirmed ({why}): keeping it");
                false
            }
        }
    }

    /// The device `device_id` no longer exists on the server: forget everything that identifies it, as "Keep downloaded
    /// models and settings" does at uninstall ([`State::settings_only`]): the device id, the device key (TPM key or
    /// sealed file), the sign-in, the consent and the benchmark. The settings, the KeySet floor and the downloaded
    /// models stay. The app then shows the signed-out screen with a note (`removed_by_server`). Returns `false` when
    /// this computer was registered again meanwhile (nothing is touched).
    fn forget_removed_device(&self, device_id: &str) -> anyhow::Result<bool> {
        if self.state.lock().unwrap().device_id.as_deref() != Some(device_id) {
            return Ok(false);
        }
        // The key first: if it cannot be deleted, the identity is kept and the next refused session tries again.
        let old = self.key();
        old.destroy()?;
        *self.access.lock().unwrap() = None;
        *self.refresh_failure.lock().unwrap() = None;
        {
            let mut st = self.state.lock().unwrap();
            let mut kept = st.settings_only();
            kept.removed_by_server = true;
            *st = kept;
        }
        self.save();
        let fresh = identity::load_or_create(&self.data_dir, self.cfg.prefer_tpm, None)?;
        *self.key.write().unwrap() = fresh;
        self.stop_tx.send_modify(|n| *n += 1);
        self.enroll_gen.send_modify(|g| *g += 1);
        self.set_signin(SignIn::Idle);
        self.status.update(|s| {
            s.connection = Connection::NotSignedIn;
            s.notices = Default::default();
            s.reconnect_in_s = None;
            s.reconnect_attempts = 0;
            s.last_error = None;
        });
        self.wake.notify_waiters();
        tracing::warn!("the account server says this device was removed: its identity was forgotten; sign in to add this computer as a new device");
        Ok(true)
    }

    /// The note about a device removed elsewhere is shown until the user signs in or registers again.
    fn clear_removed_note(&self) {
        let changed = std::mem::take(&mut self.state.lock().unwrap().removed_by_server);
        if changed {
            self.save();
        }
    }

    // ------------------------------------------------------------------ "Recover my account"

    /// Sign a `RecoveryProof` for the case code the user typed (shown by the web's `/recover`) and send it.
    /// Only ever started by the user.
    pub async fn recovery_prove(&self, code: &str) -> anyhow::Result<Value> {
        let device_id = self.device_id().ok_or_else(|| anyhow::anyhow!("this computer is not registered to an account"))?;
        let (case_id, challenge) = parse_recovery_code(code)?;
        let token = self.access_token().await?;
        let me = self.vault.me(&token).await?;
        let account_id = me.get("account_id").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("account unknown"))?.to_string();
        let p = pool_proto::objects::RecoveryProof { case_id: case_id.clone(), account_id, challenge, ts: crate::clock::server_now_ms() };
        pool_proto::objects::RecoveryProof::from_value(&p.to_value()).map_err(|e| anyhow::anyhow!("{e}"))?;
        let cose = pool_proto::cose::sign1(&p.to_value(), self.key().as_ref()).map_err(|e| anyhow::anyhow!("{e}"))?;
        self.vault.recovery_device_proof(&case_id, &device_id, &cose).await?;
        Ok(json!({ "sent": true, "message": "Done. The recovery waits 72 hours, and payouts stay frozen for 7 days after it completes. If this wasn't you, cancel it on the web." }))
    }

    // ------------------------------------------------------------------ "Repair device identity": vouched re-key

    /// Rotate the device key: the old key vouches for a new one (`pool/key-rotation/v1`, both sign), so the tier is
    /// kept. The new key's attestation follows the enrollment rules.
    pub async fn rotate_key(&self) -> anyhow::Result<Value> {
        let device_id = self.device_id().ok_or_else(|| anyhow::anyhow!("this computer is not registered"))?;
        let old = self.key();
        let new = identity::create_rotation_key(&self.data_dir, old.as_ref())?;
        let r: anyhow::Result<String> = async {
            let token = self.access_token().await?;
            let dev = self.cfg.allow_insecure_dev();
            let publics = identity::tpm_request(new.as_ref(), dev).and_then(Result::ok);
            let ch = self.vault.enrollment_challenge(&token, publics.as_ref().map(|p| (&p.ek_public[..], &p.aik_public[..]))).await?;
            let nonce: [u8; 32] = pool_proto::keys::b64_decode(&ch.nonce)
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .try_into()
                .map_err(|_| anyhow::anyhow!("nonce must be 32 bytes"))?;
            let activation = ch.tpm_activation.as_ref().and_then(|a| {
                Some(identity::attest::TpmActivation {
                    credential_blob: pool_proto::keys::b64_decode(&a.credential_blob).ok()?,
                    encrypted_secret: pool_proto::keys::b64_decode(&a.encrypted_secret).ok()?,
                })
            });
            let att_ch = identity::ChallengeForAttestation { challenge_id: &ch.challenge_id, nonce: &nonce, tpm_activation: activation.as_ref() };
            let (format, blob) = identity::attestation(new.as_ref(), platform::os_name(), &att_ch, publics.as_ref(), dev);
            // CR-T213-01: never `tpm2` without a blob. A rotation keeps the device's tier, so it is not downgraded to
            // a software key here: the rotation stops and the current key stays.
            if identity::needs_software_fallback(format, blob.as_deref(), dev) {
                anyhow::bail!("This computer's security chip could not certify the new key, so the key was not changed.");
            }
            let claims = pool_proto::objects::KeyRotationClaims {
                device_id: device_id.clone(),
                old_device_key_id: old.device_key_id(),
                new_device_key_id: new.device_key_id(),
            };
            let old_sig = pool_proto::cose::sign1(&claims.to_value(), old.as_ref()).map_err(|e| anyhow::anyhow!("{e}"))?;
            let new_sig = pool_proto::cose::sign1(&claims.to_value(), new.as_ref()).map_err(|e| anyhow::anyhow!("{e}"))?;
            let body = json!({
                "new_public_key": pool_proto::keys::b64(&new.spki_der()),
                "key_attestation": { "format": format, "blob": blob },
                "old_key_sig": pool_proto::keys::b64(&old_sig),
                "new_key_sig": pool_proto::keys::b64(&new_sig),
            });
            self.vault.rotate_key(&token, &device_id, &body).await
        }
        .await;
        let new_kid = match r {
            Ok(k) => k,
            Err(e) => {
                let _ = new.destroy();
                return Err(e);
            }
        };
        if new_kid != new.device_key_id() {
            let _ = new.destroy();
            anyhow::bail!("vault registered a different key id");
        }
        // the server revoked the old key: switch over, then wipe the old private key
        let committed = identity::commit_rotation_key(&self.data_dir, new.as_ref())?;
        {
            let mut st = self.state.lock().unwrap();
            st.device_key_id = Some(new_kid.clone());
            st.tpm_key_name = committed.key_name();
        }
        self.save();
        *self.key.write().unwrap() = committed;
        if old.storage() == KeyStorage::Tpm {
            let _ = old.destroy();
        }
        self.stop_tx.send_modify(|n| *n += 1);
        self.wake.notify_waiters();
        Ok(json!({ "device_key_id": new_kid }))
    }

    // ------------------------------------------------------------------ app-facing reads (read-only scopes)

    pub async fn estimate(&self) -> anyhow::Result<Value> {
        let id = self.device_id().ok_or_else(|| anyhow::anyhow!("device not enrolled"))?;
        self.vault.estimate(&self.access_token().await?, &id).await
    }
    pub async fn wallets(&self) -> anyhow::Result<Value> {
        self.vault.wallets(&self.access_token().await?).await
    }
    pub async fn earnings(&self) -> anyhow::Result<Value> {
        self.vault.earnings_summary(&self.access_token().await?).await
    }
    /// the server's `DeviceView` for this device, passed through the display field filter ([`crate::device_view`]). The
    /// reliability tier is shown as the server sent it and is never stored or computed here.
    pub async fn device_view(&self) -> anyhow::Result<Value> {
        let id = self.device_id().ok_or_else(|| anyhow::anyhow!("device not enrolled"))?;
        Ok(crate::device_view::for_app(&self.vault.device(&self.access_token().await?, &id).await?))
    }

    /// Leases whose proof nonces are still remembered (the soak test checks it stays bounded).
    pub fn tracked_leases(&self) -> usize {
        self.lease_nonces.leases()
    }

    /// Keep the app's own benchmark measurement (display only) in `state.json`.
    /// Saved under the same lock, so the app never shows a result (or its receipt) that is not on disk yet.
    fn record_performance(&self, u: session::PerfUpdate) {
        let mut st = self.state.lock().unwrap();
        let changed = match u {
            session::PerfUpdate::Measured(p) => {
                crate::status::record_performance(&mut st.performance, p);
                true
            }
            session::PerfUpdate::Received(id) => crate::status::mark_received(&mut st.performance, &id),
        };
        if changed {
            if let Err(e) = st.save(&self.data_dir) {
                tracing::error!("saving state: {e}");
            }
        }
    }

    pub fn snapshot(&self) -> Value {
        let st = self.state.lock().unwrap().clone();
        let status: Status = self.status.get();
        let key = self.key();
        json!({
            "version": crate::display_version(),
            "build": { "dev_build": pool_proto::DEV_BUILD, "info": pool_proto::BUILD_INFO },
            "status": status,
            "signed_in": st.refresh_token_sealed.is_some(),
            "device_id": self.device_id(),
            // T-336: this device was removed on the server and forgotten here; the app says so on the signed-out screen
            "device_removed": st.removed_by_server,
            "trust_ceiling": st.trust_ceiling,
            "key_storage": key.storage(),
            "settings": st.settings,
            "worked_today_s": st.worked_today_s,
            // measured by this app during the benchmark; display only (the server's own measurement decides pay)
            "performance": st.performance,
            "signin": self.signin_state(),
            "hw_consent": st.hw_consent.as_ref().map(|c| if c.accepted { "accepted" } else { "refused" }),
            "links": {
                "wallet": format!("{}/app/wallet", self.cfg.web_url),
                "dashboard": format!("{}/app", self.cfg.web_url),
                "devices": format!("{}/app/devices", self.cfg.web_url),
                "recover": format!("{}/recover", self.cfg.web_url),
                "verify": format!("{}/app/wallet", self.cfg.web_url),
                "earn": format!("{}/earn", self.cfg.web_url),
                "trust": format!("{}/trust", self.cfg.web_url),
                "contributor_agreement": format!("{}/legal/contributor-agreement", self.cfg.web_url),
                "acceptable_use": format!("{}/legal/acceptable-use", self.cfg.web_url),
            },
            "hardware": platform::hw_claims().to_value_json(),
        })
    }

    /// Dev builds in dev mode only (`dev.simulate`): override the idle reading the governor sees.
    pub fn simulate_idle(&self, idle_s: Option<u64>) -> anyhow::Result<()> {
        if !self.cfg.allow_insecure_dev() {
            anyhow::bail!("dev.simulate is only available in dev builds with dev mode on");
        }
        *self.sim_idle_s.lock().unwrap() = idle_s;
        Ok(())
    }

    pub fn reconnect_now(&self) {
        self.wake.notify_waiters();
    }
}

/// The code "Recover my account" takes: `<case_id>.<challenge>` (the challenge as base64, base64url or hex), as the
/// web shows it. Whitespace is ignored.
/// A COSE-signed `DeviceControl` (fresh 16-byte nonce, current server time) for `device_id`.
pub fn sign_device_control(key: &dyn DeviceKey, device_id: &str, action: &str) -> anyhow::Result<Vec<u8>> {
    let mut nonce = [0u8; 16];
    rand_core::OsRng.fill_bytes(&mut nonce);
    let c = pool_proto::objects::DeviceControl { device_id: device_id.to_string(), action: action.into(), ts: crate::clock::server_now_ms(), nonce };
    pool_proto::objects::DeviceControl::from_value(&c.to_value()).map_err(|e| anyhow::anyhow!("{e}"))?;
    pool_proto::cose::sign1(&c.to_value(), key).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Uninstall with "delete the application data": remove this device from the account before its keys are
/// deleted, by signing a `self_revoke` with the existing device key. Best effort and bounded by `limit`: no key
/// is ever created, and `Ok(false)` means there was nothing to revoke (not registered, or no key left). Without a
/// network path the device stays listed on the account until it is removed on the website.
pub async fn uninstall_self_revoke(data_dir: &std::path::Path, cfg: &Config, limit: Duration) -> anyhow::Result<bool> {
    let state = State::load(data_dir);
    let Some(device_id) = state.device_id.clone() else { return Ok(false) };
    let Some(key) = identity::open_existing(data_dir, cfg.prefer_tpm && !state.software_key, state.tpm_key_name.as_deref()) else { return Ok(false) };
    let cose = sign_device_control(key.as_ref(), &device_id, "self_revoke")?;
    let http = vault_http_client(reqwest::Client::builder().connect_timeout(limit).timeout(limit))?;
    let vault = VaultClient::new(&cfg.vault_url, &cfg.oauth_client_id, http);
    tokio::time::timeout(limit, vault.device_control(&device_id, &cose))
        .await
        .map_err(|_| anyhow::anyhow!("the account server did not answer in time"))??;
    Ok(true)
}

pub fn parse_recovery_code(code: &str) -> anyhow::Result<(String, [u8; 32])> {
    let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    let (case_id, ch) = code.split_once(['.', ':']).ok_or_else(|| anyhow::anyhow!("enter the whole code shown on the web"))?;
    let case_id = case_id.to_lowercase();
    if uuid::Uuid::parse_str(&case_id).is_err() || case_id.len() != 36 {
        anyhow::bail!("that code is not valid");
    }
    use base64::Engine as _;
    let bytes = hex::decode(ch)
        .ok()
        .filter(|b| b.len() == 32)
        .or_else(|| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(ch.trim_end_matches('=')).ok())
        .or_else(|| base64::engine::general_purpose::STANDARD.decode(ch).ok())
        .ok_or_else(|| anyhow::anyhow!("that code is not valid"))?;
    let challenge: [u8; 32] = bytes.try_into().map_err(|_| anyhow::anyhow!("that code is not valid"))?;
    Ok((case_id, challenge))
}

/// `nonce_sig` for `POST /v1/devices` (cddl 1.1.0 `EnrollClaims`): COSE_Sign1 by the new device key
/// (`kid` = its `device_key_id`) over the deterministic CBOR map `{"type": "pool/enroll/v1", challenge_id, nonce}`.
/// The domain-separated map replaces the deprecated raw-nonce payload, so the device key never signs bare bytes.
pub fn enroll_nonce_sig(challenge_id: &str, nonce: &[u8; 32], key: &dyn pool_proto::cose::Es256Signer) -> anyhow::Result<Vec<u8>> {
    let claims = pool_proto::objects::EnrollClaims { challenge_id: challenge_id.to_string(), nonce: *nonce };
    // refuse a challenge id that is not a uuid instead of signing something the server would not accept
    pool_proto::objects::EnrollClaims::from_value(&claims.to_value()).map_err(|e| anyhow::anyhow!("enrollment challenge: {e}"))?;
    pool_proto::cose::sign1(&claims.to_value(), key).map_err(|e| anyhow::anyhow!("{e}"))
}

fn backoff(attempt: u32) -> Duration {
    // exponential with full jitter, 1 s.. 5 min
    let cap = (1u64 << attempt.min(9)).min(300);
    let mut b = [0u8; 8];
    rand_core::OsRng.fill_bytes(&mut b);
    let ms = u64::from_le_bytes(b) % (cap * 1000).max(1000);
    Duration::from_millis(ms.max(1000))
}

fn seal_b64(data: &[u8]) -> anyhow::Result<String> {
    Ok(pool_proto::keys::b64(&crate::identity::seal_secret(data)?))
}

fn unseal_b64(s: &str) -> anyhow::Result<Vec<u8>> {
    crate::identity::unseal_secret(&pool_proto::keys::b64_decode(s).map_err(|e| anyhow::anyhow!("{e}"))?)
}

trait HwJson {
    fn to_value_json(&self) -> Value;
}

impl HwJson for pool_proto::objects::HwClaims {
    fn to_value_json(&self) -> Value {
        json!({ "os": self.os, "arch": self.arch, "cpu": self.cpu, "ram_mb": self.ram_mb, "gpu": self.gpu, "vram_mb": self.vram_mb })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn backoff_is_bounded_with_jitter() {
        for a in 0..20 {
            let d = super::backoff(a);
            assert!(d >= std::time::Duration::from_secs(1) && d <= std::time::Duration::from_secs(300));
        }
    }

    #[test]
    fn recovery_codes_parse() {
        let id = "0b0e8f0e-5c3a-4b52-9b8e-1f2a3b4c5d6e";
        let ch = [7u8; 32];
        let b64u = pool_proto::keys::b64url(&ch);
        assert_eq!(super::parse_recovery_code(&format!("{id}.{b64u}")).unwrap(), (id.to_string(), ch));
        assert_eq!(super::parse_recovery_code(&format!(" {} : {} ", id.to_uppercase(), hex::encode(ch))).unwrap().1, ch);
        assert_eq!(super::parse_recovery_code(&format!("{id}.{}", pool_proto::keys::b64(&ch))).unwrap().1, ch);
        for bad in ["", "abc", &format!("{id}.AAAA"), &format!("not-a-uuid.{b64u}"), &b64u] {
            assert!(super::parse_recovery_code(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn signin_failures_always_carry_a_code() {
        // T-340: the app translates by code and never shows the English message
        let code = |e: anyhow::Error| match super::signin_failed(&e) {
            super::SignIn::Error { code: Some(c), .. } => c,
            other => panic!("not a coded error: {other:?}"),
        };
        assert_eq!(code(super::SignInCodeExpired.into()), "signin_code_expired");
        assert_eq!(code(super::SignInDeclined.into()), "signin_declined");
        assert_eq!(code(anyhow::anyhow!("vault 500: boom")), "signin_failed");
    }

    #[test]
    fn refusal_messages_are_plain_and_specific() {
        let m = super::enrollment_refusal_message("hardware_in_use").unwrap();
        assert!(m.contains("Remove it from that account first"), "{m}");
        assert!(super::enrollment_refusal_message("device_limit").unwrap().contains("Verify your identity"));
        assert!(super::enrollment_refusal_message("something_else").is_none());
        // CR-T213-01 copy
        assert_eq!(
            super::enrollment_refusal_message("hw_ids_required"),
            Some("This computer did not report enough hardware details to register.")
        );
        assert_eq!(super::enrollment_refusal_message("attestation_invalid"), Some("This computer can't be registered for paid work right now."));
        assert_eq!(super::enrollment_refusal_message("consent_required"), Some(crate::hwids::REFUSED_MESSAGE));
    }
}
