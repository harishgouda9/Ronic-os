import { useCallback, useEffect, useRef, useState } from "react";
import { ExternalLink, RefreshCw } from "lucide-react";
import { ipc, errorMessage, isTauri } from "../mini-shell/ipc";
import type { ShellBoot, ShellState } from "../mini-shell/types";
import { ShellBody, useMiniTheme, useShellEvents } from "../mini-shell/apps/ShellBody";
import { MiniShellErrorBoundary } from "./ErrorBoundary";

/**
 * The bot's mini computer, embedded in the chat dock. Runs inside the MAIN
 * webview and addresses the inspected bot explicitly (botId), so it controls
 * exactly that bot's isolated computer. Its live Chrome webview is positioned
 * over this panel until the user explicitly expands it into a floating window.
 */
export function MiniComputerPanel({ botId, botHandle }: { botId: string; botHandle: string }) {
  const [boot, setBoot] = useState<ShellBoot | null>(null);
  const [shell, setShell] = useState<ShellState | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [theme, toggleTheme] = useMiniTheme();
  // A shell event that lands while boot is in flight is newer than boot's snapshot.
  const seen = useRef(0);
  const applyShell = useCallback((next: ShellState) => {
    seen.current += 1;
    setShell(next);
  }, []);

  const refresh = () => {
    setBusy(true);
    ipc
      .boot(botId)
      .then((info) => {
        seen.current += 1;
        setBoot({ ...info, botHandle });
        setShell(info.shell);
        setError(null);
      })
      .catch((e) => setError(errorMessage(e)))
      .finally(() => setBusy(false));
  };

  useEffect(() => {
    setBoot(null);
    setShell(null);
    setError(null);
  }, [botId]);

  useEffect(() => {
    let alive = true;
    const at = seen.current;
    ipc
      .boot(botId)
      .then((info) => {
        if (!alive) return;
        setBoot({ ...info, botHandle });
        setShell((current) => (seen.current !== at && current ? current : info.shell));
      })
      .catch((e) => {
        if (alive) setError(errorMessage(e));
      });
    return () => {
      alive = false;
    };
  }, [botId, botHandle]);

  useShellEvents(botId, applyShell);

  const spawnWindow = async () => {
    setBusy(true);
    try {
      if (isTauri()) {
        const { invoke } = await import("@tauri-apps/api/core");
        await invoke("spawn_bot_mini_computer_window", {
          botId,
          botHandle,
          initialUrl: "",
          alwaysOnTop: false,
        });
      } else {
        window.open("/mini-shell.html", `ronic_mini_comp_${botId}`, "width=980,height=660,resizable=yes");
      }
      setError(null);
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setBusy(false);
    }
  };

  const switchApp = (app: ShellState["app"]) => {
    setShell((prev) => (prev ? { ...prev, app } : prev));
    void ipc.setApp(app, botId).catch((e) => setError(errorMessage(e)));
  };

  if (error && !boot) {
    return (
      <div className="stack" style={{ padding: 12 }}>
        <p className="muted">This mini computer could not start.</p>
        <p className="msh-error">{error}</p>
        <button type="button" className="btn small" onClick={refresh}>Try again</button>
      </div>
    );
  }
  if (!boot || !shell) {
    return (
      <div className="stack" style={{ padding: 12 }}>
        <p className="muted">Starting {botHandle}&rsquo;s mini computer…</p>
      </div>
    );
  }

  return (
    <div className={`msh-root ${theme === "dark" ? "msh-dark" : ""} msh-compact`} style={{ minHeight: 0 }}>
      <div className="msh-panel-head">
        <span className="msh-panel-title">
          {botHandle}&rsquo;s computer — {shell.tabs.length} tab{shell.tabs.length === 1 ? "" : "s"}
        </span>
        <button type="button" className="msh-tool" title="Refresh" aria-label="Refresh" onClick={refresh}>
          <RefreshCw size={12} aria-hidden className={busy ? "msh-spin" : ""} />
        </button>
        <button
          type="button"
          className="msh-tool"
          title="Expand mini computer into a separate window"
          aria-label="Expand mini computer"
          onClick={() => void spawnWindow()}
        >
          <ExternalLink size={12} aria-hidden />
        </button>
      </div>
      <MiniShellErrorBoundary fallbackTitle={`${botHandle}’s desktop view could not render`}>
        <ShellBody boot={boot} shell={shell} onSwitchApp={switchApp} compact theme={theme} onToggleTheme={toggleTheme} />
      </MiniShellErrorBoundary>
      {error ? (
        <div className="msh-toast" role="status" onClick={() => setError(null)}>
          {error}
        </div>
      ) : null}
    </div>
  );
}
