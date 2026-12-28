# Experimental Relay connector

Version 0.1.0 targets the [experimental v1 wire contract](https://github.com/NousResearch/hermes-agent/blob/2e0157dd930767521e3f9ed1a7f61a7b59a0576d/website/docs/developer-guide/relay-connector-contract.md). Each connection serves one enrolled gateway and one Telegram bot. It handles private text for explicitly allowed users. Verification uses a local connector fixture. There is no live service qualification.

## Enable the plugin

Build the gateway with `cargo build --locked -p mercury-gateway --features relay`. The feature adds the Relay registration alongside the direct channels. Default builds omit it. Embedders can instead register [STOCK_ADAPTER](src/lib.rs) explicitly with the native owner. Registration alone opens no sockets.

## Enroll one profile

Start the native profile gateway with this feature enabled. Obtain a one-use enrollment token and an identity bearer for the intended tenant through your deployment's trusted identity flow. The connector owns all bot credentials.

1. Verify the connector origin, gateway identifier, tenant, bot identifier and allowed Telegram users. The URL must be an HTTPS origin or a secure WebSocket URL ending in `/relay`.
2. Have your credential manager pipe the private JSON document below to `mercury-gateway relay enroll --data-dir PATH --name private-relay`. Replace `PATH` with the running profile's data directory. Supply the two tokens only through standard input. Keep them out of shell history, settings and logs.
3. The [command](src/cli.rs) creates a disabled connection or checks an existing one. It compares the current settings and policy under a private enrollment lease. [Identity::enroll](src/enrollment.rs) redeems the token once at the same origin's `/relay/enroll` endpoint and checks the returned gateway and tenant. The owner verifies a signed WebSocket upgrade and a v1 descriptor before storing the grant and enabling the connection.
4. Check `messaging.profile.relay.list` and the owner status. If verification fails after redemption, ask the connector operator to revoke the unused authorization and issue a fresh token. Changing an identity field requires a new grant.

```json
{
  "access_token": "<identity bearer>",
  "enrollment_token": "<one-use token>",
  "settings": {
    "identity": {
      "connector": "wss://connector.example/relay",
      "gateway_id": "gateway-1",
      "tenant": "example",
      "bot_id": "12345"
    },
    "users": ["42"]
  }
}
```

Run `mercury-gateway relay disable --data-dir PATH --name private-relay` to stop this profile's connection. This leaves direct channels alone. Revoke the grant on the connector to prevent future use.

## Delivery and recovery

Each active socket gets one WebSocket ping after 30 seconds of silence. A further 60 seconds without an incoming frame returns the connection to the owner's retry schedule. Disabled connections never probe the connector.

The first dial after enrollment or restart is spread across the owner's retry window so several enrolled connections do not wake together. After an unexpected close, [the dial schedule](src/redial.rs) spreads reconnects over a full-jitter window starting at 5 seconds and doubling to 60 seconds. Only a connection that stays healthy for 60 seconds resets the ladder; a short-lived connection keeps its rung and a 1013 close skips one rung. A failed first wake keeps the dormant cadence (1 second doubling to 60 seconds) until a descriptor acknowledges it, and a late close from an old connection generation does not change the live connection's timing.

The [transport](src/session.rs) sends a buffered input acknowledgement only after the native owner records the event. The chat and message ID identify the input within its verified connection. A reconnect can replay that input with a different buffer ID. The owner retains the original route and one turn.

Replies use the negotiated character or UTF-16 limit. A scheduled notification can use a previously verified private destination immediately after restart, and the recipient comes only from that direct destination: a group or thread ID is never treated as the user. The owner waits for the addressed connection's verified descriptor before claiming its queued notifications, and a socket closed after its descriptor does not retire its replacement or drop the queued message. Groups, threads, media, editing, commands, interactive prompts and shared multiplexed sockets are outside this version. Unsupported frames do not start turns. A missing outbound acknowledgement or a failure result with a non-null message ID leaves delivery uncertain. Inspect the owner record before resolving it.

An HTTP credential refusal or a 4401 close after the descriptor stops automatic retries. Before the descriptor arrives, a 4401 close can also mean that a cold connector has not finished provisioning. Mercury waits 250 milliseconds and redials once within the existing 15-second connection deadline. A second 4401 stops retries, so a revoked grant cannot cause an endless reconnect loop.

## Verify locally

Run `cargo test --locked -p mercury-relay-plugin`. The [owner tests](src/tests.rs) start a loopback connector, a local model and disposable profiles. The [protocol tests](src/tests/protocol.rs) exercise enrollment, capability rejection, identity checks, direct destinations, splitting, close-code tracking and delivery evidence. The [dial tests](src/tests/redial.rs) pin the reconnect windows, jitter spread, dormant pacing, stale reader guard and 1013 rung skip. Plain HTTP is available only to the loopback test build.
