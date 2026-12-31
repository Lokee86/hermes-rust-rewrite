# Native session library

`mercury-library` owns the desktop/gateway conversation catalog. It uses native
Rust filesystem and SQLite libraries and does not invoke the Python Hermes CLI.

```rust,no_run
use mercury_library::{UpstreamHistory, Library};
use std::path::Path;

let library = Library::open_default()?;
let project = library.add_project(Path::new("/chosen/workspace"))?;
library.select_project(Some(&project.id))?;
let chat = library.create_session(Some(&project.id), None)?;
let workspace = library.workspace_for_session(&chat.id)?.unwrap();
let mut session = mercury_engine::Session::open_in(&chat.directory, &workspace)?;
// Drive session.turn(...), then refresh the sidebar's title and activity:
library.touch_session(&chat.id)?;

// Only after the user chooses an existing database and a listed conversation:
let history = UpstreamHistory::open(Path::new("/chosen/upstream/state.db"))?;
let available = history.sessions()?;
if let Some(chosen) = available.first() {
    let result = library.import_upstream(&history, &chosen.id, Some(&project.id))?;
    // Display result.warnings and switch to result.session.
}
# Ok::<(), anyhow::Error>(())
```

## Storage and concurrency

The default root is `mercury_engine::Session::default_dir()` and can be overridden
with `MERCURY_DATA_DIR`. Tests pass private temporary directories explicitly.

```
mercury.db                     # chats, gateway turn records, catalog, routines and runs (SQLite)
library.lock                   # brief cross-process catalog lock
sessions/<native-id>/
  session.lock                 # engine's exclusive conversation lock
  attachments/                 # files sent with the chat
  gateway.json, draft.txt, …   # settings and unsent text for the chat
  upstream-source.json           # imported upstream rows, when applicable
```

`mercury.db` is Mercury's own file ([`mercury_engine::db`](../engine/src/db.rs)). It is not a Hermes
profile's `state.db`, which Mercury only reads to import. Each turn and each gateway receipt is a
row, so a reply writes its own rows rather than the whole chat, and a chat's transcript and gateway
state are saved in one transaction. The database uses WAL, full syncing, and overwrites what is
deleted. It is readable only by the user's account.

A follow-up turn's chat lookup, folder lookup, workspace lookup and activity update read or rewrite
only that chat's own catalog record and check only its own folder. They do not decode, validate or
check every other chat. `Library::project(id)` likewise reads only that project's record, without
decoding chats or checking their folders. A profile whose catalog is still `library.json` uses the
full catalog path.
An update advances the catalog revision and keeps record positions, pins, archives and unavailable
chats untouched, so another window still sees its concurrent moves and a restart sees the same list.

In **Settings → Backup**, choose **Measure** under **Local chat storage**. The desktop runs [`Library::storage_usage`](src/storage.rs) on a background thread. File counts and logical sizes include the database and journals, chat attachments, usage ledgers, other session files (including governed-memory receipts), locally stored gateway views, profile uploads and session-scoped uploads. Database totals also cover routines. Hard links count once per name. Workspaces, other profiles and files on remote machines are outside the scan.

The report is read-only. It counts regular `web-` files strictly older than seven days as a subset of staged uploads, using the gateway's cleanup rule. The gateway checks those files on the next web upload. The scanner marks a total as partial if it skips links or inaccessible entries, or if a tree exceeds 24 directory levels or the shared 100,000-entry budget.

Webhook subscriptions live per profile in `webhooks.json` (`Library::webhooks`, `create_webhook`, `rotate_webhook_secret`, `set_webhook_enabled`, `delete_webhook`). Each route pins a `SignatureScheme` (`generic` timestamped V2 / Standard Webhooks by default, or `github`, `gitlab`, `linear`), optional declarative `filters`, and optional entity `coalesce` settings. Obsolete body-only generic V1 signatures are rejected.

Every named profile records a random id in `mercury-profile-identity.json`. Opening an older profile creates its first id. Creating or importing a profile always assigns a fresh id.

Renaming a named profile with a memory session projection records its pending move in `profile-rename.json` at the registry root. The record is published from a temporary sibling, replacing the journal entry without writing through a symbolic or hard link. If publication fails, the profile and its projection keep the old name. Reopening a moved profile finishes its recorded projection binding.

Keep the opened `Library` when queuing a settings edit, plugin operation or catalog refresh. A path alone cannot identify the owner of a reused name. The engine's [profile write guard](../engine/src/profile_home.rs) checks the original id under the same registry lock used for creation, rename, deletion and import. The lock covers the local edit, including directory creation. Editing `SOUL.md` and saving plugin configuration use the same registry lock. If the profile is gone, has a different id or is being deleted, reopen the intended profile before retrying.

Catalog requests and dependency downloads run outside the registry lock. The installer stages downloads outside the profile and checks the handle again before publishing. A late refresh cannot write a catalog or a success or failure status into a retired home or its replacement. Browser sign-in and background token refresh also recheck the profile before saving. Plugin startup checks the same identity before opening an installation lock or writing host files.

Named profile exports and imports omit the stock dashboard migration record and its backup directory at the profile root. Those files describe the source machine and can contain its launch environment. Files with the same names inside a project remain portable.

Deleting a named profile records the deletion in the registry root (`profile-delete-<name>`) before anything is removed. If the cleanup or removal refuses, or the process stops, the record stays incomplete: the profile is listed as delete incomplete, and opening it, creating or importing under its name, renaming it and editing its SOUL.md all refuse while its remaining files are preserved. Deleting the name again finishes the deletion under the profiles lock. A record that does not read as finished protects the leftovers the same way, so only a finished record lets a same-name create replace a shell a stale writer remade. A finished record is retired when a rename or import publishes under its name, only an empty shell at a finished name is replaced by create, and an incomplete deletion whose folder is already gone remains listed until it is finished. Bot profiles are deleted from the Bots page and are not covered by this record.

The engine stores the conversation's prompt snapshots in a private table keyed by conversation and execution scope. The table is created when a snapshot is first saved. Saved transcript summaries keep their existing format. Native chat and profile backups preserve the snapshots.

Native admission receipts can retain the saved endpoint scope and model options for queued execution and background memory processing. Completed receipts can report the effective provider route. These records store route identifiers and scope checks alongside the transcript.

A named-profile archive stores file modification times to whole seconds, including times before 1970. If the filesystem reports an invalid timestamp, the archive uses the Unix epoch for that entry and keeps its contents. Other I/O errors still stop the export.

A named-profile archive records which private workspace belongs to each session. Importing the profile in a different data directory restores those paths into the imported copy, even when the original is still present. A working directory selected outside that session keeps its saved path. Archives created before this ownership record use the existing path recovery rules.

Pending desktop links, the handoff lock, desktop recovery records and the prompt recall consent and lock files stay on the source device. Named-profile imports discard these entries from older archives, including those in nested profiles. Files with the same names inside a project are preserved.

Earlier versions kept a `conversation.json` per chat, `library.json` and `cron/jobs.json`. A chat
moves when its owner next opens it, the catalog when the library opens, and routines at their next
change. Each is written, read back where it is a chat, and only then is its file renamed to
`*.before-sqlite`. Those files are kept: Mercury does not read them again, and a chat's goes when the
chat is deleted. Until a chat moves, readers use its file. A version from before the database does
not see chats that have moved.

Projects are existing canonical folders; imported upstream `cwd` is
provenance and never automatically grants execution access. A selected native
conversation supplies its own workspace, so desktop and gateway share history
without depending on process cwd. The catalog lock is never kept for a model
turn. The engine separately rejects two owners opening the same conversation.

`Library::project_for_cwd` checks attached folders first, including secondary
folders. Outside those folders it follows a linked checkout only when the
nearest Git marker, the main repository's `.git/worktrees` entry and both
backlinks agree. A nested repository stops the search. The lookup does not
register a new folder or change the project's primary folder.

The gateway checks every project chat under the catalog lock before deleting
a project. Move chats that still use its workspace or memory first. Restore
any unavailable chats so the gateway can check them. If a check fails, the
project, its selection and all chat assignments stay intact.

`set_archived(id, bool)` soft-hides or restores a conversation without opening
its engine or changing its transcript. Manual archive survives subsequent opens;
restoration is explicit. `set_pinned(id, bool)` persists append-order pins without
changing conversation activity time. Archived pins stay out of the active list
and retain their pin when restored. Use `delete_archived(id)` to delete an archived
conversation. Files the user created in its default workspace are preserved
outside the session directory.

`sessions(project_id)` lists active conversations. `list_sessions(&SessionQuery)`
combines a workspace, `ArchiveFilter::{Active, Archived, All}`, an optional pin
filter, and case-insensitive title/native-ID/imported-Hermes-ID search. Pinned
sessions appear first in durable pin order, followed by recent conversations.
`session(id)` remains available for direct lookup of an archived conversation.
Version-one catalogs written before these fields existed upgrade additively.

`Library::catalog_snapshot()` reads and validates the catalog once for related
views. A snapshot owns its metadata and releases the catalog lock before
filtering or sorting. Use `has_sessions` for an existence check, `list_sessions`
for ordered results, `session` for a specific ID, `discovered_repos` for client-recorded
repo roots, `authority_sessions` for every
validated chat and `pending_memory_deletions`/`memory_deletion_source` for the
memory deletion journal. A new refresh takes a new snapshot so another window's
changes become visible. Writes and recovery still go through the live library.
`Library::session(id)` revalidates one chat's current catalog record and
directory without scanning every other chat; use it before acting on a snapshot
summary that may be stale.

`Library::scoped_sessions(origin)` returns the active, visible, non-bot chats in
`origin`'s project, bot and roster scope in the same order as `sessions`. It reads
only the catalog head, matching session records and their folders, so a prompt
hook candidate lookup does not decode, validate or check unrelated chats.

Opening a profile reads and validates the catalog once. Pending session deletion
cleanup runs only when the catalog journal has entries, so an ordinary open does
not read and validate the catalog a second time.

Run `cargo test --locked -p mercury-library --lib catalog_snapshot::tests`
for selection, filter and missing-folder checks. To compare six separate
reads with one snapshot over 1,000 local conversation folders, run
`cargo test --locked -p mercury-library --lib compare_startup_catalog_reads -- --ignored --nocapture`.
The measurement covers catalog I/O, validation and projection. It excludes
gateway startup and window rendering.

`Library::probe_storage(&mut validated)` is the bounded store check used by periodic
readiness samples. It reads the catalog revision, opens the catalog lock file for
read and write access and checks the sessions directory, database and write-ahead log metadata. It
loads and validates the catalog (including its chat directory checks) only when
that mark changes or `validated` is empty. A failed check clears the mark so the
next sample validates again. External writers must advance the catalog revision.
Metadata alone cannot detect every change on coarse timestamp filesystems. Run
`cargo test --locked -p mercury-library --lib storage_probe::tests`, and
`cargo test --locked -p mercury-library --lib measure_readiness_store_probe -- --ignored --nocapture`
to print catalog reads, directory checks, lock time and latency at 1, 100 and 500 chats.

The `test-support` feature exposes `catalog_read_count(root)` and
`reset_catalog_read_count(root)` for tests that count full catalog reads per
profile, including calls made on blocking worker threads.

An original one-conversation Rust `conversation.json` at the library root is
copied into the catalog once. Its source file is retained unchanged.


## Branch a conversation

`Library::branch_session(id, keep_turns, title)` starts a new native conversation from the first `keep_turns` turns of another one, in the same project. The parent is only read: its transcript, attachment files and lineage stay as they were. The branch gets its own copy of the stored attachments, so editing, rewinding or deleting either conversation leaves the other unchanged. A branch through a turn that is still running is refused, and so is a bot chat.

The branch records where it came from. `branch_origin(id)` returns the parent and the number of turns copied, and `branches(id)` lists a conversation's branches, oldest first. Both survive a restart. A branch pins its own system instructions when its first new turn starts, so it reads the project instructions of its own workspace.

The gateway uses `Library::branch_session_keyed(source_id, title, count, request_key)`. An omitted or zero count copies the whole transcript. A positive count selects the first turns with a prompt, transcript entries, or attachments. The selection can end before a running turn but cannot include it. Retrying with the same source and request key returns the published branch. Use a new request key if an earlier attempt left an unpublished branch directory. Supply a title if the automatic numeric suffix has reached its limit.

## Move a conversation

`Library::move_session(id, project)` moves a stored conversation into another project, or out of every project with `None`. Only the catalog's project reference changes: the conversation directory, transcript, attachments, title, creation and activity times and branch lineage stay as they were, so a moved chat keeps its own files and its place in the sidebar. `workspace_for_session(id)` answers the destination project's folder afterwards, so a closed chat runs in that workspace and reads its project instruction files when it is opened again. A bot chat belongs to its roster and is refused, as is a destination the catalog does not have.

For a workspace repair, the gateway holds the chat writer and calls `Library::move_session_workspace_at` with the canonical destination and the observed catalog revision. The library checks both under the catalog lock before saving settings. A settings error discards the proposed project change, including any new project. If the catalog write fails, the caller's undo operation restores the previous settings before releasing the lock. Neither callback may call back into the catalog.

## Roster transcripts

New bots get a profile ID before they appear in the roster. When opening a session for an older bot, `Library::bot_session_profile` checks its roster entry, directory and any recorded ownership before adding a missing ID. A legacy roster with no owner and no marker can start plugins. Removing that bot still retains the directory. Only a marker that matches the recorded owner permits deletion.

For a bot inside a named profile, plugin, roster and settings writes lock the outer registry before the bot registry. A parent rename waits for local writes to finish. Opening a missing bot cannot recreate its parent. Restoring a parent archive replaces existing nested profile IDs before publication, so a writer from before the restore must reopen the bot.

Once the roster records a pending bot deletion, Mercury refuses new opens and writes for that bot even if its directory is still present. Retry deletion from the Bots page to finish cleanup.

Creating a named profile reports an occupied name when another profile owns the destination. A storage failure such as denied write access includes the operating system error.

The catalog keeps canonical Bot Chat and Group Chat transcripts under their existing session IDs. `registered_bots` returns stable registrations. Renaming a bot's display name leaves its registration unchanged. `roster_audience(session_id)` reads the original bot registration and profile name or durable group ID from the session record. Existing active roster chats derive the binding from the current registry and persist it on their next open.

A deleted bot or group leaves its transcript archived for the owner. The record keeps the original roster audience for source maintenance. Detached backups imported into another profile keep their history and receive a new local session ID. Their former scope stays outside the receiving profile's member policy until the host can establish ownership.

## Retry a native backup

Call `Library::review_native_backup` with the archive path. Show the summary and the names from `NativeRestoreRequest::memory_recovery_files()` before confirmation. An empty list means there are no native notes or persona files to recover. Pass the same request to `Library::restore_native_backup` after confirmation. The [restore code](src/native_backup/restore.rs) binds the operation to the inspected bytes and the resolved destination. It checks the profile again as it publishes the chats. Two profiles can review the same archive independently.

If the worker stops, reopen the destination and review the same file again. The catalog lock serializes restores across windows and processes. A reservation records the new chat directories before staging starts. A retry removes unfinished copies and starts that operation again. Publication saves the chat list and its receipt together. If the reply or completion file is lost, the receipt supplies the original count and recovery directory, even after a different backup was imported.

A retry reports the original operation. It does not bring back a chat you subsequently deleted. The separate `import_native_backup` API starts a fresh import, counts only the missing conversations and retains earlier recovery files. The [restart tests](src/native_backup/restore/tests.rs) exercise both sides of publication.

## Manual Hermes import

The catalog writes `"kind":"upstream"` for imported chats and accepts
`"kind":"hermes"` in existing records. REST clients continue to receive
`"source":"hermes"` and can filter with `source=hermes`.

The compatibility reader follows upstream `persistence/sqlite/_schema_ddl.py`
and `persistence/sqlite/conversation/_store/messages.py`. It validates real
`sessions` and `messages` tables, reads optional newer columns when present,
decodes `\0json:` content and JSON tool calls, and combines compression ancestry
and its preferred continuation without merging explicitly marked branches,
delegates or resets. It deduplicates copied display/message identities.

The history picker shows each conversation once. Search matches the titles and
IDs of its own compression segments. An imported chat keeps the source start
time and latest activity when dated. The archive records the import time
separately. A worker's later messages cannot move its parent up the list.

For a batch, pass the last ID of each selected chain from `UpstreamHistory::conversations()`
to `Library::import_upstream_batch` with the same snapshot and an optional project ID.
Each conversation commits separately. The active chat and selected project stay unchanged.
`BatchImportReport` counts new copies, existing copies and failures, records the first
failure and lists each conversion warning once. Retrying keeps existing chats in their
original projects.

Preview, search and import use the original `created_source` when available,
even when a worker was relabelled as a chat. An explicit `_chat_adopted`
marker lets the adopted segment continue a chat. Its new workers remain
separate. Older databases keep using the recorded source and fork markers.
A direct archive read of a worker can follow its own compressed history.

The visible transcript excludes model-only rows, including older rows whose
display metadata was encoded twice. Imported messages with a source timestamp
keep their original send time in the native transcript.

SQLite never opens the original database. Read-only file handles copy the main
database and its optional WAL into a private temporary directory. Source size,
mtime and inode are checked across the copy; changing sources are retried three
times. Active rollback journals are rejected. SQLite opens only the disposable
snapshot in read-only/query-only mode with trusted schema disabled. The source
database, WAL, and shared-memory file are not written or migrated.

Before opening the destination, the import CLI checks every file returned by
`UpstreamHistory::source_files` against the existing files in
`mercury_engine::db::LIVE_DATABASE_FILES`. This protects the main file, WAL,
shared memory and rollback journal from aliases at the destination, even when
the destination has no main database yet.

The native copy supports text conversation and recorded tool transcripts.
Every selected lineage row, including inactive messages, multimodal JSON,
reasoning, and unknown columns, is retained in `upstream-source.json`. BLOBs use a
typed hexadecimal wrapper. Import does not install upstream system prompts or
provider settings, resolve attachments, or execute historical tools. Historical
tool entries use `approved=false` because native approval cannot be inferred
from an upstream transcript. The report explains text-only conversion and other
limitations; callers should display it.

Limits are 4 GiB of source database/WAL, 100,000 listed sessions / 64 MiB of
picker metadata, and 20,000
messages / 64 MiB of raw transcript JSON per imported conversation. Missing or
unsupported sources fail without creating or modifying them. Reimporting a conversation
appends new upstream turns to the existing chat. It can finish an unchanged
partial turn even if you have since chatted in Mercury. Close the chat before
updating it. If the upstream history diverges or a reply would overwrite your
edits, the import stops and leaves your chat intact.

## Preview a whole Hermes profile

`preview_upstream_profile(folder)` is the preflight for importing a stock Hermes
Agent profile. It reads the folder and returns an `ImportPreview`: one item per
conversation, compression continuation, project, attachment, persona, memory
file, skill, routine, settings file, messaging integration and credential, each with a disposition and
its intended destination in the Mercury profile.

The preview indexes folder rows by project ID. Within each project the primary
path comes first, followed by distinct paths in database order. Every source
folder row counts toward the 20,000-row limit, including orphaned references.

- **Preserve** covers projects with all folders present, persona, notes,
  eligible skill folders and supported attachments. Skills require review.
  A skill with more than four nested folder levels or 64 files stays pending
  as a whole. Move deeper references up before importing again.
- **Transform** joins compression continuations, keeps available project
  folders and converts supported settings. Routines arrive paused.
- **Skip** leaves hidden or subagent sessions, archived or unavailable
  projects, disabled skills, caches, logs and inactive platform bindings
  behind. The preview explains why.
- **Sign in** identifies `auth.json` and variable names in `.env` that need
  operator attention. Unsupported Labs variables are skipped.

The preview opens no Mercury profile and writes nothing. `state.db` and
`projects.db` go through the same private snapshot as conversation import. The
preview retries a profile that changes while it is read, then refuses with a
request to finish the active turn or close Hermes. Each item's `origin`
(`upstream:<kind>:<key>`) is the same on every
preview of the same source. The preview holds no credential values. It shows no
private path except project folders, which the operator confirms.

## Import a reviewed profile

`Library::import_upstream_profile(root, &preview)` applies a preview the operator
reviewed. It repeats the preview and stops if the resulting plan differs.

Each kept Hermes project folder becomes a Mercury project. A folder the library
already has keeps its project and its name. Each kept conversation, with its
compression continuations joined in, is imported into the project whose folder
holds its working directory. If the recorded workspace is unavailable, pass a
map from the old folder to an existing local folder to
`Library::import_upstream_profile_with_workspaces`. A conversation with no available
or remapped project folder is imported without a project. Close an existing chat before remapping its workspace.

Referenced supported files inside the source profile's `attachments/` folder
are hashed during review and copied into the native transcript. Files missing
at review time produce a warning. If a reviewed file disappears, changes or
becomes unreadable during copying, Mercury stops before publishing that chat.
Restore the reviewed file and retry, or review a new preview. Unlinked files
remain in `pending`.

### Resume an interrupted profile import

Reopen the same Mercury profile and retry the unchanged snapshot **from the
same source folder**. Mercury identifies a conversation by its source database
path and session ID. Moving the snapshot can create a second copy.

Mercury reserves a new chat before creating its directory. Publishing the
chat clears the reservation in the same catalog transaction. A retry cleans
up an unfinished copy, including its transcript rows. If another process has
an unfinished file open, close it and retry. You can still use saved chats.

The import commits one chat at a time. Projects and chats that already appeared
in Mercury stay in place, including turns added after import. Retry completes
the remaining work and reuses routines already staged. New routines stay paused
until you review and activate them. Keep the original profile intact until you
have verified the imported conversations, workspaces and attachments.

### Review imported profile files and routines

The import preview records the exact versions of the persona, notes and
settings. Preview again if any of them changes. Mercury leaves the source
profile intact.

| Source | Forward import |
| --- | --- |
| `SOUL.md` | Copy the reviewed persona once. An existing local persona keeps precedence. |
| `memories/MEMORY.md` and `memories/USER.md` | Copy each enabled store separately. The destination's [memory provider](../gateway/README.md#profile-memory-provider) controls which notes reach a chat. |
| Reliquary | Records, shared project grants and approved identity stay with their original owners. Enroll and grant access separately. |
| External memory | The original service keeps its records. Configure the connector separately and choose the provider in Memory settings. Credentials stay behind. |
| Memory plugins | Records and configuration stay with the plugin. Set up the plugin separately in the receiving profile. |
| Other files, links and invalid text | Check `pending` for items requiring manual review. Databases, locks and old note backups never become live notes. |

A source with `memory` in `agent.disabled_toolsets` or the provider set to
`off` transfers no notes. A default destination switches to `off`. Check
`pending` if the destination already chose another provider. The two built-in
note switches work independently. When the source disables the memory toolset
and still names a provider, the same **Memory provider** entry reports both
the opt-out and which records stay behind. The report omits private plugin IDs
and unrecognized provider names.

Mercury lists identical files in `copied`. It can fill a whitespace placeholder
on first import. A zero-byte file counts as explicitly cleared. A private receipt
records that a file was accepted, without recording its contents. A later import
leaves changed, cleared or removed files alone and reports them in `pending`.
Merge by hand if you want to bring those notes back.

A native backup keeps the persona and both Markdown files as manual recovery
copies. Inspect `memory_recovery_files` and `memory_scope` in the recovery
folder's `manifest.json`. Restore leaves the current provider, persona and
notes untouched. Archives created before a deletion can still contain the old
text. Protect those archives and remove them separately if necessary.

After forgetting a Markdown note, changing providers and reopening the profile
leaves the note cleared. Restoring an older archive puts its copy in the recovery
folder. Repeating the forward import leaves the cleared note in `pending`.
To forget a record held by Reliquary, an external service or a plugin, use that
provider's own controls. Deleting a local note has no effect on those stores.

A skill disabled in the source stays behind. New enabled skills appear in
`reviews` and stay inactive until approved. If Mercury has an active managed skill
with the same name, the report identifies its revision and origin.
Matching files count as `copied` without another review. Different files stay
in `pending`. To keep both versions, make a copy with a new folder name and
a matching `name` in `SKILL.md` before importing again. Neither outcome
changes the existing skill or its origin. Invalid folders also appear in
`pending` with a reason.

Supported prompt routines in `cron/jobs.json` appear in `routines` with a
Mercury id and a pending review. The preview shows the schedule, time zone,
and whether a destination needs reconnecting. Only numeric Telegram and
Discord chat identifiers are displayed. The original binding is never used.
A missing working folder is dropped. Scripts, monitors, missing prompts and
unrecognized schedules remain in `pending` for manual setup.

A new import has no next run. Run now and Resume refuse it, even after a
restart. Review the prompt, folder and schedule in Routines. **Activate
locally** uses this profile's current model and local delivery. For a pinned
model and an authorized channel, use the
[gateway review action](../gateway/README.md#activate-an-imported-routine).
Both choices check the reviewed revision and save the next occurrence in the
routine's time zone. An elapsed one-shot needs a new future time.

Supported `config.yaml` settings include time zone, maximum
turns, approval mode and timeout, checkpoints, secret redaction, memory
switches and limits, personality, prompt cache lifetime, the file read limit and tool output limits.
A setting the Mercury profile already changed from its default keeps
Mercury's value, and a value Mercury refuses is named with the reason. Either
puts `config.yaml` in `pending`; otherwise it is listed in `copied`. The
reason lists what was applied. The model, provider and fallback providers are
not copied, because their sign-ins do not move: a `model` item in `pending`
names them so the operator can choose them in Mercury. Preview and report use
model and provider identifiers for structured fallback entries. They omit
credential fields, headers and endpoint URLs. Sign in again on this machine.

Running it again reuses those projects, conversations, reviews and routines,
and leaves settings that already match, so new Mercury turns and edits are
kept and nothing is duplicated. Credentials that require action remain in `pending`.

## Review messaging connections

The [messaging preview](src/import/preview/messaging.rs) lists existing bindings
as `upstream:platform:<key>`. These rows have disposition `Skip` and no live
destination. The final `ProfileImportReport.pending` keeps the platform rows
so callers can show the operator what stayed behind.

| Source | Review in the destination profile |
| --- | --- |
| Feishu/Lark (`feishu`), Weixin (`weixin`), QQ Bot (`qqbot`) | Check catalog availability and the installed package's pin, provenance and enablement. Review the account and routing before reauthorizing. The default gateway build has no live transport for these packages; the optional `feishu` plugin feature provides a native Feishu/Lark transport. The optional `qqbot` plugin feature provides a native QQ Bot transport. |
| SimpleX (`simplex`) | A bundled stock adapter built with the gateway's optional `simplex` feature, not an upstream catalog package. Upstream SimpleX platform bindings stay behind with the other inactive bindings; configure SimpleX in the destination profile. |
| DingTalk, WeCom including callback mode, Yuanbao | Unsupported upstream Labs integrations. Leave them inactive. |
| IRC (`irc`) | A bundled stock adapter built with the gateway's optional `irc` feature, not an upstream catalog package. Upstream IRC platform bindings stay behind with the other inactive bindings; configure IRC in the destination profile. |

The optional ntfy plugin checks its own `ntfy` catalog package in the profile; it is not part of the library import rows above.

The preview checks platform sections in `config.yaml` and legacy
`gateway.json`, plugin enablement lists, known package directories and
`.env` variable names. The same package names work in lists and under
`plugins/`, including `platforms/lark`, `weixin-platform` and `qqbot`.
Feishu and Lark share one review row that lists each detected location.
The reviewed plan binds both `config.yaml` and legacy `gateway.json` to their
original bytes. Changing a private binding value after review requires a new
preview even if its redacted field summary stays the same.
For each catalog package, the preview and pending report flag conflicting
`account_id`, `app_id`, `domain`, `home_channel`, `dm_policy`, `group_policy`,
`allowed_users` and `group_allowed_users` settings by field name. Allowlist
comparisons ignore ordering and duplicates. Reports omit member identifiers.
If the destination's catalog withdrawal record is unreadable or its installation
index lists that package twice, the report asks for repair before review.
A new profile without an update record uses the bundled catalog. The import
leaves the index, update record and connection state untouched.
The preview records explicit enablement, recognized chat
policies and the sizes of user lists. It identifies private fields such
as `home_channel` and `account_id` by name. Confirm their values in the
original profile. Correct malformed `gateway.json` and repeat the preview.
The importer never copies platform credentials, runs source plugins, changes
package enablement or schedules a delivery. See the [operator steps](../../docs/local-runtime.md#review-imported-messaging-settings)
and [transport qualification requirements](../gateway/ADAPTER_CONTRACT.md#package-migration-and-labs).

## Import limits and project removal

- Imported sessions are snapshots. Changes in the source profile do not
  sync back to the native copies.
- Legacy unmarked compression forks and advanced upstream display/checkpoint
  reconstruction can differ from upstream's full presentation layer. The raw
  archive preserves the selected lineage for inspection.
- The gateway supports `projects.delete`. Move chats that depend on the
  project's workspace or memory before deleting it. See the [gateway API](../gateway/README.md#supported-operations).

## Install a profile distribution

A distribution is a directory or repository whose root holds `distribution.yaml`. `Library::install_distribution` publishes a new profile from it, and `Library::update_distribution` refreshes that profile from the source the manifest records.

The recorded source is visible in the install report, profile listing and export. Authenticate through a Git credential helper or SSH agent. Use `git@host:path` for shorthand remotes or `ssh://user@host/path` for other SSH usernames. Mercury refuses repository URLs containing passwords, HTTP usernames, queries or fragments. Failed clones report the process status and omit Git diagnostics, which can contain private data.

```rust
# use mercury_library::Library;
let library = Library::open("/srv/profiles")?;
let report = library.install_distribution("github.com/acme/research-bot", Some("research"))?;
println!("wrote {:?}, kept {:?}", report.written, report.kept);
# Ok::<(), anyhow::Error>(())
```

| Profile-relative path | Ownership | On install | On update |
| --- | --- | --- | --- |
| `SOUL.md`, `mcp.json` and every other authored file | Managed | Written | Replaced |
| `config.yaml` | Overridden | Written | Kept once the profile has one; `force_config` takes the author's copy |
| `cron/jobs.json` | Managed | Merged by job id, stored trimmed; a newly shipped job arrives paused | Same, and each job keeps the installer's enabled or paused state and run record |
| `skills/<category>/<name>/` | Managed | Staged as a complete folder | Refresh pristine files, retire unchanged removed files and keep local additions and edits. Refuse a collision with another installed skill before writing. |
| `memories/`, `sessions/`, `logs/`, `plans/`, `workspace/`, `home/`, `backups/`, `uploads/`, `cache/`, `local/`, `plugin-data/`, `state-snapshots/` | Preserved | Never read | Never touched |
| `profiles/` and its children | Preserved | No child profiles installed | Child identities, configuration and data stay local even with `force_config` |
| `agent-settings.json` and `managed/` at the profile root | Preserved | Excluded even when named in the manifest | Operator settings, administrator pins and the remote layer survive `force_config` |
| `.env`, `auth.json`, `accounts-oauth.json`, `.mercury-storage-key` and its `.lock`, and `state.db` / `mercury.db` with their `-wal`, `-shm` and `-journal` sidecars, at any depth | Preserved | Never read | Never touched |
| `mercury-profile-identity.json` | Preserved | Never written: the installer mints the profile's id | Never replaced, even when the manifest claims the file |

A database lookalike such as `mercury.db.notes` is an ordinary file the distribution may own. A protected name is compared without regard to case, because a case-insensitive filesystem cannot tell `CONFIG.YAML` from `config.yaml`: the same shipped name is protected under any spelling, credential stores included, and a reserved file is written under the spelling the profile already holds rather than beside it. `distribution_owned` in the manifest narrows the authored roots. An install from a directory records its canonical path as the source, so an update does not depend on the working directory the install was run from. An empty or absent list inherits `SOUL.md`, `config.yaml`, `mcp.json`, `skills`, `cron`, `distribution.yaml` and `.env.template`; every other entry under `cron/` is scheduler state and stays local. A declared root takes the spelling the distribution ships, so a manifest written on a case-insensitive filesystem that says `CONFIG.YAML` for a shipped `config.yaml` is the operator's `config.yaml` everywhere, and two shipped names for one declared root are refused.

A destination is written once: a manifest that names a folder and a file inside it (`cron` beside `cron/jobs.json`) plans the file once, so the merged store is never copied over. The payload is planned and validated before the first write, so a link in the distribution or at a managed path in the profile, a shipped path where the profile holds a file (or the reverse), or a cron store that cannot be merged refuses the whole install and publishes no profile. An install finishes in a staging folder beside the profiles and is published with one move, so a refused payload can be retried from the same source.

A skill update compares each file with its last distributed SHA-256 digest in the installed manifest. If both copies changed, `profile update` keeps the local file and lists its path under `review` in JSON. Compare it with the source before reconciling the copies. Copy the author's version into place and update again to accept it. A missing baseline on an older profile is treated conservatively. Forcing configuration never forces skill edits.

A distribution proposes one atomic batch of up to 32 managed edits. Larger batches are refused before publication. For a matching active, unprotected managed import with the same original guide, `managed_reviews` lists pending review IDs. Inspect the diff and approve or reject it in the existing skill review UI. The active managed revision remains unchanged until approval. Local-only references stay out of the proposal. Plugin catalog documents remain with their owner. No timeline plugin is required.

Retry an interrupted update from the same source. Staging stays outside discovery. If the old folder was moved aside and publication did not finish, Mercury restores it before retrying. If the new folder already landed, it stays live. The previous backup is retained under `.recovered-skill-*` for inspection. Editing a restored reference leaves that backup unchanged. An unrelated occupied backup path stops the update.

The report lists profile-relative paths and job and review IDs without file contents. It never reads `.env`, and the manifest's environment requirements reach the profile as `.env.EXAMPLE`, which an existing `.env` always shadows.

The manifest keeps the authored `name`, `version`, `description`, `author`, `license` and `hermes_requires` fields plus the `source` it was installed from and `installed_at`. It travels with the profile folder, so a rename and an export/import keep it. `hermes_requires` is reported and not enforced: Mercury's release line is not the upstream Hermes one, so a comparison would refuse every distribution authored for upstream.

## Run the tests

Run `cargo test --locked -p mercury-library` from the repository root. The
[contributor guide](../../CONTRIBUTING.md#run-your-first-test) walks through a
single test. The import tests use synthetic SQLite databases and check that
reading them preserves the source file contents and modification times.
