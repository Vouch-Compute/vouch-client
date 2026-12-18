// The suite installs and removes the real release-id app (com.vouchcompute.app) and deletes its data folders and keys.
// On a contributor's or the owner's own computer that would remove their real device. So it runs only on a machine that
// is declared disposable (a CI runner or a throwaway container/VM) and only when no Vouch Compute install or data exists
// there before it starts. Nothing here can be overridden from the command line.
import { log } from "./util.mjs";

export async function assertDisposable(p) {
  const ci = process.env.GITHUB_ACTIONS === "true" && process.env.CI === "true";
  const declared = process.env.VOUCH_E2E_DISPOSABLE === "1";
  if (!ci && !declared) {
    throw new Error(
      "refusing to run: this suite installs, uninstalls and wipes the real Vouch Compute app and its device identity. " +
        "Run it only on a CI runner or a throwaway VM/container (set VOUCH_E2E_DISPOSABLE=1 there). Never on a computer with a real install.",
    );
  }
  const inst = await p.installed();
  const left = p.leftoverPaths();
  if (inst || left.length) {
    throw new Error(
      `refusing to run: Vouch Compute is already on this machine (${inst ? `installed ${inst.version}` : "not installed"}; data: ${left.join(", ") || "none"}). ` +
        "The suite never touches an existing install. Use a fresh runner or container.",
    );
  }
  log(`disposable machine confirmed (${ci ? "CI runner" : "VOUCH_E2E_DISPOSABLE=1"}), no existing install`);
}
