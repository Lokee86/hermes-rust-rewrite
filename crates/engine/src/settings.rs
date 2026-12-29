//! Profile-scoped controls used by native sessions, including sessions opened
//! through the gateway. The field names correspond to the desktop settings.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, fs, io::Write, path::{Path,PathBuf}, sync::LazyLock, collections::BTreeMap};

pub static PERSONALITIES: LazyLock<BTreeMap<String,String>> = LazyLock::new(||
    serde_json::from_str(include_str!("personalities.json")).expect("built-in personality resources"));

pub mod managed;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum MemoryProvider {
    #[default]
    Auto,
    Reliquary,
    Notes,
    External,
    Off,
    Plugin(String),
}

impl MemoryProvider {
    pub fn resolve(&self, native_enrolled: bool) -> Self {
        match self {
            Self::Auto if native_enrolled => Self::Reliquary,
            Self::Auto => Self::Notes,
            explicit => explicit.clone(),
        }
    }

    pub fn as_id(&self) -> Cow<'_, str> {
        match self {
            Self::Auto => "auto".into(),
            Self::Reliquary => "reliquary".into(),
            Self::Notes => "notes".into(),
            Self::External => "external".into(),
            Self::Off => "off".into(),
            Self::Plugin(id) => format!("plugin:{id}").into(),
        }
    }

    pub fn from_id(value: &str) -> Result<Self> {
        Ok(match value {
            "auto" => Self::Auto,
            "reliquary" => Self::Reliquary,
            "notes" => Self::Notes,
            "external" => Self::External,
            "off" => Self::Off,
            _ => {
                let id = value.strip_prefix("plugin:").context("Unknown memory provider")?;
                ensure!(crate::plugins::valid_name(id), "Invalid memory plugin ID");
                Self::Plugin(id.into())
            }
        })
    }
}

impl Serialize for MemoryProvider {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_id().as_ref())
    }
}

impl<'de> Deserialize<'de> for MemoryProvider {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Self::from_id(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl std::fmt::Display for MemoryProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Auto => "Automatic",
            Self::Reliquary => "Reliquary",
            Self::Notes => "Markdown notes",
            Self::External => "External (MCP)",
            Self::Off => "Off",
            Self::Plugin(id) => id,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_providers: Option<Vec<crate::fallback::FallbackProvider>>,
    pub delegation_fallback_providers: Option<Vec<crate::fallback::FallbackProvider>>,
    pub credential_pool: Option<crate::fallback::CredentialPool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_routing: Option<crate::fallback::ProviderRoutingPolicy>,
    pub delegation: crate::subagents::DelegationSettings,
    pub memory_provider: MemoryProvider,
    pub memory_provider_revision: u64,
    /// Reserve this profile's HTTP MCP connector for the External memory setting.
    pub external_memory_connector: bool,
    /// Legacy embedding selection used before the profile saves Switchboard routes.
    pub memory_embedding: Option<MemoryEmbedding>,
    /// Permit Perception to publish Observations in the active private PHY.
    pub memory_phy_perception_enabled: bool,
    /// Enable the native profile Ego package and writable active PHY.
    pub memory_ego_enabled: bool,
    /// Enroll this profile as a persistent agent with its own primary REL.
    pub memory_persistent_agent: bool,
    /// Registered owner path explicitly shared with this profile.
    pub memory_shared_phylactery: Option<PathBuf>,
    /// Shared read-only knowledge, keyed by the profile's workspace IDs.
    pub memory_shared_project_rels: BTreeMap<String, PathBuf>,
    /// Route native Reliquary recall through the Context Agent by default.
    pub memory_context_enabled: bool,
    /// Allow the signed-in subscription route to compact Responses input.
    pub subscription_compaction: bool,
    pub checkpoints_enabled: bool,
    pub checkpoint_max_snapshots: usize,
    pub redact_secrets: bool,
    pub clock_tools: bool,
    pub file_tools: bool,
    pub terminal_tools: bool,
    pub skill_tools: bool,
    pub memory_tool: bool,
    pub mcp_tools: bool,
    /// Advertise the web research tools (`web_search` and `web_extract`).
    pub web_tools: bool,
    /// Base URL of the SearXNG instance `web_search` queries; empty leaves the route unconfigured.
    pub web_search_url: String,
    /// Advertise the media tools (`vision_analyze`, `image_generate`, `text_to_speech`).
    pub media_tools: bool,
    /// Allow the stock image-generation plugin separately from vision and speech.
    pub image_generation: bool,
    /// Image-capable model `image_generate` requests; empty uses the selected model when it advertises image output.
    pub image_model: String,
    /// OpenAI-compatible speech model `text_to_speech` requests; empty leaves the route unconfigured.
    pub speech_model: String,
    /// Voice `text_to_speech` speaks with.
    pub speech_voice: String,
    /// Whether an attached audio clip is sent to the model as audio.
    pub audio_input: AudioInput,
    /// Enables the linked Warlock plugin for this profile when present.
    pub warlock: Option<WarlockSettings>,
    /// Tool-call scheduling by canonical MCP endpoint URL in this profile.
    pub mcp_server_settings: BTreeMap<String, McpServerSettings>,
    pub personality: String,
    pub timezone: String,
    pub default_directory: Option<PathBuf>,
    pub memory_enabled: bool,
    pub user_profile_enabled: bool,
    pub memory_char_limit: usize,
    pub user_char_limit: usize,
    pub approval_timeout: u64,
    /// `manual` asks before every tool; `smart` runs read-only tools and asks before
    /// changes; `off` never asks (approval-mode-menu.tsx).
    pub approval_mode: String,
    /// Ask before `reload.mcp` refreshes a conversation's tools, which re-sends its full prompt.
    pub mcp_reload_confirm: bool,
    pub max_turns: usize,
    pub file_read_max_chars:usize,
    pub tool_output_bytes: usize,
    pub tool_output_lines: usize,
    pub tool_output_line_length: usize,
    pub auto_archive: bool,
    pub auto_archive_days: u32,
    pub keep_awake: bool,
    /// Refresh the plugin catalog at launch and daily, and move installed plugins to its newest pins.
    pub plugin_auto_update: bool,
    /// `auto`, `5m` or `1h`: how long prompt cache marks ask the provider to keep the prefix.
    pub prompt_cache_ttl: String,
    pub prompt_cache_prices: Vec<crate::prompt_cache::Rates>,
    /// Which defaults the saved file was written with. Not a user setting.
    pub settings_version: u32,
}
/// Saved files hold every field, so a changed default must be told apart from a choice.
const SETTINGS_VERSION: u32 = 1;
const DEFAULT_MAX_TURNS: usize = 90;
/// The default before version 1, too few rounds for most tasks.
const FORMER_MAX_TURNS: usize = 8;
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryEmbedding {
    pub endpoint_id: String,
    pub dimensions: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WarlockSettings {
    pub enabled: bool,
    pub use_mcp: bool,
    pub mcp_executable: Option<PathBuf>,
    pub bundle: Option<PathBuf>,
    pub consumer_presets: Option<PathBuf>,
    pub embedding_endpoint: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerSettings {
    pub supports_parallel_tool_calls: bool,
    pub sampling: McpCallbackSettings,
    pub elicitation: McpCallbackSettings,
    pub tools: McpToolFilter,
}

/// Which of a server's tools the agent may use, by the server's own tool names. Entries are exact
/// names or `*`/`?` patterns. `include` keeps only matching tools (an empty list keeps none) and
/// wins over `exclude`, which drops matching tools.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpToolFilter {
    // Keep explicit clears visible when config.set checks the round trip.
    pub include: Option<Vec<String>>,
    pub exclude: Vec<String>,
}

impl McpToolFilter {
    pub(crate) fn validate(&self) -> Result<()> {
        let entries: Vec<&String> = self.include.iter().flatten().chain(&self.exclude).collect();
        ensure!(entries.len() <= 256, "An MCP tool filter can hold at most 256 names");
        ensure!(
            entries.iter().all(|entry| !entry.trim().is_empty() && entry.len() <= 128),
            "MCP tool filter names must be 1 to 128 characters"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpCallbackSettings {
    pub enabled: bool,
}

impl Default for McpCallbackSettings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// How an attached audio clip reaches the model. `auto` sends it to a model whose catalog entry
/// lists audio input, `native` sends it to any model on a protocol that carries audio, and `text`
/// never sends it: the model is told a clip was left out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioInput {
    #[default]
    Auto,
    Native,
    Text,
}

impl Default for ProfileSettings {
    fn default()->Self {Self {fallback_providers: None, credential_pool: None, delegation_fallback_providers: None, provider_routing: None, memory_provider: MemoryProvider::Auto, memory_provider_revision: 0, external_memory_connector: false, memory_embedding: None, memory_phy_perception_enabled: false, memory_ego_enabled: false, memory_persistent_agent: false, memory_shared_phylactery: None, memory_shared_project_rels: BTreeMap::new(), memory_context_enabled: true, checkpoints_enabled:false,checkpoint_max_snapshots:20,redact_secrets:true,clock_tools:true,terminal_tools:true,file_tools:true,skill_tools:true,memory_tool:true,mcp_tools:true, web_tools:true, web_search_url:String::new(), media_tools:true, image_generation:true, image_model:String::new(), speech_model:String::new(), speech_voice:"alloy".into(), personality:"default".into(), timezone:String::new(), default_directory:None,
        mcp_server_settings: BTreeMap::new(),
        audio_input: AudioInput::Auto,
        subscription_compaction: false,
        warlock: None,
        memory_enabled:true,user_profile_enabled:true,memory_char_limit:crate::memory::DEFAULT_MEMORY_CHAR_LIMIT,
        user_char_limit:crate::memory::DEFAULT_USER_CHAR_LIMIT, approval_timeout:300, approval_mode:"smart".into(), mcp_reload_confirm:true, max_turns:DEFAULT_MAX_TURNS, settings_version:SETTINGS_VERSION,
        file_read_max_chars:100_000,tool_output_bytes:50000,tool_output_lines:2000,tool_output_line_length:2000,
        delegation: crate::subagents::DelegationSettings::default(),
        auto_archive:false,auto_archive_days:3,keep_awake:false,plugin_auto_update:true, prompt_cache_ttl:"auto".into(), prompt_cache_prices:Vec::new() }}
}
// A typed setting may add defaults. No requested field may disappear,
// including fields inside map entries or lists of objects.
fn settings_retained(want: &serde_json::Value, got: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (want, got) {
        (Value::Object(fields), Value::Object(saved)) => fields.iter().all(|(k, v)| {
            saved.get(k).is_some_and(|value| settings_retained(v, value))
        }),
        (Value::Array(items), Value::Array(saved)) => items.len() == saved.len()
            && items.iter().zip(saved).all(|(a, b)| settings_retained(a, b)),
        _ => want == got,
    }
}

impl ProfileSettings {
    /// Use the same model-specific routing rule as a foreground turn.
    pub(crate) fn openrouter_provider_for(&self, model: &str) -> Option<serde_json::Value> {
        self.provider_routing.as_ref()?.openrouter_provider_json(model)
    }

    pub fn load(root:&Path)->Result<Self>{
        let saved=Self::read_saved(root)?;
        managed::Managed::load(root).resolve(&saved)
    }
    /// The profile's own stored settings, before any managed pin is applied.
    pub(crate) fn read_saved(root:&Path)->Result<Self>{
        match Self::saved_document(root)? {
            None=>Ok(Self::default()),
            Some(saved)=>{
                let version=saved["settings_version"].as_u64().unwrap_or(0);
                let mut value:Self=serde_json::from_value(saved)?;
                if version==0 && value.max_turns==FORMER_MAX_TURNS {value.max_turns=DEFAULT_MAX_TURNS;}
                value.settings_version=SETTINGS_VERSION;
                value.validate()?;Ok(value)
            }
        }
    }
    pub(crate) fn saved_document(root:&Path)->Result<Option<serde_json::Value>>{
        match fs::File::open(root.join("agent-settings.json")) {
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(None),
            file=>Ok(Some(serde_json::from_reader(file?)?)),
        }
    }
    pub fn validate(&self)->Result<()>{
        for (url, server) in &self.mcp_server_settings {
            let endpoint = crate::connector::validated(url)
                .context("Invalid MCP server settings URL")?;
            ensure!(endpoint.as_str() == url, "Use the canonical MCP server settings URL {endpoint}");
            server.tools.validate()?;
        }
        if let Some(pool) = &self.credential_pool {
            pool.validate()?;
        }
        if let Some(routes) = &self.fallback_providers {
            crate::fallback::validate(routes)?;
        }
        if let Some(routes) = &self.delegation_fallback_providers {
            crate::fallback::validate(routes)?;
        }
        if let Some(routing) = &self.provider_routing {
            routing.validate()?;
        }
        self.delegation.validate()?;
        if let Some(warlock) = &self.warlock {
            ensure!(warlock.bundle.iter().chain(&warlock.consumer_presets).chain(&warlock.mcp_executable).all(|path| path.is_absolute()),
                "Warlock bundle, consumer preset and MCP executable paths must be absolute");
        }
        ensure!((1..=100).contains(&self.checkpoint_max_snapshots),"Checkpoint retention must be between 1 and 100 snapshots");
        ensure!(self.personality=="default" || PERSONALITIES.contains_key(&self.personality),"Unknown assistant personality");
        ensure!(self.timezone.is_empty() || self.timezone.parse::<chrono_tz::Tz>().is_ok(),"Enter an IANA timezone, for example Australia/Sydney");
        if let Some(dir)=&self.default_directory {ensure!(dir.is_absolute(),"The default project folder must be an absolute path");}
        ensure!((1..=1_000_000).contains(&self.memory_char_limit) && (1..=1_000_000).contains(&self.user_char_limit),"Memory limits must be between 1 and 1,000,000 characters");
        ensure!(["manual","smart","off"].contains(&self.approval_mode.as_str()),"Approval mode must be manual, smart or off");
        ensure!(crate::prompt_cache::SETTINGS.contains(&self.prompt_cache_ttl.as_str()),"Prompt cache lifetime must be auto, 5m or 1h");
        crate::prompt_cache::validate(&self.prompt_cache_prices)?;
        ensure!((1..=86400).contains(&self.approval_timeout),"Approval timeout must be between 1 and 86,400 seconds");
        ensure!((1..=1000).contains(&self.max_turns),"Maximum iterations must be between 1 and 1,000");
        ensure!((1..=1_000_000).contains(&self.file_read_max_chars),"File read limit must be between 1 and 1,000,000 characters");
        ensure!((512..=4_194_304).contains(&self.tool_output_bytes),"Tool output size must be between 512 bytes and 4 MiB");
        ensure!((1..=100_000).contains(&self.tool_output_lines) && (32..=1_000_000).contains(&self.tool_output_line_length),"Enter 1–100,000 output lines and 32–1,000,000 characters per line");
        ensure!((1..=36500).contains(&self.auto_archive_days),"Auto-archive requires a positive number of days (up to 36,500)");
        if !self.web_search_url.trim().is_empty() {
            let url = reqwest::Url::parse(self.web_search_url.trim()).context("web_search_url must be an http(s) URL")?;
            ensure!(matches!(url.scheme(), "http" | "https") && url.host_str().is_some() && url.username().is_empty() && url.password().is_none(), "web_search_url must be an http(s) URL");
        }
        for (name, model) in [("image_model", &self.image_model), ("speech_model", &self.speech_model)] {
            ensure!(model.chars().count() <= 200 && !model.chars().any(char::is_control), "Enter a {name} of 200 characters or fewer");
        }
        ensure!(!self.speech_voice.is_empty() && self.speech_voice.chars().count() <= 64 && !self.speech_voice.chars().any(char::is_control), "Enter a speech voice of 1-64 characters");
        Ok(())
    }
    pub(crate) fn allows_parallel_mcp(&self, url: &reqwest::Url) -> bool {
        self.mcp_tools && self.mcp_server_settings.get(url.as_str()).is_some_and(|server| {
            server.supports_parallel_tool_calls && !server.sampling.enabled && !server.elicitation.enabled
        })
    }
    pub fn update(profile: &(impl crate::profile_home::ProfileTarget + ?Sized), changes:&serde_json::Map<String, serde_json::Value>)->Result<Self>{
        Self::transact_at(profile, |root, previous| {
            let managed=managed::Managed::load(root);
            let mut current=serde_json::to_value(previous)?;
            let fields=current.as_object_mut().context("Invalid profile settings")?;
            for (key,value) in changes {
                ensure!(!matches!(key.as_str(),"memory_provider_revision"|"settings_version") && (matches!(key.as_str(), "fallback_providers" | "provider_routing") || fields.contains_key(key)),"Unknown profile setting {key}");
                managed.refuse(key)?;
                fields.insert(key.clone(),value.clone());
            }
            let mut next:Self=serde_json::from_value(current)?;
            if next.memory_scope_changed(previous) {
                next.advance_memory_provider_revision()?;
            }
            Ok(next)
        })
    }

    /// Set one dotted key against the settings re-read inside the file lock, so
    /// sibling edits made concurrently are never overwritten by a stale copy.
    /// Supported fields omitted from the serialized settings while unset
    /// (`fallback_providers`, `provider_routing`) may be set first.
    pub fn update_dotted(profile: &(impl crate::profile_home::ProfileTarget + ?Sized), key:&str, value:serde_json::Value)->Result<Self>{
        Self::transact_at(profile, |root, previous| {
            managed::Managed::load(root).refuse(key)?;
            let mut current=serde_json::to_value(previous)?;
            let mut segments=key.split('.');
            let top=segments.next().unwrap_or_default();
            ensure!(!matches!(top,"memory_provider_revision"|"settings_version"),"Unknown config key {key}");
            let path:Vec<&str>=segments.collect();
            let expected=value.clone();
            // A clear of a saved leaf whose type omits it when unset (e.g.
            // FallbackProvider::provider_group) round-trips to absent, not
            // null. Support is proven by the leaf existing before the clear.
            let prior_present={
                let mut node=current.get(top);
                for segment in &path {
                    node=node.and_then(serde_json::Value::as_object).and_then(|fields| fields.get(*segment));
                }
                node.is_some()
            };
            let fields=current.as_object_mut().context("Invalid profile settings")?;
            if path.is_empty() {
                ensure!(fields.contains_key(top) || matches!(top,"fallback_providers"|"provider_routing"),"Unknown config key {key}");
                fields.insert(top.to_owned(),value);
            } else {
                if !fields.contains_key(top) { bail!("Unknown config key {key}"); }
                let mut node=fields.get_mut(top).expect("checked above");
                for segment in &path[..path.len()-1] {
                    node=match node {
                        serde_json::Value::Object(fields)=>fields.get_mut(*segment).ok_or_else(|| anyhow::anyhow!("Unknown config key {key}"))?,
                        _=>bail!("Unknown config key {key}"),
                    };
                }
                match (path.last(),node) {
                    (Some(leaf),serde_json::Value::Object(fields))=>{ fields.insert((*leaf).to_owned(),value); }
                    _=>bail!("Unknown config key {key}"),
                }
            }
            let mut next:Self=serde_json::from_value(current)?;
            if next.memory_scope_changed(previous) {
                next.advance_memory_provider_revision()?;
            }
            let serialized_next=serde_json::to_value(&next)?;
            let mut found=serialized_next.get(top);
            for segment in &path {
                found=found.and_then(serde_json::Value::as_object).and_then(|fields| fields.get(*segment));
            }
            let valid=match (&expected,found) {
                (_,Some(actual)) if path.is_empty() => settings_retained(&expected,actual),
                (_,Some(actual)) => actual==&expected,
                (serde_json::Value::Null,None) => prior_present,
                _=>false,
            };
            ensure!(valid,"Unknown config key {key}");
            Ok(next)
        })
    }

    /// Apply a Warlock control to the current settings under the profile settings lock.
    #[cfg(feature = "warlock")]
    pub fn update_warlock(profile: &(impl crate::profile_home::ProfileTarget + ?Sized), edit: impl FnOnce(&mut WarlockSettings)) -> Result<Self> {
        Self::transact_at(profile, |root, previous| {
            managed::Managed::load(root).refuse("warlock")?;
            let mut next = previous.clone();
            edit(next.warlock.get_or_insert_with(WarlockSettings::default));
            Ok(next)
        })
    }

    /// Set one MCP server's tool filter against the settings re-read inside
    /// the settings lock, so sibling edits made concurrently are never
    /// overwritten by a load taken outside the lock.
    pub fn set_mcp_server_tools(profile: &(impl crate::profile_home::ProfileTarget + ?Sized), url: &str, tools: McpToolFilter) -> Result<Self> {
        Self::transact_at(profile, |root, previous| {
            managed::Managed::load(root).refuse(&format!("mcp_server_settings.{url}.tools"))?;
            let mut next = previous.clone();
            next.mcp_server_settings.entry(url.to_owned()).or_default().tools = tools;
            Ok(next)
        })
    }

    /// Retain the saved choice while invalidating deliveries admitted under a removed activation.
    pub(crate) fn invalidate_plugin_memory(root: &Path, plugin_id: &str) -> Result<Self> {
        Self::update_locked(root, |previous| {
            let mut next = previous.clone();
            if matches!(&next.memory_provider, MemoryProvider::Plugin(id) if id == plugin_id) {
                next.advance_memory_provider_revision()?;
            }
            Ok(next)
        })
    }

    /// Apply a checked edit under the profile settings lock: `modify` sees
    /// the settings re-read inside the lock, so a caller-side revision
    /// check inside it cannot race a concurrent writer between the check
    /// and the save. The save (validate, sync, atomic persist) is the
    /// existing `update_locked` path; a no-change result writes nothing.
    pub fn transact(profile: &(impl crate::profile_home::ProfileTarget + ?Sized), modify: impl FnOnce(&Self) -> Result<Self>) -> Result<Self> {
        Self::transact_at(profile, |_, settings| modify(settings))
    }

    /// Pass only the home whose registry and settings are locked to the operation.
    pub(crate) fn transact_at(
        profile: &(impl crate::profile_home::ProfileTarget + ?Sized),
        modify: impl FnOnce(&Path, &Self) -> Result<Self>,
    ) -> Result<Self> {
        let write = profile.lock_for_write()?;
        Self::update_locked(write.root, |settings| modify(write.root, settings))
    }

    // Regranting the same owner path must not revive an outstanding read.
    // An unrelated provider has no dependency on these native grants.
    fn memory_scope_changed(&self, previous: &Self) -> bool {
        self.memory_provider != previous.memory_provider
            || matches!(self.memory_provider, MemoryProvider::Auto | MemoryProvider::Reliquary)
                && (self.memory_shared_project_rels != previous.memory_shared_project_rels
                    || self.memory_shared_phylactery != previous.memory_shared_phylactery)
    }

    fn advance_memory_provider_revision(&mut self) -> Result<()> {
        self.memory_provider_revision = self.memory_provider_revision.checked_add(1)
            .context("Memory provider revision is exhausted")?;
        Ok(())
    }

    fn update_locked(root: &Path, modify: impl FnOnce(&Self) -> Result<Self>) -> Result<Self> {
        let lock=fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(root.join("agent-settings.lock"))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        let saved = Self::read_saved(root)?;
        let managed = managed::Managed::load(root);
        let previous = managed.resolve(&saved)?;
        let next = modify(&previous)?;
        if next == previous {
            return Ok(next);
        }
        let mut document=serde_json::to_value(&next)?;
        managed.restore(&mut document, &saved, &previous)?;
        let persisted:Self=serde_json::from_value(document)?;
        persisted.save(root)?;
        managed.resolve(&persisted)
    }
    fn save(&self,root:&Path)->Result<()> {
        self.validate()?;
        let mut file=tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer_pretty(&mut file,self)?; file.write_all(b"\n")?;file.as_file().sync_all()?;
        crate::history::persist_with_retry(file, &root.join("agent-settings.json"))
            .context("Could not save profile settings")?;
        Ok(())
    }
    /// Whether a tool call must wait for the user's answer under the approval mode.
    pub fn needs_approval(&self,name:&str,mutates:bool,external:bool)->bool {
        match self.approval_mode.as_str() {
            "off"=>false,
            "smart"=>mutates||external||name=="memory",
            _=>true,
        }
    }
    pub fn tool_enabled(&self,name:&str)->bool {
        match name {
            "get_current_time"=>self.clock_tools,
            "terminal"|"process_manage"=>self.terminal_tools,
            "list_directory"|"read_file"|"write_file"|"patch"|"search_files"|crate::channel_attachments::TOOL=>self.file_tools,
            "skills_list"|"skill_view"|"skill_manage"=>self.skill_tools,
            "memory"|"memory_query"|"refine_query"|"traverse_graph"|"archive_search"|"archive_read"|"echo_read"|"create_memory"|"memory_context_retrieval"|"memory_read"|"memory_traverse"|"list_pins"|"pin_anchor"|"modify_anchor"|"delete_anchor"=>self.memory_tool,
            "web_search"|"web_extract"=>self.web_tools,
            "vision_analyze"|"text_to_speech"=>self.media_tools,
            "image_generate"=>self.media_tools && self.image_generation,
            "delegate_task"=>true,
            name if name.starts_with("warlock_") && self.warlock_available() => true,
            _=>self.mcp_tools,
        }
    }
    pub fn warlock_available(&self) -> bool {
        cfg!(feature = "warlock") && self.file_tools
            && self.warlock.as_ref().is_some_and(|warlock| warlock.enabled)
    }

    pub fn connect_profile_mcp(&self) -> bool {
        self.mcp_tools && (!self.external_memory_connector
            || (self.memory_provider == MemoryProvider::External && self.memory_tool))
    }

    pub(crate) fn memory_config(&self, scheduled: bool, native_enrolled: bool) -> crate::memory::MemoryConfig {
        let notes = !scheduled && self.memory_provider.resolve(native_enrolled) == MemoryProvider::Notes;
        crate::memory::MemoryConfig {
            memory_enabled: notes && self.memory_enabled,
            user_profile_enabled: notes && self.user_profile_enabled,
            memory_char_limit: self.memory_char_limit,
            user_char_limit: self.user_char_limit,
        }
    }
    /// Compose the preview of one tool result within the profile's output budget.
    ///
    /// A bounded result keeps both ends of every oversized field, so a failing
    /// command's last diagnostic is not the part the preview drops. The byte
    /// limit applies to the serialized preview, elision markers included, and a
    /// marker names the retained process log only when the result carries a
    /// handle `process_manage` accepts.
    pub(crate) fn bound_tool_result(&self,text:String)->String {
        let Ok(data)=serde_json::from_str::<serde_json::Value>(&text) else {
            return self.preview_text(&text,self.tool_output_bytes,None).unwrap_or(text);
        };
        if text.len()<=self.tool_output_bytes && self.within_limits(&data) { return text; }
        let hint=log_hint(&data);
        // The keys, the scalars and the JSON syntax keep their bytes; the rest
        // of the budget is split between the text fields by size, so the
        // largest output keeps the largest window.
        let text_bytes=string_bytes(&data);
        let mut available=self.tool_output_bytes.saturating_sub(overhead(&data));
        for _ in 0..8 {
            let encoded=self.windowed(&data,available,text_bytes,hint.as_deref()).to_string();
            if encoded.len()<=self.tool_output_bytes { return encoded; }
            // Escaping scales with the text kept and whole lines only move the
            // envelope in line-sized steps, so step below the overrun.
            let over=encoded.len()-self.tool_output_bytes;
            available=available.saturating_sub(over+over/8).saturating_sub(available/32).saturating_sub(1);
            if available<=PREVIEW_MARKER_BYTES { break; }
        }
        self.compact(&data,hint.as_deref())
    }
    pub(super) fn within_limits(&self,value:&serde_json::Value)->bool {
        match value {
            serde_json::Value::String(text)=>text.lines().count()<=self.tool_output_lines
                && text.lines().all(|line|line.chars().count()<=self.tool_output_line_length),
            serde_json::Value::Array(values)=>values.iter().all(|value|self.within_limits(value)),
            serde_json::Value::Object(values)=>values.iter().all(|(key,value)|{
                // A terminal ID is a continuation handle, even below its 43-character width.
                matches!(key.as_str(),"session_id"|"terminal_id") && value.as_str().is_some_and(crate::herdr::valid_id)
                    || self.within_limits(value)
            }),
            _=>true,
        }
    }
    /// Rewrite every oversized field into a head-and-tail window whose size is
    /// its share of `available`.
    fn windowed(&self,value:&serde_json::Value,available:usize,text_bytes:usize,hint:Option<&str>)->serde_json::Value {
        match value {
            serde_json::Value::String(text)=>{
                let share=share_of(text.len(),available,text_bytes,hint);
                self.preview_text(text,share,hint).map_or_else(||value.clone(),serde_json::Value::String)
            }
            serde_json::Value::Array(values)=>serde_json::Value::Array(values.iter()
                .map(|value|self.windowed(value,available,text_bytes,hint)).collect()),
            serde_json::Value::Object(values)=>serde_json::Value::Object(values.iter().map(|(key,value)|{
                // A terminal ID is a continuation handle, even below its 43-character width.
                if matches!(key.as_str(),"session_id"|"terminal_id") && value.as_str().is_some_and(crate::herdr::valid_id) {
                    return (key.clone(),value.clone());
                }
                (key.clone(),self.windowed(value,available,text_bytes,hint))
            }).collect()),
            _=>value.clone(),
        }
    }
    /// The visible window over one text field, or `None` when the whole field fits.
    fn preview_text(&self,text:&str,window:usize,hint:Option<&str>)->Option<String> {
        let lines:Vec<&str>=text.split_inclusive('\n').collect();
        let over_lines=lines.len()>self.tool_output_lines;
        let over_columns=lines.iter().any(|line|line.trim_end_matches('\n').chars().count()>self.tool_output_line_length);
        if !over_lines && !over_columns && text.len()<=window { return None; }
        let hint=hint.map(|hint|format!("; {hint}")).unwrap_or_default();
        let budget=window.saturating_sub(PREVIEW_MARKER_BYTES+hint.len());
        // The end of the output carries the diagnostic and the start its
        // provenance, so the window is split instead of truncated at the head.
        let tail_cap=if over_lines {(self.tool_output_lines/PREVIEW_TAIL_SHARE).max(1)}else{usize::MAX};
        // The marker takes a line of its own below the configured line limit.
        let head_cap=if over_lines {self.tool_output_lines.saturating_sub(tail_cap.min(self.tool_output_lines)+1)}else{lines.len()};
        let tail_budget=budget/PREVIEW_TAIL_SHARE;
        let head_budget=budget-tail_budget;
        let (mut head,mut kept)=(String::new(),0);
        for line in lines.iter().take(head_cap.min(lines.len())) {
            let line=clip_line(line,self.tool_output_line_length);
            if head.len()+line.len()>head_budget { break; }
            head.push_str(&line);kept+=1;
        }
        let (mut tail,mut kept_tail)=(String::new(),0);
        for line in lines.iter().rev().take(tail_cap.min(lines.len()-kept)) {
            let line=clip_line(line,self.tool_output_line_length);
            if tail.len()+line.len()>tail_budget { break; }
            tail.insert_str(0,&line);kept_tail+=1;
        }
        // The end of the field carries the diagnostic, so it keeps whatever the head
        // did not use — the whole window when no whole line fits in the head's share.
        let room=if head.is_empty() {budget} else {tail_budget};
        if tail.is_empty() && text.len().saturating_sub(head.len())>room {
            tail=tail_of(text,room).to_owned();
        }
        let omitted=text.len().saturating_sub(head.len()+tail.len());
        let skipped=lines.len()-kept-kept_tail;
        let mut marker=String::new();
        if !head.is_empty() && !head.ends_with('\n') { marker.push('\n'); }
        marker.push_str(&format!("[… {omitted} bytes"));
        match skipped {
            0=>{},
            skipped=>marker.push_str(&format!(" ({skipped} of {} lines)",lines.len())),
        }
        marker.push_str(" omitted");
        marker.push_str(&hint);
        marker.push_str(" …]\n");
        let preview=format!("{head}{marker}{tail}");
        // A marker longer than the field it replaces hides more than it shows.
        if preview.len()>=text.len() { return None; }
        Some(preview)
    }
    /// A budget too small for per-field windows still keeps the identity, the
    /// exit status and the head of the largest text field, and says what it cut.
    fn compact(&self,data:&serde_json::Value,hint:Option<&str>)->String {
        let mut object=serde_json::Map::new();
        for (key,value) in data.as_object().into_iter().flatten() {
            match value {
                // The handles and cursors a follow-up call needs keep their bytes.
                serde_json::Value::String(_) if matches!(key.as_str(),"session_id"|"terminal_id") => {
                    object.insert(key.clone(),value.clone());
                }
                // Text lives in `output` and containers are searched for it, so
                // cloning either would spend the budget twice.
                serde_json::Value::String(_)|serde_json::Value::Array(_)|serde_json::Value::Object(_)=>{},
                _=>{object.insert(key.clone(),value.clone());}
            }
        }
        object.insert("truncated".into(),serde_json::Value::Bool(true));
        let text=largest_text(data);
        let mut room=self.tool_output_bytes.saturating_sub(serde_json::Value::Object(object.clone()).to_string().len());
        for _ in 0..8 {
            let mut candidate=object.clone();
            let preview=self.preview_text(&text,room,hint).unwrap_or_else(||head_of(&text,room).to_owned());
            candidate.insert("output".into(),serde_json::Value::String(preview));
            let encoded=serde_json::Value::Object(candidate).to_string();
            if encoded.len()<=self.tool_output_bytes { return encoded; }
            // A quote or a backslash costs two bytes, so the window is scaled by
            // how far the serialized envelope overshot rather than stepped below it.
            room=room.saturating_mul(self.tool_output_bytes).checked_div(encoded.len())
                .unwrap_or_default().saturating_sub(1);
        }
        // No window fits beside the scalars: keep the handles and say the rest went.
        object.insert("output".into(),serde_json::Value::String(String::new()));
        serde_json::Value::Object(object).to_string()
    }
}

/// Bytes a mid-field elision marker adds beyond the counts it interpolates.
const PREVIEW_MARKER_BYTES:usize=128;
/// The share of a window kept for the end of the output.
const PREVIEW_TAIL_SHARE:usize=5;

/// One field's share of the room left for text, never less than its marker.
fn share_of(length:usize,available:usize,text_bytes:usize,hint:Option<&str>)->usize {
    let marker=PREVIEW_MARKER_BYTES+hint.map_or(0,str::len);
    available.saturating_mul(length).checked_div(text_bytes).unwrap_or_default().max(marker)
}

/// Bytes every string in a value holds: the denominator of the shares.
fn string_bytes(value:&serde_json::Value)->usize {
    match value {
        serde_json::Value::String(text)=>text.len(),
        serde_json::Value::Array(values)=>values.iter().map(string_bytes).sum(),
        serde_json::Value::Object(values)=>values.values().map(string_bytes).sum(),
        _=>0,
    }
}

/// The serialized envelope with every string emptied: the bytes no window can use.
fn overhead(value:&serde_json::Value)->usize {
    fn blank(value:&serde_json::Value)->serde_json::Value {
        match value {
            serde_json::Value::String(_)=>String::new().into(),
            serde_json::Value::Array(values)=>values.iter().map(blank).collect::<Vec<_>>().into(),
            serde_json::Value::Object(values)=>values.iter()
                .map(|(key,value)|(key.clone(),blank(value))).collect::<serde_json::Map<_,_>>().into(),
            _=>value.clone(),
        }
    }
    blank(value).to_string().len()
}

/// One line within the profile's character limit, both of its ends kept.
fn clip_line(line:&str,columns:usize)->String {
    let body=line.trim_end_matches('\n');
    if body.chars().count()<=columns { return line.to_owned(); }
    let keep=columns.saturating_sub(1);
    let head:String=body.chars().take(keep*3/4).collect();
    let tail:String=body.chars().rev().take(keep-keep*3/4).collect::<Vec<_>>().into_iter().rev().collect();
    format!("{head}…{tail}{}",if line.ends_with('\n'){"\n"}else{""})
}

/// The first `bytes` of `text`, never inside a character.
fn head_of(text:&str,bytes:usize)->&str {
    let end=text.char_indices().map(|(index,ch)|index+ch.len_utf8())
        .take_while(|&end|end<=bytes).last().unwrap_or_default();
    &text[..end]
}

/// The last `bytes` of `text`, never inside a character.
fn tail_of(text:&str,bytes:usize)->&str {
    let start=text.char_indices().map(|(index,_)|index).find(|&index|text.len()-index<=bytes).unwrap_or(text.len());
    &text[start..]
}

/// Name the retained process log only when the result carries a handle
/// `process_manage` accepts and an outcome that exists to page. A terminal
/// result is committed to its receipt before it is returned, so the handle is
/// the evidence that the log survived the result.
fn log_hint(data:&serde_json::Value)->Option<String> {
    let id=data.get("session_id")?.as_str()?;
    let handle=id.strip_prefix("proc_").is_some_and(|token|token.len()==24&&token.bytes().all(|b|b.is_ascii_hexdigit()))
        ||crate::herdr::valid_id(id);
    if !handle||data.get("status").and_then(serde_json::Value::as_str)==Some("unknown") { return None; }
    Some(format!("read the retained output with process_manage {{\"action\":\"log\",\"session_id\":\"{id}\"}}"))
}

/// The longest string anywhere in a result: the output worth keeping.
fn largest_text(value:&serde_json::Value)->String {
    match value {
        serde_json::Value::String(text)=>text.clone(),
        serde_json::Value::Array(values)=>values.iter().map(largest_text).max_by_key(String::len).unwrap_or_default(),
        serde_json::Value::Object(values)=>values.values().map(largest_text).max_by_key(String::len).unwrap_or_default(),
        _=>String::new(),
    }
}

#[cfg(test)]
mod memory_provider_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn existing_profile_keeps_its_notes_preferences_when_switching_providers() {
        let profile = tempfile::tempdir().unwrap();
        fs::write(profile.path().join("agent-settings.json"), r#"{"user_profile_enabled":false}"#).unwrap();
        let settings = ProfileSettings::load(profile.path()).unwrap();
        assert_eq!(settings.memory_provider, MemoryProvider::Auto);
        assert!(settings.memory_config(false, false).memory_enabled);
        assert!(!settings.memory_config(false, false).user_profile_enabled);
        assert!(!settings.memory_config(false, true).memory_enabled);

        for name in ["reliquary", "off", "external", "notes"] {
            let changes = json!({"memory_provider": name});
            ProfileSettings::update(profile.path(), changes.as_object().unwrap()).unwrap();
            let saved = ProfileSettings::load(profile.path()).unwrap();
            assert_eq!(json!(saved.memory_provider), name);
            for enrolled in [false, true] {
                let notes = saved.memory_config(false, enrolled);
                assert_eq!(notes.memory_enabled, name == "notes");
                assert!(!notes.user_profile_enabled);
                assert!(!saved.memory_config(true, enrolled).memory_enabled);
            }
        }
        let unknown = json!({"memory_provider": "typo"});
        assert!(ProfileSettings::update(profile.path(), unknown.as_object().unwrap()).is_err());
        assert_eq!(ProfileSettings::load(profile.path()).unwrap().memory_provider, MemoryProvider::Notes);
    }

    #[test]
    fn list_settings_allow_added_defaults_but_require_each_input_in_order() {
        let requested = json!([{"model":"first"}, {"model":"second"}]);
        let saved = json!([{"model":"first","provider":"chat"}, {"model":"second"}]);
        assert!(settings_retained(&requested, &saved));
        assert!(!settings_retained(&saved, &requested));
        assert!(!settings_retained(&requested, &json!([{"model":"first"}])));
        assert!(!settings_retained(&requested, &json!([{"model":"second"}, {"model":"first"}])));
        assert!(!settings_retained(&json!([{"model":"first"}]), &saved));
    }

    #[test]
    fn connector_transaction_persists_only_an_accepted_edit_to_current_settings() {
        let root = tempfile::tempdir().unwrap();
        let prior = ProfileSettings::update_dotted(root.path(), "clock_tools", json!(false)).unwrap();
        let saved = ProfileSettings::transact(root.path(), |current| {
            assert_eq!(current, &prior);
            Ok(ProfileSettings { mcp_tools: false, ..current.clone() })
        }).unwrap();
        assert!(!saved.mcp_tools && !saved.clock_tools);
        assert_eq!(ProfileSettings::load(root.path()).unwrap(), saved);

        let rejected = ProfileSettings::transact(root.path(), |current| {
            ensure!(current == &prior, "stale connector revision");
            Ok(prior.clone())
        });
        assert_eq!(rejected.unwrap_err().to_string(), "stale connector revision");
        assert_eq!(ProfileSettings::load(root.path()).unwrap(), saved);
    }

    #[test]
    fn config_can_clear_an_mcp_exclusion_list_without_ignoring_unknown_keys() {
        let root = tempfile::tempdir().unwrap();
        let url = "https://example.org/mcp";
        let update = |tools| ProfileSettings::update_dotted(
            root.path(), "mcp_server_settings", json!({(url):{"tools":tools}}),
        );
        let first = update(json!({"exclude":["write_*"]})).unwrap();
        assert!(!first.mcp_server_settings[url].tools.allows("write_file"));
        assert!(update(json!({"excldue":[]})).is_err());
        assert!(!ProfileSettings::load(root.path()).unwrap().mcp_server_settings[url].tools.allows("write_file"));
        let cleared = update(json!({"exclude":[]})).unwrap();
        assert!(cleared.mcp_server_settings[url].tools.allows("write_file"));
        let denied = update(json!({"include":[]})).unwrap();
        assert!(!denied.mcp_server_settings[url].tools.allows("write_file"));
        let reset = update(json!({"include":null})).unwrap();
        assert!(reset.mcp_server_settings[url].tools.allows("write_file"));
    }

    #[test]
    fn top_level_updates_keep_defaults_but_reject_unrecognized_nested_settings() {
        let root = tempfile::tempdir().unwrap();
        let update = |value| ProfileSettings::update_dotted(root.path(), "mcp_server_settings", value);
        let good = json!({"https://example.org/mcp":{"sampling":{"enabled":true}}});
        let prior = update(good).unwrap();
        assert!(prior.mcp_server_settings["https://example.org/mcp"].sampling.enabled);
        for value in [
            json!({"https://example.org/mcp":{"sampling":{"enabled":false,"typo":null}}}),
            json!({"https://example.org/mcp":{"wrong":true}}),
        ] {
            assert!(update(value).is_err());
            assert_eq!(ProfileSettings::load(root.path()).unwrap().mcp_server_settings, prior.mcp_server_settings);
        }
        let routing = json!({"only":["vendor-a","vendor-b"]});
        let next = ProfileSettings::update_dotted(root.path(), "provider_routing", routing.clone()).unwrap();
        assert_eq!(json!(next.provider_routing), routing);
    }

    #[test]
    fn dotted_updates_keep_sibling_keys_under_concurrency_and_set_unset_fallbacks() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path().to_owned();
        let mut handles = vec![];
        for worker in 0..8 {
            let root = root.clone();
            handles.push(std::thread::spawn(move || {
                for round in 0..5 {
                    ProfileSettings::update_dotted(&root, &format!("memory_shared_project_rels.t{worker}_{round}"), json!(round.to_string())).unwrap();
                }
            }));
        }
        for handle in handles { handle.join().unwrap(); }
        let saved = ProfileSettings::load(&root).unwrap();
        assert_eq!(saved.memory_shared_project_rels.len(), 40);

        let fallbacks = json!([{"provider": "chat", "model": "fixture-model"}]);
        ProfileSettings::update_dotted(&root, "fallback_providers", fallbacks.clone()).unwrap();
        assert_eq!(json!(ProfileSettings::load(&root).unwrap().fallback_providers), fallbacks);
        let delegation = json!([{"provider": "chat", "model": "fixture-model-2"}]);
        ProfileSettings::update_dotted(&root, "delegation_fallback_providers", delegation.clone()).unwrap();
        assert_eq!(json!(ProfileSettings::load(&root).unwrap().delegation_fallback_providers), delegation);
        assert!(ProfileSettings::update_dotted(&root, "nope", json!(1)).is_err());
        assert!(ProfileSettings::update_dotted(&root, "settings_version", json!(9)).is_err());

        // Clearing a saved skip-serialized leaf succeeds and saves; clearing
        // an unknown leaf under the same parent still errors.
        ProfileSettings::update_dotted(&root, "delegation", json!({"routes":{"backup":{"provider":"chat","model":"fixture-model","provider_group":"team"}}})).unwrap();
        ProfileSettings::update_dotted(&root, "delegation.routes.backup.provider_group", serde_json::Value::Null).unwrap();
        assert_eq!(ProfileSettings::load(&root).unwrap().delegation.routes["backup"].provider_group, None);
        assert!(ProfileSettings::update_dotted(&root, "delegation.routes.backup.typo", serde_json::Value::Null).is_err());

        // Changing memory_provider advances its revision exactly once per
        // actual change; rewriting the same value does not.
        let before = ProfileSettings::load(&root).unwrap().memory_provider_revision;
        ProfileSettings::update_dotted(&root, "memory_provider", json!("off")).unwrap();
        assert_eq!(ProfileSettings::load(&root).unwrap().memory_provider_revision, before + 1);
        ProfileSettings::update_dotted(&root, "memory_provider", json!("off")).unwrap();
        assert_eq!(ProfileSettings::load(&root).unwrap().memory_provider_revision, before + 1);

        // A nested object leaf must round-trip exactly; a partial object
        // whose serialization fills defaults is not a silent success.
        assert!(ProfileSettings::update_dotted(&root, "delegation.roles.backup", json!({"max_depth": 2})).is_err());
    }

    #[test]
    fn only_a_designated_memory_connector_follows_the_provider_choice() {
        let mut settings = ProfileSettings::default();
        for mode in [MemoryProvider::Auto, MemoryProvider::Reliquary, MemoryProvider::Notes,
                     MemoryProvider::Off, MemoryProvider::External, MemoryProvider::Plugin("recall".into())] {
            let external = mode == MemoryProvider::External;
            settings.memory_provider = mode;
            settings.external_memory_connector = false;
            assert!(settings.connect_profile_mcp());
            settings.external_memory_connector = true;
            assert_eq!(settings.connect_profile_mcp(), external);
        }
        settings.mcp_tools = false;
        assert!(!settings.connect_profile_mcp());
        settings.mcp_tools = true;
        settings.memory_tool = false;
        assert!(!settings.connect_profile_mcp());
        settings.external_memory_connector = false;
        assert!(settings.connect_profile_mcp());
    }

    #[test]
    fn native_grant_changes_advance_once_and_leave_other_providers_alone() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let update = |patch: serde_json::Value| {
            ProfileSettings::update(root, patch.as_object().unwrap()).unwrap().memory_provider_revision
        };
        let grant = |name| {
            ProfileSettings::update_dotted(root, "memory_shared_project_rels.site", json!(name))
                .unwrap().memory_provider_revision
        };
        assert_eq!(grant("a.rel"), 1);
        assert_eq!(grant("a.rel"), 1);
        assert_eq!(grant("b.rel"), 2);
        assert_eq!(update(json!({"memory_shared_project_rels":{}})), 3);
        assert_eq!(update(json!({"memory_shared_phylactery":"private.phy"})), 4);
        assert_eq!(update(json!({"memory_provider":"reliquary","memory_shared_phylactery":null})), 5);
        assert_eq!(grant("a.rel"), 6);
        assert_eq!(update(json!({"memory_provider":"external"})), 7);
        assert_eq!(grant("unrelated.rel"), 7);
        assert_eq!(update(json!({"memory_shared_phylactery":"other.phy"})), 7);
        assert_eq!(ProfileSettings::load(root).unwrap().memory_provider_revision, 7);
    }

    #[test]
    fn selection_and_activation_changes_persist_a_new_revision() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        let select = |name: &str| {
            ProfileSettings::update(root, json!({"memory_provider": name}).as_object().unwrap())
        };
        let plugin = select("plugin:recall").unwrap();
        assert_eq!(plugin.memory_provider, MemoryProvider::Plugin("recall".into()));
        assert_eq!(plugin.memory_provider_revision, 1);
        assert_eq!(select("plugin:recall").unwrap().memory_provider_revision, 1);
        assert_eq!(select("off").unwrap().memory_provider_revision, 2);
        assert_eq!(select("plugin:recall").unwrap().memory_provider_revision, 3);
        assert_eq!(ProfileSettings::invalidate_plugin_memory(root, "other").unwrap().memory_provider_revision, 3);
        assert_eq!(ProfileSettings::invalidate_plugin_memory(root, "recall").unwrap().memory_provider_revision, 4);
        assert!(select("plugin:../recall").is_err());
        let saved = ProfileSettings::load(root).unwrap();
        assert_eq!(saved.memory_provider.as_id(), "plugin:recall");
        assert_eq!(saved.memory_provider_revision, 4);
    }
}

#[cfg(test)]
mod approval_tests {
    use super::*;
    #[test]
    fn the_former_iteration_limit_is_replaced_only_where_it_was_the_default() {
        let root=tempfile::tempdir().unwrap();
        let write=|text:&str|std::fs::write(root.path().join("agent-settings.json"),text).unwrap();
        write(r#"{"max_turns":8}"#);
        assert_eq!(ProfileSettings::load(root.path()).unwrap().max_turns,90);
        write(r#"{"max_turns":20}"#);
        assert_eq!(ProfileSettings::load(root.path()).unwrap().max_turns,20);
        let chosen=serde_json::json!({"max_turns":8});
        ProfileSettings::update(root.path(),chosen.as_object().unwrap()).unwrap();
        assert_eq!(ProfileSettings::load(root.path()).unwrap().max_turns,8);
    }
    #[test]
    fn approval_modes() {
        let mut s=ProfileSettings::default();
        assert_eq!(s.approval_mode,"smart");
        assert!(!s.needs_approval("read_file",false,false));
        assert!(s.needs_approval("write_file",true,false));
        assert!(s.needs_approval("remote_tool",false,true));
        assert!(s.needs_approval("memory",false,false));
        s.approval_mode="manual".into(); assert!(s.needs_approval("get_current_time",false,false));
        s.approval_mode="off".into(); assert!(!s.needs_approval("write_file",true,true));
        s.approval_mode="sometimes".into(); assert!(s.validate().is_err());
    }
}
#[cfg(test)]
mod tool_result_preview_tests {
    use super::*;
    use serde_json::{json, Value};

    const HANDLE: &str = "proc_0123456789abcdef01234567";

    fn terminal(output: &str, exit_code: i64) -> String {
        json!({"output":output,"stdout":output,"stderr":"","truncated":false,
            "session_id":HANDLE,"pid":4242,"status":"exited","exit_code":exit_code,"cwd":"C:\\work"}).to_string()
    }

    /// The ends a preview kept and the counts its marker claims they left out.
    fn elision(text: &str) -> (String, usize, String, String) {
        let open = text.find("[… ").expect("elision marker");
        let close = open + text[open..].find(" …]\n").expect("closed marker");
        let marker = &text[open + "[… ".len()..close];
        let omitted = marker.split(' ').next().unwrap().replace(',', "").parse::<usize>().expect("omitted bytes");
        let end = close + " …]\n".len();
        (text[..open].to_owned(), omitted, marker.to_owned(), text[end..].to_owned())
    }

    #[test]
    fn a_long_failing_command_keeps_both_ends_the_exit_status_and_the_log_handle() {
        let settings = ProfileSettings::default();
        let mut output = String::new();
        for i in 1..=2600 { output.push_str(&format!("compiling crate number {i}\n")); }
        output.push_str("error: could not compile `mercury` (bin \"mercury-desktop\")\n");
        let bounded = settings.bound_tool_result(terminal(&output, 1));
        assert!(bounded.len() <= settings.tool_output_bytes, "{} bytes exceeds {}", bounded.len(), settings.tool_output_bytes);
        let shown: Value = serde_json::from_str(&bounded).expect("the preview is one JSON result");
        assert_eq!(shown["exit_code"], 1, "the exit status is not part of the preview");
        assert_eq!(shown["session_id"], HANDLE, "the process handle survives the preview");
        let text = shown["output"].as_str().expect("visible output");
        assert!(text.starts_with("compiling crate number 1\n"), "the beginning is kept");
        assert!(text.ends_with("error: could not compile `mercury` (bin \"mercury-desktop\")\n"),
            "the diagnostic at the end is kept");
        let (head, omitted, marker, tail) = elision(text);
        assert!(output.starts_with(&head) && output.ends_with(&tail), "the ends are the command's own bytes");
        assert_eq!(head.len() + tail.len() + omitted, output.len(), "the marker counts every byte it dropped");
        assert!(marker.contains("process_manage") && marker.contains(HANDLE), "the retained log is named: {marker}");
        assert!(shown["stdout"].as_str().is_some_and(|stdout| stdout.len() < output.len()),
            "the alias field is bounded with the same rules");
    }

    #[test]
    fn a_short_result_is_returned_byte_for_byte() {
        let settings = ProfileSettings::default();
        let text = terminal("ok\n", 0);
        assert_eq!(settings.bound_tool_result(text.clone()), text, "an ordinary result is untouched");
        let plain = settings.bound_tool_result("plain tool text".into());
        assert_eq!(plain, "plain tool text", "a non-JSON result below the budget is untouched");
    }

    #[test]
    fn multibyte_and_escaped_output_keeps_both_ends_inside_the_byte_budget() {
        let settings = ProfileSettings { tool_output_bytes: 2048, ..Default::default() };
        let mut output = String::from("開始: ビルド\n");
        for i in 0..400 { output.push_str(&format!("行 {i} \"quoted\" \\ backslash \t tab\n")); }
        output.push_str("失敗: 診断はここ\n");
        let bounded = settings.bound_tool_result(terminal(&output, 101));
        assert!(bounded.len() <= 2048, "{} bytes exceeds the serialized budget", bounded.len());
        let shown: Value = serde_json::from_str(&bounded).expect("escaped output stays one JSON result");
        assert_eq!(shown["exit_code"], 101, "the exit status survives escaping");
        assert_eq!(shown["session_id"], HANDLE, "the handle survives escaping");
        let text = shown["output"].as_str().expect("visible output");
        assert!(text.starts_with("開始: ビルド\n"), "the multibyte beginning is kept");
        assert!(text.ends_with("失敗: 診断はここ\n"), "the multibyte diagnostic is kept");
    }

    #[test]
    fn a_result_without_a_process_handle_names_no_log() {
        let settings = ProfileSettings::default();
        let mut output = String::new();
        for i in 1..=2600 { output.push_str(&format!("line {i}\n")); }
        let bounded = settings.bound_tool_result(json!({"output":output,"exit_code":1,"timed_out":false}).to_string());
        assert!(bounded.len() <= settings.tool_output_bytes);
        assert!(bounded.contains("omitted"), "the elision is still marked");
        assert!(!bounded.contains("process_manage"), "no retained result means no log to name");
    }

    #[test]
    fn an_unconfirmed_owner_names_no_log() {
        let settings = ProfileSettings::default();
        let mut output = String::new();
        for i in 1..=2600 { output.push_str(&format!("line {i}\n")); }
        let bounded = settings.bound_tool_result(json!({"output":output,"session_id":HANDLE,"status":"unknown"}).to_string());
        assert!(bounded.contains("omitted"));
        assert!(!bounded.contains("process_manage"), "an unknown outcome has no log to page");
    }

    /// A result of `lines` uniform ten-byte lines, so a window's geometry is readable.
    fn uniform(lines: usize) -> String {
        (1..=lines).map(|i| format!("{i:02}abcdefg\n")).collect()
    }

    #[test]
    fn the_window_keeps_five_head_lines_and_the_last_line() {
        let settings = ProfileSettings { tool_output_lines: 7, ..Default::default() };
        let output = uniform(40);
        assert_eq!(settings.preview_text(&output, 190, None).as_deref(), Some(
            "01abcdefg\n02abcdefg\n03abcdefg\n04abcdefg\n05abcdefg\n[… 340 bytes (34 of 40 lines) omitted …]\n40abcdefg\n"),
            "the line caps of a seven-line window: five head lines, one tail line, no spare byte");
    }

    #[test]
    fn a_hint_is_paid_for_out_of_the_window() {
        let settings = ProfileSettings { tool_output_lines: 7, ..Default::default() };
        let output = uniform(40);
        assert_eq!(settings.preview_text(&output, 190, Some("read the log")).as_deref(), Some(
            "01abcdefg\n02abcdefg\n03abcdefg\n[… 361 bytes (37 of 40 lines) omitted; read the log …]\n0abcdefg\n"),
            "the marker's own hint shrinks the window instead of overrunning the budget");
    }

    #[test]
    fn a_last_line_that_outgrew_the_window_keeps_its_last_bytes() {
        let settings = ProfileSettings { tool_output_lines: 7, ..Default::default() };
        let output = uniform(40);
        assert_eq!(settings.preview_text(&output, 170, Some("read the log")).as_deref(), Some(
            "01abcdefg\n02abcdefg\n[… 375 bytes (38 of 40 lines) omitted; read the log …]\ndefg\n"),
            "when no whole tail line fits, the window keeps the bytes at the end of the field");
    }

    #[test]
    fn a_clipped_window_keeps_the_same_number_of_lines_from_both_ends() {
        let settings = ProfileSettings { tool_output_line_length: 10, ..Default::default() };
        let output: String = (1..=30).map(|_| format!("{}\n", "y".repeat(11))).collect();
        let preview = settings.preview_text(&output, 388, None).expect("a clipped window");
        assert_eq!(preview.len(), 305, "{preview}");
        assert_eq!(preview.matches("yyyyyy…yyy\n").count(), 20, "sixteen head lines and four tail lines");
        assert!(preview.contains("[… 100 bytes (10 of 30 lines) omitted …]"), "{preview}");
        assert!(!preview.contains("yyyyyyyyyy\n"), "no retained line exceeds the character limit");
    }

    #[test]
    fn an_overlong_single_line_puts_the_marker_on_its_own_line() {
        let settings = ProfileSettings { tool_output_line_length: 10, ..Default::default() };
        assert_eq!(settings.preview_text(&"x".repeat(45), 333, None).as_deref(),
            Some("xxxxxx…xxx\n[… 33 bytes omitted …]\n"),
            "the marker never runs into the line it follows, and no tail window repeats the head");
        assert_eq!(settings.preview_text(&"x".repeat(45), 293, None).as_deref(),
            Some("xxxxxx…xxx\n[… 33 bytes omitted …]\n"),
            "a tail window that would only repeat the head's bytes is not added");
    }

    #[test]
    fn a_line_at_the_character_limit_is_not_over_it() {
        let settings = ProfileSettings { tool_output_line_length: 10, ..Default::default() };
        let text = "{\"output\": \"0123456789\", \"exit_code\": 0}";
        assert_eq!(settings.bound_tool_result(text.into()), text,
            "a field exactly at the limit is within it, and the caller's bytes are kept");
    }

    #[test]
    fn a_field_over_a_limit_is_windowed_even_inside_an_array() {
        let settings = ProfileSettings { tool_output_line_length: 20, tool_output_bytes: 1000, ..Default::default() };
        let output: String = (1..=3).map(|_| format!("{}\n", "b".repeat(200))).collect();
        let shown: Value = serde_json::from_str(&settings.bound_tool_result(json!({"items":[output]}).to_string())).unwrap();
        let text = shown["items"][0].as_str().expect("the array member stays a string");
        assert!(text.starts_with("bbbbbbbbbbbbbb…bbbbb\n"), "each over-long line keeps both of its ends: {text}");
        assert!(text.contains(" bytes omitted …]"), "the elision is marked: {text}");
        assert!(text.ends_with("b\n"), "the last line keeps its end");
    }

    #[test]
    fn a_field_at_the_line_limit_with_no_excess_is_left_alone() {
        let settings = ProfileSettings { tool_output_lines: 7, ..Default::default() };
        assert_eq!(settings.preview_text(&uniform(7), 230, None), None, "a field within every limit is whole");
        let windowed = settings.preview_text(&uniform(30), 500, None).expect("a window over thirty lines");
        assert!(windowed.len() < 300 && windowed.contains("omitted"),
            "a field over the line limit is windowed even when its bytes fit the window");
        let settings = ProfileSettings { tool_output_lines: 100, ..Default::default() };
        let wide: String = (1..=100).map(|_| format!("{}\n", "a".repeat(40))).collect();
        assert_eq!(settings.preview_text(&wide, 5000, None), None,
            "a hundred lines against a hundred-line limit is not an overflow");
    }

    #[test]
    fn an_array_of_text_is_windowed_like_a_string() {
        let settings = ProfileSettings::default();
        let mut output = String::new();
        for i in 1..=2600 { output.push_str(&format!("line {i}\n")); }
        let bounded = settings.bound_tool_result(json!({"items":[output]}).to_string());
        assert!(bounded.contains("omitted"), "the nested text is windowed");
        assert!(!bounded.contains("\"truncated\""), "the result kept its shape: {}", &bounded[..bounded.len().min(120)]);
        assert!(bounded.len() < 50_000 && serde_json::from_str::<Value>(&bounded).is_ok());
    }

    #[test]
    fn only_a_handle_process_manage_accepts_is_kept_whole() {
        let settings = ProfileSettings { tool_output_line_length: 10, ..Default::default() };
        let bounded = settings.bound_tool_result(json!({"output":"ok","session_id":"proc_000000000000000000000000"}).to_string());
        assert!(bounded.contains("proc_000000000000000000000000"), "the continuation handle survives: {bounded}");
        let long = format!("proc_{}", "z".repeat(200));
        let bounded = settings.bound_tool_result(json!({"output":"ok","session_id":long}).to_string());
        assert!(!bounded.contains(&"z".repeat(30)), "an id no tool accepts is windowed with the rest: {bounded}");
        assert!(bounded.contains("193 bytes omitted"), "{bounded}");
    }

    #[test]
    fn a_budget_too_small_for_a_marker_keeps_the_scalars_and_says_it_cut_the_rest() {
        let settings = ProfileSettings { tool_output_bytes: 256, ..Default::default() };
        let mut output = String::new();
        for i in 1..=2600 { output.push_str(&format!("compiling crate number {i}\n")); }
        let mut value = serde_json::Map::new();
        value.insert("output".into(), json!(output));
        value.insert("stdout".into(), json!(output));
        for k in 0..4 { value.insert(format!("field{k}"), json!("scalar-text-value")); }
        value.insert("exit_code".into(), json!(1));
        value.insert("pid".into(), json!(4242));
        value.insert("status".into(), json!("exited"));
        let bounded = settings.bound_tool_result(Value::Object(value).to_string());
        assert!(bounded.len() <= 256, "{} bytes exceeds the budget", bounded.len());
        let shown: Value = serde_json::from_str(&bounded).expect("the floor is still one JSON result");
        assert_eq!(shown["truncated"], true, "the floor says what it cut");
        assert_eq!(shown["exit_code"], 1, "the exit status survives the floor");
        assert_eq!(shown["pid"], 4242, "the process id survives the floor");
        assert!(shown["output"].as_str().is_some_and(|text| text.contains("omitted")), "{bounded}");
    }

    #[test]
    fn the_preview_uses_the_serialized_budget_to_its_last_byte() {
        let settings = ProfileSettings::default();
        let mut output = String::new();
        for i in 1..=2600 { output.push_str(&format!("compiling crate number {i}\n")); }
        let bounded = settings.bound_tool_result(terminal(&output, 1));
        let shown: Value = serde_json::from_str(&bounded).unwrap();
        let text = shown["output"].as_str().unwrap();
        assert_eq!(bounded.len(), 48_152, "the shrink loop lands on this exact serialized size");
        assert!(text.contains("[… 48714 bytes (1751 of 2600 lines) omitted;"), "{}", &text[..text.len().min(120)]);
        assert!(bounded.len() <= settings.tool_output_bytes);
    }

    #[test]
    fn the_helper_units_are_exact() {
        assert_eq!(share_of(100, 4000, 1000, None), 400, "a field gets its share of the room left for text");
        assert_eq!(share_of(1000, 4000, 1000, None), 4000, "a field that holds all the text gets all the room");
        assert_eq!(share_of(10, 4000, 1000, Some(&"h".repeat(10))), 138, "a field never gets less than its own marker");
        assert_eq!(string_bytes(&json!({"a":"xyz","b":["12","345"],"c":7})), 8, "only strings hold text bytes");
        assert_eq!(overhead(&json!({"a":"xyz"})), 8, "the envelope with its strings emptied");
        assert_eq!(overhead(&json!({"a":["xyz"]})), 10, "nested strings are emptied too");
        assert_eq!(clip_line("abcdefghij\n", 5), "abc…j\n", "one long line keeps both of its ends");
        assert_eq!(clip_line("abc\n", 5), "abc\n", "a line within the limit is untouched");
        assert_eq!(head_of("héllo", 2), "h", "a cut inside a character moves back to its start");
        assert_eq!(head_of("héllo", 3), "hé");
        assert_eq!(head_of("abc", 2), "ab");
        assert_eq!(tail_of("héllo", 4), "llo", "a cut inside a character moves forward to its start");
        assert_eq!(tail_of("héllo", 2), "lo");
        assert_eq!(tail_of("abc", 2), "bc");
        assert_eq!(tail_of("abc", 0), "", "a zero-byte tail is empty, not the whole text");
        assert_eq!(tail_of("h\u{e9}llo", 5), "\u{e9}llo", "a tail starting on a character keeps it");
        assert_eq!(largest_text(&json!({"a":"xx","b":["longest!"]})), "longest!", "an array is searched");
        assert_eq!(largest_text(&json!({"a":"xx","b":{"c":"longest!"}})), "longest!", "an object is searched");
        assert_eq!(largest_text(&json!({"a":"longest!"})), "longest!", "a plain string is its own text");
        assert_eq!(largest_text(&json!(7)), "", "a result without text has none to keep");
    }

    #[test]
    fn the_log_hint_names_a_handle_process_manage_can_page() {
        assert_eq!(log_hint(&json!({"session_id":HANDLE,"status":"exited"})).as_deref(),
            Some("read the retained output with process_manage {\"action\":\"log\",\"session_id\":\"proc_0123456789abcdef01234567\"}"),
            "a proc handle names its retained log");
        assert_eq!(log_hint(&json!({"session_id":"proc_abc","status":"exited"})), None,
            "a token shorter than a handle names nothing");
        assert_eq!(log_hint(&json!({"session_id":"proc_zzzzzzzzzzzzzzzzzzzzzzzz","status":"exited"})), None,
            "a token that is not hex names nothing");
        assert_eq!(log_hint(&json!({"session_id":HANDLE,"status":"unknown"})), None,
            "an unknown outcome has no log to page");
        assert_eq!(log_hint(&json!({"status":"exited"})), None, "a result without a handle names nothing");
    }

    #[test]
    fn a_single_long_line_at_the_floor_keeps_its_last_diagnostic() {
        let settings = ProfileSettings { tool_output_bytes: 512, ..Default::default() };
        let result = json!({
            "exit_code": 17,
            "session_id": "proc_0123456789abcdef01234567",
            "output": format!("{}error: disk full", "x".repeat(1700)),
        });
        let bounded = settings.bound_tool_result(result.to_string());
        assert_eq!(bounded.len(), 458, "the tail takes the window the head left: {bounded}");
        let shown: Value = serde_json::from_str(&bounded).unwrap();
        assert_eq!(shown["exit_code"], 17, "the exit status survives the floor: {bounded}");
        let text = shown["output"].as_str().expect("the output stays a string");
        assert!(text.ends_with("error: disk full"), "the last line is the diagnostic: {text}");
        assert!(text.contains("omitted"), "the elision is still marked: {text}");
    }

    #[test]
    fn the_floor_pays_for_escaped_text_out_of_its_window() {
        let settings = ProfileSettings { tool_output_bytes: 512, ..Default::default() };
        let result = json!({
            "exit_code": 17,
            "session_id": "proc_0123456789abcdef01234567",
            "output": "\"".repeat(400),
        });
        let bounded = settings.bound_tool_result(result.to_string());
        assert_eq!(bounded.len(), 274, "every kept quote costs two bytes: {bounded}");
        let shown: Value = serde_json::from_str(&bounded).unwrap();
        let text = shown["output"].as_str().expect("the output stays a string");
        assert!(text.contains("omitted"), "the elision is marked: {text}");
        assert!(text.ends_with("\"\""), "the end of the field is the part that is kept: {text}");
    }

    #[test]
    fn the_floor_bounds_nested_text_and_keeps_the_continuation_fields() {
        let settings = ProfileSettings { tool_output_bytes: 512, ..Default::default() };
        let results: Vec<Value> = (0..16).map(|i| json!(format!("{i:02}{}", "y".repeat(108)))).collect();
        let result = json!({
            "exit_code": 17,
            "session_id": "proc_0123456789abcdef01234567",
            "next_byte_offset": 4096,
            "more_output": true,
            "results": results,
        });
        let bounded = settings.bound_tool_result(result.to_string());
        assert_eq!(bounded.len(), 243, "the floor fits a 512-byte budget: {bounded}");
        let shown: Value = serde_json::from_str(&bounded).unwrap();
        assert_eq!(shown["exit_code"], 17, "the exit status survives: {bounded}");
        assert_eq!(shown["session_id"], "proc_0123456789abcdef01234567", "the handle survives: {bounded}");
        assert_eq!(shown["next_byte_offset"], 4096, "the cursor survives: {bounded}");
        assert_eq!(shown["more_output"], true, "the continuation flag survives: {bounded}");
        assert_eq!(shown["truncated"], true, "the elision is declared: {bounded}");
    }

    #[test]
    fn a_field_at_the_line_limit_is_windowed_by_its_columns_alone() {
        let settings = ProfileSettings { tool_output_lines: 7, tool_output_line_length: 10, ..Default::default() };
        let output: String = (1..=7).map(|i| format!("{i}{}\n", "z".repeat(199))).collect();
        let preview = settings.preview_text(&output, 1000, None).expect("a field over the character limit");
        assert_eq!(preview.matches("\u{2026}zzz\n").count(), 7,
            "seven lines against a seven-line limit are all kept, clipped: {preview}");
        assert!(!preview.contains(" of 7 lines"), "no line is dropped, so the marker names none: {preview}");
    }

    #[test]
    fn a_line_at_the_character_limit_leaves_the_byte_window_alone() {
        let settings = ProfileSettings { tool_output_lines: 7, tool_output_line_length: 10, ..Default::default() };
        let output: String = (1..=7).map(|i| format!("{i:02}abcdefgh\n")).collect();
        assert_eq!(settings.preview_text(&output, 140, None), None,
            "every line is exactly at the character limit and seven lines are the limit, so nothing opens the field");
        assert_eq!(settings.preview_text(&output, 60, None).map(|text| text.contains("omitted")), Some(true),
            "a window below the field's bytes still opens one");
    }

    #[test]
    fn the_line_and_character_limits_keep_both_ends_of_each_field() {
        let settings = ProfileSettings { tool_output_lines: 8, tool_output_line_length: 40, ..Default::default() };
        let mut output = String::new();
        for i in 1..=40 { output.push_str(&format!("line {i}\n")); }
        output.push_str(&format!("{}TAILTOKEN", "x".repeat(150)));
        let bounded = settings.bound_tool_result(json!({"output":output}).to_string());
        let shown: Value = serde_json::from_str(&bounded).unwrap();
        let text = shown["output"].as_str().expect("visible output");
        assert!(text.starts_with("line 1\n"), "the beginning is kept");
        assert!(text.ends_with("TAILTOKEN"), "the end of the last line is kept");
        assert!(text.lines().all(|line| line.chars().count() <= 40), "every retained line obeys the character limit");
        assert!(text.lines().count() <= settings.tool_output_lines, "the line limit holds");
        assert!(text.contains("omitted"), "the elision is marked");
    }
}

#[cfg(test)]
mod mcp_tool_filter_tests {
    use super::*;

    #[test]
    fn patterns_match_whole_names() {
        for (pattern, name, matches) in [
            ("delete_*", "delete_file", true),
            ("delete_*", "undelete_file", false),
            ("*_file", "read_file", true),
            ("read_?ile", "read_file", true),
            ("read", "read_file", false),
            ("*", "anything", true),
            ("a*b*c", "aXbYc", true),
            ("a*b*c", "aXbY", false),
            ("*ab", "aaab", true),
            ("*ab", "aaa", false),
            ("read_?ile", "read_ile", false),
            ("read_*", "read_", true),
        ] {
            let filter = McpToolFilter { include: Some(vec![pattern.into()]), exclude: vec![] };
            assert_eq!(filter.allows(name), matches, "{pattern} {name}");
        }
    }

    #[test]
    fn an_empty_or_oversized_filter_is_refused() {
        let filter = |include: Option<Vec<&str>>, exclude: Vec<&str>| McpToolFilter {
            include: include.map(|names| names.into_iter().map(str::to_owned).collect()),
            exclude: exclude.into_iter().map(str::to_owned).collect(),
        };
        assert!(filter(None, vec![" "]).validate().is_err());
        assert!(filter(None, vec!["x"; 257]).validate().is_err());
        assert!(filter(Some(vec![]), vec!["write_*"]).validate().is_ok());
        assert!(!filter(Some(vec![]), vec![]).allows("read_file"));
        assert!(filter(None, vec![]).allows("read_file"));
    }

    #[test]
    fn concurrent_mcp_server_filters_keep_both_choices() {
        let root = tempfile::tempdir().unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let workers: Vec<_> = [
            ("https://alpha.example/mcp", vec!["write_file"]),
            ("https://beta.example/mcp", vec!["delete_file"]),
        ]
        .into_iter()
        .map(|(url, exclude)| {
            let root = root.path().to_owned();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let filter = McpToolFilter {
                    include: None,
                    exclude: exclude.into_iter().map(str::to_owned).collect(),
                };
                for _ in 0..8 {
                    ProfileSettings::set_mcp_server_tools(&root, url, filter.clone()).unwrap();
                }
            })
        })
        .collect();
        for worker in workers { worker.join().unwrap(); }
        let saved = ProfileSettings::load(root.path()).unwrap();
        assert_eq!(saved.mcp_server_settings["https://alpha.example/mcp"].tools.exclude, ["write_file"]);
        assert_eq!(saved.mcp_server_settings["https://beta.example/mcp"].tools.exclude, ["delete_file"]);
        assert!(saved.mcp_server_settings["https://alpha.example/mcp"].tools.allows("delete_file"));
        assert!(saved.mcp_server_settings["https://beta.example/mcp"].tools.allows("write_file"));
    }
}
