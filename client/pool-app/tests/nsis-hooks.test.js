// Windows installer hooks (src-tauri/windows/hooks.nsh, T-257, T-330). Run: node pool-app/tests/nsis-hooks.test.js
//
// Everywhere: static checks of the hooks (no build-time $%VAR% values, the stop order, the wait, the leftover handling
// after an uninstall) and of the generated message block (current with src-tauri/locales, fits NSIS's string size).
// On Windows with makensis (Tauri's copy in %LOCALAPPDATA%\tauri\NSIS, or MAKENSIS / PATH): the hooks are compiled into
// a small stand-in for Tauri's installer and run against stand-in helpers (copies of Windows' waitfor.exe named
// pool-core.exe and pool-runner.exe in a temporary install folder, or a small recorder that writes down how the hooks
// called pool-core.exe). The harness has its own product name and bundle id, so the data folders, the Run value and
// the StartupApproved value it works on are its own, never those of an installed Vouch Compute. Nothing is installed;
// every process it starts is stopped and every folder and value it creates is removed at the end.
const { spawn, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { pathToFileURL } = require("node:url");

const app = path.resolve(__dirname, "..");
const hooksPath = path.join(app, "src-tauri", "windows", "hooks.nsh");
const raw = fs.readFileSync(hooksPath, "utf8");
const winConf = JSON.parse(fs.readFileSync(path.join(app, "src-tauri", "tauri.windows.conf.json"), "utf8"));

let bad = 0;
const fail = (m) => { bad++; console.log("FAIL", m); };
const ok = (c, m) => { if (!c) fail(m); };

// ---- static checks
ok(raw.charCodeAt(0) === 0xfeff, "hooks.nsh must start with a UTF-8 byte order mark (makensis reads it in the system code page otherwise)");
const code = raw.replace(/^﻿/, "").split("\n").map((l) => l.replace(/^\s*;.*$/, "").replace(/\s;\s.*$/, "")).join("\n");
ok(!/\$%[A-Za-z_]/.test(code), "hooks.nsh uses $%VAR%: NSIS expands it on the build machine, not on the user's computer (T-257)");
// taskkill with a USERNAME filter, or /T with any filter, takes over a minute per call when the installer runs it
ok(!/taskkill[^\n]*USERNAME/i.test(code), "taskkill must not filter on USERNAME (slow, and 0.2.0 baked the build machine's user into it)");
ok(!/taskkill[^\n]*\/T\b[^\n]*\/FI|taskkill[^\n]*\/FI[^\n]*\/T\b/i.test(code), "taskkill must not combine /T with /FI (over a minute per call)");
ok(/ProcessIdToSessionId/.test(code), "the taskkill fallback must be limited to this logon session, read at run time");
const macro = (name) => {
  const m = code.match(new RegExp(`!macro ${name}\\b[^\\n]*\\n([\\s\\S]*?)\\n!macroend`));
  if (!m) fail(`no macro ${name}`);
  return m ? m[1] : "";
};
const order = (text, label, ...parts) => {
  let at = -1;
  for (const p of parts) {
    const i = text.indexOf(p, at + 1);
    ok(i > at, `${label}: "${p}" missing or out of order`);
    at = Math.max(at, i);
  }
};
order(macro("VOUCH_STOP_ALL"), "stop order", "CheckIfAppIsRunning", "VOUCH_STOP_HELPERS");
const stop = macro("VOUCH_STOP_HELPERS");
order(stop, "helpers", "${Do}", "VOUCH_COUNT_IN_USE", "${ExitDo}", "RestartManager_Shutdown", "taskkill /F /IM pool-core.exe",
  "taskkill /F /IM pool-runner.exe", "Sleep", "${Loop}");
ok(/VOUCH_STOP_TRIES/.test(stop), "the wait must have a limit");
const inUse = macro("VOUCH_COUNT_IN_USE");
for (const f of ["${MAINBINARYNAME}.exe", "pool-core.exe", "pool-runner.exe"]) ok(inUse.includes(`$INSTDIR\\${f}`), `the in-use check misses ${f}`);
for (const r of Object.keys(winConf.bundle.resources)) {
  if (/onnxruntime|DirectML/.test(r)) ok(inUse.includes(`$INSTDIR\\${r.replace(/\//g, "\\")}`), `the in-use check misses ${r}`);
}
order(macro("NSIS_HOOK_PREINSTALL"), "preinstall", "VOUCH_STOP_ALL", "${DoWhile} $R5 > 0", "VOUCH_TEXT_stillRunning", "Abort");
const pre = macro("NSIS_HOOK_PREUNINSTALL");
order(pre, "preuninstall", "VOUCH_STOP_ALL", "$UpdateMode <> 1", "uninstall-cleanup", "VOUCH_STOP_HELPERS");
// T-330: a real uninstall deletes everything unless "keep" is ticked; the reinstall's uninstall step keeps by default
order(pre, "preuninstall modes", "$EXEDIR == $INSTDIR", "uninstall-cleanup --delete-data", "uninstall-cleanup'", "${ElseIf} $DeleteAppDataCheckboxState = 1",
  "uninstall-cleanup --keep-data", "StrCpy $DeleteAppDataCheckboxState 0", "${Else}", "uninstall-cleanup --delete-data", "StrCpy $DeleteAppDataCheckboxState 1");
const post = macro("NSIS_HOOK_POSTUNINSTALL");
order(post, "postuninstall", "$UpdateMode = 1", "SetErrorLevel 2", "${Else}", "CurrentVersion\\Run\" \"${PRODUCTNAME}\"",
  "StartupApproved\\Run\" \"${PRODUCTNAME}\"", "Delete /REBOOTOK \"$INSTDIR\\pool-core.exe\"", "RMDir /REBOOTOK \"$INSTDIR\"",
  "$DeleteAppDataCheckboxState = 1", "VOUCH_REMOVE_LEFTOVER \"$LOCALAPPDATA\\${BUNDLEID}\"", "VOUCH_REMOVE_LEFTOVER \"$APPDATA\\${BUNDLEID}\"",
  "VOUCH_TEXT_leftoverDeleteByHand", "VOUCH_TEXT_leftoverAfterRestart", "VOUCH_MESSAGE", "SetErrorLevel 2");
ok(!/RMDir \/r[^\n]*"\$INSTDIR"/.test(code), "never delete the install folder recursively: the user may have picked a folder with other files");
// the data checkbox: its label comes from the hooks, through the custom English language file
ok(/!define MUI_CUSTOMFUNCTION_UNGUIINIT un\.VouchGuiInit/.test(code) && /Function un\.VouchGuiInit[\s\S]*VOUCH_TEXT_deleteData \$VouchDataLabel[\s\S]*VOUCH_TEXT_keepData \$VouchDataLabel[\s\S]*FunctionEnd/.test(code),
  "un.VouchGuiInit must set the checkbox label (delete for the reinstall step, keep for a real uninstall)");
const conf = JSON.parse(fs.readFileSync(path.join(app, "src-tauri", "tauri.conf.json"), "utf8"));
const nsis = conf.bundle.windows.nsis;
ok(nsis.customLanguageFiles && nsis.customLanguageFiles.English === "windows/English.nsh", "tauri.conf.json must use windows/English.nsh for English");
ok(!nsis.languages || JSON.stringify(nsis.languages) === '["English"]', "the installer is English-only: other languages would show Tauri's own data checkbox text");
const englishPath = path.join(app, "src-tauri", "windows", "English.nsh");
const english = fs.readFileSync(englishPath, "utf8");
ok(/^LangString deleteAppData \$\{LANG_ENGLISH\} "\$VouchDataLabel"$/m.test(english), "English.nsh: deleteAppData must be $VouchDataLabel");
ok(!english.includes("{{"), "English.nsh: no unfilled {{...}} (Tauri does not render language files)");
// every language string of Tauri 2.12.5's English.nsh (a newer Tauri may add more: makensis then warns, which fails below)
const TAURI_LANGSTRINGS = ["addOrReinstall", "alreadyInstalled", "alreadyInstalledLong", "appRunning", "noPermissionToCloseApp", "appRunningOkKill",
  "chooseMaintenanceOption", "chooseHowToInstall", "createDesktop", "dontUninstall", "dontUninstallDowngrade", "failedToKillApp", "installingWebview2",
  "newerVersionInstalled", "older", "olderOrUnknownVersionInstalled", "silentDowngrades", "unableToUninstall", "uninstallApp", "uninstallBeforeInstalling",
  "unknown", "webview2AbortError", "webview2DownloadError", "webview2DownloadSuccess", "webview2Downloading", "webview2InstallError",
  "webview2InstallSuccess", "deleteAppData"];
const have = [...english.matchAll(/^LangString (\w+) /gm)].map((m) => m[1]);
ok(JSON.stringify([...have].sort()) === JSON.stringify([...TAURI_LANGSTRINGS].sort()), `English.nsh language strings differ from Tauri's: ${have.join(", ")}`);
const cliVersion = JSON.parse(fs.readFileSync(path.join(app, "package.json"), "utf8")).devDependencies["@tauri-apps/cli"];
ok(cliVersion === "2.12.5", `@tauri-apps/cli is ${cliVersion}: compare windows/English.nsh with that version's English.nsh and update this check`);

(async () => {
  // ---- generated messages
  const gen = await import(pathToFileURL(path.join(app, "scripts", "installer-strings.mjs")).href);
  ok(gen.render(raw) === raw, "the installer strings in hooks.nsh are out of date: run node pool-app/scripts/installer-strings.mjs");
  const en = JSON.parse(fs.readFileSync(path.join(app, "src-tauri", "locales", "en.json"), "utf8")).installer;
  for (const k of Object.keys(en)) ok(code.includes(`!insertmacro VOUCH_TEXT_${k} `), `installer.${k} is not used by the hooks`);
  for (const m of code.matchAll(/!insertmacro VOUCH_TEXT_(\w+) /g)) ok(m[1] in en, `the hooks use installer.${m[1]}, which is not in en.json`);
  // NSIS strings hold 1024 characters; leave room for an install path of 260
  for (const m of raw.matchAll(/StrCpy \$\{out\} "(.*)"/g)) ok(m[1].length + 520 < 1024, `installer string too long: ${m[1].slice(0, 60)}`);
  // the checkbox is one line of about 400 px: keep its labels short in every language
  const localesDir = path.join(app, "src-tauri", "locales");
  for (const f of fs.readdirSync(localesDir)) {
    const inst = JSON.parse(fs.readFileSync(path.join(localesDir, f), "utf8")).installer;
    for (const k of ["keepData", "deleteData"]) ok(inst[k] && [...inst[k]].length <= 60, `${f} installer.${k} is longer than 60 characters`);
  }

  // ---- compile and run (Windows with makensis only)
  const makensis = findMakensis();
  if (process.platform !== "win32" || !makensis) {
    console.log("nsis hooks: compile-and-run part skipped (needs Windows and makensis)");
    return done();
  }
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "vouch-nsis-"));
  const started = [];
  const cleanups = [];
  try {
    const harness = path.join(tmp, "harness.exe");
    const bundleId = `vouch-nsis-test-${process.pid}`;
    const product = `Vouch Compute NSIS Test ${process.pid}`;
    fs.writeFileSync(path.join(tmp, "harness.nsi"), harnessScript(hooksPath, englishPath, harness, path.join(tmp, "harness-uninstall.exe"), bundleId, product), "utf8");
    fs.writeFileSync(path.join(tmp, "recorder.nsi"), recorderScript(path.join(tmp, "recorder.exe")), "utf8");
    const rc = spawnSync(makensis, ["/V2", "/INPUTCHARSET", "UTF8", path.join(tmp, "recorder.nsi")], { encoding: "utf8" });
    ok(rc.status === 0, `makensis (recorder) failed:\n${rc.stdout}\n${rc.stderr}`);
    const c = spawnSync(makensis, ["/V2", "/INPUTCHARSET", "UTF8", path.join(tmp, "harness.nsi")], { encoding: "utf8" });
    ok(c.status === 0, `makensis failed:\n${c.stdout}\n${c.stderr}`);
    if (c.status !== 0) return done();
    if (/warning/i.test(c.stdout)) fail(`makensis warnings:\n${c.stdout}`);

    // the stand-in helper: a copy of Windows' waitfor.exe, which waits for a signal that never comes. (A copy of
    // node.exe would do too, but the antivirus scans an 80 MB unknown program for half a minute first.)
    const helper = fs.readFileSync(path.join(process.env.SystemRoot || "C:\\Windows", "System32", "waitfor.exe"));
    const instdir = (name) => {
      const d = path.join(tmp, name);
      fs.mkdirSync(path.join(d, "backends", "ort-directml"), { recursive: true });
      fs.writeFileSync(path.join(d, "VouchCompute.exe"), "stand-in");
      fs.writeFileSync(path.join(d, "uninstall.exe"), "stand-in");
      for (const f of ["onnxruntime.dll", "DirectML.dll", "vcruntime140.dll"]) fs.writeFileSync(path.join(d, "backends", "ort-directml", f), "stand-in");
      return d;
    };
    const run = (file) => {
      fs.writeFileSync(file, helper);
      const p = spawn(file, ["/T", "120", `vouchstandin${process.pid}x${started.length}`], { stdio: "ignore", detached: true, windowsHide: true });
      p.unref();
      started.push(p);
      return p;
    };
    const alive = (p) => { try { process.kill(p.pid, 0); return true; } catch { return false; } };
    const log = path.join(tmp, "calls.log");
    const harnessRun = (mode, dir, opts) => spawnSync((opts && opts.exe) || harness, [`/MODE=${mode}`, ...(opts && opts.keep ? ["/KEEP=1"] : [])],
      { encoding: "utf8", timeout: 60000, env: { ...process.env, VOUCH_TEST_INSTDIR: dir, VOUCH_TEST_LOG: log } });
    const calls = () => { try { return fs.readFileSync(log, "utf8"); } catch { return ""; } finally { fs.rmSync(log, { force: true }); } };
    const recorder = fs.readFileSync(path.join(tmp, "recorder.exe"));
    const local = path.join(process.env.LOCALAPPDATA, bundleId);
    const roaming = path.join(process.env.APPDATA, bundleId);
    const dataDirs = () => {
      for (const d of [local, roaming]) { fs.mkdirSync(path.join(d, "models", "bge-m3"), { recursive: true }); fs.writeFileSync(path.join(d, "state.json"), "{}"); }
    };
    const RUN = "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const APPROVED = "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run";
    const regSet = (key, type, data) => spawnSync("reg", ["add", key, "/v", product, "/t", type, "/d", data, "/f"], { encoding: "utf8" }).status === 0;
    const regHas = (key) => spawnSync("reg", ["query", key, "/v", product], { encoding: "utf8" }).status === 0;
    cleanups.push(() => { for (const d of [local, roaming]) fs.rmSync(d, { recursive: true, force: true }); for (const k of [RUN, APPROVED]) spawnSync("reg", ["delete", k, "/v", product, "/f"]); });
    const withRecorder = (d) => fs.writeFileSync(path.join(d, "pool-core.exe"), recorder);
    const settle = () => new Promise((r) => setTimeout(r, 500));

    // 1. uninstall while the agent and a job runner run: both are stopped and nothing is left
    {
      const d = instdir("uninstall");
      const core = run(path.join(d, "pool-core.exe"));
      const runner = run(path.join(d, "pool-runner.exe"));
      await settle();
      ok(alive(core) && alive(runner), "the stand-in agent or runner did not start");
      const t0 = Date.now();
      const r = harnessRun("uninstall", d);
      const ms = Date.now() - t0;
      await settle();
      ok(r.status === 0, `uninstall exit code ${r.status}, expected 0`);
      ok(ms < 10000, `stopping the helpers took ${ms} ms`);
      ok(!alive(core) && !alive(runner), "uninstall left the agent or the runner running");
      ok(!fs.existsSync(d), `uninstall left ${fs.existsSync(d) ? fs.readdirSync(d, { recursive: true }).join(", ") : ""}`);
    }
    // 2. a program the hooks do not know keeps running from the install folder: the uninstall removes what it can but
    //    must not end as a clean one
    {
      const d = instdir("locked");
      const holder = run(path.join(d, "backends", "ort-directml", "holder.exe"));
      await settle();
      ok(alive(holder), "the stand-in holding a file did not start");
      const r = harnessRun("uninstall", d);
      ok(r.status === 2, `uninstall with a file in use: exit code ${r.status}, expected 2`);
      ok(alive(holder), "the hooks stopped a program they do not own");
      ok(fs.existsSync(path.join(d, "backends", "ort-directml", "holder.exe")), "the file in use was not expected to be deletable");
      ok(!fs.existsSync(path.join(d, "pool-core.exe")) && !fs.existsSync(path.join(d, "VouchCompute.exe")), "the uninstall did not remove what it could");
    }
    // 3. update (install over an existing version): the running agent is stopped before files are replaced
    {
      const d = instdir("update");
      const core = run(path.join(d, "pool-core.exe"));
      await settle();
      ok(alive(core), "the stand-in agent did not start");
      const r = harnessRun("install", d);
      await settle();
      ok(r.status === 0, `install exit code ${r.status}, expected 0`);
      ok(!alive(core), "the install left the old agent running");
      ok(fs.readFileSync(path.join(d, "pool-core.exe"), "utf8") === "new version", "the agent was not replaced");
    }
    // 4. a real uninstall, by default: the device is removed (--delete-data), the data folders and the login item go
    {
      const d = instdir("clean");
      withRecorder(d);
      dataDirs();
      ok(regSet(RUN, "REG_SZ", `"${path.join(d, "VouchCompute.exe")}" --background`) && regSet(APPROVED, "REG_BINARY", "020000000000000000000000"), "could not create the test login item");
      const r = harnessRun("uninstall", d);
      ok(r.status === 0, `default uninstall exit code ${r.status}, expected 0`);
      ok(/uninstall-cleanup --delete-data/.test(calls()), "a real uninstall must remove the device and its keys (--delete-data)");
      ok(!fs.existsSync(local) && !fs.existsSync(roaming), "a real uninstall left the data folders");
      ok(!regHas(RUN) && !regHas(APPROVED), "a real uninstall left the login item (Run or StartupApproved value)");
      ok(!fs.existsSync(d), "a real uninstall left the install folder");
    }
    // 5. a real uninstall with "keep the models and settings" ticked: the device still goes, the data folders stay
    {
      const d = instdir("keep");
      withRecorder(d);
      dataDirs();
      const r = harnessRun("uninstall", d, { keep: true });
      ok(r.status === 0, `keep uninstall exit code ${r.status}, expected 0`);
      const c = calls();
      ok(/uninstall-cleanup --keep-data/.test(c) && !/--delete-data/.test(c), `keeping the models must still remove the device (--keep-data), got: ${c}`);
      ok(fs.existsSync(path.join(local, "models", "bge-m3")) && fs.existsSync(path.join(roaming, "state.json")), "keep: the data folders were deleted");
      ok(!fs.existsSync(d), "keep: the install folder was left");
    }
    // 6. the uninstall step of a reinstall (the uninstaller runs from the install folder): data and device stay by
    //    default; the ticked box ("Also delete the app data and the device key") deletes them
    {
      for (const tick of [false, true]) {
        const d = instdir(tick ? "reinstall-delete" : "reinstall");
        withRecorder(d);
        dataDirs();
        const exe = path.join(d, "uninstall-step.exe");
        fs.copyFileSync(harness, exe);
        const r = harnessRun("uninstall", d, { exe, keep: tick });
        const c = calls();
        ok(r.status === 0 || r.status === 2, `reinstall step exit code ${r.status}`);
        if (tick) {
          ok(/uninstall-cleanup --delete-data/.test(c), `reinstall step, box ticked: expected --delete-data, got: ${c}`);
          ok(!fs.existsSync(local), "reinstall step, box ticked: the data folder was kept");
        } else {
          ok(/uninstall-cleanup\s*$/m.test(c) && !/--(delete|keep)-data/.test(c), `reinstall step: the device must stay, got: ${c}`);
          ok(fs.existsSync(path.join(local, "models", "bge-m3")), "reinstall step: the data folder was deleted");
        }
        fs.rmSync(d, { recursive: true, force: true });
      }
    }
    // 7. a program holds a file in the data folder: the uninstall waits, then reports the folder and ends with 2
    {
      const d = instdir("data-locked");
      withRecorder(d);
      dataDirs();
      const holder = run(path.join(local, "EBWebView-standin.exe"));
      await settle();
      const t0 = Date.now();
      const r = harnessRun("uninstall", d);
      ok(r.status === 2, `uninstall with the data folder in use: exit code ${r.status}, expected 2`);
      ok(Date.now() - t0 < 20000, "the data folder retry must be bounded");
      ok(alive(holder), "the hooks stopped a program they do not own");
      ok(!fs.existsSync(path.join(local, "state.json")), "what could be deleted in the data folder was left");
      try { process.kill(holder.pid); } catch { /* stopped */ }
    }
    // 8. the checkbox label: "keep" for a real uninstall (run from elsewhere), "also delete" for the reinstall step
    {
      const d = instdir("label");
      const labels = (k) => fs.readdirSync(path.join(app, "src-tauri", "locales")).map((f) => JSON.parse(fs.readFileSync(path.join(app, "src-tauri", "locales", f), "utf8")).installer[k]);
      const u = path.join(tmp, "harness-uninstall.exe");
      const inDir = path.join(d, "uninstall.exe");
      ok(spawnSync(harness, ["/MODE=writeuninstaller"], { timeout: 30000 }).status === 0 && fs.existsSync(u), "the harness did not write its uninstaller");
      const env = { ...process.env, VOUCH_TEST_LOG: log };
      const label = (exe) => {
        spawnSync(exe, ["/S", `_?=${d}`], { timeout: 30000, env });
        try { return fs.readFileSync(log, "utf16le").replace(/^﻿/, "").trim(); } catch { return ""; } finally { fs.rmSync(log, { force: true }); }
      };
      const real = label(u);
      fs.copyFileSync(u, inDir);
      const step = label(inDir);
      ok(labels("keepData").includes(real), `real uninstall label: ${JSON.stringify(real)}`);
      ok(labels("deleteData").includes(step), `reinstall step label: ${JSON.stringify(step)}`);
    }
  } finally {
    for (const f of cleanups) { try { f(); } catch { /* best effort */ } }
    for (const p of started) { try { process.kill(p.pid); } catch { /* already stopped */ } }
    await new Promise((r) => setTimeout(r, 500));
    fs.rmSync(tmp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }
  done();
})().catch((e) => { fail(e.stack || String(e)); done(); });

function done() {
  console.log(bad ? `${bad} failures` : "nsis hooks: ok");
  process.exitCode = bad ? 1 : 0;
}

function findMakensis() {
  const c = [process.env.MAKENSIS, process.env.LOCALAPPDATA && path.join(process.env.LOCALAPPDATA, "tauri", "NSIS", "makensis.exe")].filter(Boolean);
  for (const p of c) if (fs.existsSync(p)) return p;
  const w = spawnSync(process.platform === "win32" ? "where" : "which", ["makensis"], { encoding: "utf8" });
  return w.status === 0 ? w.stdout.split(/\r?\n/)[0].trim() : null;
}

// A stand-in for the parts of Tauri's installer.nsi around the hooks: the same variables and defines, the hooks at
// the same place in the install and uninstall sections, and Tauri's file and data deletion in between. /KEEP=1 ticks
// the uninstall page's data checkbox. CheckIfAppIsRunning is Tauri's (utils.nsh); here it closes the main program
// through the Restart Manager without a prompt, as Tauri's does in a silent run. The uninstaller it also writes runs
// un.VouchGuiInit and writes the checkbox label ($(deleteAppData), from windows/English.nsh) to VOUCH_TEST_LOG.
function harnessScript(hooks, english, out, uninstaller, bundleId, product) {
  return `Unicode true
Name "${product}"
OutFile "${out}"
InstallDir "$TEMP\\vouch-nsis-unused"
RequestExecutionLevel user
SilentInstall silent
!include MUI2.nsh
!include LogicLib.nsh
!include FileFunc.nsh
!include "Win\\RestartManager.nsh"
!define MAINBINARYNAME "VouchCompute"
!define PRODUCTNAME "${product}"
!define BUNDLEID "${bundleId}"
!define VERSION "0.0.0"
Var UpdateMode
Var DeleteAppDataCheckboxState
Var PassiveMode
!macro CheckIfAppIsRunning executablePath productName
  !insertmacro RestartManager_ShutdownFile "\${executablePath}" $0
!macroend
!include "${hooks}"
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!include "${english}"
Section
  ReadEnvStr $INSTDIR VOUCH_TEST_INSTDIR
  StrCpy $UpdateMode 0
  StrCpy $PassiveMode 0
  StrCpy $DeleteAppDataCheckboxState 0
  \${GetParameters} $R0
  \${GetOptions} $R0 "/KEEP=" $R1
  \${If} $R1 == "1"
    StrCpy $DeleteAppDataCheckboxState 1
  \${EndIf}
  \${GetOptions} $R0 "/MODE=" $R1
  \${If} $R1 == "writeuninstaller"
    WriteUninstaller "${uninstaller}"
  \${ElseIf} $R1 == "install"
    SetOutPath $INSTDIR
    !insertmacro NSIS_HOOK_PREINSTALL
    !insertmacro CheckIfAppIsRunning "$INSTDIR\\\${MAINBINARYNAME}.exe" "\${PRODUCTNAME}"
    ClearErrors
    FileOpen $0 "$INSTDIR\\pool-core.exe" w
    \${If} \${Errors}
      Abort
    \${EndIf}
    FileWrite $0 "new version"
    FileClose $0
  \${Else}
    !insertmacro NSIS_HOOK_PREUNINSTALL
    !insertmacro CheckIfAppIsRunning "$INSTDIR\\\${MAINBINARYNAME}.exe" "\${PRODUCTNAME}"
    Delete "$INSTDIR\\\${MAINBINARYNAME}.exe"
    Delete "$INSTDIR\\backends\\ort-directml\\vcruntime140.dll"
    Delete "$INSTDIR\\backends\\ort-directml\\onnxruntime.dll"
    Delete "$INSTDIR\\backends\\ort-directml\\DirectML.dll"
    Delete "$INSTDIR\\pool-core.exe"
    Delete "$INSTDIR\\pool-runner.exe"
    Delete "$INSTDIR\\uninstall.exe"
    RMDir /REBOOTOK "$INSTDIR\\backends\\ort-directml"
    RMDir /REBOOTOK "$INSTDIR\\backends"
    RMDir "$INSTDIR"
    \${If} $DeleteAppDataCheckboxState = 1
      SetShellVarContext current
      RmDir /r "$APPDATA\\\${BUNDLEID}"
      RmDir /r "$LOCALAPPDATA\\\${BUNDLEID}"
    \${EndIf}
    !insertmacro NSIS_HOOK_POSTUNINSTALL
  \${EndIf}
SectionEnd
Section Uninstall
  Call un.VouchGuiInit
  ReadEnvStr $0 VOUCH_TEST_LOG
  FileOpen $1 $0 w
  FileWriteUTF16LE $1 "$(deleteAppData)"
  FileClose $1
SectionEnd
`;
}

// A stand-in for pool-core.exe that writes down its command line (to VOUCH_TEST_LOG) and exits.
function recorderScript(out) {
  return `Unicode true
OutFile "${out}"
RequestExecutionLevel user
SilentInstall silent
Section
  ReadEnvStr $0 VOUCH_TEST_LOG
  FileOpen $1 $0 a
  FileSeek $1 0 END
  FileWrite $1 "$CMDLINE$\\r$\\n"
  FileClose $1
SectionEnd
`;
}
