/**
 * Action generators shared by the web and desktop surfaces.
 *
 * The defaults are kept, minus the clicks that would end the run (external
 * links, sign-out, daemon restarts) or run something on the host (installers,
 * agent turns on a schedule). Everything else is fair game, approvals included:
 * the daemon behind the test is a scratch one, and its stub model only ever
 * asks to run the commands written in scripts/stub-llm.ts.
 */
import { isAction } from "@antithesishq/bombadil/actions";
import {
  actions,
  registerCustomAction,
  weighted,
  type Fingerprint,
} from "@antithesishq/bombadil/browser";
import {
  back,
  clicks,
  forward,
  inputs,
  reload,
  scroll,
} from "@antithesishq/bombadil/browser/defaults/actions";
import { ARROW_DOWN, ARROW_UP, ENTER, ESCAPE, TAB } from "./keys.ts";
import { page } from "./state.ts";

/**
 * Controls that would leave the app, touch the host, or stop the daemon.
 * The last four are the MCP server templates, which fetch and start a package.
 * Reversible actions (archive, rename, pause) stay in: they are the product.
 */
const BLOCKED_LABELS =
  /^(Delete|Delete .*|Remove|Remove .*|Forget|Revoke|Discard|Install|Run now|Replace|Replace key|Reveal key|Send a test event|Tidy up now|Sign in again|Reload|Start Borg|Restart to update.*|Stop this agent.*|Resend|Reset to default|Clear|Export as Markdown|Test connection|Approve|time|filesystem|github|notion)$/;

function labelOf(fingerprint: Fingerprint): string {
  return (fingerprint.accessibleName ?? fingerprint.textContent ?? "").trim();
}

function blocked(fingerprint: Fingerprint): boolean {
  if (fingerprint.href !== null && /^https?:/i.test(fingerprint.href)) return true;
  if (fingerprint.inputType === "file") return true;
  if (BLOCKED_LABELS.test(labelOf(fingerprint))) return true;
  // Another provider is one the scratch daemon has no key for, so every turn
  // after it would end in the same failure.
  if (page.current.providers.includes(labelOf(fingerprint))) return true;
  // The raw registry editor can rewrite gateway.* and security.* keys, which
  // would change the daemon the test is talking to mid-run.
  if (page.current.hash.startsWith("#/settings/key/") && /^Sav(e|ing…)$/.test(labelOf(fingerprint)))
    return true;
  return false;
}

/** The default clicks, without the ones that would end or escape the run. */
const safeClicks = clicks.filter(
  (action) => !(isAction(action, "Click") && blocked(action.Click.fingerprint)),
);

/** Enter on a focused control activates it, so it obeys the same block list as a click. */
function enterIsBlocked(): boolean {
  const { hash, activeTag, activeLabel, activeHref } = page.current;
  if (activeHref !== null && /^https?:/i.test(activeHref)) return true;
  // The raw setting editor saves on Enter in its input as well as on its button.
  if (
    hash.startsWith("#/settings/key/") &&
    (activeTag === "input" || /^Sav(e|ing…)$/.test(activeLabel ?? ""))
  ) {
    return true;
  }
  if (page.current.providers.includes(activeLabel ?? "")) return true;
  if (activeTag === "button" || activeTag === "a") return BLOCKED_LABELS.test(activeLabel ?? "");
  return false;
}

const keys = actions(() =>
  [ESCAPE, ENTER, TAB, ARROW_UP, ARROW_DOWN]
    .filter((code) => code !== ENTER || !enterIsBlocked())
    .map((code) => ({ PressKey: { code } })),
);

/** `mod+<key>` chords the app binds: palette, new chat, sidebar, activity, find, settings. */
const chord = registerCustomAction("chord", async (document, window, key: string) => {
  const mac = /Mac|iPhone|iPad/.test(window.navigator.platform);
  const target = document.activeElement ?? document.body;
  target.dispatchEvent(
    new KeyboardEvent("keydown", {
      key,
      metaKey: mac,
      ctrlKey: !mac,
      bubbles: true,
      cancelable: true,
    }),
  );
});

const chords = actions(() => ["k", "n", "b", "j", "f", ","].map((key) => chord(key)));

/**
 * Jumps straight to a route, including ones only reachable through data or a
 * typo. The ids are rows from scripts/seed.sql.
 */
const goto = registerCustomAction("goto", async (_document, window, hash: string) => {
  window.location.hash = hash;
});

const ROUTES = [
  "#/",
  "#/c/new",
  "#/c/pbt-long",
  "#/c/pbt-tools",
  "#/c/pbt-empty",
  "#/sessions",
  "#/connections",
  "#/connections/skills/new",
  "#/connections/calendar",
  "#/connections/channel/slack",
  "#/connections/mcp/no-such-server",
  "#/connections/subscriptions/new",
  "#/connections/subscriptions/sub_pbt",
  "#/connections/subscriptions/sub_pbt_storm",
  "#/connections/subscriptions/sub_pbt_internal",
  "#/meetings",
  "#/meetings/mtg_pbt",
  "#/meetings/mtg_pbt_failed",
  "#/meetings/event/ics%3Apbt",
  "#/schedules",
  "#/usage",
  "#/health",
  "#/settings",
  "#/settings/name",
  "#/settings/provider",
  "#/settings/model",
  "#/settings/thinking",
  "#/settings/mode",
  "#/settings/approvals",
  "#/settings/appearance",
  "#/settings/voice",
  "#/settings/meetings",
  "#/no-such-page",
];

const routes = actions(() => ROUTES.map((hash) => goto(hash)));

/** Phone, the breakpoint on both sides, and two desktop sizes. */
const viewports = actions(() =>
  [
    [390, 844],
    [700, 800],
    [701, 800],
    [1024, 768],
    [1440, 900],
  ].map(([width, height]) => ({ SetViewport: { width, height } })),
);

/** While nothing is actionable or a loader shows, waiting is the only sound move. */
const settle = actions(() =>
  page.current.actionable === 0 || page.current.loading ? ["Wait"] : [],
);

export const borgActions = weighted([
  [100, safeClicks],
  [40, inputs],
  [15, keys],
  [10, chords],
  [10, scroll],
  [10, routes],
  [5, viewports],
  [4, back],
  [2, forward],
  [3, reload],
  [20, settle],
]);
