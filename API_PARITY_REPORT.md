# Mercury gateway and storage parity report

Mercury v0.3.1 at `e2fef0cd094131d88420f9357e7dacefcb65ad79` is the historical source baseline. The [method inventory](FEATURE_PARITY.md#gateway-contract-inventory) compares the current default build with the [Hermes Agent v1.1.2 OpenRPC contract](https://github.com/NousResearch/hermes-agent/blob/d8778557d325ba4ad5c7da02ec9717c7e7b72e66/apps/shared/src/gateway-contract.openrpc.json). Historical dispatch, storage and Windows comparisons retain their original revisions.

## Current headless contract

This section describes source behavior and points to existing fixtures. The [Windows observations](#windows-observations) record separate runs against earlier binaries.

`rpc.discover` lists registered names. `runtime.describe` reports the profile, owner epoch and runtime capabilities. Calls enforce the method's transport, attachment and private owner requirements. Profile-level methods require the native protocol, and selected profile operations require the private local client. Native session controls and receipt lookup require attachment to the session on that socket. Reconnect replay can be requested before resume. Legacy submission returns `status: "streaming"` and accepts idle sessions. An unknown method on an unscoped connection returns `-32601`. [Gateway dispatch and attachment](crates/gateway/src/lib.rs) · [Profile method roles](crates/gateway/src/methods.rs) · [Owner fixture](crates/gateway/tests/owner.rs)

A native caller can submit with `queued: true` and a stable `submission_id` or `input_id`. The limit is 51 nonterminal receipts per session, including active work and each member of a group round. A submission without `queued: true` receives `session_busy` while work is pending. The owner persists the admission and any initial claim before spawning its worker. `prompt.receipt` retrieves the saved admission and can include its result. [Admission and recovery](crates/gateway/src/authority.rs) · [Receipt lookup](crates/gateway/src/lib.rs) · [Reconnect and retry fixture](crates/gateway/tests/websocket.rs)

A retry with the same identity, originally submitted text, attachments and unattended setting returns the existing receipt, even after queued edits and restart. A queued or parked single-session prompt can be edited in place without changing its admission ID or sequence. The worker uses the latest edit. Resubmitting the edited text with the original identity returns `admission_conflict` if it differs from the original submission. [Admission matching](crates/gateway/src/authority.rs) · [Queued edit and restart fixture](crates/gateway/tests/websocket.rs)

The owner marks a previously started receipt `unknown` when it loads the session after restart. The first nonterminal receipt controls queue progress, so an unknown or parked head holds later work. An attached native caller can resolve an unknown receipt with its execution generation. Resolution records an interrupted outcome with `unknown_execution` and permits the queue to advance. Startup recovers eligible queued heads through the owning producer's path. The general startup pass skips channel and Telegram sessions. Legacy in-flight queue entries import as unknown and waiting entries as parked, which need explicit native resume. A crash can leave the effect of a started turn uncertain. [Authority loading and queue recovery](crates/gateway/src/authority.rs) · [Recovery fixtures](crates/gateway/tests/websocket.rs)

The transcript and gateway authority are committed in Mercury's SQLite store. Live event replay uses an in-memory buffer limited to 512 events and 512 KiB per loaded session. An oversized event can create a gap. An epoch mismatch, a cursor outside the retained range or a cursor ahead of the live sequence requires a snapshot. Reconcile using session history and retained receipts after a gap, restart or uncertain reconnect. Resume on the same socket can use the saved replay cutoff. Apply the returned snapshot or consume the catch-up tail from `replay_from_sequence`. When `snapshot_required` is set, rebuild state from the snapshot. [Replay and attachment](crates/gateway/README.md) · [Client replay vectors](crates/gateway/tests/replay_vectors.rs)

Attached native callers can replace a queued prompt, steer or redirect an active turn, answer clarification and resolve or resume recovery items, subject to each operation's state and generation checks. Native approvals require a prompt identity and execution generation and offer `once` and `deny`. A pending approval can be recovered after a disconnect while the owner remains live. Restart recovery of a started turn follows the unknown-outcome path above. [Turn controls](crates/gateway/src/turn_control.rs) · [Approval handler](crates/gateway/src/lib.rs) · [Approval and reconnect fixture](crates/gateway/tests/websocket.rs)

Mercury stores its catalog, turns, receipts and routines in `mercury.db`. A [manual import](crates/library/README.md#manual-hermes-import) copies a selected stock conversation from a read-only snapshot. [Reviewed profile import](crates/library/README.md#import-a-reviewed-profile) can also transfer project links, supported attachments, settings, notes, skills for review and paused routines. [Native backup restore](crates/library/src/native_backup.rs) creates detached chats with new IDs and keeps queued work as inactive recovery copies. A restored chat starts without the original gateway receipts.

The [HTTP Runs API](crates/gateway/src/http_runs.rs) accepts submissions, approvals and clarifications. Follow a run by polling its snapshot with `last_sequence` and `replay_epoch`. Continuous HTTP event streaming and the stock OpenAI-compatible gateway routes remain [parity work](BACKEND_PARITY_PLAN.md#native-gateway-and-service-parity). The [signed-in landing page](crates/gateway/src/auth.rs) serves the browser workspace for profile choice, conversation history, chat turns, attachments, approvals, routines and Inbox access. See the [published gateway](crates/gateway/README.md#published-gateway) and its [verification rows](docs/verification.md).

## Versioned gateway support matrix

The [source inventory](#advertised-methods) uses the default build at `27ab3ca9`. The package rows below use [Mercury v0.5.0-main.2811](https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/tag/v0.5.0-main.2811) at `3d9fd346`. The SHA-256 of `Mercury-macOS.zip` was `20c0fb4b730149f7c5ebb346ffd545449a7647d9c75c96927c955eed3728a08b`.

Both stock clients used CPython 3.13.14 and websockets 15.0.1 on macOS 27.0.1 arm64. A private local owner issued a one-use ticket for `/api/ws` with `hermes-gateway-v1`. The packaged gateway used a fresh profile, manual approval, bundled adapters and a loopback model fixture. Each row counts unique client method names returned by `rpc.discover`. A match checks spelling only.

| Stock GatewayClient | Advertised | Match that pin | Missing from discovery | Outside that pin | Observed workflows |
| --- | ---: | ---: | ---: | ---: | --- |
| 1.0.0 at `2e0157dd` | 279 | 183 | 119 | 96 | Package and fixture passed approval handoff, retry, restart and local groups |
| 1.1.2 at `d8778557` | 279 | 186 | 130 | 93 | Package and fixture passed the same checks with a direct control socket |

Compared with the 269 static registrations, each connection omitted `pdf.attach`, `peer.submit`, `peer.result`, `peer.cancel` and `room.handoff`. The package advertised 15 additional profile methods, namely create, list and update for each of Discord, Slack, Telegram, WhatsApp and WhatsApp Cloud. Discovery provides no evidence of live delivery. A missing PDF component removes its method. Peer methods depend on the connection and permissions.

After a disconnect the second client resumed a pending approval and answered once. Retrying returned the original admission. After a process restart, the previous replay epoch required a snapshot. The same submission still produced four history messages with one clock result. A local two-member round completed through `prompt.submit`. Hosted `groups.send`, `groups.retry` and `groups.replicate` returned `-32601`. Hermes 1.1.2 refused Mercury's fallback pointer on a long Unix socket path. [Client follow-up](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/1060)

The [migration milestone](https://github.com/itsflownium/mercury-hermes-rust-rewrite/milestone/1) still needs an installed populated-profile import, workspace remap, supervised restart and one activated routine delivery. A fresh profile cannot establish those results. Keep [1.0 external client qualification](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/1065) and [performance measurements](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/1033) tied to their own builds. [Refresh procedure](docs/development.md#refresh-the-gateway-inventory)

## Gateway client checks, revision 1

The [client contract](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/323) and [support matrix](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/326) track individual workflows. The following checks ran on macOS arm64 with an isolated profile and a deterministic loopback provider. No remote credentials, live provider or packaged installer were involved.

| Workflow and client | Candidate | Positive and recovery checks | Evidence |
| --- | --- | --- | --- |
| [Pinned GatewayClient](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/hermes_cli/gateway_client.py) | [bf63fe2c](https://github.com/itsflownium/mercury-hermes-rust-rewrite/commit/bf63fe2ca065b30d94bdc4d07db2b582a1a893c8) | [Submit, reconnect, approve and read history](scripts/verify_stock_gateway_client.py) | Unmodified client passed |
| [GatewayClient 1.0.0](https://github.com/NousResearch/hermes-agent/blob/2e0157dd930767521e3f9ed1a7f61a7b59a0576d/hermes_cli/gateway_client.py) | [bf63fe2c](https://github.com/itsflownium/mercury-hermes-rust-rewrite/commit/bf63fe2ca065b30d94bdc4d07db2b582a1a893c8) | [Same flow with the release archive](scripts/verify_stock_gateway_client.py) | Unmodified client passed |
| [GatewayClient 1.0.6](https://github.com/NousResearch/hermes-agent/blob/bfc3c81caa2837c53baa6930c3c9a458b1c0acc0/hermes_cli/gateway_client.py) | [bf63fe2c](https://github.com/itsflownium/mercury-hermes-rust-rewrite/commit/bf63fe2ca065b30d94bdc4d07db2b582a1a893c8) | [Same flow with the release archive](scripts/verify_stock_gateway_client.py) | Unmodified client passed |
| [Native gateway](https://github.com/itsflownium/mercury-hermes-rust-rewrite/blob/f5f0e0a4479fa04bc2b73d218c55f00c75083324/crates/gateway/README.md) | [f5f0e0a4](https://github.com/itsflownium/mercury-hermes-rust-rewrite/commit/f5f0e0a4479fa04bc2b73d218c55f00c75083324) | [Resume a durable session after owner restart and reuse the create receipt](crates/gateway/src/methods/tests/client_hello.rs) | Rust fixture passed |
| [ACP v1](https://agentclientprotocol.com/protocol/v1/initialization) with Rust client 5.9.0 | [bf63fe2c](https://github.com/itsflownium/mercury-hermes-rust-rewrite/pull/652) with `acp` | [Allow, deny, cancel, restart and reload](https://github.com/itsflownium/mercury-hermes-rust-rewrite/blob/bf63fe2ca065b30d94bdc4d07db2b582a1a893c8/crates/gateway/README.md#editor-sessions-over-acp) with a local stdio tool | Independent client passed |

The client runs used CPython 3.13.18 and websockets 15.0.1. Build `mercury-gateway` in the debug profile with the `acp` feature. Run the [existing fixture](scripts/verify_stock_gateway_client.py) with a source checkout containing the linked commit. For each release, change only the archive revision in a temporary copy of the fixture's [source selector](scripts/verify_stock_composer_shell.py). The gateway executable used for these three runs had SHA-256 `3661f8aa003f19387bfa50c6e4edff3eed8fbcd5493aedd01033253e66a29d40`.

Each client discovered the owner through local runtime protocol 1 and opened `/api/ws` with a one-use ticket and the canonical v1 subprotocol. JSON-RPC 2.0 calls created a GUI session with a request ID, then submitted a turn with a submission ID. The server returned a started receipt and emitted `approval.request` with the prompt ID, execution generation and once/deny choices. No server-initiated RPC was required. `gateway.ping` remained responsive while approval was pending.

A fresh connection resumed the same running session and pending prompt. Retrying the submission returned the original admission ID. `approval.respond` resolved the one-time choice. The terminal `message.complete` text was “Clock read successfully.” All three history responses contained four messages, including the clock tool result.

### Packaged reconnect and group checks

Run the [stock fixture](scripts/verify_stock_gateway_client.py) once per pin with the corresponding archive available in the local Hermes checkout. The default selection retains the earlier comparison. Use a short private temporary path on Unix so the profile can host `gateway.sock` directly.

```sh
for version in 1.0.0 1.1.2; do
  python3 scripts/verify_stock_gateway_client.py --client "$version" \
    --source-checkout "$HERMES_CHECKOUT" --gateway-exe "$MERCURY_EXE" || exit 1
done
```

The [macOS arm64 package](https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/tag/v0.5.0-main.2811) was `Mercury-macOS.zip`, SHA-256 `20c0fb4b730149f7c5ebb346ffd545449a7647d9c75c96927c955eed3728a08b`. The runs used macOS 27.0.1, CPython 3.13.14, websockets 15.0.1, an isolated private profile, the bundled gateway and a loopback model fixture. The driver exports the [1.0.0](https://github.com/NousResearch/hermes-agent/blob/2e0157dd930767521e3f9ed1a7f61a7b59a0576d/hermes_cli/gateway_client.py) and [1.1.2](https://github.com/NousResearch/hermes-agent/blob/d8778557d325ba4ad5c7da02ec9717c7e7b72e66/hermes_cli/gateway_client.py) clients without editing them. Both reported the following results.

| Stage | Observation |
| --- | --- |
| Connect | Private local discovery and a one-use ticket opened `/api/ws` with `hermes-gateway-v1`. Both clients saw the same 279 names through `rpc.discover`. The transcript lists them. Neither advertised `pdf.attach` or `a2a.forward` in this configuration. |
| Disconnect | After `session.create` and `prompt.submit`, the first client received `approval.request`. A second client used `session.resume`, retried the submission with the same ID and answered once with `approval.respond`. |
| Recover | After the owner process restarted on the same data, `session.events.since` with the old epoch required a snapshot and returned no events. Retrying still returned the first admission. `session.history` contained four messages including a single clock result. A new session repeated the disconnection and approval successfully. |
| Local group | Two members created with `bots.create` joined a group via `groups.create`. After `groups.open` and `session.resume`, one `prompt.submit` produced two replies and one completed `group.round.settled`. Retrying returned the same admission. |
| Hosted rooms | `groups.capabilities` reported a disabled driver and room link. Both discovery responses omitted `groups.send`, `groups.retry` and `groups.replicate`. Each call returned JSON-RPC `-32601`. Use the local session flow for local groups only. |

On a long Unix profile path, Mercury used its fallback control pointer. Hermes 1.1.2 rejected that directory layout with `invalid_control_pointer` before WebSocket negotiation. The successful package runs used a direct socket.

The revised [Unix listener](crates/gateway/src/owner/unix.rs) gives the socket a profile-specific parent inside a new private temporary directory. Both pinned clients validated the new pointer and connected to the listener on macOS, including with a long temporary root. A development `mercury-gateway` build using `--no-default-features` also passed both complete approval, restart and group runs with the fallback socket. Its SHA-256 was `e18f44cc2023b88352855a3c8f21a8341027a3b39f95ce3b5c5be48a092833b9`. It advertised 278 methods. Disabling Reliquary removed `plugins.memory.source_read`, the only name difference from the package on these connections. To check a candidate executable, repeat the commands above with `--long-profile`. The driver requires an actual pointer in that mode. Supervised restarts, other roles, live providers and other operating systems still need separate checks.

### Methods changed through `56b897886c`

The stock contract added four methods and revised five between [`dbe8d791fa`](https://github.com/NousResearch/hermes-agent/blob/dbe8d791fae6e7aa7aedfcdbba27103c72001b50/apps/shared/src/gateway-contract.openrpc.json) and [`56b897886c`](https://github.com/NousResearch/hermes-agent/blob/56b897886c4709c56b915c6e8b3bf90654052fca/apps/shared/src/gateway-contract.openrpc.json). The table covers the three clients above. The [pinned client](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/apps/shared/src/gateway-contract.openrpc.json) has none of the additions and the earlier form of each revision. [1.0.0](https://github.com/NousResearch/hermes-agent/blob/2e0157dd930767521e3f9ed1a7f61a7b59a0576d/apps/shared/src/gateway-contract.openrpc.json) matches `56b897886c` for all nine. [1.0.6](https://github.com/NousResearch/hermes-agent/blob/bfc3c81caa2837c53baa6930c3c9a458b1c0acc0/apps/shared/src/gateway-contract.openrpc.json) differs from it in `vault.update` alone.

A [Rust fixture](crates/gateway/src/methods/tests/openrpc_changes.rs) sends each request to a running gateway and checks every reply field against the declared result. It uses the published contracts. The stock client programs were not run for these methods.

| Method | Request | Mercury's reply | Status and owner |
| --- | --- | --- | --- |
| `client.activity` | `sessions`, `idle_seconds`, `basis`. Optional `can_alert`, `away` | `-32601`, and absent from `rpc.discover` | Unsupported. `client.capabilities` does not report `client_activity`, so 1.0 clients send no reports. [#407](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/407) |
| `groups.members.update` | `room_id`, `event_id`, `expected_revision`, `members`. Optional `profile` | `-32601`, and absent from `rpc.discover` | Unsupported. [#407](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/407). [#294](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/294) closed without it |
| `shared_metrics.desktop_connections` | `day`. Optional `profile`, `inventory`, `used_kinds`, `used_count`, `switches` | `-32601`, and absent from `rpc.discover` | Unsupported, like every `shared_metrics` method. [#407](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/407) |
| `vault.update` | Optional `profile`, `id`, `label`, `origin`, `secret`. 1.0.6 adds `expected_revision` | `-32601`, and absent from `rpc.discover` | Unsupported, like every `vault` method. [#288](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/288) |
| `bot_relay.deliver` | `id` is new and required, with `profile` and `message` | A receipt with `status: queued` and the caller's `id` as `delivery_id`. A retry returns the same receipt | Native. A pinned client sends no `id` and gets `4090` |
| `mcp.catalog` | Optional `profile` | `servers`, always empty | Native. The stock revision removed its bundled catalog |
| `mcp.servers.add` | `name`, with `config` or `preset` | `ok`, `name` and `server` for an HTTP server | Native for HTTP. A preset or stdio command gets `4063`. Requires the private local client |
| `mcp.servers.test` | `name`. `refresh` is new and optional | `ok`, `oauth_needed` and `tools` with the new `schema_chars` | Native. Mercury keeps no connection to reuse, so either `refresh` value probes afresh. Requires the private local client. [#488](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/488) |
| `skills.reload` | Optional `session_id`, `profile` | `output` and `result`, without the optional `unchanged` and `commands` fields | Native. The two missing fields belong to [#290](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/290) |

A shared caller gets `4403` from the two private methods. No optional plugin serves any of the nine. [#597](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/597) covers `reload.mcp`, which this range did not change.

### Reading discovery results

`rpc.discover` filters the inventory by connection, installed adapters and grants. Legacy startup probes remain available. A method with a permitted read can still reject a write. Use the native snapshot when `client.hello` reports `snapshot_required`. An unknown method returns `-32601`, an unsupported transport can return `4001`, and a forbidden operation returns `4403`. The [Rust connection tests](crates/gateway/src/methods/tests/client_hello.rs) check these cases separately. Wider client workflows and supervised cutover still need their own evidence.

## Advertised methods

The default gateway combines the [gateway](crates/gateway/src/lib.rs), [profile](crates/gateway/src/methods.rs), [Teams](crates/gateway/src/teams.rs), [roster](crates/gateway/src/roster_sessions.rs) and [governed memory](crates/gateway/src/governed_memory.rs) tables. This includes the Reliquary method `plugins.memory.source_read`. The four-table comparison at `e2fef0cd09` counted 209 distinct names before adding that conditional registration.

The detailed counts use Hermes 1.1.2. The version table also checks the [Hermes 1.0.0 migration baseline](https://github.com/NousResearch/hermes-agent/blob/2e0157dd930767521e3f9ed1a7f61a7b59a0576d/apps/shared/src/gateway-contract.openrpc.json). Server requests and notifications travel in the other direction. Their columns count upstream contract entries only and do not claim Mercury implements those events.

<!-- gateway-inventory:begin -->
Mercury declares **269** static methods in the default build. **187** match names in the pinned contract and **82** fall outside its two lists.

| Stock list | Unique names | In Mercury's static tables | Absent |
| --- | ---: | ---: | ---: |
| `methods` | 277 | 158 | 119 |
| `x-canonical-methods` | 67 | 46 | 21 |
| In both | 28 | 17 | 11 |
| Either list | 316 | 187 | 129 |

| Upstream version | Unique client methods | Static matches | Absent | Mercury-only | Server requests | Notifications |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1.0.0 | 302 | 184 | 118 | 85 | 20 | 80 |
| 1.1.2 | 316 | 187 | 129 | 82 | 21 | 83 |
<!-- gateway-inventory:end -->

The [Rust inventory check](docs/development.md#refresh-the-gateway-inventory) compares exact, case-sensitive names in the OpenRPC arrays with the compiled registrations. The combined totals count each shared name once. A name match still requires validation of the payload, events, permissions, retries and side effects. [Full inventory](FEATURE_PARITY.md#gateway-contract-inventory)

For actual availability, call `rpc.discover` on the intended connection. Discovery can add [registered adapter methods](crates/gateway/src/bundled.rs) and filters by client role and scope. The gateway checks the resolved session, project, bot registration or group at the effect boundary. [Gateway API](crates/gateway/README.md) · [Mercury operation catalog](crates/gateway/src/teams/actions.rs)

### Packaged extension hosts

A macOS arm64 package check exercised command state, tools, hooks, prompt sections, context references, memory and refusal of a browser provider on v0.5.0, v0.5.0-main.2860 and rollback. Platform registration alone does not establish delivery. See the [host matrix, executable hashes and rerun steps](crates/python-host/README.md#rehearse-a-packaged-host-upgrade).

## Historical dispatch comparison

This comparison uses Mercury `1ac307f5427405a6ae571f188d6a7ea5c6bec4d0` and the older Hermes Agent contract. [Historical OpenRPC registry](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/apps/shared/src/gateway-contract.openrpc.json)

The stock OpenRPC file has two method lists. `methods` has **263** names, served by standalone `hermes serve`. `x-canonical-methods` has **54**, the wire of native sessions. **25** names are in both, so the file declares **292** unique names.

At `1ac307f` Mercury's `rpc.discover` combined **48** gateway entries and **36** profile-level entries. Of those **84** names, **67** appear in the stock file and **17** are Mercury's own. Counts measure declared dispatch coverage. A shared name still needs checks for request fields, replies, events, and the client roles that can call it. [Gateway table and discovery](crates/gateway/src/lib.rs) · [Profile-level table and role checks](crates/gateway/src/methods.rs)

At `1ac307f` Mercury advertised the following native names. `approval.respond`, `profiles.list`, `prompt.cancel`, `prompt.receipt`, `prompt.resolve_unknown`, `prompt.submit`, `runtime.describe`, `session.create`, `session.events.since`, `session.info`, `session.interrupt`, `session.list`, `session.mutate`, `session.resume`, `shell.exec`.

The following native names were absent at `1ac307f`. `a2a.forward`, `bot_relay.cancel`, `bot_relay.deliver`, `bot_relay.settle`, `clarify.lock`, `clarify.respond`, `command.observe`, `config.get`, `config.set`, `cron.cancel`, `cron.recover`, `cron.status`, `cron.submit`, `groups.approve`, `groups.attachment.download`, `groups.attachment.upload`, `groups.create`, `groups.discard`, `groups.peer.invite`, `groups.peer.register`, `groups.peer.revoke`, `groups.retry`, `image.attach_bytes`, `kanban.run`, `prompt.replace_queued`, `prompt.steer_queued`, `rollback.session_diff`, `session.account_usage`, `session.automation`, `session.detach`, `session.export`, `session.prune`, `session.redirect`, `session.stats`, `session.steer`, `session.transcript`, `worker.adopt`, `worker.persist`, `worker.register`. The file also declares one native method prefix, `plugin.{plugin_id}.{name}`, which Mercury did not serve at that baseline.

This historical table counts the 263 names under `methods` at the pinned comparison.

| Stock namespace | Advertised by Mercury | Stock methods | Example to verify or add |
| --- | ---: | ---: | --- |
| `session` | 17 | 33 | Verify create, list, and history. Stock rewinds through the native `session.mutate`; Mercury's accepts `rename` and `model` only. |
| `prompt` | 1 | 3 | Verify `prompt.submit` admission and add coverage for `prompt.background` and `prompt.btw`. |
| `approval` | 3 | 3 | Verify offered decisions, retry, and pending state after reconnect. |
| `profiles` | 3 | 6 | Verify `profiles.list` and profile selection through the expected client roles. |
| `projects` | 6 | 15 | Verify project selection, workspace routing, and session assignment. |
| `groups` | 0 | 23 | Exercise group lifecycle, messaging, and session recovery through stock clients. |
| `mcp` | 1 | 11 | Verify `mcp.servers.list`, then cover management and OAuth workflows. |
| `plugins` | 1 | 3 | Verify `plugins.list` and stock management operations. |
| `cron` | 1 | 1 | Verify the actions and replies behind `cron.manage`. |
| `process`, `file`, and `shell` | 5 | 5 | Verify process control, attachment retrieval, and `shell.exec` through stock clients. |

At the historical baseline, discovery returned the same list on every connection. Profile methods, `cron.chat` and `cron.trigger` required the native protocol and returned `4001` (`unsupported_control`) on legacy connections. An unknown method also received `4001` there. Commit `7386ebb` changed that response to `-32601`. [Profile-level handlers](crates/gateway/src/methods.rs) · [Documented errors](crates/gateway/README.md)

## Storage and profile compatibility

**Direction.** Mercury keeps native data in its own profile. The [backend plan](BACKEND_PARITY_PLAN.md#scope) excludes shared writes to stock databases. The [shared-store option](#option-share-the-stock-stores) below records an earlier design alternative. No such mode is available.

The storage comparison uses stock `caafe5389ae585ef77387a962aee05b1bcf17029` and describes Mercury’s native SQLite implementation. Paths are relative to the selected profile unless noted. Stock resolves its home through `HERMES_HOME`. Mercury’s native data directory can be set with `MERCURY_DATA_DIR`. [Stock profile paths](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/hermes_constants.py) · [Mercury library root](crates/library/README.md#storage-and-concurrency)

| Data | Stock Hermes | Mercury |
| --- | --- | --- |
| Chats and runtime state | SQLite `state.db` stores sessions, message rows, stored system prompts, FTS indexes, and runtime records such as admissions and worker receipts. [SQLite schema](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/persistence/sqlite/_schema_ddl.py) | `mercury.db` holds the catalog, projects, and selection, and a row per turn and gateway receipt. At `1ac307f` these were `library.json`, `conversation.json`, and `conversation.running.json`, which [move once](crates/library/README.md#storage-and-concurrency). A chat's folder can hold `gateway.json`, `queued-prompts.json`, `draft-attachments.json`, `remote-session.json`, `upstream-source.json`, process receipts, and `attachments/`. The catalog and sessions also use file locks. [Native library](crates/library/README.md#storage-and-concurrency) · [History storage](crates/engine/src/history.rs) |
| Projects | Per-profile SQLite `projects.db` holds projects, folders, and project metadata. Stock relates sessions to project workspaces. [Stock projects database](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/hermes_cli/projects_db.py) · [Stock project routing](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/tui_gateway/methods_projects.py) | `mercury.db` holds project entries and selection alongside the chat catalog. [Native library](crates/library/README.md#storage-and-concurrency) |
| Configuration and credentials | Profile settings are in `config.yaml`, with credentials from sources such as `.env` and `auth.json`. TOML appears in integrations such as Codex's `config.toml`. [Settings](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/hermes_cli/config.py) · [Auth store](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/hermes_cli/auth.py) · [Codex integration](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/hermes_cli/codex_runtime_plugin_migration.py) | Native settings include `agent-settings.json` and desktop preferences. Provider keys are in `providers/endpoints.json` and sign-ins are in `accounts-oauth.json` and `portal-oauth.json` in the main data directory. They are sealed with a key from the system credential store where one is available, but not when `MERCURY_DATA_DIR` is set. Messaging, remote gateway, and MCP credentials have their own files. Some sign-ins can be borrowed read-only from stock's `auth.json`. Copied sealed values cannot be opened on another computer. The gateway reads selected `config.yaml` settings for dashboard auth and the terminal backend. [Agent settings](crates/engine/src/settings.rs) · [Credentials at rest](crates/engine/src/secret.rs) · [Gateway auth](crates/gateway/src/auth.rs) · [Terminal backend](crates/gateway/src/shell_exec.rs) |
| Persona and memory | `SOUL.md` and workspace context contribute to the system prompt. `memories/MEMORY.md` and `memories/USER.md` store agent and user notes. [Prompt builder](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/agent/prompt_builder.py) · [Memory](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/website/docs/user-guide/features/memory.md) | The engine also reads `SOUL.md` and supports those Markdown note files. [Native prompt assembly](crates/engine/src/lib.rs) · [Native notes](crates/engine/src/memory.rs) |
| Scheduled jobs | Job definitions use `cron/jobs.json`. [Cron store](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/cron/jobs.py) | The native scheduler keeps routines and their runs in `mercury.db`. At `1ac307f` it used `cron/jobs.json` in its own format. Test schedule parsing, ownership, and next-run state before moving jobs between the two. [Native cron store](crates/engine/src/cron/store.rs) |
| Bots, groups, and plugins | Not compared here. | `bots.json`, `groups.json`, `webhooks.json`, `plugins/installed.json`, and `plugin-data/<plugin>/config.json`. [Bots and groups](crates/library/src/bots.rs) · [Plugins](crates/engine/src/plugins.rs) |

Mercury's manual history importer copies the SQLite database and any WAL into a private read-only snapshot. It imports a selected conversation as a new native chat, converts text and recorded tool turns, and retains stock IDs and source rows in `upstream-source.json`. Reimporting returns the existing native copy. For supported attachment bytes and workspace remapping, use [reviewed profile import](crates/library/README.md#import-a-reviewed-profile). Provider sign-ins stay behind. [Import behavior](crates/library/README.md#manual-hermes-import) · [Importer](crates/library/src/import.rs)

The native backup uses a versioned JSON archive. Restore creates detached chats with new IDs and keeps settings, memory, and queued work as recovery copies. Credentials and workspace files are not in the archive. [Native backup and restore](crates/library/src/native_backup.rs)

### Option: share the stock stores

This describes what sharing one profile with stock Hermes would take. A fault in Mercury could then damage the user's Hermes data, and a stock schema change could break Mercury, so it needs its own decision and opt-in. It would mean using the stock SQLite schemas, migrations, indexes, triggers, and persistence semantics, and preserving the profile files and their precedence. Stock Hermes would have to be able to reopen the same profile after Mercury has added history.

- Move the session catalog and transcripts from `mercury.db` to `state.db`. Preserve the existing stock IDs, lineage, message identities, archive/pin state, tool results, stored prompts, attachment references, and full-text search. Use stock runtime tables and transaction rules for admissions, execution receipts, interruption, and recovery. This replaces the separate running checkpoint and queue as active sources of truth.
- Move projects and workspace selection out of `mercury.db` into `projects.db`. Preserve stock project IDs, folders, and session associations through the stock workspace rules.
- Move profile settings from `agent-settings.json` to the stock `config.yaml` keys. Reuse the stock environment and credential locations, `SOUL.md`, and `memories/` Markdown files. Match the stock `cron/jobs.json` schema and behavior. Map the remaining Mercury JSON state for stock-backed features to the corresponding stock stores.

### Checks for that option

Before converting existing Mercury profiles, back up the original files and pause active writers. Match previously imported chats to their stock origins. Preserve Mercury-added turns and divergent branches, record ID collisions and unmapped fields, and verify the result before activating the stock stores. After cutover, retire the replaced JSON files as active state.

**Acceptance.** Open a disposable populated Hermes profile in Mercury, resume an existing session, complete a turn, and reopen that same profile in stock Hermes. Stock must find the new turn under the original session ID, including through search. Check attachments, projects, effective settings, prompt files, and ownership after restart. Separately migrate a populated Mercury profile twice and interrupt a migration before completion. Confirm recovery, stable mappings, and no duplicated messages, tool effects, or scheduled jobs. [Existing SQLite fixtures](crates/library/src/tests.rs)

## Windows observations

The runtime probes used stock v0.23.3 and Mercury's Windows proof build labeled `3d770ee` in the integration plan. That checkpoint was squashed and is not in this repository's history. The probes launched stock `hermes serve` and Mercury `gateway run` on loopback with fresh isolated profiles, recorded HTTP status codes and top-level JSON fields, and sent representative JSON-RPC requests. Two paired captures produced byte-identical summaries. The probe script and its captures are not checked in, so this table cannot be reproduced from the repository. [Mercury Windows proof build](ONE-GATEWAY-HERDR-PLAN.md#windows-x64-release-verification)

| Probe | Stock Hermes | Mercury proof build |
| --- | --- | --- |
| `GET /api/health` | HTTP 200 | HTTP 404. Mercury's `GET /health` returned HTTP 200. |
| `GET /api/status` | HTTP 200 with 40 top-level fields | HTTP 200 with 9 top-level fields |
| `GET /api/config` | HTTP 200 | HTTP 404 |
| `GET /api/sessions` after creating a session | HTTP 200 with `limit`, `offset`, `sessions`, `storage`, and `total` | HTTP 200 with the same top-level fields |
| Legacy WebSocket `session.list` and `session.history` | List returned `sessions`. History returned `count` and `messages` for a new chat. | Same top-level fields for the tested cases |
| Legacy WebSocket `session.create` | `info`, `message_count`, `messages`, `session_id`, `stored_session_id` | All five stock fields plus `messages_omitted`, `open_requests`, `pending_approval`, `running`, and `turn_started_at` |
| Legacy WebSocket `profiles.list` and `mcp.servers.list` | Both returned results | Both returned `-32601` on this build. The current source serves them to native sessions and answers `4001` to a legacy WebSocket. |

The unchanged stock Python gateway client also passed the approval, disconnect, reconnect, retry, and history fixture against this Windows build. It discovered the native owner, exercised a deterministic tool turn, and recovered a four-message history. [Stock client fixture](scripts/verify_stock_gateway_client.py)

Windows Application Control blocked Rust Anything v4.1.0 and a fresh local Mercury build. These runtime results apply to the checksum-verified proof build. A runtime replay against the audited Mercury revision is pending.

## Drop-in acceptance checks

1. **Launch and connect.** Run unchanged stock clients against Mercury's `gateway run`. Exercise private local discovery, `/health` listener liveness, published HTTPS sign-in and shutdown. Compare response fields and errors with the corresponding stock entry points.
2. **Open and migrate sessions.** Run the import and storage checks on populated stock profiles without changing them, and migrate existing Mercury JSON chats once. Verify history order and pagination across restart with unchanged stock client decoders. The [shared-store checks](#checks-for-that-option) apply only if that option is built.
3. **Run, approve, and recover turns.** Exercise busy rejection, explicit queueing, admission retries, approval after disconnect and cancellation. Verify retained receipt identity and ordered events during live replay. Exercise unknown outcomes and snapshot reconciliation at restart boundaries. [Gateway integration plan](ONE-GATEWAY-HERDR-PLAN.md#what-follows-the-first-demonstration)
4. **Exercise terminals and management APIs.** Run the existing stock browser-terminal and composer fixtures. Cover profile, project, group, MCP, plugin, and routine workflows using the stock method names and the appropriate client roles. [Browser-terminal fixture](scripts/verify_stock_browser_terminal.cjs) · [Composer fixture](scripts/verify_stock_composer_shell.py)
5. **Exercise headless callers.** Stock's opt-in OpenAI-compatible adapter serves `/v1/models`, Chat Completions, and Responses. Those routes are absent from the audited Mercury gateway router. For deployments that use this adapter, include the HTTP, SSE, response retrieval, and retry behaviors in the acceptance suite. [Stock API adapter](https://github.com/NousResearch/hermes-agent/blob/caafe5389ae585ef77387a962aee05b1bcf17029/gateway/platforms/api_server.py) · [Mercury router](crates/gateway/src/lib.rs)

[Rust Anything v4.1.0](https://github.com/erkamyaman/rust-anything/releases/tag/v4.1.0) is one option for recording and replay. It is a third-party binary published on 24 November 2026. Check the archive against the release's `SHA256SUMS` and run it on an approved, isolated runner without credentials. Use it to record deterministic CLI and HTTP cases against pinned stock Hermes, replay the reference against itself, and then replay against the matching Mercury package with `app replay --build`. Use the existing stock-client fixtures for WebSocket flows, approvals, and reconnection. [Rust Anything whole-app workflow](https://github.com/erkamyaman/rust-anything/blob/v4.1.0/docs/whole-apps.md)
