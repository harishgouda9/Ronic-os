# Ronic OS 

**Website:** [www.ronicos.com](https://www.ronicos.com)

A local-first agent workstation for Windows, macOS, and Linux. One desktop shell where coding
CLIs, web agents, MCP servers, bot profiles, memory, skills, workflows, and a
sandbox wallet share a single workspace — with no server-side dependency for
the core loop.

## Screenshots

These are the running desktop app.

The chat, with each web app's own icon.

![Chat with app icons](docs/screenshots/chat-icons.png)

A site window opened from the bot computer.

![Site window](docs/screenshots/site-window.png)

<details>
<summary><mark>View screenshots</mark></summary>

Apps and providers already found on this computer.

![Apps and providers](docs/screenshots/apps-providers.png)

Skills, plugins, and MCP servers.

![Skills and capabilities](docs/screenshots/skills.png)

A workflow on the canvas.

![Workflow](docs/screenshots/workflow.png)

Connect apps, OAuth providers, and MCP tools.

![Connect catalog](docs/screenshots/connect.png)

Wallet and quant terminal. Balances stay on this computer.

![Wallet](docs/screenshots/wallet.png)

Messaging gateway.

![Messaging gateway](docs/screenshots/messaging.png)

</details>

- **Frontend:** React 19 + TypeScript + Vite 7 + Tailwind 4 + Zustand
- **Desktop shell:** Tauri 2 (WebView2 on Windows, WebKit on macOS/Linux), Rust backend (~23k lines)
- **State:** SQLite (`state.db` under `~/.ronicos`) + encrypted vault
  (Argon2id passphrases, AES-256-GCM secrets)

## What is in the box

| Screen | What it does |
| --- | --- |
| Bots & groups | Chat with local bot profiles, group chats, model routing, failover |
| Apps & providers | Detect and link CLIs, IDEs, web agents; store API keys in the vault |
| Memory | Local Mem0-style vault, graph edges, Obsidian export |
| Skills & Capabilities | SKILL.md playbooks, MCP servers, plugins, project plugins |
| MCP & ACP mesh | Local MCP bridge (127.0.0.1), harness registration, cloudflared tunnel |
| Bot fleet | Daemon control, routines, fleet log |
| Coding agents | Local CLI and ACP runs, custom launchers, chat handoffs, Git changes, and embedded terminal |
| Computer & browser | URL inspector and allowlisted sandbox commands |
| Workflows | Multi-step bot runs with approval gates and checkpoints |
| Marketplace | Catalog installs (MCP-backed items register the real server) |
| Wallet & trading | Sandbox ledger with policy gates (live rails are off in this build) |
| Self-modify / Self-repair | Local extensions and a doctor that repairs the workspace |

## Run a coding agent

Choose a project and an agent in **Coding Agents**. For Cursor, install and sign in to the Cursor Agent CLI. For VS Code, install and sign in to GitHub Copilot CLI. These launchers run ACP sessions from Ronic OS. **Open Editor** opens the workspace in the editor. [Cursor ACP launcher](https://github.com/agentclientprotocol/registry/blob/main/cursor/agent.json) · [GitHub Copilot CLI ACP](https://docs.github.com/en/copilot/reference/copilot-cli-reference/acp-server)

Use **Agent settings** to set an executable path, or add a custom ACP agent with an absolute executable path and one argument per line. Qwen Code, Kilo Code, and Mistral Vibe have built-in ACP presets. Set up credentials through the chosen agent's own sign-in flow. [ACP agent registry](https://github.com/agentclientprotocol/registry)

In bot chat, ask the bot to list coding agents, run a task with a named agent, or check the current run. The Coding Agents selection is the default. Delegation requires the bot's code and file-write permissions. ACP permission requests are granted for the current run when **Auto-approve** is enabled in Coding Agents or the bot uses **Auto Approve**. A trusted remote MCP agent can be controlled through the tools published by its server.

During a local coding handoff, chat shows elapsed time and posts periodic updates while the agent works. The bot receives the result in the same turn and reviews it before replying. Keep Ronic OS open during the run. **Stop** in chat cancels the handoff.

## Connect an app to the Ronic OS MCP server

1. Open Ronic OS and select **Dock → Web → MCP URL**. Keep the desktop running while using the connector. The Dock shows `https://www.ronicos.com/mcp` when this computer has registered the stable address. Otherwise it shows this computer’s temporary HTTPS tunnel. A temporary address changes when the tunnel restarts.
2. Paste that exact URL into the app’s custom MCP settings and select OAuth or automatic registration. In Gemini, use **Settings → Connected Apps → Add a custom app**. In Claude, use **Settings → Connectors**. In ChatGPT, use **Settings → Apps**. Custom connector availability depends on the account.
3. Match the code in the browser with the request in the Ronic OS Dock or MCP Mesh. Check the callback host, approve, and leave the browser open until it returns to the app. Ask the app to list the server’s tools. MCP Mesh shows when an authenticated call reaches the desktop.

### Send an agent message from ChatGPT or another MCP client

1. In ChatGPT, select the Ronic OS connector and ask it to call `ronic_list_agents`. Use the active Assistant’s ID, or pick another available bot by ID. The same directory is under **MCP Mesh → Agent directory**.
2. Ask it to call `ronic_send_message` with the bot’s ID as `target` and `hi` as `message`. Give each new send a unique `requestId`. On a transport retry, reuse that ID with the same arguments.
3. Save the returned `taskId` and `conversationId`. Poll `ronic_get_task` with the task ID until the status is terminal. A completed task includes the agent’s reply.
4. Use the same `conversationId` in a second send to the same bot. Try “Review the project architecture and report three improvements.” Use `ronic_get_conversation` to read the exchange or `ronic_cancel_task` to stop a task you submitted.

Connector tasks use the chosen bot’s API or Ollama model and its permitted read-only tools. Bot settings control project-file access. Use the Ronic OS workspace and its approval controls for privileged work. The same OAuth grant retains its conversations across token refreshes. Desktop MCP installs that share the loopback bearer share one local identity.

To receive work as an external agent, poll `ronic_agent_inbox` with `{}` from an authenticated MCP client. This publishes the connection’s agent ID and claims one available task. Complete it through the same tool with `result: {taskId, reply}` or `result: {taskId, error}`. Keep polling so senders can see that the inbox is available. Legacy `ronic_ask_peer_app` calls to a mesh app without an inbox can still create handoff tickets.

After upgrading from a token-in-URL connection or an older registration, remove the old connector in the client and add the current Dock URL once. The new server issues credentials for that client and can refresh them across desktop restarts. Desktop clients on the same computer can use **Dock → Desktop → Connect MCP**. Claude Desktop uses the installed Ronic executable with `--mcp-stdio`; Claude Code, Gemini CLI, Cursor, VS Code and Codex use local HTTP.

For a self-hosted stable address, the Vercel project needs `SUPABASE_URL`, `SUPABASE_SERVICE_ROLE_KEY`, and the MCP edge functions from `supabase/schema.sql`. Set the same private `MCP_DOOR_SECRET` (16–200 bytes) on Vercel and the designated desktop, where it can also be stored in `~/.ronicos/door-secret`. The stable address routes to one registered computer at a time. The direct OAuth tunnel works without these deployment credentials. For another hosted client, a desktop owner can add its exact HTTPS callback to the space-separated `RONIC_MCP_REDIRECT_URIS` environment variable and restart Ronic OS.

## Commands

```bash
npm install            # once
npm run desktop        # dev: vite + tauri window (handles stale ports/orphans)
npm run desktop:build  # native release bundles for the current OS
npm run desktop:build:binary # release binary only, without an installer bundle
npm run typecheck      # tsc --noEmit
npm test               # desktop.mjs unit tests (node:test)
npm run test:rust      # Rust unit tests (embeds the comctl6 manifest on Windows)
```

## Build notes

- Windows GNU builds use a target directory under `%LOCALAPPDATA%\ronicos-target`
  because `windres` cannot preprocess paths that contain spaces. macOS and
  Linux builds use the native user cache directory. **Run builds through
  `npm run desktop…`, not bare `cargo build`, so this path handling is applied.**
- `npm run test:rust` needs `mt.exe` from the Windows SDK to embed the
  Common-Controls v6 manifest into the test binary.
- The Rust lib is built `rlib`-only: the MinGW linker rejects a cdylib once
  Rust's export ordinals pass 65535.

The release command produces a real native installer/package rather than a
browser wrapper:

| Host | Release artifacts |
| --- | --- |
| Windows x64 | NSIS `*-setup.exe` and MSI |
| macOS Intel / Apple Silicon | DMG and `.app` |
| Linux x64 | AppImage, `.deb`, and `.rpm` |

The GitHub Actions workflow in `.github/workflows/release.yml` builds these
artifacts on native runners when a `v*` tag is pushed and publishes them to a
GitHub Release. Windows NSIS installs for the current user and creates a Start
Menu entry plus a desktop shortcut. The Windows bundle includes the WebView2
offline installer so first installation does not depend on a separate runtime
download.

The packaged app embeds the Rust backend and its SQLite/local services. Release
users do not need Node.js, Vite, or a localhost development server. The backend
binds its optional bridge and model endpoint to `127.0.0.1`, so normal installs
do not require an inbound Windows Firewall rule.

## Publishing a release

1. Update the version in `package.json`, `src-tauri/tauri.conf.json`, and
   `src-tauri/Cargo.toml`.
2. Commit and push a matching tag, for example `v2.2.0`.
3. Download the installers from the generated GitHub Release. Users can click
   the Windows `*-setup.exe`, open the macOS `.dmg`, or install the Linux
   package/AppImage.

Windows and macOS code-signing secrets are optional in the workflow. Configure
them before publishing if you want the OS download warning and SmartScreen
reputation to identify your publisher. The workflow reads `WINDOWS_CERTIFICATE`
and `WINDOWS_CERTIFICATE_PASSWORD` for a base64 PFX, plus `APPLE_CERTIFICATE`,
`APPLE_CERTIFICATE_PASSWORD`, `KEYCHAIN_PASSWORD`, `APPLE_ID`,
`APPLE_PASSWORD`, and `APPLE_TEAM_ID` for Apple signing/notarization. Unsigned
or ad-hoc-signed artifacts still build and run when those secrets are absent.

## Security model (short version)

- Secrets live in `~/.ronicos/secrets.vault` (AES-256-GCM; key derived
  with Argon2id from your passphrase). `lock_vault` drops the key from memory.
- The main window's Tauri capabilities are scoped to `windows: ["main"]` —
  webviews that host third-party sites get no IPC.
- The MCP bridge listens on 127.0.0.1 only and answers a fixed tool whitelist;
  the public tunnel (cloudflared) is opt-in.
- Bug reports strip API keys before they are saved anywhere.

## Repo layout

```
src/            React app (screens, components, kernel glue, browser preview)
src-tauri/      Rust backend (commands, agent loop, bridge, fleet, vault, licensing)
backend/        Vercel control plane (billing webhooks, burst proxy, PKCE bounce)
supabase/       schema.sql + license-lease Edge Function (Ed25519 signer)
scripts/        desktop dev/build orchestration + test runners
```

## Cloud licensing (summary)

The desktop verifies Ed25519-signed 7-day leases offline — see
[`backend/README.md`](backend/README.md) for the deploy/secrets checklist and
`supabase/schema.sql` for the tables. Release builds compile in
`RONIC_ED25519_PUBLIC_KEY`; without it the app runs in unsigned dev mode
(license shown, never enforced) and every local feature keeps working.
