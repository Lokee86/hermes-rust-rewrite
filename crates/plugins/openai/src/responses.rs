//! Responses shares Chat's input validation, profile route and native admission.
use super::*;
use serde_json::Map;

pub(super) async fn create(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Reply {
    let body = completion_body(body)?;
    let (input, mode, stream) = parse(&headers, &body)?;
    let mut ticket = service.begin(caller, mode, input).await?;
    if stream {
        return stream::serve(Protocol::Responses, ticket, false).await;
    }
    let state = match mode {
        Mode::Background => ticket.next_snapshot().await?,
        _ => ticket.wait().await?,
    };
    reply(&ticket, &state)
}

pub(super) async fn retrieve(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    RoutePath(id): RoutePath<String>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Reply {
    let mut ticket = service.retrieve(caller, &id).await?;
    match query.as_deref() {
        Some("stream=true") => return stream::serve(Protocol::Responses, ticket, false).await,
        None | Some("" | "stream=false") => {}
        _ => return Err(unsupported("query")),
    }
    let state = ticket.next_snapshot().await?;
    reply(&ticket, &state)
}

pub(super) async fn cancel(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    RoutePath(id): RoutePath<String>,
) -> Reply {
    let mut ticket = service.retrieve(caller, &id).await?;
    ticket.cancel().await?;
    let state = ticket.wait().await?;
    reply(&ticket, &state)
}

fn reply(ticket: &Ticket, state: &Value) -> Reply {
    let response = wire::response(&wire::metadata(ticket), state, false);
    with_session(ticket.session_id(), Json(response).into_response())
}

fn unsupported(param: &str) -> ApiError {
    ApiError::coded(
        StatusCode::BAD_REQUEST,
        "Unsupported Responses parameter or input",
        "invalid_request_error",
        "unsupported_parameter",
        Some(param),
    )
}

fn parse(headers: &HeaderMap, body: &Value) -> Result<(Submission, Mode, bool), ApiError> {
    let object = body
        .as_object()
        .ok_or_else(|| ApiError::invalid("Expected a JSON object", None))?;
    for (key, value) in object.iter().filter(|(_, v)| !v.is_null()) {
        match key.as_str() {
            "previous_response_id" => {
                return Err(ApiError::coded(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "previous_response_id continuation and branching are unsupported; return {SESSION_HEADER} from the first response with only the next user input"
                    ),
                    "invalid_request_error",
                    "unsupported_parameter",
                    Some("previous_response_id"),
                ));
            }
            "input" | "instructions" | "model" => {}
            "stream" | "background" if value.is_boolean() => {}
            "store" if value == true => {}
            "tools" if value.as_array().is_some_and(Vec::is_empty) => {}
            "text" if value == &json!({"format":{"type":"text"}}) => {}
            _ => return Err(unsupported(&key.chars().take(64).collect::<String>())),
        }
    }
    let mode = if body["background"] == true {
        Mode::Background
    } else {
        Mode::Response
    };
    let mut messages = Vec::new();
    if !body["instructions"].is_null() {
        let text = body["instructions"]
            .as_str()
            .ok_or_else(|| unsupported("instructions"))?;
        messages.push(json!({"role":"system","content":text}));
    }
    match &body["input"] {
        Value::String(text) => messages.push(json!({"role":"user","content":text})),
        Value::Array(items) => {
            for item in items {
                messages.push(message(item)?);
            }
        }
        _ => return Err(unsupported("input")),
    }
    let mut chat = Map::new();
    chat.insert("model".into(), body["model"].clone());
    chat.insert("messages".into(), Value::Array(messages));
    let input = submission(headers, &chat)?;
    if input.session.is_some() && !input.history.is_empty() {
        return Err(unsupported("input"));
    }
    Ok((input, mode, body["stream"] == true))
}

fn message(item: &Value) -> Result<Value, ApiError> {
    let fields = item.as_object().ok_or_else(|| unsupported("input"))?;
    if fields
        .keys()
        .any(|key| !matches!(key.as_str(), "type" | "role" | "content"))
        || !(item["type"].is_null() || item["type"] == "message")
    {
        return Err(unsupported("input"));
    }
    let role = match item["role"].as_str() {
        Some("developer") => "system",
        Some(role @ ("user" | "assistant" | "system")) => role,
        _ => return Err(unsupported("input.role")),
    };
    let content = match &item["content"] {
        Value::String(text) => json!(text),
        Value::Array(parts) => Value::Array(parts.iter().map(part).collect::<Result<_, _>>()?),
        _ => return Err(unsupported("input.content")),
    };
    Ok(json!({"role":role, "content":content}))
}

fn part(part: &Value) -> Result<Value, ApiError> {
    let fields = part
        .as_object()
        .ok_or_else(|| unsupported("input.content"))?;
    match part["type"].as_str() {
        Some("input_text" | "output_text") if fields.len() == 2 && part["text"].is_string() => {
            Ok(json!({"type":"text", "text":part["text"]}))
        }
        Some("input_image")
            if fields
                .keys()
                .all(|k| matches!(k.as_str(), "type" | "image_url" | "detail")) =>
        {
            let mut image = json!({"url":part["image_url"]});
            if let Some(detail) = fields.get("detail") {
                image["detail"] = detail.clone();
            }
            Ok(json!({"type":"image_url","image_url":image}))
        }
        _ => Err(unsupported("input.content")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_defaults_and_history_reach_the_same_native_submission() {
        let body = json!({
            "instructions":"Be brief", "stream":true, "background":false,
            "store":true, "tools":[], "text":{"format":{"type":"text"}}, "metadata":null,
            "input":[
                {"role":"developer","content":"Use metric"},
                {"role":"user","content":"old"},
                {"role":"assistant","content":[{"type":"output_text","text":"reply"}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"new"}]}
            ]
        });
        let mut headers = HeaderMap::new();
        let (input, mode, stream) = parse(&headers, &body).unwrap();
        assert!(mode == Mode::Response && stream);
        assert!(input.prompt.contains("Be brief"));
        assert!(input.prompt.contains("Use metric"));
        assert!(input.prompt.ends_with("new"));
        assert_eq!(input.history, vec![("old".into(), vec![], "reply".into())]);
        headers.insert(SESSION_HEADER, "chat".parse().unwrap());
        assert_eq!(
            parse(&headers, &body).err().unwrap().param.as_deref(),
            Some("input")
        );
        let (input, mode, stream) =
            parse(&headers, &json!({"input":"next","background":true})).unwrap();
        assert_eq!(input.prompt, "next");
        assert_eq!(input.session.as_deref(), Some("chat"));
        assert!(mode == Mode::Background && !stream);
    }

    #[test]
    fn response_id_continuation_always_names_the_supported_session_header_alternative() {
        let mut headers = HeaderMap::new();
        for header in [None, Some("existing-chat")] {
            if let Some(value) = header {
                headers.insert(SESSION_HEADER, value.parse().unwrap());
            }
            for id in [
                json!("resp_known"),
                json!("resp_unknown"),
                json!(""),
                json!(42),
            ] {
                let error = parse(
                    &headers,
                    &json!({"input":"next", "previous_response_id":id}),
                )
                .err()
                .unwrap();
                assert_eq!(error.status, StatusCode::BAD_REQUEST);
                assert_eq!(error.code.as_deref(), Some("unsupported_parameter"));
                assert_eq!(error.param.as_deref(), Some("previous_response_id"));
                assert!(error.message.contains(SESSION_HEADER));
            }
        }
        let (input, _, _) = parse(
            &headers,
            &json!({"input":"next", "previous_response_id":null}),
        )
        .unwrap();
        assert_eq!(input.session.as_deref(), Some("existing-chat"));
    }

    #[test]
    fn messages_reject_unmapped_fields_and_content_before_admission() {
        for item in [
            json!({"type":"function_call","role":"user","content":"x"}),
            json!({"type":"message","role":"user","content":"x","extra":1}),
            json!({"role":"tool","content":"x"}),
            json!({"role":"user","content":true}),
        ] {
            assert!(message(&item).is_err(), "{item}");
        }
        let data = "data:image/png;base64,iVBORw0KGgo=";
        assert_eq!(
            part(&json!({"type":"input_image","image_url":data,"detail":"low"})).unwrap(),
            json!({"type":"image_url","image_url":{"url":data,"detail":"low"}})
        );
        for item in [
            json!({"type":"input_text","text":1}),
            json!({"type":"input_text","text":"x","extra":1}),
            json!({"type":"input_image","image_url":data,"file_id":"file"}),
        ] {
            assert_eq!(
                part(&item).unwrap_err().param.as_deref(),
                Some("input.content")
            );
        }
    }
}
