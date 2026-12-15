"""Windows process lifecycle regression with isolated data and no SecureCRT access."""
import argparse
import ctypes
from ctypes import wintypes
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import urllib.request
import uuid

parser = argparse.ArgumentParser()
parser.add_argument("--exe", type=Path, required=True)
args = parser.parse_args()
if sys.platform != "win32":
    raise SystemExit("Run this process test on Windows; cross-compilation does not execute it.")

kernel = ctypes.WinDLL("kernel32", use_last_error=True)
kernel.CreateEventW.argtypes = [ctypes.c_void_p, wintypes.BOOL, wintypes.BOOL, wintypes.LPCWSTR]
kernel.CreateEventW.restype = wintypes.HANDLE
kernel.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
kernel.WaitForSingleObject.restype = wintypes.DWORD
kernel.CloseHandle.argtypes = [wintypes.HANDLE]
kernel.CloseHandle.restype = wintypes.BOOL
exe = str(args.exe.resolve())

with tempfile.TemporaryDirectory(prefix="scb-service-") as directory:
    root = Path(directory)
    env = {**os.environ, "SCB_DATA_DIR": directory}
    processes = []
    events = []
    (root / "preferences.json").write_text('{"paused":true}', encoding="utf-8")
    try:
        # Both launches must finish startup against one listener, with no retry loop.
        for _ in range(2):
            name = "Local\\SCB-Test-" + uuid.uuid4().hex
            event = kernel.CreateEventW(None, True, False, name)
            assert event, ctypes.get_last_error()
            events.append(event)
            processes.append(subprocess.Popen(
                [exe, "serve", "--no-tray", "--ready-event", name],
                env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            ))
        for event in events:
            assert kernel.WaitForSingleObject(event, 10000) == 0, "Startup was not signalled"
        connection = json.loads((root / "connection.json").read_text(encoding="utf-8"))
        request = urllib.request.Request(
            f'http://127.0.0.1:{connection["port"]}/health',
            headers={"Authorization": "Bearer " + connection["token"]},
        )
        with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(request, timeout=3) as reply:
            assert json.load(reply)["paused"] is True
        for process in processes:
            if process.pid != connection["pid"]:
                assert process.wait(timeout=5) == 0, process.stderr.read()
        stopped = subprocess.run([exe, "stop"], env=env, capture_output=True, timeout=10)
        assert stopped.returncode == 0, stopped.stderr
        for process in processes:
            assert process.wait(timeout=5) == 0, process.stderr.read()
        assert not (root / "connection.json").exists()
        assert (root / "stopped").exists()
        assert json.loads((root / "preferences.json").read_text())["paused"] is True
        disabled = subprocess.run([exe, "serve", "--no-tray"], env=env, capture_output=True, timeout=5)
        assert disabled.returncode == 0, disabled.stderr
        assert not (root / "connection.json").exists(), "Stopped service restarted"

        # Invalid saved state must fail before publishing a connection or an install plan.
        (root / "preferences.json").write_text('{"paused":"invalid"}', encoding="utf-8")
        failed = subprocess.run([exe, "start"], env=env, capture_output=True, timeout=10)
        assert failed.returncode != 0
        assert not (root / "connection.json").exists()
        (root / "installation.json").write_text("broken", encoding="utf-8")
        plan = root / "plan.ini"
        failed = subprocess.run([exe, "setup-export", "--file", str(plan)], env=env, capture_output=True, timeout=10)
        assert failed.returncode != 0
        assert not plan.exists()
        assert (root / "installation.json").read_text() == "broken"
        print("PASS: concurrent startup, confirmed shutdown, persisted stop, corrupt preference and installation rejection")
    finally:
        for process in processes:
            if process.poll() is None:
                process.kill()
            process.wait(timeout=5)
            process.stdout.close()
            process.stderr.close()
        for event in events:
            kernel.CloseHandle(event)
