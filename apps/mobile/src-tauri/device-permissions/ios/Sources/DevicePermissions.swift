import AVFoundation
import Speech
import Tauri
import UIKit

private struct DictationArgs: Decodable { let locale: String? }

class DevicePermissionsPlugin: Plugin {
    private var pending: Invoke?
    private var alert: UIAlertController?
    private var engine: AVAudioEngine?
    private var task: SFSpeechRecognitionTask?
    private var request: SFSpeechAudioBufferRecognitionRequest?
    private var transcript = ""

    @objc public func dictate(_ invoke: Invoke) {
        DispatchQueue.main.async {
            guard self.pending == nil else { invoke.reject("语音输入进行中"); return }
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
