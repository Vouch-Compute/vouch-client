//! "Uninstall Vouch Compute" in Settings (T-330). The page can only start it; it passes nothing (no path, no
//! option), so what runs is fixed here:
//! * Windows: the NSIS uninstaller next to the app (`uninstall.exe`). Its hooks stop the app, the agent and the
//!   runner, remove this device from the account and delete the data (`windows/hooks.nsh`).
//! * macOS and Linux: the agent binary next to the app, as `pool-core uninstall-app` (see `pool_core::uninstall`),
//!   detached, so it outlives the app. It stops the agent and the runner, waits for the app to quit, removes this
//!   device from the account and deletes the data and the login item, then the app itself: the `.app` bundle goes to
//!   the Trash, an AppImage file is deleted. A `.deb` install keeps the program, which the user removes with the
//!   package manager (the page says how).
//!
//! On macOS and Linux nothing else asks before the data goes, so the app first shows a native confirmation dialog
//! from Rust ([`confirm`]); the page's own "Uninstall now" button is only the first click, and a page that calls the
//! command by itself still meets the dialog. The page has no dialog permission. On Windows the uninstaller's window
//! is that confirmation.
//!
//! The app quits right after the start.

use std::path::{Path, PathBuf};

use tauri::AppHandle;

/// How this copy was installed, for the page's text: "windows", "macos", "appimage" or "package".
pub fn kind() -> &'static str {
    kind_for(std::env::consts::OS, std::env::var_os("APPIMAGE").is_some())
}

pub fn kind_for(os: &str, appimage: bool) -> &'static str {
    match os {
        "windows" => "windows",
        "macos" => "macos",
        _ if appimage => "appimage",
        _ => "package",
    }
}

/// The `.app` bundle that holds `exe` (`<bundle>.app/Contents/MacOS/<exe>`), if it runs from one. (macOS and Linux
/// paths only, and the tests.)
#[cfg_attr(windows, allow(dead_code))]
pub fn bundle_of(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    (macos.file_name()? == "MacOS" && contents.file_name()? == "Contents" && bundle.extension()? == "app").then(|| bundle.to_path_buf())
}

/// The agent's arguments for the uninstall helper. `agent_dir`: the folder of the agent and runner programs, which
/// the helper stops by full path (needed when the helper runs from a copy).
#[cfg_attr(windows, allow(dead_code))]
pub fn helper_args(app_pid: u32, agent_dir: Option<&Path>, remove_app: Option<&Path>, self_delete: bool) -> Vec<String> {
    let mut a = vec!["uninstall-app".to_string(), "--app-pid".into(), app_pid.to_string()];
    if let Some(d) = agent_dir {
        a.push("--agent-dir".into());
        a.push(d.display().to_string());
    }
    if let Some(p) = remove_app {
        a.push("--remove-app".into());
        a.push(p.display().to_string());
    }
    if self_delete {
        a.push("--self-delete".into());
    }
    a
}

/// Confirm (macOS, Linux), start the uninstall, then quit the app. `Ok(false)`: the user cancelled. Runs on the main
/// thread (a sync command), where the native dialog has to run.
pub fn start(app: &AppHandle) -> Result<bool, String> {
    if !confirm(app) {
        return Ok(false);
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or_else(|| crate::i18n::t("error.noAppFolder"))?;
    spawn(app, &exe, dir).map_err(|e| crate::i18n::tv("error.uninstall.failed", &[("detail", &e)]))?;
    // let the page get its answer, then quit: the uninstaller waits for the app (Windows: its "app is running" check;
    // macOS/Linux: the helper waits for this process to end)
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        app.exit(0);
    });
    Ok(true)
}

/// Windows: the uninstaller's own window asks (and offers to keep the models and settings).
#[cfg(windows)]
fn confirm(_app: &AppHandle) -> bool {
    true
}

/// macOS and Linux: a native warning dialog, in the app's language, over the main window. Only "Uninstall" goes on;
/// closing the dialog or "Cancel" does not.
#[cfg(unix)]
fn confirm(app: &AppHandle) -> bool {
    use rfd::{MessageButtons, MessageDialog, MessageDialogResult, MessageLevel};
    use tauri::Manager;
    let t = crate::i18n::t;
    let (yes, no) = (t("uninstallDialog.confirm"), t("uninstallDialog.cancel"));
    let mut d = MessageDialog::new()
        .set_level(MessageLevel::Warning)
        .set_title(t("uninstallDialog.title"))
        .set_description(t("uninstallDialog.message"))
        .set_buttons(MessageButtons::OkCancelCustom(yes.clone(), no));
    if let Some(w) = app.get_webview_window("main") {
        d = d.set_parent(&w);
    }
    match d.show() {
        MessageDialogResult::Ok | MessageDialogResult::Yes => true,
        MessageDialogResult::Custom(label) => label == yes,
        _ => false,
    }
}

#[cfg(windows)]
fn spawn(_app: &AppHandle, _exe: &Path, dir: &Path) -> Result<(), String> {
    let uninstaller = dir.join("uninstall.exe");
    if !uninstaller.is_file() {
        return Err(crate::i18n::t("error.uninstall.notFound"));
    }
    std::process::Command::new(uninstaller).spawn().map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(unix)]
fn spawn(app: &AppHandle, exe: &Path, dir: &Path) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use tauri_plugin_autostart::ManagerExt;
    // the login item first: the plugin knows its exact entry (the helper removes the usual paths too)
    let _ = app.autolaunch().disable();
    let core = dir.join("pool-core");
    let (helper, agent_dir, remove_app, self_delete) = match kind() {
        "macos" => (core, None, bundle_of(exe), false),
        // an AppImage runs from a mount that goes away when the app quits: run a copy of the agent from a private
        // temporary folder, which the copy deletes at the end; it stops the agent and the runner in the mount
        "appimage" => (private_copy(&core)?, Some(dir), std::env::var_os("APPIMAGE").map(PathBuf::from), true),
        _ => (core, None, None, false),
    };
    std::process::Command::new(&helper)
        .args(helper_args(std::process::id(), agent_dir, remove_app.as_deref(), self_delete))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The name prefix of the helper's private folder (`pool_core::uninstall::HELPER_DIR_PREFIX`: the helper removes a
/// folder with this name when it deletes itself).
#[cfg_attr(windows, allow(dead_code))]
pub const HELPER_DIR_PREFIX: &str = "vouch-compute-uninstall-";

/// Copy `program` into a new private folder in the temp folder (`mkdtemp`, mode 0700, so no other user can plant or
/// swap anything in it) as a new file (`O_CREAT | O_EXCL`, mode 0700), and return the copy's path. The folder stays
/// for the helper, which deletes the copy and the folder at the end.
#[cfg(unix)]
pub fn private_copy(program: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    // mkdtemp with an explicit 0700: tempfile's default for a folder is 0777 less the umask
    let dir = tempfile::Builder::new()
        .prefix(HELPER_DIR_PREFIX)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(|e| e.to_string())?;
    let copy = dir.path().join("pool-core");
    let mut src = std::fs::File::open(program).map_err(|e| e.to_string())?;
    let mut dst = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o700).open(&copy).map_err(|e| e.to_string())?;
    std::io::copy(&mut src, &mut dst).map_err(|e| e.to_string())?;
    dst.sync_all().map_err(|e| e.to_string())?;
    drop(dst);
    let _kept = dir.keep();
    Ok(copy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        assert_eq!(kind_for("windows", false), "windows");
        assert_eq!(kind_for("macos", true), "macos");
        assert_eq!(kind_for("linux", true), "appimage");
        assert_eq!(kind_for("linux", false), "package");
        assert!(["windows", "macos", "appimage", "package"].contains(&kind()));
    }

    #[test]
    fn bundle_is_found_only_inside_an_app() {
        let p = Path::new("/Applications/Vouch Compute.app/Contents/MacOS/VouchCompute");
        assert_eq!(bundle_of(p), Some(PathBuf::from("/Applications/Vouch Compute.app")));
        assert_eq!(bundle_of(Path::new("/usr/bin/VouchCompute")), None);
        assert_eq!(bundle_of(Path::new("/tmp/x/Contents/MacOS/VouchCompute")), None);
        assert_eq!(bundle_of(Path::new("VouchCompute")), None);
    }

    #[test]
    fn helper_arguments() {
        assert_eq!(helper_args(7, None, None, false), ["uninstall-app", "--app-pid", "7"]);
        assert_eq!(
            helper_args(7, Some(Path::new("/tmp/.mount_x/usr/bin")), Some(Path::new("/a/Vouch Compute.app")), true),
            ["uninstall-app", "--app-pid", "7", "--agent-dir", "/tmp/.mount_x/usr/bin", "--remove-app", "/a/Vouch Compute.app", "--self-delete"]
        );
    }

    #[test]
    fn helper_folder_prefix_matches_the_agent() {
        assert_eq!(HELPER_DIR_PREFIX, "vouch-compute-uninstall-");
    }

    // R3 (T-330): the AppImage helper copy lives in a fresh 0700 folder, as a new 0700 file
    #[cfg(unix)]
    #[test]
    fn the_helper_copy_is_private_and_new() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let program = d.path().join("pool-core");
        std::fs::write(&program, b"#!/bin/sh\n").unwrap();
        let a = private_copy(&program).unwrap();
        let b = private_copy(&program).unwrap();
        assert_ne!(a.parent(), b.parent(), "each copy gets its own folder");
        for c in [&a, &b] {
            let dir = c.parent().unwrap();
            assert!(dir.file_name().unwrap().to_str().unwrap().starts_with(HELPER_DIR_PREFIX));
            assert_eq!(std::fs::metadata(dir).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(std::fs::metadata(c).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(std::fs::read(c).unwrap(), b"#!/bin/sh\n");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}
