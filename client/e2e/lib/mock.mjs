// The local mock account server and job server (client/e2e/mock, `pool-e2e-mock`): start it, read its endpoints and
// drive its scenario. Every URL it prints is a loopback address; the e2e test build refuses anything else.
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { createWriteStream } from "node:fs";
import { log } from "./util.mjs";

export class Mock {
  static async start(exe, logPath) {
    const p = spawn(exe, [], { windowsHide: true, stdio: ["ignore", "pipe", "pipe"] });
    const out = logPath ? createWriteStream(logPath) : null;
    p.stderr.on("data", (d) => out && out.write(d));
    const first = await new Promise((resolve, reject) => {
      const rl = createInterface({ input: p.stdout });
      const t = setTimeout(() => reject(new Error("the mock printed no endpoints within 60 s")), 60_000);
      rl.once("line", (l) => {
        clearTimeout(t);
        resolve(l);
      });
      p.once("exit", (c) => reject(new Error(`the mock exited (${c}) before printing its endpoints`)));
    });
    const m = new Mock(p, JSON.parse(first));
    for (const u of [m.ep.vault, m.ep.engine_ws, m.ep.web, m.ep.control]) {
      if (!/^(http|ws):\/\/127\.0\.0\.1:\d+(\/|$)/.test(u)) throw new Error(`the mock gave a non-loopback endpoint: ${u}`);
    }
    log("mock up:", m.ep.vault, m.ep.engine_ws);
    return m;
  }

  constructor(proc, ep) {
    this.proc = proc;
    this.ep = ep;
  }

  /** The environment that points the e2e test build at this mock (inherited by the app, its agent and the runner). */
  appEnv() {
    return {
      POOL_E2E_VAULT_URL: this.ep.vault,
      POOL_E2E_ENGINE_WS_URL: this.ep.engine_ws,
      POOL_E2E_WEB_URL: this.ep.web,
      POOL_E2E_TRUST_ROOTS: this.ep.roots,
    };
  }

  async call(method, path, body) {
    const r = await fetch(this.ep.control + path, {
      method,
      headers: body === undefined ? {} : { "content-type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    if (!r.ok) throw new Error(`mock ${method} ${path}: ${r.status} ${await r.text()}`);
    const t = await r.text();
    return t ? JSON.parse(t) : null;
  }
  state() { return this.call("GET", "/state"); }
  scenario(patch) { return this.call("POST", "/scenario", patch); }
  seed(device) { return this.call("POST", "/seed-device", device); }
  setStatus(device_id, status) { return this.call("POST", "/device-status", { device_id, status }); }
  vaultDown() { return this.call("POST", "/vault/down"); }
  vaultUp() { return this.call("POST", "/vault/up"); }
  clearEvents() { return this.call("POST", "/events/clear"); }

  async events(kind) {
    const s = await this.state();
    return kind ? s.events.filter((e) => e.kind === kind) : s.events;
  }
  async device(id) {
    return (await this.state()).devices.find((d) => d.device_id === id) || null;
  }

  stop() {
    try { this.proc.kill(); } catch { /* gone */ }
  }
}
