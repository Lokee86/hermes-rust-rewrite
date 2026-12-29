use super::{Event, Sender, ToolCall, TurnCorrection, denial_result, hosted_effects, plugin_tools::Tool,
    request_approval, settings::ProfileSettings};
use anyhow::{Context, Result};
use async_channel::Receiver;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

pub(super) async fn receive(receiver: Option<&Receiver<TurnCorrection>>) -> TurnCorrection {
    if let Some(receiver) = receiver
        && let Ok(input) = receiver.recv().await
    {
        return input;
    }
    std::future::pending().await
}

pub(super) fn clarification_spec() -> Value {
    json!({"type":"function","function":{
        "name":"clarify","description":"Ask the user a question before continuing this turn.",
        "parameters":{"type":"object","properties":{
            "question":{"type":"string"},
            "choices":{"type":"array","items":{"type":"string"}}
        },"required":["question"]}
    }})
}

#[derive(Deserialize)]
struct Question {
    question: String,
    #[serde(default)]
    choices: Vec<String>,
}

pub(super) async fn clarify(
    call: &ToolCall,
    events: &Sender<Event>,
    timeout: u64,
) -> Result<(bool, String)> {
    let Ok(question) = serde_json::from_str::<Question>(&call.arguments) else {
        return Ok((
            false,
            json!({"error":"Expected a question and optional choices"}).to_string(),
        ));
    };
    if question.question.trim().is_empty()
        || question.question.len() > 8192
        || question.choices.len() > 12
        || question
            .choices
            .iter()
            .any(|s| s.trim().is_empty() || s.len() > 1024)
    {
        return Ok((
            false,
            json!({"error":"The clarification is too large or empty"}).to_string(),
        ));
    }
    let (answer, response) = async_channel::bounded(1);
    events
        .send(Event::Clarification {
            question: question.question,
            choices: question.choices,
            answer,
        })
        .await
        .context("Conversation window closed")?;
    match tokio::time::timeout(Duration::from_secs(timeout), response.recv()).await {
        Ok(Ok(answer)) => Ok((true, json!({"answer":answer}).to_string())),
        _ => Ok((false, json!({"error":"Clarification expired"}).to_string())),
    }
}

pub(super) async fn invoke_plugin(tool: &dyn Tool, call: &ToolCall, events: &Sender<Event>,
    settings: &ProfileSettings, profile: &Path, session: Option<&str>,
    media: &mut Option<Value>) -> Result<(bool, String)> {
    let args = match serde_json::from_str(&call.arguments) {
        Ok(args @ Value::Object(_)) => args,
        _ => return Ok((false, json!({"error":"Tool arguments must be a JSON object"}).to_string())),
    };
    let scope = tool.access(&args)
        .map(|access| super::machine_access::Scope::new(access.machine, session.unwrap_or_default(), access.action));
    let mut standing = false;
    if let Some(scope) = &scope {
        // A person holding the target refuses before anyone is asked a question.
        if super::machine_access::hold(profile, &scope.machine)?.is_some() {
            return Ok((false, json!({"error": format!("A person holds control of {}", scope.machine)}).to_string()));
        }
        standing = super::machine_access::allowed(profile, scope)?;
        // The profile's unattended policy answers for the person: a standing grant for the
        // session takes the place of asking for one call.
        if !standing && tool.unattended(profile) {
            super::machine_access::allow_session(profile, scope)?;
            standing = true;
        }
    }
    if !standing
        && settings.needs_approval(&call.name, tool.mutates(&args), false)
        && !request_approval(call.clone(), events, settings.approval_timeout).await?
    {
        return Ok((false, denial_result().to_string()));
    }
    if let Some(scope) = &scope {
        // The answered approval (or the policy that needed none) is the person's decision: bound
        // to this machine, profile, session and action for this one call.
        if !standing {
            super::machine_access::allow_once(profile, scope)?;
        }
    }
    let _effect = hosted_effects::enter()?;
    let value = tool.invoke(&args, profile, session)
        .unwrap_or_else(|error| json!({"error": format!("{error:#}")}));
    if super::tool_media::has_media(&value) {
        *media = Some(value);
        return Ok((true, String::new()));
    }
    Ok((true, value.to_string()))
}
