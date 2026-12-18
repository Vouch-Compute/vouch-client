#!/usr/bin/env bash
# Release hygiene: a release-signing build with `dev-trust` must not compile.
#   client/ci/release-guard.sh        (run from anywhere; uses the client workspace)
# 1. POOL_RELEASE=1 with the default (dev-trust) features   -> must FAIL with the release guard's compile_error!
# 2. the `release` feature together with dev-trust          -> must FAIL the same way
# 3. POOL_RELEASE=1 with the release feature set             -> must compile
# 4. the e2e test build (T-337) with POOL_RELEASE=1, with the release feature, or with dev-trust -> must FAIL with the
#    e2e guard's compile_error!; on its own (the packaged-app E2E suite's agent)  -> must compile
set -uo pipefail
cd "$(dirname "$0")/.."
log="$(mktemp)"
trap 'rm -f "$log"' EXIT
fail() { echo "release guard: $*"; exit 1; }

echo "== 1. POOL_RELEASE=1 cargo check -p pool-core (default features include dev-trust): must fail"
if POOL_RELEASE=1 cargo check -p pool-core >"$log" 2>&1; then fail "a release-signing build with dev-trust compiled"; fi
grep -q "dev-trust is enabled in a release-signing build" "$log" || { tail -n 30 "$log"; fail "failed, but not on the release guard"; }

echo "== 2. cargo check -p pool-proto --features dev-trust,release: must fail"
if cargo check -p pool-proto --features dev-trust,release >"$log" 2>&1; then fail "the release feature with dev-trust compiled"; fi
grep -q "dev-trust is enabled in a release-signing build" "$log" || { tail -n 30 "$log"; fail "failed, but not on the release guard"; }

echo "== 3. POOL_RELEASE=1 release feature set: must compile"
POOL_RELEASE=1 cargo check -p pool-core --no-default-features --features nvml,release >"$log" 2>&1 || { tail -n 30 "$log"; fail "the release build does not compile"; }
POOL_RELEASE=1 cargo check -p pool-runner --no-default-features --features candle >"$log" 2>&1 || { tail -n 30 "$log"; fail "the release runner does not compile"; }

echo "== 4. the e2e test build is never a release or dev-trust build"
e2e_guard="the e2e test build (feature \`e2e\`) cannot be a release-signing"
if POOL_RELEASE=1 cargo check -p pool-core --no-default-features --features nvml,e2e >"$log" 2>&1; then fail "POOL_RELEASE=1 compiled the e2e test build"; fi
grep -q -F "$e2e_guard" "$log" || { tail -n 30 "$log"; fail "POOL_RELEASE=1 + e2e failed, but not on the e2e guard"; }
if cargo check -p pool-proto --features e2e,release >"$log" 2>&1; then fail "the release feature compiled with e2e"; fi
grep -q -F "$e2e_guard" "$log" || { tail -n 30 "$log"; fail "release + e2e failed, but not on the e2e guard"; }
if cargo check -p pool-proto --features e2e,dev-trust >"$log" 2>&1; then fail "dev-trust compiled with e2e"; fi
grep -q -F "$e2e_guard" "$log" || { tail -n 30 "$log"; fail "dev-trust + e2e failed, but not on the e2e guard"; }
cargo check -p pool-core --no-default-features --features nvml,e2e >"$log" 2>&1 || { tail -n 30 "$log"; fail "the e2e test build does not compile"; }
echo "release guard: ok"
