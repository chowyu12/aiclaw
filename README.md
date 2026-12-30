# AIClaw

**English** · [简体中文](README_CN.md)

AIClaw runs its Rust agent on Windows, macOS, Linux, Android and iPhone. The Tauri 2 desktop and mobile applications embed the kernel and store conversations and model settings on the device. AIClaw does not need a separately hosted server.

The desktop interface supports English and Simplified Chinese, selectable in **Settings**. The mobile interface currently uses Simplified Chinese.

## Desktop settings

Open **Settings → Model services → Add connection**. Choose a service, fill in its connection details and select whether to use it for new conversations. The settings dialog keeps the current chat open. Alibaba Cloud Bailian has separate pay-as-you-go and Token Plan connections, each with its own API key and endpoint. You can add models offered by your account from the service card.

Use the browser to authorize ChatGPT or GitHub Copilot. Copilot requires a compatible [GitHub Copilot CLI](https://docs.github.com/en/copilot/how-tos/copilot-cli/install-copilot-cli) on the desktop. Vertex AI uses the machine's [Application Default Credentials](https://cloud.google.com/docs/authentication/provide-credentials-adc). Choose a model or deployment available to your account.

Desktop control uses [Freefall v0.5.0](https://github.com/walidboulanouar/freefall/releases/tag/v0.5.0) inside AIClaw. It loads automatically at startup. Check the live status under **Plugins**. On macOS 14 or later, grant AIClaw Accessibility and Screen Recording access. Windows and Linux support is experimental. Linux requires X11 and supports clicks on accessible controls. Each observation or background action requires approval. Individual observations go to the model and are saved in chat history. With a vision-capable chat model, you can also delegate multi-step tasks within one app. Screenshots for delegated tasks go to the current model and are omitted from chat history.

## Agent execution

In **Code Mode**, the model can discover tools and their schemas as needed and wait for a running script to finish. Desktop and mobile show estimated context, turn usage, elapsed time and any configured task budgets. The agent can archive long tool results or older tool images from its working context while retaining the original execution history. Desktop commands accept a timeout suited to the task.

## Mobile

The Android and iPhone clients embed the Rust agent in the app process. Your phone stores conversations and model settings locally and connects directly to your configured HTTPS model endpoint. You can use it while your computer is off. Download the ARM64 APK or the unsigned iPhone IPA from [Releases](https://github.com/chowyu12/aiclaw/releases). iPhone installation requires signing for your device. Updates on mobile and desktop use [zhouyimo.cn](https://zhouyimo.cn/) as the primary download source. If the mirror is unavailable, the app falls back to GitHub Releases.

Open Settings → Model channels, add an HTTPS endpoint and API key, then connect to discover and enable models. Choose a default for new chats or switch models in the composer. Attach up to four photos per message or import multiple PDF, Office, text and archive files (up to 25 MiB each). The local reader supports page, sheet and archive member queries across chat restarts. For scanned PDFs, enter page numbers on the attachment. Up to four selected pages or photos can be sent to the vision model together. Tap a page citation to see the original. Use Files to export a workspace document to a destination you choose. Review tool approvals in the chat, stop a running turn, or select an earlier conversation to continue. Keep the app in the foreground during a turn. Mobile tools cover text editing, Office files, directory search and local time. Desktop automation runs in the desktop client.

Under **多模态、邮箱与技能**, assign models for vision, image generation, transcription and speech synthesis. Generated images and audio can be previewed and saved from the conversation. The waveform button beside Send reads the latest reply using system speech. Configure multiple IMAP/SMTP accounts, test inbound and outbound connections, and select the account to use in chat. Sending mail requires confirmation. Import instruction-based SKILL.md files and toggle Code Mode to run JavaScript tool calls on the device.

In mobile settings, open **联网搜索与 MCP** to configure and test Tavily, SerpAPI or Alibaba Cloud IQS. Add a public HTTPS Streamable HTTP MCP endpoint to discover its tools, then enable, disable or remove it. Changes apply to the next message in new and existing chats.

Drafts are saved per chat, including photos and documents. Share items to AIClaw and choose the destination chat when the app opens. Search previous messages from the chat drawer. Interrupted tasks show recorded steps and let you review uncertain actions before following up.

For iOS source builds, run `ruby scripts/configure-ios.rb` from `apps/mobile` after Tauri project generation. Sign the host and the embedded share extension with profiles that include the `group.com.aiclaw.mobile` App Group.

For a source build, install the workspace dependencies with `npm ci`. The [mobile build workflow](.github/workflows/mobile.yml) shows the NDK and Xcode steps, package signing and emulator checks for the [mobile client](apps/mobile).

## License

AIClaw uses the [AIClaw Personal and Commercial License](LICENSE).
Personal, non-commercial use is free. Company or other organizational use
(including internal use and evaluation), work for an employer or paying client,
and other commercial use require a separate paid commercial license.
For licensing, [contact the maintainer](https://github.com/chowyu12/aiclaw/issues).
Model and external service fees are separate. This is source-available software
under a custom license with use restrictions.

## What it does

- **Persistent work.** Goals, plans and budgets; recovery after restarts; forks at a selected message; text-file diffs and conflict-protected undo for built-in file tools. See [workflow details](docs/design/workflows.md).

- **Chat and act.** The model reads and writes files, runs commands and calls MCP tools on your
  machine.
  - Desktop approval has three modes: Default, Strict, and Allow all. Default
    makes a separate request to the current model for commands and external tools.
    File tools read and write inside or outside the workspace without approval; Strict still asks before writing.
    Clearly low-risk operations proceed; uncertain reviews and failures
    fall back to human confirmation. Known risky commands ask directly; trusted read-only tools skip model review.
    Reviews request non-thinking mode on supported DashScope/DeepSeek endpoints and fall back after eight seconds.
    Review and confirmation wait times appear separately. Unknown endpoints and thinking-only models keep their existing mode.
    Reviews still add model usage and latency. Hard guards remain.
    Older desktop unattended/default settings migrate to Default; existing channel authorizations are unchanged.
  - Approval mode changes are acknowledged by the kernel before the menu updates. Loaded desktop
    chats apply stricter permissions at the next tool check, including calls inside a Code Mode batch.
    Looser permissions take effect on the next turn.
    Channel authorization stays separate.
  - File-tool credential guards respect filesystem case aliases. Command previews and retained
    outputs mask known credential values from sensitive environment variables, the active model key,
    and credential fields in MCP configuration. This is not a guarantee to detect unknown secrets
    generated inside a command, encoded values, or files read through unrelated tools.
  - Context is compacted before it fills up.
  - The microphone button in the composer does voice input: speech is transcribed into the box
    so you can review it before sending.
- **Sub-agents** (modeled on Codex's multi_agents_v2).
  - Ask to "use sub-agents to do … in parallel" and the model delegates bounded side tasks while
    it keeps working on the critical path.
  - Results come back automatically for it to integrate.
  - Child chats nest under their parent in the sidebar, collapsed by default.
  - See `docs/design/multi-agent.md`.
- **Prompt presets.** Type `/presets` in the composer to manage ten local slots. Insert a saved
  prompt with `/preset1` through `/preset10`, or search its title in the `/` menu. Selection inserts
  text without sending and preserves trailing draft text. Sending uses the normal queue and permissions.
- **MCP discovery.** Tool-list change notifications refresh the catalog at the next model step in
  both direct and Code Mode. Failed refreshes keep the previous catalog and retry with a cooldown.
  Supports stdio notifications, HTTP response SSE, and the optional Streamable HTTP GET channel
  when advertised by the server; legacy HTTP+SSE remains unsupported.
- **Chat references** (modeled on Codex's task mentions). Type `@` in the composer to pick
  another chat; the model reads it with `read_thread` before answering. See
  `docs/design/thread-references.md`.
- **Chat management.** Groups, collapsing and search. Archived chats go to
  **Settings → Archived**, where you can restore them.
- **Scheduled tasks.**
  - Daily, weekdays, chosen weekdays, every N minutes/hours, or once.
  - When one comes due, AIClaw opens a new chat, runs it, and sends a system notification.
  - You can also just say "every weekday at 9am, summarize my unread email".
- **Configure through chat.** Manage email, search engines, MCP servers, plugins and scheduled
  tasks using editable cards in your desktop conversation. Credentials are entered in the card
  and are not returned to the model. See [how it works](#configure-aiclaw-through-chat).
- **Office files.** Read Word, Excel and PowerPoint (docx/xlsx/pptx) and generate all three.
  The model can also make exact text replacements in a Word document and update individual
  sheets in an existing workbook.
- **Model providers.** Multiple OpenAI-compatible endpoints: OpenAI, Qwen, Kimi, OpenRouter,
  Claude/Gemini compatible endpoints, or self-hosted.
  - Each provider has its own key and model list, and you can switch per chat.
  - Keys are encrypted in the local database (AES-256-GCM; the key file `secret.key` sits next
    to it with mode 0600).
  - Keys never cross the protocol or reach logs, and the sandbox blocks reading both files.
- **Plugins.** Bundled with the app:
  - **Email**: list, read, save attachments, send and reply from your mailbox. Every send
    asks first. Company-domain mailboxes find their servers automatically via DNS.
  - **Computer use**: screenshots plus mouse and keyboard; enabling it grants the permission.
  - **WeChat**: QR login, multiple accounts.
  - **WeCom**: AI bot, multiple bots.

  You can also install your own plugins from a folder (skills, MCP servers).
  - Messages from external chats wait for your approval.
  - Once authorized, each external chat defaults to unattended mode: operations requiring
    approval are refused. You can explicitly choose full access for that chat to allow file
    writes and commands. Existing chats retain unattended mode. Configured built-in read-only
    search is available in either mode.
- **Web search.** Tavily, SerpAPI or Alibaba Cloud IQS; enabling one gives the model a
  `web_search` tool.
- **Browser.**
  - The model gets a numbered list of interactive elements and navigates, clicks, types,
    selects, scrolls, extracts text and takes screenshots by index. This is browser-use-style
    DOM indexing in the built-in Tauri webview, with no Playwright install.
  - Use the built-in window, or install the **AIClaw Browser Helper** extension to work in
    background tabs of your own Chrome/Edge with your existing logins.
  - Opening a URL asks first.
  - See `docs/design/browser.md`.
- **Multimodal.** Four jobs beyond chat each go to a model of your choice:
  - vision (reads images for chat models that can't),
  - speech-to-text,
  - text-to-speech,
  - image generation.

  To set them up:
  - Tag model capabilities on the **Providers** page, then pick a model per role in
    **Settings**.
  - A role you leave unset simply has no tool.
  - Capabilities can be auto-tagged from [models.dev](https://models.dev).
  - DashScope's compatible mode only does chat, so the kernel switches those three jobs to its
    native APIs.
- **Skills.**
  - The skills directory is `~/.agents/skills`. That's where `npx skills add -g` installs, and
    Codex, Cursor and others read it too.
  - `SKILL.md` skills from Claude Code, Codex, global npm packages and plugins are picked up as
    well.
  - Commands the model runs use your terminal's PATH, so CLIs installed via nvm or Homebrew
    are found.
- **Usage.** **Settings → Usage** shows tokens, model calls, tools and skills by day.

### Configure AIClaw through chat

Describe the change you want, for example:

- "Set up my email and enable it after the connection test passes."
- "Make Tavily my default search engine."
- "Add an MCP server; I'll paste its JSON into the configuration card."
- "Install a plugin from a local folder" or "configure this plugin's existing connection."
- "Check public project releases every day at 8am" or "move this task to 9am."

The assistant checks the current configuration, opens an editable card in the chat, and waits
for you to confirm or cancel. Saving uses the same management interfaces as Settings and
reports the save and connection-test results where supported. Passwords, authorization codes,
API keys, MCP headers and environment variables go directly from the card to the desktop host;
the model receives status only. Blank credential fields preserve existing values.

This entry point is limited to interactive desktop parent chats. Plugin installation uses local
folders; new channel connections and WeChat QR login still use Settings. Each MCP import card
accepts one server. Tool changes are remounted after running and automatically queued work
finishes, or when you reopen the chat. Scheduled tasks only run while the app is open.
Saving and testing are separate operations: a failed test may leave some settings saved, and
cancelling afterward does not undo those earlier changes.

See the [detailed configuration guide (Chinese)](docs/conversation-configuration.md) for
supported operations, OAuth behavior and validation boundaries.

## Install

**macOS, one command.** It downloads the latest release, installs it into Applications,
removes the quarantine flag and opens the app:

```bash
curl -fsSL https://raw.githubusercontent.com/chowyu12/aiclaw/master/scripts/install-mac.sh | bash
```

Works on Apple Silicon and Intel. If you already downloaded the zip, `install-mac.sh -l`
installs the newest one in `~/Downloads`. The script does four things:
1. finds the package,
2. quits the running app,
3. replaces the `.app`,
4. runs `xattr -dr com.apple.quarantine`.

The package is unsigned, so Gatekeeper refuses it without that last step.

**Windows.** Download `AIClaw-<version>-win-x64-setup.exe` from
[Releases](https://github.com/chowyu12/aiclaw/releases) and confirm the installation wizard.
Subsequent installs replace the installed app while keeping configuration, chats and memory
in their existing user-data locations. A portable `AIClaw-<version>-win-x64.zip` is also available.
Existing ZIP users can install once and use the new shortcut; the original extracted folder
is not removed automatically.

**Linux.** Download `AIClaw-<version>-linux-x64.zip`, unzip anywhere, and run it.

The app checks for updates itself. On macOS it replaces and relaunches in one click.
On Windows it downloads and checksum-verifies the installer, starts it, then quits so you can
confirm replacement. If you cancel, reopen the old version. ZIP-only older releases still
download to your Downloads folder. Linux continues to download ZIPs. Windows installers are
currently unsigned, so the OS may show an unknown publisher; checksums are not publisher signatures.

## Layout

```text
apps/desktop/           Tauri 2 desktop host and Vue UI
apps/mobile/            Tauri mobile app and native mobile integrations
apps/browser-extension/ AIClaw Browser Helper extension
packages/agent-client/  TypeScript client for the kernel protocol
tools/claw-agent-rs/    Shared Rust kernel and standalone CLI
scripts/                Smoke tests, packaging, icons, one-line installer
docs/                   Design docs; read docs/agent-loop.md before touching the loop
```

## Terminal CLI

Download an `AIClaw-CLI-v<version>-<platform>.zip` from [GitHub Releases](https://github.com/chowyu12/aiclaw/releases). Pick `darwin-arm64` for Apple Silicon, `darwin-x64` for Intel Macs, `windows-x64` for Windows, or `linux-x64` for Linux. Verify the ZIP against `SHA256SUMS.txt`, extract it, and place `aiclaw` (`aiclaw.exe` on Windows) in a directory on your PATH. Run `aiclaw --version` to check the installation. To build the Rust CLI from source, install the Rust toolchain and run `make build-cli`. The executable is in `build/cli/`.

CLI model providers, default model, and session history are independent of the desktop app. Set `AICLAW_LLM_KEY` to your API key, then register a provider and use its ID to select a model.

```bash
aiclaw providers add my-provider --base-url https://api.example.com/v1 --models my-model
aiclaw providers list
aiclaw models list
aiclaw models use --provider 1 --model my-model
```

```bash
aiclaw
aiclaw exec "Summarize the current project" --json
aiclaw exec --effort high --verbosity low --memory-reads off --web-search off "Review current changes"
printf '%s\n' 'Summarize this project' | aiclaw exec --json -
aiclaw resume --last
aiclaw resume SESSION_ID
aiclaw exec resume SESSION_ID --json "Continue the summary"
aiclaw exec resume --last --json "Continue the summary"
aiclaw sessions list
aiclaw sessions search "project name"
aiclaw sessions search "project name" --open
aiclaw sessions open aiclaw://sessions/SESSION_ID
aiclaw sessions show SESSION_ID
aiclaw config show
```

Chat, `exec`, and resumed sessions accept per-run overrides. Use `--effort`, `--verbosity`, and `--service-tier` with supported providers. Responses models also accept `--reasoning-summary auto|concise|detailed|none`.
Use `--memory-reads on|off` for automatic memory inclusion and `--web-search on|off` for configured search tools. `--approval` defaults to `always`. Other choices are `on-write`, `auto`, `never` (decline operations requiring approval), and `bypass` (skip approval).
MCP servers advertising the Tasks extension can return asynchronous jobs. Stage updates appear on stderr or as `tool.progress` JSON events. Standard calls time out after 120 seconds and asynchronous jobs after one hour. Interrupting a job requests cooperative cancellation from the server.

`--cwd` selects the workspace for a new session or filters `--last` to that workspace.
Resuming by ID uses the saved workspace and model. Use `sessions search` to find an ID
by title, directory, or ID. Add `--open` to select a result and read it in the terminal.
`sessions open` accepts a session link or ID, including archived sessions and child agents.
It prints links to related sessions. In an interactive chat, `/open ID_OR_LINK` reads a transcript without switching the active conversation.
`exec resume` accepts a prompt or `-` to read from stdin. CLI sessions
and configuration are stored in `~/.aiclaw/cli`. `--data-home` selects a separate CLI profile. To reuse existing desktop model services for a run, pass `--app-db ~/.aiclaw/aiclaw.db`. To supply a model directly for a run, set `AICLAW_BASE_URL`, `AICLAW_MODEL`, and `AICLAW_LLM_KEY`. For `exec --json`, stdout contains one JSON
event per line. Provider spending limits include a scoped `error_code` when supplied by the provider.
To attach MCP servers to the CLI, add an `mcpServers` map to its `config.json`, such as `{"mcpServers":{"local":{"url":"http://localhost:3000/mcp"}}}`. HTTP startup failures go to stderr.
Interactive runs ask before approved operations. `exec` exits
with an error when the agent needs human approval or input. Ctrl+C interrupts the
active turn.

## Managed Python and Node.js

On macOS (Apple Silicon/Intel), Windows x64, and Linux x64, the desktop app prepares its own Node.js 24.22.2 (including npm/npx) and Python 3.12.16 environments in the background. The first preparation needs network access to nodejs.org and the public python-build-standalone GitHub release. Downloads use pinned SHA256 checksums; completed installations are reused offline.

Runtimes, a persistent Python virtual environment with pip, npm global packages, and package caches live under `~/.aiclaw/runtimes`. Commands, skills, and stdio MCP servers inherit these paths ahead of the user's existing PATH. System installations and shell configuration are unchanged. The app remains usable during preparation; until it finishes, tools need an existing system runtime. Failed preparation retries every 30 minutes and on the next app launch; progress is recorded in diagnostics. Additional packages still need installation, and native extensions may require a compiler. These environments do not replace the build prerequisites below.

## Development

Install Rust 1.100.1 (the version used in CI), Node 22.12 or later, and the [Tauri prerequisites for your platform](https://v2.tauri.app/start/prerequisites/). macOS packages require macOS 13 or later.

```bash
make dev       # launch the Tauri app with Vue hot reload
make build     # build the desktop app and installers for this platform
make check     # check TypeScript and test the Rust kernel and desktop host
make smoke     # exercise desktop and embedded mobile Code Mode with a local model fixture
```

The desktop, mobile apps and CLI use the shared Rust kernel. Upgrade acceptance uses the published v3.15.18 installers to verify that existing installations and data carry forward.

UI strings are written as the Chinese source text, e.g. `t("新建对话")`, and translated in
`apps/desktop/src/shared/locales/en/`. `scripts/test-i18n.ts` fails if any `t("…")` lacks an
English entry. System prompts and tool descriptions are written in English.

Data lives in several places:
- `~/.aiclaw/`: `aiclaw.db` app database, `plugins/`, and the global long-term memory
  `memory.md`.
- `~/.agents/skills`: skills.
- The OS configuration directory: `aiclaw/agent-home` and historical desktop conversation data, plus `com.aiclaw.desktop/desktop-preferences.json` for desktop preferences.

Memory has two layers:
- Things unrelated to a project go to the global `memory.md`.
- A project's conventions and lessons go to `<workspace>/.aiclaw/memory.md`, which travels
  with the repo. The `remember` tool writes there by default when a workspace is set.

## Session controls and memory import

- Stop invalidates pending automatic agent wakes. Late child results remain in the mailbox
  until an explicit user turn or follow-up reopens the session.
- Cancelling an MCP call sends a best-effort `notifications/cancelled` for that request on
  stdio and HTTP transports. Other calls can keep using the connection; the remote server
  must support cancellation for its work to stop.
- A provider `model_not_found` code stops retries, including errors delivered in a stream.
  The original provider message is retained.
- Model services use automatic service strategies: OpenRouter follows the gateway contract;
  direct OpenAI/Azure use sourced model routing rules; Claude and Gemini use native protocols.
  Unknown compatible gateways retain Chat Completions. Service and model protocol overrides
  are available in Advanced settings. Each sampling resolves fresh configuration while
  in-flight requests retain their snapshot. Explicit OpenRouter capability metadata is cached;
  absent fields remain unknown. Known unsupported capabilities fail before a generation request.
  Native reasoning state is replayed only to the same service, protocol, endpoint, and model.
  See [the model service design](docs/design/model-services.md) for routing and migration details.
- In the desktop model menu, choose Model default, low, medium or high reasoning effort for
  the current session. Changes are saved and acknowledged before the selection updates and
  apply from the next model request, including the next sampling within a running turn.
  Application defaults are preferences, applied only when model metadata confirms support; otherwise the model default is used without changing the saved preference. Session choices are persisted as explicit overrides; rejected explicit parameters report an error and retain their value. Model default omits protocol-specific reasoning settings.
- In Settings → Memory, choose Import memory on the global or workspace card and select
  a UTF-8 text/Markdown file. Select entries, review the merged text, then confirm to save.
  Text duplicates are skipped; semantic conflicts need manual review. Existing memory is
  preserved, concurrent edits are rejected, and each destination is limited to 32 KiB.
  Imported memory loads when a session is created or reopened. Other applications’
  data directories are never scanned automatically.

## Packaging and releases

Run `make build` to build Tauri desktop packages for the current platform. In GitHub
Actions, a manual **Desktop Release** run with the default inputs tests the Rust kernel
and renderer and builds unsigned desktop packages. Turn on `tauri_signed_candidate`
to verify signed desktop packages, and also turn on `tauri_full_candidate` to verify
the complete release inventory before publishing.

Pushing an annotated `v*` tag runs the full verification and publishes Tauri packages
for macOS arm64/x64, Windows x64 and Linux x64, plus Rust CLI ZIPs, the Android APK,
the unsigned iOS IPA and `SHA256SUMS.txt`. The tag annotation supplies the release notes.

The **Publish release to zhouyimo.cn** job verifies the final files against the GitHub asset digests and uploads them to the Shanghai OSS bucket under `goaiclaw/releases/<tag>/`. The website refreshes its update manifest only after all packages are publicly readable and verified. Desktop and CLI downloads go directly to OSS. The website streams APK and IPA downloads from the regional OSS internal endpoint without storing the installers. This workflow also accepts an existing stable tag for a retry. Configure `AICLAW_OSS_ACCESS_KEY_ID` and `AICLAW_OSS_ACCESS_KEY_SECRET` as repository secrets with access limited to the release prefix.

After publishing the OSS manifest, the workflow POSTs the release tag (for example `v3.15.10`) to `https://zhouyimo.cn/api/releases/refresh` with an `Authorization: Bearer <token>` header. Set the website service token in the repository Actions secret `AICLAW_RELEASE_API_TOKEN`. The website verifies the GitHub and OSS manifests before updating the release information. Requests are idempotent.

Run `make build` on Windows for the NSIS installer and native installation checks.

`make install-mac` builds for the local Rust toolchain's architecture and installs
the Tauri application into Applications. The installation script also accepts
downloaded release ZIPs.

New chats without a selected workspace use `aiclaw` inside the user's home directory, creating it automatically. Explicit workspace choices take priority; clearing a workspace restores this default. Existing chats retain their saved workspace.

Create independent projects in the sidebar with a name and multiple workspace directories. Choose a working directory for new chats under each project; projects without directories use `~/aiclaw`. Changing project settings or membership does not move files or change existing chat directories. Removing a project keeps its chats and files.

### Questions and network diagnostics

Question cards support safe inline Markdown in prompts and choices; selected values remain unchanged. Prompt links support HTTP(S), while choices do not contain active links or file actions. In Settings, **Network diagnostics** checks the configured provider with a bounded `GET /models` request, reports observed DNS/TCP/TLS phases and HTTP/catalog status, and never sends a generation request. Missing catalog entries or an unsupported `/models` route do not prove generation is unavailable. Redirects are not followed and reports omit credentials and response bodies.

Cold session restoration retains matching provider input usage for compaction; legacy records and forks use local estimates without presenting them as provider usage. Archive/delete/shutdown invalidate pending restores. Kernel memory appends are serialized across agent sessions, use unique atomic replacement files, and bound reads to 32 KiB.

Commands in chat responses can be run using the Run button in the system shell, in that chat's workspace, without the agent sandbox or another approval. Output streams to the UI and execution can be stopped. Output is retained only during the application process; interactive input is not supported.
