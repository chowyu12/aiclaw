// Loaded by AIClaw itself. ScreenCaptureKit and AX see the host's code identity.
import AppKit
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

private struct Bound {
    let app: String
    let process: ProcessIdentity
    let mapping: Mapping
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
    if op == 1 {
        guard let app = Apps.find(text), app.processIdentifier != getpid(),
              let process = ProcessIdentity.of(app.processIdentifier),
              let frame = snapshot(process.pid), frame.jpeg.count < Int(capacity) - 32,
              ProcessIdentity.of(process.pid) == process else { return -2 }
        lock.lock(); defer { lock.unlock() }
        guard generation == epoch else { return -3 }
        last = Bound(app: text, process: process, mapping: frame.mapping)
        // Include the process incarnation in the frame identity checked by the host.
        let identity = [Int64(process.pid), Int64(process.startSec), Int64(process.startUsec)]
        identity.withUnsafeBytes { output.update(from: $0.bindMemory(to: UInt8.self).baseAddress!, count: 24) }
        frame.jpeg.copyBytes(to: output + 24, count: frame.jpeg.count)
        return Int32(frame.jpeg.count + 24)
    }
    guard op == 2, let bound = previous, ProcessIdentity.of(bound.process.pid) == bound.process,
          Apps.find(bound.app)?.processIdentifier == bound.process.pid else { return -3 }
    var parser = LineParser(width: bound.mapping.shotW, height: bound.mapping.shotH)
    let parsed = parser.feed(text + "\n")
    guard parsed.count == 1, let command = parsed[0].command else { return -4 }
    let executor = Executor(mode: .background, targetApp: bound.app)
    executor.boundTarget = { bound.process }
    defer { _ = executor.releaseAll() }
    lock.lock()
    let current = generation == epoch
    lock.unlock()
    guard current else { return -3 }
    return executor.execute(command, mapping: bound.mapping).ok ? 0 : -4
}
