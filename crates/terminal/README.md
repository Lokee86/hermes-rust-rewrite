# Mercury in the terminal

Use `mercury-cli chat` for interactive conversations and scripts. It connects to the native Mercury gateway for the selected profile. The gateway owns the model connection, tools, approvals and session history. You can close the client and resume a conversation later.

## Install from a stable release

The first stable release containing the terminal will include a small Rust installer and a compressed CLI package. Until then, use the preview instructions below. The installer fetches the latest stable package over HTTPS, checks its SHA-256 checksum, runs the binary with `--version`, and installs it under `~/.local/bin`. It needs curl, tar and your platform's SHA-256 utility. No Rust toolchain or administrator privileges are required. Checksums verify the download against the same release. They are not independent signatures.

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

To try a checked-out branch before installation, run `cargo run --locked -p mercury-cli -- chat` from the repository root. See [profile plugins](#profile-plugins) for the optional plugin host.

Follow the [platform build prerequisites](../../docs/configuration-reference.md#build-from-source) and put Cargo's bin directory on your PATH. This preview builds the CLI from source once. The first build downloads dependencies and can take several minutes. The Rust installer shows the current step and elapsed time, keeps compiler diagnostics on failure, and opens setup in an interactive terminal.

```sh
git clone --depth 1 --single-branch --branch main https://github.com/itsflownium/mercury-hermes-rust-rewrite.git mercury-terminal
cd mercury-terminal
rustc --edition 2024 crates/terminal/install.rs -o target-mercury-install && ./target-mercury-install
```

Use Up and Down to move, type a name or number to filter, and press Enter to confirm. Esc cancels a menu. Choose the current gateway or a named provider, then confirm. Setup saves the optional provider and model in the profile's `terminal-preferences.json`. Setup sends no chat prompts. When you enter a key, preferences contain only a reference to the saved endpoint and the selected model. On supported systems it creates a `mercury` link beside the installed binary if that name is free. If Desktop already uses it or symlinks are unavailable, use `mercury-cli` for every command.

```sh
mercury                # open chat
mercury chat           # interactive chat when attached to a terminal
mercury -c             # continue the latest stored conversation
mercury -r ID          # resume by session ID
mercury providers      # list provider settings offline
mercury setup          # change preferences
mercury update         # update the CLI on the current channel
```

Source installs use Cargo and track `main`. Run `mercury update` to update. If you installed the original preview, run `mercury update --main` once to leave the retired preview branch. Prebuilt installs follow stable releases.

Chat uses the same native gateway and Reliquary integration as Desktop. Use the same profile and data directory on the same machine to share memory. A saved provider choice applies to new chats only. Sending a prompt may incur provider charges.

## Interactive chat

On a TTY, `mercury-cli` and `mercury-cli chat` open a full-screen terminal. The Rust layout and keyboard controls draw on the [upstream TUI](https://github.com/NousResearch/hermes-agent/tree/044dc9a0e6f339748ac06c1f18a9d5beb0b0d2f5/ui-tui) under the [upstream license](../../LICENSE-UPSTREAM-AGENT). The terminal runs without a webview or Desktop window. Quit to return to your shell. For the inline editor, set `MERCURY_TUI_INLINE=1`. Mercury also selects the inline editor for `TERM=dumb`.

| Key | Action |
| --- | --- |
| `/`, F1 or Ctrl+P on an empty line | Open the command picker. Type to filter by name or description. |
| Up, Down, Tab | Select and insert a command. Add arguments and press Enter to run it. Outside the picker, Up and Down recall earlier prompts. |
| Esc | Close suggestions or shortcuts. With an empty draft, interrupt a running turn. |
| F2, F3, F4 | Return to the welcome card and expand or collapse tools, skills or configured MCP servers. |
| Page Up, Page Down or mouse wheel | Scroll the transcript. Ctrl+Home and Ctrl+End jump to the beginning and the latest output. |
| Alt+Enter | Insert a line break where the terminal supports it. Multiline paste stays in the editor until you submit. |
| `?` on an empty line | Show shortcuts. |
| Ctrl+Q | Leave chat. |

## Profile plugins

Use the same profile and data directory as Desktop. The gateway checks provenance, permissions and command conflicts. It runs plugin commands locally through the same plugin host and supplies tools and hooks to the agent. The TUI displays terminal output. Desktop web panels remain in Desktop.

Run `/plugins` to inspect installed plugins, errors and available commands. Use `/plugins disable NAME` or `/plugins enable NAME` to change an installed plugin for **all clients of this profile**. The picker refreshes after a change. Run `/reload plugins` to pick up commands changed by another client. Install and review new plugins in Desktop.

For Python plugins, the gateway needs a compatible `mercury-python-host`. The standalone gateway checks `MERCURY_PYTHON_HOST`, the executable directory and the standard Desktop installation. For a source checkout, follow the [developer setup](../../docs/development.md) and build `cargo build --locked -p mercury-python-host` beside the CLI. If you set an explicit host path, set it before starting the profile gateway.

## Terminal commands

Use `mercury --help` for shell commands and `mercury commands` for the current gateway's slash commands and aliases. The catalog can change with profile permissions and plugins. The live catalog describes the commands supported by this gateway.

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

Try `/commands`, `/history`, `/model` or `/title NAME`. The gateway checks permissions for native and plugin commands. Unknown commands produce an error. Piped input, prompt files and one-shot queries remain literal text.

Use `/timestamps on`, `/statusbar top`, `/verbose`, `/skin list` or `/palette` to adjust the current view. `/copy` sends a reply to the terminal clipboard using OSC 52 if supported. `/image PATH` stages a local file for the next message. Use `/image clear` to discard staged images. A side question with `/btw QUESTION` can incur provider charges.

Use `/update` while idle to leave chat and run the updater. Use `/sessions` or `/resume` to list sessions, `/resume TITLE` to switch, `/branch` to fork, `/undo` to remove the last turn or `/save html FILENAME` to export a redacted copy. Export refuses to overwrite an existing file. Worktree pruning currently supports dry runs only.

Use `-z PROMPT` for a single reply without a session line. In a terminal, `chat -q PROMPT` starts an interactive chat with that prompt. Add `--oneshot` to exit after the first answer or `-Q` to exit and suppress the session line. Both respect Mercury's approval policy. Use `-p NAME` for an existing profile and `-m MODEL` to override the model using the configured provider. Explicit named providers require a model.

## Edit and recover a session

Use `/rewind` to list prompts. `/rewind N` removes turn N and later turns from the active session and returns the selected prompt to the editor. `/undo N` removes the last N turns. `/retry` replaces the last text turn with a new submission that can incur provider charges. Branch first to preserve the original conversation. These commands do not restore files.

Use `/rollback` to list available workspace checkpoints, `/rollback N` to preview a diff and `/rollback restore HASH --confirm TOKEN` to restore a reviewed checkpoint. The gateway checks the confirmation against the current files. The shell equivalent is `mercury --session ID checkpoints` with `list`, `diff N` or `restore HASH --confirmation TOKEN`.

## Pick a profile

`mercury-cli status` checks whether an owner is already running. Chat and session commands can start a local owner when needed. Select an existing named profile with `--profile NAME` or a separate registry with `--data-dir PATH`. Use the same options when you resume a chat. A profile on another computer has its own store and provider settings.

```sh
mercury-cli status --json
mercury-cli --profile research sessions
mercury-cli --profile research chat
```

For a new owner, set `MERCURY_BASE_URL` to the provider's API base URL and `MERCURY_MODEL` to a model available there. Supply `MERCURY_API_KEY` through your environment if required. Keep credentials out of prompts, arguments and logs. A running owner retains its provider configuration. See the [provider guide](../../docs/configuration-reference.md#cliproxyapi).

## Choose a provider

Run `mercury-cli providers` offline to list provider names, endpoints and key variables. Run `mercury setup` to choose one for chat. Enter keeps the current gateway on a first run. A detected key never selects a paid provider.

- **API keys** — Select a service to use its environment variable or enter a key at the hidden prompt. Mercury saves typed keys only after confirmation in the profile's Desktop provider store. Setup warns when that store uses owner-only files without encryption. Choose the saved endpoint to reuse it. A key supplied through the environment must remain available on subsequent launches.
- **Device sign-in** — Select Nous Portal or an account marked Device sign-in. Mercury offers to reuse an existing login. Otherwise it prints a verification link and code and tries to open a local browser. Over SSH, open the link on your own device and enter the code there. Approval saves the login immediately in the selected profile, even if you later cancel setup.
- **Local servers** — Start Ollama, LM Studio, llama.cpp or vLLM before setup. These presets use local defaults without cloud keys. CLIProxyAPI uses its default local port with `CLIPROXYAPI_API_KEY`.
- **Custom endpoint** — Enter the compatible server's API base URL and an optional key. If `MERCURY_BASE_URL` is set, setup uses it and the optional `MERCURY_API_KEY` instead. Keep the current gateway to preserve its routing and billing settings.

Setup requests the chosen provider's chat model list. Search by typing, move with the arrow keys and press Enter to select. If the catalog is unavailable, retry, enter a model ID manually or return to the providers. A manual model ID can still fail at chat time. Esc cancels a menu.

Each named API service uses its own key variable. For example, set `ANTHROPIC_API_KEY` through your shell's secret manager and replace `MODEL_ID` with a model available on your account. Claude API requests have separate billing from Claude Pro or Max.

```sh
mercury-cli --provider anthropic --model MODEL_ID chat "Hello"
mercury-cli --provider anthropic --model MODEL_ID chat
mercury-cli --provider configured --model MODEL_ID chat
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
mercury-cli --session "$SESSION" chat
```

Explicit queries ignore unrelated piped input. Use `--query-file -` to read stdin explicitly.

Set `SESSION` to the identifier from the session list or the `Session` line on standard error. A one-shot chat writes the reply to standard output and sends diagnostics to standard error. Check the exit code before using streamed output. Use `follow` to inspect a turn after disconnecting without submitting the prompt again. If you reconnect midway through a reply, the live text continues on the same line as the saved text.

Run `mercury-cli chat` in an interactive terminal to open the full-screen editor. Type `/help` for commands or `/status` for the session. Use `/new` to switch to a new conversation, `/cancel` to interrupt the current turn and `/quit` to leave.

Interactive replies and resumed history keep tabs and newlines. The terminal filters other control characters before displaying the text in either editor.

## Follow a goal

Enter `/goal OBJECTIVE` in chat. Keep the session open to see each turn stream into the conversation. Use `/goal status` to check progress. A completed turn can leave the goal running if there are still criteria to meet. Goals can use multiple model calls. Use `/goal pause` to pause future turns and `/cancel` to interrupt an active turn.

## Review requests

Ordinary terminal chats can request tool approvals. The gateway reserves its separate clarification tool for authorized API runs and interactive channels. You can resume an eligible session to answer a question. Starting a chat from the terminal does not enable that tool.


A tool requiring approval pauses the turn. Inspect the tool, arguments, session, prompt ID and execution generation before choosing a response. Use the values from the current pending request.

```sh
mercury-cli --session "$SESSION" pending --json
mercury-cli --session "$SESSION" respond --prompt-id "$PROMPT" --generation "$GENERATION" --choice deny
```

Choose `once` only for a reviewed action you intend to permit. For a clarification, use `--answer "your answer"` in place of `--choice`. If a response is stale, inspect pending requests again. Run `follow` to read the outcome.

## Test

`cargo test --locked -p mercury-cli` exercises the editor, rendering and command handling. Process tests use a disposable store, a loopback model and a pseudo-terminal. They do not require a paid model or live messaging account.

Run `cargo test --locked -p mercury-cli --bin mercury-cli scrollbar` to check the transcript scrollbar. The renderer tests cover thumb position, exact-fit hiding, and alignment beside wide text and blank rows.
