//! Signal envelope intake: turn signal-cli receive-stream envelopes into canonical intake events
//! for direct chats, Note to Self and groups, and commit each logical input exactly once across
//! disconnects via a persisted checkpoint.
use mercury_gateway_core::messaging::{
    Advance, AttachmentRef, GatewayError, InboundBody, InboundEvent, Ingress, IntakeResult,
    MediaSource, Message, Room, RoomKind, Sender,
};
use serde_json::Value;
use std::collections::HashSet;
use uuid::Uuid;

/// The message a reply points back at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalQuote {
    pub author: String,
    pub timestamp: i64,
    pub text: Option<String>,
}

impl SignalQuote {
    fn expires_ms(now: std::time::Duration) -> i64 {
        now.as_millis() as i64 + 60_000
    }

    async fn submit(
        self,
        ingress: &Ingress,
        event: InboundEvent,
        advance: Option<Advance>,
    ) -> Result<IntakeResult, GatewayError> {
        use mercury_gateway_core::messaging::{
            Disposition, Handoff, HandoffItem, Preparation, PreparationPurpose, QuoteAuthor,
            QuoteHydration, QuoteLookup, QuoteReference,
        };
        use std::time::{SystemTime, UNIX_EPOCH};

        let id = event.id.clone();
        let reference = QuoteReference {
            room: event.room.clone(),
            message_id: self.timestamp.to_string(),
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| GatewayError::Invalid)?;
        let expires_ms = Self::expires_ms(now);
        // Each handoff binds its deadline. The input ID and preparation token stay
        // stable across reconnects, including a crash before the quote was admitted.
        let mut result = ingress.stage_handoff(Handoff {
            id: format!("{id}:{expires_ms}"),
            items: vec![HandoffItem {
                event,
                preparation: Some(Preparation {
                    token: id.clone(),
                    purpose: PreparationPurpose::Quote(reference.clone()),
                    expires_ms,
                    protection: None,
                }),
            }],
            advance: None,
        }).await?;
        let receipt = result.receipts.first_mut().ok_or(GatewayError::Invalid)?;
        if receipt.disposition == Disposition::Deferred {
            *receipt = ingress.hydrate_quote(&id, &id, |expected| async move {
                if expected != reference {
                    return Err(GatewayError::Invalid);
                }
                let quote = match self.text {
                    Some(text) if !text.contains('\0') => QuoteLookup::Found {
                        source: reference,
                        author: QuoteAuthor::Sender(self.author),
                        text: text.chars().take(2048).collect(),
                    },
                    _ => QuoteLookup::Unavailable,
                };
                Ok(QuoteHydration { message: None, quote, advance: None })
            }).await?;
        }
        // The stream must replay a disconnect before hydration. Completed events
        // are deduplicated by the owner if the cursor write itself was interrupted.
        if advance.is_some() {
            result.checkpoint = ingress.submit(vec![], advance).await?.checkpoint;
        }
        Ok(result)
    }
}

/// An attachment's daemon-side identity; the bytes stay with the daemon until fetched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalAttachment {
    pub id: String,
    pub content_type: Option<String>,
    pub filename: Option<String>,
    pub size: Option<u64>,
}

/// Which conversation an envelope belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignalRoute {
    Direct { peer: String },
    NoteToSelf,
    Group { group_id: String },
}
impl SignalRoute {
    fn key(&self) -> String {
        match self {
            Self::Direct { peer } => format!("direct:{peer}"),
            Self::NoteToSelf => "self".into(),
            Self::Group { group_id } => format!("group:{group_id}"),
        }
    }
}

/// One committed unit of inbound Signal traffic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalIntakeEvent {
    /// Deterministic identity from `(route, sender, timestamp)` — replays of the same envelope
    /// produce the same id, so the checkpoint can drop them.
    pub event_id: String,
    pub route: SignalRoute,
    /// Canonical sender: `aci:<uuid>` when the envelope carries a valid ACI, else the number.
    pub sender: String,
    pub timestamp: i64,
    pub text: Option<String>,
    pub quote: Option<SignalQuote>,
    pub attachments: Vec<SignalAttachment>,
}
impl SignalIntakeEvent {
    fn new(
        route: SignalRoute,
        sender: String,
        timestamp: i64,
        text: Option<String>,
        quote: Option<SignalQuote>,
        attachments: Vec<SignalAttachment>,
    ) -> Self {
        let event_id = format!("{}:{sender}:{timestamp}", route.key());
        Self { event_id, route, sender, timestamp, text, quote, attachments }
    }
}

/// The source number field: newer signal-cli writes `sourceNumber`, older builds `source`.
fn number_of(envelope: &Value) -> &Value {
    envelope
        .get("sourceNumber")
        .or_else(|| envelope.get("source"))
        .unwrap_or(&Value::Null)
}

/// An identity verified for the linked device before opening its stream.
#[derive(Clone, Copy)]
pub struct LinkedDevice<'a> {
    pub aci: Uuid,
    pub number: Option<&'a str>,
    pub device: u32,
}

fn canonical(uuid: &Value, number: &Value) -> Option<String> {
    if !uuid.is_null() {
        let id = Uuid::parse_str(uuid.as_str()?).ok()?;
        return (!id.is_nil()).then(|| format!("aci:{id}"));
    }
    let phone = number.as_str()?;
    let digits = phone.strip_prefix('+')?;
    if digits.is_empty() || digits.len() > 15 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(phone.to_owned())
}

impl LinkedDevice<'_> {
    fn matches(self, address: &str, number: &Value) -> bool {
        if self.aci.is_nil() || address != format!("aci:{}", self.aci) {
            return false;
        }
        number.is_null() || number.as_str().is_some_and(|value| self.number == Some(value))
    }
}

fn parse_quote(quote: &Value) -> Option<SignalQuote> {
    let timestamp = sent_timestamp(&quote["id"])?;
    let author = canonical(&quote["authorUuid"], &quote["author"])?;
    Some(SignalQuote {
        author,
        timestamp,
        text: quote["text"].as_str().map(str::to_owned),
    })
}

fn parse_attachments(message: &Value) -> Option<Vec<SignalAttachment>> {
    let Some(items) = message.get("attachments") else { return Some(Vec::new()); };
    items.as_array()?.iter().map(|item| {
        Some(SignalAttachment {
            id: item["id"].as_str().filter(|id| !id.trim().is_empty())?.to_owned(),
            content_type: item["contentType"].as_str().map(str::to_owned),
            filename: item["filename"].as_str().map(str::to_owned),
            size: item["size"].as_u64(),
        })
    }).collect()
}

fn sent_timestamp(value: &Value) -> Option<i64> {
    value.as_i64().filter(|timestamp| *timestamp > 0)
}

fn group_route(group: &Value) -> Option<SignalRoute> {
    // Older envelopes can omit the type. A group update can carry text or an avatar.
    if group.get("type").is_some_and(|kind| kind.as_str() != Some("DELIVER")) {
        return None;
    }
    let group_id = group["groupId"].as_str().filter(|id| !id.trim().is_empty())?;
    Some(SignalRoute::Group { group_id: group_id.to_owned() })
}

/// Classify one receive-stream envelope. Returns `None` for anything that is not inbound input:
/// receipts, typing indicators, our own outbound echoes (known or foreign-destination sync
/// frames) and malformed frames.
///
/// `outbound_echo_timestamps` holds the sent timestamps Mercury itself submitted: a Note to Self
/// frame carrying one of them is our own echo, not new input.
pub fn parse_envelope(
    local: LinkedDevice<'_>,
    outbound_echo_timestamps: &HashSet<i64>,
    envelope: &Value,
) -> Option<SignalIntakeEvent> {
    let envelope = envelope.get("envelope").unwrap_or(envelope);
    let sender = canonical(&envelope["sourceUuid"], number_of(envelope))?;
    let data = envelope.get("dataMessage").filter(|message| message.is_object());
    let sync_sent = envelope
        .get("syncMessage")
        .and_then(|sync| sync.get("sentMessage"))
        .filter(|message| message.is_object());
    if data.is_some() && sync_sent.is_some() { return None; }
    let (route, message, timestamp) = if let Some(message) = data {
        // A live data message: direct unless it carries a group.
        let timestamp = sent_timestamp(&envelope["timestamp"])?;
        let route = match message.get("groupInfo") {
            Some(group) => group_route(group)?,
            None => SignalRoute::Direct { peer: sender.clone() },
        };
        (route, message, timestamp)
    } else if let Some(sent) = sync_sent {
        // A synced sent frame is Note to Self only when we sent it to ourselves, outside any
        // group — and not a Mercury outbound echo.
        let destination = canonical(&sent["destinationUuid"], &sent["destination"])?;
        let is_self = local.device != 0
            && envelope["sourceDevice"].as_u64()? == u64::from(local.device)
            && local.matches(&sender, number_of(envelope))
            && local.matches(&destination, &sent["destination"])
            && sent.get("groupInfo").is_none();
        let timestamp = sent_timestamp(&sent["timestamp"])?;
        if !is_self || outbound_echo_timestamps.contains(&timestamp) {
            return None;
        }
        (SignalRoute::NoteToSelf, sent, timestamp)
    } else {
        return None;
    };
    let text = message["message"].as_str().map(str::to_owned);
    let attachments = parse_attachments(message)?;
    if text.as_deref().is_none_or(|text| text.trim().is_empty()) && attachments.is_empty() {
        return None;
    }
    Some(SignalIntakeEvent::new(
        route,
        sender,
        timestamp,
        text,
        match &message["quote"] {
            Value::Null => None,
            quote => Some(parse_quote(quote)?),
        },
        attachments,
    ))
}

impl SignalIntakeEvent {
    /// Authorize each protected media read against exactly the route used for admission.
    pub fn media_source(&self) -> MediaSource {
        let (kind, chat) = match &self.route {
            SignalRoute::Group { group_id } => (RoomKind::Group, group_id),
            SignalRoute::Direct { peer } => (RoomKind::Direct, peer),
            SignalRoute::NoteToSelf => (RoomKind::Direct, &self.sender),
        };
        MediaSource {
            event_id: self.event_id.clone(),
            room: Room { kind, chat: chat.clone(), thread: None },
            sender: Sender { id: self.sender.clone(), roles: Default::default() },
            mentioned: false,
        }
    }

    /// Submit to the active profile owner. Attachment references must come from
    /// its media grants and stay paired with the original daemon attachment IDs.
    pub async fn submit(
        self,
        ingress: &Ingress,
        staged: Vec<(String, AttachmentRef)>,
        advance: Option<Advance>,
    ) -> Result<IntakeResult, GatewayError> {
        if self.attachments.iter().map(|a| &a.id).ne(staged.iter().map(|(id, _)| id)) {
            return Err(GatewayError::Invalid);
        }
        let source = self.media_source();
        let event = InboundEvent {
            id: source.event_id,
            room: source.room,
            sender: source.sender,
            reply_anchor: Some(self.timestamp.to_string()),
            mentioned: source.mentioned,
            body: InboundBody::Message(Message {
                text: self.text.unwrap_or_default(),
                attachments: staged.into_iter().map(|(_, file)| file).collect(),
            }),
        };
        match self.quote {
            Some(quote) => quote.submit(ingress, event, advance).await,
            None => ingress.submit(vec![event], advance).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LOCAL: &str = "+15551234567";
    const LOCAL_ACI: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const PEER_ACI: &str = "01234567-89ab-4def-8123-0123456789ab";

    fn local() -> LinkedDevice<'static> {
        LinkedDevice { aci: Uuid::parse_str(LOCAL_ACI).unwrap(), number: Some(LOCAL), device: 3 }
    }

    fn empty_echoes() -> HashSet<i64> {
        HashSet::new()
    }

    #[test]
    fn quote_preparation_expires_one_minute_after_intake() {
        let now = std::time::Duration::from_millis(1_800_000_000_123);
        assert_eq!(SignalQuote::expires_ms(now), 1_800_000_060_123);
    }

    #[test]
    fn number_fallback_requires_one_to_fifteen_ascii_digits() {
        for phone in ["+", "+1234567890123456", "+12a", "+１２", "123"] {
            assert_eq!(canonical(&Value::Null, &json!(phone)), None);
        }
        for phone in ["+1", "+123456789012345"] {
            assert_eq!(canonical(&Value::Null, &json!(phone)).as_deref(), Some(phone));
        }
    }

    /// Acceptance 1: a direct message keeps its sender, quote and conversation identity.
    #[test]
    fn a_direct_message_keeps_sender_quote_and_identity() {
        let event = parse_envelope(
            local(),
            &empty_echoes(),
            &json!({"envelope":{
                "sourceUuid":PEER_ACI,"sourceNumber":"+19998887777",
                "timestamp":1800000000000i64,
                "dataMessage":{"timestamp":1800000000000i64,"message":"back soon",
                    "quote":{"id":1799999999999i64,"author":"+19998887777",
                        "authorUuid":PEER_ACI,"text":"where are you?"}}
            }}),
        )
        .unwrap();
        assert_eq!(event.sender, format!("aci:{PEER_ACI}"));
        assert_eq!(event.route, SignalRoute::Direct { peer: format!("aci:{PEER_ACI}") });
        assert_eq!(event.text.as_deref(), Some("back soon"));
        assert_eq!(
            event.quote,
            Some(SignalQuote {
                author: format!("aci:{PEER_ACI}"),
                timestamp: 1799999999999,
                text: Some("where are you?".into()),
            })
        );
        assert!(event.attachments.is_empty());
        // Identity is deterministic: parsing the same envelope again yields the same id.
        assert_eq!(
            event.event_id,
            format!("direct:aci:{PEER_ACI}:aci:{PEER_ACI}:1800000000000")
        );
    }

    /// Acceptance 1: Note to Self arrives via the sync channel — and a Mercury outbound echo on
    /// the same timestamp is suppressed.
    #[test]
    fn note_to_self_is_routed_and_mercury_echoes_are_dropped() {
        let sync = |timestamp: i64| {
            json!({"envelope":{
                "sourceUuid":LOCAL_ACI,"sourceNumber":LOCAL,"sourceDevice":3,
                "timestamp":timestamp,
                "syncMessage":{"sentMessage":{"timestamp":timestamp,"destination":LOCAL,
                    "destinationUuid":LOCAL_ACI,"message":"reminder"}}
            }})
        };
        let event = parse_envelope(local(), &empty_echoes(), &sync(1800000000001)).unwrap();
        assert_eq!(event.route, SignalRoute::NoteToSelf);
        assert_eq!(event.sender, format!("aci:{LOCAL_ACI}"));
        assert_eq!(event.timestamp, 1800000000001);
        assert_eq!(event.event_id, format!("self:aci:{LOCAL_ACI}:1800000000001"));
        // The same frame replaying a timestamp Mercury sent is an echo, not input.
        let echoes: HashSet<i64> = [1800000000001].into_iter().collect();
        assert_eq!(parse_envelope(local(), &echoes, &sync(1800000000001)), None);
    }

    /// Acceptance 1: a group message keeps its group, sender and attachment identities.
    #[test]
    fn a_group_message_keeps_sender_and_attachment_identity() {
        let event = parse_envelope(
            local(),
            &empty_echoes(),
            &json!({"envelope":{
                "sourceUuid":PEER_ACI,"sourceNumber":"+19998887777",
                "timestamp":1800000000002i64,
                "dataMessage":{"timestamp":1800000000002i64,"message":"photos",
                    "groupInfo":{"groupId":"Z3JvdXA=","type":"DELIVER"},
                    "attachments":[
                        {"id":"att-1","contentType":"image/png","filename":"a.png","size":1024},
                        {"id":"att-2","contentType":"application/pdf","size":4096}]}
            }}),
        )
        .unwrap();
        assert_eq!(event.route, SignalRoute::Group { group_id: "Z3JvdXA=".into() });
        assert_eq!(event.sender, format!("aci:{PEER_ACI}"));
        assert_eq!(
            event.attachments,
            [
                SignalAttachment {
                    id: "att-1".into(),
                    content_type: Some("image/png".into()),
                    filename: Some("a.png".into()),
                    size: Some(1024),
                },
                SignalAttachment {
                    id: "att-2".into(),
                    content_type: Some("application/pdf".into()),
                    filename: None,
                    size: Some(4096),
                },
            ]
        );
        assert_eq!(event.event_id, format!("group:Z3JvdXA=:aci:{PEER_ACI}:1800000000002"));
    }

    #[test]
    fn an_owner_number_never_overrides_mismatched_account_or_device_evidence() {
        let valid = json!({"sourceUuid":LOCAL_ACI,"sourceNumber":LOCAL,"sourceDevice":3,
            "syncMessage":{"sentMessage":{"timestamp":12,"destination":LOCAL,
                "destinationUuid":LOCAL_ACI,"message":"private"}}});
        for (path, bad) in [
            ("/sourceUuid", json!(PEER_ACI)),
            ("/sourceUuid", json!("invalid")),
            ("/sourceNumber", json!("+19998887777")),
            ("/sourceDevice", json!(4)),
            ("/syncMessage/sentMessage/destinationUuid", json!(PEER_ACI)),
            ("/syncMessage/sentMessage/destination", json!("+19998887777")),
        ] {
            let mut frame = valid.clone();
            *frame.pointer_mut(path).unwrap() = bad;
            assert!(parse_envelope(local(), &empty_echoes(), &frame).is_none(), "{path}");
        }
    }

    #[test]
    fn a_malformed_quote_cannot_turn_a_reply_into_an_unquoted_message() {
        let frame = |quote: Value| json!({
            "sourceUuid": PEER_ACI, "timestamp": 12,
            "dataMessage": {"message": "yes", "quote": quote}
        });
        for quote in [
            json!("broken"),
            json!({"authorUuid": PEER_ACI}),
            json!({"id": 10}),
            json!({"id": 10, "authorUuid": "bad", "author": LOCAL}),
            json!({"id": 0, "authorUuid": PEER_ACI}),
            json!({"id": -1, "authorUuid": PEER_ACI}),
        ] {
            assert!(parse_envelope(local(), &empty_echoes(), &frame(quote)).is_none());
        }
        let plain = parse_envelope(local(), &empty_echoes(), &frame(Value::Null)).unwrap();
        assert_eq!(plain.quote, None);
        let reply = frame(json!({"id": 1, "author": LOCAL}));
        let event = parse_envelope(local(), &empty_echoes(), &reply).unwrap();
        assert_eq!(event.quote, Some(SignalQuote { author: LOCAL.into(), timestamp: 1, text: None }));
    }

    #[test]
    fn a_group_or_self_reply_also_requires_an_identifiable_quote() {
        let message = json!({"timestamp": 11, "message": "yes", "quote": {"id": 10}});
        let mut group = message.clone();
        group["groupInfo"] = json!({"groupId": "team"});
        let mut sent = message;
        sent["destinationUuid"] = json!(LOCAL_ACI);
        for frame in [
            json!({"sourceUuid": PEER_ACI, "timestamp": 11, "dataMessage": group}),
            json!({"sourceUuid": LOCAL_ACI, "sourceDevice": 3, "syncMessage": {"sentMessage": sent}}),
        ] {
            assert!(parse_envelope(local(), &empty_echoes(), &frame).is_none());
        }
    }

    #[test]
    fn contentless_protocol_messages_are_not_input_in_any_route() {
        for message in [
            json!({}),
            json!({"message": null, "attachments": []}),
            json!({"message": ""}),
            json!({"message": " \n\t"}),
            json!({"reaction": {"emoji": "👍", "targetSentTimestamp": 10}}),
            json!({"remoteDelete": {"timestamp": 10}}),
            json!({"expiresInSeconds": 60, "isExpirationUpdate": true}),
            json!({"quote": {"id": 10, "authorUuid": PEER_ACI, "text": "earlier"}}),
        ] {
            assert!(routed_messages(&message).iter().all(Option::is_none), "{message}");
        }
    }

    #[test]
    fn text_and_media_only_messages_remain_input_in_every_route() {
        for message in [
            json!({"message": "hello"}),
            json!({"message": " \nhello\t"}),
            json!({"attachments": [{"id": "one"}]}),
            json!({"message": "", "attachments": [{"id": "one"}]}),
            json!({"message": " \n", "attachments": [{"id": "one"}]}),
        ] {
            for event in routed_messages(&message) {
                let event = event.unwrap();
                assert_eq!(event.text.as_deref(), message["message"].as_str());
                assert_eq!(event.attachments.len(), usize::from(message.get("attachments").is_some()));
            }
        }
    }

    fn routed_messages(message: &Value) -> [Option<SignalIntakeEvent>; 3] {
        let mut group = message.clone();
        group["groupInfo"] = json!({"groupId": "team", "type": "DELIVER"});
        let mut sent = message.clone();
        sent["timestamp"] = json!(11);
        sent["destinationUuid"] = json!(LOCAL_ACI);
        [
            json!({"sourceUuid": PEER_ACI, "timestamp": 11, "dataMessage": message}),
            json!({"sourceUuid": PEER_ACI, "timestamp": 11, "dataMessage": group}),
            json!({"sourceUuid": LOCAL_ACI, "sourceDevice": 3, "syncMessage": {"sentMessage": sent}}),
        ].map(|frame| parse_envelope(local(), &empty_echoes(), &frame))
    }

    #[test]
    fn a_group_without_an_explicit_type_stays_in_its_group() {
        let frame = json!({"sourceUuid":PEER_ACI,"timestamp":11,"dataMessage":{
            "groupInfo":{"groupId":"team"},"message":"hello"
        }});
        let event = parse_envelope(local(), &empty_echoes(), &frame).unwrap();
        assert_eq!(event.route, SignalRoute::Group { group_id: "team".into() });
    }

    #[test]
    fn group_protocol_frames_cannot_become_chat_or_direct_messages() {
        for kind in [json!("UPDATE"), json!("QUIT"), json!("REQUEST_INFO"), json!(""), json!(null), json!(true)] {
            for mut message in [json!({"message":"changed"}), json!({"attachments":[{"id":"avatar"}]})] {
                message["groupInfo"] = json!({"groupId":"team","type":kind});
                let frame = json!({"sourceUuid":PEER_ACI,"timestamp":11,"dataMessage":message});
                assert!(parse_envelope(local(), &empty_echoes(), &frame).is_none(), "{frame}");
            }
        }
    }

    #[test]
    fn nonpositive_timestamps_cannot_identify_messages() {
        for timestamp in [0_i64, -1, i64::MIN] {
            let sent = json!({"timestamp":timestamp,"destinationUuid":LOCAL_ACI,"message":"self"});
            for frame in [
                json!({"sourceUuid":PEER_ACI,"timestamp":timestamp,"dataMessage":{"message":"direct"}}),
                json!({"sourceUuid":PEER_ACI,"timestamp":timestamp,"dataMessage":{
                    "groupInfo":{"groupId":"team","type":"DELIVER"},"message":"group"
                }}),
                json!({"sourceUuid":LOCAL_ACI,"sourceDevice":3,"syncMessage":{"sentMessage":sent}}),
            ] {
                assert!(parse_envelope(local(), &empty_echoes(), &frame).is_none(), "{frame}");
            }
        }
    }

    #[test]
    fn malformed_groups_and_partial_attachments_never_enter_a_direct_route() {
        for bad in [
            json!({"groupInfo":{}}), json!({"groupInfo":{"groupId":" "}}),
            json!({"attachments":[{"id":"first"},{}]}), json!({"attachments":[{"id":""}]}),
            json!({"attachments":false}),
        ] {
            let mut message = bad;
            message["message"] = json!("private");
            let frame = json!({"sourceUuid":PEER_ACI,"timestamp":10,"dataMessage":message});
            assert!(parse_envelope(local(), &empty_echoes(), &frame).is_none());
        }
    }

    /// Acceptance 3: ambiguous, empty and non-Note-to-Self sync frames are ignored cleanly.
    #[test]
    fn ambiguous_and_non_input_frames_are_ignored() {
        let echoes = empty_echoes();
        // A synced send to a group or to another person is our own outbound echo, not input.
        for sent in [
            json!({"timestamp":10,"destination":"+19998887777","message":"out"}),
            json!({"timestamp":10,"destination":LOCAL,"groupInfo":"bad","message":"out"}),
            json!({"timestamp":10,"destination":LOCAL,"groupInfo":[],"message":"out"}),
            json!({"timestamp":10,"destination":LOCAL,"groupInfo":false,"message":"out"}),
            json!({"timestamp":10,"destination":LOCAL,"destinationUuid":LOCAL_ACI,
                "groupInfo":{"groupId":"Z3JvdXA="},"message":"out"}),
        ] {
            let envelope = json!({"envelope":{"sourceUuid":LOCAL_ACI,"sourceNumber":LOCAL,"sourceDevice":3,
                "timestamp":10,"syncMessage":{"sentMessage":sent}}});
            assert_eq!(parse_envelope(local(), &echoes, &envelope), None);
        }
        // Receipts and empty or identity-less envelopes carry no intake.
        for envelope in [
            json!({"envelope":{"sourceUuid":PEER_ACI,"timestamp":1,"receiptMessage":{"when":1}}}),
            json!({"envelope":{"sourceUuid":PEER_ACI,"timestamp":1}}),
            json!({"envelope":{"timestamp":1,"dataMessage":{"message":"no sender"}}}),
            json!({"envelope":{"sourceUuid":"not-a-uuid","timestamp":1,"dataMessage":{"message":"?"}}}),
            json!({"envelope":{"sourceUuid":"00000000-0000-0000-0000-000000000000",
                "timestamp":1,"dataMessage":{"message":"nil uuid"}}}),
            json!({}),
            json!({"envelope":{"sourceNumber":"+19998887777",
                "dataMessage":{"message":"no timestamp"}}}),
        ] {
            assert_eq!(parse_envelope(local(), &echoes, &envelope), None, "{envelope}");
        }
        // A number-only sender still resolves, as a number — not an ACI.
        let event = parse_envelope(
            local(),
            &echoes,
            &json!({"envelope":{"sourceNumber":"+19998887777","timestamp":9,
                "dataMessage":{"message":"hi"}}}),
        )
        .unwrap();
        assert_eq!(event.sender, "+19998887777");
        assert_eq!(event.route, SignalRoute::Direct { peer: "+19998887777".into() });
    }
}
