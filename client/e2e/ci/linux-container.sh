#!/usr/bin/env bash
# The packaged-app end-to-end suite (T-337) inside a throwaway Debian container: a disposable machine, so it can be run
# from a developer PC without touching that PC's own Vouch Compute install. Builds the e2e test .deb, the mock servers
# and tauri-driver, then runs client/e2e/run.mjs as an ordinary user (apt through sudo) on a virtual display.
#
#   docker run --rm -v <repo>:/src:ro -v <out>:/out -v pool-cargo-registry:/usr/local/cargo/registry \
#     -v pool-e2e-target:/work/target rust:1.98.1-bookworm bash /src/client/e2e/ci/linux-container.sh
#
# Results in /out (results.json, summary.md, screenshots, logs). Exit 1 when a step failed.
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
  libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libgtk-3-dev libssl-dev patchelf cmake clang \
  libclang-dev build-essential pkg-config curl file xdg-utils ca-certificates nodejs npm \
  webkit2gtk-driver xvfb xauth dbus-x11 sudo at-spi2-core >/dev/null

mkdir -p /work /out
tar -C /src -cf - --exclude=client/pool-app/node_modules --exclude=client/pool-app/src-tauri/binaries \
  --exclude=client/dist-linux --exclude=client/dev-keys client proto | tar -C /work -xf -
cd /work/client
export CARGO_TARGET_DIR=/work/target RUSTUP_TOOLCHAIN=1.98.1

echo "== the e2e test build (POOL_E2E=1: release rules, loopback endpoints, the mock's roots)"
(cd pool-app && npm ci --no-audit --no-fund >/dev/null)
(cd pool-app && POOL_E2E=1 APPIMAGE_EXTRACT_AND_RUN=1 NO_STRIP=true npx tauri build \
  --config src-tauri/tauri.release.conf.json --config ../e2e/tauri.e2e.conf.json --bundles deb 2>&1 | tail -n 8)
deb=$(ls "$CARGO_TARGET_DIR"/release/bundle/deb/*.deb | head -n1)
echo "== the release marker check must refuse it"
if bash ci/release-marker-check.sh "$deb"; then echo "the release marker check passed an e2e test build"; exit 1; fi

echo "== mock servers and tauri-driver"
cargo build -q -p pool-e2e-mock
cargo install -q --locked tauri-driver --version 2.2.0 --root /work/tools
prev=/work/prev/VouchCompute-0.2.1-linux-amd64.deb
mkdir -p /work/prev
curl -sSfL -o "$prev" https://downloads.vouchcompute.com/desktop/0.2.1/VouchCompute-0.2.1-linux-amd64.deb
echo "cd785c9a559fb9a5026c319256ae3941af65d4204807a801c34f6637df8d97c5  $prev" | sha256sum -c -

echo "== run as an ordinary user"
id tester >/dev/null 2>&1 || useradd -m -u 1000 -s /bin/bash tester
echo "tester ALL=(root) NOPASSWD: /usr/bin/apt-get" > /etc/sudoers.d/tester
chmod 0440 /etc/sudoers.d/tester
cp "$deb" /work/current.deb
chmod -R a+rX /work/client/e2e /work/current.deb /work/prev "$CARGO_TARGET_DIR/debug/pool-e2e-mock" /work/tools
chown tester /out
[ "${E2E_SETUP_ONLY:-}" = 1 ] && exit 0
set +e
runuser -u tester -- env VOUCH_E2E_DISPOSABLE=1 HOME=/home/tester \
  xvfb-run -a -s "-screen 0 1280x900x24" dbus-run-session -- \
  node /work/client/e2e/run.mjs --installer /work/current.deb --previous "$prev" \
    --mock "$CARGO_TARGET_DIR/debug/pool-e2e-mock" --tauri-driver /work/tools/bin/tauri-driver \
    --native-driver /usr/bin/WebKitWebDriver --out /out
rc=$?
set -e
exit $rc
