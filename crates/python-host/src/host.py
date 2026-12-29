"""Run the registrations and callbacks in one embedded Python plugin process."""

import asyncio
import copy
import dis
from contextvars import ContextVar
import importlib.util
import inspect
import json
import os
import sys
import threading
import types
from contextlib import nullcontext, suppress
from enum import Enum
from mercury_registration_compat import ProviderReplay, RegistrationBoundary

# The protocol owns stdout; anything a plugin prints goes to stderr.
sys.stdout = sys.stderr


def load(plugin_dir, name):
    if "hermes_plugins" not in sys.modules:
        namespace = types.ModuleType("hermes_plugins")
        namespace.__path__ = []
        sys.modules["hermes_plugins"] = namespace
    qualified = f"hermes_plugins.{name}"
    spec = importlib.util.spec_from_file_location(
        qualified, os.path.join(plugin_dir, "__init__.py"), submodule_search_locations=[plugin_dir])
    module = importlib.util.module_from_spec(spec)
    sys.modules[qualified] = module
    # Worker processes the plugin starts import its functions by this name.
    os.environ["HERMES_PLUGIN_FOLDER"], os.environ["HERMES_PLUGIN_MODULE"] = plugin_dir, name
    spec.loader.exec_module(module)
    return module


class _PluginFinder:
    """In a worker process: finds the plugin's module when a task names one of its functions.
    Found on demand, after multiprocessing has given the worker the plugin's import path."""

    def __init__(self, folder, name):
        self._folder, self._qualified = folder, f"hermes_plugins.{name}"

    def find_spec(self, fullname, path=None, target=None):
        if fullname != self._qualified:
            return None
        return importlib.util.spec_from_file_location(
            fullname, os.path.join(self._folder, "__init__.py"), submodule_search_locations=[self._folder])


def expose_plugin_to_worker():
    folder, name = os.environ.get("HERMES_PLUGIN_FOLDER"), os.environ.get("HERMES_PLUGIN_MODULE")
    if not folder or not name:
        return
    if "hermes_plugins" not in sys.modules:
        namespace = types.ModuleType("hermes_plugins")
        namespace.__path__ = []
        sys.modules["hermes_plugins"] = namespace
    sys.meta_path.append(_PluginFinder(folder, name))


def _accepted(fn, args, kwargs):
    try:
        parameters = inspect.signature(fn).parameters.values()
    except (TypeError, ValueError):
        return kwargs
    positional = [p for p in parameters if p.kind in (p.POSITIONAL_ONLY, p.POSITIONAL_OR_KEYWORD)]
    bound = {p.name for p in positional[:len(args)] if p.kind is p.POSITIONAL_OR_KEYWORD}
    any_keyword = any(p.kind is p.VAR_KEYWORD for p in parameters)
    names = {p.name for p in parameters if p.kind in (p.POSITIONAL_OR_KEYWORD, p.KEYWORD_ONLY)}
    return {k: v for k, v in kwargs.items() if k not in bound and (any_keyword or k in names)}


_loop = None
_loop_lock = threading.Lock()


def _plugin_loop():
    """One event loop for the plugin's life: a client made in one callback stays usable in the next.
    A fresh asyncio.run() per callback would close the loop such a client is bound to."""
    global _loop
    with _loop_lock:
        if _loop is None:
            loop = asyncio.new_event_loop()
            threading.Thread(target=loop.run_forever, name="plugin-event-loop", daemon=True).start()
            _loop = loop
        return _loop


def call(fn, args, kwargs, running=None):
    result = fn(*args, **_accepted(fn, args, kwargs))
    if inspect.isawaitable(result):
        result = asyncio.run_coroutine_threadsafe(_wait(result, running), _plugin_loop()).result()
    return result


async def _wait(awaitable, running=None):
    if running is not None:
        running.attach(asyncio.get_running_loop(), asyncio.current_task())
    return await awaitable


class _Running:
    """A tool call that can be cancelled while it awaits. Python cannot stop one that blocks."""

    def __init__(self):
        self._lock = threading.Lock()
        self._task = None
        self._cancelled = False

    def attach(self, loop, task):
        with self._lock:
            self._task = (loop, task)
            if self._cancelled:
                task.cancel()

    def cancel(self):
        with self._lock:
            self._cancelled = True
            if self._task is not None:
                loop, task = self._task
                try:
                    loop.call_soon_threadsafe(task.cancel)
                except RuntimeError:
                    pass  # It has just finished.


def dumps(value):
    return value if isinstance(value, str) else json.dumps(value, default=str)


_TOOL_HOOKS = {"pre_tool_call", "transform_tool_result", "post_tool_call"}
_PROMPT_HOOKS = {"pre_prompt_submit", "on_turn_complete"}
_LIFECYCLE_HOOKS = {"on_session_end", "on_session_delete"}
_MEMORY_METHODS = {
    "on_turn_start", "system_prompt_block", "prefetch", "recall_status", "get_tool_schemas",
    "handle_tool_call", "sync_turn", "queue_prefetch", "on_session_end",
}
_BUILTIN_REFERENCES = {"diff", "staged", "file", "folder", "git", "url", "skill", "prompt"}

# The published extension contract. `initialize` reports it before a plugin registers anything,
# so a package can check what this host takes. crates/engine/src/plugins/contract.rs publishes
# the same rows; a row changes here only together with a version bump there.
_SDK_CONTRACT = {
    "contract": "hermes.plugin.sdk",
    "version": 2,
    "classes": [
        {"class": "tool", "status": "supported", "activation": "now",
         "note": "register_tool: callable as soon as the activation is current; a chat that already saved its tool list offers it after its next prompt snapshot."},
        {"class": "command", "status": "supported", "activation": "now",
         "note": "register_command: a slash command resolved against the current activation."},
        {"class": "hook", "status": "supported", "activation": "now",
         "note": "register_hook: pre_tool_call, transform_tool_result, post_tool_call, pre_prompt_submit, on_turn_complete, on_session_end and on_session_delete."},
        {"class": "system_prompt_section", "status": "supported", "activation": "next_session",
         "note": "register_system_prompt_section: pinned into a chat's prompt at its next prompt snapshot, not the next turn."},
        {"class": "context_reference", "status": "supported", "activation": "next_session",
         "note": "register_context_reference: an @prefix:value expansion admitted at the chat's next prompt snapshot."},
        {"class": "memory_provider", "status": "supported", "activation": "now",
         "note": "register_memory_provider: opens one fresh provider per session for the selected plugin."},
        {"class": "skill", "status": "supported", "activation": "reload",
         "note": "A skills/ directory in the package joins the skill store when the profile reloads it."},
        {"class": "mcp_server", "status": "supported", "activation": "reload",
         "note": "mcp.json in an Agent Plugins v1 package is connected for every turn while enabled."},
        {"class": "messaging_platform", "status": "accepted", "activation": "reload",
         "note": "register_platform: stored and reported; this gateway does not start a native adapter for it."},
        {"class": "model_provider", "status": "unsupported", "activation": "reload",
         "note": "No register_model_provider: a plugin cannot add or replace a model endpoint."},
        {"class": "terminal_provider", "status": "unsupported", "activation": "reload",
         "note": "No terminal-provider interface: terminal tools belong to the profile's own runtime."},
        {"class": "browser_provider", "status": "unsupported", "activation": "reload",
         "note": "No browser/web/media provider interface: those tools come from the host's own bundles."},
        {"class": "secret_store", "status": "unsupported", "activation": "reload",
         "note": "No secret-store provider: agent.secret_scope only reads the profile's existing secrets."},
        {"class": "cron", "status": "unsupported", "activation": "reload",
         "note": "No scheduler interface: cron jobs are the profile's own routines, not plugin registrations."},
        {"class": "delegation", "status": "unsupported", "activation": "reload",
         "note": "No delegation interface: subagent work is driven by the profile's client, not a plugin."},
        {"class": "desktop", "status": "unsupported", "activation": "reload",
         "note": "No docked panes, themes, palette or composer contributions: a plugin page runs in the sandboxed web view."},
    ],
    "unsupported": ["model_provider", "terminal_provider", "browser_provider",
                    "secret_store", "cron", "delegation", "desktop"],
}
# Roots of the upstream package a plugin may import. Naming one in a compatibility result
# tells an author the package targeted the upstream agent rather than this contract.
_UPSTREAM_ROOTS = {"agent", "hermes_cli", "hermes_constants", "hermes_state", "plugins"}
class DuplicateContribution(ValueError):
    def __init__(self, kind):
        self.kind = kind


def failure_note(exc, provided, registrar_note=""):
    """Expose host-generated diagnostics without relaying plugin exception text."""
    kind = type(exc)
    if kind is ImportError or kind is ModuleNotFoundError:
        return compatibility_note(exc, provided)
    if kind is DuplicateContribution and isinstance(exc.kind, ContributionKind):
        return f"Duplicate {exc.kind.value} contribution"
    for builtin in (RuntimeError, ValueError, TypeError, NameError, AttributeError, OSError):
        if kind is builtin:
            return f"Plugin activation failed: {builtin.__name__}{registrar_note}"
    return "Plugin activation failed"


def failed_import(exc):
    """Read only names written in the import statement that actually failed."""
    if exc.__traceback__ is None:
        return None, None
    code = dis.Bytecode.from_traceback(exc.__traceback__)
    module = None
    for instruction in code:
        if instruction.offset > code.current_offset:
            break
        if instruction.opname == "IMPORT_NAME":
            module = instruction.argval
        if instruction.offset == code.current_offset:
            if instruction.opname == "IMPORT_NAME":
                return module, None
            if instruction.opname == "IMPORT_FROM":
                return module, instruction.argval
            break
    return None, None


def compatibility_note(exc, provided):
    """One actionable sentence for a package that needs an interface this host does not have."""
    contract = _SDK_CONTRACT
    module, symbol = failed_import(exc)
    reason = "This plugin could not be imported."
    if module and len(module) <= 200:
        root = module.split(".")[0]
        what = "the private upstream module" if root in _UPSTREAM_ROOTS else "the Python module"
        if type(exc) is ModuleNotFoundError:
            reason = f"This plugin requires {what} {module!r}, which the native host does not provide."
        elif symbol and len(symbol) <= 128:
            reason = f"This plugin cannot import name {symbol!r} from {module!r}."
        else:
            reason = f"This plugin could not import {module!r}."
    accepted = [row["class"] for row in contract["classes"] if row["status"] != "unsupported"]
    return (
        f"{reason} {contract['contract']} {contract['version']} accepts "
        f"{', '.join(accepted)}; it declares "
        f"{', '.join(contract['unsupported'])} unsupported. Stock modules available here: "
        f"{', '.join(provided) if provided else 'none'}. Target the contract, or run the plugin "
        "through the installed upstream agent."
    )


class ContributionKind(str, Enum):
    TOOL = "tool"
    COMMAND = "command"
    HOOK = "hook"
    PROVIDER = "provider"
    PLATFORM = "platform"
    CONTEXT_REFERENCE = "context_reference"
    SYSTEM_PROMPT_SECTION = "system_prompt_section"
    UNLOAD = "unload"


def _valid_identifier(value, limit=128):
    return (isinstance(value, str) and 0 < len(value) <= limit
            and all(ch in "abcdefghijklmnopqrstuvwxyz0123456789._-" for ch in value))


def _discard_identity(items, entry):
    for index, item in enumerate(items):
        if item is entry:
            del items[index]
            break


class PluginRegistration:
    def __init__(self, plugin_key, kind, key, release):
        self.plugin_key = plugin_key
        self.kind = kind
        self.key = key
        self._release = release

    @property
    def active(self):
        return self._release is not None

    def dispose(self):
        release, self._release = self._release, None
        if release is not None:
            release()


# Async plugin callbacks share one event loop across conversations.
_parent_request = ContextVar("parent_request", default=None)


class _Inference:
    def __init__(self, service):
        self._service = service

    async def _request(self, operation, args, kwargs):
        payload = json.dumps({"args": args, "kwargs": kwargs, "parent": _parent_request.get()}, allow_nan=False)
        return json.loads(await asyncio.to_thread(self._service.request, operation, payload))

    async def aembed(self, *args, **kwargs):
        return await self._request("aembed", args, kwargs)

    async def acomplete_structured(self, *args, **kwargs):
        return await self._request("acomplete_structured", args, kwargs)


class PluginHost(RegistrationBoundary):
    def __init__(self, plugin_id, compat, service, version):
        self.plugin_id = plugin_id
        self._compat = compat
        if compat is not None:
            self.state = compat.PluginState(plugin_id)
        self._register = None
        self._commands = {}
        self._tools = {}
        self._hooks = []
        self._unloads = []
        self._unsupported = set()
        self._sessions = {}
        self._provider = None
        self._platforms = {}
        self._references = {}
        self._prompt_sections = {}
        self._registrations = []
        self._module = None
        self._closed = False
        self._host_version = version
        self._failure = None
        # Readable during register(), before any of its own registrations exist.
        self.contract = copy.deepcopy(_SDK_CONTRACT)
        if service is not None:
            self.llm = _Inference(service)

    def activate(self, plugin_dir):
        module_name = "".join(ch if ch.isascii() and ch.isalnum() else "_" for ch in self.plugin_id)
        self._module = f"hermes_plugins.{module_name}"
        with self._refusal_diagnostics():
            try:
                self._register = load(plugin_dir, module_name).register
                call(self._register, (self,), {})
            except BaseException as exc:
                provided = self._compat.provided() if self._compat is not None else []
                raise RuntimeError(failure_note(exc, provided, self._registrar_note(exc))) from exc

    def fail(self, message):
        """Keep serving so the client receives this instead of a bare host exit."""
        self._failure = message

    def _track(self, kind, key, release):
        registration = PluginRegistration(self.plugin_id, kind, key, release)
        if self._closed:
            registration.dispose()
            raise RuntimeError("Plugin activation has ended")
        self._registrations.append(registration)
        return registration

    def _add(self, registry, kind, key, value):
        if key in registry:
            raise DuplicateContribution(kind)
        registry[key] = value

        def remove():
            if registry.get(key) is value:
                del registry[key]

        return self._track(kind, key, remove)

    def get_config(self, key, default=None):
        name = "".join(ch.upper() if ch.isascii() and ch.isalnum() else "_" for ch in key)
        return os.environ.get(f"PLUGIN_CONFIG_{name}", default)

    def register_tool(self, name, toolset, schema, handler, check_fn=None, requires_env=None,
                      is_async=False, description="", emoji="", override=False):
        if not name or not all(ch.isascii() and (ch.isalnum() or ch in "_-") for ch in name):
            raise ValueError(f"Tool name {name!r} must be letters, digits, _ or -")
        entry = (schema, handler, check_fn, [key for key in requires_env or [] if isinstance(key, str)], description)
        for previous in reversed(self._registrations):
            if previous.kind == ContributionKind.TOOL and previous.key == name and previous.active:
                previous.dispose()
                break
        self._tools[name] = entry

        def remove():
            if self._tools.get(name) is entry:
                del self._tools[name]

        return self._track(ContributionKind.TOOL, name, remove)

    def register_command(self, name, handler, description="", args_hint="", argument_mode=None):
        name = name.lower().strip().lstrip("/").replace(" ", "-")
        if not name or not name.isprintable() or any(ch.isspace() for ch in name):
            self._unsupported.add("register_command:invalid-name")
            return None
        if not callable(handler):
            raise TypeError("Slash command handler must be callable")
        hint = (args_hint or "").strip()
        if argument_mode not in {"options", "text", "mixed"}:
            argument_mode = "text" if hint else None
        entry = ({"name": name, "description": description or "Plugin command", "args_hint": hint,
                  "argument_mode": argument_mode}, handler)
        registrations = self._commands.setdefault(name, [])
        registrations.append(entry)

        def remove():
            _discard_identity(registrations, entry)
            if not registrations and self._commands.get(name) is registrations:
                del self._commands[name]

        return self._track(ContributionKind.COMMAND, name, remove)

    def register_hook(self, hook_name, callback, hold_stream=False):
        if hook_name not in _TOOL_HOOKS | _LIFECYCLE_HOOKS | _PROMPT_HOOKS:
            self._unsupported.add(f"hook:{hook_name}")
            return None
        if not callable(callback):
            raise TypeError("Hook callback must be callable")
        entry = (hook_name, callback)
        self._hooks.append(entry)
        return self._track(ContributionKind.HOOK, hook_name, lambda: _discard_identity(self._hooks, entry))

    def on_unload(self, callback):
        if not callable(callback):
            raise TypeError("Unload callback must be callable")
        entry = (callback,)
        self._unloads.append(entry)
        return self._track(ContributionKind.UNLOAD, "on_unload", lambda: _discard_identity(self._unloads, entry))

    def register_memory_provider(self, provider):
        if not callable(getattr(provider, "initialize", None)):
            raise TypeError("Memory provider must provide initialize()")
        if self._provider is not None:
            raise ValueError("Plugin already registered a memory provider")
        self._provider = provider
        return self._track(ContributionKind.PROVIDER, "memory", lambda: setattr(self, "_provider", None))

    def register_platform(self, name, label, adapter_factory, check_fn, validate_config=None,
                          required_env=None, install_hint="", **options):
        if not _valid_identifier(name):
            raise ValueError("Platform name must be a lowercase identifier")
        if not callable(adapter_factory) or not callable(check_fn):
            raise TypeError("Platform factory and availability check must be callable")
        if validate_config is not None and not callable(validate_config):
            raise TypeError("Platform config validator must be callable")
        entry = (label, adapter_factory, check_fn, validate_config, tuple(required_env or ()), install_hint)
        return self._add(self._platforms, ContributionKind.PLATFORM, name, entry)

    def register_context_reference(self, provider):
        name = str(getattr(provider, "prefix", "")).strip().lower()
        if not _valid_identifier(name, 64) or name in _BUILTIN_REFERENCES:
            raise ValueError("Context reference requires a non-reserved lowercase prefix")
        if not callable(getattr(provider, "expand", None)):
            raise TypeError("Context reference provider must provide expand()")
        return self._add(self._references, ContributionKind.CONTEXT_REFERENCE, name, provider)

    def register_system_prompt_section(self, id, content, *, position="after_memory", max_chars=4000):
        if not _valid_identifier(id):
            raise ValueError("System prompt section id must be a lowercase identifier")
        if not isinstance(content, str) and not callable(content):
            raise TypeError("System prompt section content must be a string or callable")
        if position != "after_memory":
            raise ValueError("System prompt sections use the after_memory position")
        if type(max_chars) is not int or not 1 <= max_chars <= 4000:
            raise ValueError("System prompt section max_chars must be between 1 and 4000")
        return self._add(self._prompt_sections, ContributionKind.SYSTEM_PROMPT_SECTION, id, (content, max_chars))

    def _scope(self, context):
        return self._compat.session_scope(context) if self._compat is not None else nullcontext()

    def _tool_available(self, entry):
        _, _, check, requires_env, _ = entry
        if any(not os.environ.get(key) for key in requires_env):
            return False
        try:
            return check is None or bool(check())
        except Exception:
            return False

    def _list_tools(self):
        tools = []
        for name, entry in list(self._tools.items()):
            if self._tool_available(entry):
                schema, _, _, _, description = entry
                if isinstance(schema, str):
                    with suppress(ValueError):
                        schema = json.loads(schema)
                if not isinstance(schema, dict):
                    schema = {}
                parameters = schema.get("parameters")
                tools.append({"name": name, "description": schema.get("description") or description,
                              "inputSchema": parameters if isinstance(parameters, dict) else {"type": "object"}})
        return {"tools": tools}

    def _call_tool(self, params, running=None):
        if self._closed:
            raise RuntimeError("Plugin activation has ended")
        name = params.get("name", "")
        entry = self._tools.get(name)
        if entry is None or not self._tool_available(entry):
            raise ValueError(f"Unknown tool: {name}")
        try:
            with self._scope(params.get("context", {})):
                kwargs = {"task_id": params["task_id"]} if "task_id" in params else {}
                text = dumps(call(entry[1], (params.get("arguments", {}),), kwargs, running))
            failed = self._compat is not None and isinstance(text, self._compat.ToolError)
        except asyncio.CancelledError:
            text, failed = json.dumps({"error": "Cancelled"}), True
        except Exception as exc:
            text, failed = json.dumps({"error": str(exc)}), True
        return {"content": [{"type": "text", "text": text}], "isError": failed}

    def _describe(self):
        contributions = sorted({(entry.kind.value, entry.key) for entry in self._registrations
                                if entry.active and entry.kind != ContributionKind.UNLOAD})
        return {"commands": [items[-1][0] for items in self._commands.values()],
                "provider": str(getattr(self._provider, "name", self.plugin_id)) if self._provider is not None else None,
                "contributions": [{"kind": kind, "key": key} for kind, key in contributions],
                "unsupported": sorted(self._unsupported)}

    def _render_prompt_section(self, params):
        content, max_chars = self._prompt_sections[params["key"]]
        with self._scope(params.get("context", {})):
            if callable(content):
                content = call(content, (types.MappingProxyType(params.get("context", {})),), {})
        if not isinstance(content, str):
            raise TypeError("System prompt section must produce a string")
        return content[:max_chars]

    def _expand_reference(self, params):
        provider = self._references[params["key"]]
        with self._scope(params.get("context", {})):
            result = call(provider.expand, (params["target"],), {})
        return result[:4000] if isinstance(result, str) else None

    def _command(self, params):
        name = params["name"]
        handlers = self._commands.get(name)
        if not handlers:
            raise ValueError(f"Unknown command: /{name}")
        context = params.get("context", {})
        accepted = {key: value for key, value in context.items() if key in {"source", "session_id", "session_key", "platform"}}
        if isinstance(accepted.get("source"), dict):
            accepted["source"] = types.SimpleNamespace(**accepted["source"])
        with self._scope(context):
            result = call(handlers[-1][1], (params.get("arguments", ""),), accepted)
        return None if result is None else str(result)

    def _run_hook(self, params):
        name = params["name"]
        results = []
        with self._scope(params.get("context", {})):
            for hook, callback in self._hooks[:]:
                if hook != name:
                    continue
                try:
                    result = call(callback, (), params.get("kwargs", {}))
                    if result is not None:
                        results.append(result)
                except Exception as exc:
                    if name == "pre_tool_call" or name in _LIFECYCLE_HOOKS:
                        raise
                    print(f"{self.plugin_id}: {name} hook failed: {exc}", file=sys.stderr)
        return {"results": results}

    def _memory_open(self, session_id, context):
        if session_id in self._sessions:
            return {"available": True}
        if self._provider is None:
            return {"available": False, "reason": "The plugin did not register a memory provider"}
        context = {**context, "session_id": session_id}
        collector = ProviderReplay(self)
        retained = False
        try:
            with self._scope(context):
                call(self._register, (collector,), {})
                provider = collector.provider
                if provider is None or provider is self._provider or any(
                    provider is existing for existing, _, _ in self._sessions.values()
                ):
                    raise ValueError("Memory registration must supply a fresh provider instance for each session")
                if hasattr(provider, "is_available") and not call(provider.is_available, (), {}):
                    reason = getattr(provider, "unavailable_reason", lambda: None)()
                    return {"available": False, "reason": reason or "The provider is unavailable"}
                # The caller supplies identity and workspace fields, and the worker pins the profile.
                kwargs = dict(context)
                kwargs.pop("session_id")
                if os.environ.get("HERMES_HOME"):
                    kwargs["hermes_home"] = os.environ["HERMES_HOME"]
                try:
                    call(provider.initialize, (session_id,), kwargs)
                except Exception:
                    self._shutdown_provider(provider)
                    raise
            self._sessions[session_id] = (provider, context, collector)
            retained = True
            return {"available": True}
        finally:
            if not retained:
                collector.close()

    def _memory_call(self, params):
        method = params["method"]
        if method not in _MEMORY_METHODS:
            raise ValueError(f"Unsupported provider method: {method}")
        ready = self._sessions.get(params["session_id"])
        if ready is None:
            raise ValueError("The session's memory provider is unavailable")
        provider, context, _ = ready
        callback = getattr(provider, method, None)
        if callback is None:
            return None
        with self._scope(context):
            result = call(callback, tuple(params.get("args", ())), params.get("kwargs", {}))
        if method == "recall_status" and result is not None and not isinstance(result, dict):
            return {"provider_label": result.provider_label, "count": result.count, "glyph": result.glyph}
        return result

    def _shutdown_provider(self, provider):
        shutdown = getattr(provider, "shutdown", None)
        if shutdown is not None:
            call(shutdown, (), {})

    def _memory_close(self, session_id):
        ready = self._sessions.pop(session_id, None)
        if ready is not None:
            provider, context, collector = ready
            try:
                with self._scope(context):
                    self._shutdown_provider(provider)
            finally:
                collector.close()

    def close(self):
        if self._closed:
            return
        self._closed = True
        errors = []
        for session_id in list(self._sessions):
            try:
                self._memory_close(session_id)
            except BaseException as exc:
                errors.append(str(exc))
        for (callback,) in reversed(self._unloads[:]):
            try:
                call(callback, (), {})
            except BaseException as exc:
                errors.append(str(exc))
        for registration in reversed(self._registrations):
            try:
                registration.dispose()
            except Exception as exc:
                errors.append(str(exc))
        self._registrations.clear()
        self._register = None
        if self._module is not None:
            for name in list(sys.modules):
                if name == self._module or name.startswith(f"{self._module}."):
                    sys.modules.pop(name, None)
        if errors:
            raise RuntimeError("; ".join(errors))

    def _dispatch(self, method, params):
        if method == "hermes/unload":
            return self.close()
        if self._failure is not None:
            raise RuntimeError(self._failure)
        if self._closed:
            raise RuntimeError("Plugin activation has ended")
        if method == "initialize":
            return {"protocolVersion": params.get("protocolVersion", "2025-06-18"),
                    "capabilities": {"tools": {}, "experimental": {"hermes": {
                        "hooks": sorted({name for name, _ in self._hooks}),
                        "contract": copy.deepcopy(_SDK_CONTRACT),
                    }}}, "serverInfo": {"name": self.plugin_id, "version": self._host_version}}
        if method == "ping":
            return {}
        if method == "tools/list":
            return self._list_tools()
        if method == "tools/call":
            return self._call_tool(params)
        if method == "hermes/describe":
            return self._describe()
        if method == "hermes/prompt.section":
            return self._render_prompt_section(params)
        if method == "hermes/context.reference":
            return self._expand_reference(params)
        if method == "hermes/command":
            return self._command(params)
        if method == "hermes/hook":
            return self._run_hook(params)
        if method == "hermes/memory.open":
            return self._memory_open(params["session_id"], params.get("context", {}))
        if method == "hermes/memory.call":
            return self._memory_call(params)
        if method == "hermes/memory.close":
            return self._memory_close(params["session_id"])
        if method == "hermes/history" and self._compat is not None:
            return self._compat.project(params)
        raise ValueError(f"Unsupported method: {method}")

    def prepare_tool(self):
        return _Running()

    def call_tool_json(self, encoded, running, parent):
        token = _parent_request.set(parent)
        try:
            return json.dumps(self._call_tool(json.loads(encoded), running), default=str, allow_nan=False)
        finally:
            _parent_request.reset(token)

    def dispatch_json(self, method, encoded, parent):
        token = _parent_request.set(parent)
        try:
            return json.dumps(self._dispatch(method, json.loads(encoded)), default=str, allow_nan=False)
        finally:
            _parent_request.reset(token)


def start(plugin_dir, name, packages, home, compat, service, version):
    if packages:
        sys.path.insert(0, packages)
    if home:
        compat.install(home)
    host = PluginHost(name, compat if home else None, service, version)
    try:
        host.activate(plugin_dir)
    except BaseException as exc:
        # The activation is withdrawn, and the reason becomes this host's answer to the
        # client: a process that only printed to stderr left that reason unread.
        with suppress(Exception):
            host.close()
        host.fail(str(exc))
    return host


def install(target, requirements):
    # Wheels only: an sdist build would run setup.py through sys.executable, which here is the
    # host, and no plugin code should run at install time anyway.
    from pip._internal.cli.main import main

    status = main(["install", "--disable-pip-version-check", "--no-input", "--only-binary=:all:",
                   "--upgrade", "--target", target, *requirements])
    if status == 0:
        import sysconfig
        from pathlib import Path

        suffix = sysconfig.get_config_var("EXT_SUFFIX")
        if sys.implementation.name == "cpython" and suffix:
            marker_path = Path(target) / ".mercury-python-abi"
            marker_path.unlink(missing_ok=True)
            with marker_path.open("x", encoding="ascii") as marker:
                marker.write(suffix)
    return status
