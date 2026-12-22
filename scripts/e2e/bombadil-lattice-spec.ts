import { always, type Formula } from "@antithesishq/bombadil";
import { actions, extract, weighted, type Action } from "@antithesishq/bombadil/browser";
export {
  noHttpErrorCodes,
  noUncaughtExceptions,
  noUnhandledPromiseRejections,
  noConsoleErrors,
} from "@antithesishq/bombadil/browser/defaults/properties";

// Custom Lattice DOM server-error & TUI-crash detector evaluated on every Bombadil state
const serverErrorText = extract((state) => {
  const txt = (state.document.body?.innerText || "").slice(0, 12000);
  const m = txt.match(
    /(Internal Server Error|502 Bad Gateway|503 Service Unavailable|504 Gateway Timeout|Could not attach live TUI|Application error:|Something went wrong)/i,
  );
  return m ? m[0] : "";
});

export const noServerErrorBanners: Formula = always(
  () => serverErrorText.current === "",
);

// Non-destructive high-coverage clicker: clicks every navigation button, link, tab, workspace,
// pane, machine tab, DAG view, Trace view, Usage popover, Agents panel, File explorer, and submenu
// while strictly excluding ALL destructive, device-revocation, machine-removal, policy-mutation,
// update/restart, and session-closing actions (by BOTH label AND DOM attribute/class).
const DESTRUCTIVE_RE =
  /\b(revoke|remove|delete|uninstall|force close|close workspace|close tab|close pane|pane actions|more options|manage workspace|manage tab|spawn agent|new agent|start agent|add agent|open agent|insert path|paste path|update now|apply update|check for updates|restart|shutdown|stop server|logout|sign out|reset|clear all|master switch|disconnect|reconnect|new workspace|new tab|new pane|new shell|new folder|new file|add tab|add pane|add workspace|split|launch|upload|paste into terminal|attach image|rename|create|enrolled devices|active viewers|devices|policies|policy|cancel run|kill|stop|terminate|pause|resume|add computer|add machine|enroll|pair|mTLS|derp|token|key|copy|codex|agy|claude|grok|opencode|command palette|quick switcher)\b|^\+$|^[×✕]$|⌘K/i;

const safeClickables = extract((state) => {
  const win = state.window;
  const doc = state.document;
  const selectors = [
    "button",
    "a[href]",
    "[role='button']",
    "[role='tab']",
    "[role='menuitem']",
    "summary",
    "[aria-haspopup]",
  ].join(",");
  const els = Array.from(doc.querySelectorAll(selectors));
  const out: Array<{ name: string; tag: string; x: number; y: number }> = [];
  for (const el of els) {
    const htmlEl = el as HTMLElement;
    if ((htmlEl as HTMLButtonElement).disabled) continue;
    if (htmlEl.getAttribute("aria-disabled") === "true") continue;
    // Hard-block any destructive data-* attributes or danger/red styled buttons
    if (
      htmlEl.hasAttribute("data-revoke-device") ||
      htmlEl.hasAttribute("data-remove-machine") ||
      htmlEl.hasAttribute("data-delete-machine") ||
      htmlEl.hasAttribute("data-reset-policy") ||
      htmlEl.hasAttribute("data-force-close") ||
      htmlEl.hasAttribute("data-pane-close-btn") ||
      htmlEl.hasAttribute("data-insert-path") ||
      htmlEl.hasAttribute("data-launch-harness") ||
      htmlEl.closest("[data-devices-modal], [data-destructive], [data-command-palette], [data-file-explorer]")
    ) {
      continue;
    }
    const cls = String(htmlEl.className || "");
    if (/\b(danger|destructive|text-red-|bg-red-|border-red-|text-rose-|bg-rose-)/i.test(cls)) {
      continue;
    }
    const style = win.getComputedStyle(htmlEl);
    if (style.display === "none" || style.visibility === "hidden" || style.pointerEvents === "none") {
      continue;
    }
    const label = (
      htmlEl.getAttribute("aria-label") ||
      htmlEl.getAttribute("title") ||
      htmlEl.textContent ||
      ""
    )
      .replace(/\s+/g, " ")
      .trim();
    // Skip unlabelled icon-only buttons in top-right pane header bar (x > win.innerWidth - 180, y < 56) or sidebar '+' icon buttons
    if (!label) continue;
    if (DESTRUCTIVE_RE.test(label)) continue;
    // Never click `CLN N` / enrolled-device pill in top bar
    if (/^CLN\s*\d*$/i.test(label)) continue;
    // Skip tiny close 'x' buttons inside tabs/panes that have no accessible label or only "Close"
    if (/^close$/i.test(label) && !htmlEl.closest("[role='dialog'], .modal")) continue;
    const rect = htmlEl.getBoundingClientRect();
    if (
      rect.width >= 8 &&
      rect.height >= 8 &&
      rect.left >= 0 &&
      rect.top >= 0 &&
      rect.right <= win.innerWidth &&
      rect.bottom <= win.innerHeight
    ) {
      out.push({
        name: (label || htmlEl.tagName.toLowerCase()).slice(0, 72),
        tag: htmlEl.tagName.toLowerCase(),
        x: Math.round(rect.left + rect.width / 2),
        y: Math.round(rect.top + rect.height / 2),
      });
    }
  }
  return out.slice(0, 120);
});

const clickEverySafeElement = actions(() => {
  const items = safeClickables.current || [];
  const res: Action[] = items.map((it) => ({
    Click: {
      fingerprint: {
        accessible_name: it.name,
        tag: it.tag,
        text_content: it.name,
      },
      point: { x: it.x, y: it.y },
    },
  }));
  return res;
});

const pressEscapeToCloseMenus = actions(() => [{ PressKey: { code: 27 } }]);

export const generators = weighted([
  [20, clickEverySafeElement],
  [1, pressEscapeToCloseMenus],
]);
