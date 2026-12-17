//! Owner measurement on a Mac (T-328), ignored by default: the installed bge-m3 bundle in the runner on the installed
//! ONNX Runtime pack, one cold process per run, as the app runs a benchmark today. Prints the SHA-256 speed, each run's
//! wall time and tokens, and the compute rate taken from the difference between a short and a long input (start-up
//! cost cancels out). Run with `--release`:
//!
//! ```text
//! MAC_BGE_M3_DIR="$HOME/Library/Application Support/com.vouchcompute.app/models/<hash>" \
//! MAC_ORT_PACK="/Applications/Vouch Compute.app/Contents/Resources/backends/ort-cpu" \
//! cargo test --release -p pool-runner --features onnx --test macos_bge_m3_speed -- --ignored --nocapture
//! ```
//!
//! `MAC_COREML=1` adds the CoreML provider (GPU, then Neural Engine) as a dev-build measurement. Those runs are
//! **not sandboxed** (CoreML writes its compiled model to disk, which the job sandbox forbids) and keep CoreML's cache
//! in a temporary directory, so the second run of each shows the cached start-up. Each CoreML output is compared with
//! the CPU provider's (cosine; vault's equivalence bar is 0.995).
#![cfg(all(feature = "onnx", target_os = "macos"))]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use pool_runner::ipc::{read_frame, write_frame, RunRequest, RunResponse};
use pool_runner::testutil;
use pool_sandbox::{spawn_sandboxed, spawn_unsandboxed, SandboxConfig};

const FILES: [&str; 6] = [
    "onnx/model.onnx",
    "onnx/model.onnx_data",
    "onnx/tokenizer.json",
    "onnx/tokenizer_config.json",
    "onnx/config.json",
    "onnx/special_tokens_map.json",
];

struct Run {
    resp: RunResponse,
    output: Vec<u8>,
    secs: f64,
    stderr: String,
}

/// One cold runner process. `env`: extra variables (dev builds honour `POOL_ORT_MAC_THREADS` and `POOL_ORT_MAC_COREML*`).
fn run(fx: &testutil::BundleFixture, inputs: &[String], pack: &Path, env: &[(&str, String)], sandboxed: bool) -> Run {
    let input = serde_json::to_vec(&serde_json::json!({ "inputs": inputs })).unwrap();
    let req = RunRequest {
        keyset_b64: pool_proto::keys::b64(&fx.keyset),
        manifest_b64: pool_proto::keys::b64(&fx.manifest_cose),
        expected_model_hash_hex: hex::encode(fx.model_hash),
        model_dir: fx.dir.path().to_string_lossy().into(),
        input_format: pool_proto::EMBED_BATCH_FORMAT.into(),
        max_output_bytes: 256 << 20,
        language: None,
    };
    let mut vars = vec![(pool_runner::accel::PACK_ENV.to_string(), pack.to_string_lossy().into_owned())];
    vars.extend(env.iter().map(|(k, v)| (k.to_string(), v.clone())));
    let cfg = SandboxConfig { readable_dirs: vec![fx.dir.path().to_path_buf(), pack.to_path_buf()], env: vars, ..Default::default() };
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_pool-runner"));
    let t = Instant::now();
    let args = ["run".to_string()];
    let mut s = if sandboxed { spawn_sandboxed(&exe, &args, &cfg) } else { spawn_unsandboxed(&exe, &args, &cfg) }.expect("spawn");
    let mut stderr = std::mem::replace(&mut s.stderr, Box::new(std::io::empty()));
    let drain = std::thread::spawn(move || {
        let mut e = String::new();
        let _ = std::io::Read::read_to_string(&mut stderr, &mut e);
        e
    });
    write_frame(&mut s.stdin, &serde_json::to_vec(&req).unwrap()).unwrap();
    write_frame(&mut s.stdin, &input).unwrap();
    s.stdin.flush().unwrap();
    drop(std::mem::replace(&mut s.stdin, Box::new(std::io::sink())));
    let resp: RunResponse = serde_json::from_slice(&read_frame(&mut s.stdout, 1 << 20).unwrap()).unwrap();
    let output = read_frame(&mut s.stdout, 256 << 20).unwrap_or_default();
    let _ = s.process.wait();
    Run { resp, output, secs: t.elapsed().as_secs_f64(), stderr: drain.join().unwrap_or_default() }
}

fn embeddings(output: &[u8]) -> Vec<Vec<f64>> {
    serde_json::from_slice::<pool_proto::outputs::EmbedResult>(output).map(|r| r.embeddings).unwrap_or_default()
}

/// The lowest cosine between matching rows of two embedding sets.
fn min_cosine(a: &[Vec<f64>], b: &[Vec<f64>]) -> f64 {
    assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .map(|(x, y)| {
            let dot: f64 = x.iter().zip(y).map(|(p, q)| p * q).sum();
            let n = |v: &[f64]| v.iter().map(|p| p * p).sum::<f64>().sqrt();
            dot / (n(x) * n(y)).max(1e-12)
        })
        .fold(f64::MAX, f64::min)
}

#[test]
#[ignore]
fn macos_bge_m3_speed() {
    let model = PathBuf::from(std::env::var("MAC_BGE_M3_DIR").expect("MAC_BGE_M3_DIR: the installed bge-m3 model directory"));
    let pack = PathBuf::from(std::env::var("MAC_ORT_PACK").expect("MAC_ORT_PACK: the app's backends/ort-cpu directory"));
    let files: Vec<(&str, Vec<u8>)> = FILES.iter().map(|f| (*f, std::fs::read(model.join(f)).unwrap())).collect();
    let bytes: usize = files.iter().map(|f| f.1.len()).sum();
    let t = Instant::now();
    for (_, d) in &files {
        std::hint::black_box(pool_proto::sha256(d));
    }
    let s = t.elapsed().as_secs_f64();
    eprintln!("sha256 of {} MB in process: {s:.2} s = {:.2} GB/s (software ~0.4, ARMv8 SHA2 ~2)", bytes >> 20, bytes as f64 / s / 1e9);
    let fx = testutil::bundle_fixture_with(&files, "onnxruntime", "onnx", pool_proto::EMBED_BATCH_FORMAT, "bge-m3");
    drop(files);

    // vault's benchmark input shape: 4 short strings (~52 tokens); then long passages for the compute rate
    let short: Vec<String> = (0..4u64).map(|j| format!("benchmark bge-m3 {j} {:016x}", 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(j + 1))).collect();
    let passage = |i: usize| -> String {
        (0..60).map(|k| format!("word{} the contributor computer runs verified embedding work", (i * 31 + k) % 997)).collect::<Vec<_>>().join(" ")
    };
    let long: Vec<String> = (0..32).map(passage).collect();
    let report = |label: &str, r: &Run| -> f64 {
        let tokens = r.resp.units_device_milli.unwrap_or(0) as f64 / 1000.0;
        let notes: Vec<&str> = r.stderr.lines().filter(|l| l.contains("T327") || l.contains("unavailable") || l.contains("supported by CoreML")).collect();
        eprintln!(
            "{label}: ok={} backend={:?} tokens={tokens} wall {:.2} s = {:.1} tok/s cold | {}",
            r.resp.ok,
            r.resp.backend,
            r.secs,
            tokens / r.secs,
            notes.join(" | ")
        );
        assert!(r.resp.ok, "{label} failed: {:?} {:?}\n{}", r.resp.error_code, r.resp.message, r.stderr);
        tokens
    };
    let p_cores: Vec<(&str, String)> = vec![];
    let ort_default = vec![("POOL_ORT_MAC_THREADS", "default".to_string())];

    // 1. today's benchmark shape, cold and sandboxed, three times; then the same with ONNX Runtime's own threads
    let mut short_best = f64::MAX;
    let mut short_tokens = 0.0;
    for _ in 0..3 {
        let r = run(&fx, &short, &pack, &p_cores, true);
        short_tokens = report("short, P-cores, sandboxed", &r);
        short_best = short_best.min(r.secs);
    }
    let r = run(&fx, &short, &pack, &ort_default, true);
    report("short, ORT default threads, sandboxed", &r);
    let short_default = r.secs;

    // 2. long input: the compute rate once start-up cancels out (the warm-runner ceiling on the CPU provider)
    let cpu_long = run(&fx, &long, &pack, &p_cores, true);
    let long_tokens = report("long32, P-cores, sandboxed", &cpu_long);
    eprintln!("compute rate, P-cores: {:.0} tok/s", (long_tokens - short_tokens) / (cpu_long.secs - short_best).max(1e-3));
    let r = run(&fx, &long, &pack, &ort_default, true);
    report("long32, ORT default threads, sandboxed", &r);
    eprintln!("compute rate, ORT default threads: {:.0} tok/s", (long_tokens - short_tokens) / (r.secs - short_default).max(1e-3));

    // 3. CoreML (dev builds, unsandboxed): GPU, then Neural Engine; each twice with one cache directory
    if std::env::var("MAC_COREML").as_deref() != Ok("1") {
        return;
    }
    let reference = embeddings(&cpu_long.output);
    for units in ["gpu", "ane"] {
        let cache = tempfile::tempdir().unwrap();
        let env = vec![("POOL_ORT_MAC_COREML", units.to_string()), ("POOL_ORT_MAC_COREML_CACHE", cache.path().to_string_lossy().into_owned())];
        for pass in ["first (compiles)", "second (cached)"] {
            let s = run(&fx, &short, &pack, &env, false);
            report(&format!("short, CoreML {units}, {pass}, unsandboxed"), &s);
            let l = run(&fx, &long, &pack, &env, false);
            report(&format!("long32, CoreML {units}, {pass}, unsandboxed"), &l);
            let cos = min_cosine(&reference, &embeddings(&l.output));
            eprintln!(
                "CoreML {units} {pass}: compute rate {:.0} tok/s, min cosine vs CPU provider {cos:.5}",
                (long_tokens - short_tokens) / (l.secs - s.secs).max(1e-3)
            );
        }
    }
}
