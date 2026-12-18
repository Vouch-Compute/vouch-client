#!/bin/sh
# `pool-core uninstall-app` on Linux (the app's "Uninstall Vouch Compute" for an AppImage; T-330), end to end, as a
# throwaway user so that no other agent of this machine is touched. Needs root and a built pool-core:
#   sudo sh client/pool-app/tests/linux-uninstall-helper.test.sh client/target/debug/pool-core
# The user gets data in every place the app uses, a login item, a stand-in AppImage, a stand-in app process and a
# running stand-in agent and job runner (copies of `sleep` named pool-core and pool-runner). After the helper: all
# processes stopped, every path gone, the AppImage deleted, the helper's own temporary copy deleted, a log written.
set -u
core=$(realpath "${1:?path to pool-core}")
fails=0
fail() { echo "FAIL $*"; fails=$((fails + 1)); }
[ "$(id -u)" = 0 ] || { echo "linux helper: needs root (sudo)"; exit 1; }
user=vouchhelpertest
if id $user >/dev/null 2>&1; then echo "linux helper: user $user exists (an earlier run?); remove it first"; exit 1; fi
useradd -m $user || exit 1
home=/home/$user
finish() {
  pkill -KILL -u $user 2>/dev/null
  userdel -r $user >/dev/null 2>&1
  exit "$1"
}
as_user() { setpriv --reuid=$user --regid=$user --clear-groups env -i HOME=$home PATH=/usr/bin:/bin "$@"; }

id=com.vouchcompute.app.dev # the dev build's bundle id (debug pool-core)
for d in .local/share .config .cache; do mkdir -p "$home/$d/$id/models/bge-m3"; done
echo '{"device_id":"7d0c3c9e-1b2a-4f5e-9c8d-0a1b2c3d4e5f","software_key":true}' >"$home/.local/share/$id/state.json"
echo "sealed" >"$home/.local/share/$id/device-key.sealed"
# nothing listens on port 9: the removal from the account fails fast, the rest goes on
echo '{"vault_url":"http://127.0.0.1:9","dev":true}' >"$home/.local/share/$id/config.json"
mkdir -p "$home/.config/autostart" "$home/Apps" "$home/bin"
printf '[Desktop Entry]\nExec=%s/Apps/Vouch_Compute.AppImage --background\n' "$home" >"$home/.config/autostart/Vouch Compute.desktop"
echo "elf" >"$home/Apps/Vouch_Compute.AppImage"
cp "$(command -v sleep)" "$home/bin/pool-core"
cp "$(command -v sleep)" "$home/bin/pool-runner"
# the helper as the AppImage app starts it: a copy in a private folder, told where the agent runs (--agent-dir)
priv="$home/tmp/vouch-compute-uninstall-test"
mkdir -p "$priv" && cp "$core" "$priv/pool-core" && chmod 700 "$home/tmp" "$priv"
# a same-named agent elsewhere (a developer's checkout, say) is not ours: it must keep running (vault N1)
mkdir -p "$home/other" && cp "$(command -v sleep)" "$home/other/pool-core"
chown -R $user:$user "$home"

as_user "$home/bin/pool-core" 600 &
as_user "$home/bin/pool-runner" 600 &
as_user "$home/other/pool-core" 601 &
as_user sleep 2 &
app=$!
sleep 0.5
[ "$(pgrep -u $user -c -x 'pool-core|pool-runner')" = 3 ] || fail "the stand-in agent, runner and decoy did not start"

log=$(as_user sh -c 'echo ${TMPDIR:-/tmp}')/vouch-compute-uninstall.log
rm -f "$log"
t0=$(date +%s)
as_user "$priv/pool-core" uninstall-app --app-pid "$app" --agent-dir "$home/bin" --remove-app "$home/Apps/Vouch_Compute.AppImage" --self-delete
took=$(($(date +%s) - t0))
[ $took -le 20 ] || fail "the helper took ${took}s"
pgrep -u $user -f "^$home/bin/pool-(core|runner)" >/dev/null && fail "the agent or the runner is still running"
pgrep -u $user -f "^$home/other/pool-core 601" >/dev/null || fail "the helper stopped a same-named program that is not ours"
pkill -KILL -u $user -f "^$home/other/pool-core" 2>/dev/null
for p in ".local/share/$id" ".config/$id" ".cache/$id" ".config/autostart/Vouch Compute.desktop" "Apps/Vouch_Compute.AppImage" "tmp/vouch-compute-uninstall-test"; do
  [ -e "$home/$p" ] && fail "left ~/$p"
done
[ "$(stat -c %a "$log" 2>/dev/null)" = 600 ] || fail "log: not a private (0600) file"
grep -q "removed 1 device key" "$log" || fail "log: key removal ($(cat "$log" 2>/dev/null))"
grep -Eq "not registered|remove it on the website" "$log" || fail "log: the account step is reported"
grep -q "^done" "$log" || fail "log: not finished"
grep -qi "token\|sealed" "$log" && fail "log holds a token or key material"
rm -f "$log"

# a path that is not an AppImage is never deleted as "the app"
mkdir -p "$home/keep"
echo x >"$home/keep/notes.txt"
chown -R $user:$user "$home/keep"
cp "$core" "$home/bin/helper-copy2" && chown $user "$home/bin/helper-copy2"
as_user "$home/bin/helper-copy2" uninstall-app --remove-app "$home/keep"
[ -f "$home/keep/notes.txt" ] || fail "the helper deleted a folder that is not an app"
rm -f "$log"

[ $fails = 0 ] && echo "linux helper: ok" || echo "$fails failures"
[ $fails = 0 ] && finish 0 || finish 1
