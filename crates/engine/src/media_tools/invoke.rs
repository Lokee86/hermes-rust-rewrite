//! Tool calls: one bounded request per route, MCP-shaped media results for generated files.
use crate::{
    media_tools::{
        Capability, DEFAULT_RESULTS, ImageOutput, MAX_EXTRACT_CHARS, MAX_PROMPT_CHARS, MAX_REPLY_BYTES,
        MAX_RESULTS, MAX_SPEECH_CHARS, Request, Scope, Transport,
        report_of,
    },
    provider::Protocol,
    tool_media::provider_parts,
};
use anyhow::{Context as _, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

/// Run one advertised tool. A route that cannot run answers with its state and no
/// fallback; a provider that refuses answers with the provider's own reason.
pub(crate) async fn invoke(
    name: &str,
    args: &Value,
    request: &Request<'_>,
    transport: &dyn Transport,
) -> Result<Value> {
    let Some(capability) = Capability::of(name) else {
        bail!("{name} is not a web or media tool");
    };
    let report = report_of(capability, request.settings, request.route, request.plugin.is_some());
    if !report.available() {
        return Ok(super::refusal(&report));
    }
    match capability {
        Capability::Search => search(args, request, transport).await,
        Capability::Extract => extract(args, transport).await,
        Capability::Vision => vision(args, request, transport).await,
        Capability::Image => image(args, request, transport).await,
        Capability::Speech => speech(args, request).await,
    }
}

fn argument(args: &Value, key: &str, max: usize) -> Result<String> {
    let value = args[key].as_str().map(str::trim).unwrap_or_default();
    ensure!(!value.is_empty(), "{key} is required");
    ensure!(
        value.chars().count() <= max,
        "{key} is longer than {max} characters"
    );
    Ok(value.to_owned())
}

async fn search(args: &Value, request: &Request<'_>, transport: &dyn Transport) -> Result<Value> {
    let query = argument(args, "query", 500)?;
    let limit = args["limit"]
        .as_u64()
        .unwrap_or(DEFAULT_RESULTS as u64)
        .clamp(1, MAX_RESULTS as u64) as usize;
    let mut base = reqwest::Url::parse(request.settings.web_search_url.trim())
        .context("web_search_url is not a URL")?;
    if !base.path().ends_with('/') {
        let path = format!("{}/", base.path());
        base.set_path(&path);
    }
    let mut url = base.join("search").context("web_search_url cannot hold a search path")?;
    url.query_pairs_mut()
        .append_pair("q", &query)
        .append_pair("format", "json");
    let reply = transport.get(url.to_string(), Scope::Configured, Vec::new()).await?;
    ensure!(
        reply.succeeded(),
        "The search provider answered HTTP {}",
        reply.status
    );
    let body = reply.json()?;
    let results: Vec<Value> = body["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|result| {
            let link = result["url"].as_str()?.trim();
            (!link.is_empty()).then(|| {
                json!({
                    "title": result["title"].as_str().filter(|title| !title.trim().is_empty()).unwrap_or(link).trim(),
                    "url": link,
                    "excerpt": result["content"].as_str().unwrap_or_default().trim(),
                })
            })
        })
        .take(limit)
        .collect();
    ensure!(
        !results.is_empty(),
        "The search provider returned no results for {query}"
    );
    let citations: Vec<&str> = results
        .iter()
        .filter_map(|result| result["url"].as_str())
        .collect();
    let summary = results
        .iter()
        .enumerate()
        .map(|(index, result)| {
            format!(
                "{}. {} — {}",
                index + 1,
                result["title"].as_str().unwrap_or_default(),
                result["url"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(json!({
        "query": query,
        "provider": "searxng",
        "count": results.len(),
        "results": results,
        "citations": citations,
        "summary": summary,
    }))
}

async fn extract(args: &Value, transport: &dyn Transport) -> Result<Value> {
    let link = argument(args, "url", 2_048)?;
    ensure!(
        link.starts_with("http://") || link.starts_with("https://"),
        "web_extract reads http(s) links only"
    );
    let headers = vec![(
        "accept".to_owned(),
        "text/html,application/xhtml+xml,text/plain".to_owned(),
    )];
    let reply = transport.get(link.clone(), Scope::Public, headers).await?;
    ensure!(reply.succeeded(), "The page answered HTTP {}", reply.status);
    super::transport::readable(&reply)?;
    let mime = reply
        .content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let raw = reply.text();
    let html = mime.contains("html") || raw.trim_start().starts_with('<');
    let title = if html { html_title(&raw) } else { String::new() };
    let mut content = if html {
        crate::references::html_text(&raw)
    } else {
        raw
    };
    if content.len() > MAX_EXTRACT_CHARS {
        content.truncate(content.floor_char_boundary(MAX_EXTRACT_CHARS));
        content.push_str("\n… (truncated)");
    }
    ensure!(!content.trim().is_empty(), "The page had no readable text");
    Ok(json!({
        "url": link,
        "title": if title.is_empty() { link.clone() } else { title },
        "content_type": mime,
        "content": content,
        "citations": [link],
    }))
}

fn html_title(html: &str) -> String {
    static TITLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?is)<title[^>]*>(.*?)</title>").expect("title pattern")
    });
    TITLE
        .captures(html)
        .map(|capture| crate::references::html_text(&capture[1]).trim().to_owned())
        .unwrap_or_default()
}

async fn vision(args: &Value, request: &Request<'_>, transport: &dyn Transport) -> Result<Value> {
    let source = argument(args, "image_url", 2_048)?;
    let question = argument(args, "question", MAX_PROMPT_CHARS)?;
    let (mime, bytes) = if source.starts_with("http://") || source.starts_with("https://") {
        let reply = transport.get(source.clone(), Scope::Public, Vec::new()).await?;
        ensure!(reply.succeeded(), "The file answered HTTP {}", reply.status);
        let mime = reply
            .content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        (mime, reply.body)
    } else {
        ensure!(
            request.settings.file_tools,
            "File tools are turned off for this profile"
        );
        let bytes = crate::tools::read_attachment(request.context, &source)?;
        (crate::attachment::tool_type(&bytes)?.to_owned(), bytes)
    };
    ensure!(
        mime.starts_with("image/") || mime == "application/pdf",
        "vision_analyze reads images and PDFs, not {mime}"
    );
    let route = request.route;
    if mime == "application/pdf" {
        ensure!(route.pdf == Some(true), "The selected model does not advertise PDF input");
    } else {
        ensure!(route.images != Some(false), "The selected model does not advertise image input");
    }
    let client = route.client.as_ref().context("The selected route has no live request client")?;
    let content = json!({"parts": [
        {"type": "text", "text": question},
        {"type": "media", "mime": mime, "name": "source", "data": STANDARD.encode(&bytes)},
    ]});
    let parts = provider_parts(&content, route.protocol());
    let model = route.model.as_str();
    let body = vision_body(route.protocol(), model, parts);
    let reply = client
        .exchange(None, &body, "application/json", MAX_REPLY_BYTES)
        .await?;
    ensure!(
        reply.succeeded(),
        "The model answered HTTP {}: {}",
        reply.status,
        route.error_text(&reply)
    );
    let value = reply.json()?;
    let answer = answer_text(&value, route.protocol());
    ensure!(!answer.trim().is_empty(), "The model returned no answer");
    Ok(json!({
        "image_url": source,
        "mime": mime,
        "model": model,
        "protocol": protocol_name(route.protocol()),
        "answer": answer,
    }))
}

fn vision_body(protocol: Protocol, model: &str, parts: Vec<Value>) -> Value {
    match protocol {
        Protocol::OpenAi => json!({
            "model": model,
            "messages": [{"role": "user", "content": parts}],
            "stream": false,
        }),
        Protocol::Anthropic => json!({
            "model": model,
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": parts}],
        }),
        Protocol::Responses => json!({
            "model": model,
            "input": [{"role": "user", "content": parts}],
            "stream": false,
        }),
    }
}

fn parts_text(parts: &Value) -> String {
    parts
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("")
}

fn answer_text(value: &Value, protocol: Protocol) -> String {
    match protocol {
        Protocol::OpenAi => {
            let content = &value["choices"][0]["message"]["content"];
            content
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| parts_text(content))
        }
        Protocol::Anthropic => parts_text(&value["content"]),
        Protocol::Responses => value["output_text"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| {
                value["output"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|item| parts_text(&item["content"]))
                    .collect::<Vec<_>>()
                    .join("")
            }),
    }
}

fn protocol_name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::OpenAi => "chat_completions",
        Protocol::Anthropic => "anthropic_messages",
        Protocol::Responses => "responses",
    }
}

async fn speech(args: &Value, request: &Request<'_>) -> Result<Value> {
    let spoken = argument(args, "text", MAX_SPEECH_CHARS)?;
    let route = request.route;
    let client = route.client.as_ref().context("The selected route has no live request client")?;
    let body = json!({
        "model": request.settings.speech_model.trim(),
        "input": spoken,
        "voice": request.settings.speech_voice.trim(),
        "response_format": "mp3",
    });
    let reply = client
        .exchange(Some("audio/speech"), &body, "audio/mpeg", MAX_REPLY_BYTES)
        .await?;
    ensure!(
        reply.succeeded(),
        "The speech provider answered HTTP {}: {}",
        reply.status,
        route.error_text(&reply)
    );
    ensure!(!reply.body.is_empty(), "The speech provider returned no audio");
    let detected = crate::attachment::tool_type(&reply.body)?;
    ensure!(
        detected.starts_with("audio/"),
        "The speech provider returned {detected}, not audio"
    );
    let advertised = reply
        .content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    ensure!(
        advertised.is_empty() || advertised.starts_with("audio/"),
        "The speech provider answered {advertised}, not audio"
    );
    Ok(media(
        "Speech saved as a tool attachment.",
        detected,
        &reply.body,
    ))
}

async fn image(args: &Value, request: &Request<'_>, transport: &dyn Transport) -> Result<Value> {
    let prompt = argument(args, "prompt", MAX_PROMPT_CHARS)?;
    let route = request.route;
    let plugin = request.plugin.context("The image generation plugin is not enabled")?;
    let model = route
        .image_model(request.settings)
        .context("No image-capable model is configured for this route")?;
    let client = route.client.as_ref().context("The selected route has no live request client")?;
    let body = (plugin.request)(&model, &prompt);
    let reply = client
        .exchange(Some("chat/completions"), &body, "application/json", MAX_REPLY_BYTES)
        .await?;
    ensure!(
        reply.succeeded(),
        "The image model refused the request (HTTP {}): {}",
        reply.status,
        route.error_text(&reply)
    );
    let value = reply.json()?;
    let bytes = match (plugin.read)(&value).map_err(anyhow::Error::msg)? {
        ImageOutput::Inline(bytes) => bytes,
        ImageOutput::Link(link) => {
            ensure!(link.starts_with("https://"), "The image model returned an unusable image link");
            let fetched = transport.get(link, Scope::Public, Vec::new()).await?;
            ensure!(fetched.succeeded(), "The image link answered HTTP {}", fetched.status);
            fetched.body
        }
    };
    let mime = crate::attachment::tool_type(&bytes)?;
    ensure!(mime.starts_with("image/"), "The image model did not return an image");
    Ok(media("Image generated.", mime, &bytes))
}

/// An MCP-shaped media result: the existing turn path stores the bytes as an attachment for
/// this turn and carries them to the next provider request.
fn media(note: &str, mime: &str, bytes: &[u8]) -> Value {
    let block = if mime.starts_with("audio/") {
        json!({"type": "audio", "mimeType": mime, "data": STANDARD.encode(bytes)})
    } else {
        json!({"type": "image", "mimeType": mime, "data": STANDARD.encode(bytes)})
    };
    json!({"content": [{"type": "text", "text": note}, block]})
}
