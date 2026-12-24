// Run only against upstream's disposable FixtureApp with an empty search field.
import AppKit
typealias Request = @convention(c) (Int32, UnsafePointer<CChar>, UnsafeMutablePointer<UInt8>, Int32) -> Int32
let application = NSApplication.shared
DispatchQueue.global().async {
    guard let lib = dlopen(CommandLine.arguments[1], RTLD_NOW),
          let symbol = dlsym(lib, "aiclaw_freefall_v1") else { exit(1) }
    let call = unsafeBitCast(symbol, to: Request.self)
    var bytes = [UInt8](repeating: 0, count: 16 << 20)
    func run(_ op: Int32, _ arg: String = "") -> Int32 {
        let n = call(op, arg, &bytes, 16 << 20)
        print(op, arg, n)
        return n
    }
    guard run(0) == 3 else { exit(2) }
    // Let the newly launched fixture settle before testing stable-frame replay.
    guard run(1, "FixtureApp") > 24, run(3) == 0 else { exit(3) }
    Thread.sleep(forTimeInterval: 0.25)
    for line in ["click 184 105", "type \"AIClaw-Embedded\"", "click 378 105"] {
        let n = run(1, "FixtureApp")
        guard n > 24 else { exit(3) }
        let frame = Array(bytes.prefix(Int(n)))
        guard run(3) == 0, run(2, line) < 0, run(1, "FixtureApp") == n,
              frame.elementsEqual(bytes.prefix(Int(n))), run(2, line) == 0,
              run(2, line) < 0 else { exit(4) }
        Thread.sleep(forTimeInterval: 0.25)
    }
    exit(0)
}
application.run()
