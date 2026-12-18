// Small helpers shared by the end-to-end suites.
import { spawn } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

/** Poll `fn` until it returns a truthy value; throws with `what` and the last value seen after `timeoutMs`. */
export async function waitFor(what, fn, { timeoutMs = 60_000, intervalMs = 500 } = {}) {
  const start = Date.now();
  let last;
  let lastErr;
  while (Date.now() - start < timeoutMs) {
    try {
      last = await fn();
      if (last) return last;
    } catch (e) {
      lastErr = e;
    }
    await sleep(intervalMs);
  }
  const seen = lastErr ? `last error: ${lastErr.message || lastErr}` : `last value: ${JSON.stringify(last)}`;
  throw new Error(`timed out after ${Math.round(timeoutMs / 1000)} s waiting for ${what} (${seen})`);
}

export function assert(cond, msg, detail) {
  if (!cond) {
    const e = new Error(msg + (detail === undefined ? "" : `\n  detail: ${typeof detail === "string" ? detail : JSON.stringify(detail, null, 1)}`));
    e.assertion = true;
    throw e;
  }
}

export function readJson(path) {
  if (!existsSync(path)) return null;
  try {
    return JSON.parse(readFileSync(path, "utf8"));
  } catch {
    return null;
  }
}

/** Run a program to completion; resolves {code, stdout, stderr}. Never throws on a non-zero exit. */
export function run(cmd, args, { env, timeoutMs = 600_000, input } = {}) {
  return new Promise((resolve, reject) => {
    const p = spawn(cmd, args, { env: env || process.env, windowsHide: true });
    let stdout = "";
    let stderr = "";
    p.stdout.on("data", (d) => (stdout += d));
    p.stderr.on("data", (d) => (stderr += d));
    const t = setTimeout(() => {
      p.kill();
      reject(new Error(`${cmd} ${args.join(" ")}: no exit after ${timeoutMs / 1000} s`));
    }, timeoutMs);
    p.on("error", (e) => {
      clearTimeout(t);
      reject(e);
    });
    p.on("close", (code) => {
      clearTimeout(t);
      resolve({ code, stdout, stderr });
    });
    if (input !== undefined) p.stdin.end(input);
  });
}

export const log = (...a) => console.log(`[e2e ${new Date().toISOString().slice(11, 19)}]`, ...a);
