"""Verify an extracted package with a temporary profile and a loopback provider."""
import argparse
import contextlib
import http.client
import json
import os
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import queue
import subprocess
import tempfile
import threading
from urllib.parse import urlsplit


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if not body.get("messages"):
            self.send_error(400)
            return
        self.server.calls += 1
        event = {"choices": [{"index": 0, "delta": {"content": "adapter verified"}, "finish_reason": "stop"}]}
        payload = ("data: " + json.dumps(event) + "\n\ndata: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *args):
        pass


def check_version(command, env, root, expected):
    result = subprocess.run([*command, "--openai-server", "--version"], cwd=root, env=env,
                            capture_output=True, text=True, timeout=30)
    if result.returncode or not result.stdout.startswith("mercury-gateway "):
        raise SystemExit("This executable could not select --openai-server. "
                         "Check the gateway invocation and use a package that includes inbound OpenAI serving.")
    version = result.stdout.split()[-1]
    if expected and version != expected:
        raise SystemExit(f"Expected gateway {expected}, found {version}. Check the package version and digest.")
    return version


@contextlib.contextmanager
def listener(command, env, profile, enabled):
    options = ["--openai-server"] if enabled else []
    process = subprocess.Popen(
        [*command, *options, "--host", "127.0.0.1", "--port", "0", "--data-dir", str(profile)],
        env=env, cwd=profile.parent, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL, text=True)
    try:
        output = queue.Queue()
        threading.Thread(target=lambda: output.put(process.stdout.readline()), daemon=True).start()
        line = output.get(timeout=40)
        if not line:
            raise RuntimeError("Gateway exited before reporting a listener")
        endpoint = urlsplit(json.loads(line)["http_url"])
        if endpoint.hostname != "127.0.0.1" or not endpoint.port or endpoint.scheme != "http":
            raise RuntimeError("Expected an isolated loopback listener")
        yield endpoint.port, (profile / "gateway.token").read_text().strip()
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=25)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
        process.stdout.close()


def request(owner, path, status=200, body=None, authenticated=True):
    port, token = owner
    headers = {"Authorization": "Bearer " + token} if authenticated else {}
    if body is not None:
        headers.update({"Content-Type": "application/json", "Idempotency-Key": "package-test"})
    with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=30)) as client:
        client.request("POST" if body is not None else "GET", path,
                       json.dumps(body) if body is not None else None, headers)
        response = client.getresponse()
        data = response.read()
        if response.status != status:
            raise RuntimeError(f"{path} returned {response.status}, expected {status}")
        if status == 200 and path != "/health":
            return json.loads(data)


def exercise(command, root, expected):
    profile = root / "profile"
    profile.mkdir(mode=0o700)
    env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT", "WINDIR") if key in os.environ}
    env.update(HOME=str(root), USERPROFILE=str(root), TMPDIR=str(root), TMP=str(root), TEMP=str(root),
               MERCURY_DATA_DIR=str(profile), MERCURY_MODEL="fixture", MERCURY_API_KEY="fixture")
    with ThreadingHTTPServer(("127.0.0.1", 0), Provider) as provider:
        provider.calls = 0
        env["MERCURY_BASE_URL"] = f"http://127.0.0.1:{provider.server_port}/v1"
        version = check_version(command, env, root, expected)
        worker = threading.Thread(target=provider.serve_forever, daemon=True)
        worker.start()
        try:
            with listener(command, env, profile, False) as owner:
                request(owner, "/health")
                request(owner, "/v1/models", 404)
            with listener(command, env, profile, True) as owner:
                request(owner, "/v1/models", 401, authenticated=False)
                models = request(owner, "/v1/models")
                if not any(model["id"] == "fixture" for model in models["data"]):
                    raise RuntimeError("Profile model missing from discovery")
                reply = request(owner, "/v1/responses", body={"model": "fixture", "input": "Hello"})
                if reply["status"] != "completed" or "adapter verified" not in json.dumps(reply["output"]):
                    raise RuntimeError("The provider reply did not reach the Responses client")
            with listener(command, env, profile, False) as owner:
                request(owner, "/health")
                request(owner, "/v1/models", 404)
            with listener(command, env, profile, True) as owner:
                saved = request(owner, "/v1/responses/" + reply["id"])
                if saved["id"] != reply["id"] or saved["output"] != reply["output"] or provider.calls != 1:
                    raise RuntimeError("Re-enabling must preserve the response without rerunning the turn")
            print(json.dumps({"gateway": version, "off_on_off_on": "pass", "provider_calls": provider.calls}))
        finally:
            provider.shutdown()
            worker.join()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("--gateway-binary", action="store_true", help="Use the standalone gateway entry point")
    parser.add_argument("--expect-version", help="Require this gateway version before starting the test")
    args = parser.parse_args()
    command = [str(args.executable.resolve(strict=True))]
    if not args.gateway_binary:
        command.append("gateway")
    with tempfile.TemporaryDirectory(prefix="adapter-") as path:
        exercise(command, Path(path).resolve(), args.expect_version)


if __name__ == "__main__":
    main()
