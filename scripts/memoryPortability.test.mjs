import assert from "node:assert/strict";
import test from "node:test";
import {
  dedupMemoryList,
  exportVaultBundle,
  harnessLabel,
  parseImportPreview,
  summarizeMemorySources,
  textToBase64,
} from "../src/kernel/memoryPortability.ts";

test("parseImportPreview handles ChatGPT export, Claude memories, Cursor rules, and duplicates", () => {
  const existingMemories = [
    {
      id: "mem_1",
      sourceType: "manual",
      scopedBotId: null,
      filePathOrUri: "",
      title: "Build Rule",
      contentMarkdown: "Always run tsc --noEmit before vite build.",
      wikilinks: [],
      updatedAt: 100,
      engineOrigin: "mem0_builtin",
      syncedEngines: [],
    },
  ];
  const existingCurated = [{ store: "user", content: "Prefers concise replies." }];

  const chatgptExport = JSON.stringify([
    {
      title: "Setup",
      mapping: {
        a: {
          message: {
            author: { role: "system" },
            content: {
              content_type: "user_editable_context",
              user_profile: "Principal systems engineer on Windows.",
              user_instructions: "Always keep functions focused and minimal.",
            },
          },
        },
        b: {
          message: {
            author: { role: "user" },
            content: {
              content_type: "text",
              parts: ["Remember that we use pnpm in this repo and token sk-ant-api03-verysecretvalue."],
            },
          },
        },
        c: {
          message: {
            author: { role: "user" },
            content: { content_type: "text", parts: ["What time is it?"] },
          },
        },
      },
    },
  ]);

  const cursorMdc = [
    "---",
    "description: TypeScript rules",
    "alwaysApply: true",
    "---",
    "<!-- ronic-memory:start -->",
    "Should be ignored on re-import",
    "<!-- ronic-memory:end -->",
    "- Always run tsc --noEmit before vite build.",
    "- Strict types: Avoid using any in TypeScript modules.",
  ].join("\n");

  const alwaysMd = [
    "---",
    "kind: always",
    "---",
    "## user 24/1375",
    "- Prefers concise replies.",
    "- Uses dark mode at night.",
  ].join("\n");

  const preview = parseImportPreview(
    existingMemories,
    existingCurated,
    [
      { name: "conversations.json", content: chatgptExport },
      { name: ".cursor/rules/ts.mdc", content: cursorMdc },
      { name: "memories/always.md", content: alwaysMd },
    ],
    "",
    "auto",
    "atomic",
  );

  assert.ok(preview.secretsScrubbed >= 1);
  assert.ok(preview.candidates.some((c) => c.content.includes("Principal systems engineer")));
  assert.ok(preview.candidates.some((c) => c.content.includes("pnpm in this repo") && !c.content.includes("verysecretvalue")));
  assert.ok(!preview.candidates.some((c) => c.content.includes("What time is it")));
  assert.ok(!preview.candidates.some((c) => c.content.includes("Should be ignored")));

  const dupNote = preview.candidates.find((c) => c.content.includes("Always run tsc --noEmit"));
  assert.equal(dupNote?.duplicate, true);

  const dupCurated = preview.candidates.find((c) => c.kind === "curated_user" && c.content === "Prefers concise replies.");
  assert.equal(dupCurated?.duplicate, true);

  const newCurated = preview.candidates.find((c) => c.kind === "curated_user" && c.content === "Uses dark mode at night.");
  assert.equal(newCurated?.duplicate, false);
});

test("exportVaultBundle redacts secrets and dedupMemoryList preserves newest per scope", () => {
  const memories = [
    {
      id: "m1",
      sourceType: "import:claude_code",
      scopedBotId: null,
      filePathOrUri: "import://claude_code/CLAUDE.md",
      title: "Stack",
      contentMarkdown: "Use SQLite WAL; key=sk-ant-api03-abcdef123456",
      wikilinks: ["SQLite"],
      updatedAt: 200,
      engineOrigin: "mem0_builtin",
      syncedEngines: [],
    },
    {
      id: "m2",
      sourceType: "import:claude_code",
      scopedBotId: null,
      filePathOrUri: "",
      title: "Stack",
      contentMarkdown: "Use SQLite WAL; key=sk-ant-api03-abcdef123456",
      wikilinks: [],
      updatedAt: 100,
      engineOrigin: "mem0_builtin",
      syncedEngines: [],
    },
    {
      id: "m3",
      sourceType: "import:cursor",
      scopedBotId: "bot_1",
      filePathOrUri: "",
      title: "Stack",
      contentMarkdown: "Use SQLite WAL; key=sk-ant-api03-abcdef123456",
      wikilinks: [],
      updatedAt: 150,
      engineOrigin: "mem0_builtin",
      syncedEngines: [],
    },
  ];

  const dedup = dedupMemoryList(memories);
  assert.equal(dedup.removed, 1);
  assert.equal(dedup.kept.length, 2);
  assert.equal(dedup.kept[0].id, "m1");

  const jsonBundle = exportVaultBundle(dedup.kept, [{ id: "c1", store: "user", content: "Direct answers" }], "json");
  assert.equal(jsonBundle.filename, "ronic-memory-vault.json");
  assert.ok(!jsonBundle.content.includes("abcdef123456"));
  const parsed = JSON.parse(jsonBundle.content);
  assert.equal(parsed.total_memories, 2);
  assert.equal(parsed.curated.length, 1);

  const mdBundle = exportVaultBundle(dedup.kept, [], "markdown", false);
  assert.equal(mdBundle.filename, "ronic-memory-vault.md");
  assert.ok(mdBundle.content.includes("[[SQLite]]"));

  const summary = summarizeMemorySources(dedup.kept);
  assert.equal(summary.length, 2);
  assert.equal(harnessLabel("import:claude_code"), "Claude Code");

  const b64 = textToBase64("Mem0 — 日本語");
  assert.equal(Buffer.from(b64, "base64").toString("utf8"), "Mem0 — 日本語");
});
