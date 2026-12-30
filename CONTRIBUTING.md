# Contributing to Mercury

When you send a message, the desktop shows the conversation, the gateway manages the active chat, and the engine runs the model and its tools. The session library gives the desktop and gateway a shared catalog of chats and projects. The gateway also handles messages from services such as Slack and Telegram.

## Run your first test

Start with stable Rust, Git, and the native compiler and linker for your platform. The [platform prerequisites](README.md#build-from-source) cover compiler setup and the additional tools for building the desktop app.

From the root of your checkout, run:

```sh
cargo test --locked -p mercury-library --lib tests::title_comes_from_first_prompt_and_user_rename_is_retained -- --exact
```

On the first run, Cargo may need network access to fetch the locked dependencies before compiling them. Look for `1 passed`. This test uses a temporary data directory and an example transcript, so you can run it before setting up a model account or starting the app. If Cargo reports `0 tests`, check the selector, including the `tests::` prefix. For a missing compiler or linker, check the platform prerequisites above.

To change how chat titles work, open the [title test](crates/library/src/tests.rs) and search for its name from the command. It checks that the title comes from the first prompt and that a manual rename survives later updates. The implementation is in [`Library::touch_session` and `Library::rename_session`](crates/library/src/lib.rs). Add your case to the test, rerun it, then run the session library suite:

```sh
cargo test --locked -p mercury-library
```

Looking for a first change? Issues labeled [good first issue](https://github.com/itsflownium/mercury-hermes-rust-rewrite/labels/good%20first%20issue) are small and self-contained.

## Choose work from the roadmap

Start with the [release roadmap](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/1051). A versioned [milestone](https://github.com/itsflownium/mercury-hermes-rust-rewrite/milestones) lists what a release needs. Milestones named for outcomes such as migration or deployment can span releases. Individual fixes and optional integrations can ship independently once their prerequisites and acceptance checks pass.

Priority describes the impact on users today. Use the affected workflow and a reproduction to explain a proposed change in priority.

| Label | When to use it |
| --- | --- |
| P0 | A blocker for the first cutover or a risk to production isolation, data integrity or safe rollback. |
| P1 | A required client, public API, stock transport or everyday agent workflow is missing or regressed. |
| P2 | An additional integration, supported extension or secondary workflow has a concrete use case. |
| P3 | Nonblocking polish, convenience or routine catalog work. |

Trackers and verification checklists can have no priority label. For example, the [upgrade rehearsal](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/1077) is required for its release. A defect it exposes gets its own priority.

Before starting, check [issues](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues) and [pull requests](https://github.com/itsflownium/mercury-hermes-rust-rewrite/pulls) for the same behavior. Read the issue's dependencies, claims and linked work. Coordinate with the current owner if work overlaps. Pick one outstanding acceptance check and describe what you plan to cover.

Use `Fixes #123` only when merging the PR completes the entire issue. Use `Refs #123` for a tracker or partial fix and list the remaining checks. Link the tests and describe any checks you could not run.

For a [support claim](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/1054), distinguish source inspection, fixture tests, installed packages and live use. Record the version, platform, client or role, outcome and recovery result. Include the artifact digest for a package and redact private data. A staged update and an [upgrade in real use](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/1078) need separate evidence.

## Find the code for your change

Use the [maintainer map](docs/maintainer-map.md) to go from a change to the owning code and its tests. [How a chat runs](docs/architecture.md) follows a prompt through the desktop, gateway, engine, and storage.

For changes to ownership, persistence, or process boundaries, check the [architecture decisions](docs/decisions/INDEX.md) and record any decision that supersedes the existing one.

## Design for the checks

Before adding a branch or import, find the function that owns the decision and the crate that owns the data. Contributors and coding agents can [check a change locally](#run-the-standards-checks-locally) before requesting CI. If a rule itself needs to change, explain the new boundary and add a [regression test](scripts/test_standards.py).

### Keep functions easy to test

Pitlord measures cyclomatic complexity (CC) in the Rust sources under `crates/`, including tests. A function starts at 1. Decisions such as `if`, match arms and short-circuit conditions add paths through it. Check the reported score when close to a limit.

| CC | What to expect |
| --- | --- |
| 1–15 | Aim for this range. |
| 16–25 | The scan reports an advisory. A score of 25 passes. |
| 26 and above | A named function fails unless its file and name already have a [ceiling](tools/pitlord/complexity-ratchet.json) at least as high as its score. |

Take a handler that scores 38 with a ceiling of 38. Adding a branch that raises it to 39 fails. Extracting validation into a focused helper and lowering the handler to 31 passes once you commit the ceiling of 31. At 25 or below, the tightening pass removes the exception. **Never add or raise a ceiling to pass CI.**

A move or rename changes the key, so simplify an over-limit function before moving it. Remove stale entries for deleted functions. Pitlord retains entries it cannot observe. Same-name functions in one file share the highest score. Closures are advisory because their identifiers change when lines move.

When a function grows, separate parsing, authorization, execution and rendering where they have distinct responsibilities. Test the decisions at each boundary. The [size check](scripts/check-rust-size.sh) fails when a Rust file first exceeds 2,000 lines, including on creation. Further growth of an already oversized file produces a warning.

### Keep dependencies pointing toward their owners

- **Crates.** Engine, library, native speech and support must stay independent of integrations, even through a helper crate. Register concrete providers and adapters in the assemblies. Keep gateway core independent of stock adapters and keep stock adapters independent of one another. The [Cargo check](scripts/check_crate_boundaries.py) follows production and build dependencies across features and targets. Only `mercury-python-host` may declare the Python FFI dependencies.
- **Modules.** Keep transport and RPC dispatch out of session, authorization and worker logic. Keep UI out of desktop state and configuration. Pass captured data to a renderer, as [session export](crates/gateway/src/session_export.rs) does. If you split a module, check [source ownership](tools/pitlord/semantic.json) and [layer paths](tools/pitlord/layers.json) for both the file and its submodules.
- **Cycles.** If A imports B and B imports C, importing A from C closes a cycle. Pass the needed value into C or move a shared contract below both callers. Removing an import that shrinks a knot passes. Adding a new cyclic file dependency fails, even inside an existing knot or when you remove a different one. Once a repair merges, putting that edge back fails.

The full-tree policy checks ownership, forbidden dependencies and cycles between declared areas. The PR comparison rejects each new forbidden import or resolved call. Fixing one violation does not buy an allowance for another. See [dependency direction](docs/architecture.md#dependency-direction).

The [scan](tools/pitlord/README.md#architecture-scan-ratchet) compares your changes with the PR base. New findings in the five checks below fail. For existing findings, increases in hop count, direct dependents or outgoing dependencies also fail. Use the reported paths to choose the fix.

| Finding | What to look for |
| --- | --- |
| `dependency-knots` | Follow the return path from the target to the source. Break the cycle by moving a shared type down or passing data in. |
| `boundary-bypass` | Use the existing public entry point that peer modules use. |
| `dependency-depth` | Remove a forwarding layer that adds no behavior. |
| `hub-bottleneck` | Split unrelated responsibilities out of a file that already coordinates many callers. |
| `dependency-pressure` | Narrow a file's outgoing dependencies. Let the owner assemble the inputs. |

## Before opening a PR

Review the [public interface inventory and proposed compatibility policy](docs/public-compatibility.md) when changing a command, protocol, extension contract, setting or exported format. Record the affected clients and migration evidence; the proposed freeze requires maintainer acceptance.

Run the tests for the area you changed, including any behavior you moved. If your change affects the app or spans crates, follow [Build from source](README.md#build-from-source) for the runtime setup and run `cargo test --locked --workspace`. The [Build workflow](.github/workflows/build.yml) runs the suite on Linux and Windows and selects macOS for platform-sensitive PRs.

Run the workspace tests in the same shell where you set up the pinned Python runtime. On Apple Silicon Macs and x86_64 Linux, export both settings printed by `scripts/python-runtime.sh`. On Windows, follow the PowerShell instructions in [Build from source](docs/configuration-reference.md#build-from-source). Without these settings, PyO3 may select a different Python installation, and linking can fail.

The linked WhatsApp tests require Bun. CI uses Bun 1.4.5. Put Bun on `PATH` or set `MERCURY_BUN` to its executable.

Describe the behavior that changed, how you verified it, and which platform you used. When a change affects setup, an interface, or a contributor workflow, update the page someone would use to learn it.

### Run the standards checks locally

Run this from the repository root in Bash with Python 3.12, `curl`, `tar` and `jq`. If your Python command is `python`, run `export PYO3_PYTHON=python` first. For a fork, replace `origin` with the remote that hosts the PR target. Update your branch against that target and stage new or renamed files so the naming check sees them.

```bash
(
  set -euo pipefail
  git fetch origin main
  py=${PYO3_PYTHON:-python3}
  bundle="$PWD/.warlock/tools"
  bash scripts/fetch-warlock.sh "$bundle"
  export PATH="$bundle/bin:$PATH" LEXICON_ADAPTERS="$bundle/adapters"
  work=$(mktemp -d)
  echo "Temporary check files in $work"
  mkdir "$work/base"
  git archive origin/main | tar -x -C "$work/base"

  bash scripts/check-rust-only.sh "$(git merge-base origin/main HEAD)" HEAD "$(git branch --show-current)"
  bash scripts/check-rust-size.sh origin/main HEAD
  "$py" -B scripts/check_crate_boundaries.py
  "$py" -B scripts/test_standards.py
  "$py" -B scripts/check_semantic_architecture.py --naming-only
  "$py" -B scripts/check_semantic_architecture.py --adapters "$LEXICON_ADAPTERS" \
    --base-repo "$work/base" --tighten
  git diff HEAD -- tools/pitlord/complexity-ratchet.json

  "$py" -B scripts/check_docs.py
  "$py" -B .standards/docs_policy/check.py --repo . --changed-from origin/main
  scribe check --repo . --json | tee "$work/archivist.json" | \
    jq -e '.ok and all(.diagnostics[]; .code != "DOC_ORPHAN")'
)
```

**Review the diff before pushing.** `--tighten` writes lower or removed CC ceilings. Commit those changes with the refactor. CI repeats the pass and fails on an uncommitted difference. Without `--base-repo` the layer and scan comparisons are skipped. The wrapper seeds dependency checks from the base alone. Never seed them from the candidate.

The Rust-only, file size and documentation impact checks compare commits through `HEAD`. Run them again after committing. Fix broken links and section anchors, and give every orphan page an incoming link. Archivist reports orphans as warnings, but CI fails them. Check the temporary `archivist.json` for details. You can remove the temporary directory after reviewing the results. Keep the verified bundle under `.warlock/tools` because Lexicon stores its adapter path.

## Read your PR's checks

[PR triage](.github/workflows/pr-triage.yml) summarizes the current commit and suggests areas to review. Opening a PR or pushing changes starts triage only. After reviewing the latest commit, a maintainer applies the `run-ci` label once to run Build, Standards and Security. Every new push needs a fresh review and label. See [how to start PR checks](docs/development.md#what-ci-runs).

The CI review bot updates a separate comment when a check fails or gets cancelled. For each failed job it quotes the failing tests, compiler or Clippy errors, and untested code, with a link to the log. Start there before opening the logs yourself.

For a Rust source failure, start with the rule ID, path and measured value in the **Rust source boundaries** log. The `architecture-advisories` artifact also includes nonblocking findings, such as change impact and symbol bypasses. An advisory alone does not require a waiver.

Other checks worth running before review include the following.

- **Changed code is tested.** [cargo-mutants](https://mutants.rs) makes small breaking edits to selected Rust lines and runs the tests after each. For a survivor such as `replace && with ||`, add a test that distinguishes the two conditions. Check the selected mutation count. A zero count says nothing about test coverage, especially for sources reached through a different manifest path. Run the affected tests directly as well.

  ```sh
  git diff origin/main -- '*.rs' > pr.diff
  cargo mutants --workspace --in-diff pr.diff --profile mutants
  ```

- **Rust-only.** A new file in another language (Python, JavaScript and so on) or a new package manifest fails [the check](scripts/check-rust-only.sh). A genuinely needed one, such as a fixture or platform script, goes in [`.github/rust-only-allow`](.github/rust-only-allow) with the reason.
- **Mercury naming.** The [naming check](tools/pitlord/README.md#mercury-naming) covers tracked paths and non-Markdown text. Use Mercury names for new code. When moving a required compatibility literal, update its exact path and count in the exception registry.
- **Documentation impact.** Some files must change together with the page that documents them. The failure names the source and the pages that qualify. Update the relevant guide in the same PR and follow the [documentation procedure](docs/documentation-procedure.md#verify-the-change).
- **Commit identity.** Set `user.name` and `user.email` before committing. A GitHub noreply address works. The check rejects machine-generated local addresses.

[SECURITY.md](SECURITY.md#checks-on-pull-requests) lists the security checks.
