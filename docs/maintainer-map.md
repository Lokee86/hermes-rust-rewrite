# Find the code for your change

[Mercury documentation](INDEX.md)

## Purpose

Start with the behavior you want to change. Each row points to the code that owns it and a test or guide to verify it.

## Overview

Read [How a chat runs](architecture.md) for the relationship between the desktop, gateway, engine and catalog. Run the [starter test](../CONTRIBUTING.md#run-your-first-test) to verify your toolchain.

| Change | Start here | Verify |
| --- | --- | --- |
| Terminal commands and chat | [Terminal client](../crates/terminal/README.md), [screen](../crates/terminal/src/line_input/screen.rs), [plugin controls](../crates/terminal/src/plugins.rs) and [gateway client](../crates/terminal/src/client.rs) | [Terminal process tests](../crates/terminal/tests/terminal.rs) |
| Chat display or composer input | [Desktop entry point](../crates/desktop/src/main.rs), [chat view](../crates/desktop/src/chat_view.rs), and [desktop gateway client](../crates/desktop/src/remote.rs) | [Desktop interaction tests](../crates/desktop/src/interaction_tests.rs) and [build and run](../README.md#build-from-source) |
| Model replies, tool calls, or approvals | [Agent engine](../crates/engine/src/lib.rs), [inference](../crates/engine/src/inference.rs), [tools](../crates/engine/src/tools.rs) | [Turn tests](../crates/engine/tests/turn.rs) with a local model fixture |
| Web research, vision, image generation or speech tools | [Media tools](../crates/engine/src/media_tools/mod.rs), [routes](../crates/engine/src/media_tools/route.rs), [image plugin](../crates/plugins/image/src/lib.rs) and [guide](web-and-media-tools.md) | [Media turn tests](../crates/engine/tests/media_tools.rs) and [unit tests](../crates/engine/src/media_tools/tests.rs) |
| Imported messaging settings | [Preview and package checks](../crates/library/src/import/preview/messaging.rs) and [Desktop notices](../crates/desktop/src/platforms.rs) | [Migration guide](../crates/library/README.md#review-messaging-connections) and [profile import tests](../crates/library/src/import/apply/tests.rs) |
| Chat titles, saved history, projects, or profile data | [Session library](../crates/library/src/lib.rs) and [storage guide](../crates/library/README.md#storage-and-concurrency) | [Library tests](../crates/library/src/tests.rs) and the [title walkthrough](../CONTRIBUTING.md#run-your-first-test) |
| Authenticated gateway requests, admission, or reconnect | [Gateway core](../crates/gateway/src/lib.rs), [admission](../crates/gateway/src/authority.rs), and [gateway API](../crates/gateway/README.md#supported-operations) | [Gateway WebSocket tests](../crates/gateway/tests/websocket.rs) and [verification commands](../crates/gateway/README.md#verification) |
| Local gateway startup or diagnostics | [Profile launcher](../crates/gateway/src/owner/mod.rs) and [desktop recovery](local-runtime.md#diagnose-a-gateway-startup-failure) | [Owner process tests](../crates/gateway/tests/owner.rs) |
| Shared channel rules or one messaging service | [Shared messaging](../crates/gateway/src/messaging), the [adapter contract](../crates/gateway/ADAPTER_CONTRACT.md), [adapter crates](../crates/plugins), and [stock registration](../crates/gateway/src/bundled.rs) | [Core conformance](../crates/gateway/src/messaging/conformance.rs) and [Slack conformance fixtures](../crates/plugins/slack/tests/conformance) |
| Existing headless Telegram transport | [Gateway Telegram host](../crates/gateway/src/telegram_host.rs), [shared Telegram crate](../crates/telegram), and [headless setup](../crates/gateway/README.md#headless-telegram) | Tests beside the [transport worker](../crates/gateway/src/telegram_host/worker/tests.rs) |
| Embedded Python plugin startup, protocol, or registration | [Host protocol](../crates/python-host/README.md), [host executable](../crates/python-host/src/main.rs), and [plugin setup](../README.md#python-plugins) | [Host process tests](../crates/python-host/tests/plugin.rs) with the configured Python runtime |
| Reliquary enrollment or memory retrieval | [Gateway profile memory](../crates/gateway/src/profile_memory.rs), [Reliquary integration](../crates/plugins/reliquary), and [operator guide](../crates/gateway/README.md#profile-memory-provider) | [Reliquary checks](../crates/gateway/README.md#verification) |
| Native model providers | [Engine registry](../crates/engine/src/model_provider.rs), [Claude API](../crates/providers/claude-api/src/lib.rs), [assembly](../crates/gateway/src/bundled.rs) | [Loopback catalog, streaming, replay and cancellation](../crates/engine/src/provider/tests/model_plugin.rs) |
| CLIProxyAPI provider or launchers | [Provider plugin](../crates/providers/cliproxyapi/src/lib.rs), [launcher](../crates/providers/cliproxyapi-launcher/src/bin/gateway.rs), and [parity spec](../crates/providers/cliproxyapi/PARITY_SPEC.md) | [Plugin completion gates](../crates/providers/cliproxyapi/PARITY_SPEC.md#plugin-completion-gates) |
| Settings › About versions, a saved machine's version, or the app updater | [App updater](../crates/desktop/src/updates.rs) and [per-machine versions](../crates/desktop/src/machine_versions.rs) | [Version disclosure tests](../crates/desktop/src/machine_versions/tests.rs) |
| Build, install, or release behavior | [Build instructions](../README.md#build-from-source), [packaging scripts](../scripts), and [Build workflow](../.github/workflows/build.yml) | [Development and release](development.md) |

## Related docs

- [Implementation coverage and recovery tests](verification.md)
- [Architecture decisions](decisions/INDEX.md)
- [Documentation update procedure](documentation-procedure.md)

## Notes

For a new stock messaging adapter, keep the service-specific code in its own crate under `crates/plugins/`, fill out the shared conformance cases, and wire the descriptor into the bundler.
