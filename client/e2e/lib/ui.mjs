// What the user sees in the app window, read through WebDriver from the rendered page (never from the agent).
import { waitFor } from "./util.mjs";

/** The visible state of the window: onboarding step or home status, its texts, language and direction. */
export const VIEW_SCRIPT = `
  const q = (s) => document.querySelector(s);
  const text = (s) => { const e = q(s); return e ? e.textContent.replace(/\\s+/g, " ").trim() : null; };
  const orb = q(".hero .orb");
  const hero = orb ? ([...orb.classList].find((c) => c.startsWith("orb-") && !["orb-ring", "orb-ring-2", "orb-core"].includes(c)) || "").slice(4) : null;
  const main = q("#main");
  return {
    onboarding: q("#app") ? q("#app").classList.contains("is-onboarding") : null,
    obTitle: text("#ob-title"),
    hero,
    heroTitle: text("#hero-title"),
    heroSub: text(".hero-sub"),
    alerts: [...document.querySelectorAll("#main [role=alert]")].map((e) => e.textContent.replace(/\\s+/g, " ").trim()),
    buttons: [...document.querySelectorAll("#main button")].filter((b) => b.offsetParent !== null).map((b) => b.id || b.dataset.go || b.dataset.replace || b.dataset.goOnboard || b.dataset.link || b.className),
    replaceChoices: [...document.querySelectorAll("#main [data-replace]")].map((b) => ({ id: b.dataset.replace, text: b.textContent.replace(/\\s+/g, " ").trim() })),
    lang: document.documentElement.lang,
    dir: document.documentElement.dir,
    devBadge: !!q("#dev-badge"),
    mainText: main ? main.innerText.slice(0, 1500) : "",
    width: document.documentElement.scrollWidth,
    viewport: window.innerWidth,
  };`;

export const view = (s) => s.exec(VIEW_SCRIPT);

/** Wait until the window's view satisfies `pred`; the failure names the last view seen. */
export function untilView(s, what, pred, timeoutMs = 90_000) {
  let last;
  return waitFor(what, async () => {
    const v = await view(s);
    last = v;
    return pred(v) ? v : false;
  }, { timeoutMs, intervalMs: 750 }).catch((e) => {
    const { mainText, ...brief } = last || {};
    throw new Error(`${e.message}
  the window showed: ${JSON.stringify(brief)}
  text: ${(mainText || "").slice(0, 400).replace(/\s+/g, " ")}`);
  });
}

/** The app's English (or other) message for `key`, as the page has it loaded. */
export function message(s, key, vars) {
  // right after a start or a reload the page may not have its messages yet (t() then answers with the key itself)
  return waitFor(`the message ${key}`, async () => {
    const m = await s.exec(`return window.I18N ? window.I18N.t(arguments[0], arguments[1] || {}) : null;`, [key, vars || null]);
    return m && m !== key ? m : null;
  }, { timeoutMs: 30_000, intervalMs: 300 });
}

/** Wait until the page has finished its first full render with the agent's state (`<html data-ready="1">`, set once
 * by app.js at start). Needed after anything that loads the page again: a start, a restart, a reload. */
export function pageReady(s, what = "the window", timeoutMs = 90_000) {
  return waitFor(`${what} to finish its first render`, () => s.exec(`return document.documentElement.dataset.ready === "1";`), { timeoutMs, intervalMs: 250 });
}

/** Choose the window's language as a saved app setting, then reload, as "Settings > Language" does on the next start.
 * The old page is marked first, so its `data-ready` is never mistaken for the new page's. */
export async function setLocale(s, code) {
  await s.exec(`localStorage.setItem("vouch.locale", JSON.stringify(arguments[0])); document.documentElement.dataset.ready = "reloading"; location.reload();`, [code]);
  await pageReady(s, `the window in ${code}`);
  await waitFor(`the window in ${code}`, async () => (await view(s).catch(() => ({}))).lang === code, { timeoutMs: 30_000 });
}

/** The welcome step: read the whole disclosure (scroll to its end), then agree. */
export async function agreeToWelcome(s) {
  await untilView(s, "the welcome step", (v) => v.onboarding && v.buttons.includes("agree"));
  await s.exec(`const d = document.getElementById("disclosure"); if (d) { d.scrollTop = d.scrollHeight; d.dispatchEvent(new Event("scroll")); }`);
  await s.clickWhenReady("#agree");
}
