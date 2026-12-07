// Windows installer hooks (src-tauri/windows/hooks.nsh, T-257). Run: node pool-app/tests/nsis-hooks.test.js
//
// Everywhere: static checks of the hooks (no build-time $%VAR% values, the stop order, the wait, the leftover handling
// after an uninstall) and of the generated message block (current with src-tauri/locales, fits NSIS's string size).
// On Windows with makensis (Tauri's copy in %LOCALAPPDATA%\tauri\NSIS, or MAKENSIS / PATH): the hooks are compiled into
// a small stand-in for Tauri's installer and run against stand-in helpers (copies of Windows' waitfor.exe named
// pool-core.exe and pool-runner.exe in a temporary install folder). Nothing is installed; every process it starts is
// stopped at the end.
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
order(macro("NSIS_HOOK_PREUNINSTALL"), "preuninstall", "VOUCH_STOP_ALL", "$UpdateMode <> 1", "uninstall-cleanup", "VOUCH_STOP_HELPERS");
const post = macro("NSIS_HOOK_POSTUNINSTALL");
order(post, "postuninstall", "$UpdateMode = 1", "SetErrorLevel 2", "${ElseIf}", "Delete /REBOOTOK \"$INSTDIR\\pool-core.exe\"",
  "RMDir /REBOOTOK \"$INSTDIR\"", "VOUCH_TEXT_leftoverDeleteByHand", "VOUCH_TEXT_leftoverAfterRestart", "VOUCH_MESSAGE", "SetErrorLevel 2");
ok(!/RMDir \/r[^\n]*"\$INSTDIR"/.test(code), "never delete the install folder recursively: the user may have picked a folder with other files");

(async () => {
  // ---- generated messages
  const gen = await import(pathToFileURL(path.join(app, "scripts", "installer-strings.mjs")).href);
  ok(gen.render(raw) === raw, "the installer strings in hooks.nsh are out of date: run node pool-app/scripts/installer-strings.mjs");
  const en = JSON.parse(fs.readFileSync(path.join(app, "src-tauri", "locales", "en.json"), "utf8")).installer;
  for (const k of Object.keys(en)) ok(code.includes(`!insertmacro VOUCH_TEXT_${k} `), `installer.${k} is not used by the hooks`);
  for (const m of code.matchAll(/!insertmacro VOUCH_TEXT_(\w+) /g)) ok(m[1] in en, `the hooks use installer.${m[1]}, which is not in en.json`);
  // NSIS strings hold 1024 characters; leave room for an install path of 260
  for (const m of raw.matchAll(/StrCpy \$\{out\} "(.*)"/g)) ok(m[1].length + 260 < 1024, `installer string too long: ${m[1].slice(0, 60)}`);

  // ---- compile and run (Windows with makensis only)
  const makensis = findMakensis();
  if (process.platform !== "win32" || !makensis) {
    console.log("nsis hooks: compile-and-run part skipped (needs Windows and makensis)");
    return done();
  }
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "vouch-nsis-"));
  const started = [];
  try {
    const harness = path.join(tmp, "harness.exe");
    fs.writeFileSync(path.join(tmp, "harness.nsi"), harnessScript(hooksPath, harness), "utf8");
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
    const harnessRun = (mode, dir) => spawnSync(harness, [`/MODE=${mode}`], { encoding: "utf8", timeout: 60000, env: { ...process.env, VOUCH_TEST_INSTDIR: dir } });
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
  } finally {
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
// the same place in the install and uninstall sections, and Tauri's file deletion in between. CheckIfAppIsRunning is
// Tauri's (utils.nsh); here it closes the main program through the Restart Manager without a prompt, as Tauri's
// does in a silent run.
function harnessScript(hooks, out) {
  return `Unicode true
Name "Vouch Compute"
OutFile "${out}"
InstallDir "$TEMP\\vouch-nsis-unused"
RequestExecutionLevel user
SilentInstall silent
!include LogicLib.nsh
!include FileFunc.nsh
!include "Win\\RestartManager.nsh"
!define MAINBINARYNAME "VouchCompute"
!define PRODUCTNAME "Vouch Compute"
Var UpdateMode
Var DeleteAppDataCheckboxState
Var PassiveMode
!macro CheckIfAppIsRunning executablePath productName
  !insertmacro RestartManager_ShutdownFile "\${executablePath}" $0
!macroend
!include "${hooks}"
Section
  ReadEnvStr $INSTDIR VOUCH_TEST_INSTDIR
  StrCpy $UpdateMode 0
  StrCpy $PassiveMode 0
  StrCpy $DeleteAppDataCheckboxState 0
  \${GetParameters} $R0
  \${GetOptions} $R0 "/MODE=" $R1
  \${If} $R1 == "install"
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
    !insertmacro NSIS_HOOK_POSTUNINSTALL
  \${EndIf}
SectionEnd
`;
}
