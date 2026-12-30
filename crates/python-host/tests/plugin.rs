//! The host runs a real plugin in embedded CPython and speaks MCP stdio to it.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const HOOK_RPC: &str = "hermes/hook";

const PLUGIN: &str = r#"
import asyncio, json

print("plugins may print; this must not reach the protocol")

def _shout(args, **_):
    return json.dumps({"text": str(args.get("text", "")).upper() + "!"})

async def _later(args):
    await asyncio.sleep(0)
    return {"greeting": "hi " + args.get("name", "")}

def _broken(args):
    raise RuntimeError("boom")

def _guard(tool_name, args, **_):
    if args.get("unavailable_policy"):
        raise RuntimeError("Policy configuration is unavailable")
    if tool_name == "terminal" and "rm -rf" in args.get("command", ""):
        return {"action": "block", "message": "not on my watch"}

def register(ctx):
    schema = lambda name: {"name": name, "description": name + " tool", "parameters": {"type": "object", "properties": {}}}
    ctx.register_tool("shout_text", "shout", schema("shout_text"), _shout)
    ctx.register_tool("greet", "shout", schema("greet"), _later, is_async=True)
    ctx.register_tool("broken", "shout", schema("broken"), _broken)
    ctx.register_tool("hidden", "shout", schema("hidden"), _shout, check_fn=lambda: False)
    ctx.register_tool("needs_key", "shout", schema("needs_key"), _shout, requires_env=["MERCURY_TEST_UNSET_KEY"])
    ctx.register_hook("pre_tool_call", _guard)
    ctx.register_command("shout", lambda raw: raw)
    ctx.register_tool("config_echo", "shout", schema("config_echo"), lambda args: ctx.get_config("volume", "quiet"))
"#;

struct Host { child: std::process::Child, out: Receiver<String>, next: u64 }
impl Host {
    fn spawn(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (send, out) = mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Self {child, out, next: 0}
    }

    fn send(&mut self, message: Value) {
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(format!("{message}\n").as_bytes()).unwrap();
    }

    fn read(&mut self, method: &str) -> Value {
        let line = self.out.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|err| {
            panic!("No reply from the plugin ({}) for {method}: {err}", self.child.id())
        });
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("not JSON-RPC: {line:?}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        self.send(json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params}));
        let reply = self.read(method);
        assert_eq!(reply["id"], self.next);
        reply
    }

    fn expand(&mut self, key: &str, target: &str) -> Value {
        self.request("hermes/context.reference", json!({"key":key,"target":target}))
    }

    fn command(&mut self, name: &str) -> Value {
        self.request("hermes/command", json!({"name":name}))
    }

    fn expect_exit(&mut self) {
        drop(self.child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "Plugin exited with {status}");
                return;
            }
            assert!(Instant::now() < deadline, "Plugin did not exit after stdin closed");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn a_plugin_registers_tools_and_hooks_through_the_rust_ctx() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("shout");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("plugin.yaml"), "name: shout\n").unwrap();
    std::fs::write(plugin.join("__init__.py"), PLUGIN).unwrap();
    let mut cmd = fixture_command(&dir, &plugin);
    cmd.env("PLUGIN_CONFIG_VOLUME", "loud").env_remove("MERCURY_TEST_UNSET_KEY");
    check_tool_callbacks(Host::spawn(cmd));
}

fn check_tool_callbacks(mut host: Host) {
    let hello = host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    assert_eq!(hello["result"]["capabilities"]["experimental"]["hermes"]["hooks"], json!(["pre_tool_call"]));

    let tools = host.request("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["shout_text", "greet", "broken", "config_echo"], "check_fn and requires_env hide tools");

    let text = |reply: &Value| reply["result"]["content"][0]["text"].as_str().unwrap().to_owned();
    let shout = host.request("tools/call", json!({"name": "shout_text", "arguments": {"text": "hi"}}));
    assert_eq!(text(&shout), r#"{"text": "HI!"}"#);
    assert_eq!(text(&host.request("tools/call", json!({"name": "greet", "arguments": {"name": "ana"}}))), r#"{"greeting": "hi ana"}"#);
    assert_eq!(text(&host.request("tools/call", json!({"name": "config_echo", "arguments": {}}))), "loud");
    let broken = host.request("tools/call", json!({"name": "broken", "arguments": {}}));
    assert_eq!(broken["result"]["isError"], true);
    assert!(text(&broken).contains("boom"));
    assert!(host.request("tools/call", json!({"name": "hidden", "arguments": {}}))["error"].is_object());

    let blocked = host.request("hermes/hook", json!({"name": "pre_tool_call", "kwargs": {"tool_name": "terminal", "args": {"command": "rm -rf /"}, "tool_call_id": "c1"}}));
    assert_eq!(blocked["result"]["results"], json!([{"action": "block", "message": "not on my watch"}]));
    let allowed = host.request("hermes/hook", json!({"name": "pre_tool_call", "kwargs": {"tool_name": "terminal", "args": {"command": "ls"}}}));
    assert_eq!(allowed["result"]["results"], json!([]));
    let failed = host.request("hermes/hook", json!({"name": "pre_tool_call", "kwargs": {"tool_name": "terminal", "args": {"unavailable_policy": true}}}));
    assert!(failed["error"]["message"].as_str().unwrap().contains("Policy configuration is unavailable"));
    assert!(failed.get("result").is_none());
    assert_eq!(host.request("ping", json!({}))["result"], json!({}));

    host.expect_exit();
}

#[test]
fn an_abandoned_tool_stops_at_its_next_await() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("slow");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("plugin.yaml"), "name: slow\n").unwrap();
    std::fs::write(plugin.join("__init__.py"), r#"
import asyncio
async def _slow(args, **_):
    await asyncio.sleep(60)
def register(ctx):
    ctx.register_tool("slow", "slow", {"name": "slow", "description": "", "parameters": {"type": "object"}}, _slow, is_async=True)
"#).unwrap();
    let mut host = Host::spawn(fixture_command(&dir, &plugin));
    host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    host.send(json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "slow", "arguments": {}}}));
    host.send(json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 7}}));
    let reply = host.read("tools/call");
    assert_eq!(reply["id"], 7);
    assert_eq!(reply["result"]["isError"], true);
    // The plugin goes on working.
    assert_eq!(host.request("ping", json!({}))["result"], json!({}));
    host.expect_exit();
}

#[test]
fn a_package_needing_a_missing_upstream_submodule_names_it_in_the_reply() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("needs-mercury");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("__init__.py"), "from hermes_cli.config import load_config\ndef register(ctx): pass\n").unwrap();
    let mut host = Host::spawn(fixture_command(&dir, &plugin));
    let reply = host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    let message = reply["error"]["message"].as_str().unwrap_or_else(|| panic!("{reply}"));
    assert!(message.contains("hermes_cli.config"), "names the submodule a plugin may not import: {message}");
    assert!(message.contains("hermes_cli"), "the stock list names the root it does provide: {message}");
    host.expect_exit();
}

const COMMAND_AND_MEMORY: &str = r#"
from pathlib import Path

profile_activations = 0

class FixtureMemory:
    name = "Fixture Memory"

    def initialize(self, session_id, **kwargs):
        self.session_id = session_id
        self.results = []

    async def sync_turn(self, user, assistant, *, session_id):
        assert session_id == self.session_id
        self.results.append(f"{user}:{assistant}")

    def prefetch(self, query):
        return {"session_id": self.session_id, "results": self.results}

async def echo(source, session_id, **kwargs):
    return f"{session_id}:{source}:{kwargs['platform']}"

def register(host):
    global profile_activations
    handle = host.register_command(" /ECHO ", echo, "Echo the args", " words ")
    def dispose(raw):
        handle.dispose()
        handle.dispose()
    host.register_command("dispose", dispose)
    host.register_memory_provider(FixtureMemory())
    try:
        host.register_memory_observer(None)
    except AttributeError:
        pass
    else:
        raise AssertionError("unsupported registrar returned")
    if hasattr(host, "llm"):
        host.register_command("session-source", lambda raw, source: source.session_id)
        def unloaded():
            global profile_activations
            profile_activations += 1
            Path(host.get_config("trace")).write_text(str(profile_activations))
        host.on_unload(unloaded)
"#;

fn launch_plugin(src: &str, allow_services: bool) -> (tempfile::TempDir, Host) {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("fixture");
    std::fs::create_dir(&plugin).unwrap();
    std::fs::write(plugin.join("__init__.py"), src).unwrap();
    let mut cmd = fixture_command(&dir, &plugin);
    fixture_services(&mut cmd, &dir, allow_services);
    (dir, Host::spawn(cmd))
}

fn fixture_services(cmd: &mut Command, dir: &tempfile::TempDir, allow_services: bool) {
    cmd.env("PLUGIN_CONFIG_TRACE", dir.path().join("trace"));
    if allow_services {
        cmd.env("HERMES_PLUGIN_SERVICES", "1");
    } else {
        cmd.env_remove("HERMES_PLUGIN_SERVICES");
    }
}

#[test]
fn the_host_publishes_its_capability_contract_before_registration() {
    let (_fixture, mut host) = launch_plugin(r#"
import json

def register(ctx):
    # Readable before any registration exists, so a package can check itself first.
    contract = dict(ctx.contract)
    ctx.register_command("contract", lambda raw: json.dumps(contract, sort_keys=True))
"#, false);
    let hello = host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    let published = hello["result"]["capabilities"]["experimental"]["hermes"]["contract"].clone();
    let expected: Value =
        serde_json::from_str(include_str!("../../engine/assets/plugin-sdk-contract.json")).unwrap();
    assert_eq!(published, expected, "the host publishes the same rows as the engine's contract asset");
    let reply = host.request("hermes/command", json!({"name": "contract"}));
    let from_plugin: Value = serde_json::from_str(reply["result"].as_str().unwrap()).unwrap();
    assert_eq!(from_plugin, published, "register() reads the same rows the reply publishes");
    host.expect_exit();
}

const INCOMPATIBLE: &str = r#"
def register(ctx):
    ctx.register_tool("echo", "fixture", {"name": "echo", "parameters": {"type": "object"}}, lambda args: args)
    try:
        ctx.register_browser_provider(object())
    except AttributeError:
        pass
    else:
        raise AssertionError("unsupported registrar returned")
"#;

#[test]
fn an_unsupported_registration_class_is_declared_rather_than_silently_ignored() {
    let (_fixture, host) = launch_plugin(INCOMPATIBLE, false);
    check_refusal(host);
}

fn check_refusal(mut host: Host) {
    let described = host.request("hermes/describe", json!({}));
    assert_eq!(described["result"]["unsupported"], json!(["class:browser_provider"]),
        "the reply names the declared class, not the method the package called");
    assert_eq!(described["result"]["contributions"], json!([{"kind": "tool", "key": "echo"}]),
        "an unsupported class contributes nothing");
    host.expect_exit();
}

#[test]
fn a_package_needing_an_unsupported_private_module_gets_an_actionable_result() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("needs-browser");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("__init__.py"), "from agent.browser import Browse\ndef register(ctx): pass\n").unwrap();
    let mut host = Host::spawn(fixture_command(&dir, &plugin));
    let reply = host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    let message = reply["error"]["message"].as_str().unwrap_or_else(|| panic!("a client needs the reason: {reply}"));
    assert!(message.contains("agent.browser"), "names the module the package needs: {message}");
    assert!(message.contains("hermes.plugin.sdk 2"), "names the contract and its version: {message}");
    assert!(message.contains("browser_provider"), "names the class it declared unsupported: {message}");
    assert!(message.contains("Stock modules available here"), "lists what the host does provide: {message}");
    assert!(message.contains("agent.memory_provider"), "the stock list is the installed one: {message}");
    host.expect_exit();
}

#[test]
fn a_missing_name_from_a_provided_module_keeps_the_import_it_needs() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("needs-name");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("__init__.py"),
        "from agent.memory_provider import RetrogradeProvider\ndef register(ctx): pass\n").unwrap();
    let mut host = Host::spawn(fixture_command(&dir, &plugin));
    let reply = host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    let message = reply["error"]["message"].as_str().unwrap_or_else(|| panic!("{reply}"));
    assert!(message.contains("cannot import name 'RetrogradeProvider'"),
        "the name a plugin asked for is in the reply: {message}");
    assert!(message.contains("agent.memory_provider"),
        "and the module the host does provide: {message}");
    assert!(message.contains("hermes.plugin.sdk 2"), "the contract advice still travels: {message}");
    host.expect_exit();
}

#[test]
fn a_dynamic_import_failure_keeps_runtime_values_private() {
    let (_fixture, mut host) = launch_plugin(r#"
import importlib

def register(ctx):
    importlib.import_module("fixture_private_setting")
"#, false);
    let reply = host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    let message = reply["error"]["message"].as_str().unwrap_or_else(|| panic!("{reply}"));
    assert!(message.contains("This plugin could not be imported."), "{message}");
    assert!(message.contains("hermes.plugin.sdk 2"), "{message}");
    assert!(!message.contains("fixture_private_setting"), "runtime configuration stays private");
    host.expect_exit();
}

#[test]
fn a_memory_plugin_reads_the_contract_when_a_session_reopens_it() {
    let (_fixture, mut host) = launch_plugin(r#"
class Fixture:
    name = "Fixture"
    def initialize(self, session_id):
        pass

def register(ctx):
    # memory.open hands register() a provider collector; it publishes the same contract.
    classes = [row["class"] for row in ctx.contract["classes"]]
    assert "memory_provider" in classes and "browser_provider" in ctx.contract["unsupported"]
    ctx.register_memory_provider(Fixture())
"#, false);
    let opened = host.request("hermes/memory.open", json!({"session_id": "chat-1"}));
    assert_eq!(opened["result"]["available"], true, "{opened}");
    host.expect_exit();
}

#[test]
fn a_startup_failure_does_not_publish_a_credential() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("leaks");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("__init__.py"), r#"
def register(ctx):
    raise RuntimeError("private fixture context and unlabeled-note")
"#).unwrap();
    let mut host = Host::spawn(fixture_command(&dir, &plugin));
    let reply = host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    let message = reply["error"]["message"].as_str().unwrap_or_else(|| panic!("{reply}"));
    assert!(message.contains("Plugin activation failed: RuntimeError"), "{message}");
    assert!(!message.contains("unlabeled-note"), "arbitrary startup detail must stay private");
    host.expect_exit();
}

#[test]
fn a_startup_failure_keeps_quoted_credentials_private() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("quoted");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("__init__.py"), r#"
def register(ctx):
    raise RuntimeError(
        'invalid config: {"password": "hunter2 spaced value"} and '
        "creds {'api_key': 'swordfish spaced value'}, "
        "password: correct horse battery, "
        "api_key is tok3nvalue, "
        'escaped {"password": "a\\"b c"}'
    )
"#).unwrap();
    let mut host = Host::spawn(fixture_command(&dir, &plugin));
    let reply = host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    let message = reply["error"]["message"].as_str().unwrap_or_else(|| panic!("{reply}"));
    assert!(message.contains("Plugin activation failed: RuntimeError"), "{message}");
    for value in ["hunter2", "swordfish", "spaced", "correct", "horse", "battery", "tok3nvalue", "b c"] {
        assert!(!message.contains(value), "no part of a value reaches the client: {message}");
    }
    host.expect_exit();
}

#[test]
fn a_plugin_cannot_change_the_published_contract() {
    let (_fixture, mut host) = launch_plugin(r#"
def register(ctx):
    # A registration may edit its own snapshot; the host still publishes the canonical rows.
    ctx.contract["classes"].clear()
    ctx.contract["unsupported"].append("tool")
    ctx.contract["version"] = 99
    ctx.register_tool("echo", "fixture", {"name": "echo", "parameters": {"type": "object"}}, lambda args: args)
"#, false);
    let hello = host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    let published = hello["result"]["capabilities"]["experimental"]["hermes"]["contract"].clone();
    let expected: Value =
        serde_json::from_str(include_str!("../../engine/assets/plugin-sdk-contract.json")).unwrap();
    assert_eq!(published, expected, "the host publishes the asset, not what a plugin edited");
    let described = host.request("hermes/describe", json!({}));
    assert_eq!(described["result"]["contributions"], json!([{"kind": "tool", "key": "echo"}]),
        "the registration itself still happened");
    host.expect_exit();
}

#[test]
fn run_executes_the_script_and_propagates_its_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("exit code.py");
    std::fs::write(&script, "import sys\nprint(__name__)\nsys.exit(23)\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_mercury-python-host"))
        .arg("run").arg(&script).output().unwrap();
    assert_eq!(output.status.code(), Some(23), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "__main__");
}

#[test]
fn prompt_lifecycle_hooks_register_return_results_and_fail_open() {
    let (_fixture, mut host) = launch_plugin(r#"
def _pre_prompt(text="", **kwargs):
    if text == "boom":
        raise RuntimeError("transient plugin error")
    if text == "redirect":
        return {"session_id": "target-1", "reason": "matched"}
    return None

def _turn_done(session_id="", **kwargs):
    if session_id == "boom":
        raise RuntimeError("observer error")
    return {"seen": session_id}

def register(ctx):
    ctx.register_hook("pre_prompt_submit", _pre_prompt)
    ctx.register_hook("on_turn_complete", _turn_done)
"#, false);
    let hello = host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    let experimental = hello["result"]["capabilities"]["experimental"].as_object().unwrap();
    let hooks = experimental.values().next().unwrap()["hooks"].clone();
    assert_eq!(hooks, json!(["on_turn_complete", "pre_prompt_submit"]));

    let redirect = host.request(HOOK_RPC, json!({"name": "pre_prompt_submit", "kwargs": {"text": "redirect"}}));
    assert_eq!(redirect["result"]["results"], json!([{"session_id": "target-1", "reason": "matched"}]));
    let failed_pre = host.request(HOOK_RPC, json!({"name": "pre_prompt_submit", "kwargs": {"text": "boom"}}));
    assert!(failed_pre.get("error").is_none());
    assert_eq!(failed_pre["result"]["results"], json!([]));

    let done = host.request(HOOK_RPC, json!({"name": "on_turn_complete", "kwargs": {"session_id": "s1"}}));
    assert_eq!(done["result"]["results"], json!([{"seen": "s1"}]));
    let failed_done = host.request(HOOK_RPC, json!({"name": "on_turn_complete", "kwargs": {"session_id": "boom"}}));
    assert!(failed_done.get("error").is_none());
    assert_eq!(failed_done["result"]["results"], json!([]));
    host.expect_exit();
}

fn fixture_command(dir: &tempfile::TempDir, plugin: &Path) -> Command {
    fixture_program(Command::new(env!("CARGO_BIN_EXE_mercury-python-host")), dir, plugin)
}

fn fixture_program(mut command: Command, dir: &tempfile::TempDir, plugin: &Path) -> Command {
    let stock_home = std::path::absolute(dir.path()).unwrap().join("mercury-home");
    std::fs::create_dir_all(&stock_home).unwrap();
    command
        .arg("serve")
        .arg(plugin)
        .env("HERMES_HOME", stock_home)
        .env_remove("HERMES_PLUGIN_SERVICES");
    command
}

#[test]
fn legacy_helpers_load_and_run_through_the_registration_contract() {
    let (_fixture, mut host) = launch_plugin(r#"
from agent.context_references import ContextCompletionItem, ContextReferenceProvider
from agent.memory_provider import is_trivial_prompt
from tools.registry import tool_result, tool_error

class Notes(ContextReferenceProvider):
    prefix = "notes"
    async def autocomplete(self, query, *, limit=10):
        return [ContextCompletionItem(query, meta="saved")][:limit]
    async def expand(self, target):
        item, = await self.autocomplete(target)
        return item.display + " " + item.meta

def check(args):
    if "error" in args:
        return tool_error(args["error"], retry=False)
    if "payload" in args:
        return tool_result(args["payload"])
    return tool_result(skip=[is_trivial_prompt(text) for text in args["prompts"]])

def register(ctx):
    ctx.register_context_reference(Notes())
    ctx.register_tool("check", "legacy", {"name":"check", "parameters":{"type":"object"}}, check)
"#, false);
    let init = host.request("initialize", json!({}));
    assert!(init["result"].is_object(), "{init}");
    let expanded = host.expand("notes", "résumé");
    assert_eq!(expanded["result"], "résumé saved");
    let mut call = |args: Value| {
        let reply = host.request("tools/call", json!({"name":"check","arguments":args}));
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str::<Value>(text).unwrap()
    };
    let prompts = json!([null, "  ", " /help more", "Thanks :)", "GO AHEAD…", "k8s", "no delay", "hi there"]);
    assert_eq!(call(json!({"prompts":prompts})), json!({"skip":[true,true,true,true,true,false,false,false]}));
    assert_eq!(call(json!({"payload":{"text":"Café"}})), json!({"text":"Café"}));
    assert_eq!(call(json!({"payload":{}})), json!({}));
    let boundary = "λ".repeat(2048);
    assert_eq!(call(json!({"error":boundary})), json!({"error":boundary,"retry":false}));
    assert_eq!(call(json!({"error":format!("{boundary}x")})),
        json!({"error":format!("{boundary}… [truncated]"),"retry":false}));
    host.expect_exit();
}

#[test]
fn tool_results_with_an_error_key_keep_is_error_false() {
    let (_fixture, mut host) = launch_plugin(r#"
from tools.registry import tool_error

def check(args):
    if "raise" in args:
        raise RuntimeError(args["raise"])
    if "error" in args:
        return tool_error(args["error"], retry=False)
    return args["payload"]

def register(ctx):
    ctx.register_tool("check", "legacy", {"name":"check", "parameters":{"type":"object"}}, check)
"#, false);
    let init = host.request("initialize", json!({}));
    assert!(init["result"].is_object(), "{init}");
    let mut call = |args: Value| host.request("tools/call", json!({"name":"check","arguments":args}));
    let text = |reply: &Value| reply["result"]["content"][0]["text"].as_str().unwrap().to_owned();

    let declined = call(json!({"payload": {"ok": false, "error": "No board matches 'zzz'"}}));
    assert_eq!(declined["result"]["isError"], false, "{declined}");
    assert_eq!(serde_json::from_str::<Value>(&text(&declined)).unwrap(),
        json!({"ok": false, "error": "No board matches 'zzz'"}));

    let failed = call(json!({"error": "invalid board"}));
    assert_eq!(failed["result"]["isError"], true, "{failed}");
    let plain = call(json!({"payload": text(&failed)}));
    assert_eq!(plain["result"]["isError"], false, "{plain}");
    assert_eq!(text(&plain), text(&failed));
    assert_eq!(serde_json::from_str::<Value>(&text(&failed)).unwrap(),
        json!({"error": "invalid board", "retry": false}));

    let raised = call(json!({"raise": "board exploded"}));
    assert_eq!(raised["result"]["isError"], true, "{raised}");
    assert!(text(&raised).contains("board exploded"), "{raised}");

    host.expect_exit();
}

#[test]
fn legacy_helpers_preserve_a_plugins_own_tools_package() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("fixture");
    let packages = dir.path().join("packages");
    std::fs::create_dir(&plugin).unwrap();
    std::fs::create_dir_all(packages.join("tools")).unwrap();
    std::fs::write(packages.join("tools/__init__.py"), "source = 'installed'").unwrap();
    std::fs::write(plugin.join("__init__.py"), r#"
from tools import source
def register(ctx):
    ctx.register_command("where", lambda raw: source)
"#).unwrap();
    let mut cmd = fixture_command(&dir, &plugin);
    cmd.arg(packages);
    let mut host = Host::spawn(cmd);
    assert_eq!(host.command("where")["result"], "installed");
    host.expect_exit();
}

const CONTRIBUTIONS: &str = r#"
class Memory:
    name = "fixture-memory"
    def initialize(self, session_id):
        pass

class Docs:
    prefix = "docs"
    async def expand(self, target):
        return "fixture for " + target

def register(ctx):
    ctx.register_memory_provider(Memory())
    ctx.register_platform("fixture", "Fixture", lambda config: config, lambda: True)
    reference = ctx.register_context_reference(Docs())
    section = ctx.register_system_prompt_section("purpose", lambda scope: scope["session_id"], max_chars=6)
    ctx.register_hook("post_tool_call", lambda **kwargs: None)

    def dispose(raw):
        reference.dispose()
        reference.dispose()
        section.dispose()
        return "disposed"

    ctx.register_command("dispose", dispose)
"#;

#[test]
fn plugin_contributions_have_typed_registration_and_owned_disposal() {
    let (_fixture, host) = launch_plugin(CONTRIBUTIONS, false);
    check_contributions(host);
}

fn check_contributions(mut host: Host) {
    let metadata = host.request("hermes/describe", json!({}));
    assert_eq!(metadata["result"]["contributions"], json!([
        {"kind":"command","key":"dispose"},
        {"kind":"context_reference","key":"docs"},
        {"kind":"hook","key":"post_tool_call"},
        {"kind":"platform","key":"fixture"},
        {"kind":"provider","key":"memory"},
        {"kind":"system_prompt_section","key":"purpose"}
    ]));
    let context = json!({"session_id":"chat-1234"});
    assert_eq!(host.request("hermes/prompt.section", json!({"key":"purpose","context":context}))["result"], "chat-1");
    assert_eq!(host.expand("docs", "guide")["result"], "fixture for guide");
    assert_eq!(host.command("dispose")["result"], "disposed");
    assert!(host.request("hermes/context.reference", json!({"key":"docs","target":"guide"}))["error"].is_object());
    assert!(host.request("hermes/prompt.section", json!({"key":"purpose","context":context}))["error"].is_object());
    let after = host.request("hermes/describe", json!({}));
    assert_eq!(after["result"]["contributions"].as_array().unwrap().len(), 4);
    host.expect_exit();
}

#[test]
fn failed_activation_cleans_up_and_reports_the_reason_to_the_client() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("rollback");
    std::fs::create_dir(&plugin).unwrap();
    std::fs::write(plugin.join("__init__.py"), r#"
from pathlib import Path

def register(ctx):
    mark = Path(ctx.get_config("trace"))
    ctx.on_unload(lambda: mark.write_text("cleaned"))
    ctx.register_system_prompt_section("fixture", "private staged contribution")
    ctx.register_hook("pre_tool_call", lambda **kwargs: {"action": "block"})
    ctx.register_system_prompt_section("fixture", "duplicate section triggers rollback")
"#).unwrap();
    let trace = dir.path().join("trace");
    let mut cmd = fixture_command(&dir, &plugin);
    cmd.env("PLUGIN_CONFIG_TRACE", &trace);
    let mut host = Host::spawn(cmd);
    let reply = host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    let message = reply["error"]["message"].as_str().unwrap_or_else(|| panic!("{reply}"));
    assert!(message.contains("Duplicate system_prompt_section contribution"), "{message}");
    assert_eq!(std::fs::read_to_string(trace).unwrap(), "cleaned", "the withdrawn activation ran its unload callback");
    assert!(host.request("hermes/describe", json!({}))["error"].is_object(), "a failed host exposes no registrations");
    host.expect_exit();
}

#[test]
fn hook_transformations_preserve_json_text() {
    let (_dir, mut host) = launch_plugin(r#"
import json
def register(ctx):
    ctx.register_hook("transform_tool_result", lambda **_: json.dumps({"text": "replacement"}))
"#, false);
    let reply = host.request("hermes/hook", json!({"name":"transform_tool_result","kwargs":{}}));
    assert_eq!(reply["result"]["results"], json!([r#"{"text": "replacement"}"#]));
    host.expect_exit();
}

const STATEFUL: &str = r#"
def register(ctx):
    def mode(raw, session_key):
        if raw:
            ctx.state.set(session_key, raw)
        return ctx.state.get(session_key, "off")
    ctx.register_command("mode", mode)
"#;

#[test]
fn plugin_state_distinguishes_the_default_profile_from_a_profile_named_main() {
    let (_dir, mut host) = launch_plugin(STATEFUL, false);
    let hello = host.request("initialize", json!({"protocolVersion":"2025-06-18"}));
    assert!(hello.get("result").is_some(), "{hello}");
    assert_eq!(mode(&mut host, "main~", "on"), "on");
    assert_eq!(mode(&mut host, "main", ""), "off");
    assert_eq!(mode(&mut host, "main~", ""), "on");
}

fn mode(host: &mut Host, profile: &str, action: &str) -> Value {
    let response = host.request("hermes/command", json!({
        "name":"mode", "arguments":action,
        "context":{"session_key":format!("agent:{profile}:local:dm:sid-1")}
    }));
    assert!(response.get("error").is_none(), "{response}");
    response["result"].clone()
}

#[test]
fn commands_and_session_memory_share_one_plugin_activation() {
    let (dir, host) = launch_plugin(COMMAND_AND_MEMORY, true);
    check_memory(&dir, host);
}

fn check_memory(dir: &tempfile::TempDir, mut host: Host) {
    let info = host.request("hermes/describe", json!({}));
    assert_eq!(info["result"]["provider"], "Fixture Memory");
    assert_eq!(info["result"]["commands"][0], json!({
        "name": "echo", "description": "Echo the args", "args_hint": "words", "argument_mode": "text",
    }));
    assert_eq!(info["result"]["unsupported"], json!(["register_memory_observer"]));

    let context = json!({"source": {"session_id": "a"}, "session_id": "a", "platform": "local"});
    let echo = host.request("hermes/command", json!({"name": "echo", "arguments": "hello", "context": context}));
    assert_eq!(echo["result"], "a:hello:local");
    let source = host.request("hermes/command", json!({"name": "session-source", "context": context}));
    assert_eq!(source["result"], "a");
    let disposed = host.request("hermes/command", json!({"name": "dispose"}));
    assert_eq!(disposed.get("result"), Some(&Value::Null));
    assert!(host.request("hermes/command", json!({"name": "echo"})).get("error").is_some());

    for session_id in ["a", "b", "a"] {
        assert_eq!(host.request("hermes/memory.open", json!({"session_id": session_id}))["result"]["available"], true);
    }
    let invoke = |host: &mut Host, session_id: &str, method: &str, args: Value, kwargs: Value| {
        host.request("hermes/memory.call", json!({
            "session_id": session_id, "method": method, "args": args, "kwargs": kwargs,
        }))
    };
    assert!(invoke(&mut host, "a", "sync_turn", json!(["foo", "bar"]), json!({"session_id": "a"})).get("result").is_some());
    assert_eq!(invoke(&mut host, "a", "prefetch", json!(["q"]), json!({}))["result"], json!({"session_id": "a", "results": ["foo:bar"]}));
    assert_eq!(invoke(&mut host, "b", "prefetch", json!(["q"]), json!({}))["result"], json!({"session_id": "b", "results": []}));
    assert!(invoke(&mut host, "a", "__init__", json!([]), json!({})).get("error").is_some());
    let _ = host.request("hermes/memory.close", json!({"session_id": "a"}));
    assert!(invoke(&mut host, "a", "prefetch", json!(["q"]), json!({})).get("error").is_some());
    assert!(host.request("hermes/unload", json!({})).get("result").is_some());
    host.expect_exit();
    assert_eq!(std::fs::read_to_string(dir.path().join("trace")).unwrap(), "1");
}

#[test]
fn gateway_services_work_during_registration_and_an_async_command() {
    let (_dir, mut host) = launch_plugin(r#"
async def register(host):
    await host.llm.aembed(["setup"], timeout=5)
    async def ask(raw):
        answer = await host.llm.acomplete_structured(input=raw, timeout=5)
        return answer["parsed"]
    host.register_command("ask", ask)
"#, true);
    let setup = host.read("registration service request");
    assert_eq!(setup["method"], "hermes/service");
    assert!(setup["id"].as_str().unwrap().starts_with("host:"));
    assert_eq!(setup["params"]["operation"], "aembed");
    assert_eq!(setup["params"]["args"], json!([["setup"]]));
    host.send(json!({"jsonrpc": "2.0", "id": setup["id"], "result": {}}));
    host.send(json!({"jsonrpc": "2.0", "id": 1, "method": "hermes/command",
        "params": {"name": "ask", "arguments": "question"}}));
    let inference = host.read("command service request");
    assert_eq!(inference["method"], "hermes/service");
    assert_eq!(inference["params"]["operation"], "acomplete_structured");
    assert_eq!(inference["params"]["kwargs"]["input"], "question");
    assert_eq!(inference["params"]["parent"], 1);
    assert!(setup["params"]["parent"].is_null());
    host.send(json!({"jsonrpc": "2.0", "id": inference["id"], "result": {"parsed": "answer"}}));
    let reply = host.read("command reply");
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["result"], "answer");
    host.expect_exit();
}

#[test]
fn a_memory_provider_built_with_the_model_services_opens_for_each_session() {
    let (_dir, mut host) = launch_plugin(r#"
class Memory:
    name = "Uses services"
    def __init__(self, llm):
        self.llm = llm
    def initialize(self, session_id, **kwargs):
        self.session_id = session_id
    def prefetch(self, query):
        return {"results": []}

def register(host):
    host.register_memory_provider(Memory(host.llm))
"#, true);
    for session_id in ["a", "b"] {
        let opened = host.request("hermes/memory.open", json!({"session_id": session_id}));
        assert_eq!(opened["result"]["available"], true, "{opened}");
    }
}

#[test]
fn async_callbacks_share_one_event_loop() {
    let (_dir, mut host) = launch_plugin(r#"
import asyncio
first = None
async def same_loop(args, **_):
    global first
    loop = asyncio.get_running_loop()
    if first is None:
        first = loop
    return {"same": first is loop}
def register(ctx):
    ctx.register_tool("same_loop", "loop", {"name": "same_loop", "description": "", "parameters": {"type": "object"}}, same_loop, is_async=True)
"#, false);
    host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    let text = |reply: &Value| reply["result"]["content"][0]["text"].as_str().unwrap().to_owned();
    for _ in 0..2 {
        let reply = host.request("tools/call", json!({"name": "same_loop", "arguments": {}}));
        assert_eq!(text(&reply), r#"{"same": true}"#, "{reply}");
    }
}

#[test]
fn a_plugin_can_start_a_spawned_worker_process() {
    let (_dir, mut host) = launch_plugin(r#"
import multiprocessing, sys
def exit_three():
    sys.exit(3)
def start_worker(args, **_):
    # The target is the plugin's own function, which the worker must import.
    worker = multiprocessing.get_context("spawn").Process(target=exit_three)
    worker.start()
    worker.join(5)
    exitcode = worker.exitcode
    if exitcode is None:
        worker.terminate()
        worker.join(2)
    return {"exitcode": exitcode}
def register(ctx):
    ctx.register_tool("start_worker", "workers", {"name": "start_worker", "description": "", "parameters": {"type": "object"}}, start_worker)
"#, false);
    host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    let reply = host.request("tools/call", json!({"name": "start_worker", "arguments": {}}));
    assert_eq!(reply["result"]["content"][0]["text"].as_str(), Some(r#"{"exitcode": 3}"#), "{reply}");
}

#[cfg(windows)]
#[test]
fn inspecting_stdin_handle_does_not_deadlock_on_windows() {
    // Regression test for DLLs (such as numpy's MinGW/OpenBLAS runtime) whose DllMain
    // calls GetFileType(GetStdHandle(STD_INPUT_HANDLE)) while the MCP read pump is
    // blocked reading from the inherited stdin pipe.
    let (_dir, mut host) = launch_plugin(r#"
import ctypes
def probe_stdin(args, **_):
    kernel32 = ctypes.windll.kernel32
    kernel32.GetStdHandle.restype = ctypes.c_void_p
    kernel32.GetFileType.argtypes = [ctypes.c_void_p]
    handle = kernel32.GetStdHandle(-10)  # STD_INPUT_HANDLE
    return {"file_type": int(kernel32.GetFileType(handle))}
def register(ctx):
    ctx.register_tool("probe_stdin", "stdin", {"name": "probe_stdin", "description": "", "parameters": {"type": "object"}}, probe_stdin)
"#, false);
    host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    let reply = host.request("tools/call", json!({"name": "probe_stdin", "arguments": {}}));
    // FILE_TYPE_CHAR == 2 (NUL device), never FILE_TYPE_PIPE == 3.
    assert_eq!(reply["result"]["content"][0]["text"].as_str(), Some(r#"{"file_type": 2}"#), "{reply}");
}

#[test]
fn plugins_plugin_storage_creates_profile_scoped_data_dir_and_wal_db() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("gwscli-workspace");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("plugin.yaml"), "name: gwscli-workspace\n").unwrap();
    std::fs::write(plugin.join("__init__.py"), r#"
from pathlib import Path
from plugins.plugin_storage import plugin_data_dir, plugin_db

def check_storage(args, **_):
    data_dir = plugin_data_dir("gwscli-workspace")
    assert isinstance(data_dir, Path) and data_dir.is_dir()
    (data_dir / "state.txt").write_text("saved", encoding="utf-8")

    conn = plugin_db("gwscli-workspace")
    try:
        mode = conn.execute("PRAGMA journal_mode").fetchone()[0].lower()
        conn.execute("CREATE TABLE IF NOT EXISTS items (k TEXT PRIMARY KEY, v TEXT)")
        conn.execute("INSERT OR REPLACE INTO items (k, v) VALUES ('hello', 'world')")
        conn.commit()
        row = conn.execute("SELECT v FROM items WHERE k = 'hello'").fetchone()[0]
    finally:
        conn.close()

    rejected = []
    for bad in ("", ".", "..", "../escape", "a/b", "a\\b"):
        try:
            plugin_data_dir(bad)
        except ValueError:
            rejected.append(bad)
    for bad_file in ("", ".", "..", "../out.db", "sub/data.db"):
        try:
            plugin_db("gwscli-workspace", bad_file)
        except ValueError:
            rejected.append(f"file:{bad_file}")

    return {"dir": str(data_dir), "mode": mode, "row": row, "rejected_count": len(rejected)}

def register(ctx):
    ctx.register_tool(
        "check_storage",
        "storage",
        {"name": "check_storage", "description": "", "parameters": {"type": "object"}},
        check_storage,
    )
"#).unwrap();

    let mut host = Host::spawn(fixture_command(&dir, &plugin));
    let hello = host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    assert!(hello.get("result").is_some(), "plugin failed to initialize: {hello}");

    let reply = host.request("tools/call", json!({"name": "check_storage", "arguments": {}}));
    let text = reply["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{reply}"));
    let body: Value = serde_json::from_str(text).unwrap();
    assert_eq!(body["mode"], "wal");
    assert_eq!(body["row"], "world");
    assert_eq!(body["rejected_count"], 11);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("mercury-home/plugin-data/gwscli-workspace/state.txt")).unwrap(),
        "saved",
    );
    assert!(dir.path().join("mercury-home/plugin-data/gwscli-workspace/data.db").is_file());
    host.expect_exit();
}

#[test]
fn plugins_plugin_storage_rejects_redirected_parent_without_creating_outside_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let home = std::path::absolute(dir.path()).unwrap().join("mercury-home");
    std::fs::create_dir_all(&home).unwrap();
    let redirected = home.join("plugin-data");
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), &redirected).unwrap();
    #[cfg(windows)]
    {
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&redirected)
            .arg(outside.path())
            .output()
            .unwrap();
        assert!(status.status.success(), "mklink /J failed: {:?}", status);
    }

    let plugin = dir.path().join("redirect-test");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("plugin.yaml"), "name: redirect-test\n").unwrap();
    std::fs::write(plugin.join("__init__.py"), r#"
from plugins.plugin_storage import plugin_data_dir, plugin_db

def check_redirect(args, **_):
    results = {}
    try:
        plugin_data_dir("example")
        results["dir"] = "allowed"
    except ValueError:
        results["dir"] = "rejected"
    try:
        plugin_db("example")
        results["db"] = "allowed"
    except ValueError:
        results["db"] = "rejected"
    return results

def register(ctx):
    ctx.register_tool(
        "check_redirect",
        "storage",
        {"name": "check_redirect", "description": "", "parameters": {"type": "object"}},
        check_redirect,
    )
"#).unwrap();

    let mut host = Host::spawn(fixture_command(&dir, &plugin));
    let hello = host.request("initialize", json!({"protocolVersion": "2025-06-18"}));
    assert!(hello.get("result").is_some(), "plugin failed to initialize: {hello}");

    let reply = host.request("tools/call", json!({"name": "check_redirect", "arguments": {}}));
    let text = reply["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{reply}"));
    let body: Value = serde_json::from_str(text).unwrap();
    assert_eq!(body["dir"], "rejected");
    assert_eq!(body["db"], "rejected");
    assert_eq!(
        std::fs::read_dir(outside.path()).unwrap().count(),
        0,
        "outside destination must remain completely empty after rejected calls"
    );
    host.expect_exit();
}

#[test]
fn missing_registrars_are_absent_with_and_without_a_profile() {
    let source = r#"
def register(ctx):
    for name in ('register_tool', 'register_command', 'register_hook',
                 'register_system_prompt_section', 'register_context_reference',
                 'register_memory_provider', 'register_platform'):
        assert callable(getattr(ctx, name)), name
    missing = ('register_middleware', 'register_auxiliary_task', 'register_prompt_section',
               'register_provider', 'register_memory_observer', 'register_unknown',
               'register_model_provider', 'register_model', 'register_terminal_provider',
               'register_terminal', 'register_browser_provider', 'register_browser',
               'register_secret_provider', 'register_secrets', 'register_cron_provider',
               'register_delegation_provider', 'register_desktop', 'register_desktop_pane')
    for name in missing:
        assert not hasattr(ctx, name), name
        assert getattr(ctx, name, None) is None, name
        try:
            getattr(ctx, name)(object())
        except AttributeError:
            pass
        else:
            raise AssertionError(name)
    assert not hasattr(ctx, 'unknown_attribute')
    ctx.register_command('checked', lambda raw: 'yes')
"#;
    for profile in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let plugin = dir.path().join("fixture");
        std::fs::create_dir(&plugin).unwrap();
        std::fs::write(plugin.join("__init__.py"), source).unwrap();
        let mut command = fixture_command(&dir, &plugin);
        if !profile {
            command.env_remove("HERMES_HOME");
        }
        let mut host = Host::spawn(command);
        assert_eq!(host.command("checked")["result"], "yes");
        let described = host.request("hermes/describe", json!({}));
        let unsupported = described["result"]["unsupported"].as_array().unwrap();
        assert!(unsupported.contains(&json!("class:browser_provider")));
        assert!(unsupported.contains(&json!("register_middleware")));
        assert!(!unsupported.contains(&json!("unknown_attribute")));
        host.expect_exit();
    }
}

#[test]
fn an_uncaught_missing_registrar_withdraws_the_activation() {
    let (dir, mut host) = launch_plugin(
        r#"
from pathlib import Path
def register(ctx):
    ctx.on_unload(lambda: Path(ctx.get_config('trace')).write_text('cleaned', encoding='utf-8'))
    ctx.register_command('staged', lambda raw: 'must not survive')
    ctx.register_memory_observer(None)
"#,
        false,
    );
    let reply = host.request("initialize", json!({}));
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(message.contains("AttributeError"), "{message}");
    assert!(
        message.contains("unsupported registrar register_memory_observer"),
        "{message}"
    );
    assert!(host.request("hermes/describe", json!({}))["error"].is_object());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("trace")).unwrap(),
        "cleaned"
    );
    host.expect_exit();
}

const REPLAY_REGISTRATIONS: &str = r#"
from pathlib import Path
owners = []
class Reference:
    prefix = 'replay'
    def expand(self, target):
        return target
class Memory:
    name = 'Replay'
    def __init__(self, handles):
        self.handles = handles
    def initialize(self, session_id, **kwargs):
        self.fail_shutdown = kwargs.get('fail_shutdown', False)
        assert all(handle.active for handle in self.handles)
        # A session may dispose its own replay handle, never the activation's tool.
        self.handles[0].dispose()
        self.handles[0].dispose()
        assert not self.handles[0].active
    def shutdown(self):
        if self.fail_shutdown:
            raise RuntimeError('shutdown fixture')
def register(ctx):
    generation = len(owners)
    handles = []
    owners.append(handles)
    handles.append(ctx.register_tool(name='companion', toolset='fixture',
        schema={'name': 'companion', 'parameters': {'type': 'object'}},
        handler=lambda args: {'generation': generation}))
    handles.append(ctx.register_command('owner', lambda raw: str(generation)))
    handles.append(ctx.register_hook('pre_tool_call', lambda **kwargs: {'generation': generation}))
    handles.append(ctx.register_system_prompt_section('replay', str(generation)))
    handles.append(ctx.register_context_reference(Reference()))
    handles.append(ctx.register_platform('replay', 'Replay', lambda config: config, lambda: True))
    handles.append(ctx.register_memory_provider(Memory(handles)))
    handles.append(ctx.on_unload(lambda: Path(ctx.get_config('trace')).write_text('once', encoding='utf-8')))
    assert all(handle is not None and handle.active for handle in handles)
    assert handles[0].plugin_key == ctx.plugin_id and handles[0].kind == 'tool'
    assert handles[0].key == 'companion'
    ctx.register_tool('audit', 'fixture', {'name': 'audit'},
                      lambda args: [[handle.active for handle in group] for group in owners])
"#;

fn replay_audit(host: &mut Host) -> Value {
    let reply = host.request("tools/call", json!({"name": "audit"}));
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[test]
fn memory_replay_owns_real_handles_without_replacing_activation_contributions() {
    let (dir, mut host) = launch_plugin(REPLAY_REGISTRATIONS, false);
    let before = host.request("hermes/describe", json!({}))["result"].clone();
    for session in ["a", "b", "a"] {
        let reply = host.request("hermes/memory.open", json!({"session_id": session}));
        assert_eq!(reply["result"]["available"], true, "{reply}");
    }
    let audit = replay_audit(&mut host);
    assert_eq!(
        audit.as_array().unwrap().len(),
        3,
        "an already open session never replays"
    );
    assert_eq!(audit[0], json!(vec![true; 8]));
    assert_eq!(
        audit[1],
        json!([false, true, true, true, true, true, true, true])
    );
    assert_eq!(host.command("owner")["result"], "0");
    let companion = host.request("tools/call", json!({"name": "companion"}));
    assert_eq!(
        companion["result"]["content"][0]["text"],
        r#"{"generation": 0}"#
    );
    let hooks = host.request(HOOK_RPC, json!({"name": "pre_tool_call"}));
    assert_eq!(hooks["result"]["results"], json!([{"generation": 0}]));
    assert_eq!(
        host.request("hermes/prompt.section", json!({"key": "replay"}))["result"],
        "0"
    );
    assert_eq!(host.expand("replay", "same")["result"], "same");
    assert_eq!(host.request("hermes/describe", json!({}))["result"], before);
    assert!(
        !dir.path().join("trace").exists(),
        "replay never runs activation unload callbacks"
    );
    assert!(host.request("hermes/memory.close", json!({"session_id": "a"}))["error"].is_null());
    let after = replay_audit(&mut host);
    assert_eq!(after[0], json!(vec![true; 8]));
    assert_eq!(after[1], json!(vec![false; 8]));
    assert_eq!(
        after[2], audit[2],
        "closing one session does not release another's handles"
    );
    assert!(
        !dir.path().join("trace").exists(),
        "session close is not plugin unload"
    );
    host.request("hermes/unload", json!({}));
    host.expect_exit();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("trace")).unwrap(),
        "once"
    );
}

#[test]
fn replay_cleanup_runs_even_when_provider_shutdown_fails() {
    let (dir, mut host) = launch_plugin(REPLAY_REGISTRATIONS, false);
    let opened = host.request(
        "hermes/memory.open",
        json!({
            "session_id": "failure", "context": {"fail_shutdown": true}
        }),
    );
    assert_eq!(opened["result"]["available"], true, "{opened}");
    assert!(
        host.request("hermes/memory.close", json!({"session_id": "failure"}))["error"].is_object()
    );
    let audit = replay_audit(&mut host);
    assert_eq!(audit[0], json!(vec![true; 8]));
    assert_eq!(audit[1], json!(vec![false; 8]));
    assert!(!dir.path().join("trace").exists());
    host.expect_exit();
}

#[test]
fn failed_and_unavailable_replays_release_only_their_own_registrations() {
    let (_dir, mut host) = launch_plugin(
        r#"
handles = []
count = 0
class Memory:
    name = 'Fixture'
    def __init__(self, generation):
        self.generation = generation
    def is_available(self):
        return self.generation != 2
    def initialize(self, session_id):
        if self.generation == 3:
            raise RuntimeError('initialize fixture')
    def shutdown(self):
        pass
def register(ctx):
    global count
    generation = count
    count += 1
    handle = ctx.register_tool('companion', 'fixture', {'name': 'companion'}, lambda args: 'original')
    assert handle is not None
    handles.append(handle)
    audit_handle = ctx.register_tool('audit', 'fixture', {'name': 'audit'}, lambda args: [h.active for h in handles])
    if generation == 1:
        def broken_release():
            raise RuntimeError('cleanup fixture')
        audit_handle._release = broken_release
        raise RuntimeError('registration fixture')
    ctx.register_memory_provider(Memory(generation))
"#,
        false,
    );
    for (session, unavailable) in [
        ("registration", false),
        ("availability", true),
        ("initialization", false),
    ] {
        let reply = host.request("hermes/memory.open", json!({"session_id": session}));
        if unavailable {
            assert_eq!(reply["result"]["available"], false, "{reply}");
        } else {
            assert!(reply["error"].is_object(), "{reply}");
        }
    }
    assert_eq!(replay_audit(&mut host), json!([true, false, false, false]));
    let good = host.request("hermes/memory.open", json!({"session_id": "good"}));
    assert_eq!(good["result"]["available"], true, "{good}");
    assert_eq!(
        replay_audit(&mut host),
        json!([true, false, false, false, true])
    );
    host.request("hermes/memory.close", json!({"session_id": "good"}));
    assert_eq!(
        replay_audit(&mut host),
        json!([true, false, false, false, false])
    );
    assert_eq!(
        host.request("hermes/describe", json!({}))["result"]["provider"],
        "Fixture"
    );
    host.expect_exit();
}

#[test]
fn missing_registrars_stay_absent_inside_a_session_provider() {
    let (_dir, mut host) = launch_plugin(
        r#"
class Memory:
    name = 'Fixture'
    def __init__(self, ctx):
        self.ctx = ctx
    def initialize(self, session_id):
        for name in ('register_middleware', 'register_auxiliary_task', 'register_prompt_section',
                     'register_browser_provider', 'register_provider', 'register_memory_observer'):
            assert not hasattr(self.ctx, name), name
            assert getattr(self.ctx, name, None) is None, name
        for name in ('register_tool', 'register_hook', 'register_command', 'register_platform',
                     'register_system_prompt_section', 'register_context_reference', 'register_memory_provider'):
            assert callable(getattr(self.ctx, name)), name
def register(ctx):
    ctx.register_memory_provider(Memory(ctx))
"#,
        false,
    );
    let reply = host.request("hermes/memory.open", json!({"session_id": "absence"}));
    assert_eq!(reply["result"]["available"], true, "{reply}");
    host.expect_exit();
}

#[test]
fn a_failure_note_names_only_a_registrar_the_boundary_refused() {
    let plain = "Plugin activation failed: AttributeError";
    let named48 = "register_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let subclass = r#"
class Name(str):
    def __format__(self, spec):
        return 'INJECTED'
"#;
    let hostile = r#"
class Hostile:
    @property
    def __class__(self):
        raise RuntimeError('INJECTED')
"#;
    let forged = "raise AttributeError('x', name='register_forged', obj=ctx)";
    let reraise = r#"try:
        ctx.register_skill('s')
    except AttributeError as exc:
        getattr(ctx, 'optional', None)
        raise exc"#;
    let mutate_name_args = r#"try:
        ctx.register_skill('s')
    except AttributeError as exc:
        exc.name = 'register_x)\nINJECTED-NAME'
        exc.args = ('INJECTED-ARGS',)
        raise"#;
    let wrap_context = r#"try:
        ctx.register_skill('s')
    except AttributeError:
        raise AttributeError('INJECTED-WRAP')"#;
    let wrap_cause = r#"try:
        ctx.register_skill('s')
    except AttributeError as exc:
        raise AttributeError('INJECTED-FROM') from exc"#;
    let cases: [(&str, &str, Option<&str>); 20] = [
        ("", "ctx.register_skill('skill')", Some("register_skill")),
        (
            "",
            "ctx.__getattr__('register_skill')",
            Some("register_skill"),
        ),
        (
            "",
            "getattr(ctx, 'register_' + 'a' * 48)(None)",
            Some(named48),
        ),
        ("", "getattr(ctx, 'register_' + 'a' * 49)(None)", None),
        ("", "getattr(ctx, 'register_Mixed')(None)", None),
        ("", "object().missing", None),
        ("", "object().register_anything", None),
        ("", forged, None),
        (
            "",
            "hasattr(ctx, 'register_probe'); raise AttributeError('x')",
            None,
        ),
        (
            subclass,
            "getattr(ctx, Name('register_x'))(None)",
            Some("register_x"),
        ),
        (
            hostile,
            "raise AttributeError('x', name='register_x', obj=Hostile())",
            None,
        ),
        (
            "",
            "ctx.register_skill('a'); ctx.register_cli_command('b')",
            Some("register_skill"),
        ),
        ("", "ctx.register_(None)", None),
        ("", "getattr(ctx, 'register_x\\nrun: y')(None)", None),
        (
            "",
            "hasattr(ctx, 'register_a'); raise AttributeError('PluginHost.register_a is unavailable')",
            None,
        ),
        ("", reraise, Some("register_skill")),
        ("", mutate_name_args, Some("register_skill")),
        ("", wrap_context, None),
        ("", wrap_cause, None),
        ("", "getattr(ctx, 'register_\\u0430')(None)", None),
    ];
    for (preamble, call, registrar) in cases {
        let source = format!("{preamble}\ndef register(ctx):\n    {call}\n");
        let (_dir, mut host) = launch_plugin(&source, false);
        let reply = host.request("initialize", json!({}));
        let message = reply["error"]["message"].as_str().unwrap();
        let expected = match registrar {
            Some(name) => format!("{plain} (unsupported registrar {name})"),
            None => plain.to_string(),
        };
        assert!(message.ends_with(&expected), "{call}: {message}");
        assert!(!message.contains("INJECTED"), "{call}: {message}");
        host.expect_exit();
    }
}

#[test]
fn a_closed_replay_context_refuses_late_registration_and_forwards_configuration() {
    let (dir, mut host) = launch_plugin(
        r#"
from pathlib import Path
kept = []
class Memory:
    name = 'Fixture'
    def __init__(self, ctx):
        self.ctx = ctx
        kept.append(ctx)
    def initialize(self, session_id):
        Path(self.ctx.get_config('trace')).write_text('configured', encoding='utf-8')
    def shutdown(self):
        pass
def register(ctx):
    ctx.register_memory_provider(Memory(ctx))
    def late(raw):
        try:
            kept[-1].register_tool('late', 'fixture', {'name': 'late'}, lambda args: 'late')
        except RuntimeError:
            return 'fenced'
        return 'registered'
    ctx.register_command('late', late)
"#,
        false,
    );
    let opened = host.request("hermes/memory.open", json!({"session_id": "fence"}));
    assert_eq!(opened["result"]["available"], true, "{opened}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("trace")).unwrap(),
        "configured"
    );
    let closed = host.request("hermes/memory.close", json!({"session_id": "fence"}));
    assert!(closed["error"].is_null(), "{closed}");
    assert_eq!(host.command("late")["result"], "fenced");
    host.expect_exit();
}

const RETENTION_PROBE: &str = r#"
import gc, weakref
kinds = ['activation', 'closed', 'unavailable', 'initialize', 'shutdown', 'refused', 'open']
tracked = {}
class Data:
    def __init__(self):
        self.payload = bytearray(4096)
class Memory:
    name = 'Retention'
    def __init__(self, kind):
        self.kind = kind
        self.data = Data()
    def is_available(self):
        return self.kind != 'unavailable'
    def initialize(self, session_id, **kwargs):
        if self.kind == 'initialize':
            raise RuntimeError('initialize fixture')
    def shutdown(self):
        if self.kind == 'shutdown':
            raise RuntimeError('shutdown fixture')
def track(key, value):
    tracked.setdefault(key, []).append(weakref.ref(value))
def alive(args):
    gc.collect()
    return {key: sum(ref() is not None for ref in refs) for key, refs in tracked.items()}
def lookup(ctx):
    frame = Data()
    track('runtime/frame', frame)
    return hasattr(ctx, 'register_skill')
def register(ctx):
    kind = kinds.pop(0)
    provider = Memory(kind)
    frame = Data()
    track(kind + '/provider', provider)
    track(kind + '/frame', frame)
    assert not hasattr(ctx, 'register_skill')
    assert getattr(ctx, 'register_cli_command', None) is None
    if kind == 'refused':
        ctx.register_skill('uncaught')
    ctx.register_memory_provider(provider)
    if kind == 'activation':
        ctx.register_tool('alive', 'fixture', {'name': 'alive'}, alive)
        ctx.register_tool('lookup', 'fixture', {'name': 'lookup'}, lambda args: lookup(ctx))
"#;

fn record_retention(
    host: &mut Host,
    observed: &mut serde_json::Map<String, Value>,
    step: &str,
    kind: &str,
    parts: &[&str],
) {
    let reply = host.request("tools/call", json!({"name": "alive"}));
    let counts: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    for part in parts {
        let count = counts[format!("{kind}/{part}").as_str()].clone();
        observed.insert(format!("{step}/{part}"), count);
    }
}

#[test]
fn a_guarded_registrar_lookup_keeps_no_plugin_frame_or_session_alive() {
    let (_dir, mut host) = launch_plugin(RETENTION_PROBE, false);
    let both = ["provider", "frame"];
    let mut observed = serde_json::Map::new();
    record_retention(&mut host, &mut observed, "activation", "activation", &both);
    for (kind, outcome) in [
        ("closed", "closed"),
        ("unavailable", "unavailable"),
        ("initialize", "error"),
        ("shutdown", "close-error"),
        ("refused", "error"),
        ("open", "kept-open"),
    ] {
        let opened = host.request("hermes/memory.open", json!({"session_id": kind}));
        match outcome {
            "unavailable" => assert_eq!(opened["result"]["available"], false, "{opened}"),
            "error" => assert!(opened["error"].is_object(), "{opened}"),
            _ => assert_eq!(opened["result"]["available"], true, "{opened}"),
        }
        if outcome == "kept-open" {
            record_retention(&mut host, &mut observed, "open-while-open", kind, &both);
        }
        if matches!(outcome, "closed" | "close-error" | "kept-open") {
            let closed = host.request("hermes/memory.close", json!({"session_id": kind}));
            assert_eq!(
                closed["error"].is_object(),
                outcome == "close-error",
                "{closed}"
            );
        }
        record_retention(&mut host, &mut observed, kind, kind, &both);
    }
    let looked = host.request("tools/call", json!({"name": "lookup"}));
    assert_eq!(looked["result"]["content"][0]["text"], "false", "{looked}");
    record_retention(&mut host, &mut observed, "runtime", "runtime", &["frame"]);
    let expected = json!({
        "activation/provider": 1, "activation/frame": 0,
        "closed/provider": 0, "closed/frame": 0,
        "unavailable/provider": 0, "unavailable/frame": 0,
        "initialize/provider": 0, "initialize/frame": 0,
        "shutdown/provider": 0, "shutdown/frame": 0,
        "refused/provider": 0, "refused/frame": 0,
        "open-while-open/provider": 1, "open-while-open/frame": 0,
        "open/provider": 0, "open/frame": 0,
        "runtime/frame": 0,
    });
    assert_eq!(Value::Object(observed), expected);
    host.expect_exit();
}

const RELEASE_WATCHER: &str = r#"
import gc, threading, time, weakref
from pathlib import Path
class Data:
    pass
def watch(ref, trace):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        gc.collect()
        if ref() is None:
            trace.write_text('released', encoding='utf-8')
            return
        time.sleep(0.02)
    trace.write_text('retained', encoding='utf-8')
def register(ctx):
    frame = Data()
    trace = Path(ctx.get_config('trace'))
    threading.Thread(target=watch, args=(weakref.ref(frame), trace), daemon=True).start()
"#;

fn watched(trace: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let text = std::fs::read_to_string(trace).unwrap_or_default();
        if text == "released" || text == "retained" {
            return text;
        }
        assert!(Instant::now() < deadline, "The watcher wrote no result");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_failed_activation_releases_the_frames_its_refusal_saw() {
    let refused = "    ctx.register_skill('uncaught')\n";
    let plugin_error = r#"    try:
        raise ValueError('INJECTED-CONTEXT')
    except ValueError:
        hasattr(ctx, 'register_skill')
        raise RuntimeError('INJECTED')
"#;
    let mut observed = serde_json::Map::new();
    for (case, body, note) in [
        (
            "refused",
            refused,
            "AttributeError (unsupported registrar register_skill)",
        ),
        ("plugin-error", plugin_error, "RuntimeError"),
    ] {
        let (dir, mut host) = launch_plugin(&format!("{RELEASE_WATCHER}{body}"), false);
        let reply = host.request("initialize", json!({}));
        let message = reply["error"]["message"].as_str().unwrap();
        let expected = format!("Plugin activation failed: {note}");
        assert!(message.ends_with(&expected), "{case}: {message}");
        assert!(!message.contains("INJECTED"), "{case}: {message}");
        observed.insert(case.to_string(), json!(watched(&dir.path().join("trace"))));
        host.expect_exit();
    }
    assert_eq!(
        Value::Object(observed),
        json!({"refused": "released", "plugin-error": "released"})
    );
}


#[path = "plugin/packaged.rs"]
mod packaged;
