//! The end-to-end test build only (`app_e2e`, T-337), on Windows, when started by Edge WebDriver (tauri-driver sets
//! `TAURI_WEBVIEW_AUTOMATION=true`). Never compiled into a release: the release guard refuses `POOL_E2E` with
//! `POOL_RELEASE`, and the release marker check refuses the e2e binaries.
//!
//! msedgedriver starts a WebView2 app with its switches (`--remote-debugging-port=0`, ...) in the
//! `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS` environment variable and its own profile folder in
//! `WEBVIEW2_USER_DATA_FOLDER`, then waits for WebView2 to write `DevToolsActivePort` there. Tauri (wry) always passes
//! its own additional arguments and data folder through the WebView2 API, and the runtime then ignores the
//! environment: the browser starts without a debugging port in the app's own folder, and the session fails with
//! "DevToolsActivePort file doesn't exist". So the e2e build creates its main window itself, with wry's arguments and
//! msedgedriver's merged and msedgedriver's folder. The suite names the app's own data folder as that folder
//! (`webviewOptions.userDataFolder`), so the page keeps its storage across restarts as it does on a real computer.
#![cfg_attr(not(all(app_e2e, windows)), allow(dead_code))]

use std::path::PathBuf;

use tauri::utils::config::WindowConfig;
use tauri::{App, Context, WebviewWindowBuilder, Wry};

/// wry's defaults on Windows (it drops them when arguments are given): no mini menu, no SmartScreen, autoplay.
const WRY_FEATURES_OFF: &str = "msWebOOUI,msPdfOOUI,msSmartScreenProtection";
const WRY_ARGS: &str = "--autoplay-policy=no-user-gesture-required";

pub struct Automation {
    window: WindowConfig,
    args: String,
    data_dir: Option<PathBuf>,
}

/// Under WebDriver: stop Tauri from creating the main window from the config, and keep what is needed to create it in
/// `setup`. `None` (nothing changes) for an ordinary start of the e2e build.
pub fn take(context: &mut Context<Wry>) -> Option<Automation> {
    if std::env::var("TAURI_WEBVIEW_AUTOMATION").as_deref() != Ok("true") {
        return None;
    }
    let driver_args = std::env::var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").ok().filter(|a| !a.trim().is_empty())?;
    let window = context.config_mut().app.windows.iter_mut().find(|w| w.label == "main")?;
    window.create = false;
    Some(Automation {
        window: window.clone(),
        args: merge_args(&driver_args),
        data_dir: std::env::var_os("WEBVIEW2_USER_DATA_FOLDER").filter(|d| !d.is_empty()).map(PathBuf::from),
    })
}

impl Automation {
    pub fn create_main(&self, app: &App) -> tauri::Result<()> {
        let mut b = WebviewWindowBuilder::from_config(app.handle(), &self.window)?.additional_browser_args(&self.args);
        if let Some(d) = &self.data_dir {
            b = b.data_directory(d.clone());
        }
        b.build().map(|_| ())
    }
}

/// wry's arguments plus the driver's. Chromium reads only the last `--disable-features`, so both lists go into one.
fn merge_args(driver: &str) -> String {
    let mut off = vec![WRY_FEATURES_OFF.to_string()];
    let mut rest = vec![WRY_ARGS.to_string()];
    for a in driver.split_whitespace() {
        match a.strip_prefix("--disable-features=") {
            Some(f) => off.push(f.to_string()),
            None => rest.push(a.to_string()),
        }
    }
    format!("--disable-features={} {}", off.join(","), rest.join(" "))
}

#[cfg(test)]
mod tests {
    use super::merge_args;

    #[test]
    fn one_disable_features_list_and_the_driver_switches() {
        let a = merge_args("--disable-features=IgnoreDuplicateNavs,Prewarm --remote-debugging-port=0 --enable-automation");
        assert_eq!(a.matches("--disable-features=").count(), 1);
        assert!(a.starts_with("--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,IgnoreDuplicateNavs,Prewarm "));
        assert!(a.contains(" --remote-debugging-port=0") && a.contains(" --enable-automation"));
        assert!(a.contains("--autoplay-policy=no-user-gesture-required"));
    }
}
