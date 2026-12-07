import { useRef, type ReactNode } from "react";
import { Minus, Square, X } from "lucide-react";

const MIN_W = 300;
const MIN_H = 180;

/**
 * One app window on the mini computer's desktop: a title bar the user can drag,
 * a resize grip, and minimize/maximize/close. The mini shell is a desktop, not
 * a full-screen page — this is the frame that makes it read as a computer.
 */
export function AppWindow({
  title,
  icon,
  x,
  y,
  w,
  h,
  z,
  active,
  minimized,
  maximized,
  area,
  onFocus,
  onClose,
  onMinimize,
  onToggleMax,
  onMove,
  onResize,
  children,
}: {
  title: string;
  icon: ReactNode;
  x: number;
  y: number;
  w: number;
  h: number;
  z: number;
  active: boolean;
  minimized: boolean;
  maximized: boolean;
  area: { w: number; h: number };
  onFocus: () => void;
  onClose: () => void;
  onMinimize: () => void;
  onToggleMax: () => void;
  onMove: (x: number, y: number) => void;
  onResize: (w: number, h: number) => void;
  children: ReactNode;
}) {
  const drag = useRef<{ dx: number; dy: number } | null>(null);
  const sizing = useRef<{ x: number; y: number } | null>(null);

  const startDrag = (event: React.PointerEvent) => {
    if (maximized || (event.target as HTMLElement).closest("button")) return;
    onFocus();
    drag.current = { dx: event.clientX - x, dy: event.clientY - y };
    (event.currentTarget as HTMLElement).setPointerCapture(event.pointerId);
  };

  const startResize = (event: React.PointerEvent) => {
    if (maximized) return;
    onFocus();
    sizing.current = { x: event.clientX, y: event.clientY };
    (event.currentTarget as HTMLElement).setPointerCapture(event.pointerId);
  };

  const onPointerMove = (event: React.PointerEvent) => {
    if (drag.current) {
      onMove(clamp(event.clientX - drag.current.dx, 0, Math.max(0, area.w - w)), clamp(event.clientY - drag.current.dy, 0, Math.max(0, area.h - h)));
      return;
    }
    if (sizing.current) {
      onResize(clamp(w + event.clientX - sizing.current.x, MIN_W, area.w), clamp(h + event.clientY - sizing.current.y, MIN_H, area.h));
    }
  };

  const onPointerUp = (event: React.PointerEvent) => {
    drag.current = null;
    sizing.current = null;
    (event.currentTarget as HTMLElement).releasePointerCapture?.(event.pointerId);
  };

  return (
    <div
      className={`msh-win ${active ? "on" : ""} ${minimized ? "min" : ""} ${maximized ? "max" : ""}`}
      style={{ left: maximized ? 0 : x, top: maximized ? 0 : y, width: maximized ? "100%" : w, height: maximized ? "100%" : h, zIndex: z }}
      onPointerDown={onFocus}
    >
      <div
        className="msh-win-bar"
        onPointerDown={startDrag}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerUp}
        onDoubleClick={onToggleMax}
        title={`${title} — drag to move, double-click to maximize`}
      >
        <span className="msh-win-icon" aria-hidden>
          {icon}
        </span>
        <span className="msh-win-title">{title}</span>
        <span className="msh-win-btns">
          <button type="button" className="msh-win-btn" aria-label={`Minimize ${title}`} onClick={onMinimize}>
            <Minus size={11} aria-hidden />
          </button>
          <button type="button" className="msh-win-btn" aria-label={`${maximized ? "Restore" : "Maximize"} ${title}`} onClick={onToggleMax}>
            <Square size={9} aria-hidden />
          </button>
          <button type="button" className="msh-win-btn close" aria-label={`Close ${title}`} onClick={onClose}>
            <X size={11} aria-hidden />
          </button>
        </span>
      </div>
      <div className="msh-win-body">{children}</div>
      {maximized ? null : (
        <div className="msh-win-grip" onPointerDown={startResize} onPointerMove={onPointerMove} onPointerUp={onPointerUp} aria-hidden />
      )}
    </div>
  );
}

function clamp(value: number, min: number, max: number) {
  return Math.min(Math.max(value, min), Math.min(10_000, Math.max(min, max)));
}