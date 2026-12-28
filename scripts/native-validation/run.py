"""Bounded native evidence harness; unsupported checks never become successes."""

import argparse
import contextlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import sqlite3
import struct
import subprocess
import sys
import time
import threading
import wave
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent
CHECKS = ("build", "ui-diagnostics-tests", "audio-tests", "fixture-scan",
          "window", "screenshot", "keyboard-focus", "accessibility")
LIMITS = ("Hosted runners do not certify real audio hardware, bit-perfect output, "
          "DPC immunity, screen-reader usability, or live registered OneDrive. "
          "Local/hardware and credentialed OneDrive validation remain separate.")


def sanitize(text):
    text = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", text)
    text = re.sub(r"(?i)(bearer\s+)\S+", r"\1[REDACTED]", text)
    text = re.sub(r"(?i)((?:api[_-]?key|token|password|secret)\s*[=:]\s*)[^\s,;]+",
                  r"\1[REDACTED]", text)
    text = re.sub(r"(https?://)[^/\s:@]+:[^/\s@]+@", r"\1[REDACTED]@", text)
    return text


def fixtures(directory):
    directory.mkdir(parents=True, exist_ok=True)
    paths = []
    for index, rate in enumerate((44100, 48000, 96000), 1):
        path = directory / f"{index:02}-Synthetic-{rate}Hz.wav"
        with wave.open(str(path), "wb") as out:
            out.setparams((2, 2, rate, 0, "NONE", "not compressed"))
            frames = bytearray()
            for sample in range(rate):
                phase = (sample * 220 * index * 16384 // rate) % 16384
                value = phase - 4096 if phase < 8192 else 12288 - phase
                frames.extend(struct.pack("<hh", value, value))
            out.writeframes(frames)
        info = bytearray(b"INFO")
        for tag, text in ((b"INAM", f"Synthetic {rate} Hz"), (b"IART", "Native Validation"),
                          (b"IPRD", "Synthetic Library"), (b"ITRK", str(index))):
            encoded = text.encode("ascii") + b"\0"
            info.extend(tag + struct.pack("<I", len(encoded)) + encoded)
            if len(encoded) % 2:
                info.append(0)
        content = bytearray(path.read_bytes())
        content.extend(b"LIST" + struct.pack("<I", len(info)) + info)
        struct.pack_into("<I", content, 4, len(content) - 8)
        path.write_bytes(content)
        paths.append(path)
    return paths


def isolated_env(state):
    env = os.environ.copy()
    for key in list(env):
        if re.search(r"(?i)(token|secret|password|api.?key|onedrive|azure)", key):
            env.pop(key)
    home = state / "home"
    for path in (home, home / "config", home / "data", home / "cache"):
        path.mkdir(parents=True, exist_ok=True)
    env.update(HOME=str(home), USERPROFILE=str(home),
               APPDATA=str(home / "config"), LOCALAPPDATA=str(home / "data"),
               XDG_CONFIG_HOME=str(home / "config"), XDG_DATA_HOME=str(home / "data"),
               XDG_CACHE_HOME=str(home / "cache"), MUSIC_MINDER_DB=str(state / "library.db"),
               RUST_LOG="music_minder=info", LIBGL_ALWAYS_SOFTWARE="1",
               WGPU_BACKEND="gl" if platform.system() == "Linux" else "",
               NO_AT_BRIDGE="0")
    # No IDs/cover metadata and no playback/enrich/identify commands: offline fixtures only.
    config = (home / "Library" / "Application Support" if platform.system() == "Darwin"
              else home / "config") / "music-minder"
    config.mkdir(parents=True, exist_ok=True)
    (config / "config.toml").write_text(
        '[library]\nwatch_for_changes = false\nauto_queue = false\n'
        '[audio]\nvisualization_mode = "off"\nvolume = 0.0\n', encoding="utf-8")
    return env


def execute(command, log, env=None, cwd=ROOT, timeout=900):
    """Drain output via communicate; never keep unsanitized logs on disk."""
    try:
        result = subprocess.run(command, cwd=cwd, env=env, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, timeout=timeout)
        output = result.stdout.decode("utf-8", errors="replace")
        log.write_text(sanitize(output), encoding="utf-8")
        return result.returncode, output
    except subprocess.TimeoutExpired as error:
        log.write_text(sanitize((error.stdout or b"").decode("utf-8", errors="replace"))
                       + "\nCOMMAND TIMEOUT\n", encoding="utf-8")
        return 124, "command timed out"
    except OSError as error:
        log.write_text(sanitize(str(error)), encoding="utf-8")
        return 127, str(error)


def result(status, reason):
    return {"status": status, "reason": sanitize(reason)}


def overall(checks):
    statuses = [value["status"] for value in checks.values()]
    return "failed" if "failed" in statuses else (
        "unsupported" if "unsupported" in statuses else "passed")


def save(report, checks, completed=False):
    report.mkdir(parents=True, exist_ok=True)
    payload = {"schema_version": 1, "platform": platform.platform(),
               "completed": completed,
               "revision": os.environ.get("GITHUB_SHA", "local checkout"),
               "overall": overall(checks), "checks": checks, "limitations": LIMITS}
    pending = report / "report.json.pending"
    pending.write_text(json.dumps(payload, indent=2), encoding="utf-8")
    pending.replace(report / "report.json")
    suite = ET.Element("testsuite", name="native-validation", tests=str(len(checks)),
                       failures=str(sum(v["status"] == "failed" for v in checks.values())),
                       skipped=str(sum(v["status"] == "unsupported" for v in checks.values())))
    for name, value in checks.items():
        case = ET.SubElement(suite, "testcase", name=name)
        if value["status"] != "passed":
            ET.SubElement(case, "failure" if value["status"] == "failed" else "skipped",
                          message=value["reason"])
        ET.SubElement(case, "system-out").text = value["reason"]
    ET.ElementTree(suite).write(report / "junit.xml", encoding="utf-8", xml_declaration=True)
    summary = f"## Native validation: {payload['overall'].upper()}\n\n"
    summary += "\n".join(f"- **{name}: {v['status']}** — {v['reason']}"
                         for name, v in checks.items())
    summary += f"\n\n{LIMITS}\n\nUnsupported is incomplete validation, not a pass.\n"
    (report / "summary.md").write_text(summary, encoding="utf-8")
    return summary


def linux_probe(pid, report, env):
    checks = {}
    if not env.get("DISPLAY") or not shutil.which("xdotool"):
        return {name: result("unsupported", "No X11 desktop/xdotool capability")
                for name in CHECKS[4:]}
    window = ""
    deadline = time.monotonic() + 35
    while time.monotonic() < deadline:
        code, output = execute(["xdotool", "search", "--onlyvisible", "--pid", str(pid)],
                               report / "window.log", env, timeout=5)
        if code == 0 and output.strip():
            window = output.splitlines()[0].strip()
            break
        time.sleep(1)
    if not window:
        return {name: result("failed" if name == "window" else "unsupported",
                             "No visible app-owned window within 35 seconds")
                for name in CHECKS[4:]}
    checks["window"] = result("passed", f"Visible X11 window {window} owned by app PID")
    time.sleep(3)
    if shutil.which("import"):
        code, _ = execute(["import", "-window", window, str(report / "window.png")],
                          report / "screenshot.log", env, timeout=15)
        checks["screenshot"] = result("passed" if code == 0 and valid_png(report / "window.png")
                                      else "failed", "Actual app-window X11 capture")
    else:
        checks["screenshot"] = result("unsupported", "ImageMagick capture tool missing")
    code, _ = execute(["/usr/bin/python3", str(HERE / "linux_accessibility.py"),
                       str(pid), window, str(report)], report / "accessibility.log", env, timeout=30)
    probe = report / "accessibility-result.json"
    if code == 0 and probe.exists():
        checks.update(json.loads(probe.read_text(encoding="utf-8")))
    else:
        for name in ("keyboard-focus", "accessibility"):
            checks[name] = result("unsupported", "AT-SPI probe unavailable; see accessibility.log")
        if code != 127:
            checks["native-probe"] = result("failed", f"AT-SPI helper exit {code}; no usable report")
    return checks


def valid_png(path):
    return path.exists() and path.stat().st_size > 32 and path.read_bytes()[:8] == b"\x89PNG\r\n\x1a\n"


def native_probe(pid, report, env):
    system = platform.system()
    if system == "Linux":
        return linux_probe(pid, report, env)
    if system == "Windows":
        command = ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File",
                   str(HERE / "windows.ps1"), "-AppPid", str(pid), "-Report", str(report)]
    elif system == "Darwin":
        command = ["swift", str(HERE / "macos.swift"), str(pid), str(report)]
    else:
        return {name: result("unsupported", "No probe for this platform") for name in CHECKS[4:]}
    code, _ = execute(command, report / "native-probe.log", env, timeout=90)
    path = report / "native-probe.json"
    if code == 0 and path.exists():
        try:
            checks = json.loads(path.read_text(encoding="utf-8-sig"))
        except (ValueError, OSError) as error:
            return {**{name: result("unsupported", "Native probe report unusable")
                       for name in CHECKS[4:]},
                    "native-probe": result("failed", f"Invalid native report: {error}")}
        if checks.get("screenshot", {}).get("status") == "passed" and not valid_png(report / "window.png"):
            checks["screenshot"] = result("failed", "Capture did not produce a valid PNG")
        return checks
    checks = {name: result("unsupported", "Native probe failed/unavailable; see native-probe.log")
              for name in CHECKS[4:]}
    if code != 127:
        checks["native-probe"] = result("failed", f"Native helper exit {code}; no usable report")
    return checks


@contextlib.contextmanager
def profile_isolation(env):
    """dirs uses Windows Known Folders, not merely APPDATA environment variables."""
    if platform.system() != "Windows":
        yield
        return
    import ctypes
    import uuid

    shell = ctypes.windll.shell32
    restored = []
    try:
        for identifier, path in (
            ("3EB685DB-65F9-4CF6-A03A-E3EF65729F3D", env["APPDATA"]),
            ("F1B32785-6FBA-4FCF-9D55-7B8E7F157091", env["LOCALAPPDATA"]),
        ):
            guid = ctypes.create_string_buffer(uuid.UUID(identifier).bytes_le)
            original = ctypes.c_wchar_p()
            code = shell.SHGetKnownFolderPath(ctypes.byref(guid), 0, None, ctypes.byref(original))
            if code != 0:
                raise OSError(f"SHGetKnownFolderPath HRESULT {code}")
            old_path = original.value
            ctypes.windll.ole32.CoTaskMemFree(ctypes.cast(original, ctypes.c_void_p))
            code = shell.SHSetKnownFolderPath(ctypes.byref(guid), 0, None, ctypes.c_wchar_p(path))
            if code != 0:
                raise OSError(f"SHSetKnownFolderPath HRESULT {code}")
            restored.append((guid, old_path))
        yield
    finally:
        for guid, path in reversed(restored):
            code = shell.SHSetKnownFolderPath(ctypes.byref(guid), 0, None, ctypes.c_wchar_p(path))
            if code != 0:
                raise OSError(f"Known Folder restore HRESULT {code}")


def run(report, state):
    checks = {name: result("unsupported", "Not executed; prerequisite incomplete") for name in CHECKS}
    state.mkdir(parents=True, exist_ok=True)
    report.mkdir(parents=True, exist_ok=True)
    save(report, checks)
    for name, command in (
        ("build", ["cargo", "build", "--locked", "-p", "music-minder", "--bin", "music-minder"]),
        ("ui-diagnostics-tests", ["cargo", "test", "--locked", "-p", "music-minder", "--lib",
                                 "--", "ui::", "diagnostics::"]),
        ("audio-tests", ["cargo", "test", "--locked", "-p", "symphonium", "--lib"]),
    ):
        code, _ = execute(command, report / f"{name}.log", timeout=1800 if name == "build" else 900)
        checks[name] = result("passed" if code == 0 else "failed",
                              f"{' '.join(command)}; exit {code}")
        save(report, checks)
    if checks["build"]["status"] != "passed":
        return checks
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
    if not target.is_absolute():
        target = ROOT / target
    binary = target / "debug" / ("music-minder.exe" if platform.system() == "Windows" else "music-minder")
    env = isolated_env(state)
    if platform.system() == "Windows" and os.environ.get("GITHUB_ACTIONS") != "true":
        checks["fixture-scan"] = result("unsupported", "Windows profile isolation only permitted on dedicated hosted Actions runner")
        return checks
    try:
        with profile_isolation(env):
            return app_checks(binary, env, report, state, checks)
    except Exception as error:
        checks["fixture-scan"] = result("failed", f"Profile isolation error: {error}")
        return checks


def app_checks(binary, env, report, state, checks):
    files = fixtures(state / "library")
    code, _ = execute([str(binary), "scan", str(state / "library")],
                      report / "fixture-scan.log", env, state, timeout=120)
    try:
        with contextlib.closing(sqlite3.connect(state / "library.db")) as db:
            rows = db.execute(
                "SELECT tracks.path, tracks.title, artists.name FROM tracks "
                "LEFT JOIN artists ON artists.id = tracks.artist_id").fetchall()
        matched = {str(Path(row[0]).resolve()) for row in rows} == {str(p.resolve()) for p in files}
        metadata = {row[1] for row in rows} == {
            f"Synthetic {rate} Hz" for rate in (44100, 48000, 96000)} and all(
                row[2] == "Native Validation" for row in rows)
        checks["fixture-scan"] = result("passed" if code == 0 and matched and metadata else "failed",
                                        f"CLI scan exit {code}; database contains {len(rows)} tracks; "
                                        f"exact fixture set={matched}; synthetic titles/artist={metadata}")
    except sqlite3.Error as error:
        checks["fixture-scan"] = result("failed", str(error))
    save(report, checks)
    if checks["fixture-scan"]["status"] != "passed":
        return checks
    app = None
    output = []
    reader = None
    try:
        app = subprocess.Popen([str(binary)], cwd=state, env=env, stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT)
        def drain():
            for line in iter(app.stdout.readline, b""):
                if len(output) < 10000:
                    output.append(sanitize(line.decode("utf-8", errors="replace")))
        reader = threading.Thread(target=drain, daemon=True)
        reader.start()
        checks.update(native_probe(app.pid, report, env))
        if app.poll() is not None:
            checks["window"] = result("failed", f"GUI exited prematurely: {app.returncode}")
    except Exception as error:
        checks["window"] = result("failed", f"GUI launch/probe error: {error}")
    finally:
        if app:
            if app.poll() is None:
                app.terminate()
            try:
                app.wait(timeout=10)
            except subprocess.TimeoutExpired:
                app.kill()
                app.wait(timeout=5)
            if reader:
                reader.join(timeout=5)
            (report / "app.log").write_text("".join(output), encoding="utf-8")
    save(report, checks)
    return checks


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--finalize", action="store_true")
    args = parser.parse_args()
    base = Path(os.environ.get("RUNNER_TEMP", HERE / ".local"))
    report = Path(os.environ.get("NATIVE_REPORT", base / "native-validation-report")).resolve()
    state = Path(os.environ.get("NATIVE_STATE", base / "native-validation-state")).resolve()
    if args.finalize:
        existing = report / "report.json"
        payload = json.loads(existing.read_text(encoding="utf-8")) if existing.exists() else {}
        checks = payload.get("checks") or {
            name: result("unsupported", "Harness did not run; inspect workflow setup logs")
            for name in CHECKS}
        completed = payload.get("completed", False)
        if os.environ.get("JOB_STATUS") in ("failure", "cancelled") and (
                not completed or overall(checks) == "passed"):
            checks["workflow"] = result("failed", "Workflow step failed/cancelled; inspect job logs")
        summary = save(report, checks, completed=completed)
        if os.environ.get("GITHUB_STEP_SUMMARY"):
            with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as out:
                out.write(summary)
        print(summary)
        return 0
    checks = run(report, state)
    print(save(report, checks, completed=True))
    return {"passed": 0, "failed": 1, "unsupported": 2}[overall(checks)]


if __name__ == "__main__":
    sys.exit(main())
