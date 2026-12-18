//! Agent configuration and persisted state (in the per-user data dir).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::governor::Settings;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Job server: `wss://<host>/node/v1/connect` (dev: `ws://127.0.0.1:8000/node/v1/connect`).
    pub engine_ws_url: String,
    /// the server public API (`/v1/*`, `/oauth2/*`).
    pub vault_url: String,
    /// face web app (wallet linking, KYC, dashboard).
    pub web_url: String,
    /// OAuth client id of the desktop app (RFC 8628 device grant).
    pub oauth_client_id: String,
    /// Dev mode: allows `ws://` with the all-zero TLS exporter (the server accepts it only with VAULT_ENV=dev).
    pub dev: bool,
    /// Dev/test only: run the benchmark for this many seconds instead of the signed `min_duration_s`.
    /// Ignored unless built with `dev-trust` and `dev` is true. the server rejects results shorter than 20 min.
    pub bench_duration_override_s: Option<u64>,
    /// Path to `pool-runner` (default: next to this executable).
    pub runner_path: Option<PathBuf>,
    /// Model cache cap in GB (LRU eviction).
    pub model_cache_gb: u32,
    /// Try the TPM for the device key (Windows).
    pub prefer_tpm: bool,
    /// The pinned ONNX Runtime pack (default: the app's `backends/<dir>`, see [`Config::ort_pack_dir`]). Used only
    /// if every file matches its pinned SHA-256. Windows: `use_gpu: false` turns the DirectML path off.
    pub ort_pack_dir: Option<PathBuf>,
    pub use_gpu: bool,
    /// Dev builds only (`dev-trust`): KeySet root public keys (base64 SPKI) of the local dev server,
    /// e.g. the public half of the server's `keyset` dev key. Exported to the runner as POOL_DEV_TRUST_ROOTS.
    pub dev_trust_roots: Vec<String>,
}

/// Release endpoints: the job server, the account server's device-facing host and the web app.
pub const RELEASE_ENGINE_WS_URL: &str = "wss://api.vouchcompute.com/node/v1/connect";
pub const RELEASE_VAULT_URL: &str = "https://enroll.vouchcompute.com";
pub const RELEASE_WEB_URL: &str = "https://www.vouchcompute.com";
/// The e2e test build's endpoints when the harness gave none (or a non-loopback one): a closed local port, so that build
/// can never reach a real server (T-337).
pub const E2E_UNSET_HTTP_URL: &str = "http://127.0.0.1:9";
pub const E2E_UNSET_WS_URL: &str = "ws://127.0.0.1:9/node/v1/connect";

impl Default for Config {
    fn default() -> Self {
        // Release builds use the fixed release hosts; dev builds keep the local dev stack.
        let dev = cfg!(feature = "dev-trust");
        let (engine_ws_url, vault_url, web_url) = if dev {
            ("ws://127.0.0.1:8000/node/v1/connect", "http://127.0.0.1:8100", "http://127.0.0.1:3000")
        } else if cfg!(feature = "e2e") {
            (E2E_UNSET_WS_URL, E2E_UNSET_HTTP_URL, E2E_UNSET_HTTP_URL)
        } else {
            (RELEASE_ENGINE_WS_URL, RELEASE_VAULT_URL, RELEASE_WEB_URL)
        };
        Self {
            engine_ws_url: engine_ws_url.into(),
            vault_url: vault_url.into(),
            web_url: web_url.into(),
            oauth_client_id: "pool-desktop".into(),
            dev,
            bench_duration_override_s: None,
            runner_path: None,
            model_cache_gb: 20,
            prefer_tpm: true,
            ort_pack_dir: None,
            use_gpu: true,
            dev_trust_roots: vec![],
        }
    }
}

impl Config {
    /// `config.json` in the data dir, then `POOL_*` environment overrides.
    pub fn load(data_dir: &Path) -> Self {
        let mut c: Config = std::fs::read(data_dir.join("config.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if let Ok(v) = std::env::var("POOL_ENGINE_WS_URL") {
            c.engine_ws_url = v;
        }
        if let Ok(v) = std::env::var("POOL_VAULT_URL") {
            c.vault_url = v;
        }
        if let Ok(v) = std::env::var("POOL_WEB_URL") {
            c.web_url = v;
        }
        if let Ok(v) = std::env::var("POOL_RUNNER_PATH") {
            c.runner_path = Some(v.into());
        }
        #[cfg(feature = "e2e")]
        {
            let env = |k: &str| std::env::var(k).ok();
            c.pinned_to_loopback(env("POOL_E2E_ENGINE_WS_URL"), env("POOL_E2E_VAULT_URL"), env("POOL_E2E_WEB_URL"))
        }
        #[cfg(not(feature = "e2e"))]
        if cfg!(feature = "dev-trust") {
            c
        } else {
            c.pinned_to_release()
        }
    }

    /// The e2e test build (T-337): the release rules, except that the endpoints are the local mock servers the harness
    /// names (`POOL_E2E_*_URL`). Only `http`/`ws` URLs whose host is a loopback address are taken; anything else (and the
    /// endpoints in `config.json`, and the `POOL_*_URL` dev overrides) becomes a closed local port. The build therefore
    /// never talks to a real server, whatever its environment says.
    pub fn pinned_to_loopback(mut self, engine_ws: Option<String>, vault: Option<String>, web: Option<String>) -> Self {
        let pick = |v: Option<String>, schemes: [&str; 2], unset: &str| match v {
            Some(v) if is_loopback_url(&v, schemes) => v,
            Some(v) => {
                tracing::warn!("e2e test build: endpoint {v} is not a loopback address; using {unset}");
                unset.to_string()
            }
            None => unset.to_string(),
        };
        self.engine_ws_url = pick(engine_ws, ["ws", "wss"], E2E_UNSET_WS_URL);
        self.vault_url = pick(vault, ["http", "https"], E2E_UNSET_HTTP_URL);
        self.web_url = pick(web, ["http", "https"], E2E_UNSET_HTTP_URL);
        self.dev = false;
        self.bench_duration_override_s = None;
        self.ort_pack_dir = None;
        self.dev_trust_roots.clear();
        self
    }

    /// Release builds talk only to the release hosts: endpoint values from `config.json` or `POOL_*_URL` are
    /// replaced (and logged), so neither a local dev stack nor a host planted in the config can be used, and the
    /// dev switches are off.
    pub fn pinned_to_release(mut self) -> Self {
        for (field, fixed) in [
            (&mut self.engine_ws_url, RELEASE_ENGINE_WS_URL),
            (&mut self.vault_url, RELEASE_VAULT_URL),
            (&mut self.web_url, RELEASE_WEB_URL),
        ] {
            if field.as_str() != fixed {
                tracing::warn!("release build: endpoint {field} ignored, using {fixed}");
                *field = fixed.to_string();
            }
        }
        self.dev = false;
        self.bench_duration_override_s = None;
        // the runtime pack comes only from the installed app (a planted directory would widen the runner's read grant)
        self.ort_pack_dir = None;
        self.dev_trust_roots.clear();
        self
    }

    /// The zero exporter / plain ws:// path is only possible in dev builds with dev mode on.
    pub fn allow_insecure_dev(&self) -> bool {
        cfg!(feature = "dev-trust") && self.dev
    }

    /// Plain `http`/`ws` (and the all-zero session binding) to a loopback host: dev builds in dev mode, and the e2e test
    /// build (T-337), whose endpoints are all loopback ([`Config::pinned_to_loopback`]). Never a release build.
    pub fn allow_loopback_plaintext(&self) -> bool {
        self.allow_insecure_dev() || cfg!(feature = "e2e")
    }

    /// Benchmark workloads shorter than the release minimum: dev builds in dev mode, and the e2e test build, whose local
    /// mock signs short workloads so a CPU benchmark fits in a CI run. Never a release build.
    pub fn allow_short_benchmark(&self) -> bool {
        self.allow_insecure_dev() || cfg!(feature = "e2e")
    }

    /// Where to look for the ONNX Runtime pack. Windows: `None` when the GPU path is off (its pack is the DirectML
    /// build). macOS and Linux: always, because their pack is CPU-only.
    pub fn ort_pack_dir(&self) -> Option<PathBuf> {
        if cfg!(windows) && !self.use_gpu {
            return None;
        }
        if let Some(p) = &self.ort_pack_dir {
            return Some(p.clone());
        }
        let exe = std::env::current_exe().ok()?;
        let dir = &pool_runner::accel::ort_pack()?.dir;
        // the first candidate whose files match the pins; else the first that exists (refused later, with a log line)
        let dirs = default_pack_dirs(&exe, dir);
        dirs.iter().find(|p| pool_runner::accel::verify_pack(p).is_ok()).or_else(|| dirs.iter().find(|p| p.is_dir())).cloned()
    }

    pub fn runner_exe(&self) -> PathBuf {
        if let Some(p) = &self.runner_path {
            return p.clone();
        }
        let exe = std::env::current_exe().unwrap_or_default();
        let dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
        let name = if cfg!(windows) { "pool-runner.exe" } else { "pool-runner" };
        // Tauri bundles sidecars with the target-triple suffix stripped, next to the app binary.
        dir.join(name)
    }
}

/// `scheme://host[:port]/...` with one of `schemes` and a loopback host (`127.0.0.1`, `[::1]`, `localhost`).
pub fn is_loopback_url(v: &str, schemes: [&str; 2]) -> bool {
    let Ok(u) = url::Url::parse(v) else { return false };
    if !schemes.contains(&u.scheme()) || !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    match u.host() {
        Some(url::Host::Ipv4(a)) => a.is_loopback(),
        Some(url::Host::Ipv6(a)) => a.is_loopback(),
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Product name of the app, as the bundler uses it for the Linux resource directory (`tauri.conf.json`
/// `productName`; a pool-app test keeps the two equal).
pub const PRODUCT_NAME: &str = "Vouch Compute";

/// Where the installed app keeps a runtime pack `backends/<dir>`, relative to the agent binary (bundled next to the app
/// binary), in the order tried. Every file is still checked against its pin before use.
/// * next to the binary: Windows installs, and `cargo`/`tauri dev` target directories;
/// * macOS `.app`: `Contents/MacOS/pool-core` -> `Contents/Resources/backends/<dir>`;
/// * Linux `.deb` (`/usr/bin`) and AppImage (`$APPDIR/usr/bin`): `../lib/<product name>/backends/<dir>`.
pub fn default_pack_dirs(exe: &Path, dir: &str) -> Vec<PathBuf> {
    let Some(bin) = exe.parent() else { return vec![] };
    let mut out = vec![bin.join("backends").join(dir)];
    if cfg!(target_os = "macos") {
        out.push(bin.join("..").join("Resources").join("backends").join(dir));
    }
    if cfg!(target_os = "linux") {
        out.push(bin.join("..").join("lib").join(PRODUCT_NAME).join("backends").join(dir));
    }
    out
}

/// Persisted agent state.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct State {
    pub device_id: Option<String>,
    pub device_key_id: Option<String>,
    pub trust_ceiling: Option<String>,
    /// Highest KeySet version accepted (rollback protection).
    pub keyset_max_version: u64,
    pub settings: Settings,
    /// Sealed (DPAPI on Windows) refresh token of the read-only device-link grant, base64.
    pub refresh_token_sealed: Option<String>,
    pub account_email: Option<String>,
    /// Local day (days since epoch, local) and seconds worked on it.
    pub worked_day: u64,
    pub worked_today_s: u64,
    pub benchmark: Option<BenchmarkStatus>,
    /// The in-app `hw_identifiers` consent. `None` = not asked or withdrawn; `Some(false)` = refused.
    pub hw_consent: Option<HwConsent>,
    /// Weekly hardware-identifier report bookkeeping: timestamps only, never an identifier.
    pub hw_report_last_sent_ms: Option<u64>,
    pub hw_report_last_attempt_ms: Option<u64>,
    /// Persisted name of the TPM device key after a key rotation (`None` = the default name).
    pub tpm_key_name: Option<String>,
    /// CR-T213-01: this device enrolled with a software key because its TPM could not attest. The TPM is then
    /// skipped when the key is loaded, so the enrolled key is found again. Cleared by "Remove this device".
    pub software_key: bool,
    /// The last benchmark result per model as this app measured it (display only, never sent; see
    /// [`crate::status::Measured`]). Cleared by "Remove this device".
    pub performance: Vec<crate::status::MeasuredPerformance>,
    /// Why enrollment of this unregistered computer stopped: "cancelled" (the user) or the server's refusal code. At
    /// start the agent then shows that instead of registering on its own. `None`: resume at start.
    pub enroll_stop: Option<String>,
    /// T-336: the account server said this device was removed (status `revoked`), so its identity was forgotten. The
    /// app shows the signed-out screen with a note; cleared by the next sign-in or registration.
    pub removed_by_server: bool,
}

impl State {
    /// What "Keep downloaded models and settings" keeps (T-330, T-336): the user's settings and the KeySet rollback
    /// floor. Everything that identifies the device (id, key name, sign-in, e-mail, consent, benchmark) goes.
    pub fn settings_only(&self) -> State {
        State { settings: self.settings.clone(), keyset_max_version: self.keyset_max_version, ..State::default() }
    }
}

/// The consent the user gave (or refused) in the app, with the exact text version shown.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HwConsent {
    pub accepted: bool,
    pub version: String,
    pub text_sha256: String,
    pub at_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BenchmarkStatus {
    pub benchmark_id: String,
    pub state: String, // "running" | "sent" | "received" | "failed"
    pub started_ms: u64,
    pub duration_s: u64,
    pub finished_ms: Option<u64>,
}

/// `POOL_DATA_DIR`, in dev builds only. Release builds ignore it, as they ignore the endpoint overrides: the data dir
/// of a release is always the per-user one, so an inherited environment cannot point the agent (or the uninstall,
/// which deletes the data dir) somewhere else.
pub fn data_dir_override() -> Option<PathBuf> {
    if !cfg!(feature = "dev-trust") {
        return None;
    }
    std::env::var_os("POOL_DATA_DIR").filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn default_data_dir() -> PathBuf {
    if let Some(d) = data_dir_override() {
        return d;
    }
    // `<local data dir>/<bundle id>`: Windows `%LOCALAPPDATA%\com.vouchcompute.app[.dev]`, Linux
    // `~/.local/share/com.vouchcompute.app[.dev]`, macOS `~/Library/Application Support/com.vouchcompute.app[.dev]`.
    directories::BaseDirs::new()
        .map(|b| b.data_local_dir().join(pool_proto::BUNDLE_ID))
        .unwrap_or_else(|| std::env::temp_dir().join(pool_proto::BUNDLE_ID))
}

impl State {
    pub fn load(data_dir: &Path) -> Self {
        std::fs::read(data_dir.join("state.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Atomic write (temp file + rename).
    pub fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let tmp = data_dir.join("state.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).unwrap_or_default())?;
        #[cfg(unix)]
        {
            // holds the (sealed on Windows) refresh token: readable by its user only on Unix
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(tmp, data_dir.join("state.json"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pack is looked for next to the agent first, then where each OS's bundle puts resources.
    #[test]
    fn pack_dirs_follow_the_bundle_layout() {
        let exe = Path::new("/opt/app/bin/pool-core");
        let dirs = default_pack_dirs(exe, "ort-cpu");
        assert_eq!(dirs[0], Path::new("/opt/app/bin/backends/ort-cpu"));
        if cfg!(target_os = "macos") {
            assert_eq!(dirs[1], Path::new("/opt/app/bin/../Resources/backends/ort-cpu"));
        }
        if cfg!(target_os = "linux") {
            assert_eq!(dirs[1], Path::new("/opt/app/bin/../lib/Vouch Compute/backends/ort-cpu"));
        }
        assert_eq!(dirs.len(), if cfg!(windows) { 1 } else { 2 });
        // an explicit directory wins; Windows without the GPU setting has no pack (DirectML build)
        let c = Config { ort_pack_dir: Some("/x/pack".into()), use_gpu: false, ..Default::default() };
        assert_eq!(c.ort_pack_dir(), if cfg!(windows) { None } else { Some(PathBuf::from("/x/pack")) });
    }

    /// What a release build does with a config pointing at a dev stack or another host: the release hosts win.
    #[test]
    fn release_builds_refuse_dev_and_foreign_endpoints() {
        let planted = Config {
            engine_ws_url: "ws://127.0.0.1:8000/node/v1/connect".into(),
            vault_url: "http://127.0.0.1:8100".into(),
            web_url: "https://vouchcompute.com.evil.example".into(),
            dev: true,
            bench_duration_override_s: Some(5),
            dev_trust_roots: vec!["AAAA".into()],
            ort_pack_dir: Some("/home/user".into()),
            ..Config::default()
        };
        let c = planted.pinned_to_release();
        assert_eq!(c.ort_pack_dir, None, "the runtime pack comes only from the installed app");
        assert_eq!(c.engine_ws_url, "wss://api.vouchcompute.com/node/v1/connect");
        assert_eq!(c.vault_url, "https://enroll.vouchcompute.com");
        assert_eq!(c.web_url, "https://www.vouchcompute.com");
        assert!(!c.dev && c.bench_duration_override_s.is_none() && c.dev_trust_roots.is_empty());
        assert!(!c.allow_insecure_dev());
    }

    /// The e2e test build's endpoint rule (T-337): loopback mock servers only; anything else is a closed local port.
    #[test]
    fn e2e_builds_take_loopback_endpoints_only() {
        let planted = Config { dev: true, bench_duration_override_s: Some(5), dev_trust_roots: vec!["AAAA".into()], ..Config::default() };
        let c = planted.clone().pinned_to_loopback(
            Some("ws://127.0.0.1:41001/node/v1/connect".into()),
            Some("http://localhost:41002".into()),
            Some("http://[::1]:41003".into()),
        );
        assert_eq!(c.engine_ws_url, "ws://127.0.0.1:41001/node/v1/connect");
        assert_eq!(c.vault_url, "http://localhost:41002");
        assert_eq!(c.web_url, "http://[::1]:41003");
        assert!(!c.dev && c.bench_duration_override_s.is_none() && c.dev_trust_roots.is_empty());
        for bad in [
            "https://enroll.vouchcompute.com",
            "wss://api.vouchcompute.com/node/v1/connect",
            "http://127.0.0.1.evil.example:8100",
            "http://user@127.0.0.1:8100",
            "http://10.0.0.5:8100",
            "ftp://127.0.0.1/",
            "not a url",
        ] {
            let c = planted.clone().pinned_to_loopback(Some(bad.into()), Some(bad.into()), Some(bad.into()));
            let got = (c.engine_ws_url.as_str(), c.vault_url.as_str(), c.web_url.as_str());
            assert_eq!(got, (E2E_UNSET_WS_URL, E2E_UNSET_HTTP_URL, E2E_UNSET_HTTP_URL), "{bad}");
        }
        // nothing given: closed local ports, never the release hosts
        let c = planted.pinned_to_loopback(None, None, None);
        assert_eq!(c.vault_url, E2E_UNSET_HTTP_URL);
        assert!(is_loopback_url(E2E_UNSET_WS_URL, ["ws", "wss"]) && is_loopback_url(E2E_UNSET_HTTP_URL, ["http", "https"]));
    }

    #[test]
    fn state_roundtrip_and_defaults() {
        let d = tempfile::tempdir().unwrap();
        let s = State::load(d.path());
        assert_eq!(s, State::default());
        assert_eq!(s.settings.mode, crate::governor::Mode::IdleOnly);
        let mut s2 = s.clone();
        s2.device_id = Some("x".into());
        s2.keyset_max_version = 3;
        s2.save(d.path()).unwrap();
        assert_eq!(State::load(d.path()), s2);
        let c = Config::load(d.path());
        assert!(c.engine_ws_url.starts_with("ws"));
    }

    /// The measured speed reads back bit-for-bit after a restart. Both values came out 1 ULP off with the default
    /// serde_json float parser (they are real rates from CI runs).
    #[test]
    fn measured_speed_survives_a_save_and_load_exactly() {
        use crate::status::{Measured, MeasuredPerformance};
        let d = tempfile::tempdir().unwrap();
        let mut s = State::default();
        for (i, rate) in [120.83847102342787_f64, 42.132416165090284, 0.1 + 0.2, f64::MIN_POSITIVE, 1e300].into_iter().enumerate() {
            s.performance.push(MeasuredPerformance {
                model_id: format!("m{i}"),
                benchmark_id: format!("b{i}"),
                measured: Measured { unit: "token".into(), per_second: rate, runs: 4, backend: Some("onnxruntime-cpu".into()) },
                finished_ms: 1,
                received: true,
            });
        }
        s.save(d.path()).unwrap();
        let back = State::load(d.path());
        let bits = |s: &State| s.performance.iter().map(|p| p.measured.per_second.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&back), bits(&s));
        assert_eq!(back, s);
    }
}
