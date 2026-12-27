//! Model-facing web research and media tools: `web_search`, `web_extract`,
//! `vision_analyze`, `image_generate` and `text_to_speech`.
//!
//! Each tool owns one route. The route's capability and entitlement are published
//! before the tool is advertised, and a disabled, unconfigured, unentitled or
//! unsupported route answers with that state and `fallback: none` before any
//! request leaves. Media results use the same MCP-shaped blocks as an MCP tool
//! result, so the turn stores the bytes with `tool_media` and the next request
//! carries them to the model.
use crate::{settings::ProfileSettings, tools::Context};
use serde_json::{Value, json};

mod invoke;
mod route;
mod transport;
#[cfg(test)]
mod tests;

pub(crate) use invoke::invoke;
pub use route::Route;
pub(crate) use route::route_changed;
pub(crate) use transport::{Http, MAX_REPLY_BYTES, Reply, Scope, Transport};

/// The tools this module owns, in publication order.
pub const TOOLS: [&str; 5] = [
    "web_search",
    "web_extract",
    "vision_analyze",
    "image_generate",
    "text_to_speech",
];

const MAX_EXTRACT_CHARS: usize = 60_000;
const MAX_RESULTS: usize = 10;
const DEFAULT_RESULTS: usize = 5;
const MAX_PROMPT_CHARS: usize = 4_000;
const MAX_SPEECH_CHARS: usize = 6_000;

/// Published route states. A route is one of these, never a silent fallback.
pub const AVAILABLE: &str = "available";
pub const DISABLED: &str = "disabled";
pub const UNCONFIGURED: &str = "unconfigured";
pub const UNENTITLED: &str = "unentitled";
/// The route runs, but not for this capability: the wire or the model cannot serve it.
pub const UNSUPPORTED: &str = "unsupported";

/// One advertised capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    Search,
    Extract,
    Vision,
    Image,
    Speech,
}

impl Capability {
    pub fn of(name: &str) -> Option<Self> {
        Some(match name {
            "web_search" => Self::Search,
            "web_extract" => Self::Extract,
            "vision_analyze" => Self::Vision,
            "image_generate" => Self::Image,
            "text_to_speech" => Self::Speech,
            _ => return None,
        })
    }

    pub fn tool(self) -> &'static str {
        match self {
            Self::Search => "web_search",
            Self::Extract => "web_extract",
            Self::Vision => "vision_analyze",
            Self::Image => "image_generate",
            Self::Speech => "text_to_speech",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Search => "web_search",
            Self::Extract => "web_extract",
            Self::Vision => "vision",
            Self::Image => "image_generation",
            Self::Speech => "speech",
        }
    }

    /// Whether this tool's result carries a generated image or audio attachment intended for
    /// the originating client or channel.
    pub fn delivers_media(self) -> bool {
        matches!(self, Self::Image | Self::Speech)
    }
}

/// Whether a tool result carries generated media the originating channel should deliver.
pub fn delivers_media(name: &str) -> bool {
    Capability::of(name).is_some_and(Capability::delivers_media)
}

/// One image payload a stock image plugin read from a provider reply: inline bytes, or a link
/// the host fetches as a public address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageOutput {
    Inline(Vec<u8>),
    Link(String),
}

/// The optional stock image-generation client, injected by the assembly. The engine owns the
/// tool definition, route selection, approval and attachment handling; the plugin owns the
/// vendor request shape and reply parsing.
#[derive(Clone, Copy)]
pub struct ImagePlugin {
    /// Build the image request body for one image-capable model and prompt.
    pub request: fn(&str, &str) -> Value,
    /// Read the image bytes or link from the provider's reply.
    pub read: fn(&Value) -> Result<ImageOutput, String>,
}

/// The route one tool resolves to, what it can do there and whether this profile
/// may use it. Publication reads this; the tool call repeats the same answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub tool: &'static str,
    pub capability: &'static str,
    pub provider: String,
    pub model: String,
    pub state: &'static str,
    pub entitlement: &'static str,
    pub detail: String,
}

impl Report {
    pub fn available(&self) -> bool {
        self.state == AVAILABLE
    }

    pub fn to_json(&self) -> Value {
        json!({
            "tool": self.tool,
            "capability": self.capability,
            "provider": self.provider,
            "model": self.model,
            "state": self.state,
            "entitlement": self.entitlement,
            "detail": self.detail,
            "fallback": "none",
        })
    }
}

type State = (&'static str, &'static str, String);

fn search_state(settings: &ProfileSettings) -> State {
    if !settings.web_tools {
        return (DISABLED, "not_required", "Web research tools are turned off for this profile.".into());
    }
    if settings.web_search_url.trim().is_empty() {
        return (
            UNCONFIGURED,
            "not_required",
            "Set web_search_url to a SearXNG instance to search the web.".into(),
        );
    }
    (AVAILABLE, "not_required", "Search runs against the configured SearXNG instance.".into())
}

fn extract_state(settings: &ProfileSettings) -> State {
    if !settings.web_tools {
        return (DISABLED, "not_required", "Web research tools are turned off for this profile.".into());
    }
    if settings.web_search_url.trim().is_empty() {
        return (
            UNCONFIGURED,
            "not_required",
            "Set web_search_url to a SearXNG instance before extracting web pages.".into(),
        );
    }
    (AVAILABLE, "not_required", "Pages are read directly; only public addresses leave.".into())
}

fn vision_state(settings: &ProfileSettings, route: &Route) -> State {
    if !settings.media_tools {
        return (DISABLED, "not_required", "Media tools are turned off for this profile.".into());
    }
    if route.endpoint.is_empty() {
        return (
            UNCONFIGURED,
            "not_required",
            "Connect a model provider before asking about an image or PDF.".into(),
        );
    }
    if route.images == Some(false) {
        return (
            UNSUPPORTED,
            "not_required",
            "The selected model does not advertise image input.".into(),
        );
    }
    if !route.credentialed {
        return (
            UNENTITLED,
            "unentitled",
            "The selected route has no authorized credential for image questions.".into(),
        );
    }
    (AVAILABLE, "entitled", "Image and PDF questions use the selected model.".into())
}

fn image_state(settings: &ProfileSettings, route: &Route, image_available: bool) -> State {
    if !settings.media_tools {
        return (DISABLED, "not_required", "Media tools are turned off for this profile.".into());
    }
    if !settings.image_generation {
        return (DISABLED, "not_required", "Image generation is turned off for this profile.".into());
    }
    if !image_available {
        return (
            DISABLED,
            "not_required",
            "The image generation plugin is not enabled for this installation.".into(),
        );
    }
    if route.endpoint.is_empty() {
        return (
            UNCONFIGURED,
            "not_required",
            "Connect a model provider before generating an image.".into(),
        );
    }
    if route.protocol != crate::provider::Protocol::OpenAi {
        return (
            UNSUPPORTED,
            "not_required",
            "The selected route does not offer OpenAI-compatible image generation.".into(),
        );
    }
    if !route.credentialed {
        return (
            UNENTITLED,
            "unentitled",
            "The selected route has no authorized credential for image generation.".into(),
        );
    }
    if route.image_model(settings).is_none() {
        return (
            UNCONFIGURED,
            "not_required",
            "Set image_model to an image-capable model, or select a model that advertises image output.".into(),
        );
    }
    (AVAILABLE, "entitled", "Images are generated on the selected provider route.".into())
}

fn speech_state(settings: &ProfileSettings, route: &Route) -> State {
    if !settings.media_tools {
        return (DISABLED, "not_required", "Media tools are turned off for this profile.".into());
    }
    if settings.speech_model.trim().is_empty() {
        return (
            UNCONFIGURED,
            "not_required",
            "Set speech_model to an OpenAI-compatible speech model.".into(),
        );
    }
    if route.protocol != crate::provider::Protocol::OpenAi {
        return (
            UNSUPPORTED,
            "not_required",
            "The selected route does not serve an OpenAI-compatible /audio/speech endpoint.".into(),
        );
    }
    if !route.credentialed || route.endpoint.is_empty() {
        return (
            UNENTITLED,
            "unentitled",
            "The selected route has no authorized credential for speech.".into(),
        );
    }
    (AVAILABLE, "entitled", "Speech uses the selected provider's speech model.".into())
}

fn report_of(capability: Capability, settings: &ProfileSettings, route: &Route, image_available: bool) -> Report {
    let (provider, model) = match capability {
        Capability::Search => ("searxng".to_owned(), String::new()),
        Capability::Extract => ("direct-http".to_owned(), String::new()),
        Capability::Vision => (route.host.clone(), route.model.clone()),
        Capability::Image => (
            route.host.clone(),
            route.image_model(settings).unwrap_or_default(),
        ),
        Capability::Speech => (route.host.clone(), settings.speech_model.trim().to_owned()),
    };
    let (state, entitlement, detail) = match capability {
        Capability::Search => search_state(settings),
        Capability::Extract => extract_state(settings),
        Capability::Vision => vision_state(settings, route),
        Capability::Image => image_state(settings, route, image_available),
        Capability::Speech => speech_state(settings, route),
    };
    Report {
        tool: capability.tool(),
        capability: capability.as_str(),
        provider,
        model,
        state,
        entitlement,
        detail,
    }
}

/// One route's published state, for a caller that has a tool name.
pub fn report(name: &str, settings: &ProfileSettings, route: &Route, image_available: bool) -> Option<Report> {
    Capability::of(name).map(|capability| report_of(capability, settings, route, image_available))
}

/// Whether this tool can run on the captured route right now.
pub fn available(name: &str, settings: &ProfileSettings, route: &Route, image_available: bool) -> bool {
    report(name, settings, route, image_available).is_some_and(|report| report.available())
}

/// Every web and media route with its capability and entitlement.
pub fn reports(settings: &ProfileSettings, route: &Route, image_available: bool) -> Vec<Report> {
    TOOLS
        .iter()
        .filter_map(|tool| Capability::of(tool))
        .map(|capability| report_of(capability, settings, route, image_available))
        .collect()
}

/// The schemas offered to the model: one per route that can run now.
pub fn advertised(settings: &ProfileSettings, route: &Route, image_available: bool) -> Vec<Value> {
    reports(settings, route, image_available)
        .into_iter()
        .filter(Report::available)
        .filter_map(|report| spec(report.tool))
        .collect()
}

/// One tool's schema, for listings that advertise every built-in tool.
pub fn spec(name: &str) -> Option<Value> {
    let capability = Capability::of(name)?;
    let (description, properties, required): (&str, Value, &[&str]) = match capability {
        Capability::Search => (
            "Search the web through the profile's configured search provider and return cited results. Each result carries its title, link and excerpt; quote the links you use.",
            json!({
                "query": {"type": "string", "minLength": 1, "maxLength": 500, "description": "What to search for"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 10, "default": 5, "description": "Results to return"}
            }),
            &["query"],
        ),
        Capability::Extract => (
            "Read one public web page and return its readable text with the source link. Private and loopback addresses are refused.",
            json!({"url": {"type": "string", "minLength": 1, "maxLength": 2048, "description": "Public http(s) link"}}),
            &["url"],
        ),
        Capability::Vision => (
            "Answer a question about one image or PDF, from a public link or a workspace path. The file reaches the selected model as an image or document, not as text.",
            json!({
                "image_url": {"type": "string", "minLength": 1, "maxLength": 2048, "description": "Public http(s) link or a workspace path"},
                "question": {"type": "string", "minLength": 1, "maxLength": 4000, "description": "Your question about the file"}
            }),
            &["image_url", "question"],
        ),
        Capability::Image => (
            "Generate one image from a text prompt with the selected image-capable route and save it as a tool attachment for the user.",
            json!({"prompt": {"type": "string", "minLength": 1, "maxLength": 4000}}),
            &["prompt"],
        ),
        Capability::Speech => (
            "Turn text into a spoken audio attachment with the configured speech model and voice.",
            json!({"text": {"type": "string", "minLength": 1, "maxLength": 6000}}),
            &["text"],
        ),
    };
    Some(json!({"type": "function", "function": {
        "name": name, "description": description,
        "parameters": {"type": "object", "properties": properties, "required": required, "additionalProperties": false}
    }}))
}

/// Everything one tool call needs beyond its arguments.
pub(crate) struct Request<'a> {
    pub settings: &'a ProfileSettings,
    pub route: &'a Route,
    pub context: &'a Context,
    pub plugin: Option<ImagePlugin>,
}

/// The report of a tool that cannot run, with no request sent.
pub(crate) fn refusal(report: &Report) -> Value {
    let mut value = report.to_json();
    value["error"] = json!(format!("{} is {}: {}", report.tool, report.state, report.detail));
    value["fallback"] = json!("none");
    value
}

pub(crate) fn capture(
    approved: bool, owner: Option<&str>, name: &str, output: &Value, servers: &[crate::mcp::Mcp],
) -> bool {
    approved && crate::tool_media::has_media(output)
        && (owner == Some("media") || servers.iter().any(|server| server.contains(name)))
}
