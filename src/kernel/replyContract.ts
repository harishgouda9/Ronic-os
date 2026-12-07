// Outcome-scoped autonomy and reply contract.
// Pure logic — no React, no side effects. Tested in scripts/replyContract.test.mjs.

// ── Outcome-scoped autonomy ──────────────────────────────────────────────────
//
// "Book a table at Tasca tonight at 8" covers picking the time, entering the
// name, and confirming. It does not cover a card deposit or a different
// restaurant. One yes covers the steps of the outcome you named. It does not
// ask about every click, and it does not treat an old yes as a standing pass
// for the next send.

export type OutcomeScope = {
  /** The user's original request text that defines the boundary. */
  origin: string;
  /** Key entities extracted from the origin (restaurant name, item, etc). */
  entities: string[];
  /** Verbs that define the allowed action space. */
  verbs: string[];
  /** Actions explicitly outside the scope. */
  excluded: string[];
  /** Timestamp when this scope was granted. */
  grantedAt: number;
  /** The turn id that produced this scope. Stale after the next user message. */
  turnId: string;
};

/** Actions that always require fresh consent, regardless of scope. */
const ALWAYS_ASK = [
  "payment", "pay", "deposit", "card", "charge", "subscribe",
  "subscription", "new account", "sign up", "register",
  "delete", "remove permanently", "transfer funds",
];

/** Entities that break scope when they change. */
const SCOPE_BREAKERS = [
  "different restaurant", "different shop", "another store",
  "another restaurant", "different place", "switch to",
  "change to", "new order",
];

const BOOKING_VERBS = ["book", "reserve", "schedule", "confirm", "pick", "select", "enter", "choose"];
const PURCHASE_VERBS = ["buy", "purchase", "add to cart", "add to basket", "checkout", "order"];

export function extractOutcomeScope(text: string, turnId: string): OutcomeScope {
  const lower = text.toLowerCase();
  const entities: string[] = [];
  const verbs: string[] = [];

  // Extract quoted or proper-noun-like entities
  const quoted = text.match(/[""]([^""]+)[""]|"([^"]+)"/g);
  if (quoted) for (const q of quoted) entities.push(q.replace(/["'""]/g, "").trim());

  // Extract entities after "at", "from", "on" prepositions
  const preps = lower.match(/(?:at|from|on|in)\s+([A-Z][a-z]+(?:\s+[A-Z][a-z]+)*)/g);
  if (preps) for (const p of preps) entities.push(p.replace(/^(?:at|from|on|in)\s+/i, "").trim());

  // Also grab capitalized runs as entity candidates
  const caps = text.match(/(?:^|\s)([A-Z][a-z]+(?:\s+[A-Z][a-z]+){0,3})(?=\s|$|[.,;!])/g);
  if (caps) for (const c of caps) {
    const t = c.trim();
    if (t.length > 2 && !["The", "And", "But", "For", "This", "That"].includes(t)) entities.push(t);
  }

  for (const v of BOOKING_VERBS) if (lower.includes(v)) verbs.push(v);
  for (const v of PURCHASE_VERBS) if (lower.includes(v)) verbs.push(v);

  const excluded = [...ALWAYS_ASK];

  return {
    origin: text,
    entities: [...new Set(entities)],
    verbs: [...new Set(verbs)],
    excluded,
    grantedAt: Date.now(),
    turnId,
  };
}

export type ScopeVerdict = { allowed: true } | { allowed: false; reason: string };

/**
 * Checks whether a proposed bot action falls inside the user's outcome scope.
 * Returns allowed:true for steps that are part of the named outcome.
 * Returns allowed:false with a reason for anything outside.
 */
export function checkOutcomeScope(
  scope: OutcomeScope | null,
  action: string,
  currentTurnId: string,
): ScopeVerdict {
  if (!scope) return { allowed: false, reason: "No active scope. Ask the user." };

  // Scope expires after the turn that granted it.
  if (currentTurnId !== scope.turnId) {
    return { allowed: false, reason: "Scope expired. The last approval was for a different turn." };
  }

  const lower = action.toLowerCase();

  // Always-ask actions
  for (const blocked of scope.excluded) {
    if (lower.includes(blocked)) {
      return { allowed: false, reason: `"${blocked}" requires separate approval.` };
    }
  }

  // Scope breakers
  for (const breaker of SCOPE_BREAKERS) {
    if (lower.includes(breaker)) {
      return { allowed: false, reason: `"${breaker}" is outside the original request.` };
    }
  }

  return { allowed: true };
}

// ── Tool failure circuit breaker ─────────────────────────────────────────────
//
// Five repeated failures of the same tool end the run.

export type ToolFailureTracker = Record<string, number>;

export function recordToolFailure(tracker: ToolFailureTracker, toolName: string): ToolFailureTracker {
  return { ...tracker, [toolName]: (tracker[toolName] ?? 0) + 1 };
}

export function recordToolSuccess(tracker: ToolFailureTracker, toolName: string): ToolFailureTracker {
  if (!tracker[toolName]) return tracker;
  const next = { ...tracker };
  delete next[toolName];
  return next;
}

export const TOOL_FAILURE_LIMIT = 5;

export function shouldStopTool(tracker: ToolFailureTracker, toolName: string): boolean {
  return (tracker[toolName] ?? 0) >= TOOL_FAILURE_LIMIT;
}

export function circuitBreakerSummary(tracker: ToolFailureTracker): string {
  const broken = Object.entries(tracker).filter(([, count]) => count >= TOOL_FAILURE_LIMIT);
  if (broken.length === 0) return "";
  return broken.map(([tool, count]) => `${tool}: ${count} consecutive failures — stopped`).join("\n");
}

// ── Reply contract: send_message modes ───────────────────────────────────────
//
// send_message has update (work stays open) and final (delivery ends the turn,
// no extra "all done" model call).

export type MessageMode = "update" | "final";

export type StructuredReply = {
  mode: MessageMode;
  text: string;
  /** File attachment path for long results. */
  filePath?: string;
  /** One-line finding that accompanies a file. */
  fileSummary?: string;
  /** Clickable choices for ask_user. Each label is the full meaning. */
  choices?: string[];
  /** Tool status lines during execution. */
  statusLines?: string[];
};

/**
 * Decides whether a reply should carry a file attachment.
 * A long result you might keep (research, a plan, a report) arrives as a file
 * plus one short finding.
 */
export function shouldAttachFile(text: string): boolean {
  return text.length > 2000;
}

/**
 * Formats a tool step as a thin status line (not in boxes, smaller font).
 * "terminal_command · npm test" style.
 */
export function toolStatusLine(toolName: string, detail: string): string {
  const clean = detail.trim().slice(0, 120);
  return `${toolName} · ${clean}`;
}

// ── Reply formatting for channels ────────────────────────────────────────────
//
// Short paragraphs. Lists when they help. On Telegram and WhatsApp, lists
// instead of tables (not all the time).

/**
 * Converts markdown tables to lists for channels that don't render tables well.
 * Only converts when the table is simple (≤4 columns, ≤10 rows).
 */
export function tablesToLists(markdown: string): string {
  const lines = markdown.split("\n");
  const result: string[] = [];
  let i = 0;

  while (i < lines.length) {
    // Detect table: header row followed by separator row
    if (i + 1 < lines.length && isTableRow(lines[i]) && isTableSeparator(lines[i + 1])) {
      const headers = parseTableRow(lines[i]);
      if (headers.length <= 4) {
        i += 2; // skip header + separator
        const rows: string[][] = [];
        while (i < lines.length && isTableRow(lines[i])) {
          rows.push(parseTableRow(lines[i]));
          i++;
        }
        if (rows.length <= 10) {
          // Convert to list
          for (const row of rows) {
            const parts = row.map((cell, idx) => `${headers[idx] ?? ""}: ${cell}`).filter(p => p.replace(/:\s*$/, "").trim());
            result.push(`• ${parts.join(" · ")}`);
          }
          continue;
        }
        // Too many rows — keep as table (re-emit)
        result.push([headers.join(" | "), headers.map(() => "---").join(" | "), ...rows.map(r => r.join(" | "))].join("\n"));
        continue;
      }
    }
    result.push(lines[i]);
    i++;
  }
  return result.join("\n");
}

function isTableRow(line: string): boolean {
  const trimmed = line.trim();
  return trimmed.startsWith("|") && trimmed.endsWith("|") && trimmed.includes("|");
}

function isTableSeparator(line: string): boolean {
  return /^\|[\s:]*-+[\s:]*(\|[\s:]*-+[\s:]*)*\|$/.test(line.trim());
}

function parseTableRow(line: string): string[] {
  return line.trim().replace(/^\||\|$/g, "").split("|").map(cell => cell.trim());
}

// ── Write comparison ─────────────────────────────────────────────────────────
//
// Writes compare the before and after values.

export function writeComparison(field: string, before: string, after: string): string {
  if (before === after) return `${field}: unchanged (${before})`;
  return `${field}: ${before} → ${after}`;
}

// ── Partial search guard ─────────────────────────────────────────────────────
//
// A partial search cannot be reported as "nothing changed."

export function isPartialSearchResult(query: string, resultCount: number, totalExpected: number | null): boolean {
  if (totalExpected !== null && resultCount < totalExpected) return true;
  // If we got zero results but had a query, that's suspicious — not "nothing changed"
  if (resultCount === 0 && query.trim().length > 0) return true;
  return false;
}

export function partialSearchDisclaimer(query: string, resultCount: number, totalExpected: number | null): string {
  if (totalExpected !== null && resultCount < totalExpected) {
    return `Searched for "${query}": ${resultCount} of ${totalExpected} results returned. The search may be incomplete.`;
  }
  if (resultCount === 0) {
    return `Searched for "${query}": no results found. This may be a partial result — the search could have failed or the scope may be too narrow.`;
  }
  return "";
}

// ── ask_user choices ─────────────────────────────────────────────────────────
//
// Each label is the full meaning. Choices never replace an approval or a sign-in.

/** Returns true if the question requires real approval (not a choice shortcut). */
export function requiresApproval(action: string): boolean {
  const lower = action.toLowerCase();
  return ALWAYS_ASK.some(term => lower.includes(term))
    || lower.includes("sign in") || lower.includes("log in")
    || lower.includes("authenticate");
}

/**
 * Builds a choice set for ask_user. Each label carries the full meaning so the
 * user knows what they're picking without reading context.
 */
export function buildChoices(options: { label: string; detail?: string }[]): string[] {
  return options.map(opt => opt.detail ? `${opt.label} — ${opt.detail}` : opt.label);
}

// ── Composing the reply contract prompt fragment ─────────────────────────────

export function replyContractPrompt(channel: string): string {
  const isMobile = channel === "telegram" || channel === "whatsapp";
  return [
    "## Reply contract",
    "",
    "Keep your own voice. Do not copy the user's slang, casing, or tone.",
    "Follow the conversation language and translate pages and mail, quoting only labels such as button names.",
    "Short paragraphs. Lists when they help." + (isMobile ? " On this channel, use lists instead of tables when necessary." : ""),
    "A long result the user might keep (research, a plan, a report) arrives as a file plus one short finding.",
    "While a long job runs, post a normal message only when a verified part is done, and say what is left. Tool steps each become a status line.",
    "When a few answers are known, use ask_user with clickable choices. Each label is the full meaning. Choices never replace an approval or a sign-in.",
    "Say when a role or purpose is unknown, and do not invent context.",
    "A partial search cannot be reported as \"nothing changed.\"",
    "Writes compare the before and after values.",
    "Calendar replies check availability before proposing a time. A failed read leaves availability unknown.",
    "Five repeated failures of the same tool end the run. Do not keep retrying.",
    "",
    "## Outcome-scoped autonomy",
    "",
    "One yes covers the steps of the outcome the user named. Do not ask about every click.",
    "Do not treat an old yes as a standing pass for the next send.",
    "Actions outside the named outcome (a card deposit, a different restaurant, a subscription, a new account, another shop) require fresh approval.",
  ].join("\n");
}
