// The lifecycle story of one computer, on the packaged e2e test build against the local mock servers. Each step is
// what a contributor does or what happens to their computer; it checks what the window shows and what is on disk, in
// the registry/login items and in the process list. The steps build on each other in order (T-337).
//
// UI checks in English and Arabic (right to left, at 390 px where the driver can size the window) are made on the
// screens the story passes through: onboarding, blocked registration, signed out after removal, uninstall confirm.
import { existsSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { diskState, coreLog } from "./lib/platform.mjs";
import { untilView, view, message, setLocale, agreeToWelcome, pageReady } from "./lib/ui.mjs";
import { assert, waitFor, sleep, log } from "./lib/util.mjs";

const PREVIOUS_VERSION = "0.2.1";

/** Close the window (the agent keeps running, as when the user closes the app) and start the app again. */
async function open(ctx) {
  if (ctx.session) {
    await ctx.session.close();
    ctx.session = null;
  }
  ctx.session = await ctx.driver.session(ctx.p.appExe, {
    userDataFolder: ctx.p.webviewDataFolder,
    beforeAttempt: async () => {
      await ctx.p.killApp();
      log(`starting the app; ours running: ${JSON.stringify(await ctx.p.processes())}`);
    },
  });
  await pageReady(ctx.session, "the app's window");
  return ctx.session;
}

/** Quit everything (the app and its agent), as a restart of the computer does, then start the app. */
async function restart(ctx) {
  if (ctx.session) {
    await ctx.session.close();
    ctx.session = null;
  }
  await ctx.p.killAll();
  return open(ctx);
}

async function closeApp(ctx) {
  if (ctx.session) {
    await ctx.session.close();
    ctx.session = null;
  }
}

const after = (events, t) => events.filter((e) => e.at_ms >= t);

/** The screen in English and Arabic: the expected title, right to left in Arabic, and no sideways scrolling. */
async function bothLanguages(ctx, label, check) {
  const s = ctx.session;
  for (const code of ["en", "ar"]) {
    await setLocale(s, code);
    const v = await check(code);
    assert(v.lang === code, `${label}: the page language is ${v.lang}, not ${code}`);
    assert(v.dir === (code === "ar" ? "rtl" : "ltr"), `${label}: direction ${v.dir} in ${code}`);
    assert(v.width <= v.viewport + 1, `${label}: the page scrolls sideways in ${code} (${v.width} px content in ${v.viewport} px)`);
    await ctx.shot(`${label}-${code}`);
    // 390 px, the narrowest phone-like width the layout must take (owner rule T-178); the window's own minimum is 380 px
    const narrow = await s.setSize(390, 760).then(() => true, () => false);
    if (narrow) {
      await sleep(400);
      const n = await view(s);
      assert(n.width <= n.viewport + 1, `${label}: sideways scrolling at 390 px in ${code} (${n.width} px in ${n.viewport} px)`);
      await ctx.shot(`${label}-${code}-390`);
      await s.setSize(1040, 720).catch(() => {});
    } else if (code === "en") {
      log(`${label}: the driver cannot resize this window; 390 px not checked here (the render test covers it)`);
    }
  }
  await setLocale(s, "en");
}

/** Sign in through the window and register this computer. `choose(choices)` picks a replace candidate ("" = new);
 * returns the onboarding view the flow stopped on ("done" or "blocked"). */
async function signInAndRegister(ctx, { choose = () => "", stopOnBlocked = false } = {}) {
  const s = ctx.session;
  const T = async (k) => message(s, k);
  const [signedIn, consentTitle, replaceTitle, doneTitle, blockedTitle, readyTitle] = await Promise.all(
    ["onboarding.signin.doneTitle", "consent.title", "onboarding.device.replace.title", "onboarding.device.done.title",
      "onboarding.device.blocked.title", "onboarding.device.ready.title"].map(T));
  await s.clickWhenReady("#signin-start");
  await untilView(s, "the signed-in step", (v) => v.obTitle === signedIn, 60_000);
  await s.click('[data-go="device"]');
  const seen = { choices: null };
  for (let i = 0; i < 40; i++) {
    const v = await untilView(s, "a device step", (x) => [consentTitle, replaceTitle, doneTitle, blockedTitle, readyTitle].includes(x.obTitle), 90_000);
    if (v.obTitle === doneTitle) return { state: "done", view: v, ...seen };
    if (v.obTitle === blockedTitle) {
      if (stopOnBlocked) return { state: "blocked", view: v, ...seen };
      throw new Error(`registration blocked: ${v.alerts.join(" / ")}`);
    }
    if (v.obTitle === consentTitle) await s.clickWhenReady("#consent-accept");
    else if (v.obTitle === replaceTitle) {
      seen.choices = v.replaceChoices;
      const pick = choose(v.replaceChoices);
      await s.click(`[data-replace="${pick}"]`);
    } else if (v.obTitle === readyTitle) await s.click('[data-replace=""]');
    await sleep(1500);
  }
  throw new Error("registration did not finish");
}

const currentDeviceId = (ctx) => (diskState(ctx.p) || {}).device_id || null;

export async function lifecycle(ctx) {
  const { p, mock } = ctx;
  const S = () => ctx.session;
  const T = (k, vars) => message(S(), k, vars);
  let deviceId = null;
  // every connected device gets a short signed CPU benchmark (the e2e build accepts short workloads)
  await mock.scenario({ benchmark_s: 20 });

  await ctx.step("fresh-install", async () => {
    const code = await p.install(ctx.installer);
    assert(code === 0, `the installer exited with ${code}`);
    const inst = await p.installed();
    assert(inst && inst.version.startsWith(ctx.version), `installed version ${inst && inst.version}, expected ${ctx.version}`);
    assert(existsSync(p.appExe), `no app at ${p.appExe}`);
    assert((await p.processes()).length === 0, "the installer started the app on its own", await p.processes());
    assert(!(await p.autostart()), "a login item exists before the user chose one");
  });

  await ctx.step("first-run", async () => {
    await open(ctx);
    const v = await untilView(S(), "the welcome step", (x) => x.onboarding && x.obTitle);
    assert(v.obTitle === (await T("onboarding.welcome.title")), `first screen is "${v.obTitle}"`);
    // the window starts the agent (ensure_core) once the page has loaded
    await waitFor("the agent process", async () => (await p.processes()).some((x) => /pool-core/.test(x.path)), { timeoutMs: 60_000 });
    await waitFor("the agent's log", () => /channel=e2e-test/.test(coreLog(p)), { timeoutMs: 30_000 });
    assert(coreLog(p).includes(p.dataDir), "the agent does not use the per-user data folder", coreLog(p).slice(0, 600));
    const ev = await mock.events();
    assert(!ev.some((e) => ["register", "device_authorization"].includes(e.kind)), "something was sent to the account server before the user signed in", ev);
    assert(!(diskState(p) || {}).device_id, "a device id exists before registration");
    await bothLanguages(ctx, "onboarding-welcome", async (code) => {
      const x = await untilView(S(), "the welcome step", (y) => y.obTitle && y.lang === code);
      assert(x.obTitle === (await T("onboarding.welcome.title")), `welcome title in ${code}: ${x.obTitle}`);
      return x;
    });
  });

  await ctx.step("sign-in-and-register-with-replace-choice", async () => {
    // the account already has: an owner node (3.11.0: replaceable false), the same from a server before 3.11.0
    // (owner_node true, no replaceable field), and an ordinary earlier computer of this OS
    const ownerNode = await mock.seed({ name: "Owner node", os: p.name, status: "active", replaceable: false });
    const olderOwnerNode = await mock.seed({ name: "Owner node (older server)", os: p.name, status: "active", owner_node: true });
    const oldPc = await mock.seed({ name: "Old desktop", os: p.name, status: "active", replaceable: true });
    await agreeToWelcome(S());
    const r = await signInAndRegister(ctx, { choose: () => "" });
    assert(r.choices, "the 'used this computer before?' choice was not offered although a replaceable device exists");
    const ids = r.choices.map((c) => c.id);
    assert(ids.includes(oldPc.device_id), "the earlier computer is not offered", r.choices);
    assert(!ids.includes(ownerNode.device_id), "an owner node (replaceable: false) is offered as a replace candidate", r.choices);
    assert(!ids.includes(olderOwnerNode.device_id), "an owner node (owner_node: true) is offered as a replace candidate", r.choices);
    assert(ids.includes(""), "no 'new computer' choice", r.choices);
    const reg = await waitFor("the registration", async () => (await mock.events("registered")).at(-1));
    deviceId = reg.device_id;
    assert(reg.replaces === null, "registered as a replacement although 'new' was chosen", reg);
    await waitFor("the saved device id", () => currentDeviceId(ctx) === deviceId);
    await waitFor("the job server session", async () => (await mock.events("hello_ok")).some((e) => e.device_id === deviceId), { timeoutMs: 120_000 });
    const s = await mock.state();
    assert(s.devices.find((d) => d.device_id === oldPc.device_id).status === "active", "the earlier computer was changed although not chosen");
  });

  await ctx.step("benchmark-on-cpu", async () => {
    // "Run now" in the window: the benchmark then runs even while the computer is in use
    const pressed = await S().exec(`const b = document.getElementById("bench-now"); return b ? b.getAttribute("aria-pressed") : null;`);
    if (pressed === "false") await S().click("#bench-now");
    const r = await waitFor("a benchmark result", async () => (await mock.events("benchmark_result")).find((e) => e.device_id === deviceId), { timeoutMs: 420_000, intervalMs: 2000 });
    assert(r.valid, "the benchmark result failed the server's checks", r);
    assert(r.ran_ms >= 19_000, `the benchmark ran ${r.ran_ms} ms, less than the signed 20 s`, r);
    assert(/cpu/i.test(String(r.backend)), `the benchmark did not run on the CPU: backend ${r.backend}`, r);
    const finished = await T("bench.finished");
    await untilView(S(), "the finished benchmark in the window", (v) => v.mainText.includes(finished), 60_000);
    await S().click('[data-go=""]');
    await untilView(S(), "the home screen", (v) => !v.onboarding && v.hero);
  });

  await ctx.step("pause-and-resume", async () => {
    await untilView(S(), "the pause button", (v) => v.buttons.includes("pause"));
    await S().click("#pause");
    const paused = await T("hero.paused.title");
    await untilView(S(), "paused", (v) => v.hero === "paused" && v.heroTitle === paused);
    assert(Number((diskState(p).settings || {}).paused_until_ms) > Date.now(), "the pause is not saved", diskState(p).settings);
    await S().click("#resume");
    await untilView(S(), "running again", (v) => v.hero !== "paused");
    assert(!Number((diskState(p).settings || {}).paused_until_ms), "the pause is still saved after resume");
  });

  await ctx.step("account-server-offline", async () => {
    await mock.vaultDown();
    const t = Date.now();
    await restart(ctx);
    const offline = await T("hero.offline.title");
    await untilView(S(), "the offline status", (v) => v.hero === "offline" && v.heroTitle === offline, 90_000);
    assert(currentDeviceId(ctx) === deviceId, "the device identity changed while the server was unreachable");
    assert(after(await mock.events("hello_ok"), t).length === 0, "the job server was contacted without the server's signing keys");
    await mock.vaultUp();
    await S().clickWhenReady("#reconnect");
    await waitFor("the session after the server came back", async () => after(await mock.events("hello_ok"), t).some((e) => e.device_id === deviceId), { timeoutMs: 120_000 });
    await untilView(S(), "online again", (v) => !["offline", "signed_out"].includes(v.hero), 60_000);
  });

  await ctx.step("reinstall-over-leftovers-device-active", async () => {
    // the 0.2.1 uninstaller (T-330): the program is gone, the data folder with the identity is not
    await closeApp(ctx);
    await p.brokenUninstall();
    assert(!(await p.installed()), "still installed after the program was removed");
    assert(currentDeviceId(ctx) === deviceId, "the leftover identity is not on disk", diskState(p));
    const t = Date.now();
    assert((await p.install(ctx.installer)) === 0, "the installer failed over leftovers");
    await open(ctx);
    await waitFor("the leftover device to reconnect", async () => after(await mock.events("hello_ok"), t).some((e) => e.device_id === deviceId), { timeoutMs: 120_000 });
    assert(after(await mock.events("register"), t).length === 0, "the computer registered again although its device still exists");
    await untilView(S(), "home, not signed out", (v) => !v.onboarding && v.hero && v.hero !== "signed_out");
  });

  await ctx.step("reinstall-over-leftovers-device-removed", async () => {
    // T-336: the device was removed (on the web or by the old uninstaller) but its identity was left on disk
    await closeApp(ctx);
    await p.brokenUninstall();
    await mock.setStatus(deviceId, "revoked");
    const t = Date.now();
    assert((await p.install(ctx.installer)) === 0, "the installer failed over leftovers");
    await open(ctx);
    const [title, removed] = [await T("hero.signedOut.title"), await T("hero.signedOut.removed")];
    await untilView(S(), "signed out with the removed note", (v) => v.hero === "signed_out" && v.heroTitle === title && v.heroSub === removed, 120_000);
    const st = diskState(p);
    assert(!st.device_id && st.removed_by_server === true, "the removed identity is still on disk", st);
    assert(!st.refresh_token_sealed, "the sign-in of the removed device is still saved", st);
    assert(existsSync(join(p.dataDir, "models")), "the downloaded models were deleted with the identity");
    const reads = after(await mock.events("device_read"), t);
    assert(reads.some((e) => e.device_id === deviceId && e.status === "revoked"), "the app never asked the account server about the refused device", reads);
    // no AuthFailed loop: no further session attempts with the dead identity
    const refusedNow = after(await mock.events("hello_refused"), t).length;
    assert(refusedNow >= 1 && refusedNow <= 2, `${refusedNow} refused sessions before the identity was forgotten`);
    await sleep(70_000);
    const refusedLater = after(await mock.events("hello_refused"), t).length;
    assert(refusedLater === refusedNow, `the app kept trying the removed identity (${refusedLater - refusedNow} more refused sessions in 70 s)`);
    await bothLanguages(ctx, "signed-out-removed", async (code) => {
      const x = await untilView(S(), "signed out", (y) => y.hero === "signed_out" && y.lang === code);
      assert(x.heroSub === (await T("hero.signedOut.removed")), `removed note in ${code}: ${x.heroSub}`);
      return x;
    });
  });

  await ctx.step("sign-in-again-blocked-then-registered", async () => {
    await mock.scenario({ refuse_enroll: { status: 409, code: "hardware_in_use" } });
    await S().click('[data-go-onboard="signin"]');
    const old = deviceId;
    const r = await signInAndRegister(ctx, { choose: () => "", stopOnBlocked: true });
    assert(r.state === "blocked", `expected the blocked screen, got ${r.state}`);
    assert(r.view.buttons.includes("devices"), "the blocked screen has no way to the devices page", r.view.buttons);
    await bothLanguages(ctx, "blocked-hardware-in-use", async (code) => {
      const x = await untilView(S(), "blocked", (y) => y.lang === code && y.obTitle);
      assert(x.obTitle === (await T("onboarding.device.blocked.title")), `blocked title in ${code}: ${x.obTitle}`);
      // T-340: the reason is this language's text for the code, never the agent's English message
      const reason = (await T("onboarding.device.blocked.reasonHardwareInUse")).replace(/\s+/g, " ").trim();
      assert(x.alerts.some((a) => a.includes(reason)), `blocked reason in ${code}`, x.alerts);
      return x;
    });
    await mock.scenario({ refuse_enroll: null });
    // the reload back to English may not have drawn the step yet
    await S().clickWhenReady('[data-replace=""]');
    const done = await T("onboarding.device.done.title");
    await untilView(S(), "registered after trying again", (v) => v.obTitle === done || (v.replaceChoices || []).length > 0, 90_000);
    const v = await view(S());
    if (v.obTitle !== done) {
      await S().clickWhenReady('[data-replace=""]');
      await untilView(S(), "registered", (x) => x.obTitle === done, 90_000);
    }
    deviceId = await waitFor("a new device id", () => { const id = currentDeviceId(ctx); return id && id !== old ? id : null; });
    await waitFor("the new device's session", async () => (await mock.events("hello_ok")).some((e) => e.device_id === deviceId), { timeoutMs: 120_000 });
    await S().click('[data-go=""]');
    await untilView(S(), "home", (x) => !x.onboarding && x.hero);
  });

  await ctx.step("reinstall-saved-refusal-registers-on-its-own", async () => {
    // T-338, the owner's reinstall on their own PC. An older build offered the owner node as "this computer", the
    // server refused the replacement (409 conflict, "does not match this machine") and that build saved the refusal:
    // signed in, no device, enroll_stop = replace_not_confirmed, setup "done" in the window's storage. The account has
    // an owner node and this computer's earlier device, removed by the uninstaller, on the same OS. This build must
    // register the computer on its own: no "is this a reinstall?" question, no blocked screen, nothing to click.
    // the window's words, read while it is up (the same build after the restart)
    const forbidden = await Promise.all(["onboarding.device.replace.title", "onboarding.device.blocked.title", "onboarding.device.error.title"].map((k) => T(k)));
    const welcome = await T("onboarding.welcome.title");
    const done = await T("onboarding.device.done.title");
    await closeApp(ctx);
    await p.killAll();
    const before = diskState(p);
    const oldKeyId = before.device_key_id;
    assert(before && before.device_id === deviceId && before.refresh_token_sealed, "not signed in and registered before the step", before);
    await mock.setStatus(deviceId, "revoked");
    // nothing else of this OS that could be replaced: earlier steps' computers are removed too
    for (const d of (await mock.state()).devices) {
      if (d.os === p.name && d.status !== "revoked" && d.owner_node !== true && d.replaceable !== false) await mock.setStatus(d.device_id, "revoked");
    }
    const ownerNode = await mock.seed({ name: "Owner node", os: p.name, status: "active", owner_node: true });
    // a replacement attempt, if any, is refused the way vault refused the owner's
    await mock.scenario({ refuse_replace: true, replace_refusal: { status: 409, code: "conflict" } });
    // the uninstall deleted the old key; the older build made a new one (vault refuses a key it already knows)
    for (const f of ["device-key.sealed", "device-key.rotating.sealed"]) rmSync(join(p.dataDir, f), { force: true });
    writeFileSync(join(p.dataDir, "state.json"), JSON.stringify({
      ...before, device_id: null, device_key_id: null, trust_ceiling: null, removed_by_server: false, enroll_stop: "replace_not_confirmed",
    }, null, 2));
    assert(diskState(p).enroll_stop === "replace_not_confirmed" && !diskState(p).device_id, "the owner's state was not written", diskState(p));

    const t = Date.now();
    await restart(ctx);
    const shown = [];
    const newId = await waitFor("this computer registered without a click", async () => {
      const v = await view(S()).catch(() => null);
      if (v && forbidden.includes(v.obTitle)) shown.push({ title: v.obTitle, alerts: v.alerts, buttons: v.buttons });
      if (v && v.obTitle === welcome) shown.push({ title: v.obTitle, note: "setup started over" });
      const id = currentDeviceId(ctx);
      return id && id !== deviceId ? id : null;
    }, { timeoutMs: 120_000, intervalMs: 400 });
    assert(shown.length === 0, "the window showed a choice, a refusal or an error on the way", shown);
    deviceId = newId;
    const regs = after(await mock.events("register"), t);
    assert(regs.length === 1 && regs[0].replaces === null, "not exactly one registration as a new device", regs);
    assert(after(await mock.events("replace_refused"), t).length === 0, "the app tried to replace a device no one chose", await mock.events("replace_refused"));
    const st = diskState(p);
    assert(st.device_id === deviceId && st.enroll_stop == null, "the saved refusal is still on disk", st);
    assert(st.device_key_id && st.device_key_id !== oldKeyId, "registered with the removed device's key", st);
    assert(after(await mock.events("key_reused"), t).length === 0, "a key the server already knows was sent", await mock.events("key_reused"));
    assert(/older version saved a refused replacement/.test(coreLog(p)), "no log line for the cleared refusal");
    assert((await mock.device(ownerNode.device_id)).status === "active", "the owner node was changed");
    await waitFor("the new device's session", async () => after(await mock.events("hello_ok"), t).some((e) => e.device_id === deviceId), { timeoutMs: 120_000 });
    // setup stays done: the window ends on home (or on the "done" step on its way there), never on a question
    const v = await untilView(S(), "home or done", (x) => (!x.onboarding && x.hero) || x.obTitle === done, 60_000);
    if (v.obTitle === done) await S().clickWhenReady('[data-go=""]');
    await untilView(S(), "home", (x) => !x.onboarding && x.hero && x.hero !== "signed_out");
    await mock.scenario({ refuse_replace: false, replace_refusal: null });
  });

  await ctx.step("refused-replacement-registers-this-computer", async () => {
    // T-338: when a real earlier computer is offered and chosen, but the server refuses the replacement (409 conflict),
    // this computer registers as a new device at once: no blocked screen, no "register as a new device" button.
    await mock.setStatus(deviceId, "revoked");
    await restart(ctx);
    await untilView(S(), "signed out after the removal", (v) => v.hero === "signed_out", 120_000);
    const earlier = await mock.seed({ name: "Earlier install", os: p.name, status: "active", replaceable: true });
    await mock.scenario({ refuse_replace: true, replace_refusal: { status: 409, code: "conflict" } });
    const t = Date.now();
    await S().click('[data-go-onboard="signin"]');
    const r = await signInAndRegister(ctx, { choose: (c) => (c.some((x) => x.id === earlier.device_id) ? earlier.device_id : ""), stopOnBlocked: true });
    assert(r.state === "done", `the refused replacement did not end registered: ${r.state}`, r.view);
    assert(r.choices && r.choices.some((c) => c.id === earlier.device_id), "the earlier computer was not offered", r.choices);
    const refused = after(await mock.events("replace_refused"), t);
    assert(refused.length === 1 && refused[0].device_id === earlier.device_id && refused[0].code === "conflict", "the replacement was not refused once", refused);
    const regs = after(await mock.events("registered"), t);
    assert(regs.length === 1 && regs[0].replaces === null, "not registered once as a new device", regs);
    deviceId = await waitFor("the new device id", () => { const id = currentDeviceId(ctx); return id === regs[0].device_id ? id : null; });
    assert(diskState(p).enroll_stop == null, "a refusal was saved", diskState(p));
    assert((await mock.device(earlier.device_id)).status === "active", "the earlier computer was changed although the server refused");
    await mock.scenario({ refuse_replace: false, replace_refusal: null });
    await S().click('[data-go=""]');
    await untilView(S(), "home", (x) => !x.onboarding && x.hero);
  });

  await ctx.step("expired-sign-in", async () => {
    await mock.scenario({ refresh: "invalid_grant" });
    const t = Date.now();
    await restart(ctx);
    await waitFor("the device's session without a sign-in", async () => after(await mock.events("hello_ok"), t).some((e) => e.device_id === deviceId), { timeoutMs: 120_000 });
    await waitFor("the refused refresh", async () => after(await mock.events("refresh"), t).some((e) => e.answer === "invalid_grant"), { timeoutMs: 90_000 });
    await sleep(30_000);
    const refreshes = after(await mock.events("refresh"), t);
    assert(refreshes.length <= 2, `the app keeps retrying an expired sign-in (${refreshes.length} refresh requests)`, refreshes);
    const st = diskState(p);
    assert(st.device_id === deviceId, "the device was forgotten because its sign-in expired", st);
    assert(!st.refresh_token_sealed, "the refused sign-in is still saved", st);
    assert(after(await mock.events("device_control"), t).length === 0, "the device was removed because its sign-in expired");
    const v = await view(S());
    assert(v.hero && !["signed_out", "offline"].includes(v.hero), `the device stopped working: ${v.hero} ${v.heroSub}`);
    await mock.scenario({ refresh: "ok" });
  });

  await ctx.step("uninstall-confirm-screen", async () => {
    await S().click('#tabs button[data-view="settings"]');
    await S().clickWhenReady("#uninstall-open");
    const confirm = await T("settings.uninstall.confirm");
    await untilView(S(), "the uninstall confirmation", (v) => v.alerts.includes(confirm) && v.buttons.includes("uninstall-now") && v.buttons.includes("uninstall-cancel"));
    await bothLanguages(ctx, "uninstall-confirm", async (code) => {
      // a reload closes the confirmation: open it again in this language
      await S().click('#tabs button[data-view="settings"]');
      await S().clickWhenReady("#uninstall-open");
      const want = await T("settings.uninstall.confirm");
      return untilView(S(), "the confirmation", (y) => y.lang === code && y.alerts.includes(want));
    });
    await S().click('#tabs button[data-view="settings"]');
    await S().clickWhenReady("#uninstall-open");
    await S().click("#uninstall-cancel");
    await untilView(S(), "back to settings", (v) => v.buttons.includes("uninstall-open") && !v.buttons.includes("uninstall-now"));
    assert(await p.installed(), "cancel uninstalled the app");
  });

  await ctx.step("uninstall-delete", async () => {
    await closeApp(ctx);
    const t = Date.now();
    const code = await p.uninstall({ keep: false });
    assert(code === 0, `the uninstaller exited with ${code} (2 = something was left behind)`);
    assert(!(await p.installed()), "still registered as installed");
    assert(!existsSync(p.appExe), "the program is still there");
    assert((await p.processes()).length === 0, "programs still running after uninstall", await p.processes());
    assert(!(await p.autostart()), "the login item is still there");
    assert(p.leftoverPaths().length === 0, "data left after a full uninstall", p.leftoverPaths());
    const revokes = after(await mock.events("device_control"), t).filter((e) => e.action === "self_revoke" && e.device_id === deviceId);
    if (p.name === "windows") {
      assert(revokes.length === 1, "the uninstaller did not remove the device from the account", revokes);
      assert((await mock.device(deviceId)).status === "revoked", "the device is still active on the account");
    } else {
      // apt purge runs without the user: it cannot sign the device's removal (see the postrm). Recorded, not hidden.
      log(`linux purge: ${revokes.length} self-revoke(s); the device stays on the account until removed on the web`);
    }
  });

  await ctx.step("reinstall-clean", async () => {
    assert((await p.install(ctx.installer)) === 0, "the installer failed");
    await open(ctx);
    const v = await untilView(S(), "the welcome step", (x) => x.onboarding && x.obTitle);
    assert(v.obTitle === (await T("onboarding.welcome.title")), `a clean reinstall did not start at the welcome step: ${v.obTitle}`);
    assert(!(diskState(p) || {}).device_id, "a device id survived the full uninstall");
  });

  await ctx.step("uninstall-keep", async () => {
    await agreeToWelcome(S());
    await signInAndRegister(ctx, { choose: () => "" });
    deviceId = currentDeviceId(ctx);
    assert(deviceId, "not registered");
    await S().click('[data-go=""]');
    await untilView(S(), "home", (x) => !x.onboarding && x.hero);
    // a downloaded model, so there is something to keep
    await waitFor("the model download", async () => (await mock.events("model_cached")).some((e) => e.device_id === deviceId), { timeoutMs: 180_000 });
    const modelsBefore = existsSync(join(p.dataDir, "models")) ? readdirSync(join(p.dataDir, "models")) : [];
    assert(modelsBefore.length > 0, "no downloaded model on disk before the uninstall");
    const t = Date.now();
    await closeApp(ctx);
    const code = await p.uninstall({ keep: true });
    assert(code === 0, `the uninstaller exited with ${code}`);
    assert(!(await p.installed()) && !existsSync(p.appExe), "the program is still installed");
    assert((await p.processes()).length === 0, "programs still running", await p.processes());
    assert(!(await p.autostart()), "the login item is still there");
    assert(existsSync(join(p.dataDir, "models")), "the downloaded models were deleted although kept");
    const modelsAfter = readdirSync(join(p.dataDir, "models"));
    assert(modelsBefore.every((m) => modelsAfter.includes(m)), "kept models are missing", { modelsBefore, modelsAfter });
    const st = diskState(p) || {};
    if (p.name === "windows") {
      assert(!st.device_id && !st.refresh_token_sealed, "keep must not keep the device identity or the sign-in", st);
      assert(!existsSync(join(p.dataDir, "device-key.sealed")), "the device key is still on disk");
      const revokes = after(await mock.events("device_control"), t).filter((e) => e.action === "self_revoke" && e.device_id === deviceId);
      assert(revokes.length === 1, "the device was not removed from the account", revokes);
    } else {
      // Debian "remove" keeps every user's data, the identity included (the reinstall reconnects)
      assert(st.device_id === deviceId, "apt remove deleted user data", st);
    }
  });

  await ctx.step("reinstall-after-keep", async () => {
    const t = Date.now();
    assert((await p.install(ctx.installer)) === 0, "the installer failed");
    await open(ctx);
    if (p.name === "windows") {
      const title = await T("hero.signedOut.title");
      const v = await untilView(S(), "signed out or the sign-in step", (x) => (x.hero === "signed_out" && x.heroTitle === title) || (x.onboarding && x.obTitle));
      assert(after(await mock.events("hello_ok"), t).length === 0, "a session started without a registered device");
      log(`after keep: ${v.onboarding ? `onboarding "${v.obTitle}"` : "home, signed out"}`);
    } else {
      await waitFor("the kept device to reconnect", async () => after(await mock.events("hello_ok"), t).some((e) => e.device_id === deviceId), { timeoutMs: 120_000 });
    }
    assert(existsSync(join(p.dataDir, "models")), "the kept models are gone after the reinstall");
  });

  await ctx.step("upgrade-from-previous-release", async () => {
    if (!ctx.previous) throw new Error("no --previous installer given");
    await closeApp(ctx);
    await p.uninstall({ keep: false });
    await p.wipe();
    assert((await p.install(ctx.previous)) === 0, `the ${PREVIOUS_VERSION} installer failed`);
    const prev = await p.installed();
    assert(prev && prev.version.startsWith(PREVIOUS_VERSION), `installed ${prev && prev.version}, expected ${PREVIOUS_VERSION}`);
    // the previous release talks to production: it must never run here
    const running = await p.processes();
    if (running.length) {
      await p.killAll();
      throw new Error(`the ${PREVIOUS_VERSION} installer started the app on its own: ${JSON.stringify(running)}`);
    }
    assert((await p.install(ctx.installer)) === 0, "the upgrade install failed");
    const now = await p.installed();
    assert(now && now.version.startsWith(ctx.version), `after the upgrade: ${now && now.version}`);
    await open(ctx);
    const v = await untilView(S(), "the first screen after the upgrade", (x) => x.onboarding && x.obTitle);
    assert(v.obTitle === (await T("onboarding.welcome.title")), `after the upgrade: ${v.obTitle}`);
    await waitFor("the upgraded agent's log", () => /channel=e2e-test/.test(coreLog(p)), { timeoutMs: 30_000 });
  });

  await closeApp(ctx);
}
