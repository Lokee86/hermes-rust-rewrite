# Use web and media tools

[Mercury documentation](INDEX.md)

## Purpose

Let a chat search the web, read a public page, ask about an image or PDF, generate an image and turn text into speech — only through providers and routes this profile can actually use.

## Overview

Five model-facing tools are owned by the engine's [media tools](../crates/engine/src/media_tools/mod.rs): `web_search`, `web_extract`, `vision_analyze`, `image_generate` and `text_to_speech`. Their schemas follow the upstream hermes-agent tool descriptions.

Every tool publishes one route report — provider, model, capability, entitlement, state (`available`, `disabled`, `unconfigured`, `unentitled`, `unsupported`) and a detail naming the setting — before it is offered to a model. `tools.show` includes that report beside each tool. Only an `available` route is advertised. A call to any other route answers with its report and `fallback: none` before a request leaves; a paid or external route is never silently substituted.

The route is captured once from the provider the turn selected, before a chat fallback can replace it. The call reuses that route's resolved endpoint, wire authentication, sign-in renewal and reply bounds; it never rebuilds a provider from defaults. A call that waited for manual approval reloads the profile and refuses a destination or permission that changed meanwhile.

## Configure

- **Settings → Tools** (desktop profile settings) or the profile file:
  - `web_tools` turns both web tools on or off; `web_search_url` is the SearXNG base URL. Blank leaves both tools `unconfigured`.
  - `media_tools` turns the vision, image and speech tools on or off.
  - `image_generation` lets you turn off the stock image plugin without disabling vision or speech. The gateway lists these tools under the media toolset and both research tools under web.
  - `image_model` names an image-capable model on the selected route; blank uses the selected model only when the model catalog advertises image output.
  - `speech_model` names an OpenAI-compatible speech model (`/audio/speech`); blank leaves speech `unconfigured`. `speech_voice` chooses the voice.
- `web_search` and `web_extract` need no paid provider: `web_search` calls the configured search instance, and `web_extract` reads a public page directly. A model-supplied link is resolved and refused when any address is private; the request connects to the checked addresses and reports a redirect instead of following it.
- `vision_analyze` reads a public link or a file in the session workspace and sends it to the selected route as image, PDF or document input, using the same wire encoding as an attached file.
- `image_generate` needs the optional stock image-generation plugin (`image-generation` feature, built from [crates/plugins/image](../crates/plugins/image/src/lib.rs)). Without it the tool is not advertised and ordinary chat still works. The engine owns the tool definition, route, approval and attachment; the plugin owns the vendor request shape and reply parsing.
- `text_to_speech` calls the selected route's OpenAI-compatible speech endpoint and stores the returned audio as a tool attachment.

## Delivery

An image or speech result is an MCP-shaped tool-media block, so the existing turn path saves the bytes as a tool attachment and the next request carries them to the model. On a messaging connection that allows attachments, the reply for the originating turn also delivers those generated image and audio files as attachments. Files are read from the turn named by the receipt, never the newest turn. The desktop transcript shows the text part of a media tool result; the attachment is available from the saved turn.

## Limits

- Web extraction reads HTML and plain text only, caps extracted text at 60,000 characters and reports content type rather than guessing around login walls or scripts.
- Private, loopback and credential-bearing links are refused for model-supplied URLs.
- Speech and image generation are unavailable on routes that do not serve the OpenAI-compatible endpoints or cannot advertise the capability; they report `unsupported` instead.

## Verify

- [Media tool unit and loopback tests](../crates/engine/src/media_tools/tests.rs) cover route states, search, extraction, loopback vision, speech and image requests, SSRF checks, body bounds and credential redaction.
- [Media turn tests](../crates/engine/tests/media_tools.rs) cover advertised routes, tool media capture, stale-call refusal and manual approval including a changed destination.
- [Reply file conformance](../crates/gateway/src/messaging/reply_file_conformance.rs) covers delivery of a generated speech attachment only when tools and attachments are allowed.

## Related docs

- [Implementation coverage](verification.md) for the tests mapped to these behaviors.
- [Native voice](native-voice.md) for local dictation and voice-note input.
- [Find the code for your change](maintainer-map.md) for the source map.

## Notes

Web and media tools are owned by the engine, not the plugin host: the stock plugin SDK has no browser or media provider interface. The optional image-generation plugin supplies only the vendor request shape and reply parsing.
