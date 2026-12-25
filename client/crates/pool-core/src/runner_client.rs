//! Runs jobs in a sandboxed `pool-runner` process (pool-sandbox) over the memory-only pipe protocol
//! (`pool_runner::ipc`). The returned [`Preempt`] handle kills the whole sandbox at once; the pre-emption SLA (GPU
//! released within 5 s p95) is met because the kill is immediate.
//!
//! Warm runner (T-231): the runner that finished an embedding job stays up for the next job **of the same model,
//! runtime and sandbox configuration** (`RunResponse::reusable`; transcription stays one job per process), so the bundle is hashed and the model loaded once instead of for every job. It is replaced
//! after [`WARM_MAX_JOBS`] jobs or [`WARM_MAX_AGE`], and stopped after [`WARM_IDLE`] without a job, when the governor
//! pauses work ([`RunnerClient::release_warm`]), on pre-emption, and after any job that fails. Jobs and benchmarks take
//! the same path.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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
    /// The runner kept between jobs (T-231).
    pub warm: Arc<WarmSlot>,
}

/// A warm runner is replaced after this many jobs ...
pub const WARM_MAX_JOBS: u32 = 500;
/// ... or once it is this old ...
pub const WARM_MAX_AGE: Duration = Duration::from_secs(30 * 60);
/// ... and stopped after this long without a job, which also frees the model's memory.
pub const WARM_IDLE: Duration = Duration::from_secs(90);

/// A runner that may serve the next job (see the module docs).
struct WarmRunner {
    /// model, runtime and sandbox configuration it was started for
    key: String,
    stdin: Box<dyn Write + Send>,
    stdout: Box<dyn Read + Send>,
    process: Box<dyn SandboxProcess>,
    level: SandboxLevel,
    /// the last 64 KiB the runner wrote to stderr, for error messages
    stderr: Arc<Mutex<Vec<u8>>>,
    drain: Option<std::thread::JoinHandle<()>>,
    jobs: u32,
    born: Instant,
    last: Instant,
}

impl WarmRunner {
    fn spawn(exe: &std::path::Path, cfg: &SandboxConfig, key: String) -> Result<Self, RunError> {
        let t0 = Instant::now();
        let s = spawn_sandboxed(exe, &["run".to_string()], cfg).map_err(|e| RunError::Failed(format!("spawn: {e}")))?;
        tracing::debug!("runner spawned in {:?} ({:?})", t0.elapsed(), s.level);
        let tail = Arc::new(Mutex::new(Vec::new()));
        let (mut err, sink) = (s.stderr, tail.clone());
        let drain = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = err.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut t = sink.lock().unwrap_or_else(|p| p.into_inner());
                t.extend_from_slice(&buf[..n]);
                let over = t.len().saturating_sub(64 * 1024);
                t.drain(..over);
            }
        });
        let now = Instant::now();
        Ok(Self {
            key,
            stdin: s.stdin,
            stdout: s.stdout,
            process: s.process,
            level: s.level,
            stderr: tail,
            drain: Some(drain),
            jobs: 0,
            born: now,
            last: now,
        })
    }

    /// Why this runner may not take another job, if it may not.
    fn spent(&self) -> Option<&'static str> {
        if self.jobs >= WARM_MAX_JOBS {
            Some("job limit")
        } else if self.born.elapsed() >= WARM_MAX_AGE {
            Some("age limit")
        } else if self.last.elapsed() >= WARM_IDLE {
            Some("idle")
        } else {
            None
        }
    }

    /// Kill the runner, wait for it, and return its exit code and the end of its stderr.
    fn stop(mut self) -> (Option<i32>, String) {
        self.process.kill_handle().kill();
        let code = self.process.wait().ok();
        if let Some(d) = self.drain.take() {
            let _ = d.join();
        }
        let text = String::from_utf8_lossy(&self.stderr.lock().unwrap_or_else(|p| p.into_inner())).into_owned();
        (code, text)
    }

    /// Stop it and wait until it has exited. Always waited for, never left to the background: on Windows every runner
    /// runs as the same AppContainer, and a runner's read access to its model directory ends with its process, so the
    /// next runner may start only after this one is gone (T-218: a job never reads an earlier job's model directory).
    /// The kill is immediate, so the wait is short.
    fn retire(self, why: &'static str) {
        tracing::info!("warm runner stopped ({why}) after {} jobs", self.jobs);
        drop(self.stop());
    }
}

/// The one runner kept between jobs.
#[derive(Default)]
pub struct WarmSlot(Mutex<Option<WarmRunner>>);

impl WarmSlot {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<WarmRunner>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The kept runner, if it was started for `key` and may take another job. Any other kept runner is stopped.
    fn take(&self, key: &str) -> Option<WarmRunner> {
        let w = self.lock().take()?;
        if w.key != key {
            w.retire("another model or configuration");
            return None;
        }
        if let Some(why) = w.spent() {
            w.retire(why);
            return None;
        }
        Some(w)
    }

    /// Keep `w` for the next job (one runner at most: a second one is stopped).
    fn put(&self, w: WarmRunner) {
        let mut slot = self.lock();
        match slot.as_ref() {
            Some(_) => w.retire("another runner is already kept"),
            None => *slot = Some(w),
        }
    }

    /// Jobs the kept runner has served, or `None` when no runner is kept.
    pub fn warm_jobs(&self) -> Option<u32> {
        self.lock().as_ref().map(|w| w.jobs)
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
    /// Stop the kept runner now (the governor paused work, or the agent is stopping).
    pub fn release_warm(&self, why: &'static str) {
        if let Some(w) = self.warm.lock().take() {
            w.retire(why);
        }
    }

    /// Stop the kept runner if it is idle or past its limits. Called on every governor tick.
    pub fn reap_idle(&self) {
        let mut slot = self.warm.lock();
        if let Some(why) = slot.as_ref().and_then(WarmRunner::spent) {
            if let Some(w) = slot.take() {
                w.retire(why);
            }
        }
    }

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
    ) -> Result<RunOutput, RunError> {
        let req = RunRequest {
            language: language.map(str::to_string),
            keyset_b64: pool_proto::keys::b64(keyset_cose),
            manifest_b64: pool_proto::keys::b64(&model.manifest_cose),
            expected_model_hash_hex: hex::encode(model.model_hash),
            model_dir: model.dir.to_string_lossy().into(),
            input_format: input_format.into(),
            max_output_bytes: 64 << 20,
        };
        let (extra_dirs, mut env, lpac) = runtime_sandbox(&model.manifest.runtime, self.ort_pack_dir.as_deref());
        let mut readable_dirs = vec![model.dir.clone()];
        readable_dirs.extend(extra_dirs);
        let gpu = metal_gpu_job(&model.manifest.runtime, &model.manifest.input_format, self.metal_gpu);
        if cfg!(target_os = "macos") && !gpu {
            env.push((pool_runner::accel::FORCE_CPU_ENV.to_string(), "1".to_string()));
        }
        // No more POOL_ORT_DYLIB passthrough: the ONNX Runtime library comes only from the verified pack
        let cfg = SandboxConfig {
            readable_dirs,
            memory_limit_bytes: self.memory_limit_bytes,
            cpu_rate_pct: Some(RUNNER_CPU_CAP_PCT),
            lpac,
            env,
            gpu,
        };
        // everything the runner checks a later request against (`pool_runner::serve`): a new KeySet or a re-signed
        // manifest starts a new runner instead of failing the job
        let key = format!(
            "{}|{}|{}|{}|{}|{}|{}|{:?}|{:?}|{}",
            self.exe.display(),
            hex::encode(pool_proto::sha256(keyset_cose)),
            hex::encode(pool_proto::sha256(&model.manifest_cose)),
            req.expected_model_hash_hex,
            req.model_dir,
            req.input_format,
            model.manifest.runtime,
            self.ort_pack_dir,
            cfg.env,
            gpu
        );
        let (exe, warm) = (self.exe.clone(), self.warm.clone());
        tokio::task::spawn_blocking(move || run_blocking(&exe, &cfg, &req, &input, &preempt, &warm, key))
            .await
            .map_err(|e| RunError::Failed(format!("join: {e}")))?
    }
}

fn run_blocking(
    exe: &std::path::Path,
    cfg: &SandboxConfig,
    req: &RunRequest,
    input: &[u8],
    preempt: &Preempt,
    warm: &WarmSlot,
    key: String,
) -> Result<RunOutput, RunError> {
    if preempt.fired() {
        return Err(RunError::Preempted);
    }
    let t0 = Instant::now();
    let mut w = match warm.take(&key) {
        Some(w) => w,
        None => WarmRunner::spawn(exe, cfg, key)?,
    };
    *preempt.slot.lock().unwrap() = Some(w.process.kill_handle());
    if preempt.fired() {
        w.process.kill_handle().kill();
    }
    let io = (|| -> std::io::Result<(RunResponse, Vec<u8>)> {
        write_frame(&mut w.stdin, &serde_json::to_vec(req).map_err(std::io::Error::other)?)?;
        write_frame(&mut w.stdin, input)?;
        w.stdin.flush()?;
        let resp: RunResponse = serde_json::from_slice(&read_frame(&mut w.stdout, 1 << 20)?).map_err(std::io::Error::other)?;
        let out = read_frame(&mut w.stdout, req.max_output_bytes)?;
        Ok((resp, out))
    })();
    *preempt.slot.lock().unwrap() = None;
    tracing::debug!("runner job {} finished in {:?}", w.jobs + 1, t0.elapsed());
    if preempt.fired() {
        w.retire("pre-empted");
        return Err(RunError::Preempted);
    }
    let (resp, out) = match io {
        Ok(r) => r,
        Err(e) => {
            let (code, stderr_text) = w.stop();
            return Err(RunError::Failed(format!("pipe: {e}; exit {code:?}; {}", stderr_text.trim())));
        }
    };
    let level = w.level;
    if !resp.ok {
        // the runner ends itself after a failed job; make sure of it
        w.retire("job failed");
        let msg = resp.message.unwrap_or_default();
        return Err(match resp.error_code.as_deref() {
            Some("input_rejected") => RunError::InputRejected(msg),
            Some("bundle_invalid") => RunError::BundleInvalid(msg),
            _ => RunError::Failed(msg),
        });
    }
    w.jobs += 1;
    w.last = Instant::now();
    if resp.reusable {
        warm.put(w);
    } else {
        // one job per process for this backend (transcription): the runner exits by itself
        drop(w.stop());
    }
    Ok(RunOutput {
        output: out,
        format: resp.output_format.unwrap_or_default(),
        units_device_milli: resp.units_device_milli,
        backend: resp.backend,
        sandbox: level,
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
