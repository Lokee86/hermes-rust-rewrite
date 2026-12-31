//! Claim one authorized FIFO snapshot as one execution.
//!
//! Only the execution copy changes: each receipt keeps its own input, identity and
//! queue position until the claim starts the exact prefix together at one generation.
//! A change of sender, destination, model, provider binding or memory policy is a FIFO
//! boundary, so independent executions never share a turn.
use super::*;

/// The label a user message carries when the turn also holds a produced result.
const USER_LABEL: &str = "User message";
/// The label a produced result carries when it shares a turn with user input.
const RESULT_LABEL: &str = "Internal notification, not user input";

/// One claimed execution: the head's execution copy and every claimed receipt, in FIFO order.
pub(crate) struct Claim {
    pub(crate) head: Receipt,
    pub(crate) members: Vec<Receipt>,
}

/// The scope every member of one execution shares: destination, model, provider
/// binding, generation options and memory policy. A change in any field is a FIFO
/// boundary whichever kind of input carries it, so a produced result never joins a
/// turn that runs under another model, workspace or binding.
///
/// A pinned provider route is not a field here: a scheduled result is already its own
/// execution, and every other receipt records the same absent value.
#[derive(Clone, PartialEq)]
struct DrainScope {
    route: u64,
    workspace: Option<String>,
    model: String,
    options: String,
    endpoint: Option<String>,
    governed: bool,
    unattended: bool,
}

/// Who one receipt speaks for. A prompt carries the actor that admitted it, together
/// with the memory selection and sign-in frozen at admission; a produced result
/// carries its class and the member that submitted it. Two senders never share a turn,
/// even when the producer class is the same.
#[derive(Clone, PartialEq)]
enum DrainSender {
    Prompt {
        actor: EffectActor,
        ordinary: bool,
        pinned: Option<bool>,
        login: bool,
        python: bool,
    },
    Result {
        actor: EffectActor,
        submitter: Option<Submitter>,
    },
}

/// The turn size a claim may build: text, separators and the labels a mixed turn adds.
#[derive(Clone, Copy)]
struct Budget {
    bytes: usize,
    rows: usize,
    users: usize,
    results: usize,
}

impl Budget {
    fn of(receipt: &Receipt) -> Self {
        let mut budget = Self {
            bytes: 0,
            rows: 0,
            users: 0,
            results: 0,
        };
        budget.add(receipt);
        budget
    }

    /// Count one member of the turn, its label included when the turn is mixed.
    fn add(&mut self, receipt: &Receipt) {
        if receipt.text.is_empty() {
            return;
        }
        self.bytes += receipt.text.len();
        self.rows += 1;
        if Authority::produced(receipt) {
            self.results += 1;
        } else {
            self.users += 1;
        }
    }

    /// The bytes `execution_text` builds for the members counted so far.
    fn len(&self) -> usize {
        if self.rows == 0 {
            return 0;
        }
        let labels = if self.users > 0 && self.results > 0 {
            self.users * (USER_LABEL.len() + 3) + self.results * (RESULT_LABEL.len() + 3)
        } else {
            0
        };
        self.bytes + labels + 2 * (self.rows - 1)
    }
}

impl Authority {
    /// Start every receipt in `plan` as one execution at the next generation.
    pub(super) fn start_execution(&mut self, plan: &[usize], turns: usize, authority_epoch: u64) -> Claim {
        self.generation += 1;
        let generation = self.generation;
        let admitted_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        for index in plan {
            let member = &mut self.receipts[*index];
            member.generation = generation;
            member.owner_epoch = Some(authority_epoch);
            member.status = "started".into();
            member.turn_index = Some(turns);
            if member.admitted_ns == 0 {
                member.admitted_ns = admitted_ns;
            }
        }
        let members: Vec<Receipt> = plan.iter().map(|index| self.receipts[*index].clone()).collect();
        let head = Self::execution_copy(&members);
        Claim { head, members }
    }

    /// The ordered indices the next claim starts: the head, then every queued receipt
    /// that shares its scope and sender before the first incompatible receipt.
    ///
    /// `admits` rechecks a submitter's permission at claim time, so text submitted by a
    /// member who lost this conversation is never run for them.
    pub(super) fn drain_plan(&self, head_index: usize, admits: &dyn Fn(&Receipt) -> bool) -> Vec<usize> {
        let mut plan = vec![head_index];
        let head = &self.receipts[head_index];
        let Some((scope, head_sender)) = Self::drain_key(head) else {
            return plan;
        };
        let (mut prompt, mut result) = match head_sender {
            DrainSender::Prompt { actor, ordinary, pinned, login, python } => {
                (Some((actor, ordinary, pinned, login, python)), None)
            }
            DrainSender::Result { actor, submitter } => (None, Some((actor, submitter))),
        };
        let native = self.route.is_native();
        let mut budget = Budget::of(head);
        let mut attachments = head.attachments.clone();
        for (index, member) in self.receipts.iter().enumerate().skip(head_index + 1) {
            // The route generation is part of the scope, so a moved route already ends it.
            if member.status != "queued" || member.replacement {
                break;
            }
            let Some((member_scope, sender)) = Self::drain_key(member) else { break };
            // Every member runs under the head's scope: another model, provider binding,
            // workspace or memory policy is a separate execution whichever kind of input
            // carries it. The first incompatible receipt ends the snapshot.
            if member_scope != scope || !admits(member) {
                break;
            }
            match sender {
                DrainSender::Prompt { actor, ordinary, pinned, login, python } => {
                    let sender = (actor, ordinary, pinned, login, python);
                    let joined = result
                        .as_ref()
                        .is_none_or(|(result, submitter)| Self::mixes_with_prompt(native, &sender.0, result, submitter.as_ref()));
                    if prompt.as_ref().is_some_and(|first| first != &sender) || !joined {
                        break;
                    }
                    prompt = Some(sender);
                }
                DrainSender::Result { actor, submitter } => {
                    // A worked-out answer from a member is that member's, not the
                    // operator's: it keeps its own turn in either order.
                    let joined = prompt.as_ref().is_none_or(|(prompt, ..)| {
                        Self::mixes_with_prompt(native, prompt, &actor, submitter.as_ref())
                    });
                    let sender = (actor, submitter);
                    if result.as_ref().is_some_and(|first| first != &sender) || !joined {
                        break;
                    }
                    result = Some(sender);
                }
            }
            // The labels a mixed turn adds are part of the text the provider receives.
            let mut sized = budget;
            sized.add(member);
            if sized.len() > MAX_PROMPT_BYTES {
                break;
            }
            let mut combined = attachments.clone();
            combined.extend(member.attachments.iter().cloned());
            if mercury_engine::Attachment::validate_set(&combined).is_err() {
                break;
            }
            budget = sized;
            attachments = combined;
            plan.push(index);
        }
        plan
    }

    /// Whether produced work may run in the same turn as user input.
    ///
    /// A native reply needs its own delivery envelope, so only the local route may mix
    /// them. Even there the result must be the operator's own coordinated one: a
    /// delegated result that speaks for a member is that member's answer, and permission
    /// to use the chat does not make them the actor whose prompt it would join.
    fn mixes_with_prompt(native: bool, prompt: &EffectActor, result: &EffectActor, submitter: Option<&Submitter>) -> bool {
        native && submitter.is_none() && (prompt == result
            || matches!((prompt, result), (EffectActor::Operator { .. }, EffectActor::Producer { .. })))
    }

    /// The scope and sender of a queued receipt, or `None` when it is a boundary of its own.
    fn drain_key(receipt: &Receipt) -> Option<(DrainScope, DrainSender)> {
        if receipt.status != "queued"
            // Tools lent by an editor belong only to that submission.
            || receipt.mixture
            || receipt.client_turn.is_some()
            || receipt.peer_admission.is_some()
            || receipt.loop_occurrence.is_some()
            || receipt.channel.is_some()
            || receipt.group.is_some()
            || receipt.member_turn.is_some()
        {
            return None;
        }
        let actor = receipt.actor.clone()?;
        let scope = DrainScope {
            route: receipt.route_generation,
            workspace: receipt.workspace.clone(),
            model: receipt.model.clone(),
            options: serde_json::to_string(&receipt.options).unwrap_or_default(),
            endpoint: receipt.admitted_endpoint.as_ref().and_then(|endpoint| serde_json::to_string(endpoint).ok()),
            governed: receipt.governed_memory.is_some(),
            unattended: receipt.unattended,
        };
        if Self::produced(receipt) {
            // Scheduled runs and webhook deliveries have individual receipts.
            // Each inbound request also needs its own answer and usage.
            let own_execution = receipt
                .input_id
                .as_deref()
                .is_none_or(|id| id.starts_with("cron:") || id.starts_with("webhook:"));
            if receipt.model_route_pinned == Some(true) || own_execution || receipt.is_inbound_submission() {
                return None;
            }
            return Some((scope, DrainSender::Result { actor, submitter: receipt.submitter.clone() }));
        }
        Some((
            scope,
            DrainSender::Prompt {
                actor,
                ordinary: receipt.ordinary_chat,
                pinned: receipt.model_route_pinned,
                login: receipt.verified_login.is_some(),
                python: receipt.python_selection.is_some(),
            },
        ))
    }

    /// The copy the turn runs: the head's identity with the batch's ordered input.
    fn execution_copy(members: &[Receipt]) -> Receipt {
        let mut head = members[0].clone();
        head.text = Self::execution_text(members);
        head.attachments = members.iter().flat_map(|member| member.attachments.iter().cloned()).collect();
        head
    }

    /// Whether this receipt carries a produced result rather than user input.
    ///
    /// Background RPCs carry the caller's actor. Only background admissions record
    /// a route pin decision, even when unpinned. `unattended` is a delivery policy, not provenance, and
    /// `prompt.background` admits a result with it false.
    fn produced(receipt: &Receipt) -> bool {
        receipt.model_route_pinned.is_some() || matches!(receipt.actor, Some(EffectActor::Producer { .. }))
    }

    /// The label a member carries when the turn mixes produced results with user input.
    fn label(receipt: &Receipt) -> &'static str {
        if Self::produced(receipt) {
            RESULT_LABEL
        } else {
            USER_LABEL
        }
    }

    fn execution_text(members: &[Receipt]) -> String {
        let mixed = members.iter().any(Self::produced)
            && members.iter().any(|member| !Self::produced(member));
        members
            .iter()
            .filter(|member| !member.text.is_empty())
            .map(|member| {
                if mixed {
                    format!("[{}]\n{}", Self::label(member), member.text)
                } else {
                    member.text.clone()
                }
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Indices of the live members of `id`'s execution, in FIFO order.
    ///
    /// A grouped claim starts its head and siblings at one generation, and every verb
    /// moves them together, so the shared generation is the durable group key.
    pub(crate) fn execution_members(&self, id: &str) -> Vec<usize> {
        let Some(row) = self.receipts.iter().find(|receipt| receipt.id == id) else {
            return Vec::new();
        };
        if row.generation == 0 {
            return self.receipts.iter().position(|receipt| receipt.id == id).into_iter().collect();
        }
        let (generation, epoch) = (row.generation, row.owner_epoch);
        self.receipts
            .iter()
            .enumerate()
            .filter(|(_, member)| {
                member.generation == generation
                    && member.owner_epoch == epoch
                    && matches!(member.status.as_str(), "started" | "unknown")
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// The receipts a claim named, in their current queue order.
    pub(crate) fn member_indices(&self, ids: &[String]) -> Vec<usize> {
        self.receipts
            .iter()
            .enumerate()
            .filter(|(_, receipt)| ids.iter().any(|id| id == &receipt.id))
            .map(|(index, _)| index)
            .collect()
    }

    /// Settle queued work whose trusted submitter no longer holds this conversation.
    ///
    /// The permission is rechecked at claim time, not only at admission, so a member who
    /// lost access after submitting cannot have their text run. Their receipt settles so
    /// the queue advances to the next sender instead of waiting behind it.
    pub(crate) fn refuse_unadmitted_submitters(&mut self, admits: &dyn Fn(&Receipt) -> bool) -> bool {
        let mut changed = false;
        for receipt in &mut self.receipts {
            if receipt.status == "queued" && receipt.submitter.is_some() && !admits(receipt) {
                receipt.status = "terminal".into();
                receipt.outcome = Some("denied".into());
                receipt.result = Some(json!({"status":"denied","reason":"submitter_changed"}));
                changed = true;
            }
        }
        changed
    }

    /// Park every named member after its publication was refused.
    pub(crate) fn park_members(&mut self, members: &[usize]) {
        for index in members {
            let member = &mut self.receipts[*index];
            member.status = "parked".into();
            member.turn_index = None;
        }
    }

    /// Interrupt every named member after a publication was refused mid-turn.
    pub(crate) fn interrupt_members(&mut self, members: &[usize], payload: &Value) {
        for index in members {
            let member = &mut self.receipts[*index];
            member.outcome = Some("interrupted".into());
            member.turn_index = None;
            member.committed_ns = None;
            member.capture = None;
            member.python_delivery = None;
            member.result = Some(payload.clone());
        }
    }

    /// Fence every named member after its turn could not be committed.
    pub(crate) fn mark_members_unknown(&mut self, members: &[usize]) {
        for index in members {
            self.receipts[*index].status = "unknown".into();
        }
    }

    /// Settle every member of the execution together: one turn, one outcome, one answer.
    pub(crate) fn settle_members(&mut self, members: &[usize], outcome: &str, payload: &Value, committed_ns: Option<i64>) {
        for index in members {
            let member = &mut self.receipts[*index];
            member.status = "terminal".into();
            member.outcome = Some(outcome.into());
            member.result = Some(payload.clone());
            if committed_ns.is_some() {
                member.committed_ns = committed_ns;
            }
        }
    }

    /// Fence every started member of `id`'s execution as unknown after a lost or unsaved turn.
    pub(crate) fn fence_execution_unknown(&mut self, id: &str, payload: &Value) {
        for index in self.execution_members(id) {
            let member = &mut self.receipts[index];
            member.status = "unknown".into();
            member.turn_index = None;
            member.result = Some(payload.clone());
        }
    }

    /// Resolve every unknown member of `id`'s execution, answering the requested receipt.
    ///
    /// `None` when `id` is not a live unknown member: the caller keeps its own refusal.
    pub(crate) fn resolve_unknown_execution(&mut self, id: &str) -> Option<Receipt> {
        let members = self.execution_members(id);
        if !members.iter().any(|index| self.receipts[*index].id == id && self.receipts[*index].status == "unknown") {
            return None;
        }
        let payload = json!({"status":"interrupted","unknown_execution":true,"text":"","partial":true});
        for index in members {
            let member = &mut self.receipts[index];
            if member.status != "unknown" {
                continue;
            }
            member.status = "terminal".into();
            member.outcome = Some("interrupted".into());
            member.result = Some(payload.clone());
        }
        self.receipts.iter().find(|receipt| receipt.id == id).cloned()
    }
}

#[cfg(test)]
#[path = "batch_tests.rs"]
mod tests;
