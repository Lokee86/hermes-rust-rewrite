# Mercury

[简体中文入门](docs/first-chat.zh-CN.md) · [繁體中文入門](docs/first-chat.zh-TW.md) · [Choose your language](docs/first-chat.md#choose-your-language)

**Mercury is a native Rust desktop app and agent engine for Hermes. No Electron and no separate Python backend to install.**

[Download Mercury](#downloads) · [Switching from Hermes?](docs/migrate-to-mercury.md) · [Start your first chat](docs/first-chat.md)

## Why Mercury?

- **Find the conversation behind a decision.** With Reliquary built in, ask why you dropped an approach three weeks ago and trace the answer back to the original exchange. Project and personal memory are stored separately, with no memory server to run.
- **Close the window without stopping the work.** The local profile's gateway keeps chats running in the background, so you can reopen Mercury and pick up where you left off.
- **See what `/learn` changed before you approve it.** Teach Mercury how you write release notes, review the proposed skill changes file by file, and approve the exact revision you saw.
- **Talk instead of typing.** Dictate or start a voice conversation. On Windows and Linux, the built-in recognizer runs locally and can listen for a wake phrase you choose.
- **Pick up a running terminal.** Mercury embeds [Herdr](https://herdr.dev/tui/), so you can close the desktop window and reconnect to the same shell when you reopen it.

<a name="mercury-vs-stock-hermes-desktop"></a>

## Benchmarks

| Metric | Stock Hermes | Mercury | Difference |
| --- | ---: | ---: | --- |
| Windows x64 download | 2.61 GB | **114 MB** | **96% smaller** |
| Windows x64 app files, unpacked | 6.50 GB | **275 MB** | **96% smaller** |
| Windows idle memory, including backend | 753 MiB | **172 MiB** | **77% less** |
| Windows idle processes, including backend | 8 | **2** | **75% fewer** |
| Windows time to first visible window | **0.54 s** | 1.30 s | Stock opens first |
| macOS Apple Silicon ZIP download | 931 MB | **99 MB** | **89% smaller** |
| macOS idle CPU, including backend | 4.5% | **1.2%** | **73% lower** |

Compared [Hermes Desktop 1.0.0](https://hermes-assets.nousresearch.com/releases/tag/rc.3-v1.0.0/HermesBundled-1.0.0-win-x64.msixbundle) with [Mercury build 1050](https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/tag/v0.2.0-main.1050). The [macOS idle CPU figures](benchmarks/results) are from the Mercury v0.1.0 run.

![Mercury drafts a meeting-notes skill with /learn, you review and approve it on the Skills page, then it follows it in a fresh chat](assets/docs/mercury-learn-demo.gif)

## Downloads

[Download the latest stable release](https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/latest) for Windows (x64), macOS (Apple Silicon), or Linux (x86_64).

| Platform | Installer or disk image | Archive |
| --- | --- | --- |
| Windows (x64) | `Mercury-windows-AMD64-setup.exe` | `Mercury-windows-AMD64.zip` |
| macOS (Apple Silicon) | `Mercury-macOS.dmg` | `Mercury-macOS.zip` |
| Linux (x86_64) | `Mercury-linux-amd64.deb` | `Mercury-linux-x86_64.tar.gz` |

On Debian or Ubuntu x86_64, choose the smaller `.deb` for a system install with dependencies managed by APT. Choose the tar archive for a per-user installation or an existing archive installer. [Linux download and update options](docs/configuration-reference.md#choose-a-linux-download)

On macOS, use the DMG to install `Mercury.app` alongside `Hermes.app`. The legacy ZIP uses the old app name. [Upgrade and recovery guide](docs/local-runtime.md#upgrade-an-existing-installation)

## Docs

- **Getting started:** [First chat](docs/first-chat.md) · [Move from Hermes](docs/migrate-to-mercury.md) · [Local voice](docs/native-voice.md)
- **Compatibility:** [Feature parity](FEATURE_PARITY.md), [Current limits](docs/limits.md), [Public interface inventory and proposed policy](docs/public-compatibility.md)
- **Setup and operation:** [Local runtime and recovery](docs/local-runtime.md) · [Gateway reference](crates/gateway/README.md) · [Full documentation](docs/INDEX.md)

<a name="about-the-downloads"></a>
<a name="whats-in-it"></a>
<a name="team-gateways"></a>
<a name="moving-a-chat-between-projects"></a>
<a name="reliquary-memory-context-retrieval"></a>
<a name="layout"></a>
<a name="credentials"></a>
<a name="not-done-yet"></a>

[Package requirements](docs/configuration-reference.md#about-the-downloads) · [Reliquary](docs/configuration-reference.md#reliquary-memory-context-retrieval) · [Team gateways](docs/configuration-reference.md#team-gateways)

<a name="cliproxyapi"></a>
<a name="command-code"></a>
<a name="zero-data-retention"></a>
<a name="provider-fallbacks"></a>
<a name="using-a-devin-subscription"></a>
<a name="live-quota-and-messaging"></a>

[CLIProxyAPI](docs/configuration-reference.md#cliproxyapi) · [Command Code](docs/configuration-reference.md#command-code) · [Provider fallbacks](docs/configuration-reference.md#provider-fallbacks)

<a name="python-plugins"></a>
<a name="catalog-plugin-provenance"></a>

[Python plugins and catalog policy](docs/configuration-reference.md#python-plugins)

## Terminal chat

Run `mercury-cli` or `mercury-cli chat` in a terminal to open the full-screen Rust interface. Type `/` to find commands from the current profile, including plugin commands. Chat, approvals and plugins use the same native gateway as Desktop. See the [terminal guide](crates/terminal/README.md) for installation, keyboard shortcuts and scripting. Use `mercury-cli setup` to select a provider and create the optional `mercury` shortcut when the name is free.

## Build from source

Follow the [platform build instructions](docs/configuration-reference.md#build-from-source), then see the [contributor guide](CONTRIBUTING.md) for focused tests and standards checks.

This is an independent community project, not an official Nous Research release. [Hermes Agent](https://github.com/NousResearch/hermes-agent) · [Upstream PR](https://github.com/NousResearch/hermes-agent/pull/159125)

## How close is Mercury to Hermes parity?

Mercury covers everyday Hermes Desktop workflows, but it isn’t a 1:1 replacement for every integration or gateway client.

- **Core desktop workflows:** Streaming chats, attachments, tool approvals, subagents, skills and MCP, scheduled routines, and webhooks.
- **History:** Import individual Hermes chats into independent copies. The desktop importer doesn’t bring over attachments, profile settings, or sign-ins. [Switching guide](docs/migrate-to-mercury.md)
- **Messaging:** Discord, Telegram, Slack, and WhatsApp are bundled. Feishu/Lark, Weixin, and QQ Bot have catalog entries but no bundled Mercury transport. [Messaging scope](FEATURE_PARITY.md#messaging-scope)
- **Plugins:** Mercury runs Hermes Agent Plugins v1 packages natively and compatible Python plugins in a bundled host. Supported Python extensions include tools, slash commands, hooks, memory providers, and standalone desktop pages. Private Hermes imports may fail, and docked panes, themes, command palette entries, and composer extensions aren’t supported. [Plugin compatibility](docs/configuration-reference.md#python-plugins)
- **Gateway:** Mercury has its own native gateway. Clients built for the stock Hermes gateway should check the methods they use rather than assume they all match. [Gateway method comparison](FEATURE_PARITY.md#gateway-contract-inventory)

See the [full feature matrix](FEATURE_PARITY.md) for the workflow-by-workflow comparison.

## License

MIT; see [LICENSE](LICENSE). The app is derived from Hermes Agent by Nous Research, also MIT. Its notice is in [LICENSE-UPSTREAM-AGENT](LICENSE-UPSTREAM-AGENT). Official binaries embed MPL-2.0 Reliquary; see [RELIQUARY-NOTICE](RELIQUARY-NOTICE) for the pinned source and license. The Hermes name, wordmark and icon belong to Nous Research.
