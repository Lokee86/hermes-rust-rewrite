#!/usr/bin/env python3
"""Check a packaged macOS gateway role without registering a service."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import plistlib
import subprocess
import tempfile


def check_package(executable, report):
    children = []
    with tempfile.TemporaryDirectory(prefix="mercury-service-", dir="/tmp") as temporary:
        root = Path(temporary)
        home, profile, temp = (root / name for name in ("home", "profile", "temp"))
        for folder in (home, profile, temp):
            folder.mkdir(mode=0o700)
        environment = {
            "PATH": "/usr/bin:/bin", "HOME": str(home), "TMPDIR": str(temp),
            "XDG_CONFIG_HOME": str(home / "config"), "XDG_DATA_HOME": str(home / "data"),
            "XDG_CACHE_HOME": str(home / "cache"), "LANG": "C", "LC_ALL": "C",
            "MERCURY_DATA_DIR": str(profile), "MERCURY_BASE_URL": "http://127.0.0.1:9/v1",
            "MERCURY_MODEL": "service-check", "MERCURY_API_KEY": "local-fixture-only",
        }

        def command(*arguments, success=True, timeout=40):
            result = subprocess.run([str(executable), *arguments], env=environment,
                                    cwd=root, stdin=subprocess.DEVNULL, capture_output=True,
                                    text=True, timeout=timeout)
            if success and result.returncode != 0:
                raise RuntimeError("command failed: " + " ".join(arguments[:3]) + ": " + result.stderr[-400:])
            return result

        def start(arguments):
            log = (root / ("owner-%d.log" % len(children))).open("wb")
            try:
                process = subprocess.Popen(arguments, env=environment, cwd=root,
                                           stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                           start_new_session=True)
            finally:
                log.close()
            children.append(process)
            return process

        def ready(process):
            result = command("gateway", "service", "ready", "--data-dir", str(profile),
                             "--pid", str(process.pid))
            status = json.loads(result.stdout)
            assert status["pid"] == process.pid and status["supervisor"] == "launchd"
            assert status["state"] == "ready" and status["accepting_work"] is True
            return status

        try:
            report["version"] = command("--version").stdout.strip()
            report["stage"] = "render launchd definition"
            definition = command("gateway", "service", "launchd", "--data-dir", str(profile))
            settings = plistlib.loads(definition.stdout.encode())
            arguments = [str(executable), "gateway", "run", "--supervised", "launchd", "--port", "0", "--data-dir", str(profile)]
            assert settings["ProgramArguments"] == arguments
            assert settings["RunAtLoad"] is True
            assert settings["KeepAlive"] == {"SuccessfulExit": False}
            assert settings["ExitTimeOut"] == 90
            report["checks"].append("launchd definition and restart policy")
            report["stage"] = "start supervised role"
            first = start(arguments)
            ready(first)
            report["checks"].append("detached process and PID-bound private readiness")
            token = (profile / "gateway.token").read_bytes()
            report["stage"] = "reconnect and duplicate owner"
            status = json.loads(command("gateway", "status", "--data-dir", str(profile)).stdout)
            assert status["pid"] == first.pid
            # A duplicate launch exits successfully without publishing a new listener.
            duplicate = command(*arguments[1:], timeout=15)
            assert not duplicate.stdout.strip(), "duplicate published another listener"
            assert json.loads(command("gateway", "status", "--data-dir", str(profile)).stdout)["pid"] == first.pid
            assert first.poll() is None
            report["checks"].append("second client reconnect and one active owner")
            report["stage"] = "drain"
            command("gateway", "drain", "--data-dir", str(profile), "--grace-seconds", "0", timeout=95)
            assert first.wait(timeout=10) == 0
            report["checks"].append("clean drain and profile release")
            report["stage"] = "start replacement"
            second = start(arguments)
            ready(second)
            assert second.pid != first.pid and (profile / "gateway.token").read_bytes() == token
            assert (profile / "mercury.db").is_file()
            report["checks"].append("replacement owner uses same profile and unchanged local token")
            report["stage"] = "SIGTERM"
            second.terminate()
            assert second.wait(timeout=95) == 0
            assert command("gateway", "status", "--data-dir", str(profile), success=False, timeout=10).returncode != 0
            report["checks"].append("SIGTERM teardown and no remaining owner")
            report["ok"] = True
            report.pop("stage", None)
        except Exception as error:
            report["error"] = str(error).replace(str(executable), "<executable>").replace(str(root), "<temporary>")
        finally:
            for process in children:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=5)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    parser.add_argument("--report", required=True, type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("Run without -O so lifecycle checks are active")
    executable = args.executable.resolve(strict=True)
    report = {"ok": False, "os": platform.system(), "os_version": platform.mac_ver()[0], "cpu": platform.machine(),
              "sha256": hashlib.sha256(executable.read_bytes()).hexdigest(), "checks": [],
              "scope": "packaged service role; no service registration or model calls"}
    if platform.system() != "Darwin":
        report["error"] = "This check currently supports macOS only"
    else:
        libraries = subprocess.run(["/usr/bin/otool", "-L", str(executable)], capture_output=True, text=True, check=True)
        report["linked_libraries"] = [line.strip().split(" (")[0] for line in libraries.stdout.splitlines()[1:]]
        check_package(executable, report)
    descriptor = os.open(args.report, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "w") as output:
        json.dump(report, output, indent=2)
        output.write("\n")
    print(json.dumps(report, sort_keys=True))
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
