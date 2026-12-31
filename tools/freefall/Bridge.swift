// Loaded by AIClaw itself. ScreenCaptureKit and AX see the host's code identity.
import AppKit
import CryptoKit
import FreefallCore
import FreefallClient

private final class Shot: @unchecked Sendable {
    let ready = DispatchSemaphore(value: 0)
    private let lock = NSLock()
    private var frame: CapturedFrame?
    func receive(_ value: CapturedFrame) {
        lock.lock(); defer { lock.unlock() }
        if frame == nil { frame = value; ready.signal() }
    }
    func take() -> CapturedFrame? {
        lock.lock(); defer { lock.unlock() }
        return frame
    }
}

// Called on a dedicated blocking thread. Never block the application's main run loop.
private func snapshot(_ pid: pid_t) -> CapturedFrame? {
    var options = CaptureOptions()
    options.mode = .app
    options.targetApp = String(pid)
    options.targetWait = 1
    let shot = Shot()
    let capture = ScreenCapturer(options: options, clock: SessionClock(), onFrame: shot.receive)
    capture.onError = { _ in shot.ready.signal() }
    let start = Task {
        do { try await capture.start() } catch { shot.ready.signal() }
    }
    defer { start.cancel(); capture.stop() }
    guard shot.ready.wait(timeout: .now() + 6) == .success else { return nil }
    return shot.take()
}

// Only a delegated, approved capture includes a bounded view of the target's AX tree.
// Never serialize raw nodes, editable values, URLs or document metadata.
private func attribute(_ element: AXUIElement, _ key: String) -> CFTypeRef? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, key as CFString, &value) == .success else { return nil }
    return value
}

// Local-only evidence. Rust removes these digests before constructing Brain
// frames or model deltas. A missing title makes absence inconclusive.
private func digest(_ text: String) -> String {
    Data(SHA256.hash(data: Data(text.utf8))).base64EncodedString()
}

private func windowNames(_ app: NSRunningApplication) -> [String]? {
    let root = AXUIElementCreateApplication(app.processIdentifier)
    guard let windows = attribute(root, "AXWindows") as? [AXUIElement],
          !windows.isEmpty, windows.count <= 32 else { return nil }
    var names: [String] = []
    for window in windows {
        guard let title = attribute(window, "AXTitle") as? String, !title.isEmpty else { return nil }
        names.append(digest(title))
    }
    return names.sorted()
}

private func controls(_ app: NSRunningApplication, _ mapping: Mapping, _ focused: AXNode?) -> Data? {
    let table = ElementReader.table(of: app, mapping: mapping, limit: 80) { snap, info in
        snap.pid == app.processIdentifier && info.w > 0 && info.h > 0 &&
        info.x >= 0 && info.y >= 0 && info.x + info.w <= mapping.shotW &&
        info.y + info.h <= mapping.shotH
    }
    var rows: [[String: Any]] = table.entries.compactMap { entry in
        let e = entry.info
        guard let n = e.n else { return nil }
        var row: [String: Any] = ["n": n, "role": e.role, "x": e.x, "y": e.y,
                                  "w": e.w, "h": e.h, "enabled": entry.snapshot.enabled,
                                  "clickable": entry.actionable && entry.snapshot.enabled]
        if e.role != "AXSecureTextField" && entry.ref.subrole != "AXSecureTextField" {
            if entry.ref.isText {
                row["focused"] = focused.map { CFEqual($0.element, entry.ref.element) } ?? false
            }
            if row["focused"] as? Bool == true,
               let text = attribute(entry.ref.element, "AXValue") as? String, text.utf8.count <= 4096 {
                row["_inputHash"] = digest(text)
            }
            if ["AXSwitch", "AXCheckBox", "AXRadioButton", "AXTab", "AXButton"].contains(e.role) {
                if let selected = attribute(entry.ref.element, "AXSelected") as? Bool {
                    row["selected"] = selected
                }
                if let value = attribute(entry.ref.element, "AXValue") as? NSNumber,
                   value == 0 || value == 1 { row["checked"] = value.boolValue }
            }
            if e.role == "AXPopUpButton", let value = attribute(entry.ref.element, "AXValue") as? String {
                row["_choiceHash"] = digest(value)
            }
            if let name = [e.title, e.label, e.placeholder].compactMap({ $0 }).first(where: { !$0.isEmpty }) {
                row["title"] = String(name.prefix(96))
            }
            if e.role == "AXStaticText" || e.role == "AXCheckBox" || e.role == "AXRadioButton",
               let value = e.value { row["value"] = String(value.prefix(96)) }
        } else {
            row["clickable"] = false
        }
        return row
    }
    if !rows.isEmpty, let names = windowNames(app) { rows[0]["_windows"] = names }
    return try? JSONSerialization.data(withJSONObject: rows, options: [.sortedKeys])
}

private struct Bound {
    let app: String
    let process: ProcessIdentity
    let mapping: Mapping
    let focus: AXNode?
}

// Only one approved command can consume the last private capture.
private let lock = NSLock()
private var last: Bound?
private var generation: UInt64 = 0

@_cdecl("aiclaw_freefall_v1")
public func request(_ op: Int32, _ argument: UnsafePointer<CChar>, _ output: UnsafeMutablePointer<UInt8>, _ capacity: Int32) -> Int32 {
    // Only the user's explicit setup action can trigger a permission prompt.
    if op == 4 {
        if !AXIsProcessTrusted() {
            let key = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
            _ = AXIsProcessTrustedWithOptions([key: true] as CFDictionary)
        } else if !CGPreflightScreenCaptureAccess() {
            _ = CGRequestScreenCaptureAccess()
        }
        return 0
    }
    if op == 0 {
        return (AXIsProcessTrusted() ? 1 : 0) | (CGPreflightScreenCaptureAccess() ? 2 : 0)
    }
    lock.lock()
    let previous = last
    last = nil
    if op == 3 { generation &+= 1 }
    let epoch = generation
    lock.unlock()
    if op == 3 { return 0 }
    let text = String(cString: argument)
    guard !Thread.isMainThread, AXIsProcessTrusted(), CGPreflightScreenCaptureAccess() else { return -1 }
    if op == 1 || op == 5 {
        guard let app = Apps.find(text), app.processIdentifier != getpid(),
              let process = ProcessIdentity.of(app.processIdentifier),
              let frame = snapshot(process.pid), frame.jpeg.count < Int(capacity) - 32,
              ProcessIdentity.of(process.pid) == process else { return -2 }
        let focused = AXNode.application(pid: process.pid).focused
        let ax = op == 5 ? controls(app, frame.mapping, focused) : nil
        if op == 5 && ax == nil { return -2 }
        guard frame.jpeg.count + (ax?.count ?? 0) + 28 <= Int(capacity),
              ProcessIdentity.of(process.pid) == process else { return -2 }
        lock.lock(); defer { lock.unlock() }
        guard generation == epoch else { return -3 }
        last = Bound(app: text, process: process, mapping: frame.mapping, focus: focused)
        // Include the process incarnation in the frame identity checked by the host.
        let identity = [Int64(process.pid), Int64(process.startSec), Int64(process.startUsec)]
        identity.withUnsafeBytes { output.update(from: $0.bindMemory(to: UInt8.self).baseAddress!, count: 24) }
        var offset = 24
        if let ax {
            withUnsafeBytes(of: UInt32(ax.count).littleEndian) {
                output.advanced(by: 24).update(from: $0.bindMemory(to: UInt8.self).baseAddress!, count: 4)
            }
            ax.copyBytes(to: output + 28, count: ax.count)
            offset = 28 + ax.count
        }
        frame.jpeg.copyBytes(to: output + offset, count: frame.jpeg.count)
        return Int32(frame.jpeg.count + offset)
    }
    guard op == 2, let bound = previous, ProcessIdentity.of(bound.process.pid) == bound.process,
          Apps.find(bound.app)?.processIdentifier == bound.process.pid else { return -3 }
    var parser = LineParser(width: bound.mapping.shotW, height: bound.mapping.shotH)
    let parsed = parser.feed(text + "\n")
    guard parsed.count == 1, let command = parsed[0].command else { return -4 }
    if case .type = command {
        guard let expected = bound.focus, let current = AXNode.application(pid: bound.process.pid).focused,
              current.pid == bound.process.pid, current.isText, !current.isSecure,
              current.enabled, CFEqual(expected.element, current.element) else { return -4 }
    }
    let executor = Executor(mode: .background, targetApp: bound.app)
    executor.boundTarget = { bound.process }
    defer { _ = executor.releaseAll() }
    lock.lock()
    let current = generation == epoch
    lock.unlock()
    guard current else { return -3 }
    return executor.execute(command, mapping: bound.mapping).ok ? 0 : -4
}
