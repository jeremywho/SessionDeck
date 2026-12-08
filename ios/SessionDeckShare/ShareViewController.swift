import UIKit
import UniformTypeIdentifiers

/// Share Sheet extension for Session Deck: stages shared PDFs, images, URLs, and text into the
/// shared App Group container and hands off straight to Session Deck (which targets the most recent session).
final class ShareViewController: UIViewController {
    private let card = UIView()
    private let spinner = UIActivityIndicatorView(style: .medium)
    private let titleLabel = UILabel()
    private let detailLabel = UILabel()
    private let doneButton = UIButton(type: .system)
    private var started = false

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = UIColor.black.withAlphaComponent(0.45)

        card.translatesAutoresizingMaskIntoConstraints = false
        card.backgroundColor = UIColor(red: 0.110, green: 0.118, blue: 0.133, alpha: 1)
        card.layer.cornerRadius = 16
        card.layer.borderWidth = 1
        card.layer.borderColor = UIColor(white: 1, alpha: 0.12).cgColor
        view.addSubview(card)

        spinner.color = .white
        spinner.startAnimating()

        titleLabel.font = .preferredFont(forTextStyle: .headline)
        titleLabel.textColor = .white
        titleLabel.textAlignment = .center
        titleLabel.numberOfLines = 2
        titleLabel.text = "Sending to Session Deck…"

        detailLabel.font = .preferredFont(forTextStyle: .footnote)
        detailLabel.textColor = UIColor(white: 0.72, alpha: 1)
        detailLabel.textAlignment = .center
        detailLabel.numberOfLines = 3
        detailLabel.isHidden = true

        var config = UIButton.Configuration.filled()
        config.title = "Done"
        config.cornerStyle = .medium
        doneButton.configuration = config
        doneButton.isHidden = true
        doneButton.addTarget(self, action: #selector(closeExtension), for: .touchUpInside)

        let stack = UIStackView(arrangedSubviews: [spinner, titleLabel, detailLabel, doneButton])
        stack.translatesAutoresizingMaskIntoConstraints = false
        stack.axis = .vertical
        stack.alignment = .center
        stack.spacing = 12
        card.addSubview(stack)

        NSLayoutConstraint.activate([
            card.centerXAnchor.constraint(equalTo: view.centerXAnchor),
            card.centerYAnchor.constraint(equalTo: view.centerYAnchor),
            card.widthAnchor.constraint(lessThanOrEqualToConstant: 300),
            card.leadingAnchor.constraint(greaterThanOrEqualTo: view.leadingAnchor, constant: 24),
            card.trailingAnchor.constraint(lessThanOrEqualTo: view.trailingAnchor, constant: -24),
            stack.topAnchor.constraint(equalTo: card.topAnchor, constant: 24),
            stack.bottomAnchor.constraint(equalTo: card.bottomAnchor, constant: -24),
            stack.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: 20),
            stack.trailingAnchor.constraint(equalTo: card.trailingAnchor, constant: -20),
        ])
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        guard !started else { return }
        started = true
        Task { await handleShare() }
    }

    @objc private func closeExtension() {
        extensionContext?.completeRequest(returningItems: nil)
    }

    private func showFallback(title: String, detail: String) {
        spinner.stopAnimating()
        spinner.isHidden = true
        titleLabel.text = title
        detailLabel.text = detail
        detailLabel.isHidden = false
        doneButton.isHidden = false
    }

    private func handleShare() async {
        let items = (extensionContext?.inputItems as? [NSExtensionItem]) ?? []
        var textParts: [String] = []
        var files: [(name: String, mediaType: String, data: Data)] = []

        for item in items {
            let providers = item.attachments ?? []
            for provider in providers {
                if provider.hasItemConformingToTypeIdentifier(UTType.pdf.identifier) {
                    if let pdf = await loadPDF(from: provider) {
                        files.append(pdf)
                        continue
                    }
                }
                if provider.hasItemConformingToTypeIdentifier(UTType.image.identifier) {
                    if let image = await loadImage(from: provider) {
                        files.append(image)
                        continue
                    }
                }
                if provider.hasItemConformingToTypeIdentifier(UTType.fileURL.identifier) {
                    if let file = await loadFileURL(from: provider) {
                        files.append(file)
                        continue
                    }
                }
                if provider.hasItemConformingToTypeIdentifier(UTType.url.identifier) {
                    if let url = await loadWebURL(from: provider) {
                        if !textParts.contains(url) { textParts.append(url) }
                        continue
                    }
                }
                if provider.hasItemConformingToTypeIdentifier(UTType.plainText.identifier) {
                    if let text = await loadText(from: provider), !text.isEmpty {
                        if !textParts.contains(text) { textParts.append(text) }
                    }
                }
            }
        }

        let combinedText = textParts.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !combinedText.isEmpty || !files.isEmpty else {
            showFallback(title: "Nothing to share", detail: "Session Deck supports PDFs, images, links, and text.")
            return
        }

        guard let urlStr = RelaySecrets.url, let token = RelaySecrets.key, !token.isEmpty,
              let baseURL = URL(string: urlStr) else {
            showFallback(title: "Not configured", detail: "This build has no relay URL configured for Share Sheet.")
            return
        }

        do {
            let id = try await SharedInbox.stageRemote(baseURL: baseURL, token: token, text: combinedText, files: files)
            if let url = SharedInbox.shareURL(id: id) {
                let opened = await openContainingApp(url: url)
                if opened {
                    extensionContext?.completeRequest(returningItems: nil)
                    return
                }
            }
            showFallback(title: "Ready in Session Deck", detail: "Open Session Deck to attach this to your most recent session.")
        } catch {
            showFallback(title: "Could not share", detail: error.localizedDescription)
        }
    }

    private func loadPDF(from provider: NSItemProvider) async -> (name: String, mediaType: String, data: Data)? {
        if let file = await loadFileCopy(from: provider, typeIdentifier: UTType.pdf.identifier) {
            let name = file.name.lowercased().hasSuffix(".pdf") ? file.name : "\(file.name).pdf"
            return (name, "application/pdf", file.data)
        }
        if let data = await loadData(from: provider, typeIdentifier: UTType.pdf.identifier), !data.isEmpty {
            let suggested = provider.suggestedName ?? "shared.pdf"
            let name = suggested.lowercased().hasSuffix(".pdf") ? suggested : "\(suggested).pdf"
            return (name, "application/pdf", data)
        }
        return nil
    }

    private func loadImage(from provider: NSItemProvider) async -> (name: String, mediaType: String, data: Data)? {
        let raw: (name: String, data: Data)?
        if let file = await loadFileCopy(from: provider, typeIdentifier: UTType.image.identifier) {
            raw = file
        } else if let data = await loadData(from: provider, typeIdentifier: UTType.image.identifier) {
            raw = (provider.suggestedName ?? "image.jpg", data)
        } else {
            raw = nil
        }
        guard let raw, !raw.data.isEmpty else { return nil }
        return normalizedImage(name: raw.name, data: raw.data)
    }

    private func loadFileURL(from provider: NSItemProvider) async -> (name: String, mediaType: String, data: Data)? {
        guard let url = await loadItem(from: provider, typeIdentifier: UTType.fileURL.identifier) as? URL, url.isFileURL else { return nil }
        let accessed = url.startAccessingSecurityScopedResource()
        defer { if accessed { url.stopAccessingSecurityScopedResource() } }
        guard let data = try? Data(contentsOf: url), !data.isEmpty, data.count <= SharedInbox.maxFileBytes else { return nil }
        let name = url.lastPathComponent
        let ext = url.pathExtension.lowercased()
        if ext == "pdf" || data.starts(with: Data("%PDF-".utf8)) {
            return (name.lowercased().hasSuffix(".pdf") ? name : "\(name).pdf", "application/pdf", data)
        }
        if ["png", "jpg", "jpeg", "gif", "webp", "heic", "heif", "tiff", "tif", "bmp"].contains(ext) {
            return normalizedImage(name: name, data: data)
        }
        return nil
    }

    private func normalizedImage(name: String, data: Data) -> (name: String, mediaType: String, data: Data)? {
        if data.starts(with: [0x89, 0x50, 0x4E, 0x47]) { return (name, "image/png", data) }
        if data.starts(with: [0xFF, 0xD8, 0xFF]) { return (name, "image/jpeg", data) }
        if data.starts(with: [0x47, 0x49, 0x46, 0x38]) { return (name, "image/gif", data) }
        if data.count >= 12, data[0..<4] == Data("RIFF".utf8), data[8..<12] == Data("WEBP".utf8) { return (name, "image/webp", data) }
        if let image = UIImage(data: data), let jpeg = image.jpegData(compressionQuality: 0.9) {
            let stem = (name as NSString).deletingPathExtension
            return ("\(stem.isEmpty ? "image" : stem).jpg", "image/jpeg", jpeg)
        }
        return nil
    }

    private func loadWebURL(from provider: NSItemProvider) async -> String? {
        guard let item = await loadItem(from: provider, typeIdentifier: UTType.url.identifier) else { return nil }
        if let url = item as? URL, !url.isFileURL { return url.absoluteString }
        if let data = item as? Data, let text = String(data: data, encoding: .utf8), let url = URL(string: text), !url.isFileURL {
            return url.absoluteString
        }
        return nil
    }

    private func loadText(from provider: NSItemProvider) async -> String? {
        guard let item = await loadItem(from: provider, typeIdentifier: UTType.plainText.identifier) else { return nil }
        if let text = item as? String { return text.trimmingCharacters(in: .whitespacesAndNewlines) }
        if let data = item as? Data, let text = String(data: data, encoding: .utf8) {
            return text.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        return nil
    }

    private func loadFileCopy(from provider: NSItemProvider, typeIdentifier: String) async -> (name: String, data: Data)? {
        await withCheckedContinuation { continuation in
            provider.loadFileRepresentation(forTypeIdentifier: typeIdentifier) { url, _ in
                guard let url else { continuation.resume(returning: nil); return }
                let data = try? Data(contentsOf: url)
                let name = url.lastPathComponent.isEmpty ? (provider.suggestedName ?? "shared") : url.lastPathComponent
                if let data, !data.isEmpty, data.count <= SharedInbox.maxFileBytes {
                    continuation.resume(returning: (name, data))
                } else {
                    continuation.resume(returning: nil)
                }
            }
        }
    }

    private func loadData(from provider: NSItemProvider, typeIdentifier: String) async -> Data? {
        await withCheckedContinuation { continuation in
            provider.loadDataRepresentation(forTypeIdentifier: typeIdentifier) { data, _ in
                if let data, !data.isEmpty, data.count <= SharedInbox.maxFileBytes {
                    continuation.resume(returning: data)
                } else {
                    continuation.resume(returning: nil)
                }
            }
        }
    }

    private func loadItem(from provider: NSItemProvider, typeIdentifier: String) async -> NSSecureCoding? {
        await withCheckedContinuation { continuation in
            provider.loadItem(forTypeIdentifier: typeIdentifier, options: nil) { item, _ in
                continuation.resume(returning: item)
            }
        }
    }

    /// Invokes UIApplication.open(_:options:completionHandler:) via the responder chain without touching
    /// symbols marked unavailable under APPLICATION_EXTENSION_API_ONLY or deprecated single-arg openURL:.
    @MainActor
    private func openContainingApp(url: URL) async -> Bool {
        let sel = NSSelectorFromString("openURL:options:completionHandler:")
        var responder: UIResponder? = self
        while let current = responder {
            if let obj = current as? NSObject, obj.responds(to: sel), let imp = obj.method(for: sel) {
                return await withCheckedContinuation { continuation in
                    typealias OpenFn = @convention(c) (AnyObject, Selector, NSURL, NSDictionary, (@convention(block) (Bool) -> Void)?) -> Void
                    let fn = unsafeBitCast(imp, to: OpenFn.self)
                    var resumed = false
                    fn(obj, sel, url as NSURL, [:] as NSDictionary) { ok in
                        guard !resumed else { return }
                        resumed = true
                        continuation.resume(returning: ok)
                    }
                    // Safety net in case UIKit does not invoke the completion block before tearing down.
                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
                        guard !resumed else { return }
                        resumed = true
                        continuation.resume(returning: false)
                    }
                }
            }
            responder = current.next
        }
        return false
    }
}
