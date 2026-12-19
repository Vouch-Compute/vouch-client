# Packaged-app end-to-end suite

The unit and integration tests start every case from a fresh temporary folder, in a dev build, in one process. The bugs
of December 2026 were between versions and components: state left on disk by an older uninstaller, real answers from the
account server, real installer runs (T-330, T-336). This suite tests the installed app the way a contributor's computer
sees it.

## What runs

- **The e2e test build** of the app: `POOL_E2E=1` makes `pool-app/scripts/sidecars.mjs` build the agent and the job
  runner with `--no-default-features --features ...,e2e`, bundled with `tauri.release.conf.json` plus
  `e2e/tauri.e2e.conf.json` (no updater artifacts). It is the release build (release bundle id and data folders, no
  dev trust, release rules for sessions and enrollment) except:
  - the endpoints come from `POOL_E2E_VAULT_URL`, `POOL_E2E_ENGINE_WS_URL` and `POOL_E2E_WEB_URL`, and only loopback
    addresses are taken (anything else becomes a closed local port), so it can never reach a real server;
  - it trusts only the KeySet roots in `POOL_E2E_TRUST_ROOTS` (the mock's throwaway roots), never the production root;
  - plain `http`/`ws` to those loopback servers and short signed benchmarks are allowed.
  The pool-proto guard refuses to compile it with `POOL_RELEASE=1`, the `release` feature or `dev-trust`
  (`ci/release-guard.sh` checks this), and `ci/release-marker-check.sh` refuses its binaries (`VOUCH-E2E-BUILD`,
  `channel=e2e-test`, `POOL_E2E_TRUST_ROOTS`). The app shell is a non-release build (dev update channel on a closed
  local port).
- **The mock servers** (`e2e/mock`, `pool-e2e-mock`): the account server and the job server, speaking the contracts of
  `docs/interfaces` (vault API 3.11.0, node protocol 1.2.0) like the integration-test mocks. A control listener lets the
  suite set the scenario (sign-in approved or refused, refresh refused, a device removed on the web, the account server
  down, an enrollment refusal, a benchmark length).
- **The suite** (`run.mjs`, `lifecycle.mjs`): installs with the real installer (Windows NSIS, Linux .deb with apt),
  starts the app through tauri-driver (Edge WebDriver with WebView2, WebKitWebDriver with WebKitGTK), and checks what the
  window shows, in English and Arabic, and what is on disk, in the registry, in login items and in the process list.

The steps, in order (each builds on the one before):

| Step | Checks |
|---|---|
| fresh-install | installed version, program files, nothing started, no login item |
| first-run | welcome screen (en, ar, right to left, 390 px), agent running from the per-user data folder, nothing sent before sign-in |
| sign-in-and-register-with-replace-choice | device-code sign-in, consent, the "used this computer before?" choice offers the earlier computer and never an owner node (`replaceable: false` or `owner_node: true`), registered, session up |
| benchmark-on-cpu | the signed benchmark runs for its full length on the CPU and verifies; the window shows it finished |
| pause-and-resume | the window's pause and resume, saved on disk |
| account-server-offline | offline status, identity kept, no session without the server's keys; reconnects when the server is back |
| reinstall-over-leftovers-device-active | the 0.2.1 uninstaller's leftovers: the reinstall reconnects the same device, no new registration |
| reinstall-over-leftovers-device-removed | T-336: the server says the leftover device was removed: signed out with the note (en, ar), identity forgotten, models kept, no AuthFailed loop |
| sign-in-again-blocked-then-registered | a refused registration (hardware in use) shows the blocked screen (en, ar); trying again registers |
| reinstall-saved-refusal-registers-on-its-own | T-338, the owner's reinstall: an older build's saved refused replacement (signed in, no device, `enroll_stop = replace_not_confirmed`, setup done), an owner node and the uninstalled device revoked, replacements refused with 409 conflict: the start registers this computer as a new device with no question, refusal or click; the refusal is cleared on disk |
| refused-replacement-registers-this-computer | T-338: the chosen earlier computer is refused by the server (409 conflict): registered as a new device at once, no blocked screen, nothing saved |
| expired-sign-in | the device keeps working, the refused sign-in is dropped once, not retried in a loop |
| uninstall-confirm-screen | Settings > Uninstall asks first (en, ar); cancel keeps the app |
| uninstall-delete | program, data, registry, login item and processes gone; Windows: the device removed from the account |
| reinstall-clean | starts at the welcome screen |
| uninstall-keep | Windows: the uninstaller window with "Keep downloaded AI models and settings" ticked: models and settings kept, identity and key gone, device removed; Linux: `apt remove` keeps user data |
| reinstall-after-keep | signed out (Windows) or reconnected (Linux), models still there |
| upgrade-from-previous-release | the 0.2.1 installer (published SHA-256), never started, then this build over it |

## Safety

The suite installs and removes the real release-id app and deletes its data folder and device key. It refuses to run
unless the machine is a CI runner (`GITHUB_ACTIONS`) or declared disposable (`VOUCH_E2E_DISPOSABLE=1`, e.g. the
container below), **and** no Vouch Compute install or data exists there before it starts. Never run it on a computer
with a real install. It uses no GPU, no real account and no production server; the previous release is installed for
the upgrade step but never started.

## Running

CI: `.github/workflows/client-e2e.yml` (Windows and Linux on pull requests; macOS build on the `e2e-macos` label) and
as the gate of every test build (`client-test-build.yml`).

Locally, Linux in a throwaway container (safe on a computer with Vouch Compute installed):

```bash
docker run --rm -v "<repo>:/src:ro" -v "<out>:/out" -v pool-cargo-registry:/usr/local/cargo/registry \
  -v pool-e2e-target:/work/target rust:1.98.1-bookworm bash /src/client/e2e/ci/linux-container.sh
```

Results: `<out>/summary.md`, `results.json`, screenshots of every checked screen, the mock's log and final state.
A failed step adds its screenshot, the page source (`<step>-failed-source.html`), the window's view
(`<step>-failed-view.json`) and the process list.

Waiting rules: every click waits (bounded) for its element to exist, be enabled and be laid out, and retries once the
1.5 s redraw replaced it. After anything that loads the page again (a start, a restart, a language switch) the suite
waits for `<html data-ready="1">`, which the app sets once its first full render with the agent's state is on screen.
