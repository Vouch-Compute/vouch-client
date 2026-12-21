// A minimal W3C WebDriver client for tauri-driver (Windows: msedgedriver with WebView2; Linux: WebKitWebDriver).
// Only what the suites need: start a session on the installed app, run a script in the page, find and click elements.
import { spawn } from "node:child_process";
import { createWriteStream, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { sleep, waitFor, log } from "./util.mjs";

const ELEMENT = "element-6066-11e4-a52e-4f735466cecf";

export class TauriDriver {
  /**
   * `env` is passed to tauri-driver, the native driver and through them to the app and its agent: the mock's endpoints
   * and KeySet roots reach the app this way.
   */
  static async start({ tauriDriver, nativeDriver, port = 4444, env, logPath, nativeLogPath }) {
    const args = ["--port", String(port), "--native-port", String(port + 1)];
    // tauri-driver starts the native driver itself, with its stdout discarded and no way to pass it options. On Windows
    // a small launcher next to the log adds msedgedriver's verbose log (the capabilities it really got, how it started
    // the app, where it looked for DevToolsActivePort).
    let native = nativeDriver;
    if (native && nativeLogPath && process.platform === "win32") {
      native = join(dirname(nativeLogPath), "msedgedriver-verbose.cmd");
      writeFileSync(native, `@"${nativeDriver}" --verbose --log-path="${nativeLogPath}" %*
`);
    }
    if (native) args.push("--native-driver", native);
    const p = spawn(tauriDriver, args, { env: { ...process.env, ...env }, windowsHide: true, stdio: ["ignore", "pipe", "pipe"] });
    const out = logPath ? createWriteStream(logPath, { flags: "a" }) : null;
    const stamp = (d) => out && out.write(`[${new Date().toISOString().slice(11, 23)}] ${d}`);
    stamp(`start ${tauriDriver} ${args.join(" ")}
`);
    p.stdout.on("data", stamp);
    p.stderr.on("data", stamp);
    p.on("exit", (code, sig) => stamp(`tauri-driver exited: ${code ?? sig}
`));
    const d = new TauriDriver(p, `http://127.0.0.1:${port}`, out);
    await waitFor("tauri-driver to listen", async () => {
      const r = await fetch(`${d.base}/status`).catch(() => null);
      return r && r.ok;
    }, { timeoutMs: 30_000 });
    return d;
  }

  constructor(proc, base, logStream) {
    this.proc = proc;
    this.base = base;
    this.logStream = logStream;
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

  /** Launch the app at `application` (a new process) and attach to its main window. `beforeAttempt` runs before each
   * try: a failed try can leave its app running, and a second copy would hand over to it (single instance) and exit.
   * `userDataFolder` (Windows): the WebView2 user data folder the app uses itself. */
  async session(application, { beforeAttempt, userDataFolder } = {}) {
    // Windows: msedgedriver gives the app a new temporary WebView2 profile for every session unless `userDataFolder`
    // names one. The app's own folder keeps the page's storage across restarts, as on a real computer.
    const tauri = process.platform === "win32"
      ? { application, webviewOptions: userDataFolder ? { userDataFolder } : {} }
      : { application };
    const caps = { capabilities: { alwaysMatch: { browserName: "wry", "tauri:options": tauri } } };
    // The first start of a new unsigned exe can be held by antivirus for half a minute (T-330): a generous limit,
    // with the time it took logged so a slow start is visible rather than hidden.
    const t0 = Date.now();
    let last;
    for (let i = 0; i < 3; i++) {
      if (beforeAttempt) await beforeAttempt(i);
      try {
        const v = await this.req("POST", "/session", caps);
        log(`app session started in ${Math.round((Date.now() - t0) / 1000)} s`);
        return new Session(this, v.sessionId);
      } catch (e) {
        last = e;
        log(`session attempt ${i + 1} failed after ${Math.round((Date.now() - t0) / 1000)} s: ${e.message}`);
        await sleep(3000);
      }
    }
    throw last;
  }

  async stop() {
    try { this.proc.kill(); } catch { /* gone */ }
    await sleep(500);
    // flush the log before the suite exits (process.exit drops pending writes)
    if (this.logStream) await new Promise((r) => this.logStream.end(r));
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
  /** The element `css` once it exists, is enabled and is laid out (not inside something hidden); bounded by `timeoutMs`. */
  async findWhenReady(css, timeoutMs = 30_000) {
    await waitFor(`${css} to be ready`, () => this.exec(
      `const e = document.querySelector(arguments[0]); return !!e && !e.disabled && e.getClientRects().length > 0;`, [css]),
    { timeoutMs, intervalMs: 200 });
    return this.find(css);
  }
  /** Click `css` once it is ready. The window redraws from the agent's state every 1.5 s, so an element found just
   * before a redraw can be replaced before the click lands: that click is tried again with the new element. */
  async click(css, timeoutMs = 30_000) {
    const end = Date.now() + timeoutMs;
    for (;;) {
      const el = await this.findWhenReady(css, Math.max(1000, end - Date.now()));
      try {
        await this.d.req("POST", this.p(`/element/${el}/click`), {});
        return;
      } catch (e) {
        if (Date.now() > end || !/stale element|no such element|not interactable|click intercepted/i.test(e.message)) throw e;
        await sleep(250);
      }
    }
  }
  /** Same as `click`, with a longer default wait (a step the agent may take a while to reach). */
  clickWhenReady(css, timeoutMs = 60_000) { return this.click(css, timeoutMs); }
  /** The page's HTML as it is now (saved with a failed step). */
  source() { return this.d.req("GET", this.p("/source")); }
  setSize(width, height) { return this.d.req("POST", this.p("/window/rect"), { width, height }); }
  screenshot() { return this.d.req("GET", this.p("/screenshot")); }
  async close() {
    try { await this.d.req("DELETE", this.p("")); } catch { /* the app may already be gone */ }
  }
}
