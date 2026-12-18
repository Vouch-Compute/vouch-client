// Builds pool-core and pool-runner and places them where Tauri's `externalBin` expects them:
// src-tauri/binaries/<name>-<target-triple>[.exe]. Run by `tauri build` (beforeBuildCommand, --release)
// and `tauri dev` (beforeDevCommand). Release builds drop dev trust:
//   POOL_RELEASE=1 (the release-signing configuration; also POOL_RELEASE_FEATURES=prod)
//     ->  --no-default-features (+ candle / nvml) --features release
// With POOL_RELEASE=1 a dev-trust build fails to compile (pool-proto release guard).
//   POOL_E2E=1 (the end-to-end test build of the packaged app, T-337, client/e2e)
//     ->  --no-default-features (+ candle / nvml) --features e2e: release rules, but loopback endpoints and the local
//         mock's KeySet roots. Never with POOL_RELEASE=1 (refused here and by the pool-proto e2e guard); the release
//         marker check refuses its binaries.
import { execFileSync } from "node:child_process";
import { copyFileSync, mkdirSync, existsSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { table, targetKey } from "./runtime-packs.mjs";

const release = process.argv.includes("--release");
const here = dirname(fileURLToPath(import.meta.url));
const clientDir = join(here, "..", "..");
const binDir = join(here, "..", "src-tauri", "binaries");

const triple =
  process.env.TAURI_ENV_TARGET_TRIPLE ||
  execFileSync("rustc", ["-vV"], { encoding: "utf8" }).match(/host: (\S+)/)[1];
const exe = triple.includes("windows") ? ".exe" : "";
const targetDir =
  process.env.CARGO_TARGET_DIR ||
  JSON.parse(execFileSync("cargo", ["metadata", "--format-version", "1", "--no-deps"], { cwd: clientDir, encoding: "utf8" }))
    .target_directory;

const e2e = process.env.POOL_E2E === "1";
const prod = process.env.POOL_RELEASE_FEATURES === "prod" || process.env.POOL_RELEASE === "1";
if (e2e && prod) throw new Error("POOL_E2E=1 is a test build and never a release (POOL_RELEASE=1)");
if (prod) process.env.POOL_RELEASE = "1";
// Runners include the ONNX Runtime backend on every target with a pinned runtime pack (crates/pool-runner/packs.json:
// Windows x64 with DirectML, macOS arm64 and Linux x64 CPU-only). scripts/runtime-packs.mjs fetches the pack and checks
// every file against its pin; tauri.<os>.conf.json bundles it as resources.
const packs = table.packs.filter((p) => p.target === targetKey(triple));
const onnx = packs.some((p) => p.runtime === "onnxruntime");
const runnerFeats = prod
  ? ["--no-default-features", "--features", onnx ? "candle,onnx" : "candle"]
  : e2e ? ["--no-default-features", "--features", onnx ? "candle,onnx,e2e" : "candle,e2e"]
  : onnx ? ["--features", "onnx"] : [];
const builds = [
  ["pool-core", prod ? ["--no-default-features", "--features", "nvml,release"] : e2e ? ["--no-default-features", "--features", "nvml,e2e"] : []],
  ["pool-runner", runnerFeats],
];
if (packs.length) execFileSync(process.execPath, [join(here, "runtime-packs.mjs"), "--target", targetKey(triple)], { stdio: "inherit" });
for (const [pkg, feats] of builds) {
  const args = ["build", "-p", pkg, "--bin", pkg, ...(release ? ["--release"] : []), ...feats];
  if (process.env.TAURI_ENV_TARGET_TRIPLE) args.push("--target", triple);
  console.log(`[sidecars] cargo ${args.join(" ")}`);
  execFileSync("cargo", args, { cwd: clientDir, stdio: "inherit" });
}
mkdirSync(binDir, { recursive: true });
const profile = release ? "release" : "debug";
for (const [pkg] of builds) {
  // exactly where the build above put it: with --target under <target>/<triple>/, without it under <target>/. Never
  // fall back to the other one, which can hold a stale binary from an earlier build (a dev-trust one, say).
  const src = process.env.TAURI_ENV_TARGET_TRIPLE
    ? join(targetDir, triple, profile, pkg + exe)
    : join(targetDir, profile, pkg + exe);
  if (!existsSync(src)) throw new Error(`built ${pkg} not found at ${src}`);
  const dst = join(binDir, `${pkg}-${triple}${exe}`);
  copyFileSync(src, dst);
  console.log(`[sidecars] ${src} -> ${dst}`);
}
