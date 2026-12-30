"""Measure turn latency through one persistent interactive CLI connection.

A reproducible local fixture with no account: a loopback OpenAI-compatible
fixture answers OK immediately, the built Mercury gateway serves a throwaway
profile, and one `mercury-gateway gateway chat --interactive` process submits
every turn over stdin. The gateway runs with `MERCURY_STAGE_TIMINGS=1`, so on
a clean drain it prints one aggregate stage summary line to stderr.

Measure a short conversation, then a long one:

  python benchmarks/chat_latency.py --gateway target/debug/mercury-gateway.exe \
      --label windows-short --turns 100 --out benchmarks/results/chat-latency-windows-short.jsonl
  python benchmarks/chat_latency.py --gateway target/debug/mercury-gateway.exe \
      --label windows-long --turns 100 --history-turns 40 --history-chars 2000 \
      --out benchmarks/results/chat-latency-windows-long.jsonl

Summarize one or more runs and compare them:

  python benchmarks/chat_latency.py --summarize benchmarks/results/chat-latency-windows-*.jsonl

Every turn records milliseconds only: input submission to acceptance,
acceptance to provider arrival, submission to provider arrival, provider
arrival to first text (provider time), submission to first text, and
submission to completion. Every sample is retained; turns slower than one
second are listed as outliers in the summary. `--cancellations N` adds N
check cycles: a prompt whose fixture response streams a partial delta and
stays open, then `:cancel <admission>`, time to terminal interruption, and a
follow-up turn that must complete. No prompt text, credential or absolute
gateway path is written to the output.
"""
from __future__ import annotations

import argparse
import json
import math
import os
from pathlib import Path
import re
import statistics
import select
import socket
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DEADLINE_SECONDS = 30.0
OUTLIER_MS = 1000.0
TAG = re.compile(r"\b(measure|warm|cancel)-([0-9a-f]+)-(\d+)\b")
METRICS = (
    "submit_to_accept_ms",
    "accept_to_provider_ms",
    "submit_to_provider_ms",
    "provider_to_first_text_ms",
    "submit_to_first_text_ms",
    "submit_to_complete_ms",
)


class Fixture:
    """Loopback provider state: arrival clock and per-tag records."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.requests: dict[str, dict] = {}
        self.unknown = 0

    def arrival(self, tag: str) -> dict:
        entry = {"tag": tag, "arrival": time.perf_counter()}
        with self.lock:
            if tag:
                self.requests.setdefault(tag, entry)
            else:
                self.unknown += 1
        return entry

    def entry(self, tag: str) -> dict | None:
        with self.lock:
            return self.requests.get(tag)


class FixtureHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt: str, *args: object) -> None:
        return

    @staticmethod
    def _event(delta: dict, finish: str | None = None) -> bytes:
        body = {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
        return ("data: " + json.dumps(body, separators=(",", ":")) + "\n\n").encode()

    def do_POST(self) -> None:  # noqa: N802 - stdlib callback
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length else b""
        prompt = ""
        try:
            messages = json.loads(raw or b"{}").get("messages", [])
            if messages:
                prompt = str(messages[-1].get("content", ""))
        except (ValueError, AttributeError, TypeError):
            prompt = ""
        match = TAG.search(prompt)
        tag = f"{match.group(1)}-{match.group(2)}-{match.group(3)}" if match else ""
        fixture = self.server.fixture
        fixture.arrival(tag)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        try:
            if tag.startswith("cancel-"):
                self.wfile.write(self._event({"content": "partial"}))
                self.wfile.flush()
                self._hold()
                return
            body = self._event({"content": "OK"}) + self._event({}, "stop") + b"data: [DONE]\n\n"
            self.wfile.write(body)
            self.wfile.flush()
        except OSError:
            return

    def _hold(self) -> None:
        """Keep a partial response open until the client drops it or the deadline passes."""
        deadline = time.monotonic() + DEADLINE_SECONDS
        while time.monotonic() < deadline:
            readable, _, _ = select.select([self.connection], [], [], 0.05)
            if not readable:
                continue
            try:
                peeked = self.connection.recv(1, socket.MSG_PEEK)
            except OSError:
                return
            if not peeked:
                return
        try:
            self.wfile.write(self._event({}, "stop") + b"data: [DONE]\n\n")
            self.wfile.flush()
        except OSError:
            return


class FixtureServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, fixture: Fixture) -> None:
        super().__init__(("127.0.0.1", 0), FixtureHandler)
        self.fixture = fixture
import queue
import shutil


class Gateway:
    """The profile gateway process under test."""

    def __init__(self, exe: Path, home: Path, base_url: str, stage_timings: bool) -> None:
        self.exe = exe
        self.home = home
        env = {
            name: os.environ[name]
            for name in ("PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "USERPROFILE", "APPDATA", "LOCALAPPDATA")
            if name in os.environ
        }
        env.update(
            NO_PROXY="127.0.0.1",
            no_proxy="127.0.0.1",
            MERCURY_BASE_URL=base_url,
            MERCURY_MODEL="fixture-model",
        )
        if stage_timings:
            env["MERCURY_STAGE_TIMINGS"] = "1"
        self.env = env
        self.process = subprocess.Popen(
            [str(exe), "gateway", "run", "--ephemeral-token", "--port", "0", "--data-dir", str(home)],
            cwd=str(home), env=env, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, encoding="utf-8", errors="replace",
        )
        self.stderr_lines: list[str] = []
        self.stderr_thread = threading.Thread(target=self._collect_stderr, daemon=True)
        self.stderr_thread.start()
        self.ready = self._read_ready()

    def _collect_stderr(self) -> None:
        assert self.process.stderr is not None
        for line in self.process.stderr:
            self.stderr_lines.append(line.rstrip("\n"))

    def _read_ready(self) -> dict:
        assert self.process.stdout is not None
        line = self.process.stdout.readline()
        if not line:
            self.drain()
            raise RuntimeError("gateway exited before readiness: " + " | ".join(self.stderr_lines[-5:]))
        return json.loads(line)

    def drain(self) -> None:
        if self.process.poll() is None:
            subprocess.run(
                [str(self.exe), "gateway", "drain", "--data-dir", str(self.home)],
                cwd=str(self.home), env=self.env, stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=40,
                check=False,
            )
            try:
                self.process.wait(timeout=40)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=10)
        self.stderr_thread.join(timeout=5)

    def stage_summary(self) -> dict | None:
        prefix = "MERCURY_STAGE_TIMINGS "
        for line in reversed(self.stderr_lines):
            if line.startswith(prefix):
                return json.loads(line[len(prefix):])
        return None


class Chat:
    """One interactive CLI process reading lines from stdin and writing JSON lines."""

    def __init__(self, exe: Path, home: Path, env: dict) -> None:
        self.process = subprocess.Popen(
            [str(exe), "gateway", "chat", "--data-dir", str(home), "--interactive"],
            cwd=str(home), env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, encoding="utf-8", errors="replace", bufsize=1,
        )
        self.lines: queue.Queue = queue.Queue()
        self.stderr: list[str] = []
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()

    def _read_stdout(self) -> None:
        assert self.process.stdout is not None
        for line in self.process.stdout:
            text = line.strip()
            if not text:
                continue
            try:
                record = json.loads(text)
            except ValueError:
                record = {"type": "_unparsed"}
            self.lines.put((time.perf_counter(), record))
        self.lines.put(None)

    def _read_stderr(self) -> None:
        assert self.process.stderr is not None
        for line in self.process.stderr:
            self.stderr.append(line.rstrip("\n"))

    def send(self, line: str) -> float:
        assert self.process.stdin is not None
        stamp = time.perf_counter()
        self.process.stdin.write(line + "\n")
        self.process.stdin.flush()
        return stamp

    def next_record(self, match, deadline: float) -> tuple[float, dict]:
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("interactive chat did not produce the expected record")
            item = self.lines.get(timeout=remaining)
            if item is None:
                raise RuntimeError("interactive chat exited: " + " | ".join(self.stderr[-3:]))
            stamp, record = item
            if match(record):
                return stamp, record

    def close(self) -> None:
        if self.process.poll() is None:
            try:
                self.send(":quit")
                self.process.wait(timeout=15)
            except (OSError, subprocess.TimeoutExpired):
                self.process.kill()
                self.process.wait(timeout=10)


def _ms(start: float, end: float) -> float:
    return round((end - start) * 1000.0, 3)


def measure_turn(chat: Chat, fixture: Fixture, nonce: str, index: int, warm: bool, chars: int) -> dict:
    kind = "warm" if warm else "measure"
    prompt = f"{kind}-{nonce}-{index:04d}"
    if chars:
        prompt += " " + "x" * chars
    tag = prompt.split(" ", 1)[0]
    deadline = time.monotonic() + DEADLINE_SECONDS
    submitted = chat.send(prompt)
    accepted, receipt = chat.next_record(lambda r: r.get("type") == "prompt.accepted", deadline)
    admission = receipt.get("admission_id")
    first_text = None
    complete_at = None
    complete = None
    while complete is None:
        stamp, record = chat.next_record(
            lambda r: r.get("type") in ("message.delta", "message.complete") and r.get("admission_id") == admission,
            deadline,
        )
        if record["type"] == "message.delta":
            if first_text is None and record.get("payload", {}).get("text"):
                first_text = stamp
        else:
            complete_at, complete = stamp, record
    payload = complete.get("payload", {})
    if payload.get("status") != "complete" or payload.get("text") != "OK":
        raise RuntimeError(f"turn {index} finished as {payload.get('status')}: {payload.get('text')!r}")
    if first_text is None:
        raise RuntimeError(f"turn {index} produced no streamed text")
    entry = fixture.entry(tag)
    if entry is None:
        raise RuntimeError(f"turn {index} never reached the provider fixture")
    arrival = entry["arrival"]
    return {
        "kind": "turn",
        "warm": warm,
        "index": index,
        "submit_to_accept_ms": _ms(submitted, accepted),
        "accept_to_provider_ms": _ms(accepted, arrival),
        "submit_to_provider_ms": _ms(submitted, arrival),
        "provider_to_first_text_ms": _ms(arrival, first_text),
        "submit_to_first_text_ms": _ms(submitted, first_text),
        "submit_to_complete_ms": _ms(submitted, complete_at),
    }


def cancel_cycle(chat: Chat, fixture: Fixture, nonce: str, index: int) -> dict:
    prompt = f"cancel-{nonce}-{index:04d}"
    deadline = time.monotonic() + DEADLINE_SECONDS
    chat.send(prompt)
    _, receipt = chat.next_record(lambda r: r.get("type") == "prompt.accepted", deadline)
    admission = receipt.get("admission_id")
    # The fixture streams a partial delta and keeps the response open.
    chat.next_record(lambda r: r.get("type") == "message.delta" and r.get("admission_id") == admission, deadline)
    cancel_sent = chat.send(f":cancel {admission}")
    interrupted_at, complete = chat.next_record(
        lambda r: r.get("type") == "message.complete" and r.get("admission_id") == admission,
        deadline,
    )
    status = complete.get("payload", {}).get("status")
    follow = measure_turn(chat, fixture, nonce, 9000 + index, warm=False, chars=0)
    return {
        "kind": "cancel",
        "index": index,
        "cancel_to_interrupt_ms": _ms(cancel_sent, interrupted_at),
        "terminal_status": status,
        "terminal": status in ("interrupted", "cancelled"),
        "follow_up_complete": follow["submit_to_complete_ms"] > 0,
        "follow_up_ms": follow["submit_to_complete_ms"],
    }


def percentile(values: list[float], fraction: float) -> float:
    rank = max(1, math.ceil(fraction * len(values)))
    return values[rank - 1]


def summarize_rows(rows: list[dict]) -> dict:
    turns = [row for row in rows if row.get("kind") == "turn"]
    metrics = {}
    for name in METRICS:
        values = sorted(row[name] for row in turns if name in row)
        if not values:
            continue
        metrics[name] = {
            "count": len(values),
            "median_ms": round(statistics.median(values), 3),
            "p95_ms": round(percentile(values, 0.95), 3),
            "max_ms": round(values[-1], 3),
        }
    outliers = [
        {"turn": row["index"], "submit_to_complete_ms": row["submit_to_complete_ms"]}
        for row in turns
        if row["submit_to_complete_ms"] > OUTLIER_MS
    ]
    cancels = [row for row in rows if row.get("kind") == "cancel"]
    cancel_values = sorted(row["cancel_to_interrupt_ms"] for row in cancels)
    cancel_summary = None
    if cancel_values:
        cancel_summary = {
            "count": len(cancel_values),
            "terminal": sum(1 for row in cancels if row["terminal"]),
            "follow_up_complete": sum(1 for row in cancels if row["follow_up_complete"]),
            "median_ms": round(statistics.median(cancel_values), 3),
            "p95_ms": round(percentile(cancel_values, 0.95), 3),
            "max_ms": round(cancel_values[-1], 3),
        }
    stages = None
    for row in rows:
        if row.get("kind") == "stage_timings":
            stages = row.get("stages", [])
    return {"turns": len(turns), "metrics": metrics, "outliers": outliers, "cancels": cancel_summary, "stages": stages}


def print_summary(label: str, summary: dict) -> None:
    print(f"{label}: turns={summary['turns']}")
    for name, values in summary["metrics"].items():
        print(
            f"  {name}: n={values['count']} median={values['median_ms']:.2f}"
            f" p95={values['p95_ms']:.2f} max={values['max_ms']:.2f}"
        )
    if summary["outliers"]:
        listed = ", ".join(f"turn {o['turn']}={o['submit_to_complete_ms']:.1f}ms" for o in summary["outliers"])
        print(f"  outliers (> {OUTLIER_MS:.0f} ms): {listed}")
    cancels = summary["cancels"]
    if cancels:
        print(
            f"  cancel: n={cancels['count']} terminal={cancels['terminal']} follow_up={cancels['follow_up_complete']}"
            f" median={cancels['median_ms']:.2f} p95={cancels['p95_ms']:.2f} max={cancels['max_ms']:.2f}"
        )
    stages = summary["stages"]
    if stages is not None:
        parts = [f"{s['stage']}(n={s['count']},total={s['total_us']}us,max={s['max_us']}us)" for s in stages]
        print("  stages: " + " ".join(parts))


def measure(args: argparse.Namespace) -> int:
    exe = args.gateway.resolve()
    if not exe.is_file():
        raise SystemExit(f"gateway executable not found: {exe}")
    fixture = Fixture()
    server = FixtureServer(fixture)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    base_url = f"http://127.0.0.1:{server.server_port}/v1"
    home = Path(tempfile.mkdtemp(prefix="mercury-chat-latency-"))
    (home / "agent-settings.json").write_text('{"approval_mode":"manual"}\n', encoding="utf-8")
    nonce = os.urandom(4).hex()
    rows: list[dict] = []
    gateway = None
    chat = None
    try:
        gateway = Gateway(exe, home, base_url, stage_timings=not args.no_stage_timings)
        chat = Chat(exe, home, gateway.env)
        for i in range(args.history_turns):
            measure_turn(chat, fixture, nonce, i, warm=True, chars=args.history_chars)
        for i in range(args.turns):
            rows.append(measure_turn(chat, fixture, nonce, i, warm=False, chars=0))
        for i in range(args.cancellations):
            rows.append(cancel_cycle(chat, fixture, nonce, i))
        chat.close()
        chat = None
        gateway.drain()
        summary = gateway.stage_summary()
        if summary is not None:
            rows.append({"kind": "stage_timings", **summary})
        if fixture.unknown:
            rows.append({"kind": "unknown_provider_requests", "count": fixture.unknown})
        rows.insert(
            0,
            {
                "kind": "run",
                "label": args.label,
                "turns": args.turns,
                "history_turns": args.history_turns,
                "history_chars": args.history_chars,
                "cancellations": args.cancellations,
                "stage_timings": summary is not None,
            },
        )
        gateway = None
    finally:
        if chat is not None:
            chat.close()
        if gateway is not None:
            gateway.drain()
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)
        if not args.keep_profile:
            shutil.rmtree(home, ignore_errors=True)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with args.out.open("w", encoding="utf-8", newline="\n") as stream:
        for row in rows:
            stream.write(json.dumps(row, separators=(",", ":")) + "\n")
    print_summary(args.label, summarize_rows(rows))
    print(f"wrote {args.out}")
    return 0


def compare(files: list[Path]) -> int:
    summaries = []
    for path in files:
        rows = [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]
        run = next((row for row in rows if row.get("kind") == "run"), {})
        summary = summarize_rows(rows)
        summaries.append((path.stem, summary))
        print_summary(path.stem, summary)
    if len(summaries) == 2:
        (left_name, left), (right_name, right) = summaries
        print(f"compare {left_name} -> {right_name}:")
        for name in METRICS:
            if name not in left["metrics"] or name not in right["metrics"]:
                continue
            a, b = left["metrics"][name], right["metrics"][name]
            print(
                f"  {name}: median {a['median_ms']:.2f}->{b['median_ms']:.2f}"
                f" p95 {a['p95_ms']:.2f}->{b['p95_ms']:.2f}"
                f" max {a['max_ms']:.2f}->{b['max_ms']:.2f}"
            )
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--gateway", type=Path, help="built mercury-gateway executable")
    parser.add_argument("--label", default="run")
    parser.add_argument("--turns", type=int, default=100)
    parser.add_argument("--history-turns", type=int, default=0)
    parser.add_argument("--history-chars", type=int, default=0)
    parser.add_argument("--cancellations", type=int, default=0)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--keep-profile", action="store_true")
    parser.add_argument("--no-stage-timings", action="store_true")
    parser.add_argument("--summarize", nargs="+", type=Path, metavar="JSONL")
    args = parser.parse_args(argv)
    if args.summarize:
        return compare(args.summarize)
    if args.gateway is None or args.out is None:
        parser.error("--gateway and --out are required to measure")
    return measure(args)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
