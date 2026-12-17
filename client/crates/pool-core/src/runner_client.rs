//! Runs jobs in sandboxed `pool-runner` processes (pool-sandbox) over the memory-only pipe protocol
//! (`pool_runner::ipc`). The [`Preempt`] handle kills the whole sandbox at once; the pre-emption SLA (GPU released
//! within 5 s p95) is met because the kill is immediate.
//!
//! Paid jobs get a fresh process each. The **benchmark** runs on a **warm** runner ([`WarmRunner`], [`RunMode::Warm`]):
//! one sandboxed process verifies the bundle and builds the session once, then takes one input after another for
//! the whole signed window, as the engine's reference worker does with its preloaded model. A fresh process per input
//! measured mostly start-up: 2.3 GB of bge-m3 to read and hash, a session to build, and on one Windows test PC
//! 25 s of antivirus wait per start (T-327), against well under a second of inference. The warm process is the same
//! sandbox with the same limits; it is stopped on pre-emption, on any runner error, when the governor pauses, when
//! another model or KeySet is needed, at the end of the benchmark and after [`WARM_IDLE`] without work.
//!
//! A warm runner across paid jobs (T-231) changes the one-job-per-process isolation between buyers and waits for
//! vault's review (CR-T328-01): [`WARM_PAID_JOBS`].

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use pool_runner::ipc::{read_frame, write_frame, RunRequest, RunResponse};
use pool_sandbox::{spawn_sandboxed, KillHandle, SandboxConfig, SandboxLevel, SandboxProcess};

use crate::registry::CachedModel;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum RunError {
    #[error("input rejected: {0}")]
    InputRejected(String),
    #[error("bundle invalid: {0}")]
    BundleInvalid(String),
    #[error("runner failed: {0}")]
    Failed(String),
    #[error("pre-empted")]
    Preempted,
}

#[derive(Debug, Clone)]
pub struct RunOutput {
    pub output: Vec<u8>,
    pub format: String,
    pub units_device_milli: Option<u64>,
    pub backend: Option<String>,
    pub sandbox: SandboxLevel,
    /// The runner's own time for the model call alone ([`RunResponse::infer_ms`]).
    pub infer_ms: Option<u64>,
}

/// Kill switch for the running job (shared with the governor loop).
#[derive(Clone, Default)]
pub struct Preempt {
    slot: Arc<Mutex<Option<KillHandle>>>,
    fired: Arc<AtomicBool>,
}

impl Preempt {
    pub fn fire(&self) {
        self.fired.store(true, Ordering::SeqCst);
        if let Some(k) = self.slot.lock().unwrap().as_ref() {
            k.kill();
        }
    }
    pub fn fired(&self) -> bool {
        self.fired.load(Ordering::SeqCst)
    }
}

/// Hard ceiling on the runner's share of the machine's CPU (Windows Job Object; `nice` elsewhere). The same
/// for the benchmark and for jobs, so delivered throughput stays comparable with the benchmark.
pub const RUNNER_CPU_CAP_PCT: u8 = 90;

pub struct RunnerClient {
    pub exe: PathBuf,
    pub memory_limit_bytes: u64,
    /// The GPU backend pack directory ([`pool_runner::accel`]); `None` = no GPU path.
    pub ort_pack_dir: Option<PathBuf>,
    /// macOS: candle embedding jobs may use the GPU through Metal: the user's "Use the GPU" setting is on and the
    /// runner reports a Metal build ([`runner_supports_metal`]). Their sandbox then gets the Metal allowances
    /// ([`SandboxConfig::gpu`]); every other job runs with the GPU forced off.
    pub metal_gpu: bool,
    /// The warm runner for ONNX Runtime embedding jobs.
    pub warm: WarmRunner,
}

/// How long a warm runner keeps its model loaded without work (memory, and GPU memory with DirectML).
pub const WARM_IDLE: Duration = Duration::from_secs(120);

/// Paid jobs on the warm runner: off until vault approves CR-T328-01 (a process shared by jobs of different buyers).
pub const WARM_PAID_JOBS: bool = false;

/// How [`RunnerClient::run`] runs an input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// A fresh sandboxed process for this input only.
    OneJob,
    /// The warm process for this model when the runtime supports it ([`warm_job`]); a fresh process otherwise.
    Warm,
}

/// Can this input use the warm runner? ONNX Runtime embeddings only: the runtime whose load dominates a run, and
/// whose runner keeps the loaded session between inputs (`pool_runner::backends::Loaded`).
pub fn warm_job(runtime: &str, input_format: &str, language: Option<&str>) -> bool {
    runtime == "onnxruntime" && input_format == pool_proto::EMBED_BATCH_FORMAT && language.is_none()
}

/// What a warm process was started for. Another key stops it and starts a new one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WarmKey {
    model_hash: [u8; 32],
    model_dir: PathBuf,
    input_format: String,
    keyset_sha256: [u8; 32],
}

/// One running warm process.
struct Warm {
    key: WarmKey,
    stdin: Box<dyn Write + Send>,
    stdout: Box<dyn Read + Send>,
    process: Box<dyn SandboxProcess>,
    kill: KillHandle,
    level: SandboxLevel,
    stderr: Option<std::thread::JoinHandle<String>>,
    started: Instant,
    last_used: Instant,
    runs: u64,
}

impl Warm {
    /// Kill the process, wait for it (which also ends its sandbox grants) and return its exit code and stderr.
    fn stop(mut self, why: &str) -> (Option<i32>, String) {
        self.kill.kill();
        self.stdin = Box::new(std::io::sink());
        let code = self.process.wait().ok();
        let stderr = self.stderr.take().and_then(|h| h.join().ok()).unwrap_or_default();
        tracing::info!("warm runner stopped ({why}) after {} runs in {:?}", self.runs, self.started.elapsed());
        (code, stderr)
    }
}

impl Drop for Warm {
    fn drop(&mut self) {
        if self.stderr.is_some() {
            self.kill.kill();
            let _ = self.process.wait();
        }
    }
}

/// The warm runner slot (at most one warm process) and its idle reaper.
#[derive(Default)]
pub struct WarmRunner {
    slot: Arc<Mutex<Option<Warm>>>,
    /// Stop the warm process as soon as it is free (the governor paused).
    release: Arc<AtomicBool>,
    reaper: std::sync::OnceLock<()>,
}

impl WarmRunner {
    /// Stop the warm process now, or right after the run it is busy with (the governor paused: free the memory and
    /// the GPU; a running job is pre-empted separately).
    pub fn release(&self) {
        self.release.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.slot.try_lock() {
            if let Some(w) = g.take() {
                w.stop("paused");
            }
            self.release.store(false, Ordering::SeqCst);
        }
    }

    /// Whether a warm process is running (tests and diagnostics).
    pub fn is_warm(&self) -> bool {
        self.slot.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    fn start_reaper(&self) {
        self.reaper.get_or_init(|| {
            let slot: Weak<Mutex<Option<Warm>>> = Arc::downgrade(&self.slot);
            let release = self.release.clone();
            let _ = std::thread::Builder::new().name("warm-runner-reaper".into()).spawn(move || loop {
                std::thread::sleep(Duration::from_secs(5));
                let Some(slot) = slot.upgrade() else { return };
                let Ok(mut g) = slot.try_lock() else { continue };
                let idle = g.as_ref().is_some_and(|w| w.last_used.elapsed() >= WARM_IDLE);
                if idle || release.swap(false, Ordering::SeqCst) {
                    if let Some(w) = g.take() {
                        w.stop(if idle { "idle" } else { "paused" });
                    }
                }
            });
        });
    }
}

/// What the sandbox needs for one job's runtime. ONNX Runtime jobs get the pinned backend pack, after it verified
/// here (the runner verifies it again before loading): read access to its directory and a regular AppContainer,
/// because the Less-Privileged AppContainer refuses to load DirectML/ONNX Runtime. Every
/// other job keeps the LPAC. A missing or mismatching pack adds nothing: the runner then refuses the ONNX job.
pub fn runtime_sandbox(runtime: &str, pack: Option<&std::path::Path>) -> (Vec<PathBuf>, Vec<(String, String)>, bool) {
    if runtime != "onnxruntime" {
        return (vec![], vec![], true);
    }
    match pack.map(|p| (p, pool_runner::accel::verify_pack(p))) {
        Some((p, Ok(_))) => (
            vec![p.to_path_buf()],
            vec![(pool_runner::accel::PACK_ENV.to_string(), p.to_string_lossy().into_owned())],
            false,
        ),
        Some((p, Err(e))) => {
            tracing::warn!("runtime pack at {} not used: {e}", p.display());
            (vec![], vec![], true)
        }
        None => (vec![], vec![], true),
    }
}

/// macOS: does the runner at `exe` say it is a Metal build (`pool-runner capabilities`)? This ties the GPU sandbox
/// rules to the one switch, pool-runner's `metal` feature: an agent never opens the GPU driver to a runner that cannot
/// use it. The runner is asked inside the sandbox (no GPU rules) with a 5 s limit; any failure means no.
pub fn runner_supports_metal(exe: &std::path::Path) -> bool {
    if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return false;
    }
    let Ok(mut s) = pool_sandbox::spawn_sandboxed(exe, &["capabilities".to_string()], &SandboxConfig::default()) else {
        return false;
    };
    drop(std::mem::replace(&mut s.stdin, Box::new(std::io::sink())));
    let kill = s.process.kill_handle();
    let mut stdout = std::mem::replace(&mut s.stdout, Box::new(std::io::empty()));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout, &mut out);
        let _ = tx.send(out);
    });
    let out = match rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(out) => out,
        Err(_) => {
            kill.kill();
            String::new()
        }
    };
    let _ = s.process.wait();
    reports_metal(&out)
}

/// `{"metal": true}` and nothing else counts as yes.
fn reports_metal(capabilities_json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(capabilities_json.trim())
        .ok()
        .and_then(|v| v.get("metal")?.as_bool())
        .unwrap_or(false)
}

/// macOS: does this job get the Metal GPU allowances? Only candle embedding jobs (candle is the runtime with a Metal
/// backend; transcription runs faster on the CPU, see `pool_runner::accel::candle_transcription_device`), and only
/// when the user lets the app use the GPU.
pub fn metal_gpu_job(runtime: &str, input_format: &str, metal_gpu: bool) -> bool {
    cfg!(target_os = "macos") && metal_gpu && runtime == "candle" && input_format == pool_proto::EMBED_BATCH_FORMAT
}

impl RunnerClient {
    /// `language`: the optional BCP 47 hint from the signed `LeaseEnvelope`, passed to Whisper.
    #[allow(clippy::too_many_arguments)]
    pub async fn run(
        &self,
        keyset_cose: &[u8],
        model: &CachedModel,
        input_format: &str,
        input: Vec<u8>,
        language: Option<&str>,
        preempt: Preempt,
        mode: RunMode,
    ) -> Result<RunOutput, RunError> {
        let mut req = RunRequest {
            language: language.map(str::to_string),
            warm: false,
            keyset_b64: pool_proto::keys::b64(keyset_cose),
            manifest_b64: pool_proto::keys::b64(&model.manifest_cose),
            expected_model_hash_hex: hex::encode(model.model_hash),
            model_dir: model.dir.to_string_lossy().into(),
            input_format: input_format.into(),
            max_output_bytes: 64 << 20,
        };
        // The sandbox for a new process. Built only when one is started: it re-verifies the runtime pack (tens of MB
        // hashed), which a warm process already did when it started. Repeating it per input took ~30 ms of every
        // 46 ms legacy benchmark run on the Windows test PC.
        let (runtime, input_kind, ort_pack_dir, memory_limit_bytes, metal_gpu) = (
            model.manifest.runtime.clone(),
            model.manifest.input_format.clone(),
            self.ort_pack_dir.clone(),
            self.memory_limit_bytes,
            self.metal_gpu,
        );
        let model_dir = model.dir.clone();
        let make_cfg = move || {
            let (extra_dirs, mut env, lpac) = runtime_sandbox(&runtime, ort_pack_dir.as_deref());
            let mut readable_dirs = vec![model_dir];
            readable_dirs.extend(extra_dirs);
            let gpu = metal_gpu_job(&runtime, &input_kind, metal_gpu);
            if cfg!(target_os = "macos") && !gpu {
                env.push((pool_runner::accel::FORCE_CPU_ENV.to_string(), "1".to_string()));
            }
            // No more POOL_ORT_DYLIB passthrough: the ONNX Runtime library comes only from the verified pack
            SandboxConfig { readable_dirs, memory_limit_bytes, cpu_rate_pct: Some(RUNNER_CPU_CAP_PCT), lpac, env, gpu }
        };
        let exe = self.exe.clone();
        if mode == RunMode::Warm && warm_job(&model.manifest.runtime, input_format, language) {
            req.warm = true;
            let key = WarmKey {
                model_hash: model.model_hash,
                model_dir: model.dir.clone(),
                input_format: input_format.to_string(),
                keyset_sha256: sha256(keyset_cose),
            };
            self.warm.start_reaper();
            let (slot, release) = (self.warm.slot.clone(), self.warm.release.clone());
            return tokio::task::spawn_blocking(move || run_warm(&slot, &release, key, &exe, make_cfg, &req, &input, &preempt))
                .await
                .map_err(|e| RunError::Failed(format!("join: {e}")))?;
        }
        tokio::task::spawn_blocking(move || run_blocking(&exe, &make_cfg(), &req, &input, &preempt))
            .await
            .map_err(|e| RunError::Failed(format!("join: {e}")))?
    }
}

fn sha256(b: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(b).into()
}

/// The runner's error answer as a [`RunError`].
fn run_error(resp: RunResponse) -> RunError {
    let msg = resp.message.unwrap_or_default();
    match resp.error_code.as_deref() {
        Some("input_rejected") => RunError::InputRejected(msg),
        Some("bundle_invalid") => RunError::BundleInvalid(msg),
        _ => RunError::Failed(msg),
    }
}

fn drain_stderr(mut stderr: Box<dyn Read + Send>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.by_ref().take(64 * 1024).read_to_end(&mut buf);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// Run one input on the warm process for `key`, starting it first when there is none (or one for another key). If
/// another run holds the warm process (never in the agent, which runs one job or benchmark at a time), the input
/// gets a one-job process instead.
#[allow(clippy::too_many_arguments)]
fn run_warm(
    slot: &Mutex<Option<Warm>>,
    release: &AtomicBool,
    key: WarmKey,
    exe: &std::path::Path,
    make_cfg: impl FnOnce() -> SandboxConfig,
    req: &RunRequest,
    input: &[u8],
    preempt: &Preempt,
) -> Result<RunOutput, RunError> {
    if preempt.fired() {
        return Err(RunError::Preempted);
    }
    let Ok(mut g) = slot.try_lock() else {
        return run_blocking(exe, &make_cfg(), req, input, preempt);
    };
    if g.as_ref().is_some_and(|w| w.key != key) {
        if let Some(w) = g.take() {
            w.stop("another model");
        }
    }
    if g.is_none() {
        let t0 = Instant::now();
        let mut s = spawn_sandboxed(exe, &["run".to_string()], &make_cfg()).map_err(|e| RunError::Failed(format!("spawn: {e}")))?;
        let stderr = drain_stderr(std::mem::replace(&mut s.stderr, Box::new(std::io::empty())));
        let kill = s.process.kill_handle();
        let mut w = Warm {
            key,
            stdin: s.stdin,
            stdout: s.stdout,
            process: s.process,
            kill,
            level: s.level,
            stderr: Some(stderr),
            started: t0,
            last_used: t0,
            runs: 0,
        };
        let header = serde_json::to_vec(req).map_err(|e| RunError::Failed(format!("request: {e}")))?;
        if let Err(e) = write_frame(&mut w.stdin, &header) {
            let (code, err) = w.stop("start failed");
            return Err(RunError::Failed(format!("pipe: {e}; exit {code:?}; {}", err.trim())));
        }
        tracing::info!("warm runner started for model {} ({:?})", hex::encode(&w.key.model_hash[..6]), w.level);
        *g = Some(w);
    }
    let Some(w) = g.as_mut() else {
        return Err(RunError::Failed("warm runner missing".into()));
    };
    *preempt.slot.lock().unwrap() = Some(w.kill.clone());
    if preempt.fired() {
        w.kill.kill();
    }
    let t0 = Instant::now();
    let io = (|| -> std::io::Result<(RunResponse, Vec<u8>)> {
        write_frame(&mut w.stdin, input)?;
        w.stdin.flush()?;
        let resp: RunResponse = serde_json::from_slice(&read_frame(&mut w.stdout, 1 << 20)?).map_err(std::io::Error::other)?;
        let out = read_frame(&mut w.stdout, req.max_output_bytes)?;
        Ok((resp, out))
    })();
    *preempt.slot.lock().unwrap() = None;
    let level = w.level;
    let first = w.runs == 0;
    if preempt.fired() {
        if let Some(w) = g.take() {
            w.stop("pre-empted");
        }
        return Err(RunError::Preempted);
    }
    let (resp, out) = match io {
        Ok(x) => x,
        Err(e) => {
            let (code, err) = g.take().map(|w| w.stop("pipe failed")).unwrap_or_default();
            return Err(RunError::Failed(format!("pipe: {e}; exit {code:?}; {}", err.trim())));
        }
    };
    if !resp.ok {
        // never reuse a process after an error: the next job starts a fresh one
        if let Some(w) = g.take() {
            w.stop("runner error");
        }
        return Err(run_error(resp));
    }
    tracing::debug!("warm runner answered in {:?}{}", t0.elapsed(), if first { " (model load included)" } else { "" });
    if let Some(w) = g.as_mut() {
        w.last_used = Instant::now();
        w.runs += 1;
    }
    if release.swap(false, Ordering::SeqCst) {
        if let Some(w) = g.take() {
            w.stop("paused");
        }
    }
    Ok(RunOutput {
        output: out,
        format: resp.output_format.unwrap_or_default(),
        units_device_milli: resp.units_device_milli,
        backend: resp.backend,
        sandbox: level,
        infer_ms: resp.infer_ms,
    })
}

fn run_blocking(
    exe: &std::path::Path,
    cfg: &SandboxConfig,
    req: &RunRequest,
    input: &[u8],
    preempt: &Preempt,
) -> Result<RunOutput, RunError> {
    if preempt.fired() {
        return Err(RunError::Preempted);
    }
    let t0 = std::time::Instant::now();
    let mut s = spawn_sandboxed(exe, &["run".to_string()], cfg).map_err(|e| RunError::Failed(format!("spawn: {e}")))?;
    tracing::debug!("runner spawned in {:?} ({:?})", t0.elapsed(), s.level);
    *preempt.slot.lock().unwrap() = Some(s.process.kill_handle());
    if preempt.fired() {
        s.process.kill_handle().kill();
    }
    let drain = drain_stderr(std::mem::replace(&mut s.stderr, Box::new(std::io::empty())));
    let level = s.level;
    let io = (|| -> std::io::Result<(RunResponse, Vec<u8>)> {
        write_frame(&mut s.stdin, &serde_json::to_vec(req).map_err(std::io::Error::other)?)?;
        write_frame(&mut s.stdin, input)?;
        s.stdin.flush()?;
        drop(std::mem::replace(&mut s.stdin, Box::new(std::io::sink())));
        let resp: RunResponse = serde_json::from_slice(&read_frame(&mut s.stdout, 1 << 20)?).map_err(std::io::Error::other)?;
        let out = read_frame(&mut s.stdout, req.max_output_bytes)?;
        Ok((resp, out))
    })();
    let code = s.process.wait();
    tracing::debug!("runner finished in {:?}", t0.elapsed());
    *preempt.slot.lock().unwrap() = None;
    let stderr_text = drain.join().unwrap_or_default();
    if preempt.fired() {
        return Err(RunError::Preempted);
    }
    let (resp, out) = io.map_err(|e| RunError::Failed(format!("pipe: {e}; exit {code:?}; {}", stderr_text.trim())))?;
    if !resp.ok {
        return Err(run_error(resp));
    }
    Ok(RunOutput {
        output: out,
        format: resp.output_format.unwrap_or_default(),
        units_device_milli: resp.units_device_milli,
        backend: resp.backend,
        sandbox: level,
        infer_ms: resp.infer_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::{metal_gpu_job, reports_metal, runner_supports_metal};

    #[test]
    fn only_an_explicit_metal_capability_counts() {
        assert!(reports_metal("{\"metal\":true}\n"));
        for no in ["{\"metal\":false}", "{\"metal\":\"true\"}", "{}", "", "pool-runner 0.1.0", "{\"metal\":1}"] {
            assert!(!reports_metal(no), "{no:?}");
        }
        assert!(!runner_supports_metal(std::path::Path::new("/nonexistent/pool-runner")), "a missing runner: no grant");
    }

    #[test]
    fn only_candle_embedding_jobs_with_the_gpu_on_get_metal() {
        let (emb, audio) = (pool_proto::EMBED_BATCH_FORMAT, pool_proto::CANONICAL_AUDIO_FORMAT);
        assert!(!metal_gpu_job("candle", emb, false), "the user's GPU setting off: no GPU allowances");
        assert!(!metal_gpu_job("onnxruntime", emb, true), "only candle has a Metal backend");
        assert!(!metal_gpu_job("candle", audio, true), "transcription runs on the CPU");
        assert_eq!(metal_gpu_job("candle", emb, true), cfg!(target_os = "macos"), "Metal is a macOS-only grant");
    }
}
