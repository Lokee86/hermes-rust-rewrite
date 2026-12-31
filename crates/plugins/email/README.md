# Email IMAP/SMTP plugin

Optional native Email adapter for the profile gateway. It polls one dedicated
mailbox over IMAP, stages accepted mail and attachments for the native session
owner, and sends threaded MIME replies through SMTP. See the
[Email adapter spec](../../gateway/EMAIL_ADAPTER_SPEC.md) and the
[shared adapter contract](../../gateway/ADAPTER_CONTRACT.md).

## Enable and configure

Build the gateway with `cargo build --locked -p mercury-gateway --features email`.
Default builds omit the registration. Configuration also requires the profile's
catalog to offer a trusted, enabled `email` platform package; local fixtures
supply one at version 2.0.1.

Create a disabled connection with `messaging.profile.email.create`, then enroll
one mailbox credential under a one-use lease with
`messaging.profile.enrollment_begin` and `messaging.profile.enrollment_complete`.
Enable the connection after enrollment. Settings accept:

- `address` and optional `display_name`; `address` is the single sending and
  receiving mailbox.
- `imap_host`/`imap_port` (default 993) and `smtp_host`/`smtp_port` (default
  465), each with `tls` (default) or `start_tls` security.
- Optional `tls_ca_pem` for a private bridge certificate; otherwise the system
  trust store is used with hostname verification.
- `username` (defaults to `address`) and `auth`: `password` (IMAP `LOGIN` and
  SMTP `AUTH PLAIN`/`LOGIN`) or `xoauth2` (static bearer token).
- `mailbox` (default `INBOX`), optional `sent_mailbox`, `mark_seen` (default
  true), `poll_interval_ms`, `max_message_bytes`, `max_attachment_bytes` and
  `skip_attachments`.
- `authserv_id` and `trust_authserv`. Enable trust only after the receiving MTA
  is shown to strip inbound imitations of its `Authentication-Results` stamp.
  Sender evidence requires the topmost stamp from that exact service with
  aligned DMARC, SPF or DKIM pass.
- `access` (allowed complete addresses, operators, direct tools and scoped room
  rules) and optional `home` direct destination.

The credential is stored by the profile owner and never appears in status or
logs. Replacing the mailbox address, username, host, port, security, mailbox or
auth method requires re-enrollment.

## Behavior

- **Intake:** establishes a first-connect `UIDNEXT` baseline, then polls unseen
  UIDs above the durable frontier. Header fields are fetched with `BODY.PEEK`
  before filtering, authentication, sender authorization and body fetch.
  Unauthorized senders are submitted for a durable `Forbidden` disposition
  without reading the body. Local denials and filters (own submissions, bounces,
  mailing lists, automated and loop mail) are recorded before the frontier or
  `\Seen` changes.
- **Threading:** event identity hashes the mailbox and `Message-ID`. A stored
  thread binds only the same sender and mailbox; sender-chosen `Reply-To`, `Cc`
  and other audiences are ignored. Replies use the stored subject and
  references, address the verified sender alone and emit a stable `Message-ID`.
- **MIME:** plain text is preferred; HTML-only input is reduced to inert text
  without external fetches. Multipart nesting, part count, encoded and decoded
  sizes are bounded. Attachments are validated, filename-sanitized and staged
  through the gateway's media authorization.
- **Recovery:** a `UIDVALIDITY` change resets the frontier, marks pending
  reconciliation and reports unfilled gaps. Redelivered mail keeps the same
  event identity, so the gateway records a repeated receipt instead of a second
  turn. Reused numeric UIDs cannot shadow old receipts.
- **SMTP outcomes:** envelope and DATA refusals are definitive. A temporary
  refusal retries. A lost acknowledgement after the DATA terminator remains
  uncertain; it resolves through explicit delivery resolution or, when
  `sent_mailbox` is configured, an exact sent-mailbox match on restart.

## Verify

Run `cargo test --locked -p mercury-email-plugin --lib -- --test-threads=1`.
The tests use loopback implicit-TLS and STARTTLS IMAP/SMTP fixtures, a fixture
catalog package and the native profile owner. They cover settings and package
gating, header-first authorization without body fetch, MIME and HTML handling,
threaded replies, outbound attachments, prompt replies, native commands,
cross-sender references, UIDVALIDITY recovery, reused UIDs, SMTP refusals,
lost responses and sent-mailbox reconciliation.

Live mailbox acceptance remains required against a real provider account and
mail clients. Static `xoauth2` tokens do not refresh; managed OAuth providers
and Exchange Online modern authentication need provider-specific flows not
implemented here. Asynchronous bounce/DSN status after acceptance is also not
implemented.
