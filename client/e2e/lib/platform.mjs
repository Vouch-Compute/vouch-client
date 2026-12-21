// Installing, removing and inspecting the packaged app on the machine the suite runs on: what the installer and the
// uninstaller really do to files, the registry, login items and processes. Windows: the per-user NSIS installer.
// Linux: the .deb (installed with apt, as a user would).
import { existsSync, readdirSync, readlinkSync, rmSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { run, waitFor, sleep, log } from "./util.mjs";

const here = dirname(fileURLToPath(import.meta.url));
export const BUNDLE_ID = "com.vouchcompute.app";
export const PRODUCT = "Vouch Compute";

const ps = async (script, timeoutMs, env) => {
  const r = await run("powershell.exe", ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", script], { timeoutMs, env: env && { ...process.env, ...env } });
  return r;
};

class Windows {
  name = "windows";
  /** The mock's endpoints (run.mjs sets them, Mock#appEnv). The uninstaller starts `pool-core uninstall-cleanup`, whose
   * self_revoke goes to the account server; the e2e build takes that address only from its environment (a release
   * build uses its pinned host), so the uninstaller gets the same environment as the app. */
  env = null;
  installDir = join(process.env.LOCALAPPDATA || "", PRODUCT);
  dataDir = join(process.env.LOCALAPPDATA || "", BUNDLE_ID);
  roamingDir = join(process.env.APPDATA || "", BUNDLE_ID);
  appExe = join(this.installDir, "VouchCompute.exe");
  /** Where the app keeps its WebView2 profile (Tauri's default: the data folder; WebView2 adds `EBWebView`). */
  webviewDataFolder = this.dataDir;
  uninstallKey = `HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\${PRODUCT}`;

  async installed() {
    const r = await ps(`$k = Get-ItemProperty -LiteralPath '${this.uninstallKey}' -ErrorAction SilentlyContinue; if ($k) { $k.DisplayVersion }`);
    const v = r.stdout.trim();
    return v ? { version: v } : null;
  }
  async autostart() {
    const r = await ps(`(Get-ItemProperty -LiteralPath 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Run' -ErrorAction SilentlyContinue).'${PRODUCT}'`);
    return r.stdout.trim() || null;
  }
  /** Our programs that are running: by full path, never by name only. */
  async processes() {
    const r = await ps(`Get-CimInstance Win32_Process | Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith('${this.installDir}\\', 'OrdinalIgnoreCase') } | ForEach-Object { "$($_.ProcessId)\`t$($_.ExecutablePath)" }`);
    return r.stdout.split(/\r?\n/).filter(Boolean).map((l) => { const [pid, path] = l.split("\t"); return { pid: Number(pid), path }; });
  }
  async killAll() {
    await ps(`Get-CimInstance Win32_Process | Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith('${this.installDir}\\', 'OrdinalIgnoreCase') } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }`);
    await waitFor("our processes to end", async () => (await this.processes()).length === 0, { timeoutMs: 30_000 });
  }
  /** The window only (single instance): the agent keeps running, as after closing the app. */
  async killApp() {
    await ps(`Get-CimInstance Win32_Process | Where-Object { $_.ExecutablePath -eq '${this.appExe}' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }`);
    await waitFor("the app window process to end", async () => !(await this.processes()).some((x) => x.path.toLowerCase() === this.appExe.toLowerCase()), { timeoutMs: 30_000 });
  }
  async install(installer) {
    const t0 = Date.now();
    const r = await ps(`$p = Start-Process -FilePath '${installer}' -ArgumentList '/S' -Wait -PassThru; exit $p.ExitCode`, 600_000);
    log(`installer ${installer} exit ${r.code} in ${Math.round((Date.now() - t0) / 1000)} s`);
    return r.code;
  }
  /** The real uninstaller. `keep`: tick "Keep downloaded AI models and settings" in its window (no silent switch
   * exists for it: a silent uninstall deletes everything; see win/uninstall-gui.ps1). Returns the uninstaller's exit
   * code (`keep`: the window driver's, 0 when the uninstaller ran to its end). */
  async uninstall({ keep }) {
    const un = join(this.installDir, "uninstall.exe");
    if (!existsSync(un)) throw new Error(`no uninstaller at ${un}`);
    let r;
    if (keep) {
      r = await run("powershell.exe", ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", join(here, "..", "win", "uninstall-gui.ps1"), "-Uninstaller", un, "-Keep"],
        { timeoutMs: 300_000, env: this.env && { ...process.env, ...this.env } });
      log(`uninstall (keep) gui driver: exit ${r.code}\n${r.stdout}${r.stderr}`);
      if (r.code !== 0) throw new Error(`uninstaller window could not be driven: ${r.stdout}${r.stderr}`);
    } else {
      // NSIS copies the uninstaller to a temp folder and returns at once; wait for its work to be done
      r = await ps(`$p = Start-Process -FilePath '${un}' -ArgumentList '/S' -Wait -PassThru; exit $p.ExitCode`, 300_000, this.env);
    }
    await waitFor("the uninstaller to finish", async () => !(await this.installed()) && !existsSync(this.appExe), { timeoutMs: 180_000, intervalMs: 1000 });
    // the copied uninstaller (~nsuN.tmp\Un.exe, Un_A.exe or Au_.exe by NSIS version, run with _?=<install folder>)
    // may still be running for a moment after the registry entry is gone: found by that argument, not by name
    await waitFor("the uninstaller process to exit", async () => {
      const q = await ps(`@(Get-CimInstance Win32_Process | Where-Object { $_.ProcessId -ne $PID -and $_.CommandLine -and $_.CommandLine.IndexOf('_?=${this.installDir}', [StringComparison]::OrdinalIgnoreCase) -ge 0 }).Count`);
      return q.stdout.trim() === "0";
    }, { timeoutMs: 60_000, intervalMs: 1000 });
    return r.code;
  }
  /** What the 0.2.1 uninstaller left behind (T-330, T-336): the program and its registry entries gone, the data folder
   * with the device identity (state.json, device-key.sealed, control.token) still there. */
  async brokenUninstall() {
    await this.killAll();
    rmSync(this.installDir, { recursive: true, force: true });
    await ps(`Remove-Item -LiteralPath '${this.uninstallKey}' -Recurse -Force -ErrorAction SilentlyContinue; Remove-ItemProperty -LiteralPath 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Run' -Name '${PRODUCT}' -ErrorAction SilentlyContinue`);
  }
  leftoverPaths() {
    return [this.installDir, this.dataDir, this.roamingDir].filter((p) => existsSync(p));
  }
  /** For a failed step: every process with its parent and command line (the app, its agent, WebView2, the drivers),
   * and where WebView2 wrote, or failed to write, its DevToolsActivePort file. */
  async diagnostics() {
    const r = await ps(`Get-CimInstance Win32_Process | Sort-Object ProcessId | ForEach-Object { "$($_.ProcessId)\`t$($_.ParentProcessId)\`t$($_.Name)\`t$($_.CommandLine)" }; ` +
      `'--- DevToolsActivePort files'; Get-ChildItem -LiteralPath $env:LOCALAPPDATA, $env:TEMP -Recurse -Force -Filter DevToolsActivePort -ErrorAction SilentlyContinue | ForEach-Object { "$($_.FullName) $($_.LastWriteTime.ToString('o'))" }; ` +
      `'--- the WebView2 data folder'; Get-ChildItem -LiteralPath '${join(this.dataDir, "EBWebView")}' -Force -ErrorAction SilentlyContinue | ForEach-Object { "$($_.Name) $($_.LastWriteTime.ToString('o'))" }`, 120_000);
    return r.stdout + r.stderr;
  }
  /** Everything a run may have left: only ever called after the safety check proved the machine had no install. */
  async wipe() {
    await this.killAll().catch(() => {});
    for (const p of [this.installDir, this.dataDir, this.roamingDir]) rmSync(p, { recursive: true, force: true });
    await ps(`Remove-Item -LiteralPath '${this.uninstallKey}' -Recurse -Force -ErrorAction SilentlyContinue; Remove-ItemProperty -LiteralPath 'HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Run' -Name '${PRODUCT}' -ErrorAction SilentlyContinue`);
  }
}

class Linux {
  name = "linux";
  pkg = "vouch-compute";
  dataDir = join(homedir(), ".local", "share", BUNDLE_ID);
  configDir = join(homedir(), ".config", BUNDLE_ID);
  cacheDir = join(homedir(), ".cache", BUNDLE_ID);
  autostartFile = join(homedir(), ".config", "autostart", `${PRODUCT}.desktop`);
  appExe = "/usr/bin/VouchCompute";

  async installed() {
    const r = await run("dpkg-query", ["-W", "--showformat=${Status}\t${Version}", this.pkg]);
    const [status, version] = r.stdout.split("\t");
    return r.code === 0 && /install ok installed/.test(status || "") ? { version } : null;
  }
  async autostart() {
    return existsSync(this.autostartFile) ? readFileSync(this.autostartFile, "utf8") : null;
  }
  async processes() {
    const out = [];
    for (const d of readdirSync("/proc")) {
      if (!/^\d+$/.test(d)) continue;
      // the agent and the runner make themselves non-dumpable (no crash dumps with identifiers or job data), which
      // hides /proc/<pid>/exe even from their own user: argv[0] is what is readable. Zombies are not running.
      let exe;
      try { exe = readlinkSync(`/proc/${d}/exe`); } catch {
        try { exe = readFileSync(`/proc/${d}/cmdline`, "utf8").split("\0")[0]; } catch { continue; }
      }
      try { if (readFileSync(`/proc/${d}/stat`, "utf8").split(") ").pop().startsWith("Z")) continue; } catch { continue; }
      if (/^\/usr\/bin\/(VouchCompute|pool-core|pool-runner)( \(deleted\))?$/.test(exe)) out.push({ pid: Number(d), path: exe });
    }
    return out;
  }
  async killAll() {
    for (const p of await this.processes()) { try { process.kill(p.pid, "SIGKILL"); } catch { /* gone */ } }
    await waitFor("our processes to end", async () => (await this.processes()).length === 0, { timeoutMs: 30_000 });
  }
  async killApp() {
    for (const p of await this.processes()) if (/VouchCompute/.test(p.path)) { try { process.kill(p.pid, "SIGKILL"); } catch { /* gone */ } }
    await waitFor("the app window process to end", async () => !(await this.processes()).some((x) => /VouchCompute/.test(x.path)), { timeoutMs: 30_000 });
  }
  async install(deb) {
    const r = await run("sudo", ["-n", "apt-get", "install", "-y", "--allow-downgrades", "-o", "Dpkg::Options::=--force-confnew", deb], { timeoutMs: 600_000 });
    log(`apt install ${deb}: exit ${r.code}`);
    if (r.code !== 0) log(r.stdout.slice(-2000), r.stderr.slice(-2000));
    return r.code;
  }
  /** `keep`: `apt remove` (Debian keeps user data); otherwise `apt purge` (the postrm deletes each user's data). */
  async uninstall({ keep }) {
    const r = await run("sudo", ["-n", "apt-get", keep ? "remove" : "purge", "-y", this.pkg], { timeoutMs: 300_000 });
    log(`apt ${keep ? "remove" : "purge"}: exit ${r.code}`);
    if (r.code !== 0) log(r.stdout.slice(-2000), r.stderr.slice(-2000));
    return r.code;
  }
  async brokenUninstall() {
    // a plain package removal keeps every user's data: the same leftovers as the broken 0.2.1 Windows uninstaller
    await this.uninstall({ keep: true });
  }
  leftoverPaths() {
    return [this.dataDir, this.configDir, this.cacheDir].filter((p) => existsSync(p));
  }
  async diagnostics() {
    const r = await run("ps", ["-eo", "pid,ppid,stat,args"]);
    return r.stdout + r.stderr;
  }
  async wipe() {
    if (await this.installed()) await run("sudo", ["-n", "apt-get", "purge", "-y", this.pkg]);
    await this.killAll().catch(() => {});
    for (const p of [this.dataDir, this.configDir, this.cacheDir, this.autostartFile]) rmSync(p, { recursive: true, force: true });
  }
}

export function platform() {
  if (process.platform === "win32") return new Windows();
  if (process.platform === "linux") return new Linux();
  throw new Error(`no end-to-end platform adapter for ${process.platform} yet`);
}

/** The agent's saved state as it is on disk (what a restart, an update or a reinstall will find). */
export function diskState(p) {
  const f = join(p.dataDir, "state.json");
  if (!existsSync(f)) return null;
  try { return JSON.parse(readFileSync(f, "utf8")); } catch { return { unreadable: true }; }
}

export function coreLog(p) {
  const f = join(p.dataDir, "logs", "core.log");
  return existsSync(f) ? readFileSync(f, "utf8") : "";
}

export { sleep };
