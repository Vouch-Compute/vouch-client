# T-231: warm runner per model

Status: **implemented on branch `perf-apple-silicon` for vault review; not merged.** It changes how long a runner
process lives, so vault signs off before it ships. See [Implementation](#implementation-branch-perf-apple-silicon-for-vault-review-not-merged).

## Problem

Every benchmark run and every job starts a fresh sandboxed `pool-runner`, which re-reads and re-verifies the whole
model bundle before it computes anything. For bge-m3 that is 2.27 GB per run.

Measured on the owner's MacBook Pro (M3 Pro, 18 GB, macOS 27, test build `0.2.1-test.e5a9265`, 25 Nov):

| | Value |
|---|---|
| Benchmark result (20 segments, 161 runs, received by the server) | **11.0 tokens/s** |
| Time per run | about 7.5 s for about 80–110 tokens |
| SHA-256 of `model.onnx_data` (2.27 GB, `shasum`) | about 5.1 s |
| ONNX Runtime session load and optimisation | 0.66 s |
| One bge-m3 inference, 107 tokens, CPU | 0.15 s |
| Same model kept loaded (warm) | **about 718 tokens/s** |

The runner reads every bundle file into memory and hashes it each run (`pool-runner` `bundle::load`). Then it
builds the session, runs one input and exits. Over 90 % of each run is setup. The measured rate (and the server's
rate derived from the signed timing) is about 65 times below what the machine delivers warm. Jobs pay for the same
overhead, so tiers and earnings understate every device. Large models are affected most.

## Proposal

Keep one runner process alive per (model hash, runtime, runtime version) and send it inputs over the existing pipe
protocol.

1. **Verify once per process.** The runner verifies the manifest, file hashes and the runtime pack once at start, as
   today. Later inputs reuse the verified, in-memory session.
2. **Same sandbox, same limits.** The warm runner runs under exactly the sandbox and caps of today's per-job runner,
   with read access to that model only. One model per process; never two models or two runtimes in one process.
3. **Recycle.** End the process after N inputs, T minutes, idle time, a pause or pre-emption, a KeySet change or any
   error. Pre-emption still kills the whole sandbox at once (the 5 s SLA is unchanged).
4. **No state between inputs.** Inputs and outputs stay memory-only. The runner keeps no per-job data: no caches keyed
   by input, no files. A test asserts that the outputs for an input are identical warm and cold.
5. **Benchmark and jobs on the same path.** The benchmark uses the warm runner exactly as jobs do, so the
   benchmarked rate stays comparable with delivered work. The first run's start-up is included in the window, as
   now.
6. **Re-verify on reuse when files may have changed.** Before each input, check the model directory's file sizes
   and modification times against the verified set. Any change ends the process.

## Questions for vault

- Is one process per model across jobs from different buyers acceptable, given points 2, 4 and 6? The alternative
  is one warm process per job, which only helps jobs with many inputs.
- How should N and T be set, and should the server be able to set them (signed in the KeySet)?
- Does the benchmark rate need a new protocol version, since rates will jump about 60 times for large models?
  Old benchmarks would no longer compare with new ones.

## Decisions (25 Nov)

- **`sha2` 0.11: approved for the next round.** The workspace's `sha2` 0.10 is built without its `asm` feature, so on
  Apple silicon it hashes in software at 0.50 GB/s (4.49 s for bge-m3's 2.27 GB). `sha2` 0.11 uses the CPU's SHA
  instructions: 0.89 s (2.54 GB/s), measured on the same Mac. It does the same check, faster, for every model and pack
  on every OS. This alone takes bge-m3 from about 7.5 s to about 3.9 s per run (about 21 tokens/s).
- **"Hash once at download, cheap check per run": rejected.** The warm runner verifies the full bundle once at runner
  start, which removes the per-run cost without weakening "verify before load".
- Benchmark crediting (spec units vs. measured `units_device`, which is in milli-units) is server bug T-232, tracked
  separately.

## Implementation (branch `perf-apple-silicon`, for vault review, not merged)

Status: **built and tested on the branch; needs vault sign-off before merge** (it changes how long a runner process
lives). Jobs and benchmarks take the same path (`RunnerClient::run`).

What the code does:

- **Runner** (`pool-runner` `serve`): the first request hardens the process, verifies the KeySet and manifest and
  hashes every bundle file, as before. Later requests on the same process must carry the same KeySet, manifest,
  `model_hash`, model directory and input format, or the runner refuses the job and exits. Each later request's
  manifest chain is verified again (expiry, rotation) before its input is read. The first failed job ends the process.
- **Only embeddings are reused.** The response carries `reusable`; it is true only for the embedding input format.
  Embedding backends keep the loaded weights, tokenizer and session, which hold no job data (the candle `embed` takes
  `&self`; ONNX Runtime inference keeps no state between `run` calls). Transcription keeps decoder state between
  calls, so whisper stays one job per process.
- **Agent** (`pool-core` `RunnerClient`): keeps at most one runner. Its key covers the runner binary, the KeySet and
  manifest hashes, `model_hash`, model directory, input format, runtime, runtime pack, sandbox environment and GPU
  grant, so a KeySet rotation or another model starts a new runner instead of failing a job. The runner is stopped
  after 500 jobs or 30 minutes, after 90 s without a job, as soon as the governor pauses work, on pre-emption, and
  after any failed job. The sandbox and its limits are the same as for a per-job runner.
- **A replaced runner has exited before the next one starts.** On Windows every runner runs as the same AppContainer
  and its read access to the model directory ends with its process, so the agent waits for the old runner to exit
  (T-218: a job never reads an earlier job's model directory).
- **Point 6 of the proposal is not needed.** The runner reads each bundle file into memory once, hashes those bytes,
  and gives ONNX Runtime and candle only the in-memory copy. A file changed on disk later is never read by that runner.

Tests:

- `pool-runner/tests/warm.rs` (real sandboxed binary): one process serves three jobs of one model, with the same
  output for the same input; it refuses a job for another model and exits; it takes no job after a failed one.
- `pool-runner/tests/onnx_xlmr.rs` `a_warm_runner_matches_a_fresh_one`: same vectors warm and fresh (ONNX Runtime).
- `pool-core/tests/warm_runner.rs`: reuse for one model; a new runner for another model and for a rotated KeySet;
  no runner kept after a failure, a pause or pre-emption; transcription never kept.

Measured with the real bge-m3 weights (2.27 GB) on the M3 Pro, AC power, Low Power Mode off, through the agent's runner
client, with jobs of the benchmark's size (`warm_runner.rs` `bge_m3_fresh_against_warm`):

| | Time per job | Tokens/s |
|---|---|---|
| Before: benchmark on 25 Nov (sha2 0.10, fresh runner per job) | about 7.5 s | 11.0 |
| sha2 0.11, fresh runner per job | 4.04 s | 17.8 |
| sha2 0.11, warm runner | 0.14 s | 524 |

Other findings from the same round:

- ONNX Runtime's default thread count is already the fastest on this chip (5 performance + 6 efficiency cores):
  761 tokens/s with the default, 755 with 5 threads, 622 with 4, 647 with 6, 743 with 11. No thread setting was added.
- The runner's 90 % CPU cap applies only on Windows (Job Object); it is not a factor on macOS.
- Apple GPU and Neural Engine (CoreML provider or Metal) are not used. That needs new sandbox rules and T-099 limits GPU
  work, so it is a separate decision for the coordinator and vault.

Still open for vault: the questions above, and that benchmark rates for large models will rise about 45 times (11 to 524 tokens/s for bge-m3 here)
once this is released, so they will not compare with older benchmarks (see T-232 for how the server credits them).
