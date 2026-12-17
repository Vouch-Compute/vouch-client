//! Owner measurement on a Mac (T-328), ignored by default: the installed bge-m3 bundle in the sandboxed runner on the
//! installed ONNX Runtime pack, one cold process per run, as the app runs a benchmark today. Prints the SHA-256 speed,
//! each run's wall time and tokens, and the compute rate taken from the difference between a short and a long input
//! (start-up cost cancels out). Run with `--release`:
//!
//! ```text
//! MAC_BGE_M3_DIR="$HOME/Library/Application Support/com.vouchcompute.app/models/<hash>" \
//! MAC_ORT_PACK="/Applications/Vouch Compute.app/Contents/Resources/backends/ort-cpu" \
//! cargo test --release -p pool-runner --features onnx --test macos_bge_m3_speed -- --ignored --nocapture
//! ```
#![cfg(all(feature = "onnx", target_os = "macos"))]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use pool_runner::ipc::{read_frame, write_frame, RunRequest, RunResponse};
use pool_runner::testutil;
use pool_sandbox::{spawn_sandboxed, SandboxConfig};

const FILES: [&str; 6] = [
    "onnx/model.onnx",
    "onnx/model.onnx_data",
    "onnx/tokenizer.json",
    "onnx/tokenizer_config.json",
    "onnx/config.json",
    "onnx/special_tokens_map.json",
];

/// One cold sandboxed run. `threads`: `None` = the build's setting (performance cores), `Some("default")` = ONNX
/// Runtime's own thread count (dev builds honour `POOL_ORT_MAC_THREADS`).
fn run(fx: &testutil::BundleFixture, inputs: &[String], pack: &Path, threads: Option<&str>) -> (RunResponse, f64, String) {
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
    let mut env = vec![(pool_runner::accel::PACK_ENV.to_string(), pack.to_string_lossy().into_owned())];
    if let Some(t) = threads {
        env.push(("POOL_ORT_MAC_THREADS".to_string(), t.to_string()));
    }
    let cfg = SandboxConfig { readable_dirs: vec![fx.dir.path().to_path_buf(), pack.to_path_buf()], env, ..Default::default() };
    let t = Instant::now();
    let mut s = spawn_sandboxed(&PathBuf::from(env!("CARGO_BIN_EXE_pool-runner")), &["run".to_string()], &cfg).expect("spawn");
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
    let _ = read_frame(&mut s.stdout, 256 << 20);
    let _ = s.process.wait();
    (resp, t.elapsed().as_secs_f64(), drain.join().unwrap_or_default())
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
    let short: Vec<String> = (0..4).map(|j| format!("benchmark bge-m3 {j} {:016x}", 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(j + 1))).collect();
    let passage = |i: usize| -> String {
        (0..60).map(|k| format!("word{} the contributor computer runs verified embedding work", (i * 31 + k) % 997)).collect::<Vec<_>>().join(" ")
    };
    let long: Vec<String> = (0..32).map(passage).collect();
    let mut rows = Vec::new();
    for (label, threads, inputs) in [
        ("short, P-cores", None, &short),
        ("short, P-cores", None, &short),
        ("short, P-cores", None, &short),
        ("short, ORT default threads", Some("default"), &short),
        ("long32, P-cores", None, &long),
        ("long32, ORT default threads", Some("default"), &long),
    ] {
        let (r, secs, err) = run(&fx, inputs, &pack, threads);
        let tokens = r.units_device_milli.unwrap_or(0) as f64 / 1000.0;
        let phases: Vec<&str> = err.lines().filter(|l| l.contains("T327") || l.contains("unavailable")).collect();
        eprintln!(
            "{label}: ok={} backend={:?} tokens={tokens} wall {secs:.2} s = {:.1} tok/s cold | {}",
            r.ok,
            r.backend,
            tokens / secs,
            phases.join(" | ")
        );
        assert!(r.ok, "run failed: {:?} {:?}\n{err}", r.error_code, r.message);
        rows.push((label, tokens, secs));
    }
    // start-up cost cancels in the difference between the long and the short run on the same settings
    let (st, ss) = (rows[0].1, rows[..3].iter().map(|r| r.2).fold(f64::MAX, f64::min));
    for (i, label) in [(4, "P-cores"), (5, "ORT default threads")] {
        let short_s = if i == 4 { ss } else { rows[3].2 };
        let rate = (rows[i].1 - st) / (rows[i].2 - short_s).max(1e-3);
        eprintln!("compute rate, {label}: {rate:.0} tok/s (warm-runner ceiling on this Mac, CPU provider)");
    }
}
