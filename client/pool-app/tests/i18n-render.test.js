// Rendered check per locale: the pure render functions of app.js run in every locale, and the output has no raw
// message keys, no "undefined", "NaN", "null" or unfilled "{...}" placeholders, and the document gets lang and dir
// (right-to-left for Arabic). Run: node pool-app/tests/i18n-render.test.js
const fs = require("fs");
const path = require("path");
const { I18N, uiMessages, useLocale, loadSection } = require("./ui-loader.js");

// a stand-in for the document, so use() can set lang and dir as it does in the window
globalThis.document = { documentElement: {} };

const names = ["heroState", "pilotHtml", "estimateHtml", "earningsHtml", "walletHtml", "deviceHeadHtml", "deviceStateText", "hardwareHtml", "legalAcceptHtml", "signinTermsHtml",
  "consentHtml", "benchHtml", "duration", "uninstallHtml", "reliabilityHtml", "stepsHtml", "noticesHtml", "clockHtml", "heroActionHtml", "controlsHtml",
  "scheduleSummary", "languageHtml", "daysText", "perfHtml", "measuredText", "enrollStepHtml"];
const api = loadSection("// ---- pure (start)", "// ---- pure (end)", names);
const keys = Object.keys(I18N.flatten(uiMessages("en")));

let bad = 0;
const fail = (m) => { bad++; console.log("FAIL", m); };
const now = Date.UTC(2026, 10, 20, 12, 0, 0);
const settings = { mode: "idle_only", idle_minutes: 10, temp_cap_c: 80, power_pct: 90, paused_until_ms: null, daily_cap_hours: 8,
  schedule: [{ days: 31, start_min: 1320, end_min: 420 }, { days: 96, start_min: 0, end_min: 600 }, { days: 5, start_min: 60, end_min: 120 }] };
const snap = (status, extra) => ({ settings: { ...settings, ...(extra && extra.settings) }, ...extra,
  status: { connection: "connected", decision: { state: "run" }, job: null, notices: {}, ...status } });

const heroInputs = [
  null, { error: "agent not running" },
  snap({ connection: "not_signed_in" }), snap({ connection: "not_signed_in" }, { device_removed: true }), snap({ connection: "auth_failed" }), snap({ connection: "offline", reconnect_in_s: 1 }),
  snap({ connection: "offline", reconnect_in_s: 12 }), snap({ connection: "offline", connect_problem: "untrusted_keys" }), snap({ connection: "connecting" }), snap({ connection: "not_enrolled" }),
  snap({ connection: "not_enrolled" }, { signin: { state: "enrolling" } }), snap({ connection: "not_enrolled" }, { signin: { state: "blocked", code: "replace_not_confirmed" } }),
  snap({ connection: "update_required" }), snap({ connection: "revoked" }), snap({ job: { model_id: "whisper-small" } }), snap({ job: {} }),
  snap({ benchmark: { state: "running" } }), snap({ notices: { paused_by: "tally" } }), snap({ notices: { paused_by: "user" } }),
  snap({ decision: { state: "pause", reason: "paused_by_user" } }, { settings: { paused_until_ms: now + 3600e3 } }),
  snap({ decision: { state: "pause", reason: "paused_by_user" } }),
  ...["user_active", "fullscreen", "on_battery", "battery_low", "thermal", "outside_schedule", "daily_cap_reached", "unknown"].map((reason) =>
    snap({ decision: { state: "pause", reason } })),
  snap({ decision: { state: "pause", reason: "user_active" } }, { settings: { idle_minutes: 1 } }),
  snap({ decision: { state: "pause", reason: "thermal" } }, { settings: { temp_cap_c: null } }),
];
const estimate = { ok: { low_usd: "9.000000000", high_usd: "24.000000000", base: { low_usd: "3.500000000", high_usd: "9.000000000" },
  multiplier: 3, multiplier_end: "2027-03-01T00:00:00Z", assumptions: { utilization: 0.35, hours_per_day: 14, electricity_usd_per_kwh: 0.15, avg_watts: 180, electricity_cost_usd: "4.100000000" } } };
const estimateNoBonus = { ok: { low_usd: "1.000000000", high_usd: "2.000000000", base: { low_usd: "1.000000000", high_usd: "2.000000000" }, multiplier: 1, assumptions: {} } };
const earnings = { as_of: "2026-11-17", totals: { pending: "2.310000000", in_escrow: "6.870000000", in_review: "0.120000000", releasable: "1.250000000", sent: "4.800000000", clawed_back: "0" },
  this_week_verified_usd: "3.100000000", probation: { active: true, escrow_days: 21, ends_on: "2026-12-05" }, alerts: [] };

function render() {
  const out = [];
  for (const s of heroInputs) { const h = api.heroState(s, now); out.push(h.title, h.sub, api.heroActionHtml(h)); }
  out.push(api.pilotHtml({ pilot: true }), api.estimateHtml(null), api.estimateHtml({ err: "offline" }), api.estimateHtml(estimate), api.estimateHtml(estimateNoBonus));
  out.push(api.earningsHtml(earnings), api.earningsHtml({ ...earnings, probation: { active: true, escrow_days: 1 } }), api.earningsHtml(null));
  out.push(api.walletHtml([]), api.walletHtml([{ chain: "bank", address: "DE89370400440532013000", status: "active", payout_freeze_until: "2099-01-01" }]));
  for (const d of [null, { name: "PC", connection: "online", activity: "working", paused_by: "user" }, { connection: "offline", activity: "idle", paused_by: "tally" }, { connection: "online" }]) {
    out.push(api.deviceHeadHtml(d), api.deviceStateText(d));
  }
  out.push(api.hardwareHtml({ gpu: "RTX 4070", cpu: "Ryzen", ram_mb: 32768, vram_mb: 12282 }, "candle-cuda", "tpm"), api.hardwareHtml({}, null, "software"), api.hardwareHtml(null, "candle-cpu"));
  out.push(api.consentHtml(null), api.consentHtml({ text: "The binding text.", version: "v1", refused_message: "No." }, "refused"));
  out.push(api.benchHtml(null, now, false), api.benchHtml({ state: "running", started_ms: now - 600e3, duration_s: 1200, segments: 1 }, now, true),
    api.benchHtml({ state: "running", started_ms: now - 600e3, duration_s: 1200, segments: 46 }, now, false), api.benchHtml({ state: "sent" }, now, false), api.benchHtml({ state: "x" }, now, false));
  out.push(api.duration(5400), api.duration(60), api.duration(null));
  const m = { unit: "token", per_second: 418.26, runs: 470, backend: "onnxruntime-cpu" };
  out.push(api.benchHtml({ state: "received", measured: m }, now, false),
    api.benchHtml({ state: "running", started_ms: now - 600e3, duration_s: 1200, segments: 10, measured: { ...m, unit: "audio_second", per_second: 31 } }, now, false));
  for (const [status, tier] of [["benchmarking", "probation"], ["probation", "probation"], ["active", "established"], ["limited", "trusted"], ["suspended", "x"], ["revoked", null]]) {
    out.push(api.perfHtml([{ model_id: "bge-m3", measured: m, finished_ms: now, received: status === "active" }, { model_id: "whisper-small", measured: { unit: "audio_second", per_second: 31, backend: null }, finished_ms: now }],
      { status, tier, benchmark_date: status === "active" ? "2026-11-24" : null }, false));
  }
  out.push(api.perfHtml([], null, true), api.perfHtml(null, null, false));
  out.push(api.reliabilityHtml(null), api.reliabilityHtml({ tier: "stable", since_day: "2026-11-12", benefits: { queue_priority: "higher", bonus_pct: 5 },
    improve: ["keep_regular_hours", "avoid_disconnects", "finish_accepted_jobs", "build_tenure", "verify_identity", "use_hardware_key"] }),
  api.reliabilityHtml({ tier: "probation", benefits: { bonus_pct: 0 }, improve: [] }));
  for (const st of ["welcome", "signin", "consent", "device"]) out.push(api.stepsHtml(st));
  const ui = { busy: false, timedOut: false };
  for (const si of [{ state: "idle" }, { state: "enrolling" }, { state: "error", message: "m" }, { state: "error", code: "signin_expired" }, { state: "error", code: "no_answer" },
    { state: "error", code: "key_changed" }, { state: "blocked", code: "hw_ids_required" },
    { state: "blocked", code: "device_limit" }, { state: "choose_replace", candidates: [{ device_id: "d", name: "" }] }, { state: "new_state" }]) {
    out.push(api.enrollStepHtml(si, ui));
  }
  out.push(api.enrollStepHtml({ state: "enrolling" }, { busy: true, timedOut: true }), api.enrollStepHtml({ state: "idle" }, { busy: true, timedOut: false }));
  out.push(api.noticesHtml({ paused_by: "user", recovery_in_progress: true, reverify_required: true }), api.noticesHtml({ paused_by: "tally" }));
  out.push(api.clockHtml(7), api.clockHtml(-1), api.clockHtml(-600), api.clockHtml(61));
  out.push(api.controlsHtml(settings), api.controlsHtml({ ...settings, schedule: [] }), api.controlsHtml(null));
  out.push(...api.scheduleSummary(settings.schedule), api.daysText(127), api.daysText(0), api.daysText(1));
  out.push(api.languageHtml(null, "tr", I18N.LOCALES), api.languageHtml("ar", "en", I18N.LOCALES));
  for (const kind of ["windows", "macos", "appimage", "package"]) out.push(api.uninstallHtml(kind, false), api.uninstallHtml(kind, true));
  if (api.uninstallHtml("unknown", false) !== "" || api.uninstallHtml(undefined, true) !== "") fail("uninstall card for an unknown install kind");
  if (!api.uninstallHtml("package", false).includes("sudo apt remove vouch-compute")) fail("the package command stays as written");
  return out;
}

const keyRe = new RegExp(`(^|[^A-Za-z0-9_.])(${keys.map((k) => k.replace(/\./g, "\\.")).join("|")})([^A-Za-z0-9_.]|$)`);
for (const { code, dir } of I18N.LOCALES) {
  if (useLocale(code) !== code) fail(`${code}: use() resolved to ${I18N.locale()}`);
  if (document.documentElement.lang !== code || document.documentElement.dir !== dir) fail(`${code}: html lang/dir ${document.documentElement.lang}/${document.documentElement.dir}`);
  const html = render().join("\n");
  const m = keyRe.exec(html);
  if (m) fail(`${code}: raw key ${m[2]} in the output`);
  for (const bad of [/undefined/, /\bNaN\b/, /\bnull\b/, /\[object /]) if (bad.test(html)) fail(`${code}: ${bad} in the output: ${html.match(new RegExp(`.{0,60}${bad.source}.{0,30}`))[0]}`);
  // braces only ever come from unfilled placeholders (no icon path or markup uses them)
  const brace = /\{[^}]*\}/.exec(html);
  if (brace) fail(`${code}: unfilled placeholder ${brace[0]}`);
  // money stays USD from the decimal strings in every language
  if (!html.includes("$9.00") || !html.includes("$24.00") || !html.includes("−$4.10")) fail(`${code}: USD amounts`);
  // the consent text stays English and is marked as such, with the binding note outside English
  const consent = api.consentHtml({ text: "The binding text.", version: "v1" }, null);
  if (!consent.includes('lang="en"') || !consent.includes("The binding text.")) fail(`${code}: consent text`);
  if ((code === "en") === consent.includes(I18N.t("consent.englishBinding"))) fail(`${code}: English-binding note`);
  // the device-link acceptance: translated lead-in, English document titles, binding note outside English
  const legal = api.legalAcceptHtml();
  if (!consent.includes(legal)) fail(`${code}: acceptance line on the consent step`);
  if (!legal.includes(I18N.t("legal.linkAccept")) || !legal.includes("Vouch Compute Contributor Agreement") || !legal.includes("Vouch Compute Acceptable Use Policy")) fail(`${code}: acceptance line`);
  if ((code === "en") === legal.includes(I18N.t("legal.englishBinding"))) fail(`${code}: legal English-binding note`);
  // the sign-in line: its own translated lead-in, the same two English document titles and binding note
  const signin = api.signinTermsHtml();
  if (!signin.includes(I18N.t("onboarding.signin.terms")) || !signin.includes("Vouch Compute Contributor Agreement") || !signin.includes("Vouch Compute Acceptable Use Policy")) fail(`${code}: sign-in terms`);
  if ((code === "en") === signin.includes(I18N.t("legal.englishBinding"))) fail(`${code}: sign-in English-binding note`);
  if (/contributor-agreement|vouchcompute\.com/.test(I18N.t("onboarding.signin.terms"))) fail(`${code}: sign-in terms still carry a URL`);
}
// T-340: a blocked or failed state never shows English in another language. The inputs carry the agent's real English
// messages (read from pool-core) and the server's, so showing `message` instead of the code's translation fails here,
// and so does a code whose text was left in English.
{
  const core = path.join(__dirname, "..", "..", "crates", "pool-core", "src");
  const rust = fs.readFileSync(path.join(core, "agent.rs"), "utf8") + fs.readFileSync(path.join(core, "hwids.rs"), "utf8");
  const refusal = rust.slice(rust.indexOf("pub fn enrollment_refusal_message"));
  const coreText = {};
  for (const m of refusal.slice(0, refusal.indexOf("_ => return None")).matchAll(/"([a-z_]+)" => "([^"]+)"/g)) coreText[m[1]] = m[2];
  for (const m of rust.matchAll(/pub const (NO_ANSWER|KEY_CHANGED|REFUSED_MESSAGE): &str = "([^"]+)"/g)) coreText[m[1]] = m[2];
  coreText.consent_required = coreText.consent_refused = coreText.REFUSED_MESSAGE;
  if (!coreText.device_limit || !coreText.hardware_in_use || !coreText.NO_ANSWER || !coreText.REFUSED_MESSAGE) fail("T-340: pool-core's English messages not found");
  const serverText = { wallet_missing: "Add a payout account to receive your USD payouts.", kyc_required: "Identity verification is needed before your next payout.",
    wallet_freeze: "Your payout wallet changed recently; payouts resume after the 72-hour safety hold.", geofence: "Payouts are not available in your region.",
    reverify_required: "Please confirm your identity with a quick selfie check before your next payout.", recovery_freeze: "Payouts are paused for 7 days after an account recovery.",
    new_blocker: "A reason this app has never seen." };
  const ui = { busy: false, timedOut: false };
  const blockedCodes = ["hardware_in_use", "device_limit", "enrollment_refused", "consent_required", "consent_refused", "hw_ids_required", "attestation_invalid", "replace_not_confirmed", "something_new"];
  const errorCodes = [["signin_expired", "Your sign-in has expired. Sign in again."], ["signin_code_expired", "the sign-in code expired, start again"], ["signin_declined", "sign-in was declined"],
    ["signin_failed", "vault 500: internal error"], ["no_answer", coreText.NO_ANSWER], ["key_changed", coreText.KEY_CHANGED], ["enrollment_failed", "error sending request for url"], [undefined, "connection refused"]];
  const states = () => [
    ...blockedCodes.map((code) => api.enrollStepHtml({ state: "blocked", code, message: coreText[code] || "The server refused this computer for a new reason." }, ui)),
    ...errorCodes.map(([code, message]) => api.enrollStepHtml({ state: "error", code, message }, ui)),
    api.enrollStepHtml({ state: "waiting_for_magic", message: "The agent says why in English." }, ui),
    api.earningsHtml({ ...earnings, alerts: Object.entries(serverText).map(([code, message]) => ({ code, message })) }),
    api.consentHtml({ text: "t", version: "v1", refused_message: coreText.REFUSED_MESSAGE }, "refused"),
    api.consentHtml({ error: "The Vouch Compute agent is not running" }, null),
  ];
  const unesc = (h) => h.replace(/&#39;/g, "'").replace(/&quot;/g, '"').replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&amp;/g, "&");
  const english = [...Object.values(coreText), ...Object.values(serverText), "The agent says why in English.", "The server refused this computer for a new reason.",
    "vault 500", "error sending request", "connection refused", "is not running", "sign-in was declined", "start again"];
  const en = I18N.flatten(uiMessages("en"));
  for (const { code } of I18N.LOCALES) {
    if (code === "en") continue;
    useLocale(code);
    const own = I18N.flatten(uiMessages(code));
    // every English UI sentence this locale translates must not appear either (the text came from the wrong locale)
    const enOnly = Object.entries(en).filter(([k, v]) => v.length >= 20 && own[k] !== v && !/[{<]/.test(v)).map(([, v]) => v);
    const shown = states().map(unesc);
    shown.forEach((h, i) => {
      const leak = english.find((w) => h.includes(w)) || enOnly.find((w) => h.includes(w));
      if (leak) fail(`${code}: blocked/error state ${i} shows English: "${leak.slice(0, 70)}"`);
    });
  }
  useLocale("en");
  const enShown = states().join("\n");
  for (const w of ["reached its device limit", "already registered to another", "without the hardware check", "Add a payout account", "holding up your next payout", "Something went wrong"]) {
    if (!enShown.includes(w)) fail(`T-340: English state text missing: ${w}`);
  }
}

if (I18N.dir() !== I18N.info(I18N.locale()).dir) fail("dir()");
useLocale("ar");
if (document.documentElement.dir !== "rtl" || I18N.dir() !== "rtl") fail("ar is right-to-left");
useLocale("tr");
const trHero = api.heroState(snap({ job: { model_id: "whisper-small" } }), now);
if (trHero.title === "Earning" || !trHero.sub.includes("whisper-small")) fail("Turkish hero is translated and keeps the model id");
if (!api.estimateHtml(estimate).includes("%35")) fail("Turkish percent placement from Intl");
useLocale("en");

console.log(bad ? `${bad} failures` : `i18n render: ${I18N.LOCALES.length} locales render cleanly`);
process.exit(bad ? 1 : 0);
