import hashlib
import json
import os
import plistlib
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

DATA = Path("Library/Application Support/dev.stade.stadesk")
SECONDS = 15
CONFIG = {
    "serverAddress": "127.0.0.1:9",
    "serverKey": "0XVC-KY51-CPRH-HA18-AQSD-RMJM-93ZN-F4CY-GWE8-1RNX-2N96-RFY4-5NG0",
    "methods": {"acceptPrompt": True, "oneTimePassword": False, "permanentPassword": False, "trustedDevices": False},
    "permanentPassword": None,
    "trustedDevices": [],
    "language": "en",
}


def prepare(home, legacy):
    data = home / DATA
    data.mkdir(parents=True)
    (data / "config.json").write_text(json.dumps(CONFIG))
    if legacy:
        identity = data / "identity.key"
        identity.write_bytes(os.urandom(64))
        identity.chmod(0o600)
    return data


def launch(executable, home):
    environment = {"HOME": str(home), "PATH": "/usr/bin:/bin", "RUST_BACKTRACE": "0", "TMPDIR": str(home)}
    log = home / "stderr.txt"
    with log.open("wb") as stderr:
        process = subprocess.Popen([str(executable)], env=environment, stdout=subprocess.DEVNULL, stderr=stderr)
        deadline = time.monotonic() + SECONDS
        while time.monotonic() < deadline and process.poll() is None:
            time.sleep(0.25)
        running = process.poll() is None
        if running:
            process.send_signal(signal.SIGTERM)
            try:
                process.wait(5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
    text = log.read_text(errors="replace")
    log.unlink()
    marker = home / DATA / "identity.keychain.v1"
    return {
        "running": running,
        "exit_status": None if running else process.returncode,
        "missing_entitlement": "OSStatus -34018" in text,
        "setup_failed": "Failed to setup app" in text,
        "legacy_left": (home / DATA / "identity.key").exists(),
        "marker": hashlib.sha256(marker.read_bytes()).hexdigest() if marker.exists() else None,
    }


def scenario(executable, legacy):
    home = Path(tempfile.mkdtemp(prefix="stadesk-launch-"))
    try:
        prepare(home, legacy)
        first = launch(executable, home)
        restart = launch(executable, home)
    finally:
        shutil.rmtree(home, ignore_errors=True)
    passed = (first["running"] and restart["running"] and not first["legacy_left"]
              and first["marker"] is not None and first["marker"] == restart["marker"]
              and not any(run["missing_entitlement"] or run["setup_failed"] for run in (first, restart)))
    return {"legacy_identity": legacy, "first": first, "restart": restart, "passed": passed}


def main():
    app = Path(sys.argv[1]).resolve()
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    executable = app / "Contents/MacOS" / info["CFBundleExecutable"]
    results = [scenario(executable, False), scenario(executable, True)]
    print(json.dumps(results, indent=1))
    if all(result["passed"] for result in results):
        print("PASS StaDesk launches, stores its identity in the Keychain and keeps it across restarts")
        return 0
    print("FAIL StaDesk did not launch or keep its Keychain identity")
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
