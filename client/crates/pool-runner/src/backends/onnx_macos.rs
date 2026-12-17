//! macOS settings for the ONNX Runtime CPU provider (the `ort-cpu` pack on Apple silicon).
//!
//! * **Intra-op threads = performance cores.** ONNX Runtime's default pool has one thread per physical core, and
//!   Apple silicon mixes performance and efficiency cores (M3 Pro: 5 or 6 + 6). MLAS splits a matrix multiply into
//!   one equal tile per thread, so the tiles on efficiency cores finish last and set the pace of every layer. The
//!   pool is sized to `hw.perflevel0.physicalcpu` instead (readable inside the job sandbox: its `sysctl-read` rule
//!   allows `hw.*`). If it cannot be read (an Intel Mac, an older macOS), ONNX Runtime keeps its default.
//! * **No spinning.** Idle pool threads spin between operators by default. On a MacBook that is heat for no work,
//!   and heat moves `thermalState` to Serious, which pauses jobs and stops a running benchmark.
//!
//! Neither setting changes an output: MLAS splits the rows and columns of a product across threads, never the
//! reduction, so every thread count gives the same bytes.
//!
//! **CoreML (GPU / Neural Engine): a dev-build measurement only.** The pinned osx-arm64 library already contains
//! ONNX Runtime's CoreML execution provider. It is not used by release builds: CoreML compiles the converted model
//! into a directory on disk (the job sandbox allows no writes), recompiles it in every new process unless it may keep
//! a cache (a cache written by a job is a tampering path for later jobs), and runs on the GPU or Neural Engine, which
//! vault's Metal review rules cover. Dev builds can switch it on with [`COREML_ENV`] to measure it on a Mac, outside
//! the sandbox (`tests/macos_bge_m3_speed.rs`).

use ort::session::builder::SessionBuilder;

/// The backend label of a session with the CoreML provider (vault must treat it as an Apple GPU backend).
pub const BACKEND_COREML: &str = "onnxruntime-coreml";

/// Dev builds only: `gpu` (CPU and GPU), `ane` (CPU and Neural Engine) or `all` adds the CoreML provider.
#[cfg(feature = "dev-trust")]
pub const COREML_ENV: &str = "POOL_ORT_MAC_COREML";
/// Dev builds only: a directory where CoreML may keep its compiled model between processes.
#[cfg(feature = "dev-trust")]
pub const COREML_CACHE_ENV: &str = "POOL_ORT_MAC_COREML_CACHE";

/// Dev builds only: the CoreML provider [`COREML_ENV`] asks for, or `None`. MLProgram format (Core ML 5), dynamic
/// shapes, subgraphs allowed; ops CoreML cannot take stay on the CPU provider.
#[cfg(feature = "dev-trust")]
pub fn coreml_experiment() -> Option<ort::execution_providers::ExecutionProviderDispatch> {
    use ort::execution_providers::coreml::{CoreMLComputeUnits, CoreMLModelFormat};
    use ort::execution_providers::CoreMLExecutionProvider;
    let units = match std::env::var(COREML_ENV).ok()?.as_str() {
        "gpu" => CoreMLComputeUnits::CPUAndGPU,
        "ane" => CoreMLComputeUnits::CPUAndNeuralEngine,
        "all" => CoreMLComputeUnits::All,
        _ => return None,
    };
    let mut ep = CoreMLExecutionProvider::default()
        .with_model_format(CoreMLModelFormat::MLProgram)
        .with_compute_units(units)
        .with_subgraphs(true);
    if let Ok(dir) = std::env::var(COREML_CACHE_ENV) {
        ep = ep.with_model_cache_dir(dir);
    }
    Some(ep.build().error_on_failure())
}

/// Dev builds only: `default` keeps ONNX Runtime's own thread count, a number sets it, for side-by-side measurements
/// on a Mac (see the T-328 owner checklist). Release builds (no `dev-trust`) never read it.
#[cfg(feature = "dev-trust")]
pub const THREADS_ENV: &str = "POOL_ORT_MAC_THREADS";

/// Apply the macOS CPU-provider settings to a session builder.
pub fn cpu_options(b: SessionBuilder) -> ort::Result<SessionBuilder> {
    let b = match intra_threads() {
        Some(n) => b.with_intra_threads(n)?,
        None => b,
    };
    b.with_intra_op_spinning(false)
}

/// The intra-op thread count to set, or `None` for ONNX Runtime's default.
fn intra_threads() -> Option<usize> {
    #[cfg(feature = "dev-trust")]
    if let Ok(v) = std::env::var(THREADS_ENV) {
        return if v == "default" { None } else { v.parse().ok().filter(|&n: &usize| n > 0) };
    }
    performance_cores()
}

/// Physical performance cores (`hw.perflevel0.physicalcpu`, macOS 12 and later). `None` when it cannot be read.
pub fn performance_cores() -> Option<usize> {
    sysctl_i32(c"hw.perflevel0.physicalcpu").filter(|&n| n > 0).map(|n| n as usize)
}

fn sysctl_i32(name: &std::ffi::CStr) -> Option<i32> {
    let mut v: i32 = 0;
    let mut len = std::mem::size_of::<i32>();
    // SAFETY: `v` is a writable i32 and `len` its size; no new value is set (null, 0).
    let rc = unsafe { libc::sysctlbyname(name.as_ptr(), (&mut v as *mut i32).cast(), &mut len, std::ptr::null_mut(), 0) };
    (rc == 0 && len == std::mem::size_of::<i32>()).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On Apple silicon the performance-core count is readable and no larger than the physical core count.
    #[test]
    fn performance_cores_are_a_subset_of_the_physical_cores() {
        let physical = sysctl_i32(c"hw.physicalcpu").expect("hw.physicalcpu") as usize;
        let p = performance_cores();
        if let Some(p) = p {
            assert!((1..=physical).contains(&p), "{p} of {physical}");
        }
        #[cfg(target_arch = "aarch64")]
        assert!(p.is_some(), "Apple silicon reports hw.perflevel0.physicalcpu");
    }
}
