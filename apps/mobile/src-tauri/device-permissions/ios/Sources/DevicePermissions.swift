import AVFoundation
import Speech
import Tauri
import UIKit

private struct DictationArgs: Decodable { let locale: String? }

private struct ShareArgs: Decodable { let id: String; let index: Int? }

class DevicePermissionsPlugin: Plugin {
    private func shareRoot() throws -> URL {
        guard let group = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: "group.com.aiclaw.mobile")
            else { throw CocoaError(.fileNoSuchFile) }
        return group.appendingPathComponent("share-inbox")
    }
    private func envelope(_ args: ShareArgs) throws -> URL {
        guard UUID(uuidString: args.id)?.uuidString.lowercased() == args.id else { throw CocoaError(.fileReadInvalidFileName) }
        return try shareRoot().appendingPathComponent(args.id)
    }
    @objc public func inbox(_ invoke: Invoke) {
        do {
            let root = try shareRoot()
            guard FileManager.default.fileExists(atPath: root.path) else { invoke.resolve(); return }
            let entries = try FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: [.creationDateKey], options:.skipsHiddenFiles)
            guard let dir = entries.sorted(by: { lhs, rhs in
                ((try? lhs.resourceValues(forKeys:[.creationDateKey]).creationDate) ?? .distantPast) <
                ((try? rhs.resourceValues(forKeys:[.creationDateKey]).creationDate) ?? .distantPast)
            }).first else { invoke.resolve(); return }
            invoke.resolve(["manifest":try String(contentsOf: dir.appendingPathComponent("manifest.json"), encoding:.utf8)])
        } catch { invoke.reject(error.localizedDescription) }
    }
    @objc public func sharedfile(_ invoke: Invoke) {
        do {
            let args = try invoke.parseArgs(ShareArgs.self)
            guard let index = args.index, (0..<32).contains(index) else { throw CocoaError(.fileReadInvalidFileName) }
            let file = try envelope(args).appendingPathComponent(String(index))
            invoke.resolve(["encoded":try Data(contentsOf:file).base64EncodedString()])
        } catch { invoke.reject(error.localizedDescription) }
    }
    @objc public func ackshare(_ invoke: Invoke) {
        do {
            let dir = try envelope(invoke.parseArgs(ShareArgs.self))
            if FileManager.default.fileExists(atPath: dir.path) { try FileManager.default.removeItem(at:dir) }
            invoke.resolve()
        } catch { invoke.reject(error.localizedDescription) }
    }

    private var pending: Invoke?
    private var alert: UIAlertController?
    private var engine: AVAudioEngine?
    private var task: SFSpeechRecognitionTask?
    private var request: SFSpeechAudioBufferRecognitionRequest?
    private var transcript = ""
    private var recordingCall: Invoke?
    private var recordingAlert: UIAlertController?
    private var recorder: AVAudioRecorder?
    private var recordingURL: URL?

    @objc public func record(_ invoke: Invoke) {
        DispatchQueue.main.async {
            guard self.pending == nil, self.recordingCall == nil else {
                invoke.reject("录音进行中"); return
            }
            self.recordingCall = invoke
            AVAudioSession.sharedInstance().requestRecordPermission { allowed in
                DispatchQueue.main.async {
                    guard self.recordingCall === invoke else { return }
                    guard allowed else {
                        self.finishRecording(keep: false, error: "未获得麦克风权限，可在系统设置中允许")
                        return
                    }
                    self.beginRecording(invoke)
                }
            }
        }
    }

    private func beginRecording(_ invoke: Invoke) {
        guard UIApplication.shared.applicationState == .active,
              let controller = manager.viewController, controller.viewIfLoaded?.window != nil,
              controller.presentedViewController == nil else {
            finishRecording(keep: false)
            return
        }
        let session = AVAudioSession.sharedInstance()
        let file = FileManager.default.temporaryDirectory.appendingPathComponent("voice-\(UUID().uuidString).m4a")
        recordingURL = file
        do {
            try session.setCategory(.record, mode: .measurement)
            try session.setActive(true)
            let capture = try AVAudioRecorder(url: file, settings: [
                AVFormatIDKey: Int(kAudioFormatMPEG4AAC),
                AVSampleRateKey: 16000,
                AVNumberOfChannelsKey: 1,
                AVEncoderBitRateKey: 48000,
            ])
            recorder = capture
            guard capture.record() else {
                finishRecording(keep: false, error: "无法启动麦克风")
                return
            }
        } catch {
            finishRecording(keep: false, error: "无法启动麦克风")
            return
        }
        let args = try? invoke.parseArgs(DictationArgs.self)
        let zh = (args?.locale ?? Locale.current.identifier).hasPrefix("zh")
        let dialog = UIAlertController(
            title: zh ? "录音" : "Record audio",
            message: zh ? "完成后将录音发送给已配置的听写模型，转写结果填入草稿。" : "Finish to send the recording to the configured transcription model and fill the draft.",
            preferredStyle: .alert
        )
        dialog.addAction(UIAlertAction(title: zh ? "取消" : "Cancel", style: .cancel) { _ in
            self.finishRecording(keep: false)
        })
        dialog.addAction(UIAlertAction(title: zh ? "完成" : "Done", style: .default) { _ in
            self.finishRecording(keep: true)
        })
        recordingAlert = dialog
        NotificationCenter.default.addObserver(self, selector: #selector(cancelRecording), name: UIApplication.willResignActiveNotification, object: nil)
        controller.present(dialog, animated: true)
        DispatchQueue.main.asyncAfter(deadline: .now() + 60) {
            if self.recordingCall === invoke { self.finishRecording(keep: true) }
        }
    }

    @objc private func cancelRecording() { finishRecording(keep: false) }

    private func finishRecording(keep: Bool, error: String? = nil) {
        guard let invoke = recordingCall else { return }
        recordingCall = nil
        NotificationCenter.default.removeObserver(self, name: UIApplication.willResignActiveNotification, object: nil)
        let duration = recorder?.currentTime ?? 0
        recorder?.stop()
        recorder = nil
        recordingAlert?.dismiss(animated: true)
        recordingAlert = nil
        let file = recordingURL
        recordingURL = nil
        if let file = file {
            try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
            defer { try? FileManager.default.removeItem(at: file) }
            if let error = error { invoke.reject(error); return }
            if !keep { invoke.resolve(); return }
            let size = try? file.resourceValues(forKeys: [.fileSizeKey]).fileSize
            guard duration > 0, let size = size, (1...2 * 1024 * 1024).contains(size),
                  let bytes = try? Data(contentsOf: file) else {
                invoke.reject("录音为空或超过大小限制"); return
            }
            invoke.resolve(["encoded": bytes.base64EncodedString()])
        } else if let error = error {
            invoke.reject(error)
        } else {
            invoke.resolve()
        }
    }

    @objc public func dictate(_ invoke: Invoke) {
        DispatchQueue.main.async {
            guard self.pending == nil, self.recordingCall == nil else { invoke.reject("语音输入进行中"); return }
            let args = try? invoke.parseArgs(DictationArgs.self)
            let locale = args?.locale.map { Locale(identifier: $0) } ?? Locale.current
            self.pending = invoke
            AVAudioSession.sharedInstance().requestRecordPermission { allowed in
                DispatchQueue.main.async {
                    guard allowed else { self.finish(error: "未获得麦克风权限，可在系统设置中允许"); return }
                    SFSpeechRecognizer.requestAuthorization { state in
                        DispatchQueue.main.async {
                            guard state == .authorized else { self.finish(error: "未获得语音识别权限"); return }
                            self.begin(locale: locale)
                        }
                    }
                }
            }
        }
    }

    private func begin(locale: Locale) {
        guard let recognizer = SFSpeechRecognizer(locale: locale), recognizer.isAvailable,
              let controller = manager.viewController, controller.viewIfLoaded?.window != nil,
              UIApplication.shared.applicationState == .active else {
            finish(error: "语音识别当前不可用"); return
        }
        let audio = AVAudioSession.sharedInstance()
        let engine = AVAudioEngine()
        let buffer = SFSpeechAudioBufferRecognitionRequest()
        let format = engine.inputNode.outputFormat(forBus: 0)
        guard format.sampleRate > 0, format.channelCount > 0 else { finish(error: "麦克风不可用"); return }
        do {
            try audio.setCategory(.record, mode: .measurement)
            try audio.setActive(true)
            buffer.shouldReportPartialResults = true
            engine.inputNode.installTap(onBus: 0, bufferSize: 1024, format: nil) { chunk, _ in buffer.append(chunk) }
            self.engine = engine
            self.request = buffer
            try engine.start()
        } catch { finish(error: "无法启动麦克风"); return }
        let chinese = locale.identifier.hasPrefix("zh")
        let dialog = UIAlertController(title: chinese ? "语音输入" : "Voice input", message: chinese ? "请说话…" : "Speak now…", preferredStyle: .alert)
        dialog.addAction(UIAlertAction(title: chinese ? "取消" : "Cancel", style: .cancel) { _ in self.finish(text: "") })
        dialog.addAction(UIAlertAction(title: chinese ? "完成" : "Done", style: .default) { _ in
            self.engine?.stop()
            buffer.endAudio()
            DispatchQueue.main.asyncAfter(deadline: .now() + 2) {
                if self.request === buffer { self.finish(text: self.transcript) }
            }
        })
        self.alert = dialog
        controller.present(dialog, animated: true)
        NotificationCenter.default.addObserver(self, selector: #selector(interrupted), name: UIApplication.didEnterBackgroundNotification, object: nil)
        task = recognizer.recognitionTask(with: buffer) { result, error in
            DispatchQueue.main.async {
                guard self.request === buffer else { return }
                if let result = result {
                    self.transcript = result.bestTranscription.formattedString
                    dialog.message = self.transcript
                    if result.isFinal { self.finish(text: self.transcript); return }
                }
                if error != nil {
                    if self.transcript.isEmpty { self.finish(error: "未能识别语音，请重试") }
                    else { self.finish(text: self.transcript) }
                }
            }
        }
    }

    @objc private func interrupted() { finish(text: "") }

    private func finish(text: String = "", error: String? = nil) {
        guard let invoke = pending else { return }
        pending = nil
        NotificationCenter.default.removeObserver(self, name: UIApplication.didEnterBackgroundNotification, object: nil)
        if let engine = engine {
            engine.stop()
            engine.inputNode.removeTap(onBus: 0)
            try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        }
        engine = nil
        request = nil
        task?.cancel()
        task = nil
        alert?.dismiss(animated: true)
        alert = nil
        transcript = ""
        if let error = error { invoke.reject(error) }
        else { invoke.resolve(["text": text]) }
    }
}

@_cdecl("init_plugin_device_permissions")
public func initPlugin() -> Plugin { DevicePermissionsPlugin() }
