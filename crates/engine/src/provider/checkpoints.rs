//! Server compaction is confined to the signed-in subscription. Keep the
//! readable input until the request succeeds so a rejection can fall back
//! without reconstructing tool effects or changing the payment route.
use super::{
    Entry, History, Protocol, Provider, ProviderFailure, ProviderKind, RequestCredential,
    ResponsePart,
};
use crate::history::ProviderContinuation;
use serde_json::{Value, json};
use std::collections::HashSet;

#[cfg(test)]
mod tests;

const MAX_ITEM: usize = 512 * 1024;
const MIN_THRESHOLD: usize = 1024;
const MAX_THRESHOLD: usize = 200_000;

/// The turn skipped local fitting because a checkpoint covered its prefix.
/// Never send the original body if that checkpoint becomes unusable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RefitRequired {
    CredentialChanged,
    Unavailable,
    Rejected,
}

impl RefitRequired {
    /// Only an uncommitted first attempt may restart the turn request.
    pub(crate) fn pending<T>(
        reply: &anyhow::Result<T>,
        streamed: bool,
        retried: bool,
    ) -> Option<Self> {
        let (Err(error), false, false) = (reply, streamed, retried) else {
            return None;
        };
        error.downcast_ref::<Self>().copied()
    }
}

impl std::fmt::Display for RefitRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::CredentialChanged => "Checkpoint no longer matches the active credential",
            Self::Unavailable => "Checkpoint replay is unavailable for this request",
            Self::Rejected => "Provider rejected subscription compaction",
        })
    }
}

impl std::error::Error for RefitRequired {}

#[derive(Clone, Copy)]
enum Plan {
    /// Let the provider compact once a turn's input passes this size.
    Threshold(usize),
    /// Compact now, at the user's request, and answer with nothing else.
    Trigger,
}

#[derive(Default)]
pub(super) struct Policy {
    plan: Option<Plan>,
    rejected: bool,
}

impl Policy {
    /// A triggered request is answered by a checkpoint alone.
    pub(super) fn triggers(&self) -> bool {
        matches!(self.plan, Some(Plan::Trigger))
    }
}

fn threshold(budget: usize) -> Option<usize> {
    if budget <= MIN_THRESHOLD {
        return None;
    }
    let early = if budget > 8192 {
        budget - 8192
    } else {
        budget * 4 / 5
    };
    Some(early.clamp(MIN_THRESHOLD, MAX_THRESHOLD))
}

impl Provider {
    /// Check the actual request credential after renewal. An unchanged route
    /// can still belong to a different subscription grant.
    pub(super) fn revalidate_replay(
        &self,
        body: &mut Value,
        attempt: &mut Option<Attempt>,
        replay: Option<&str>,
        scope: &str,
        credential: &RequestCredential,
    ) -> Result<(), RefitRequired> {
        if replay != Some(scope)
            || attempt
                .as_ref()
                .is_some_and(|a| !a.matches(scope, credential))
        {
            let required = attempt.take().is_some_and(|attempt| attempt.required());
            self.discard_wire_continuation(body, false);
            if required {
                return Err(RefitRequired::CredentialChanged);
            }
        }
        Ok(())
    }

    fn subscription_grant(&self) -> Option<String> {
        let original = self.unresolved.as_ref()?;
        let account = crate::accounts::for_base_url(&original.base_url)?;
        if self.config.kind != ProviderKind::Auto
            || original.kind != ProviderKind::Auto
            || !original.api_key.trim().is_empty()
            || self.config.api_key.trim().is_empty()
            || self.renew.is_none()
            || self.fallback_credentials.is_some()
            || self.options.provider_group.is_some()
            || self.protocol != Protocol::Responses
            || self.endpoint.host_str() != Some("chatgpt.com")
            || self.endpoint.as_str() != format!("{}/responses", account.base_url)
            || self.config.base_url.trim_end_matches('/') != account.base_url
        {
            return None;
        }
        let keys = self
            .keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        keys.grant.clone().filter(|s| !s.is_empty())
    }

    pub(crate) fn configure_compaction(&mut self, enabled: bool, budget: usize) {
        self.compaction.plan =
            if enabled && !self.compaction.rejected && self.subscription_grant().is_some() {
                threshold(budget).map(Plan::Threshold)
            } else {
                None
            };
    }

    /// Seal the conversation on the signed-in subscription because the user
    /// asked. The request ends in one trigger and is never sent without it,
    /// so a changed account or route fails here and cannot start a paid reply
    /// somewhere else. `messages` are the conversation's settled turns, where
    /// the checkpoint is attached. `history` changes only when a new
    /// checkpoint arrives.
    pub(crate) async fn seal(
        &mut self,
        history: &mut History,
        messages: Vec<Value>,
        tools: &[Value],
    ) -> anyhow::Result<bool> {
        if self.compaction.rejected || self.subscription_grant().is_none() {
            return Ok(false);
        }
        let route = self.continuation_route();
        self.compaction.plan = Some(Plan::Trigger);
        let reply = self
            .stream_with_replay(messages, tools, route.as_deref(), true, |_| Ok(()))
            .await;
        self.compaction.plan = None;
        Ok(accept(history, reply?.continuation))
    }

    pub(crate) fn can_replay_checkpoint(&self, history: &History) -> bool {
        if self.compaction.plan.is_none() {
            return false;
        }
        let Some(scope) = self.continuation_route() else {
            return false;
        };
        let start = history
            .active_summary()
            .map_or(0, |summary| summary.through);
        history.turns[start..].iter().rev().any(|turn|turn.entries.iter().rev().any(|entry| {
            matches!(entry, Entry::Assistant {continuation:Some(saved),..}
                if saved.route == scope && saved.parts.iter().any(|part|matches!(part,ResponsePart::Checkpoint{item} if valid(item))))
        }))
    }

    pub(crate) fn reject_compaction(&mut self, history: &mut History, route: Option<&str>) {
        self.compaction.plan = None;
        self.compaction.rejected = true;
        for entry in history.turns.iter_mut().flat_map(|t| &mut t.entries) {
            if let Entry::Assistant {
                continuation: Some(saved),
                ..
            } = entry
                && route == Some(saved.route.as_str())
            {
                saved
                    .parts
                    .retain(|part| !matches!(part, ResponsePart::Checkpoint { .. }));
            }
        }
    }
}

fn valid(item: &Value) -> bool {
    item["type"] == "compaction"
        && item["encrypted_content"].as_str().is_some_and(|data| {
            !data.is_empty() && data.len() <= MAX_ITEM && data.bytes().all(|b| b.is_ascii_graphic())
        })
        && item.get("id").is_none_or(|id| {
            id.as_str().is_some_and(|id| {
                !id.is_empty() && id.len() <= 256 && id.bytes().all(|b| b.is_ascii_graphic())
            })
        })
}

/// Only replay the public shape of a sealed checkpoint. Drop status, debug
/// fields and any unrelated data from the provider or a saved transcript.
pub(super) fn validated(item: &Value) -> Option<Value> {
    if !valid(item) {
        return None;
    }
    let mut value = json!({"type":"compaction","encrypted_content":item["encrypted_content"]});
    if let Some(id) = item.get("id") {
        value["id"] = id.clone();
    }
    Some(value)
}

/// A checkpoint can fall between an assistant call and its local result.
/// Carry the paired call forward as input, never as a new tool invocation.
fn shortened(input: &[Value]) -> Option<Vec<Value>> {
    let index = input
        .iter()
        .rposition(|item| item["type"] == "compaction")?;
    let checkpoint = validated(&input[index])?;
    let tail = &input[index + 1..];
    let mut pending = HashSet::new();
    let mut missing = HashSet::new();
    let mut complete = HashSet::new();
    for item in tail {
        match item["type"].as_str() {
            Some("function_call") => {
                let id = item["call_id"].as_str().filter(|id| !id.is_empty())?;
                if complete.contains(id) || !pending.insert(id) {
                    return None;
                }
            }
            Some("function_call_output") => {
                let id = item["call_id"].as_str().filter(|id| !id.is_empty())?;
                if !complete.insert(id) {
                    return None;
                }
                if !pending.remove(id) {
                    missing.insert(id);
                }
            }
            _ => {}
        }
    }
    if !pending.is_empty() {
        return None;
    }
    let mut wire = vec![checkpoint];
    let timing = super::responses_reasoning::timing_items(&input[..index]);
    if !missing.is_empty() {
        let mut carry = Vec::new();
        for item in input[..index].iter().rev() {
            if let Some(id) = item["call_id"].as_str()
                && missing.contains(id)
            {
                if item["type"] != "function_call" {
                    return None;
                }
                missing.remove(id);
                carry.push(item.clone());
            }
        }
        if !missing.is_empty() {
            return None;
        }
        wire.extend(carry.into_iter().rev());
    }
    let mut seen: HashSet<(String, String)> = tail.iter().filter_map(|item| Some((
        item["type"].as_str()?.to_owned(), item["id"].as_str()?.to_owned(),
    ))).collect();
    for item in timing {
        let key = (item["type"].as_str().unwrap_or_default().to_owned(), item["id"].as_str().unwrap_or_default().to_owned());
        if seen.insert(key) {
            wire.push(item);
        }
    }
    wire.extend_from_slice(tail);
    // A repeated timing ID can hide a tighter deadline before the checkpoint.
    // Keep the full input when shortening would change the active budget.
    use super::responses_reasoning::turn_deadline;
    (turn_deadline(input) == turn_deadline(&wire)).then_some(wire)
}

/// Attach a manually requested checkpoint to the reply it was sealed through: the last entry
/// of the settled turns, which is where the seal request ended. Turns after it were not in that
/// request and are replayed after the checkpoint. A repeated or missing checkpoint, or a
/// conversation with no settled turn, leaves `history` alone.
fn accept(history: &mut History, reply: Option<ProviderContinuation>) -> bool {
    let Some(reply) = reply else { return false };
    let Some(item) = reply.parts.into_iter().find_map(|part| match part {
        ResponsePart::Checkpoint { item } => Some(item),
        _ => None,
    }) else {
        return false;
    };
    let entries = || history.turns.iter().flat_map(|turn| &turn.entries);
    let known = entries().any(|entry| {
        matches!(entry, Entry::Assistant { continuation: Some(saved), .. }
            if saved.parts.iter().any(|part| matches!(part, ResponsePart::Checkpoint { item: old }
                if old["encrypted_content"] == item["encrypted_content"])))
    });
    let carrier = history
        .settled_turns()
        .and_then(|through| history.turns[through - 1].entries.last_mut());
    let (false, Some(Entry::Assistant { text, continuation, .. })) = (known, carrier) else {
        return false;
    };
    let mut parts = match continuation.take() {
        Some(saved) if saved.route == reply.route => saved.parts,
        _ => Vec::new(),
    };
    parts.retain(|part| !matches!(part, ResponsePart::Checkpoint { .. }));
    // The checkpoint covers this reply, so it follows the reply's own items.
    let whole = parts.iter().any(|part| matches!(part, ResponsePart::Text));
    let shown: usize = parts
        .iter()
        .map(|part| match part {
            ResponsePart::Message { bytes, .. } => *bytes,
            _ => 0,
        })
        .sum();
    if !whole && shown < text.len() {
        parts.push(ResponsePart::Message { bytes: text.len() - shown, phase: None });
    }
    parts.push(ResponsePart::Checkpoint { item });
    *continuation = Some(ProviderContinuation { route: reply.route, reasoning_content: String::new(), parts, call_extra_content: Default::default() });
    true
}

pub(super) struct Attempt {
    pub(super) wire: Value,
    scope: String,
    grant: String,
    pub(super) replayed: bool,
    trigger: bool,
}

impl Attempt {
    /// The caller always retains the full readable input. Only this separate
    /// outbound request may contain a checkpoint or context management.
    pub(super) fn prepare(
        provider: &Provider,
        body: &mut Value,
        replay: Option<&str>,
    ) -> Option<Self> {
        if provider.protocol != Protocol::Responses {
            return None;
        }
        let plan = provider.compaction.plan;
        let input = body.get_mut("input")?.as_array_mut()?;
        let shorter = plan.and_then(|_| shortened(input));
        input.retain(|item| item["type"] != "compaction");
        let plan = plan?;
        let scope = provider.continuation_route()?;
        if replay != Some(scope.as_str()) {
            return None;
        }
        let grant = provider.subscription_grant()?;
        let replayed = shorter.is_some();
        let mut wire = Value::Object(
            body.as_object()?
                .iter()
                .filter(|(name, _)| name.as_str() != "input")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        );
        let mut input = shorter.unwrap_or_else(|| body["input"].as_array().cloned().unwrap_or_default());
        match plan {
            Plan::Threshold(threshold) => {
                wire["context_management"] =
                    json!([{"type":"compaction","compact_threshold":threshold}]);
            }
            Plan::Trigger => input.push(json!({"type":"compaction_trigger"})),
        }
        wire["input"] = Value::Array(input);
        Some(Self {
            wire,
            scope,
            grant,
            replayed,
            trigger: matches!(plan, Plan::Trigger),
        })
    }

    /// The request means nothing without this attempt: it replays a
    /// checkpoint in place of readable turns, or exists only to make one.
    pub(super) fn required(&self) -> bool {
        self.replayed || self.trigger
    }

    pub(super) fn matches(&self, scope: &str, credential: &RequestCredential) -> bool {
        self.scope == scope && credential.grant.as_deref() == Some(self.grant.as_str())
    }

    pub(super) fn check_rejection(&self, failure: &ProviderFailure) -> Result<(), RefitRequired> {
        if self.rejected(failure) {
            return Err(RefitRequired::Rejected);
        }
        Ok(())
    }

    pub(super) fn discard_reasoning(&self) -> Result<(), RefitRequired> {
        if self.required() {
            return Err(RefitRequired::Rejected);
        }
        Ok(())
    }

    fn rejected(&self, failure: &ProviderFailure) -> bool {
        if failure.committed || !matches!(failure.status.map(|s| s.as_u16()), Some(400 | 422)) {
            return false;
        }
        let message = failure.message.to_ascii_lowercase();
        let names_option =
            ["context_management", "compact_threshold", "compaction_trigger"]
                .iter()
                .any(|name| message.contains(name));
        let names_item = self.replayed
            && ["compaction", "encrypted_content", "encrypted content"]
                .iter()
                .any(|name| message.contains(name));
        (names_option || names_item)
            && [
                "invalid",
                "unsupported",
                "not supported",
                "unknown",
                "unrecognized",
                "unexpected",
                "could not decrypt",
                "could not be verified",
                "did not match",
            ]
            .iter()
            .any(|reason| message.contains(reason))
    }
}
