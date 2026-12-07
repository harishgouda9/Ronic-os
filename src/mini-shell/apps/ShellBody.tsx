import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Folder, Globe, Monitor, Moon, SquareTerminal, Sun } from "lucide-react";
import { ipc, errorMessage, isTauri, useHumanTakeover } from "../ipc";
import type { MiniComputerEvent, ShellBoot, ShellState } from "../types";
import { DesktopView } from "./DesktopView";
import { FilesApp } from "./FilesApp";
import { ChromeApp } from "./ChromeApp";
import { TerminalApp } from "./TerminalApp";
import { MiniShellErrorBoundary } from "../ErrorBoundary";
import { AppWindow } from "./AppWindow";
import { chromeUrlToShow, windowOrigin, windowSize } from "../windowLayout";
import { miniComputerBounds } from "../../ui/chatSlotBounds";

export type ShellAppId = "desktop" | "files" | "chrome" | "terminal";

const APPS: { id: ShellAppId; label: string; icon: typeof Globe }[] = [
  { id: "desktop", label: "Desktop", icon: Monitor },
  { id: "files", label: "Files", icon: Folder },
  { id: "chrome", label: "Chrome", icon: Globe },
  { id: "terminal", label: "Terminal", icon: SquareTerminal },
];

const WINDOW_APPS = APPS.filter((app) => app.id !== "desktop");

const DEFAULT_SIZES: Record<string, { w: number; h: number }> = {
  files: { w: 560, h: 380 },
  chrome: { w: 640, h: 430 },
  terminal: { w: 520, h: 320 },
};

const EMPTY_SHELL: ShellState = { app: "desktop", tabs: [], activeTab: "", chromeVisible: false, content: [0, 0, 0, 0], history: [] };

interface WindowState {
  x: number;
  y: number;
  w: number;
  h: number;
  z: number;
  minimized: boolean;
  maximized: boolean;
}

type Windows = Record<string, WindowState>;

const THEME_KEY = "ronic-mini-theme";

export type MiniTheme = "light" | "dark";

export function readStoredTheme(): MiniTheme {
  try {
    const stored = localStorage.getItem(THEME_KEY);
    return stored === "dark" ? "dark" : "light";
  } catch {
    return "light";
  }
}

function storeTheme(theme: MiniTheme) {
  try {
    localStorage.setItem(THEME_KEY, theme);
  } catch {
    /* ignore */
  }
}

/**
 * The mini computer's desktop: wallpaper, app windows with real title bars, a
 * taskbar with a Start menu and a clock. Rust stays the source of truth for
 * tabs and for which app is in front — this shell is the view of that state,
 * so the standalone window and the chat dock's panel behave identically.
 */
export function ShellBody({
  boot,
  shell,
  onSwitchApp,
  compact = false,
  theme,
  onToggleTheme,
}: {
  boot: ShellBoot;
  shell: ShellState | null;
  onSwitchApp: (app: ShellAppId) => void;
  compact?: boolean;
  theme: MiniTheme;
  onToggleTheme: () => void;
}) {
  const [windows, setWindows] = useState<Windows>({});
  const [front, setFront] = useState<string | null>(null);
  const [startOpen, setStartOpen] = useState(false);
  const [clock, setClock] = useState(() => new Date());
  const [area, setArea] = useState({ w: 960, h: 560 });
  const stageRef = useRef<HTMLDivElement | null>(null);
  const pageAreaRef = useRef<HTMLDivElement | null>(null);
  const zRef = useRef(10);
  const takeover = useHumanTakeover(boot.botId);
  const rustApp = shell?.app ?? "desktop";

  // The desktop area sizes the windows — measure it, never guess.
  useLayoutEffect(() => {
    const el = stageRef.current;
    if (!el) return;
    const measure = () => setArea({ w: el.clientWidth || 960, h: el.clientHeight || 560 });
    measure();
    const observer = typeof ResizeObserver !== "undefined" ? new ResizeObserver(measure) : null;
    observer?.observe(el);
    window.addEventListener("resize", measure);
    return () => {
      observer?.disconnect();
      window.removeEventListener("resize", measure);
    };
  }, []);

  useEffect(() => {
    const tick = window.setInterval(() => setClock(new Date()), 30_000);
    return () => window.clearInterval(tick);
  }, []);

  // Clicking anywhere but the menu or its button closes it.
  useEffect(() => {
    if (!startOpen) return;
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target as HTMLElement | null;
      if (target?.closest(".msh-start-menu, .msh-start")) return;
      setStartOpen(false);
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") setStartOpen(false);
    };
    document.addEventListener("pointerdown", onPointerDown, true);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown, true);
      document.removeEventListener("keydown", onKey);
    };
  }, [startOpen]);

  const openWindow = useCallback(
    (id: ShellAppId) => {
      if (id === "desktop") {
        onSwitchApp("desktop");
        return;
      }
      const z = ++zRef.current;
      setWindows((prev) => {
        if (prev[id]) return { ...prev, [id]: { ...prev[id], minimized: false, z } };
        const size = windowSize(id, area, DEFAULT_SIZES);
        const origin = windowOrigin(Object.keys(prev).length, area, size);
        // Dock Chrome fills the panel so the page is not a small window on the welcome card.
        const maximized = compact && id === "chrome";
        return { ...prev, [id]: { x: origin.x, y: origin.y, w: size.w, h: size.h, z, minimized: false, maximized } };
      });
      setFront(id);
      setStartOpen(false);
      onSwitchApp(id);
    },
    [area, compact, onSwitchApp],
  );

  const focusWindow = useCallback(
    (id: string) => {
      setWindows((prev) => (prev[id] ? { ...prev, [id]: { ...prev[id], minimized: false, z: ++zRef.current } } : prev));
      setFront(id);
      onSwitchApp(id as ShellAppId);
    },
    [onSwitchApp],
  );

  const closeWindow = useCallback(
    (id: string) => {
      setWindows((prev) => {
        const next = { ...prev };
        delete next[id];
        return next;
      });
      setFront((prev) => (prev === id ? null : prev));
      if (front === id) onSwitchApp("desktop");
    },
    [front, onSwitchApp],
  );

  const minimizeWindow = useCallback(
    (id: string) => {
      setWindows((prev) => ({ ...prev, [id]: { ...prev[id], minimized: true } }));
      if (front === id) {
        setFront(null);
        onSwitchApp("desktop");
      }
    },
    [front, onSwitchApp],
  );

  const showDesktop = useCallback(() => {
    setWindows((prev) => {
      const next: Windows = {};
      for (const [id, win] of Object.entries(prev)) next[id] = { ...win, minimized: true };
      return next;
    });
    setFront(null);
    setStartOpen(false);
    onSwitchApp("desktop");
  }, [onSwitchApp]);

  const moveWindow = useCallback((id: string, x: number, y: number) => {
    setWindows((prev) => ({ ...prev, [id]: { ...prev[id], x, y } }));
  }, []);

  const resizeWindow = useCallback((id: string, w: number, h: number) => {
    setWindows((prev) => ({ ...prev, [id]: { ...prev[id], w, h } }));
  }, []);

  const toggleMax = useCallback((id: string) => {
    setWindows((prev) => ({ ...prev, [id]: { ...prev[id], maximized: !prev[id].maximized } }));
    setFront(id);
  }, []);

  // Rust drives the front app too (the agent's computer_shell), so an agent
  // opening "files" opens or focuses the Files window here.
  const prevRustAppRef = useRef<string>("");
  useEffect(() => {
    const prevRust = prevRustAppRef.current;
    prevRustAppRef.current = rustApp;
    if (rustApp === "desktop") return;
    if (windows[rustApp] && rustApp === prevRust && !windows[rustApp].minimized && front === rustApp) return;
    if (rustApp !== prevRust || !windows[rustApp]) {
      openWindow(rustApp);
    }
  }, [front, rustApp, windows, openWindow]);

  const chromeOpen = Boolean(windows.chrome);
  const chromeFront = chromeOpen && !windows.chrome?.minimized && front === "chrome";
  const prevChromeFrontRef = useRef(chromeFront);
  // Rust decides whether the browser page is visible from `chrome_visible`,
  // which only `set_app` flips. Without this, a window that leaves Chrome in
  // front (closing the expanded window, or the dock taking the browser back)
  // keeps the page hidden while it keeps playing — audio with no video.
  useEffect(() => {
    const wasChromeFront = prevChromeFrontRef.current;
    prevChromeFrontRef.current = chromeFront;
    if (chromeFront && rustApp !== "chrome") onSwitchApp("chrome");
    else if (!chromeFront && rustApp === "chrome") {
      // Wait for openWindow("chrome") to create/focus the window instead of
      // flipping Rust back to "desktop" and hushing Chrome mid-mount.
      if (!chromeOpen) return;
      if (!wasChromeFront) return;
      onSwitchApp(front && front !== "chrome" ? (front as ShellAppId) : "desktop");
    }
  }, [chromeFront, chromeOpen, front, onSwitchApp, rustApp]);
  // Keyed on the URL so a later render does not pop a window the user minimized.
  const shownUrl = chromeUrlToShow(rustApp, shell?.tabs ?? [], shell?.activeTab ?? "");
  const openWindowRef = useRef(openWindow);
  openWindowRef.current = openWindow;
  useEffect(() => {
    if (!shownUrl) return;
    openWindowRef.current("chrome");
  }, [shownUrl]);

  // Keep Rust's chrome slot in step with where the Chrome window's page area
  // actually is — drag, resize, dock scroll, tab strip growth.
  const reportLayout = useCallback(() => {
    const el = pageAreaRef.current;
    if (!el) return;
    const rect = el.getBoundingClientRect();
    const bounds = compact
      ? miniComputerBounds(el)
      : rect.width > 1 && rect.height > 1
        ? { x: rect.left, y: rect.top, width: rect.width, height: rect.height }
        : null;
    void ipc
      .layout(bounds?.x ?? 0, bounds?.y ?? 0, bounds?.width ?? 0, bounds?.height ?? 0, compact ? boot.botId : undefined, Boolean(bounds))
      .catch(() => {});
  }, [boot.botId, compact]);

  useEffect(() => {
    if (!compact) return;
    return () => {
      void ipc.layout(0, 0, 0, 0, boot.botId, false).catch(() => {});
    };
  }, [boot.botId, compact]);

  const chromeGeometry = windows.chrome ? JSON.stringify(windows.chrome) : "closed";
  useEffect(() => {
    const el = pageAreaRef.current;
    if (!chromeFront) {
      // Rust hides the webview; report an empty slot so nothing floats.
      void ipc.layout(0, 0, 0, 0, compact ? boot.botId : undefined, false).catch(() => {});
      return;
    }
    const frame = requestAnimationFrame(reportLayout);
    const observer = el && typeof ResizeObserver !== "undefined" ? new ResizeObserver(() => reportLayout()) : null;
    if (el && observer) observer.observe(el);
    const parent = el?.closest(".chat-layout, .chat-grid");
    if (parent && observer) observer.observe(parent);
    const scroller = el?.closest(".computer-dock")?.querySelector(".computer-dock-scroll");
    scroller?.addEventListener("scroll", reportLayout, { passive: true });
    document.addEventListener("scroll", reportLayout, true);
    window.addEventListener("resize", reportLayout);
    window.addEventListener("blur", reportLayout);
    window.addEventListener("focus", reportLayout);
    document.addEventListener("visibilitychange", reportLayout);
    return () => {
      cancelAnimationFrame(frame);
      scroller?.removeEventListener("scroll", reportLayout);
      document.removeEventListener("scroll", reportLayout, true);
      window.removeEventListener("resize", reportLayout);
      window.removeEventListener("blur", reportLayout);
      window.removeEventListener("focus", reportLayout);
      document.removeEventListener("visibilitychange", reportLayout);
      observer?.disconnect();
    };
  }, [boot.botId, chromeFront, chromeGeometry, compact, front, reportLayout, shell, shell?.tabs.length]);

  useEffect(() => {
    if (compact) return; // embedded in chat: no global keyboard takeover
    const onKey = (event: KeyboardEvent) => {
      if (!event.ctrlKey || event.altKey || event.metaKey) return;
      const index = ["1", "2", "3", "4"].indexOf(event.key);
      if (index >= 0) {
        event.preventDefault();
        openWindow(APPS[index].id);
        return;
      }
      if (event.key.toLowerCase() === "t" && (shell?.app === "chrome" || chromeOpen)) {
        event.preventDefault();
        if (!chromeOpen) openWindow("chrome");
        else void ipc.openTab("https://www.google.com", boot.botId).catch(() => {});
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [boot.botId, chromeOpen, compact, openWindow, shell?.app]);

  const openCount = Object.keys(windows).length;

  return (
    <div className={`msh-root ${theme === "dark" ? "msh-dark" : ""} ${compact ? "msh-compact" : ""}`}>
      {takeover ? (
        <div className="msh-takeover" role="status">
          <span aria-hidden>🖐️</span> You are driving this computer — the bot&rsquo;s drivers are paused until you hand it back
          from the studio.
        </div>
      ) : null}
      <div className="msh-desktop" ref={stageRef}>
        <DesktopView boot={boot} onOpen={openWindow} />
        <MiniShellErrorBoundary fallbackTitle="Desktop view failed to load">
          {WINDOW_APPS.map((app) => {
            const win = windows[app.id];
            if (!win) return null;
            const isFront = front === app.id && !win.minimized;
            const tabs = app.id === "chrome" ? shell?.tabs.length ?? 0 : 0;
            return (
              <AppWindow
                key={app.id}
                title={tabs > 0 ? `${app.label} — ${tabs} tab${tabs === 1 ? "" : "s"}` : app.label}
                icon={<app.icon size={12} aria-hidden />}
                x={win.x}
                y={win.y}
                w={win.w}
                h={win.h}
                z={win.z}
                active={isFront}
                minimized={win.minimized}
                maximized={win.maximized}
                area={area}
                onFocus={() => focusWindow(app.id)}
                onClose={() => closeWindow(app.id)}
                onMinimize={() => minimizeWindow(app.id)}
                onToggleMax={() => toggleMax(app.id)}
                onMove={(x, y) => moveWindow(app.id, x, y)}
                onResize={(w, h) => resizeWindow(app.id, w, h)}
              >
                {app.id === "files" ? <FilesApp boot={boot} active={isFront} compact={compact} /> : null}
                {app.id === "chrome" ? (
                  <ChromeApp
                    boot={boot}
                    shell={shell ?? EMPTY_SHELL}
                    pageAreaRef={pageAreaRef}
                    compact={compact}
                    expanded={compact && shell?.expanded === true}
                  />
                ) : null}
                {app.id === "terminal" ? <TerminalApp boot={boot} active={isFront} /> : null}
              </AppWindow>
            );
          })}
        </MiniShellErrorBoundary>
      </div>

      {/* Lives outside the taskbar: the taskbar clips its own content to one line. */}
      {startOpen ? (
        <div className="msh-start-menu" role="menu" aria-label="Applications">
          {WINDOW_APPS.map((app) => (
            <button
              key={app.id}
              type="button"
              role="menuitem"
              className="msh-start-row"
              onClick={() => (windows[app.id] ? focusWindow(app.id) : openWindow(app.id))}
            >
              <app.icon size={13} aria-hidden />
              <span>{app.label}</span>
              <span className="msh-start-hint">{windows[app.id] ? "open" : "launch"}</span>
            </button>
          ))}
          <button type="button" role="menuitem" className="msh-start-row" onClick={showDesktop}>
            <Monitor size={13} aria-hidden />
            <span>Show desktop</span>
          </button>
        </div>
      ) : null}

      <nav className="msh-taskbar" aria-label="Mini computer taskbar">
        <button
          type="button"
          className={`msh-start ${startOpen ? "on" : ""}`}
          aria-expanded={startOpen}
          aria-haspopup="menu"
          onClick={() => setStartOpen((open) => !open)}
        >
          <span className="msh-dot" aria-hidden />
          Start
        </button>
        <div className="msh-taskbar-apps" role="tablist" aria-label="Open windows">
          {WINDOW_APPS.map((app) => {
            const win = windows[app.id];
            if (!win) return null;
            const isFront = front === app.id && !win.minimized;
            return (
              <button
                key={app.id}
                role="tab"
                aria-selected={isFront}
                className={`msh-taskbar-app ${isFront ? "on" : ""} ${win.minimized ? "min" : ""}`}
                onClick={() => (isFront ? minimizeWindow(app.id) : focusWindow(app.id))}
                title={`${app.label} (Ctrl+${APPS.indexOf(app) + 1})`}
              >
                <app.icon size={13} aria-hidden />
                <span className="msh-taskbar-app-label">{app.label}</span>
              </button>
            );
          })}
        </div>
        <span className="msh-taskbar-bot" title={boot.workspacePath}>
          <span className="msh-dot" aria-hidden />
          {boot.botHandle}
        </span>
        <button
          type="button"
          className="msh-tool theme-btn"
          onClick={onToggleTheme}
          title={theme === "light" ? "Switch to dark" : "Switch to light"}
          aria-label={theme === "light" ? "Switch to dark theme" : "Switch to light theme"}
        >
          {theme === "light" ? <Moon size={12} aria-hidden /> : <Sun size={12} aria-hidden />}
        </button>
        <span
          className="msh-taskbar-pill"
          title={
            takeover
              ? "A human is driving this computer — the bot's drivers are paused"
              : "The bot drives this window with synthetic DOM events — your mouse is never touched"
          }
        >
          {takeover ? "Human driving · bot paused" : "Isolated · zero OS mouse theft"}
        </span>
        <span className="msh-clock">{clock.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" })}</span>
        <span className="msh-taskbar-count" title={`${openCount} window${openCount === 1 ? "" : "s"} open`}>
          {openCount}
        </span>
      </nav>
    </div>
  );
}

/** Subscribes to the bot's mini computer state events; returns a cleanup fn. */
export function useShellEvents(botId: string | undefined, setShell: (next: ShellState) => void) {
  useEffect(() => {
    if (!botId) return;
    let alive = true;
    if (isTauri()) {
      let unlistenFn: (() => void) | null = null;
      void import("@tauri-apps/api/event").then(({ listen }) => {
        if (!alive) return;
        void listen<MiniComputerEvent>("ronic://mini-computer", (event) => {
          if (!alive) return;
          const payload = event.payload;
          if (!payload || payload.botId !== botId) return;
          if (payload.shell) setShell(payload.shell);
        }).then((fn) => {
          if (alive) unlistenFn = fn;
          else fn();
        });
      });
      return () => {
        alive = false;
        unlistenFn?.();
      };
    } else {
      const onCustom = (event: Event) => {
        if (!alive) return;
        const custom = event as CustomEvent<{ botId: string; shell: ShellState }>;
        if (custom.detail?.botId === botId && custom.detail.shell) {
          setShell(custom.detail.shell);
        }
      };
      window.addEventListener("ronic-mini-computer", onCustom);
      return () => {
        alive = false;
        window.removeEventListener("ronic-mini-computer", onCustom);
      };
    }
  }, [botId, setShell]);
}

export function useMiniTheme(): [MiniTheme, () => void] {
  const [theme, setTheme] = useState<MiniTheme>(() => readStoredTheme());
  const toggle = useCallback(() => {
    setTheme((current) => {
      const next: MiniTheme = current === "light" ? "dark" : "light";
      storeTheme(next);
      return next;
    });
  }, []);
  return [theme, toggle];
}

export { errorMessage };