//! Uninstall (T-257, T-330): what the app leaves on a computer, and how it is removed.
//!
//! * Windows: the NSIS uninstaller (`pool-app/src-tauri/windows/hooks.nsh`) stops the app, the agent and the runner,
//!   then runs `pool-core uninstall-cleanup` ([`cleanup`]), which also deletes the data folders (unless the user keeps
//!   them) and `backends\` in the install folder. The uninstaller itself deletes the program files one by one and the
//!   login item (HKCU `Run` value). NSIS never deletes a folder recursively: its `RMDir /r` follows junctions, so a
//!   junction inside our folders would make it delete the target's files ([`remove_path`] removes links as links).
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
        old.settings_only().save(data_dir)?;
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
///
/// Links are removed as links and never entered: a symlink, and on Windows a junction or any other reparse point,
/// whether it is `p` itself or anywhere inside it. `std::fs::remove_dir_all` already works that way (it opens every
/// entry without following reparse points); when it stops early (a file in use), [`sweep`] removes what it can of
/// the rest the same way, so no link is left inside a folder we failed to delete.
pub fn remove_path(p: &Path) -> std::io::Result<()> {
    let m = match std::fs::symlink_metadata(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(m) => m,
    };
    if is_link(&m) {
        return unlink(p, &m);
    }
    if !m.is_dir() {
        return std::fs::remove_file(p);
    }
    match std::fs::remove_dir_all(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => {
            sweep(p);
            match std::fs::symlink_metadata(p) {
                Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(e),
            }
        }
    }
}

/// [`remove_path`], retried for up to `limit` while it fails: on Windows the window's WebView2 processes can hold
/// files in the data folder for a moment after the app has closed.
pub fn remove_path_retrying(p: &Path, limit: Duration) -> std::io::Result<()> {
    let t0 = std::time::Instant::now();
    loop {
        match remove_path(p) {
            Ok(()) => return Ok(()),
            Err(e) if t0.elapsed() >= limit => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(250)),
        }
    }
}

/// A link that must be removed as such and never entered: a symlink, or on Windows any reparse point (junctions,
/// directory symlinks, mount points; `is_symlink` covers only the name-surrogate kinds).
fn is_link(m: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    m.file_type().is_symlink()
}

/// Remove the link `p` itself. A directory link on Windows (a junction or a directory symlink) is removed with
/// `RemoveDirectory`, which deletes the reparse point and leaves the target alone; a non-empty folder that is a
/// reparse point of another kind cannot be removed this way and is left (and reported).
fn unlink(p: &Path, m: &std::fs::Metadata) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        if m.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return std::fs::remove_dir(p);
        }
    }
    #[cfg(not(windows))]
    let _ = m;
    std::fs::remove_file(p)
}

/// Best effort, for what `remove_dir_all` left: every link in `dir` is removed as a link (never entered), every
/// other file and empty folder is deleted, and errors are skipped.
fn sweep(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(m) = std::fs::symlink_metadata(&p) else { continue };
        if is_link(&m) {
            let _ = unlink(&p, &m);
        } else if m.is_dir() {
            sweep(&p);
            let _ = std::fs::remove_dir(&p);
        } else {
            let _ = std::fs::remove_file(&p);
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// How long a data folder gets to become free (see [`remove_path_retrying`]).
pub const REMOVE_LIMIT: Duration = Duration::from_secs(5);

/// The bundle id whose folders the uninstall deletes: [`pool_proto::BUNDLE_ID`]. Dev builds only: the Windows
/// installer test sets `POOL_UNINSTALL_BUNDLE_ID` to its own throwaway id, so it never touches a developer's data, and
/// the job sandbox's Windows profile is then left alone too (see [`cleanup`]).
pub fn bundle_id() -> String {
    test_bundle_id().unwrap_or_else(|| pool_proto::BUNDLE_ID.to_string())
}

fn test_bundle_id() -> Option<String> {
    if !cfg!(feature = "dev-trust") {
        return None;
    }
    std::env::var("POOL_UNINSTALL_BUNDLE_ID").ok().filter(|v| !v.is_empty() && v != "." && v != ".." && !v.contains(['/', '\\', ':']))
}

/// The data folder chosen with `POOL_DATA_DIR` (dev builds only, [`config::data_dir_override`]) is deleted only when
/// it looks like ours: it holds `state.json` or `config.json`, and it is neither the home folder nor a folder above
/// it (nor a filesystem root). Anything else is left alone, whatever the environment says.
pub fn data_dir_is_deletable(dir: &Path, home: &Path) -> bool {
    if !dir.is_absolute() || !(dir.join("state.json").is_file() || dir.join("config.json").is_file()) {
        return false;
    }
    let (Ok(dir), Ok(home)) = (std::fs::canonicalize(dir), std::fs::canonicalize(home)) else { return false };
    dir.parent().is_some() && !home.starts_with(&dir)
}

/// The data folders of the current user ([`user_data_paths`]), and the dev data folder when it may be deleted.
fn data_paths_to_delete(os: &str, d: &Dirs) -> (Vec<PathBuf>, Vec<String>) {
    let mut paths = user_data_paths(os, d, &bundle_id());
    let mut log = Vec::new();
    if let Some(dir) = config::data_dir_override() {
        if data_dir_is_deletable(&dir, &d.home) {
            if !paths.contains(&dir) {
                paths.push(dir);
            }
        } else {
            log.push(format!("not deleting {}: not a Vouch Compute data folder, or the home folder", dir.display()));
        }
    }
    (paths, log)
}

/// What the Windows uninstaller asks `uninstall-cleanup` for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataChoice {
    /// The uninstall step of a reinstall: leave the data and the device as they are.
    Leave,
    /// A real uninstall (the default): remove the device and its keys, then delete the data folders.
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

/// `pool-core uninstall-cleanup [--delete-data | --keep-data] [--remove-backends]`, run by the Windows uninstaller
/// once the agent is stopped. With a data choice it removes this device and its keys, then deletes the data folders
/// (`--delete-data`) or only the identity and the logs (`--keep-data`). `--remove-backends` (a real uninstall)
/// deletes `backends\` next to this program, the runtime libraries in the install folder. Every recursive delete of
/// the uninstall happens here, with [`remove_path`]. Always removes the job sandbox's OS profile (and, when the models
/// stay, the sandbox's read access to them). Returns lines for the uninstaller's log.
pub async fn cleanup(choice: DataChoice, remove_backends: bool) -> Vec<String> {
    // every line carries the time since the start, so a slow uninstall shows which step took the time
    let t0 = std::time::Instant::now();
    let mut log = Vec::new();
    let note = |log: &mut Vec<String>, line: String| log.push(format!("[{:.1} s] {line}", t0.elapsed().as_secs_f64()));
    let data_dir = config::default_data_dir();
    if choice != DataChoice::Leave {
        let cfg = Config::load(&data_dir);
        let (revoke, keys) = forget_device(&data_dir, &cfg).await;
        note(&mut log, revoke.message());
        note(&mut log, format!("removed {keys} device key(s)"));
    }
    if choice == DataChoice::Delete {
        match Dirs::current() {
            Some(d) => {
                let (paths, notes) = data_paths_to_delete(crate::platform::os_name(), &d);
                for n in notes {
                    note(&mut log, n);
                }
                for p in paths {
                    match remove_path_retrying(&p, REMOVE_LIMIT) {
                        Ok(()) => note(&mut log, format!("deleted {}", p.display())),
                        Err(e) => note(&mut log, format!("could not delete everything in {}: {e}", p.display())),
                    }
                }
            }
            None => note(&mut log, "could not find the user's folders; the data folders were not deleted".into()),
        }
    }
    if remove_backends {
        match std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("backends"))) {
            Some(b) => match remove_path_retrying(&b, REMOVE_LIMIT) {
                Ok(()) => note(&mut log, format!("deleted {}", b.display())),
                Err(e) => note(&mut log, format!("could not delete everything in {}: {e}", b.display())),
            },
            None => note(&mut log, "could not find the install folder; backends were not deleted".into()),
        }
    }
    if choice == DataChoice::KeepModels {
        let models: Vec<PathBuf> =
            std::fs::read_dir(data_dir.join("models")).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
        pool_sandbox::revoke_stale_grants(&models);
        match keep_settings_only(&data_dir) {
            Ok(()) => note(&mut log, "kept the downloaded models and the settings; removed the logs and this device's identity".into()),
            Err(e) => note(&mut log, format!("could not clean the data folder: {e}")),
        }
    }
    if test_bundle_id().is_none() {
        pool_sandbox::remove_os_profiles();
    }
    log
}

/// Arguments of `pool-core uninstall-app` (macOS and Linux).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppUninstall {
    /// The app's process: the helper waits for it to end before it deletes the window's storage.
    pub app_pid: Option<u32>,
    /// The folder of the agent and runner programs to stop (matched by full path). Default: this program's folder;
    /// an AppImage's helper runs from a copy and gets the AppImage's own folder.
    pub agent_dir: Option<PathBuf>,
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
                "--agent-dir" => a.agent_dir = it.next().map(PathBuf::from).filter(|p| p.is_absolute()),
                "--remove-app" => a.remove_app = it.next().map(PathBuf::from),
                "--self-delete" => a.self_delete = true,
                _ => {}
            }
        }
        a
    }
}

/// Is `p` something the helper may remove as "the app": on macOS a `.app` bundle whose `CFBundleIdentifier` is
/// `bundle_id` (this app, never another one), on Linux an `.AppImage` file. The path comes from the app itself; this
/// keeps a wrong value from deleting anything else. A symlink is never "the app".
pub fn removable_app(os: &str, p: &Path, bundle_id: &str) -> bool {
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let not_link = std::fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink());
    p.is_absolute()
        && not_link
        && match os {
            "macos" => {
                name.ends_with(".app")
                    && std::fs::read_to_string(p.join("Contents").join("Info.plist")).is_ok_and(|s| plist_bundle_id(&s).as_deref() == Some(bundle_id))
            }
            "linux" => name.to_ascii_lowercase().ends_with(".appimage") && p.is_file(),
            _ => false,
        }
}

/// `CFBundleIdentifier` of an XML `Info.plist` (as Tauri writes it). Anything else (a binary plist) gives `None`.
pub fn plist_bundle_id(xml: &str) -> Option<String> {
    const KEY: &str = "<key>CFBundleIdentifier</key>";
    let rest = xml[xml.find(KEY)? + KEY.len()..].trim_start().strip_prefix("<string>")?;
    Some(rest[..rest.find("</string>")?].trim().to_string())
}

/// `pool-core uninstall-app`: the in-app uninstall on macOS and Linux (see the module docs). Returns the log lines.
pub async fn run_app_uninstall(a: &AppUninstall) -> Vec<String> {
    let os = crate::platform::os_name();
    let mut log = vec![format!("uninstall {} on {os}", crate::display_version())];
    if os == "windows" {
        log.push("on Windows the uninstaller does this".into());
        return log;
    }
    let agent_dir = a.agent_dir.clone().or_else(|| std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)));
    let stopped = agent_dir.as_deref().map(stop_agents).unwrap_or(0);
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
    let mut login_items = Vec::new();
    if let Some(d) = Dirs::current() {
        login_items = login_item_paths(os, &d, config::PRODUCT_NAME);
        let (data, notes) = data_paths_to_delete(os, &d);
        log.extend(notes);
        for p in login_items.iter().chain(&data) {
            match remove_path(p) {
                Ok(()) => {}
                Err(e) => log.push(format!("could not remove {}: {e}", p.display())),
            }
        }
    }
    if let Some(app) = &a.remove_app {
        if removable_app(os, app, &bundle_id()) {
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
            let _ = std::fs::remove_file(&me);
            // the app copies the helper into a private folder of its own (mkdtemp): remove that folder too
            if let Some(dir) = me.parent().filter(|d| d.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(HELPER_DIR_PREFIX))) {
                let _ = std::fs::remove_dir(dir);
            }
        }
    }
    log.push("done".into());
    // last: unloading the login item's launchd job ends that job's processes (the app, if launchd started it, has quit)
    for p in &login_items {
        unload_login_item(os, p);
    }
    log
}

/// The name prefix of the private temporary folder the app copies the helper into (AppImage; `pool-app`'s
/// `uninstall.rs`).
pub const HELPER_DIR_PREFIX: &str = "vouch-compute-uninstall-";

/// macOS: once the LaunchAgent's plist is gone, `launchctl bootout gui/<uid>/<label>`, so the job does not stay loaded
/// until the user logs out. The autostart plugin's label is the plist's file name without `.plist`. Elsewhere nothing.
fn unload_login_item(os: &str, plist: &Path) {
    #[cfg(unix)]
    if os == "macos" {
        if let Some(label) = plist.file_stem().and_then(|s| s.to_str()) {
            // SAFETY: getuid has no preconditions.
            let uid = unsafe { libc::getuid() };
            let _ = std::process::Command::new("/bin/launchctl")
                .arg("bootout")
                .arg(format!("gui/{uid}/{label}"))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    #[cfg(not(unix))]
    let _ = (os, plist);
}

/// The programs [`stop_agents`] stops: the agent and the job runner in `dir`.
pub fn agent_programs(dir: &Path) -> [PathBuf; 2] {
    [dir.join("pool-core"), dir.join("pool-runner")]
}

/// Is `exe` (a process's program, as the OS reports it) one of `programs`? Linux reports a program whose file was
/// deleted or replaced as `<path> (deleted)`.
pub fn is_program(exe: &Path, programs: &[PathBuf]) -> bool {
    programs.iter().any(|p| {
        let mut deleted = p.as_os_str().to_os_string();
        deleted.push(" (deleted)");
        exe == p || exe.as_os_str() == deleted
    })
}

/// Stop every process of this user that runs our agent (`pool-core`) or job runner (`pool-runner`) from `dir`,
/// matched by the full path of its program (`/proc/<pid>/exe` on Linux, `proc_pidpath` on macOS), never by name, and
/// except this process: SIGTERM, then SIGKILL after 5 s. Returns how many were found.
#[cfg(unix)]
pub fn stop_agents(dir: &Path) -> usize {
    let me = std::process::id();
    let mut programs = agent_programs(dir).to_vec();
    if let Ok(real) = std::fs::canonicalize(dir) {
        programs.extend(agent_programs(&real));
    }
    let pids: Vec<u32> = all_pids()
        .into_iter()
        .filter(|p| *p != me && *p > 1)
        // SAFETY: signal 0 only checks that this process may signal `p`, i.e. that it is one of this user's.
        .filter(|p| unsafe { libc::kill(*p as i32, 0) } == 0)
        .filter(|p| program_of(*p).is_some_and(|e| is_program(&e, &programs)))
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
pub fn stop_agents(_dir: &Path) -> usize {
    0
}

#[cfg(target_os = "linux")]
fn all_pids() -> Vec<u32> {
    std::fs::read_dir("/proc").map(|rd| rd.flatten().filter_map(|e| e.file_name().to_str().and_then(|n| n.parse().ok())).collect()).unwrap_or_default()
}

/// The process's program. The agent and the job runner make themselves non-dumpable (no crash dump may carry hardware
/// identifiers or job data), and the kernel then hides `/proc/<pid>/exe` from everyone without CAP_SYS_PTRACE: from
/// their own user always, and from root in a container. The end-to-end suite found the agent still running after an
/// uninstall because of this (T-337). For those processes the path they were started with (argv[0], from
/// `/proc/<pid>/cmdline`) is used. [`stop_agents`] only ever signals this user's own processes, so a process that names
/// itself like ours can only get its own user's process stopped.
#[cfg(target_os = "linux")]
fn program_of(pid: u32) -> Option<PathBuf> {
    if let Ok(p) = std::fs::read_link(format!("/proc/{pid}/exe")) {
        return Some(p);
    }
    let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv0 = cmd.split(|b| *b == 0).next().filter(|a| a.starts_with(b"/"))?;
    use std::os::unix::ffi::OsStrExt;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(argv0)))
}

#[cfg(target_os = "macos")]
fn all_pids() -> Vec<u32> {
    // SAFETY: with a null buffer proc_listallpids returns the number of processes; then it fills at most `buffersize`
    // bytes of `buf` (sized with room for processes started in between) and returns how many pids it wrote.
    unsafe {
        let n = libc::proc_listallpids(std::ptr::null_mut(), 0);
        if n <= 0 {
            return Vec::new();
        }
        let mut buf = vec![0 as libc::c_int; n as usize + 256];
        let size = (buf.len() * std::mem::size_of::<libc::c_int>()) as libc::c_int;
        let got = libc::proc_listallpids(buf.as_mut_ptr().cast(), size);
        buf.truncate(got.clamp(0, buf.len() as libc::c_int) as usize);
        buf.into_iter().filter(|p| *p > 0).map(|p| p as u32).collect()
    }
}

#[cfg(target_os = "macos")]
fn program_of(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0u8; 4096]; // PROC_PIDPATHINFO_MAXSIZE
    // SAFETY: proc_pidpath writes at most `buffersize` bytes into `buf` and returns the path's length (0 on failure).
    let n = unsafe { libc::proc_pidpath(pid as libc::c_int, buf.as_mut_ptr().cast(), buf.len() as u32) };
    (n > 0).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..n as usize])))
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn all_pids() -> Vec<u32> {
    Vec::new()
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn program_of(_pid: u32) -> Option<PathBuf> {
    None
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
/// `<temp>/vouch-compute-uninstall.log` (macOS: the per-user temp folder; Linux: usually the shared `/tmp`). It holds
/// no keys, tokens or job data. See [`write_log_in`].
pub fn write_log(lines: &[String]) -> Option<PathBuf> {
    write_log_in(&std::env::temp_dir(), lines)
}

/// The log is always a new file, readable by this user only (0600), and never written through a link: it is opened
/// with `O_CREAT | O_EXCL` and `O_NOFOLLOW`, so a file or symlink someone else planted under the name is never
/// opened, truncated or followed. When the name is taken (an earlier log, or a planted file), the log goes to a unique
/// name, `vouch-compute-uninstall-<uid>-<random>.log`. `None` when no file could be created.
pub fn write_log_in(dir: &Path, lines: &[String]) -> Option<PathBuf> {
    use std::io::Write;
    let text = lines.join("\n") + "\n";
    let names = std::iter::once("vouch-compute-uninstall.log".to_string()).chain((0..8).map(|_| unique_log_name()));
    for name in names {
        let p = dir.join(name);
        match new_private_file(&p) {
            Ok(mut f) => return f.write_all(text.as_bytes()).ok().map(|()| p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => continue,
            Err(_) => return None,
        }
    }
    None
}

fn new_private_file(p: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    o.open(p)
}

fn unique_log_name() -> String {
    use rand_core::RngCore;
    #[cfg(unix)]
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let uid = 0;
    format!("vouch-compute-uninstall-{uid}-{:016x}.log", rand_core::OsRng.next_u64())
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
            AppUninstall { app_pid: Some(42), agent_dir: None, remove_app: Some("/Applications/Vouch Compute.app".into()), self_delete: true }
        );
        assert_eq!(AppUninstall::from_args(&a(&["--app-pid", "x"])), AppUninstall::default());
        let abs = std::env::temp_dir();
        let given = AppUninstall::from_args(&a(&["--agent-dir", &abs.display().to_string()]));
        assert_eq!(given.agent_dir, Some(abs));
        assert_eq!(AppUninstall::from_args(&a(&["--agent-dir", "relative/dir"])).agent_dir, None, "only an absolute folder");
    }

    const ID: &str = "com.vouchcompute.app";

    fn plist(id: &str) -> String {
        format!("<?xml version=\"1.0\"?>\n<plist version=\"1.0\">\n<dict>\n  <key>CFBundleName</key>\n  <string>Vouch Compute</string>\n  <key>CFBundleIdentifier</key>\n  <string>{id}</string>\n</dict>\n</plist>\n")
    }

    #[test]
    fn only_our_app_bundle_or_an_appimage_is_removed_as_the_app() {
        let d = tempfile::tempdir().unwrap();
        let bundle = d.path().join("Vouch Compute.app");
        std::fs::create_dir_all(bundle.join("Contents")).unwrap();
        std::fs::write(bundle.join("Contents").join("Info.plist"), plist(ID)).unwrap();
        let other = d.path().join("Other.app");
        std::fs::create_dir_all(other.join("Contents")).unwrap();
        std::fs::write(other.join("Contents").join("Info.plist"), plist("com.example.other")).unwrap();
        let image = d.path().join("Vouch Compute_0.3.0_amd64.AppImage");
        std::fs::write(&image, "elf").unwrap();
        assert!(removable_app("macos", &bundle, ID));
        assert!(!removable_app("macos", &bundle, "com.vouchcompute.app.dev"), "another channel's bundle id");
        assert!(!removable_app("macos", &other, ID), "another app's bundle");
        assert!(removable_app("linux", &image, ID));
        assert!(!removable_app("macos", d.path(), ID), "a plain folder");
        assert!(!removable_app("linux", d.path(), ID));
        assert!(!removable_app("linux", &bundle, ID));
        assert!(!removable_app("macos", &image, ID));
        assert!(!removable_app("windows", &image, ID));
        assert!(!removable_app("linux", Path::new("relative.AppImage"), ID));
        #[cfg(unix)]
        {
            let link = d.path().join("Link.AppImage");
            std::os::unix::fs::symlink(&image, &link).unwrap();
            assert!(!removable_app("linux", &link, ID), "a symlink is not the app");
        }
    }

    #[test]
    fn plist_bundle_ids() {
        assert_eq!(plist_bundle_id(&plist(ID)).as_deref(), Some(ID));
        assert_eq!(plist_bundle_id("<plist/>"), None);
        assert_eq!(plist_bundle_id("<key>CFBundleIdentifier</key><integer>1</integer>"), None);
        assert_eq!(plist_bundle_id("bplist00"), None);
    }

    #[test]
    fn processes_are_matched_by_full_program_path() {
        let dir = Path::new("/opt/Vouch Compute/bin");
        let programs = agent_programs(dir);
        assert!(is_program(&dir.join("pool-core"), &programs));
        assert!(is_program(&dir.join("pool-runner"), &programs));
        assert!(is_program(Path::new(&format!("{} (deleted)", programs[0].display())), &programs));
        assert!(!is_program(Path::new("/home/dev/src/target/debug/pool-core"), &programs), "a same-named program elsewhere");
        assert!(!is_program(&dir.join("pool-core-old"), &programs));
        assert!(!is_program(&dir.join("VouchCompute"), &programs));
    }

    #[test]
    fn an_env_chosen_data_dir_is_deleted_only_when_it_is_ours() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let ours = home.join("dev-data");
        let foreign = home.join("Documents");
        std::fs::create_dir_all(&ours).unwrap();
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(ours.join("state.json"), "{}").unwrap();
        std::fs::write(foreign.join("notes.txt"), "mine").unwrap();
        assert!(data_dir_is_deletable(&ours, &home));
        assert!(!data_dir_is_deletable(&foreign, &home), "no marker file");
        std::fs::write(home.join("config.json"), "{}").unwrap();
        assert!(!data_dir_is_deletable(&home, &home), "the home folder itself");
        std::fs::write(d.path().join("state.json"), "{}").unwrap();
        assert!(!data_dir_is_deletable(d.path(), &home), "a folder above the home folder");
        assert!(!data_dir_is_deletable(Path::new("relative"), &home));
        assert!(!data_dir_is_deletable(&home.join("missing"), &home));
    }

    // A link inside our folders (a models folder the user moved to another drive with a junction or a symlink) is
    // removed as a link: the files it points to stay.
    #[test]
    fn remove_path_removes_links_without_following_them() {
        let d = tempfile::tempdir().unwrap();
        let victim = d.path().join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("canary.txt"), "keep me").unwrap();
        let data = d.path().join("data");
        std::fs::create_dir_all(data.join("models")).unwrap();
        std::fs::write(data.join("state.json"), "{}").unwrap();
        link_dir(&victim, &data.join("models").join("moved"));
        link_dir(&victim, &d.path().join("top-link"));
        remove_path(&data).unwrap();
        assert!(!data.exists(), "the data folder was left");
        assert_eq!(std::fs::read_to_string(victim.join("canary.txt")).unwrap(), "keep me", "a linked folder's files were deleted");
        // the path itself a link: only the link goes
        remove_path(&d.path().join("top-link")).unwrap();
        assert!(std::fs::symlink_metadata(d.path().join("top-link")).is_err());
        assert!(victim.join("canary.txt").is_file());
    }

    // What `remove_dir_all` leaves after an error is swept the same way: links go as links, never entered.
    #[test]
    fn sweep_removes_links_and_files_but_never_enters_a_link() {
        let d = tempfile::tempdir().unwrap();
        let victim = d.path().join("victim");
        std::fs::create_dir_all(victim.join("sub")).unwrap();
        std::fs::write(victim.join("sub").join("canary.txt"), "keep me").unwrap();
        let data = d.path().join("data");
        std::fs::create_dir_all(data.join("a").join("b")).unwrap();
        std::fs::write(data.join("a").join("b").join("f"), "x").unwrap();
        link_dir(&victim, &data.join("a").join("link"));
        sweep(&data);
        assert!(!data.exists());
        assert!(victim.join("sub").join("canary.txt").is_file());
    }

    #[cfg(unix)]
    fn link_dir(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    // A junction (what a user makes with `mklink /J`, no administrator rights needed)
    #[cfg(windows)]
    fn link_dir(target: &Path, link: &Path) {
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "mklink /J failed");
        assert!(is_link(&std::fs::symlink_metadata(link).unwrap()), "a junction is a link");
    }

    #[test]
    fn the_log_is_a_new_private_file_and_never_follows_a_planted_name() {
        let d = tempfile::tempdir().unwrap();
        let lines = vec!["uninstall".to_string(), "done".to_string()];
        let first = write_log_in(d.path(), &lines).unwrap();
        assert_eq!(first, d.path().join("vouch-compute-uninstall.log"));
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "uninstall\ndone\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&first).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // the name is taken: a new, unique file; the old one is not touched
        let second = write_log_in(d.path(), &["again".to_string()]).unwrap();
        assert_ne!(second, first);
        assert!(second.file_name().unwrap().to_str().unwrap().starts_with("vouch-compute-uninstall-"));
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "uninstall\ndone\n");
        #[cfg(unix)]
        {
            // a symlink planted under the name is neither followed nor truncated
            let e = tempfile::tempdir().unwrap();
            let victim = e.path().join("victim");
            std::fs::write(&victim, "precious").unwrap();
            std::os::unix::fs::symlink(&victim, e.path().join("vouch-compute-uninstall.log")).unwrap();
            let p = write_log_in(e.path(), &lines).unwrap();
            assert_ne!(p, e.path().join("vouch-compute-uninstall.log"));
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
        }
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
