//! MCP binary results are conversation-owned snapshots. The transcript contains their
//! descriptions, while a request to a compatible provider reads the verified bytes.
use crate::{Attachment, settings::ProfileSettings};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolBlock {
    Text { text: String },
    Media { file: Attachment },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolContent {
    blocks: Vec<ToolBlock>,
    #[serde(default)]
    is_error: bool,
}

fn binary(block: &Value) -> Option<(&str, &Value)> {
    match block["type"].as_str()? {
        "image" | "audio" => Some((block["mimeType"].as_str().unwrap_or(""), &block["data"])),
        "resource" if block["resource"].get("blob").is_some() => Some((
            block["resource"]["mimeType"].as_str().unwrap_or(""),
            &block["resource"]["blob"],
        )),
        _ => None,
    }
}

pub(crate) fn has_media(value: &Value) -> bool {
    value["content"]
        .as_array()
        .is_some_and(|blocks| blocks.iter().any(|b| binary(b).is_some()))
}

impl ToolContent {
    pub(crate) fn has_image(&self) -> bool {
        self.blocks.iter().any(|block| matches!(block, ToolBlock::Media { file } if file.media_type.starts_with("image/")))
    }

    pub(crate) fn capture(
        value: &Value,
        session: &Path,
        settings: &ProfileSettings,
    ) -> Result<(String, Self)> {
        let input = value["content"]
            .as_array()
            .context("Missing MCP result content")?;
        let structured = value
            .get("structuredContent")
            .map(|v| json!({"type":"text","text":v.to_string()}));
        let mut blocks = Vec::new();
        let mut files = Vec::new();
        let mut remaining = settings.tool_output_bytes;
        let mut descriptions = Vec::new();
        for block in input.iter().chain(structured.iter()) {
            if let Some((mime, data)) = binary(block) {
                let mime = match mime {
                    "audio/x-wav" | "audio/wave" => "audio/wav",
                    "audio/mp3" => "audio/mpeg",
                    mime => mime,
                };
                ensure!(
                    files.len() < crate::attachment::MAX_ATTACHMENTS,
                    "Too many tool attachments"
                );
                let bytes = STANDARD.decode(data.as_str().context("Missing tool media data")?)?;
                let file = Attachment::capture_tool_media(session, mime, &bytes)?;
                descriptions.push(format!("[{} attachment]", file.media_type));
                files.push(file.clone());
                blocks.push(ToolBlock::Media { file });
            } else if remaining > 0 {
                let text = block["text"]
                    .as_str()
                    .or_else(|| block["resource"]["text"].as_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| block.to_string());
                let mut kept = String::new();
                for (i, line) in text
                    .split('\n')
                    .take(settings.tool_output_lines)
                    .enumerate()
                {
                    if i > 0 && remaining > 0 {
                        kept.push('\n');
                        remaining -= 1;
                    }
                    for c in line.chars().take(settings.tool_output_line_length) {
                        if c.len_utf8() > remaining {
                            break;
                        }
                        kept.push(c);
                        remaining -= c.len_utf8();
                    }
                    if remaining == 0 {
                        break;
                    }
                }
                if !kept.is_empty() {
                    descriptions.push(kept.clone());
                    blocks.push(ToolBlock::Text { text: kept });
                }
            }
        }
        Attachment::validate_set(&files)?;
        let is_error = value["isError"] == true;
        let summary = json!({"content":descriptions,"isError":is_error}).to_string();
        Ok((
            settings.bound_tool_result(summary),
            Self { blocks, is_error },
        ))
    }

    pub fn attachments(&self) -> impl Iterator<Item = &Attachment> {
        self.blocks.iter().filter_map(|block| match block {
            ToolBlock::Media { file } => Some(file),
            ToolBlock::Text { .. } => None,
        })
    }

    pub(crate) fn parts(&self, session: &Path) -> Result<Value> {
        Attachment::validate_group(self.attachments())?;
        let mut parts = Vec::new();
        for block in &self.blocks {
            match block {
                ToolBlock::Text { text } => parts.push(json!({"type":"text","text":text})),
                ToolBlock::Media { file } => {
                    let data = STANDARD.encode(file.tool_data(session)?);
                    parts.push(
                        json!({"type":"media","mime":file.media_type,"name":file.name,"data":data}),
                    );
                }
            }
        }
        Ok(json!({"parts":parts,"is_error":self.is_error}))
    }

    pub(crate) fn estimated_tokens(&self) -> usize {
        self.blocks
            .iter()
            .map(|b| match b {
                ToolBlock::Text { text } => text.len().div_ceil(4),
                ToolBlock::Media { file } if file.media_type.starts_with("image/") => 1600,
                ToolBlock::Media { file } => file.byte_len().div_ceil(4),
            })
            .sum()
    }
}

pub(crate) fn legacy_parts(name: &str, result: &str, session: &Path) -> Option<Result<(String, Value)>> {
    if !name.contains("__") {
        return None;
    }
    if !result.contains("\"mimeType\"") {
        return None;
    }
    let mut value: Value = serde_json::from_str(result).ok()?;
    let truncated = value["truncated"] == true;
    let raw = if truncated { value.get_mut("result")? } else { &mut value };
    if !has_media(raw) {
        return None;
    }
    if truncated {
        raw["content"].as_array_mut()?.insert(0, json!({"type":"text","text":"The saved tool result was truncated."}));
    }
    let replay = |raw: &Value| -> Result<_> {
        let (summary, content) = ToolContent::capture(raw, session, &ProfileSettings::default())?;
        Ok((summary, content.parts(session)?))
    };
    // A clipped attachment must not hide the rest of the result or be replayed as text.
    Some(replay(raw).or_else(|_| {
        let mut text = vec![json!({"type":"text","text":"The saved tool attachment is unavailable."})];
        for block in raw["content"].as_array().into_iter().flatten() {
            if binary(block).is_none()
                && let Some(caption) = block["text"].as_str().or_else(|| block["resource"]["text"].as_str())
            {
                text.push(json!({"type":"text","text":caption}));
            }
        }
        raw["content"] = Value::Array(text);
        raw["isError"] = Value::Bool(true);
        replay(raw)
    }))
}

fn text_part(value: &str, protocol: crate::provider::Protocol) -> Value {
    match protocol {
        crate::provider::Protocol::Responses => json!({"type":"input_text","text":value}),
        _ => json!({"type":"text","text":value}),
    }
}

fn convert_media_part(part: &Value, protocol: crate::provider::Protocol) -> Value {
    use crate::provider::Protocol;
    let mime = part["mime"].as_str().unwrap_or_default();
    let data = &part["data"];
    let url = || format!("data:{mime};base64,{}", data.as_str().unwrap_or_default());
    match (protocol, mime) {
        (Protocol::OpenAi, mime) if mime.starts_with("image/") => {
            json!({"type":"image_url","image_url":{"url":url()}})
        }
        (Protocol::OpenAi, "audio/wav" | "audio/mpeg") => {
            json!({"type":"input_audio","input_audio":{
        "format":if mime=="audio/wav" {"wav"} else {"mp3"},"data":data}})
        }
        (Protocol::OpenAi, "application/pdf") => {
            json!({"type":"file","file":{"filename":part["name"],"file_data":url()}})
        }
        (Protocol::Responses, mime) if mime.starts_with("image/") => {
            json!({"type":"input_image","image_url":url()})
        }
        (Protocol::Responses, "application/pdf") => {
            json!({"type":"input_file","filename":part["name"],"file_data":url()})
        }
        (Protocol::Anthropic, mime)
            if mime.starts_with("image/") || mime == "application/pdf" =>
        {
            json!({
                "type":if mime=="application/pdf" {"document"} else {"image"},
                "source":{"type":"base64","media_type":mime,"data":data}
            })
        }
        _ => text_part(
            &format!("The tool returned a {mime} attachment that this protocol cannot receive."),
            protocol,
        ),
    }
}

pub(crate) fn provider_parts(content: &Value, protocol: crate::provider::Protocol) -> Vec<Value> {
    content["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|part| {
            if part["type"] == "text" {
                text_part(part["text"].as_str().unwrap_or_default(), protocol)
            } else {
                convert_media_part(part, protocol)
            }
        })
        .collect()
}

pub(crate) fn chat_messages(messages: Vec<Value>) -> Vec<Value> {
    let mut result = Vec::with_capacity(messages.len());
    let mut attachments = Vec::new();
    for mut message in messages {
        if message["role"] != "tool" {
            // Every outstanding call needs its tool response before a user media message.
            result.append(&mut attachments);
        } else if let Some(content) = message
            .as_object_mut()
            .and_then(|object| object.remove("tool_media"))
        {
            let media: Vec<Value> = content["parts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|part| part["type"] != "text")
                .map(|part| convert_media_part(part, crate::provider::Protocol::OpenAi))
                .collect();
            if !media.is_empty() {
                let id = message["tool_call_id"].as_str().unwrap_or_default();
                let mut parts =
                    vec![json!({"type":"text","text":format!("Media returned by tool call {id}.")})];
                parts.extend(media);
                attachments.push(json!({"role":"user","content":parts}));
            }
        }
        result.push(message);
    }
    result.append(&mut attachments);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Protocol;

    #[test]
    fn tool_audio_and_documents_survive_text_limits_and_keep_their_call_identity() {
        let home = tempfile::tempdir().unwrap();
        let mut wav = b"RIFF\0\0\0\0WAVE".to_vec();
        wav.extend_from_slice(&[1; 1024]);
        let pdf = b"%PDF-1.7\nfixture";
        let raw = json!({"content":[{"type":"audio","mimeType":"audio/wav","data":STANDARD.encode(&wav)},
            {"type":"resource","resource":{"uri":"file:///fixture.pdf","mimeType":"application/pdf","blob":STANDARD.encode(pdf)}}]});
        let settings = ProfileSettings {
            tool_output_bytes: 512,
            tool_output_line_length: 32,
            ..Default::default()
        };
        let (text, saved) = ToolContent::capture(&raw, home.path(), &settings).unwrap();
        assert!(!text.contains(&STANDARD.encode(&wav)));
        assert!(!saved.has_image());
        let data = saved.parts(home.path()).unwrap();
        assert!(crate::provider::messages_have_pdf(&[json!({"role":"tool","tool_media":data})]));
        let chat = chat_messages(vec![
            json!({"role":"tool","tool_call_id":"one","content":text,"tool_media":data}),
            json!({"role":"tool","tool_call_id":"two","content":"another result"}),
        ]);
        assert_eq!(chat[1]["tool_call_id"], "two");
        assert_eq!(
            chat[2]["content"][1]["input_audio"]["data"],
            STANDARD.encode(&wav)
        );
        assert_eq!(chat[2]["content"][2]["file"]["filename"], "tool-result.pdf");
        let messages = provider_parts(&data, Protocol::Anthropic);
        assert_eq!(messages[0]["type"], "text");
        assert_eq!(messages[1]["source"]["data"], STANDARD.encode(pdf));
        let responses = provider_parts(&data, Protocol::Responses);
        assert_eq!(responses[0]["type"], "input_text");
        assert!(responses[0]["text"].as_str().unwrap().contains("audio/wav"));
        assert_eq!(responses[1]["type"], "input_file");
        assert_eq!(responses[1]["file_data"], format!("data:application/pdf;base64,{}", STANDARD.encode(pdf)));
        assert_eq!(legacy_parts("fixture__media", &raw.to_string(), home.path()).unwrap().unwrap().1, data);
    }

    #[test]
    fn older_tool_results_replay_captions_and_unavailable_media_on_their_own_calls() {
        use crate::{Entry, History, Status, ToolCall, Turn};

        let home = tempfile::tempdir().unwrap();
        let blob = STANDARD.encode(b"%PDF-1.7\nreceipt");
        let call = |id: &str| ToolCall { id: id.into(), name: "mcp__scan".into(), arguments: "{}".into() };
        let result = |id: &str, raw: Value| Entry::Tool {
            id: id.into(), name: "mcp__scan".into(), approved: true, content: None, result: raw.to_string(),
        };
        let mut history = History::default();
        history.turns.push(Turn {
            message_times: vec![], attachments: vec![], prompt: "Read receipts".into(),
            context: String::new(), model: "m".into(), status: Status::Complete,
            entries: vec![
                Entry::Assistant { continuation: None, text: String::new(), calls: vec![call("a"), call("b")] },
                result("a", json!({"truncated":true,"result":{"content":[
                    {"type":"text","text":"Receipt 42"},
                    {"type":"resource","resource":{"mimeType":"application/pdf","blob":blob}}
                ],"structuredContent":{"total":17}}})),
                result("b", json!({"truncated":true,"result":{"content":[
                    {"type":"resource","resource":{"mimeType":"application/pdf","blob":blob}},
                    {"type":"image","mimeType":"image/png","data":"clipped!"},
                    {"type":"text","text":"Scan cut short"}
                ],"structuredContent":{"page":2}}})),
                Entry::Assistant { continuation: None, text: "Done".into(), calls: vec![] },
            ],
        });
        let messages = crate::provider::messages(&history, home.path()).unwrap();
        assert_eq!(messages[3]["tool_media"]["parts"][0]["text"], "The saved tool result was truncated.");
        assert_eq!(messages[4]["tool_media"]["is_error"], true);
        assert_eq!(messages[4]["tool_media"]["parts"][2]["text"], "Scan cut short");
        let chat = chat_messages(messages);
        let summary = |i: usize| serde_json::from_str::<Value>(chat[i]["content"].as_str().unwrap()).unwrap();
        assert_eq!(chat[3]["tool_call_id"], "a");
        assert_eq!(summary(3)["isError"], false);
        assert_eq!(summary(3)["content"], json!([
            "The saved tool result was truncated.", "Receipt 42", "[application/pdf attachment]", r#"{"total":17}"#
        ]));
        assert_eq!(chat[4]["tool_call_id"], "b");
        assert_eq!(summary(4), json!({"content":[
            "The saved tool attachment is unavailable.", "The saved tool result was truncated.",
            "Scan cut short", r#"{"page":2}"#
        ],"isError":true}));
        assert_eq!(chat.len(), 7, "only the intact result adds a media message");
        assert_eq!(chat[6]["content"], "Done", "media stays with its own tool batch");
        assert_eq!(chat[5]["content"][0]["text"], "Media returned by tool call a.");
        assert_eq!(chat[5]["content"][1]["file"]["file_data"], format!("data:application/pdf;base64,{blob}"));
        let wire = serde_json::to_string(&chat).unwrap();
        assert_eq!(wire.matches(&blob).count(), 1);
        assert!(!wire.contains("clipped!"));
    }

    #[test]
    fn chat_messages_preserve_omission_notices_and_skip_text_only_tool_media() {
        let unsupported = json!({
            "parts": [
                {"type": "text", "text": "summary already in tool content"},
                {"type": "media", "mime": "video/mp4", "name": "clip.mp4", "data": "AAAA"}
            ]
        });
        let chat = chat_messages(vec![
            json!({"role": "tool", "tool_call_id": "call-1", "content": "summary", "tool_media": unsupported}),
        ]);
        assert_eq!(chat.len(), 2);
        assert_eq!(chat[1]["role"], "user");
        assert_eq!(chat[1]["content"].as_array().unwrap().len(), 2);
        assert!(
            chat[1]["content"][1]["text"]
                .as_str()
                .unwrap()
                .contains("video/mp4"),
            "unsupported media omission notice is preserved: {}",
            chat[1]["content"]
        );

        let text_only = json!({"parts": [{"type": "text", "text": "only text"}]});
        let without_media = chat_messages(vec![
            json!({"role": "tool", "tool_call_id": "call-2", "content": "only text", "tool_media": text_only}),
        ]);
        assert_eq!(without_media.len(), 1, "text-only tool_media adds no empty user media message");
    }

    #[test]
    fn captured_tool_image_requires_image_input() {
        let home = tempfile::tempdir().unwrap();
        let image = json!({"content":[{
            "type":"image",
            "mimeType":"image/png",
            "data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
        }]});
        let (_, saved) = ToolContent::capture(&image, home.path(), &ProfileSettings::default()).unwrap();
        assert!(saved.has_image());
    }
}
