# Mercury in the terminal

Use `mercury-cli chat` for line-oriented conversations and scripts, or `mercury-cli tui` for a full-screen conversation. Both connect to the native Mercury gateway for the selected profile. The gateway owns the model connection, tools, approvals and session history. You can close the client and resume a conversation later.

## Build and start

Follow the [build prerequisites](../../docs/configuration-reference.md#build-from-source) for your platform, then run these commands from the repository root.

```sh
cargo build --locked -p mercury-cli
cargo run --locked -p mercury-cli -- --help
cargo run --locked -p mercury-cli -- tui
```

The examples below assume the built executable is on your path. The desktop executable keeps its existing name.

## Pick a profile

`mercury-cli status` checks whether an owner is already running. Chat and session commands can start a local owner when needed. Select an existing named profile with `--profile NAME` or a separate registry with `--data-dir PATH`. Use the same options when you resume a chat. A profile on another computer has its own store and provider settings.

```sh
mercury-cli status --json
mercury-cli --profile research sessions
mercury-cli --profile research tui
```

For a new owner, set `MERCURY_BASE_URL` to the provider's API base URL and `MERCURY_MODEL` to a model available there. Supply `MERCURY_API_KEY` through your environment if required. Keep credentials out of prompts, arguments and logs. A running owner retains its provider configuration. See the [provider guide](../../docs/configuration-reference.md#cliproxyapi).

## Choose a provider

Run `mercury-cli providers` offline to list supported names, endpoints and key variables. Each named service uses only its own key variable. For example, set `ANTHROPIC_API_KEY` through your shell's secret manager and replace `MODEL_ID` with a model available on your account. Claude API requests have separate billing from Claude Pro or Max.

```sh
mercury-cli --provider anthropic --model MODEL_ID chat "Hello"
mercury-cli --provider anthropic --model MODEL_ID tui
mercury-cli --provider configured --model MODEL_ID tui
```

An explicit choice configures the shared gateway for that profile and can restart an idle gateway. Use a separate profile to isolate other clients. The model applies to new conversations. Resume with `--session` alone to keep the session's existing settings. The `configured` option uses Mercury's profile and environment settings, including local compatible endpoints. Omit both flags to connect normally without requesting a provider change.

## Send and resume

```sh
mercury-cli chat "Summarize the open questions in this project."
printf 'Sort these items\npear\napple\n' | mercury-cli chat
mercury-cli sessions --json
mercury-cli --session "$SESSION" chat "Explain the first one."
mercury-cli --session "$SESSION" follow
mercury-cli --session "$SESSION" tui
```

Set `SESSION` to the identifier from the session list or the `Session` line on standard error. A one-shot chat writes the reply to standard output and sends diagnostics to standard error. Check the exit code before using streamed output. Use `follow` to inspect a turn after disconnecting without submitting the prompt again.

Run `mercury-cli chat` in an interactive terminal for line-by-line input. Use `/new` to switch to a new conversation, `/cancel` to interrupt the current turn and `/quit` to leave.

## Full-screen controls

| Key | Action |
| --- | --- |
| Enter | Send a message |
| Alt+Enter or Ctrl+J | Insert a new line |
| Page Up / Page Down | Read earlier or later messages |
| Ctrl+End | Follow new output |
| Esc or Ctrl+C during a reply | Request cancellation |
| Ctrl+N | Start a new conversation |
| F1 or `/help` | Open keyboard help |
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
