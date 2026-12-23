//! T-364 model choice against the real agent and the scripted mock job server (node protocol 1.3.0):
//!
//! (a) `ModelRelease{model_id}` (advisory) drops the model from `cached_models` at once and deletes its files once no job
//!     runs; an offer for it is then declined as not cached, and the session goes on.
//! (b) With a contributor pick that leaves the model out, a `ModelHint` downloads nothing, an offer is declined and a
//!     `BenchmarkOffer` is declined as OTHER without fetching its bundle.
//! (c) Clearing the pick lets the next `ModelHint` download and announce the model again, and a job runs.

mod mock_server;

use std::sync::Arc;
use std::time::Duration;

use mock_server::{uuid, Hub, Mock};
use pool_proto::objects::BenchmarkWorkload;
use pool_proto::pb::{self, node_message::Body as NB, server_message::Body as SB};
use pool_proto::{now_ms, sha256};

macro_rules! script {
    (|$hub:ident, $m:ident| $body:block) => {
        Box::new(move |mut $hub: Hub, $m: Arc<Mock>| -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>> {
            Box::pin(async move {
                let _ = &mut $hub;
                $body
            })
        }) as mock_server::Script
    };
}

/// The next heartbeat, skipping other messages.
async fn next_heartbeat(hub: &mut Hub) -> Result<pb::Heartbeat, String> {
    loop {
        if let NB::Heartbeat(hb) = hub.recv(true).await? {
            return Ok(hb);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn model_release_and_pick() {
    let _ = tracing_subscriber::fmt().with_env_filter("info").with_test_writer().try_init();
    let data = tempfile::tempdir().unwrap();
    let (m, agent) = mock_server::start(data.path()).await;
    let models_dir = data.path().join("models");
    let ag = agent.clone();
    let dir = models_dir.clone();
    m.scripts.lock().unwrap().push_back(script!(|hub, m| {
        hub.handshake_hb(&m, 2).await?;
        let model_id = m.model_id.lock().unwrap().clone();
        let hash = *m.model_hash.lock().unwrap();
        let bundle_dir = dir.join(hex::encode(hash));

        // (a) cached, then released
        hub.ensure_cached(&m).await?;
        if !bundle_dir.exists() {
            return Err("(a) bundle not on disk".into());
        }
        hub.send(SB::ModelRelease(pb::ModelRelease { model_id: model_id.clone() })).await?;
        // a heartbeat already on its way may still list it; the one sent for the release does not
        let mut gone = false;
        for _ in 0..3 {
            if !next_heartbeat(&mut hub).await?.cached_models.iter().any(|c| c.model_hash == hash) {
                gone = true;
                break;
            }
        }
        if !gone {
            return Err("(a) still announced after ModelRelease".into());
        }
        if bundle_dir.exists() {
            return Err("(a) released bundle still on disk with nothing running".into());
        }
        let j = uuid();
        hub.send(m.offer(&j)).await?;
        match hub.recv(false).await? {
            NB::Decline(d) if d.job_id == j && d.reason == pb::DeclineReason::ModelNotCached as i32 => {}
            other => return Err(format!("(a) expected ModelNotCached, got {other:?}")),
        }

        // (b) a pick without this model: no download, offers and benchmarks declined
        ag.apply_model_pick(Some(vec!["some-other-model".into()]));
        hub.send(SB::ModelHint(pb::ModelHint { model_id: model_id.clone(), version: "1".into(), manifest_url: format!("/node/v1/manifests/{model_id}/1") }))
            .await?;
        for _ in 0..2 {
            let hb = next_heartbeat(&mut hub).await?;
            if !hb.cached_models.is_empty() {
                return Err(format!("(b) downloaded a model outside the pick: {hb:?}"));
            }
        }
        if bundle_dir.exists() {
            return Err("(b) bundle written for a model outside the pick".into());
        }
        let j = uuid();
        hub.send(m.offer(&j)).await?;
        match hub.recv(false).await? {
            NB::Decline(d) if d.job_id == j && d.reason == pb::DeclineReason::Other as i32 => {}
            other => return Err(format!("(b) expected Decline OTHER, got {other:?}")),
        }
        let bench_input = br#"{"inputs":["benchmark text"]}"#.to_vec();
        *m.bench_bundle.lock().unwrap() = bench_input.clone();
        let w = BenchmarkWorkload {
            benchmark_id: uuid(),
            device_id: m.device_id.lock().unwrap().clone(),
            device_key_id: m.device_key_id.lock().unwrap().clone(),
            model_id: model_id.clone(),
            model_hash: hash,
            bundle_sha256: sha256(&bench_input),
            nonce: [7; 32],
            min_duration_s: 1200,
            issued_at: now_ms(),
            expires_at: now_ms() + 600_000,
        };
        let wb = pool_runner::testutil::vault().sign_workload(&w);
        hub.send(SB::BenchmarkOffer(pb::BenchmarkOffer { benchmark_id: w.benchmark_id.clone(), workload: wb, bundle_url: "/bench/bundle".into(), est_duration_s: 1200 })).await?;
        match hub.recv(false).await? {
            NB::BenchmarkResponse(r) if r.benchmark_id == w.benchmark_id && !r.accept && r.reason == pb::DeclineReason::Other as i32 => {}
            other => return Err(format!("(b) expected the benchmark declined as OTHER, got {other:?}")),
        }

        // (c) no pick again: the next hint downloads and announces it, and a job runs
        ag.apply_model_pick(None);
        hub.ensure_cached(&m).await?;
        hub.job(&m, br#"{"inputs":["after the pick was cleared"]}"#.to_vec()).await?;
        hub.send(SB::Goodbye(pb::Goodbye { reason: pb::GoodbyeReason::ServerShutdown as i32, reconnect_after_s: 0 })).await?;
        Ok(())
    }));
    let run = tokio::spawn(agent.clone().run());
    let r = mock_server::wait_results(&m, 1, Duration::from_secs(180)).await;
    run.abort();
    assert_eq!(r.len(), 1, "session did not finish: {:?}", agent.status.get());
    assert!(r[0].is_ok(), "{:?}; problems {:?}", r[0], m.problems.lock().unwrap());
    assert!(m.problems.lock().unwrap().is_empty(), "{:?}", m.problems.lock().unwrap());
}
