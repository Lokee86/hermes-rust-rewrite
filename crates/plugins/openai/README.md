# OpenAI-compatible Chat Completions and Responses

Follow the [single-profile startup instructions](../../gateway/README.md#optional-inbound-chat-completions-and-responses). The default gateway build excludes this plugin. A feature-enabled listener without the flag also leaves the routes unmounted.

Use a profile owner bearer token over the same protected transport as the gateway. `GET /v1/models` lists the configured model and `GET /v1/models/{model_id}` retrieves it. Send a JSON object with `messages` to `POST /v1/chat/completions`. The initial model must match the profile. Supply an `Idempotency-Key` when retrying a request and keep the payload unchanged.

Model discovery accepts IDs such as `vendor/model` with literal or URL-encoded slashes. Both model endpoints include `mercury_capabilities`, which describes the adapter’s protocol support independently of the underlying provider. Only text output is supported. A request for JSON mode or a JSON schema returns HTTP 400 before inference.

The response header `X-Hermes-Session-Id` identifies the saved conversation. Return it with a new user message to continue. A continuation uses the saved session model even after the profile switches models. Omitting the model selects the saved one. A conflicting name returns 404 before inference. Consecutive user messages, including a final group, form a single prompt separated by blank lines.

Retries using only the idempotency key restore the original session model before validation. A changed prompt returns 409 without rewriting settings or history. Both continuation paths require gateway-issued ownership metadata. Native sessions labeled `api` and unmarked sessions from earlier development builds cannot be resumed through the adapter.

Send each session and idempotency header at most once. Omit the session header to start a chat. An empty session header returns HTTP 400. The adapter accepts an omitted or null `n` as one completion. It rejects legacy `functions` and `function_call` requests and history before contacting the provider.

A new chat saves the provider group with its named endpoint. Reopening that chat retains the original group after a profile change. Without a saved endpoint binding, the gateway resolves the group from the current profile when opening the session.

System instructions become part of the stored prompt. User images must be supported base64 data URLs. The server uses profile generation settings and ignores client sampling overrides. Both protocols reject client tool definitions, tool results and tool history.

### Enable serving in a packaged application

The Windows, macOS and Linux package scripts select the native adapter when they build the Desktop launcher. The flag is per listener. An ordinary Desktop session or gateway start leaves the routes disabled. Existing packages built without this feature still require a replacement executable. A catalog install or a profile setting cannot add compiled code.

| State | How to check it |
| --- | --- |
| Unavailable | `mercury gateway --openai-server --version` rejects the option. Check the download and release digest. |
| Included | The command prints the gateway version and exits. Compare it with the intended package and digest before opening a profile. |
| Configured | Set the profile's outbound model and provider in the usual way. The server plugin needs no separate interpreter, download or catalog registration. Inference still requires the configured provider. |
| Enabled | Start the listener with the flag and verify the model ID through authenticated `GET /v1/models`. The same request without a token must fail. |
| Disabled | Stop the listener and restart without the flag. The base gateway remains available and the model route returns 404. |

Use the executable in the extracted package. On macOS it is `Mercury.app/Contents/MacOS/mercury`, on Linux `bin/mercury`, and on Windows `Mercury.exe`. Keep the flag immediately after `gateway`. Stop the current profile owner first.

```sh
mercury gateway --openai-server --version
mercury gateway --openai-server --host 127.0.0.1 --port 8765 --data-dir /path/to/profile
```

The application keeps its existing gateway authentication and profile ownership checks. Store the bearer token privately and give it only to trusted clients. [Operator instructions](../../gateway/README.md#optional-inbound-chat-completions-and-responses) cover source builds and client behavior. Standalone gateway builds still require explicit feature selection. ACP and A2A remain separate source options.

Run `python3 scripts/smoke-openai-server.py /path/to/mercury --expect-version 0.5.0` with the intended version. The [package check](../../../scripts/smoke-openai-server.py) uses a temporary profile and local provider. It tests disabled routes, authentication, model discovery, a Responses turn, disablement and recovery of the stored response after re-enabling. Use `--gateway-binary` only for the standalone gateway entry point. A version string alone cannot distinguish two prereleases of the same version.

## Streaming and retries

Each Chat or Responses admission has its own execution, answer and usage, even when several requests wait behind a busy turn. A full replay buffer from an earlier turn does not delay new text. If the current turn loses events, the observer waits for the committed result before adding more text. If Chat has only sent part of a tool update when the turn ends, it finishes that update from the receipt and then sends the final answer in full.

The local operator can retry a keyed Chat request created by the previous adapter in its original API session. Use the same history, prompt and attachments. Chat retries from that adapter recover the final answer without replaying held tool updates. A conflicting retry returns HTTP 409.

Use `stream: true` for an event stream. Chat sends `chat.completion.chunk` objects, a terminal reason and `[DONE]`. With `stream_options.include_usage` enabled, ordinary chunks carry `usage: null` through the stop event. The final usage chunk has empty `choices` and precedes `[DONE]`. Responses sends named events with sequence numbers, content deltas and a terminal response. Read the terminal object to distinguish a completed turn from cancellation or failure. An interrupted connection never authorizes a second tool call.

A retry starts a new observer of the same admission. Use the original session header if you sent one, the same request body and the same key. You may switch between streaming and JSON. A completed retry reads the receipt and can return the full final text in one delta. Replace any partial rendering when reconnecting. If already streamed text differs from the final reply, the stream reports an error so the client can recover the committed text.

## Verify a tool turn across a reconnect

Run `cargo test --locked -p mercury-openai-plugin` for the native fixture suite. The Chat Completions retry case drops a stream while the tool waits in the session workspace and retries the request with the same idempotency key. After reconnecting, the test asks the waiting tool to acknowledge a file in the workspace. It releases the tool only after that acknowledgement and checks for exit code zero, one marker, matching session and admission IDs, and a single stop event. The live retry shows the pre-tool text and the answer. A settled Chat retry returns just the answer.

The [browser test](tests/openai_compat/open_webui.rs) uses Open WebUI 0.14.3 and a local Chromium executable. Install the unmodified 0.14.3 wheel with its matching slim dependencies in a disposable environment. Set `MERCURY_TEST_OPEN_WEBUI` to the absolute path of that environment’s `open-webui` command and `MERCURY_TEST_CHROMIUM` to the absolute path of the browser executable. Run the following from the workspace root.

```sh
cargo test --locked -p mercury-openai-plugin --test openai_compat -- \
  open_webui::stock_open_webui_renders_one_answer_after_a_tool_and_a_reload \
  --exact --ignored --nocapture
```

The fixture starts its own loopback services with a new browser profile and a temporary gateway home. It sets `DEFAULT_MODEL_PARAMS` to `{"function_calling":"legacy"}` to omit the client’s tool catalog and `ENABLE_REALTIME_CHAT_SAVE=true` to save partial output. Mercury handles the tools.

Chat declines commands that need manual approval. A separate test verifies that refusal and the absence of any marker. The two successful Chat fixtures allow a fixed terminal command only in their disposable profiles with a loopback model. The browser test verifies the marker in the session workspace, reloads the saved chat before releasing the answer, then checks the rendered reply and reloads again to verify the saved result. It needs no live model, personal browser profile or existing Open WebUI account.

## Responses

The completed stream, lookup and keyed replay use the same output items. Assistant text spoken before a tool call has its own message ID. The final answer keeps its subsequent ID, including after a restart.

Send `POST /v1/responses` with `input` as text or a list of messages. Supported content includes text and user images in data URLs. The optional `instructions` field forms part of the stored prompt. Use `X-Hermes-Session-Id` and the next user input for continuation. The server rejects `previous_response_id`, `store: false`, client tool calls and unsupported output formats before submitting the turn. Model discovery explicitly reports `mercury_capabilities.previous_response_id:false` and names the `continuation_header`.

A response ID locates one retained admission for lookup or cancellation; it does not select a conversation snapshot. Every non-null `previous_response_id` returns HTTP 400 with `error.code: "unsupported_parameter"` and `error.param: "previous_response_id"`, including a known completed response, a running response, an unknown or expired response, an older branch point, or an ID sent alongside a session header. The server does not resolve the ID or admit another prompt. A null field is treated as omitted. Clients that automatically set a previous response ID must be configured to use the session header; an unmodified ID-only Responses client cannot continue a Mercury conversation.

To continue, save `X-Hermes-Session-Id` from the first HTTP response and send it with only the next user input, omitting `previous_response_id`. This resumes the current saved history, including committed assistant messages and Mercury-owned tool results; it does not branch from the first response's historical position. Use a new `Idempotency-Key` for the next logical turn and reuse that same key and payload when retrying. The deterministic continuation fixture checks JSON and streaming, a rejected ID-based continuation with no new provider request, header-based history, keyed replay and owner restart. These fixtures do not qualify a particular unmodified SDK release.

```json
{"input":"Describe the current workspace","background":true}
```

- `GET /v1/responses/{id}` returns the current receipt projection. Add `?stream=true` for a fresh observer. The ID only works for an adapter-owned Responses admission retained by the original profile.
- `POST /v1/responses/{id}/cancel` stops that background admission. A queued cancellation or an acknowledged interruption yields `cancelled`. An unknown execution outcome yields `failed`. Reusing a settled ID never cancels a later turn.
- When a background turn is cancelled, its stream ends with `response.incomplete` and `response.status` set to `cancelled`. A failed turn ends with `response.failed` and `response.status` set to `failed`. Discard any partial text in either case. A new observer or a retry with the same key returns the stored outcome, including after a gateway restart.
- Chat and foreground Responses decline tools requiring approval. Background Responses can wait for the operator. Filter and approve the exact request through the gateway’s [native HTTP controls](../../gateway/README.md#http-runs). The JSON `mercury` field provides `session_id` and `admission_id`. On a stream, use the `X-Hermes-Session-Id` and `X-Mercury-Admission-Id` headers. The server runs approved tools in the session workspace. Completed Responses show paired tool items with redacted arguments and outputs.

For SDK clients, use the listener’s `/v1` base URL, its profile token and a model returned by discovery. The gateway keeps ownership of the model route and tool policy.

Run `cargo test --locked -p mercury-openai-plugin` for parsing and real HTTP integration tests with an isolated provider. Run `cargo test --locked -p mercury-gateway-core --lib capture_images_refuses_over_cap_sets` for attachment staging.
