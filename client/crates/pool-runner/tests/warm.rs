//! Warm runner protocol (T-231), against the real sandboxed binary: one process serves several jobs of one model,
//! refuses a job for another model, and ends after a failed job.

use std::io::Write;
use std::path::PathBuf;

use pool_runner::ipc::{read_frame, write_frame, RunRequest, RunResponse};
use pool_runner::testutil::{self, BundleFixture};
use pool_sandbox::{spawn_sandboxed, SandboxConfig, Spawned};

fn start(fx: &BundleFixture) -> Spawned {
    let cfg = SandboxConfig { readable_dirs: vec![fx.dir.path().to_path_buf()], ..Default::default() };
    spawn_sandboxed(&PathBuf::from(env!("CARGO_BIN_EXE_pool-runner")), &["run".to_string()], &cfg).expect("spawn")
}

fn request(fx: &BundleFixture) -> RunRequest {
    RunRequest {
        keyset_b64: pool_proto::keys::b64(&fx.keyset),
        manifest_b64: pool_proto::keys::b64(&fx.manifest_cose),
        expected_model_hash_hex: hex::encode(fx.model_hash),
        model_dir: fx.dir.path().to_string_lossy().into(),
        input_format: pool_proto::EMBED_BATCH_FORMAT.into(),
        max_output_bytes: 16 << 20,
        language: None,
    }
}

fn job(s: &mut Spawned, req: &RunRequest, input: &[u8]) -> std::io::Result<(RunResponse, Vec<u8>)> {
    write_frame(&mut s.stdin, &serde_json::to_vec(req).unwrap())?;
    write_frame(&mut s.stdin, input)?;
    s.stdin.flush()?;
    let resp: RunResponse = serde_json::from_slice(&read_frame(&mut s.stdout, 1 << 20)?).map_err(std::io::Error::other)?;
    let out = read_frame(&mut s.stdout, 16 << 20)?;
    Ok((resp, out))
}

fn batch(texts: &[&str]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "inputs": texts })).unwrap()
}

fn tiny(model_id: &str) -> BundleFixture {
    testutil::bundle_fixture_with(&testutil::tiny_bert_files(), "candle", "safetensors", pool_proto::EMBED_BATCH_FORMAT, model_id)
}

#[test]
fn serves_jobs_of_one_model_until_stdin_closes() {
    let fx = tiny("tiny-a");
    let req = request(&fx);
    let mut s = start(&fx);
    let (r1, o1) = job(&mut s, &req, &batch(&["a b c", "d e"])).unwrap();
    assert!(r1.ok && r1.reusable, "{r1:?}");
    let (r2, _) = job(&mut s, &req, &batch(&["other"])).unwrap();
    assert!(r2.ok, "{r2:?}");
    let (r3, o3) = job(&mut s, &req, &batch(&["a b c", "d e"])).unwrap();
    assert!(r3.ok, "{r3:?}");
    assert_eq!(o1, o3, "same input, same output from a reused runner");
    drop(std::mem::replace(&mut s.stdin, Box::new(std::io::sink())));
    assert_eq!(s.process.wait().unwrap(), 0, "clean exit when the parent closes stdin");
}

#[test]
fn refuses_another_model_and_exits() {
    let (a, b) = (tiny("tiny-a"), tiny("tiny-b"));
    let mut s = start(&a);
    assert!(job(&mut s, &request(&a), &batch(&["x"])).unwrap().0.ok);
    let (r, out) = job(&mut s, &request(&b), &batch(&["x"])).unwrap();
    assert!(!r.ok && out.is_empty(), "{r:?}");
    assert!(r.message.unwrap_or_default().contains("one model"));
    assert_eq!(s.process.wait().unwrap(), 3, "the runner ends after a refused job");
}

#[test]
fn ends_after_a_failed_job() {
    let fx = tiny("tiny-a");
    let req = request(&fx);
    let mut s = start(&fx);
    let (r, _) = job(&mut s, &req, b"not an embed batch").unwrap();
    assert_eq!(r.error_code.as_deref(), Some("input_rejected"));
    assert!(job(&mut s, &req, &batch(&["x"])).is_err(), "no job after a failure");
    assert_eq!(s.process.wait().unwrap(), 3);
}
