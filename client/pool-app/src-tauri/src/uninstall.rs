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

/// The agent's arguments for the uninstall helper.
#[cfg_attr(windows, allow(dead_code))]
pub fn helper_args(app_pid: u32, remove_app: Option<&Path>, self_delete: bool) -> Vec<String> {
    let mut a = vec!["uninstall-app".to_string(), "--app-pid".into(), app_pid.to_string()];
    if let Some(p) = remove_app {
        a.push("--remove-app".into());
        a.push(p.display().to_string());
    }
    if self_delete {
        a.push("--self-delete".into());
    }
    a
}

/// Start the uninstall, then quit the app.
pub fn start(app: &AppHandle) -> Result<(), String> {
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
    Ok(())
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
    let (helper, remove_app, self_delete) = match kind() {
        "macos" => (core, bundle_of(exe), false),
        "appimage" => {
            // an AppImage runs from a mount that goes away when the app quits: run a copy of the agent from the
            // temp folder, which deletes itself at the end
            let copy = std::env::temp_dir().join(format!("vouch-compute-uninstall-{}", std::process::id()));
            std::fs::copy(&core, &copy).map_err(|e| e.to_string())?;
            std::fs::set_permissions(&copy, std::os::unix::fs::PermissionsExt::from_mode(0o700)).map_err(|e| e.to_string())?;
            (copy, std::env::var_os("APPIMAGE").map(PathBuf::from), true)
        }
        _ => (core, None, false),
    };
    std::process::Command::new(&helper)
        .args(helper_args(std::process::id(), remove_app.as_deref(), self_delete))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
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
        assert_eq!(helper_args(7, None, false), ["uninstall-app", "--app-pid", "7"]);
        assert_eq!(
            helper_args(7, Some(Path::new("/a/Vouch Compute.app")), true),
            ["uninstall-app", "--app-pid", "7", "--remove-app", "/a/Vouch Compute.app", "--self-delete"]
        );
    }
}
