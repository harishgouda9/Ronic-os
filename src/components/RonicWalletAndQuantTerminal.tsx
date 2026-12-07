import { useEffect, useMemo, useState, type ReactNode } from "react";
import {
  Check,
  ShieldCheck,
  ShieldAlert,
  KeyRound,
  Lock,
  X,
  CreditCard,
  Landmark,
  Globe,
  Search,
  Plus,
  Activity,
  Bot,
  ScrollText,
  Wallet,
  Copy,
  ExternalLink,
  AlertTriangle,
  Trash2,
  Download,
  Snowflake,
  Sliders,
} from "lucide-react";
import { useRonic } from "../store";
import { money, tone, when } from "../ui/bits";
import type { BotProfile, QuantOrder, WalletTx, WatchedWallet } from "../types";

export type SupportedChain =
  | "base"
  | "ethereum"
  | "solana"
  | "arbitrum"
  | "polygon"
  | "optimism"
  | "avalanche"
  | "bsc"
  | "hyperliquid"
  | "stripe"
  | "card"
  | "razorpay";

type ConnectedWallet = {
  id: string;
  chain: SupportedChain;
  label: string;
  address: string;
  connectionType: string;
  status: "active" | "frozen";
  balanceNative: string;
  balanceUsd: number;
  dailyLimitUsd: number;
  isDefault: boolean;
  addedAt: number;
  explorerUrl?: string;
  verifiedAt?: number;
};

type ChainMeta = {
  name: string;
  icon: typeof Globe;
  iconClass: string;
  placeholder: string;
  needsKey: boolean;
};

export const CHAIN_META: Record<SupportedChain, ChainMeta> = {
  base: { name: "Base", icon: Globe, iconClass: "bg-blue-50 text-blue-600 border-blue-100", placeholder: "0x...", needsKey: false },
  ethereum: { name: "Ethereum", icon: Globe, iconClass: "bg-indigo-50 text-indigo-600 border-indigo-100", placeholder: "0x...", needsKey: false },
  solana: { name: "Solana", icon: Activity, iconClass: "bg-purple-50 text-purple-600 border-purple-100", placeholder: "Solana address", needsKey: false },
  arbitrum: { name: "Arbitrum", icon: Activity, iconClass: "bg-cyan-50 text-cyan-600 border-cyan-100", placeholder: "0x...", needsKey: false },
  polygon: { name: "Polygon", icon: Globe, iconClass: "bg-violet-50 text-violet-600 border-violet-100", placeholder: "0x...", needsKey: false },
  optimism: { name: "Optimism", icon: Globe, iconClass: "bg-red-50 text-red-600 border-red-100", placeholder: "0x...", needsKey: false },
  avalanche: { name: "Avalanche", icon: Activity, iconClass: "bg-rose-50 text-rose-600 border-rose-100", placeholder: "0x...", needsKey: false },
  bsc: { name: "BNB Chain", icon: Landmark, iconClass: "bg-yellow-50 text-yellow-700 border-yellow-100", placeholder: "0x...", needsKey: false },
  hyperliquid: { name: "Hyperliquid", icon: Activity, iconClass: "bg-emerald-50 text-emerald-600 border-emerald-100", placeholder: "0x...", needsKey: false },
  stripe: { name: "Stripe balance", icon: CreditCard, iconClass: "bg-fuchsia-50 text-fuchsia-600 border-fuchsia-100", placeholder: "Account id", needsKey: true },
  card: { name: "Credit card", icon: CreditCard, iconClass: "bg-sky-50 text-sky-700 border-sky-100", placeholder: "ic_… or leave empty", needsKey: true },
  razorpay: { name: "Razorpay", icon: Landmark, iconClass: "bg-amber-50 text-amber-600 border-amber-100", placeholder: "name@upi or acc_…", needsKey: true },
};

const RAIL_LABEL: Record<string, string> = {
  crypto_x402: "Crypto",
  razorpay_upi: "Razorpay",
  stripe_card: "Stripe",
  hyperliquid_ws: "Hyperliquid",
};

type SubTab = "accounts" | "queue" | "orders" | "budgets" | "security" | "activity";

const SUB_TABS: { id: SubTab; label: string; icon: typeof Wallet }[] = [
  { id: "accounts", label: "Accounts", icon: Wallet },
  { id: "queue", label: "Approvals", icon: ShieldCheck },
  { id: "orders", label: "Signals", icon: Activity },
  { id: "budgets", label: "Bot budgets", icon: Bot },
  { id: "security", label: "Safeguards", icon: ShieldAlert },
  { id: "activity", label: "Activity", icon: ScrollText },
];

const inputCls =
  "w-full px-3.5 py-2.5 text-xs bg-slate-50/70 hover:bg-white focus:bg-white border border-slate-200 rounded-xl text-slate-800 outline-none focus:border-slate-400 focus:ring-2 focus:ring-slate-900/5 transition-all";

function watchedWallets(rows: WatchedWallet[] | undefined): ConnectedWallet[] {
  const out: ConnectedWallet[] = [];
  for (const row of rows ?? []) {
    if (!(row.chain in CHAIN_META)) continue;
    out.push({
      id: row.id,
      chain: row.chain as SupportedChain,
      label: row.label,
      address: row.address,
      connectionType: row.connectionType || "address_watch",
      status: row.status === "frozen" ? "frozen" : "active",
      balanceNative: row.balanceNative,
      balanceUsd: row.balanceUsd,
      dailyLimitUsd: row.dailyLimitUsd,
      isDefault: row.isDefault,
      addedAt: row.addedAt,
      explorerUrl: row.explorerUrl,
      verifiedAt: row.verifiedAt,
    });
  }
  return out;
}

function verifiedPortfolioUsd(rows: WatchedWallet[] | undefined): number {
  return (rows ?? []).reduce((sum, wallet) => sum + ((wallet.verifiedAt ?? 0) > 0 ? wallet.balanceUsd : 0), 0);
}

function isFaucetRow(tx: WalletTx) {
  return tx.counterparty === "sandbox-faucet" || tx.purpose.toLowerCase().includes("sandbox test funds");
}

function Chip({ children, tone = "slate" }: { children: ReactNode; tone?: "slate" | "emerald" | "amber" | "rose" | "zinc" }) {
  const tones: Record<string, string> = {
    slate: "bg-slate-100 text-slate-700 border-slate-200",
    emerald: "bg-emerald-50 text-emerald-700 border-emerald-200/80",
    amber: "bg-amber-50 text-amber-700 border-amber-200/80",
    rose: "bg-rose-50 text-rose-700 border-rose-200/80",
    zinc: "bg-zinc-800 text-zinc-100 border-zinc-700",
  };
  return <span className={`inline-flex items-center gap-1 text-[10px] font-bold px-2 py-0.5 rounded-full border shrink-0 ${tones[tone]}`}>{children}</span>;
}

function decisionChip(decision: string): "emerald" | "amber" | "rose" {
  const kind = tone(decision);
  if (kind === "bad") return "rose";
  if (kind === "warn") return "amber";
  return "emerald";
}

export default function RonicWalletAndQuantTerminal() {
  const snap = useRonic((s) => s.snap)!;
  if (!snap.license?.proEntitled) return <ProLock />;
  return <LiveWallet />;
}

function ProLock() {
  const go = useRonic((s) => s.go);
  return (
    <div className="flex-1 h-full bg-[#eceef2] p-3 sm:p-5 lg:p-6 overflow-y-auto flex flex-col">
      <div className="w-full max-w-[720px] m-auto bg-white rounded-3xl border border-slate-200/70 shadow-[0_12px_40px_-8px_rgba(0,0,0,0.06)] p-8 sm:p-10 space-y-4">
        <div className="flex items-center gap-2">
          <Lock size={16} className="text-slate-500" />
          <Chip tone="zinc">PRO</Chip>
        </div>
        <h1 className="text-xl font-bold text-slate-900 tracking-tight">Agentic Wallet</h1>
        <p className="text-sm text-slate-600 leading-relaxed max-w-lg">
          Live balance reads are included with Ronic Pro, Founder, and Team. Connect an address or a provider key, then refresh. The balance comes back from the chain or the provider.
        </p>
        <button
          type="button"
          onClick={() => go("billing")}
          className="text-xs font-semibold px-4 py-2 rounded-full bg-zinc-800 hover:bg-zinc-700 text-white"
        >
          Open plans
        </button>
      </div>
    </div>
  );
}

function LiveWallet() {
  const snap = useRonic((s) => s.snap)!;
  const run = useRonic((s) => s.run);
  const busy = useRonic((s) => s.busy);
  const [subTab, setSubTab] = useState<SubTab>("accounts");
  const [showConnect, setShowConnect] = useState(false);
  const [budgetBot, setBudgetBot] = useState<BotProfile | null>(null);
  const wallets = useMemo(() => watchedWallets(snap.connectedWallets), [snap.connectedWallets]);
  const verified = useMemo(() => verifiedPortfolioUsd(snap.connectedWallets), [snap.connectedWallets]);
  const pending = snap.transactions.filter((tx) => tx.policyDecision === "pending_approval" && !isFaucetRow(tx));
  const policy = snap.policy;
  const devBuild = snap.license?.status === "unsigned_dev";

  const askPin = async (label: string) => {
    if (!snap.walletPinSet) {
      window.alert("Set a wallet PIN on the Safeguards tab first. There is no default PIN.");
      setSubTab("security");
      return null;
    }
    const pin = window.prompt(label);
    if (pin === null) return null;
    const trimmed = pin.trim();
    return trimmed || null;
  };

  const refreshAll = async () => {
    for (const wallet of wallets) {
      if (wallet.status === "frozen") continue;
      const saved = await run("refresh_wallet_balance", { id: wallet.id });
      if (!saved) return;
    }
  };

  const setFreeze = (engaged: boolean, pin: string) => {
    void run("set_policy", {
      maxPerTxUsd: policy.maxPerTxUsd,
      dailyCapUsd: policy.dailyCapUsd,
      requireHumanApprovalAboveUsd: policy.requireHumanApprovalAboveUsd,
      maxSlippageBps: policy.maxSlippageBps,
      killswitchEngaged: engaged,
      pin,
    });
  };

  return (
    <div className="flex-1 h-full bg-[#eceef2] p-3 sm:p-5 lg:p-6 overflow-y-auto flex flex-col">
      <div className="w-full max-w-[1560px] flex-1 min-h-[660px] bg-white rounded-3xl shadow-[0_12px_40px_-8px_rgba(0,0,0,0.06)] border border-slate-200/70 flex flex-col mx-auto overflow-hidden">
        {policy.killswitchEngaged ? (
          <div className="bg-rose-500 text-white px-6 py-2.5 flex items-center justify-between gap-3 text-xs font-semibold">
            <span className="flex items-center gap-2"><AlertTriangle size={15} /> Emergency freeze is on. Agent spends are rejected.</span>
            <button
              type="button"
              disabled={busy}
              onClick={() => {
                void askPin("Enter your wallet PIN to turn the freeze off.").then((pin) => {
                  if (pin) setFreeze(false, pin);
                });
              }}
              className="px-3 py-1 bg-white text-rose-700 rounded-full font-bold text-[11px]"
            >
              Turn off
            </button>
          </div>
        ) : null}

        <div className="p-5 sm:p-7 pb-3.5 space-y-4 border-b border-slate-100">
          <div className="flex items-start justify-between gap-4 flex-wrap">
            <div className="min-w-0">
              <div className="flex items-center gap-2 flex-wrap">
                <h1 className="text-lg sm:text-xl font-bold text-slate-900 tracking-tight">Agentic Wallet</h1>
                <Chip tone="emerald"><span className="w-1.5 h-1.5 rounded-full bg-emerald-500" /> LIVE</Chip>
                <Chip tone="zinc">PRO</Chip>
                {devBuild ? <Chip tone="slate">DEV BUILD</Chip> : null}
              </div>
              <p className="text-xs text-slate-500 mt-1.5 max-w-3xl leading-relaxed">
                Verified total <strong className="text-slate-800 font-mono">{money(verified)}</strong> from {wallets.length} connected account{wallets.length === 1 ? "" : "s"}.
                A balance appears after a read from the chain or your provider key. Refresh replaces it. A typed amount is not credited, and this screen does not broadcast a transfer.
              </p>
            </div>
            <div className="shrink-0 flex items-center gap-2 flex-wrap">
              <button type="button" onClick={() => setShowConnect(true)} className="text-xs font-semibold px-3.5 py-2 rounded-full bg-zinc-800 hover:bg-zinc-700 text-white flex items-center gap-1.5">
                <Plus size={13} /> Connect
              </button>
              <button type="button" disabled={busy || wallets.length === 0} onClick={() => void refreshAll()} className="text-xs font-semibold px-3.5 py-2 rounded-full border border-slate-200 bg-white text-slate-700 hover:bg-slate-50 disabled:opacity-40 flex items-center gap-1.5">
                <Activity size={13} /> Refresh all
              </button>
              <button
                type="button"
                disabled={busy}
                onClick={() => {
                  void askPin(`Enter your wallet PIN to ${policy.killswitchEngaged ? "turn the freeze off" : "turn the freeze on"}.`).then((pin) => {
                    if (pin) setFreeze(!policy.killswitchEngaged, pin);
                  });
                }}
                className={`text-xs font-bold px-3.5 py-2 rounded-full flex items-center gap-1.5 ${policy.killswitchEngaged ? "bg-rose-600 text-white" : "bg-white text-rose-600 border border-rose-200 hover:bg-rose-50"}`}
              >
                <AlertTriangle size={13} /> {policy.killswitchEngaged ? "Freeze on" : "Emergency freeze"}
              </button>
            </div>
          </div>
          <div className="flex items-center gap-2 overflow-x-auto pb-1 pt-1" role="tablist">
            {SUB_TABS.map(({ id, label, icon: Icon }) => (
              <button
                key={id}
                type="button"
                role="tab"
                aria-selected={subTab === id}
                onClick={() => setSubTab(id)}
                className={`shrink-0 flex items-center gap-1.5 px-3.5 py-1.5 text-xs font-semibold rounded-full ${subTab === id ? "bg-zinc-800 text-white" : "bg-slate-100 text-slate-600 hover:bg-slate-200/70"}`}
              >
                <Icon size={12} />
                {label}
                {id === "queue" && pending.length > 0 ? (
                  <span className="w-4 h-4 rounded-full bg-amber-500 text-white text-[9px] font-bold flex items-center justify-center">{pending.length}</span>
                ) : null}
              </button>
            ))}
          </div>
        </div>

        <div className="flex-1 overflow-y-auto px-5 sm:px-7 py-5">
          {subTab === "accounts" ? (
            <AccountsTab
              wallets={wallets}
              verified={verified}
              spentToday={snap.spentTodayUsd}
              dailyCap={policy.dailyCapUsd}
              busy={busy}
              onConnect={() => setShowConnect(true)}
              onRefresh={(id) => void run("refresh_wallet_balance", { id })}
              onFreeze={(wallet) => {
                const freezing = wallet.status === "active";
                void askPin(freezing ? "Enter your wallet PIN to freeze this account." : "Enter your wallet PIN to unfreeze this account.").then((pin) => {
                  if (!pin) return;
                  void run("update_watched_wallet", { id: wallet.id, status: freezing ? "frozen" : "active", makeDefault: false, pin });
                });
              }}
              onPrimary={(id) => {
                void askPin("Enter your wallet PIN to make this account primary.").then((pin) => {
                  if (!pin) return;
                  void run("update_watched_wallet", { id, status: "", makeDefault: true, pin });
                });
              }}
              onRemove={(wallet) => {
                if (window.confirm(`Remove ${wallet.label}?`)) void run("disconnect_watched_wallet", { id: wallet.id });
              }}
            />
          ) : null}
          {subTab === "queue" ? (
            <QueueTab
              pending={pending}
              busy={busy}
              approvalAbove={policy.requireHumanApprovalAboveUsd}
              onReview={(txId, approve) => {
                void askPin(approve ? "Enter your wallet PIN to approve this hold." : "Enter your wallet PIN to reject this hold.").then((pin) => {
                  if (pin) void run("review_tx", { txId, approve, pin });
                });
              }}
            />
          ) : null}
          {subTab === "orders" ? (
            <OrdersTab
              busy={busy}
              orders={snap.quantOrders ?? []}
              onRecord={(draft) => {
                void askPin("Enter your wallet PIN to record this signal.").then((pin) => {
                  if (!pin) return;
                  void run("quant_dispatch", { ...draft, analyst: "you", pin });
                });
              }}
            />
          ) : null}
          {subTab === "budgets" ? (
            <BudgetsTab
              busy={busy}
              profiles={snap.profiles}
              onAdjust={setBudgetBot}
              onToggle={(bot, frozen) => {
                void askPin(frozen ? "Enter your wallet PIN to unfreeze this bot." : "Enter your wallet PIN to freeze this bot's spend.").then((pin) => {
                  if (!pin) return;
                  void run("bot_circuit_toggle", { botId: bot.id, pin });
                });
              }}
            />
          ) : null}
          {subTab === "security" ? (
            <SecurityTab
              policy={policy}
              busy={busy}
              pinSet={Boolean(snap.walletPinSet)}
              onUpdate={(next) => {
                void askPin("Enter your wallet PIN to save these caps.").then((pin) => {
                  if (!pin) return;
                  void run("set_policy", {
                    maxPerTxUsd: next.maxPerTxUsd,
                    dailyCapUsd: next.dailyCapUsd,
                    requireHumanApprovalAboveUsd: next.requireHumanApprovalAboveUsd,
                    maxSlippageBps: Math.round(next.maxSlippageBps),
                    killswitchEngaged: next.killswitchEngaged,
                    pin,
                  });
                });
              }}
              onFreeze={() => {
                void askPin(`Enter your wallet PIN to ${policy.killswitchEngaged ? "turn the freeze off" : "turn the freeze on"}.`).then((pin) => {
                  if (pin) setFreeze(!policy.killswitchEngaged, pin);
                });
              }}
            />
          ) : null}
          {subTab === "activity" ? <ActivityTab rows={snap.transactions.filter((tx) => !isFaucetRow(tx))} /> : null}
        </div>

        <div className="px-6 py-3 bg-slate-50 border-t border-slate-100 flex items-center justify-between text-xs text-slate-500">
          <span>{wallets.length} connected · last read wins · bot budgets stay inside the verified total</span>
          <span className="font-mono">{pending.length} waiting</span>
        </div>
      </div>

      {showConnect ? <ConnectModal dailyCap={policy.dailyCapUsd} onClose={() => setShowConnect(false)} /> : null}
      {budgetBot ? <BudgetModal bot={budgetBot} verified={verified} onClose={() => setBudgetBot(null)} /> : null}
    </div>
  );
}

function AccountsTab({
  wallets,
  verified,
  spentToday,
  dailyCap,
  busy,
  onConnect,
  onRefresh,
  onFreeze,
  onPrimary,
  onRemove,
}: {
  wallets: ConnectedWallet[];
  verified: number;
  spentToday: number;
  dailyCap: number;
  busy: boolean;
  onConnect: () => void;
  onRefresh: (id: string) => void;
  onFreeze: (wallet: ConnectedWallet) => void;
  onPrimary: (id: string) => void;
  onRemove: (wallet: ConnectedWallet) => void;
}) {
  const [copiedId, setCopiedId] = useState<string | null>(null);
  return (
    <div className="space-y-4">
      <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
        <Summary label="Verified" value={money(verified)} note="Sum of accounts with a completed read" />
        <Summary label="Spent today" value={money(spentToday)} note={`Daily cap ${money(dailyCap)}`} />
        <Summary label="Accounts" value={String(wallets.length)} note="Each card is one live read" />
      </div>
      {wallets.length === 0 ? (
        <div className="py-14 text-center space-y-3 border border-dashed border-slate-200 rounded-3xl bg-slate-50/60">
          <Wallet size={20} className="mx-auto text-slate-300" />
          <p className="text-sm font-semibold text-slate-700">No account is connected</p>
          <p className="text-xs text-slate-400 max-w-md mx-auto">Connect a public address, a credit card, or a Stripe or Razorpay key. The balance is read before the account is saved.</p>
          <button type="button" onClick={onConnect} className="text-xs font-semibold px-3.5 py-2 rounded-full bg-zinc-800 text-white">Connect an account</button>
        </div>
      ) : (
        <div className="grid grid-cols-1 md:grid-cols-2 gap-3.5">
          {wallets.map((wallet) => {
            const meta = CHAIN_META[wallet.chain];
            const Icon = meta.icon;
            const frozen = wallet.status === "frozen";
            return (
              <article key={wallet.id} className={`bg-white border rounded-2xl p-4 space-y-3 ${frozen ? "border-rose-200 bg-rose-50/20" : wallet.isDefault ? "border-slate-400 ring-1 ring-slate-300" : "border-slate-200/80"}`}>
                <div className="flex items-start justify-between gap-3">
                  <div className="flex items-center gap-2.5 min-w-0">
                    <span className={`w-9 h-9 rounded-xl border flex items-center justify-center shrink-0 ${meta.iconClass}`}><Icon size={16} /></span>
                    <div className="min-w-0">
                      <div className="flex items-center gap-1.5 flex-wrap">
                        <h3 className="text-xs font-bold text-slate-800 truncate">{wallet.label}</h3>
                        {wallet.isDefault ? <Chip tone="zinc">PRIMARY</Chip> : null}
                        {frozen ? <Chip tone="rose">FROZEN</Chip> : <Chip tone="emerald">LIVE</Chip>}
                      </div>
                      <span className="text-[10.5px] text-slate-400">{meta.name}</span>
                    </div>
                  </div>
                </div>
                <div className="bg-slate-50 border border-slate-100 rounded-xl px-3 py-2 flex items-center justify-between gap-2">
                  <span className="text-xs font-mono text-slate-700 truncate">{wallet.address}</span>
                  <div className="shrink-0 flex items-center gap-1">
                    <button
                      type="button"
                      title="Copy address"
                      onClick={() => {
                        void navigator.clipboard.writeText(wallet.address);
                        setCopiedId(wallet.id);
                        window.setTimeout(() => setCopiedId((current) => (current === wallet.id ? null : current)), 2000);
                      }}
                      className="p-1 text-slate-400 hover:text-slate-700"
                    >
                      {copiedId === wallet.id ? <Check size={12} className="text-emerald-600" /> : <Copy size={12} />}
                    </button>
                    {wallet.explorerUrl ? (
                      <a href={wallet.explorerUrl} target="_blank" rel="noreferrer" title="Open explorer" className="p-1 text-slate-400 hover:text-slate-700">
                        <ExternalLink size={12} />
                      </a>
                    ) : null}
                  </div>
                </div>
                <div className="grid grid-cols-2 gap-2 text-xs">
                  <div>
                    <span className="text-[10px] text-slate-400 font-semibold uppercase block">Balance</span>
                    <span className="font-bold text-slate-800 font-mono text-sm">{wallet.balanceNative || "—"}</span>
                    {wallet.chain === "card" ? (
                      <span className="text-[10px] text-slate-400 block">A spending limit is not added to the verified total</span>
                    ) : (
                      <span className="text-[10px] text-slate-400 block font-mono">≈ {money(wallet.balanceUsd)}</span>
                    )}
                  </div>
                  <div>
                    <span className="text-[10px] text-slate-400 font-semibold uppercase block">Daily cap</span>
                    <span className="font-bold text-slate-800 font-mono text-sm">{money(wallet.dailyLimitUsd)}</span>
                    <span className="text-[10px] text-slate-400 block">{wallet.verifiedAt ? `Read ${when(wallet.verifiedAt)}` : "Not read yet"}</span>
                  </div>
                </div>
                <div className="flex items-center justify-between gap-2 pt-2 border-t border-slate-100 flex-wrap">
                  <div className="flex items-center gap-1.5">
                    <button type="button" disabled={busy || frozen} onClick={() => onRefresh(wallet.id)} className="text-[11px] font-semibold px-2.5 py-1 rounded-lg border border-slate-200 bg-white text-slate-700 disabled:opacity-40 flex items-center gap-1">
                      <Activity size={11} /> Refresh
                    </button>
                    {!wallet.isDefault ? (
                      <button type="button" onClick={() => onPrimary(wallet.id)} className="text-[11px] font-medium text-slate-500 hover:text-slate-800 px-2 py-1">Set primary</button>
                    ) : null}
                  </div>
                  <div className="flex items-center gap-1">
                    <button type="button" onClick={() => onFreeze(wallet)} className={`text-[11px] font-semibold px-2.5 py-1 rounded-lg border flex items-center gap-1 ${frozen ? "bg-rose-50 text-rose-600 border-rose-200" : "bg-white text-slate-600 border-slate-200"}`}>
                      {frozen ? <Snowflake size={11} /> : <ShieldCheck size={11} />} {frozen ? "Unfreeze" : "Freeze"}
                    </button>
                    <button type="button" title="Remove" onClick={() => onRemove(wallet)} className="p-1.5 text-slate-400 hover:text-rose-600">
                      <Trash2 size={12} />
                    </button>
                  </div>
                </div>
              </article>
            );
          })}
        </div>
      )}
    </div>
  );
}

function Summary({ label, value, note }: { label: string; value: string; note: string }) {
  return (
    <article className="bg-white border border-slate-200/80 rounded-2xl p-4 space-y-1">
      <p className="text-[11px] font-semibold text-slate-500">{label}</p>
      <p className="text-xl font-bold text-slate-900 font-mono tracking-tight">{value}</p>
      <p className="text-[10.5px] text-slate-400">{note}</p>
    </article>
  );
}

function orderLabel(status: string, reference: string) {
  if (status === "WORKING") return "Held for approval";
  if (status === "REJECTED" && /margin|too low|balance/i.test(reference)) return "Rejected, ledger can't cover it";
  if (status === "REJECTED") return "Rejected by policy";
  return "Recorded on the policy ledger";
}

function OrdersTab({
  busy,
  orders,
  onRecord,
}: {
  busy: boolean;
  orders: QuantOrder[];
  onRecord: (draft: { pair: string; side: string; sizeUsd: number; thesis: string }) => void;
}) {
  const [pair, setPair] = useState("BTC-USD");
  const [side, setSide] = useState("LONG");
  const [size, setSize] = useState("25");
  const [thesis, setThesis] = useState("");
  const submit = (event: React.FormEvent) => {
    event.preventDefault();
    const amount = Number(size);
    if (!pair.trim() || !Number.isFinite(amount) || amount <= 0) {
      window.alert("Enter a pair and a positive size.");
      return;
    }
    onRecord({ pair: pair.trim(), side, sizeUsd: amount, thesis: thesis.trim() });
  };
  return (
    <div className="space-y-4">
      <div className="px-1">
        <h2 className="text-xs font-bold uppercase tracking-wider text-slate-400">Signals</h2>
        <p className="text-[11px] text-slate-500 mt-0.5">A signal is recorded on the policy ledger on this computer, not against the verified account balance. No exchange order is sent. If that ledger cannot cover the size, the signal is rejected. A size the ledger can cover, and that is over the approval line, waits under Approvals.</p>
      </div>
      <form onSubmit={submit} className="bg-slate-50/50 rounded-3xl p-4 border border-slate-100 space-y-3">
        <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
          <label className="space-y-1 block">
            <span className="text-[10.5px] font-bold uppercase tracking-wider text-slate-500">Pair</span>
            <input value={pair} onChange={(event) => setPair(event.target.value)} className={inputCls} />
          </label>
          <label className="space-y-1 block">
            <span className="text-[10.5px] font-bold uppercase tracking-wider text-slate-500">Size (USD)</span>
            <input type="number" min="0" step="0.01" value={size} onChange={(event) => setSize(event.target.value)} className={inputCls} />
          </label>
        </div>
        <div className="flex items-center gap-2 flex-wrap">
          {["LONG", "SHORT", "ARB_SPREAD"].map((item) => (
            <button key={item} type="button" onClick={() => setSide(item)} className={`text-[11px] font-semibold px-3 py-1 rounded-full border ${side === item ? "bg-zinc-800 text-white border-zinc-700" : "bg-white text-slate-700 border-slate-200"}`}>{item}</button>
          ))}
        </div>
        <label className="space-y-1 block">
          <span className="text-[10.5px] font-bold uppercase tracking-wider text-slate-500">Thesis</span>
          <input value={thesis} onChange={(event) => setThesis(event.target.value)} placeholder="Why this signal" className={inputCls} />
        </label>
        <div className="flex justify-end">
          <button type="submit" disabled={busy} className="text-xs font-bold px-4 py-2 rounded-full bg-zinc-800 text-white disabled:opacity-40">Record signal</button>
        </div>
      </form>
      <div className="bg-slate-50/50 rounded-3xl p-1.5 border border-slate-100 divide-y divide-slate-100">
        {orders.length === 0 ? (
          <div className="py-14 text-center space-y-2">
            <Activity size={20} className="mx-auto text-slate-300" />
            <p className="text-sm font-semibold text-slate-700">No signals recorded</p>
          </div>
        ) : null}
        {orders.map((order) => (
          <div key={order.id} className="flex items-center justify-between gap-3 px-4 py-3">
            <div className="min-w-0">
              <div className="flex items-center gap-2 flex-wrap">
                <span className="text-sm font-semibold font-mono text-slate-800">{order.pair}</span>
                <Chip tone="slate">{order.side}</Chip>
                <span className="text-sm font-bold font-mono text-slate-900">{money(order.sizeUsd)}</span>
              </div>
              <p className="text-[11px] text-slate-500 truncate">{order.thesis || "No thesis"}</p>
              <p className="text-[10px] text-slate-400 font-mono">{when(order.createdAt)} · No exchange order was sent</p>
            </div>
            <Chip tone={order.status === "WORKING" ? "amber" : order.status === "REJECTED" ? "rose" : "slate"}>{orderLabel(order.status, order.reference)}</Chip>
          </div>
        ))}
      </div>
    </div>
  );
}

function QueueTab({
  pending,
  busy,
  approvalAbove,
  onReview,
}: {
  pending: WalletTx[];
  busy: boolean;
  approvalAbove: number;
  onReview: (txId: string, approve: boolean) => void;
}) {
  return (
    <div className="space-y-2">
      <div className="flex items-center justify-between px-1">
        <h2 className="text-xs font-bold uppercase tracking-wider text-slate-400">Approval queue</h2>
        <Chip tone={pending.length ? "amber" : "emerald"}>{pending.length} waiting</Chip>
      </div>
      <p className="text-[11px] text-slate-500 px-1">
        Agent spends above {money(approvalAbove)} wait here. Approve records your decision. It does not broadcast a transfer.
      </p>
      <div className="bg-slate-50/50 rounded-3xl p-1.5 border border-slate-100 divide-y divide-slate-100">
        {pending.length === 0 ? (
          <div className="py-14 text-center space-y-2">
            <ShieldCheck size={20} className="mx-auto text-emerald-500" />
            <p className="text-sm font-semibold text-slate-700">Nothing is waiting</p>
          </div>
        ) : null}
        {pending.map((tx) => (
          <div key={tx.id} className="flex items-center justify-between gap-3 px-4 py-3">
            <div className="min-w-0">
              <div className="flex items-center gap-2 flex-wrap">
                <span className="text-sm font-semibold font-mono text-slate-800">{tx.botHandle || "you"}</span>
                <Chip tone="slate">{RAIL_LABEL[tx.rail] ?? tx.rail}</Chip>
                <span className="text-sm font-bold font-mono text-slate-900">{tx.nativeAmount}</span>
              </div>
              <p className="text-[11px] text-slate-500 truncate">{tx.purpose}</p>
              <p className="text-[10px] text-slate-400 font-mono">{when(tx.createdAt)}</p>
            </div>
            <div className="shrink-0 flex items-center gap-2">
              <button type="button" disabled={busy} onClick={() => onReview(tx.id, true)} className="text-xs font-semibold px-3 py-1.5 rounded-full bg-zinc-800 text-white disabled:opacity-40 flex items-center gap-1">
                <Check size={11} /> Approve
              </button>
              <button type="button" disabled={busy} onClick={() => onReview(tx.id, false)} className="text-xs font-semibold px-3 py-1.5 rounded-full bg-white text-rose-600 border border-rose-200 disabled:opacity-40 flex items-center gap-1">
                <X size={11} /> Reject
              </button>
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}

function BudgetsTab({ busy, profiles, onAdjust, onToggle }: { busy: boolean; profiles: BotProfile[]; onAdjust: (bot: BotProfile) => void; onToggle: (bot: BotProfile, frozen: boolean) => void }) {
  const snap = useRonic((s) => s.snap)!;
  return (
    <div className="space-y-3">
      <div className="px-1">
        <h2 className="text-xs font-bold uppercase tracking-wider text-slate-400">Bot budgets</h2>
        <p className="text-[11px] text-slate-500 mt-0.5">A budget cannot be higher than the verified total. The policy gate still applies the daily cap and the per-transaction cap.</p>
      </div>
      <div className="bg-slate-50/50 rounded-3xl p-1.5 border border-slate-100 divide-y divide-slate-100">
        {profiles.length === 0 ? (
          <div className="py-14 text-center space-y-2">
            <Bot size={20} className="mx-auto text-slate-300" />
            <p className="text-sm font-semibold text-slate-700">No bots yet</p>
          </div>
        ) : null}
        {profiles.map((bot) => {
          const allowance = snap.botAllowances.find((row) => row.botId === bot.id);
          const limit = bot.dailyWalletLimitUsd ?? 0;
          const spent = allowance?.spentTodayUsd || 0;
          const pct = limit > 0 ? Math.min(100, (spent / limit) * 100) : 0;
          const frozen = allowance?.frozen || false;
          return (
            <div key={bot.id} className="flex items-center justify-between gap-4 px-4 py-3">
              <div className="min-w-0 flex-1">
                <div className="flex items-center gap-2 flex-wrap">
                  <span className="text-sm font-semibold font-mono text-slate-900">@{bot.handle}</span>
                  {frozen ? <Chip tone="rose">FROZEN</Chip> : <Chip tone="emerald">ACTIVE</Chip>}
                </div>
                <p className="text-[11px] text-slate-500 font-mono mt-0.5">Budget {money(limit)} · spent today {money(spent)}</p>
                <div className="mt-1.5 h-1.5 rounded-full bg-slate-200/70 overflow-hidden max-w-md">
                  <div className={`h-full rounded-full ${frozen ? "bg-rose-400" : pct > 80 ? "bg-amber-500" : "bg-emerald-500"}`} style={{ width: `${pct}%` }} />
                </div>
              </div>
              <div className="shrink-0 flex items-center gap-2">
                <button type="button" onClick={() => onAdjust(bot)} className="text-xs font-semibold px-3 py-1.5 rounded-full border border-slate-200 bg-white text-slate-700 flex items-center gap-1.5">
                  <Sliders size={11} /> Budget
                </button>
                <button type="button" disabled={busy} onClick={() => onToggle(bot, frozen)} className="text-xs font-semibold px-3 py-1.5 rounded-full border border-slate-200 bg-white text-slate-700 disabled:opacity-40">
                  {frozen ? "Unfreeze" : "Freeze spend"}
                </button>
              </div>
            </div>
          );
        })}
      </div>
    </div>
  );
}

function SecurityTab({
  policy,
  busy,
  pinSet,
  onUpdate,
  onFreeze,
}: {
  policy: { maxPerTxUsd: number; dailyCapUsd: number; requireHumanApprovalAboveUsd: number; maxSlippageBps: number; killswitchEngaged: boolean };
  busy: boolean;
  pinSet: boolean;
  onUpdate: (next: { maxPerTxUsd: number; dailyCapUsd: number; requireHumanApprovalAboveUsd: number; maxSlippageBps: number; killswitchEngaged: boolean }) => void;
  onFreeze: () => void;
}) {
  const run = useRonic((s) => s.run);
  const [currentPin, setCurrentPin] = useState("");
  const [newPin, setNewPin] = useState("");
  const [pinNote, setPinNote] = useState("");
  const [caps, setCaps] = useState(policy);
  useEffect(() => setCaps(policy), [policy.maxPerTxUsd, policy.dailyCapUsd, policy.requireHumanApprovalAboveUsd, policy.maxSlippageBps, policy.killswitchEngaged]);
  const capsDirty = caps.maxPerTxUsd !== policy.maxPerTxUsd
    || caps.dailyCapUsd !== policy.dailyCapUsd
    || caps.requireHumanApprovalAboveUsd !== policy.requireHumanApprovalAboveUsd
    || caps.maxSlippageBps !== policy.maxSlippageBps;

  const savePin = async () => {
    if (newPin.trim().length < 4) {
      setPinNote("Use a 4 to 8 digit PIN. There is no default PIN.");
      return;
    }
    const saved = await run("set_wallet_pin", { pin: newPin.trim(), current: currentPin.trim() });
    if (!saved) return;
    setCurrentPin("");
    setNewPin("");
    setPinNote("Wallet PIN saved.");
  };

  return (
    <div className="space-y-4">
      <div className="bg-rose-50/60 border border-rose-200 rounded-3xl p-5 flex items-start justify-between gap-4 flex-wrap">
        <div>
          <h3 className="text-sm font-bold text-rose-900 flex items-center gap-2"><ShieldAlert size={16} /> Emergency freeze</h3>
          <p className="text-xs text-rose-700/90 mt-1 max-w-xl">When this is on, agent spends are rejected. It does not move money.</p>
        </div>
        <button type="button" disabled={busy} onClick={onFreeze} className={`px-4 py-2 text-xs font-bold rounded-xl ${policy.killswitchEngaged ? "bg-rose-600 text-white" : "bg-white text-rose-700 border border-rose-300"}`}>
          {policy.killswitchEngaged ? "Turn freeze off" : "Turn freeze on"}
        </button>
      </div>
      <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
        <div className="bg-slate-50/50 rounded-3xl p-5 border border-slate-100 space-y-3">
          <div className="flex items-center justify-between">
            <h3 className="text-xs font-bold text-slate-800 uppercase tracking-wider flex items-center gap-2"><KeyRound size={14} /> Wallet PIN</h3>
            <span className="text-[10px] font-mono text-slate-400">{pinSet ? "PIN set" : "No PIN yet"}</span>
          </div>
          <p className="text-[11px] text-slate-500">Required before a cap change, an approval, a freeze, or a signal. There is no default PIN.</p>
          {pinSet ? (
            <input type="password" inputMode="numeric" maxLength={8} value={currentPin} onChange={(event) => setCurrentPin(event.target.value.replace(/\D/g, ""))} placeholder="Current PIN" className={inputCls} />
          ) : null}
          <div className="flex items-center gap-2">
            <input type="password" inputMode="numeric" maxLength={8} value={newPin} onChange={(event) => setNewPin(event.target.value.replace(/\D/g, ""))} placeholder="New 4-8 digit PIN" className={inputCls} />
            <button type="button" disabled={newPin.length < 4 || busy} onClick={() => void savePin()} className="shrink-0 text-xs font-semibold px-4 py-2.5 rounded-xl bg-zinc-800 text-white disabled:opacity-40">Save</button>
          </div>
          {pinNote ? <p className="text-[11px] text-slate-600 font-semibold">{pinNote}</p> : null}
        </div>
        <div className="bg-slate-50/50 rounded-3xl p-5 border border-slate-100 space-y-3">
          <h3 className="text-xs font-bold text-slate-800 uppercase tracking-wider flex items-center gap-2"><ShieldCheck size={14} /> Policy caps</h3>
          <div className="grid grid-cols-2 gap-3">
            <NumberField label="Approval above (USD)" value={caps.requireHumanApprovalAboveUsd} onCommit={(requireHumanApprovalAboveUsd) => setCaps((current) => ({ ...current, requireHumanApprovalAboveUsd }))} />
            <NumberField label="Daily cap (USD)" value={caps.dailyCapUsd} onCommit={(dailyCapUsd) => setCaps((current) => ({ ...current, dailyCapUsd }))} />
            <NumberField label="Max per spend (USD)" value={caps.maxPerTxUsd} onCommit={(maxPerTxUsd) => setCaps((current) => ({ ...current, maxPerTxUsd }))} />
            <NumberField label="Max slippage (bps)" value={caps.maxSlippageBps} onCommit={(maxSlippageBps) => setCaps((current) => ({ ...current, maxSlippageBps }))} />
          </div>
          <div className="flex items-center justify-between gap-3">
            <p className="text-[10.5px] text-slate-400">Spends above {money(caps.requireHumanApprovalAboveUsd)} wait for approval. Spends over the daily cap are rejected.</p>
            <button type="button" disabled={busy || !capsDirty} onClick={() => onUpdate(caps)} className="shrink-0 text-xs font-semibold px-3 py-1.5 rounded-full bg-zinc-800 text-white disabled:opacity-40">Save caps</button>
          </div>
        </div>
      </div>
    </div>
  );
}

function ActivityTab({ rows }: { rows: WalletTx[] }) {
  const [query, setQuery] = useState("");
  const [statusFilter, setStatusFilter] = useState("all");
  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    return rows.filter((tx) => {
      if (statusFilter !== "all" && !tx.policyDecision.toLowerCase().includes(statusFilter)) return false;
      if (!q) return true;
      return [tx.botHandle, tx.purpose, tx.nativeAmount, tx.counterparty, tx.policyDecision].some((part) => part.toLowerCase().includes(q));
    });
  }, [rows, query, statusFilter]);

  const exportCsv = () => {
    const header = ["Timestamp", "Bot", "Rail", "Native", "USD", "Counterparty", "Purpose", "Decision", "Ref"];
    const body = rows.map((tx) => [new Date(tx.createdAt).toISOString(), tx.botHandle, tx.rail, tx.nativeAmount, String(tx.amountUsd), tx.counterparty, tx.purpose.replace(/"/g, '""'), tx.policyDecision, tx.txHashOrRef || ""]);
    const csv = [header.join(","), ...body.map((line) => line.map((cell) => `"${cell}"`).join(","))].join("\n");
    const link = document.createElement("a");
    link.href = `data:text/csv;charset=utf-8,${encodeURIComponent(csv)}`;
    link.download = `ronic-wallet-${Date.now()}.csv`;
    link.click();
  };

  return (
    <div className="space-y-3">
      <div className="flex items-center justify-between gap-3 flex-wrap px-1">
        <div>
          <h2 className="text-xs font-bold uppercase tracking-wider text-slate-400">Activity</h2>
          <p className="text-[11px] text-slate-500 mt-0.5">Policy records on this computer. A row here is not a chain transfer.</p>
        </div>
        <button type="button" onClick={exportCsv} className="text-xs font-semibold px-3 py-1.5 rounded-full bg-zinc-800 text-white flex items-center gap-1.5">
          <Download size={12} /> Export CSV
        </button>
      </div>
      <div className="flex items-center justify-between gap-3 flex-wrap px-1">
        <div className="flex items-center gap-2">
          {["all", "pending", "approved", "rejected"].map((filter) => (
            <button key={filter} type="button" onClick={() => setStatusFilter(filter)} className={`text-[11px] font-semibold px-3 py-1 rounded-full capitalize ${statusFilter === filter ? "bg-zinc-800 text-white" : "bg-slate-100 text-slate-600"}`}>{filter}</button>
          ))}
        </div>
        <div className="relative">
          <Search size={13} className="absolute left-3 top-1/2 -translate-y-1/2 text-slate-400" />
          <input value={query} onChange={(event) => setQuery(event.target.value)} placeholder="Search" className="pl-8 pr-3 py-1.5 text-xs bg-white border border-slate-200 rounded-full w-56 outline-none" />
        </div>
      </div>
      <div className="bg-slate-50/50 rounded-3xl p-1.5 border border-slate-100 divide-y divide-slate-100">
        {filtered.length === 0 ? (
          <div className="py-14 text-center">
            <p className="text-sm font-semibold text-slate-700">No matching records</p>
          </div>
        ) : null}
        {filtered.map((tx) => (
          <div key={tx.id} className="flex items-center justify-between gap-3 px-4 py-3">
            <div className="min-w-0">
              <div className="flex items-center gap-2 flex-wrap">
                <span className="text-xs font-bold font-mono text-slate-800">{tx.botHandle ? `@${tx.botHandle}` : "You"}</span>
                <Chip tone="slate">{RAIL_LABEL[tx.rail] ?? tx.rail}</Chip>
                <span className="text-xs font-bold font-mono text-slate-900">{tx.nativeAmount}</span>
              </div>
              <p className="text-[11px] text-slate-500 truncate">{tx.purpose}</p>
            </div>
            <div className="shrink-0 flex items-center gap-2">
              <span className="text-[10px] text-slate-400 font-mono hidden sm:inline">{when(tx.createdAt)}</span>
              <Chip tone={decisionChip(tx.policyDecision)}>{tx.policyDecision}</Chip>
            </div>
          </div>
        ))}
      </div>
    </div>
  );
}

function ConnectModal({ dailyCap, onClose }: { dailyCap: number; onClose: () => void }) {
  const run = useRonic((s) => s.run);
  const busy = useRonic((s) => s.busy);
  const [chain, setChain] = useState<SupportedChain>("base");
  const [label, setLabel] = useState("");
  const [address, setAddress] = useState("");
  const [secret, setSecret] = useState("");
  const [showKey, setShowKey] = useState(false);
  const [cap, setCap] = useState(String(dailyCap || 0));
  const meta = CHAIN_META[chain];

  const submit = async (event: React.FormEvent) => {
    event.preventDefault();
    const trimmed = address.trim();
    if (!trimmed && chain !== "card") {
      window.alert("Enter the public address or account id.");
      return;
    }
    if (/^0x[0-9a-fA-F]{64}$/.test(trimmed)) {
      window.alert("That looks like a private key. Paste the public address.");
      return;
    }
    if (meta.needsKey && !secret.trim()) {
      window.alert(chain === "razorpay" ? "Paste the Razorpay key as key_id:key_secret." : "Paste the Stripe secret key.");
      return;
    }
    const saved = await run("connect_watched_wallet", {
      request: {
        chain,
        label: label.trim(),
        address: trimmed,
        connectionType: meta.needsKey ? "api_key" : "address_watch",
        secret: secret.trim(),
        dailyLimitUsd: Number(cap) || 0,
      },
    });
    if (saved) onClose();
  };

  return (
    <Modal title="Connect an account" subtitle="The balance is read before the account is saved." onClose={onClose}>
      <form onSubmit={submit} className="p-5 space-y-4 overflow-y-auto max-h-[75vh]">
        <div className="grid grid-cols-2 sm:grid-cols-3 gap-2">
          {(Object.keys(CHAIN_META) as SupportedChain[]).map((id) => {
            const item = CHAIN_META[id];
            const active = chain === id;
            return (
              <button key={id} type="button" onClick={() => { setChain(id); setSecret(""); }} className={`p-2.5 rounded-xl border text-left text-xs font-semibold ${active ? "border-slate-900 bg-slate-50 ring-1 ring-slate-900" : "border-slate-200 bg-white"}`}>
                {item.name}
              </button>
            );
          })}
        </div>
        <label className="space-y-1 block">
          <span className="text-[10.5px] font-bold uppercase tracking-wider text-slate-500">Name</span>
          <input value={label} onChange={(event) => setLabel(event.target.value)} placeholder={`${meta.name} account`} className={inputCls} />
        </label>
        <label className="space-y-1 block">
          <span className="text-[10.5px] font-bold uppercase tracking-wider text-slate-500">{chain === "card" ? "Card id" : "Public address"}</span>
          <input required={chain !== "card"} value={address} onChange={(event) => setAddress(event.target.value)} placeholder={meta.placeholder} className={inputCls} />
          {chain === "card" ? <span className="text-[10px] text-slate-400">Paste the Stripe Issuing id, or leave this empty to use the first active card. The card number is not stored, and no charge is created.</span> : null}
        </label>
        {meta.needsKey ? (
          <label className="space-y-1 block">
            <span className="flex items-center justify-between text-[10.5px] font-bold uppercase tracking-wider text-slate-500">
              {chain === "razorpay" ? "Key id and secret" : "Stripe secret key"}
              <button type="button" className="normal-case font-semibold text-slate-400" onClick={() => setShowKey((value) => !value)}>{showKey ? "Hide" : "Show"}</button>
            </span>
            <input type={showKey ? "text" : "password"} value={secret} onChange={(event) => setSecret(event.target.value)} placeholder={chain === "razorpay" ? "key_id:key_secret" : "sk_live_…"} className={inputCls} />
          </label>
        ) : null}
        <label className="space-y-1 block">
          <span className="text-[10.5px] font-bold uppercase tracking-wider text-slate-500">Daily spend cap (USD)</span>
          <input type="number" min="0" value={cap} onChange={(event) => setCap(event.target.value)} className={inputCls} />
          <span className="text-[10px] text-slate-400">Caps on the same rail are added together. Zero blocks agent spends on that rail.</span>
        </label>
        <div className="flex justify-end gap-2 pt-1">
          <button type="button" onClick={onClose} className="text-xs font-semibold px-4 py-2 rounded-xl border border-slate-200 text-slate-600">Cancel</button>
          <button type="submit" disabled={busy} className="text-xs font-bold px-5 py-2.5 rounded-xl bg-zinc-800 text-white disabled:opacity-40">{busy ? "Reading…" : "Read balance"}</button>
        </div>
      </form>
    </Modal>
  );
}

function BudgetModal({ bot, verified, onClose }: { bot: BotProfile; verified: number; onClose: () => void }) {
  const run = useRonic((s) => s.run);
  const busy = useRonic((s) => s.busy);
  const [dailyLimit, setDailyLimit] = useState(String(bot.dailyWalletLimitUsd ?? 0));
  const save = async (event: React.FormEvent) => {
    event.preventDefault();
    const limit = Number(dailyLimit);
    if (!Number.isFinite(limit) || limit < 0) return;
    const saved = await run("assign_bot_spend", { botId: bot.id, limitUsd: limit });
    if (saved) onClose();
  };
  return (
    <Modal title={`Budget for @${bot.handle}`} subtitle={`Verified wallets show ${money(verified)}.`} onClose={onClose}>
      <form onSubmit={save} className="p-5 space-y-4">
        <label className="space-y-1 block">
          <span className="text-[10.5px] font-bold uppercase tracking-wider text-slate-500">Daily budget (USD)</span>
          <input type="number" min="0" required value={dailyLimit} onChange={(event) => setDailyLimit(event.target.value)} className={inputCls} />
        </label>
        <div className="flex gap-2 flex-wrap">
          {[0, 10, 25, 50, 100].map((preset) => (
            <button key={preset} type="button" onClick={() => setDailyLimit(String(preset))} className={`text-[11px] font-semibold px-3 py-1 rounded-full border ${Number(dailyLimit) === preset ? "bg-zinc-800 text-white border-zinc-700" : "bg-white text-slate-700 border-slate-200"}`}>
              {preset === 0 ? "$0" : `$${preset}`}
            </button>
          ))}
        </div>
        <div className="flex justify-end gap-2">
          <button type="button" onClick={onClose} className="text-xs font-semibold px-4 py-2 rounded-xl border border-slate-200 text-slate-600">Cancel</button>
          <button type="submit" disabled={busy} className="text-xs font-bold px-5 py-2.5 rounded-xl bg-zinc-800 text-white disabled:opacity-40">Save</button>
        </div>
      </form>
    </Modal>
  );
}

function Modal({ title, subtitle, onClose, children }: { title: string; subtitle: string; onClose: () => void; children: ReactNode }) {
  return (
    <div className="fixed inset-0 z-50 bg-black/50 flex items-center justify-center p-4">
      <div className="bg-white rounded-3xl shadow-2xl border border-slate-200 w-full max-w-lg overflow-hidden">
        <div className="p-5 border-b border-slate-100 flex items-center justify-between">
          <div>
            <h2 className="text-sm font-bold text-slate-900">{title}</h2>
            <p className="text-[11px] text-slate-400">{subtitle}</p>
          </div>
          <button type="button" onClick={onClose} className="p-1.5 text-slate-400 hover:text-slate-700" aria-label="Close"><X size={16} /></button>
        </div>
        {children}
      </div>
    </div>
  );
}

function NumberField({ label, value, onCommit }: { label: string; value: number; onCommit: (value: number) => void }) {
  const [text, setText] = useState(String(value));
  useEffect(() => setText(String(value)), [value]);
  return (
    <label className="space-y-1">
      <span className="text-[10px] font-bold uppercase tracking-wider text-slate-400">{label}</span>
      <input
        className={inputCls}
        value={text}
        onChange={(event) => setText(event.target.value)}
        onBlur={() => {
          const next = Number(text);
          if (text.trim() === "" || !Number.isFinite(next)) {
            setText(String(value));
            return;
          }
          onCommit(next);
        }}
      />
    </label>
  );
}
