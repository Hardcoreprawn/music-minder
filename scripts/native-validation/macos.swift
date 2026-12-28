// Native window discovery, permission-aware capture and AX focus evidence.
import AppKit
import ApplicationServices
import Foundation

let pid = pid_t(CommandLine.arguments[1])!
let directory = URL(fileURLWithPath: CommandLine.arguments[2], isDirectory: true)
var checks: [String: [String: String]] = [:]
func record(_ name: String, _ status: String, _ reason: String) {
    checks[name] = ["status": status, "reason": reason]
}
func write(_ name: String, _ value: Any) {
    if let data = try? JSONSerialization.data(withJSONObject: value, options: [.prettyPrinted, .sortedKeys]) {
        try? data.write(to: directory.appendingPathComponent(name))
    }
}
func attribute(_ node: AXUIElement, _ name: CFString) -> CFTypeRef? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(node, name, &value) == .success else { return nil }
    return value
}
let trusted = AXIsProcessTrusted() // Never prompt for or grant permissions on a hosted runner.
let capture = CGPreflightScreenCaptureAccess()
let deadline = Date().addingTimeInterval(35)
var window: [String: Any]?
repeat {
    let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements],
                                             kCGNullWindowID) as? [[String: Any]] ?? []
    window = windows.first { ($0[kCGWindowOwnerPID as String] as? Int32) == pid
        && ($0[kCGWindowLayer as String] as? Int) == 0 }
    if window != nil { break }
    Thread.sleep(forTimeInterval: 0.5)
} while Date() < deadline
if let window = window, let id = window[kCGWindowNumber as String] as? UInt32 {
    record("window", "passed", "On-screen native window \(id) belongs to app PID \(pid)")
    write("window-info.json", window)
    Thread.sleep(forTimeInterval: 3)
    if capture {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/sbin/screencapture")
        process.arguments = ["-x", "-o", "-l", String(id), directory.appendingPathComponent("window.png").path]
        do {
            try process.run()
            process.waitUntilExit()
            record("screenshot", process.terminationStatus == 0 ? "passed" : "failed",
                   "Native screencapture of app window; exit \(process.terminationStatus)")
        } catch { record("screenshot", "unsupported", "screencapture unavailable: \(error)") }
    } else { record("screenshot", "unsupported", "macOS Screen Recording permission absent; no prompt or fake capture") }
    if trusted {
        let app = AXUIElementCreateApplication(pid)
        var nodes: [AXUIElement] = []
        var tree: [[String: String]] = []
        func walk(_ node: AXUIElement, _ depth: Int) {
            if depth > 10 || nodes.count >= 300 { return }
            nodes.append(node)
            tree.append(["role": attribute(node, kAXRoleAttribute as CFString) as? String ?? "",
                         "subrole": attribute(node, kAXSubroleAttribute as CFString) as? String ?? "",
                         "title": attribute(node, kAXTitleAttribute as CFString) as? String ?? ""])
            if let children = attribute(node, kAXChildrenAttribute as CFString) as? [AXUIElement] {
                for child in children { walk(child, depth + 1) }
            }
        }
        walk(app, 0)
        write("accessibility-tree.json", tree)
        let interactiveRoles = ["AXButton", "AXTextField", "AXTextArea", "AXCheckBox", "AXSlider",
                                "AXPopUpButton", "AXTable", "AXList", "AXOutline", "AXRadioButton"]
        let chromeRoles = ["AXCloseButton", "AXMinimizeButton", "AXZoomButton", "AXFullScreenButton"]
        let controls = tree.indices.filter { interactiveRoles.contains(tree[$0]["role"] ?? "")
            && !chromeRoles.contains(tree[$0]["subrole"] ?? "") }
        record("accessibility", controls.isEmpty ? "unsupported" : "passed",
               "AX exposes \(controls.count) non-container controls; not screen-reader usability")
        if controls.isEmpty {
            record("keyboard-focus", "unsupported", "AX provides no content controls for focus assertion")
        } else if let running = NSRunningApplication(processIdentifier: pid) {
            running.activate(options: [])
            Thread.sleep(forTimeInterval: 1)
            var observed: [Int] = []
            for _ in 0..<4 {
                guard NSWorkspace.shared.frontmostApplication?.processIdentifier == pid else { break }
                CGEvent(keyboardEventSource: nil, virtualKey: 48, keyDown: true)?.post(tap: .cghidEventTap)
                CGEvent(keyboardEventSource: nil, virtualKey: 48, keyDown: false)?.post(tap: .cghidEventTap)
                Thread.sleep(forTimeInterval: 0.3)
                if let focused = attribute(app, kAXFocusedUIElementAttribute as CFString),
                   let index = controls.first(where: { CFEqual(nodes[$0], focused) }) {
                    observed.append(index)
                }
            }
            write("focus.json", observed)
            record("keyboard-focus", Set(observed).count > 1 ? "passed" : "failed",
                   "Four Tab attempts observed \(Set(observed).count) distinct app AX focus nodes")
        }
    } else {
        record("accessibility", "unsupported", "macOS Accessibility permission absent; not auto-granted")
        record("keyboard-focus", "unsupported", "Cannot assert/send AX keyboard input without permission")
    }
} else {
    record("window", "unsupported", "No app-owned on-screen window; desktop may be unavailable or window-list access restricted")
}
for name in ["window", "screenshot", "accessibility", "keyboard-focus"] where checks[name] == nil {
    record(name, "unsupported", "Native desktop/window prerequisite unavailable")
}
write("native-probe.json", checks)
