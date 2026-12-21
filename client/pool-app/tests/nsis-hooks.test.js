// Windows installer hooks (src-tauri/windows/hooks.nsh, T-257, T-330). Run: node pool-app/tests/nsis-hooks.test.js
//
// Everywhere: static checks of the hooks (no build-time $%VAR% values, the stop order, the wait, the leftover handling
// after an uninstall) and of the generated message block (current with src-tauri/locales, fits NSIS's string size).
// On Windows with makensis (Tauri's copy in %LOCALAPPDATA%\tauri\NSIS, or MAKENSIS / PATH): the hooks are compiled into
// a small stand-in for Tauri's installer and run against stand-in helpers (copies of Windows' waitfor.exe named
// pool-core.exe and pool-runner.exe in a temporary install folder, a small recorder that writes down how the hooks
// called pool-core.exe, or a dev build of the real pool-core, which this test builds). The harness has its own
// product name and bundle id, so the data folders, the Run value and the StartupApproved value it works on are its
// own, never those of an installed Vouch Compute; the real pool-core is pointed at them with POOL_UNINSTALL_BUNDLE_ID
// and POOL_DATA_DIR (dev builds only) and never touches the TPM. Nothing is installed; every process it starts is
// stopped and every folder and value it creates is removed at the end.
//
// T-330 (vault B1): NSIS `RMDir /r` follows junctions. The run cases put junctions with canary files behind them in
// models\ and in backends\, and check that the canaries survive every kind of uninstall.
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
// T-330 (vault N1): processes are stopped by their files (Restart Manager) or their full program path, never by name
ok(!/taskkill/i.test(code), "no taskkill: it matches by image name and can stop a same-named program elsewhere");
ok(/SetEnvironmentVariable\(t "VOUCH_INSTDIR", t "\$INSTDIR"\)/.test(code) && /\$\$own -contains \$\$_\.Path/.test(code),
  "the fallback must stop only processes whose program path is in $INSTDIR (VOUCH_INSTDIR)");
// T-330 (vault B1, R1): no recursive delete (RMDir /r follows junctions) and no boot-time delete (runs as SYSTEM)
ok(!/RMDir\s+\/r/i.test(code), "the hooks must never delete a folder recursively (NSIS RMDir /r follows junctions): pool-core does it");
ok(!/\/REBOOTOK/i.test(code), "the hooks must never schedule a delete for the next restart (/REBOOTOK runs as SYSTEM)");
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
order(stop, "helpers", "${Do}", "VOUCH_COUNT_IN_USE", "${ExitDo}", "RestartManager_Shutdown", "${If} $R8 = 4", "Stop-Process", "Sleep", "${Loop}");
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
order(pre, "preuninstall modes", "StrCpy $VouchDeleteData 0", "$EXEDIR == $INSTDIR", "uninstall-cleanup --delete-data'", "StrCpy $VouchDeleteData 1",
  "uninstall-cleanup'", "${ElseIf} $DeleteAppDataCheckboxState = 1", "uninstall-cleanup --keep-data --remove-backends'", "${Else}",
  "uninstall-cleanup --delete-data --remove-backends'", "StrCpy $VouchDeleteData 1", "VOUCH_STOP_HELPERS", "${EndIf}", "StrCpy $DeleteAppDataCheckboxState 0");
// Tauri's own `RmDir /r` of the data folders runs when $DeleteAppDataCheckboxState is 1: the hook must end with it at 0
ok(/StrCpy \$DeleteAppDataCheckboxState 0\s*$/.test(pre.split("!insertmacro VOUCH_RESTORE_REGISTERS")[0].trimEnd()),
  "preuninstall must set $DeleteAppDataCheckboxState to 0 last, so Tauri's RmDir /r never runs");
ok(!/StrCpy \$DeleteAppDataCheckboxState 1/.test(code), "nothing may set $DeleteAppDataCheckboxState to 1");
const post = macro("NSIS_HOOK_POSTUNINSTALL");
order(post, "postuninstall", "$VouchDeleteData = 1", "DeleteRegKey SHCTX \"${MANUPRODUCTKEY}\"", "$UpdateMode = 1", "SetErrorLevel 2", "${Else}",
  "CurrentVersion\\Run\" \"${PRODUCTNAME}\"", "StartupApproved\\Run\" \"${PRODUCTNAME}\"", "Delete \"$INSTDIR\\pool-core.exe\"",
  "RMDir \"$INSTDIR\\backends\"", "RMDir \"$INSTDIR\"", "$VouchDeleteData = 1", "VOUCH_REPORT_LEFTOVER \"$LOCALAPPDATA\\${BUNDLEID}\"",
  "VOUCH_REPORT_LEFTOVER \"$APPDATA\\${BUNDLEID}\"", "VOUCH_TEXT_leftoverDeleteByHand", "VOUCH_MESSAGE", "SetErrorLevel 2");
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
    // T-339: the timed cases start their clock at the harness's first instruction (it writes the time to
    // VOUCH_TEST_START), not at the spawn. On a PC whose antivirus inspects every new process, creating the stand-in
    // installer took 3-17 s before it ran anything (measured 21 Dec: even a one-line C program spent 3 s inside
    // CreateProcess), which is not the hooks' time. Everything the hooks start, pool-core included, stays inside the
    // measured window, as it does in a real uninstall; the limits are unchanged.
    const startFile = path.join(tmp, "harness-start.txt");
    const harnessRun = (mode, dir, opts) => {
      fs.rmSync(startFile, { force: true });
      const r = spawnSync((opts && opts.exe) || harness, [`/MODE=${mode}`, ...(opts && opts.keep ? ["/KEEP=1"] : [])],
        { encoding: "utf8", timeout: 60000, env: { ...process.env, ...coreEnv, VOUCH_TEST_INSTDIR: dir, VOUCH_TEST_LOG: log, VOUCH_TEST_START: startFile } });
      r.ended = Date.now();
      return r;
    };
    // milliseconds from the harness's first instruction to its exit (FILETIME: 100 ns units since 1601)
    const hookMs = (r) => {
      let ft = "";
      try { ft = fs.readFileSync(startFile, "utf8").trim(); } catch { /* checked below */ }
      ok(/^\d+$/.test(ft), `the harness did not record its start time: ${JSON.stringify(ft)}`);
      return /^\d+$/.test(ft) ? r.ended - Number(BigInt(ft) / 10000n - 11644473600000n) : Infinity;
    };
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
    cleanups.push(() => { for (const d of [local, roaming]) fs.rmSync(d, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }); for (const k of [RUN, APPROVED]) spawnSync("reg", ["delete", k, "/v", product, "/f"]); });
    const withRecorder = (d) => fs.writeFileSync(path.join(d, "pool-core.exe"), recorder);
    const settle = () => new Promise((r) => setTimeout(r, 500));
    // a dev build of the real pool-core, pointed at the harness's own bundle id and data folder (POOL_UNINSTALL_BUNDLE_ID
    // and POOL_DATA_DIR work in dev builds only); its config keeps it off the TPM and off any server
    const realCore = buildPoolCore();
    const withRealCore = (d) => fs.copyFileSync(realCore, path.join(d, "pool-core.exe"));
    const coreEnv = { POOL_UNINSTALL_BUNDLE_ID: bundleId, POOL_DATA_DIR: local };
    const coreConfig = () => fs.writeFileSync(path.join(local, "config.json"), JSON.stringify({ prefer_tpm: false, vault_url: "http://127.0.0.1:9" }));
    // junctions (mklink /J needs no administrator rights) to folders outside ours, each with a canary that must survive
    const victims = path.join(tmp, "victims");
    const canary = (name) => { const v = path.join(victims, name); fs.mkdirSync(v, { recursive: true }); fs.writeFileSync(path.join(v, "canary.txt"), "keep me"); return v; };
    const junction = (link, target) => {
      const r = spawnSync("cmd", ["/C", "mklink", "/J", link, target], { encoding: "utf8" });
      ok(r.status === 0, `mklink /J failed: ${r.stdout}${r.stderr}`);
    };
    const canariesIntact = (label, ...vs) => { for (const v of vs) ok(fs.readFileSync(path.join(v, "canary.txt"), "utf8") === "keep me", `${label}: a canary behind a junction was deleted (${v})`); };
    const MANU = `HKCU\\Software\\${bundleId}-maker`;
    const manuSet = () => spawnSync("reg", ["add", `${MANU}\\${product}`, "/ve", "/d", "C:\\x", "/f"]).status === 0;
    const manuHas = () => spawnSync("reg", ["query", `${MANU}\\${product}`]).status === 0;
    cleanups.push(() => spawnSync("reg", ["delete", MANU, "/f"]));

    // 1. uninstall while the agent and a job runner run: both are stopped and nothing is left
    {
      const d = instdir("uninstall");
      const core = run(path.join(d, "pool-core.exe"));
      const runner = run(path.join(d, "pool-runner.exe"));
      await settle();
      ok(alive(core) && alive(runner), "the stand-in agent or runner did not start");
      const r = harnessRun("uninstall", d);
      const ms = hookMs(r);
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
    // 4. a real uninstall, by default, with the real pool-core: the data folders, backends\ and the login item go;
    //    the junctions in models\, in the roaming folder and in backends\ go as links, the files behind them stay
    {
      const d = instdir("clean");
      withRealCore(d);
      dataDirs();
      coreConfig();
      const [vm, vr, vb] = [canary("models"), canary("roaming"), canary("backends")];
      junction(path.join(local, "models", "moved"), vm);
      junction(path.join(roaming, "linked"), vr);
      junction(path.join(d, "backends", "ort-directml", "linked"), vb);
      ok(regSet(RUN, "REG_SZ", `"${path.join(d, "VouchCompute.exe")}" --background`) && regSet(APPROVED, "REG_BINARY", "020000000000000000000000"), "could not create the test login item");
      ok(manuSet(), "could not create the test install-location key");
      const r = harnessRun("uninstall", d);
      ok(r.status === 0, `default uninstall exit code ${r.status}, expected 0`);
      ok(!fs.existsSync(local) && !fs.existsSync(roaming), "a real uninstall left the data folders");
      ok(!regHas(RUN) && !regHas(APPROVED), "a real uninstall left the login item (Run or StartupApproved value)");
      ok(!manuHas(), "a real uninstall left the install-location key (Tauri deletes it with the data)");
      ok(!fs.existsSync(d), `a real uninstall left the install folder: ${fs.existsSync(d) ? fs.readdirSync(d, { recursive: true }).join(", ") : ""}`);
      canariesIntact("default uninstall", vm, vr, vb);
    }
    // 4b. the same with a pool-core that deletes nothing (it failed, or is missing): NSIS must not delete the data
    //     folders itself either (no RMDir /r anywhere), so everything is still there, reported, and the exit code is 2
    {
      const d = instdir("clean-recorded");
      withRecorder(d);
      dataDirs();
      const vm = canary("models-b");
      junction(path.join(local, "models", "moved"), vm);
      const vb = canary("backends-b");
      junction(path.join(d, "backends", "ort-directml", "linked"), vb);
      const r = harnessRun("uninstall", d);
      ok(r.status === 2, `uninstall with a pool-core that deleted nothing: exit code ${r.status}, expected 2`);
      ok(/uninstall-cleanup --delete-data --remove-backends/.test(calls()), "a real uninstall must call --delete-data --remove-backends");
      ok(fs.existsSync(path.join(local, "state.json")) && fs.existsSync(path.join(roaming, "state.json")), "NSIS deleted the data folders itself");
      canariesIntact("pool-core deleted nothing", vm, vb);
      for (const dd of [local, roaming]) fs.rmSync(dd, { recursive: true, force: true }); // fs.rmSync does not follow junctions
      canariesIntact("test cleanup", vm, vb);
    }
    // 5. a real uninstall with "keep the models and settings" ticked: the device still goes, the data folders stay
    {
      const d = instdir("keep");
      withRecorder(d);
      dataDirs();
      const r = harnessRun("uninstall", d, { keep: true });
      ok(r.status === 0, `keep uninstall exit code ${r.status}, expected 0`);
      const c = calls();
      ok(/uninstall-cleanup --keep-data --remove-backends/.test(c) && !/--delete-data/.test(c), `keeping the models must still remove the device (--keep-data), got: ${c}`);
      ok(fs.existsSync(path.join(local, "models", "bge-m3")) && fs.existsSync(path.join(roaming, "state.json")), "keep: the data folders were deleted");
      ok(!fs.existsSync(d), "keep: the install folder was left");
    }
    // 6. the uninstall step of a reinstall (the uninstaller runs from the install folder): data and device stay by
    //    default; the ticked box ("Also delete the app data and the device key") deletes them
    {
      for (const [tick, real] of [[false, false], [true, false], [true, true]]) {
        const d = instdir(`reinstall-${tick ? "delete" : "keep"}-${real ? "real" : "rec"}`);
        if (real) withRealCore(d); else withRecorder(d);
        dataDirs();
        if (real) coreConfig();
        const vm = canary(`reinstall-${tick}-${real}`);
        junction(path.join(local, "models", "moved"), vm);
        const exe = path.join(d, "uninstall-step.exe");
        fs.copyFileSync(harness, exe);
        const r = harnessRun("uninstall", d, { exe, keep: tick });
        const c = calls();
        ok(r.status === 0 || r.status === 2, `reinstall step exit code ${r.status}`);
        if (tick && real) {
          ok(!fs.existsSync(local), "reinstall step, box ticked: the data folder was kept");
        } else if (tick) {
          ok(/uninstall-cleanup --delete-data\s*$/m.test(c), `reinstall step, box ticked: expected --delete-data (and no --remove-backends), got: ${c}`);
        } else {
          ok(/uninstall-cleanup\s*$/m.test(c) && !/--(delete|keep)-data/.test(c), `reinstall step: the device must stay, got: ${c}`);
          ok(fs.existsSync(path.join(local, "models", "bge-m3")), "reinstall step: the data folder was deleted");
        }
        canariesIntact("reinstall step", vm);
        for (const dd of [d, local, roaming]) fs.rmSync(dd, { recursive: true, force: true });
      }
    }
    // 7. a program holds a file in the data folder: the uninstall waits, then reports the folder and ends with 2
    {
      const d = instdir("data-locked");
      withRealCore(d);
      dataDirs();
      coreConfig();
      const holder = run(path.join(local, "EBWebView-standin.exe"));
      await settle();
      const r = harnessRun("uninstall", d);
      const ms = hookMs(r);
      ok(r.status === 2, `uninstall with the data folder in use: exit code ${r.status}, expected 2`);
      ok(ms < 20000, `the data folder retry must be bounded (${ms} ms)`);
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
    // stand-ins first: a program's file stays locked for a moment after it is stopped, and the data folder cleanup
    // below would otherwise leave the case-7 stand-in behind in %LOCALAPPDATA%
    for (const p of started) { try { process.kill(p.pid); } catch { /* already stopped */ } }
    await new Promise((r) => setTimeout(r, 500));
    for (const f of cleanups) { try { f(); } catch { /* best effort */ } }
    fs.rmSync(tmp, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  }
  done();
})().catch((e) => { fail(e.stack || String(e)); done(); });

function done() {
  console.log(bad ? `${bad} failures` : "nsis hooks: ok");
  process.exitCode = bad ? 1 : 0;
}

// `cargo build -p pool-core --bin pool-core` (a dev build, as POOL_UNINSTALL_BUNDLE_ID needs), honouring CARGO_TARGET_DIR.
function buildPoolCore() {
  const client = path.resolve(app, "..");
  const b = spawnSync("cargo", ["build", "-p", "pool-core", "--bin", "pool-core"], { cwd: client, encoding: "utf8", timeout: 900000 });
  if (b.status !== 0) throw new Error(`cargo build -p pool-core failed:\n${b.stderr}`);
  const target = process.env.CARGO_TARGET_DIR || path.join(client, "target");
  const exe = path.join(target, "debug", "pool-core.exe");
  if (!fs.existsSync(exe)) throw new Error(`no ${exe} after the build`);
  return exe;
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
!define MANUKEY "Software\\${bundleId}-maker"
!define MANUPRODUCTKEY "\${MANUKEY}\\\${PRODUCTNAME}"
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
  ReadEnvStr $R0 VOUCH_TEST_START
  \${If} $R0 != ""
    System::Call 'kernel32::GetSystemTimeAsFileTime(*l .r1)'
    FileOpen $2 $R0 w
    FileWrite $2 $1
    FileClose $2
  \${EndIf}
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
