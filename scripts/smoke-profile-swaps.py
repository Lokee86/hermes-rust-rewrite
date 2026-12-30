#!/usr/bin/env python3
"""Check isolated profile continuity across three existing package executables."""
import argparse
import hashlib
import http.server
import json
import os
from pathlib import Path
import platform
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request


class Fixture(http.server.BaseHTTPRequestHandler):
    calls = 0

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        type(self).calls += 1
        chunks = [
            {"id": "fixture", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Fixture reply"}, "finish_reason": None}]},
            {"id": "fixture", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}},
        ]
        body = ("".join("data: " + json.dumps(row) + "\n\n" for row in chunks) + "data: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *arguments):
        pass


def tree_digest(root):
    return {str(path.relative_to(root)): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in root.rglob("*") if path.is_file()}


def exercise(executables, report):
    children = []
    fixture = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
    thread = threading.Thread(target=fixture.serve_forever, daemon=True)
    thread.start()
    with tempfile.TemporaryDirectory(prefix="mercury-swap-", dir="/tmp") as directory:
        root = Path(directory)
        home, profile, temporary = (root / name for name in ("home", "profile", "temp"))
        for folder in (home, profile, temporary):
            folder.mkdir(mode=0o700)
        environment = {"HOME": str(home), "PATH": "/usr/bin:/bin", "TMPDIR": str(temporary),
                       "XDG_CONFIG_HOME": str(home / "config"), "XDG_DATA_HOME": str(home / "data"),
                       "XDG_CACHE_HOME": str(home / "cache"), "LANG": "C", "LC_ALL": "C",
                       "MERCURY_DATA_DIR": str(profile), "MERCURY_MODEL": "fixture",
                       "MERCURY_API_KEY": "local-fixture-only",
                       "MERCURY_BASE_URL": "http://127.0.0.1:%d/v1" % fixture.server_port}
        port = None
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

        def command(executable, *arguments):
            result = subprocess.run([str(executable), *arguments], env=environment, cwd=root,
                                    stdin=subprocess.DEVNULL, text=True, capture_output=True, timeout=40)
            if result.returncode:
                raise RuntimeError("package command failed: " + result.stderr[-400:])
            return result.stdout

        def request(method, path, body=None):
            token = (profile / "gateway.token").read_text().strip()
            call = urllib.request.Request("http://127.0.0.1:%d%s" % (port, path), method=method,
                                          data=json.dumps(body).encode() if body is not None else None,
                                          headers={"Authorization": "Bearer " + token, "Content-Type": "application/json"})
            with opener.open(call, timeout=10) as response:
                return json.load(response)

        def start(executable):
            nonlocal port
            with socket.socket() as listener:
                listener.bind(("127.0.0.1", 0))
                port = listener.getsockname()[1]
            with (root / ("owner-%d.log" % len(children))).open("wb") as log:
                process = subprocess.Popen([str(executable), "gateway", "--data-dir", str(profile),
                                            "--host", "127.0.0.1", "--port", str(port)], env=environment,
                                           cwd=root, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                           start_new_session=True)
            children.append(process)
            deadline = time.monotonic() + 25
            while time.monotonic() < deadline:
                if process.poll() is not None:
                    raise RuntimeError("package owner exited before readiness")
                try:
                    request("GET", "/api/profiles")
                    return process
                except (OSError, ValueError):
                    time.sleep(0.1)
            raise RuntimeError("package owner readiness timed out")

        def stop(process):
            process.terminate()
            assert process.wait(timeout=40) == 0

        def turn(text, session=None):
            body = {"input": text}
            if session:
                body["session_id"] = session
            started = request("POST", "/v1/runs", body)
            deadline = time.monotonic() + 25
            while time.monotonic() < deadline:
                result = request("GET", "/v1/runs/" + urllib.parse.quote(started["run_id"], safe=""))
                if result.get("status") == "completed":
                    assert result["output"] == "Fixture reply"
                    return started["session_id"]
                if result.get("status") in ("failed", "cancelled"):
                    raise RuntimeError("fixture turn failed")
                time.sleep(0.1)
            raise RuntimeError("fixture turn timed out")

        def history(session):
            return json.dumps(request("GET", "/api/sessions/" + session + "/messages"))

        def imported(executable):
            result = json.loads(command(executable, "gateway", "import-sessions", "--all", str(source),
                                        "--data-dir", str(profile), "--json"))
            assert result["failed"] == 0
            return result

        try:
            for index, executable in enumerate(executables):
                report["packages"][index]["version"] = command(executable, "--version").strip()
            report["stage"] = "populate stable profile"
            first = start(executables[0])
            session = turn("Stable fixture prompt")
            assert "Stable fixture prompt" in history(session)
            stop(first)
            backup = root / "backup"
            shutil.copytree(profile, backup)
            backup_digest = tree_digest(backup)
            report["checks"].append("stable chat completed through localhost fixture; stopped-profile backup")
            report["stage"] = "first package swap"
            second = start(executables[1])
            assert "Stable fixture prompt" in history(session)
            assert turn("First candidate prompt", session) == session
            stop(second)
            report["checks"].append("first candidate reopens stable chat and appends one turn")
            source = root / "state.db"
            with sqlite3.connect(source) as database:
                database.executescript("CREATE TABLE sessions(id TEXT PRIMARY KEY,source TEXT,started_at REAL,title TEXT); CREATE TABLE messages(id INTEGER PRIMARY KEY,session_id TEXT,role TEXT,content TEXT); INSERT INTO sessions VALUES('imported','cli',1,'Incremental fixture'); INSERT INTO messages VALUES(1,'imported','user','Imported first prompt'),(2,'imported','assistant','Imported first reply');")
            before = source.read_bytes()
            assert imported(executables[1])["imported"] == 1
            assert source.read_bytes() == before
            with sqlite3.connect(source) as database:
                database.executescript("INSERT INTO messages VALUES(3,'imported','user','Imported second prompt'),(4,'imported','assistant','Imported second reply');")
            before = source.read_bytes()
            report["stage"] = "incremental history and second package swap"
            imported(executables[2])
            assert source.read_bytes() == before
            third = start(executables[2])
            assert "First candidate prompt" in history(session), "first candidate history missing"
            assert turn("Second candidate prompt", session) == session, "session identity changed"
            rows = request("GET", "/api/sessions")
            rows = rows.get("sessions", rows) if isinstance(rows, dict) else rows
            matches = [row for row in rows if row.get("title") == "Incremental fixture"]
            assert len(matches) == 1, "imported title matches: %d; titles: %s" % (len(matches), [row.get("title") for row in rows])
            imported_history = history(matches[0].get("session_id", matches[0].get("id")))
            projection = json.loads(imported_history)
            messages = projection["messages"] if isinstance(projection, dict) else projection
            prompts = [row.get("content") for row in messages if row.get("role") == "user"]
            assert prompts.count("Imported first prompt") == 1, "first imported user row is missing or duplicated"
            assert prompts.count("Imported second prompt") == 1, "second imported user row is missing or duplicated"
            stop(third)
            report["checks"].append("second candidate preserves chat and incrementally imports one history copy")
            candidate_digest = tree_digest(profile)
            retained = root / "after-upgrade"
            profile.rename(retained)
            shutil.copytree(backup, profile)
            assert tree_digest(profile) == backup_digest
            report["stage"] = "restore stable backup"
            restored = start(executables[0])
            original = history(session)
            assert "Stable fixture prompt" in original
            assert "First candidate prompt" not in original and "Second candidate prompt" not in original
            stop(restored)
            assert tree_digest(retained) == candidate_digest
            assert tree_digest(backup) == backup_digest
            report["checks"].append("byte-exact stopped-profile restore reopens under stable; later candidate copy retained separately")
            report["fixture_calls"] = Fixture.calls
            assert Fixture.calls == 3
            report["ok"] = True
            report.pop("stage", None)
        except Exception as error:
            text = str(error).replace(str(root), "<temporary>")
            for executable in executables:
                text = text.replace(str(executable), "<executable>")
            report["error"] = type(error).__name__ + ": " + text
        finally:
            for process in children:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=5)
    fixture.shutdown()
    fixture.server_close()
    thread.join(timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executables", nargs=3, type=Path, help="stable, first candidate, second candidate")
    parser.add_argument("--report", required=True, type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("Run without -O so the profile checks are active")
    executables = [path.resolve(strict=True) for path in args.executables]
    report = {"ok": False, "os": platform.system(), "os_version": platform.mac_ver()[0],
              "cpu": platform.machine(), "checks": [], "scope": "sequential executable selection and isolated profile restore; no updater installation",
              "packages": [{"sha256": hashlib.sha256(path.read_bytes()).hexdigest()} for path in executables]}
    if len({item["sha256"] for item in report["packages"]}) != 3:
        parser.error("Provide three distinct packaged binaries")
    exercise(executables, report)
    descriptor = os.open(args.report, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "w") as output:
        json.dump(report, output, indent=2)
        output.write("\n")
    print(json.dumps(report, sort_keys=True))
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
