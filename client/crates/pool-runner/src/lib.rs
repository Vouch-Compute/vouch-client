//! `pool-runner`: jobs for one model per process, inside the OS sandbox (one at a time; see [`serve`]).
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

/// Serve jobs for one model until the parent closes stdin (warm runner, T-231). Each job is a request frame and an
/// input frame, answered by a response frame and an output frame (see [`ipc`]). The first request hardens the process
/// and loads the bundle, hashing every file against the signed manifest; every later request must name the same
/// KeySet, manifest, `model_hash`, directory and input format, and its manifest chain is verified again (expiry,
/// rotation) before its input is read. The first job that fails ends the process, so nothing of a failed job is
/// carried into another one, and so does a job whose backend is not [`backends::reusable`] (its response says so).
/// A parent that sends one request and closes stdin gets the old one-job behaviour.
/// Returns whether every job succeeded.
pub fn serve(r: &mut impl Read, w: &mut impl Write) -> std::io::Result<bool> {
    let mut warm: Option<Warm> = None;
    loop {
        let header = match read_frame(r, 1 << 20) {
            Ok(h) => h,
            // stdin closed between jobs: the parent is done with this runner
            Err(e) if warm.is_some() && e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(true),
            Err(_) => {
                return reply(w, RunResponse::error("runtime_error", "bad request header"), vec![]).map(|_| false);
            }
        };
        let (resp, out) = handle(&header, r, &mut warm);
        let (ok, reusable) = (resp.ok, resp.reusable);
        reply(w, resp, out)?;
        if !ok {
            return Ok(false);
        }
        if !reusable {
            return Ok(true);
        }
    }
}

fn reply(w: &mut impl Write, resp: RunResponse, out: Vec<u8>) -> std::io::Result<()> {
    write_frame(w, &serde_json::to_vec(&resp).unwrap_or_default())?;
    write_frame(w, &out)
}

/// What a warm runner keeps between jobs: the first request (every later one must match it) and the verified bundle.
struct Warm {
    first: RunRequest,
    bundle: bundle::VerifiedBundle,
}

impl Warm {
    fn same_model(&self, req: &RunRequest) -> bool {
        let a = &self.first;
        a.keyset_b64 == req.keyset_b64
            && a.manifest_b64 == req.manifest_b64
            && a.expected_model_hash_hex == req.expected_model_hash_hex
            && a.model_dir == req.model_dir
            && a.input_format == req.input_format
    }
}

fn handle(header: &[u8], r: &mut impl Read, warm: &mut Option<Warm>) -> (RunResponse, Vec<u8>) {
    let req: RunRequest = match serde_json::from_slice(header) {
        Ok(req) => req,
        Err(_) => return (RunResponse::error("runtime_error", "bad request header"), vec![]),
    };
    match warm {
        Some(w) if !w.same_model(&req) => {
            return (RunResponse::error("runtime_error", "a runner serves one model; start a new one"), vec![]);
        }
        Some(_) => {}
        None => {
            // Lock the process down before any input or model byte is read.
            let hardening = harden::apply(Path::new(&req.model_dir));
            // Fail closed when the in-process sandbox layer did not apply (Linux: seccomp + Landlock)
            if let Err(e) = hardening.job_allowed() {
                return (RunResponse::error("sandbox_error", e), vec![]);
            }
        }
    }
    let input = match read_frame(r, MAX_INPUT_BYTES) {
        Ok(i) => i,
        Err(e) => return (RunResponse::error("runtime_error", format!("input frame: {e}")), vec![]),
    };
    if let Err(e) = input::validate(&req.input_format, &input) {
        return (RunResponse::error("input_rejected", e.to_string()), vec![]);
    }
    let parsed = (|| {
        Ok::<_, bundle::BundleError>((
            bundle::decode_b64(&req.keyset_b64)?,
            bundle::decode_b64(&req.manifest_b64)?,
            bundle::decode_hash_hex(&req.expected_model_hash_hex)?,
        ))
    })();
    let (keyset, manifest, hash) = match parsed {
        Ok(p) => p,
        Err(e) => return (RunResponse::error("bundle_invalid", e.to_string()), vec![]),
    };
    if warm.is_some() {
        // the files were hashed when this runner started; the chain is checked again for every job
        if let Err(e) = bundle::verify_manifest(&keyset, &manifest, &hash) {
            return (RunResponse::error("bundle_invalid", e.to_string()), vec![]);
        }
    } else {
        match bundle::load(&keyset, &manifest, &hash, Path::new(&req.model_dir)) {
            Ok(b) => *warm = Some(Warm { first: req.clone(), bundle: b }),
            Err(e) => return (RunResponse::error("bundle_invalid", e.to_string()), vec![]),
        }
    }
    let b = &mut warm.as_mut().expect("loaded above").bundle;
    if b.manifest.input_format != req.input_format {
        return (RunResponse::error("input_rejected", "input format does not match the model"), vec![]);
    }
    match backends::run(b, &input, req.language.as_deref()) {
        Ok(out) if out.bytes.len() as u64 > req.max_output_bytes => {
            (RunResponse::error("runtime_error", "output exceeds limit"), vec![])
        }
        Ok(out) => (
            RunResponse {
                ok: true,
                output_format: Some(out.format.into()),
                units_device_milli: Some(out.units_device_milli),
                backend: Some(out.backend.into()),
                reusable: backends::reusable(&b.manifest),
                ..Default::default()
            },
            out.bytes,
        ),
        Err(backends::BackendError::Unsupported(r, f)) => {
            (RunResponse::error("unsupported_runtime", format!("{r}/{f}")), vec![])
        }
        Err(backends::BackendError::Input(e)) => (RunResponse::error("input_rejected", e.to_string()), vec![]),
        Err(e) => (RunResponse::error("runtime_error", e.to_string()), vec![]),
    }
}
