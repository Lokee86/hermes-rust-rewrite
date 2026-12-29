# Current limits

[Mercury documentation](INDEX.md)

## Purpose

Route feature and recovery questions to the scope and evidence for the current implementation.

## Overview

Mercury ships an independent native desktop and gateway. [Feature parity](../FEATURE_PARITY.md) records the upstream version used for comparison and the verification level of its feature inventory. The [backend parity plan](../BACKEND_PARITY_PLAN.md) tracks proposed and remaining work.

## Boundaries that affect operators

- The native gateway documents its [supported methods and transport constraints](../crates/gateway/README.md#supported-operations). Treat an ambiguous interrupted admission as a reconciliation case. [Recovery guide](local-runtime.md#recover-a-chat-without-resending)
- [Review an upstream profile](../crates/library/README.md#import-a-reviewed-profile) before importing projects, history, attachments or skills. Mercury creates an independent copy. Check the preview for skipped items and unresolved workspace paths.
- [Messaging import](local-runtime.md#review-imported-messaging-settings) reports Feishu/Lark, Weixin and QQ Bot packages for review. Their connections stay inactive. Mercury leaves unsupported DingTalk, WeCom and Yuanbao Labs settings and credentials in the source profile.
- Python plugins run in a separate embedded host. The [extension contract](../crates/engine/assets/plugin-sdk-contract.json) lists supported registrations. The host reports incompatible private imports. A registered messaging platform does not start a native adapter. Desktop extensions can display a sandboxed page.
- Teams members need grants in the relevant scope. The gateway restricts shell access, tool effects and external delivery. See [Teams member profiles](../crates/gateway/README.md#teams-member-profiles).
- Stable installs receive stable releases only. Builds of main can also receive newer scheduled builds. Download and installation require user action. See [upgrading Mercury](local-runtime.md#upgrade-an-existing-installation).
- Command Code publishes no usage or credits API, so `provider.usage` is OpenCode-Go-only and reports it as unavailable for Command Code; billing is in Command Code Studio. Zero Data Retention is on by default and fail-closed: a model with no ZDR-capable upstream returns `422 cmd_zdr_no_providers` rather than silently routing through a retaining provider. See [the Command Code guide](../README.md#command-code).
- The Simplified and Traditional Chinese interface pack applies to Desktop and the gateway CLI and terminal. The browser workspace and third-party plugin pages are not translated by the picker and keep the language their page ships with.
- Desktop journey thresholds cover the measured [Windows x64 reference](development.md#windows-x64-desktop-reference) only. macOS, Linux and other renderers need their own measured series; do not compare them with the Windows bounds.

## Related docs

- [Documented gateway behavior](../crates/gateway/README.md)
- [Build and packaging](development.md)

## Notes

Consult the matching test or live acceptance evidence before applying a parity claim to a specific provider or platform.
