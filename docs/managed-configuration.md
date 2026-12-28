# Managed configuration

[Mercury documentation](INDEX.md)

## Purpose

Route a deployment that pins profile settings: which layer wins, how a client reports an
effective setting and its source, why a write is refused, and how the optional management plugin
installs remote configuration without taking the operator's own settings away.

## Overview

The profile registry owns local configuration precedence. For one profile home it resolves this
order, highest first:

| Tier | Document | Source label in reports | Written by |
| --- | --- | --- | --- |
| 1 | `managed/config.json` | `managed/config.json` | an administrator or the deployment |
| 2 | `managed/remote.json` | `remote configuration from <origin>` | the optional management plugin |
| 3 | `agent-settings.json` | `profile` | the profile's own clients |
| 4 | typed defaults | `default` | the engine |

A pin names one setting leaf with a dotted key, for example `approval_mode` or
`delegation.roles.reviewer.max_concurrent`. A value that is an object or an array is pinned as a
whole. Pinning a leaf leaves its siblings under the operator's control: a pin on
`delegation.roles.reviewer.max_concurrent` does not freeze `delegation.roles.reviewer.max_depth`.

A layer is used only when its document parses and each pin names a settable profile setting
whose value the typed settings accept. A missing document means no pin. A damaged document, an
unknown setting, an invalid value or a pin on the profile's own bookkeeping
(`settings_version`, `memory_provider_revision`) is reported by document and key name and then
ignored, so a broken policy never stops a profile from opening. Warnings omit pin values. The settings report lists each effective value and its source.

## Managed layers

`managed/config.json` holds the pins an administrator sets for one profile:

```json
{
  "pins": {
    "approval_mode": "manual",
    "redact_secrets": true
  }
}
```

A standard user cannot override a managed restriction. Every write surface of the profile
settings refuses a setting a pin decides and names the source:

```text
Cannot set 'approval_mode': it is managed by managed/config.json and cannot be changed.
```

Writing a container of a pin is refused too: with `delegation.roles.reviewer.max_depth` pinned,
a write to `delegation` is refused. An edit to an unpinned setting while a pin is active stores
only the unpinned values in `agent-settings.json`, so the operator's own value stays underneath
the pin and applies again once the pin is removed.

Enforcement is the application's refusal plus the layer's precedence. A deployment that needs a
hard boundary places the managed document where the standard user cannot write it, the same
filesystem-permission model upstream managed scope uses.

A [profile distribution](../crates/library/README.md#install-a-profile-distribution) cannot install
or replace `agent-settings.json` or anything under `managed/` at the profile root. These paths
appear in the distribution report's exclusions. Forcing an update of `config.yaml` leaves all
three settings layers intact.

## Remote configuration (optional management plugin)

Fleet distribution feeds and service-specific remote configuration live in the optional
`mercury-management-plugin` crate (`crates/plugins/management`), an optional `management` feature
of the gateway executable. Build with `--features management` to use the feed commands.
The registry enforces installed layers even in builds without the feed commands.

A feed document is JSON with one version, service pins, per-profile overrides and a distribution
list:

```json
{
  "version": 1,
  "services": {
    "research-team": { "pins": { "approval_mode": "manual", "redact_secrets": true } }
  },
  "profiles": {
    "alpha": { "service": "research-team", "pins": { "approval_mode": "off" } }
  },
  "distributions": [
    { "name": "research", "source": "github.com/example/research", "version": "1.2.0" }
  ]
}
```

For one profile the plugin installs the pins of the service it names, with the profile's own
pins on top. `refresh` writes them to `managed/remote.json` with the feed location recorded as
the origin:

```sh
mercury-gateway management feed <source>
mercury-gateway management refresh <source> [--data-dir PATH] [--profile NAME]
mercury-gateway management disable [--data-dir PATH] [--profile NAME]
mercury-gateway management enable [--data-dir PATH] [--profile NAME]
mercury-gateway management install <source> <name> [--data-dir PATH]
```

`<source>` is a local feed document or an https URL; a plaintext URL is accepted only on the
loopback interface. The client refuses redirects. For a URL, the installed document and
reports keep only the origin (scheme, host and port). `disable` marks the installed layer
disabled instead of deleting it, and
`enable` applies it again. Neither touches `agent-settings.json`, so disabling the plugin
preserves the operator's overrides exactly as the registry resolved them before the layer was
installed. `install` requires exactly one entry with the requested distribution name.
If several entries match, the command stops before opening the store. Remove duplicate
entries or give each version a distinct name. Other names remain installable.

Fleet feeds are UTF-8 JSON documents up to 16 MiB. The limit applies to local files and
response bodies, including downloads with no declared length. Mercury rejects HTTP 206
responses and responses carrying `Content-Range`, even when the fragment parses as a
valid feed. Serve the complete document in one response. A failed refresh leaves the
installed layer in place. Service names, profile names and pin keys must be unique within
each map; duplicate entries, including equivalent JSON-escaped keys, are rejected before
replacing the layer. A profile may still override its service's pin in its own map. For a JSON
parse error, the command reports a line and column without printing the offending key or value.

## Reporting the effective setting and its source

```sh
mercury-gateway profile settings alpha --key approval_mode
mercury-gateway profile settings alpha --json
```

The text form prints one line per setting as `key = value (source)`; `--json` prints the same
entries with the registry's redacted layer problems. Without `--key` every effective setting is
listed. Both forms omit `settings_version` and `memory_provider_revision`, and neither carries
a pinned value the layers refused.

## Related docs

- [Gateway reference](../crates/gateway/README.md#managed-configuration) for the command-line surfaces
- [Library reference](../crates/library/README.md) for the profile registry
- [Configuration reference](configuration-reference.md) for provider and plugin settings
- [Verification map](verification.md) for the protecting fixtures

## Notes

- The typed settings document is `agent-settings.json`; the registry reads the raw file to tell
  an operator-saved value (`profile`) from one it has never stored (`default`).
- `cargo test --locked -p mercury-management-plugin` exercises the plugin's feeds, fetch and
  remote layer; `cargo test --locked -p mercury-engine --lib settings::managed` exercises the
  precedence rules; `cargo test --locked -p mercury-gateway-core --lib owner::cli` exercises the
  reporting command.
- Remote configuration covers profile settings only. Environment pinning, credential stores and
  a desktop surface for these documents are not part of it.
