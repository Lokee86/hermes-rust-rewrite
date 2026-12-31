# Mercury configuration and build reference

[Mercury documentation](INDEX.md)

## Purpose

Find detailed platform setup, provider, plugin, and build instructions after getting started with Mercury.

## Overview

Start with [first chat](first-chat.md) or [switch from Hermes](migrate-to-mercury.md) for basic setup. Use this page when you need to configure or build the app.

## About the downloads

Mercury’s updater is in **Settings › About**. When enabled, automatic checks run at startup and every six hours. Stable installs receive stable releases only. Builds of main can also receive newer scheduled builds. When you choose **Update now**, Mercury verifies the package’s SHA-256 before starting the update. See [upgrade and recovery](local-runtime.md#upgrade-an-existing-installation).

Every build comes from [the CI workflow](../.github/workflows/build.yml), which runs the test suite on all three platforms, then starts each packaged app and requires its window. Windows and macOS signing depend on the release credentials available to CI. macOS notarization also requires a notary key. For the Linux tar archive, install WebKitGTK 4.1, GTK 3, and the X11 keyboard library (`libxkbcommon-x11-0` on Ubuntu). The Debian package declares these dependencies.

Packages built from this revision embed [Reliquary](https://github.com/Lokee86/Reliquary) for native profile memory. Reliquary is MPL-2.0 software. Each package includes its exact source revision, source-archive link and license links in `Reliquary-NOTICE` (under `Notices`, the macOS app's `Contents/Resources/Notices`, or Linux's `share/licenses/mercury`). The corresponding source for the pinned revision is also available directly from [GitHub](https://github.com/Lokee86/Reliquary/tree/1a18e743c86e4b3ce139af8cf2adf2d04bc7479e).

The pinned Core reads fixed-pool Dream journals in a profile's REL and PHY, including unfinished work saved before Mercury reopened the profile. Once the profile contains fixed-pool Dream records, it needs this Core revision or a compatible newer reader. To return to an older Mercury build, use a separate copy of a profile backup made before those records were written.

To enable Perception for a Reliquary profile, configure General, Embedding and General Decision in Switchboard. Observation Contribution and Verify use the endpoint and model selected in **General Decision**. Perception waits when that route is unset. If you previously used the separate Perception picker, select a structured completion endpoint under General Decision. Mercury runs Perception on the profile’s writable General and project RELs. Enable **Private PHY Perception** to publish Observations in the active private PHY. Ordinary memory queries search Memories and current Observations across the chat’s assigned REL and active PHY using one ranked selection with exact owner-qualified references. Archive and Echo reads remain explicit REL operations.

Enable **Reliquary Ego** under **Persistent memory** on a Reliquary profile to use its approved Identity, Pins and verified summaries in native chats. The Identity occupies the profile's existing persona slot, which uses `SOUL.md` when there is no approved Identity. Enter `/identity` to view the current Identity or `/identity <exact text>` to open a draft for approval. The active PHY contains the approved Identity and the summary history. [Ego controls and profile admission](../crates/gateway/README.md#reliquary-ego)

**Profiles** and **Edit bot** share the same `SOUL.md` for a bot. If another window saves new instructions, Mercury keeps your draft and stops the save and chat refresh. Copy your edits, then select the profile again or close and reopen **Edit bot**. Apply your edits to the latest text. Choose **Save and refresh current chat** to apply the saved instructions to the next message in the attached idle chat.

### Moving a chat between projects

Close the chat before using the gateway’s [`catalog.session.move`](../crates/gateway/README.md#supported-operations). Choose a destination project or pass `project_id: null` to move out of all projects. Mercury checks both scopes and preserves the transcript, files and branch history. Unbound chats change workspace directly. With native Reliquary, moving a chat transfers its surviving captured turns, Echoes, ordinary Memories and unfinished capture work to the destination REL. Explicit saves keep their request IDs. A Memory backed by more than one chat stays hidden while each REL processes its own remaining evidence. Moving back keeps intervening rewinds. Observations and Relationships stay with the REL that formed them. Changes between projects using the same REL keep the current capture chain.

Use a Core build with REL 2.2 support on every reader. The first move between RELs upgrades any participating 2.1 files, keeps an offline original beside each one and leaves the PHY at 2.1. Allow disk space for each upgrade copy. Mercury reconciles pending rewinds and stages committed turns before transfer. Processing can resume after restart or once inference is available. If interrupted after a move starts, retry the same destination to finish the recorded handoff before resuming the chat.

### Reliquary memory context retrieval

Choose **Memory Context** in Switchboard to set the Context Agent's completion endpoint. General serves those calls when the slot is unset.

When native Reliquary is active, general memory questions use Context retrieval by default. The read-only availability probe checks the profile's connected RELs and their granted parents, along with the active PHY. The notice names RELs where it found relevant evidence. `memory_context_retrieval` answers general memory questions in the turn's selected scope. Exact Archive, Echo, Memory, and Graph tools appear on the request carrying the checked package, with dispatch authorized after that request succeeds. Reliquary records admitted REL Memory use once per receiving turn. Earlier package IDs can be passed to another Context call in the same conversation. Set `memory_context_enabled` to `false` in the profile to use direct recall.


In an eligible native Reliquary chat, ask the assistant to remember something and it can call `create_memory`. It reports pending while Gateway commits the chat. Clients can read `memory_retention` on `prompt.receipt` with `include_result` enabled. Only `saved` confirms the Memory. Personal requests require an active writable private PHY.

### Choose a Linux download

For Debian or Ubuntu on x86_64 with the required libraries available, download `Mercury-linux-amd64.deb` from the [release page](https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/latest). Check its SHA-256 against the digest for **that file and release**. In the download directory run `sudo apt install ./Mercury-linux-amd64.deb`. The leading `./` selects the local package. APT resolves dependencies, installs Mercury under `/opt/mercury` and adds the launcher to the application menu and `/usr/bin`.

For a portable install, extract `Mercury-linux-x86_64.tar.gz` into a dedicated user-writable directory and run `Mercury/bin/mercury`. Keep `bin`, `lib` and `share` together. Existing tar installers can keep their filenames and extraction commands. The smaller Debian download saves transfer bytes only.

Before an upgrade, [back up the profile and stop Mercury](local-runtime.md#upgrade-an-existing-installation). For a system install, download and verify the new Debian package and upgrade through APT. The desktop updater selects the tar archive on Linux and cannot replace a system package in place. For a dedicated writable bundle, it keeps the previous directory alongside the new one. Keep the previous installer and profile backup together for rollback.

#### How the Linux formats compare

On [v0.5.0-main.2811](https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/tag/v0.5.0-main.2811), the published Debian file was 91,757,258 bytes and the gzip archive was 118,245,185 bytes. All 3,017 regular files under the archive root matched their Debian counterparts under `/opt/mercury` by SHA-256 and mode, including the 13 files under `share/licenses`. All three symlink targets matched. Debian adds a launcher symlink, desktop entry and icon outside that directory.

A local comparison used the same 290,662,400-byte tar stream for all three encoders. These are single runs on Apple Silicon with macOS 27.0.1, Apple gzip 487.0.1 and Zstandard 1.5.7. Times and peak resident memory are process measurements from `/usr/bin/time -l`, not Linux install benchmarks.

| Encoder | Output bytes | Compress | Peak bytes | Decompress | Peak bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| `gzip -n -6` | 118,127,284 | 20.30 s | 1,507,328 | 1.02 s | 1,294,336 |
| `zstd -T1 -3` | 112,071,899 | 2.11 s | 52,985,856 | 0.78 s | 7,536,640 |
| `zstd -T1 -12` | 100,544,098 | 21.55 s | 134,512,640 | 0.67 s | 9,617,408 |

To reproduce, use `gzip -dc Mercury-linux-x86_64.tar.gz > payload.tar`, pass `-c payload.tar` to each encoder above and redirect its output to a separate file. Decode each file with the corresponding `gzip -dc` or `zstd -dc` and compare the result with `payload.tar` using `cmp`. Each decoded stream was byte-identical. The legacy `Hermes-linux-x86_64.tar.gz` also matched the Mercury payload after accounting for its root name and extra `bin/hermes` symlink. The two Debian filenames had the same digest.

Keep the existing formats. A third standalone archive would require a Zstandard decoder and another download, checksum and update path. The existing Debian package is smaller than either Zstandard trial, while gzip keeps current portable installs compatible.

## What's in it

- **Chat:**
  - streamed Markdown, tool approvals;
  - `@file`, `@folder`, `@diff` and `@url` references;
  - attachments (text, images, and WAV or MP3 clips for models that accept audio), a prompt queue, branches, group chats and subagents;
  - chats in their own windows, with the chat list kept in sync across windows.
- **Long chats:** older messages are summarized when a chat outgrows the model. The saved chat stays whole.
- **Accounts and models:**
  - Nous Portal, OpenAI Codex, xAI, MiniMax and Qwen device sign-ins;
  - API keys, custom endpoints;
  - model picker, reasoning presets;
  - configure the remote gateway's provider from the connected desktop over its authenticated JSON-RPC connection.
- **Capabilities:**
  - skills and MCP servers (HTTP, stdio, OAuth 2.1);
  - the plugin catalog, with Agent Plugins v1 packages running natively;
  - Python plugins, run in the built-in Python interpreter.
- **Routines (cron):** templates, scripts that collect data or are the whole job, monitors that run only on a change, a sidebar section with countdowns, and one chat per routine that streams its run live. **Save paused** keeps a new routine without scheduling it until you resume it.
- **Pages:** artifacts (with HTML preview in the OS webview), messaging, webhooks, profiles, agents, command center, star map.
- **Floating windows:**
  - HUD mode with native frosted glass, idle fade and click-through;
  - quick entry (⌘⇧Space);
  - a desktop pet with AI pet generation.
- **Voice:** dictation and conversation are recognized on this computer. Windows and Linux use the [built-in Rust recognizer](../docs/native-voice.md), with a custom wake phrase if you turn listening on. macOS uses installed system speech recognition.
- **Connections:** local and remote gateways (token or OAuth), SSH, Hermes Cloud discovery.

[Feature parity](../FEATURE_PARITY.md) compares desktop workflows and gateway methods with upstream. A local feature can work even when the corresponding stock RPC is unavailable.

The [backend parity plan](../BACKEND_PARITY_PLAN.md) gives contributors the implementation order and acceptance checks for Mercury’s gateway, runtime, and clients.

## Reading a public page

Include `@url:https://example.com/guide` in a prompt to attach the page text and its source. Mercury decodes HTML character references once, keeps table cells separated and preserves indentation in preformatted examples. It skips scripts, styles and document metadata. A page that needs JavaScript to show its contents may return little or no text. The extracted page is limited to 400 KiB, with a notice when the text is cut.

## Local video previews

Build Desktop with `cargo build --locked -p mercury-desktop --features video-frames`. For the desktop launcher use the same feature on `mercury-cliproxyapi-launcher`. Install FFmpeg on PATH. Both builds leave video support off by default.

In a local chat, select a model whose current catalog entry confirms image input. Attach or drop an MP4 up to 4 MiB. The [optional video plugin](../crates/plugins/video/src/lib.rs) samples the first available frame in each two-second interval of the first twelve seconds, up to six frames. It builds one JPEG in chronological order from left to right, then top to bottom. Short clips can yield one frame. The preview omits audio, later footage and motion between samples. When you reopen the chat, the draft shows one sampling and audio notice above the thumbnails. Desktop records which files are previews in the local draft. This detail stays out of the provider request. Older drafts rely on the generated filename and frame layout. Some MP4 codecs and large frames are unsupported. Decoding has a ten-second timeout.

Choose **Cancel video preview** while the clip is being prepared to stop the decoder and keep the rest of the draft.

Review the image and selected model before sending. [Desktop](../crates/desktop/src/attachments/video.rs) adds the JPEG to the draft under the normal file and message limits. Preparation sends no request. The source video stays local. Sending uses the normal image route, including eligible Responses models and the configured provider policy. A model or draft change during sampling discards the result.

## Team gateways

Desktop can connect to multiple gateways. Each gateway accepts its enrolled owner's OAuth login. The stock Teams plugin adds member enrollment and role-based access over General, project, Bot and Group chats. An owner must enable member admission. Grants apply to specific scopes. Host shell access and unrestricted tool execution stay outside ordinary member access. Teams works with memory disabled and can also use governed Reliquary RELs. [Gateway setup](../crates/gateway/README.md#teams-member-profiles) · [Teams and governance spec](../docs/teams-governance-spec-2026-12-02.md)

## CLIProxyAPI

Mercury releases use the desktop launcher from the `mercury-cliproxyapi-launcher` crate. It registers the stock provider plugin with the engine and starts the Mercury desktop. The stock `mercury-gateway` and `mercury-desktop` crates build independently.

Under **Providers → Custom Endpoints**, choose **CLIProxyAPI** under **Add an endpoint**. Enter the proxy URL and its client API key, then choose **Test connection**. The default URL is `http://127.0.0.1:8317/v1`. Mercury reads the proxy's public catalogs for context and output limits, image input, and supported reasoning levels. The model picker groups models by provider and uses the appropriate Chat Completions, Anthropic Messages, or Responses protocol.

Add a **Management key** to group models by the upstream providers that serve them. A shared model appears under each provider. The management pass reads credential listings, sampled model lists, and model definitions. Mercury falls back to public grouping if management is unavailable and stops checking a key after the proxy rejects it with HTTP 401.

Use **Group overrides** to name a group, replace its membership with case-sensitive shell patterns, or choose its protocol. Apply the override in the group editor and save the endpoint. Select a model in a specific group to use that group's protocol. The **Default route** uses Chat Completions when the model's providers use different protocols.

Set a **Billing gateway URL** and key to route inference through that gateway. Mercury continues to discover models from the proxy, then filters each group against the billing gateway's model list for its key. A group can have its own billing key. When that group declares a key variable in YAML, its route needs that variable even if the default billing key is available. Groups with their own working keys can still serve when the default key is unset. CLIProxyAPI source and billing endpoints accept HTTPS and private-network HTTP addresses.

For a headless gateway with CLIProxyAPI, run the launcher crate's gateway binary with the standard Mercury gateway arguments.

```bash
cargo run --locked -p mercury-cliproxyapi-launcher --features gateway --bin mercury-cliproxyapi-gateway -- gateway
```

Set `MERCURY_PROVIDER_KIND=cliproxyapi` along with `MERCURY_BASE_URL`, `MERCURY_API_KEY`, and `MERCURY_MODEL`. Optional settings go in the `MERCURY_CLIPROXYAPI_SETTINGS` environment variable as JSON.

```json
{
  "management_api_key": "your-management-key",
  "billing": {
    "base_url": "https://gateway.example/v1",
    "api_key": "your-billing-key"
  },
  "groups": {
    "xai": {
      "api_mode": "codex_responses",
      "billing_api_key": "your-xai-billing-key"
    },
    "fast": {
      "display_name": "Fast models",
      "models": ["gpt-*-mini", "claude-haiku-*"],
      "api_mode": "chat_completions"
    }
  }
}
```

All three settings sections are optional. You can also use the upstream plugin's `cliproxyapi.instances` section in the Mercury profile's `config.yaml` and supply its key variables through the profile's `.env`. Named instances are available as `cpa-<name>`, with a provider group suffix such as `cpa-main-devin`. Use `model.provider` and `model.default` to select a named default. The imported selection also honors `model.api_mode` and `model.base_url` when supplied. Set `model_overrides` or `catalog_provider` under `providers.<CPA profile name>` to override or fill in model metadata. Set `CPA_LOCAL_API_KEY` and optionally `CPA_LOCAL_BASE_URL` for the `cpa-local` instance. An unset key keeps that endpoint visible for setup.

CLIProxyAPI reads the profile’s `.env` each time it loads settings. The `reload.env` RPC rereads that file and reports how many values are new or changed since the last reload for this profile. It leaves running sessions, the process environment and child processes unchanged.

Native clients can list the current provider and saved CLIProxyAPI endpoints with `model.options`. Pass a provider or group handle from that response to `session.create` or the session model update. Clients can also use `generation_options.provider_group` to choose a group on the selected endpoint. Provider-admin clients save a provider key with `model.save_key` (sealed in the credential store, never echoed back; the reply carries the refreshed provider row and the at-rest storage policy) and clear one with `model.disconnect`, which refuses when nothing is stored for the slug. Both writes share `provider.set`'s provider-admin gate and, for the active provider, its busy gate.

Mercury saves the catalog after discovery, including group membership, model limits, and routing metadata. Startup loads it from disk. A new billing route can reuse the source catalog when it shares the proxy URL, client key, and management key. Opening the model picker or calling `model.options` refreshes a catalog after 30 seconds, with the saved list available if the refresh fails. A successful empty catalog clears the old models. When moving from Python, run discovery once to warm Mercury's credential-scoped cache. Choose **Refresh** in the model picker or pass `{"refresh":true}` to `model.options` to reload immediately.

## Claude API and native model providers

Choose **Providers → API keys → Claude API (paid)**. Enter your [Claude Console](https://platform.claude.com/) API key, choose **Discover models**, select an available model and save. Discovery reads the model catalog. Sending prompts uses separate API billing. Existing saved Anthropic endpoints remain available with their original keys and routing settings.

For the bundled gateway, select `MERCURY_PROVIDER_KIND=claude-api`, set `MERCURY_MODEL` to your model ID and provide `ANTHROPIC_API_KEY` through your secret manager. An explicit `MERCURY_API_KEY` takes precedence. Leave `MERCURY_BASE_URL` unset. Mercury pins discovery and inference to `https://api.anthropic.com/v1`, refuses redirects and rejects subscription tokens. Native provider plugins require explicit selection and cannot be used as automatic fallback routes. Failures stay on the selected provider.

Mercury recognizes the v2 manifest for [Claude Subscription DirectSDK](https://github.com/NousResearch/hermes-official-plugins/tree/main/claude-subscription-directsdk). Installation stops before loading its Python entry point or running its commands. [Anthropic's authentication rules](https://code.claude.com/docs/en/legal-and-compliance#authentication-and-credential-use) prohibit routing third-party requests through consumer subscription credentials. Mercury does not sign in through Claude Code, read its credentials or convert a subscription selection into a paid request.

## Command Code

Under **Providers → Accounts → Command Code** (or **API keys → Command Code**), paste a Command Code API key and choose **Discover models**. The catalog at `https://api.commandcode.ai/provider/v1/models` is public, so discovery works before a key is entered; inference still requires one. Each model lists `supported_endpoints` (`/chat/completions`, `/responses`, `/messages`) and Mercury routes to the matching native wire — Responses for `gpt-*`, Messages for `claude-*`, Chat Completions otherwise — and saves that route with the endpoint so compaction, plugin inference, and remote sessions reuse it. A `400 unsupported_model` re-resolves the route once from the catalog. Command Code takes `Authorization: Bearer` on every route, including Messages, and Mercury adds `anthropic-version` there.

### Zero Data Retention

Command Code only enables Zero Data Retention per request through an `x-cmd-zdr: 1` header; without it the default retains prompts for up to 30 days and free models may be used for training. Mercury therefore exposes a labeled **Zero Data Retention** switch, **on by default** for a new endpoint, and sends the header on every inference, compaction, plugin-structured, and delegated request. The provider label and model rows show **ZDR enforced** or **ZDR off**. Because ZDR is fail-closed, a model with no ZDR-capable upstream refuses the request with `422 cmd_zdr_no_providers`; Mercury names the model, links the ZDR docs, and lets you turn ZDR off for that model or pick another — it never silently downgrades. On some models ZDR routes to a pricier upstream at pass-through cost and meters at default plan usage, and it only accepts client-executed `function` tools (all Mercury sends). The setting travels to a remote gateway through `provider.set` and survives a restart.

```bash
# Headless: ZDR is on unless disabled.
MERCURY_PROVIDER_KIND=commandcode
MERCURY_API_KEY=...                     # or COMMAND_CODE_API_KEY / CMD_API_KEY
MERCURY_MODEL=claude-sonnet-5-5         # default: deepseek/deepseek-v4.1-flash
MERCURY_COMMANDCODE_ZDR=0               # or CMD_ZDR=0 to accept the default retention posture
```

`MERCURY_COMMANDCODE_ZDR` wins over `CMD_ZDR` for an environment-configured provider. A saved endpoint keeps its own retention setting. There is no usage or credits API; `provider.usage` reports that it is unavailable and billing lives in Command Code Studio (`https://commandcode.ai/studio`). A `403 upgrade_required` is surfaced with that link.

### Provider fallbacks

In **Settings → Model → Provider fallbacks**, add backup models in priority order for chat, messaging, and scheduled jobs. Room model pins and scheduled job provider pins take precedence. A messaging chat opened in Desktop names the model its route runs: the pinned room model, otherwise the chat's own `/model` pick, otherwise the profile default. When a saved pick's endpoint no longer loads, the composer keeps that pick's name and says the endpoint changed instead of showing the profile default. Reading it starts no turn and leaves the profile's model alone. A fallback can use the current provider or a saved endpoint with its own credentials. For CLIProxyAPI routes, choose a provider group to use its credentials and routing settings. Leave the protocol on **Discover automatically** to use model discovery or choose the protocol explicitly. Delegation can inherit the chat chain or have its own.

Mercury tries the next route on authentication, quota, connectivity, or provider availability failures before the current request has streamed text. Completed tool calls stay in the conversation. A new turn starts with the primary route again unless the provider has declared a rate-limit window through `Retry-After`.

Headless clients can set `fallback_providers` and `delegation_fallback_providers` in the profile's `agent-settings.json`. Each entry contains a `provider` target (`chat`, `endpoint:<saved ID>`, `account:<managed account ID>`, or a named `cpa-<name>[-<group>]` route), a `model` ID, and optional CLIProxyAPI `provider_group`, `api_mode`, and `base_url` fields. Omit the delegation setting to inherit the chat chain, or set it to an empty list to use only the configured delegation provider. Mercury also imports named CPA entries from the profile's YAML `fallback_providers` and `delegation.fallback_providers`. A native chain configured for the same scope takes precedence.

### Using a Devin subscription

Sign in to Cognition from CLIProxyAPI. On Windows, run the login command from your CLIProxyAPI installation and use the config file that the proxy normally runs with.

```powershell
.\cli-proxy-api.exe -config .\config.yaml -devin-login
```

Start the proxy with the same config, then enter its URL and client API key in Mercury. Choose **Test connection** and select a `devin/...` model under **Devin**. CLIProxyAPI holds the Cognition login and sends requests through the Devin credentials configured in the proxy. Your Cognition plan governs model access and usage. Leave the billing gateway URL blank for a direct connection to CLIProxyAPI. Add a separate **Management key** to check account health and quota from local chat.

| Command | Result |
| --- | --- |
| `/cpa` | Account health by provider for each configured CLIProxyAPI instance |
| `/cpa current devin` | Devin account state, cooldowns, request counts, and last recorded quota for the current proxy |
| `/cpa quota current devin` | Live Devin daily and weekly usage, resets, and plan when the vendor supplies them |

Use a saved endpoint's name with spaces replaced by hyphens, or its endpoint ID, in place of `current`. Devin live quota requires CLIProxyAPI v7.3.2 or newer so the proxy can fill in the provider token in the request body. Account reports show short labels, quota, and plan. The provider token stays in CLIProxyAPI.

### Live quota and messaging

`/cpa quota` shows usage. Run `/cpa quota <endpoint> [provider]` to check one proxy, optionally limited to one provider. Available adapters include Claude, Codex, xAI, Antigravity, Devin, Kimi, and quota plugins advertised by CLIProxyAPI, such as Kiro. Use `plugin` to select all quota plugins or the specific provider name to select one. Set `status_enabled: false` under `cliproxyapi` in the profile's `config.yaml` to disable `/cpa` while keeping model discovery and inference active.

Operators can run the same `/cpa` commands through Mercury's stock Discord, Telegram, Slack, and WhatsApp connections. Discord takes the arguments in its optional `args` field. Slack uses the `/cpa` command from Mercury's app manifest and also accepts `!cpa` in messages. Update the Slack app manifest to add the slash command to an existing installation. Discord and Slack slash results are private to the requester. Telegram and WhatsApp reply to the command in the source conversation.

On stock Telegram, `/model` opens the endpoint and provider-group picker. `/model --refresh` reloads the current proxy catalog and refreshes a saved endpoint when you open it from that picker. Use `/model show <saved endpoint ID> --refresh` to reload a saved proxy. Selection applies to the conversation where you opened the picker. An operator can set the profile default for new conversations with `/model <model ID> --provider <route> --global`.

For Telegram configured through the desktop's manual setup, add the allowed users who can run `/cpa` to **CLIProxyAPI operators** under **Messaging → Telegram**. The headless setup accepts the same grants through `gateway telegram configure --cpa-operator-id ID`.

### Bot desktop idle window

The optional computer-use plugin (the gateway's `computer-use` feature, off by default) retires an unused session's bot-owned screen driver after `bot_desktop.idle_stop_minutes` in the profile's `config.yaml` (default 30; `0`, a negative number, infinity or NaN means never). A person holding the screen lease keeps it running, closing the session's final viewer retires it sooner, resuming a session cancels a pending stop, and a takeover claimed before retirement makes it stale so it does not stop the screen.
The optional browser plugin (the gateway's `browser` feature, off by default) registers a `browser` tool (`navigate`, `screenshot`, `fill_login`, `download`) that drives a headless Chromium-family browser in its own user-data directory under the profile's `browser-sandbox/` folder. `browser.executable` in the profile's `config.yaml` names the browser to start, and a path that is not a file leaves the target unavailable; without it `MERCURY_BROWSER` is used, then an installed browser. `browser.unattended: true` grants a standing session permission instead of a decision for every call. Logins saved for `fill_login` live sealed in the profile's `vault-fill.json`, bound to one origin, and a time-based code is generated from the saved seed. Every call is admitted through the profile's `machine-access.json` journal: a decision is bound to the named machine, profile, session and action, a takeover refuses every action until the holder hands back, and revoke or reconnect stales earlier admissions.

## Optional model runtimes

| Adapter | Support |
| --- | --- |
| [Named mixtures](../crates/plugins/moa/src/lib.rs) | Optional Rust adapter and [one-shot runner](../crates/plugins/moa/examples/mixture.rs) for saved endpoints with structured output. The optional `moa` Desktop build feature adds local chat support. |
| [Codex app-server](#codex-app-server) | Optional, one-turn gateway CLI client. Mercury 0.5.0 with Codex CLI 0.169.0 on Windows. Conversation only, with an isolated runtime home and no action grants. |
| [Subscription proxy](#subscription-proxy) | Optional local gateway CLI listener for one profile's OpenAI-compatible subscription account. No listener and no traffic capture unless the profile opts in and the operator starts it. |

With the optional `moa` feature enabled, enter `/moa --preset review Compare these alternatives` in a local owner chat. Use `/moa Compare these alternatives` for the default preset. The plugin sends only the question to the preset endpoints. Each call may incur costs. The command takes no attachments, uses no tools and leaves the ordinary model selected. **Stop** cancels outstanding calls. Reopen the conversation to see the ordered outcomes and reported usage, including partial failures and stopped turns. Ordinary chat requires neither this feature nor a preset file.

Create `moa.json` in the selected Mercury profile. Replace each example ID with a saved endpoint ID from that profile and each model with a model available there. Use reviewed presets, explicit `endpoint:<id>` targets with saved keys, and model IDs without `opencode/` or `opencode-go/` prefixes. Endpoint groups and keyless routes are excluded.

```json
{
  "default_preset": "review",
  "presets": {
    "review": {
      "reference_models": [
        {"provider": "endpoint:first-id", "model": "first-model"},
        {"provider": "endpoint:second-id", "model": "second-model"}
      ],
      "aggregator": {"provider": "endpoint:first-id", "model": "summary-model"}
    }
  }
}
```

Run from the checkout. Each advisor receives the question, then the aggregator receives the question and successful answers. These requests may incur provider charges. Leave out the final name to use the default preset.

```sh
echo "Compare these alternatives" | cargo run --locked -p mercury-moa-plugin --example mixture -- /path/to/profile review
```

The runner accepts one to eight distinct advisor slots, a question up to 32 KiB and answers up to 16 KiB each. Each advisor and the aggregator must return a JSON object with only a nonblank `answer` string. An invalid reply fails that slot but retains any reported usage. It offers no tools. It prints ordered advisor outcomes, aggregation status and the final answer as JSON. No usable advice skips aggregation. A missing final answer returns a nonzero exit code. Outcomes count logical slots.

`advisor_spend` lists every advisor in the same order with its endpoint, model and the tokens its provider reported. `aggregator_spend` holds the single aggregation request and is `null` when aggregation was skipped. `tokens` is `null` when a reply carried no usage or the request was cancelled before one arrived. That is different from a reported zero, and the provider may still charge for it. A rejected answer keeps its reported tokens. `cost_micros` is in millionths of a US dollar and appears only for an endpoint and model with an entry in the profile's [`prompt_cache_prices`](../crates/gateway/README.md#prompt-cache-maintenance). Requests the engine retried before a reply arrived are not listed.

Rust callers can cancel in-flight work through `Presets::run`. Cancellation cannot undo a request already accepted by the provider.

### Codex app-server

Build the optional command with `cargo build --locked -p mercury-gateway --features codex-runtime`. The command is local to the operator. It starts no listener and leaves ordinary provider chat and the Desktop model picker alone.

Choose a trusted project and a local profile. Set up Codex CLI 0.169.0 with `CODEX_HOME` pointing to a dedicated `codex-runtime` directory immediately inside that profile. Configure its provider there. The child gets no ambient provider keys or Mercury sign-in. Use an absolute path to the native Codex executable, including on Windows. A package manager's shell wrapper is insufficient.

Save `codex-runtime.json` in the profile directory. Use the absolute directory of your project and the provider and model IDs configured in that Codex home.

```json
{
  "enabled": true,
  "project": "/work/example",
  "model": "gpt-5.4",
  "provider": "openai"
}
```

```sh
mercury-gateway codex-runtime list /path/to/profile
printf '%s' 'Summarize these notes' | mercury-gateway codex-runtime run /path/to/profile /path/to/codex
```

Each run starts an ephemeral thread. The client requests a read-only sandbox with environment access disabled. It verifies the project and route before sending the prompt and never accepts runtime action requests. The newline-delimited JSON stream shows text deltas, declined requests and a final report with the client and runtime versions, approval mode, last action and completion reason. Ctrl+C interrupts the current turn. A missing or unsupported runtime reports `unavailable`. Only the tested version is enabled because the empty environment list is experimental.

Set `enabled` to `false` or remove the selection file to hide this adapter. A nonlocal terminal backend also removes it from `list`. The [runtime tests](../crates/plugins/codex-runtime/src/tests.rs) include an installed-client check with a temporary project and a loopback Responses fixture. Set `MERCURY_TEST_CODEX` to the absolute executable path and run `cargo test --locked -p mercury-codex-runtime-plugin --lib -- --include-ignored`.

### Subscription proxy

Build the optional command with `cargo build --locked -p mercury-gateway --features subscription-proxy`. The command is local to the operator and starts no listener unless the profile opts in and the operator runs it. It logs no request bodies and leaves ordinary provider chat alone.

Save `subscription-proxy.json` in the profile directory. Choose the profile's own saved account: `nous` (Nous Portal) or `xai-oauth` (xAI). The listen address defaults to `127.0.0.1:8645`.

```json
{
  "enabled": true,
  "account": "nous",
  "listen": "127.0.0.1:8645"
}
```

```sh
mercury-gateway subscription-proxy status /path/to/profile
mercury-gateway subscription-proxy serve /path/to/profile
```

`serve` reads only that profile's credential store and renews the sign-in when near expiry. It attaches the profile's token to upstream requests and leaves the client's bearer, cookie and `x-api-key` behind. A request may use `POST /v1/chat/completions`, `POST /v1/completions`, `POST /v1/embeddings` or `GET /v1/models`; every other path or method is refused before a credential is read. Response status, body, SSE streams and the `Content-Type`, `Location` and `Retry-After` headers are relayed unchanged; an upstream redirect is returned rather than followed. Cancelling the client connection drops the upstream request.

Only numeric loopback addresses are allowed. Any local process that can connect can use the selected subscription. The proxy checks the host and browser origin, rejects cross-site requests and limits request bodies to 1 MiB. Rotating the profile's saved account takes effect on the next request, including one upstream refusal retried once with the rotated token; revoking it makes requests answer `401` without contacting the provider. Another profile's credentials or configuration are never read.

A listener serves one profile. A second profile that enables the same address fails to bind. Stop the listener with Ctrl+C. Set `enabled` to `false` or remove the selection file to prevent another start. The [adapter tests](../crates/plugins/subscription-proxy/src/tests.rs) cover the guards, routing, account rotation and revocation and client cancellation; the [gateway test](../crates/gateway/tests/subscription_proxy.rs) covers the CLI opt-in and a signed-out profile.

## Python plugins

Mercury runs compatible Python plugins (`plugin.yaml` and `__init__.py` with `register(ctx)`) using the bundled interpreter. Check the [plugin SDK contract](../crates/engine/assets/plugin-sdk-contract.json) or `plugins.list` for supported registrations and when they take effect.

- `mercury-python-host`, a small Rust program, embeds CPython through [PyO3](https://pyo3.rs). Each enabled Python plugin runs in its own host process, so a crashing plugin can't take the app down.
- Each package ships a pinned, checksummed CPython 3.13 runtime from [python-build-standalone](https://github.com/astral-sh/python-build-standalone), with tests, IDLE, Tk and headers removed:

  | Platform | Interpreter library | Where it ships |
  | --- | --- | --- |
  | Windows | `python313.dll` | `python\` next to `Mercury.exe` |
  | macOS | `libpython3.13.dylib` | `Mercury.app/Contents/Resources/python` |
  | Linux | `libpython3.13.so.1.0` | `lib/mercury/python` |

- A plugin can register tools, slash commands, hooks, a memory provider, system prompt sections and `@` references. Prompt sections and references take effect at the next prompt snapshot. Mercury records a Python messaging platform registration without starting a native adapter.
- Mercury keeps its own provider API key and CLIProxyAPI settings out of plugin processes, including when a plugin's own configuration names one of those variables. Python plugin code sees the rest of the app's environment, so a tool whose `requires_env` names a variable you exported still appears. A stdio MCP server that a plugin declares starts with less, as in Hermes Agent: `PATH`, `HOME`, `USER`, `LANG`, `LC_ALL`, `TERM`, `SHELL`, `TMPDIR`, `XDG_*`, the Windows system and location variables, `HERMES_HOME` for the profile, and the `env` and settings the plugin configures.
- In a stdio server’s `mcp.json` `env` block, `${NAME}` can use an inherited variable or a `PLUGIN_CONFIG_*` value supplied to this plugin. For example, `"CACHE": "${PLUGIN_DATA}/${USER}"` sets a cache path when `USER` is available. If any referenced variable is absent, unavailable to the plugin or invalid Unicode, Mercury omits the entire entry. An empty value is valid. Mercury substitutes values once. The existing `${PLUGIN_ROOT}`, `${PLUGIN_DATA}` and `${config.key}` placeholders still work. Arguments, working directories and HTTP requests do not gain access to parent variables.
- Its tools run beside each other, so a slow one does not hold up other chats. Cancelling a reply stops an async tool at its next `await`; Python cannot interrupt one that blocks.
- A desktop page (`desktop/plugin.js`) opens from **Capabilities › Plugins** in a web view without network, files or access to your chats. It gets React and the page part of the plugin SDK. Docked panes, themes, command palette and composer extensions remain unsupported.
- Tool hooks include `pre_tool_call` (which can block a call), `transform_tool_result` and `post_tool_call`. The host also supports `on_session_end` and `on_session_delete`.
- Approved Python dependency declarations are installed as wheels into a package generation in the plugin's data folder. Plugin entry points load when the harness uses the plugin.
- An import of an unavailable private Hermes module fails activation. Check the reported compatibility details or run that plugin through a compatible upstream installation.

The [Python host reference](../crates/python-host/README.md) documents process startup, protocol versioning, framing, cancellation, and verification.

With the catalogue's **Plan mode** plugin enabled, new chats start with Plan Mode off. Use `/planmode on` in the chat you want to plan in, `/planmode status` to check its state, and `/planmode approve` or `/planmode off` to leave it. While it is on, write the plan under that chat's workspace `.hermes/plans/` directory.

**Google Workspace via gwscli** uses a standalone `gwscli` install. If the app cannot find it, set `gwscli_path` to the executable's absolute path in the plugin settings. Use `/gwscli` to check the accounts the plugin sees. Mercury asks for a one-time confirmation for the writes and reads the plugin marks for approval.

### Catalog plugin provenance

Mercury records each catalog plugin's HTTPS repository, pinned commit, package subdirectory, and checkout fingerprint. For Python plugins it also records the requirements and the selected wheel installation's fingerprint. The profile owns the admission policy at `plugins/policy.json`. A profile without this file has no dependency approvals, standing tool approvals or revocations.

In **Smart** approval mode, a profile owner can allow specific tools from a reviewed local stdio or embedded Python plugin to run without prompting each time. In `plugins/policy.json`, add a `tool_approvals` array. For each entry, copy the exact `name`, `revision` and complete `provenance` object from the reviewed plugin in `plugins/installed.json`. Add a `tools` array of exposed names such as `["mcp_whiteboard__list", "mcp_whiteboard__read"]`. Preserve the other policy entries. Every call to a listed tool can run with arbitrary arguments, so review its effects first. Wildcards are invalid.

Remove the entry to restore normal review. Mercury checks the grant again after refreshing the tool list. A change of revision or provenance requires a new grant. Manual mode and a plugin's explicit requests for confirmation still prompt. This setting has no effect on HTTP connectors, client-supplied tools, generated resource and prompt methods, or native tools. A tool approval cannot enable a plugin, install dependencies or override revocation.

To approve Python dependencies, add a `dependency_approvals` entry for the reviewed plugin name, repository, commit, subdirectory, and exact requirement list from the package manifest. Use an empty `subdir` for a package at the repository root. A dependency approval covers the declared requirements at that pin. The wheel installer resolves them and Mercury fingerprints the resulting generation.

```json
{
  "dependency_approvals": [
    {
      "name": "example",
      "source": {
        "repository": "https://github.com/example-org/example-plugin",
        "commit": "0123456789abcdef0123456789abcdef01234567",
        "subdir": ""
      },
      "requirements": ["example-lib==1.0"]
    }
  ],
  "revocations": [
    {"kind": "plugin", "name": "retired-plugin"}
  ]
}
```

A source revocation uses `{"kind":"source","repository":"https://github.com/example-org/example-plugin"}`. Add `commit` to restrict it to one revision across that repository's plugin packages. Write policy changes with an atomic file replacement or the engine's `plugins::write_policy` API. The gateway's `plugins.list` reports the policy and artifact status separately from the saved enabled preference.

In **Capabilities › Plugins**, open a plugin review and choose **Check compatibility**. Mercury inspects the pinned package in temporary storage. The review names unavailable desktop contributions and offers installation when the package has a supported part.

The desktop checks the catalog at launch and the gateway checks daily. Automatic updates require matching provenance and a reviewed catalog pin for the same repository and subdirectory. A failed update keeps the installed copy. Disabled plugins stay disabled. A withdrawn package stays installed and stops receiving updates.

A new profile can review messaging packages against the bundled catalog. If a saved catalog or withdrawal record is damaged, the Plugins page can still show bundled entries. Import review cannot confirm a package from that fallback. Refresh the catalog in this profile and repeat the review. A cache from an older release must include platform restrictions.

In **Messaging**, Feishu / Lark, Weixin / WeChat and QQ Bot point to catalog packages. Review each package and authorize it again in the destination profile where supported. These entries provide no native connection. Mercury skips upstream Labs settings and credentials for DingTalk, WeCom and Yuanbao. See [migration limits](../docs/limits.md#boundaries-that-affect-operators).

Reinstall a legacy plugin from a reviewed catalog pin to record its evidence. Back up any local source edits before reinstalling a drifted plugin. If a package moves to a new repository or subdirectory, review the new source and uninstall the old package before installing from the new pin.

## Build from source

Install a recent stable Rust (`rustup update stable`), Git, and [Zig 0.16.0](https://ziglang.org/download/). Put `zig` on `PATH`, or set `ZIG` to its absolute executable path. The `embedded-herdr` feature builds the pinned Herdr terminal core into Mercury; the Python plugin host is a separate binary that must be built beside the desktop executable.

Platform prerequisites:

- **macOS (Apple Silicon):** install Xcode Command Line Tools with `xcode-select --install`.
- **Linux (x86_64):** install a C/C++ compiler, `pkg-config`, `curl`, `rsync`, and the development libraries used by the [CI workflow](../.github/workflows/build.yml). On Ubuntu 24.04:

  ```bash
  sudo apt-get update
  sudo apt-get install -y build-essential pkg-config curl rsync \
      libxkbcommon-dev libxkbcommon-x11-0 libwayland-dev libdbus-1-dev libasound2-dev libfontconfig1-dev \
      libgtk-3-dev libwebkit2gtk-4.1-dev libsoup-3.0-dev libjavascriptcoregtk-4.1-dev libxdo-dev
  ```

- **Windows (x64):** install Visual Studio 2022 Build Tools with **Desktop development with C++** and a Windows SDK, use the `stable-x86_64-pc-windows-msvc` Rust toolchain, and install the Microsoft Edge WebView2 Runtime. Git for Windows must provide `sh.exe` on `PATH` for shell commands. Run the Windows commands below in PowerShell.

From the repository root, use the pinned CPython runtime shipped in releases. On macOS and Linux, import both environment settings one line at a time so paths containing spaces stay intact:

```bash
python_settings=$(scripts/python-runtime.sh)
while IFS= read -r setting; do
    export "$setting"
done <<EOF
$python_settings
EOF
cargo build --locked -p mercury-python-host
cargo run --locked -p mercury-cliproxyapi-launcher --features embedded-herdr --bin mercury-cliproxyapi-desktop
```

On Windows, add the Python DLL directory to this shell's `PATH` and stage the pinned ConPTY helpers next to the debug executables:

```powershell
$env:PYO3_PYTHON = ./scripts/python-runtime.ps1
$env:PATH = "$(Split-Path -Parent $env:PYO3_PYTHON);$env:PATH"
cargo build --locked -p mercury-python-host
$fixture = ./scripts/prepare-herdr.ps1
$target = (cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json).target_directory
Copy-Item -LiteralPath (Join-Path (Split-Path -Parent $fixture) "conpty") -Destination (Join-Path $target "debug") -Recurse -Force
cargo run --locked -p mercury-cliproxyapi-launcher --features embedded-herdr --bin mercury-cliproxyapi-desktop
```

To launch the desktop without the CLIProxyAPI provider, run `cargo run --locked -p mercury-desktop --bin mercury` in the same shell.

For local PDF page rendering, install Poppler's `pdftoppm` in an absolute directory on `PATH` and add the optional `pdf-pages` feature to the Desktop build. Discovery and rendering select the first executable in those directories (`pdftoppm.exe` on Windows). Empty and relative entries are ignored. Mercury refuses the whole batch if the renderer returns a duplicate page number, a page outside the requested range or a link instead of a regular page file. For example, run `cargo run --locked -p mercury-desktop --features pdf-pages --bin mercury` or use `--features embedded-herdr,pdf-pages` with the launcher.

Choose a vision model and use **Attach file** or drop a PDF on the chat. The document plugin renders pages locally as numbered PNG attachments. Check the draft before sending. The PDF must fit the 4 MiB file limit. All rendered pages must fit the available slots and byte limits together (eight files, 4 MiB each, 8 MiB combined). A missing renderer or oversized batch shows an error and leaves the draft intact. Rendering times out after 20 seconds.

Run the workspace tests in the same shell after setting up Python:

```bash
cargo test --locked --workspace
```

The packaging scripts are `scripts/package-macos.sh`, `scripts/package-linux.sh` and `scripts/package-windows.ps1`. Pushing a `v*` tag builds all three platforms and publishes them as a GitHub Release. Tags containing a hyphen (such as `v0.2.0-rc.1`) publish prereleases; other `v*` tags publish full releases.

The [prerelease workflow](../.github/workflows/daily-prerelease.yml) is scheduled for 9:15 a.m. and 9:15 p.m. Pacific. It publishes packages from the latest passing `main` build if there is a newer build to ship.

## Layout

| Path | What |
| --- | --- |
| `crates/engine` | Agent engine: providers (OpenAI-compatible, Anthropic, Responses), tools, MCP, subagents, accounts, plugins, references |
| `crates/library` | Local storage: sessions, projects, bots and groups, webhooks, profiles |
| `crates/gateway` | JSON-RPC gateway server and client, webhook receiver |
| `crates/desktop` | The Iced app, which also runs the gateway (`mercury gateway`) |
| `crates/python-host` | Embedded CPython that runs Python plugins |
| `benchmarks/` | Benchmark harness and results |

Chat history and the catalog live in `mercury.db`. The [session storage guide](../crates/library/README.md#storage-and-concurrency) explains the profile layout and migration of earlier JSON data.

## Credentials

Saved API keys and sign-in tokens are encrypted with a key kept in the macOS Keychain, Windows Credential Manager or the Linux Secret Service. Without one (a headless Linux host), they stay in files only your account can read. macOS may ask after an update whether Mercury may use the key.

The Accounts page shows a borrowed upstream CLI sign-in only while its token is current. A saved Mercury account takes precedence. If its sign-in is unavailable, select **Sign in again** or **Remove** in Accounts. Removing the saved sign-in leaves CLI accounts untouched and reveals a current CLI sign-in for the same provider. If the local store cannot be read, recover that account before using this route. If the account changes while a request waits for renewal, confirm the new sign-in and retry the request.

A failed token renewal is not the same as an ended sign-in. Mercury asks for a new sign-in only when the provider ends the grant: an authorization refusal, or a token error such as `invalid_grant`, `invalid_token`, `token_revoked`, `token_invalidated`, `unauthorized_client` or `refresh_token_reused`. A rate limit, a provider outage or a request the provider calls invalid leaves the saved grant in place and reports that the sign-in is unchanged, so a temporary failure never costs a device flow.

Qwen uses the Qwen CLI’s own credentials. Mercury checks their availability without contacting a provider. During renewal, Mercury clients coordinate through `.mercury-qwen-refresh.lock` beside the credentials. If a sign-out or a different login is detected while renewal is pending, Mercury discards the late response. Confirm the account before retrying.

## Not done yet

- **Live verification.** Packaged Windows and Linux smoke tests and [CLIProxyAPI fixtures](../crates/providers/cliproxyapi/PARITY_SPEC.md#local-acceptance-results) cover specific workflows. A reachable cloud agent, signed-in vendor accounts and live billing attribution need separate checks. SSH was tested against a local OpenSSH server with a stand-in for the remote Hermes.
- **Updates.** Installation requires user confirmation. Signing and notarization depend on the release environment.
- **Compatibility.** See the [stock gateway method inventory](../FEATURE_PARITY.md#gateway-contract-inventory) and [desktop plugin limits](#python-plugins).

## Related docs

- [Local runtime and recovery](local-runtime.md)
- [Gateway and headless operations](../crates/gateway/README.md)
- [Build and verification](development.md)

## Notes

Mercury is an independent community project. See [licenses and notices](../README.md#license).
