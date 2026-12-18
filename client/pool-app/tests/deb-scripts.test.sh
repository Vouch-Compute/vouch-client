#!/bin/sh
# The .deb maintainer scripts (packaging/linux/deb/prerm, postrm; T-330) on a real dpkg, with a stand-in package:
# /usr/bin/VouchCompute, pool-core and pool-runner are copies of `sleep`. Needs root and dpkg (Ubuntu, Debian; a CI
# runner with sudo, or WSL):  sudo sh client/pool-app/tests/deb-scripts.test.sh
# Refuses to run where a real vouch-compute package or its programs are installed. Leaves nothing behind.
set -u
here=$(cd "$(dirname "$0")/.." && pwd)
fails=0
fail() { echo "FAIL $*"; fails=$((fails + 1)); }

[ "$(id -u)" = 0 ] || { echo "deb scripts: needs root (sudo)"; exit 1; }
command -v dpkg-deb >/dev/null || { echo "deb scripts: skipped (no dpkg)"; exit 0; }
if dpkg -s vouch-compute >/dev/null 2>&1 || [ -e /usr/bin/pool-core ] || [ -e /usr/bin/VouchCompute ]; then
  echo "deb scripts: a real Vouch Compute is installed here; not touching it"
  exit 1
fi

# the maintainer scripts ship in the release .deb: no dev bundle id or dev update channel in them (client-release.yml)
if grep -l -F -e 'com.vouchcompute.app.dev' -e 'updates/vouchcompute-dev' "$here/packaging/linux/deb/prerm" "$here/packaging/linux/deb/postrm"; then
  echo "FAIL the .deb maintainer scripts name the dev bundle id or update channel"; exit 1
fi

work=$(mktemp -d)
user=vouchdebtest
home=/home/$user
cleanup() {
  pkill -KILL -f "$work/appimage/pool-core" 2>/dev/null
  dpkg -P vouch-compute >/dev/null 2>&1
  pkill -KILL -u $user 2>/dev/null
  userdel -r $user >/dev/null 2>&1
  rm -rf "$work"
}
finish() { cleanup; exit "$1"; }
trap 'finish 1' INT TERM
if id $user >/dev/null 2>&1; then echo "deb scripts: user $user exists (an earlier run?); remove it first"; rm -rf "$work"; exit 1; fi
useradd -m $user || finish 1

build() {
  pkg=$work/pkg
  rm -rf "$pkg"
  mkdir -p "$pkg/DEBIAN" "$pkg/usr/bin"
  for b in VouchCompute pool-core pool-runner; do cp "$(command -v sleep)" "$pkg/usr/bin/$b"; done
  printf 'Package: vouch-compute\nVersion: %s\nArchitecture: all\nMaintainer: test\nDescription: stand-in\n' "$1" >"$pkg/DEBIAN/control"
  install -m 755 "$here/packaging/linux/deb/prerm" "$pkg/DEBIAN/prerm"
  install -m 755 "$here/packaging/linux/deb/postrm" "$pkg/DEBIAN/postrm"
  dpkg-deb --root-owner-group -b "$pkg" "$work/vouch-$1.deb" >/dev/null || finish 1
}
start() { # the app, the agent and a runner of the test user, plus an AppImage copy of the agent that must survive
  for b in VouchCompute pool-core pool-runner; do
    setpriv --reuid=$user --regid=$user --clear-groups "/usr/bin/$b" 600 >/dev/null 2>&1 &
  done
  mkdir -p "$work/appimage" && cp "$(command -v sleep)" "$work/appimage/pool-core"
  "$work/appimage/pool-core" 600 &
  sleep 0.5
}
running() { pgrep -f "^/usr/bin/(VouchCompute|pool-core|pool-runner) 600" | wc -l; }
data() {
  for d in .local/share .config .cache; do mkdir -p "$home/$d/com.vouchcompute.app/models"; done
  mkdir -p "$home/.config/autostart" /root/.config/autostart
  printf '[Desktop Entry]\nType=Application\nName=Vouch Compute\nExec=/usr/bin/VouchCompute --background\n' >"$home/.config/autostart/Vouch Compute.desktop"
  # the user's files belong to the user (postrm works on them as the user)
  chown -R $user:$user "$home"
  # an AppImage's entry has the same name but starts another file: it stays
  [ -e "/root/.config/autostart/Vouch Compute.desktop" ] && fail "root already has a Vouch Compute autostart entry"
  printf '[Desktop Entry]\nType=Application\nName=Vouch Compute\nExec="/opt/Vouch Compute.AppImage" --background\n' >"/root/.config/autostart/Vouch Compute.desktop"
}

# 1. upgrade (install over a running copy): nothing is stopped, nothing is deleted
build 1.0
dpkg -i "$work/vouch-1.0.deb" >/dev/null || fail "install"
data
start
[ "$(running)" = 3 ] || fail "the stand-in processes did not start ($(running))"
build 1.1
dpkg -i "$work/vouch-1.1.deb" >/dev/null || fail "upgrade"
[ "$(running)" = 3 ] || fail "an upgrade stopped the app or the agent"
[ -f "$home/.config/autostart/Vouch Compute.desktop" ] || fail "an upgrade deleted the login item"

# 2. remove: every process of the package stops, the AppImage copy runs on, the login item goes, the data stays
dpkg -r vouch-compute >/dev/null || fail "remove"
sleep 0.3
[ "$(running)" = 0 ] || fail "remove left $(running) process(es) of the package running"
pgrep -f "$work/appimage/pool-core" >/dev/null || fail "remove stopped an AppImage's agent"
[ -e "$home/.config/autostart/Vouch Compute.desktop" ] && fail "remove left the user's login item"
[ -e "/root/.config/autostart/Vouch Compute.desktop" ] || fail "remove deleted an AppImage's login item"
[ -d "$home/.local/share/com.vouchcompute.app/models" ] || fail "remove deleted the user's data (only purge does)"

# 3. purge: the data of every user goes. The user has pointed ~/.cache at a root-owned folder that also holds a
#    com.vouchcompute.app folder: postrm works as the home's owner (vault R5), so that folder stays.
victim=$work/victim
mkdir -p "$victim/com.vouchcompute.app" && echo keep >"$victim/com.vouchcompute.app/canary"
chmod 755 "$work" "$victim"
rm -rf "$home/.cache" && ln -s "$victim" "$home/.cache" && chown -h $user:$user "$home/.cache"
dpkg -P vouch-compute >/dev/null || fail "purge"
for d in .local/share .config; do [ -e "$home/$d/com.vouchcompute.app" ] && fail "purge left ~/$d/com.vouchcompute.app"; done
[ "$(cat "$victim/com.vouchcompute.app/canary" 2>/dev/null)" = keep ] || fail "purge followed the user's ~/.cache symlink and deleted a root-owned folder"
rm -f "/root/.config/autostart/Vouch Compute.desktop"

rmdir /root/.config/autostart 2>/dev/null
[ $fails = 0 ] && echo "deb scripts: ok" || echo "$fails failures"
[ $fails = 0 ] && finish 0 || finish 1
