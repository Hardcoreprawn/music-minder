"""Probe the actual app's AT-SPI tree; missing Iced accessibility is unsupported."""

import json
from pathlib import Path
import subprocess
import sys
import time

pid, window, directory = int(sys.argv[1]), sys.argv[2], Path(sys.argv[3])
checks = {}


def status(value, reason):
    return {"status": value, "reason": reason}


try:
    import pyatspi

    desktop = pyatspi.Registry.getDesktop(0)
    app = None
    for _ in range(5):
        for candidate in desktop:
            if candidate.get_process_id() == pid:
                app = candidate
                break
        if app is not None:
            break
        time.sleep(1)
    nodes = []

    def walk(node, depth=0):
        if depth > 10 or len(nodes) >= 300:
            return
        nodes.append(node)
        for child in node:
            walk(child, depth + 1)

    if app is not None:
        walk(app)
    evidence = [{"name": n.name, "role": n.getRoleName(),
                 "focused": n.getState().contains(pyatspi.STATE_FOCUSED)} for n in nodes]
    (directory / "accessibility-tree.json").write_text(json.dumps(evidence, indent=2), encoding="utf-8")
    roles = {"push button", "toggle button", "check box", "radio button", "text",
             "entry", "slider", "list", "list item", "table", "table cell", "combo box"}
    controls = [index for index, n in enumerate(nodes)
                if n.getRoleName() in roles and n.getState().contains(pyatspi.STATE_FOCUSABLE)]
    checks["accessibility"] = status(
        "passed" if controls else "unsupported",
        f"AT-SPI exposes {len(nodes)} nodes and {len(controls)} focusable controls; "
        "tree exposure is not screen-reader usability")
    if controls:
        subprocess.run(["xdotool", "windowfocus", "--sync", window], check=True, timeout=5)
        focused = []
        for _ in range(4):
            owner = subprocess.check_output(["xdotool", "getwindowfocus"], timeout=5).decode().strip()
            if owner != window:
                raise RuntimeError("App lost X11 focus before Tab input")
            subprocess.run(["xdotool", "key", "Tab"], check=True, timeout=5)
            time.sleep(0.3)
            focused.append([index for index in controls
                            if nodes[index].getState().contains(pyatspi.STATE_FOCUSED)])
        (directory / "focus.json").write_text(json.dumps(focused), encoding="utf-8")
        observed = {index for step in focused for index in step}
        checks["keyboard-focus"] = status("passed" if len(observed) > 1 else "failed",
                                          f"Four Tab presses; {len(observed)} distinct focused AT-SPI nodes")
    else:
        checks["keyboard-focus"] = status("unsupported", "Cannot assert focus without accessible controls")
except Exception as error:
    for name in ("accessibility", "keyboard-focus"):
        checks.setdefault(name, status("unsupported", f"AT-SPI capability error: {type(error).__name__}: {error}"))
(directory / "accessibility-result.json").write_text(json.dumps(checks, indent=2), encoding="utf-8")
