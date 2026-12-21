#!/usr/bin/env node
// End-to-end suite of the packaged app (T-337). Installs the e2e test build of Vouch Compute on this machine, runs it
// against the local mock account and job servers (client/e2e/mock) and checks what the user sees (through WebDriver)
// and what is on disk, in the registry and in the process list, across installs, upgrades, uninstalls and reinstalls.
//
//   node client/e2e/run.mjs --installer <e2e build: NSIS .exe or .deb> --mock <pool-e2e-mock binary>
//        --tauri-driver <tauri-driver> [--native-driver <msedgedriver.exe | WebKitWebDriver>]
//        [--previous <last released installer, e.g. 0.2.1>] [--out <results dir>] [--only <step,...>]
//
// Runs only on a disposable machine (a CI runner, or a throwaway VM/container with VOUCH_E2E_DISPOSABLE=1) that has no
// Vouch Compute install or data: see lib/safety.mjs. Never contacts a production server: the e2e build accepts loopback
// endpoints only, and the previous release's installer is installed but never started.
// Writes <out>/results.json and <out>/summary.md, and exits 1 when any step failed.
import { mkdirSync, writeFileSync, readFileSync } from "node:fs";
import { join, resolve, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { platform } from "./lib/platform.mjs";
import { assertDisposable } from "./lib/safety.mjs";
import { Mock } from "./lib/mock.mjs";
import { TauriDriver } from "./lib/webdriver.mjs";
import { log } from "./lib/util.mjs";
import { lifecycle } from "./lifecycle.mjs";
import { view } from "./lib/ui.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const { values: a } = parseArgs({
  options: {
    installer: { type: "string" },
    previous: { type: "string" },
    mock: { type: "string" },
    "tauri-driver": { type: "string" },
    "native-driver": { type: "string" },
    out: { type: "string", default: "e2e-results" },
    only: { type: "string" },
  },
});
for (const k of ["installer", "mock", "tauri-driver"]) if (!a[k]) { console.error(`--${k} is required`); process.exit(2); }

const out = resolve(a.out);
mkdirSync(out, { recursive: true });
const version = JSON.parse(readFileSync(join(here, "..", "pool-app", "src-tauri", "tauri.conf.json"), "utf8")).version;
const p = platform();
await assertDisposable(p);

const mock = await Mock.start(resolve(a.mock), join(out, "mock.log"));
p.env = mock.appEnv();
const driver = await TauriDriver.start({
  tauriDriver: resolve(a["tauri-driver"]),
  nativeDriver: a["native-driver"] ? resolve(a["native-driver"]) : undefined,
  env: mock.appEnv(),
  logPath: join(out, "tauri-driver.log"),
  nativeLogPath: join(out, "msedgedriver.log"),
});

const results = [];
let stopped = null;
const only = a.only ? new Set(a.only.split(",")) : null;
const ctx = {
  p, mock, driver, out, version,
  installer: resolve(a.installer),
  previous: a.previous ? resolve(a.previous) : null,
  /** One user-visible step of the story. A failed step stops the steps after it (they build on its state). */
  async step(name, fn) {
    if (only && !only.has(name)) return;
    if (stopped) {
      results.push({ name, status: "not run", reason: `after ${stopped} failed` });
      return;
    }
    const t0 = Date.now();
    log(`--- ${name}`);
    try {
      await fn();
      results.push({ name, status: "pass", seconds: Math.round((Date.now() - t0) / 1000) });
      log(`PASS ${name}`);
    } catch (e) {
      stopped = name;
      results.push({ name, status: "fail", seconds: Math.round((Date.now() - t0) / 1000), error: String(e.stack || e) });
      log(`FAIL ${name}: ${e.message}`);
      try { await ctx.shot(`${name}-failed`); } catch { /* no window */ }
      try { if (ctx.session) writeFileSync(join(out, `${name}-failed-source.html`), String(await ctx.session.source())); } catch (d) { log(`no page source: ${d.message}`); }
      try { if (ctx.session) writeFileSync(join(out, `${name}-failed-view.json`), JSON.stringify(await view(ctx.session), null, 1)); } catch { /* no window */ }
      try { writeFileSync(join(out, `${name}-failed-processes.txt`), await p.diagnostics()); } catch (d) { log(`no diagnostics: ${d.message}`); }
    }
  },
  session: null,
  async shot(label) {
    if (!ctx.session) return;
    const png = await ctx.session.screenshot();
    writeFileSync(join(out, `${label.replace(/[^a-z0-9-]+/gi, "_")}.png`), Buffer.from(png, "base64"));
  },
};

try {
  await lifecycle(ctx);
} catch (e) {
  results.push({ name: "suite", status: "fail", error: String(e.stack || e) });
} finally {
  if (ctx.session) await ctx.session.close();
  await driver.stop();
  try { writeFileSync(join(out, "mock-state.json"), JSON.stringify(await mock.state(), null, 1)); } catch { /* mock gone */ }
  mock.stop();
  await p.killAll().catch(() => {});
}

const os = p.name;
writeFileSync(join(out, "results.json"), JSON.stringify({ os, version, results }, null, 1));
const icon = { pass: "pass", fail: "FAIL", "not run": "not run" };
const md = [`### Packaged-app E2E (${os}, ${version})`, "", "| Step | Result | Time |", "|---|---|---|",
  ...results.map((r) => `| ${r.name} | ${icon[r.status]} | ${r.seconds ?? ""}${r.seconds !== undefined ? " s" : ""} |`),
  "", ...results.filter((r) => r.status === "fail").map((r) => `**${r.name}**\n\n\`\`\`\n${r.error.slice(0, 3000)}\n\`\`\``)].join("\n");
writeFileSync(join(out, "summary.md"), md + "\n");
console.log("\n" + md);
process.exit(results.some((r) => r.status === "fail") ? 1 : 0);
