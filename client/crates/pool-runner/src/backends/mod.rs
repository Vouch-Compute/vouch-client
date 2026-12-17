//! Runtime backends, chosen by the signed manifest's `runtime` + `format`:
//!
//! | manifest runtime | format       | feature   | notes |
//! |------------------|--------------|-----------|-------|
//! | `candle`         | safetensors  | `candle`  | pure-Rust CPU fallback; embeddings (BERT) and Whisper; always builds |
//! | `onnxruntime`    | onnx         | `onnx`    | ONNX Runtime via `ort` (load-dynamic: library from a signed backend pack); WordPiece `vocab.txt` or Hugging Face `tokenizer.json` bundles, external weights from memory |
//! | `whisper.cpp`    | gguf         | `whisper` | whisper.cpp via `whisper-rs`, CPU only (label `whisper.cpp-cpu`; needs cmake + C++; not on the Windows GNU toolchain) |
//! | any (dev builds) | ct2 / onnx   | `dev-trust` | the server's deterministic dev reference model, only for bundles whose `config.json` says `"dev_reference": true` |
//!
//! The task (embed vs transcribe) follows the manifest's `input_format`. Outputs are the closed 1.1.0 objects
//! (`pool_proto::outputs`).

#[cfg(any(feature = "candle", feature = "onnx"))]
pub mod wordpiece;

#[cfg(feature = "candle")]
pub mod candle_embed;
#[cfg(feature = "candle")]
pub mod candle_whisper;
#[cfg(feature = "onnx")]
pub mod onnx;
// `tokenizer.json` layouts (bge-m3); also compiled in test builds so the default `cargo test` checks them
#[cfg(any(feature = "onnx", test))]
pub mod hf_export;
#[cfg(any(feature = "onnx", test))]
pub mod hf_tokenizer;
#[cfg(feature = "whisper")]
pub mod whisper_cpp;
#[cfg(feature = "dev-trust")]
pub mod dev_reference;

use pool_proto::outputs::{encode_embed_result, Transcript};

use crate::bundle::VerifiedBundle;

pub struct Output {
    pub bytes: Vec<u8>,
    pub format: &'static str,
    pub units_device_milli: u64,
    pub backend: &'static str,
    /// Wall time of the model call alone (tokenise or decode, inference, pooling), without the bundle check, the
    /// runtime load or the session build. `None` where a backend cannot separate them (whisper.cpp). The agent times a
    /// paid job over this window (CR-T314-01).
    pub infer_ms: Option<u64>,
}

impl Output {
    /// Set [`Output::infer_ms`] from the start of the model call (at least 1 ms).
    fn inferred_since(mut self, start: std::time::Instant) -> Self {
        self.infer_ms = Some((start.elapsed().as_millis() as u64).max(1));
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("unsupported runtime {0} (format {1}) in this build")]
    Unsupported(String, String),
    #[error("input rejected: {0}")]
    Input(#[from] crate::input::Rejected),
    #[error("runtime error: {0}")]
    Runtime(String),
}

/// Whisper language code for a BCP 47 hint from the signed `LeaseEnvelope`: the primary subtag,
/// lower-cased (`pt-BR` -> `pt`). Anything that is not 2-3 ASCII letters is ignored (the field is a hint).
pub fn whisper_language(hint: Option<&str>) -> Option<String> {
    let primary = hint?.split(['-', '_']).next()?.to_ascii_lowercase();
    ((2..=3).contains(&primary.len()) && primary.bytes().all(|b| b.is_ascii_lowercase())).then_some(primary)
}

/// `EmbedResult` (closed: model_id, dim, embeddings). `dim` is the model's dimension.
#[allow(dead_code)]
fn embed_output(model_id: &str, vectors: &[Vec<f32>], tokens: u64, backend: &'static str) -> Result<Output, BackendError> {
    let dim = vectors.first().map(Vec::len).unwrap_or(0);
    let bytes = encode_embed_result(model_id, dim, vectors).map_err(rt)?;
    Ok(Output { bytes, format: pool_proto::EMBED_RESULT_FORMAT, units_device_milli: tokens * 1000, backend, infer_ms: None })
}

/// `Transcript` (closed). Segment times are chunk-relative, ordered and clamped to the chunk; `text` is the
/// segment texts joined by single spaces (`pool_proto::outputs::Transcript::from_raw_segments`).
#[allow(dead_code)]
fn transcript_output(
    model_id: &str,
    language: Option<&str>,
    segs: Vec<(f64, f64, String)>,
    samples: u64,
    backend: &'static str,
) -> Result<Output, BackendError> {
    let duration_milli = samples * 1000 / 16_000;
    let t = Transcript::from_raw_segments(model_id, language, segs, duration_milli as f64 / 1000.0);
    Ok(Output { bytes: t.to_json(), format: pool_proto::TRANSCRIPT_FORMAT, units_device_milli: duration_milli, backend, infer_ms: None })
}

#[allow(dead_code)]
fn rt<E: std::fmt::Display>(e: E) -> BackendError {
    BackendError::Runtime(e.to_string())
}

/// What a runner process keeps between the inputs it serves: the verified bundle and, for ONNX Runtime embeddings,
/// the loaded model (tokenizer + session), built on the first input and reused for the rest. Every other runtime
/// loads per input exactly as [`run`] does.
pub struct Loaded {
    pub bundle: VerifiedBundle,
    #[cfg(feature = "onnx")]
    onnx: Option<onnx::Embedder>,
}

impl Loaded {
    pub fn new(bundle: VerifiedBundle) -> Self {
        Self {
            bundle,
            #[cfg(feature = "onnx")]
            onnx: None,
        }
    }

    /// Can this process take further inputs on the loaded model? Only ONNX Runtime embeddings keep their model
    /// between inputs. Every other runtime loads per input and may consume the bundle while doing so, so its
    /// process answers one input and ends, warm request or not.
    pub fn reusable(&self) -> bool {
        #[cfg(feature = "onnx")]
        {
            let m = &self.bundle.manifest;
            #[cfg(feature = "dev-trust")]
            let dev = dev_reference::is_dev_reference(&self.bundle);
            #[cfg(not(feature = "dev-trust"))]
            let dev = false;
            !dev && m.runtime == "onnxruntime" && m.format == "onnx" && m.input_format != pool_proto::CANONICAL_AUDIO_FORMAT
        }
        #[cfg(not(feature = "onnx"))]
        false
    }

    /// Run one input (already through `input::validate`) on the loaded model.
    pub fn run(&mut self, input: &[u8], language: Option<&str>) -> Result<Output, BackendError> {
        #[cfg(feature = "onnx")]
        {
            if self.reusable() {
                let model_id = self.bundle.manifest.model_id.clone();
                let inputs = crate::input::parse_embed_batch(input)?;
                if self.onnx.is_none() {
                    self.onnx = Some(onnx::Embedder::load(&mut self.bundle).map_err(rt)?);
                }
                let e = self.onnx.as_mut().ok_or_else(|| BackendError::Runtime("model not loaded".into()))?;
                let start = std::time::Instant::now();
                let (vectors, tokens) = e.embed(&inputs).map_err(rt)?;
                return Ok(embed_output(&model_id, &vectors, tokens, e.backend)?.inferred_since(start));
            }
        }
        run(&mut self.bundle, input, language)
    }
}

/// Run one job on a verified bundle. `input` has already passed `input::validate`. `language` is the lease's
/// optional BCP 47 hint (transcription only).
pub fn run(bundle: &mut VerifiedBundle, input: &[u8], language: Option<&str>) -> Result<Output, BackendError> {
    let m = bundle.manifest.clone();
    let audio = m.input_format == pool_proto::CANONICAL_AUDIO_FORMAT;
    #[cfg(feature = "dev-trust")]
    if dev_reference::is_dev_reference(bundle) {
        return dev_reference::run(bundle, input, language);
    }
    let _ = language;
    match (m.runtime.as_str(), m.format.as_str(), audio) {
        #[cfg(feature = "candle")]
        ("candle", "safetensors", false) => {
            let inputs = crate::input::parse_embed_batch(input)?;
            let e = candle_embed::Embedder::load(bundle).map_err(rt)?;
            let start = std::time::Instant::now();
            let out = e.embed(&inputs).map_err(rt)?;
            Ok(embed_output(&m.model_id, &out.vectors, out.tokens, e.backend)?.inferred_since(start))
        }
        #[cfg(feature = "candle")]
        ("candle", "safetensors", true) => {
            let pcm = crate::input::decode_flac(input)?;
            let mut t = candle_whisper::Transcriber::load(bundle).map_err(rt)?;
            let start = std::time::Instant::now();
            let out = t.transcribe(&pcm, whisper_language(language).as_deref()).map_err(rt)?;
            let segs = out.segments.into_iter().map(|s| (f64::from(s.start_s), f64::from(s.end_s), s.text)).collect();
            Ok(transcript_output(&m.model_id, out.language.as_deref(), segs, pcm.len() as u64, t.backend)?.inferred_since(start))
        }
        #[cfg(feature = "onnx")]
        ("onnxruntime", "onnx", false) => {
            let inputs = crate::input::parse_embed_batch(input)?;
            let mut e = onnx::Embedder::load(bundle).map_err(rt)?;
            let start = std::time::Instant::now();
            let (vectors, tokens) = e.embed(&inputs).map_err(rt)?;
            Ok(embed_output(&m.model_id, &vectors, tokens, e.backend)?.inferred_since(start))
        }
        #[cfg(feature = "whisper")]
        ("whisper.cpp", "gguf", true) => {
            let pcm = crate::input::decode_flac(input)?;
            let (lang, segs) = whisper_cpp::transcribe(bundle, &pcm, whisper_language(language).as_deref()).map_err(rt)?;
            transcript_output(&m.model_id, lang.as_deref(), segs, pcm.len() as u64, whisper_cpp::BACKEND)
        }
        _ => {
            let _ = input;
            Err(BackendError::Unsupported(m.runtime.clone(), m.format.clone()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_hint_to_whisper_code() {
        assert_eq!(whisper_language(Some("tr")).as_deref(), Some("tr"));
        assert_eq!(whisper_language(Some("pt-BR")).as_deref(), Some("pt"));
        assert_eq!(whisper_language(Some("EN_us")).as_deref(), Some("en"));
        assert_eq!(whisper_language(Some("yue")).as_deref(), Some("yue"));
        for bad in [None, Some(""), Some("x"), Some("english"), Some("e1"), Some("<|en|>"), Some("-en")] {
            assert_eq!(whisper_language(bad), None, "{bad:?}");
        }
    }
}
