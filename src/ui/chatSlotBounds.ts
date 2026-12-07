/**
 * Where an embedded browser (or a bot's mini computer shell) may be placed in
 * the chat layout. Kept out of BotCoworkers so the mini computer's own window
 * can compute its slot without importing the whole chat UI back.
 */
import type { WebAppBounds } from "../lib/tauriBridge";

/**
 * The biggest free rectangle an element may occupy: inside the thread pane,
 * never over the neighboring panels that own that space.
 */
export function screenBounds(el: HTMLElement, coverAll = false): WebAppBounds | null {
  const rect = el.getBoundingClientRect();
  let x = Math.max(0, rect.left);
  let y = Math.max(0, rect.top);
  let right = Math.min(rect.right, window.innerWidth);
  let bottom = Math.min(rect.bottom, window.innerHeight);
  if (!coverAll) {
    if (!el.closest("[data-pane=thread]")) {
      const thread = document.querySelector("[data-pane=thread]");
      if (thread) {
        const edge = thread.getBoundingClientRect().right + 8;
        if (x < edge) x = edge;
      }
    }
    for (const selector of [
      ".page-col",
      "[data-edge-rail]",
      "[data-jobs-panel]",
      "[data-copy-panel]",
      "[data-plugin-panel]",
      ".chat-side",
      ".preview-col",
    ]) {
      const neighbor = document.querySelector(selector);
      if (!neighbor || neighbor.contains(el)) continue;
      const edge = neighbor.getBoundingClientRect().left;
      if (edge > x + 8 && right > edge) right = edge;
    }
  }
  const width = right - x;
  const height = bottom - y;
  if (width < 8 || height < 8) return null;
  return { x, y, width, height };
}

/** The slot for a bot's mini computer browser area, docked in the chat. */
export function miniComputerBounds(el: HTMLElement): WebAppBounds | null {
  return screenBounds(el);
}