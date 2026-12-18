// A minimal W3C WebDriver client for tauri-driver (Windows: msedgedriver with WebView2; Linux: WebKitWebDriver).
// Only what the suites need: start a session on the installed app, run a script in the page, find and click elements.
import { spawn } from "node:child_process";
import { createWriteStream } from "node:fs";
import { sleep, waitFor, log } from "./util.mjs";

const ELEMENT = "element-6066-11e4-a52e-4f735466cecf";

export class TauriDriver {
  /**
   * `env` is passed to tauri-driver, the native driver and through them to the app and its agent: the mock's endpoints
   * and KeySet roots reach the app this way.
   */
  static async start({ tauriDriver, nativeDriver, port = 4444, env, logPath }) {
    const args = ["--port", String(port), "--native-port", String(port + 1)];
    if (nativeDriver) args.push("--native-driver", nativeDriver);
    const p = spawn(tauriDriver, args, { env: { ...process.env, ...env }, windowsHide: true, stdio: ["ignore", "pipe", "pipe"] });
    const out = logPath ? createWriteStream(logPath, { flags: "a" }) : null;
    p.stdout.on("data", (d) => out && out.write(d));
    p.stderr.on("data", (d) => out && out.write(d));
    const d = new TauriDriver(p, `http://127.0.0.1:${port}`);
    await waitFor("tauri-driver to listen", async () => {
      const r = await fetch(`${d.base}/status`).catch(() => null);
      return r && r.ok;
    }, { timeoutMs: 30_000 });
    return d;
  }

  constructor(proc, base) {
    this.proc = proc;
    this.base = base;
  }

  async req(method, path, body) {
    const r = await fetch(this.base + path, {
      method,
      headers: { "content-type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const j = await r.json().catch(() => ({}));
    if (!r.ok || (j.value && j.value.error)) {
      const v = j.value || {};
      throw new Error(`webdriver ${method} ${path}: ${r.status} ${v.error || ""} ${String(v.message || "").slice(0, 300)}`);
    }
    return j.value;
  }

  /** Launch the app at `application` (a new process) and attach to its main window. */
  async session(application) {
    // Windows: without `webviewOptions` tauri-driver passes none to msedgedriver, which then starts the app as if it
    // were the Edge browser and waits for a DevToolsActivePort file that WebView2 never writes ("session not created")
    const tauri = process.platform === "win32" ? { application, webviewOptions: {} } : { application };
    const caps = { capabilities: { alwaysMatch: { browserName: "wry", "tauri:options": tauri } } };
    // The first start of a new unsigned exe can be held by antivirus for half a minute (T-330): a generous limit,
    // with the time it took logged so a slow start is visible rather than hidden.
    const t0 = Date.now();
    let last;
    for (let i = 0; i < 3; i++) {
      try {
        const v = await this.req("POST", "/session", caps);
        log(`app session started in ${Math.round((Date.now() - t0) / 1000)} s`);
        return new Session(this, v.sessionId);
      } catch (e) {
        last = e;
        await sleep(3000);
      }
    }
    throw last;
  }

  async stop() {
    try { this.proc.kill(); } catch { /* gone */ }
    await sleep(500);
  }
}

export class Session {
  constructor(driver, id) {
    this.d = driver;
    this.id = id;
  }
  p(path) { return `/session/${this.id}${path}`; }

  exec(script, args = []) { return this.d.req("POST", this.p("/execute/sync"), { script, args }); }
  async find(css) {
    const v = await this.d.req("POST", this.p("/element"), { using: "css selector", value: css });
    return v[ELEMENT] || Object.values(v)[0];
  }
  async click(css) {
    const el = await this.find(css);
    await this.d.req("POST", this.p(`/element/${el}/click`), {});
  }
  /** Click once `css` exists and is enabled. */
  async clickWhenReady(css, timeoutMs = 60_000) {
    await waitFor(`${css} to be clickable`, () => this.exec(`const e = document.querySelector(arguments[0]); return !!e && !e.disabled;`, [css]), { timeoutMs });
    await this.click(css);
  }
  setSize(width, height) { return this.d.req("POST", this.p("/window/rect"), { width, height }); }
  screenshot() { return this.d.req("GET", this.p("/screenshot")); }
  async close() {
    try { await this.d.req("DELETE", this.p("")); } catch { /* the app may already be gone */ }
  }
}
