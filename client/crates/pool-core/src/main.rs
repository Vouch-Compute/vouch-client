//! `pool-core` binary.
//!
//!   pool-core                 agent + local control channel for the Vouch Compute app (default)
//!   pool-core --headless      agent + control channel, logs to stderr (P1 worker mode)
//!   pool-core version
//!   pool-core sandbox-probe [probe args]   dev builds only: run `pool-runner probe` in the job sandbox (e2e)
//!   pool-core uninstall-cleanup [--delete-data | --keep-data] [--remove-backends]   run by the Windows uninstaller (`uninstall::cleanup`)
//!   pool-core uninstall-app [--app-pid N] [--agent-dir DIR] [--remove-app PATH] [--self-delete]   the app's "Uninstall" on macOS/Linux
//!
//! Data dir: the per-user local app data dir (`POOL_DATA_DIR` in dev builds only). Config: `<data>/config.json` and
//! `POOL_ENGINE_WS_URL`, `POOL_VAULT_URL`, `POOL_WEB_URL`, `POOL_RUNNER_PATH`; release builds ignore the endpoint
//! values and always use the release hosts.

use pool_core::{agent::Agent, config};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("version") {
        println!("pool-core {} (protocol {}; {})", pool_core::display_version(), pool_proto::PROTOCOL_VERSION, pool_proto::BUILD_INFO);
        return Ok(());
    }
    // no crash dump may carry hardware identifiers or job data
    pool_core::hwids::disable_crash_dumps();
    if args.first().map(String::as_str) == Some("sandbox-probe") {
        return sandbox_probe(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("uninstall-cleanup") {
        let remove_backends = args[1..].iter().any(|a| a == "--remove-backends");
        for line in pool_core::uninstall::cleanup(pool_core::uninstall::DataChoice::from_args(&args[1..]), remove_backends).await {
            println!("{line}");
        }
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("uninstall-app") {
        let lines = pool_core::uninstall::run_app_uninstall(&pool_core::uninstall::AppUninstall::from_args(&args[1..])).await;
        pool_core::uninstall::write_log(&lines);
        return Ok(());
    }
    let headless = args.iter().any(|a| a == "--headless");
    let data_dir = config::default_data_dir();
    std::fs::create_dir_all(data_dir.join("logs"))?;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    if headless {
        // colours only on a terminal: a supervisor or test harness that captures stderr gets plain lines
        tracing_subscriber::fmt().with_env_filter(filter).with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr())).init();
    } else {
        let log = std::fs::OpenOptions::new().create(true).append(true).open(data_dir.join("logs").join("core.log"))?;
        tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false).with_writer(std::sync::Mutex::new(log)).init();
    }
    let cfg = config::Config::load(&data_dir);
    #[cfg(feature = "dev-trust")]
    if !cfg.dev_trust_roots.is_empty() && std::env::var_os(pool_proto::trust::DEV_ROOTS_ENV).is_none() {
        // edition 2021: set before any thread reads the environment; inherited by the sandboxed runner
        std::env::set_var(pool_proto::trust::DEV_ROOTS_ENV, cfg.dev_trust_roots.join(","));
    }
    tracing::info!("pool-core {} starting; data dir {}; {}", pool_core::display_version(), data_dir.display(), pool_proto::BUILD_INFO);
    // single instance: bind the control endpoint before starting any session
    let listener = match pool_core::control::bind(&data_dir) {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("{e}; exiting");
            eprintln!("{e}");
            return Ok(());
        }
    };
    let agent = Agent::new(data_dir, cfg)?;
    tracing::info!("device key storage: {:?}", agent.key_storage());
    let a = agent.clone();
    tokio::select! {
        _ = agent.run() => {}
        r = pool_core::control::serve(a, listener) => { r?; }
        _ = tokio::signal::ctrl_c() => {}
    }
    Ok(())
}

/// Dev builds only (e2e): start `pool-runner probe...` through `pool-sandbox` with the same profile, limits and
/// readable dirs a job gets (`runner_client`), and print `{"level", "report"}`. The live e2e suite runs it while
/// the agent is executing a real job, next to an inspection of that job's runner process, to show the sandbox
/// still blocks network and file access. Release builds refuse it.
fn sandbox_probe(args: &[String]) -> anyhow::Result<()> {
    if !cfg!(feature = "dev-trust") {
        anyhow::bail!("sandbox-probe is only available in dev builds");
    }
    use std::io::Read;
    let cfg = config::Config::load(&config::default_data_dir());
    let mut readable = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--model-dir" {
            if let Some(d) = it.next() {
                readable.push(std::path::PathBuf::from(d));
            }
        }
    }
    let sc = pool_sandbox::SandboxConfig {
        readable_dirs: readable,
        memory_limit_bytes: 8 << 30,
        cpu_rate_pct: Some(pool_core::runner_client::RUNNER_CPU_CAP_PCT),
        // dev diagnostics: POOL_SANDBOX_NO_LPAC=1 probes a regular AppContainer (GPU diagnosis)
        lpac: std::env::var("POOL_SANDBOX_NO_LPAC").as_deref() != Ok("1"),
        env: vec![],
        // dev diagnostics: POOL_SANDBOX_GPU=1 probes with the macOS GPU (Metal) allowances
        gpu: std::env::var("POOL_SANDBOX_GPU").as_deref() == Ok("1"),
    };
    let mut probe_args = vec!["probe".to_string()];
    probe_args.extend(args.iter().filter(|a| *a != "--no-harden").cloned());
    let mut s = pool_sandbox::spawn_sandboxed(&cfg.runner_exe(), &probe_args, &sc)?;
    drop(std::mem::replace(&mut s.stdin, Box::new(std::io::sink())));
    let mut stderr = std::mem::replace(&mut s.stderr, Box::new(std::io::empty()));
    let drain = std::thread::spawn(move || {
        let mut e = String::new();
        let _ = stderr.read_to_string(&mut e);
        e
    });
    let mut out = String::new();
    s.stdout.read_to_string(&mut out)?;
    let code = s.process.wait()?;
    let err = drain.join().unwrap_or_default();
    let report: serde_json::Value = serde_json::from_str(out.trim()).unwrap_or(serde_json::Value::Null);
    println!("{}", serde_json::json!({ "level": format!("{:?}", s.level), "exit": code, "report": report, "stderr": err.chars().take(2000).collect::<String>() }));
    Ok(())
}
