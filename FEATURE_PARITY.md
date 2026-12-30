# Mercury desktop feature parity

The desktop comparison below records the 25 November 2026 audit against Hermes v0.23.3 at `caafe5389ae585ef77387a962aee05b1bcf17029`. The migration branch began at `0284ce17d9bf9ed2f1832ad8950dfac2394d45ab`. The runtime, messaging, packaging and [gateway inventory](#gateway-contract-inventory) updates reflect Mercury v0.3.1 source at `e2fef0cd09`. The gateway comparison uses a separate v0.23.5 contract. [Desktop release notes](https://github.com/NousResearch/hermes-agent/releases/tag/v0.23.3) · [Desktop guide](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/website/docs/user-guide/desktop.md)

## What runs

The native `mercury` executable runs the Iced desktop, profile gateway and embedded Herdr terminal roles. The Rust engine runs turns, streams replies, asks for approval and saves results. HTML artifacts use the OS webview. [The packaged Python host](crates/python-host/README.md) embeds CPython and runs each supported plugin in a dedicated process. Plugins can register tools, hooks, slash commands and memory providers with `register(ctx)`. The gateway owns profile access.

The original audit labels real service or window checks on Apple Silicon macOS **verified live**, automated behavior checks **tested** and compilation plus source review **built**. Those observations apply to their recorded builds. Current source coverage does not certify a new live run. See [Windows gateway and terminal results](ONE-GATEWAY-HERDR-PLAN.md#verification-on-windows-23-november-2026) and the [platform build workflow](.github/workflows/build.yml).

## Shell

Dark mode is the redesign's portal shell (`desktop/src/portal_shell.rs`): the global rail (Chats, Agents, Messaging, Capabilities, Library, Routines, Star map, plugin pages; notifications, usage and Settings at the foot), one rounded workspace frame over the artwork holding the agent sidebar (machine card, agent cards, chats) and the stage, the developer rail (files, terminal, review, library, agents), and the status bar on the canvas, whose menus are Backend, Approval mode, Customize, Context usage (the conversation's estimated tokens by kind against the model's window, with Compact conversation running /compress) and System resources (memory, GPU busy and GPU memory: macOS reads the accelerator's statistics through ioreg, where GPU memory is the unified RAM it holds; an NVIDIA card is read through nvidia-smi with its VRAM total; the GPU is sampled only while the menu is open). A new chat is the composer alone, centred; for someone who has been through the introduction it carries the redesign's landing (discovery/starter-ideas.tsx): "Welcome to Mercury" before a first finished task, "Welcome back." after one, "Good to see you again." after a month away (with Continue a recent chat), and four starter ideas under the composer that send like a typed message, with Hide ideas / Show ideas; they leave on their own after two chats finish a task. Once two chats have finished a task, the landing asks "How’s Mercury going so far?" (check-in.tsx: two tasks to try, the introduction again, Going well / Could be better, Dismiss), and a dismissed check-in waits in the notifications tray. Someone whose library already held chats meets "Hermes got a new look" (rename-splash.tsx: Sessions → Chats, Profiles → Agents, Artifacts → Library, Cron jobs → Routines, Gateways → Machines, with their counts; a row goes to its new home, Esc closes it, the tray reopens it) instead of the newcomer welcome, and gets no starter ideas. When Nous Portal is the provider but is not signed in and the free tier cannot carry the chat, a message is held instead of sent (held-exchange.tsx): "I can do that", with Sign up to start, which runs the Portal sign in and then sends the held message. "Share usage stats?" is offered from the notifications tray until answered, explained in "Help improve Hermes" (Share stats / Not now / No thanks, See what's shared), and switched off in Settings › About. Only on a yes, once a day, it posts one shared-metrics v3 package to Nous's telemetry endpoint: a random install ID, OS family, architecture, app version and a single hermes.client.active counter (checked against hermes.shared_metrics.v3.schema.json); a finished UTC day also posts its own shared-metrics v4 package with the long-frame histogram (`hermes.desktop.long_frames.sum`: uncapped frame counts in the 50 ms–100 ms, 100 ms–250 ms, 250 ms–1 s, 1 s–5 s and 5 s+ buckets, plus the day's visible-time bucket, from frames iced drew while the window was visible), kept in `usage-frames.json` and sent apart so a backend that refuses the histogram still takes the day's activity; upstream's richer counters (tasks, tools, models, skills) are not collected by this build; a conversation is one centred column. Pages (Settings, Capabilities, Library, Agents, Routines) fill the frame in place of the chat sidebar. The list→detail pages carry their list in the frame's leading panel, as Chats does: Routines groups routines under NEEDS ATTENTION / SCHEDULED / PAUSED with status-tone dots and opens one under its breadcrumb and header (Run now, Pause/Resume, Edit, Delete); Agents lists every profile with its tile and DEFAULT chip and opens one under the agent header (tile, machine, folder, Open chat, Overview/Settings tabs) with its stats and SOUL.md; its Settings tab trades the panel's agent list for the agent's settings menu (Back to agents, then Agent / Behavior / Capabilities / Access / Runtime sections) and draws each section in the stage: General and Instructions (SOUL.md) natively, Model, Chat, Memory, Voice, Safety, Browser (vault), Providers (custom endpoints), Workspace and Limits as the app's own settings pages, and Tools, Skills, Connectors, Plugins, Messaging and Routines as links to their pages. Chat, Memory, Safety, Workspace and Limits edit any agent in place: the page reads and writes that agent's own settings file (its memory provider through that agent's own local gateway), never this window's, and the agent uses them from its next chat. Model, Voice, Browser and Providers edit another agent in place too (`desktop/src/agent_prefs.rs`): Model picks Nous Portal or one of that agent's saved endpoints and its model ID (its desktop-preferences.json), Voice sets read-aloud, wake word, speed and language (its voice-settings.json), Providers lists, adds and removes its custom endpoints (keys sealed in its own store, never shown back), and Browser is its own credential vault. Adjustment: upstream reaches another agent's model and keys through that agent's backend; here they are that agent's local files, so its window need not be running, and voice choice by name is left to its own window, where the system voices are listed. Every page uses one page header (display-face H1, description, actions) and one tab bar (equal-width tabs, 2px brand underline). User prompts are right-aligned bubbles in the conversation column.

Where Iced differs from the browser the port adjusts rather than drops:

| Browser feature | Port |
|---|---|
| Letter-spacing on UPPERCASE captions | Set in the mono face, whose fixed advance spaces the caps evenly (Iced 0.14 does not pass letter-spacing to cosmic-text). |
| sRGB alpha blending (`color-mix`, translucent ink ladder) | Iced blends in linear light, where 5% white reads near 25%; the palette and `Palette::ink` resolve the ladder to opaque colours mixed in sRGB. |
| Backdrop blur, blend modes and masks on the artwork | The redesign keeps blur off; the artwork's blends are baked into the shipped images. |
| Markdown `**strong**` at weight 700 | Mona Sans ships Regular/Medium/SemiBold and cosmic-text's fallback takes another family's exact 700 face, so replies map strong spans to SemiBold (`ui.rs` `Reply` viewer). |
| Neutral surface steps (`--portal-raw-ink-*` fields, scrollbars, pick lists) | Iced derives its weak/strong surfaces by lightening the base in Oklch with the hue kept, which turns them saturated blue on the navy stage; `ui::theme_for` replaces the steps with the ink ladder. |
| Motion (tokens/motion.css: reveals at 180ms, scrims at 240ms, one quick-settle easing) | `motion.rs` animates overlay cards, the model picker, the layout menu and status-bar menus: the scrim fades in, the surface rises 6px and fades in, frames are requested only while a reveal runs, and closing is instant. Iced has no subtree opacity, so a surface fades in under a veil of its own colour. Navigation, selection and folds stay unanimated, as the redesign rules. Hover-return fades are not ported: iced buttons keep no transition state, so hover paints and clears at once. Reveals start still while the system preference loads. If the preference is unavailable, normal motion resumes for the next surface. Enabling reduced motion settles any open surface immediately and skips future reveals while enabled. |
| Pinned chats reorder by drag (dnd-kit sortable, keyboard sensor) | In the local profile, grab a pinned chat's pin icon and drop it on another pinned row. A brand line marks the slot and the chat lands above it. Order persists through `Library::move_pinned` (app-created chats go through the gateway's `catalog.session.move_pin`, so every viewer sees it). A strip under the last pinned row takes drops to the end; releasing anywhere else cancels. No keyboard reorder, since Iced has no sortable primitive. |
| Rounded clip of the frame's children | Iced clips to rectangles, so the sidebar, stage and tool pane each carry the frame's 15px corners on their outer side. |

## Published routes

| Upstream route | Rust status | Working behavior and outstanding scope |
| --- | --- | --- |
| `/` and conversation IDs | Done | Create, select, rename, pin, archive and resume chats; drafts; streamed Markdown; approvals; cancel; @file/@folder/@diff/@git/@url references; attachments; prompt queue; group chats; subagents (`delegate_task`); "Open in new window"; cross-window sync of the chat list (tested). |
| `/settings` | Done | Accounts (Nous Portal OAuth, OpenAI Codex, xAI, MiniMax, Qwen device sign-ins, Anthropic/Claude Code), API keys, custom endpoints, model catalog and picker, reasoning/fast presets, appearance, shortcuts, voice, status bar, gateways (local, remote with native OAuth, SSH). Device codes verified live. Saved gateways are a registry (`desktop/src/gateway_registry.rs`): one Local row and any number of Remote, Hermes Cloud and SSH rows, each with a stable id and a unique label and addressed by id rather than by position. A row is validated before it reaches the list (an unreachable URL or a port outside 1–65535 is refused with the reason); Remote and Cloud rows dedupe on the scheme-and-authority-lowercased URL and SSH rows on `user@host:port`, so `box`, `box:22` and `Box` are one machine; an edit that would land on another row is refused rather than replacing it; a row is renamed in place; removing a row retires the sealed session token it owned, and falls back to this computer when it was the one in use; retyping only a row's path moves its token, and retyping its host discards it. Every live selection is a row, so switching tabs, adopting a saved row or falling back after a removal can never leave the selection off the list, and a save merges the rows another window added since this one loaded the file instead of dropping them. Tested (migration from the version-one `saved` array, duplicate keys, validation, rename, removal and token binding). [Decision 0004](docs/decisions/0004-saved-gateway-catalog.md). |
| Nous free tier (guest inference, the rail's Sign in square, `free_tier.*` RPCs) | Done | `mercury_engine::free_tier` ports `anon_auth`, `welcome_trial` and `anon_challenge`: the first launch reserves the trial, the boot claims it when no Nous account or other provider is set (`POST /api/anonymous/create`, stamped and marked so it is never claimed twice), and Portal credentials fall back to it last, exchanging the `anon_` credential on the welcome host only and pinning `nous/welcome` there. The account service's refusals map to the Python codes and copy; a failed claim keeps its cooldown unless the user retries. The gateway serves `free_tier.status`, `provision`, `ack_notice` and `challenge_result`; the rail shows the brand Sign in square, which opens Nous sign-in, and a completed sign-in forgets the guest. Adjusted: a `browser-v1` check opens in the user's browser (no hidden window to clear it in), an optional measuring-only check is not announced, connectors do not run on the free tier, the timed sign-in offers (`claim_nudge`) are not shown, and there is no setting to switch guests off. |
| `/session-import` | Done | Import from the Python agent's SQLite store and other sources into independent native copies. |
| `/capabilities` | Done | Skills catalog with enable/disable, MCP servers (HTTP, stdio, OAuth 2.1), plugin catalog (2,848 pinned entries, refreshed from Hermes Agent at launch and daily): install, enable, settings form, sign-in, update, remove. Installed plugins with recorded provenance update daily to the newest reviewed pin for their verified repository and subdirectory: the desktop at each launch and the profile gateway once a day fetch Hermes Agent's published catalog, which also adds newly published plugins and drops withdrawn ones (Settings › Advanced › Update plugins automatically, on by default), keeps a plugin you switched off switched off, and keeps the working copy when an update fails, and defers updates when the live catalog is unavailable; The desktop and gateway share one catalog refresh at a time per profile. Capabilities › Plugins shows the last check and a Check now button. Agent Plugins v1 packages verified live (Aave); Python plugins tested in the built-in Python (tools, async tools, `check_fn`, config, `pre_tool_call`/`transform_tool_result`/`post_tool_call` hooks, PyPI wheel install) and through the installed agent fallback. |
| Notifications tray (discovery/notification-tray.tsx) | Done | The rail's bell opens "Notifications & updates" beside it, with a dot for unseen news: Update available (starts the download from About) and Meet Mercury (reopens the introduction once seen). Opening the tray sees its news, New marks last until Mark all read, and a row's × clears it until it has news again; both are kept in the data folder (`desktop/src/tray.rs`). Adjustments: the hosted Portal's sign up, the browser's reload notice, the usage-stats question and the check-in have no native counterpart, so those rows are not listed. |
| Bot Screen (plugins/hermes-bots screen-hero.tsx, screen-pane.tsx; bots/desktop) | Done | Each bot gets its own headless Xfce desktop, served by Xvnc on a private socket in its folder with upstream's launcher. Its page (and the open bot in the roster) carries the Screen card: status, a thumbnail every four seconds, Start / Open live / Install. The live pane shows the desktop as it changes, with Take over, Hand back and Hand back (force) on a cross-process lease; input reaches the screen only while you hold it, the thumbnail is never taken while a person does, and leaving hands control back (`engine/src/bot_desktop`, `desktop/src/bot_screen.rs`, gateway `display.*`). Adjustments: like upstream it runs on Linux hosts and says so elsewhere; the viewer reads the socket directly instead of `display.observe`'s ticket; a screen inside a Docker/SSH sandbox and the in-app sudo install are not run, and Install shows the package command to run on the host; the optional `computer-use` plugin (`plugins/computer-use`, off by default behind the gateway's `computer-use` feature) contributes its own `computer_use` tool through `engine/src/plugin_tools.rs`: it drives the profile's screen while the agent holds the lease, core refuses input whose handshake outlives a takeover and retires an unused session only under its original profile and lease epoch (`bot_desktop.idle_stop_minutes`), and a user-controlled device stays connected. |
| `/artifacts` | Done | Gallery, search, filters, previews including live HTML in the OS webview, origin navigation. In the portal shell, Library is the redesign page (`desktop/src/artifacts/portal.rs`): the page panel lists All / Images / Files / Links with counts and "// N items · Updated" under its title; All shows four images and six files and links with View all; Images is a thumbnail grid and Files / Links a tag · name · path or URL · chat table, each paged (24 / 100) with its own search; an image opens on the stage (zoom steps and Fit, chat / created / path, Copy path, Download to a chosen file, Open chat, a filmstrip; ← → and Escape) and full-window. Adjustments: a link is named from its address (upstream asks the page for its title), and a web image shows as unavailable, since the page reads no network; thumbnails decode only the local files on screen. |
| `/messaging` | Partial | The [bundled gateway](crates/gateway/src/bundled.rs) registers Discord, Telegram, Slack and both WhatsApp transports (linked device and Business Cloud API). Setup fields alone do not establish transport support. See [messaging scope](#messaging-scope). |
| `/webhooks` | Done | Create, enable, delete; HMAC-SHA256 verified deliveries (`/webhooks/{name}`) run the agent into a "Webhook · name" chat (tested). |
| `/cron` | Done | Routines page with 16 templates (searched by every word of title, description or category, grouped Daily / Weekly / Email / General as the redesign orders them), scripts, script-only jobs, change monitors, scheduler, run history, approvals; sidebar "Cron jobs" section with countdowns and run peek; each routine has a chat that shows its run live while it streams. |
| `/profiles` | Done | Create, rename, delete, SOUL editing, export/import (tar.gz). |
| `/agents` | Done | Live subagent tree (`subagent.progress`), open a child's transcript. |
| `/command-center` | Done | Command Center screen and actions. |
| `/starmap` | Done | Canvas graph of enabled skills, related links, clusters and memory cards. |
| Contributed routes | Partial | Plugins add tools, skills and MCP servers. A plugin's desktop page runs in a sandboxed web view with React and the page part of the SDK (tested; checked in WKWebView). Docked panes, themes, palette and composer contributions are not loaded. |

## Workflows within and outside those routes

| Published behavior | Native scope |
| --- | --- |
| HUD mode (⌘⇧H) | Own frameless always-on-top window with native frost (NSVisualEffectView / Windows 11 acrylic), idle fade, click-through while faded, hover or a reply brings it back; composer, + menu, model picker and reasoning menu work inside it. Verified live on macOS with real AppKit click and key events. Linux keeps a solid band. |
| Quick entry, pet, wake pill | ⌘⇧Space quick-entry window, desktop pet (petdex gallery and AI pet generation via Nous Portal), wake indicator. Verified live. |
| Voice | The [wake phrase](crates/desktop/src/voice.rs) defaults to “Hey Mercury” and preserves custom phrases. macOS uses on-device dictation. Windows and Linux use [local Whisper inference](crates/native-speech/src/lib.rs). Test microphone capture and recognition on each target machine. |
| Cloud | Hermes Cloud agent discovery through the Portal (verified live: listing works). Connecting to a cloud agent needs one that is reachable. |
| Connections | Local gateway, remote gateway (token or native OAuth), SSH (remote `hermes serve` + port forward). Several gateways of each kind can be saved at once and switched by id, and a saved SSH row connects straight from the list. SSH is tested against a real OpenSSH server on the same machine (keys, token upload, start, forward, cleanup); a remote Hermes has not been driven. |
| Terminal, files, Git | PTY tabs, project file tree and previews, repository status and diffs. |
| Packaging | [Version tags](.github/workflows/build.yml) publish the macOS, Windows and Linux packages after successful builds. [Scheduled prereleases](.github/workflows/daily-prerelease.yml) use successful main builds. Signing and notarization depend on available credentials. Settings › About checks for updates and downloads them for manual installation. |

## Messaging scope

[Issue #321](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/321) tracks the [upstream catalog transition](https://github.com/NousResearch/hermes-agent/tree/56b897886c4709c56b915c6e8b3bf90654052fca/plugin-catalog). Compare Feishu/Lark, Weixin and QQ Bot against their installed packages. Check package discovery, setup, account binding and delivery separately. None has a bundled Mercury transport at this revision. The [profile importer](crates/library/src/import/preview.rs) explicitly skips unsupported Labs integrations for DingTalk, WeCom (including Callback) and Yuanbao.

## Gateway contract inventory

The [pinned Hermes v1.1.2 OpenRPC contract](https://github.com/NousResearch/hermes-agent/blob/d8778557d325ba4ad5c7da02ec9717c7e7b72e66/apps/shared/src/gateway-contract.openrpc.json) is compared with the default gateway including Reliquary, before role and scope filtering. The table groups regular names by namespace. The canonical-only lists follow it so every stock name appears once. [Comparison method and runtime filters](API_PARITY_REPORT.md#advertised-methods)

<!-- gateway-inventory:begin -->
The stock contract lists **277** regular and **67** canonical methods. **28** appear in both lists, giving **316** unique names. Mercury declares **269** static methods in the default build. **187** match names in the pinned contract and **82** fall outside its two lists.

| Regular namespace | In Mercury's static tables | Absent |
| --- | --- | --- |
| agents | `agents.list` | — |
| approval | `approval.pending`, `approval.received`, `approval.respond` | `approval.save_rule` |
| billing | — | `billing.auto_reload`, `billing.charge`, `billing.charge_status`, `billing.keep_going_on_credits`, `billing.state`, `billing.step_up` |
| bot_delivery | `bot_delivery.list` | — |
| bot_relay | `bot_relay.deliver`, `bot_relay.outbox.drain`, `bot_relay.reply`, `bot_relay.roster.sync` | — |
| browser | — | `browser.manage` |
| clarify | — | `clarify.lock` |
| cli | — | `cli.exec` |
| client | `client.capabilities` | `client.activity` |
| clipboard | — | `clipboard.paste` |
| command | `command.dispatch`, `command.resolve` | — |
| commands | `commands.catalog` | — |
| complete | `complete.path`, `complete.slash` | — |
| config | `config.get`, `config.set`, `config.show` | — |
| connection | — | `connection.respond` |
| connectors | `connectors.catalog`, `connectors.list`, `connectors.policy.get`, `connectors.policy.set`, `connectors.tools` | `connectors.accounts`, `connectors.accounts.remove`, `connectors.accounts.rename`, `connectors.connect`, `connectors.operation.status`, `connectors.operation.wake` |
| cron | `cron.manage` | — |
| delegation | `delegation.pause`, `delegation.status` | — |
| diagnostics | — | `diagnostics.share_nous` |
| display | `display.install`, `display.lease.acquire`, `display.lease.release`, `display.start`, `display.status`, `display.stop`, `display.thumbnail` | `display.observe`, `display.switchSandboxImage` |
| file | `file.attach` | — |
| free_tier | `free_tier.ack_notice`, `free_tier.challenge_result`, `free_tier.provision`, `free_tier.status` | `free_tier.claim_nudge` |
| gateway | `gateway.capabilities` | — |
| groups | `groups.capabilities`, `groups.create`, `groups.list`, `groups.list_all` | `groups.approve`, `groups.attachment.download`, `groups.attachment.upload`, `groups.context`, `groups.continue`, `groups.demote`, `groups.disband`, `groups.discard`, `groups.log`, `groups.members.update`, `groups.peer.invite`, `groups.peer.reachable`, `groups.peer.register`, `groups.peer.revoke`, `groups.peer.seat`, `groups.promote`, `groups.rename`, `groups.replica_state`, `groups.replicate`, `groups.retry`, `groups.send`, `groups.state`, `groups.stop` |
| handoff | — | `handoff.fail`, `handoff.request`, `handoff.state` |
| i18n | `i18n.catalog`, `i18n.languages` | — |
| image | `image.attach`, `image.attach_bytes`, `image.detach` | `image.generate`, `image.render` |
| input | — | `input.detect_drop` |
| insights | `insights.get` | — |
| learning | — | `learning.delete`, `learning.detail`, `learning.edit`, `learning.frames` |
| llm | `llm.oneshot` | — |
| machine | `machine.facts` | — |
| mcp | `mcp.catalog`, `mcp.servers.add`, `mcp.servers.list`, `mcp.servers.oauth.callback`, `mcp.servers.oauth.cancel`, `mcp.servers.oauth.poll`, `mcp.servers.oauth.start`, `mcp.servers.remove`, `mcp.servers.set_api_key`, `mcp.servers.status`, `mcp.servers.test` | — |
| media | `media.attach`, `media.attach_bytes` | — |
| message | — | `message.react` |
| model | `model.disconnect`, `model.options`, `model.save_key` | — |
| onboarding | `onboarding.state` | `onboarding.set_run`, `onboarding.skip`, `onboarding.start` |
| paste | — | `paste.collapse` |
| pdf | `pdf.attach` | — |
| pet | — | `pet.cancel`, `pet.cells`, `pet.disable`, `pet.export`, `pet.gallery`, `pet.generate`, `pet.generate.status`, `pet.hatch`, `pet.info`, `pet.info.meta`, `pet.remove`, `pet.rename`, `pet.scale`, `pet.select`, `pet.thumb` |
| ping | `ping` | — |
| plugins | `plugins.catalog.lookup`, `plugins.list`, `plugins.manage` | — |
| preview | — | `preview.restart` |
| process | `process.kill`, `process.list`, `process.stop` | — |
| profiles | `profiles.configure`, `profiles.create`, `profiles.describe`, `profiles.get_asset`, `profiles.list`, `profiles.set_asset` | — |
| project | `project.facts` | — |
| projects | `projects.add_folder`, `projects.archive`, `projects.create`, `projects.delete`, `projects.discover_repos`, `projects.for_cwd`, `projects.get`, `projects.list`, `projects.project_sessions`, `projects.record_repos`, `projects.remove_folder`, `projects.set_active`, `projects.set_primary`, `projects.tree`, `projects.update` | `projects.set_agents` |
| prompt | `prompt.background`, `prompt.btw`, `prompt.submit` | — |
| provider | — | `provider.auth.refresh`, `provider.auth.status` |
| reload | `reload.env`, `reload.mcp` | — |
| request | `request.answer` | — |
| rollback | `rollback.diff`, `rollback.list`, `rollback.restore` | — |
| session | `session.activate`, `session.active_list`, `session.archive`, `session.branch`, `session.branch_stored`, `session.branch_whole`, `session.close`, `session.compress`, `session.context_breakdown`, `session.control`, `session.control.read`, `session.create`, `session.cwd.set`, `session.delete`, `session.events.since`, `session.events.stats`, `session.history`, `session.interrupt`, `session.list`, `session.most_recent`, `session.redirect`, `session.resume`, `session.save`, `session.set_hidden`, `session.status`, `session.steer`, `session.title`, `session.undo`, `session.usage`, `session.workspace.move` | `session.foreign.import`, `session.foreign.list`, `session.foreign.preview` |
| setup | `setup.runtime_check`, `setup.status` | — |
| shared_metrics | — | `shared_metrics.desktop_connections`, `shared_metrics.desktop_daily`, `shared_metrics.desktop_dislike`, `shared_metrics.desktop_feature_use`, `shared_metrics.desktop_friction`, `shared_metrics.desktop_long_frames`, `shared_metrics.desktop_onboarding`, `shared_metrics.set`, `shared_metrics.slash_command`, `shared_metrics.startup_latency`, `shared_metrics.status`, `shared_metrics.update_run` |
| shell | `shell.exec` | — |
| skills | `skills.reload` | `skills.manage` |
| slash | `slash.exec` | — |
| spawn_tree | `spawn_tree.list`, `spawn_tree.load`, `spawn_tree.save` | — |
| subagent | `subagent.interrupt`, `subagent.list`, `subagent.roster`, `subagent.steer`, `subagent.tail` | — |
| subscription | — | `subscription.change`, `subscription.preview`, `subscription.resume`, `subscription.state`, `subscription.upgrade` |
| system | `system.battery` | — |
| terminal | `terminal.resize` | — |
| tools | `tools.configure`, `tools.list`, `tools.show` | — |
| toolsets | `toolsets.list` | — |
| usage | `usage.bars` | — |
| vault | — | `vault.add`, `vault.list`, `vault.lock`, `vault.preview.fill`, `vault.remove`, `vault.source.set`, `vault.sources`, `vault.unlock`, `vault.update` |
| verification | `verification.status` | — |
| voice | — | `voice.record`, `voice.toggle`, `voice.tts` |
| wake | — | `wake.feed`, `wake.pause`, `wake.resume`, `wake.start`, `wake.status`, `wake.stop` |

**Canonical-only names present (29).** `bot_relay.cancel`, `bot_relay.settle`, `clarify.respond`, `client.hello`, `cron.cancel`, `cron.recover`, `cron.status`, `cron.submit`, `inbox.list`, `inbox.read`, `prompt.cancel`, `prompt.receipt`, `prompt.replace_queued`, `prompt.resolve_unknown`, `prompt.resume_queue`, `prompt.steer_queued`, `rollback.session_diff`, `runtime.describe`, `session.account_usage`, `session.detach`, `session.export`, `session.info`, `session.mutate`, `session.prune`, `session.stats`, `session.transcript`, `worker.adopt`, `worker.persist`, `worker.register`.

**Canonical-only names absent (10).** `a2a.forward`, `command.observe`, `kanban.run`, `prompt.history.add`, `prompt.history.list`, `prompt.recheck_detached_hold`, `rollback.file_history`, `rollback.file_restore`, `session.automation`, `session.worktrees`.

**Mercury static names outside both stock lists (82).** `bots.create`, `bots.delete`, `bots.list`, `bots.open`, `bots.update`, `catalog.archive_inactive`, `catalog.bot.delete`, `catalog.session.delete`, `catalog.session.move`, `catalog.session.move_pin`, `catalog.session.set`, `command.complete`, `cron.chat`, `cron.trigger`, `delegation.cancel`, `delegation.list`, `gateway.ping`, `groups.delete`, `groups.get`, `groups.open`, `groups.update`, `memory.notes`, `memory.provider.set`, `memory.providers`, `messaging.bind_conversation`, `messaging.bind_provisioned_destination`, `messaging.profile.enable`, `messaging.profile.enrollment_begin`, `messaging.profile.enrollment_complete`, `messaging.profile.pair`, `messaging.profile.pending_pairings`, `messaging.profile.policy`, `messaging.profile.settings`, `messaging.profile.unpair`, `messaging.resolve_delivery`, `messaging.restore_route`, `messaging.send`, `messaging.status`, `messaging.wake_target`, `peer.cancel`, `peer.result`, `peer.submit`, `plugins.memory.archive_search`, `plugins.memory.source_read`, `plugins.memory.sync`, `prompt.resume_parked`, `provider.get`, `provider.set`, `provider.usage`, `room.handoff`, `rpc.discover`, `session.context.refresh`, `session.handoff`, `session.rewind.preview`, `session.route`, `session.search`, `session.search.rebuild`, `skill.curator.configure`, `skill.curator.consolidate`, `skill.curator.pause`, `skill.curator.pin`, `skill.curator.restore`, `skill.curator.resume`, `skill.curator.status`, `skill.learning.graph`, `skill.protect`, `skill.review.approve`, `skill.review.get`, `skill.review.list`, `skill.review.reject`, `skill.rollback`, `teams.apply`, `teams.audit`, `teams.initialize`, `teams.pending`, `teams.policy`, `teams.status`, `telegram.connect`, `telegram.disconnect`, `telegram.resolve_delivery`, `telegram.send`, `telegram.status`.
<!-- gateway-inventory:end -->

### Teams scopes and Group Chats

| Workflow | Mercury action and scope | Status |
| --- | --- | --- |
| General and project session listing, replay, transcripts and turns | Session view and use in the catalog-derived General or project scope | Present |
| Bot roster and canonical Bot Chat | Session view in the stable Bot scope. Creating the first chat also needs Create Session | Present in `bots.list`, `bots.open`, and the session methods |
| Group listing, canonical transcript and posting | Session view and use in the durable Group scope. Creating the first chat also needs Create Session | Present in `groups.list`, `groups.get`, `groups.open`, and the session methods |
| Create a group | `mercury.create_group` in General and view access to each selected bot | Present in `groups.create` |
| Edit group name and membership | `mercury.edit_group` in the group and view access to each selected bot | Present in `groups.update` |
| Delete a group | `mercury.delete_group` in the group. The host archives the existing transcript | Present in `groups.delete` |
| Stock group peer invitations, replication, retries, and room controls | Future ports need independently verified peer and destination scopes | Later parity |
| Desktop clipboard, composition, and presentation | Client-local effects | Client-local |
| Agent delegation and worker authority | Agent-authority operations | Outside Teams parity |

The operation catalog maps aliases and nested payloads to grants. The Mercury group workflows use the gateway's registered bots and existing durable group IDs. Stock group schemas for peer invitations and replication require additional implementation. [Mercury action catalog](crates/gateway/src/teams/actions.rs) · [Teams scope checks](crates/gateway/src/teams.rs) · [Roster operations](crates/gateway/src/roster_sessions.rs)

The [command dispatcher](crates/gateway/src/slash_commands.rs) combines [native built-ins](crates/gateway/src/native_commands.rs) and plugin commands. Use `commands.catalog` and `command.resolve` on the intended connection to check availability before calling `slash.exec`.
