import UIKit
import UniformTypeIdentifiers

final class ShareController: UIViewController {
    private var started = false

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        guard !started else { return }
        started = true
        Task {
            let manager = FileManager.default
            let id = UUID().uuidString.lowercased()
            var stage: URL?
            do {
                guard let group = manager.containerURL(forSecurityApplicationGroupIdentifier: "group.com.aiclaw.mobile") else {
                    throw CocoaError(.fileNoSuchFile)
                }
                let root = group.appendingPathComponent("share-inbox")
                let temp = root.appendingPathComponent("." + id)
                stage = temp
                try manager.createDirectory(at: temp, withIntermediateDirectories: true)
                let providers = (extensionContext?.inputItems as? [NSExtensionItem] ?? []).flatMap { $0.attachments ?? [] }
                var texts = [String](), files = [[String: String]]()
                for provider in providers {
                    let types = provider.registeredTypeIdentifiers.compactMap { UTType($0) }
                    if let type = types.first(where: { $0.conforms(to: .data) && !$0.conforms(to: .url) &&
                        (!$0.conforms(to: .plainText) || provider.suggestedName != nil) }) ?? types.first(where: { $0 == .fileURL }) {
                        guard files.count < 32 else { throw CocoaError(.fileReadTooLarge) }
                        let target = temp.appendingPathComponent(String(files.count))
                        let suggestedName = provider.suggestedName
                        let copied: [String:String] = try await withCheckedThrowingContinuation { continuation in
                            // An item-provider URL is valid only inside the provider callback.
                            @Sendable func copy(_ url: URL?, _ error: Error?) {
                                do {
                                    guard let url = url, url.isFileURL else { throw error ?? CocoaError(.fileNoSuchFile) }
                                    let scoped = type == .fileURL
                                    if scoped && !url.startAccessingSecurityScopedResource() { throw CocoaError(.fileReadNoPermission) }
                                    defer { if scoped { url.stopAccessingSecurityScopedResource() } }
                                    let name = suggestedName.map { ($0 as NSString).lastPathComponent } ?? url.lastPathComponent
                                    let ext = url.pathExtension.isEmpty ? type.preferredFilenameExtension : url.pathExtension
                                    let leaf = (name as NSString).pathExtension.isEmpty && ext != nil ? name + "." + ext! : name
                                    let mime = UTType(filenameExtension:(leaf as NSString).pathExtension)?.preferredMIMEType ?? type.preferredMIMEType ?? "application/octet-stream"
                                    let size = try url.resourceValues(forKeys: [.fileSizeKey, .isRegularFileKey])
                                    let limit = (mime.hasPrefix("image/") ? 32 : 25) * 1024 * 1024
                                    guard size.isRegularFile == true, let count = size.fileSize, (1...limit).contains(count)
                                        else { throw CocoaError(.fileReadTooLarge) }
                                    try FileManager.default.copyItem(at: url, to: target)
                                    continuation.resume(returning: ["name":leaf, "type":mime])
                                } catch { continuation.resume(throwing: error) }
                            }
                            if type == .fileURL {
                                provider.loadItem(forTypeIdentifier:type.identifier, options:nil) { item,error in copy(item as? URL,error) }
                            } else {
                                provider.loadFileRepresentation(forTypeIdentifier:type.identifier, completionHandler:copy)
                            }
                        }
                        files.append(copied)
                    } else if let type = types.first(where: { $0.conforms(to: .url) || $0.conforms(to: .text) }) {
                        let text: String = try await withCheckedThrowingContinuation { continuation in
                            provider.loadItem(forTypeIdentifier: type.identifier, options: nil) { item, error in
                                if let url = item as? URL, !url.isFileURL { continuation.resume(returning: url.absoluteString) }
                                else if let value = item as? String { continuation.resume(returning: value) }
                                else { continuation.resume(throwing: error ?? CocoaError(.fileReadUnsupportedScheme)) }
                            }
                        }
                        texts.append(text)
                    } else { throw CocoaError(.fileReadUnknown) }
                }
                guard !texts.isEmpty || !files.isEmpty else { throw CocoaError(.fileNoSuchFile) }
                let data = try JSONSerialization.data(withJSONObject: ["id":id, "text":texts.joined(separator:"\n"), "files":files])
                try data.write(to: temp.appendingPathComponent("manifest.json"))
                try manager.moveItem(at: temp, to: root.appendingPathComponent(id))
                let zh = Locale.preferredLanguages.first?.hasPrefix("zh") == true
                let notice = UIAlertController(title: "AIClaw", message: zh ? "打开 AIClaw，选择要接收分享的对话。" : "Open AIClaw and choose a chat for these items.", preferredStyle: .alert)
                notice.addAction(UIAlertAction(title: zh ? "完成" : "Done", style: .default) { _ in
                    self.extensionContext?.completeRequest(returningItems: nil)
                })
                present(notice, animated:true)
            } catch {
                if let stage = stage { try? manager.removeItem(at: stage) }
                extensionContext?.cancelRequest(withError: error)
            }
        }
    }
}
