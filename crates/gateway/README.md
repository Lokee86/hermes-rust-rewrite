# Native Rust gateway

This crate runs the Rust `mercury_engine::Session::turn` over real HTTP and WebSocket transports. It does not spawn the Python gateway. It shares the desktop's `mercury-library` catalog and native SQLite history, configured providers, approved workspace tools and optional MCP adapter.

It implements a **scoped subset**, checked against the supplied Hermes upstream checkout's `apps/shared/src/gateway-contract.openrpc.json`, `tui_gateway/ws.py`, `tui_gateway/contracts/canonical_sessions.py`, and Desktop `canonical-protocol.ts`. The gateway owns chat execution and serves the native Desktop over its local owner connection. Its upstream compatibility covers the documented client surfaces.

## Run

From the workspace root:

```sh
cargo run -p mercury-gateway -- gateway run --port 8765
cargo run -p mercury-gateway -- gateway run --host 0.0.0.0 --allow-remote \
  --tls-cert ./gateway.pem --tls-key ./gateway-key.pem
```

`--data-dir PATH` selects the catalog; otherwise it uses `Session::default_dir()` (including `MERCURY_DATA_DIR`). `--host` accepts a loopback IP, or a non-loopback address when `--allow-remote` and `--tls-cert`/`--tls-key` are present. Remote mode requires TLS, `MERCURY_DASHBOARD_SESSION_TOKEN` or dashboard basic auth, and keeps the local owner token separate. Port `0` chooses a free port. The single startup JSON line contains the HTTP or HTTPS origin, the WS or WSS URL and the token file path. On Ctrl-C or SIGTERM, a single-profile gateway drains admitted work for up to 15 seconds and then has up to 25 seconds for teardown. Hosted mode has a 35-second teardown budget. A second signal skips any remaining drain and limits teardown to two seconds. Teardown deadline failures are reported to the supervisor. The certificate must cover every hostname or IP clients use; include the loopback address if the local control plane connects over TLS.

An occupied listen address fails the startup with the attempted address and the OS socket error. When a profile store's private control socket proves that one of its own Mercury owners holds the address, the error names that profile and its readiness state, for example `profile 'first' (state: ready, listening at http://127.0.0.1:8765)`, so a service can tell an existing owner from an unrelated process. The search covers up to 32 candidate homes in sorted path order—the selected home, the profile store root and named profiles in that store (including the store's named profiles when the selected home is the default profile)—with a 700 ms per-endpoint probe timeout; owners past that limit fall back to the plain occupied-address message. When the overlapping listener belongs to a shared `gateway host`, the error names the host instead and says that stopping or draining one of its profiles keeps that listener. An unrelated or unverifiable listener stays a plain occupied-address message, and a bind failure that is not an address conflict names the address without claiming a collision.

For a standalone gateway, a preferred saved profile endpoint takes precedence over `MERCURY_BASE_URL`, `MERCURY_MODEL` and `MERCURY_API_KEY`. An explicitly provisioned gateway owner starts with the provider supplied by its launcher. A native model choice can select a saved endpoint and group. The default Nous endpoint can use the profile's valid Portal login. A custom endpoint receives only its explicitly configured key. RPC snapshots keep credentials private.

Use the JSON-RPC methods `provider.get` and `provider.set` to read or replace the active provider. The API key is write-only. The provider store uses private file permissions. On a host without a usable OS credential store, treat the profile directory as a secret.

On a shared gateway, each mount reads provider modules from its own profile directory. A saved active endpoint takes precedence, including a saved disconnect. The reported source is `profile` for a saved endpoint or a profile-selected module and `environment` for the process fallback. A pending key change fails with `provider_changed` if the source changes while it waits, even when the provider values match. Read the current provider again before retrying.

The CLI creates a random, private `gateway.token` in the selected data directory. On Unix it requires mode `0600` for an existing token file. `--token-file PATH` selects another file; `MERCURY_GATEWAY_SERVER_TOKEN` supplies a token without writing it. An explicit token file takes precedence over the server environment setting. Tokens must contain 32–512 printable ASCII characters without spaces. The secret is never printed by the server.

### Docker deployment

Run `docker compose up --build -d` from the repository root. The gateway listens on loopback inside the container and stores profile data in the `gateway-data` volume. Use `docker compose exec gateway mercury-gateway gateway status` for readiness and `docker compose exec gateway mercury-gateway gateway drain` before an orderly stop.

The gateway generates its server token by default. To supply a server token, set `MERCURY_GATEWAY_SERVER_TOKEN` in the local, ignored `.env` file. Leave the variable unset for file-based token generation.

Publishing the default loopback listener can grant host processes local owner access on Docker platforms that collapse peer addresses to loopback. Leave ports unpublished for this configuration. For remote access, use a non-loopback bind with `--allow-remote`, mounted `--tls-cert` and `--tls-key` files, and the authentication settings in [Published gateway](#published-gateway). On Unix, use mode `0600` or `0440` for the key and give the gateway user permission to read it. Configure an HTTPS health check for that deployment.

### Shared profile listener

```sh
mercury-gateway gateway host --port 8765 --profile /existing/first-home --profile /existing/second-home
```

The host publishes a loopback listener and one startup result for each requested profile. Each ready profile has its own mounted API base, private control socket, profile lock, provider configuration and ticket store. The CLI uses the process provider defaults. Embedders can supply a separate `GatewayConfig` to each `GatewayHost::start_profile` call and stop one authority with `GatewayHost::stop_profile`. A startup error is reported for its own profile, and other profiles keep serving.

Use `owner::discover(home)` and `OwnerConnection::connect` for the native connection in either mode. `OwnerConnection::api_base_url` includes the profile mount for HTTP clients. Each mounted profile accepts its own local bearer and tickets. Published deployments use the standalone listener.

The private owner can mint a one-use native ticket with `OwnerConnection::mint_scoped`. Supply a `SessionGrant` with an actor, existing session IDs and explicit `Discover`, `Read`, `Submit` or `Control` permissions. `rpc.discover` reports the methods granted to that client. `Read` grants a session subscription. A client can submit or control work with those permissions alone, without subscribing to the transcript or events.

### Deployment status reports

A hosting supervisor can set `GATEWAY_STATUS_REPORT_URL` in the launch environment of the standalone default-profile owner. Supply an absolute HTTPS receiver URL with one `t` query parameter containing its bearer credential. The owner moves the credential into the Authorization header and preserves routing parameters. Treat the entire launch value as a secret. Setting it in a profile file has no effect. Both executable entry points remove it before launching workers.

The owner sends a version 1 beat immediately and then every 120 seconds with 10% jitter. The receiver can return `Report-Interval` on success (60–600 seconds), or `Retry-After` on HTTP 429 or 503 (up to 600 seconds). Authentication rejections back off from two minutes to one hour. A network failure or other server error gets one retry with the original sequence number and body. The sender refuses redirects. Owners using the same OS account and destination elect one sender across installations. On Linux the lock lives under the registered account home, independent of launch-specific home and XDG settings.

The report includes a per-start ID and sequence number, native readiness and bounded stock messaging platform states. An explicit profile drain sends one final `draining` beat when the receiver permits it, with a three-second deadline. Ordinary process shutdown cancels reporting. The upstream `goodbye` event describes a gateway suspending its own machine, which Mercury currently does not do. Named profiles and shared local listeners do not run a sender. [Upstream receiver fixtures](https://github.com/NousResearch/hermes-agent/tree/e39c86af8e84f3935c5cc5bc8dab8944c25cc06a/tests/fixtures/status_report/v1)

### Managed configuration

A profile's effective settings resolve in a fixed order: a local administrator pin in `managed/config.json` wins over the remote layer an optional management plugin installs in `managed/remote.json`, which wins over `agent-settings.json` and the typed defaults. Pins name one dotted setting leaf; a damaged layer or a pin the typed settings refuse is reported by document and key name and never carries a value. Every write surface refuses a pinned setting and names the source that pins it, and an edit under a pin leaves the operator's own stored value in place.

`mercury-gateway profile settings <name> [--key KEY] [--json]` reports every effective setting with the source that decides it. The opt-in `management` feature of this executable, enabled by building with `--features management`, adds `mercury-gateway management feed|refresh|disable|enable|install` for a fleet feed: `refresh` installs one profile's service pins, `disable` stops applying them without touching the operator's settings, and `install` hands a feed-named distribution to the registry. Without that feature the gateway works unchanged and installs nothing. [Managed configuration](../../docs/managed-configuration.md)

### Readiness and orderly restart

```sh
mercury-gateway gateway status --data-dir /existing/first-home
mercury-gateway gateway drain --data-dir /existing/first-home --grace-seconds 15
```

Status reports private readiness and any storage, configuration, disk or messaging conditions that need attention. The profile's `/health` reports `ready`, `draining` or `degraded`. A ready profile returns HTTP 200. Draining and degraded profiles return HTTP 503.

Each local readiness sample checks real profile storage and free space and keeps the provider, messaging and Telegram checks. On an unchanged profile the store probe reads only the catalog revision, lock file access and metadata for the sessions directory, database and write-ahead log. It validates the catalog and chat directories at startup and when those checks detect a change, and a failed probe drops that validation so repair revalidates before returning to `ready`. [Library storage probe](../../crates/library/README.md)

Messaging readiness checks live connections, saved connection settings and the recent ingress and delivery history used by `messaging.status`. If the observation fails, readiness reports a messaging error. The operator report includes ingress history, delivery attempts and adapter verification.

When a streamed reply fails to commit, the affected owner reports `degraded` even if the profile database is still readable. The private status groups unsaved replies by storage cause. It omits chat identifiers, prompts, reply text and database errors. Other chats can keep running. Inspect pending work in the affected chat before retrying because a tool may already have run.

The warning clears after the last affected chat for that cause is durably resolved or deleted. A replacement owner starts with fresh health observations and still reconciles interrupted work from the saved receipts. A delayed catalog update alone leaves the reply saved.

A prompt whose durable admission cannot be saved is refused with the same storage cause and recovery text, without the database message, and degrades the affected owner until a later admission succeeds or the chat is deleted. Another profile on the same listener keeps serving, and `session.search.rebuild` rebuilds the derived search index from the saved transcripts once storage recovers.

Drain fences new work for the selected profile while existing turns, approvals and committed deliveries settle. The grace period defaults to 15 seconds and can be set from 0 to 60 seconds. Repeating the request keeps the first deadline. The command succeeds after that owner releases the profile lock. A supervisor can then start the replacement. Other profiles on a shared listener keep serving.

### Run a supervised profile

Use the installed `mercury` executable (or substitute `mercury-gateway` on a headless install). Set `home` to an absolute, private profile directory. Configure the provider in that profile or in the service's environment, not in a command line. Stop any existing owner first. The service starts the owner directly on a loopback port chosen by the OS. No desktop, public endpoint or optional plugin is required.

**Linux, systemd user service:**

```sh
home="$HOME/.mercury"
mkdir -p "$HOME/.config/systemd/user"
mercury gateway service systemd --data-dir "$home" > "$HOME/.config/systemd/user/mercury-gateway.service"
systemctl --user daemon-reload
systemctl --user enable --now mercury-gateway.service
```

Startup waits for private readiness from the unit's main PID. To run without a login session, arrange user lingering with the system administrator. Use `systemctl --user stop mercury-gateway.service` before upgrading and `systemctl --user start mercury-gateway.service` afterwards.

**macOS, launchd user agent:**

```sh
home="$HOME/.mercury"
agent="$HOME/Library/LaunchAgents/mercury-gateway.plist"
mkdir -p "$HOME/Library/LaunchAgents"
mercury gateway service launchd --data-dir "$home" > "$agent"
plutil -lint "$agent"
launchctl bootstrap "gui/$(id -u)" "$agent"
mercury gateway service ready --data-dir "$home"
```

A LaunchAgent runs in the user's login session. `bootstrap` alone does not prove readiness. Use `launchctl bootout "gui/$(id -u)" "$agent"` before upgrading, then bootstrap and check readiness again. Regenerate definitions if the executable or profile moves. Use separate filenames per profile.

Both managers allow 90 seconds for SIGTERM drain and teardown. They relaunch after failure, not after a clean `gateway drain`. `gateway status` and `gateway service ready` use private discovery, independent of external status publication. Check the returned `pid` and `supervisor` when diagnosing an existing owner.

To request a supervised restart from a saved local chat, use its `session_id` as `session`:

```sh
mercury gateway restart --data-dir "$home" --session "$session"
mercury gateway service ready --data-dir "$home"
mercury gateway chat --data-dir "$home" --session "$session" --resume
```

The restart journal stays on this installation. Named-profile backups omit it, and restoring an older archive discards its restart receipts.

`restart` acknowledges the operation before the owner drains and exits nonzero to request relaunch. For long drains, retry the 30-second readiness check. The first local resume of that chat reports `payload.restart` with the same `operation_id` and a `completed` or `failed` state. A different manager, an unhealthy replacement or a replacement that died during startup cannot report success. If no owner returns, collect the failure after three minutes with `mercury gateway restart-result --data-dir "$home" --session "$session"`. This consumes the same result as resume. The profile's `gateway-restarts.sqlite3` stores at most 64 uncollected operations; subsequent requests prune entries 30 days past deadline. Output failures roll back collection. Consumers recovering from a crash between output and acknowledgement can deduplicate by operation ID.

For package validation without registering a service, use the
[isolated macOS service-role check](../../docs/local-runtime.md#check-a-packaged-service-role).
Its evidence table distinguishes a working app-bundle executable from clean-host,
logout and upgrade qualification.

### Chat and administration from a terminal

Gateway help follows the system language. To request Simplified or Traditional Chinese for one invocation, run `MERCURY_LANGUAGE=zh-Hans mercury gateway chat --help` or `MERCURY_LANGUAGE=zh-Hant mercury gateway chat --help` in a POSIX shell. Use `en` for English. The desktop language picker applies only to the desktop. Flags, protocol identifiers and machine-readable output retain the same spelling.

`gateway chat` and `gateway admin` connect to a running owner; they never start one. Use `--data-dir PATH` to select a local home, or `--profile NAME` to select a profile from its registry. Even from a named profile, `--profile default` selects the registry's default profile and `--profile research` selects its `research` profile. Use `--url URL` instead of a local selector to connect to a deployment. With no selector, `MERCURY_GATEWAY_URL` selects the deployment if configured; otherwise the client uses the current local home. A deployment accepts `--token-file PATH` and, for a private CA, `--tls-ca PATH`.

```sh
mercury-gateway gateway chat --data-dir "$home" --profile research --title 'Clock check' 'What time is it?'
mercury-gateway gateway chat --data-dir "$home" --profile research --session "$sid" --resume --after "$seq" --epoch "$epoch"
```

For an interactive terminal, start the profile owner and run the first command below. The second command reads one message from a pipe. Place the mode flag before any chat options.

```sh
mercury-gateway gateway chat --data-dir "$home" --profile research --interactive
printf '%s' 'Summarize the project' | mercury-gateway gateway chat --data-dir "$home" --profile research --stdin
```

| Interactive input | Owner operation |
| --- | --- |
| `:help`, `:complete /he`, `/help` | Show available controls, complete a prefix, or run the owner's slash command. The owner supplies the current inventory. |
| `:sessions`, `:sessions more`, `:attach ID`, `:new`, `:branch TITLE` | List saved chats in this profile, show the next page, resume one, create one, or continue in a copy of the attached chat. After reconnecting or changing chats, start again with `:sessions`. |
| `:status`, `:reconnect`, `:quit` | Read the current transcript and pending work, open a fresh connection to the same chat, or detach. Reconnect never repeats a message or decision. |
| `:once ID`, `:deny ID`, `:cancel ADMISSION`, `:resolve ADMISSION` | Answer a displayed prompt using its execution generation, cancel a specific admission, or mark an `unknown` admission from the latest `:status` interrupted at its execution generation. |
| `:rewind TURN_ID`, `:rewind 0`, `:confirm` | Preview keeping history through a displayed turn or clearing it. Confirming submits the preview's revision, generation and owner epoch. |

Resolving one admission can settle every unknown member of the same execution, as described in [Waiting input runs as one turn](#waiting-input-runs-as-one-turn). Check possible external effects for all of them first.

To start attached, use `--interactive --session ID`. Each plain line sends one message. When standard input or output is redirected, interactive mode writes JSON Lines. A recoverable command error produces a `chat.error` record. End input or send `:quit` to detach.

With both input and output on a terminal, each approval starts on a new line. Read the tool, request, command and remaining review fields before responding. The terminal prints the available commands with the current prompt ID, such as `:deny ID` or `:once ID`. After a disconnect, use `:reconnect` to read the current transcript and any outstanding approvals. Reconnect never resends your last message or decision.

One-shot `--stdin` reads a single nonblank UTF-8 message of at most 256 KiB, preserving newlines. Standard output carries JSON Lines with a `type` and `session_id`. Match `prompt.accepted` to `message.complete` by `admission_id`. A successful command exits zero. A permission refusal, connection failure or cancelled live turn exits nonzero and writes a JSON error to standard error. Read `error.stage` and, when present, `error.code` and `error.reason`. Standard output can already contain the accepted admission and earlier events.

Save the `session_id` and the last `seq` and `replay_epoch` you received. Closing the terminal disconnects the viewer; it does not cancel the turn. `--resume` never resubmits the prompt. With a valid cursor it prints missed events without repeating the transcript. Omit the cursor for the current transcript; if the owner can no longer replay a cursor, the client recovers from a full snapshot. Sending a follow-up or answering an approval does not print old messages again. To answer a pending approval, use its prompt ID and execution generation:

```sh
mercury-gateway gateway chat --data-dir "$home" --profile research --session "$sid" \
  --respond "$prompt_id" --generation "$generation" --choice deny
```

After a peer hands a chat back to its native owner, use the `generation` from the handback receipt for your next message. This is the route generation, not the execution generation used to answer an approval:

```sh
mercury-gateway gateway chat --data-dir "$home" --profile research --session "$sid" \
  --expected-route-generation "$route_generation" 'Continue the review.'
```

If the owner returns `stale_route`, the message was not admitted. The CLI does not resend it. Check the current route with `session.route` as the private native owner before deciding whether to send again. A session-scoped credential remains bound to the generation at which it was issued; this option does not change that binding.

When you send a message to a group and the round starts, chat follows the replies in order through the last bot, not just the first `message.complete`. To reconnect, resume the session with its cursor. If an interrupted bot is put back in the queue, a session resume follows the active work rather than reopening the old round.

Administration prints the owner's JSON reply. Use `commands`, `resolve`, or `complete` to discover commands. Pass an existing `session_id` in `--params` to see what's available in that chat, including with `command '/help title'`; omit it for profile-level discovery. The owner decides whether a command can run. The `profiles`, `settings`, `sessions`, and `routines` groups expose supported actions; `sessions list` defaults to stored sessions, including ones not loaded by the running owner. For example:

```sh
mercury-gateway gateway admin --data-dir "$home" --profile research settings show
mercury-gateway gateway admin --data-dir "$home" --profile research sessions list
mercury-gateway gateway admin --data-dir "$home" --profile research resolve title --params "{\"session_id\":\"$sid\"}"
mercury-gateway gateway admin --data-dir "$home" --profile research command '/title Clock notes' --params "{\"session_id\":\"$sid\"}"
mercury-gateway gateway admin --url https://gateway.example.com --token-file "$token_file" routines list
```

Use `gateway admin --help` for available actions and `gateway chat --help` for chat options. `mercury-gateway`, `mercury-cliproxyapi-gateway`, and `mercury gateway` return a nonzero exit status and print a JSON error on stderr when chat or administration fails. Connection failures identify the startup stage; an RPC refusal preserves the owner's code and data.

For an interactive Windows terminal, use `mercury-gateway.exe`. The release `Mercury.exe` is a GUI application; when invoking its `gateway` role from a script, capture or redirect stdout and stderr.

### Provider credentials on a headless profile

Check the running profile's storage policy before saving a key. Supply a private file or a secret manager's output through standard input. The key stays out of the command arguments, shell history and process environment.

```sh
mercury-gateway admin --data-dir "$home" --profile research settings credentials status
mercury-gateway admin --data-dir "$home" --profile research settings credentials save active --key-stdin < "$key_file"
mercury-gateway admin --data-dir "$home" --profile research settings provider get
```

`status` calls `setup.status`. Check `credentials.storage` for `system_store` or `owner_only_files`. In the latter case, read `credentials.reason` and protect the profile directory. If the system store is unavailable, restore access, restart the owner and check again before saving.

Use `active` for the current provider or supply a saved endpoint ID. Redirect one UTF-8 key of up to 4,096 bytes, optionally followed by LF or CRLF. The command reads through end of input and refuses interactive entry. It uses `model.save_key` and returns the owner's storage result. Repeat the save to rotate the key. The owner keeps its own copy under the reported policy. Changing the input file alone has no effect.

To remove the saved credential, run `mercury-gateway admin --data-dir "$home" --profile research settings credentials disconnect active`. This calls `model.disconnect` for that profile. Revoke the key at the provider separately if needed.

Saving and disconnecting require a local owner. Use `--data-dir` or `--profile` to select it when `MERCURY_GATEWAY_URL` is set. Remote connections can check status.

### Import local session history

Use the [local importer](src/owner/cli/import_sessions.rs) to copy all conversations from a selected history file. Both launchers run it without starting a gateway or contacting a model.

```sh
mercury-gateway import-sessions --all "/path/to/state.db" --data-dir "/path/to/mercury-profile" --json
mercury gateway import-sessions --all "/path/to/state.db" --project PROJECT_ID
```

Omit `--data-dir` to use the current local profile. New copies go into the specified existing project or into chats without a workspace. The command leaves existing copies and the active chat alone. See the [snapshot and conversion limits](../library/README.md#manual-hermes-import).

Keep the source and its SQLite sidecars (`-wal`, `-shm`, `-journal`) separate from the destination profile’s `mercury.db`, its sidecars and its setup lock (`.setup`). The importer checks file identities before opening the destination, including hard links and other aliases. This protects committed conversations that exist only in the source WAL. A separate file such as `mercury.db-wal.backup` is safe to select. If a destination folder does not exist yet, give its direct path without `..`.

With `--json` a completed batch prints `imported`, `already_imported`, `failed`, `first_failure` and `warnings`. Any failed conversation makes the command exit nonzero after printing the report. Fix the source or destination problem and repeat the command to retry. An unreadable database fails before the batch begins.

### Import a reviewed Hermes profile

Use `import-profile` when moving supported projects, attachments, persona, memory,
settings, skills and routines as well as history. Both installed launchers expose
this local command without starting a gateway, model or messaging connection.
Keep Hermes closed while reviewing and importing. The source and destination
must be separate folders, with neither inside the other.

```sh
mercury-gateway import-profile preview --source "/path/to/hermes-profile" --data-dir "/path/to/mercury-profile" --plan "/path/to/review.json" --json
mercury gateway import-profile apply --plan "/path/to/review.json" --data-dir "/path/to/mercury-profile" --review REVIEW_ID --json
```

Preview writes a **new** review file outside both profiles (owner read/write only on Unix). It does not open or
create the destination. Inspect `plan.source`, `plan.destination`,
`plan.preview.items` and `plan.workspaces` in that file. Items explain what is
preserved, transformed, skipped or requires sign-in; no credential values are
included. The JSON output includes the same plan and its `review_id`. Replace
`REVIEW_ID` with the complete ID of the plan you inspected. Apply requires both
that ID and the explicit matching `--data-dir`; it never guesses a destination.

For a missing workspace, add `--workspace "/old/folder" "/existing/local/folder"`
to **preview**. Repeat it for other missing workspaces. The saved plan binds those
replacements to their resolved local folders. Inspect the new plan before applying
it. Changing a source, plan, destination or replacement requires another preview
and a new review file. The [library's conversion limits](../library/README.md#preview-a-whole-hermes-profile)
still apply. Preview fingerprints database contents, routine definitions and skill
files as well as the library's attachment and profile-text digests.

Success exits 0. Invalid arguments, stale reviews and import failures exit nonzero.
An apply failure may leave completed chats and projects in the destination; inspect
the error, fix the destination problem and retry the **same** apply command. Keep
the source snapshot in the same folder. Existing chats, their edits and copied
attachments are reused. If you change the source to fix a problem, preview again.
A successful apply prints project and conversation counts, skill reviews, paused
routines and pending actions; `--json` includes native chat IDs and per-chat
warnings and skill review IDs. Skills stay in review, routines stay paused and accounts require normal
sign-in. Inspect pending actions before using the imported work. See
[whole-profile recovery](../../docs/local-runtime.md#recover-a-whole-profile-import).

### Install and update a profile distribution

`profile install` and `profile update` work on the profile store before any gateway starts, so they need no running owner. `profile show` prints the distribution a profile came from.

Use a repository address without embedded credentials, a query or a fragment. Use a Git credential helper or SSH agent for private repositories. If an older profile records credentials in `source`, remove them from its `distribution.yaml` and rotate them before running `profile show` or `profile update`. Mercury leaves the original file untouched when it refuses the address.

```sh
mercury-gateway profile install github.com/acme/research-bot --name research
mercury-gateway profile update research --json
mercury-gateway profile show research
```

Install accepts a git URL (`github.com/owner/repo`, `https://`, `git@`, `ssh://`, `file://`) or a directory whose root holds `distribution.yaml`, and `--name` installs the same distribution under a second profile. Update re-stages the source the profile recorded and refreshes only the distribution-owned paths: the profile keeps its settings, skills, sessions, memories and credential stores, and `config.yaml` is kept unless `--force-config` is given. `--data-dir PATH` selects a store other than the current profile, and `--json` prints the report or the manifest. The ownership table is in the [library reference](../library/README.md#install-a-profile-distribution).

## Connect

Native clients first send authenticated `POST /api/auth/ws-ticket`, using either `Authorization: Bearer <gateway token>` or `X-Hermes-Session-Token: <gateway token>`. The reply is `{"ticket":"…","ttl_seconds":30}` with `Cache-Control: no-store`.

Then open `/api/ws?native_dial=1` with both WebSocket subprotocols:

```text
hermes-gateway-v1
hermes-gateway-ticket.<ticket>
```

The server selects only `hermes-gateway-v1`. Tickets expire after 30 seconds and are atomically consumed once. Reconnects require a fresh ticket. A canonical socket must create or resume a session before controlling it. Native-mode sockets never accept the reusable token in place of a ticket.

For legacy JSON-RPC clients, open `/api/ws?ticket=<fresh ticket>` without `native_dial`, or send the token in the upgrade's bearer/session-token header. The legacy `?token=` path is also supported for existing clients; prefer a one-use ticket so the reusable credential does not enter a URL.

Hermes Mobile can use the deployment token to request a ticket and open the legacy socket. Before opening a chat, Hermes Mobile can also use the local gateway token directly to discover the current profile with `profiles.list`. On this connection `groups.capabilities` reports an empty method list. Neither probe grants group access or profile management. With an owner ticket the client can list saved chats and projects and run `/status` on an attached chat. The command catalog uses a map for `skills`. Transcript rows include `api_content: null` so clients can decode the row without exposing provider replay data.

The owner can read the current profile's inventories with `GET /api/skills`, `GET /api/cron/jobs`, `GET /api/mcp/servers`, `GET /api/providers` and `GET /api/plugins`. These routes provide listings only. They do not load Python device plugins or pair phones. The skills inventory identifies built-ins as `bundled`, local documents as `agent`, plugin skills as `external`, and other installed catalog entries as `hub`. It returns zero recorded uses because the catalog has no usage counter.

Stock Hermes Desktop reads the connected Mercury profile's provider readiness through authenticated legacy calls to `setup.status` and `setup.runtime_check` before opening its first chat. The `onboarding.state` probe is available to unscoped profile clients and reports that the stock onboarding run is inactive. Configure a model provider in Mercury before attaching Desktop.

A full profile owner on a legacy socket can use `/status` and `/compact` (an alias for `/compress`) on an attached chat. Compaction uses the chat’s selected model and requires an idle conversation. Cache keep-alive and private commands retain their existing authority requirements.

The first frame has method `event`, type `gateway.ready`, a replay epoch, heartbeat support and a `session_authority` flag for the connection. When `provider.set` changes this profile's provider record (its kind, endpoint, credential or route), every socket on the profile receives `model_catalog.changed` with an empty payload, and a client that shows a model list re-reads it; the payload names nothing a client must trust. An actual key save or disconnect for the active provider or an endpoint shown in the catalog also announces the change. Repeating the same write or moving only the selected model leaves the catalog unchanged. `gateway.ready` keeps advertising `change_events: false` because Mercury does not broadcast the pet, cron and session change set that flag promises, so a client keeps its own polling backstop. `runtime.describe` reports the profile, instance, authority epoch, supported creation parameters and runtime capabilities, including `rust-engine-subset-v1`. `rpc.discover` lists registered methods. Calls enforce their own transport, session attachment and private owner requirements. `gateway.ping` responds throughout a running turn, including approval waits.

Private local discovery advertises `session-authority-v1` for the running owner. Identify, profile resolution, ticket minting and `runtime.describe` share the same profile, instance and persistent authority epoch. The epoch advances on owner restart. The private control socket mints interactive WebSocket tickets scoped to its profile.

`GET /health` reports listener liveness after checking the request boundary. Provider, messaging and session availability follow their own state and error responses.

Mobile history rows include nullable provider fields so clients can decode the transcript without exposing private replay data. Session listings include metered call and token counts. Unavailable billing metadata and USD costs are null.

The listener binds to loopback over HTTP by default. Local routes require the listener's Host and accept an absent Origin, the matching loopback HTTP or HTTPS origin, `file://`, or `app://hermes`. Requests for the local authority carrying forwarding headers are refused. Passing `--tls-cert` and `--tls-key` serves HTTPS and WSS on loopback as well.

`--allow-remote` permits a non-loopback host and requires TLS. Remote peers never receive the local owner authority: they must use the deployment token or a password-derived session, and a supplied Origin must match the Host they addressed. Remote starts require a remote credential. There is no plaintext remote transport and no insecure-client opt-out.

A direct local profile owner can create a Mobile/Bot Mode chat with `follow_profile_config` set to true. A visible chat becomes the active conversation; with `hidden` also set to true the chat stays hidden and leaves the active visible conversation selected. Both resolve the profile route on open instead of pinning a saved endpoint or group, and reject explicit model, provider and generation overrides. A hidden chat requires `follow_profile_config`.

### Published gateway

After browser sign-in, the gateway shows the profiles listed by `/api/profiles` to confirmed full-profile accounts and waits for that initial choice (or its unavailable fallback) before listing or accepting chat input; it then lists the current profile’s active conversations. Choose a profile from that list (a published standalone listener serves its configured profile); later requests carry that `profile` parameter. Drafts and staged attachments are kept per profile and conversation; a draft and active run created during the unavailable-profile fallback adopt the confirmed default profile when the list recovers, including event and reconnect guards. Select a title to read the latest 50 messages. **Earlier messages** loads the preceding page, **Refresh** reloads the list and **Sign out** ends the browser session, clears the page's loaded content and revokes its tickets. The page uses the existing session and history endpoints under the configured mount prefix. With full-profile access, choose **New conversation** or open an existing chat and send a text message or attach files. **Attach file** uploads each chosen file to `/api/chat/file-upload`, stages it in the conversation with `file.attach` over a one-use WebSocket ticket, and submits the staged path with the turn. The page streams replies and tool previews, shows the final run receipt and reloads saved history. It reconnects to the admitted run after an interruption. For an unconfirmed send, **Retry** uses the same submission ID while the text and staged attachments are unchanged. Editing the text or replacing an attachment starts a new submission. Drafts survive switching conversations and refreshing the list in the same page. Reloading the page clears them. When a turn requests approval or a clarification, the page shows the tool name, command or question and settles it with **Approve once**, **Deny** or **Answer** through the run's admission; a signed-in account that is refused for that approval sees the refusal instead.

Each **Remove** button names its file for screen readers. Removing a file moves keyboard focus to the next file, the previous file at the end of the list, or the file picker when the list is empty. A pending approval or answer keeps its button focused through a retry. A reconnect preserves the draft and selection for the same question. A replacement question starts empty. When a control closes, focus moves to the next prompt heading or back to the composer only if focus was still inside the closed control.

An enrolled profile owner can also [create a prompt routine for the Inbox](#profile-inbox-consumer-contract) in the browser. Use Desktop to change, pause or delete a routine.

Set `webapp.public_url` in the selected profile's `config.yaml` (or set `MERCURY_DASHBOARD_PUBLIC_URL`) to the HTTPS address clients use, including a mount prefix if needed. Serve TLS directly with `--tls-cert`/`--tls-key`, or terminate it at a reverse proxy that preserves the public Host and strips the configured mount prefix. Requests from a browser must use the configured HTTPS origin. Forwarding headers do not establish an authority.

Configure at least one remote credential.

- Mercury OAuth uses the project's Google Desktop registration. Release builds take the shared public ID from the `MERCURY_GOOGLE_DESKTOP_CLIENT_ID` build variable. A deployment can supply that ID at gateway startup. Supply `MERCURY_GOOGLE_DESKTOP_CLIENT_SECRET` through the gateway process environment if the registration requires it for code exchange. Enrol the owner from the local Desktop gateway settings before using published sign-in.
- `MERCURY_DASHBOARD_SESSION_TOKEN` provisions the stock deployment credential, either a literal token or `file:PATH`. In both local and remote mode, use 32–512 printable ASCII characters without spaces. On Unix, restrict the token file to its owner (`chmod 600`). Authenticate HTTP requests with a bearer or the `X-Hermes-Session-Token` header. The deployment credential is independent of the private local owner token. `dashboard.session_token_auth.enabled: false` disables it.
- `dashboard.basic_auth.username` plus `password_hash` accepts the stock `scrypt$n$r$p$salt$hash` format. The corresponding `MERCURY_DASHBOARD_BASIC_AUTH_*` environment variables and the stock plaintext `password` setting are also supported. Sign in through `/login` for a secure browser session or through the native PKCE flow for bearer credentials. Sessions issued by the password provider expire when the gateway restarts.

Supply the password through redirected standard input when configuring a published listener.

```sh
mercury-gateway gateway password --data-dir /path/to/profile --username operator --password-stdin < /path/to/private-password-file
```

Restart the standalone listener for the selected profile. To rotate its password, supply the new value and omit `--username` to keep the current name. The command writes a salted scrypt hash. If the deployment supplies sign-in credentials in the environment, update them at their source. A profile mounted on a shared local listener accepts private tickets and has no published password to rotate.

After authenticating, read `/api/profiles` or `/api/profiles/active` to identify the listener's configured profile. A row reports `distribution_name`, `distribution_version` and `distribution_source` for a profile installed from a [distribution](../library/README.md#install-a-profile-distribution), and `null` for one built by hand. Session lists are available at `/api/sessions`, `/api/profiles/sessions`, and `/api/profiles/sessions/sidebar`. Each list or sidebar request reads one validated catalog snapshot for its projects and chats. `GET /api/sessions/{id}/messages` uses the canonical transcript projection. Its default is the latest 500 rows, ordered chronologically within the page. Use `order=latest` and `offset` to page backward, or use an explicit `limit` with the default oldest-first paging. A `latest` page also returns `has_more` and a `next_cursor`; send that cursor back as `before_cursor` to read the page before it, which keeps its place while messages are appended.

Add `tool_preview_chars=N` to preview long tool results. Plain text keeps the first N characters. For recognized JSON results, the gateway shortens text fields inside the object and preserves status and paging metadata. When both `stdout` and `stderr` are present they share the text budget. Structured cards and plugin results needed by an assistant's `MEDIA:` reply stay whole, even across pages.

A shortened row carries `content_truncated`, `content_chars` and `content_bytes` for the original result. For **Show all** or **Copy**, fetch `GET /api/sessions/{id}/messages/{row_id}` with the same profile. The response's `message` contains the full stored row. The same session permissions apply, and a missing or hidden row returns 404. Use the returned row ID, which can have gaps after a rewind. Mercury records the number of removed rows on each new rewind so a later turn cannot reuse their IDs. Earlier saved rewinds keep their existing numbering.

Mint a one-use ticket with authenticated `POST /api/auth/ws-ticket`. Browser and Desktop clients can dial with `?ticket=...`. Android-style clients can offer both WebSocket subprotocols without an Origin. Terminal tickets use `POST /api/webapp/socket-ticket?socket=host-terminal` and are redeemed only on the terminal route. Remote upgrades use a remote ticket, including when the underlying peer is a local proxy.

Stock Hermes Desktop's **Session token** mode can connect to the configured published HTTPS host using the deployment token in `/api/ws?token=…`. This compatibility path requires the legacy WebSocket, the `file://` origin, and the query token as the sole explicit gateway credential. It grants the same remote profile access as a ticket minted with that deployment token.

A published native socket can create, attach to, and control sessions according to its grants. Most profile RPCs require the native protocol. Live turn controls apply to the session attached to that socket. The role requirements below cover the private profile client and scoped Teams members. [Profile method gates](src/methods.rs) · [Gateway dispatch](src/lib.rs)

### Optional inbound Chat Completions and Responses

The single-profile gateway can load the [stock OpenAI plugin](../plugins/openai/README.md). The [Desktop package scripts](../plugins/openai/README.md#enable-serving-in-a-packaged-application) include the adapter. Source builds of the standalone gateway require the `openai-server` feature. In both cases pass `--openai-server` as the first listener argument for the selected profile. Outbound model calls and native clients work independently.

```sh
cargo run --locked -p mercury-gateway --features openai-server --bin mercury-gateway -- --openai-server --host 127.0.0.1 --data-dir /path/to/profile
```

The gateway authenticates the request, enforces body and attachment limits, checks session ownership and records submission identities. Only a full profile credential can use these routes. The plugin maps Chat Completions and Responses to native admissions and observes their receipts. A dropped stream leaves the turn running. Keep the same `Idempotency-Key` when retrying.

Foreground calls run unattended. A Responses request with `background: true` may wait for a native tool approval. Use the session and admission in the response’s `mercury` field with the [HTTP runs](#http-runs) routes below. Only the owner can resolve a current request for its execution generation. The compatibility routes accept no approval or tool result from the client.

### HTTP runs

Use the profile's authenticated HTTP base and an existing session ID. A run uses the same admission receipt as `prompt.submit` on the WebSocket.

| Request | Body or query | Result |
| --- | --- | --- |
| `POST /api/sessions/{session_id}/runs` | `text`, `submission_id`, and optional `queued`, `attachments`, or a complete `expected_instance_id` / `expected_revision` / `expected_generation` fence | Native receipt. A matching submission ID returns the existing admission. |
| `GET /api/sessions/{session_id}/runs/{admission_id}` | Optional `last_sequence` and `replay_epoch` | `receipt`, `events`, `open_requests`, and the next cursor. Events are limited to the selected run. |
| `POST /api/sessions/{session_id}/runs/{admission_id}/approvals/{prompt_id}` | `choice` (`once` or `deny`) and `execution_generation` | Settles the pending tool approval for that run. |
| `POST /api/sessions/{session_id}/runs/{admission_id}/clarifications/{prompt_id}` | `answer` and `execution_generation` | Answers the pending clarification for that run. |

Follow a run by polling with the returned `latest_seq` as the next `last_sequence` and carrying forward `replay_epoch`. Other turns can leave gaps in the session sequence. If `snapshot_required` is true, rebuild the local view from the returned receipt, open requests, and active transcript in `messages`, then resume from the returned cursor. The terminal receipt includes the committed result and survives an owner restart within the native ledger's retention window.

The mounted listener selects the profile. Each request uses the existing full-profile HTTP credentials for that listener. Replaying a submission against the same session preserves its admission ID. A stale approval or clarification returns HTTP 409 and the native error reason. During drain, new work receives HTTP 503 and pending decisions remain available through their original run addresses.

#### Public API sessions and live runs

These routes use the same mounted gateway, authentication, admission ledger and scheduler. They are available without enabling a model compatibility server. Use the profile's API base and send the bearer credential in the authorization header. A team member credential cannot use full-profile run routes.

1. Send `POST /v1/runs` with `{"input":"Summarize the meeting"}`. The response includes `run_id`, `session_id` and `admission_id`. Use a fresh `Idempotency-Key` of 1 to 255 visible ASCII characters for each logical request. A matching retry returns HTTP 202 and `Idempotency-Replayed: true`. Changing the input, target or queue option returns HTTP 409. Keep keys unique even after a run settles. The profile database retains recent key bindings for a day and the session may retain its native submission identity longer.
2. To continue, include the returned `session_id` in a fresh submission. Use `"queued":true` or `"if_busy":"queue"` to wait behind an active turn. Omitting both rejects a busy session with HTTP 409. When both fields are present, `"if_busy":"queue"` takes precedence over an explicit `"queued":false`. Create an empty session with `POST /api/sessions` and `{}` or `{"title":"Planning"}`. This operation also accepts a retry key. Use `GET /api/sessions/{id}` to reopen the metadata and the existing `/messages` endpoint for history. Public run submissions and metadata reads require a session created by that API identity. To work with a Desktop conversation, use the native session routes above. Caller-supplied history, instructions and provider overrides are unsupported.
3. Poll `GET /v1/runs/{run_id}` for the receipt, pending controls, output and error. To stream, use `GET /v1/runs/{run_id}/events` or append `/events` to the native run URL. While the client reads an active run, live session events wake the stream as they are published. A periodic check covers queued runs, quiet receipt changes and credential expiry. Each server-sent event has a type, JSON data and an opaque ID. Save the ID after processing the event and reconnect with that value in `Last-Event-ID` or the `cursor` query parameter. A cursor belongs to one run. A replay gap produces `run.snapshot` with the active messages and pending controls. Tool arguments and result text in that snapshot use the same credential redaction and 500-character previews as live tool events. Call IDs, ordinary assistant text and pending controls remain available. Replace the local view before continuing. A settled run ends with the same receipt as polling, even after owner restart. Reconnecting with the final ID returns HTTP 204.
4. Send `POST /v1/runs/{run_id}/approval` with the offered prompt ID as `request_id`, its `execution_generation` and `choice` of `once` or `deny`. Send `POST /v1/runs/{run_id}/clarify` with the current `request_id`, generation and `answer`. On HTTP 409 refresh the controls before acting. Use `POST /v1/runs/{run_id}/stop` or append `/stop` to the native run URL to cancel only that admission. Poll until settled. A stopped active turn can finish as interrupted. A cancelled queued turn never starts.

A recovered started admission can have an unknown effect. Polling reports `status:"unknown"`, distinct from terminal interruption, cancellation or failure. Its event stream stays open for reconciliation and does not send a terminal `run.interrupted` event while the receipt is unknown. After a replay gap it sends a `run.snapshot` carrying the same receipt and recovery information. Later work remains blocked by the native authority. Never submit the prompt again to recover its result.

Mercury does not expose Hermes 1.1.2's `/resolve-unknown` HTTP control: discovery reports `features.run_unknown_resolution:false`. An unknown run includes a `recovery` object naming the existing native `prompt.resolve_unknown` method and the exact session, admission and execution generation. The profile's authorized native controller must first inspect possible external effects and then resolve that receipt. For example, run `mercury gateway chat --interactive --session SESSION_ID`, check `:status`, and use `:resolve ADMISSION_ID` after reconciliation. The CLI refreshes and fences the current generation. A successful acknowledgement records terminal `interrupted` with `receipt.result.unknown_execution:true`; the stream then emits `run.interrupted` and the next eligible turn can run. Retrying that native resolution with the same generation returns the existing receipt. See [recover a chat without resending](../../docs/local-runtime.md#recover-a-chat-without-resending) for controller requirements. The HTTP discovery and projection tests establish this supported subset; they do not qualify an unmodified upstream client or a packaged crash-and-marker scenario.

Treat `run_id` and event cursors as opaque. The profile scope in a new handle uses a digest so a run URL does not contain the local profile path. A saved run URL, retry key or event cursor from an earlier release still resolves on the original profile. Save the new handle and cursor from the response. Older links may reveal a local path when decoded, so keep them out of shared logs.

##### Busy sessions

Mercury supports the queue choice from Hermes 1.1.2's `if_busy` contract. It does not implement that client's default queueing, automatic steering, interruption on submit, durable `delivery` classification or queued-only `/cancel` route. `if_busy: "steer"` and `if_busy: "interrupt"` return HTTP 400 with `unsupported_if_busy`, even on an idle session; any other string returns `invalid_if_busy` (other non-null types return `invalid_params`; null is treated as omitted). These errors occur before session creation or key reservation. A changed `if_busy` value conflicts with an admitted request's retry key. Use `/stop` with the exact run ID to stop or withdraw that admission; it may stop active work if a queued run has already started. Do not use it when only withdrawal is intended. Discovery reports `run_queue:true` and `features.run_if_busy`, `features.run_cancel` and `features.run_steer` as false so clients do not assume the complete upstream controls. The deterministic HTTP tests cover busy rejection, queueing, refusal before admission and cancelling a queued run while its predecessor waits for approval; they do not qualify an unmodified Hermes client.

#### Discovery and scheduled jobs

`GET /v1/capabilities`, `GET /v1/skills` and `GET /v1/toolsets` report the connected profile's capabilities, enabled skill metadata and toolset settings. Capabilities include `approval_mode` and `tool_policy_enforceable` (true only in manual approval mode, when every tool can reach the approval boundary). Workspace-specific skill files stay outside the profile list.

Profile operators can inspect `GET /api/jobs` and `GET /api/jobs/{id}`. A change through these job routes requires the local owner token and a fresh `X-Mercury-Job-Ticket` from `OwnerConnection::job_ticket()` on the private control socket. A ticket lasts 30 seconds, works once on that profile and cannot open a WebSocket. Use the owner's local API base and refuse redirects.

| Request | Behavior |
| --- | --- |
| `POST /api/jobs` | Supply `prompt`, `schedule`, and optional `name`, `timezone`, `repeat` or `paused`. This creates a local prompt job. Do not retry creation automatically. Inspect the job list after a lost reply. |
| `POST /api/jobs/{id}/pause` or `/resume` | Suspend or resume future firings. |
| `POST /api/jobs/{id}/run` | Fire once. Repeat the same `Idempotency-Key` with a new private ticket to recover that firing. |
| `DELETE /api/jobs/{id}` | Remove the definition and request cancellation of its active firings. |

#### Python SDK and batch workloads

A thin supported client library and resumable batch runner are available in [`clients/python`](../../clients/python). The client uses standard library HTTP requests to drive public session runs, server-sent events, approvals, cancellation, and tool discovery without embedding the agent runtime.

Install the client package:

```bash
pip install clients/python
```

1. Use `MercuryClient` to start runs, stream SSE frames, resolve approvals or clarifications, and cancel turns over `POST /v1/runs`, `GET /v1/runs/{id}/events`, and `POST /v1/runs/{id}/stop`.
2. Use `BatchRunner` or the `mercury-batch` CLI to process JSONL prompt datasets into ShareGPT-format trajectories (`data/<run_name>/trajectories.jsonl`), with checkpoint resumption (`checkpoint.json`), single-retention deduplication of completed prompts, failure reason capture, and normalized trajectory reproducibility (`--normalize`).
3. Tool restrictions follow each target profile's settings (such as `agent-settings.json`). Multiple batch workloads targeting different profiles execute concurrently and write their outputs separately.

### Named MCP servers

Choose a server name without `__` or a trailing underscore. Mercury reserves `__` to separate the server name from each tool name. Pass `config.tools` when adding a named server to limit its tools independently of other entries at the same URL. The default `mcp` server and entries without an explicit filter continue to use the URL policy. Removing a server invalidates its pending sign-ins, even if you add the same name and URL again.

The private local gateway client can add, remove, and update a named HTTP MCP server with `mcp.servers.add`, `mcp.servers.remove`, and `mcp.servers.set_api_key`. Use `mcp.servers.list` to inspect the configuration and `mcp.servers.test` to verify the saved connection.

Use `mcp.servers.status` for the saved connector state without network activity. `mcp.servers.test` creates a fresh connection to the named, enabled profile server and reports its tool list. A disabled server is never probed. Plugin server status is visible, and its tools connect during turns through the plugin runtime.

Use `mcp.servers.oauth.start` with the client's loopback callback URL, open the returned authorization URL, then relay the code and state with `mcp.servers.oauth.callback`. Use `mcp.servers.oauth.poll` to check the result or `mcp.servers.oauth.cancel` to abandon a pending login. The gateway stores the access token as the server's sealed credential after a successful exchange. Pending logins expire after 15 minutes and must be restarted after a gateway restart. Sign in again to replace an expired access token.

The `connectors.catalog` and `connectors.list` rows describe supported tool discovery and policy controls. The private profile client can probe configured HTTP connectors, including admitted plugin servers. Disabled or unsupported connectors report discovery as unavailable. Messaging connectors have no tool list. The profile MCP policy updates the shared MCP switch or the default endpoint filter. Plugin activation remains part of plugin management.

### Editor sessions over ACP

Build the optional Rust adapter with `cargo build --locked -p mercury-gateway --features acp`.
Start a native owner for the selected profile. Configure a trusted editor to launch
`mercury-gateway acp --data-dir /absolute/profile/path`. The command writes only
[ACP v1](https://agentclientprotocol.com/protocol/v1/initialization) JSON-RPC messages
to standard output. It supports text prompts, streamed messages and tool calls,
one-time approval or denial, cancellation and transcript replay on `session/load`.
Each input line is limited to 2 MiB. Omit the feature to build the gateway without
the editor command. Normal chat and profile MCP stay available.

Use an existing absolute project directory. New sessions use the matching project
and the editor's exact working directory, including a nested folder. The owner
holds the transcript, runs the model and enforces the profile's approval policy.
The ACP connection retains a new chat's creation identity until workspace setup
and its first snapshot succeed, so retrying either failed step finishes the same chat.
After successful setup, another new-session request creates a distinct chat even
when the workspace is unchanged and no chat has been loaded in between.
A different workspace, profile or MCP configuration cannot use an old editor ID.
The profile keeps a private `.acp-session-key` for checking those IDs across restarts.
Losing that key invalidates the IDs. Existing chats remain in the native catalog.

**Only enable editor MCP for an editor you trust to run local programs.** Add
`--allow-mcp-stdio` to accept up to eight stdio servers from the editor. Provide
absolute executable paths, arguments and explicit environment entries. Children
run in the project directory with a cleared environment. A name must contain
1–20 ASCII letters, digits or hyphens. A tool called `lookup` on `docs` appears
as `client_docs__lookup`. Each accepted turn starts fresh children on discovery.
The adapter closes them on completion, cancellation or disconnect. HTTP and SSE
server declarations, media prompts and editor filesystem delegation are unsupported.

#### Scope of client tools

A private, unscoped native connection can check `gateway.capabilities.client_mcp`.
Pass `client_mcp` with a unique `submission_id` on a single unqueued `prompt.submit`.
The array contains only server names and 64-digit hexadecimal fingerprints. An
empty array still ties the turn to the socket. The gateway asks that same connection
for `tools/list` or `tools/call` through `client.mcp`, including the session ID,
submission ID, server name, method and parameters. These requests have single-use
replies and never enter event replay. The grant ends when the stream is replaced
or the client disconnects. The owner can retain normal tool schemas and results
in chat data. It receives no MCP launch command or server environment.

The local interoperability check used the independent Rust
[ACP client 5.9.0](https://docs.rs/agent-client-protocol/5.9.0/agent_client_protocol/),
protocol v1, a loopback model fixture and a Rust stdio MCP child. It covered an
approved write, a denied write, cancellation, client-only tool discovery, the
same chat from the CLI after disconnect, owner restart and history replay.

### Mercury OAuth clients

The selected gateway advertises `mercury_oauth` in `GET /api/status`. Desktop opens a loopback callback and sends `POST /auth/mercury/start` with `redirect_uri`, a random `state`, and the base64url S256 `code_challenge`. Open its `authorization_url` in the system browser and confirm the returned state. Send the returned provider code, matching `state`, `request` from the start response, and `code_verifier` to `POST /auth/mercury/token`. Add `enroll_owner: true` only for local enrollment and authenticate both requests with the existing private local owner credential. Private authenticated status also returns `oauth_owner_enrolled`.

The gateway saves one verified owner issuer and subject in `oauth-owner.json` inside the profile directory. Include it in an offline copy of the gateway profile. Native token responses contain the gateway access and refresh tokens, and identify the verified actor with `issuer` and `subject`. The same identity appears in `/api/auth/me` and `gateway.ready` after authenticated ticket redemption. Renew at `POST /auth/native/refresh` and revoke the current native session family at `POST /auth/mercury/revoke` using the refresh token. A restart invalidates outstanding sessions and challenges while preserving the owner enrollment.

At the published `/login`, choose **Open Mercury Desktop** and compare the code displayed in the browser with the code in the Desktop approval prompt. The browser creates a short-lived request at `/auth/mercury/handoff/start`, and Desktop submits its approval at `/auth/mercury/handoff/approve` using the verified access token for the published address. The original browser polls `/auth/mercury/handoff/redeem` from its initiating origin. Redemption consumes the approval and sets the normal browser session cookie. The Desktop launch URL carries the gateway address and approval identifier.


### Approval mode in a desktop chat

The status bar, Portal composer and `/approvals` show the selected session's effective `approval_mode`. A running turn keeps its own policy. If the connection drops or the gateway cannot report a mode, the desktop displays **Unknown** and disables changes.

The native `session.info` and resume snapshot set `direct_codex` only for a direct Codex route using the saved sign-in. Entering a key on that same endpoint leaves the flag off. Desktop uses this flag and the selected model’s catalog entry to offer Persistent reasoning. When the active local catalog withdraws support, Desktop clears Persistent for the next turn. Testing an endpoint draft or passively refreshing a remote catalog leaves that chat’s settings alone. A missing flag or a channel override leaves it unavailable. Remote `/reasoning` changes apply to that chat, after the current reply if one is running.

A messaging-platform chat's `session.info` and resume snapshot carry `channel_model` when its route overrides the profile's model: the operator's pinned room model or the chat's own `/model` pick, with the provider its next turn resolves. A saved pick whose endpoint no longer loads reports `available: false` and a reason instead of naming the profile's provider. This is a read: it starts no turn, resolves no credentials and leaves the profile's model unchanged.

The native resume snapshot and direct `session.info` reply include `approval_mode_editable` for the requesting connection. The private profile client can change an idle operator chat's default using `config.set` and then read the effective mode again. The server checks permissions on every write. A regular remote viewer, bot chat or older gateway remains read-only. Pending tool approvals still require a separate response.

Settings → Approvals changes the profile shown in Settings. Switching between machines with identically named profiles keeps their chat policies separate.

## Teams member profiles

Teams uses one policy catalog named `governance.sqlite3` in the gateway profile's trusted data directory. The stock Teams plugin loads it at startup in both embedded and headless gateways. A core-only gateway requires the Teams plugin to open an existing Teams profile. Member admission and scoped Mercury grants work with memory off or with a different provider.

After the owner enrolls their OAuth identity, the private local gateway client calls `teams.initialize`. It creates the catalog with Teams disabled and registers General. The owner enables member admission with `teams.apply`. Existing local control credentials and the enrolled OAuth owner's ordinary sign-in still work. A member uses a verified OAuth identity and receives a scoped gateway session.

Catalog installation never replaces an existing file. Atomic installation requires hard-link support in the profile filesystem. If another setup attempt installs a policy first, initialization fails and preserves that policy's owner and grants.

When OAuth verifies an account that still needs enrollment, the exchange returns HTTP 403 with a short-lived `team_request` and no session token. The owner can list pending requests with `teams.pending`. A delegated enrollment administrator supplies the request code and their authorized `scope` to look up one account. After approval, the member signs in again. Browser handoff, native refresh, and WebSocket tickets retain the same profile and member binding.

- `teams.status` exposes the policy profile, current revision, General scope, member, the action catalog, the caller's administration scopes, and the permitted administration actions in each scope.
- `teams.policy` gives the owner the complete policy. Supply `scope` for the permitted role and assignment projection. `teams.audit` accepts `scope` for delegated audit reads.
- `teams.apply` takes a UUID `request_id`, the `expected_revision`, and an ordered `changes` array. Changes include `enroll_member` with `member`, `request`, and `scope`, plus `revoke_member`, `create_role`, `edit_role`, `retire_role`, `assign_role`, `revoke_assignment`, `set_delegation`, and `set_teams_enabled`. `register_scope` takes `scope_kind` and an existing host `registration`. Role grants include `"access"` for ordinary chat and typed grants such as `{"host":"mercury.rename_session"}` for individual gateway actions. A save commits in one policy revision with an audit receipt.

Session and project IDs are locators. The gateway resolves their scope from its own catalog before applying a role. Canonical session listing sets `project_scope_available`. Its rows include nullable `project_id` and a server-resolved `scope_id` for members. Authenticated HTTP session and sidebar reads filter before pagination. A member upload includes `session_id` on `/api/chat/file-upload` and needs Attach Files in that session's scope. Its staging receipt belongs to the same member and session. Older detached or archived transcripts with no recoverable audience remain accessible to the owner.

A committed policy change notifies an admitted member with `teams.policy.changed` and a new `revision`. Refresh cached permissions and lists on receipt. A closed scope detaches its live subscription. Full membership withdrawal or Teams disable closes the socket with code `4403` and reason `teams_membership_withdrawn`. The native gateway client emits `teams.membership.withdrawn` before its closed state. Protected replies and scoped turn results recheck policy before publication. Started work that loses authority cannot commit its response. Unstarted work remains in the durable queue for review.

Member inference uses restricted conversation execution. Scoped uploads can be used as input when granted. Host shell, plugin and model tool effects, external delivery, and governed native memory require resource-bound execution routes. The stock classifier covers every advertised gateway method, including nested action payloads, and denies scoped access when the underlying handler lacks that boundary.


### Desktop access

Use **Gateways** to add simultaneous connections and sign in to each gateway. Open **Settings → Teams** on the selected gateway to review enrollment, scopes, roles and assignments. Desktop only offers administration actions returned for the selected scope. Reload a conflicting policy revision before trying the change again.

When sign-in requires approval, choose **Copy enrollment code** in Gateways and share it with a Teams administrator. Sign in again after they approve the request. When Reliquary is enabled, Teams also shows REL bindings and the member's registered PHY. The same role retains both sets of permissions when another memory provider is selected.

Desktop clears displayed views on a policy revision and reloads drafts once the gateway reauthorizes the chat. Sign-out and full membership withdrawal clear that gateway's cached views.

### Scoped Bot Chat and Group Chats

The native gateway uses the profile's existing bot and group registries. `bots.list` returns `bots` with stable `id`, profile `name`, `display_name`, `emoji`, `description`, and `scope_id`. `bots.open` accepts `bot_id` and returns the canonical `session_id`, `scope_id`, and `bot` row. The display name can change while both the registration and transcript stay stable. `bots.create` takes `display_name` (or `name`) plus optional `description`, `instructions`, and `emoji`, and returns the new bot row; it requires Create Bot in General. `bots.update` takes `bot_id` plus any of those fields, keeping omitted fields unchanged, and requires Edit Bot on that bot. `bots.delete` takes `bot_id`, removes the registration, and requires Delete Bot on that bot.

`groups.list` and `groups.get` return `groups` or one `group`. A group includes `id`, `name`, `scope_id`, and `members` with bot IDs and display names. `groups.get` and `groups.open` accept `group_id`. `groups.open` returns the same group row and its canonical `session_id`. Attach via `session.resume`, read via `session.history`, and post via `prompt.submit`. The gateway preserves the group's configured bot response order. Viewing and posting follow the same scope checks as other session operations.

`groups.list_all` gives the private local owner one inventory of the groups on every profile the same listener serves. It accepts `limit` (1–200, default 50) and `offset` (default 0) and returns `{groups, next_offset, unread_profiles}`. Rows are ordered by name, then profile, and each adds `profile` and `profile_id` to the group row; `scope_id` is null. To open a row, attach to the profile it names with `owner::discover(profile_id)` and call `groups.open` there. A profile that is stopping or was never started on this listener is not listed, and deleted groups do not appear. If a served profile's group store cannot be read, its name is returned in `unread_profiles` and the other profiles are still listed, so keep the groups last seen for that profile until a later response lists it again. Mounted profiles keep separate credentials: a team member, a scoped ticket or a remote sign-in receives `permission_denied` and uses `groups.list` for its own profile. A standalone gateway lists its single profile. Gateways without this method answer `unsupported_method`; fall back to `groups.list`.

Each admitted round records the bot registrations and display names in speaking order. `session.resume` with `group_round_id` returns `group_round_members` alongside the round outcome. Each entry gives the admission ID, current status and the original `group_member` with `id`, `display_name` and `first`. The same identity accompanies the admission, its live events and its assistant and tool rows. User messages have no bot attribution.

A later rename, removal or replacement leaves the recorded authors intact. A queued turn can run only while its original bot registration belongs to that group. Older transcripts show the saved display name with a null registration ID. If an older pending turn has no verifiable registration, cancel it and submit a fresh round.

`groups.create` takes `name` and a `members` array of stable bot IDs. It requires Create Group in General and view grants for the selected bots. The server creates the group ID. An administrator registers the new scope and assigns access through Teams. `groups.update` takes `group_id`, `name`, and the complete `members` array. It requires Edit Group in that group and view grants for its selected bots. `groups.delete` takes `group_id` and requires Delete Group in that group. Resolve pending group work before changing membership or deleting the group. The gateway archives a deleted group's transcript and retains its original audience for source maintenance.

A member roster lists only the scopes that grant Session View. Opening the first chat for a roster entry also requires Create Session. For the private owner, roster access works before Teams enrollment. A `scope_id` is available when the gateway has a governance catalog. Native bot and group memory bindings use the existing persistent source identities. [Library source ownership](../library/README.md#roster-transcripts)

## Peer routes and handoff

A private native owner can look up `session.route` and transfer an existing session with `session.handoff`. Supply `session_id`, `expected_route_generation`, `request_id`, and a `peer` object with `agent`, `tenant`, `actor`, and `context_id`. Send `peer: null` to return the route to native ownership. The response contains the new generation. Repeating the same transfer request returns its original receipt.

Use `OwnerConnection::mint_peer` with the session and generation to issue a one-use ticket. A peer sends `peer.submit` with the bound session, `route_generation`, exact `peer` identity, `request_id`, and text. The target profile queues the turn and returns its durable receipt. `peer.result` takes the session, route generation, and request ID and returns the retained receipt and its committed result. A matching retry is safe after reconnect or owner restart. Peer turns use the unattended execution policy and treat prompt references as literal text.

For a bot turn on another gateway, the optional Rust caller `client::bot_delivery::PendingBotTurn` uses those same peer methods. Create one record with the target profile, session, route generation, peer identity, message and original Unix deadline in milliseconds. Serialize it alongside the outgoing message before calling `deliver` on a dedicated authenticated client. The record holds a request ID and a fingerprint without storing the text or ticket. Save the updated record on disconnect and reuse it with the original text and a fresh ticket.

The caller checks the target profile and receipt support before it looks up the request. Only an explicit missing receipt before an admission is known permits a submission with the original ID. The caller checks for a reply even when the outbox is quiet. It returns a parked or unknown disposition for inspection and stops at cancellation or the original deadline. A local timeout leaves the remote outcome unresolved. This adapter grants no room access and does not move a group chat between owners.

Handoff requires a settled conversation. Busy or unknown work is reported with its admission ID so the owner can settle it before transferring. Pause or stop any armed session loop before transferring the session. A peer ticket from a retired generation loses both submit and result access. When a session returns to native ownership, include `expected_route_generation` with subsequent owner submissions over native RPC or HTTP and with `file.attach`. Stage pending files again on the current route. The conversation and its history retain the same session ID.

To delegate native Submit or Control after handback, the private owner issues `OwnerConnection::mint_scoped_at_route` for a single session at its current native generation. Ordinary `mint_scoped` binds those operations to the initial generation. Read permissions are independent of route ownership. Background publishers without a generation use the initial native route. A scheduler retry can still settle an already committed result after handoff, and existing outbound deliveries continue through the outbox.

`peer.cancel` uses the same request fields as `peer.result`. Queued work is cancelled durably. For a running task, read the receipt until the worker confirms interruption. A peer cannot resolve an unknown outcome.

### Optional A2A v1 text tasks

Build `cargo build --locked -p mercury-gateway --features a2a`. Without that feature or without inbound bindings, the gateway serves no A2A routes. No separate listener is needed.

1. On the receiving profile, create a dedicated session and use `session.handoff` as above. Record the session ID and returned generation. For a time-limited grant use `room.handoff` and set `hosted_room` to `true`.
2. Create a fresh random bearer for this route (at least 32 random bytes, hex encoded). Keep it separate from gateway sign-in. Save only the lowercase SHA-256 digest of the bearer text (without a trailing newline) in the receiver's `<profile>/a2a.json`:
   ```json
   {"inbound":[{"session_id":"SESSION_ID","route_generation":2,"hosted_room":false,"token_sha256":"SHA256_HEX"}]}
   ```
3. Put the bearer in an owner-only `worker.token` file in the sending profile. Set its `a2a.json` to `{"outbound":{"worker":{"url":"http://127.0.0.1:8765","token_file":"worker.token"}}}` using the actual receiving profile base URL, including any mount. Use HTTPS off loopback. For a reverse proxy, set the receiver's `public_url` to its full HTTPS profile base URL. Restart each changed profile.
4. From the sending profile's private native connection, call `a2a.forward` with `{"peer":"worker","method":"Discover","params":{}}`. For a task use `{"peer":"worker","method":"SendMessage","params":{"message":{"messageId":"stable-request-1","role":"ROLE_USER","parts":[{"text":"Summarize the project"}]},"configuration":{"returnImmediately":true}}}`. Use `GetTask` or `CancelTask` with `params` set to `{"id":"TASK_ID"}` using the returned `task.id`.

Independent clients can discover `/.well-known/agent-card.json` and POST JSON-RPC to `/a2a` with the route bearer. The `chat` skill accepts plain text only. Streaming, task continuation, history and push delivery are not advertised. A blocking call waits up to 12 seconds; for longer work request immediate return and poll. If `CancelTask` times out, poll `GetTask` with the task ID until its state settles. A timeout alone does not confirm cancellation.

Send at least one part with nonblank `text`. You can set `mediaType` to `text/plain` or omit it. The receiver joins parts with a newline and preserves the text within each part. A blank part or any `url`, `raw` or `data` payload rejects the whole request before task creation, even alongside valid text. Correct the parts and retry with the same message ID.

Use a new message ID for each turn in the same assigned context. After a disconnect or temporary session error, retry the same message ID and text; changing the text is refused. `INPUT_REQUIRED` on parked or unknown work requires native operator intervention. Resolving an unknown execution reports `FAILED`, not `CANCELED`: external effects may already have occurred. Handing the session back or expiring its hosted lease revokes both read and write access. Removing the adapter does not delete receipts.

### Hosted rooms

Start `mercury-gateway --hosted-rooms` or `mercury-gateway gateway host --profile PATH --hosted-rooms` to enable room execution. Embedded gateways set `GatewayConfig.hosted_rooms` when starting the profile. Native discovery reports `hosted_room_execution` to a private owner on an enabled profile and to a peer holding its current hosted lease. The profile and session IDs identify the room and its conversation storage.

A private native owner calls `room.handoff` with `session_id`, `expected_route_generation`, `request_id`, `peer`, and `lease_seconds` from 1 to 3600. The durable response includes the new generation and `hosted_room.expires_at_ms` in Unix milliseconds. An exact retry returns the original expiry. Assign a fresh term at a settled boundary with a new handoff request and the current generation.

Issue a hosted lease ticket with `OwnerConnection::mint_hosted_room`. Use `peer.submit` and `peer.result` with that ticket and generation. Lease expiry stops new work and fences result publication. Handoff waits for already-dispatched work to settle. Terminal jobs stay with the turn that launched them. The profile cancels unstarted requests and records expired claims and unconfirmed external tool outcomes as unknown for private operator settlement. `session.handoff` with `peer: null` returns a settled room to native ownership. A hosted room requires that handoff before a native client can compress or rewind its transcript.

### Waiting input runs as one turn

When a turn ends, the owner claims the FIFO head together with the queued prefix behind it that
shares its execution scope: the same workspace, model, generation options, provider binding, route
generation and memory policy. Every member is compared with the head, so an incompatible receipt
ends the snapshot whichever kind of input carries the change. On the native route a prompt and the
operator's own coordinated result may share the turn; the model reads their text in arrival order,
and each part is labelled by the provenance its admission recorded, so a result never reads as user
instruction even when it was submitted with the unattended policy off. A result that speaks for a
Teams member keeps its own turn, before or after the prompt: using the chat does not make that
member the actor whose prompt it would join. Independent work keeps its
own execution: a scheduled wakeup, a group member, a channel or Telegram input, a peer request, or
anything with another sender, model or provider binding ends the snapshot.

A background submission from a Teams member records the member and the verified account the ticket
proved, and the claim rechecks that permission instead of trusting the submission ID: a member who
lost this conversation has their receipt settled as `denied` and the queue advances to the next
sender. Two members never share a turn.

Every claimed receipt keeps its own admission ID, text and result. The claim starts them at one
execution generation, `message.complete` reports the turn once, and each receipt answers
`prompt.receipt` as terminal with the same outcome. `prompt.cancel` addressed to any started member
of the running claim, or `session.interrupt`, ends the whole execution and answers with the
requested member's own receipt. After a lost worker every member reopens `unknown`
at that generation, and `prompt.resolve_unknown` addressed to any member resolves them together so
the queue advances without replaying the turn. Input admitted after the snapshot waits for the next
claim.

## Supported operations

For saved chats, start with `session.list` and `{"scope":"stored","limit":50}`. Continue on the same profile and account with the same filters. You can change the page size. The cursor follows the last chat on the page, so newer chats inserted above it do not repeat earlier rows. This is a live list. Refresh from the start for recent activity or if the gateway rejects a stale cursor. A pinned chat moving within the visible results can invalidate its cursor, including when another pin starts matching the query. A reconnect to the same owner can reuse a cursor while its anchor is still visible and unchanged.

| Methods | Behavior |
| --- | --- |
| `ping`, `gateway.ping` | Liveness; the first-party heartbeat returns `{"ok":true}`. |
| `rpc.discover`, `runtime.describe`, `gateway.capabilities`, `client.capabilities` | Private owners can advertise [client MCP](#scope-of-client-tools) through `gateway.capabilities`. Generic server requests and batch clarify remain disabled. |
| `client.hello` | Canonical resumed-handshake answer in one `SessionResumedResult`: `capabilities_result` mirrors `client.capabilities`, `skin_etag` is empty (no skin engine), and `per_session_replay` carries one real replay window per live watermarked session, with stale-epoch, foreign-profile, and non-live sessions marked `snapshot_required` and no session opened as a side effect. If the combined replay would exceed 2 MiB, later windows require a snapshot. `open_requests` is omitted rather than claimed empty: approvals and clarifications travel as events, not server-to-client requests, so no such producer exists. Capabilities claims are shape-judged but not retained. Scoped and member peers only receive rows for sessions they may view. |
| `session.create` | New durable native catalog session. Supports title, model, configured-provider label and an existing `cwd`. The `source` and `cols` fields are presentation metadata. The source defaults to `gui`. The aliases `desktop` and `webui` resolve to `gui` for new sessions and retries, including retries of older saved requests. A direct local legacy owner can pass `follow_profile_config` with no model, provider or generation overrides to create a visible or hidden chat that follows the profile route. Explicit unsupported policies are refused. Creation request IDs are saved for retry deduplication across restarts. A changed request returns `request_conflict` and lists the changed field names in sorted order in its message and `data.fields`. Values stay private. |
| `session.resume`, `session.activate` | Attach this socket to a native/imported catalog session by exact Rust ID. Return transcript, live state and pending approvals. `omit_messages` skips the transcript while retaining its count. `detach_others` releases this socket's other attachments after the target is ready. |
| `session.list`, `session.active_list` | List stored/live catalog sessions, with title/query/limit and workspace filtering. Native `session.list` defaults to live scope. Request `scope: "stored"` for saved sessions. For another page, pass the returned `next_cursor` as `cursor` with the same filters. A null cursor ends the list. Only native stored listings support paging. Canonical replies include the serving gateway's `profile_name` for display. Clients must retain the originating connection to distinguish machines sharing a profile name. Hidden chats are left out unless `include_hidden: true` or an exact `title` is given. List rows carry `hidden`. |
| `session.branch_stored`, `session.set_hidden`, `session.save` | Verbs for stored (persisted) sessions. `session.branch_stored` takes `parent_session_id` and branches the whole stored parent without returning the transcript (an optional `cwd` re-homes the child). `session.set_hidden` takes a boolean `hidden` plus `session_id` or `session_key` (a stored id or exact title also resolves) and sets the flag across the branch lineage; hidden chats leave the default `session.list` unless `include_hidden` is set or an exact `title` is requested, and list rows carry `hidden`. `session.save` atomically writes a new `session.export` JSON document without replacing an earlier export under `<profile>/sessions/saved/` and returns its `file` path. The private local client can use all three. Members need access to the target and permission for the operation. Hiding a lineage requires archive permission on every affected conversation. |
| `projects.tree`, `projects.discover_repos`, `projects.record_repos` | Each request reads one validated catalog snapshot; `projects.record_repos` reads once for its write and once for the result. Group chats by their saved working directory in the most specific folder of their catalog project. Changing the primary folder does not move chats between groups or change per-folder discovery counts. Chats without a known matching folder still count toward their project totals. |
| `session.history`, `session.info`, `session.status` | Native transcript projection and current engine state. Row IDs identify projected rows and are stable while the append-only transcript is unchanged. |
| `prompt.submit` | Admit a turn and stream model deltas. Native clients use an attached session and receive an admission receipt. Legacy replies have `status: "streaming"` when the submission starts a turn immediately (including an idle session submitted with `queued: true`) and `status: "queued"` with its `admission_id` when it waits behind pending work. Supply a stable `submission_id` or `input_id` for retries. Busy sessions require explicit queueing with `queued: true`; a busy submission without it returns `session_busy`. An interrupting send requires both submission and interruption permissions. Scoped clients need both `Submit` and `Control`, and Teams members need both `use_session` and `interrupt_turn`. The send names the running turn with `interrupt_admission_id` (1 to 256 bytes, never beside `queued`): it is admitted beside that turn, runs alone on the slot that turn leaves ahead of older queued work, and stops the named turn only after its own receipt is committed. A retry under the same submission ID replays that admission and stops nothing, so interruption is a one-time effect of a newly committed replacement; an ID that no longer names the running turn stops nothing either. The 51-receipt limit counts active work and each queued group member. |
| `prompt.receipt`, `prompt.cancel` | On an attached session, read an admission by ID, cancel queued or parked work, or request interruption of its active turn. Cancellation ACKs describe current state; wait for a terminal receipt/event to observe completion. |
| `prompt.replace_queued` | Replace the text of a queued or parked single-session admission by ID on an attached native session. |
| `session.steer`, `session.redirect`, `clarify.respond` | Require an attached native session and current execution generation. Steer and redirect also take text and an optional retry request ID; clarify takes a request ID and answer. The active turn must accept the requested control. |
| `prompt.resolve_unknown`, `prompt.resume_parked`, `prompt.resume_queue` | On an attached native session, explicitly resolve an unknown execution using its admission ID and execution generation (a different generation returns `stale_generation`), or resume parked work. Resolution records an interrupted outcome and permits subsequent queued work to advance. `prompt.resume_queue` releases every parked admission on the session (the set `session.interrupt` parks when it holds the queue), expands legacy group rounds in order and persists the release under the same route and member-turn publication checks as `prompt.resume_parked`, wakes the FIFO through the normal claim path, and answers the canonical session handle; a retry after a failed claim write wakes the queued head again. With nothing parked and no failed claim to retry, it answers the current handle. |
| `file.attach` | Stage a file for an attached session from a data URL or staged upload; submission can reference the resulting attachment. Staging is preview-first: the attachment is identified without writing its blob, refused over the staged count/combined caps before any capture, and only then stored, so a refused call leaves no new blob behind. |
| `image.attach` | Stage a gateway-host image file into the session's staged set (local-native only), answered in the upstream attach shape (`attached`, `path` as the staged snapshot path, `name`, `count`, `text`, plus `width`/`height`/`token_estimate` when the header parses). The file is read and validated in memory before any blob write, so extension-vs-magic mismatches and over-cap staging refuse without capturing a blob. |
| `image.attach_bytes` | Stage a base64 image payload (`content_base64` or the `data` alias, optional `data:image/...;base64,` wrapper) into the session's staged set for any peer that may attach files (members included, behind the `attach_files` publication gate). `filename`/`ext` only hint the extension; magic bytes decide the stored media type, and a hint or wrapper declaring a different image type than the content proves is refused, never stored under a lying name. Answers the same attach shape as `image.attach`, plus `bytes`. |
| `media.attach` | Stage a gateway-host audio clip into the session's staged set (local-native only), beside staged images and under the same caps. A clip is a PCM WAV or an MP3 of at most 20 minutes and 4 MiB. Its bytes decide its type and length, so a damaged file, a compressed WAV, another kind of file under an audio name, or a `.wav`/`.mp3` extension the content contradicts is refused before any blob is written. Answers `attached`, `kind: "audio"`, `path` (the staged snapshot path), `mime`, `name`, `count`, `bytes`, `seconds` and an empty `remainder`. Video is not staged. |
| `media.attach_bytes` | Stage a base64 clip (`content_base64` or the `data` alias, optional `data:audio/...;base64,` wrapper) for any peer that may attach files (members included, behind the `attach_files` publication gate). `filename`/`ext` only name the clip, and a name or wrapper that declares a different type than the content is refused. Same checks and reply as `media.attach`; refusals never echo the payload. A staged clip is sent only with a submission that names it, to a model that accepts audio: the profile's `audio_input` setting is `auto` (the model's catalog entry must list audio input), `native` (any model on a protocol that carries audio) or `text` (never sent; the model is told a clip was left out). A message whose own clip cannot be sent fails before any request instead of going out without it. |
| `image.detach` | Drop a staged snapshot, an image or an audio clip, from the session before the turn is sent. `path` is the staged snapshot path the attach reply returned; an unmatched path answers `detached: false` with the current `count`, never an error. Detaching frees staged-cap room immediately. |
| `pdf.attach` | Render PDF pages to PNG through the optional stock document plugin and stage each page as an image for the next turn, under the same caps and route fence as `image.attach*`. Accepts `content_base64` or the `data` alias (up to 4 MiB decoded, optional `data:application/pdf;base64,` wrapper, entire WebSocket message at most 6 MiB) for any peer that may attach files (members behind the `attach_files` publication gate), or a host `path` (local-native only, `.pdf` suffix, at most 50 MiB) for the private profile client. Optional 1-based inclusive `first_page` and `last_page` select up to 25 pages per call (default from page 1, up to 25 pages). Discovery reports the decoded inline and path limits under `pdf.attach`. All pages share one staged update. A failed batch preserves the previous staged set. Answers `{attached, filename, pages_attached, pages, count, text}` where each page carries `{path, page, name, width, height, token_estimate}`. `rpc.discover` advertises `pdf.attach` only when the plugin is bundled and a renderer is available; a build without the `document` feature answers `-32601`, and a missing renderer answers a static 5028 `render_failed`. |
| `approval.pending`, `approval.received`, `approval.respond` | Inspect pending tool approvals and respond with the offered `once` or `deny` choice. Pending approvals survive socket reconnects while the owner is running, and unanswered approvals expire at the configured deadline (five minutes by default). Native responses require prompt ID and execution generation. Each decision applies to the requested approval. |
| `request.answer` | Deliver a result to an open server request by its bare ID (`{id, result}`), with no session to scope it to: a clarification settles from the `answer` string or a one-entry `answers` map, a tool approval settles from the offered `once`/`deny` choice, and an unknown, settled, expired, or identity-review ID answers `expired` as a result, never an error. Owner-only: members are refused by classification and scoped peers at the grant gate. |
| `session.interrupt` | Cancel streaming/model/tool approval work and persist interruption. Native controls require the current execution generation, so an older control cannot stop a newer turn. |
| `session.events.since` | Read-only bounded replay with sequence and session `replay_epoch`. A gap, stale epoch or nonzero cursor without an epoch requests a fresh snapshot. |
| `session.title`, `session.mutate` | Rename; canonical `session.mutate` also changes the model at an idle boundary. Canonical edits require revision fences and request IDs. Model changes and the private profile client's `rewind` also require execution generation. Rewind keeps `payload.keep_turns` committed turns and stores its retry receipt with the shortened transcript. Rename and model retries are deduplicated within retained process state. |
| `session.usage` | Return the chat's recorded token totals and context estimate. Usage events carry the latest request. The local `usage.jsonl` ledger keeps complete requests across restarts. Totals are streamed once and updated on each append. A failed write warns without cancelling the reply. |
| `session.context.refresh` | Schedule a fresh system prompt and tool snapshot for the next model request. Requires the private profile client attached to an idle, unarchived conversation. |
| `catalog.session.move` | Move a closed stored conversation into another project, or out of every project with `project_id: null`. The chat keeps its folder, transcript, attachments and lineage; a bound memory capture moves to the destination project, and the destination's workspace and project instruction files apply from the next resume. A member needs the chat's metadata permission in its own scope and the destination project's create/view permission, so a destination they cannot publish into is `permission_denied` with nothing changed. An open chat is refused with `session_busy`. |
| `shell.exec` | Capture local composer commands from a private native attachment to a locally created session with a frozen local backend. See the supported command forms below. |
| `session.close` | Detach this socket from an idle session; release its engine lock when its last attachment closes it. It never deletes history. |
| `session.rewind.preview`, `session.mutate` with `operation: "rewind"` | Review and rewind an idle, owned native conversation. The shortened transcript and rewind receipt commit together. |
| `rollback.list`, `rollback.diff`, `rollback.restore` | Inspect and recover files in an opted-in session workspace. Restore uses the confirmation from `rollback.diff`. |
| `provider.get` | Read the active provider's base URL, model, key-presence flag, kind, saved native route (`protocol`, `api_base_url`, `reasoning_field`, `reasoning_efforts`), and for Command Code the `zdr` posture, plus source (`profile` or `environment`). The key is never returned. |
| `provider.set` | Replace the active provider with `{base_url, model, api_key?, kind?, protocol?, api_base_url?, reasoning_field?, reasoning_efforts?, zdr?}`. Omitting `api_key` keeps the saved key when the endpoint is unchanged. Omitting the native route fields clears them; `protocol` is accepted only for `opencode_go` or `commandcode`, and `zdr` (default on) is accepted only for `commandcode`. Requires the local owner or deployment token; password/OAuth sessions get `permission_denied`. Refuses with `provider_busy` while a turn or scheduled work is active. The change applies to new and idle sessions without a restart and is persisted for the next start. |
| `model.save_key` | Save an API key for the provider named by `slug`, sealed in the credential store and never echoed back. Returns the refreshed provider row plus the at-rest storage policy (`sealed` or `owner_only`). The stock registry id `openai-api` resolves beside Mercury's `openai` label; `current`/`active` name the gateway-wide provider. Requires the local owner or deployment token (private local client); password/OAuth sessions get `permission_denied`. Saving for the active provider refuses with `provider_busy` while a turn or scheduled work is active, like `provider.set`; saving for a specific saved endpoint is not gated. A rotation re-mints each affected session's endpoint scope; a running session defers the new key until its turn ends. A concurrent change to the selected provider refuses the credential update. |
| `model.disconnect` | Clear the saved API key for the provider named by `slug`. Not idempotent: when no credential is stored for the slug it refuses with `no_credentials`. Disconnecting the active provider is busy-gated like `provider.set`; disconnecting a specific saved endpoint is not. When the active key came from the boot environment, an explicitly cleared record is persisted so the environment key does not resurrect on the next start. Requires the local owner or deployment token (private local client). |
| `cron.trigger` | Start a saved job by `job_id` and `request_id`. Retrying the same request ID returns the same run, including its computation and channel delivery status. |
| `config.get`, `config.show` | Read profile settings. `config.get` takes a dotted `key` (or `path`) and returns `{key, value}`; the top-level `fallback_providers`, `delegation_fallback_providers` and `provider_routing` fields read as `null` when unset; other nested fields omitted when unset, and unknown keys, are invalid params. `config.show` lists the profile section as rows. Member peers may read only `memory_provider`, `checkpoints_enabled`, `redact_secrets`, `auto_archive`, and `auto_archive_days`. |
| `plugins.manage` | Plugins Hub actions over the engine plugin store: `list` (hub rows with counts), `toggle` by `key`/`name` plus `enable`, `remove` (`cleared_memory_provider` reports the post-remove selection truthfully — engine uninstall only advances the revision, so it reads `false` while the saved selection still names the plugin), `settings` by `key` plus non-secret `values` as a patch over the saved config (`written` lists saved keys; installed plugin required, schema-unknown and secret keys — matched trimmed and case-insensitively — refuse, and saved secrets survive untouched at the sealed level), catalog `install`/`inspect` by `catalog_name` (a supplied `ref` or `inspected_sha` must equal the catalog pin; `catalog_name` with a custom source refuses; present `accept_capabilities` must be `true` and name the inspected pin, `force:false` refuses overwriting a same-source install, the requested activation state is saved with the installation, and an install with a desktop half reports `restart_required:true`), `update` (reports `unchanged` at the current pin; a moved pin is refused because no capability-delta consent check exists), and `update_all` applying only pending-checked pin moves through the engine's automatic-update routing, surfacing `catalog_error`/`checked_at` and answering `ok:false` applying nothing when the catalog is unavailable. Actions are trimmed consistently at the gate, classifier, and handler, so padded writes are still writes. `install_desktop`, `remove_desktop`, `onboarding`, `presence`, `auto_update`, and custom-source installs refuse in the result (`ok:false` plus `error`); unknown actions are invalid params. Writes need the private local client; members are refused every action. Engine failures answer static messages without paths or git detail. |
| `config.set` | Set one profile setting by dotted `key` with `value`, edited under the settings file lock from freshly loaded values so concurrent sibling-key writes both survive. Returns `{key, value}` as saved. Setting a field to `null` clears it (supported clears acknowledge `{value: null}` even when the cleared leaf is omitted from serialization); unknown fields anywhere inside a submitted object or list reject the whole edit and preserve the prior settings. `model` and `full` are refused. Private profile client only. A legacy profile owner's `config.set` for `key: "model"` with a value matching the live session's active model and provider (optionally with the ` --provider <provider>` suffix, including the `current` alias) answers `{key, value, scope: "session"}` without changing anything; any different model, provider, reset or other key still needs the private profile client. |
| `plugins.catalog.lookup` | One curated catalog entry by name from the same cached-or-bundled engine catalog `plugins.manage` installs from (withdrawn plugins and plugins that do not run on this system are already excluded there), answered in the pinned `PluginCatalogLookupResult` shape: `found` carries `{name, repo, sha, subdir}` (the contract `tier` is omitted because the engine catalog stores no tier, so the schema default applies rather than a guessed value), `unknown` for names the catalog does not offer, `invalid_name` for names outside the catalog ID grammar, and `unavailable` when no readable catalog offers entries. Only `name` (required, trimmed) and `profile` are accepted; mistyped params refuse. Read-only discovery like `plugins.list`: canonical peers may call it, and members neither discover nor call it. |
| `session.export` | Export one session's transcript. `format` omitted, `null`, empty, `json`, or `snapshot` returns the stock pretty JSON snapshot (the default); `jsonl` returns the same document as one JSON line; `md` or `markdown` renders Markdown. Returns `{session_id, format, filename, content, message_count}` with a `hermes_session_<id>` filename. `redact: true` scrubs credential shapes (secret-named fields and assignments, Bearer and known token prefixes, quoted and JSON-embedded forms) before rendering; this is a disclosed subset of upstream force-mode redaction. |
| `tools.show` | Inspect built-in tools grouped by toolset section. Optional `name`, `tool`, or `id` selects one tool (unknown names return `not_found`); omitted lists every registered built-in, including `terminal`, `process_manage`, `memory`, `delegate_task`, and `read_channel_attachment`. Rows carry `name`, `description`, the function `parameters` schema, and `enabled` from profile settings. Returns `{sections: [{name, tools}], total}`. |
| `session.detach` | Hand one attachment back without closing the session. Requires `session_id` and the `subscription_id` this peer holds, plus an optional `end_reason` (a snake_case label of at most 32 characters). A subscription this peer does not hold answers `{detached:false}` and changes nothing; a held one answers `{detached:true}`, drops this peer's subscription so it can no longer submit, and leaves the session running for its other viewers. With `end_reason`, no viewer left, and the session idle, the live entry is also evicted like `session.close`; the stored row stays resumable. Without `end_reason` the live entry stays. Members need Session View on the session. |
| `session.undo` | Drop the last user turn, including an attachment-only turn, from an attached idle session and return the transcript rows `removed`. Takes `session_id` and an optional `intent` (`retry` or `undo`); `undo_hint` is always `null`. The session must be attached on this socket. |
| `session.prune` | Permanently delete stored sessions. Private local client only, and exactly one mode is required: `ids` (at most 500 nonempty session IDs, duplicates ignored; missing, live, running, or active IDs are reported in `skipped_ids`), `filters` with `older_than_days` (archived, unpinned sessions whose recency is older than the cutoff), `never_active_days` (never-active, unpinned sessions created before the cutoff), or `empty: true` (empty drafts). Day values must be numbers from 0 to 365000. The filters modes never delete pinned, live, running, or active sessions; busy matches are counted in `skipped`. `dry_run: true` (a Mercury extension) deletes nothing and reports the would-delete counts (`deleted`, plus `skipped` or `skipped_ids`, and `routing_deleted` for `never_active_days`). Deletion cannot be undone. Each chat is checked again inside the catalog write that archives or removes it. One that was selected, pinned, reopened or otherwise stopped matching since the request listed it survives with its flags and its active marker, and is reported in `skipped_ids` or counted in `skipped`. A prune stops at the first chat it cannot delete or cannot check: the error's `data.prune` lists what was already deleted (`deleted`, `deleted_ids`), the chats spared before the stop (`skipped_ids`), the chat that failed (`failed_id`) and how many were never tried (`not_attempted`). Only the catalog write that removes a chat counts it as deleted, including when a later step failed. A chat whose folder cannot be read stops the prune and stays stored. The failed chat keeps its earlier archive state unless `left_archived` is true, which is read from the stored flag after the restore was tried: a memory record that cannot be read blocks both the deletion and the restore. Repair it and repeat the request to finish. |
| `rollback.session_diff` | Read-only diff between the earliest retained checkpoint for the attached session's workspace and the current file (changed lines only, no context). Takes `session_id`; a scoped Read grant is enough. Returns `{enabled, success, stat, diff, diff_lines, empty, error}`: `enabled:false` when checkpoints are off, and `empty:true` when there is no retained checkpoint or nothing changed. `diff_lines` counts the whole diff; the `diff` body is cut at whole lines to fit 4 MiB. The current file is read through the checkpoint store's confined bounded reader (at most 1 MiB of UTF-8, and no symbolic link in the file or any parent folder), so a linked-out file is a `checkpoint_unavailable` error, never its contents. The store and the working tree are never mutated. |
| `session.branch`, `session.branch_whole` | Fork an attached live session into a stored child sharing the source transcript so far. Takes `session_id`, an optional `name` (at most 200 characters), and an optional `idempotency_key` (1 to 256 bytes; a retry returns the same child). `session.branch` copies the first `count` turns when `count` is given (missing, `null`, or 0 copies the whole history); `session.branch_whole` always copies the whole history. If the selection includes a running turn, wait for it to finish or select an earlier prefix. Returns the child snapshot plus `title` and `parent`. Bot and group chats cannot be branched. |
| `session.cwd.set` | Set an attached idle session's working directory without changing project membership. Takes `session_id` and an absolute existing `cwd` (`~` and `~/...` expand on the host). A running turn returns `session_busy`. The saved settings commit before the engine and member tools switch. Returns and emits the refreshed session info. |
| `projects.list` | Lists visible projects, the active project and `catalog_revision` from one catalog snapshot. A private client or authorized member can supply `workspace_session_id` to check the chat's saved `cwd`, `missing` flag, `project_id` and current primary `root` under `workspace`, even if the chat cannot resume. Scheduled and bot chats have no recovery prompt. |
| `session.workspace.move` | Move a chat by `session_key` or `session_id` to an absolute existing `cwd` on this gateway. The private client can create a project by choosing a new folder. Selecting an additional folder preserves that folder on reopen, including for imported chats. Members need both source and destination access. Pass `expected_catalog_revision` from `projects.list` to reject a stale choice. On a conflict reload the projects before trying again. The operation waits for the engine, saves the new settings and project, then switches all live roots and emits one info update. Returns `{cwd, branch, git_repo_root}`. |
| `session.transcript`, `session.stats` | Read one session's projected transcript page or counts. Both resolve the session like `session.history`. `session.transcript` takes optional `limit` (default 100, from 1 to 500) and `order` (`oldest` by default, or `latest`). `session.stats` returns the info document with message and turn counts and the compression count. |
| `session.events.stats` | Process-wide event backlog totals: `{sessions, events, bytes, max_per_session, max_bytes_per_session, max_bytes_process}` at the configured caps (512 per session, 512 KiB per session, 32 MiB per process). |
| `session.account_usage` | Account blocks for the route this session runs, in upstream's shape `{lines, nous_lines, nous_route, nous_usage}`. Mercury tracks no per-session provider usage, so only sourced fields are filled (OpenCode Go window lines on an OpenCode Go route, and `nous_route` from the route itself); everything else stays empty or `null`. |
| `prompt.btw` | Answer a side question from an attached native session’s recent messages using its model route and no tools. Returns a task ID and reports the result through `btw.complete`, without adding turns to the transcript. Subject to normal session permissions and drain admission. |
| `command.dispatch` | Execute a native slash command by name and optional argument. Queue commands return after admission while the gateway continues running the turn. |
| `prompt.background` | Admit a prompt on an attached session like `prompt.submit`, returning its receipt plus `task_id`. Takes `text` (required, within the prompt size limit) and an optional `submission_id` or `input_id` (1 to 256 bytes; one is generated when omitted). Unsupported submit options are refused. |
| `prompt.steer_queued` | Fold a still-queued admission into the running turn. Takes `session_id` (attached) and `admission_id`. Only a single, plain queued admission can be steered: group, loop, member, channel, or attachment-carrying admissions are refused, as are admissions that already started (`admission_started`). Repeating a completed steer returns its terminal receipt. |
| `session.control`, `session.control.read` | Read or drive the attached session's loop and standing-goal state. `session.control.read` returns `{control:{goal, loop, heartbeat:null, revision, updated_at}}`; absent state reads as `null` fields. `session.control` takes an `action`: `loop.pause`, `loop.resume`, `loop.stop`, `goal.pause`, `goal.resume`, `goal.clear`, `goal.unwait`, `subgoal.add` (with `args.text`), `subgoal.remove`, or `subgoal.clear`. `goal.clear` accepts the `revision` from a read as `args.revision` and refuses with `stale_goal` when the goal changed since, so a delayed client never clears a replacement goal. Heartbeat actions, `goal.gate` actions, and unknown actions are refused. Both require an attached native session. |
| `machine.facts` | Measured host facts, cached for up to a minute. Missing measurements stay absent. |
| `project.facts` | Read workspace markers, package managers, and verification commands for `cwd` or the selected project. No commands are executed. |
| `groups.capabilities` | List supported local group methods and report whether hosted room links are available. |
| `verification.status` | Best known verification evidence for a project. Read-only; it never runs checks. Takes optional `session_id` (or `session_key`) and `cwd`. Evidence is the latest recorded terminal check in the session transcript, tied to the directory that check ran in (at or under the requested root), plus checkpoint-recorded edits; with checkpoints off, `changed_paths` is `null` (not checked). Members only ever see evidence from sessions they may view. Read failures fail open to `unknown`. |
| `complete.slash` | Composer slash completion in stock shape. Takes `text` (the composer token; text not starting with `/` completes nothing) or a bare `prefix`, with optional `session_id` and `profile` scoping the catalog like `command.complete`. Returns `{items}` rows with `text`, `display`, `meta`, and `kind`, plus Mercury's `canonical` and `description`, and `replace_from`. Native command peers only. |
| `tools.configure` | Enable or disable profile toolsets by name. Private local client only. Takes `action` (`enable` or `disable`), a nonempty `names` array, and optional `profile` and `session_id`. Toolset names flip their profile settings; `server:tool` names flip the profile-wide MCP flag, and unknown servers are reported in `missing_servers` instead of failing. With a live `session_id` (which must exist and be idle), the saved prompt snapshots are cleared so the next turn rebuilds its tool list, `reset` is `true`, and the refreshed `info` is returned; without one, `reset` is `false`. Returns `{changed, enabled_toolsets, info, missing_servers, reset, unknown}`. |
| `usage.bars` | Usage bars for this profile. Takes an optional `profile` (accepted for shape; this gateway serves one profile) and `days` (default 30, clamped to 1 to 3650). The bars come from the same local insights counts as `insights.get`; when they cannot be read it fails open to `{ok:true, available:false}`. No plan, credit, or spend figure is fabricated. |
| `projects.for_cwd` | Returns the deepest project folder covering `cwd`. If none covers it, a verified linked Git checkout uses the project covering the main repository. A private local `session.create` with that project and a matching `cwd` keeps its own directory through restart and changes to the primary folder. Members still need permission to view the returned project. |
| `projects.archive`, `projects.delete`, `projects.project_sessions` | Archive or restore a project by `id` (`restore:true` unarchives), delete a project by `id`, or list one project's sessions by `project_id` (or `id`). Unknown project IDs return `not_found` for archive and delete, and `{project:null}` for `project_sessions`. Deletion keeps sessions, clears their `project_id` and clears the selection if needed. It fails without changes if a session is unavailable or still depends on the project's workspace or memory. Restore unavailable sessions and move dependent chats first. `project_sessions` accepts an optional `session_limit` and returns the project, its session rows, and counts from one validated catalog snapshot. Members only see projects and sessions they may view. |
| `profiles.get_asset`, `profiles.set_asset` | Read or store a named profile's image asset (PNG, JPEG, or WebP, sniffed by magic bytes; uploads at most 2,000,000 bytes). Takes the asset `name`, with the profile resolved as elsewhere. `profiles.get_asset` returns `{found:true, mime, size, data}` with `data` as a base64 data URL, or `{found:false}`. `profiles.set_asset` takes a `data` URL to store, or `clear: true` to remove the asset (omitting `data` without `clear` is refused), returning `{ok, asset, size}` (and `removed` when clearing). Writes require the private local client. |
| `profiles.configure` | Editor save for one profile: `name` plus any subset of `soul`, `model` (with `provider`), `disabled_skills`, `enabled_toolsets`, `enabled_mcp_servers`, `ui_meta`, and `description`. Sections are independent; the reply is `{ok, applied}`, where `ok` is true only when every carried section applied. `ui_meta` and `description` have no local store and always report not applied. A model pin needs a nonempty `provider`. Unknown toolset or MCP server names make their section report not applied. |
| `reload.env` | Reread this profile's `.env`. Optional `profile` and `session_id` must belong to this gateway and the caller must be able to view the session. Returns `{updated}`, the count of new or changed values since the last reload. CLIProxyAPI reads this file on each settings load. Only fingerprints are kept for comparison. The process environment stays unchanged. |
| `reload.mcp` | Reload this profile's MCP servers with the caller's consent. `confirm: true`, `always: true` or a typed `answer` (`now`, `always`, `cancel` and upstream's approval words) carries it; any other field is refused. A typed refusal (`cancel`, `deny`, `no`) wins over a flag sent with it, and otherwise the widest consent given counts. With no consent and `mcp_reload_confirm` on, returns `{status: "confirm_required", message}`. A cancel, or a caller that leaves during the reload, returns `{status: "cancelled"}` and connects to nothing, clears nothing and saves nothing. Otherwise returns `{status, live_reload: false, servers, ready, unavailable, session, message}`: each enabled server is given a fresh handshake and reported `ready` with its tool count or `failed`, a switched-off one is `disabled`, and a plugin's server is `next_turn` because it connects through the plugin runtime when a turn starts. `status` is `unavailable` when every contacted server failed, else `reloaded`. With `session_id`, an idle conversation's pinned prompt is cleared (`session: "applied"`, or `"unchanged"` when nothing was pinned) so its next message pins the current tools; a running one is left alone (`"busy"`). `always` also saves `mcp_reload_confirm: false` and reports `opted_out`, true only once the setting is on disk. Handshakes, the session refresh and the saved opt-out need the private profile client, as `mcp.servers.test`, `session.context.refresh` and `config.set` do: any other caller gets `next_turn` rows, `session: "private_client_required"` and `opted_out: false`. |
| `spawn_tree.list`, `spawn_tree.load`, `spawn_tree.save` | Persist and read subagent spawn-tree snapshots. `spawn_tree.save` takes a nonempty `subagents` array plus optional `session_id`, `started_at`, `finished_at`, and `label`, and writes one uniquely named snapshot file. `spawn_tree.list` takes optional `session_id`, `cross_session`, and `limit`. `spawn_tree.load` takes a snapshot `path`. Members only ever list or load snapshots of sessions they may view; saves require the private local client. |
| `worker.register`, `worker.adopt`, `worker.persist` | A private client registers a live worker on an idle session. Adoption and ordered writes require the original worker claim and current session generation. Receipts persist under `workers/executions.json`. Each write saves a pending intent before its effect and settles it afterwards, so a registry save that fails after the effect leaves the sequence fenced: a conflicting payload is refused as `admission_conflict` and only the same payload settles it on retry, before or after an owner restart. A contract refusal releases the sequence; an internal error keeps it fenced. Every attempt that can run an effect rechecks under the lock that the execution is still open and its process live, and a settled receipt still replays after the execution finishes. These methods work without a Kanban board. |
| `cron.submit`, `cron.status`, `cron.cancel`, `cron.recover` | Native cron admission doors. `cron.submit` with `job_id` and a `request_id` (1 to 200 bytes) admits one firing idempotently and waits for the scheduler to bind it (retry with the same `request_id` after a bind timeout); an optional `extra_prompt` (string or `null`) is appended to that firing's frozen prompt only, never to the job definition, and a retry under the same identity returns the original admission with the first extra prompt. Without `request_id`, draft fields (`prompt`, `schedule`, `name`) create a job validated like a `cron.manage` create. Add `draft_id` (a lowercase UUIDv7 the editor makes once per new routine) with `paused: true` to save a draft that never runs before an explicit resume: the job keeps a receipt of the key, so a repeat of the save, including one after a restart or after a one-shot's time has passed, returns the same job instead of a second one. A repeat with different content, or after the job was resumed or deleted, is refused with `draft_conflict` (4090). The key carries the time it was made and creates a job for 24 hours after that (a key dated more than five minutes ahead is invalid). A key with no job is refused with `draft_expired` (4100) once it is older, so a deleted job's key, stored as a hash, is remembered until its age alone refuses it, and the refusal survives a clock set back. Spent keys are never dropped to make room: with 4096 remembered, new paused drafts are refused until the oldest expire. Keys are scoped to the profile's schedule store. `cron.status` observes one admission by `session_id` plus `admission_id`, or a job and its recent runs by `job_id`. `cron.cancel` cancels a queued admission or latches cancellation on a started one (by `run_id` or `admission_id`, or a job's live runs), returning the cancelled run's id and status, or the job's cancelled run IDs. `cron.recover` with `job_id` and `request_id` re-observes one firing by request identity (`status:"missing"` when never admitted) and must repeat the admitted `extra_prompt`: presenting a different or missing extra prompt is refused as `admission_conflict`. With no identity it settles stuck running runs whose chat is missing or deleted, skipping work owned by active tasks and uncertain admissions. `cron.status` and the identity form of `cron.recover` read on any canonical connection; submits, cancels, and the recover scan need the private local client. |
| `bot_relay.roster.sync`, `bot_relay.outbox.drain`, `bot_relay.deliver`, `bot_relay.reply`, `bot_relay.cancel`, `bot_relay.settle`, `bot_delivery.list` | The bot mailbox coordinates writes across profiles. Delivery, cancellation and settlement require the relay lock. Only a matching queued receipt permits an inbox claim, so a leftover file cannot revive a cancelled delivery. No target authority is dialled, so a delivery never claims the target agent ran. `roster.sync` stores the supplied `agents` roster and returns `{count}`. `outbox.drain` returns queued sender outbox envelopes. `deliver` queues an inbox envelope plus a sender receipt and answers `queued`; retrying the same delivery ID returns the existing receipt instead of requeueing. `reply` files a reply envelope for the sender. `cancel` withdraws a still-queued delivery (a claimed one only notes `cancel_pending`), and `settle` finalizes a still-queued receipt as never sent. `bot_delivery.list` lists sender receipts, with failed ones staying listed for 24 hours. Canonical native peers may call these; Teams members may not (UnscopedProfile). |
| `terminal.resize` | Record-only: records the client's column width (`cols`, clamped to 1–2000) on the named session's settings and answers the recorded width (80 when none was named). No host PTY is resized and no server renderer reads the record at this revision. Unchanged widths answer compare-first without rewriting stored settings or opening a stored session. A scoped member needs session view permission to read the width and session control permission to change it. |

The bundled executable registers Discord, Telegram, Slack, WhatsApp linked device, and WhatsApp Business Cloud API adapters. Build with `--features signal` for [opt-in direct Signal text](SIGNAL_ADAPTER_SPEC.md#direct-text-in-one-profile). It uses an operator-linked local daemon and stays disabled until the profile owner enables it. Build with `--features ntfy` for the optional [ntfy plugin](../plugins/ntfy/src/lib.rs) with explicit bidirectional and publish-only roles. The registry contributes `messaging.profile.<platform>.list`, `.create` and `.update` to `rpc.discover`. Connections are configured and enabled per profile. The default gateway build also links the optional Reliquary memory plugin and document plugin. [Adapter registry](src/bundled.rs) · [Bundle features](Cargo.toml)

The optional `relay` feature adds a [separately enrolled Relay connector](../plugins/relay/README.md) for Telegram direct text. The experimental v1 connector has local fixture coverage only. Leave the feature off to keep the default registrations. The optional `mattermost` feature adds the [Mattermost plugin](../plugins/mattermost/src/lib.rs) for REST v4 verification, WebSocket intake and text delivery. The optional `raft` feature adds the [Raft plugin](../plugins/raft/src/lib.rs) for authenticated wake and activity drain.

The optional `simplex` feature adds the [SimpleX Chat stock plugin](../plugins/simplex/src/lib.rs) with platform key `simplex` and the [SimpleX adapter spec](SIMPLEX_ADAPTER_SPEC.md). It connects to an operator-managed SimpleX daemon WebSocket, by default the loopback `ws://127.0.0.1:5225`, or an authenticated `wss` endpoint with a scoped absolute `files_folder`. Supply the bearer token through adapter enrollment. Settings reject inline tokens. The connection settings also carry the access policy, optional numeric `home`, optional `auto_accept` and an optional `max_file_bytes` bound. The plugin binds to the daemon's active local user, handles authorized direct contacts and joined groups, quotes, text commands and approval or clarification prompts, authorizes inbound XFTP files before `/freceive`, stages outbound files under the profile's `simplex-exchange` directory, repairs missed items from bounded chat history with duplicate suppression and gap reporting, and keeps uncertain sends for owner resolution. The stock plugin is available without a catalog package; if the profile catalog offers a `simplex` platform package, that package must be installed, trusted and enabled. Loopback fixture coverage is local; live SimpleX daemon and client checks remain to be run.
The optional `irc` feature adds the [IRC stock plugin](../plugins/irc/src/lib.rs) with platform key `irc` and the [IRC adapter spec](IRC_ADAPTER_SPEC.md). It connects over TLS with optional private CA trust, or explicitly allowed private plaintext without credentials, and supports server PASS, SASL and NickServ enrollment. It handles DMs, addressed or free-response joined channels, nick fallback, CASEMAPPING, membership changes, CTCP ACTION, own-echo suppression, duplicate `msgid` and intentional repeats, bounded plain-text splitting, echo/labeled-response receipts, write-only submitted delivery under the profile's `delivery.submitted` policy, uncertain sends, and CHATHISTORY repair or gap reporting. The stock plugin is available without a catalog package; if the profile catalog offers an `irc` platform package, that package must be installed, trusted and enabled.
The optional [channel handoff queue](#channel-handoffs) uses the same routes and outbox as `messaging.send`. Build with `--features handoff` and opt in per profile.

See the [messaging plan](../../BACKEND_PARITY_PLAN.md#messaging-implementation-order) for live acceptance and future adapters. [WhatsApp Business Cloud routing and delivery status](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/305) precede Signal. Microsoft Teams messaging is planned separately from [Teams access control](#teams-member-profiles).

[Package migration and Labs](ADAPTER_CONTRACT.md#package-migration-and-labs) covers installed Feishu/Lark, Weixin and QQ Bot packages and unsupported DingTalk, WeCom and Yuanbao entries. The default build has no messaging adapter for them; the optional `feishu` feature registers the [Feishu/Lark plugin](../plugins/feishu/src/lib.rs). The optional `qqbot` feature registers the [QQ Bot](../plugins/qqbot/src/lib.rs) plugin, and the optional `ntfy` feature registers the [ntfy](../plugins/ntfy/src/lib.rs) plugin.

The optional `email` feature registers the [Email IMAP/SMTP plugin](../plugins/email/src/lib.rs). It requires a trusted, enabled `email` platform catalog package and stores one private mailbox credential per connection. The fixture-only plugin covers implicit TLS, STARTTLS, password and static XOAUTH2 enrollment, header-first sender policy, MIME attachments, threaded SMTP replies, UIDVALIDITY recovery and uncertain-delivery reconciliation; live mailbox acceptance remains separate. [Email spec](EMAIL_ADAPTER_SPEC.md)

Requests use JSON-RPC 2.0 IDs and object parameters. Unknown methods return `-32601`; malformed JSON returns `-32700`; invalid arguments return `-32602`; state/policy refusals include `error.data.reason` and, for stale fences, current revision/generation. Each listener serves its configured profile. Batch JSON-RPC requests are not supported.

### Recovering a conversation or its workspace

On a private native connection, resume the session and pass a `turn_id` from its transcript as `through_turn_id` to `session.rewind.preview`. Use `keep_turns: 0` to preview removing every committed turn. Apply through `session.mutate` with a stable `request_id`, the same selector in `payload`, and the preview's revision, execution generation, and authority epoch as `expected_revision`, `expected_generation`, and `expected_authority_epoch`. Resume again to load the shortened transcript. An exact retry returns the original rewind result.

Set `checkpoints_enabled` in the profile to recover selected workspace files. The agent's foreground `terminal` tool accepts `checkpoint_paths` with up to 32 workspace-relative file paths. Omit the field or pass `[]` for commands that need no workspace rollback. Checkpointed commands follow the profile's terminal approval mode. Mercury supports creating, editing, and deleting bounded UTF-8 files under existing directories. After a confirmed process exit, use `rollback.list` to find the checkpoint. Pass its `hash` to `rollback.diff`, then send it to `rollback.restore` with `confirm: true` and the returned `confirmation`. Restore checks that the selected files still match their captured contents and records undo data.

On Unix, restoring an edit keeps the file's current permissions. Recreating a deleted file restores its captured permissions. For terminal checkpoints, existing files whose names differ only by case can be selected together when the host identifies them as distinct files. For new names that differ only by case, Mercury needs to establish that the parent directory distinguishes them.

### Local composer capture

Stock Ink sends `!command` and `{!command}` through `shell.exec`. The gateway checks the private native attachment, session origin and frozen backend before starting a process. The session’s launch directory supplies the working directory. Commands receive no interactive input and have a 30-second execution deadline. Most use a fresh `/bin/sh` or Windows `cmd.exe`. Supported standalone Git reports use a directly resolved executable, and the Windows `more` reader uses System32’s `more.com`. Ordinary operator environment variables reach the child. Mercury-managed credentials and shell startup hooks are removed. The response carries the native exit code and the final 4,000 characters of stdout and 2,000 characters of stderr after newline normalization and redaction. Capture leaves the session transcript and admission queue untouched.

For an authenticated local composer, the session directory is the starting directory for ordinary file reads and directory listings. Relative paths such as `..\notes.txt` on Windows and `../notes.txt` on POSIX can reach a sibling file. Absolute local paths also work. A plain `!` command displays the captured output. Interpolation with `{!…}` includes it in the submitted prompt. Missing files return the native command's exit status and diagnostic. Input redirection also accepts ordinary parent paths. Output redirection retains its narrower rules for local targets.

Windows recursive and wildcard `findstr` searches support one local file operand and use a bounded list of checked files. Selected filenames must be ASCII for the native `/F` path list. Windows working-tree Git reports run with a one-process limit. Git operations that require external filters can return an error. The pip version query uses the trusted interpreter’s isolated mode, which excludes workspace and user-site module overrides.

The native classifier checks the pinned stock rule tables and recognizes platform-specific command forms, including pipelines, file redirection, conditional chains, selected file utilities and literal Python script invocations. It returns `dangerous_command` for unclassified forms. The differential driver `scripts/verify_stock_composer_shell.py` exercises both owners using the stock private client. `scripts/verify_stock_ink_composer.mjs` exercises the pinned Ink renderer and composer hooks. `scripts/compare_composer_classifiers.py` compares the two classifiers without executing the input commands. Build the Rust driver with `cargo build --locked -p mercury-engine --example composer_classifier`. Its JSON report counts differences in both directions, and a disagreement causes a nonzero exit status.

A minimal native conversation is:

1. `runtime.describe {}`
2. `session.create {"request_id":"unique-create-id","source":"gui","title":"Example","cwd":"/existing/project"}`
3. `prompt.submit {"session_id":"returned-id","submission_id":"unique-send-id","text":"Explain this project"}`
4. Consume `message.start`, `message.delta`, `message.interim`, `tool.start`, `approval.request`, `tool.complete`, `message.complete`, and `session.info` events as applicable.
5. For a tool card, send `approval.respond {"session_id":"…","prompt_id":"…","execution_generation":1,"choice":"once"}` or `"deny"`.
6. On reconnect, mint a new ticket and `session.resume` before sending or responding. Resume's `prompts` array restores cards even when their original events were missed.

When a tool awaits approval, Mercury publishes `session.info` after registering the pending request. Stock Desktop uses that event to refresh `approval.pending` on a legacy socket and sends the selected choice through `approval.respond`.

`session.events.since`, `session.resume` and `session.activate` take a JSON-RPC request ID. Resume can take a `last_sequence` (or `last_seen`) and `replay_epoch`. If replay ran before attachment on the same socket, resume also accepts the saved replay cutoff. The reply gives the current snapshot through `last_sequence`. When the new attachment has a catch-up tail, the reply also gives `replay_from_sequence`. Events after that cursor through the snapshot sequence follow with `replayed: true`, then ordinary live delivery continues. Clients applying the full snapshot advance their state directly to `last_sequence`. When the cursor cannot be replayed, the reply sets `snapshot_required: true`. Use its transcript and pending requests to reset local state, or resume with `omit_messages: false` to retrieve the full snapshot.

A session's `replay_epoch` changes whenever its in-memory event stream is recreated. Match both epoch and sequence when resuming. Each subscribed session has its own bounded event backlog. If it falls behind, the gateway sends an unsequenced `session.replay_gap` for that session with its epoch and latest sequence. Resume that session to restore delivery. Other subscriptions and RPC replies remain on the same socket.

Events use `{"jsonrpc":"2.0","method":"event","params":{"type":"message.delta","session_id":"…","seq":3,"replay_epoch":"…","execution_generation":1,"payload":{"text":"hello","turn_id":"…","segment":0,"offset":0}}}`. Delta offsets count UTF-16 code units, matching the first-party renderer; interim segments have independent offsets. Complete events use upstream statuses `complete`, `error` or `interrupted`. Approval events expose both canonical `prompt_id` and legacy `request_id`.

Reply text the engine has already queued for one turn is published as one `message.delta` per
batch: the chunk that opens a text run keeps its own delta, chunks queued behind it fold into
the next one up to 4 KiB, and a non-text event ends the batch and keeps its place. A batch
carries its first chunk's offset, so client offsets stay contiguous, and a provider that
returns a whole reply in immediate chunks no longer fills the backlog or forces a recovery
snapshot.

When a turn reaches inference, `message.complete` and its durable receipt include a `route` object with the effective `provider` scope and `model`. CLIProxyAPI routes also report their group and wire when applicable. The reported route can reflect a fallback from the saved primary selection.

## Stock client OpenRPC changes (56b897886c)

The pinned client surface is Hermes v0.23.3 at `caafe5389ae585ef77387a962aee05b1bcf17029` (the stock `?token=` WebSocket dial) checked against the v0.23.5 contract at `a428f5344f777ccafe389c79d5b09384abef1437`; the upstream audit range runs through `56b897886c`. [The router fixture](tests/openrpc_stock_behavior.rs) exercises every row over the stock `?token=` connection and with a one-use HTTP session ticket from `POST /api/auth/ws-ticket`. The latter uses `native_dial` with `local_native = false`. An owner ticket grants different authority and is outside this comparison. The additions return `-32601` (`method_not_found`) and the revisions return `4001` (`unsupported_control`) on stock. The two `4403` results apply to the HTTP session peer only. No entry is a disabled-plugin operation.

| Method | Change | Request shape (`params`) | Observed reply | Owner |
| --- | --- | --- | --- | --- |
| `client.activity` | addition | `{sessions[], idle_seconds, basis, can_alert?, away?}` | `-32601` on stock and HTTP session. `client.capabilities` answers `{server_requests:[],declines_not_shown:false,canonical_clarify_batch:false}` with no `client_activity` flag, so a stock client would not send it. | #320 |
| `groups.members.update` | addition | `{profile?, room_id, event_id, expected_revision, members[]}` | `-32601` on stock and HTTP session; not in the pinned contract or `METHODS`. | #300 |
| `shared_metrics.desktop_connections` | addition | `{profile?, day, inventory?, used_kinds?, used_count?, switches?}` | `-32601` on stock and HTTP session; other `shared_metrics.*` names are pinned but this one is not implemented. | #295 |
| `vault.update` | addition | `{profile?, id, label?, origin?, secret?}` | `-32601` on stock and HTTP session; `vault.add`/`list`/`lock`/`remove`/`preview.fill`/`source.set`/`sources` are pinned, `vault.update` is not implemented. | #288 |
| `bot_relay.deliver` | revision | `{profile?, message, id, session_id?, author?, notification_category?}` (Mercury also accepts `from_profile`/`from_handle`/`from_connection`) | Stock `?token=`: `4001`. HTTP session: `{status:"queued", delivery_id, profile_home, session_id:""}` — `session_id` stays empty while no Bot Chat admission exists; `id` outside 32–64 lowercase hex answers `4090`, an unknown profile `4092`. | #325 |
| `mcp.catalog` | revision | `{profile?}` | Stock `?token=`: `4001`. HTTP session: `{servers:[]}` — already the revised contract's deprecated empty answer; the bundled catalog is gone. | — (conforms) |
| `mcp.servers.add` | revision | `{profile?, name, preset?, config?, bearer_token?}` | Stock `?token=`: `4001`; HTTP session: `4403` (`PRIVATE`). Handler shape (in-process peer, `src/methods/tests/mcp.rs`): `{ok:true, name, server:{…}}`; a preset alone answers `4063` "Unknown MCP preset" (the catalog is empty) and `stdio` is deferred. | — (conforms) |
| `mcp.servers.test` | revision | `{profile?, name, refresh?}` | Stock `?token=`: `4001`; HTTP session: `4403` (`PRIVATE`). Handler shape (`src/methods/tests/mcp.rs`, #488): `{ok, tools, error, oauth_needed}` from a cold probe — `refresh` is accepted but ignored; unknown names answer `4064`, disabled servers `ok:false` without probing. | — (conforms) |
| `skills.reload` | revision | `{session_id?, profile?}` | Stock `?token=`: `4001`. HTTP session: `{output:"N skills installed", result:{added:[], removed:[], total:N}}`. Gap vs the revised schema: `result.unchanged` and `result.commands` are absent (skills are read per turn, so nothing is cached to diff). | #290 |

## Prompt cache maintenance

Each profile served by `gateway host` inherits the host's optional optimization plugin. Before a paid refresh the engine reloads the selected profile. A change to the model's routing rule or secret redaction makes the previous prompt ineligible.

`session.usage` reports `prompt_cache` for the selected account, endpoint and model. Its `state`, `remaining_ms`, eligibility and USD estimates describe the last metered prefix held by this owner. An unsupported route, an account switch or an owner restart cannot replay it. The existing `cache_ttl` field still describes the last request that carried cache marks. The total `keep_alives` and token counts include metered refreshes. Per-request ledger rows retain their original model, route, tier and `keep_alive` flag.

The bundled gateway includes the optional Rust optimization plugin. A gateway built without the `optimization` feature reports usage normally and retains no prompt for a paid refresh. Each route also requires explicit permission in its rate card. Only counts, prices and timing reach the plugin. The host keeps credentials and prompts private.

Set `prompt_cache_prices` to a list of rate cards for direct Anthropic-compatible or supported OpenRouter routes. Each entry takes the canonical `base_url`, `model`, and USD per million tokens for `input`, `output`, `cache_read`, `write_5m` and optionally `write_1h`. Omit `write_1h` for a five-minute-only route. Enter the prices for your own provider and plan. Setting `allow_keep_alive` to true on that route opts in to one possible refresh per real turn. The default list is empty.

An attached private client can explicitly request `session.compress` with `action: "keep_alive"` and `session_id`. Only the last tenth of a warm window qualifies. The owner estimates the refresh at the prefix read price plus uncached input and one output token. It sends only if that cost is below the next write minus a cache read. The estimate assumes another request would otherwise miss this prefix. Actual savings depend on the next request and how the provider treats the prefix.

The owner keeps at most one 1 MiB replay in memory for a priced, opted-in direct key. It discards the replay on a new turn, context change, restart or refresh attempt. No background timer sends provider requests. A refresh never executes returned tool calls or creates a chat message.

### When a conversation summary fails

If an ordinary summary times out or returns no usable answer, Mercury keeps the last usable summary and finishes the remaining turns locally. It stops requesting more pieces for that compression. The local summary records declined tools as **not run** and points to the original result by turn and entry, both counted from one. Tool output and arguments stay in the stored transcript. The fallback keeps up to 16 KiB, including up to 4 KiB for recent refusals. It works with the optimization plugin disabled.

### Preparing a summary before a long chat fills up

On a direct Chat Completions route with an explicit API key, set `prepare_summary_budget_micros` on the matching `prompt_cache_prices` entry. The amount is in millionths of a US dollar per attempt. For example, `50000` allows an estimated five cents. The default is zero, and the largest accepted value is 10000000. This choice is independent of `allow_keep_alive`.

The optional optimization plugin decides when to propose this work. Without the plugin or with a zero budget, the gateway schedules no background summary request. A response stopped at its token limit is metered once and discarded. The engine checks the profile's current routing rule for the model before sending, saving or reusing a summary. If that rule changes during a request, the owner records the usage once and discards the reply.

Once reported usage reaches 80% of the chat's compression budget, a completed operator turn can prepare a summary in the background. This requires a known window and an idle native conversation. The owner skips managed logins, native Responses routes, alternate routes, queued work, cancelled turns and unattended runs. It allows one attempt per source window, including across restarts. An attempt has no tools or retries, a 30 second timeout and a maximum of 1024 output tokens. The preflight estimate uses prompt bytes plus framing at the highest configured prompt rate and the full output allowance. Provider billing can differ from that estimate.

`session.usage` counts metered attempts in `prepared_summaries` and their estimated cost in `prepared_summary_micros`, including paid replies later discarded. Preparation leaves the transcript untouched. Manual and automatic compression require the plugin to reuse a prepared reply, even after restarting. Reuse requires a smaller reply for the same conversation, source turns, tool calls, provider credentials, prices and redaction policy. Rewinds and committed compressions retire the candidate. Newer turns stay in order. If no valid candidate remains, the usual inline compression still applies.

## PDF page rendering

The default gateway build links the optional Rust document plugin, which renders PDF pages through the host's `pdftoppm` renderer (from poppler-utils). Core owns attachment limits, staging, cleanup, credentials and provider selection; the plugin only checks renderer availability in `PATH` without starting a process and renders requested pages at 150 DPI. `pdf.attach` queues each rendered page as an image in the session's staged set, with a 4 MiB decoded limit for inline PDFs, a 50 MiB limit for local paths, 25 pages per call and a 120-second render timeout.

The renderer may stop at the end of a shorter document. A missing first or intermediate page fails the entire batch before staging.

Before advertising `pdf.attach` in `rpc.discover`, the gateway checks both that the document plugin is bundled and that its renderer is available. A gateway built without the `document` feature answers `-32601` for `pdf.attach` and omits it from discovery. A profile whose host lacks `pdftoppm` also omits it from discovery, and a direct call answers a static 5028 `render_failed` naming the missing renderer. Ordinary attachments (`file.attach`, `image.attach*`, `media.attach*`) and provider chat continue to work in both cases. Each profile served by `gateway host` inherits the host's configured document plugin.

## Provider routing and recovery

### Preferred account recovery

To pool API keys, save each account as a separate endpoint in this profile. Set `credential_pool` through the private profile settings with the canonical `base_url`, one exact `model` and `endpoints` containing two to eight saved endpoint IDs in preference order. For example, a local test provider can use `{"base_url":"http://127.0.0.1:8080/v1","model":"example","endpoints":["primary","reserve"]}`. Use the IDs returned when saving the endpoints. Keep secrets in the endpoint store. Set the option to `null` to disable pooling.

The pool applies only to unpinned primary turns on the selected direct API-key route. Each turn starts at the front of the list, skips cooling accounts before catalog discovery, and checks the saved scope, model, capabilities and profile routing policy. The provider must list that model. When no member qualifies the turn fails. An authentication rejection takes that key out of the pool until replaced. A late rejection cannot disable a new key. Removing an endpoint also prevents its reuse on a later model request in the same turn.

If the pool runs out of eligible keys, the error identifies skipped entries by their position in `endpoints`, starting at 1. Check the saved endpoint for a missing key, replace a rejected key, or wait for a rate limit to clear. If a provider refused a request, the review keeps its HTTP status when available. It omits the response body, endpoint names, addresses and key values. If another key qualifies, the turn continues without prompting for sign-in.

A pooled usage row carries an opaque suffix derived from the endpoint ID, so a switch of account stays visible without recording display names or key material. Other routes retain their existing fallback policy. Managed sign-ins keep their grant-based cooldown across token renewal.

### Model fallbacks

The active conversation, its Python callbacks, auxiliary structured completions, delegated children, scheduled runs, and native memory queries carry the selected route together with its group and transport. A saved endpoint ID and credential scope fence queued turns and background copy work. An older CLIProxyAPI submission whose provider binding cannot be recovered needs a fresh submission after the operator selects a provider. Switchboard slots with explicit saved endpoints keep their own bindings.

Each resolved route is classified by wire protocol (`chat_completions`, `responses`, `anthropic_messages`), authentication family (`api_key`, `managed_oauth`, `local`, `plugin_proxy`), and advertised model capabilities (`tools`, `reasoning`, `images`, `structured_output`, `context_window`). Profiles can configure `provider_routing` (`sort`, `only`, `ignore`, `order`, `require_parameters`, `data_collection`, `free_only`, plus spelling-tolerant per-model overrides under `models`). On OpenRouter endpoints, the resolved rule is sent as the `provider` routing object and omitted on Nous Portal and direct providers.

Mercury can refresh a rejected managed sign-in once. Brief transient failures can retry the pending request once. Expired credentials, rate limits, and quota errors advance to configured fallback routes within the selected profile while honoring cooldowns, cost/privacy rules (`free_only`, `data_collection: deny`, `only`, `ignore`), and required model capabilities (`tools`, `images`, `reasoning`, `structured_output`). Free-only fallback requires an advertised free price or a verified OpenRouter free model. When no eligible fallback remains, Mercury surfaces why each candidate was skipped. Mercury checks the fallback context window and can summarize earlier turns before sending the conversation to it.

A failure after assistant output preserves the partial reply and settles the turn with an error. Structured continuations retain local tool results when a pending provider request is retried. Embedding work stays within its selected embedding route and dimensions. Automated fixtures cover Chat Completions, Responses, Anthropic Messages, local, CLIProxyAPI, and OpenRouter/Portal routing separation without live paid accounts; live-account verification is recorded separately in release evidence.

### Subscription checkpoints

Set `subscription_compaction` to `true` in the profile to allow server-side compaction on the signed-in ChatGPT subscription Responses route. It defaults to `false`. Mercury checks the catalog endpoint, managed grant and active route before sending a bounded threshold. A custom endpoint, proxy, fallback account or manually entered key cannot opt in by model name.

Mercury keeps the readable transcript and tool outputs. A later request can resume from the newest sealed checkpoint on that route, carrying forward the remaining messages and paired tool results. Changing credentials, switching routes, rewinding or opting out prevents replay. A rejected option or checkpoint before streaming can be retried once with the readable input on the same credential. If replay becomes unavailable during request preparation, Mercury fits the readable transcript before sending it. Mercury removes a rejected checkpoint from that route and fits the readable transcript to the context budget before retrying. If the transcript still exceeds the limit, the request stops.

An attached private client's `session.compress` asks the same subscription to seal an idle conversation at once. The request repeats the conversation's pinned instructions and tools, carries the conversation through its newest finished reply and ends in one `compaction_trigger`. Work the model has not answered (tool results without a reply, or a message alone) stays out of the request and is sent again after the checkpoint on the next turn. Mercury accepts only a completed response that carries a checkpoint the conversation does not already hold, attaches it to that finished reply and keeps every readable turn, so the reply reports `checkpoint: true` and no summary replaces earlier messages. The request is bound to the signed-in grant: if renewal returns another account, or the route no longer qualifies, nothing is sent. A conversation with no finished reply, a refusal, an unfinished or repeated response, a timeout and every other route fall back to the local summary with `checkpoint: false`. Tool calls in the response are never run.

## Kanban workers

Enable the bundled queue for one profile by creating an empty regular file at `plugin-data/kanban/enabled` under that profile's data directory. Use a private owner connection to the running gateway. Desktop can stay closed. Removing the marker hides the methods and stops new board operations. Already admitted turns keep their native receipts. The plugin opens `plugin-data/kanban/boards.sqlite3` on demand.

The following requests illustrate one board. Each line gives an RPC method and its parameters.

```text
kanban.board.create {"board":"docs","lanes":{"draft":1,"review":2}}
kanban.card.create {"board":"docs","task_id":"intro","lane":"draft","title":"Write an introduction","attachments":{"notes.txt":"For new users"}}
kanban.card.create {"board":"docs","task_id":"proof","lane":"review","title":"Review the introduction","dependencies":["intro"]}
kanban.claim {"board":"docs","lane":"draft","worker":"writer","request_id":"pick-1"}
```

- Pass the returned `claim` object's `task_id`, `run_id` and `claim_lock` together with `board` to `kanban.run` or `kanban.cancel`. If the reply was lost, repeat the same claim request. Keep its lock private. An empty lane or one at capacity returns a null claim.
- Use `kanban.list {"board":"docs"}` to reconcile outstanding receipts and read cards and the last 512 changes. Claiming also refreshes receipts. Once a session is bound, repeating a run only reads its native receipt. An uncertain outcome keeps the lane occupied. Check that session before taking further action.
- To retry a failed, cancelled or misconfigured card, send `kanban.retry` with the board, task ID and run ID. You can supply a corrected `model` or `provider`. Claim the card again with a fresh request ID. A definitive terminal gateway `error` marks the card failed and releases its lane. A receipt with `result.unknown_execution` keeps the lane occupied for reconciliation. A temporary profile read error keeps the original claim available for `kanban.run`.
- Supply a card's optional `provider` as `endpoint:<saved-id>` to select a saved endpoint. The optional `model` overrides its default. Leave both out to use the owning profile's turn settings. Text attachments are included in the prompt. The maximum combined prompt is 64 KiB. A board holds up to 256 cards and 4,096 issued claims, subject to its storage limit.

### Optional pull request checks

To hold dependent cards until a public GitHub check passes, include a requirement such as `"check":{"owner":"acme","repo":"example","pull":7,"context":"build","app_id":17}` when creating a card. After its worker completes, send `kanban.verify` with `board`, `task_id` and `run_id`. Only this explicit request contacts GitHub. The bundled `kanban-github` feature reads public data without credentials.

Verification reads the [pull request head](https://docs.github.com/en/rest/pulls/pulls#get-a-pull-request) around the [check runs](https://docs.github.com/en/rest/checks/runs#list-check-runs-for-a-git-reference) and [combined status](https://docs.github.com/en/rest/commits/statuses#get-the-combined-status-for-a-specific-reference). A legacy status can satisfy an unpinned requirement. With an App ID, a matching check run must show that App and the current head. A legacy status remains visible as unattributed. The card stays in `awaiting_check` if the integration is unavailable, the head changes, or a response exceeds one 100-item page. Retry verification after resolving the reported problem.

## Native slash commands

Use `commands.catalog` to discover commands, aliases and argument hints for the current connection. `command.complete` accepts a `prefix` such as `"/cron "`. `command.resolve` accepts an exact `name` and returns its canonical name and metadata. All three accept an optional `session_id` to filter commands by the socket’s current attachment and session source.

Invoke `slash.exec {"command":"/help"}` for text help. Add a command name to describe one action. Pass `session_id` to run a chat command against an attached session. Use `/new` to create and attach a conversation. Chat commands include `/title`, `/model [name] [--provider <provider>]`, `/queue`, `/steer`, `/stop`, and `/approve [id]` or `/deny [id]`. With no ID, approval commands require exactly one pending tool request. Edits with a caller-supplied `request_id` also use the original `expected_revision` and, for model changes, `expected_generation` on retries.

`/cron list` is available to native callers. Adding a routine with `/cron add <schedule> -- <prompt>` and changing routines require the private profile connection, as do changes to `/approvals`. Checkpoint commands require the profile’s checkpoint setting. Restoring checkpoints and compressing history require an idle chat. `/cpa` and `/identity` require their profile features and a private connection with an active local chat. Existing plugin commands use that same attachment policy.

Python plugin commands use the same chat identity as that chat's tool callbacks. A plugin can request a one-time approval for its own tool through the gateway's normal approval prompt. Unattended turns decline these requests.

An agent routine can return `[SILENT]` as its final reply to skip delivery. The run completes and keeps its conversation history for the model and the audit record, while local viewers receive no marker text or placeholder reply: a silence-eligible turn holds its reply text until the verdict, publishes a real answer once (also at a late steer), and projects the marker row as hidden with its row identity and paging intact. The stored receipt carries no reply text, so a replay or restart stays silent.

### Session loops

Use `/loop 5m check the fixture --times 3` on a private owner connection with the conversation attached. The first wakeup is due immediately. Add `--later` to wait one period, or omit the interval for a cadence that backs off when replies stay the same. `--forever` removes the default budget, and an explicit `--times` still limits the number of wakeups. `--until` takes an evidence-based stop condition.

Use `/loop status`, `/loop pause`, `/loop resume`, and `/loop stop` on the originating conversation. Setting a new loop replaces the existing definition. Pausing, stopping, or replacing a loop cancels its queued wakeup. Work already running can settle under its original receipt. A retry with the same `request_id` returns the original control response.

Wakeups use the conversation’s durable queue and unattended approval policy. An interrupted wakeup or a wakeup with an unknown result pauses the loop. Recover unknown work through its admission receipt before resuming. Archived conversations hold their loop, and history compression keeps it attached to the same session.

`/heartbeat` and `/hb` return a migration hint for `/loop … --later --forever`. Check the catalog for commands available in this build.

### Standing goals

`/goal <objective>` sets a standing goal on a private owner connection with the conversation attached. A goal is a session loop that continues right after each turn. Its objective is criterion 1. `/subgoal <criterion>` adds a criterion, `/subgoal remove <number>` removes one, and `/subgoal clear` keeps only the objective. Use `/goal -- <objective>` for an objective that starts with a control word. `continue`/`resume` accept only an optional signed-integer turn count; any other trailing text is rejected. Other non-destructive control words with trailing words still control and report the text they ignored. `/goal status`, `/goal pause`, `/goal continue [N]`, `/goal resume [N]` and `/goal clear` control it like `/loop`. `continue` and `resume` grant a fresh round of N turns (default: the goal's own budget), keeping the objective, criteria and recorded evidence. A conversation has one loop or one goal; setting either replaces the other.

After each wakeup a judge reads the reply against the goal's criteria and records evidence, with the wakeup number, for each criterion the reply proves met. The goal completes only when every criterion has evidence. Each criteria edit advances the goal's `revision`. A judgment made against an older revision records nothing, and a wakeup of a replaced goal cannot settle its replacement. Adding a criterion to an achieved goal reopens it with a fresh budget.

While a delegated task is queued, running or cancelling in this chat, the gateway holds the next goal wakeup and any scheduled attachment check. Waiting consumes no goal budget. The next scheduler poll after the final child settles can use the same pending wakeup. Pausing, clearing or replacing the goal still cancels its queued wakeup. An ordinary background terminal does not hold the goal.

The judge can park a goal for one minute to one hour while it waits on a background operation. A blocked judgment, an interrupted wakeup or an unknown outcome pauses the goal. Settle any unknown receipt before resuming. The goal pauses after 20 wakeups and the status line shows the remaining allowance, after a reconnect or restart too. At that limit, `/goal continue [N]` grants another round of N turns (default 20), and `/goal resume` is the same command. Each continuation advances the goal's round, so a judgment made in the previous round records nothing.

If the only missing input is an attachment named in the objective and the latest reply, the judge can return `needs_user` with `missing_attachment` set to that exact filename. The private owner checks after 2 minutes, then 5 minutes, then 10 minutes. Each check costs one remaining wakeup. The gateway looks only for a new completed operator turn with that file in this conversation and verifies the stored snapshot. It makes no model or tool call during the check. A successful check lets the next normal wakeup continue with the remaining budget. The file grants no permission and supplies no approval.

The desktop shows the selected chat's goal above the composer, with a one-click dismiss while a current snapshot says it is done or idle for six hours with no turn running, no awaited reply and no parked barrier. The dismiss is the same `goal.clear` and sends the snapshot's revision; a failed or aged read offers nothing.

`/goal status` shows the blocker, count and time to the next check. The session control goal includes `blocker`, `blocker_checks` and `next_blocker_check_at` in Unix seconds. A restart keeps the count and next deadline. Pausing explicitly, clearing or editing the goal retires outstanding checks. If all three checks miss, or the budget runs out, use `/goal resume` when ready.

## Persistence and limits

On Linux, terminal jobs, scheduled scripts and composer commands that run through `/bin/sh` or pip start with `oom_score_adj` 1000, so a full memory limit ends them before the gateway. Direct Git reports, MCP servers and plugin processes keep the gateway's score.

A local owner binds its control socket before restoration. Discovery keeps that connection open within one 15-second startup budget shared by the direct and parent-profile routes. Commands to an attached owner retain their three-second control deadline.

Startup scans the catalog, session settings and durable queue receipts on a blocking worker. The gateway admits eligible queues on its runtime after the scan. A damaged conversation is reported separately so other conversations can recover.

Conversation content and the gateway's turn records are saved together in the profile's `mercury.db`. Creation identity/model/source/cwd metadata lives alongside it in `gateway.json`; the catalog remains owned by `mercury-library`. The gateway cannot open a conversation while another desktop/process holds its exclusive engine lock; it reports a `session_busy` refusal. Close the other owner before opening that conversation through the gateway. Separate sessions can run concurrently.

The engine stores the active system instructions and ordered tool definitions as conversation metadata. They survive a reconnect and a gateway restart. Native backups carry the snapshot. A new or older conversation without a saved snapshot creates one on its first eligible model request. Tool execution continues to check current availability and permissions.

The system instructions include the project instruction files of the conversation's workspace, read when the instructions are first stored. One kind is used, first match wins: the nearest `.mercury.md` or `MERCURY.md` (legacy fallback `.hermes.md` or `HERMES.md`) up to the git root; every `AGENTS.md` from the git root down to the workspace, where an `AGENTS.override.md` replaces the `AGENTS.md` beside it; `CLAUDE.md` in the workspace; then `.cursorrules` and `.cursor/rules/*.mdc` in the workspace. Outside a git repository only the workspace itself is read. A file or link that resolves outside the project is ignored, and a file longer than 20,000 characters keeps its start and end. Restricted and text-only conversations read none. Two conversations in different worktrees each get their own files. An edit reaches new conversations and a conversation after `session.context.refresh`; a running or resumed conversation keeps its stored instructions.

After editing profile instructions or changing tool availability, an attached private client can call `session.context.refresh` with `session_id`. A response with `status: "refresh_pending"` means that the next eligible request will adopt the new configuration. Finish or settle running and queued work before requesting refresh. If the private client uses `session.compress` to summarize earlier turns in an unarchived conversation, a successful summary also starts a fresh snapshot on the next request. Automatic compaction and a compression response with `status: "noop"` keep the current snapshot.

Native `prompt.submit` admissions are stored with the transcript in `mercury.db`. A retry with the same submission ID and original payload returns the saved admission even after a queue edit or restart. Reusing that ID with a different payload returns `admission_conflict`. A started admission with an unproven outcome reopens as `unknown` and holds the queue until it is resolved. [Chat lifecycle](../../docs/architecture.md#reconnect-and-recover) · [Queued edit and restart fixture](tests/websocket.rs)

Resume the session and get the admission with `prompt.receipt`. Check any possible external effects before calling `prompt.resolve_unknown` with the receipt's admission ID and execution generation. A successful response records a terminal `interrupted` receipt with `result.unknown_execution: true` and lets the gateway start the next eligible queued turn. Repeating the resolution with the same generation returns the existing receipt. If the generation has changed, reload the session and confirm the current receipt before acting. From a terminal, attach with `gateway chat --interactive --session ID` and use `:resolve ADMISSION`.

The engine sets the tool approval deadline from `approval_timeout`. The gateway closes a timed-out request with one `approval.settled` event carrying `status: expired`. A reconnect replays that decision. Late answers cannot run the tool. Approval requires an offered choice, so a deny-only request cannot grant access.

On restart, eligible queued heads resume through their producer's recovery path. Only a controller of the failed admission may retry a queued claim. Editing that admission keeps the retry available. Queued text cannot be steered into a turn in another workspace. Older Teams background requests without a verifiable grant stay parked, including unfinished members of a group whose first turn has completed. Cancel and resubmit them with a current grant. An unknown execution blocks later work until an attached native client resolves it. Interrupting an active session parks its queued followers for explicit `prompt.resume_parked`. If the workspace has changed, restore the original workspace before resuming bound work, or cancel and resubmit it for the new workspace. [Turn authority and recovery](src/authority.rs) · [Turn controls](src/turn_control.rs)

Event replay uses up to 512 events and 512 KiB per loaded session in the current owner process. After a gap, restart or uncertain reconnect, attach and reconcile using history and the durable admission receipt. The baseline has known replay and attachment races. Rename and model mutation receipts and turn correction receipts have separate 256-entry in-memory limits. Rewind persists its retry receipt with the shortened transcript. [Replay issue #75](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/75)

The listener loads at most 64 sessions and accepts up to 32 sockets. WebSocket frames and messages are capped at 6 MiB and prompts at 256 KiB. One socket keeps state transitions, turn controls and control reads such as `session.status` in wire order. Up to four projections run concurrently. These include `session.events.stats`, `session.search` and, for a live subscription, `session.usage`, `session.context_breakdown` and `session.stats`. Up to eight more reads can wait for a slot without delaying a prompt. At that limit the dispatcher stops draining its eight-request queue until a slot frees up. Closing, detaching, activating or resuming a session waits for pending reads. Replies carry their request ID, so concurrent reads may answer out of order. The owner disconnects slow clients when their outgoing queue fills. Disconnect leaves the turn and pending approvals with the owner. Deadlines and explicit interruption still apply. Drain gives admitted work time to settle before the owner saves any remaining interruption or recoverable state and releases ownership. A failed commit leaves the on-disk claim uncertain for recovery.

Every admission records who asked for it: the profile, the session, the workspace, the actor and the execution generation. A tool approval is settled only by a transport that speaks for that actor at the current generation, so another signed-in account, a scoped grant or a read-only peer is refused with `approval_owned_by_another_actor` (or `stale_generation`) and the tool does not run. An operator supervises member, delegated and produced work; a scoped grant settles only what that same grant admitted. [Settlement identity](src/permissions.rs) · [Refusal fixture](src/socket_tests.rs)

The backend roadmap covers wider shared-host profile routing, history workflows, service readiness and owner-backed HTTP APIs. Optional MCP servers connect through the Rust engine. [Backend parity plan](../../BACKEND_PARITY_PLAN.md)

Check [native operations](#supported-operations) and the [parity inventory](../../FEATURE_PARITY.md#gateway-contract-inventory) before relying on a stock method or mutation.

## Channel handoffs

Build with `cargo build --locked -p mercury-gateway --features handoff`. Create an empty regular file at `<profile>/plugin-data/handoff/enabled` in the chosen private profile. Connect as its local native owner and check `rpc.discover`. Removing the file hides and disables the three methods. The gateway continues processing committed deliveries, including recovery after a restart.

Use `handoff.request` with a stable `request_id`, an existing authorized `route` and explicit `text`. The gateway checks the destination and stages the message in the same transaction as the queue entry. Only the supplied text is shared. The plugin never copies a session transcript or picks a fallback channel. Retrying the same request returns the original delivery. Changing its route or text fails.

```json
{"jsonrpc":"2.0","id":1,"method":"handoff.request","params":{"request_id":"build-42","route":"<route ID>","text":"Build 42 passed"}}
```

`handoff.state` accepts `{"request_id":"build-42"}` to reconcile one entry. Each result has `request_id`, `route`, `position`, `delivery_id` and `state`. To read a channel queue, pass `route` alone for the first 50 items in order, then the same `route` and the last `position` as `after`. An empty `items` array ends the list.

`handoff.fail` takes `request_id` and the matching `delivery_id`. It returns `applied: true` only when it first records a gateway rejection or discard. A late report leaves an existing result intact. A different receipt is refused. Pending, blocked and uncertain entries remain with the gateway. Check `messaging.status` and use the existing `messaging.resolve_delivery` procedure for uncertain parts. Only a confirmed send becomes `delivered`. A `partial` or `submitted` result keeps that distinction.

See the [adapter contract](ADAPTER_CONTRACT.md#channel-handoff-receipts) and [owner connection tests](tests/handoff.rs).

## Messaging approval cards

When a tool call needs approval in a chat, the card shows the call as `name(arguments)` inside a code fence. A fence that would collide with backticks in the command gets longer. Each adapter declares how much prompt text it can send in one message. The gateway fits the card to that limit, so the platform never cuts it.

| Platform | Prompt text limit |
| --- | --- |
| Slack | 2,800 UTF-16 units, counting `&` as 5 and `<` or `>` as 4 |
| Discord | 1,981 UTF-16 units, after the `Approval requested` line |
| Telegram | 4,000 UTF-16 units |
| WhatsApp | 940 characters |

If the whole command does not fit, the gateway first sends it in its own fenced message, split by the adapter like any reply. The card then shows a shortened preview ending in "Preview shortened: the full command (N characters) is in the message above." The card is sent after that message settles. Approval counts only when the platform confirmed every part of that message. If any part was refused, discarded or only partly delivered, the card offers **Deny** alone.

A command can contain three backticks, which would end the fence early. If such a command is too long for the card, nothing is sent ahead of it. In that case, and when the full-command message fails, the card reads "Preview shortened (N characters) and the full command could not be shown here, so only Deny is offered. Review it in the CLI or Desktop app." The gateway refuses any approval for that card, including session or persistent approval. It does not rely only on the buttons shown. Who may answer, the redaction of the provider key, and the session and persistent choices granted by room policy are unchanged.

## Messaging reply files

A tool-enabled channel can request up to eight workspace files per reply with one `MEDIA:` line per file. Each file must be nonempty and at most 4 MiB. The connection must support attachments. The gateway accepts common UTF-8 reports and tables, PDFs, images, audio and video with supported signatures. It refuses hidden or protected names, links, suspected credentials, unknown formats and files that change during staging.

Workspace `.gitignore` and `.hermesignore` rules apply in that order at each directory. A more specific directory can override parent rules for reachable files. Unreadable or unsupported rules stop staging. The gateway preserves ordinary reply text and reports a refusal once without exposing the local path. A delivery retry reuses the approved snapshot for that connection.

## Scheduled output

The gateway commits a successful script or agent result to run history before publishing it to the saved channel or profile Inbox. The scheduler can resume publication after restart from that record and reuse its outbox intent or Inbox item by run ID.

A private local scheduler adapter can request one wakeup through `cron.manage`. Send `action: "arm"` with the owner's exact `profile_id` and `job_id`. Keep the returned `token` private. At the returned UTC `fire_at`, send the same fields and token with `action: "fire"` to the same owner. The window ends at `expires_at` (the routine grace period, capped at five minutes). Re-arming that slot, pausing, editing or deleting the routine revokes the ticket. Early, stale, wrong-profile and expired requests cannot start work. A busy or draining owner can be retried within the window.

The native timer stays active. An accepted fire and every valid duplicate share one scheduled `run_id`, even across an owner restart. The ticket retains the winning ID through expiry if run history is pruned. Check `status` for `accepted` or `duplicate` and use `cron.status` for the outcome. Manual Run now has a separate claim, consumes no scheduled repeat and leaves the slot available after the manual run finishes. No public webhook is installed.

Run history and native `cron.trigger` results expose `delivery` separately from the computation's `status`. A channel delivery can be `pending`, `queued`, `held`, or `missing_route`; a profile Inbox delivery moves from `pending` to `delivered`. The record includes the route and the outbox intent ID (or Inbox item ID) when one exists. Use a channel intent ID in `messaging.status` to inspect later transport outcomes. Desktop's Routines page reads the same profile Inbox store as the gateway's `inbox.list` and `inbox.read`: its Inbox tab lists the items, marks an opened item read, and links each result to its result chat, routine chat and routine run.

### Activate an imported routine

Use a private profile client. Inspect the paused entry from `cron.manage`
with `action` set to `list`. Check its `import_review_pending` flag,
`definition_revision`, prompt and time zone. Select a direct API-key
endpoint and model with `provider.set`. Confirm an active channel in this
profile, or choose local delivery or the Inbox.

Send `cron.manage` with `action` set to `activate_import`, the current
`profile_id`, `job_id`, `definition_revision`, canonical `base_url`, `model`
and an explicit `deliver` value of `local`, `inbox` or `channel:<route>`.
The owner checks the configured endpoint's model list without running
inference. If a saved profile default would send scheduled work to another
provider or model, the routine stays paused and its occurrence remains available.
The selected endpoint, model, revision and route must still match
when the owner saves the schedule. The returned `job` includes the destination
and `next_run_at`. A stale review or repeated request leaves the job unchanged.
No API key belongs in this action.

On restart, an older scheduled chat without an endpoint binding can resume
before its first submission if its saved model and workspace match and the
prepared provider still matches the job. Every new admission rechecks the prepared provider endpoint, model and
provider group before it creates a receipt. An existing admission receipt
takes precedence, so recovery never submits that occurrence twice.

### Profile Inbox consumer contract

To schedule a prompt, sign in with the enrolled profile owner’s account and open **Routines Inbox** → **New Inbox routine**. Enter a name, prompt and UTC schedule, then choose **Create routine**. For one run, enter `in 5m`. For daily delivery at 09:00 UTC, enter `0 9 * * *`. Recurring routines continue until paused or removed in Desktop. If confirmation is lost, **Retry creation** reuses the same request. After reloading the page, check Desktop for the routine before starting again.

The browser posts `scope`, `request_id`, `name`, `prompt` and `schedule` to `POST /api/webapp/inbox/routines` under the published prefix. The gateway checks the published origin, the live owner browser session and the form’s profile and owner scope. It uses the configured profile, UTC and Inbox delivery. Scripts, channels, model overrides and extra fields are rejected. This route grants no other scheduler operations. Password sessions, team members and native tokens cannot use it.

The scheduler stores the UUIDv7 request ID and a digest with the job. An identical retry returns the same `job_id` and `deliver: "inbox"` without changing the job. A changed request or deleted routine returns a conflict. A new request ID expires after 24 hours. Paused drafts and browser submissions share the existing deletion history.

Open **Routines Inbox** in the signed-in browser to read scheduled results. **Show run** matches the original run ID. On gateways without exact script-run lookup, older results can show a run ID with unavailable details. The delivered output stays readable. Open the result or source conversation when supplied. **Refresh Inbox** updates the shared read state, including older pages.

Set `deliver: "inbox"` when creating a scheduled routine (for example via `cron.manage` or `gateway admin routines create`) to publish completed results into the owning profile's durable Inbox in `mercury.db` without sending to external messaging channels. Explicit `channel:<route>` jobs continue to deliver only to their selected channel.

- `inbox.list` accepts `limit` (1–200, default 50) and `offset` (default 0). It returns `{items, unread_count, total_count, offset, next_offset}` newest-first for the served profile. Each item includes `id`, `run_id`, `job_id`, `job_name`, `session_id` (run chat), `routine_session_id` (originating routine chat), `delivered_at`, `preview` (up to 280 characters), `output`, `unread`, and `read_at`.
- For a result without a chat, pass its `job_id` and `run_id` to `cron.status` to filter that job's runs before the 20-row limit. A missing match returns an empty list.
- `inbox.read` (`id`, `run_id`, or `session_id`; optional `read` boolean, default `true`) updates the profile's shared read state and returns `{id, run_id, session_id, routine_session_id, unread, read_at}`. Use the run chat's session ID to acknowledge an individual result. Identifiers outside the profile or for a shared routine chat return `not_found`.
- Native CLI access: `mercury-gateway gateway admin inbox list` and `mercury-gateway gateway admin inbox read --params '{"id":"<run_id>","read":true}'`.

## Managed skills

An open conversation checks the profile's skill-tool setting on each turn. After approval or revocation, run `skills_list` again to see the current guides. Earlier messages keep their original text. The list flattens multiline descriptions into one row and leaves the full guide unchanged.

When two guides share a name, use the ID in the list. For example, `managed:release` belongs to the profile and `catalog:plugin/kit/release` belongs to the kit plugin. A plugin guide disappears if its owner is disabled or loses trust. The native curator only manages eligible profile skills. Pinning a profile copy excludes it from automatic archival while leaving explicit reviewed edits available.

Google Workspace is an official optional skill. Install it from **Skills** in the profile that will run the morning briefing. Mercury includes the document for offline installation. Connect your calendar and mail separately. Installing the skill grants no account access.

The desktop checks for an enabled copy before saving a briefing that depends on Workspace. Profiles that already have a copy retain their edits, review history and disabled choices. If two saved copies differ, Mercury keeps both inactive until you reconcile them. The template declares its required skills. Editing a briefing keeps those requirements. A new custom routine may mention Workspace without requiring it. Mercury recognizes earlier briefing templates when you reopen a saved job.

Successful reads of a managed skill through either `skill_view` or `skill_manage` count toward its recorded use. The idle curator uses recent activity when considering that skill for archival.

Profile imports stage enabled guides for review in the destination profile. Desktop labels the proposal **Profile import**. The private `skill.review.get` response and the approved managed skill identify the origin as `profile_import`. Approval records the destination's copy. Later edits and reviewed rollbacks preserve that origin. Older records keep their recorded attribution.

The preview identifies disabled guides that stay at the source. The last folder name becomes the managed skill name. When two or more enabled folders would create the same name, the preview skips every conflicting folder. Rename or disable the other copies in the source profile, then preview again. A linked file or folder inside a guide blocks staging of that guide so the operator can replace it with ordinary files before review. The import report flags a same-name conflict and leaves the destination copy unchanged. While Mercury retains a matching rejected review, repeating the import reports the rejection. After that review expires, importing again creates a new proposal that still needs approval.

The native `skill_manage` tool lists and reads profile-managed skills and stages changes for review. A proposal can create, edit, archive, or restore a skill. Edits carry the current skill revision and a list of supporting file changes. Approved active skills appear in `skills_list` with a `managed:<name>` ID and can be opened with `skill_view`.

In a private native conversation, `/learn <material>` drafts a skill from supplied text and native `@` references on the first line. `/refine [focus]` drafts a lesson from recent completed prompts and replies. Add `--skill <name>` before the material or focus to propose an edit to an active managed skill. The command returns the pending review ID and revision for the existing approval flow.

`gateway skills graph` shows managed revision history, proposal origins, and skill reads. `gateway skills curator status` shows the owner profile’s next pass and last outcome. `curator pause` and `curator resume` control background maintenance. Pin or protect a skill with its current revision to keep it eligible for normal discovery as it ages. `gateway skills restore <name> <revision>` recovers an archived skill with its saved files. `gateway skills rollback <name> <revision>` proposes returning an active skill to the files it held at an earlier revision; like any other change, it waits for review. Mercury keeps a copy of a skill's files each time an approved change alters them, so a rollback can reach any revision approved since then, or the files a skill held just before its first such change.

Use `gateway skills curator consolidate <target> <member>...` to request a model-assisted consolidation of selected eligible skills. Review and approve the pending target edit and any recoverable member archives through the managed skill review flow. The regular idle curator uses deterministic rules.

Review changes from the CLI while the profile gateway is running. `show` prints the exact changes and the revision to pass to `approve` or `reject`.

Profiles created by the version 2 history-search preview gain the skill history tables on open. Existing transcripts and search data are preserved.

```sh
mercury-gateway gateway skills list --data-dir /path/to/profile
mercury-gateway gateway skills show PROPOSAL --data-dir /path/to/profile
mercury-gateway gateway skills approve PROPOSAL REVISION --data-dir /path/to/profile
```

Run `mercury-gateway gateway skills --help` for rejection and protection commands. Pass `--bot NAME` to review changes for a bot in the current profile.

Desktop shows the proposal source beside the file changes when Mercury has recorded it. A review can come from `/learn`, `/refine`, a profile import, an agent or a skill consolidation. Older proposals with no recorded source show the skill names alone. The source of a proposed edit can differ from the origin of the installed skill. Approving a refinement or a rollback preserves that original attribution.

Use the private profile client to review a proposal. `skill.review.list` lists pending proposals, and `skill.review.get` takes a `proposal_id` and returns the exact file and state changes. Send its `proposal_id` and the returned `revision` as `expected_revision` to `skill.review.approve` or `skill.review.reject`. Approval applies the entire batch while every target still matches its reviewed base revision.

`skill.protect` takes a skill `name`, its numeric `expected_revision`, and a boolean `protected`. `skill.rollback` takes a skill `name` and an earlier numeric `revision`, and returns the pending review. These methods default to the gateway's profile and accept an owned `bot` name to select that bot's profile. The profile database retains approved skills, pending proposals and a bounded history of settled reviews.

A plugin guide and a profile-managed skill with the same name have separate owners. Rolling back the managed copy leaves the plugin and its permissions alone. If an update replaces a plugin guide or the owner withdraws access while a page is being prepared, the read fails without returning that page or counting it as a use. This includes changes made while delivery is waiting for a database writer. The final access check and usage commit hold the plugin and catalog locks together. Request the current guide again if it is still available.

## Headless Telegram

The stock adapter keeps every reply part in the original chat and topic. A missing reply target or deleted topic ends delivery at that part. Earlier confirmed parts stay sent. A formatting retry keeps the same destination and reply reference.

Before a topic has a session, an operator can use `/stop` to cancel their own pending media in that topic. When polling, Mercury holds that sender’s pending downloads in the topic until it processes a `/stop` from the same batch, even if a membership check takes longer than the album collection window. Replaying that stop leaves later uploads alone. In a running session, `/stop` still interrupts the active turn.

### Tools and approvals

With the profile gateway running, add `--tools` to the configure command to use the native Telegram adapter. This enables tools for the allowlisted direct users. Mercury uses the profile's tool and approval settings. Specify an allowlisted user with `--operator-id` to answer approval requests through Telegram's inline buttons.

```sh
mercury-gateway gateway telegram configure --tools --data-dir /path/to/profile --bot-token-file /path/to/private-token --allow-id 123456789 --operator-id 123456789
```

If the legacy bridge has saved polling state for a bot, use a separate bot for the native adapter. Both connections keep their own delivery history. The native adapter polls Telegram and needs a bot without an active webhook.

### Plain-text replies

A native profile can opt in to automatic plain-text replies to unthreaded private DMs from allowlisted Telegram users. Each bot and chat has a durable conversation in that profile. The conversation uses the configured model and profile persona. Incoming text is literal, and these turns have no tools, file or URL expansion, workspace context, plugins, or profile memory.

Stop the profile gateway before configuring it. Put the BotFather token in a private file and use numeric Telegram user IDs in the allowlist. Telegram long polling requires a bot without a webhook. Give each bot one active consumer.

```sh
mercury-gateway gateway telegram configure --data-dir /path/to/profile --bot-token-file /path/to/private-token --allow-id 123456789
mercury-gateway gateway run --data-dir /path/to/profile
mercury-gateway gateway telegram status --data-dir /path/to/profile
```

Repeat `--allow-id` for additional users. Omit `--data-dir` to use the default profile. The setup uses the existing native credential store, which seals tokens on supported profiles with a system credential service and otherwise uses a private settings file. On Unix the input file must have owner-only permissions. Existing manual inbox configurations keep their behavior until they opt in. The native JSON inbox and polling offset are imported once into the profile database. Only newly accepted messages enqueue agent turns.

Mercury persists accepted updates before acknowledging them to Telegram. Duplicate updates reuse the original record. The connector resumes queued work and sends committed replies after restart. Each chat advances in order, and an uncertain execution or send pauses later work for that chat. Telegram's explicit rate-limit response schedules a retry. A send with a lost or ambiguous response requires an operator decision because it may already have reached the chat.

Use the bot ID and update details from `telegram status` when resolving an uncertain result.

```sh
mercury-gateway gateway telegram resolve-delivery --data-dir /path/to/profile --bot-id 123456 --update-id 1001 --attempt 1 --resolution delivered
mercury-gateway gateway telegram resolve-execution --data-dir /path/to/profile --bot-id 123456 --update-id 1002
```

Choose `--resolution delivered` after confirming the reply in Telegram, or `--resolution discard` to abandon delivery. Resolving either outcome releases the chat without resending. Resolving an uncertain execution marks that turn interrupted and releases the chat. A deleted routed conversation is reported as blocked.

## Profile memory provider

Choose a provider in Desktop under **Settings → Memory & Context**, or set `memory_provider` in the profile's `agent-settings.json`. The setting applies to subsequent chat turns.

| Setting | Behavior |
| --- | --- |
| `auto` (default) | Use the Reliquary stock plugin when the profile is already enrolled. Otherwise, use the profile's existing Markdown notes. Automatic never enrolls a profile. Desktop shows which provider the gateway last reported and keeps the selection on Automatic. |
| `reliquary` | Enroll the profile and use its Reliquary owners for capture and agent-requested queries. Requires a build with the `reliquary` feature. |
| `notes` | Use Mercury's existing `MEMORY.md`, `USER.md`, and `memory` tool. The agent and user note controls apply independently. |
| `external` | Expose the designated external provider's MCP tools to the agent. Configure the HTTP MCP endpoint under **Capabilities → Connectors**, select **Use as external memory provider**, and enable memory and MCP tools. The provider defines its tools and storage behavior. |
| `off` | Disable native capture, memory tools, Markdown note injection, and the designated external memory connector. Other configured tools keep their own settings. |

Gateway and Desktop include the Reliquary stock plugin by default. Desktop lists it under **Capabilities → Plugins**. To build without it, pass `--no-default-features` to `cargo build -p mercury-gateway` or `cargo build -p mercury-desktop`. An explicit `reliquary` selection reports that the provider is unavailable in those builds. Reliquary's MPL-2.0 license and corresponding source links are recorded in [`RELIQUARY-NOTICE`](../../RELIQUARY-NOTICE) and packaged with official releases.

A chat keeps its current persona until you refresh its context. After editing `SOUL.md`, call `session.context.refresh` on the idle chat or start a new one. Turning memory off stops note injection and memory tools. It leaves the persona and the stored notes in place.

Native backups keep `SOUL.md`, `memories/MEMORY.md` and `memories/USER.md` as manual recovery copies. Restoring a backup leaves the destination's active notes and provider choice alone. Check `memory_recovery_files` and `memory_scope` in the recovery manifest. Reliquary records, project grants, approved identities and external or plugin records stay with their providers. Forward imports report provider-owned data as pending when it cannot be transferred.

### Manage private Markdown notes

Send a single JSON object on standard input to the local owner's `memory.notes` method.
Both the manager and note editing work in the default build.

```sh
printf '%s\n' '{"action":"list","target":"memory"}' | mercury-gateway admin --data-dir "$PROFILE" settings memory notes --stdin
```

Use `target` of `memory` for `MEMORY.md` or `user` for `USER.md`. A list accepts
`offset` and `limit` (1–100, default 25). Use `next_offset` for the next page.
An inactive store returns no entries or revision. The command rejects remote
targets. The gateway restricts this method to its private profile client.

| Action | Additional fields |
| --- | --- |
| `list` | Optional `offset` and `limit` |
| `add` | `expected_revision` from the current list and one note in `content` |
| `edit` | `expected_revision`, the entry's `id` and its replacement `content` |
| `delete` | `expected_revision` and the entry's `id` |

Send private input through a protected file or pipe. Refresh the list after a
change. Each revision belongs to one profile, provider selection and note file.
An ID from an older list cannot select a different entry. A masked or truncated
preview has `editable:false`. Review those entries directly in the file before
making changes. Deletion removes the entry from the live store. Existing chat
snapshots and prior backups can still contain it.

### Optional learning timeline

Build with `cargo build --locked -p mercury-gateway --features timeline` to add
`mercury-gateway gateway skills timeline --data-dir "$PROFILE"`. The command
reads the native skill graph and both permitted note pages over one local owner
connection. It prints a combined view on request and stores no copy. It cannot
edit notes, approve a proposal or bypass skill protection. Omit the feature to
leave the plugin out of the binary.

The view sorts the selected pages newest first. A note timestamp describes the
whole file. Skill reads are grouped by revision using the last read time. Rows
with no known time appear last. Use `--offset` for skills, `--memory-offset`
and `--user-offset` for notes, and `--history-offset` for the selected skills'
histories. `--limit` and `--history-limit` control page sizes. Check each
source's next position before requesting another page. The view leaves out
bot profiles, private review reasons, session identifiers and skill file text.

### Reliquary enrollment and capture

Selecting **Reliquary** enrolls a private PHY named for the profile and `general.rel` in `plugin-data/reliquary_store/<profile>/` in the Mercury data directory, so replacing the app during an update keeps them. Each project has a named REL under that profile's `projects/` folder. Project renames update the REL filename. Renaming a profile with its gateway stopped updates the folder and PHY filename. Both operations preserve owner IDs and existing chat bindings. Filenames use filesystem-safe display names and suffixes when names collide.

Existing manual enrollments still use their registered owner files and the original service lease. A profile rename updates any registered paths that moved with the profile and preserves the original owner identities and external paths. A newly created ordinary chat binds to its assigned General or project REL and the authorized private PHY. Chats created before enrollment, imported or restored chats, and background jobs are excluded from automatic capture.

Managed owners live outside profile exports. An imported profile gets independent owners on enrollment. Deleting a profile after its gateway stops removes the profile's registered managed store, including its Archive and Echo copies.

Open **Capabilities → Plugins → Reliquary → Configure** to edit the profile’s Reliquary Switchboard routes in **Settings → Memory & Context**. Switchboard selects models for General, Memory Context, Insomnia, Insomnia Metadata, Entity Extraction, General Decision, Entity Resolution Decision, Memory Retrieval Decision, Entity Resolution, Dream, and Embedding. General and Entity Resolution initially follow the Mercury chat model. Memory Context, Insomnia and Dream fall back to General. Ownership metadata falls back to Insomnia. Perception uses the configured General Decision endpoint and model for its choice calls. Completed-turn processing also requires Entity Resolution and Embedding.

Save provider endpoints in Mercury’s Models settings or sign in under Providers → Accounts. A Switchboard route can reference an existing Mercury endpoint or supported account and specify a model override. A grouped CLIProxyAPI endpoint can use `endpoint:<id>:<group>`. Embedding needs a saved OpenAI-compatible endpoint, the model’s output dimensions, and its normalization setting. Embedding identity follows the effective destination and group so saved vectors can be checked against the active embedding route. The profile’s `reliquary.cfg` stores Switchboard route selections in CVCFG and contains no provider credentials.

At first use, any existing `memory_embedding` selection in `agent-settings.json` supplies the initial Embedding route. Saving Switchboard settings establishes the profile’s `reliquary.cfg` as its route configuration, including when a route has been cleared. Gateway-only hosts can configure the same slots with `mercury_reliquary_plugin::save_switchboard_config`. The running gateway picks up saved General Decision changes through its normal profile refresh. Perception waits when the slot is cleared. An incompatible stored embedding identity or an unavailable route pauses processing while chat remains available.

The gateway commits the turn and its pending capture together. Archive records the user prompt, assistant commentary, and the final assistant response in order. Echo records bounded, redacted model-round activity, tool calls and results, and provider-supplied reasoning summaries. The background worker records Archive admission and semantic processing separately. Archiving or deleting a source fences future capture. If an open Reliquary import defers its Archive tombstone, the gateway retains the fence and retries the tombstone.

### Reliquary Ego

Set `memory_persistent_agent` to `true` in the trusted profile's `agent-settings.json` to enroll its registered General REL as a dedicated agent REL. The registration and owner ID survive profile rename, restart and model changes. A cloned profile receives a fresh registration and REL. New chats write their Archive and experience to that primary REL. Chats in a workspace also see its authorized project knowledge through a REL dependency. Use a new chat after enrolling an existing profile with historical project-routed chats.

`memory_shared_phylactery` accepts the absolute path to an authorized shared PHY. Each profile independently registers the owner and uses ordinary grants under operation-scoped file leases. For persistent agents, `memory_shared_project_rels` maps the profile's workspace IDs to absolute paths of read-only shared project RELs. Context and ordinary recall keep each project's owner-qualified evidence. Without a workspace selection, recall uses the agent's primary REL and its active PHY.

Changing the provider or a native sharing grant through Mercury advances the profile's memory revision. Both managed and legacy profiles use the same settings snapshot to select project owners and record the mounted revision. An outstanding recall or Ego request rechecks the saved settings before returning context. If the owner or revision changed, start a new request after the gateway reloads the profile. Choosing the previous provider or restoring a grant does not resume the old request.

Enable **Reliquary Ego** in the persistent memory settings for a Reliquary profile. The profile gateway mounts that profile's active PHY with write authority and holds the Ego worker with the native memory mount. General and Embedding support automatic summary updates. Identity review and Pin controls also work when a summary route is unavailable.

Mercury reserves model output room and uses a conservative UTF-8 byte bound for the authorized Ego package. The active approved Identity occupies the `SOUL.md` persona slot when the session creates its prompt snapshot. Replacing the approved Identity or revoking Ego access restores the saved host persona. Use a session context refresh to adopt a newly approved Identity. Mercury adds authorized Pins and verified summaries to the current user input as standing context. Native Reliquary selection excludes the built-in `MEMORY.md` and `USER.md` notes. Current-chat compaction, transcript storage, and explicit Memory, Archive and Echo tools continue through their existing paths.

For an enrolled persistent agent, request assembly keeps `SOUL.md` and includes the authorized Pins and summaries. The Ego budget excludes the stored PHY Identity.

Use `/identity` to view the active Identity or `/identity <exact text>` to review a draft. The local profile client approves the exact draft once through the existing approval surface. In normal native chats, `list_pins` finds Pins in an explicit `rel` or `phy` scope even when they did not fit the prompt. Edits and deletion require the listed ID and revision. A reaffirmation or softening can move priority one tier while preserving the instruction.

The native outgoing-capture test mounts a disposable profile and sends ordinary requests to a loopback model. Set `MERCURY_EGO_CAPTURE_FIXTURE` to a disposable Core fixture folder with one verified REL and PHY pair to include both summary forms in the outgoing assertion. Set `MERCURY_EGO_CAPTURE_REQUEST` to write the captured fixture request.

### Reliquary retrieval

The model can call `memory_query` to search eligible Memories and current Observations in the chat's bound General or project REL and active private PHY. The result contains one Core ranking, exact owner-qualified Memory references and exact Observation citations. `refine_query` and `traverse_graph` use authorized results from the same turn. These tools leave Freshness unchanged.

Private PHY Perception writes are opt-in. Enable **Private PHY Perception** in Persistent memory or set `memory_phy_perception_enabled` for a gateway-only profile with General Decision configured in Switchboard. Recall includes the active PHY on read-only mounts too.

The native mixed-recall test uses disposable Core fixture files `mixed.rel`, `current.phy` and `pending.phy`. Set `MERCURY_PHY_PERCEPTION_FIXTURE` to their folder and run `cargo test -p mercury-reliquary-plugin --features native native_query_returns_one_owner_qualified_ranking_and_fences_a_phy_switch -- --ignored` to exercise ordinary recall, exact references and disclosure across a PHY switch using a loopback decision endpoint.

`archive_search` accepts a natural-language time reference such as “last Tuesday.” It uses the profile's configured calendar timezone, with UTC as the fallback, and defaults to the date of the original message. Pass `basis: "mentioned"` to filter on dates discussed in the messages. A query without a resolvable time reference returns `temporal_query_required` and suggests `memory_query`. `archive_read` and `echo_read` accept only an exact reference returned to the model during the current turn. Successful retrieval content goes to the requesting model round. The stored tool entry records its result count.

In Desktop, `/archive <query>` searches the current General or project Archive. `/archive-tree <query>` includes the related General or project RELs accessible from that scope. The commands accept hybrid search without a time reference and display results in Desktop. On a governed Mercury gateway they run from an authorized chat with the registered PHY's Archive permissions. A roster chat searches its own protected REL. Archived native sources remain searchable, and pending rewinds or deletions withhold affected excerpts.

Archiving or restoring a chat keeps its accepted knowledge available. The private profile client's `session.mutate` rewind and `catalog.session.delete` report committed removals to Reliquary. A rewind retires the copied suffix and leaves the surviving prefix available for further capture. Delete retires the whole copy. The response's `memory_synced` indicates acknowledgment by Core. Pending work survives restart in the native chat authority or the catalog deletion journal. While a source is syncing, saved copy references for that source are fenced. A chat can be deleted at any time, including while memory is off or a copy was interrupted. Removing a chat or turns never sends their text to a model: an import that was not extracted yet is stopped, and the removal stays pending until Core can close that import. Core cannot cancel an import at the pinned revision, and until it can, that General or project REL takes no new copies. A rewind still waits for a copy that is being staged. During upgrade, the adapter clears a legacy archive fence after it verifies that the chat still exists and that Core's accepted copy remains live, or that no copy was ever accepted. Current delete notices have their own durable fence.

Each idle memory-worker pass reads and validates the catalog once for pending deletions, projects and chat summaries. It selects chats with saved memory ownership before loading their history, then rechecks the current catalog record, directory and settings before staging a capture or committing a receipt. Unbound chats therefore do not cause per-chat catalog scans.



### Governed Reliquary service

Mercury and the Reliquary service share the Teams `governance.sqlite3` catalog and its policy profile UUID. For a governed native profile, place `reliquary-governed.json` under the Mercury profile's `plugin-data` directory. Set its `directory` to the service's local profile directory and `handoff_key_file` to the private file containing the service's 64 hexadecimal key characters. Use absolute paths. The signing file belongs to the service account. The gateway never returns the signing key, private path, OAuth login identifier, or service credential to clients.

Teams returns the shared REL permission catalog and eligible owner IDs when Reliquary is the active provider. The same role record keeps both host and Reliquary grants. The Teams view uses the current registered PHY, scope binding and role revision when saving changes.

The gateway resolves the destination from the saved conversation. General and project chats use their registered primary owners. A roster Bot Chat uses the same REL as its enrolled bot profile and starts binding future turns without moving its transcript. A Group uses its own uniquely registered REL. Enable the corresponding scope bindings and register the member's PHY in Teams before use. Declared governed profiles require the protected service for native operations. An unavailable service or missing destination leaves memory inaccessible while the chat still works. Other memory providers keep their existing entry points.

To enroll a new Group owner, create the Group Chat and register its scope in Teams. Enter its existing REL owner ID or generate an ID for a new file, then use Register and Bind REL. Stop the local Reliquary service before running `reliquary governance <CONFIG> create <OWNER_ID>` for a new file or `convert <SOURCE>` for an existing REL staged in custody. Start the service again to make the protected owner available to Mercury.

A member or OAuth owner must have an admitted, verified login and the operation's current policy grants. The gateway hands the verified identity to the local service, which resolves the registered PHY and authorizes each operation. Scoped recall, ranked hints, and first-party Context use the service. The native host keeps sealed Context receipts and confirms consumption only after the receiving model responds. Authenticated `plugins.memory.source_read` accepts `session_id` and `admission_id`; it derives the exact copied range and current source head from the committed transcript, and requires Archive and Echo read access in the destination. Governed `plugins.memory.archive_search` accepts `session_id`, `query`, and optional `include_related`. It checks the REL's Archive search grant before searching and checks current source bindings and authorization before returning excerpts.

Mercury enqueues protected source capture after committing the verified transcript. Migrated captures keep the saved native profile and principal namespace. When a turn can attribute its user row, Mercury supplies that copy principal and Reliquary binds the admitted login's registered PHY. If another chat is using that PHY, the gateway keeps the accepted receipt pending and replays the capture until Reliquary confirms completion. Only then can the next turn extend that source head. Rewind and deletion retain their scoped source records until the service acknowledges the change. A revoked or unavailable publisher leaves its durable work waiting until an authorized login can resume it. Archive preserves accepted knowledge.

## Plugin prompt lifecycle hooks

When an installed, enabled Python plugin registers `pre_prompt_submit`, `prompt.submit` invokes it before admitting ordinary (non-queued, non-interrupting, non-channel) messages unless the caller passes `skip_routing: true`. Profiles with no plugin registering `pre_prompt_submit` skip hook evaluation with no extra overhead.

The hook receives `session_id`, `session_title`, `text`, `has_attachments`, `project_id`, `turn_count`, and up to 50 unarchived same-scope `candidate_sessions` the caller is authorized to use. It may pass through (`None`), block (`{"action":"block","message":"..."}`), redirect to an existing session (`{"session_id":"...","reason":"..."}`), or request a new session (`{"create_session":true,"title":"...","reason":"..."}`). The gateway enforces matching `project_id`, `bot`, and `roster_audience`, scoped `SessionGrant` boundaries, and member permissions (`use_session`, plus `attach_files` when attachments are present). Candidate lookup reads only the catalog head, same-scope session records and their folders instead of loading the full catalog. Unauthorized or failing decisions fail safely back to the origin session.

When `prompt.submit` redirects a message, the gateway copies attachment snapshots into the target session, subscribes the caller to that session, records `(origin_session_id, submission_id) -> target_session_id` in a bounded retry map so retries replay idempotently without re-running the hook, and adds `routed_session_id`, `routed_from_session_id`, and optional `routing_reason` alongside `ref.session_id`. Unredirected receipts emit no extra keys.

When an installed, enabled plugin registers `on_turn_complete`, the gateway dispatches a non-blocking observer notification after a completed turn updates the session catalog.

## Nous free tier

A native client with profile-wide access can read `free_tier.status`. The private profile client can also receive an active browser challenge, provision the free tier, acknowledge its notice, and report the challenge result. [Free-tier dispatch](src/methods.rs)

## Owner prompt history

Build the gateway and Desktop with the optional `prompt-history` Cargo feature. Desktop forwards it to its bundled gateway. Enable **Suggest sent prompts** in [Chat settings](../../docs/first-chat.md#reuse-a-prompt-in-another-local-chat) for each local profile that should participate. The feature is off by default. Neither method appears in `rpc.discover` without both the plugin and an active local opt-in.

Only the private native owner of the mounted profile can use these calls. A remote login, bot, member, scoped session or peer route cannot borrow that access. The gateway checks any supplied `profile` or `profile_id`. Clients cannot supply a path or select a different owner.

| Method | Request | Reply |
| --- | --- | --- |
| `prompt.history.list` | `{}` | `{"entries":["most recent","older"]}` |
| `prompt.history.add` | `{"text":"owner-entered prompt"}` | `{"ok":true}` after a write, or `{"ok":false}` for blank or credential-shaped text |

The private client can also supply the current opt-in UUID as `generation` on either request. A change to that value invalidates outstanding requests. The gateway rejects unexpected fields, non-string text and prompts over 2,000 Unicode characters. Desktop only records acknowledged composer sends. It never scans transcripts, unsent drafts, model responses or tool results to build suggestions.

The [plugin](../plugins/prompt-history/src/lib.rs) reads prompt_toolkit multiline records from `.hermes_history` under the profile root. It filters imported and new entries independently of chat redaction settings. On a successful append it keeps the newest occurrence of each eligible entry, up to 1,000 entries and 2 MiB, and replaces the file atomically. An oversized file is read from the tail, discarding the partial leading record. On Unix, the store requires a regular file belonging to the current user with one link and enforces mode `0600`. On Windows it rejects reparse points, extra links and files owned by another account. The temporary file starts with an owner-only [protected access list](https://learn.microsoft.com/en-us/windows/win32/api/aclapi/nf-aclapi-setsecurityinfo). The plugin verifies permissions before reading or writing. Disabling suggestions preserves the file for other clients. A named-profile export can carry `.hermes_history`, but it omits the consent and lock files. Imports discard those files even in nested profiles and require a new opt-in on the receiving device.

## Search saved session history

Search accepts combining accents in a word. Each excerpt is limited to 240 characters and includes a match when the matching word fits within that limit.

Use `session.search` on a native WebSocket with profile-wide access to search the served profile's saved messages. It matches all text terms within a message and returns an excerpt with the session ID, title, role, project, archive state and zero-based turn and message positions. Message position `0` is the turn's initial prompt.

If the query contains a Han character, each term can match a substring. For example, `北京` finds `我住在北京`. Terms containing Han characters or underscores match literally apart from ASCII case. Other words also use the full-text index for case and accent matching, so `北京 café` finds `北京 CAFÉ`. Search preserves the script you enter, so `圖書館` and `图书馆` can return different results.

```text
session.search {"query":"amber checklist","limit":20}
```

- `project_id` limits search to one project in the current profile. `archive` takes `active` (default), `archived` or `all`.
- The default roles are `user` and `assistant`. Pass `roles: ["tool"]` to search saved tool results.
- Results follow session activity, then newest matching turn, with messages in transcript order within each turn. A response contains `hits` and `next_offset`. Use the latter as `offset` to request the next page with the same query and filters. Queries are capped at 512 bytes, pages at 100 results and offsets at 10,000.

The index is derived from saved transcript text. Opening a profile adds a missing index and backfills it from the transcript, including for profiles created by the version 2 skill preview. The index follows saved writes, rewinds and deletions. A private owner client can send `session.search.rebuild {}` to rebuild it for the current profile. [Native storage](../engine/src/history_search.rs) · [Catalog visibility](../library/src/lifecycle.rs)

## Compaction and archived tool results

When a manual summary is in progress, another client can still submit a prompt. The owner holds the engine while it summarizes. If the transcript and route are unchanged, the summary commits with the current admission receipts before the new turn starts inference. Conflicting edits or handoffs discard the stale summary.

After compression, use `session.transcript` with `archived_tools: true`, `offset` and `limit` (1 to 100). Each entry names the tool and includes its byte length and a `tool_result_ref` scoped to that profile, session, entry and content. To read the stored text, call the same method with the reference and follow `next_byte_offset` as `byte_offset` until it is null. Chunks are at most 64 KiB and never split a UTF-8 character. A reference stops working when the conversation no longer contains that archived result.

## Bot screen

On a Linux profile host, `display.status` reports whether the bot desktop is installed and running and who holds its input lease. The private profile client also receives the host display, PID, and socket when it is running. Profile-wide access is required.

The private profile client can start or stop the screen, fetch a thumbnail, and acquire or release its input lease. Stopping a screen returns control to the agent. Use `display.install` to get the package command for the host. [Bot desktop runtime](../engine/src/bot_desktop.rs)

A build with the `computer-use` feature (off by default) links `mercury-computer-use-plugin` and registers its `computer_use` tool on interactive sessions: `capture`, `click`, `type` (printable ASCII) and `key` (a named key). The plugin owns the schema, arguments, capture/input encoding and the per-session driver cache; core owns approval, the screen socket and the lease. Every call is admitted under the lease epoch (`bot_desktop::lease::agent_epoch`), input is written only after the handshake while that epoch still holds (`send_input_observed`), and retirement stops the profile's screen only while the epoch still holds (`retire_screen`, under the start and lease locks). An unused session is retired at the profile's `bot_desktop.idle_stop_minutes` window (default 30; 0, negative, infinite or NaN means never), when the session's final viewer closes through `session.close` or a closing `session.detach` (viewer events are scoped by profile and session), or once an in-flight call settles; resuming a session cancels a pending stop. A final close deferred solely because a person holds control stays queued for the next sweep after handback, even when idle retirement is disabled; reopening the viewer cancels it. The feature is opt-in: `cargo check -p mercury-gateway-core --lib --no-default-features` builds without the plugin and without the tool. [Plugin](../plugins/computer-use/src/lib.rs) · [Core plugin tools](../engine/src/plugin_tools.rs)
A build with the `browser` feature (off by default) registers the same optional machine plugin crate's `browser` tool on interactive sessions (each feature links only its own tool): `navigate`, `screenshot`, `fill_login` and `download` over the profile's own sandboxed headless Chromium-family browser (`browser.executable` in `config.yaml`, else `MERCURY_BROWSER`, else an installed browser). The plugin owns the schema, the arguments, the page operations and the per-session sandbox; core owns the decision. Every call admits a `machine_access` scope bound to the `sandbox-browser` machine, this profile, the conversation and the action (read for a navigation, watch for a screenshot, vault-use for a fill, drive for a download): an answered approval records a one-shot permit, `browser.unattended` records a standing session grant instead of asking, a takeover hold refuses before any question, and a denial, revocation or reconnect stales earlier admissions. The admission is read again once the call holds the session, and again after a sandbox is launched, so a takeover or revocation claimed while it waited refuses it before any page work. A fill's password and one-time code stay out of every tool result, a screenshot is refused while a fill is on the page, and later page titles and download names are masked. An unavailable target refuses without touching the host desktop. [Plugin](../plugins/computer-use/src/lib.rs) · [Machine permissions](../engine/src/machine_access.rs) · [Vault fill](../plugins/computer-use/src/vault_fill.rs)

A build with the `warlock` feature adds the Warlock capability inventory and `/warlock help` for the bundled manual. Each profile can select the matching stdio server through its Warlock configuration. [Warlock profile configuration](../../docs/warlock.md)

## Webhooks

`POST /webhooks/<name>` accepts signed inbound webhook deliveries for the served profile, filters them by event name and optional declarative payload rules, optionally coalesces bursts on the same logical entity, and routes accepted work through the profile's session authority and messaging delivery outbox. Each profile owns its own `webhooks.json` store and signing secrets, so identically named routes on different profiles stay isolated and deliver only to their own configured destination.

Each subscription pins a `signature` scheme (defaulting to `generic`):

- **`generic` (default)**: Hermes 1.0 timestamped V2 (`X-Webhook-Signature-V2` + `X-Webhook-Timestamp`, or `X-Hermes-Signature` + `X-Hermes-Timestamp`) computing HMAC-SHA256 over `<timestamp>.<raw_body>` with a ±300-second replay window, or Standard Webhooks / Svix (`webhook-id`, `webhook-timestamp`, `webhook-signature`, or `svix-*`) computing base64 `v1,<sig>` over `<id>.<timestamp>.<raw_body>`.
- **`github`**: `X-Hub-Signature-256: sha256=<hex>` over the raw body.
- **`gitlab`**: constant-time match on `X-Gitlab-Token`, or Standard Webhooks headers when `webhook-signature` is present.
- **`linear`**: bare hex HMAC-SHA256 in `Linear-Signature` over the raw body.

Requests with an expired or missing timestamp, invalid signature, or a header family that does not match the route's pinned scheme are rejected with HTTP `401` before taking any session lock. Disabled routes return HTTP `404` with no admission. Upstream delivery IDs (`X-GitHub-Delivery`, `X-Gitlab-Event-UUID`, `svix-id`, `webhook-id`, `X-Hermes-Delivery-ID`, `X-Webhook-ID`, `X-Request-ID`) deduplicate retries across restarts so a repeated delivery produces one admitted turn and one routed outbox effect.

### Migrating generic senders from body-only V1

Obsolete generic body-only signatures (`X-Webhook-Signature` or `X-Hermes-Signature` without a timestamp header) are rejected because captured requests remain valid indefinitely. To migrate an existing generic sender:

1. Rotate the route's signing secret in **Connections → Webhooks → Rotate secret** (or via `Library::rotate_webhook_secret`) so any previously captured V1 MACs stop validating immediately.
2. Compute `timestamp` as current Unix epoch seconds and sign the byte string `<timestamp>.<raw_body>` with HMAC-SHA256 using the new route secret.
3. Send `X-Webhook-Timestamp: <timestamp>` and `X-Webhook-Signature-V2: <hex_digest>` (or Standard Webhooks `webhook-id`, `webhook-timestamp`, and `webhook-signature: v1,<base64>`), plus a stable delivery ID header such as `webhook-id` or `X-Request-ID` so retries deduplicate cleanly.
4. For GitHub, GitLab, or Linear senders, open **Connections → Webhooks → Edit signature** on the existing subscription and choose its provider. The route keeps its secret, chat, and delivery history.

## Verification

For long chats, `session.transcript` and `GET /api/sessions/{id}/messages` turn only the selected rows into message JSON. An anchored read also projects the cursor row to verify its content. Hidden turns keep their original row numbers. Reads of a closed chat still load the saved history from disk. Native oldest-first pages use decimal offsets. For `order=latest`, send `next_cursor` back as `cursor` with the same session and order. Rows arrive newest first and new appends do not shift the next page. Older numeric cursors are still accepted as offsets. REST pages keep chronological order within each page.

`session.stats` counts stored prompts and entries, including compacted turns. It borrows the history without copying message text, attachments or tool results into JSON. Its timestamps follow the same rules as the transcript. Per-session token information remains unavailable.

Run the paging and statistics checks with the following commands.

```sh
cargo test --locked -p mercury-gateway-core --lib transcript_page::tests
cargo test --locked -p mercury-gateway-core --lib session_stats::tests
cargo test --locked -p mercury-gateway-core --lib rest::listing_tests
cargo test --locked -p mercury-gateway --test websocket session_transcript_and_stats_match_history_and_refuse_unknown_sessions
cargo test --locked -p mercury-gateway --test http_runs evicted_active_run_replay_returns_its_native_transcript_snapshot
```

To compare full and paged JSON projection for the latest 120 rows of a 30,000-row in-memory fixture, run `cargo test --locked -p mercury-gateway-core --lib compare_transcript_projection -- --ignored --nocapture`. The benchmark checks that both paths return the same rows and cursor before timing them. It excludes SQLite reads, network transfer and rendering.

Run `cargo test --locked -p mercury-gateway-core --lib compare_session_stats -- --ignored --nocapture` to compare the full transcript calculation with direct counting. This fixture has 30,000 messages, 10,000 receipts and a 1 KiB tool result per turn. It checks the entire statistics response before timing either calculation.

The launcher integration test allows a discovery probe to time out while the local owner starts. Subsequent probes share the original startup deadline. A permanent discovery error ends the test immediately. [Launcher integration tests](../providers/cliproxyapi-launcher/tests/gateway.rs)

```sh
cargo test -p mercury-gateway-core --lib messaging::
cargo test -p mercury-discord-plugin
cargo test -p mercury-gateway
cargo test -p mercury-gateway --test websocket stock_reliquary_enrolls_renames_and_recalls_only_on_request
cargo test -p mercury-reliquary-plugin --features native
cargo clippy -p mercury-gateway --all-targets -- -D warnings
```

The integration tests bind real loopback HTTP/WebSocket listeners and a deterministic SSE model fixture. They exercise single-use ticket redemption, subprotocol negotiation, auth/Host/Origin rejection, native create deduplication, streamed Rust tool approval, reconnect/resume, real UTC tool output, history after gateway restart, durable admission receipts, queued cancellation and recovery, replay epochs, fenced rename retries, legacy UTF-16 deltas, busy admission refusal and interruption of a live provider stream. They do not require credentials or contact a paid model provider. This transport suite establishes the documented shapes; it does not certify every upstream Desktop/TUI screen.

## Original shared client port

`src/replay.rs` ports the replay state from the official **NousResearch/hermes-agent v0.23.3** `apps/shared/src/json-rpc-gateway.ts`. The baseline SHA-256 is `6271ca1b034e50df8ce88a2e3f0149a66247d0a2b989880bf8a16e6df94eda8e`. It was checked against the clean official checkout as well as the unchanged source included in this repository. The port preserves these original distinctions:

- Live event cursors advance monotonically; ordinary live delivery still includes late frames, as the original does. Replayed and parked events use sequence deduplication.
- Reconnect installs every session's hold before publishing the open state. Gap events dispatch before held live frames, then that session's history barrier resolves.
- Each session settles independently. An unsupported replay or its 10-second deadline releases its held frames; losing the owning socket resolves its barrier `false`.
- A process restart clears only legacy process cursors. Canonical session epochs remain independent, and a parked new epoch is adopted after the old replay gap.
- Truncated tails are skipped. `snapshot_required` emits `session.replay_gap` and retires that cursor/epoch. `not_found` retires the deleted session. The cursor limit is 256, with least recently advanced cursors retired through an explicit gap event.
- Old socket responses/cleanup cannot flush a replacement socket's replay hold. The process epoch is attached as the original `replayEpoch` annotation.

`src/client.rs` supplies the standalone Rust WebSocket transport for that state: native ticket minting, ws/wss URL validation, multiplexed request IDs, request deadlines and cancellation, heartbeat liveness, typed refusal reasons, pending server-request redelivery, and history barriers. It exposes a broadcast event stream rather than JavaScript callbacks. A consumer seeing `RecvError::Lagged` must re-snapshot its session. Connection errors omit credential-bearing URLs. There is no JavaScript runtime dependency in the Rust client or server.

```rust,ignore
use mercury_gateway::client::{GatewayClient, ClientMessage};
use serde_json::json;

let client = GatewayClient::default();
let mut messages = client.subscribe();
client.connect_native("http://127.0.0.1:8765", &saved_gateway_token).await?;
let session = client.request("session.create", json!({"title":"Example"})).await?;
let sid = session["session_id"].as_str().unwrap();
client.request("prompt.submit", json!({"session_id":sid,"text":"Hello"})).await?;
// Consume ClientMessage::Event values, and render/answer approval cards.
// After an explicit reconnect, wait before publishing a pending history read:
if let Some(barrier) = client.session_replay_barrier(sid) {
    if !barrier.wait().await { /* discard the old read; read again on next open */ }
}
client.close();
```

The same transport is available headless. `mercury-gateway client` mints a one-use ticket and issues one RPC call. Supply `--token-file` or `--token` explicitly. With neither flag, the client reads `MERCURY_DASHBOARD_SESSION_TOKEN` first and falls back to `MERCURY_GATEWAY_TOKEN`. The server reads `MERCURY_GATEWAY_SERVER_TOKEN` separately. Remote hosts require HTTPS. `--tls-ca PATH` adds a private root certificate; without it, the client uses the system-trusted WebPKI roots.

```sh
MERCURY_DASHBOARD_SESSION_TOKEN=… mercury-gateway client \
  --url https://gateway.example.com --method session.list --params '{}'
MERCURY_DASHBOARD_SESSION_TOKEN=… mercury-gateway client \
  --url https://gateway.lan:6969 --tls-ca ./private-ca.pem --method rpc.discover
```

For upstream legacy server-to-client requests, set `ClientOptions.server_requests = true`, subscribe before connecting, and handle `ClientMessage::ServerRequest`. All listings of the same open request share one queued `respond` or `fail`, including handles delivered before the first answer. After reconnect, an unanswered handle from the old connection returns `ClientError::NotConnected`. Use the new handle from replay. Each `client.mcp` call has its own response, so a later call can reuse the same ID. Within a connection, an answered legacy question stays hidden until `session.resume` or `session.activate` explicitly lists it as open again. `open_requests` replay is delivered before the containing RPC resolves. The native server in this crate uses canonical approval events instead of the legacy server-request RPC path.

The machine-readable `tests/fixtures/upstream-replay.json` contains **18 vectors whose expected traces were produced by executing the original TypeScript client**, including its original channel, on synthetic sockets. `tests/replay_vectors.rs` compares the Rust implementation against those traces. The TypeScript verifier uses Node's built-in type stripping and a loader that resolves the source's `.js` imports to neighboring `.ts` files; it does not rewrite source logic, install packages or contact a service.

From this workspace directory, the optional reference check is:

```sh
node --experimental-strip-types \
  --loader ./crates/gateway/tests/ts-source-loader.mjs \
  ./crates/gateway/tests/replay-reference.mjs \
  ../shared/src/json-rpc-gateway.ts \
  ./crates/gateway/tests/fixtures/upstream-replay.json --verify
```

The live stock Node fixture uses the original Desktop and shared client sources from the pinned `caafe5389ae58` object. Run it from the workspace root with Node 24, Git, tar, and OpenSSL. It creates its own TLS proxy, synthetic credentials and deterministic model endpoint.

```sh
node scripts/verify_stock_node_gateway.mjs STOCK_CHECKOUT RUST_GATEWAY_EXECUTABLE
```

The Rust transport test additionally connects this client to the real native Rust server, disconnects it while a clock tool awaits approval, completes the turn through another viewer, and verifies one replayed terminal event after reconnect, a valid history barrier, the saved transcript, and concurrent RPCs. These checks establish the ported replay behavior and essential native flow; they do not claim a full port of the original Desktop screens, JS callback registry, or all upstream canonical mutation adapters.

### Local speech recognition

The default voice-note service uses the [local Rust speech recognizer](../../docs/native-voice.md). It still requires an authorized media read and normalized PCM WAV. The recognizer downloads pinned weights on first use and transcribes locally, without the Python plugin host.
