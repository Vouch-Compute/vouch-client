//! Warm runner (T-231): the runner that served a job serves the next job of the same model, and only that. A
//! different model, a failed job, pre-emption or a pause each end it.

use std::time::Duration;

use pool_core::registry::CachedModel;
use pool_core::runner_client::{Preempt, RunError, RunnerClient};
use pool_runner::testutil::{self, BundleFixture};

fn runner_exe() -> std::path::PathBuf {
    let status = std::process::Command::new(env!("CARGO"))
        .args(["build", "-p", "pool-runner", "--bin", "pool-runner"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .status()
        .unwrap();
    assert!(status.success());
    let exe = std::env::current_exe().unwrap();
    exe.parent().unwrap().parent().unwrap().join(if cfg!(windows) { "pool-runner.exe" } else { "pool-runner" })
}

fn client() -> RunnerClient {
    RunnerClient { exe: runner_exe(), memory_limit_bytes: 4 << 30, ort_pack_dir: None, metal_gpu: false, warm: Default::default() }
}

fn model(fx: &BundleFixture) -> CachedModel {
    CachedModel { manifest: fx.manifest.clone(), manifest_cose: fx.manifest_cose.clone(), model_hash: fx.model_hash, dir: fx.dir.path().to_path_buf() }
}

fn tiny_bert(model_id: &str) -> BundleFixture {
    testutil::bundle_fixture_with(&testutil::tiny_bert_files(), "candle", "safetensors", pool_proto::EMBED_BATCH_FORMAT, model_id)
}

fn batch(texts: &[&str]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "inputs": texts })).unwrap()
}

async fn embed(r: &RunnerClient, fx: &BundleFixture, input: Vec<u8>) -> Result<Vec<u8>, RunError> {
    r.run(&fx.keyset, &model(fx), pool_proto::EMBED_BATCH_FORMAT, input, None, Preempt::default()).await.map(|o| o.output)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_runner_serves_the_jobs_of_one_model() {
    let (r, fx) = (client(), tiny_bert("tiny-a"));
    let first = embed(&r, &fx, batch(&["hello world", "warm runner"])).await.unwrap();
    assert_eq!(r.warm.warm_jobs(), Some(1));
    let other = embed(&r, &fx, batch(&["something else"])).await.unwrap();
    let again = embed(&r, &fx, batch(&["hello world", "warm runner"])).await.unwrap();
    assert_eq!(r.warm.warm_jobs(), Some(3), "the same runner served all three jobs");
    assert_eq!(first, again, "a reused runner gives the same output for the same input");
    assert_ne!(first, other);
    r.release_warm("test");
    assert_eq!(r.warm.warm_jobs(), None, "a pause stops the kept runner");
    // and the next job starts a new one
    assert_eq!(embed(&r, &fx, batch(&["hello world", "warm runner"])).await.unwrap(), first);
    assert_eq!(r.warm.warm_jobs(), Some(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_model_gets_a_new_runner() {
    let (r, a, b) = (client(), tiny_bert("tiny-a"), tiny_bert("tiny-b"));
    embed(&r, &a, batch(&["x"])).await.unwrap();
    embed(&r, &a, batch(&["y"])).await.unwrap();
    assert_eq!(r.warm.warm_jobs(), Some(2));
    embed(&r, &b, batch(&["x"])).await.unwrap();
    assert_eq!(r.warm.warm_jobs(), Some(1), "model b runs in its own runner");
}

/// A KeySet rotation between jobs starts a new runner; the job does not fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_keyset_gets_a_new_runner() {
    let (r, fx) = (client(), tiny_bert("tiny-a"));
    embed(&r, &fx, batch(&["x"])).await.unwrap();
    embed(&r, &fx, batch(&["x"])).await.unwrap();
    assert_eq!(r.warm.warm_jobs(), Some(2));
    let rotated = fx.vault.keyset_bytes(2);
    assert_ne!(rotated, fx.keyset);
    r.run(&rotated, &model(&fx), pool_proto::EMBED_BATCH_FORMAT, batch(&["x"]), None, Preempt::default()).await.unwrap();
    assert_eq!(r.warm.warm_jobs(), Some(1), "the rotated KeySet runs in a new runner");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_job_ends_the_runner() {
    let (r, fx) = (client(), tiny_bert("tiny-a"));
    embed(&r, &fx, batch(&["x"])).await.unwrap();
    let e = embed(&r, &fx, b"not an embed batch".to_vec()).await.unwrap_err();
    assert!(matches!(e, RunError::InputRejected(_)), "{e:?}");
    assert_eq!(r.warm.warm_jobs(), None, "no runner is kept after a failure");
    embed(&r, &fx, batch(&["x"])).await.unwrap();
    assert_eq!(r.warm.warm_jobs(), Some(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preemption_ends_the_runner() {
    // transcription is never kept anyway; this checks the kill path leaves nothing behind
    let r = client();
    let fx = testutil::bundle_fixture_with(
        &testutil::tiny_whisper_files(),
        "candle",
        "safetensors",
        pool_proto::CANONICAL_AUDIO_FORMAT,
        "whisper-tiny-test",
    );
    let p = Preempt::default();
    let p2 = p.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        p2.fire();
    });
    let audio = testutil::flac_tone(10 * 60 * 1000);
    let e = r.run(&fx.keyset, &model(&fx), pool_proto::CANONICAL_AUDIO_FORMAT, audio, None, p).await.unwrap_err();
    assert_eq!(e, RunError::Preempted);
    assert_eq!(r.warm.warm_jobs(), None, "a pre-empted runner is never reused");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcription_runs_one_job_per_runner() {
    let r = client();
    let fx = testutil::bundle_fixture_with(
        &testutil::tiny_whisper_files(),
        "candle",
        "safetensors",
        pool_proto::CANONICAL_AUDIO_FORMAT,
        "whisper-tiny-test",
    );
    for _ in 0..2 {
        let audio = testutil::flac_tone(1000);
        r.run(&fx.keyset, &model(&fx), pool_proto::CANONICAL_AUDIO_FORMAT, audio, None, Preempt::default()).await.unwrap();
        assert_eq!(r.warm.warm_jobs(), None, "decoder state is never carried to another job");
    }
}

/// Measurement for the T-231 review, not a pass/fail check: bge-m3 jobs of the benchmark's size through the agent's
/// runner client, a fresh runner per job against a warm one. Needs the real weights (2.3 GB) and the pinned pack:
///   cargo build --release -p pool-runner --features onnx
///   POOL_RUNNER_EXE=target/release/pool-runner POOL_ORT_PACK=<pack dir> POOL_BGE_M3_DIR=<model dir> \
///     cargo test --release -p pool-core --test warm_runner -- --ignored --nocapture
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real bge-m3 weights (2.3 GB): run only with the owner's approval"]
async fn bge_m3_fresh_against_warm() {
    let var = |k: &str| std::path::PathBuf::from(std::env::var_os(k).unwrap_or_else(|| panic!("set {k}")));
    let dir = var("POOL_BGE_M3_DIR");
    let names = ["onnx/config.json", "onnx/model.onnx", "onnx/model.onnx_data", "onnx/special_tokens_map.json", "onnx/tokenizer.json", "onnx/tokenizer_config.json"];
    let files: Vec<(&str, Vec<u8>)> = names.iter().map(|f| (*f, std::fs::read(dir.join(f)).unwrap())).collect();
    let fx = testutil::bundle_fixture_with(&files, "onnxruntime", "onnx", pool_proto::EMBED_BATCH_FORMAT, "bge-m3");
    drop(files);
    let r = RunnerClient { exe: var("POOL_RUNNER_EXE"), memory_limit_bytes: 8 << 30, ort_pack_dir: Some(var("POOL_ORT_PACK")), metal_gpu: false, warm: Default::default() };
    let input = batch(&[
        "The quick brown fox jumps over the lazy dog near the river bank.",
        "Distributed inference lets idle computers serve embedding requests.",
        "Bir makine öğrenimi modeli metni sayısal vektörlere dönüştürür.",
        "Le modèle transforme chaque phrase en un vecteur de nombres.",
    ]);
    let job = |fresh: bool| {
        let (r, fx, input) = (&r, &fx, input.clone());
        async move {
            if fresh {
                r.release_warm("measurement");
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let t = std::time::Instant::now();
            let o = r.run(&fx.keyset, &model(fx), pool_proto::EMBED_BATCH_FORMAT, input, None, Preempt::default()).await.unwrap();
            (t.elapsed().as_secs_f64(), o.units_device_milli.unwrap_or(0) / 1000)
        }
    };
    for (label, fresh, n) in [("fresh runner per job", true, 3), ("warm runner", false, 20)] {
        let (mut secs, mut tokens) = (0f64, 0u64);
        for _ in 0..n {
            let (s, t) = job(fresh).await;
            secs += s;
            tokens += t;
        }
        eprintln!("{label}: {n} jobs, {:.2} s per job, {:.1} tokens/s", secs / n as f64, tokens as f64 / secs);
    }
}
