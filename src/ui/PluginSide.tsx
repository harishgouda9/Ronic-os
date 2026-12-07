import { useState } from "react";
import { CheckSquare, FileText, X, type LucideIcon } from "lucide-react";
import { validWebUrl } from "../kernel/customApps";
import { paneMark } from "../kernel/pluginScreen";
import type { PluginPackage } from "../types";
import { AppLogo } from "./appLogos";

const NAMED_ICONS: Record<string, LucideIcon> = { FileText, CheckSquare };

export function PluginRailMark({ plugin, size = 18 }: { plugin: PluginPackage; size?: number }) {
  const mark = paneMark(plugin);
  const [broken, setBroken] = useState(false);
  const icon = mark.icon;
  const Named = NAMED_ICONS[icon];
  if (Named) return <Named size={size} aria-hidden="true" />;
  if (icon && /^https?:\/\//i.test(icon) && !broken) {
    return <img className="plugin-rail-icon" src={icon} alt="" width={size} height={size} onError={() => setBroken(true)} />;
  }
  if (icon && !/[A-Za-z]/.test(icon) && !icon.includes("://")) {
    return <span className="plugin-rail-emoji" aria-hidden="true">{icon}</span>;
  }
  const page = validWebUrl(mark.target) || "";
  return <AppLogo id={plugin.id} name={mark.label || plugin.name} url={page} size={size} />;
}

export function PluginSide({ plugin, onClose }: { plugin: PluginPackage | null; onClose: () => void }) {
  if (!plugin) return null;
  const panes = plugin.desktop.filter((bit) => bit.kind === "pane");
  if (!panes.length) return null;
  const page = panes.map((bit) => validWebUrl(bit.target)).find(Boolean) || "";
  const title = panes[0]?.label || plugin.name;
  return (
    <aside className="jobs-panel" data-plugin-panel style={{ width: 320 }}>
      <div className="pane-h">
        <PluginRailMark plugin={plugin} size={22} />
        <strong>{title}</strong>
        <button type="button" className="screen-x" aria-label={`Close ${plugin.name}`} onClick={onClose}><X size={16} /></button>
      </div>
      {page ? (
        <iframe className="plugin-page" title={title} src={page} sandbox="allow-scripts allow-forms allow-same-origin allow-popups" />
      ) : (
        <div className="pane-b stack">
          <p className="muted">{plugin.name}</p>
          {panes.map((bit) => (
            <article key={`${bit.label}-${bit.target}`} className="tool-card stack">
              <strong>{bit.label}</strong>
              {bit.target ? <span className="muted">{bit.target}</span> : <span className="muted">Side screen</span>}
            </article>
          ))}
          <p className="muted">{plugin.tools.length ? `Tools: ${plugin.tools.map((tool) => tool.name).filter(Boolean).join(", ")}` : "No tools on this screen."}</p>
        </div>
      )}
    </aside>
  );
}
