import { useEffect, useMemo, useState, type ReactNode } from "react";
import ReactMarkdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import { invokeRaw, isTauri } from "../api";
import { useRonic } from "../store";
import { safePageUrl } from "../kernel/workspaceChrome";
import { markMediaPaths, mediaKind, mediaMime, mediaPaths } from "./chatMedia";

function faultText(error: unknown): string {
  if (typeof error === "string" && error.trim()) return error;
  if (error instanceof Error && error.message.trim()) return error.message;
  return "Open the file to view it.";
}

export function ChatMedia({ path }: { path: string }) {
  const kind = mediaKind(path);
  const [src, setSrc] = useState<string | null>(null);
  const [note, setNote] = useState("");

  useEffect(() => {
    if (!kind || !isTauri()) return;
    let dead = false;
    let url = "";
    void invokeRaw<string>("read_chat_media", { path })
      .then((encoded) => {
        const binary = atob(encoded);
        const bytes = new Uint8Array(binary.length);
        for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
        url = URL.createObjectURL(new Blob([bytes], { type: mediaMime(path) }));
        if (!dead) setSrc(url);
      })
      .catch((error: unknown) => {
        if (!dead) setNote(faultText(error));
      });
    return () => {
      dead = true;
      if (url) URL.revokeObjectURL(url);
    };
  }, [kind, path]);

  if (!kind) return null;
  const name = path.split(/[/\\]/).pop() || path;

  async function openFile() {
    if (!isTauri()) {
      useRonic.getState().setToast(path);
      return;
    }
    try {
      await invokeRaw("open_local_file", { path });
    } catch (error) {
      useRonic.getState().setToast(faultText(error));
    }
  }

  return (
    <span className="chat-media">
      {kind === "image" && src ? <img src={src} alt={name} /> : null}
      {kind === "video" && src ? <video src={src} controls playsInline preload="metadata" /> : null}
      <button type="button" className="chat-media-path" onClick={() => void openFile()} title="Open this file">
        {path}
      </button>
      {note ? <span className="chat-media-note">{note}</span> : null}
    </span>
  );
}

function MediaCode({ className, children }: { className?: string; children?: ReactNode }) {
  const raw = String(children ?? "").replace(/\n$/, "");
  if (className) return <code className={className}>{children}</code>;
  const paths = mediaPaths(raw);
  if (paths.length === 0) return <code>{children}</code>;
  if (paths.length === 1 && paths[0] === raw.trim()) return <ChatMedia path={paths[0]} />;
  return (
    <>
      <code>{raw}</code>
      {paths.map((path) => (
        <ChatMedia key={path} path={path} />
      ))}
    </>
  );
}

const components: Components = {
  code: MediaCode,
  a: ({ href, children }) => {
    const url = href ? safePageUrl(href) : null;
    if (!url) return <a href={href} rel="noreferrer">{children}</a>;
    return (
      <a
        href={url}
        onClick={(event) => {
          event.preventDefault();
          window.dispatchEvent(new CustomEvent("ronic-open-page", { detail: { url } }));
        }}
      >
        {children}
      </a>
    );
  },
};

export function MarkdownBody({ text }: { text: string }) {
  const marked = useMemo(() => markMediaPaths(text), [text]);
  return (
    <ReactMarkdown remarkPlugins={[remarkGfm]} components={components}>
      {marked}
    </ReactMarkdown>
  );
}
