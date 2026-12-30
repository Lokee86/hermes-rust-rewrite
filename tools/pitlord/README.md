# Run Mercury's architecture checks

Start with the [dependency rules](../../docs/architecture.md#dependency-direction) and the [maintainer map](../../docs/maintainer-map.md) when changing an architectural seam.

## Crate direction

The [terminal host](../../crates/terminal/README.md) owns command parsing and screen rendering. Keep it in the terminal area of `semantic.json` so the cycle check covers both interfaces. Engine, storage and gateway core must stay independent of the terminal.

From the repo root, run:

```sh
python -B scripts/check_crate_boundaries.py
python -B scripts/test_standards.py
```

The check reads Cargo metadata without building or downloading dependencies. It checks production and build edges across declared targets and features. Tests may depend on fixtures at other boundaries. A crate split passes when the production dependency paths respect the same roles. A report includes the shortest forbidden path, including any intervening crate.

## Mercury naming

With the pinned Pitlord executable on PATH, run these checks from the repo root.

~~~sh
python -B scripts/test_standards.py Naming
python -B scripts/check_semantic_architecture.py --naming-only
~~~

The [naming rules](naming.json) check tracked file and directory names and non-Markdown text. Stage new and renamed paths before running locally. The wrapper builds a temporary tree from the working copies of Git-tracked files, keeping build outputs outside Pitlord's scan. It masks only [registered literals](naming-exceptions.json). Each entry needs an exact repo-relative path, case-sensitive literal, positive count, reason and removal condition. Longer literals match first. Include enough context to distinguish a required compatibility value from a new product name. Counts must match exactly, including after deleting an alias. When registering a test compatibility literal under `crates/engine/src/mcp_store.rs`, update `naming-exceptions.json` in the same change.

If a file split moves a registered literal, register it under the new path in the same change. Streaming responses and credential-throttle tests reuse the registered session headers. Update counts when you add a use or a test. For plugin tests moved to `crates/engine/src/plugins/tests.rs`, recount the source and destination together. Recount legacy path references in stored-session tests when moving them.

When moving [plugin catalog tests](../../crates/engine/src/plugins/updates/catalog_tests.rs), check the source and destination counts for upstream IDs and repository names. Keep exact identifiers from the [catalog](../../docs/plugin-catalog.md) and run the naming check on the staged paths before merging.

~~~json
{"path":"fixtures/stock.txt","literal":"HERMES_HOME","count":1,"reason":"Stock CLI configuration","remove_when":"Stock CLI retires this key"}
~~~

The [rename rollout](../../docs/mercury-rename-plan.md) started with a naming-only baseline. Both gates now run without a baseline. New paths, case variations and changed occurrences require review even when a file already contains an exception.

The [Python-host registration tests](../../crates/python-host/tests/plugin.rs) exercise the existing plugin protocol during activation, refusal and session replay. When extending these cases, recount the existing test-path literals without broadening their patterns or changing the [capability contract](../../crates/python-host/README.md#capability-contract).

## Rust source boundaries

[Policy](policy.json) composes the shared adoption rules with [Mercury's source rules](semantic.json). File ownership follows the source roots. The gateway assembly includes the CLI, bundled registration and its integration tests. The gateway core contains the profile owner and shared messaging behavior. Stock adapters, the Reliquary adapter and shared Telegram transport have distinct responsibilities. The CLIProxyAPI provider and its launchers have separate ownership areas. The launcher crate assembles gateway and desktop binaries with the provider. Stock messaging adapters stay independent of both. New shared support files under `crates/` are covered when they are outside the named roles.

The source rules protect the foundation, restrict stock adapter imports and resolved calls into profile ownership and assembly code, and check cycles between declared areas. The owner rule also applies to calls through fully qualified Rust paths. Runtime lifecycle and persistence are covered by [behavioral tests](../../docs/verification.md). Each stock provider remains independent of other concrete providers through the Cargo check.

Standards and the build tests use the same [Warlock v0.5.5 installer](../../scripts/fetch-warlock.sh). It verifies the platform ZIP before unpacking it. Keep `bin/` and `adapters/` together. With an existing release, put its `bin/` on `PATH` and export `LEXICON_ADAPTERS` pointing to its absolute `adapters/` path.

For a fresh installation, run these commands in Bash from the repository root.

```sh
bundle="$PWD/.warlock/tools"
bash scripts/fetch-warlock.sh "$bundle"
export PATH="$bundle/bin:$PATH" LEXICON_ADAPTERS="$bundle/adapters"
python -B scripts/check_semantic_architecture.py --adapters "$LEXICON_ADAPTERS"
```

Keep the bundled adapters in place for subsequent scans. In PowerShell use `$env:LEXICON_ADAPTERS` in that invocation. Pass `--lexicon`, `--arcana`, and `--pitlord` to use explicit executable paths. The [contributor walkthrough](../../CONTRIBUTING.md#run-the-standards-checks-locally) also compares a separate base tree and verifies documentation.

The wrapper checks that Lexicon and Arcana published the same current snapshot under `.warlock/`, validates graph coverage and runs Pitlord. The full check keeps concrete adapters and gateway assembly out of gateway core and [session export](../../crates/gateway/src/session_export.rs) independent of runtime code. Each stage has 240 seconds within a 420-second total for one tree or 600 seconds for a comparison.

## Cyclomatic complexity

Pitlord measures branching in the indexed Rust sources under `crates/`. The scan reports scores above 15. The [policy](semantic.json) blocks named functions above 25 unless a [reviewed ceiling](complexity-ratchet.json) already applies, and a score measured at exactly the recorded ceiling still passes. Closures use line and column identifiers that change when code moves, so their individual scores stay advisory. Functions with the same name in one file share the highest ceiling for that path and name. When an existing method gains branches, extract cohesive helpers first so the ratchet can move down instead of up. Branches inside an extracted helper count only against the helper, so moving a cohesive span out of a function lowers the caller's score even when the logic is unchanged.

The wrapper checks without writing ceilings by default. After simplifying a function, run the following command and commit the lowered or removed entries. CI runs the same tightening pass and requires a clean diff. The base comparison rejects new or raised ceilings. For the v0.5.3 to v0.5.5 transition only, CI scores the unchanged base with v0.5.5 before comparing ceilings. This accounts for Rust error propagation with `?` and changes to how match arms and nested functions are counted. Only named functions already above 25 on the base qualify. A move to a new file changes the key, so simplify a high-scoring function before moving it. Remove obsolete entries when deleting a function. Pitlord keeps entries it cannot observe.

```sh
python -B scripts/check_semantic_architecture.py --adapters "$LEXICON_ADAPTERS" --tighten
git diff -- tools/pitlord/complexity-ratchet.json
```

## Layer regressions

Standards builds a second Rust graph from the PR base, the previous main revision on push, or the first parent on a manual run. `pitlord diff --full` applies the same [module rules](layers.json) to both complete graphs. Each new forbidden import or resolved call fails, even when another disappears. Once a removal lands, adding that edge back fails. These rules use no checked-in list of allowed violations.

- Gateway authorization, session lifecycle, workers and messaging stay below server transport and RPC dispatch. Authorization and workers also stay independent of messaging.
- Engine provider protocols, context preparation and persistence keep execution of tools, plugins and inference outside those modules.
- Desktop state, local configuration and gateway communication stay independent of presentation. Local configuration stays independent of gateway communication.

## Architecture scan ratchet

For each comparison, the wrapper seeds a temporary `pitlord scan --ratchet` file from the base graph alone. The candidate fails on a new boundary bypass, dependency depth corridor, hub bottleneck or dependency pressure finding. For matching findings, it also rejects increases in hop count, direct dependents of a hub or outgoing dependencies of a file under pressure. Once an improvement lands, the next comparison picks it up automatically.

For `dependency-knots`, Pitlord compares every directed file dependency inside the cycles it detects. The gate includes knots outside the 20 displayed results. A partial repair passes when no new edge becomes cyclic. A new internal import can fail even if the same files still form one knot. An existing edge can also become cyclic when you add a return path. Trace that path before editing the source named in the finding.

Use a separate clean checkout or archive at the intended base revision to run the same comparison locally. Omitting `--base-repo` runs only the full-tree checks.

```sh
python -B scripts/check_semantic_architecture.py --adapters "$LEXICON_ADAPTERS" --base-repo ../mercury-base
python -B scripts/test_standards.py RustLayers
pitlord scan --repo . --path-prefix crates --analyzers architecture,cyclomatic-complexity
```

The workflow publishes the full scan as `architecture-advisories`. Change impact and symbol bypasses remain advisory. Their lists can reach Pitlord's 20-result limit, so fixing one item can expose an older finding. Inspect the named calls before changing code because tests and re-exports can appear in the graph.

The [workspace rules](semantic.json) own every Rust file under `crates/`. The layer rules cover selected module paths within those owners. Keep both the Rust file and its submodule directory in the matching area when splitting code. Add a failing example to [the Rust fixture](../../scripts/test_standards.py) for each new direction. Promote a clean boundary to the full check when it must hold everywhere.

When moving authentication test fixtures, move their registered wire literals to the new test path and recount them there.
Named MCP fixture exceptions cover the legacy environment aliases and the sealed token marker accepted by older profiles.

After a merge that changes gateway dispatch, run the Standards comparison with `--tighten` against the new base. The measured limit for `profile_method` depends on both the upstream methods and the extracted access checks.

The optional Chat Completions plugin and its HTTP tests preserve the published session continuation header. Keep its wire literals scoped to those paths when updating the naming policy.
