# Build, test, and ship Mercury

[Mercury documentation](INDEX.md)

## Purpose

Run the smallest useful check for a local change and find the checks a pull request or release will run.

## Overview

The [contributor guide](../CONTRIBUTING.md) starts with a local library test. Use the [maintainer map](maintainer-map.md) to find other focused tests and [Build from source](../README.md#build-from-source) for the platform dependencies and the bundled Python runtime.

## Publish a group of tested ports

The [port publisher](../.github/workflows/mercury-port-publish.yml) runs on demand on protected `main`. It is disabled until a maintainer sets the repository variable `MERCURY_PORT_BROKER_ID` to the numeric **bot user ID** of the approved GitHub App. Removing that variable blocks new jobs. Keep the App restricted to this repository with Actions write access. Keep its key outside the porting and build environments.

The broker dispatches one group per request. Use the reviewed parent commit for `base`, the tested index's `git write-tree` for `tree`, a short plain-text `subject`, comma-separated full commit IDs for `upstream` and optional comma-separated target issue numbers for `issues`. Send the full staged diff as single-line base64 in `patch`, with its original SHA-256 in `digest`. Only send public, secret-scanned material. Keep oversized changes private for review. Never truncate the patch.

A group may contain up to 100 related upstream commits, 80 files and 40 KiB of patch data. Include new files in the index. The [Rust validator](../scripts/port-publisher.rs) accepts regular Rust source under crates, supporting Markdown under docs, desktop translations and complexity metadata. It rejects build scripts, removals, mode changes, binary patches and workflow edits. It never checks out or runs the proposed tree.

The workflow has a five-minute timeout. Its own job token creates one immutable branch at `port/auto-<digest>` and one unmerged PR per group. The broker can exit after dispatch and proceed to the next group. Reconcile pending submissions against the PR author, branch and head before retrying. A closed PR stays closed. A dispatch receipt alone does not establish publication.

In **Settings → Actions → General → Workflow permissions**, enable **Allow GitHub Actions to create and approve pull requests**. The job only creates PRs. Keep the default token read-only. On retry the publisher compares the complete PR body, including sorted upstream and issue references and the patch digest. A mismatch stops publication and leaves the existing PR untouched.

Run the validator tests with `rustc --edition=2021 --test scripts/port-publisher.rs -o /tmp/port-tests && /tmp/port-tests`.

## What CI runs

The [CI review reporter](../scripts/ci-review-jobs.rs) links cancelled jobs and identifies those that never received a runner. A cancellation alone does not establish why the run stopped. A failed Ubuntu package step with exit status 124 appears as a setup timeout. When a build job fails or is cancelled, the macOS and overall summary checks keep their own logs in collapsed sections. Their required status is unchanged. Run `bash scripts/test-ci-review-comment.sh` with Rust and jq to check the report offline.

The [PR activity workflow](../.github/workflows/pr-activity.yml) signals PR opens, reopens, draft changes, pushes and CI requests. It has no token permissions and checks out no code. [PR triage](../.github/workflows/pr-triage.yml) runs on the default branch and verifies the source repository, branch and commit through the API before updating one comment with the change size and review prompts. Only the [trusted script](../scripts/pr_triage.py) can write the comment or clear the request label.

To refresh a missing summary, run `gh workflow run pr-triage.yml --ref main -f pr=NUMBER`. This works even when a merge conflict or pending fork approval prevents the activity workflow from running. Refreshing triage does not start CI.

After reviewing the current diff, apply the **run-ci** label in GitHub or run `gh pr edit NUMBER --add-label run-ci`. This requests Build, Standards and Security together on the PR merge revision, including for forks. A fork may also need GitHub's **Approve and run workflows** action. Triage removes the label so it can be applied again. A new push always needs another review and request. If the label is still present, remove and reapply it. Resolve merge conflicts before requesting CI.

Only the label added in that event starts the checks. GitHub may show skipped jobs for other labels. They cannot replace required checks or cancel a reviewed run. Verify the checks for the latest commit before merging. The Actions tab's **Run workflow** runs an individual workflow against a branch or tag and omits PR-only checks. Use the label for PR verification.

Each push to `main` cancels older queued or running Build workflows for that branch. Tagged releases and manual runs keep separate groups. A new `run-ci` request supersedes only the previous Build for the same PR.

- [Build](../.github/workflows/build.yml) runs locked workspace tests on Linux, Windows and macOS, with a Linux Clippy job. Clippy runs first and the slower jobs wait for it, so a change that does not compile fails in minutes. It builds packages and runs install or startup smoke checks: on Linux for a pull request, on every platform for main and tags. A pull request's Linux package is a dev-profile build that reuses the crates its tests just compiled; main and tags package release builds. The Windows job records the resolved default desktop dependency footprint.

  On Linux, Build checks the generated user unit with `systemd-analyze verify`. When it packages the macOS app outside a pull request, it checks the LaunchAgent with `plutil -lint`. In both cases, Build runs the [supervised restart tests](../crates/gateway/tests/supervised.rs) against the packaged executable. The tests replace the gateway process and check saved chat history on fresh and upgraded profiles. They do not install a service or test the OS manager itself.

  To reproduce the Linux package check after installation, run `MERCURY_SERVICE_TEST_BINARY=/usr/bin/mercury cargo test --locked -p mercury-gateway --test supervised`. For macOS, set `MERCURY_SERVICE_TEST_BINARY` to the absolute path of `Mercury.app/Contents/MacOS/mercury`. For a live service check, follow [Run a supervised profile](../crates/gateway/README.md#run-a-supervised-profile).

  The [Rust size check](../scripts/check-rust-size.sh) compares the pull request's merge commit with its first parent. It rejects a new Rust file over 2,000 lines or a change that crosses the limit after merging with `main`. Main push checks use the previous branch tip.

  [The macOS check](../scripts/needs-macos.sh) automatically skips the Mac build for PRs limited to known documentation and repository metadata. Rust, build inputs, file moves across that boundary and an unreadable diff require the native build unless a maintainer [waives macOS for that revision](#waive-macos-for-one-pull-request-revision). Run `scripts/needs-macos.sh origin/main HEAD` to see the path decision. The required `build (macos-15)` check reports whether `macOS build` passed, the paths needed no build or a maintainer approved a waiver. `Build passed` still requires that check. Main pushes, tags and manual runs always build on macOS.

  A pull request's runs reuse its own compiled dependencies, or main's from [Warm cache](../.github/workflows/warm-cache.yml), and cancel when CI is requested again on that PR. Main and tag builds never restore a cache and are never cancelled; Warm cache only saves one and publishes nothing. Tests run with `--no-fail-fast`, so one run reports every failing test. The `Build passed` job requires every applicable Build job and a successful mutation plan for pull requests. Include new Build jobs in its `needs` list.

  On a pull request, `Changed code is tested` runs [cargo-mutants](https://mutants.rs/) on the Rust lines the pull request changes. Lint lists the mutants for the same merge diff and requests one job per 16 mutants, up to eight jobs per platform. Windows-only modules named `*.windows.rs` run on Windows. All other Rust files keep their existing Linux coverage. Each mutant goes to one job. An empty list needs no mutation runner. The lint summary records both counts. It builds with the `mutants` profile, which keeps incremental compilation on so each mutant rebuilds only what changed. When a CLIProxyAPI launcher entry point changes, its feature is enabled so the mutation tests run the corresponding binary. The job installs Bun 1.4.5 for the linked WhatsApp tests. It breaks each changed function in small ways, such as returning a default value or flipping a comparison, and fails if the tests still pass with the code broken. When it fails, the job summary lists each surviving change: add a test that fails on it, or remove the code if nothing needs it. Include the bundled Python host when running this check locally so the engine tests can find it in the isolated build directory. Warlock-owning packages enable the optional feature in their test builds. Build and mutation jobs verify and unpack Warlock v0.5.5 so both transports run the approval fixtures. Put the same Bun version on PATH or set the MERCURY_BUN environment variable.

  Ubuntu Build and Warm cache jobs use the runner's apt sources first. If updating indexes or downloading packages fails or exceeds its time limit, they retry through the official Ubuntu archive with normal signature verification before starting package installation.

  Linux Build and mutation runners also provision the pinned Whisper assets with `scripts/fetch-native-voice-test-model.sh`. The download is checksum-verified before any inference tests start. The tests use checked-in [synthetic neural speech](../crates/native-speech/tests/fixtures/README.md); neither a microphone nor a text-to-speech installation is needed. To run the same speech checks locally on Linux, fetch the assets into an absolute path of your choice, then run `MERCURY_TEST_WHISPER_MODEL=/path/to/model RAYON_NUM_THREADS=2 cargo test --locked --profile mutants -p mercury-native-speech --lib`. For a local mutation run, export the same model variable first.

  ```sh
  git diff "$(git merge-base origin/main HEAD)" -- '*.rs' > pr.diff
  cargo mutants --workspace --in-diff pr.diff --profile mutants --cargo-arg=--locked --cargo-arg=--package=mercury-python-host
  ```

  Desktop tests that need a fresh process-wide profile start with `if !crate::interaction_tests::in_isolated_profile() { return; }` instead of being `#[ignore]`d (sync tests can wrap their body in `isolated_ui_test`). The call reruns that one test in a child process with a new empty profile, so CI runs it with the rest of the suite. Keep `#[ignore]` only for a test that needs a real account or network service, and say which in its reason.

  The [Discord heartbeat recovery fixture](../crates/plugins/discord/src/fixtures.rs) requests a heartbeat after disabling acknowledgements. Each connection uses the regular fixture interval. Run `cargo test --locked -p mercury-discord-plugin --lib discord_missing_heartbeat_ack_resumes_then_invalid_session_reports_gap` to reproduce the scenario.

  Before packaging, the `Fetch Herdr Zig dependencies` step checks the [bundled translate-c source](../vendor/herdr-translate-c/README.md) against the hash in the pinned Ghostty manifest. A new pin without a bundle uses a 30-second Codeberg Git prefetch. On Windows, the step also downloads Wuffs' lazy archives over HTTPS with bounded retries and verifies their Zig package hashes against the pinned manifest. The step makes up to five attempts to fetch the non-lazy Zig dependencies, with a 75-second timeout per attempt. Zig stores verified packages in the Ghostty checkout selected by `Cargo.lock` for the packaging build to reuse.

  Packaging requires Bun 1.4 or newer. The workflow installs Bun 1.4.5, and [the WhatsApp bridge staging script](../scripts/stage-whatsapp-bridge.py) runs `bun install --frozen-lockfile` before each package script bundles the bridge. A local package build needs the same Bun version on `PATH`, or `MERCURY_BUN` set to its executable. Use an empty staging directory; reusing a directory requires matching bridge assets from this revision and no unrelated top-level files. Dependency symlinks must stay within `node_modules`. The staged production tree excludes TypeScript declarations and JavaScript/declaration source maps; it retains runtime modules, protocol data, native libraries, licenses and notices. Every staging run checks required files, round-trips a Baileys protobuf message and converts an image with Sharp under Bun, then prints before/after regular-file counts and installed bytes. To obtain matching source maps for debugging, run `python scripts/stage-whatsapp-bridge.py /path/to/debug-bridge --include-development-artifacts` at the same commit with the same Bun version. This reinstalls the frozen tree; it does not require changing production packages. Run `python scripts/test_stage_whatsapp_bridge.py` to check the file policy. These local probes do not qualify linked-device login, reconnect or real media delivery; perform those checks on each packaged platform before release.

- The Build workflow's `rust-only` job runs [the Rust-only check](../scripts/check-rust-only.sh). It fails a change that adds source in another language, another ecosystem's package manifest, or a crate from a different UI or runtime stack. A non-Rust file that is genuinely needed goes in [the allowlist](../.github/rust-only-allow) with why. Run `scripts/check-rust-only.sh origin/main HEAD` to reproduce it. The same job runs [the Rust size check](../scripts/check-rust-size.sh): a change that takes a Rust file past 2,000 lines, or adds one over it, fails. A file that was already over the limit gets a warning when it grows; split it into a module folder when you next work in it. Run `scripts/check-rust-size.sh origin/main HEAD` to reproduce it.
- A version tag publishes a release when `Build passed` succeeds. That check requires the platform builds, Clippy, Rust-only, and Bot Screen. It allows the expected skip of pull request mutation jobs on `main` and tags.
- The [prerelease workflow](../.github/workflows/daily-prerelease.yml) targets 9:15 a.m. and 9:15 p.m. Pacific. When GitHub starts a run, it publishes installers from the latest successful push build on `main` if its run number is newer than the last build tag. The `v<version>-main.<run>` tag uses the source build's commit and run number. Only builds of main check for these scheduled updates.
- [Upstream sync](../.github/workflows/upstream-sync.yml) runs manually and opens one draft PR at a time with up to 1,200 upstream mainline commits. In GitHub Actions, choose **Upstream sync**, **Run workflow**, the `main` branch and a batch size. You can also run `gh workflow run upstream-sync.yml --repo itsflownium/mercury-hermes-rust-rewrite -f batch=1200`. If the brief is too long for the PR description, the description links to the full file written by [the brief script](../scripts/upstream-brief.sh). The Rust-only check requires a Rust change or a line in the brief that starts with `Port: none needed` and gives a reason. The separate Hermes Cloud publisher, broker and porting schedule continue independently of this manual audit workflow.
- Run `cargo test --locked -p mercury-engine --lib bot_desktop` with temporary profiles to check screen control without a display server. The tests delay both Hand back and Hand back (force) until a new takeover. The new lease must survive even if the same viewer regained control. The optional computer-use plugin's tool, viewer scoping and retirement are checked by `cargo test --locked -p mercury-computer-use-plugin --lib`; the core lease epoch and paused-handshake fixtures by `cargo test --locked -p mercury-engine --lib bot_desktop`, and the core plugin-tool admission by `cargo test --locked -p mercury-engine --test turn plugin_tool`.
- The Build workflow's `bot-screen` job installs TigerVNC and the Xfce core on Linux and runs the bot Screen tests against a real screen: it starts one, takes its thumbnail, hides it while a viewer holds control, and stops it. Run `cargo test --locked -p mercury-engine bot_desktop -- --include-ignored` on a Linux host with those packages to reproduce it.
- [Security](../.github/workflows/security.yml) checks dependency sources and licenses, credentials and workflows. CodeQL scans GitHub Actions, JavaScript and TypeScript, Python and Rust. Keep its `init` and `analyze` steps pinned to the same release SHA (currently `v4.39.7`). See the [security policy](../SECURITY.md) for reporting.
- [CI review](../.github/workflows/ci-review.yml) keeps one comment on a pull request when a Build, Standards or Security job or workflow fails or is cancelled. For each failed job it lists what [the failure reader](../scripts/ci-failures.sh) finds in the log: failed tests and where they panicked, compiler and Clippy errors with their file and line, missed or timed-out mutants, Rust-only findings, and audit or secret findings. The comment updates as jobs finish and says so once everything passes. It runs from `main`, so a change to it takes effect after merging. Run `DRY_RUN=1 scripts/ci-review-comment.sh <owner/repo> <head-sha> <pr>` to print the comment. When a commit has pull requests in multiple repositories, the job reports only on an open pull request targeting the repository running the workflow and checks its current head.
- [Main red tracker](../.github/workflows/main-red.yml) keeps one issue labelled `main-red` open while main's Build fails, listing the failed jobs the same way, and closes it when main's Build passes again. When all affected build jobs were cancelled before runner assignment, the issue recommends retrying them. Summary checks retain their logs and expand automatically when no underlying build job failed. Run `DRY_RUN=1 scripts/main-red-tracker.sh <owner/repo> <run-id>` to preview it.
- [Standards](../.github/workflows/standards.yml) checks documentation policy and PR impact, local links, heading anchors and orphan pages with Archivist, Cargo dependency direction, the [macOS notarization preflight](../scripts/test-notary-preflight.sh), Mercury naming, Rust dependencies and cyclomatic complexity. Both jobs use the same [checksum-verified Warlock release](../scripts/fetch-warlock.sh) as the MCP tests. See [documentation checks](documentation-procedure.md#verify-the-change) and [Pitlord operations](../tools/pitlord/README.md) for local commands.

The Rust source boundaries job checks the whole tree, then compares [module dependencies](../tools/pitlord/README.md#layer-regressions) and [architecture findings](../tools/pitlord/README.md#architecture-scan-ratchet) against the PR base. Follow each new forbidden import or call to its source. For a newly cyclic dependency, look for the return path that closes the cycle. New named Rust functions must score at most 25. For a reduction in an existing high score, record [the lower ceiling](../tools/pitlord/README.md#cyclomatic-complexity) with `--tighten` and commit the resulting diff. Use the [local checks](../CONTRIBUTING.md#run-the-standards-checks-locally) before requesting CI. Download `architecture-advisories` for the scan evidence.

Update this page when a workflow change alters what CI runs, when it runs, or how a contributor diagnoses a failure. The PR change-impact check maps workflow files to this development guide. A new analysis tool revision must be available from its upstream repository before hosted CI can check it out.

Configure branch protection on `main` to require `Build passed`, both Standards jobs (`Documentation and crate direction`, `Rust source boundaries`) and the Security checks. Enable the setting that requires branches to be up to date before merging. Wait for these checks to pass on the current pull request before merging. A test that fails without a code change is a bug: fix its cause rather than rerunning it.

The Build workflow passes the repository variable `MERCURY_GOOGLE_DESKTOP_CLIENT_ID` when compiling packages. Set it to the registered Mercury Desktop OAuth client ID for a build that offers Google gateway sign-in. For a local package, set the same environment variable before compiling. See [Teams gateway setup](../crates/gateway/README.md#teams-member-profiles).

## Waive macOS for one pull request revision

When hosted Macs are unavailable, a reviewer with the **maintain** or **admin** repository role can waive the native build for one PR commit. The other checks still run. The `skip-macos` label alone neither starts CI nor grants a waiver.

1. Review the diff and run the relevant tests on a Mac at the exact commit shown by `gh pr view NUMBER --json headRefOid --jq .headRefOid`.
2. Add `skip-macos` to the PR. Post a new PR conversation comment using the three lines below. Replace the SHA, reason, command and positive test count with the actual results. Leave the comment unedited.
3. From the same account that posted the comment, apply `run-ci` last.

```text
/skip-macos <full 40-character PR head SHA>

Reason: <why the hosted Mac build is unavailable>

Local macOS tests passed: cargo test --locked -p mercury-cli (192 passed)
```

A new commit needs a fresh approval. If verification fails at the start, CI schedules the native build. The required check verifies the current commit, label, role and approval again before reporting **macOS waived** and linking the comment. If verification fails then, the check fails. To request a native build, remove `skip-macos` and request CI again.

Run `bash scripts/test-macos-waiver.sh` to test the policy offline with jq.

## Check a cold gateway launch on macOS

Owner discovery has a ten-second deadline in the gateway launch tests. On macOS, the first launch of a large, freshly linked executable can spend that budget before the gateway publishes an endpoint. Launching the same executable again can hide the delay.

The [workspace test profile](../Cargo.toml) strips symbols from `mercury-gateway` on all platforms. Development and release settings stay unchanged. For a symbolic backtrace, add `--config 'profile.test.package.mercury-gateway.strip="none"'` to `cargo test`. That override restores the larger executable.

After the [local setup](../CONTRIBUTING.md), clean the gateway package and run the launch tests before invoking the binary manually. This keeps dependency builds cached.

```sh
cargo clean --profile test -p mercury-gateway
cargo build --locked -p mercury-python-host
cargo test --locked --workspace --features mercury-cliproxyapi-launcher/gateway \
  --no-fail-fast --test cli_admin --test provider --test session_loop --test skill_curator
```

## Verify the packaged OpenAI adapter

The three Desktop package scripts compile the optional inbound adapter and run [the loopback check](../scripts/smoke-openai-server.py) against the staged launcher. Run it again after extracting a package with `python3 scripts/smoke-openai-server.py /path/to/mercury`. Use the executable inside the app bundle on macOS or `Mercury.exe` on Windows. Add `--expect-version` with the expected gateway version to detect a mismatch.

The check uses a temporary profile and a local provider. It requires working health checks with the adapter disabled and a successful authenticated response with it enabled. It restarts both ways and retrieves the same response without repeating the provider call. See [the integration guide](../crates/plugins/openai/README.md) for availability and setup.

## Refresh the gateway inventory

The [Rust inventory test](../crates/gateway/src/gateway_inventory.rs) compares the [method table](../FEATURE_PARITY.md#gateway-contract-inventory) and [counts](../API_PARITY_REPORT.md#advertised-methods) with the compiled registrations used by `rpc.discover`. The default gateway enables Reliquary. The inventory excludes runtime adapter registrations and caller-specific filters. A matching name still needs a client test for its request, response and effects.

The workspace test suite runs this check. To check just the inventory, run the following command from the repository root.

```sh
cargo test --locked -p mercury-gateway-core --features reliquary --lib gateway_inventory
```

After changing a registration, refresh both report sections and review the diff.

```sh
MERCURY_UPDATE_GATEWAY_REPORTS=1 cargo test --locked -p mercury-gateway-core --features reliquary --lib gateway_inventory::reports_are_current
git diff -- API_PARITY_REPORT.md FEATURE_PARITY.md
```

The offline check verifies separate digests of the four sorted name lists in [both pins](../crates/gateway/src/gateway_inventory/pinned.rs). For an upstream comparison, set `MERCURY_OPENRPC_100` to the absolute path of the [1.0.0 contract](https://github.com/NousResearch/hermes-agent/blob/2e0157dd930767521e3f9ed1a7f61a7b59a0576d/apps/shared/src/gateway-contract.openrpc.json) and `MERCURY_OPENRPC` to the [1.1.2 contract](https://github.com/NousResearch/hermes-agent/blob/d8778557d325ba4ad5c7da02ec9717c7e7b72e66/apps/shared/src/gateway-contract.openrpc.json). Run the same inventory test. Review the differences for each list separately. Only the regular and canonical client methods count towards static matches.

At release time, rerun the check for the tagged source and record the package digest, OS, architecture, role, client revision, enabled adapters, provider, observed discovery and recovery outcome in the [client checks](../API_PARITY_REPORT.md#versioned-gateway-support-matrix). Keep source-only comparisons separate from package and live runs. Link [performance results](https://github.com/itsflownium/mercury-hermes-rust-rewrite/issues/1033) for the same build when available.

## Cut a named release

Update the workspace version in `Cargo.toml`, the workspace packages in `Cargo.lock` and `CFBundleShortVersionString` in `packaging/macos/Info.plist`. Verify the lockfile with `cargo metadata --locked --format-version 1`. Keep the Linux upgrade fixture on the previous version.

Put the release title on the first line of `releases/v<version>.md` as `# <name>` and the release notes below it. A tag without a notes file gets GitHub's generated notes. The [Build workflow](../.github/workflows/build.yml) uses the full Rust diff against the merge commit's first parent. A version-only PR with no Rust changes produces an empty mutation matrix. The platform builds and other required checks still run.

After the version PR merges, tag its merge commit `v<version>` and push the tag to build and publish the packages. Stable installs check GitHub’s latest stable release. Builds of main also check scheduled builds and rank `v<version>-main.<run>` after `v<version>`. Tag right after the version bump merges.

## Measure release executable size

The shipped desktop executable is `mercury-cliproxyapi-desktop` from `mercury-cliproxyapi-launcher` built with `--features embedded-herdr` and the workspace release profile. The release profile strips symbols and optimizes for size (`opt-level = "z"`). The `mercury-native-speech` crate keeps speed optimization (`opt-level = 3`). Panic unwinding and existing error behavior stay unchanged. Compare builds with the same commit, lockfile, target and features, each in a clean `CARGO_TARGET_DIR`.

```sh
export CARGO_TARGET_DIR="$(mktemp -d)"
cargo build --locked --release -p mercury-cliproxyapi-launcher \
  --features embedded-herdr --bin mercury-cliproxyapi-desktop --timings
```

On Windows x64 at `d989ea7d`, rustc 1.100.1, with Zig 0.16.0 and Visual Studio 2022's CMake generator, clean builds measured:

| Release profile | Stripped bytes | `.text` | `.rdata` | Clean build | Final launcher compile and link |
| --- | ---: | ---: | ---: | ---: | ---: |
| baseline (`strip = true`) | 197,624,320 | 131,472,384 | 59,914,240 | 405 s | 6.85 s |
| `lto = "thin"` | 200,764,416 | 134,454,272 | 60,103,168 | 780 s | 505.66 s |
| `opt-level = "s"` | 154,199,552 | 89,926,656 | 58,041,856 | 383 s | 11.33 s |
| `opt-level = "z"` | 146,806,784 | 83,177,472 | 57,057,792 | 284 s | 6.81 s |

A clean rebuild with the uniform `z` profile measured 262 s and produced the same 146,806,784 bytes. Build times vary with machine load; thin LTO's final link and code generation step alone took over eight minutes and produced a larger executable, so it is not used. Full LTO and reduced codegen units were not tried after that cost. On the same machine, startup and first-response medians stayed within a few milliseconds; median interactive completion over 60 turns was 24.25 ms for the old profile, 25.96 ms for `s` and 26.00 ms for `z`. The local fixture measures gateway overhead with an immediate mock provider, not CPU-bound desktop or speech work; record the same machine, commit, lockfile digest, target, toolchain and feature list with each comparison.

The table predates the speech exception. On Windows x64 with rustc 1.100.0 and rustfft 6.4.1, an isolated run of the speech front end on 30 seconds of 16 kHz audio took a median 7.63 ms at level 3, 12.33 ms at `z`, and 7.22 ms with only the calling crate restored to level 3 (60 interleaved samples each). This measures log-mel preprocessing before tensor construction. Rebuild the launcher to measure the final packaged size.

A linker map from the same link attributes baseline bytes to archives. The largest archives at `d989ea7d` were `mercury_desktop` (39.7 MB), `mercury_gateway_core` (33.0 MB), `mercury_engine` (24.5 MB), `reliquary_owner_session` (13.4 MB), `herdr_core` (7.6 MB), `reliquary_runtime_gateway` (4.5 MB), `mercury_discord_plugin` (4.0 MB) and `songbird` (2.8 MB). Unwind data (`.pdata`, 5.7 MB) has no linker-map symbols and stays unattributed. Linker-map ranges approximate symbol ownership and folded aliases are attributed once.

`Cargo.lock` contains tungstenite 0.26.2 (through vendored songbird 0.6.1), 0.29.0 (through axum 0.8.9) and 0.30.0. Their linked map attribution was about 165 KB total (0.08% of the executable), so deduplicating them is not material. Both pinning crates are already at their latest release; removing the extra versions would require patching axum and vendored songbird.

## Compare matched launcher variants

Run [the launcher comparison](../scripts/measure-launcher-variants.py) from the repository root. It resolves the locked production and build dependency graphs for one target without compiling any variant. Add `--offline` when those dependencies are already cached.

```sh
python scripts/test_measure_launcher_variants.py
python scripts/measure-launcher-variants.py --target aarch64-apple-darwin --output work/launcher-comparison.json
```

The `packaged` reference reads the same selection from the Linux, macOS and Windows package scripts. It recognizes `embedded-herdr` alone or with the opt-in OpenAI adapter. It rejects other combinations or a disagreement between platforms. All three matched variants use the same gateway and gateway-core features. Desktop disables the gateway defaults while the headless launcher enables them, so the matched Desktop variants explicitly enable `mercury-gateway/default`. The report lists remaining dependency and feature differences, including Desktop-only onboarding and portal billing. The graphs alone cannot establish a size saving or equivalent runtime behavior.

At revision `27ab3ca9cb0a0d28a03c71d3eb87a9468c9c8554`, Rust 1.100.1 on `aarch64-apple-darwin` resolved 750 distinct package/version pairs for the packaged reference, 752 for matched terminal Desktop, 728 for matched Desktop and 566 for matched headless. Aligning gateway capabilities adds the optimization and PDF plugins and enables the kanban GitHub checks. Removing the terminal removes 24 pairs; removing Desktop removes another 162, including its onboarding and billing integrations. These are graph counts, not executable bytes or runtime savings. Both GPU and software rendering remain in the supported Desktop selection.

The JSON contains exact build commands and `build_receipts` recording the revision, lockfile digest, Rust compiler, target, profile, features and profile/flag environment overrides. Build each variant sequentially using those commands, retaining its executable before another command replaces the same output name. Keep the release profile, target and toolchain unchanged. Use the existing platform staging layout, Python runtime, bridge and notices when preparing payloads; include shared components and additional downloads in the totals. This measurement does not introduce a headless installer or change the CLI distribution.

For actual bytes, supply a JSON object with one entry for each variant. Each entry contains `build` copied from that variant's receipt, `executable` naming its stripped binary, `installed_tree` naming its complete staged payload, and `downloads` listing all distribution files. Paths may be relative to the repository root. Run the comparison again with `--artifacts work/launcher-artifacts.json`. It rejects missing variants, empty download lists, changed tracked sources and receipts that differ from the current comparison. It records executable/download bytes and SHA-256 digests, installed regular-file bytes and counts, and symlink counts. Receipts are operator declarations rather than authenticated binary provenance; verify the build logs when reviewing a result. Regular-file totals count logical file lengths, not filesystem allocation or symlink targets.

Measure loaded libraries, idle memory, first response, cold/warm startup and client behavior separately using the existing Desktop journey and gateway checks. Keep renderer, hardware, profile, provider and workload fixed, and record the remaining UI integration differences before drawing a packaging recommendation. No renderer, accessibility, terminal capability or release default changes are made by this comparison.

## Measure Desktop startup and a streaming cancellation

Run this opt-in check in a graphical session. It opens one temporary Desktop window with a fresh local profile, disables plugin updates, makes one request to a loopback fixture, interrupts the still-open reply, closes the window and stops that profile’s gateway. It needs no account or model key.

```sh
cargo test --locked -p mercury-desktop --features ui-test --test desktop_journey
cargo test --locked -p mercury-desktop --features ui-test --test desktop_journey -- --ignored --nocapture --test-threads=1
```

The first command checks the comparison logic without starting Desktop. The second prints one JSON object with the operating system, architecture, debug assertion setting, source revision when available and SHA-256 of the executable it ran. The revision comes from the tested executable. Run Cargo from inside the checkout so its [Cargo configuration](../.cargo/config.toml) distinguishes linked worktrees sharing one target directory. Desktop tracks the selected checkout’s HEAD and branch. When building from outside the tree with `--manifest-path`, pass the verified commit as `MERCURY_DESKTOP_SOURCE_REVISION`. The default executable is the Cargo test build. For a packaged target, build a test copy of the launcher with the usual package features plus `ui-test`. Set `MERCURY_TEST_DESKTOP_EXE` to the absolute path of the executable inside that copy. A normal release does not contain the probe. Record the commit, executable digest, build mode, renderer, display scale and hardware with each report.

| Field | Measurement |
| --- | --- |
| `startup_us` | Time from launching the process to its first ready window with an attached local chat. Readiness is sampled every 10 ms. |
| `idle_rss_bytes` | Resident memory of the Desktop process two seconds into a four-second idle period. Windows reports the working set. Child processes are excluded. |
| `first_delta_us` | Time from sending the fixed prompt to the first assistant text in Desktop state. This excludes a physical display refresh. |
| `stop_us` | Time from requesting Stop to observing an interrupted turn with streaming stopped. |

Collect repeated samples on the same idle machine and compare the same build mode. Set `MERCURY_JOURNEY_LIMITS` to a JSON file containing `os`, `arch` and an upper bound for each of the four fields above. Choose the bounds from measured runs for that target. Set the optional `debug_assertions` boolean to require the same setting in the executable. Older limits without it still work. Missing required fields, unknown fields, a platform or mode mismatch and regressions beyond a bound fail the check. Current probes report their own OS and architecture. Results marked `"platform_source":"runner"` come from older probes that omit both fields. Use those only with a runner built for the same target. Without the file the check still requires exactly one model request, a real streamed delta and an interrupted turn.

### Windows x64 Desktop reference

Use the [Windows x64 limits](../crates/desktop/tests/desktop_journey/windows-x86_64.json) for comparison runs on similar hardware. These bounds describe one machine and workload. Keep measurements from other platforms and renderers separate.

The reference uses an unsigned, portable Windows test package from [`92555ad0f`](https://github.com/itsflownium/mercury-hermes-rust-rewrite/commit/92555ad0f53ab08ac5f6bcfe70fec0014aff4a01). It includes the release launcher with `embedded-herdr,ui-test`, Herdr 0.1.22 and CPython 3.13.18. The executable SHA-256 is `9c173630f10b56581acc124b43fbc76349c522b750a33e6c190addf3f0f86bd8`. The ZIP SHA-256 is `f50373a4727f42796660ce6c4dfa7f36d90e96edea3c5ab338da660c6605e0b5`.

Windows 11 Home build 26300 ran on a Core i9-11900H with 32 GiB RAM, 150% display scaling and the tiny-skia renderer. The harness reported a 1280 × 820 client area at 144 dpi. Each run used a fresh profile on an isolated inactive desktop, with no reader attached. Each launch followed one second at or below 25% total CPU. After one warmup, the reference uses ten consecutive samples. The harness waits for the main window and chat, samples only the Desktop process two seconds later, then sends after four seconds idle. A loopback model streams one marker and holds the response open until the client stops it.

For each metric, multiply the largest baseline sample by 1.25 and round up to the next 50 ms or 4 MiB. The limits file uses integer microseconds and bytes.

| Metric | Median | Maximum | Limit |
| --- | ---: | ---: | ---: |
| Startup | 2,579.17 ms | 2,785.93 ms | 3,500 ms |
| Idle working set | 73.48 MiB | 73.84 MiB | 96 MiB |
| First streamed text | 600.79 ms | 683.92 ms | 900 ms |
| Stop | 346.81 ms | 484.3 ms | 650 ms |

To check one run, start a new PowerShell session at the repository root and point it at an unpacked test build. A new reference needs its own warmup and series. When a run exceeds a limit, compare on the same machine with the original build under similar load and retain both results.

```powershell
$env:ICED_BACKEND = "tiny-skia"
$env:MERCURY_TEST_DESKTOP_EXE = "C:\path\to\Mercury\Mercury.exe"
$env:MERCURY_JOURNEY_LIMITS = (Resolve-Path "crates/desktop/tests/desktop_journey/windows-x86_64.json").Path
cargo test --locked -p mercury-desktop --features ui-test --test desktop_journey -- --ignored --nocapture --test-threads=1
```

## Measure interactive chat latency

`benchmarks/chat_latency.py` drives one persistent `mercury-gateway gateway chat --interactive` connection against a loopback OpenAI-compatible fixture that answers `OK` immediately. It needs no account: the script starts the built gateway on a throwaway profile, records provider arrival in its own process and reads the CLI's JSON Lines. Build the gateway binary first, then measure a short and a long conversation and summarize both:

```sh
cargo build --locked -p mercury-gateway --bin mercury-gateway
python benchmarks/chat_latency.py --gateway target/debug/mercury-gateway.exe --label short --turns 100 --out benchmarks/results/chat-latency-short.jsonl
python benchmarks/chat_latency.py --gateway target/debug/mercury-gateway.exe --label long --turns 100 --history-turns 40 --history-chars 2000 --out benchmarks/results/chat-latency-long.jsonl
python benchmarks/chat_latency.py --summarize benchmarks/results/chat-latency-short.jsonl benchmarks/results/chat-latency-long.jsonl
```

Each turn records milliseconds from input submission to acceptance, provider arrival, first text and completion, plus provider time from arrival to first text. Every sample stays in the JSONL file and the summary lists turns over one second as outliers. `--cancellations N` adds cancel checks: the fixture streams one partial delta and keeps the response open, `:cancel` stops the admission, the check times the terminal interruption and requires the next turn to complete.

Set `MERCURY_STAGE_TIMINGS=1` for the gateway to print one aggregate `MERCURY_STAGE_TIMINGS` JSON line to stderr when it drains; the harness sets it for its gateway. The line carries a count, total and maximum in microseconds for `admission.hooks`, `admission`, `admission.lock`, `catalog.wait`, `database.wait`, `persistence`, `history.prepare` and `delivery`. Only stage names and durations are kept: prompts, credentials and paths never enter the summary. Disabled, a sample reads no clock and takes no lock.

## Measure macOS executable contributors

Use [the Mach-O report](../scripts/measure-link-map.py) on a thin arm64 or x86_64 executable. Without a map it reports the SHA-256 digest, file size and file-backed sections. Keep the map private because it contains paths and symbol names. The report excludes these and checks that architecture, section addresses and sizes agree. Only use the map created by the same link. Layout checks cannot prove provenance.

Use a clean output directory for each build. Record the revision, lockfile digest, target, `rustc -Vv`, Xcode version and feature list from [the package script](../scripts/package-macos.sh). Run from the same checkout and packaging environment, keeping the same features for all three runs.

```sh
python3 scripts/test_measure_link_map.py
export CARGO_TARGET_DIR="$(mktemp -d)"
features=embedded-herdr
time cargo rustc --locked --release -p mercury-cliproxyapi-launcher \
  --features "$features" --bin mercury-cliproxyapi-desktop -- \
  -C "link-arg=-Wl,-map,$CARGO_TARGET_DIR/desktop.map"
python3 scripts/measure-link-map.py "$CARGO_TARGET_DIR/release/mercury-cliproxyapi-desktop" \
  --map "$CARGO_TARGET_DIR/desktop.map" > "$CARGO_TARGET_DIR/contributors.json"
```

Start with the repository release settings, then repeat in separate shells with only `CARGO_PROFILE_RELEASE_LTO=thin` or only `CARGO_PROFILE_RELEASE_OPT_LEVEL=s`. Leave stripping and panic behavior unchanged. Compare the stripped executables and staged packages. Record clean build and final link times separately, then repeat startup, first response, throughput and tail latency measurements on the same profile before adopting a change.

The ranked rows charge each live range to the object that emitted it. The archive suffix distinguishes builds of the same crate. Zero-fill, zero-length aliases and dead symbols contribute nothing. Bytes without a named range and bytes outside sections are reported separately. Inlining, generic instantiations and LTO can move code between owners. A row alone cannot establish how many bytes removing a dependency would save.

## Refresh the desktop guide captures

For Chinese captures, start with a separate empty `MERCURY_DATA_DIR` for each script. Put `{"language":"zh-Hans"}` or `{"language":"zh-Hant"}` in its `appearance-preferences.json`, set `MERCURY_SHOTS` to an empty output directory and `HERMES_HOME` to a disposable upstream home. Run `cargo test --locked -p mercury-desktop --lib -- screens::capture_screens --exact --ignored`. Compare the welcome screen, model setup, command picker and compact settings layout in both sets.

Keep the [Chinese catalog](../crates/desktop/assets/zh.json) sorted by exact English key. Each row contains English, Simplified Chinese and Traditional Chinese in that order. Use `tr` for application labels and `tr_format!` for formatted text. Keep data and command IDs separate from their display labels. Run `cargo test --locked -p mercury-desktop --lib i18n::` to check lookup, ordering, both translations and preference recovery.

Run `python3 scripts/check-zh-catalog.py` to check literal lookups and format arguments against both scripts. For PR #470 only, lint runs this check and compares Rust tokens outside translation wrappers before selecting mutations. Changes to conditions, arguments and other behavior remain eligible. Native speech cases run on their target OS. Linux runs the shared cases with CJK fonts and eSpeak installed. This PR can use up to 24 jobs per platform. Other PRs retain the default mutation workflow.

Run the desktop with a disposable profile and a test provider. Follow [the first-chat guide](first-chat.md) and capture the welcome screen, a chat reply, a pending tool approval, and **Settings → Keyboard Shortcuts**. Use a scratch workspace for the approval example. Replace the matching PNGs in [the documentation assets](../assets/docs) after checking that the captures show no credentials or personal data.

## Publish and verify a package

Windows staging keeps the Python and Visual C++ runtime DLLs beside `mercury-python-host.exe`. [The DLL inventory check](../scripts/deduplicate-windows-python.py) removes nested copies of `python3.dll`, `python313.dll`, `vcruntime140.dll` and `vcruntime140_1.dll` only when their bytes match the root copies; a mismatch or missing root copy stops packaging. It prints the removed files and installed bytes. The packaging probe then uses a PATH limited to Windows System32 to check the bundled prefix, native standard-library modules, subprocesses, spawned multiprocessing workers and offline installation of a local test wheel. Run `python scripts/test_deduplicate_windows_python.py` for the inventory fixtures. The installer already replaces the old `python` directory on upgrade. Before release, separately qualify the ZIP and installer on a clean Windows host and upgrade an older duplicated layout; record signed download sizes and installed bytes with the results.

Check the Windows installer with `/LANG=zhHans` and `/LANG=zhHant` in a clean test environment. Verify shortcut and launch choices and the uninstall dialog. Untranslated installer diagnostics use the English defaults. On macOS, verify the localized microphone and speech permission prompts under both system languages. On Linux, check the launcher description. These follow operating system settings independently of the in-app picker.

The [build instructions](../README.md#build-from-source) list the package scripts and version-tag behavior. Run the focused test and the applicable startup smoke before relying on a binary distribution. The workflow records package and smoke artifacts for each runner. Use a clean temporary profile when reproducing first-launch issues.

The [native terminal installer](../crates/terminal/README.md#install-from-a-stable-release) ships separately from Desktop. The Build workflow packages a Linux debug archive for PR checks. Main and tag builds package release binaries on x86-64 Linux, Apple silicon macOS and x64 Windows. Each platform produces a Rust installer, a compressed CLI archive with license notices, and a SHA-256 file for each download. Check the terminal version, offline provider list and notices before upload. Both publication workflows verify the checksums before attaching the files. The installer and `mercury update` on prebuilt installations follow the latest stable release.

Run `cargo build --locked -p mercury-python-host` with the pinned interpreter configured, then `cargo test --locked -p mercury-cli`. The terminal tests drive a pseudo-terminal with isolated profiles and a local model fixture. The plugin test requires the host. It checks discovery, completion, invocation and toggling with no model endpoint. Set `MERCURY_PYTHON_HOST` to the built executable if the test runner uses a separate target directory.

For a release smoke test, use a disposable account. Run the installer twice and confirm the second run reports that the terminal is up to date. Test `mercury-cli setup` with arrow keys, a provider name and a multi-digit selection. Cancel before saving to verify the previous profile remains unchanged. Confirm that an unrelated `mercury` command still works and that a modified `mercury-cli` executable blocks replacement.

Compare the [package names](../README.md#downloads) with the release assets and verify checksums before installation. During the upgrade window, test both the Mercury filenames and the legacy aliases expected by older updaters. Launch `Mercury.exe` on Windows, `Mercury.app/Contents/MacOS/mercury` on macOS and `mercury` on Linux. The bundle and Linux desktop ID are `io.github.itsflownium.mercury`. Test the `mercury://` sign-in callback and verify that the `mercury-desktop` Debian package upgrades `hermes-rust`. Check the [profile migration and rollback procedure](local-runtime.md#upgrade-an-existing-installation) separately with a disposable copy of an older profile.

A signed macOS package with `NOTARY_KEY` set first runs [the notarization preflight](../scripts/notary-preflight.sh), before compiling. It fails at once on a malformed `.p8` or on Apple rejecting the key (HTTP 401 or 403), naming the setting to check. A timeout, network error or other server error only warns, and notarization proceeds as before. Unsigned builds skip it.

## Related docs

- [Current limits](limits.md)
- [Implementation coverage and behavioral contracts](verification.md)

## Notes

Use `cargo test --locked --workspace --features mercury-cliproxyapi-launcher/gateway --no-fail-fast` from the repo root after the setup in the README. The CLIProxyAPI launcher feature runs the gateway startup and local environment precedence tests. Live third-party service checks are described with the relevant adapter.
