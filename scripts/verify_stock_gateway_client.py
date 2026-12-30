"""Opt-in local interoperability smoke for the pinned stock GatewayClient.

Run from the rewrite repo with the stock checkout containing the selected revision:
  <installed-agent-python.exe> scripts/verify_stock_gateway_client.py --source-checkout C:\\!bin\\workspace\\hermes-agent --gateway-exe <integrated-mercury-gateway.exe>

The script archives the pinned stock source into a temporary directory, starts the local Rust
gateway and an in-process deterministic OpenAI-compatible mock, then drives a manual approval,
disconnect, retry and history read through the stock Python client module. Use --client 1.0.0
or --client 1.1.2 to also test restart, replay gaps, local groups and hosted-room limits.

The fixture starts the integrated Rust gateway owner with an isolated HERMES_HOME and
MERCURY_DATA_DIR, then uses the stock runtime discovery, local control endpoint, one-use ticket,
and connect_gateway path without monkeypatches.
"""
from __future__ import annotations

import argparse
import asyncio
import json
import os
from pathlib import Path
import queue
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from verify_stock_composer_shell import PINNED_STOCK_SHA, stock_source


CLIENTS = {
    "original": PINNED_STOCK_SHA,
    "1.0.0": "2e0157dd930767521e3f9ed1a7f61a7b59a0576d",
    "1.1.2": "d8778557d325ba4ad5c7da02ec9717c7e7b72e66",
}


def _sse(delta: dict, finish: str | None) -> bytes:
    body = {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
    return ("data: " + json.dumps(body, separators=(",", ":")) + "\n\n").encode()


class ProviderHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_POST(self) -> None:  # noqa: N802 - stdlib callback
        try:
            length = int(self.headers.get("Content-Length", "0"))
            request = json.loads(self.rfile.read(length))
            messages = request.get("messages", [])
            last = messages[-1] if messages else {}
            if last.get("role") == "tool":
                chunks = [_sse({"content": "Clock read successfully."}, "stop")]
            elif "clock" in str(last.get("content", "")).casefold():
                chunks = [
                    _sse({"content": "The clock needs approval."}, None),
                    _sse(
                        {
                            "tool_calls": [
                                {
                                    "index": 0,
                                    "id": "stock_clock_call",
                                    "function": {
                                        "name": "get_current_time",
                                        "arguments": "{}",
                                    },
                                }
                            ]
                        },
                        "tool_calls",
                    ),
                ]
            elif "review this plan" in str(messages).casefold():
                chunks = [_sse({"content": "Plan reviewed."}, "stop")]
            else:
                chunks = [_sse({"content": "Unexpected fixture prompt."}, "stop")]
            payload = b"".join(chunks) + b"data: [DONE]\n\n"
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(payload)
            self.wfile.flush()
        except Exception as exc:  # surface mock errors in the test log
            self.send_error(500, str(exc))

    def log_message(self, fmt: str, *args: object) -> None:
        return


def _import_pinned_gateway_client(checkout: Path, scratch: Path, revision: str):
    source = stock_source(checkout, scratch, revision)
    sys.path.insert(0, str(source))
    from hermes_cli import gateway_client
    return gateway_client


async def _next_event(client, event_type: str, timeout_seconds: float = 20):
    deadline = time.monotonic() + timeout_seconds
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(f"timed out waiting for {event_type}")
        item = await asyncio.wait_for(client.events.get(), remaining)
        if isinstance(item, BaseException):
            raise item
        params = item.get("params", {}) if isinstance(item, dict) else {}
        if item.get("method") == "event" and params.get("type") == event_type:
            return params


async def _exercise(gateway_client, profile_home: Path, temp_root: Path, run: str) -> dict:
    from hermes_cli.gateway_runtime import ensure_gateway_runtime

    discovery = await asyncio.to_thread(
        ensure_gateway_runtime,
        profile_home,
        timeout=10,
        idle_exit=True,
    )
    if discovery.state != "ready" or discovery.endpoint is None:
        raise AssertionError(f"stock owner discovery failed: {discovery}")

    create = {
        "request_id": f"stock-create-{run}",
        "source": "gui",
        "title": "Stock Python GatewayClient",
        "cwd": str(temp_root),
        "model": "fixture-model",
    }
    submission = {
        "session_id": None,
        "submission_id": f"stock-turn-{run}",
        "text": "Read the clock",
    }

    async with gateway_client.connect_gateway() as first:
        discovery_reply = await first.rpc("rpc.discover")
        methods = sorted(discovery_reply["methods"])
        required = {"session.create", "prompt.submit", "gateway.ping", "session.resume",
                    "approval.respond", "session.history", "session.events.since"}
        if not required.issubset(methods):
            raise AssertionError(f"missing methods: {required.difference(methods)}")
        created = await first.rpc("session.create", **create)
        session_id = created["session_id"]
        submission["session_id"] = session_id
        receipt = await first.rpc("prompt.submit", **submission)
        if receipt["status"] != "started":
            raise AssertionError(f"stock prompt admission was {receipt}")
        approval = await _next_event(first, "approval.request")
        prompt_id = approval["payload"]["prompt_id"]
        generation = approval["execution_generation"]
        if set(approval["payload"]["choices"]) != {"once", "deny"}:
            raise AssertionError(f"unexpected approval choices: {approval['payload']}")
        if not (await first.rpc("gateway.ping"))["ok"]:
            raise AssertionError("gateway.ping failed while the tool awaited approval")

    # A second stock client resumes the disconnected session and resolves the same approval.
    async with gateway_client.connect_gateway() as second:
        snapshot = await second.rpc("session.resume", session_id=session_id)
        if snapshot.get("running") is not True:
            raise AssertionError(f"resumed session is not running: {snapshot}")
        if not any(prompt.get("prompt_id") == prompt_id for prompt in snapshot.get("prompts", [])):
            raise AssertionError(f"resumed approval is missing: {snapshot.get('prompts')}")
        repeated = await second.rpc("prompt.submit", **submission)
        if repeated["admission_id"] != receipt["admission_id"]:
            raise AssertionError("retry admitted a duplicate turn")
        resolved = await second.rpc(
            "approval.respond",
            session_id=session_id,
            prompt_id=prompt_id,
            execution_generation=generation,
            choice="once",
        )
        if resolved.get("status") != "resolved":
            raise AssertionError(f"approval was not resolved: {resolved}")
        complete = await _next_event(second, "message.complete")
        if complete["payload"].get("status") != "complete":
            raise AssertionError(f"turn did not complete: {complete['payload']}")
        if complete["payload"].get("text") != "Clock read successfully.":
            raise AssertionError(f"unexpected deterministic reply: {complete['payload']}")
        history = await second.rpc("session.history", session_id=session_id)
        if history.get("count") != 4:
            raise AssertionError(f"expected 4 history messages: {history}")
        if history["messages"][2].get("name") != "get_current_time":
            raise AssertionError(f"tool result missing from history: {history['messages']}")
        return {
            "methods": methods,
            "version": discovery_reply["version"],
            "protocols": discovery_reply["protocols"],
            "epoch": snapshot["replay_epoch"],
            "sequence": snapshot["last_sequence"],
            "session_id": session_id,
            "admission_id": receipt["admission_id"],
            "approval_prompt_id": prompt_id,
            "history_count": history["count"],
            "assistant_reply": complete["payload"]["text"],
        }


async def _after_restart(gateway_client, result: dict) -> dict:
    async with gateway_client.connect_gateway() as client:
        sid = result["session_id"]
        fresh = await client.rpc("session.resume", session_id=sid)
        epoch = result.pop("epoch")
        if fresh["replay_epoch"] == epoch:
            raise AssertionError("owner restart retained the old replay epoch")
        gap = await client.rpc("session.events.since", session_id=sid,
                               replay_epoch=epoch, last_seen=result.pop("sequence"))
        if not gap.get("snapshot_required") or gap["events"]:
            raise AssertionError("an expired cursor must require a fresh snapshot")
        retried = await client.rpc("prompt.submit", session_id=sid,
                                   submission_id="stock-turn-once", text="Read the clock")
        if retried["admission_id"] != result["admission_id"]:
            raise AssertionError("restart admitted a second turn")
        history = await client.rpc("session.history", session_id=sid)
        tools = [row.get("name") for row in history["messages"] if row.get("role") == "tool"]
        if history["count"] != 4 or tools != ["get_current_time"]:
            raise AssertionError(f"unexpected tool history after restart: {tools}")
        return {"snapshot_required": True, "retry_same_admission": True,
                "tool_results": len(tools), **await _groups(client, gateway_client, result["methods"])}


async def _groups(client, gateway_client, methods: list[str]) -> dict:
    capabilities = await client.rpc("groups.capabilities")
    if capabilities["driver"] or capabilities["room_link"]["enabled"]:
        raise AssertionError("review hosted-room support before updating the fixture")
    unsupported = {}
    for method in ("groups.send", "groups.retry", "groups.replicate"):
        if method in methods or method in capabilities["methods"]:
            raise AssertionError(f"advertised hosted method: {method}")
        try:
            await client.rpc(method)
        except gateway_client.GatewayRPCError as exc:
            if not exc.unknown_method:
                raise
            unsupported[method] = exc.code
        else:
            raise AssertionError(f"accepted hosted method: {method}")

    members = []
    for name in ("Ada", "Grace"):
        row = await client.rpc("bots.create", display_name=name)
        members.append(row["bot"]["id"])
    group = await client.rpc("groups.create", name="Review", members=members)
    chat = await client.rpc("groups.open", group_id=group["group"]["id"])
    sid = chat["session_id"]
    await client.rpc("session.resume", session_id=sid)
    request = {"session_id": sid, "submission_id": "stock-round", "text": "Review this plan"}
    receipt = await client.rpc("prompt.submit", **request)
    for _ in members:
        event = await _next_event(client, "message.complete")
        if event["payload"].get("text") != "Plan reviewed.":
            raise AssertionError("missing group reply")
    settled = (await _next_event(client, "group.round.settled"))["payload"]
    if settled["group_round_id"] != receipt["admission_id"] or settled["status"] != "complete":
        raise AssertionError("the local group round did not settle")
    if (await client.rpc("prompt.submit", **request))["admission_id"] != receipt["admission_id"]:
        raise AssertionError("group retry admitted another round")
    return {"hosted_errors": unsupported, "group_replies": len(members)}


def _stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def _start_gateway(gateway_exe: Path, data_dir: Path, provider_url: str):
    env_names = ("PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "LOCALAPPDATA", "APPDATA", "USERPROFILE")
    env = {name: os.environ[name] for name in env_names if name in os.environ}
    env.update(
        HOME=str(data_dir),
        MERCURY_BASE_URL=provider_url,
        MERCURY_MODEL="fixture-model",
        MERCURY_API_KEY="local-fixture-key",
        HERMES_HOME=str(data_dir),
        MERCURY_DATA_DIR=str(data_dir),
    )
    process = subprocess.Popen(
        [
            str(gateway_exe),
            "gateway",
            "run",
            "--ephemeral-token",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--data-dir",
            str(data_dir),
        ],
        cwd=gateway_exe.parent.parent.parent,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        bufsize=1,
    )
    output: queue.Queue[str] = queue.Queue()

    def collect_stdout():
        assert process.stdout is not None
        line = process.stdout.readline()
        output.put(line)
        for _ in process.stdout:
            pass

    threading.Thread(target=collect_stdout, daemon=True).start()
    try:
        line = output.get(timeout=60)
        info = json.loads(line)
        return process, info
    except Exception:
        stderr = ""
        _stop(process)
        if process.stderr is not None:
            stderr = process.stderr.read()
        raise RuntimeError(f"gateway failed to start (exit {process.returncode}) {stderr}") from None


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--source-checkout", type=Path, required=True)
    parser.add_argument("--client", choices=CLIENTS, default="original")
    parser.add_argument("--gateway-exe", type=Path, required=True)
    parser.add_argument("--long-profile", action="store_true",
                        help="require the Unix fallback control socket layout")
    args = parser.parse_args()
    if args.long_profile and os.name != "posix":
        parser.error("--long-profile requires Unix")
    gateway_exe = args.gateway_exe.resolve()
    if not gateway_exe.is_file():
        raise SystemExit(f"Rust gateway executable not found: {gateway_exe}")
    if not (args.source_checkout / ".git").exists():
        raise SystemExit(f"stock source checkout is not a Git worktree: {args.source_checkout}")

    provider = ThreadingHTTPServer(("127.0.0.1", 0), ProviderHandler)
    provider_thread = threading.Thread(target=provider.serve_forever, daemon=True)
    provider_thread.start()
    with tempfile.TemporaryDirectory(prefix="stock-gateway-") as temp:
        temp_root = Path(temp).resolve()
        profile_home = temp_root / ("long-profile-" * 10 if args.long_profile else "mercury-home")
        profile_home.mkdir(mode=0o700)
        os.environ.pop("HERMES_TUI_GATEWAY_URL", None)
        os.environ["HERMES_HOME"] = os.environ["MERCURY_DATA_DIR"] = str(profile_home)
        gateway_client = _import_pinned_gateway_client(args.source_checkout.resolve(), temp_root, CLIENTS[args.client])
        (profile_home / "agent-settings.json").write_text('{"approval_mode":"manual"}\n', encoding="utf-8")
        process = None
        try:
            provider_url = f"http://127.0.0.1:{provider.server_port}/v1"
            process, _info = _start_gateway(gateway_exe, profile_home, provider_url)
            pointer = (profile_home / "gateway.sock.path").is_file()
            if args.long_profile and not pointer:
                raise AssertionError("long profile did not exercise the fallback socket")
            result = asyncio.run(_exercise(gateway_client, profile_home, temp_root, "once"))
            if args.client != "original":
                _stop(process)
                process, _info = _start_gateway(gateway_exe, profile_home, provider_url)
                result.update(asyncio.run(_after_restart(gateway_client, result)))
                fresh = asyncio.run(_exercise(gateway_client, profile_home, temp_root, "again"))
                if fresh["session_id"] == result["session_id"] or fresh["methods"] != result["methods"]:
                    raise AssertionError("unexpected session reuse or discovery change after restart")
                result["second_history_count"] = fresh["history_count"]
            print(json.dumps({
                "result": "pass", "transport": "local control + /api/ws",
                "stock_discovery": "ready", "stock_commit": CLIENTS[args.client],
                "stock_protocol": gateway_client.GATEWAY_WS_PROTOCOL,
                "fallback_socket": pointer, "method_count": len(result["methods"]), **result,
            }, indent=2))
            return 0
        finally:
            _stop(process)
            provider.shutdown()
            provider.server_close()
            provider_thread.join(timeout=2)


if __name__ == "__main__":
    raise SystemExit(main())
