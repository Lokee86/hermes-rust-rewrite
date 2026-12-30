# Mercury documentation

- [Run your first chat](first-chat.md) to connect an account and find your way around the desktop.
- [Switch from Hermes Agent](migrate-to-mercury.md) to copy a chat and try Mercury alongside Hermes.
- [简体中文入门](first-chat.zh-CN.md) · [繁體中文入門](first-chat.zh-TW.md)
- [Contribute a change](../CONTRIBUTING.md) to run a focused test and get a working checkout.
- [Find the code for a change](maintainer-map.md) by starting with the behavior you want to change.
- [Follow a chat through Mercury](architecture.md) to understand the desktop, gateway, engine, storage, and recovery.
- [Run and troubleshoot the app](local-runtime.md) for startup, configuration, profiles, logs, and backups.
- [Pin profile settings](managed-configuration.md) with a managed document, remote configuration or the optional management plugin.
- [Build, test, and ship](development.md) to see what CI checks and how to run the relevant parts.

- [Use local voice](native-voice.md) with local Rust transcription and a custom wake phrase.

- [Use web and media tools](web-and-media-tools.md) to search the web, read public pages, ask about images or PDFs, generate images and speak text.

- [Use Warlock](warlock.md) to index a project, trace a refactor, and review architecture policy.

- [Read the bundled plugin catalog](plugin-catalog.md) to see which plugins an offline profile offers and how the snapshot is reconciled.

## Roadmap and evidence

Start with the [release roadmap](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/1051) for current milestones and release criteria. The [contributor guide](../CONTRIBUTING.md#choose-work-from-the-roadmap) explains priorities and how to pick an issue. Check the [support matrix task](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/1054) for release evidence and the [verification map](verification.md) for tests already in the tree.

The [original workflow tracker](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/326) and [backend plan](../BACKEND_PARITY_PLAN.md) record the Hermes 1.0 baseline and migration checks.

- [Client feature coverage](../FEATURE_PARITY.md), [desktop comparisons](../crates/desktop/FEATURE_PARITY.md) and [versioned gateway inventory and client checks](../API_PARITY_REPORT.md#versioned-gateway-support-matrix) record different baselines. Check the comparison version before relying on a method count.
- [Messaging rollout](../BACKEND_PARITY_PLAN.md#messaging-implementation-order) covers bundled transports and proposed additions. [Package migration](../crates/library/README.md#review-messaging-connections) covers existing catalog and Labs connections separately.
- [CLIProxyAPI qualification](../crates/providers/cliproxyapi/PARITY_SPEC.md#open-plugin-acceptance) distinguishes local fixtures from live vendor and billing checks.
- [Upstream comparisons](../upstream/README.md) record source changes. [The catch-up tracker](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/407) links specific work remaining at the 56b897886c checkpoint.

## References

- [Configure Claude API and native model providers](configuration-reference.md#claude-api-and-native-model-providers).
- [Configuration and build reference](configuration-reference.md) for providers, plugins, packaging and source builds.
- [Gateway API and headless operations](../crates/gateway/README.md)
- [Messaging adapter contract](../crates/gateway/ADAPTER_CONTRACT.md)
- [Teams and gateway governance](teams-governance-spec-2026-12-02.md)
- [Python plugin host protocol](../crates/python-host/README.md)
- [Session storage and migration](../crates/library/README.md)
- [Pitlord operations](../tools/pitlord/README.md)

## Status and documentation

- [Current limits](limits.md)
- [Public interface inventory and proposed compatibility policy](public-compatibility.md)
- [Architecture decisions](decisions/INDEX.md)
- [Mercury naming and compatibility](mercury-rename-plan.md#implementation-checkpoint) and [historical gateway and terminal plan](../ONE-GATEWAY-HERDR-PLAN.md)
- [Documentation policy](documentation-policy.md) and [how to update documentation](documentation-procedure.md)
