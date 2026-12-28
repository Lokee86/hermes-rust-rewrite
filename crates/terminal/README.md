# Mercury in the terminal

Use `mercury-cli chat` for line-oriented conversations and scripts, or `mercury-cli tui` for a full-screen conversation. Both connect to the native Mercury gateway for the selected profile. The gateway owns the model connection, tools, approvals and session history. You can close the client and resume a conversation later.

## Install from a stable release

The first stable release containing the terminal will include a small Rust installer and a compressed CLI and TUI package. Until then, use the preview instructions below. The installer fetches the latest stable package over HTTPS, checks its SHA-256 checksum, runs the binary with `--version`, and installs it under `~/.local/bin`. It needs curl, tar and your platform's SHA-256 utility. No Rust toolchain or administrator privileges are required. Checksums verify the download against the same release. They are not independent signatures.

### Apple silicon and x86-64 Linux

Run this in a terminal on Apple silicon macOS or x86-64 Linux with glibc. Linux packages are built on Ubuntu 24.04. These commands download the matching installer to a temporary folder and check it before running it.

```sh
(
  set -eu
  dir=$(mktemp -d)
  trap 'rm -f "$dir/$name" "$dir/$name.sha256" && rmdir "$dir"' EXIT
  cd "$dir"
  base=https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/latest/download
  name="mercury-install-$(uname -s)-$(uname -m)"
  curl -fL "$base/$name" -o "$name"
  curl -fsSL "$base/$name.sha256" -o "$name.sha256"
  if command -v sha256sum >/dev/null; then sha256sum -c "$name.sha256"; else shasum -a 256 -c "$name.sha256"; fi
  chmod +x "$name"
  "./$name"
)
```

### Windows x64

In PowerShell, run the following commands.

```powershell
$base = "https://github.com/itsflownium/mercury-hermes-rust-rewrite/releases/latest/download"
$name = "mercury-install-Windows-x86_64.exe"
$file = Join-Path $env:TEMP ("mercury-" + [guid]::NewGuid() + ".exe")
Invoke-WebRequest "$base/$name" -OutFile $file -ErrorAction Stop
$expected = (Invoke-RestMethod "$base/$name.sha256" -ErrorAction Stop) -split '\s+'
if ((Get-FileHash $file -Algorithm SHA256).Hash -ne $expected[0]) { throw "Invalid installer checksum" }
try { & $file } finally { Remove-Item -LiteralPath $file }
```

Add `~/.local/bin` (Windows `$HOME\.local\bin`) to PATH if needed. The installer opens setup in an interactive terminal. It leaves your shell configuration alone. Use `mercury-cli update` to follow stable releases. The updater refuses to replace a modified or unmanaged executable. To uninstall, remove the installed `mercury-cli` executable, the `mercury` link if it points to that file, and the adjacent `.mercury-terminal` directory containing the receipt and license notices. This preserves your profiles.

## Build and start

Follow the [platform build prerequisites](../../docs/configuration-reference.md#build-from-source) and put Cargo's bin directory on your PATH. This preview builds both modes from source once. The first build downloads dependencies and can take several minutes. The Rust installer shows the current step and elapsed time, keeps compiler diagnostics on failure, and opens setup in an interactive terminal.

```sh
git clone --depth 1 --single-branch --branch feat/mercury-terminal https://github.com/itsflownium/mercury-hermes-rust-rewrite.git mercury-terminal
cd mercury-terminal
rustc --edition 2024 crates/terminal/install.rs -o target-mercury-install && ./target-mercury-install
```

Use Up and Down to move, type a name or number to filter, and press Enter to confirm. Esc cancels a menu. Choose Chat or Full screen, choose the current gateway or a named provider, then confirm. Setup saves the mode and optional provider and model in the profile's `terminal-preferences.json`. Setup sends no chat prompts. When you enter a key, preferences contain only a reference to the saved endpoint and the selected model alongside the interface mode. On supported systems it creates a `mercury` link beside the installed binary if that name is free. If Desktop already uses it or symlinks are unavailable, use `mercury-cli` for every command.

```sh
mercury                # open your preferred mode
mercury chat           # line mode
mercury --tui          # full screen
mercury -c             # continue the latest stored conversation
mercury --tui -r ID    # resume by session ID
mercury providers      # list provider settings offline
mercury setup          # change preferences
mercury update         # update both modes on the current channel
```

Source installs use Cargo for updates. The preview tracks `feat/mercury-terminal`. Use `mercury update --main` only after the terminal ships on main. Source installs from this preview and pinned preview revisions default to the preview channel. Use `mercury update --preview` to select it explicitly.

Chat and full screen use the same native gateway and Reliquary integration as Desktop. Use the same profile and data directory on the same machine to share memory. A saved provider choice applies to new chats only. Sending a prompt may incur provider charges.

## Terminal commands

Use `mercury --help` for shell commands and `mercury commands` for the current gateway's slash commands and aliases. The catalog can change with profile permissions and plugins. The Rust port covers a subset of [the upstream terminal](https://github.com/NousResearch/hermes-agent/tree/d59eeca537cb6fa3390cc43ca44ecb84c211f355). See [the upstream license](../../LICENSE-UPSTREAM-AGENT).

```sh
mercury doctor
mercury model
mercury config show
mercury profile list
mercury sessions list --json
mercury insights --days 7
mercury usage --json
mercury curator status
mercury connectors list
mercury completion bash
mercury completion zsh
mercury completion fish
mercury debug
mercury worktree list
mercury worktree prune --dry-run
mercury skills list
mercury tools list
mercury plugins list
mercury mcp list
mercury memory list
mercury cron list
mercury gateway --help
```

Profile commands can start the local gateway. Memory and configuration output can contain private profile data. Avoid sharing terminal logs without reviewing them.

In Chat, Ctrl+P on an empty line opens command suggestions. Type to filter them. Tab cycles through matches and Esc dismisses the command draft. In either interactive mode, type `/` and use Tab for completion. Up and Down recall earlier prompts. Try `/commands`, `/history`, `/model` or `/title NAME`. Full screen also offers a command picker and F1 keyboard help. The gateway checks permissions for native and plugin commands. Unknown commands produce an error. Piped input, prompt files and one-shot queries remain literal text.

Use `/timestamps on`, `/statusbar top`, `/verbose`, `/skin list` or `/palette` to adjust the current view. `/copy` sends a reply to the terminal clipboard using OSC 52 if supported. `/image PATH` stages a local file for the next message. Use `/image clear` to discard staged images. A side question with `/btw QUESTION` can incur provider charges.

Use `/update` while idle to leave chat and run the updater. Use `/resume` to list sessions, `/resume TITLE` to switch, `/branch` to fork, `/undo` to remove the last turn or `/save html FILENAME` to export a redacted copy. Export refuses to overwrite an existing file. Worktree pruning currently supports dry runs only.

Use `-z PROMPT` for a single reply without a session line. In a terminal, `chat -q PROMPT` starts an interactive chat with that prompt. Add `--oneshot` to exit after the first answer or `-Q` to exit and suppress the session line. Both respect Mercury's approval policy. Use `-p NAME` for an existing profile and `-m MODEL` to override the model using the configured provider. Explicit named providers require a model.

## Edit and recover a session

Use `/rewind` to list prompts. `/rewind N` removes turn N and later turns from the active session and returns the selected prompt to the editor. `/undo N` removes the last N turns. `/retry` replaces the last text turn with a new submission that can incur provider charges. Branch first to preserve the original conversation. These commands do not restore files.

Use `/rollback` to list available workspace checkpoints, `/rollback N` to preview a diff and `/rollback restore HASH --confirm TOKEN` to restore a reviewed checkpoint. The gateway checks the confirmation against the current files. The shell equivalent is `mercury --session ID checkpoints` with `list`, `diff N` or `restore HASH --confirmation TOKEN`.

## Pick a profile

`mercury-cli status` checks whether an owner is already running. Chat and session commands can start a local owner when needed. Select an existing named profile with `--profile NAME` or a separate registry with `--data-dir PATH`. Use the same options when you resume a chat. A profile on another computer has its own store and provider settings.

```sh
mercury-cli status --json
mercury-cli --profile research sessions
mercury-cli --profile research tui
```

For a new owner, set `MERCURY_BASE_URL` to the provider's API base URL and `MERCURY_MODEL` to a model available there. Supply `MERCURY_API_KEY` through your environment if required. Keep credentials out of prompts, arguments and logs. A running owner retains its provider configuration. See the [provider guide](../../docs/configuration-reference.md#cliproxyapi).

## Choose a provider

Run `mercury-cli providers` offline to list provider names, endpoints and key variables. Run `mercury setup` to choose one for both chat and full screen. Enter keeps the current gateway on a first run. A detected key never selects a paid provider.

- **API keys** — Select a service to use its environment variable or enter a key at the hidden prompt. Mercury saves typed keys only after confirmation in the profile's Desktop provider store. Setup warns when that store uses owner-only files without encryption. Choose the saved endpoint to reuse it. A key supplied through the environment must remain available on subsequent launches.
- **Device sign-in** — Select Nous Portal or an account marked Device sign-in. Mercury offers to reuse an existing login. Otherwise it prints a verification link and code and tries to open a local browser. Over SSH, open the link on your own device and enter the code there. Approval saves the login immediately in the selected profile, even if you later cancel setup.
- **Local servers** — Start Ollama, LM Studio, llama.cpp or vLLM before setup. These presets use local defaults without cloud keys. CLIProxyAPI uses its default local port with `CLIPROXYAPI_API_KEY`.
- **Custom endpoint** — Enter the compatible server's API base URL and an optional key. If `MERCURY_BASE_URL` is set, setup uses it and the optional `MERCURY_API_KEY` instead. Keep the current gateway to preserve its routing and billing settings.

Setup requests the chosen provider's chat model list. Search by typing, move with the arrow keys and press Enter to select. If the catalog is unavailable, retry, enter a model ID manually or return to the providers. A manual model ID can still fail at chat time. Esc cancels a menu.

Each named API service uses its own key variable. For example, set `ANTHROPIC_API_KEY` through your shell's secret manager and replace `MODEL_ID` with a model available on your account. Claude API requests have separate billing from Claude Pro or Max.

```sh
mercury-cli --provider anthropic --model MODEL_ID chat "Hello"
mercury-cli --provider anthropic --model MODEL_ID tui
mercury-cli --provider configured --model MODEL_ID tui
```

An explicit choice configures the shared gateway for that profile and can restart an idle gateway. Use a separate profile to isolate other clients. The model applies to new conversations. Resume with `--session` alone to keep the session's existing settings. The `configured` option uses Mercury's profile and environment settings, including local compatible endpoints. Omit both flags to connect normally without requesting a provider change.

## Send and resume

```sh
mercury-cli chat -q "Summarize the open questions in this project."
printf 'Sort these items\npear\napple\n' | mercury-cli chat
mercury-cli chat --query-file prompt.txt
mercury-cli chat --query-file - < prompt.txt
mercury-cli sessions --json
mercury-cli --session "$SESSION" chat "Explain the first one."
mercury-cli --session "$SESSION" follow
mercury-cli --session "$SESSION" tui
```

Explicit queries ignore unrelated piped input. Use `--query-file -` to read stdin explicitly.

Set `SESSION` to the identifier from the session list or the `Session` line on standard error. A one-shot chat writes the reply to standard output and sends diagnostics to standard error. Check the exit code before using streamed output. Use `follow` to inspect a turn after disconnecting without submitting the prompt again.

Run `mercury-cli chat` in an interactive terminal for line-by-line input. Type `/help` for commands or `/status` for the session. Use `/new` to switch to a new conversation, `/cancel` to interrupt the current turn and `/quit` to leave.

## Full-screen controls

| Key | Action |
| --- | --- |
| Enter | Send a message |
| Alt+Enter or Ctrl+J | Insert a new line |
| Page Up / Page Down | Read earlier or later messages |
| Ctrl+End | Follow new output |
| Esc or Ctrl+C during a reply | Request cancellation |
| Ctrl+N | Start a new conversation |
| F1 or `/help` | Open keyboard help. Use the arrow keys to scroll on small screens. |
| F4 / F5 | Expand or collapse tools / skills on the welcome screen. You can also click either heading. |
| F2 | Reopen or hide pending requests |
| F3 | Move to the next request |
| Ctrl+S | Send a clarification answer |
| Ctrl+Q | Leave the terminal interface |

## Review requests

In the TUI, a pending tool request opens with **Deny** selected. Review the details, use the arrow keys to choose an offered action and press Enter to confirm. Esc hides the request without deciding. F2 reopens it and F3 switches between pending requests. For a clarification, type an answer and press Ctrl+S.

Ordinary terminal chats can request tool approvals. The gateway reserves its separate clarification tool for authorized API runs and interactive channels. You can resume an eligible session to answer a question. Starting a chat from the terminal does not enable that tool.


A tool requiring approval pauses the turn. Inspect the tool, arguments, session, prompt ID and execution generation before choosing a response. Use the values from the current pending request.

```sh
mercury-cli --session "$SESSION" pending --json
mercury-cli --session "$SESSION" respond --prompt-id "$PROMPT" --generation "$GENERATION" --choice deny
```

Choose `once` only for a reviewed action you intend to permit. For a clarification, use `--answer "your answer"` in place of `--choice`. If a response is stale, inspect pending requests again. Run `follow` to read the outcome.

## Test

`cargo test --locked -p mercury-cli` exercises the editor, rendering and command handling. Process tests use a disposable store, a loopback model and a pseudo-terminal. They do not require a paid model or live messaging account.
