//! `pool-runner`: one model per process, inside the OS sandbox (one job, or a warm run of embedding inputs: [`serve`]).
//!
//! * [`ipc`]: memory-only pipe protocol with `pool-core`.
//! * the OS sandbox the runner is started in lives in the `pool-sandbox` crate (AppContainer/Job Object,
//!   namespaces, sandbox-exec), so this binary links none of that code.
//! * [`harden`]: what the runner applies to itself (Landlock/seccomp on Linux, no dumps everywhere).
//! * [`bundle`]: signed model bundle verification; [`input`]: canonical input gate.
//! * [`backends`]: candle (CPU, default), ONNX Runtime (`onnx`), whisper.cpp (`whisper`).
//! * [`probe`]: sandbox self-test used by the tests.

pub mod accel;
pub mod backends;
pub mod bundle;
pub mod harden;
pub mod input;
pub mod ipc;
pub mod probe;
#[cfg(any(test, feature = "testkit"))]
pub mod testutil;

use std::io::{Read, Write};
use std::path::Path;

use ipc::{read_frame, write_frame, RunRequest, RunResponse};

/// Largest input chunk accepted over the pipe.
pub const MAX_INPUT_BYTES: u64 = 64 * 1024 * 1024;

/// Serve one request header and its inputs: read the header and the first input from `r` and write the response and
/// output to `w`. Without `RunRequest.warm` that is the whole job and the process ends. With it (`pool-core`, ONNX
/// Runtime embeddings), every further input frame is answered the same way until `r` ends. The header is fixed for the process (one model, one input format), the process is locked
/// down before any input or model byte is read, and the bundle is verified and the model loaded once, on the first
/// input. Inputs and outputs stay in memory and are dropped after their answer. Any failure other than a rejected
/// input ends the process after its error answer. Returns whether the last answer was a success.
pub fn serve(r: &mut impl Read, w: &mut impl Write) -> std::io::Result<bool> {
    let mut session = Session::Start;
    let mut last_ok = false;
    loop {
        let Some((resp, out)) = handle(r, &mut session) else {
            return Ok(last_ok); // the caller closed the pipe after an answered input
        };
        last_ok = resp.ok;
        write_frame(w, &serde_json::to_vec(&resp).unwrap_or_default())?;
        write_frame(w, &out)?;
        // a model that cannot be reused (any runtime but ONNX Runtime embeddings) ends the process after its answer
        let warm = matches!(&session, Session::Ready { req, model, .. } if req.warm && model.as_ref().is_none_or(|m| m.reusable()));
        if !warm {
            return Ok(last_ok);
        }
    }
}

/// What the process holds between inputs.
enum Session {
    /// Nothing read yet.
    Start,
    /// Header read and the process locked down; the model is loaded on the first input. `answered`: at least one
    /// input was answered, so the end of the pipe is a normal end.
    Ready { req: Box<RunRequest>, model: Option<Box<backends::Loaded>>, answered: bool },
    /// A failure was answered: stop.
    Closed,
}

/// Answer the next input. `None` when the caller closed the pipe after an earlier answer.
fn handle(r: &mut impl Read, session: &mut Session) -> Option<(RunResponse, Vec<u8>)> {
    if matches!(session, Session::Start) {
        let req: RunRequest = match read_frame(r, 1 << 20).ok().and_then(|h| serde_json::from_slice(&h).ok()) {
            Some(req) => req,
            None => return Some(close(session, RunResponse::error("runtime_error", "bad request header"))),
        };
        // Lock the process down before any input or model byte is read.
        let hardening = harden::apply(Path::new(&req.model_dir));
        // Fail closed when the in-process sandbox layer did not apply (Linux: seccomp + Landlock)
        if let Err(e) = hardening.job_allowed() {
            return Some(close(session, RunResponse::error("sandbox_error", e)));
        }
        *session = Session::Ready { req: Box::new(req), model: None, answered: false };
    }
    let Session::Ready { req, model, answered } = session else {
        return None;
    };
    let input = match read_frame(r, MAX_INPUT_BYTES) {
        Ok(i) => i,
        Err(e) if *answered && e.kind() == std::io::ErrorKind::UnexpectedEof => return None,
        Err(e) => return Some(close(session, RunResponse::error("runtime_error", format!("input frame: {e}")))),
    };
    *answered = true;
    if let Err(e) = input::validate(&req.input_format, &input) {
        return Some((RunResponse::error("input_rejected", e.to_string()), vec![]));
    }
    if model.is_none() {
        let parsed = (|| {
            Ok::<_, bundle::BundleError>((
                bundle::decode_b64(&req.keyset_b64)?,
                bundle::decode_b64(&req.manifest_b64)?,
                bundle::decode_hash_hex(&req.expected_model_hash_hex)?,
            ))
        })();
        let (keyset, manifest, hash) = match parsed {
            Ok(p) => p,
            Err(e) => return Some(close(session, RunResponse::error("bundle_invalid", e.to_string()))),
        };
        let b = match bundle::load(&keyset, &manifest, &hash, Path::new(&req.model_dir)) {
            Ok(b) => b,
            Err(e) => return Some(close(session, RunResponse::error("bundle_invalid", e.to_string()))),
        };
        if b.manifest.input_format != req.input_format {
            return Some(close(session, RunResponse::error("input_rejected", "input format does not match the model")));
        }
        *model = Some(Box::new(backends::Loaded::new(b)));
    }
    let max_output_bytes = req.max_output_bytes;
    let result = match model.as_mut() {
        Some(m) => m.run(&input, req.language.as_deref()),
        None => Err(backends::BackendError::Runtime("model not loaded".into())),
    };
    let answer = match result {
        Ok(out) if out.bytes.len() as u64 > max_output_bytes => {
            Err(RunResponse::error("runtime_error", "output exceeds limit"))
        }
        Ok(out) => Ok((
            RunResponse {
                ok: true,
                output_format: Some(out.format.into()),
                units_device_milli: Some(out.units_device_milli),
                infer_ms: out.infer_ms,
                backend: Some(out.backend.into()),
                ..Default::default()
            },
            out.bytes,
        )),
        // a rejected input leaves the loaded model as it was: the process may take the next input
        Err(backends::BackendError::Input(e)) => return Some((RunResponse::error("input_rejected", e.to_string()), vec![])),
        Err(backends::BackendError::Unsupported(r, f)) => Err(RunResponse::error("unsupported_runtime", format!("{r}/{f}"))),
        Err(e) => Err(RunResponse::error("runtime_error", e.to_string())),
    };
    Some(match answer {
        Ok(a) => a,
        Err(resp) => close(session, resp),
    })
}

fn close(session: &mut Session, resp: RunResponse) -> (RunResponse, Vec<u8>) {
    *session = Session::Closed;
    (resp, vec![])
}
