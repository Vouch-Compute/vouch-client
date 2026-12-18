//! Uninstall (T-257, T-330): what the app leaves on a computer, and how it is removed.
//!
//! * Windows: the NSIS uninstaller (`pool-app/src-tauri/windows/hooks.nsh`) stops the app, the agent and the runner,
//!   then runs `pool-core uninstall-cleanup` ([`cleanup`]). The uninstaller itself deletes the install folder, the
//!   login item (HKCU `Run` value) and, unless the user keeps them, the data folders.
//! * macOS and Linux: there is no uninstaller (a `.app` goes to the Trash, an AppImage is one file, a `.deb` is
//!   removed by the package manager, whose scripts stop the processes). The app's "Uninstall Vouch Compute" action
//!   starts `pool-core uninstall-app` ([`run_app_uninstall`]), detached, and quits; the helper stops the agent and the
//!   runner, waits for the app to end, then removes this device and everything listed by [`user_data_paths`] and
//!   [`login_item_paths`], and finally the app itself.
//!
//! On every OS the device is first removed from the account with a `self_revoke` signed by the device key (no web
//! sign-in needed; best effort, 5 s), and only then are the keys deleted. A device that was never registered, or a
//! computer without network, just loses its keys; the device then stays listed on the account until it is removed
//! on the website.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::{self, Config, State};

/// How long the account server gets to confirm the removal.
pub const REVOKE_LIMIT: Duration = Duration::from_secs(5);

/// What happened to the device registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Revoke {
    Removed,
    NotRegistered,
    Failed(String),
}

impl Revoke {
    pub fn message(&self) -> String {
        match self {
            Revoke::Removed => "this device was removed from the account".into(),
            Revoke::NotRegistered => "this computer was not registered; nothing to remove from the account".into(),
            Revoke::Failed(e) => format!("could not remove this device from the account ({e}); remove it on the website"),
        }
    }
}

/// Remove this device from the account (signed `self_revoke`), then delete its keys: the TPM keys (Windows) and the
/// sealed software key files. Never creates a key; never fails.
pub async fn forget_device(data_dir: &Path, cfg: &Config) -> (Revoke, usize) {
    let revoke = match tokio::time::timeout(REVOKE_LIMIT, crate::agent::uninstall_self_revoke(data_dir, cfg, REVOKE_LIMIT)).await {
        Ok(Ok(true)) => Revoke::Removed,
        Ok(Ok(false)) => Revoke::NotRegistered,
        Ok(Err(e)) => Revoke::Failed(e.to_string()),
        Err(_) => Revoke::Failed("the account server did not answer in time".into()),
    };
    (revoke, delete_keys(data_dir, cfg.prefer_tpm))
}

/// Delete every device key of this user: the persisted TPM keys (default and rotated names, Windows; only when the
/// agent uses the TPM, `prefer_tpm`) and the sealed software key files in `data_dir`. Returns how many were deleted.
pub fn delete_keys(data_dir: &Path, tpm: bool) -> usize {
    let mut n = 0;
    #[cfg(windows)]
    if tpm {
        let state = State::load(data_dir);
        let mut names = vec![crate::identity::TPM_KEY_NAME, crate::identity::TPM_AIK_NAME];
        if let Some(name) = state.tpm_key_name.as_deref() {
            names.push(name);
        }
        n += crate::identity::tpm::delete_persisted_keys(&names);
    }
    #[cfg(not(windows))]
    let _ = tpm;
    for f in KEY_FILES {
        if std::fs::remove_file(data_dir.join(f)).is_ok() {
            n += 1;
        }
    }
    n
}

/// The sealed software key and its rotation file (`identity::software_key_path`).
pub const KEY_FILES: [&str; 2] = ["device-key.sealed", "device-key.rotating.sealed"];

/// "Keep downloaded models and settings": everything that identifies this device goes (device id, key name, sign-in
/// token, account e-mail, consent, benchmark and measured speeds), so a reinstall starts as a new, signed-out device.
/// The user's settings and the KeySet rollback floor stay. The logs, the control token and the key files are deleted;
/// the model cache (`models/`), `config.json` and the window's own storage stay.
pub fn keep_settings_only(data_dir: &Path) -> std::io::Result<()> {
    let old = State::load(data_dir);
    if data_dir.join("state.json").exists() {
        let kept = State { settings: old.settings, keyset_max_version: old.keyset_max_version, ..State::default() };
        kept.save(data_dir)?;
    }
    for f in KEY_FILES.iter().chain(["control.token", "state.json.tmp"].iter()) {
        let _ = std::fs::remove_file(data_dir.join(f));
    }
    remove_path(&data_dir.join("logs"))
}

/// Base folders of the current user, as the app and its WebView use them.
#[derive(Debug, Clone)]
pub struct Dirs {
    pub home: PathBuf,
    /// Windows `%LOCALAPPDATA%`, macOS `~/Library/Application Support`, Linux `$XDG_DATA_HOME` (`~/.local/share`).
    pub data_local: PathBuf,
    /// Windows `%APPDATA%`, macOS `~/Library/Application Support`, Linux `$XDG_CONFIG_HOME` (`~/.config`).
    pub config: PathBuf,
    /// macOS `~/Library/Caches`, Linux `$XDG_CACHE_HOME` (`~/.cache`).
    pub cache: PathBuf,
}

impl Dirs {
    pub fn current() -> Option<Self> {
        let b = directories::BaseDirs::new()?;
        Some(Self { home: b.home_dir().into(), data_local: b.data_local_dir().into(), config: b.config_dir().into(), cache: b.cache_dir().into() })
    }
}

/// Every per-user place that holds data of the app with this bundle id: the agent's data folder (state, settings,
/// device key, sign-in token, downloaded models, logs) and the WebView's storage and caches.
pub fn user_data_paths(os: &str, d: &Dirs, bundle_id: &str) -> Vec<PathBuf> {
    let lib = d.home.join("Library");
    let mut v = vec![d.data_local.join(bundle_id)];
    match os {
        "windows" => v.push(d.config.join(bundle_id)),
        "macos" => {
            v.push(d.cache.join(bundle_id));
            v.push(lib.join("HTTPStorages").join(bundle_id));
            v.push(lib.join("HTTPStorages").join(format!("{bundle_id}.binarycookies")));
            v.push(lib.join("Preferences").join(format!("{bundle_id}.plist")));
            v.push(lib.join("Saved Application State").join(format!("{bundle_id}.savedState")));
            v.push(lib.join("WebKit").join(bundle_id));
            v.push(lib.join("Logs").join(bundle_id));
        }
        _ => {
            v.push(d.config.join(bundle_id));
            v.push(d.cache.join(bundle_id));
        }
    }
    v.dedup();
    v
}

/// The "Start at sign-in" login item as the autostart plugin writes it (named after the product): a LaunchAgent on
/// macOS, an XDG autostart entry on Linux. On Windows it is the HKCU `Run` value, removed by the uninstaller.
pub fn login_item_paths(os: &str, d: &Dirs, product_name: &str) -> Vec<PathBuf> {
    match os {
        "macos" => vec![d.home.join("Library").join("LaunchAgents").join(format!("{product_name}.plist"))],
        "linux" => vec![d.config.join("autostart").join(format!("{product_name}.desktop"))],
        _ => vec![],
    }
}

/// Delete a file or a folder with everything in it. A missing path is not an error.
pub fn remove_path(p: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(p),
        Ok(_) => std::fs::remove_file(p),
    }
}

/// What the Windows uninstaller asks `uninstall-cleanup` for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataChoice {
    /// The uninstall step of a reinstall: leave the data and the device as they are.
    Leave,
    /// A real uninstall (the default): remove the device and its keys; the uninstaller deletes the data folders.
    Delete,
    /// A real uninstall that keeps the downloaded models and the settings: remove the device, its keys and the logs.
    KeepModels,
}

impl DataChoice {
    pub fn from_args(args: &[String]) -> Self {
        if args.iter().any(|a| a == "--delete-data") {
            DataChoice::Delete
        } else if args.iter().any(|a| a == "--keep-data") {
            DataChoice::KeepModels
        } else {
            DataChoice::Leave
        }
    }
}

/// `pool-core uninstall-cleanup [--delete-data | --keep-data]`, run by the Windows uninstaller once the agent is
/// stopped. Always removes the job sandbox's OS profile (and, when the models stay, the sandbox's read access to
/// them). Returns lines for the uninstaller's log.
pub async fn cleanup(choice: DataChoice) -> Vec<String> {
    let mut log = Vec::new();
    let data_dir = config::default_data_dir();
    if choice != DataChoice::Leave {
        let cfg = Config::load(&data_dir);
        let (revoke, keys) = forget_device(&data_dir, &cfg).await;
        log.push(revoke.message());
        log.push(format!("removed {keys} device key(s)"));
    }
    if choice == DataChoice::KeepModels {
        let models: Vec<PathBuf> =
            std::fs::read_dir(data_dir.join("models")).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
        pool_sandbox::revoke_stale_grants(&models);
        match keep_settings_only(&data_dir) {
            Ok(()) => log.push("kept the downloaded models and the settings; removed the logs and this device's identity".into()),
            Err(e) => log.push(format!("could not clean the data folder: {e}")),
        }
    }
    pool_sandbox::remove_os_profiles();
    log
}

/// Arguments of `pool-core uninstall-app` (macOS and Linux).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppUninstall {
    /// The app's process: the helper waits for it to end before it deletes the window's storage.
    pub app_pid: Option<u32>,
    /// The app to remove at the end: the `.app` bundle (moved to the Trash) or the AppImage file (deleted).
    pub remove_app: Option<PathBuf>,
    /// This helper runs from a temporary copy (AppImage): delete it at the end.
    pub self_delete: bool,
}

impl AppUninstall {
    pub fn from_args(args: &[String]) -> Self {
        let mut a = AppUninstall::default();
        let mut it = args.iter();
        while let Some(x) = it.next() {
            match x.as_str() {
                "--app-pid" => a.app_pid = it.next().and_then(|v| v.parse().ok()),
                "--remove-app" => a.remove_app = it.next().map(PathBuf::from),
                "--self-delete" => a.self_delete = true,
                _ => {}
            }
        }
        a
    }
}

/// Is `p` something the helper may remove as "the app": a `.app` bundle on macOS, an `.AppImage` file on Linux. The
/// path comes from the app itself; this keeps a wrong value from deleting anything else.
pub fn removable_app(os: &str, p: &Path) -> bool {
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    p.is_absolute()
        && match os {
            "macos" => name.ends_with(".app") && p.join("Contents").join("Info.plist").is_file(),
            "linux" => name.to_ascii_lowercase().ends_with(".appimage") && p.is_file(),
            _ => false,
        }
}

/// `pool-core uninstall-app`: the in-app uninstall on macOS and Linux (see the module docs). Returns the log lines.
pub async fn run_app_uninstall(a: &AppUninstall) -> Vec<String> {
    let os = crate::platform::os_name();
    let mut log = vec![format!("uninstall {} on {os}", crate::display_version())];
    if os == "windows" {
        log.push("on Windows the uninstaller does this".into());
        return log;
    }
    let stopped = stop_agents();
    log.push(format!("stopped {stopped} agent/runner process(es)"));
    if let Some(pid) = a.app_pid {
        if !wait_for_exit(pid, Duration::from_secs(30)) {
            log.push(format!("the app (pid {pid}) did not quit; continuing"));
        }
    }
    let data_dir = config::default_data_dir();
    let cfg = Config::load(&data_dir);
    let (revoke, keys) = forget_device(&data_dir, &cfg).await;
    log.push(revoke.message());
    log.push(format!("removed {keys} device key(s)"));
    pool_sandbox::remove_os_profiles();
    if let Some(d) = Dirs::current() {
        let mut paths = login_item_paths(os, &d, config::PRODUCT_NAME);
        paths.extend(user_data_paths(os, &d, pool_proto::BUNDLE_ID));
        if std::env::var_os("POOL_DATA_DIR").is_some() {
            paths.push(data_dir.clone());
        }
        for p in paths {
            match remove_path(&p) {
                Ok(()) => {}
                Err(e) => log.push(format!("could not remove {}: {e}", p.display())),
            }
        }
    }
    if let Some(app) = &a.remove_app {
        if removable_app(os, app) {
            match remove_app(app) {
                Ok(how) => log.push(format!("{how} {}", app.display())),
                Err(e) => log.push(format!("could not remove {}: {e}", app.display())),
            }
        } else {
            log.push(format!("not removing {}: not an app bundle or AppImage", app.display()));
        }
    }
    if a.self_delete {
        if let Ok(me) = std::env::current_exe() {
            let _ = std::fs::remove_file(me);
        }
    }
    log.push("done".into());
    log
}

/// Stop every agent (`pool-core`) and job runner (`pool-runner`) of this user, except this process: SIGTERM, then
/// SIGKILL after 5 s. Returns how many were found.
#[cfg(unix)]
pub fn stop_agents() -> usize {
    let me = std::process::id();
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    let pids: Vec<u32> = ["pool-core", "pool-runner"]
        .iter()
        .flat_map(|name| {
            std::process::Command::new("pgrep")
                .args(["-U", &uid.to_string(), "-x", name])
                .output()
                .map(|o| parse_pids(&String::from_utf8_lossy(&o.stdout)))
                .unwrap_or_default()
        })
        .filter(|p| *p != me)
        .collect();
    for p in &pids {
        // SAFETY: plain kill(2) on a pid of this user's process list.
        unsafe { libc::kill(*p as i32, libc::SIGTERM) };
    }
    for p in &pids {
        if !wait_for_exit(*p, Duration::from_secs(5)) {
            // SAFETY: as above.
            unsafe { libc::kill(*p as i32, libc::SIGKILL) };
        }
    }
    pids.len()
}

#[cfg(not(unix))]
pub fn stop_agents() -> usize {
    0
}

/// `pgrep` output: one pid per line.
pub fn parse_pids(s: &str) -> Vec<u32> {
    s.lines().filter_map(|l| l.trim().parse().ok()).collect()
}

/// Wait until process `pid` has ended (at most `limit`). `true` when it is gone.
pub fn wait_for_exit(pid: u32, limit: Duration) -> bool {
    let t0 = std::time::Instant::now();
    loop {
        if !alive(pid) {
            return true;
        }
        if t0.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists. A zombie child counts as gone (`waitpid` reaps it).
    unsafe {
        let mut status = 0;
        if libc::waitpid(pid as i32, &mut status, libc::WNOHANG) == pid as i32 {
            return false;
        }
        libc::kill(pid as i32, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

#[cfg(not(unix))]
fn alive(_pid: u32) -> bool {
    false
}

/// macOS: move the bundle to the Trash (`-[NSFileManager trashItemAtURL:resultingItemURL:error:]`), else delete it.
/// Linux: delete the AppImage.
fn remove_app(p: &Path) -> std::io::Result<&'static str> {
    #[cfg(target_os = "macos")]
    if trash(p) {
        return Ok("moved to the Trash:");
    }
    remove_path(p).map(|()| "deleted")
}

#[cfg(target_os = "macos")]
fn trash(p: &Path) -> bool {
    use std::ffi::{c_char, c_void, CString};
    use std::os::unix::ffi::OsStrExt;
    #[link(name = "Foundation", kind = "framework")]
    extern "C" {}
    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }
    let Ok(path) = CString::new(p.as_os_str().as_bytes()) else { return false };
    // SAFETY: objc_msgSend is called through function-pointer types that match each method's signature:
    // `+[NSString stringWithUTF8String:]` (C string -> object), `+[NSURL fileURLWithPath:]` (object -> object),
    // `+[NSFileManager defaultManager]` (-> object) and `-trashItemAtURL:resultingItemURL:error:` (object, two
    // nullable out-pointers -> BOOL, one byte). Classes and results are checked for null; the objects are
    // autoreleased or shared, and this short-lived process does not release them.
    unsafe {
        let send0: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let send1: unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let send_trash: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void, *mut c_void) -> u8 =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let (ns_string, ns_url, ns_fm) = (objc_getClass(c"NSString".as_ptr()), objc_getClass(c"NSURL".as_ptr()), objc_getClass(c"NSFileManager".as_ptr()));
        if ns_string.is_null() || ns_url.is_null() || ns_fm.is_null() {
            return false;
        }
        let s = send1(ns_string, sel_registerName(c"stringWithUTF8String:".as_ptr()), path.as_ptr().cast());
        if s.is_null() {
            return false;
        }
        let url = send1(ns_url, sel_registerName(c"fileURLWithPath:".as_ptr()), s.cast_const());
        let fm = send0(ns_fm, sel_registerName(c"defaultManager".as_ptr()));
        if url.is_null() || fm.is_null() {
            return false;
        }
        let sel = sel_registerName(c"trashItemAtURL:resultingItemURL:error:".as_ptr());
        send_trash(fm, sel, url, std::ptr::null_mut(), std::ptr::null_mut()) != 0
    }
}

/// Write the helper's log where the user and support can find it after the data folder is gone:
/// `<temp>/vouch-compute-uninstall.log`. It holds no keys, tokens or job data.
pub fn write_log(lines: &[String]) -> PathBuf {
    let p = std::env::temp_dir().join("vouch-compute-uninstall.log");
    let _ = std::fs::write(&p, lines.join("\n") + "\n");
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::governor::Settings;

    fn dirs(home: &Path) -> Dirs {
        Dirs { home: home.into(), data_local: home.join("dl"), config: home.join("cfg"), cache: home.join("cache") }
    }

    #[test]
    fn data_paths_cover_the_agent_and_the_webview_on_each_os() {
        let h = Path::new("/h");
        let id = "com.vouchcompute.app";
        let mac = user_data_paths("macos", &Dirs { data_local: h.join("Library/Application Support"), config: h.join("Library/Application Support"), cache: h.join("Library/Caches"), home: h.into() }, id);
        for want in [
            "Library/Application Support/com.vouchcompute.app",
            "Library/Caches/com.vouchcompute.app",
            "Library/HTTPStorages/com.vouchcompute.app",
            "Library/Preferences/com.vouchcompute.app.plist",
            "Library/Saved Application State/com.vouchcompute.app.savedState",
            "Library/WebKit/com.vouchcompute.app",
            "Library/Logs/com.vouchcompute.app",
        ] {
            assert!(mac.contains(&h.join(want)), "macOS misses {want}: {mac:?}");
        }
        assert_eq!(mac.iter().filter(|p| p.ends_with("Application Support/com.vouchcompute.app")).count(), 1, "no duplicates");
        let linux = user_data_paths("linux", &dirs(h), id);
        assert_eq!(linux, vec![h.join("dl").join(id), h.join("cfg").join(id), h.join("cache").join(id)]);
        let win = user_data_paths("windows", &dirs(h), id);
        assert_eq!(win, vec![h.join("dl").join(id), h.join("cfg").join(id)]);
        // every path is under the user's home and names the bundle id: nothing else can be deleted
        for p in mac.iter().chain(&linux).chain(&win) {
            assert!(p.starts_with(h) && p.to_string_lossy().contains(id), "{p:?}");
        }
    }

    #[test]
    fn login_items_follow_the_autostart_plugin() {
        let h = Path::new("/h");
        assert_eq!(login_item_paths("macos", &dirs(h), "Vouch Compute"), vec![h.join("Library/LaunchAgents/Vouch Compute.plist")]);
        assert_eq!(login_item_paths("linux", &dirs(h), "Vouch Compute"), vec![h.join("cfg/autostart/Vouch Compute.desktop")]);
        assert!(login_item_paths("windows", &dirs(h), "Vouch Compute").is_empty());
    }

    #[test]
    fn keep_settings_only_drops_the_identity_and_logs_but_keeps_models_and_settings() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let settings = Settings { power_pct: 42, ..Settings::default() };
        let st = State {
            device_id: Some("dev-1".into()),
            device_key_id: Some("kid".into()),
            trust_ceiling: Some("capped".into()),
            keyset_max_version: 7,
            settings: settings.clone(),
            refresh_token_sealed: Some("sealed".into()),
            account_email: Some("a@example.com".into()),
            tpm_key_name: Some("k-r1".into()),
            software_key: true,
            ..State::default()
        };
        st.save(dir).unwrap();
        for f in ["device-key.sealed", "device-key.rotating.sealed", "control.token", "config.json"] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        std::fs::write(dir.join("logs").join("core.log"), "log").unwrap();
        std::fs::create_dir_all(dir.join("models").join("bge-m3")).unwrap();
        std::fs::write(dir.join("models").join("bge-m3").join("model.onnx"), "weights").unwrap();

        keep_settings_only(dir).unwrap();

        let kept = State::load(dir);
        assert_eq!(kept, State { settings, keyset_max_version: 7, ..State::default() });
        for gone in ["device-key.sealed", "device-key.rotating.sealed", "control.token", "logs"] {
            assert!(!dir.join(gone).exists(), "{gone} was kept");
        }
        assert!(dir.join("models/bge-m3/model.onnx").is_file() && dir.join("config.json").is_file());
        // idempotent, and harmless on an empty folder
        keep_settings_only(dir).unwrap();
        let empty = tempfile::tempdir().unwrap();
        keep_settings_only(empty.path()).unwrap();
        assert!(!empty.path().join("state.json").exists(), "no state.json is created");
    }

    // The tests never touch the TPM (`prefer_tpm: false`): a developer's own dev-build keys stay.
    #[test]
    fn delete_keys_removes_the_sealed_key_files() {
        let d = tempfile::tempdir().unwrap();
        for f in KEY_FILES {
            std::fs::write(d.path().join(f), "k").unwrap();
        }
        assert_eq!(delete_keys(d.path(), false), 2);
        assert!(KEY_FILES.iter().all(|f| !d.path().join(f).exists()));
    }

    #[tokio::test]
    async fn forget_device_without_registration_deletes_keys_and_creates_none() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("device-key.sealed"), "not a key").unwrap();
        let cfg = Config { vault_url: "http://127.0.0.1:9".into(), prefer_tpm: false, ..Config::default() };
        let (revoke, _) = forget_device(d.path(), &cfg).await;
        assert_eq!(revoke, Revoke::NotRegistered);
        assert!(!d.path().join("device-key.sealed").exists());
    }

    #[tokio::test]
    async fn forget_device_with_no_server_still_deletes_the_key_within_the_limit() {
        let d = tempfile::tempdir().unwrap();
        let key = crate::identity::software_key(d.path()).unwrap();
        State { device_id: Some("dev-1".into()), device_key_id: Some(key.device_key_id()), software_key: true, ..State::default() }.save(d.path()).unwrap();
        drop(key);
        // nothing listens on port 9 (discard): the revoke fails fast, the key goes anyway
        let cfg = Config { vault_url: "http://127.0.0.1:9".into(), prefer_tpm: false, ..Config::default() };
        let t0 = std::time::Instant::now();
        let (revoke, keys) = forget_device(d.path(), &cfg).await;
        assert!(matches!(revoke, Revoke::Failed(_)), "{revoke:?}");
        assert!(t0.elapsed() <= REVOKE_LIMIT + Duration::from_secs(1));
        assert!(keys >= 1 && !d.path().join("device-key.sealed").exists());
    }

    #[test]
    fn choices_and_arguments() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(DataChoice::from_args(&a(&[])), DataChoice::Leave);
        assert_eq!(DataChoice::from_args(&a(&["--delete-data"])), DataChoice::Delete);
        assert_eq!(DataChoice::from_args(&a(&["--keep-data"])), DataChoice::KeepModels);
        assert_eq!(
            AppUninstall::from_args(&a(&["--app-pid", "42", "--remove-app", "/Applications/Vouch Compute.app", "--self-delete"])),
            AppUninstall { app_pid: Some(42), remove_app: Some("/Applications/Vouch Compute.app".into()), self_delete: true }
        );
        assert_eq!(AppUninstall::from_args(&a(&["--app-pid", "x"])), AppUninstall::default());
        assert_eq!(parse_pids("12\n 34 \nx\n"), vec![12, 34]);
    }

    #[test]
    fn only_an_app_bundle_or_an_appimage_is_removed_as_the_app() {
        let d = tempfile::tempdir().unwrap();
        let bundle = d.path().join("Vouch Compute.app");
        std::fs::create_dir_all(bundle.join("Contents")).unwrap();
        std::fs::write(bundle.join("Contents").join("Info.plist"), "<plist/>").unwrap();
        let image = d.path().join("Vouch Compute_0.3.0_amd64.AppImage");
        std::fs::write(&image, "elf").unwrap();
        assert!(removable_app("macos", &bundle));
        assert!(removable_app("linux", &image));
        assert!(!removable_app("macos", d.path()), "a plain folder");
        assert!(!removable_app("linux", d.path()));
        assert!(!removable_app("linux", &bundle));
        assert!(!removable_app("macos", &image));
        assert!(!removable_app("windows", &image));
        assert!(!removable_app("linux", Path::new("relative.AppImage")));
    }

    #[test]
    fn remove_path_handles_files_folders_and_missing_paths() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        std::fs::write(&f, "x").unwrap();
        let dir = d.path().join("a");
        std::fs::create_dir_all(dir.join("b")).unwrap();
        std::fs::write(dir.join("b").join("c"), "x").unwrap();
        remove_path(&f).unwrap();
        remove_path(&dir).unwrap();
        remove_path(&d.path().join("missing")).unwrap();
        assert!(!f.exists() && !dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn wait_for_exit_sees_a_process_end() {
        let mut c = std::process::Command::new("sleep").arg("0.3").spawn().unwrap();
        assert!(wait_for_exit(c.id(), Duration::from_secs(5)));
        let _ = c.wait();
        assert!(!wait_for_exit(std::process::id(), Duration::from_millis(200)), "this process is alive");
    }
}
