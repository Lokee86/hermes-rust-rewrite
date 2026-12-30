# Embedded Python plugin host

[Mercury documentation](../../docs/INDEX.md)

## Purpose

Run one Python Hermes plugin in a dedicated process and expose its registered tools, hooks, commands, and memory provider to Mercury.

## Overview

The engine starts the packaged `mercury-python-host` executable. The host owns Python initialization, registration, and callback execution. The gateway controls the profile and authorizes the profile services offered to the plugin. See [the contributor-facing plugin setup](../../README.md#python-plugins) for registration and installation instructions.

## Run the host

| Command | Behavior |
| --- | --- |
| `mercury-python-host serve <plugin dir> [<packages dir>]` | Load the selected directory's `__init__.py` and call `register(ctx)`. The optional packages directory adds the plugin's installed dependencies. |
| `mercury-python-host install <packages dir> <requirement>...` | Install binary Python wheels into the plugin's packages directory with the embedded interpreter. |
| `mercury-python-host run <script>` | Run a script with the embedded interpreter. |
| `mercury-python-host --version` | Print the Python version and interpreter prefix for packaging diagnostics. |

The package supplies the matching CPython runtime. In a debug build the host can use the interpreter selected at build time. Readiness requires a valid `initialize` reply after plugin loading.

## Process protocol

- Stdin and stdout carry newline-delimited JSON-RPC 2.0. The host echoes request IDs on replies and sends plugin prints to stderr. A frame may use up to 2 MiB including its newline. The host ignores invalid JSON and unsupported envelopes. A response above the bound produces an RPC error.
- Send MCP `2025-06-18` in `initialize`. The host reports `2025-06-18` when the request omits `protocolVersion` and echoes the field when the request supplies it. Check the advertised capabilities before calling tools.
- `ping`, `tools/list`, and `tools/call` use the MCP envelope. The plugin protocol retains the `hermes/` namespace for metadata, plugin commands and hooks, memory operations, history, and unload. `initialize` advertises the registered hooks under `capabilities.experimental.hermes`. `tools/call` sets `isError: true` when a tool raises an exception, is cancelled or directly returns the compatibility helper `tool_error` result. Ordinary return values, including JSON objects containing an `"error"` key, pass through with `isError: false` to match MCP stdio tools.
- Notification `notifications/cancelled` uses `params.requestId` to cancel a queued or running tool call. The host can execute tool calls concurrently, while hooks, commands, and memory operations are dispatched in request order. The host's reader queue holds up to 64 pending requests and returns a busy error when full.
- When the gateway enables plugin services, the host calls back through `hermes/service`, preserving the parent request ID. The gateway decides which operations the plugin may run for the profile. The host permits up to 16 in-flight service requests. A service defaults to a 30-second deadline, with requested values bounded to 1–300 seconds and one additional second allowed for the reply.

### Initialize example

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}
```

Read the matching reply's `result.protocolVersion` and `capabilities` before calling tools. The engine allows 30 seconds for initialization. A transport or callback failure is scoped to the host or request. The host runs cleanup on stdin closure or after `hermes/unload`. The gateway and the engine own recovery of any session or profile operations the plugin was allowed to invoke.

## Verify changes

Use the Python runtime setup from [Build from source](../../README.md#build-from-source), then run:

```sh
cargo test --locked -p mercury-python-host --test plugin
```

The [process tests](tests/plugin.rs) launch the real executable with fixtures for initialization, stdout framing, registration, cancellation, and shutdown. The [Rust wire](src/wire.rs) owns framing and transport diagnostics. [The Python dispatcher](src/host.py) handles initialization and callback dispatch.

### Rehearse a packaged host upgrade

Extract and verify two complete packages for the same platform. Point each variable at its own `mercury-python-host` executable, leaving the bundled interpreter in place. On macOS the executable is under `Mercury.app/Contents/MacOS`. On Windows include the `.exe` suffix. The Rust test driver uses the host paths explicitly and creates temporary profiles. It never replaces the installed application.

```sh
MERCURY_PREVIOUS_PLUGIN_HOST="$PREVIOUS/mercury-python-host" \
MERCURY_CANDIDATE_PLUGIN_HOST="$CANDIDATE/mercury-python-host" \
cargo test --locked -p mercury-python-host --test plugin packaged_upgrade -- --ignored --nocapture
```

The [package test](tests/plugin/packaged.rs) runs reference plugins from the existing [host suite](tests/plugin.rs). It writes a mode through one host, reopens it with the candidate, writes a second value and reads that back with the earlier host. The second profile keeps its own value. Registration, callback and disposal checks run again after each host switch.

| Class in the [SDK contract](../engine/assets/plugin-sdk-contract.json) | Reference and observed result |
| --- | --- |
| Tool, hook, command | `PLUGIN` exercised sync and async tools, filters, a rejected call and a failed callback. `STATEFUL` read and wrote persistent command state. |
| System prompt section, context reference | `CONTRIBUTIONS` returned a bounded section and expanded a reference. Both became unavailable on disposal. |
| Memory provider | `COMMAND_AND_MEMORY` synchronized a turn, kept sessions separate, closed one session and recorded unload. |
| Messaging platform | The typed fixture registered a platform. Delivery through a transport remains untested. |
| Skill, MCP server | The inventory recognizes both classes. Use [skill activation](../engine/tests/plugin_skill_toggle.rs) and [portable server tests](../engine/src/plugins/tests.rs) for source checks. The direct host test does not run the gateway catalog. |
| Browser provider | `INCOMPATIBLE` reported `class:browser_provider`, while its supported tool remained registered. |
| Model and terminal providers, secret store, cron, delegation and Desktop | Listed as unsupported in this SDK contract. No operational result is claimed. |

The check passed on macOS 27.0.1 arm64 with [v0.5.0](https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/tag/v0.5.0) and [v0.5.0-main.2860](https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/tag/v0.5.0-main.2860). Their host executable SHA-256 digests were `108fe6a8c9ef0ce756aa682a22b33f85c75551bd7cfab0f9eec6d23653e94207` and `d5527573cc75c52abb5b72932851a256705313761a9837d293279b8f9ce6672e`, respectively. The references derive from `27ab3ca9`. They required no manual state migration. This direct host check leaves catalog installation, enablement, removal, ordinary chat with extensions disabled and other platforms for [#1061](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/1061).

## Legacy plugin imports

The [compatibility module](src/compat.py) provides a small set of helpers for plugins loaded with a profile. These imports use the existing registration contract.

- `tools.registry.tool_result` encodes a JSON result. `tool_error` keeps up to 2,048 characters of the message and marks longer messages as truncated. An installed `tools` package takes precedence.
- `agent.memory_provider.is_trivial_prompt` recognizes empty input, slash commands, greetings and short acknowledgments. The plugin decides whether to skip recall.
- `agent.context_references` exports `ContextReferenceProvider` and `ContextCompletionItem`. Register the provider with `ctx.register_context_reference`. The host calls `expand` for references. Completion items are available to the plugin locally.

## Capability contract

The host publishes one versioned contract, `hermes.plugin.sdk` version 2, so an extension author can check what this build takes before writing a registration. The canonical table is one asset, [plugin-sdk-contract.json](../engine/assets/plugin-sdk-contract.json), which the engine parses for the `plugins.list` `contract` field; the host publishes the same rows from its `initialize` reply. `register` reads them as `ctx.contract`, including the collector `memory.open` hands to `register`; each registration gets its own snapshot, so a plugin editing its copy changes neither the published rows nor another registration's view. [The host test](tests/plugin.rs) compares the two payloads. A row changes only with a version bump.

| Class | Status | Dispatch | Meaning |
| --- | --- | --- | --- |
| `tool` | supported | now | `register_tool`: callable as soon as the activation is current; a chat that already saved its tool list offers it after its next prompt snapshot. |
| `command` | supported | now | `register_command`: a slash command resolved against the current activation. |
| `hook` | supported | now | `register_hook`: `pre_tool_call`, `transform_tool_result`, `post_tool_call`, `pre_prompt_submit`, `on_turn_complete`, `on_session_end`, `on_session_delete`. |
| `system_prompt_section` | supported | next chat | `register_system_prompt_section`: pinned into a chat's prompt at its next prompt snapshot, not the next turn. |
| `context_reference` | supported | next chat | `register_context_reference`: an `@prefix:value` expansion admitted at the chat's next prompt snapshot. |
| `memory_provider` | supported | now | `register_memory_provider`: one fresh provider per session for the selected plugin. |
| `skill` | supported | reload | A `skills/` directory in the package joins the skill store. |
| `mcp_server` | supported | reload | `mcp.json` in an Agent Plugins v1 package is connected while the plugin is enabled. |
| `messaging_platform` | accepted | reload | `register_platform`: stored and reported; this gateway starts no native adapter for it. |
| `model_provider` | unsupported | - | No `register_model_provider`: a plugin cannot add or replace a model endpoint. |
| `terminal_provider` | unsupported | - | No terminal-provider interface: terminal tools belong to the profile's runtime. |
| `browser_provider` | unsupported | - | No browser, web or media provider interface: those tools come from the host's bundles. |
| `secret_store` | unsupported | - | No secret-store provider: `agent.secret_scope` only reads the profile's existing secrets. |
| `cron` | unsupported | - | No scheduler interface: routines belong to the profile, not to a plugin. |
| `delegation` | unsupported | - | No delegation interface: subagent work is driven by the client. |
| `desktop` | unsupported | - | No docked panes, themes, palette or composer contributions; a plugin page runs in the sandboxed web view. |

"Unsupported" is declared, not assumed: a class this table does not list is outside the contract.

### What a package gets when it asks for an unsupported interface

- A written import of a private upstream module the host does not provide fails the activation and reports: the module name, the contract and its version, the stock modules the host does provide, and the advice to target the contract or run through the installed Hermes agent. A dynamic import failure reports the contract and keeps runtime values private.
- Other startup failures report a host-owned message and a recognized error type. A duplicate registration names the contribution class. The client receives these diagnostics through the plugin inventory.
- An unsupported registration entry point (for example `register_browser_provider`) is absent: `hasattr` is false and direct access raises `AttributeError`. A package can test for a registrar before selecting a supported fallback. During activation, any lookup of a missing registrar, including a guarded `hasattr` or `getattr`, is reported as `class:browser_provider` (or the method name for an unlisted class) in the `hermes/describe` `unsupported` list. An uncaught call during `register()` withdraws the activation like any other startup failure, and the failure message names the registrar of that call, for example `Plugin activation failed: AttributeError (unsupported registrar register_skill)`. If the plugin looks up another missing registrar after the refusal and then re-raises, the message may have no name. The host keeps this diagnostic only while that activation's `register()` runs and releases it on every exit, so the host holds no exception, frame or provider from a handled lookup, a session replay or a later lookup. After activation, an unguarded call raises `AttributeError` in the plugin's own code and the activation stays. A hook name or command name the host does not accept keeps its earlier behavior: it registers nothing, is reported and activation continues.
- A supported registration is owned by its activation and disposed once when it is revoked, replaced or rolled back, whichever comes first.

### Session memory replay

Memory opening calls `register` again to obtain a fresh provider. Other registrations use the same real registrars in a private, unpublished context. Their handles have the usual owner, kind, key, active state and idempotent disposal, but can only release that session's replay entries. They neither replace the activation's tools nor duplicate its hooks, commands, prompt sections, references or accepted platforms. Missing registrars remain absent during replay.

A successful session retains its replay handles until close. Replay handles are inert for the client: nothing registered during replay is served, and lookups made during replay are not reported. The served entries come from the activation's own `register()` call. `active` means owned and not yet disposed. A registration call on a kept replay context after close is refused (a hook or command name the host does not accept still returns nothing, as before), and an uncaught missing registrar during replay makes the session open fail. Failed or unavailable replay releases the handles immediately; shutdown failure also releases them. Replay unload callbacks are not executed: plugin unload belongs to the activation and runs once. This does not provide an implementation for unsupported provider classes.

The temporary [registration compatibility unit](src/registration_compat.py) owns absence policy and replay disposal. Its bootstrap is embedded beside the host dispatcher. Remove the unit, bootstrap, dispatcher integration, focused tests and these notes together when replacing it with the native SDK; no Core or allow-list change is involved.

## Contribution lifecycle

`register_platform` records the contribution for discovery and reload. It never starts a native adapter. The [messaging contract](../gateway/ADAPTER_CONTRACT.md#package-migration-and-labs) separates catalog migration for Feishu/Lark, Weixin and QQ Bot from unsupported Labs integrations and live transport qualification.

When a Python plugin starts, Mercury publishes its contribution inventory after registration and the host handshake succeed. An activation failure runs the plugin's cleanup and withdraws every contribution registered during startup. Each registration has an owner and an idempotent disposal handle. The memory provider, platform registration, context reference, system prompt section, tool, command, and hook registrations all participate in this lifecycle.

**Capabilities → Plugins** and the gateway's `plugins.list` show the timing of changes. Commands and hooks use the current activation. Provider and platform registrations are created during activation and retired on reload. Tool definitions, prompt sections, and context reference bindings follow the chat's saved prompt snapshot. After a plugin is disabled, revoked, or replaced, a chat can retain frozen text and tool descriptions while live callback dispatch checks the current activation.

Use `register_system_prompt_section(id, content)` to add text at the next native chat's prompt boundary. A callable receives the session ID, source, and workspace in a read-only mapping. Use `register_context_reference(provider)` with a custom `prefix` and `expand(target)` to resolve a user-written `@prefix:value` in a chat that admitted the registration. Mercury saves the expanded text on that turn.

Local plugin commands, tools, and tool hooks share the owning chat's session key, ID, and workspace. `gateway.session_context.get_session_env` reads that callback's identity without inheriting another chat's process environment. Use `ctx.state.get(key, default)` and `ctx.state.set(key, value)` for JSON state stored under the profile's `plugin-data/<id>/state.json`. Use the session key to keep settings such as Plan Mode scoped to one chat across host restarts.

A pre-tool hook sees the registered name of its own tool and can return `{"action":"approve","message":"..."}` to require a one-time Mercury confirmation for that invocation, including under the Off approval mode. Mercury supplies the same `task_id` to the hook and the approved handler. A denial or timeout skips the handler. Post-tool hooks receive `status` as `ok` or `error` for tool results.

`pre_prompt_submit` runs before a non-queued, non-interrupting `prompt.submit` admission and receives `session_id`, `session_title`, `text`, `has_attachments`, `project_id`, `turn_count`, and scope-filtered `candidate_sessions`. It can return `None` to continue, `{"action":"block","message":"..."}` to reject the submission, `{"session_id":"...","reason":"..."}` to redirect the message to an existing unarchived session in the same scope, or `{"create_session":true,"title":"...","reason":"..."}` to admit it into a new session. Errors and timeouts fail open. `on_turn_complete` runs asynchronously after a completed turn with `session_id`, `title`, `prompt`, `reply_preview`, `project_id`, and `turn_count`.

## Related docs

- [Python plugin process decision](../../docs/decisions/0003-python-plugin-host-process.md)
- [Gateway runtime](../gateway/README.md)

## Notes

Plugin code runs with the invoking user's account. Use the profile's normal plugin trust decisions when enabling a package.

## Measure packaged bytecode

Run the [bytecode comparison](../../scripts/measure-python-bytecode.py) on a trusted, extracted package. Pass the **packaged host**, not a system Python. For example, from a source checkout on Linux run the following command with the path to the extracted bundle.

```sh
python3 -B scripts/measure-python-bytecode.py /path/to/Mercury/bin/mercury-python-host
```

The check stages fresh temporary copies of the host and its runtime. It compares the shipped layout with a copy that omits only tagged CPython cache files with a matching source file. An empty package initializer counts as source. Neither run changes the supplied package or removes DLLs. Run as a regular user. Unix runs include a second pair with read-only runtime directories. Windows directory attributes cannot enforce that restriction, so the Windows results cover writable copies only.

Each row reports the first run, the median of five more runs, newly created cache paths and final bytecode bytes. Each round starts fresh processes for native library imports, an MCP plugin handshake and tool listing, and a child interpreter. Import probes check the runtime prefix. These are process timings, including launch overhead and filesystem caching.

### Release sample

For [v0.5.0-main.2811](https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/tag/v0.5.0-main.2811), all the packaged cache files below had matching source. Compressed counts are ZIP member data only. The Linux tar stream is compressed as a whole.

| Package | Cache files | Installed bytes | Compressed bytes |
| --- | ---: | ---: | ---: |
| Windows x64 ZIP | 581 | 9,637,950 | 4,271,423 |
| macOS arm64 ZIP | 38 | 900,499 | 385,717 |
| Linux x86_64 tar.gz | 42 | 947,145 | — |

The packaged macOS host passed all probes on Apple Silicon. No cache paths were created in any copy. The stripped copies ended at zero bytecode bytes. Each timing below gives the first run and the repeat median in milliseconds.

| Runtime directories | Caches | Imports | Plugin | Child |
| --- | --- | ---: | ---: | ---: |
| Writable | Shipped | 987 / 322 | 359 / 342 | 787 / 721 |
| Writable | Removed | 920 / 435 | 473 / 419 | 1,071 / 856 |
| Read-only | Shipped | 1,137 / 411 | 592 / 380 | 1,069 / 903 |
| Read-only | Removed | 1,148 / 629 | 593 / 498 | 1,264 / 1,064 |

Keep the shipping layout for now. The macOS saving is under 1 MB and all three repeat medians rose without bytecode in this sample. Concurrent builds may have affected timing. Recheck on idle release hosts, including Windows and Linux, and repeat after an actual upgrade before changing packaging.
