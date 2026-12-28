//! MCP client for an explicitly configured tool server: Streamable HTTP, or a
//! local stdio process (Agent Plugins v1 `"type": "stdio"` servers).
use anyhow::{Context, Result, bail, ensure};
use crate::{plugin_worker::Worker, plugins::PluginAdmission};
use reqwest::Client;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::{Path, PathBuf}, sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const MAX_TOOLS: usize = 128;

#[cfg(test)]
mod client_tests;
mod http;
mod utilities;
pub(crate) use utilities::is_tool_method;
use http::Http;

const VERSION: &str = "2025-06-18";
/// A server that answers nothing must not hold a turn forever. Tools may work for a while.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const TOOL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug)]
struct AcknowledgedError(String);

impl std::fmt::Display for AcknowledgedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for AcknowledgedError {}

pub(crate) fn acknowledges_effect(message: &Value) -> bool {
    message["jsonrpc"] == "2.0"
        && message.get("method").is_none()
        && match (message.get("result"), message.get("error")) {
            (Some(_), None) => true,
            (None, Some(error)) => error["code"].is_i64() && error["message"].is_string(),
            _ => false,
        }
}

enum Transport {
    Client(ClientMcp),
    Http(Http),
    Stdio { child: tokio::process::Child, stdin: tokio::process::ChildStdin, lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>> },
    Plugin { worker: Worker, context: Option<Arc<Value>> },
}

/// How to start a stdio server.
pub(crate) struct Stdio { pub command: String, pub args: Vec<String>, pub env: Vec<(String, String)>, pub cwd: std::path::PathBuf, pub inherit: crate::environment::Inherit }

impl Stdio {
    /// The process to spawn. It starts from [`crate::environment::plugin_process`], never from the
    /// app's whole environment.
    pub(crate) fn command(&self) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.command);
        command.args(&self.args).current_dir(&self.cwd).env_clear()
            .envs(crate::environment::plugin_process(std::env::vars_os(), &self.env, self.inherit));
        command
    }
}

pub(crate) struct Mcp {
    transport: Transport,
    admission: Option<PluginAdmission>,
    version: String,
    next_id: u32,
    /// Exposed name → (server-side tool name, definition).
    tools: BTreeMap<String, Value>,
    prefix: String,
    /// Mercury lifecycle hooks the server serves through `hermes/hook` (mercury-python-host).
    hooks: Vec<String>,
    authority: Option<Authority>,
    /// Which of the server's tools are offered, kept across a refresh of the list.
    filter: crate::settings::McpToolFilter,
    /// The server's `initialize` capabilities, which decide the generated resource and prompt tools.
    capabilities: Value,
}

#[derive(Clone)]
struct Authority {
    profile: PathBuf,
    owner: String,
    current: Arc<dyn Fn(&Path, &crate::settings::ProfileSettings) -> bool + Send + Sync>,
}

impl Authority {
    fn check(&self) -> Result<()> {
        let settings = crate::settings::ProfileSettings::load(&self.profile)?;
        ensure!(
            settings.mcp_tools && (self.current)(&self.profile, &settings),
            "MCP server configuration changed"
        );
        Ok(())
    }
}

fn server_reply(message: &Value) -> Option<Value> {
    let method = message.get("method")?.as_str()?;
    let id = message.get("id")?;
    if method == "ping" {
        Some(json!({"jsonrpc":"2.0","id":id,"result":{}}))
    } else {
        Some(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}))
    }
}

impl crate::settings::McpToolFilter {
    /// Whether the profile lets this server offer `tool`. Matching names is tool work, so it
    /// lives here and not with the saved filter.
    pub fn allows(&self, tool: &str) -> bool {
        let matches = |patterns: &[String]| patterns.iter().any(|pattern| crate::tools::glob_matches(pattern, tool));
        match &self.include {
            Some(include) => matches(include),
            None => !matches(&self.exclude),
        }
    }
}

type Reply = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send>>;
type Exchange = dyn Fn(String, Value) -> Reply + Send + Sync;

/// A client keeps its own transports and lends tools to one native turn.
#[derive(Clone)]
pub struct ClientMcp {
    pub name: String,
    pub fingerprint: String,
    pub active: Arc<dyn Fn() -> bool + Send + Sync>,
    pub send: Arc<Exchange>,
}

impl ClientMcp {
    async fn exchange(&self, method: &str, params: Value) -> Result<Value> {
        ensure!(
            matches!(method, "tools/list" | "tools/call"),
            "Only client tools are available"
        );
        ensure!((self.active)(), "Client tool grant ended");
        let reply = (self.send)(method.to_owned(), params).await?;
        ensure!((self.active)(), "Client tool grant ended");
        Ok(reply)
    }

    pub(crate) async fn connect(&self, profile: &Path) -> Result<Mcp> {
        let mut server = Mcp {
            transport: Transport::Client(self.clone()),
            admission: None,
            version: VERSION.into(),
            next_id: 0,
            tools: Default::default(),
            prefix: format!("client_{}", self.name),
            hooks: Vec::new(),
            authority: None,
            filter: Default::default(),
            capabilities: json!({"tools":{}}),
        };
        server.list_server_tools().await?;
        let active = self.active.clone();
        let home = profile.to_owned();
        let owner = format!("client-mcp:{}:{}", self.name, self.fingerprint);
        Ok(server.bound(profile, owner, move |path, _| path == home && active()))
    }
}

impl Mcp {
    #[cfg(test)]
    pub(crate) async fn connect(url:&str,token:Option<String>)->Result<Self>{ Self::connect_http(url, token, vec![], "mcp").await }
    pub(crate) async fn connect_http(url:&str,token:Option<String>,headers:Vec<(String,String)>,prefix:&str)->Result<Self>{
        Self::open_http(url, token, headers, prefix, None).await
    }

    pub(crate) async fn connect_installed_http(
        url: &str, token: Option<String>, headers: Vec<(String, String)>, prefix: &str,
        admission: PluginAdmission,
    ) -> Result<Self> {
        Self::open_http(url, token, headers, prefix, Some(admission)).await
    }

    async fn open_http(
        url: &str, token: Option<String>, headers: Vec<(String, String)>, prefix: &str,
        admission: Option<PluginAdmission>,
    ) -> Result<Self> {
        let url=crate::connector::validated(url)?;
        let client = Client::builder().connect_timeout(Duration::from_secs(15)).redirect(reqwest::redirect::Policy::none()).build()?;
        let transport = Transport::Http(Http::new(client, url, token, headers));
        Self { transport, admission, version: VERSION.into(), next_id: 0, tools: BTreeMap::new(), prefix: prefix.into(), hooks: vec![], authority: None, filter: Default::default(), capabilities: Value::Null }.handshake().await
    }

    pub(crate) async fn connect_installed_stdio(spec: Stdio, prefix: &str, admission: PluginAdmission) -> Result<Self> {
        Self::open_stdio(spec, prefix, Some(admission)).await
    }

    async fn open_stdio(spec: Stdio, prefix: &str, admission: Option<PluginAdmission>) -> Result<Self> {
        let mut command = spec.command();
        command.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).kill_on_drop(true);
        if let Some(admission) = &admission {
            admission.verify_for_dispatch().await?;
        }
        let mut child = command.spawn().with_context(|| format!("Could not start {}", spec.command))?;
        let stdin = child.stdin.take().context("No stdin")?;
        let lines = BufReader::new(child.stdout.take().context("No stdout")?).lines();
        Self { transport: Transport::Stdio { child, stdin, lines }, admission, version: VERSION.into(), next_id: 0, tools: BTreeMap::new(), prefix: prefix.into(), hooks: vec![], authority: None, filter: Default::default(), capabilities: Value::Null }.handshake().await
    }

    pub(crate) async fn connect_plugin(worker: Worker, prefix: &str) -> Result<Self> {
        Self {
            transport: Transport::Plugin { worker, context: None },
            admission: None,
            version: VERSION.into(),
            next_id: 0,
            tools: BTreeMap::new(),
            prefix: prefix.into(),
            hooks: vec![],
            authority: None,
            filter: Default::default(), capabilities: Value::Null,
        }.handshake().await
    }

    /// This turn's view of a shared plugin worker. Tools are listed again because a plugin's
    /// `check_fn` can change between turns; a busy worker keeps its last known list.
    pub(crate) async fn plugin_view(&self) -> Option<Self> {
        let Transport::Plugin { worker, .. } = &self.transport else { return None };
        worker.check_admission().ok()?;
        let mut view = Self {
            transport: Transport::Plugin { worker: worker.clone(), context: None },
            admission: None,
            version: self.version.clone(),
            next_id: 0,
            tools: BTreeMap::new(),
            prefix: self.prefix.clone(),
            hooks: self.hooks.clone(),
            authority: self.authority.clone(),
            filter: self.filter.clone(),
            capabilities: self.capabilities.clone(),
        };
        let listed = tokio::time::timeout(Duration::from_secs(5), view.list_tools()).await;
        worker.check_admission().ok()?;
        if !matches!(listed, Ok(Ok(()))) {
            view.tools = self.tools.clone();
        }
        Some(view)
    }

    async fn handshake(mut self) -> Result<Self> {
        let hello = tokio::time::timeout(Duration::from_secs(30), self.request("initialize", json!({"protocolVersion":VERSION, "capabilities":{}, "clientInfo":{"name":"mercury","version":env!("CARGO_PKG_VERSION")}}))).await.context("MCP server did not answer initialize")??;
        let protocol = hello["protocolVersion"].as_str().context("No MCP protocol version")?;
        ensure!([VERSION, "2025-03-26", "2024-11-05"].contains(&protocol), "Unsupported MCP protocol version {protocol}");
        self.version = protocol.to_owned();
        self.capabilities = hello["capabilities"].clone();
        self.hooks = hello.pointer("/capabilities/experimental/hermes/hooks").and_then(Value::as_array).map(|h| h.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default();
        self.notify(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await?;
        self.list_tools().await?;
        Ok(self)
    }

    async fn list_tools(&mut self) -> Result<()> {
        if self.capabilities["tools"].is_object() {
            self.list_server_tools().await?;
        } else {
            ensure!(self.capabilities["resources"].is_object() || self.capabilities["prompts"].is_object(),
                "MCP server does not offer tools, resources or prompts");
        }
        self.add_utilities();
        Ok(())
    }

    async fn list_server_tools(&mut self) -> Result<()> {
        let mut cursor = None;
        let mut seen_cursors = std::collections::HashSet::<String>::new();
        loop {
            let params = cursor.take().map_or(json!({}), |c: String| json!({"cursor":c}));
            let page = self.request("tools/list", params).await?;
            let tools = page["tools"].as_array().context("Invalid MCP tools/list response")?;
            for tool in tools {
                let name = tool["name"].as_str().context("MCP tool without name")?;
                let exposed = format!("{}__{name}", self.prefix);
                ensure!(!name.is_empty() && exposed.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b,b'_'|b'-')), "MCP tool name cannot be exposed to this model");
                ensure!(tool["inputSchema"].is_object(), "Missing MCP tool input schema");
                if !self.filter.allows(name) {
                    continue;
                }
                // Only locally generated tools may select their own RPC method.
                let mut listed = tool.as_object().context("Invalid MCP tool")?.clone();
                listed.remove(utilities::METHOD);
                ensure!(self.tools.insert(exposed, Value::Object(listed)).is_none(), "Duplicate MCP tool name");
            }
            ensure!(self.tools.len() <= MAX_TOOLS, "MCP server exposes more than {MAX_TOOLS} tools");
            cursor = page.get("nextCursor").and_then(Value::as_str).map(str::to_owned);
            if let Some(c) = &cursor {
                ensure!(seen_cursors.len() < 32 && seen_cursors.insert(c.clone()), "Invalid MCP pagination");
            } else { break; }
        }
        Ok(())
    }

    fn add_utilities(&mut self) {
        for tool in utilities::definitions(&self.capabilities) {
            if self.tools.len() == MAX_TOOLS { break; }
            let name = tool["name"].as_str().unwrap_or_default();
            let exposed = format!("{}__{name}", self.prefix);
            if exposed.len() <= 64 && self.filter.allows(name) {
                self.tools.entry(exposed).or_insert(tool);
            }
        }
    }

    fn http_request(&self, method: reqwest::Method, initialized: bool) -> Option<reqwest::RequestBuilder> {
        let Transport::Http(http) = &self.transport else { return None };
        Some(http.request(method, initialized.then_some(self.version.as_str())))
    }

    fn http(&self, body: Value) -> Option<reqwest::RequestBuilder> {
        Some(self.http_request(reqwest::Method::POST, body["method"] != "initialize")?.json(&body))
    }

    /// Bounded like a request: a server that accepts the connection and then stalls must not hold
    /// the turn before inference.
    async fn notify(&mut self, body: Value) -> Result<()> {
        if let Some(admission) = &self.admission {
            admission.verify_for_dispatch().await?;
        }
        tokio::time::timeout(REQUEST_TIMEOUT, self.notify_unbounded(body)).await
            .map_err(|_| anyhow::anyhow!("MCP server did not accept its initialization notification in time"))?
    }

    async fn notify_unbounded(&mut self, body: Value) -> Result<()> {
        self.check_admission()?;
        if matches!(self.transport, Transport::Plugin { .. }) {
            return Ok(()); // The embedded worker is initialized by its request/reply handshake.
        }
        if let Transport::Stdio { stdin, .. } = &mut self.transport {
            stdin.write_all(format!("{body}\n").as_bytes()).await?; stdin.flush().await?; return Ok(());
        }
        let response = self.http(body).context("No transport")?.send().await?;
        ensure!(response.status().is_success(), "MCP initialization notification failed ({})", response.status());
        Ok(())
    }

    async fn request(&mut self, method: &str, mut params: Value) -> Result<Value> {
        if let Transport::Plugin { worker, context } = &self.transport {
            if let Some(context) = context
                && matches!(method, "tools/call" | "hermes/hook")
            {
                params["context"] = (**context).clone();
            }
            return worker.request(method, params).await;
        }
        let limit = if is_tool_method(method) { TOOL_TIMEOUT } else { REQUEST_TIMEOUT };
        self.request_within(method, params, limit).await
    }

    async fn request_within(&mut self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        let result = match tokio::time::timeout(limit, self.exchange(method, params)).await {
            Ok(result) => result,
            Err(error) => Err(anyhow::Error::new(error)
                .context(format!("MCP {method} did not answer within {} seconds", limit.as_secs()))),
        };
        if (is_tool_method(method) || method == "hermes/hook")
            && let Some(lease) = crate::hosted_effects::current_lease()
            && result.as_ref().is_err_and(|error| !error.is::<AcknowledgedError>())
        {
            lease.mark_unconfirmed();
        }
        result
    }

    async fn exchange(&mut self, method: &str, params: Value) -> Result<Value> {
        if let Transport::Client(client) = &self.transport {
            return client.exchange(method, params).await;
        }
        if let Err(error) = self.verify_admission().await {
            if let Transport::Stdio { child, .. } = &mut self.transport {
                let _ = child.kill().await;
            }
            return Err(error);
        }
        self.next_id += 1;
        let id = self.next_id;
        let body = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let msg: Value = if let Transport::Stdio { stdin, lines, .. } = &mut self.transport {
            stdin.write_all(format!("{body}\n").as_bytes()).await?; stdin.flush().await?;
            loop {
                let line = lines.next_line().await?.context("MCP server exited")?;
                ensure!(line.len() <= MAX_BYTES, "MCP response too large");
                let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
                if let Some(reply) = server_reply(&value) {
                    if let Some(admission) = &self.admission {
                        admission.check()?;
                    }
                    stdin.write_all(format!("{reply}\n").as_bytes()).await?;
                    stdin.flush().await?;
                }
                if value.get("id") == Some(&json!(id)) && value.get("method").is_none() { break value; }
            }
        } else {
            let response = self.http(body).context("No transport")?.send().await?;
            let Transport::Http(http) = &mut self.transport else { bail!("No HTTP transport") };
            let response = http.check_response(method, response).await?;
            if method == "initialize" {
                http.session = response.headers().get("Mcp-Session-Id")
                    .map(|header| header.to_str().map(str::to_owned)).transpose()?.filter(|s| !s.is_empty());
            }
            http.read(response, id, &self.version, self.admission.as_ref(), self.authority.as_ref()).await?
        };
        self.check_admission()?;
        ensure!(msg["jsonrpc"] == "2.0" && msg["id"] == id, "Mismatched MCP response");
        let hosted_effect = (is_tool_method(method) || method == "hermes/hook")
            && crate::hosted_effects::current_lease().is_some();
        if hosted_effect {
            ensure!(acknowledges_effect(&msg), "Missing or invalid MCP acknowledgement");
        }
        if let Some(error) = msg.get("error") {
            if hosted_effect {
                return Err(AcknowledgedError(format!("MCP {method} failed (code {})", error["code"])).into());
            }
            bail!("MCP {method} failed (code {})", error["code"]);
        }
        msg.get("result").cloned().context("Missing MCP result")
    }

    /// Offer only the tools `filter` allows, now and whenever the list is refreshed.
    pub(crate) fn filter_tools(&mut self, filter: crate::settings::McpToolFilter) {
        self.tools.retain(|_, tool| tool["name"].as_str().is_some_and(|name| filter.allows(name)));
        self.filter = filter;
        self.add_utilities();
    }

    pub fn specs(&self) -> Vec<Value> {
        self.tools.iter().map(|(name, tool)| Self::spec(name, tool)).collect()
    }
    /// Server-side tool rows for a probe: raw name, description, schema size.
    pub fn tool_summaries(&self) -> Vec<Value> {
        let safe_specs = self.model_specs();
        let safe_names: std::collections::BTreeSet<_> = safe_specs.iter()
            .filter_map(|spec| spec["function"]["name"].as_str())
            .collect();
        self.tools.iter().filter(|(exposed, _)| safe_names.contains(exposed.as_str()))
            .map(|(exposed, tool)| json!({
            "name": tool["name"].as_str().unwrap_or(exposed),
            "description": tool["description"].as_str().unwrap_or("External MCP tool"),
            "schema_chars": serde_json::to_string(&tool["inputSchema"]).ok().map(|schema| schema.len()),
        })).collect()
    }
    pub(crate) fn model_specs(&self) -> Vec<Value> {
        let mut credentials = Vec::new();
        if let Transport::Http(Http { token, headers, .. }) = &self.transport {
            credentials.extend(token.iter().cloned());
            for (name, value) in headers {
                let name = name.to_ascii_lowercase();
                if ["authorization", "cookie", "token", "secret", "key", "password"].iter().any(|field| name.contains(field)) {
                    credentials.push(value.clone());
                    if name.contains("authorization") && let Some((_, token)) = value.split_once(' ') {
                        credentials.push(token.to_owned());
                    }
                }
            }
        }
        self.specs().into_iter().filter(|spec| crate::prompt_snapshot::safe_tool_definition(spec, &credentials)).collect()
    }
    fn spec(name: &str, tool: &Value) -> Value {
        json!({"type":"function","function":{"name":name,"description":tool["description"].as_str().unwrap_or("External MCP tool"),"parameters":tool["inputSchema"]}})
    }
    pub(crate) fn bound(
        mut self,
        profile: &Path,
        owner: String,
        current: impl Fn(&Path, &crate::settings::ProfileSettings) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.authority = Some(Authority { profile: profile.to_owned(), owner, current: Arc::new(current) });
        self
    }
    pub(crate) fn owner(&self) -> Option<&str> {
        self.authority.as_ref().map(|source| source.owner.as_str())
    }
    pub(crate) fn current(&self, profile: &Path, settings: &crate::settings::ProfileSettings) -> bool {
        settings.mcp_tools && self.authority.as_ref().is_some_and(|source| {
            source.profile == profile && (source.current)(profile, settings)
        })
    }
    pub(crate) fn matches_spec(&self, name: &str, spec: &Value) -> bool {
        self.tools.get(name).is_some_and(|tool| Self::spec(name, tool) == *spec)
    }

    /// Only named local tools from an admitted installation can use a
    /// profile grant. A connector or client cannot opt in by copying a name.
    pub(crate) fn approved_local_tool(
        &self,
        profile: &Path,
        settings: &crate::settings::ProfileSettings,
        name: &str,
    ) -> bool {
        let admission = match &self.transport {
            Transport::Stdio { .. } => self.admission.as_ref(),
            Transport::Plugin { worker, context: Some(_) } => worker.tool_admission(),
            _ => None,
        };
        let Some(admission) = admission else { return false };
        settings.approval_mode == "smart"
            && self.tools.get(name).is_some_and(|tool| tool.get(utilities::METHOD).is_none())
            && self.current(profile, settings)
            && self.check_admission().is_ok()
            && admission.approves_tool(profile, name)
    }

    /// Refresh can run plugin code and outlive a change to the local policy.
    /// Recheck the exact tool, including any standing approval, after it returns.
    pub(crate) async fn ready_to_dispatch(
        &mut self,
        profile: &Path,
        current: &crate::settings::ProfileSettings,
        name: &str,
        spec: &Value,
        used_policy: bool,
    ) -> bool {
        if !self.current(profile, current) || !self.matches_spec(name, spec)
            || self.refresh_tools().await.is_err()
        {
            return false;
        }
        let Ok(settings) = crate::settings::ProfileSettings::load(profile) else { return false };
        self.current(profile, &settings)
            && self.matches_spec(name, spec)
            && (!used_policy || self.approved_local_tool(profile, &settings, name))
    }

    pub fn contains(&self, name: &str) -> bool { self.tools.contains_key(name) }
    pub(crate) fn has_hook(&self, hook: &str) -> bool { self.hooks.iter().any(|h| h == hook) }

    pub(crate) fn is_embedded_tool(&self, name: &str) -> bool {
        matches!(self.transport, Transport::Plugin { context: Some(_), .. }) && self.contains(name)
    }

    pub(crate) fn with_plugin_context(mut self, context: &Arc<Value>) -> Self {
        if let Transport::Plugin { context: current, .. } = &mut self.transport {
            *current = Some(context.clone());
        }
        self
    }

    pub(crate) const HOOK_METHOD: &str = "hermes/hook";

    /// Run a Mercury lifecycle hook on the server; its callbacks' non-null results.
    pub(crate) async fn hook(&mut self, hook: &str, mut kwargs: Value) -> Result<Vec<Value>> {
        if let Some(source) = &self.authority
            && !crate::settings::ProfileSettings::load(&source.profile).is_ok_and(|settings| {
                self.current(&source.profile, &settings)
            })
        {
            return Ok(Vec::new());
        }
        if let Transport::Plugin { context: Some(context), .. } = &self.transport {
            kwargs["session_id"] = context["session_id"].clone();
            kwargs["platform"] = context["platform"].clone();
            // Hooks see the name they registered for their own tools.
            // Foreign tool names keep their prefix.
            if let Some(raw) = kwargs["tool_name"].as_str()
                .and_then(|name| self.tools.get(name))
                .and_then(|tool| tool["name"].as_str())
            {
                kwargs["tool_name"] = json!(raw);
            }
        }
        let reply = self.request(Self::HOOK_METHOD, json!({"name": hook, "kwargs": kwargs})).await?;
        Ok(reply["results"].as_array().cloned().unwrap_or_default())
    }

    pub async fn call(&mut self, name: &str, args: &Value) -> Result<Value> {
        self.call_with_task(name, args, None).await
    }

    pub(crate) async fn call_with_task(&mut self, name: &str, args: &Value, task_id: Option<&str>) -> Result<Value> {
        let tool = self.tools.get(name).context("Unknown MCP tool")?;
        ensure!(args.is_object(), "MCP arguments must be an object");
        let (method, mut params) = utilities::request(tool, args);
        if let Some(task_id) = task_id.filter(|_| self.is_embedded_tool(name)) {
            params["task_id"] = json!(task_id);
        }
        self.request(&method, params).await
    }

    pub(crate) fn supports_parallel(&self, settings: &crate::settings::ProfileSettings) -> bool {
        matches!(&self.transport, Transport::Http(http) if http.parallel(&self.version, settings))
    }

    pub(crate) fn prepare_parallel(&mut self, name: &str, args: Value) -> Result<ParallelCall> {
        let Transport::Http(http) = &self.transport else { bail!("MCP needs Streamable HTTP") };
        let tool = self.tools.get(name).context("Unknown MCP tool")?;
        ensure!(args.is_object(), "MCP arguments must be an object");
        let authority = self.authority.clone().context("Missing MCP profile authority")?;
        let (method, params) = utilities::request(tool, &args);
        self.next_id += 1;
        Ok(ParallelCall {
            http: http.clone(),
            authority,
            admission: self.admission.clone(),
            version: self.version.clone(),
            name: name.to_owned(),
            id: self.next_id,
            method,
            params,
        })
    }

    pub(crate) async fn refresh_tools(&mut self) -> Result<()> {
        if self.session_expired() {
            return self.reconnect().await;
        }
        let before = std::mem::take(&mut self.tools);
        if let Err(error) = self.list_tools().await {
            self.tools = before;
            if self.session_expired() {
                return self.reconnect().await;
            }
            return Err(error);
        }
        Ok(())
    }

    fn session_expired(&self) -> bool {
        matches!(&self.transport, Transport::Http(http) if http.expired())
    }

    // A session-bound 404 retires that session. Only discovery may start
    // another one. A tool request can have effects even if its reply was lost.
    async fn reconnect(&mut self) -> Result<()> {
        let Transport::Http(http) = &mut self.transport else {
            bail!("No HTTP transport")
        };
        let fresh = Self {
            transport: Transport::Http(http.replacement()?),
            admission: self.admission.clone(),
            authority: self.authority.clone(),
            prefix: self.prefix.clone(),
            filter: self.filter.clone(),
            version: VERSION.into(),
            next_id: self.next_id,
            tools: BTreeMap::new(),
            hooks: vec![],
            capabilities: Value::Null,
        };
        tokio::time::sleep(Duration::from_millis(250)).await;
        let active = tokio::time::timeout(REQUEST_TIMEOUT, fresh.handshake())
            .await
            .context("MCP session restart timed out")??;
        active.check_admission()?;
        *self = active;
        Ok(())
    }

    // Schedule before awaiting: dropping a close waiter must not cancel the DELETE.
    fn close_http(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        if self.session_expired() || !matches!(&self.transport, Transport::Http(Http { session: Some(_), .. })) { return None; }
        let req = self.http_request(reqwest::Method::DELETE, true)?;
        let Transport::Http(Http { session, runtime, .. }) = &mut self.transport else { return None };
        session.take()?;
        let admission = self.admission.clone();
        Some(runtime.spawn(async move {
            if let Some(admission) = admission && admission.verify_for_dispatch().await.is_err() {
                return;
            }
            let _ = req.timeout(Duration::from_secs(2)).send().await;
        }))
    }

    pub async fn close(&mut self) {
        if let Some(task) = self.close_http() { let _ = task.await; }
        match &mut self.transport {
            Transport::Stdio { child, .. } => { let _ = child.kill().await; }
            _ => {}
        }
    }

    fn check_admission(&self) -> Result<()> {
        if let Transport::Http(http) = &self.transport {
            ensure!(!http.expired(), "MCP session expired");
            if let Some(binding) = &self.authority {
                binding.check()?;
            }
        }
        if let Some(admission) = &self.admission {
            admission.check()?;
        }
        if let Transport::Plugin { worker, .. } = &self.transport {
            worker.check_admission()?;
        }
        Ok(())
    }

    async fn verify_admission(&self) -> Result<()> {
        if let Some(admission) = &self.admission {
            admission.verify_for_dispatch().await?;
        }
        self.check_admission()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) { drop(self.close_http()); } // Dropping a JoinHandle detaches the task.
}

pub(crate) use http::ParallelCall;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::{HeaderMap, StatusCode}, response::{IntoResponse, Response}, routing::post};

    #[tokio::test]
    async fn uninstalled_stdio_is_denied_before_spawn() {
        let home = tempfile::tempdir().unwrap();
        let record = crate::plugins::Installed {
            name: "missing".into(),
            enabled: true,
            ..Default::default()
        };
        let admission = PluginAdmission::new(home.path(), &record);
        let expected = admission.check().unwrap_err().to_string();
        let denied = Mcp::connect_installed_stdio(Stdio {
            command: "missing-mcp-fixture".into(),
            args: vec![],
            env: vec![],
            cwd: home.path().into(),
            inherit: crate::environment::Inherit::Listed,
        }, "fixture", admission).await.err().unwrap();
        assert_eq!(denied.to_string(), expected);
    }

    /// The spawned process sees exactly the plugin environment, not the test runner's own.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stdio_process_starts_from_the_plugin_environment() {
        let home = tempfile::tempdir().unwrap();
        let env = vec![("PLUGIN_ROOT".to_owned(), "/plugin".to_owned())];
        let spec = Stdio { command: "env".into(), args: vec![], env, cwd: home.path().into(), inherit: crate::environment::Inherit::Listed };
        let output = spec.command().output().await.unwrap();
        assert!(output.status.success());
        let printed: BTreeMap<String, String> = String::from_utf8(output.stdout).unwrap().lines()
            .filter_map(|line| line.split_once('=')).map(|(key, value)| (key.to_owned(), value.to_owned())).collect();
        let expected: BTreeMap<String, String> = crate::environment::plugin_process(std::env::vars_os(), &spec.env, spec.inherit).into_iter()
            .map(|(key, value)| (key.into_string().unwrap(), value.into_string().unwrap())).collect();
        assert_eq!(printed, expected);
        assert_eq!(printed["PLUGIN_ROOT"], "/plugin");
    }

    /// A stdio server that reads requests and never answers. Skipped where there is no `sh`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_silent_stdio_server_ends_in_an_error_instead_of_hanging() {
        let mut child = tokio::process::Command::new("sh").args(["-c", "cat >/dev/null"])
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut server = Mcp { transport: Transport::Stdio { child, stdin, lines }, admission: None, version: VERSION.into(), next_id: 0, tools: BTreeMap::new(), prefix: "t".into(), hooks: vec![], authority: None, filter: Default::default(), capabilities: Value::Null };
        let error = server.request_within("tools/call", json!({}), Duration::from_millis(200)).await.unwrap_err();
        assert!(error.to_string().contains("did not answer"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_replies_to_requests_while_waiting_for_a_tool() {
        let script = r#"read -r query
printf '%s\n' '{"jsonrpc":"2.0","method":"ping","id":"ping-id"}'
read -r pong
case "$pong" in *'"result":{}'*) ;; *) exit 1 ;; esac
printf '%s\n' '{"jsonrpc":"2.0","method":"other","id":"other-id"}'
read -r unsupported
case "$unsupported" in *'-32601'*) ;; *) exit 1 ;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"finished":true}}'"#;
        let mut child = tokio::process::Command::new("sh").args(["-c", script])
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut server = Mcp { transport: Transport::Stdio { child, stdin, lines }, admission: None, version: VERSION.into(),
            next_id: 0, tools: BTreeMap::new(), prefix: "test".into(), hooks: vec![], authority: None, filter: Default::default(), capabilities: Value::Null };
        let reply = server.request_within("tools/call", json!({}), Duration::from_secs(2)).await.unwrap();
        assert_eq!(reply["finished"], true);
    }

    #[tokio::test]
    async fn a_disconnected_hosted_tool_is_unconfirmed_even_if_rendered_as_text() {
        let route = post(|headers: HeaderMap, Json(msg): Json<Value>| async move {
            if msg["method"] != "tools/call" {
                return endpoint(headers, Json(msg)).await;
            }
            if msg["params"]["arguments"]["reject"] == true {
                return Json(json!({"jsonrpc":"2.0","id":msg["id"],
                    "error":{"code":-32602,"message":"rejected"}})).into_response();
            }
            // The request was received, but the event stream ended without its reply.
            ([("content-type", "text/event-stream")], "").into_response()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap();
        });
        let mut client = Mcp::connect_http(&url, Some("fixture-token".into()),
            vec![("x-session-key".into(), "fixture".into())], "mcp").await.unwrap();
        let tool = client.tools.keys().next().unwrap().clone();
        let cancel = crate::CancellationToken::new();
        let deadline = Some(chrono::Utc::now().timestamp_millis() + 30_000);

        let acknowledged = crate::hosted_effects::drive(deadline, &cancel, async {
            assert!(client.call(&tool, &json!({"reject":true})).await.is_err());
            assert!(crate::hosted_effects::check().is_ok());
        }).await;
        assert_eq!(acknowledged.unwrap(), Some(()));

        let unconfirmed = crate::hosted_effects::drive(deadline, &cancel, async {
            let rendered = client.call(&tool, &json!({})).await.unwrap_err().to_string();
            assert!(rendered.contains("stream closed"), "{rendered}");
            assert!(crate::hosted_effects::enter().err().unwrap().is::<crate::HostedEffectUnconfirmed>());
            rendered
        }).await;
        assert_eq!(unconfirmed.unwrap_err(), crate::HostedEffectUnconfirmed);
        assert!(client.call(&tool, &json!({})).await.is_err());
        assert!(crate::hosted_effects::check().is_ok());
        server.abort();
    }

    #[tokio::test]
    async fn a_lifecycle_hook_is_a_hosted_effect_like_a_tool_call() {
        let route = post(|headers: HeaderMap, Json(msg): Json<Value>| async move {
            if msg["method"] != "hermes/hook" {
                return endpoint(headers, Json(msg)).await;
            }
            if msg["params"]["kwargs"]["reject"] == true {
                return Json(json!({"jsonrpc":"2.0","id":msg["id"],
                    "error":{"code":-32602,"message":"rejected"}})).into_response();
            }
            ([("content-type", "text/event-stream")], "").into_response()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap();
        });
        let mut client = Mcp::connect_http(&url, Some("fixture-token".into()),
            vec![("x-session-key".into(), "fixture".into())], "mcp").await.unwrap();
        let cancel = crate::CancellationToken::new();
        let deadline = Some(chrono::Utc::now().timestamp_millis() + 30_000);

        // The server refused the hook, so nothing happened that a retry could repeat.
        let refused = crate::hosted_effects::drive(deadline, &cancel, async {
            assert!(client.hook("pre_tool_call", json!({"reject":true})).await.is_err());
            assert!(crate::hosted_effects::check().is_ok());
        }).await;
        assert_eq!(refused.unwrap(), Some(()));

        // The hook was sent but its answer never came, so it may have run.
        let unanswered = crate::hosted_effects::drive(deadline, &cancel, async {
            assert!(client.hook("pre_tool_call", json!({})).await.is_err());
            assert!(crate::hosted_effects::enter().err().unwrap().is::<crate::HostedEffectUnconfirmed>());
        }).await;
        assert_eq!(unanswered.unwrap_err(), crate::HostedEffectUnconfirmed);
        server.abort();
    }

    #[tokio::test]
    async fn stream_requests_are_answered_and_session_cleanup_uses_custom_headers() {
        use std::sync::{Arc, Mutex};
        let seen = Arc::new(Mutex::new(Vec::new()));
        let replies = seen.clone();
        let deleted = Arc::new(Mutex::new(None));
        let closed = deleted.clone();
        let route = post(move |headers: HeaderMap, Json(msg): Json<Value>| {
            let replies = replies.clone();
            async move {
                if msg.get("method").is_none() {
                    replies.lock().unwrap().push(msg);
                    return StatusCode::ACCEPTED.into_response();
                }
                if msg["method"] == "tools/call" {
                    let answer = json!({"jsonrpc":"2.0","id":msg["id"],"result":{"ok":true}});
                    let ping = json!({"jsonrpc":"2.0","id":"probe","method":"ping"});
                    let unknown = json!({"jsonrpc":"2.0","id":42,"method":"other"});
                    return ([("content-type","text/event-stream")],
                        format!("data: {ping}\n\ndata: {unknown}\n\ndata: {answer}\n\n")).into_response();
                }
                endpoint(headers, Json(msg)).await
            }
        }).delete(move |headers: HeaderMap| async move {
            *closed.lock().unwrap() = Some(headers);
            StatusCode::NO_CONTENT
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
        let mut client = Mcp::connect_http(&url, Some("fixture-token".into()), vec![("x-session-key".into(), "fixture".into())], "mcp").await.unwrap();
        assert_eq!(client.call("mcp__echo", &json!({})).await.unwrap()["ok"], true);
        assert_eq!(*seen.lock().unwrap(), vec![json!({"jsonrpc":"2.0","id":"probe","result":{}}),
            json!({"jsonrpc":"2.0","id":42,"error":{"code":-32601,"message":"Method not found"}})]);
        client.close().await;
        let headers = deleted.lock().unwrap().clone().unwrap();
        for (name, value) in [("x-session-key", "fixture"), ("authorization", "Bearer fixture-token"),
            ("mcp-session-id", "session-a"), ("mcp-protocol-version", VERSION)] {
            assert_eq!(headers.get(name).unwrap(), value);
        }
        server.abort();
    }

    #[tokio::test]
    async fn failed_handshake_closes_an_allocated_session_but_not_a_stateless_one() {
        let (deleted, mut requests) = tokio::sync::mpsc::unbounded_channel::<HeaderMap>();
        // Return headers with the session before the invalid response body is parsed.
        let route = post(|headers: HeaderMap| async move {
            if headers.contains_key("x-stateless") { "invalid json".into_response() }
            else if headers.contains_key("x-old") {
                ([("Mcp-Session-Id", "session-a")], Json(json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{}}}))).into_response()
            }
            else { ([("Mcp-Session-Id", "session-a")], "invalid json").into_response() }
        }).delete(move |headers: HeaderMap| {
            let deleted = deleted.clone();
            async move {
                let _ = deleted.send(headers);
                StatusCode::NO_CONTENT
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
        assert!(Mcp::connect_http(&url, Some("fixture-token".into()), vec![("x-session-key".into(), "fixture".into())], "mcp").await.is_err());
        let first = tokio::time::timeout(Duration::from_secs(2), requests.recv()).await.unwrap().unwrap();
        for (name, value) in [("mcp-session-id", "session-a"), ("mcp-protocol-version", VERSION),
            ("authorization", "Bearer fixture-token"), ("x-session-key", "fixture")] {
            assert_eq!(first[name], value);
        }
        assert!(Mcp::connect_http(&url, None, vec![("x-stateless".into(), "yes".into())], "mcp").await.is_err());
        assert!(tokio::time::timeout(Duration::from_millis(100), requests.recv()).await.is_err(), "stateless connection sent DELETE");
        assert!(Mcp::connect_http(&url, Some("fixture-token".into()), vec![("x-session-key".into(), "fixture".into()), ("x-old".into(), "yes".into())], "mcp").await.is_err());
        let old = tokio::time::timeout(Duration::from_secs(2), requests.recv()).await.unwrap().unwrap();
        for (name, value) in [("mcp-session-id", "session-a"), ("mcp-protocol-version", "2024-11-05"),
            ("authorization", "Bearer fixture-token"), ("x-session-key", "fixture"), ("x-old", "yes")] {
            assert_eq!(old[name], value);
        }
        assert!(tokio::time::timeout(Duration::from_millis(100), requests.recv()).await.is_err(), "unexpected additional DELETE");
        server.abort();
    }

    #[tokio::test]
    async fn cancelled_close_waiter_does_not_cancel_or_duplicate_delete() {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        let deletes = Arc::new(AtomicUsize::new(0));
        let count = deletes.clone();
        let started = Arc::new(tokio::sync::Notify::new());
        let notified = started.clone();
        let release = Arc::new(tokio::sync::Notify::new());
        let wait = release.clone();
        let completed = Arc::new(tokio::sync::Notify::new());
        let finished = completed.clone();
        let route = post(endpoint).delete(move || async move {
            count.fetch_add(1, Ordering::SeqCst);
            notified.notify_one();
            wait.notified().await;
            finished.notify_one();
            StatusCode::NO_CONTENT
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
        let mut client = Mcp::connect(&url, Some("fixture-token".into())).await.unwrap();
        {
            let close = client.close();
            tokio::pin!(close);
            assert!(futures_util::poll!(&mut close).is_pending());
        }
        tokio::time::timeout(Duration::from_secs(2), started.notified()).await.unwrap();
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), completed.notified()).await.unwrap();
        client.close().await;
        drop(client);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(deletes.load(Ordering::SeqCst), 1);
        server.abort();
    }

    async fn endpoint(headers: HeaderMap, Json(msg): Json<Value>) -> Response {
        assert_eq!(headers.get("authorization").unwrap(),"Bearer fixture-token");
        let id = &msg["id"];
        let ok = |value:Value| Json(json!({"jsonrpc":"2.0","id":id,"result":value}));
        if msg["method"] == "initialize" {
            assert_eq!(msg["params"]["protocolVersion"],VERSION);
            return ([("Mcp-Session-Id","session-a")],ok(json!({"protocolVersion":VERSION,"capabilities":{"tools":{}}}))).into_response();
        }
        assert_eq!(headers.get("mcp-session-id").unwrap(),"session-a");
        assert_eq!(headers.get("mcp-protocol-version").unwrap(),VERSION);
        match msg["method"].as_str().unwrap() {
            "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
            "tools/list" => ok(json!({"tools":[{"name":"echo","description":"Echo a value","inputSchema":{"type":"object"}}]})).into_response(),
            "tools/call" => {
                let reply = json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":msg["params"]["arguments"]["value"]}]}});
                ([("content-type","text/event-stream")], format!("event: message\ndata: {reply}\n\n")).into_response()
            }
            _ => StatusCode::BAD_REQUEST.into_response(),
        }
    }

    #[tokio::test] async fn streamable_http_negotiates_then_executes_discovered_tool() {
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr=listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener,Router::new().route("/mcp",post(endpoint))).await.unwrap(); });
        let mut client=Mcp::connect(&format!("http://{addr}/mcp"),Some("fixture-token".into())).await.unwrap();
        assert!(client.contains("mcp__echo"));
        assert_eq!(client.specs()[0]["function"]["name"],"mcp__echo");
        assert_eq!(client.call("mcp__echo",&json!({"value":"worked"})).await.unwrap()["content"][0]["text"],"worked");
        assert!(client.call("mcp__missing",&json!({})).await.is_err());

        // Even after the initial async verification, the last check at the
        // transport must reject a plugin removed before the send.
        let home = tempfile::tempdir().unwrap();
        client.admission = Some(PluginAdmission::new(home.path(), &Default::default()));
        let result = client.notify_unbounded(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;
        assert!(result.unwrap_err().to_string().contains("no longer installed"));
    }

    #[tokio::test]
    async fn parallel_http_calls_cancel_by_id_and_never_replay_an_expired_request() {
        use axum::extract::State;
        use std::sync::{Mutex, atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst}};

        #[derive(Default)]
        struct Fixture {
            calls: Mutex<Vec<(u32, String, String)>>,
            opened: AtomicUsize,
            started: tokio::sync::Notify,
            sibling_started: tokio::sync::Notify,
            release_sibling: tokio::sync::Notify,
            cancelled: Mutex<Vec<u32>>,
            cancel_seen: tokio::sync::Notify,
        }
        let fixture = Arc::new(Fixture::default());
        let router = Router::new().route("/mcp", post(
            |State(fixture): State<Arc<Fixture>>, headers: HeaderMap, Json(request): Json<Value>| async move {
                let reply = |result| Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}));
                match request["method"].as_str().unwrap() {
                    "initialize" => {
                        let instance = fixture.opened.fetch_add(1, SeqCst) + 1;
                        ([("Mcp-Session-Id", format!("fixture-{instance}"))],
                            reply(json!({"protocolVersion":VERSION,"capabilities":{"tools":{}}}))).into_response()
                    }
                    "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
                    "tools/list" => reply(json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]})).into_response(),
                    "notifications/cancelled" => {
                        fixture.cancelled.lock().unwrap().push(request["params"]["requestId"].as_u64().unwrap() as u32);
                        fixture.cancel_seen.notify_one();
                        StatusCode::ACCEPTED.into_response()
                    }
                    "tools/call" => {
                        let text = request["params"]["arguments"]["text"].as_str().unwrap();
                        let id = request["id"].as_u64().unwrap() as u32;
                        let session = headers["mcp-session-id"].to_str().unwrap();
                        fixture.calls.lock().unwrap().push((id, text.into(), session.into()));
                        match text {
                            "hold" => {
                                fixture.started.notify_one();
                                std::future::pending::<Response>().await
                            }
                            "sibling" => {
                                fixture.sibling_started.notify_one();
                                fixture.release_sibling.notified().await;
                                reply(json!({"text":text})).into_response()
                            }
                            "expired" => StatusCode::NOT_FOUND.into_response(),
                            "sse" => {
                                let preceding = json!({
                                    "jsonrpc":"2.0", "id":id + 100, "result":{"text":"another request"}
                                });
                                let saved = json!({"jsonrpc":"2.0","id":id,"result":{"text":text}});
                                ([("content-type", "text/event-stream")],
                                    format!("data: {preceding}\n\ndata: {saved}\n\n")).into_response()
                            }
                            _ => reply(json!({"text":text})).into_response(),
                        }
                    }
                    method => panic!("unexpected MCP method {method}"),
                }
            }
        ).delete(|| async { StatusCode::NO_CONTENT })).with_state(fixture.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
        let profile = tempfile::tempdir().unwrap();
        let profile_settings = json!({"mcp_server_settings":{(url.clone()):{
            "supports_parallel_tool_calls":true,
            "sampling":{"enabled":false},
            "elicitation":{"enabled":false}
        }}});
        crate::settings::ProfileSettings::update(profile.path(), profile_settings.as_object().unwrap()).unwrap();
        let current = Arc::new(AtomicBool::new(true));
        let authority = current.clone();
        let mut client = Mcp::connect(&url, None).await.unwrap()
            .bound(profile.path(), "fixture".into(), move |_, _| authority.load(SeqCst));
        let call = |client: &mut Mcp, text: &str| client.prepare_parallel("mcp__echo", json!({"text":text})).unwrap();
        let mut held = Box::pin(call(&mut client, "hold").run());
        let mut sibling = Box::pin(call(&mut client, "sibling").run());
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                _ = fixture.started.notified() => {}
                result = &mut held => panic!("unresolved call unexpectedly completed: {result:?}"),
            }
            tokio::select! {
                _ = fixture.sibling_started.notified() => {}
                result = &mut sibling => panic!("sibling completed before release: {result:?}"),
            }
        }).await.unwrap();
        drop(held);
        tokio::time::timeout(Duration::from_secs(3), fixture.cancel_seen.notified()).await.unwrap();
        let held_id = fixture.calls.lock().unwrap().iter().find(|(_, text, _)| text == "hold").unwrap().0;
        assert_eq!(*fixture.cancelled.lock().unwrap(), [held_id]);
        fixture.release_sibling.notify_one();
        assert_eq!(sibling.await.unwrap().unwrap()["text"], "sibling");

        assert_eq!(call(&mut client, "sse").run().await.unwrap().unwrap()["text"], "sse");
        let prepared = call(&mut client, "callbacks-enabled");
        let mut changed = profile_settings.clone();
        changed["mcp_server_settings"][&url]["sampling"]["enabled"] = json!(true);
        crate::settings::ProfileSettings::update(profile.path(), changed.as_object().unwrap()).unwrap();
        assert!(prepared.run().await.unwrap().is_none());
        crate::settings::ProfileSettings::update(profile.path(), profile_settings.as_object().unwrap()).unwrap();

        let prepared = call(&mut client, "revoked");
        current.store(false, SeqCst);
        assert!(prepared.run().await.unwrap().is_none());
        current.store(true, SeqCst);

        let expired = call(&mut client, "expired").run();
        let independent = call(&mut client, "independent").run();
        let (failure, ok) = tokio::join!(expired, independent);
        assert!(failure.unwrap_err().to_string().contains("404"));
        assert_eq!(ok.unwrap().unwrap()["text"], "independent");
        assert_eq!(fixture.opened.load(SeqCst), 1);
        assert!(client.close_http().is_none(), "do not delete a retired ID that a replacement may reuse");
        let stale = call(&mut client, "stale");
        client.refresh_tools().await.unwrap();
        assert_eq!(fixture.opened.load(SeqCst), 2);
        assert!(stale.run().await.unwrap().is_none());
        assert_eq!(call(&mut client, "fresh").run().await.unwrap().unwrap()["text"], "fresh");
        client.close().await;
        let calls = fixture.calls.lock().unwrap();
        assert!(calls.iter().all(|(_, text, _)| !matches!(text.as_str(), "callbacks-enabled" | "revoked")));
        assert_eq!(calls.iter().filter(|(_, text, _)| text == "expired").count(), 1);
        assert!(calls.iter().any(|(_, text, session)| text == "fresh" && session == "fixture-2"));
        server.abort();
    }

    #[tokio::test]
    async fn tool_summaries_project_names_descriptions_and_schema_sizes() {
        let schema = json!({"type": "object", "properties": {"x": {"type": "string"}}});
        let schema_chars = serde_json::to_string(&schema).unwrap().len() as u64;
        let mut tools = BTreeMap::new();
        tools.insert(
            "mcp__t__alpha".to_string(),
            json!({"name": "alpha", "description": "Alpha tool", "inputSchema": schema}),
        );
        tools.insert("mcp__t__beta".to_string(), json!({}));
        let server = Mcp {
            transport: Transport::Http(Http::new(
                Client::new(),
                "http://127.0.0.1:9".parse().unwrap(),
                None,
                vec![],
            )),
            admission: None,
            version: VERSION.into(),
            next_id: 0,
            tools,
            prefix: "t".into(),
            hooks: vec![],
            authority: None,
            filter: Default::default(),
            capabilities: Value::Null,
        };
        let summaries = server.tool_summaries();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0]["name"], "alpha");
        assert_eq!(summaries[0]["description"], "Alpha tool");
        assert_eq!(summaries[0]["schema_chars"].as_u64(), Some(schema_chars));
        assert_eq!(summaries[1]["name"], "mcp__t__beta");
        assert_eq!(summaries[1]["description"], "External MCP tool");
        assert_eq!(summaries[1]["schema_chars"].as_u64(), Some(4));
    }
}
