# The bundled plugin catalog

[Mercury documentation](INDEX.md)

## Purpose

Explain which plugins the plugin page offers without a network, where that list comes from, and what
reconciling it with an upstream checkpoint changed.

## Overview

The plugin page lists two catalogs. Hermes Agent publishes one at
`https://hermes-agent.nousresearch.com/docs/api/plugin-catalog.json`; Mercury fetches it on launch and
once a day, and caches it in the profile. A copy of that catalog ships inside the app as
`crates/engine/assets/catalog/plugins.json.gz`, so a profile that has never reached the endpoint, or
could not reach it that day, still has installable plugins with reviewed pins.

`crates/engine/src/plugins/updates.rs` owns both: `parse_live` reads the published JSON, `encode`
writes the cache form, `bundled` reads the asset, and `catalog` returns the rows the plugin page
shows — the cached copy when there is one, the bundled copy otherwise, minus the plugins the catalog
withdrew and the ones that do not run on this system.

## Exact contract

The current cache stores ten columns per entry. The bundled snapshot and older
nine-column caches omit the final `default` flag, which Mercury reads as false.

| Column | Meaning |
| --- | --- |
| 0 `name` | The canonical plugin ID, which is the catalog key — not the manifest's file name. |
| 1 `description`, 2 `category`, 3 `url` | What the card shows. `url` is the entry's `docs_url` when it is `https`, else its repository. |
| 4 `title` | The human name; the publisher leaves it empty when the ID is the name. |
| 5 `repo`, 6 `sha`, 7 `subdir` | The install pin: an `https://` Git URL, a 40-hex commit, and the folder inside the clone. |
| 8 `platforms` | The systems the plugin supports; missing, null or `[]` runs anywhere. |
| 9 `default` | Whether the entry is a catalog default (`default: true` on an official or verified tier). |

A row is kept only when `valid_name` accepts the ID (at most 64 characters of `a-z 0-9 - . _`, no
`--`, no `..`, starting alphanumeric) and `PluginSource::from_catalog` accepts the pin. A value in
`platforms` that is not text is kept as `unrecognized`, so a malformed restriction stays a
restriction instead of reading as "runs anywhere".

The plugin page hides an installed catalog default from its Market grid, as the Desktop Market
does, while the **Installed only** view keeps its toggle, remove control and update badge; removing
the plugin makes its card discoverable again. The gateway's `plugins.manage` hub rows carry the same
flag as `catalog_default`, false for an installed plugin whose name is not a default catalog entry.
Category counts follow the current view. If hiding a default removes the selected category,
the Market shows **All categories** until that category is available again or you pick another one.

The published catalog's `removed` list becomes the profile's withdrawal list. Mercury reports
withdrawn plugins that are installed and leaves their files in place. If the list or any of its
records is malformed, Mercury keeps the previous catalog, ETag and withdrawals and skips automatic
updates for that refresh. Older catalogs can omit the list. An empty list means no withdrawals.

## The reconciled slate

The snapshot follows the catalog Hermes Agent published on 2026-12-16T16:11:06Z, which is past the
audited upstream checkpoint `5bf79414f6`. From the previous snapshot (3,063 rows, published
2026-12-12T15:31:50Z, reconciled against `56b897886c`) to this one (3,170 rows):

| Class | Entries | What it is |
| --- | ---: | --- |
| Added | 117 | Canonical IDs published since the previous snapshot, among them `agentread`, `icarus-flight` and `warlock`. |
| Revised | 109 | 106 pin moves, among them `openshell` 0.1.2, `claude-subscription-directsdk`, `hermes-mobile-app-connector`, `langfuse`, `proof-finder` and `tripo` at its final pin, and 3 entries that moved repository (`eos`, `hireko`, `tmewai`). No entry changed `platforms`. |
| Delisted | 10 | `antigravity-subscription-directsdk`, `cortive`, `elm`, `hermes-experientiallabs`, `hot-hermes`, `huddo`, `oc-free-provider`, `prompt-optimizer`, `solverforge-workbench` and `strunk`, whose manifests upstream deleted without adding them to `removed.yaml`. |

Of the 117 added entries, 68 contribute no code (a package of skills and MCP configuration), 14
tools, 13 tools and hooks, 19 hooks, 2 hooks and middleware, and 1 tools and middleware. All are
community tier and 23 declare a required environment variable. 90 run on every system; the rest are
restricted to one or more of Linux, macOS and Windows. Every added and revised pin, 226 in all, names
a commit that exists in its repository.

Four entries were reviewed against the package at their pin:

| Entry | Decision |
| --- | --- |
| `openshell` 0.1.2 (`4deb6313c8`) | The pin moves. The package still declares Linux and Windows, and an installation at 0.1.1 follows it through its recorded source. |
| `agentread` 0.2.1 (`c9ef18ae3d`) | Offered. It registers one `pre_tool_call` hook, which the [SDK contract](../crates/engine/assets/plugin-sdk-contract.json) supports, and installs the `agentread` Python package into the plugin's own environment. |
| `icarus-flight` 1.0.0 (`5be87828a2`) | Listed like every other `desktop` entry and refused at install. Its `desktop/plugin.js` registers only `composer.top`, `composer.middleware` and `palette`, so the installer answers "Icarus requires unsupported desktop areas" and writes nothing. |
| `warlock` 0.1.0 (`c1de446556`) | Offered once, as a package. It starts a separately installed Warlock v0.4.0 MCP server, and its tools arrive as `mcp_warlock_*`. The [linked Warlock](warlock.md) of an opted-in build is a build feature and not a catalog entry, and keeps its `warlock_*` tool names. |

## Intentional differences from the upstream checkpoint

| Difference | Why it is deliberate |
| --- | --- |
| The snapshot adds 117 entries where the audit of `5bf79414f6` counted 107 | It follows the published catalog, which kept moving after the audited commit, so offline and live agree and the first refresh has nothing to move. |
| `tier`, `requires_hermes`, `image`, `screenshots`, `version` and the capability lists are not rows | Mercury installs from a pin and shows what the card needs. The publisher omits default `tier`/`category` values from the payload, so those columns stay empty for newer entries rather than being invented. `tier` is read only to admit a `default: true` official or verified entry. |
| A version-gated `default: ">=X"` spec is not a default | Mercury carries no Hermes release number to compare, so it reads only `default: true`, as cores before the spec form do. Skipping a default leaves discovery unfiltered rather than hiding an entry. |
| A manifest's file name is not a plugin ID | The published catalog keys entries by `name`; two files say otherwise. Matching on the file name would silently drop both plugins. |
| The ten delisted entries, like `hermes-kame-provider` before them, disappear without a withdrawal notice | Upstream removed the manifests instead of listing them in `removed.yaml`. Mercury can only report what the catalog marks, so the entries stop being offered and an installed copy keeps running at its pin with its data. |
| A catalog entry that moves repository or folder is not migrated automatically | An update only ever re-pins inside the source a person reviewed. `pending` skips a row whose repository or folder differs, matching the installer's refusal, so the user reviews the new source and reinstalls. |
| The snapshot keeps other systems' plugins | It serves a fresh profile on Linux, macOS and Windows; the platform filter is applied when rows are read (`Row::runs_here`), not when the asset is written. |
| The bundled snapshot predates the default column | Its rows carry `default: false` until the next live refresh records the published flag; the snapshot asset is unchanged. |

## Regenerating the snapshot

A downloaded catalog is mapped by `parse_live`, filtered by `valid_name` and `PluginSource`, and
written by `encode`, without the host-platform filter. The builder is an ignored test beside the code
it reproduces. From the repository root, with the download saved as `plugin-catalog.json`, run

```sh
MERCURY_CATALOG_JSON="$PWD/plugin-catalog.json" MERCURY_CATALOG_ASSET="$PWD/crates/engine/assets/catalog/plugins.json.gz" \
  cargo test --locked -p mercury-engine --lib refresh_the_bundled_catalog_from_a_download -- --ignored --nocapture
```

Two runs over one download produce byte-identical output. The current asset is
`sha256 df362e0916d98e71bac06f86bfe1f8981ab079b79f5a9d87964bdd52d6d1f699` (1,563,538 bytes).

To reconcile a new checkpoint, download the published catalog, diff its `name`/`repo`/`sha`/`subdir`/
`platforms` against the asset, and check each added or moved pin names a real commit. Then regenerate,
update the counts in `the_bundled_catalog_is_the_reconciled_slate`, and record any difference from the
checkpoint in the table above.

## Diagnostics and failure behavior

- A fetched catalog that does not parse leaves the cached copy and the pins in place and reports
  `catalog_error`; nothing is installed from a catalog that failed to read.
- Mercury sends the stored `etag` only when every cached row has platform data
  and a boolean default flag. A `304` then keeps the cache.
- With a nine-column cache, the plugin page still shows installed entries even
  if the bundled snapshot lacks them. Refresh requests the full catalog until
  one succeeds. A cache without platform data falls back to the bundled snapshot.
- An empty catalog is rejected rather than stored, because it would hide every plugin.
- A failed update leaves the existing installation in place and does not stop the plugins after it.

## Tests that guard it

`crates/engine/src/plugins/updates.rs` tests the published catalog default flag: only `official`
and `verified` entries marked `default: true` are defaults, the flag survives the cache round trip,
and a failed refresh leaves a plugin found only in a nine-column cache visible
so the user can still disable and remove it. The desktop test
`an_installed_catalog_default_leaves_the_market_but_keeps_its_installed_controls` and the gateway
test `a_hub_row_reports_whether_its_catalog_entry_is_a_default` guard the surfaces.

`crates/engine/src/plugins/updates/catalog_tests.rs` exercises the slate offline: the row count and
the official, added, withdrawn and cross-platform entries; canonical IDs that differ from their
manifest file name; an install from the snapshot with no fetched catalog; a moved pin that updates a
switched-off installation and keeps it off; the withdrawn entry that is no longer offered while its
install is left alone; the ten delisted entries and an installed copy of one; the OpenShell update
from 0.1.1 and a pin from another source that is kept; the Icarus Flight refusal; the hook class
AgentRead needs and the Warlock package's tool prefix; a row that moved repository or folder and is
therefore not updated; a refresh
that moves no pin and rewrites no record; and the platform selection the refreshed declarations
produce on this system.

## Related docs

- [Implementation coverage and behavioral contracts](verification.md)
- [Find the code for a change](maintainer-map.md)

## Notes

The reconciliation was taken for a profile that has no network: the plugin page, the installer and the
daily refresh all read the same row shape, so the tests exercise them at the engine boundary. The
desktop plugin page itself is unchanged and was not rebuilt for this snapshot.
