# Local runtime and recovery

[Mercury documentation](INDEX.md)

## Purpose

Identify the process, account settings and profile files relevant to a local chat, and recover without repeating a possibly completed action.

## Overview

Run the app using [the platform instructions](../README.md#build-from-source). The desktop selects a profile and discovers or starts its local gateway. Use [the gateway guide](../crates/gateway/README.md#run) for a headless owner and [connection instructions](../crates/gateway/README.md#connect) for client authentication. Start a test owner with a disposable data directory when trying changes.

## Check a packaged service role

The macOS arm64 app executable can run the local gateway role directly. The
[package check](../scripts/smoke-service.py) below exercises that role without opening a desktop window or
registering a service. It uses Python 3 and the macOS `otool` utility as test
harness dependencies; the child process receives a private home, profile and
temporary directory, a system-only `PATH`, and a local unused provider endpoint.
It submits no model turn, tool, messaging action or speech request.

```sh
python3 scripts/smoke-service.py /absolute/path/to/Mercury.app/Contents/MacOS/mercury \
  --report /absolute/path/to/new-service-report.json
```

Use an unpacked package whose digest and platform signature you have verified.
The report must be a new file. It is created with owner-only permissions and
records the executable version, SHA-256, OS/CPU, linked libraries and each check.
The check uses a short private directory under `/tmp` and deletes it after
teardown. It never reads the current home or profile, inherits account settings,
or invokes `launchctl`, `systemctl`, an installer or a compiler.

The check renders and parses the package's launchd definition, then runs its
exact argument vector in a detached process. It checks readiness against that
PID, reconnects from another client process, refuses a duplicate owner, drains,
starts a replacement on the same profile and checks the local token, and verifies SIGTERM
teardown. The harness controls these processes; it does not prove launchd itself
will relaunch them. Nonzero exit means a command or assertion failed. The JSON
report names the last stage and completed checks. All test owners are stopped
before cleanup, including after failure.

| Package and host | Evidence | Support boundary |
| --- | --- | --- |
| `v0.5.0`, macOS arm64 app executable | Fails while rendering the definition: `Unknown option: service. Use --help`. No lifecycle checks run. Executable SHA-256: `b4425a13b6f04859be81a89fb212bb8210fa98f29e93d89553faf85b7b0a25e9`. | The stable package does not expose this service helper. Do not apply the generated-definition instructions to it. |
| `v0.5.0-main.2811`, macOS arm64 app executable | Six service-role checks passed. Executable SHA-256: `ac9ce01823a5da6aa7ff173df2afd0fe1df14147180202feb2701c22c1b5c615`. | Existing app bundle on a configured macOS host, using a short explicit private profile path. |
| `v0.5.0-main.2860`, macOS arm64 app executable | Six service-role checks passed at the same bundle location type. Executable SHA-256: `94a9559f3c2c9960fc5749010ff289d999e9fced5a18223bc633305ca700383f`. | Same limited service-role scope; a newer main build does not establish clean-host or unattended support. |
| macOS launchd user session | [Existing lifecycle commands](../crates/gateway/README.md#run-a-supervised-profile) generate a definition and check private readiness. | A user-session service depends on login. Clean boot, logout continuity and a system daemon remain unqualified. |
| Linux systemd and Windows packages | Existing deployment paths remain available. | This macOS harness provides no package-level evidence for either host. |

All three checks used `Mercury-macOS.zip`, the bundle-relative executable
`Mercury.app/Contents/MacOS/mercury`, macOS 27.0.1 and arm64. The stable archive
SHA-256 is `f5e1abe90f609ceb1fb3624f41a85e082643914664a1de7e59779abb5fd80bb3`;
the verified `v0.5.0-main.2811` archive SHA-256 is
`20c0fb4b730149f7c5ebb346ffd545449a7647d9c75c96927c955eed3728a08b`;
the `v0.5.0-main.2860` archive SHA-256 is
`9bb0b80cc6caea6a41945e968475bd882a4070019460a14eac70b6bc9d867744`.
The stable and 2860 archive digests match their respective release metadata; the executable
digests above identify the extracted binaries used by the check. The comparison
isolates a missing stable command from the passing main-build service role.
None of these results qualifies a dedicated headless distribution.

The app executable links macOS frameworks including AppKit, WebKit and Metal;
keep the full library list from the report. The check does not establish that
these dependencies are available without a graphical session or on a clean
machine. It does not install or test the terminal archives being developed in
[the CLI distribution work](https://github.com/itsflownium/mercury-hermes-rust-rewrite/pull/991).
Provider availability, optional runtime dependencies and first-use downloads
require separate checks with the intended configuration.

For an upgrade, stop the old owner, retain its profile and a verified backup,
replace the package, start one owner and check its PID and readiness. Record
history continuity, provider availability and recovery of interrupted work
separately. Restarting the same executable in this smoke check proves profile
release and reacquisition; it does not qualify an in-place version upgrade or
rollback. Keep [unattended deployment](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/1055)
open until the clean-host, login/session and upgrade evidence is available.

## Configuration and data

| Surface | How to find it |
| --- | --- |
| Active account and model | Choose an account in **Settings → Providers → Accounts** and the model in the chat picker. For a headless owner, the [gateway startup reference](../crates/gateway/README.md#run) documents `MERCURY_BASE_URL`, `MERCURY_MODEL`, `MERCURY_API_KEY`, and `--token-file`. |
| Profile root | Gateway `--data-dir` selects a catalog. `MERCURY_DATA_DIR` overrides [the default data directory](../crates/engine/src/history.rs) for a test process. Share neither the gateway token nor account keys in a bug report. |
| Local chat data | [Storage and concurrency](../crates/library/README.md#storage-and-concurrency) shows `mercury.db`, session attachments and draft files, and how older JSON files migrate. |
| Local chat storage | Open **Settings → Backup** and choose **Measure**. The size breakdown covers this profile on this device. Use **Refresh** after a large import. The report includes the size of staged web uploads eligible for cleanup on the next web upload. Measuring never deletes files. |
| Backups | The desktop [backup screen](../crates/desktop/src/backup.rs) previews native backups before restoring them through [the library](../crates/library/src/native_backup.rs). A restored chat keeps each message's original send time, including across a later backup and restore. |

## Upgrade an existing installation

Stable installs receive only newer stable releases. Builds of main also receive
newer scheduled `-main.<run>` builds.

Mercury offers a direct download when the release page, version tag, platform
asset and published SHA-256 agree. Choosing **Update now** downloads the release
(if not already saved), re-verifies the file handle against the published
SHA-256 digest, and starts the update without calling any model. If the saved
file is missing, changed, or replaced by a link, download the update again.
Mercury leaves existing files in place when this check fails. Finish any active
response and resolve pending approvals before starting the update.

On Linux, when Mercury runs from a dedicated, user-writable per-user bundle
(such as `~/.local/opt/mercury/bin/mercury`), **Update now** extracts directly
from a private copy of the hashed bytes into a sibling staging folder, checks
`bin/mercury --version`, atomically exchanges the bundle directory via
`renameat2(RENAME_EXCHANGE)` while preserving the prior install beside it, and
relaunches Mercury. System-managed or shared-prefix installs (such as `/usr` or
a standalone `~/.local/bin/mercury`) are never replaced in place; Mercury opens
the download folder instead.

The checksum identifies the uploaded bytes. Verify the platform signature
and installer publisher separately before installing.

Before installing the new build, back up the profile, close all desktop windows and stop shared gateway hosts. On first launch with the default data directory, Mercury drains the native gateway and migrates the old profile. Keep the same operating system account so the app can find the existing credential store. The stock installation under `~/.hermes` stays separate.

| Platform | Previous data directory | Mercury data directory |
| --- | --- | --- |
| Windows | `%LOCALAPPDATA%\HermesRust\Hermes Rust Desktop\data` | `%LOCALAPPDATA%\itsflownium\Mercury\data` |
| macOS | `~/Library/Application Support/org.HermesRust.Hermes-Rust-Desktop` | `~/Library/Application Support/io.github.itsflownium.Mercury` |
| Linux | `$XDG_DATA_HOME/hermesrustdesktop` | `$XDG_DATA_HOME/mercury` |

On Linux, `XDG_DATA_HOME` defaults to `~/.local/share`. An explicit `--data-dir` or `MERCURY_DATA_DIR` bypasses automatic migration. If you already point at a custom root, keep using that path. Native settings accept legacy aliases when the corresponding Mercury variable is absent. For example, `MERCURY_DATA_DIR` takes precedence over `HERMES_RUST_DATA_DIR`. Remove stale overrides before relying on defaults.

If migration stops, keep both directories and the pending copy. Resolve the reported problem and retry. Mercury refuses to merge conflicting roots. Check the migrated chats, projects, bots and accounts before discarding any backup. To roll back, stop all instances, move the new data directory aside and restore the `mercury-upgrade-backup` directory beside the old root to its original name. Keep the new directory safe because later profile changes exist only there. Opening a vault entry leaves it in its original credential store. Edits and deletions affect that store directly and restoring a profile backup cannot undo them. New credentials use the Mercury service.

Mercury saves a custom SSH executable path in `connection.json` as `ssh.agent_path` and reads the previous `ssh.hermes_path` field. A remote stock installation still uses its own `hermes` command and `HERMES_HOME`.

### Rehearse sequential package swaps on an isolated profile

Use the [profile continuity check](../scripts/smoke-profile-swaps.py) with three
verified, already extracted package executables in stable-to-candidate order:

```sh
python3 scripts/smoke-profile-swaps.py \
  /packages/stable/Mercury.app/Contents/MacOS/mercury \
  /packages/first/Mercury.app/Contents/MacOS/mercury \
  /packages/second/Mercury.app/Contents/MacOS/mercury \
  --report /absolute/path/to/new-profile-swap-report.json
```

The harness requires Python 3 and uses a private short directory under `/tmp`.
Every child has an isolated home, data and temporary directory and an allowlisted
environment. A local HTTP fixture emits one fixed model reply per submitted
turn. No external provider, installer, updater, service registration, existing
home or personal profile is used. The JSON report records the actual package
versions, executable SHA-256 digests, OS/CPU and completed checks; it is created
with owner-only permissions at a new path.

The stable package creates a completed chat through its HTTP run API. After
SIGTERM and exit, the harness copies the entire isolated profile as a backup.
The first and second packages each reopen that chat and append a turn using the
same session ID. The main packages also import a separate synthetic history,
append another source turn, and verify one stored copy containing each imported
user row once. The source database bytes remain unchanged by each import. Stable
`v0.5.0` has no `import-sessions` command, so initial population uses the local
model fixture instead of assuming that helper exists.

After stopping the second package, the harness retains that candidate profile
separately and restores the original backup to the original path. It checks
byte-for-byte file equality before reopening the restored chat with stable.
The original turn is present and both later turns are absent. The retained
candidate copy and the backup remain unchanged through that check. All test
processes and temporary fixture data are removed after the run. With real data,
retain the candidate copy separately: restoring an earlier backup does not
recover turns created after it.

| Executable sequence tested on macOS 27.0.1 arm64 | Executable SHA-256 |
| --- | --- |
| `v0.5.0` | `b4425a13b6f04859be81a89fb212bb8210fa98f29e93d89553faf85b7b0a25e9` |
| `v0.5.0-main.2811` | `ac9ce01823a5da6aa7ff173df2afd0fe1df14147180202feb2701c22c1b5c615` |
| `v0.5.0-main.2860` | `94a9559f3c2c9960fc5749010ff289d999e9fced5a18223bc633305ca700383f` |

All four checks passed with exactly three localhost model requests. These are
sequential selections of existing app-bundle executables, using the same profile;
they do not install or replace an application. They provide no evidence for
updater download/channel filtering, interrupted installation, automatic relaunch,
clean boot, real providers, attachments, cross-client approvals, cancellation or
other operating systems. Keep [the upgrade rehearsal](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/1077)
open for those remaining checks. Never open a newer live profile with an older
package based solely on this result; the rollback here uses its stopped-profile
backup.

### Restore an export

For native backups, open the backup screen, choose the JSON file and review the preview before restoring. New files end in `.mercury-native.json` and use `mercury.native.profile-backup` version 1. Existing `.hermes-native.json` files with the old format ID still open. For a profile archive, use the profile importer with either `.mercury-profile.tar.gz` or `.hermes-profile.tar.gz`. Keep the original export until you have checked the restored profile.

After **Inspect**, check the list of files available for manual recovery. Only `SOUL.md`, `memories/MEMORY.md` and `memories/USER.md` can appear there. **Import copies** leaves your current notes and persona in place. Look under `profile` in the reported recovery folder for the listed files. Reliquary records, shared project grants, approved identity, external and plugin memory stores and their sign-ins stay with their owners.

### Retry a native backup

After an interrupted import, select the original destination profile and inspect the same backup again in **Settings → Backup**. Choose **Import copies**. If the previous import finished, Mercury shows its original count and recovery folder. If it stopped while copying chats, Mercury removes the unfinished copies and retries. A second window waits for the first restore to finish. [How Mercury identifies a retry](../crates/library/README.md#retry-a-native-backup).

Keep the recovery folder and original export. A failed preview leaves the earlier recovery files intact. Repeating the same import does not restore chats you deleted afterward. If you switched profiles, inspect the backup again in the intended profile before importing.

If the destination folder moves or is replaced during an inspection or import, the desktop discards the delayed reply. Inspect again in the current profile to get a fresh preview. The profile name and folder path alone cannot identify a restore destination.

### Recover a whole-profile import

Keep the original profile and its reviewed snapshot intact. Pause work on the
source before switching to Mercury. If importing stops, reopen the same Mercury
profile and [retry the unchanged snapshot from its original folder](../crates/library/README.md#resume-an-interrupted-profile-import). With the [installed CLI](../crates/gateway/README.md#import-a-reviewed-hermes-profile), repeat `import-profile apply` with the same review file, review ID and explicit destination. A changed source requires a new preview.
Check the imported chats, attachments and workspace paths before activating any
routine. Run a schedule on only one side.

Before starting new work, you can stop Mercury and reopen the original profile.
Later Mercury turns stay in Mercury. To keep them, export the updated Mercury
profile before switching back and verify the archive in a separate data
directory. Retain the original export and the updated copy. Reopening the
source does not merge the two histories.

#### Verify the gateway before cutting over

Use a disposable copy of the release on the target machine. Compare the
gateway executable with the published build you intend to run. From this
checkout, point the recovery test at that executable using an absolute path.

```sh
MERCURY_TEST_GATEWAY_CANDIDATE=/absolute/path/to/mercury-gateway \
  cargo test --locked -p mercury-gateway --test native_recovery \
  packaged_gateway_resumes_an_imported_chat -- --ignored --exact --nocapture
```

The test creates a temporary stock chat with an image, remaps its missing
workspace, and uses a local model fixture. One client submits a tool request
and a second approves it. The test stops the owner, starts the same executable
again, and checks the receipt and the single file append. Save the printed
OS, CPU and executable digest with the result. Record the installer digest,
signature checks and the service manager's restart result separately.

After [reviewing a paused routine](../crates/gateway/README.md#activate-an-imported-routine),
keep its run ID and delivery intent ID. Retry a lost trigger response with
the same request ID. Check the original intent in `messaging.status`. If the
destination cannot deduplicate a send and its outcome is uncertain, confirm
delivery at the destination before resolving it. A new trigger could duplicate
the original action.

## Review imported messaging settings

When using the [whole-profile importer](../crates/library/README.md#review-messaging-connections), check the platform entries in the returned `pending` list. Confirm the source account, channel and allowlist against the original profile. If package aliases appear in both the enabled and disabled lists, resolve the conflict in the source profile and preview again. Keep that profile until you have reviewed every destination. A paused routine with an old channel target needs a new destination before you resume it.

The preview checks account, routing and access policy conflicts separately for Feishu/Lark, Weixin and QQ Bot. Feishu and Lark share one package review. The preview compares direct and group allowlists by membership, so two lists with the same count can still conflict. Reordering a list or repeating a member does not trigger a warning. If it flags a conflict, compare the named fields in `config.yaml` and `gateway.json` against the intended account and conversation. Correct the source and repeat the preview. The report lists the field names and source locations without copying their values.

- **Feishu/Lark, Weixin and QQ Bot** use upstream catalog packages. Check the package in **Capabilities → Plugins** for the destination profile. If the report flags an unavailable, withdrawn or unverified package, leave it inactive. An enabled package alone cannot deliver messages through this gateway. Reauthorize only when a compatible transport is available and you have reviewed the account and routing.
- **DingTalk, WeCom and Yuanbao** are unsupported upstream Labs integrations. Their settings stay in the source profile. No sign-in is required in Mercury.

Desktop keeps earlier local settings intact. [Messaging notices](first-chat.md#check-a-messaging-connection) never start connections or show old enabled flags as live status.

## Undo archiving a chat

After a chat is archived, its notice offers **Undo**. The Undo archive shortcut defaults to Command+Z on macOS and Ctrl+Z elsewhere. Text fields keep their own Undo. The action restores the archived flag in the same profile and gateway, and leaves the current draft open. Dismissing the notice clears its Undo action. Archived empty chats are excluded when choosing a reusable draft.

## Choose an SSH profile

In **Settings → Gateways → SSH**, leave **Remote profile** blank to use the remote machine's default selection. Enter a profile ID to launch that profile with the stock CLI's profile flag. An explicit **default** selects its default home. Both save actions check the name. The launch trims spaces and converts ASCII letters to lowercase. Use 1–64 ASCII letters, digits, hyphens or underscores, starting with a letter or digit. The CLI reserves **hermes**, **test**, **tmp**, **root** and **sudo**.

If you switch machines while SSH or browser sign-in is starting, Mercury discards the old result. A sign-in also stops if another window has replaced that gateway's credentials. Reopen Gateways and try again on the selected machine.

Disconnecting SSH closes the local forward. Mercury stops the remote process only when its command still identifies the same store and launch. If the remote system cannot report the command, the process can remain running. A separately started gateway stays independent.

## Run independent MCP calls on one HTTP session

In the calling profile's `agent-settings.json`, add the server's exact configured URL under `mcp_server_settings`. Enable overlap for an HTTP server whose tools can run independently and whose session runs without sampling or elicitation.

```json
{
  "mcp_server_settings": {
    "https://tools.example.com/mcp": {
      "supports_parallel_tool_calls": true,
      "sampling": { "enabled": false },
      "elicitation": { "enabled": false }
    }
  }
}
```

Mercury connects and discovers tools before sending the batch. It checks permission and approval for each call, then runs consecutive approved calls to the same negotiated Streamable HTTP session together. Each result belongs to its original call and appears in the model's call order. The default, legacy SSE, stdio, and sessions using sampling or elicitation execute serially.

When an MCP server rejects a request, Mercury reports the HTTP status and up to 300 characters of the response after redacting recognized credentials. It allows 250 ms to read the entire diagnostic. Event streams, incomplete bodies and bodies over 8 KiB return the status alone.

If a Streamable HTTP server [expires a session with HTTP 404](https://modelcontextprotocol.io/specification/2025-06-18/basic/transports#session-management), Mercury stops using its ID. On the next tool refresh, it waits 250 ms and attempts one new handshake with a 60-second deadline. The original profile, credentials and tool filters must still match. A changed tool definition needs a fresh selection. A failed tool call is never replayed by this recovery path.

## Choose which of a server's tools the agent can use

Under the same `mcp_server_settings` entry for the profile's MCP server, `tools` limits the tools the agent sees and can call. Use the server's own tool names, either exact or as `*` and `?` patterns. `include` keeps only the matching tools, and an empty list keeps none. `exclude` drops the matching tools. When both are set, `include` decides.

```json
{
  "mcp_server_settings": {
    "https://tools.example.com/mcp": {
      "tools": { "exclude": ["delete_*"] }
    }
  }
}
```

A filtered tool is left out of the next turn's tool list, and a call to it fails as an unknown tool. Changing the filter during a turn invalidates the old connection for subsequent tool calls.

### MCP OAuth connections

MCP OAuth discovery, registration, token exchange, and refresh connect directly to public HTTPS endpoints. They do not use HTTP proxies or follow redirects. For local development, configure a loopback MCP URL to use loopback OAuth endpoints. A public grant cannot refresh through loopback.

Stored grants belong to their server URL. Older grants migrate only when their recorded OAuth resource matches the configured URL, including equivalent host case, default ports and trailing slashes. A changed URL or missing, invalid or unreadable grant requires sign-in again.

### MCP resources and prompts

Mercury offers `list_resources` and `read_resource` on servers that advertise resources. Servers that advertise prompts get `list_prompts` and `get_prompt`. A server can offer either without a tools service. Use the returned `nextCursor` as `cursor` to request another page.

These tools use the server prefix, approvals and filters above. For example, exclude `read_resource` to keep that tool out of the profile. A server's own named tools take priority on name collisions and count first toward the 128-tool limit.

## Diagnose a gateway startup failure

Open **Settings → Gateways** and select the **Local** connection. If **Start** fails, check whether the profile directory and owner lock are accessible. The launcher waits up to 15 seconds for the control endpoint. Check for an existing owner of the same profile before retrying.

Run the [gateway command](../crates/gateway/README.md#run) against a disposable profile in a terminal to read startup errors directly. A bind failure names the attempted address and keeps the OS socket error. When another profile's own Mercury owner in the same profile store holds that address, the message names its profile and readiness state; retrying cannot succeed until that owner stops or drains. The store is searched (up to 32 candidate homes in sorted path order) from a named profile's home and from the default profile's home alike. When the listener belongs to a shared `gateway host`, the message names the host, because draining one of its profiles leaves the listener bound: stop the host process instead. A plain occupied-address message means the listener is unrelated or could not be verified.

## Check or stop the local gateway after closing the app

The profile gateway can keep running after you close the last window so it can finish turns, serve other clients, and run configured jobs. The installed Windows app can show its status and drain it from PowerShell. Use the same Windows account and sign-in session you used for Mercury. If you started Mercury as administrator, open PowerShell as administrator too.

```powershell
$mercury = Join-Path $env:LOCALAPPDATA 'Programs\Mercury\Mercury.exe'
& $mercury gateway status | Out-Host
& $mercury gateway drain | Out-Host
```

Use the actual installation path if you installed elsewhere. Without `--data-dir`, the commands target the default local profile. For a named profile or custom data directory, add `--data-dir $profile` before the pipe in both commands. Use the directory shown under **Settings → Gateways → Local** as the value of `$profile`. The drain command gives running work time to settle and prints confirmation when the gateway has released the profile.

### Restore terminal commands on Windows

Mercury uses Git for Windows Bash. If a gateway outlives the desktop and lacks the Program Files environment variables, it also checks absolute Git installation `cmd` and `bin` entries on `PATH`, then the standard Git folders on the system drive. A custom installation on `PATH` needs both `cmd\git.exe` and `bin\bash.exe`. Restart the gateway after changing its environment.

## Wait for a background command

Use `process_manage` with `action: "wait"` and the process ID returned by the same conversation. A timeout leaves the command running. Wait again for the latest status. A process that already exited reports its exit code immediately. Use `log` to read earlier output.

A Rust application embedding the engine can call [`ProcessControls::subscribe_to_completions`](../crates/engine/src/processes/controls.rs) once per conversation. Choose a queue capacity of 1–64 events. A timed-out wait includes `completion_reserved: true` only if the engine reserved a slot for this process. Repeated waits share that slot. The event includes the process ID, an optional exit code and whether the engine lost track of the result. Read output from the original conversation.

Without a reservation, keep polling. Dropping a receiver discards its pending events. After a restart, check the saved process result. External notifications, heartbeats and launch-time notification requests remain unsupported.

## After an unexpected exit

The main window records that it is running in the profile folder, and removes the record when you quit or hand the app to the installer. If the record is still there at the next launch, the previous window did not reach a clean exit. Once the main window is usable, one notice above every screen names the local profile folder, which holds the diagnostics and saved state (the same folder **Settings → Connections → Diagnostics → Open logs** reveals). Dismiss the notice after checking it.

The notice is consumed only once it is shown. A launch that stops before the window is usable leaves it for the next one, and a newer crash never replaces it. A protocol handoff to an already running window, a secondary chat window opened with `--open-session`, and the headless `gateway`, `--help` and `--version` commands neither create nor consume the notice.

## Recover a chat without resending

If Mercury says a reply was not saved because storage is full, copy it before leaving the chat. Check both free space and the account’s storage quota on the machine holding the profile. A quota can prevent writes even when the volume has room. Check which actions already ran before trying again.

If a chat's folder has disappeared, Desktop offers **Move chat**. Select a project on the chat's machine or enter an existing absolute path there. **Browse…** opens the folder picker for a local chat. A remote chat uses its own gateway to check the destination. The move changes where new tools run and leaves the transcript, attachments and project files in place.

Desktop reads the project's primary folder again after the move. If the project list changed while you were choosing a folder, check the refreshed list and try again.

Reconnect to the same profile and open the existing chat. If replay reports a gap, fetch the saved history again. Native clients can look up an accepted request with `prompt.receipt` using the original admission ID. If the outcome is `unknown`, reconcile possible external effects before settling the receipt. Use the current execution generation with `prompt.resolve_unknown` to settle the admission and let queued work proceed. [Gateway recovery contract](../crates/gateway/README.md#persistence-and-limits)

A moved profile can reopen a chat whose private workspace path no longer exists. An existing external working directory remains attached. Once a remote session reports its model, the composer and context meter use that model's capabilities. Edits to reasoning and generation options apply to the gateway session while preserving its model, provider group, and unrelated options.

If the gateway reports `session_busy`, identify the process still holding the conversation, then close it gracefully. Protect the existing profile and try a disposable profile to distinguish setup problems from corrupt or unreadable saved state.

## Patch existing workspace files

Read every page of each file in the conversation first. The local `patch` tool edits up to eight UTF-8 files in one request. It follows the file tool setting and the same approval policy as `write_file`. The JSON arguments and each resulting file have a 64 KiB limit.

Each hunk names the first original line, counting from one. Supply the exact original rows in `remove` and their replacements in `insert`, without line endings. Use an empty `insert` array to delete rows. Order hunks by their position in the original file and avoid overlapping removals. Optional `before` and `after` arrays check the immediately adjacent rows, ignoring trailing spaces and tabs in context only.

```json
{"files":[
  {"path":"src/lib.rs","hunks":[{"line":1,"remove":["mod old;"],"insert":["mod new;"]}]},
  {"path":"notes.txt","hunks":[{"line":2,"before":["Plan"],"remove":["Rename module"],"insert":[]}]}
]}
```

Mercury checks every target and reserves one checkpoint per file when checkpoints are enabled. The retention limit must accommodate the whole batch. Each save replaces one file atomically. A later failure stops the batch and reports the failed path and receipts for verified saves. Reread affected files before retrying. Restore each saved checkpoint separately after checking for subsequent edits.

To check types, request a separate terminal call for the project's compiler. Its normal command approvals apply. Review the exit code and any diagnostics before continuing. Editing files alone never starts a build.

## Configure child agent routes and background work

When the context window is known, delegated results share a quarter of the parent’s remaining prompt space. Short summaries leave room for longer ones. Mercury reserves up to 2,000 bytes per summary when the tool limit allows it. A shortened result names the complete `summary.md` in the child session if saving succeeded and the reference fits.

In the profile's `agent-settings.json`, define named inference routes and the roles that can use them. A route can inherit the chat's backend, choose a saved endpoint with `endpoint:<id>`, or select a managed account with `account:<id>`. Set `allow_profile_fallbacks` on a role to use the profile's existing delegation fallback chain. Each child uses the parent's workspace and a tool grant no broader than its parent's.

```json
{
  "delegation": {
    "default_role": "research",
    "routes": {
      "quick": { "provider": "chat", "model": "your-model-id" }
    },
    "roles": {
      "research": {
        "routes": ["parent", "quick"],
        "max_depth": 1,
        "max_concurrent": 2,
        "max_turns": 5,
        "timeout_seconds": 120,
        "max_output_tokens": 2048,
        "allow_background": true,
        "terminal_tools": false
      }
    }
  }
}
```

Foreground delegation returns the children's answers in task order. Children with depth remaining can delegate within their role and wait for the results. With `background: true`, the conversation's turn returns task IDs while permitted children keep running. A background child declines requests that would need interactive tool approval. The parent can use the tool's `status` and `cancel` actions, and the owner can use `delegation.list` and `delegation.cancel` on the attached conversation. Supply a task ID to cancel only that child, or a delegation ID to cancel its batch. `delegation.pause` blocks new spawns profile-wide without disturbing children already running. The pause resets on gateway restart. `delegation.status` reports the live child tree with the pause flag and the default role's limits, and `subagent.list`, `subagent.roster`, and `subagent.interrupt` inspect and interrupt the live children of the sessions the caller may see. A pause also reaches a child that started before it: at depth 2 or deeper that child cannot spawn grandchildren while paused, and grandchildren queued before the pause do not start, although the child itself keeps running.

An owner restart marks unfinished children as interrupted. Ask the parent chat to continue a specific background task with `delegate_task` and `{"action":"continue","id":"<child-id>"}`. Use the individual task ID from `status`. A batch ID cannot select a child.

Set `delegation.auto_resume` to `true` in the profile to try an eligible child once on the next attended turn in the same parent chat. The default is off. Reopening a window by itself makes no model request. Pausing delegation blocks continuation. Stopping the parent cancels a pending or running automatic attempt and keeps it stopped through a settings change or restart. A later explicit continuation checks the current policy again.

Continuation opens the original child conversation in its original worktree. It requires the same provider, role and permissions, at least one saved file read or search, and remaining tool rounds. A missing result, an external action with uncertain effects, a replaced folder or an older record without a workspace identity leaves the child interrupted. Inspect the result before deciding how to proceed. `delegation.list` reports attempts, successful recovery and any late result after a stop under the original ID.

If Mercury cannot save a background result, the open chat marks that task as failed and reports a storage warning on the next turn. A later save by another child preserves the failure. If you restart before another save, Mercury reads the last saved checkpoint. Check the child conversation before retrying.

## Related docs

- [How a chat runs](architecture.md)
- [First chat](first-chat.md)
- [Local gateway protocol and limits](../crates/gateway/README.md#persistence-and-limits)

## Notes

An explicit Stop or a gateway shutdown changes the work that can still run. Follow the stored receipt when diagnosing a restart.
