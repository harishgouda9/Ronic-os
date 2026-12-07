/**
 * Window placement for the mini computer's desktop.
 *
 * Kept separate from the shell component so the geometry is testable without
 * pulling in React, and because it has a real edge: a window wider than the
 * desktop must still land inside it.
 */

export interface DesktopArea {
  w: number;
  h: number;
}

export interface WindowSize {
  w: number;
  h: number;
}

/** Left/top for a new window: clear of the desktop plaque, never off the edge. */
export function windowOrigin(index: number, area: DesktopArea, size: WindowSize): { x: number; y: number } {
  // 6px of breathing room from each edge, even when the window nearly fills it.
  const roomX = Math.max(6, area.w - size.w - 6);
  const roomY = Math.max(6, area.h - size.h - 6);
  return {
    x: Math.min(Math.max(150, 150 + index * 26), roomX),
    y: Math.min(Math.max(30, 34 + index * 24), roomY),
  };
}

/** A window is never smaller than this, on a dock panel or a full window. */
export const MIN_WINDOW_W = 300;
export const MIN_WINDOW_H = 180;

/** Size a new window should open at inside this desktop area. */
export function windowSize(id: string, area: DesktopArea, defaults: Record<string, WindowSize>): WindowSize {
  const size = defaults[id] ?? { w: 520, h: 340 };
  return {
    w: Math.min(size.w, Math.max(MIN_WINDOW_W, area.w - 12)),
    h: Math.min(size.h, Math.max(MIN_WINDOW_H, area.h - 12)),
  };
}

/** The page Rust is showing in Chrome, or "" when Chrome should stay in the background. */
export function chromeUrlToShow(app: string, tabs: { id: string; url: string }[], activeTab: string): string {
  if (app !== "chrome") return "";
  const url = tabs.find((tab) => tab.id === activeTab)?.url ?? "";
  return /^https?:\/\//i.test(url) ? url : "";
}