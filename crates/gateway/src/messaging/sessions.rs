use super::{
    commands::{self, Command},
    runtime::{Ingress, db},
    store::{self, Action, PendingInput, Route},
    types::*,
};
use crate::{LiveSession, Settings, Shared, authority::ChannelExecution, lock};
use mercury_engine::{Attachment, CancellationToken};
use serde_json::Value;
use std::{path::Path, sync::Arc};

pub(super) async fn advance(
    owner: &Arc<Shared>,
    scope: &Ingress,
    adapter: &dyn Adapter,
    stop: &CancellationToken,
    cpa_checks: &mut tokio::task::JoinSet<Result<(), GatewayError>>,
    model_checks: &mut tokio::task::JoinSet<Result<(), GatewayError>>,
) -> Result<(), GatewayError> {
    db(scope.store.expire_preparations(&scope.connection, chrono::Utc::now().timestamp_millis()))?;
    for input in db(scope.store.inputs(&scope.connection))? {
        if stop.is_cancelled() {
            return Ok(());
        }
        let result = match &input.event.body {
            InboundBody::Control(control)
                if owner.is_accepting_work() || matches!(control, Control::Respond { .. }) =>
            {
                apply_control(owner, scope, &input, control).await
            }
            InboundBody::Command(Command::UseSkill { .. } | Command::Background { .. })
            | InboundBody::Message(_) | InboundBody::Wake => advance_message(owner, scope, adapter, input).await,
            InboundBody::Command(Command::Cpa { args, private }) => {
                if cpa_checks.is_empty() && let Ok(admitted) = owner.admit_operation() {
                    let (owner, scope, args, private) = (owner.clone(), scope.clone(), args.clone(), *private);
                    cpa_checks.spawn(async move {
                        let _admitted = admitted;
                        apply_cpa(&owner, &scope, &input, &args, private).await
                    });
                }
                Ok(())
            }
            InboundBody::Command(Command::ChannelModel { args }) => {
                if model_checks.is_empty() && let Ok(admitted) = owner.admit_operation() {
                    let (owner, scope, args) = (owner.clone(), scope.clone(), args.clone());
                    model_checks.spawn(async move {
                        let _admitted = admitted;
                        super::channel_models::apply(&owner, &scope, &input, &args).await
                    });
                }
                Ok(())
            }
            InboundBody::Command(command) if owner.is_accepting_work() => {
                apply_command(owner, scope, &input, command).await
            }
            InboundBody::Command(_) | InboundBody::Control(_) => Ok(()),
        };
        if result != Err(GatewayError::TemporarilyUnavailable) || owner.is_accepting_work() {
            result?;
        }
    }
    Ok(())
}

async fn session_for(
    owner: &Arc<Shared>,
    scope: &Ingress,
    route: &Route,
    create: bool,
) -> Result<Option<Arc<LiveSession>>, GatewayError> {
    let binding = db(scope.store.conversation(route))?;
    if binding.blocked {
        return Ok(None);
    }
    let route = &binding;
    let creation_key = db(store::key("channel-session", &(&route.id, route.revision)))?;
    let session_id = match &route.session {
        Some(id) => id.clone(),
        None if !create => return Ok(None),
        None => {
            let owner = owner.clone();
            let scope = scope.clone();
            let route = route.clone();
            let key = creation_key.clone();
            let route_id = route.id.clone();
            let title = if route.is_background() {
                format!("{} background job", scope.platform())
            } else {
                format!("{} conversation", scope.platform())
            };
            let created = tokio::task::spawn_blocking(move || scope.checked_admission(|_| {
                let mut collision = false;
                let result = owner
                    .library
                    .create_background_session(&title, &key, |summary| {
                        let settings = Settings::read(&summary.directory)?;
                        if settings.channel_route.as_ref() == Some(&route_id)
                            && settings.creation_key.as_ref() == Some(&key)
                        {
                            return Ok(());
                        }
                        if !settings.source.is_empty()
                            || settings.creation_key.is_some()
                            || mercury_engine::has_conversation(&summary.directory)?
                        {
                            collision = true;
                            anyhow::bail!("Channel route collides with an existing session");
                        }
                        Settings {
                            source: "channel".into(),
                            channel_route: Some(route_id),
                            creation_key: Some(key.clone()),
                            ..Settings::default()
                        }
                        .save(&summary.directory)
                    });
                if collision {
                    db(scope.store.block_route(&route.id))?;
                    Ok(None)
                } else {
                    let summary = db(result)?;
                    db(scope.store.bind(&route, &summary.id))?;
                    Ok(Some(summary.id))
                }
            }))
            .await
            .map_err(|_| GatewayError::TemporarilyUnavailable)?;
            let Some(id) = created? else {
                return Ok(None);
            };
            id
        }
    };
    match owner.session(&session_id).await {
        Ok(session) => {
            let matches = {
                let settings = lock(&session.settings);
                settings.channel_route.as_ref() == Some(&route.id)
                    && settings.creation_key.as_ref() == Some(&creation_key)
            };
            if matches {
                Ok(Some(session))
            } else {
                db(scope.store.block_route(&route.id))?;
                Ok(None)
            }
        }
        Err(error) if error.code == 4004 => {
            db(scope.store.block_route(&route.id))?;
            Ok(None)
        }
        Err(error)
            if error.data["reason"] == "session_busy"
                || error.data["reason"] == "session_limit" =>
        {
            Ok(None)
        }
        Err(_) => Err(GatewayError::TemporarilyUnavailable),
    }
}

fn submission(route: &Route, event: &str) -> Result<String, GatewayError> {
    db(store::key("channel-input", &(&route.connection, event)))
}

fn authorized(
    scope: &Ingress,
    state: &super::runtime::State,
    work: &PendingInput,
) -> Result<bool, GatewayError> {
    if matches!(work.event.body, InboundBody::Wake) {
        let Some(target) = db(scope.store.wake_target(&scope.connection))? else { return Ok(false) };
        return Ok(scope.capabilities().wake && db(target.route(&scope.connection))?.id == work.route.id);
    }
    Ok(scope
        .route_event(&state.policy, &work.event)?
        .is_ok_and(|route| route.id == work.route.id)
        && scope.thread_source_allowed(state, &work.event.room, &work.event.sender, &work.event.id)?
        && scope.recheck_quote(state, &work.event, &work.route)?)
}

async fn advance_message(
    owner: &Arc<Shared>,
    scope: &Ingress,
    adapter: &dyn Adapter,
    work: PendingInput,
) -> Result<(), GatewayError> {
    let wake = matches!(work.event.body, InboundBody::Wake);
    let background = work.route.is_background();
    let unadmitted = matches!(work.stage.as_str(), "pending" | "admitting");
    let allowed = scope.checked(true, |state| authorized(scope, state, &work))?;
    let session = session_for(owner, scope, &work.route, allowed && unadmitted && owner.is_accepting_work()).await?;
    let native_id = submission(&work.route, &work.event.id)?;
    if !allowed {
        let withdrawn = scope.checked(true, |state| {
            if authorized(scope, state, &work)? { return Ok(false); }
            let quote_revoked = !scope.recheck_quote(state, &work.event, &work.route)?;
            // A shared conversation can release another participant's place only after a
            // policy refusal. Missing or expired transport evidence can be refreshed.
            let room = &work.event.room;
            let participant_removed = !background && !wake && room.kind == super::RoomKind::Group
                && state.policy.room_policy(room).is_some_and(|policy| !policy.per_participant)
                && scope.effective_sender(&state.policy, room, &work.event.sender)?.is_some()
                && !scope.authorize_sender(&state.policy, room, &work.event.sender)?;
            if !quote_revoked && !participant_removed { return Ok(false); }
            let reason = if quote_revoked { "quote_authorization_changed" } else { "source_authorization_changed" };
            let settled = match &session {
                Some(session) => {
                    let receipt = owner.submission_receipt(session, &native_id);
                    let unstarted = receipt.as_ref().map_or(unadmitted, |r| r["status"] == "queued");
                    (quote_revoked || unstarted) && db(owner.retire_channel_submission(session, &native_id, reason))?
                }
                None => work.route.session.is_none() && unadmitted,
            };
            if settled {
                db(scope.store.refuse_withdrawn_input(&work.route, &work.event.id, reason))?;
            }
            Ok(settled || quote_revoked)
        })?;
        if withdrawn { return Ok(()); }
    }
    let Some(session) = session else {
        return Ok(());
    };
    let receipt = match owner.submission_receipt(&session, &native_id) {
        Some(receipt) => receipt,
        None if !unadmitted => {
            db(scope.store.mark(
                &work.route,
                &work.event.id,
                "blocked",
                Some("native_receipt_missing"),
            ))?;
            return db(scope.store.block_route(&work.route.id));
        }
        None if !allowed || !owner.is_accepting_work() => return Ok(()),
        None => {
            let synthetic_message;
            let message = match &work.event.body {
                InboundBody::Message(message) => message,
                InboundBody::Wake => {
                    synthetic_message = scope.checked_admission(|state| {
                        if !authorized(scope, state, &work)? {
                            return Err(GatewayError::Forbidden);
                        }
                        let target = db(scope.store.wake_target(&scope.connection))?
                            .ok_or(GatewayError::Invalid)?;
                        db(scope.store.reserve_wake(&work.route, &work.event.id))?;
                        Ok(Message::text(target.instructions))
                    })?;
                    &synthetic_message
                }
                InboundBody::Command(Command::UseSkill { input, .. } | Command::Background { text: input }) => {
                    synthetic_message = Message::text(input);
                    &synthetic_message
                }
                _ => return Err(GatewayError::Invalid),
            };
            let attachments = match scope.checked_admission(|state| {
                if !authorized(scope, state, &work)? {
                    return Ok(None);
                }
                capture(scope, &session.dir, &work.event, &message.attachments)
                    .map(Some)
                    .map_err(|_| GatewayError::Invalid)
            }) {
                Ok(Some(files)) => files,
                Ok(None) => return Ok(()),
                Err(GatewayError::Invalid) => {
                    return db(scope.store.mark(
                        &work.route,
                        &work.event.id,
                        "done",
                        Some("invalid_attachment"),
                    ));
                }
                Err(error) => return Err(error),
            };
            let (attachments, opaque) = attachments;
            let text = if opaque && message.text.trim().is_empty() && attachments.is_empty() {
                "A file was attached.".to_owned()
            } else {
                message.text.clone()
            };
            let result = owner.submit_channel(session, text, attachments, native_id).await;
            if let Err(error) = result {
                return match error.data["reason"].as_str() {
                    Some("owner_draining") => Ok(()),
                    Some("admission_conflict") => {
                        db(scope.store.mark(
                            &work.route,
                            &work.event.id,
                            "blocked",
                            Some("native_admission_conflict"),
                        ))?;
                        db(scope.store.block_route(&work.route.id))
                    }
                    Some("provider_configuration") => db(scope.store.mark(
                        &work.route,
                        &work.event.id,
                        "pending",
                        Some("provider_configuration"),
                    )),
                    Some("queue_full") => db(scope.store.mark(
                        &work.route,
                        &work.event.id,
                        "pending",
                        Some("native_queue_full"),
                    )),
                    Some("invalid_params") => db(scope.store.mark(
                        &work.route,
                        &work.event.id,
                        "done",
                        Some("invalid_input"),
                    )),
                    _ => Err(GatewayError::TemporarilyUnavailable),
                };
            }
            return db(scope
                .store
                .mark(&work.route, &work.event.id, "admitted", None));
        }
    };

    if unadmitted {
        db(scope
            .store
            .mark(&work.route, &work.event.id, "admitted", None))?;
    }
    // Admit the next input while an earlier turn is active. The route head
    // alone may claim an execution or publish its committed reply.
    if !work.head {
        return Ok(());
    }
    match receipt["status"].as_str() {
        Some("queued") if allowed && owner.is_accepting_work() => {
            let feedback = (!background && !wake)
                .then(|| adapter.first_tool_feedback(scope.clone(), &work.event))
                .flatten();
            scope.checked(true, |state| {
                if !authorized(scope, state, &work)? {
                    return Ok(());
                }
                let context = scope.prepared_context_source(state, &work.event, &work.route)?;
                let attachments = attachment_context(scope, &work)?;
                let individual = wake || scope.authorized_identity(&state.policy, &work.event.room, &work.event.sender)?
                    .is_some_and(|(_, kind)| kind == super::ActorKind::Person);
                let resource = super::profile::resource_event_id(&work.event.id);
                let tools = individual && !resource && state.policy.room_policy(&work.event.room).is_some_and(|room| room.tools);
                let mut policy = state.policy.turn_policy(&work.event.room);
                if !individual || resource {
                    policy.prompt = None;
                    policy.skills = None;
                }
                let model_route = if background {
                    let participant = state.policy.room_policy(&work.event.room)
                        .filter(|room| room.per_participant)
                        .map(|_| work.event.sender.id.as_str());
                    db(Route::new(&scope.connection, work.event.room.clone(), participant))?.id
                } else {
                    work.route.id.clone()
                };
                let model_route_pinned = policy.model.is_some();
                let selection = if model_route_pinned { None } else {
                    db(scope.store.route_model(&model_route, &scope.model_provider_scope()?))?
                };
                let (model, provider, provider_group) = if let Some(selection) = selection {
                    let Some(provider) = selection.provider(owner) else {
                        let reason = super::channel_models::ENDPOINT_CHANGED;
                        if db(owner.retire_channel_submission(&session, &native_id, reason))? {
                            if wake {
                                let session_id = lock(&session.summary).id.clone();
                                db(scope.store.wake_activity(
                                    &scope.connection, &work.event.id, &session_id, super::WakeStatus::Error,
                                ))?;
                                db(scope.store.mark(&work.route, &work.event.id, "done", None))?;
                            } else {
                                let intent = DeliveryIntent {
                                    id: db(store::key("reply", &native_id))?,
                                    room: work.route.room.clone(),
                                    reply_anchor: work.event.reply_anchor.clone(),
                                    edit_target: None,
                                    body: DeliveryBody::Reply(Message::text(reason)),
                                };
                                db(scope.store.publish_reply(&work.route, &work.event, &intent))?;
                            }
                        }
                        return Ok(());
                    };
                    (Some(selection.model), Some(provider), selection.group)
                } else {
                    (policy.model, None, None)
                };
                let selected_skill = match &work.event.body {
                    InboundBody::Command(Command::UseSkill { skill, .. }) => Some(skill.clone()),
                    _ => None,
                };
                let approval_mode = policy.approval.map(|mode| match mode {
                    super::ApprovalPolicy::Manual => "manual",
                    super::ApprovalPolicy::Smart => "smart",
                    super::ApprovalPolicy::Off => "off",
                }.to_owned());
                db(owner.start_channel_turn(
                    session.clone(),
                    &native_id,
                    ChannelExecution {
                        tools,
                        interactive: individual && !background && scope.capabilities().interactive_prompts,
                        model,
                        provider,
                        provider_group,
                        model_route_pinned,
                        first_tool_feedback: if tools { feedback } else { None },
                        approval_context: (individual && !background && !wake && tools).then(|| super::ToolApprovalContext {
                            ingress: scope.clone(),
                            route: work.route.id.clone(),
                            room: work.event.room.clone(),
                            actor: work.event.sender.clone(),
                            session: lock(&session.summary).id.clone(),
                        }),
                        policy: mercury_engine::ChannelTurnPolicy {
                            prompt: policy.prompt,
                            approval_mode,
                            skills: policy.skills,
                            selected_skill,
                            context,
                            attachments,
                        },
                    },
                ))
            })?;
        }
        Some("started") if allowed && !background => {
            scope.checked(true, |state| {
                if !authorized(scope, state, &work)? {
                    return Ok(());
                }
                let caps = scope.capabilities();
                if wake {
                    let session_id = lock(&session.summary).id.clone();
                    let _ = scope.store.wake_activity(
                        &scope.connection, &work.event.id, &session_id, super::WakeStatus::Thinking,
                    );
                    return Ok(());
                }
                if caps.progress {
                    let reply = db(store::key("reply", &native_id))?;
                    db(scope
                        .store
                        .publish_progress(&work.route, &work.event, reply))?;
                }
                if caps.interactive_prompts && scope.authorized_identity(&state.policy, &work.event.room, &work.event.sender)?
                    .is_some_and(|(_, kind)| kind == super::ActorKind::Person)
                {
                    publish_prompts(scope, &session, &work, &receipt,
                        state.policy.turn_policy(&work.event.room).approval_reuse)?;
                }
                Ok(())
            })?;
        }
        Some("unknown") if work.stage != "uncertain" => {
            db(scope.store.mark(
                &work.route,
                &work.event.id,
                "uncertain",
                Some("execution_outcome_unknown"),
            ))?;
        }
        Some("terminal") => {
            if wake {
                let session_id = lock(&session.summary).id.clone();
                let status = if receipt["outcome"] == "complete" {
                    super::WakeStatus::Complete
                } else {
                    super::WakeStatus::Error
                };
                let _ = scope.store.wake_activity(&scope.connection, &work.event.id, &session_id, status);
                return db(scope.store.mark(&work.route, &work.event.id, "done", None));
            }
            if receipt["outcome"] == "complete" {
                let text = receipt["result"]["text"].as_str().unwrap_or_default();
                let tools = scope.checked(true, |state| {
                    Ok(scope.authorized_identity(&state.policy, &work.event.room, &work.event.sender)?
                        .is_some_and(|(_, kind)| kind == super::ActorKind::Person)
                        && state.policy.room_policy(&work.event.room).is_some_and(|policy| policy.tools))
                })?;
                let turn = {
                    let view = lock(&session.view);
                    let admission = receipt["admission_id"].as_str().unwrap_or_default();
                    view.authority.receipts.iter().rev()
                        .find(|row| row.id == admission)
                        .and_then(|row| row.turn_index)
                };
                let message = outbound_message(scope, &session.dir, text, tools, turn);
                if !message.text.trim().is_empty() || !message.attachments.is_empty() {
                    let intent = DeliveryIntent {
                        id: db(store::key("reply", &native_id))?,
                        room: work.route.room.clone(),
                        reply_anchor: work.event.reply_anchor.clone(),
                        edit_target: None,
                        body: DeliveryBody::Reply(message),
                    };
                    return scope.checked(true, |state| {
                        if !scope.recheck_quote(state, &work.event, &work.route)? {
                            return Ok(());
                        }
                        db(scope.store.publish_reply(&work.route, &work.event, &intent))
                    });
                }
            }
            let reply = db(store::key("reply", &native_id))?;
            db(scope.store.finish_without_reply(&work.route, &work.event.id, &reply))?;
        }
        _ => {}
    }
    Ok(())
}

fn publish_prompts(
    scope: &Ingress,
    session: &LiveSession,
    work: &PendingInput,
    receipt: &Value,
    reuse: Option<super::ApprovalReuse>,
) -> Result<(), GatewayError> {
    let generation = receipt["execution_generation"]
        .as_u64()
        .ok_or(GatewayError::Invalid)?;
    let prompt_list = {
        let view = lock(&session.view);
        if !view.running || view.generation != generation {
            return Ok(());
        }
        let approvals = view
            .approvals
            .iter()
            .filter(|(_, pending)| pending.tool_is_live())
            .map(|(id, pending)| {
                let command = pending.payload["command"]
                    .as_str()
                    .unwrap_or("Approve this tool call?");
                let (prompt, shortened) = super::approval_card::card(
                    command, reuse.is_some(), reuse == Some(super::ApprovalReuse::Persistent),
                    scope.capabilities().prompt_text,
                );
                (id.clone(), "approval", pending.expires_ms, pending.tool.clone(), prompt, shortened)
            });
        let clarifications = view
            .clarifications
            .iter()
            .filter(|(_, pending)| !pending.answer.is_closed())
            .map(|(id, pending)| {
                let question = pending.payload["question"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let choices =
                    serde_json::from_value(pending.payload["choices"].clone()).unwrap_or_default();
                (
                    id.clone(),
                    "clarification",
                    pending.expires_ms,
                    None,
                    Prompt::Clarification { question, choices },
                    None,
                )
            });
        approvals.chain(clarifications).collect::<Vec<_>>()
    };
    let session_id = lock(&session.summary).id.clone();
    for (request, kind, expires, tool, prompt, shortened) in prompt_list {
        let action = Action {
            id: db(store::key(
                "action",
                &(&work.route.id, &session_id, generation, &request),
            ))?,
            route: work.route.id.clone(),
            session: session_id.clone(),
            recipient: work.event.sender.id.clone(),
            generation,
            request,
            kind: kind.into(),
            expires,
            tool,
            resolved: None,
        };
        db(scope
            .store
            .prompt(&work.route, &work.event, &action, prompt, shortened.as_ref()))?;
    }
    Ok(())
}

async fn apply_cpa(
    owner: &Shared, scope: &Ingress, work: &PendingInput, args: &str, private: bool,
) -> Result<(), GatewayError> {
    let permitted = |state: &super::runtime::State| {
        Ok(authorized(scope, state, work)?
            && scope.authorize_operator(&state.policy, &work.event.room, &work.event.sender)?)
    };
    let admitted = scope.checked(true, |state| {
        if !permitted(state)? {
            commands::complete_cpa(scope, work, private, None)?;
            return Ok(false);
        }
        if db(scope.store.conversation_busy(&work.route, &work.event.id))? {
            commands::complete_cpa(scope, work, private, Some(crate::cpa_status::BUSY.into()))?;
            return Ok(false);
        }
        Ok(true)
    })?;
    if !admitted {
        return Ok(());
    }
    let output = owner.cpa_report(args).await.unwrap_or_else(|error| error.to_string());
    scope.checked(true, |state| {
        commands::complete_cpa(scope, work, private, permitted(state)?.then_some(output))
    })
}

async fn apply_command(
    owner: &Arc<Shared>,
    scope: &Ingress,
    work: &PendingInput,
    command: &Command,
) -> Result<(), GatewayError> {
    if command.uses_profile_model() {
        return commands::apply_profile_model(owner, scope, work, command).await;
    }
    let session = if matches!(command, Command::Queue) {
        session_for(owner, scope, &work.route, false).await?
    } else { None };
    scope.checked_admission(|state| commands::execute(
        scope, work, command, session.as_deref(),
        authorized(scope, state, work)? && match command {
            Command::SelectModel { model } => state.policy.turn_policy(&work.event.room).model
                .is_none_or(|owner_model| owner_model == *model),
            _ => true,
        },
        scope.authorize_operator(&state.policy, &work.event.room, &work.event.sender)?,
        state.policy.spoken_reply_default(&work.event.room),
    ))
}

async fn apply_control(
    owner: &Arc<Shared>,
    scope: &Ingress,
    work: &PendingInput,
    control: &Control,
) -> Result<(), GatewayError> {
    let session = session_for(owner, scope, &work.route, false).await?;
    let apply = |state: &super::runtime::State| {
        if !authorized(scope, state, work)? {
            return finish_control(scope, work, "forbidden");
        }
        let operator = scope.authorize_operator(&state.policy, &work.event.room, &work.event.sender)?;
        if let Control::ReplaceQueued { event_id, text } = control {
            let Some((stage, target)) = db(scope.store.input(&work.route, event_id))? else {
                return finish_control(scope, work, "stale");
            };
            if !operator && target.sender.id != work.event.sender.id {
                return finish_control(scope, work, "forbidden");
            }
            if let Some(session) = &session
                && let Some(receipt) =
                    owner.submission_receipt(session, &submission(&work.route, event_id)?)
                && let Some(id) = receipt["admission_id"].as_str()
            {
                return finish_control(
                    scope,
                    work,
                    outcome(owner.replace_queued(session, id, text))?,
                );
            }
            if stage == "pending" && scope.route_event(&state.policy, &target)?.is_ok() {
                // The durable input will get its native admission before a
                // queued edit is applied on the next pass.
                return Ok(());
            }
            return finish_control(scope, work, "stale");
        }
        let Some(session) = &session else {
            return finish_control(scope, work, "stale");
        };
        if let Control::Respond {
            action_id,
            response,
        } = control
        {
            return apply_response(owner, session, scope, state, work, operator, action_id, response);
        }
        if !operator {
            return finish_control(scope, work, "forbidden");
        }
        let result = match control {
            Control::Interrupt {
                execution_generation,
            } => owner.interrupt_generation(session, *execution_generation),
            Control::Steer {
                execution_generation,
                text,
            }
            | Control::Redirect {
                execution_generation,
                text,
            } => {
                let id = db(store::key(
                    "channel-control",
                    &(&work.route.connection, &work.event.id),
                ))?;
                owner.correct_turn(
                    session,
                    *execution_generation,
                    text,
                    matches!(control, Control::Redirect { .. }),
                    Some(&id),
                )
            }
            Control::ReplaceQueued { .. } | Control::Respond { .. } => {
                unreachable!("handled above")
            }
        };
        finish_control(scope, work, outcome(result)?)
    };
    if matches!(control, Control::Respond { .. }) {
        scope.checked(true, apply)
    } else {
        scope.checked_admission(apply)
    }
}

fn apply_response(
    owner: &Shared,
    session: &LiveSession,
    scope: &Ingress,
    state: &super::runtime::State,
    work: &PendingInput,
    operator: bool,
    action_id: &str,
    response: &Response,
) -> Result<(), GatewayError> {
    let Some(action) = db(scope.store.action(&work.route, action_id))? else {
        return finish_control(scope, work, "stale");
    };
    let clarification = matches!(response, Response::Clarify(_));
    if action.session != lock(&session.summary).id
        || action.route != work.route.id
        || action.recipient != work.event.sender.id
        || clarification != (action.kind == "clarification")
        || (!clarification && !operator)
    {
        return finish_control(scope, work, "forbidden");
    }
    if action.resolved.is_some() || action.expires <= chrono::Utc::now().timestamp_millis() {
        return finish_closed_response(scope, work, &action);
    }
    if !response_permitted(scope, state, work, &action.id, response)? {
        return finish_control(scope, work, "forbidden");
    }
    let reusable = matches!(response, Response::ApproveForSession | Response::ApprovePersistently);
    if reusable && action.tool.is_none() {
        return finish_control(scope, work, "forbidden");
    }
    let result = outcome(owner.answer_prompt_checked(
        session,
        &action.request,
        action.generation,
        response,
        None,
        // The adapter already proved this response belongs to the operator.
        &crate::permissions::EffectActor::operator(None),
        || {
            scope.store.claim_action(
                &work.route,
                &work.event.id,
                &action,
                response,
                scope.capabilities().effects.durable_presentation,
            ).map_err(crate::RpcError::internal)
        },
    ))?;
    if result != "applied" {
        let expired = action.expires <= chrono::Utc::now().timestamp_millis();
        return finish_control(scope, work, if expired { "expired" } else { result });
    }
    // The engine can time out while the channel claims the card. Publish
    // success and reusable authority together, only after native delivery.
    db(scope.store.write(|tx| {
        if reusable {
            let policy = store::key("approval-policy", &(&state.policy, state.revision, scope.installation()))?;
            super::approvals::record(tx, &work.route, &action, response, &policy)?;
        }
        record_control(tx, work, "applied")
    }))
}

fn finish_closed_response(scope: &Ingress, work: &PendingInput, action: &Action) -> Result<(), GatewayError> {
    db(scope.store.write(|tx| {
        let claimed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM messaging_ingress
             WHERE route=?1 AND event=?2 AND reason='approval_claimed')",
            [&work.route.id, &work.event.id], |row| row.get(0),
        )?;
        let result = if claimed {
            "already_claimed"
        } else if action.expires <= chrono::Utc::now().timestamp_millis() {
            "expired"
        } else {
            "stale"
        };
        record_control(tx, work, result)
    }))
}

/// Room policy allows the answer's reach, and an approval needs its whole command shown.
fn response_permitted(
    scope: &Ingress, state: &super::runtime::State, work: &PendingInput, action: &str, response: &Response,
) -> Result<bool, GatewayError> {
    Ok(super::approvals::permits(response, state.policy.turn_policy(&work.event.room).approval_reuse)
        && db(scope.store.read(|db| super::approval_card::permits(db, action, response)))?)
}

fn outcome(result: crate::RpcResult) -> Result<&'static str, GatewayError> {
    match result {
        Ok(_) => Ok("applied"),
        Err(error) if error.code == -32603 => Err(GatewayError::TemporarilyUnavailable),
        Err(_) => Ok("stale"),
    }
}

fn finish_control(scope: &Ingress, work: &PendingInput, result: &str) -> Result<(), GatewayError> {
    db(scope.store.write(|tx| record_control(tx, work, result)))
}

fn record_control(tx: &rusqlite::Transaction<'_>, work: &PendingInput, result: &str) -> anyhow::Result<()> {
    let outcome = match result {
        "applied" => super::InvocationOutcome::Applied,
        "already_claimed" => super::InvocationOutcome::AlreadyClaimed,
        "expired" => super::InvocationOutcome::Expired,
        "forbidden" => super::InvocationOutcome::Forbidden,
        _ => super::InvocationOutcome::Stale,
    };
    super::commands::record_invocation(tx, &work.route, &work.event.id, &work.event.sender.id, outcome)?;
    store::set_input(tx, &work.route, &work.event.id, "done", Some(result))
}

fn capture(
    scope: &Ingress,
    session: &Path,
    event: &InboundEvent,
    refs: &[AttachmentRef],
) -> anyhow::Result<(Vec<Attachment>, bool)> {
    let media = scope.store.read(|db| super::media::input_media(db, &scope.connection, event, refs))?
        .ok_or_else(|| anyhow::anyhow!("Attachment source is not available"))?;
    let mut files = Vec::new();
    let mut opaque = false;
    for entry in media {
        if entry.preview {
            let bytes = scope.store.attachment(&scope.connection, &entry.file)?;
            files.push(Attachment::capture_bytes(session, entry.file.name, &bytes)?);
        } else {
            opaque = true;
        }
    }
    Ok((files, opaque))
}

fn attachment_context(
    scope: &Ingress,
    work: &PendingInput,
) -> Result<Option<mercury_engine::ChannelAttachments>, GatewayError> {
    let InboundBody::Message(message) = &work.event.body else { return Ok(None) };
    if message.attachments.is_empty() {
        return Ok(None);
    }
    let media = db(scope.store.read(|tx| {
        super::media::input_media(tx, &scope.connection, &work.event, &message.attachments)
    }))?.ok_or(GatewayError::Forbidden)?;
    let mut files = Vec::new();
    let mut refs = std::collections::BTreeMap::new();
    for (index, entry) in media.into_iter().enumerate() {
        if !entry.preview {
            let id = db(store::key("input-attachment", &(&scope.connection, &work.event.id, index)))?;
            files.push(mercury_engine::ChannelAttachment {
                id: id.clone(),
                filename: entry.file.name.clone(),
                bytes: entry.size,
            });
            refs.insert(id, entry.file);
        }
    }
    if files.is_empty() {
        return Ok(None);
    }

    let work = Arc::new(work.clone());
    let (check_scope, check_work) = (scope.clone(), work.clone());
    let recheck = Arc::new(move || check_scope.checked(true, |state| {
        if !authorized(&check_scope, state, &check_work)? {
            return Err(GatewayError::Forbidden);
        }
        Ok(())
    }).map_err(Into::into));
    let reader = scope.clone();
    let read = Arc::new(move |id: &str, offset, limit| -> anyhow::Result<Vec<u8>> {
        let reference = refs.get(id).ok_or(GatewayError::Forbidden)?;
        anyhow::ensure!(limit > 0 && limit <= mercury_engine::MAX_CHANNEL_ATTACHMENT_READ,
            "Invalid attachment range");
        Ok(reader.checked(true, |state| {
            if !authorized(&reader, state, &work)?
                || !state.policy.room_policy(&work.event.room).is_some_and(|room| room.tools)
                || !reader.authorized_identity(&state.policy, &work.event.room, &work.event.sender)?
                    .is_some_and(|(_, kind)| kind == super::ActorKind::Person)
            {
                return Err(GatewayError::Forbidden);
            }
            db(reader.store.read(|tx| {
                super::media::read_input_artifact(tx, &reader.connection, &work.event, reference, offset, limit)
            }))?.ok_or(GatewayError::Forbidden)
        })?)
    });
    Ok(Some(mercury_engine::ChannelAttachments { files, recheck, read }))
}

fn outbound_message(scope: &Ingress, session: &Path, text: &str, tools: bool, turn: Option<usize>) -> Message {
    let mut message = Message::text("");
    let mut refused = false;
    let mut requests = 0;
    for line in text.lines() {
        if let Some(path) = line.trim().strip_prefix("MEDIA:") {
            requests += 1;
            if tools
                && scope.capabilities().attachments
                && requests <= mercury_engine::MAX_ATTACHMENTS
                && let Some(file) = reply_file(scope, &session.join("workspace"), path.trim())
            {
                attach_once(&mut message, file);
            } else {
                refused = true;
            }
        } else {
            if !message.text.is_empty() {
                message.text.push('\n');
            }
            message.text.push_str(line);
        }
    }
    if refused {
        if !message.text.is_empty() {
            message.text.push('\n');
        }
        message.text.push_str("One or more reply files could not be sent.");
    }
    if tools && scope.capabilities().attachments {
        deliver_tool_media(scope, session, turn, &mut message);
    }
    message
}

/// One reply names a file once. A path repeated in the reply, a second spelling of it, or the
/// media a tool already produced and the reply names again would otherwise deliver the same file
/// twice and spend two of the eight attachment slots on one copy. Attachments are addressed by
/// their content, so the same bytes are one attachment however the reply reached them.
fn attach_once(message: &mut Message, file: AttachmentRef) {
    if !message.attachments.iter().any(|sent| sent.id() == file.id()) {
        message.attachments.push(file);
    }
}

/// Generated images and spoken audio from the originating turn's media-tool results join the
/// reply as attachments, next to any `MEDIA:` file. Only the turn named by the receipt is read,
/// never the newest turn, so a delayed or retried reply cannot deliver another turn's media.
fn deliver_tool_media(scope: &Ingress, session: &Path, turn: Option<usize>, message: &mut Message) {
    let room = mercury_engine::MAX_ATTACHMENTS.saturating_sub(message.attachments.len());
    for (name, _mime, bytes) in turn_tool_media(session, turn, room) {
        if let Ok(reference) = scope.store.put_attachment(&scope.connection, name, &bytes) {
            attach_once(message, reference);
        }
    }
}

/// The image and audio bytes the given turn's media tools produced, bounded by `limit`.
fn turn_tool_media(session: &Path, turn: Option<usize>, limit: usize) -> Vec<(String, String, Vec<u8>)> {
    let mut media = Vec::new();
    let Some(index) = turn.filter(|_| limit > 0) else { return media };
    let Ok(history) = mercury_engine::read_history(session) else { return media };
    let Some(turn) = history.turns.get(index) else { return media };
    for entry in &turn.entries {
        let mercury_engine::Entry::Tool { name, content: Some(content), .. } = entry else { continue };
        if !mercury_engine::media_tools::delivers_media(name) {
            continue;
        }
        for attachment in content.attachments() {
            if media.len() >= limit {
                return media;
            }
            if !(attachment.media_type.starts_with("image/") || attachment.media_type.starts_with("audio/")) {
                continue;
            }
            if let Ok(bytes) = attachment.tool_media(session) {
                media.push((attachment.name.clone(), attachment.media_type.clone(), bytes));
            }
        }
    }
    media
}

fn reply_file(scope: &Ingress, workspace: &Path, path: &str) -> Option<AttachmentRef> {
    let (name, bytes) = mercury_engine::ChannelAttachments::reply_snapshot(workspace, path)?;
    scope
        .store
        .put_attachment(&scope.connection, name, &bytes)
        .ok()
}
