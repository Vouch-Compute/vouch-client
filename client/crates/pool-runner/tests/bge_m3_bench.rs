//! bge-m3 speed with the real weights, through the real runner binary inside the OS sandbox, the way pool-core
//! starts it: one process per request. Needs the downloaded bge-m3 bundle files and this OS's pinned ONNX Runtime
//! pack, so it is ignored by default:
//!
//!   POOL_BGE_M3_DIR=<dir with onnx/model.onnx, onnx/model.onnx_data, onnx/tokenizer.json, onnx/tokenizer_config.json>
//!   POOL_ORT_PACK=<verified pack dir; its name selects the pins, e.g. .../ort-cuda> [POOL_BENCH_CPU_ONLY=1]
//!   [POOL_BENCH_REPEAT=3] [POOL_BENCH_ENV="K=V ..."]
//!   cargo test --release -p pool-runner --features onnx --test bge_m3_bench -- --ignored --nocapture
//!
//! It prints, per shape, the wall time of one cold run, the metered tokens and the backend the runner reported:
//! * `bench4`: the signed sustained benchmark's request shape (4 strings of about 13 tokens);
//! * `tr32` / `tr128`: realistic batches of Turkish passages.
//!
//! The difference between a batch run and the `bench4` run is the inference itself, so the batch throughput with
//! the start-up cost taken out is printed too (what a warm runner would deliver).
#![cfg(feature = "onnx")]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use pool_runner::ipc::{read_frame, write_frame, RunRequest, RunResponse};
use pool_runner::testutil;
use pool_sandbox::{spawn_sandboxed, SandboxConfig};

const FILES: [&str; 4] = ["onnx/model.onnx", "onnx/model.onnx_data", "onnx/tokenizer.json", "onnx/tokenizer_config.json"];

const BENCH4: [&str; 4] = [
    "The quick brown fox jumps over the lazy dog near the river bank.",
    "Istanbul is the largest city in Turkey and a major cultural hub.",
    "Machine learning models turn text into vectors for semantic search.",
    "Please confirm the delivery date for the order we placed yesterday.",
];

const TR: [&str; 8] = [
    "Türkiye'nin en kalabalık şehri olan İstanbul, tarih boyunca pek çok medeniyete ev sahipliği yapmıştır. Boğaz'ın iki yakasına yayılan şehir, Avrupa ile Asya arasında bir köprü görevi görür ve her yıl milyonlarca turisti ağırlar.",
    "Müşteri hizmetleri ekibimiz, siparişinizle ilgili tüm sorularınızı hafta içi her gün saat dokuz ile on sekiz arasında yanıtlamaktadır. İade talepleriniz için lütfen fatura numaranızı ve ürün kodunu hazır bulundurunuz.",
    "Yapay zekâ modelleri, metinleri sayısal vektörlere dönüştürerek anlamsal arama ve belge sınıflandırma gibi görevlerde kullanılabilir. Bu yöntem, anahtar kelime aramasına göre çok daha isabetli sonuçlar verir.",
    "Kahvaltıda taze simit, beyaz peynir, zeytin, domates ve salatalık bulunur; yanında da ince belli bardakta demlenmiş çay içilir. Hafta sonları menemen ve sucuklu yumurta da sofraya eklenir.",
    "Belediye, şehir merkezindeki trafik yoğunluğunu azaltmak amacıyla yeni bir toplu taşıma hattı açacağını duyurdu. Projenin iki yıl içinde tamamlanması ve günde yüz bin yolcuya hizmet vermesi planlanıyor.",
    "Sözleşmenin üçüncü maddesine göre kiracı, kira bedelini her ayın beşinci gününe kadar ödemekle yükümlüdür. Gecikme halinde yasal faiz uygulanır ve ev sahibi yazılı ihtarda bulunabilir.",
    "Deprem bölgesinde yaşayan vatandaşların binalarını güçlendirmesi ve acil durum çantası hazırlaması büyük önem taşır. Uzmanlar, aile içinde bir buluşma noktası belirlenmesini de öneriyor.",
    "Öğrenciler, dönem sonu projelerinde güneş enerjisiyle çalışan küçük bir sulama sistemi tasarladı. Sistem, toprağın nem oranını ölçerek yalnızca gerektiğinde su vererek tasarruf sağlıyor.",
];

fn turkish(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("{} ({}. paragraf)", TR[i % TR.len()], i + 1)).collect()
}

struct Run {
    secs: f64,
    tokens: u64,
    backend: String,
}

fn run(fx: &testutil::BundleFixture, inputs: &[String], pack: &Path, cpu_only: bool) -> Run {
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
    // diagnostics: POOL_BENCH_ENV="K=V K2=V2" adds variables to the runner's environment (e.g. CUDA_VISIBLE_DEVICES=
    // to check the CPU fallback of the CUDA pack)
    for kv in std::env::var("POOL_BENCH_ENV").unwrap_or_default().split_whitespace() {
        if let Some((k, v)) = kv.split_once('=') {
            env.push((k.to_string(), v.to_string()));
        }
    }
    if cpu_only {
        env.push((pool_runner::accel::FORCE_CPU_ENV.to_string(), "1".to_string()));
    }
    // the job sandbox pool-core uses for onnxruntime jobs, with the memory cap raised for the 2.3 GB weights
    let cfg = SandboxConfig {
        readable_dirs: vec![fx.dir.path().to_path_buf(), pack.to_path_buf()],
        env,
        lpac: false,
        memory_limit_bytes: 24 << 30,
        ..Default::default()
    };
    let runner = PathBuf::from(env!("CARGO_BIN_EXE_pool-runner"));
    let t0 = Instant::now();
    let mut s = spawn_sandboxed(&runner, &["run".to_string()], &cfg).expect("spawn");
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
    let head = read_frame(&mut s.stdout, 1 << 20);
    let _out = read_frame(&mut s.stdout, 256 << 20).unwrap_or_default();
    let status = s.process.wait();
    let secs = t0.elapsed().as_secs_f64();
    let err = drain.join().unwrap_or_default();
    let Ok(head) = head else { panic!("runner gave no answer ({status:?}); stderr: {}", err.trim()) };
    let resp: RunResponse = serde_json::from_slice(&head).unwrap();
    if !err.trim().is_empty() {
        eprintln!("runner stderr: {}", err.trim());
    }
    assert!(resp.ok, "{resp:?}");
    Run { secs, tokens: resp.units_device_milli.unwrap_or(0) / 1000, backend: resp.backend.unwrap_or_default() }
}

#[test]
#[ignore = "needs the bge-m3 weights and a pinned ONNX Runtime pack"]
fn bge_m3_cold_runs() {
    let dir = PathBuf::from(std::env::var_os("POOL_BGE_M3_DIR").expect("set POOL_BGE_M3_DIR"));
    let pack = PathBuf::from(std::env::var_os("POOL_ORT_PACK").expect("set POOL_ORT_PACK"));
    pool_runner::accel::verify_pack(&pack).expect("pinned pack");
    let cpu_only = std::env::var("POOL_BENCH_CPU_ONLY").as_deref() == Ok("1");
    let repeat: usize = std::env::var("POOL_BENCH_REPEAT").ok().and_then(|v| v.parse().ok()).unwrap_or(2);
    let files: Vec<(&str, Vec<u8>)> = FILES.iter().map(|f| (*f, std::fs::read(dir.join(f)).unwrap())).collect();
    let fx = testutil::bundle_fixture_with(&files, "onnxruntime", "onnx", pool_proto::EMBED_BATCH_FORMAT, "bge-m3");
    drop(files);

    let bench4: Vec<String> = BENCH4.iter().map(|s| s.to_string()).collect();
    let shapes: [(&str, Vec<String>); 3] = [("bench4", bench4), ("tr32", turkish(32)), ("tr128", turkish(128))];
    let mut base = f64::MAX;
    for (name, inputs) in &shapes {
        for _ in 0..repeat {
            let r = run(&fx, inputs, &pack, cpu_only);
            if *name == "bench4" {
                base = base.min(r.secs);
            }
            let warm = (r.secs - base).max(1e-3);
            println!(
                "{name}: {} inputs, {} tokens, {:.2} s cold, {:.1} tok/s cold, {:.0} tok/s without start-up, backend {}",
                inputs.len(),
                r.tokens,
                r.secs,
                r.tokens as f64 / r.secs,
                if *name == "bench4" { f64::NAN } else { r.tokens as f64 / warm },
                r.backend
            );
        }
    }
}
