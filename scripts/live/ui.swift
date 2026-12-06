// Drives Hail's window on a macOS runner: finds an element through the accessibility tree and moves
// the real pointer (CGEvent) to click or drag it. Compiled by scripts/live/lib.sh with swiftc.
//   ui trusted               exit 0 when this process may use accessibility and post events
//   ui tree  <pid>           every element: role, text and frame
//   ui find  <pid> <text>    "x y w h" of the first element whose title, label, help or value has <text>
//   ui click <pid> <text>    click the center of that element
//   ui drag  <x1> <y1> <x2> <y2>
import Cocoa
import ApplicationServices

func attribute(_ e: AXUIElement, _ name: String) -> CFTypeRef? {
    var v: CFTypeRef?
    return AXUIElementCopyAttributeValue(e, name as CFString, &v) == .success ? v : nil
}

func text(_ e: AXUIElement) -> [String] {
    ["AXTitle", "AXDescription", "AXHelp", "AXValue", "AXIdentifier"].compactMap { attribute(e, $0) as? String }.filter { !$0.isEmpty }
}

func frame(_ e: AXUIElement) -> CGRect? {
    var p = CGPoint.zero, s = CGSize.zero
    guard let pv = attribute(e, "AXPosition"), let sv = attribute(e, "AXSize"),
          AXValueGetValue(pv as! AXValue, .cgPoint, &p), AXValueGetValue(sv as! AXValue, .cgSize, &s) else { return nil }
    return CGRect(origin: p, size: s)
}

func walk(_ e: AXUIElement, _ depth: Int = 0, _ visit: (AXUIElement, Int) -> Bool) -> Bool {
    if depth > 60 || !visit(e, depth) { return false }
    for child in (attribute(e, "AXChildren") as? [AXUIElement]) ?? [] where !walk(child, depth + 1, visit) { return false }
    return true
}

func find(_ pid: pid_t, _ needle: String) -> (String, CGRect)? {
    var hit: (String, CGRect)?
    _ = walk(AXUIElementCreateApplication(pid)) { e, _ in
        if let f = frame(e), f.width > 0, let t = text(e).first(where: { $0.localizedCaseInsensitiveContains(needle) }) {
            hit = (t, f)
            return false
        }
        return true
    }
    return hit
}

func post(_ type: CGEventType, _ p: CGPoint) {
    CGEvent(mouseEventSource: nil, mouseType: type, mouseCursorPosition: p, mouseButton: .left)?.post(tap: .cghidEventTap)
}

func click(_ p: CGPoint) {
    post(.mouseMoved, p)
    usleep(150_000)
    post(.leftMouseDown, p)
    usleep(80_000)
    post(.leftMouseUp, p)
}

func drag(_ a: CGPoint, _ b: CGPoint) {
    post(.mouseMoved, a)
    usleep(200_000)
    post(.leftMouseDown, a)
    usleep(150_000)
    for i in 1...30 {
        let t = CGFloat(i) / 30
        post(.leftMouseDragged, CGPoint(x: a.x + (b.x - a.x) * t, y: a.y + (b.y - a.y) * t))
        usleep(25_000)
    }
    usleep(150_000)
    post(.leftMouseUp, b)
}

let a = CommandLine.arguments
func fail(_ m: String) -> Never { FileHandle.standardError.write((m + "\n").data(using: .utf8)!); exit(1) }
guard a.count >= 2 else { fail("usage: ui trusted|tree|find|click|drag …") }
switch a[1] {
case "trusted":
    let ok = AXIsProcessTrusted()
    print("accessibility trusted: \(ok)")
    exit(ok ? 0 : 1)
case "tree":
    guard a.count == 3, let pid = pid_t(a[2]) else { fail("ui tree <pid>") }
    _ = walk(AXUIElementCreateApplication(pid)) { e, depth in
        let f = frame(e).map { "\(Int($0.minX)) \(Int($0.minY)) \(Int($0.width)) \(Int($0.height))" } ?? "-"
        print(String(repeating: "  ", count: depth) + "\(attribute(e, "AXRole") as? String ?? "?") \(text(e)) [\(f)]")
        return true
    }
case "find", "click":
    guard a.count == 4, let pid = pid_t(a[2]) else { fail("ui \(a[1]) <pid> <text>") }
    guard let (label, f) = find(pid, a[3]) else { fail("no element with “\(a[3])”") }
    print("\(Int(f.minX)) \(Int(f.minY)) \(Int(f.width)) \(Int(f.height))")
    if a[1] == "click" {
        click(CGPoint(x: f.midX, y: f.midY))
        FileHandle.standardError.write("clicked “\(label)”\n".data(using: .utf8)!)
    }
case "drag":
    guard a.count == 6, let x1 = Double(a[2]), let y1 = Double(a[3]), let x2 = Double(a[4]), let y2 = Double(a[5]) else { fail("ui drag x1 y1 x2 y2") }
    drag(CGPoint(x: x1, y: y1), CGPoint(x: x2, y: y2))
default:
    fail("unknown command \(a[1])")
}
