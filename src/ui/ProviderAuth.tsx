import { useState } from "react";
import type { ChatProviderLink } from "../kernel/liveChat";
import { Pill } from "./bits";

export function providerState(link: ChatProviderLink): { label: string; kind: string } {
  if (link.local) return link.ready ? { label: "Running", kind: "ok" } : { label: "Not running", kind: "warn" };
  if (link.siteOnly) return { label: "Site only", kind: "info" };
  return link.ready ? { label: "Ready", kind: "ok" } : { label: "Needs key", kind: "warn" };
}

export function ProviderState({ link }: { link: ChatProviderLink }) {
  const state = providerState(link);
  return <Pill kind={state.kind}>{state.label}</Pill>;
}

export function ProviderAuth({ link, onSignIn, onOpenKeys, onContinueChatGpt, onSaveKey }: { link: ChatProviderLink; onSignIn: (siteId: string) => void; onOpenKeys: (url: string) => void; onContinueChatGpt: () => void; onSaveKey: (id: string, secret: string) => Promise<void> | void }) {
  const [secret, setSecret] = useState("");
  const [sent, setSent] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  async function save() {
    const value = secret.trim();
    if (!link.id || !value || saving) return;
    setSaving(true);
    setError("");
    setSent(false);
    try {
      await onSaveKey(link.id, value);
      setSecret("");
      setSent(true);
    } catch (saveError) {
      setError(saveError instanceof Error ? saveError.message : "Couldn't save that key. Try again.");
    } finally {
      setSaving(false);
    }
  }
  return (
    <div className="provider-auth">
      <p className="muted">{link.detail}</p>
      {link.connect === "chatgpt" ? <button type="button" className="btn small" onClick={onContinueChatGpt}>Continue with ChatGPT</button> : null}
      {link.id && !link.local ? (
        <label className="field">
          <span>{link.connect === "chatgpt" ? "Or paste an API key" : "API key for this chat"}</span>
          <input
            className="input"
            type="password"
            value={secret}
            placeholder="Paste a key"
            autoComplete="off"
            onChange={(event) => { setSecret(event.target.value); setSent(false); setError(""); }}
            onKeyDown={(event) => {
              if (event.key === "Enter") {
                event.preventDefault();
                save();
              }
            }}
          />
        </label>
      ) : null}
      <div className="row-actions">
        {link.connect === "site" && link.siteId ? <button type="button" className="btn ghost small" onClick={() => onSignIn(link.siteId)}>Open the site</button> : null}
        {link.connect === "key" && link.keyUrl ? <button type="button" className="btn ghost small" onClick={() => onOpenKeys(link.keyUrl)}>Open API keys</button> : null}
        {link.id && !link.local ? <button type="button" className="btn small" disabled={saving || secret.trim().length === 0} onClick={() => void save()}>{saving ? "Saving…" : "Save key"}</button> : null}
      </div>
      {error ? <p className="muted" role="alert">{error}</p> : null}
      {sent ? <p className="muted">Key saved. Its models load into this chat — open Select a model to use one.</p> : null}
    </div>
  );
}
