//! Tauri build script. On Windows with the GNU toolchain, `windres` cannot open files under a non-ASCII
//! path (this repo lives under "AIİnference"), so the window icon is copied to OUT_DIR (an ASCII path
//! because CARGO_TARGET_DIR is ASCII) and passed explicitly.
use std::{env, fs, path::PathBuf};

/// `externalBin` sidecars. tauri-build copies every sidecar from `binaries/<name>-<triple>` to
/// `target/<profile>/<name>`, which is exactly where cargo puts the real `pool-core` / `pool-runner`. Under the
/// Tauri CLI (`tauri build` / `tauri dev`, which set `TAURI_ENV_PLATFORM`) scripts/sidecars.mjs has just built
/// the real binaries into `binaries/`, so the copy is wanted. A plain `cargo build/test/clippy --workspace` has no
/// sidecars (or stale ones from an earlier `tauri dev`): copying them overwrote the freshly built agent and runner
/// in the target dir, depending on build order, and the tests then started an empty or old runner. Plain cargo
/// builds therefore drop `bundle.externalBin` through tauri-build's `TAURI_CONFIG` merge.
fn sidecars_only_under_tauri_cli() {
    println!("cargo:rerun-if-env-changed=TAURI_ENV_PLATFORM");
    if env::var_os("TAURI_ENV_PLATFORM").is_some() {
        return;
    }
    match env::var("TAURI_CONFIG") {
        Err(_) => env::set_var("TAURI_CONFIG", r#"{"bundle":{"externalBin":null}}"#),
        Ok(_) => println!("cargo:warning=TAURI_CONFIG is set outside the Tauri CLI; sidecars in binaries/ are copied to the target dir"),
    }
}

/// The pinned runtime packs of the target (`crates/pool-runner/packs.json`: `backends/ort-directml/` on Windows x64,
/// `backends/ort-cpu/` on macOS arm64 and Linux x64), bundled by `tauri.<os>.conf.json`. The real files come from
/// `node scripts/runtime-packs.mjs`, which checks each against its pin and replaces any file that does not match.
/// * Non-release builds: a missing file gets an empty placeholder so a fresh checkout can `cargo build/test/clippy`.
///   A placeholder never matches its pin, so the agent and the runner refuse the pack at job start (ONNX jobs
///   do not run) and runtime-packs.mjs replaces it.
/// * Release builds (`POOL_RELEASE=1`): every pinned file must be present with its pinned SHA-256; a missing file, a
///   placeholder or any other mismatch fails the build, so no release bundle ships without the exact pinned pack.
fn runtime_packs() {
    use sha2::{Digest, Sha256};
    let table = "../../crates/pool-runner/packs.json";
    println!("cargo:rerun-if-changed={table}");
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target = format!("{os}-{arch}");
    let doc: serde_json::Value = serde_json::from_str(&fs::read_to_string(table).expect("read packs.json")).expect("packs.json parses");
    let release = env::var("POOL_RELEASE").as_deref() == Ok("1");
    for pack in doc["packs"].as_array().expect("packs array").iter().filter(|p| p["target"] == target.as_str()) {
        let dir = PathBuf::from("backends").join(pack["dir"].as_str().expect("pack dir"));
        fs::create_dir_all(&dir).unwrap();
        for f in pack["files"].as_array().expect("pack files") {
            let (name, pin) = (f["name"].as_str().expect("file name"), f["sha256"].as_str().expect("file sha256"));
            let p = dir.join(name);
            println!("cargo:rerun-if-changed={}", p.display());
            if release {
                let got = fs::read(&p).map(|b| hex(&Sha256::digest(&b))).unwrap_or_default();
                assert!(
                    got == pin,
                    "release build: runtime pack file {} is missing, a placeholder or does not match its pin (run `node scripts/runtime-packs.mjs`)",
                    p.display()
                );
            } else if !p.exists() {
                println!("cargo:warning=runtime pack file {} missing; writing a placeholder (run `node scripts/runtime-packs.mjs`)", p.display());
                fs::write(&p, b"").unwrap();
            }
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Release-signing configuration (`POOL_RELEASE=1`): the app uses the release updater
/// channel, which needs the release keys and endpoint at build time, and never a dev key.
fn release_channel() {
    println!("cargo::rustc-check-cfg=cfg(app_release)");
    println!("cargo:rerun-if-env-changed=POOL_RELEASE");
    println!("cargo:rerun-if-env-changed=VOUCH_RELEASE_UPDATER_PUBKEYS");
    println!("cargo:rerun-if-env-changed=VOUCH_RELEASE_UPDATE_URL");
    if env::var("POOL_RELEASE").as_deref() != Ok("1") {
        return;
    }
    let keys = env::var("VOUCH_RELEASE_UPDATER_PUBKEYS").unwrap_or_default();
    let url = env::var("VOUCH_RELEASE_UPDATE_URL").unwrap_or_default();
    assert!(!keys.trim().is_empty(), "POOL_RELEASE=1 needs VOUCH_RELEASE_UPDATER_PUBKEYS (the release updater public keys)");
    assert!(url.starts_with("https://"), "POOL_RELEASE=1 needs an https VOUCH_RELEASE_UPDATE_URL");
    let src = fs::read_to_string("src/updater.rs").unwrap_or_default();
    for k in keys.split(',').map(str::trim).filter(|k| !k.is_empty()) {
        assert!(!src.contains(k), "a dev updater key is listed as a release key");
    }
    println!("cargo:rustc-cfg=app_release");
    println!("cargo:rustc-env=VOUCH_RELEASE_UPDATER_PUBKEYS={keys}");
    println!("cargo:rustc-env=VOUCH_RELEASE_UPDATE_URL={url}");
}

/// This binary's build time for the update policy (`update_policy.rs`): an update signed before it is an old
/// release. `SOURCE_DATE_EPOCH` (reproducible builds) wins over the clock.
fn build_time() {
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    let t = env::var("SOURCE_DATE_EPOCH").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or_else(|| {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    });
    println!("cargo:rustc-env=APP_BUILD_UNIX_S={t}");
}

/// The end-to-end test build of the packaged app (`POOL_E2E=1`, T-337, client/e2e): the shell talks to an agent
/// that uses the release bundle id, so it must too. Never together with the release-signing configuration.
fn e2e_build() {
    println!("cargo::rustc-check-cfg=cfg(app_e2e)");
    println!("cargo:rerun-if-env-changed=POOL_E2E");
    if env::var("POOL_E2E").as_deref() != Ok("1") {
        return;
    }
    assert!(env::var("POOL_RELEASE").as_deref() != Ok("1"), "POOL_E2E=1 is a test build and never a release (POOL_RELEASE=1)");
    println!("cargo:rustc-cfg=app_e2e");
}

fn main() {
    build_time();
    release_channel();
    e2e_build();
    sidecars_only_under_tauri_cli();
    runtime_packs();
    let mut attrs = tauri_build::Attributes::new();
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let out = PathBuf::from(env::var("OUT_DIR").unwrap());
        let ico = out.join("app-icon.ico");
        fs::copy("icons/icon.ico", &ico).expect("copy icon.ico");
        println!("cargo:rerun-if-changed=icons/icon.ico");
        attrs = attrs.windows_attributes(tauri_build::WindowsAttributes::new().window_icon_path(ico));
    }
    tauri_build::try_build(attrs).expect("tauri build script");
}
