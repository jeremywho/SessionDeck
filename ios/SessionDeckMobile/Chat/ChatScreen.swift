import SwiftUI
import WebKit
import UIKit
import UniformTypeIdentifiers

/// One chat session: the deck's own conversation page, served by the gateway, in a web view.
/// The page carries its own message box, so there is no native input bar here.
struct ChatScreen: View {
    @EnvironmentObject var gateway: GatewayStore
    let entry: CatalogEntry
    @StateObject private var bridge = ChatBridge()

    private func deliverPendingShareIfReady() {
        guard bridge.isConnected, let share = gateway.consumePendingShare() else { return }
        bridge.attach(items: share.items, text: share.text)
    }

    var body: some View {
        VStack(spacing: 0) {
            if let note = bridge.note {
                Text(note).font(.caption).foregroundStyle(.orange).frame(maxWidth: .infinity).padding(4).background(Color(white: 0.12))
            }
            if let pairing = gateway.pairing {
                ChatWebView(bridge: bridge, pairing: pairing, hostId: entry.hostId)
                    .ignoresSafeArea(.container, edges: .bottom)
            }
        }
        .background(Color(red: 0.110, green: 0.118, blue: 0.133))
        .navigationTitle(bridge.title ?? (entry.name.isEmpty ? entry.provider : entry.name))
        .navigationBarTitleDisplayMode(.inline)
        .onAppear {
            gateway.markViewed(entry.sessionId)
            gateway.recordOpened(entry)
            deliverPendingShareIfReady()
        }
        .onDisappear { gateway.markViewed(entry.sessionId) }
        .onChange(of: bridge.isConnected) { _, _ in deliverPendingShareIfReady() }
        .onChange(of: gateway.pendingShare) { _, _ in deliverPendingShareIfReady() }
    }
}

/// Native side of the chat page: what it reports, and the links it asks to have opened.
@MainActor
final class ChatBridge: NSObject, ObservableObject, WKScriptMessageHandler {
    @Published var note: String?
    @Published var title: String?
    @Published var isConnected = false
    var pageBase: URL?

    func userContentController(_ controller: WKUserContentController, didReceive message: WKScriptMessage) {
        guard let body = message.body as? [String: Any], let type = body["type"] as? String else { return }
        handle(type, body)
    }

    func handle(_ type: String, _ body: [String: Any]) {
        switch type {
        case "copy":
            if let text = body["text"] as? String, !text.isEmpty { UIPasteboard.general.string = text }
        case "open":
            if let url = Self.externalURL(body["uri"] as? String) { UIApplication.shared.open(url) }
        case "connected":
            note = nil
            isConnected = true
            LaunchOptions.log("chat connected")
            sendLaunchLines()
        case "disconnected":
            isConnected = false
            note = "Reconnecting…"
        case "exit":
            isConnected = false
            note = "The session ended."
        case "title": if let t = body["title"] as? String, !t.isEmpty { title = t }
        default: break
        }
    }

    weak var webView: WKWebView?
    private var launchLinesSent = false

    func attach(items: [SharedAttachItem], text: String) {
        guard !items.isEmpty || !text.isEmpty else { return }
        let jsItems: [[String: String]] = items.map {
            ["name": $0.name, "mediaType": $0.mediaType, "data": $0.base64]
        }
        guard let itemsData = try? JSONSerialization.data(withJSONObject: jsItems),
              let itemsJSON = String(data: itemsData, encoding: .utf8),
              let textData = try? JSONSerialization.data(withJSONObject: [text]),
              let textArrayJSON = String(data: textData, encoding: .utf8) else { return }
        let script = "window.sdChat && window.sdChat.attachBase64(\(itemsJSON), (\(textArrayJSON))[0]);"
        webView?.evaluateJavaScript(script, completionHandler: nil)
    }

    /// A debug launch can carry `--send` lines: each is typed into the page and sent, once, so a chat can be exercised on a device nobody is touching.
    private func sendLaunchLines() {
        guard !launchLinesSent, !LaunchOptions.sends.isEmpty else { return }
        launchLinesSent = true
        Task {
            for line in LaunchOptions.sends {
                // The page's pickers and its socket settle a moment after it reports connected.
                try? await Task.sleep(nanoseconds: 2_500_000_000)
                let result = try? await webView?.evaluateJavaScript("window.sdChat ? (window.sdChat.send(\(Keys.jsLiteral(line))), 'sent') : 'no pane'")
                LaunchOptions.log("chat send \(String(describing: result)): \(line.debugDescription)")
            }
        }
    }

    /// Only web links leave the app; anything else the page names is ignored.
    static func externalURL(_ text: String?) -> URL? {
        guard let text, let url = URL(string: text), ["http", "https"].contains(url.scheme?.lowercased() ?? "") else { return nil }
        return url
    }
}

/// A web view puts a bar of its own over the keyboard (previous field, next field, done). The chat
/// page has one field and a send button, so the bar is a strip of dead space between the message
/// box and the keys. WebKit offers no switch for it: the view that takes the typing is private, and
/// answers `inputAccessoryView` itself. That one view is given a subclass that answers nil. The page
/// puts the keyboard away on a tap in the conversation, which is what the bar's "done" was for.
///
/// The same subclass also enables pasting PDFs from `UIPasteboard`: iOS's `WKContentView` hides
/// Paste or drops `com.adobe.pdf` payloads when pasting into a `<textarea>`, so we advertise Paste
/// when a PDF is on the pasteboard and hand valid `%PDF-` bytes straight to `ChatBridge`.
enum FormBar {
    private static var bridgeKey: UInt8 = 0
    private static let pdfHeader = Data("%PDF-".utf8)

    private final class WeakBridge: NSObject {
        weak var bridge: ChatBridge?
        init(_ bridge: ChatBridge) { self.bridge = bridge }
    }

    static func remove(from webView: WKWebView, bridge: ChatBridge? = nil) {
        guard let content = webView.scrollView.subviews.first(where: { String(describing: type(of: $0)).hasPrefix("WKContent") }),
              let original: AnyClass = object_getClass(content) else { return }
        if let bridge {
            objc_setAssociatedObject(content, &bridgeKey, WeakBridge(bridge), .OBJC_ASSOCIATION_RETAIN_NONATOMIC)
        }
        let originalName = NSStringFromClass(original)
        if originalName.hasSuffix("_SessionDeckNoFormBar") { return }
        let name = "\(originalName)_SessionDeckNoFormBar"
        var barless: AnyClass? = NSClassFromString(name)
        if barless == nil, let made = objc_allocateClassPair(original, name, 0) {
            let accessorySel = #selector(getter: UIResponder.inputAccessoryView)
            if let method = class_getInstanceMethod(original, accessorySel) {
                let none: @convention(block) (AnyObject) -> UIView? = { _ in nil }
                class_addMethod(made, accessorySel, imp_implementationWithBlock(none), method_getTypeEncoding(method))
            }

            let canSel = #selector(UIResponder.canPerformAction(_:withSender:))
            if let canMethod = class_getInstanceMethod(original, canSel) {
                let origImp = method_getImplementation(canMethod)
                typealias CanFn = @convention(c) (AnyObject, Selector, Selector, AnyObject?) -> Bool
                let origCan = unsafeBitCast(origImp, to: CanFn.self)
                let pasteSel = #selector(UIResponderStandardEditActions.paste(_:))
                let canBlock: @convention(block) (AnyObject, Selector, AnyObject?) -> Bool = { obj, action, sender in
                    if origCan(obj, canSel, action, sender) { return true }
                    if action == pasteSel, UIPasteboard.general.contains(pasteboardTypes: [UTType.pdf.identifier]) {
                        return true
                    }
                    return false
                }
                class_addMethod(made, canSel, imp_implementationWithBlock(canBlock), method_getTypeEncoding(canMethod))
            }

            let pasteSel = #selector(UIResponderStandardEditActions.paste(_:))
            if let pasteMethod = class_getInstanceMethod(original, pasteSel) {
                let origImp = method_getImplementation(pasteMethod)
                typealias PasteFn = @convention(c) (AnyObject, Selector, AnyObject?) -> Void
                let origPaste = unsafeBitCast(origImp, to: PasteFn.self)
                let pasteBlock: @convention(block) (AnyObject, AnyObject?) -> Void = { obj, sender in
                    if let item = Self.pastedPDF(),
                       let box = objc_getAssociatedObject(obj, &bridgeKey) as? WeakBridge,
                       let bridge = box.bridge {
                        Task { @MainActor in
                            bridge.attach(items: [item], text: "")
                        }
                        return
                    }
                    origPaste(obj, pasteSel, sender)
                }
                class_addMethod(made, pasteSel, imp_implementationWithBlock(pasteBlock), method_getTypeEncoding(pasteMethod))
            }

            objc_registerClassPair(made)
            barless = made
        }
        if let barless { object_setClass(content, barless) }
    }

    private static func pastedPDF() -> SharedAttachItem? {
        let pb = UIPasteboard.general
        guard pb.contains(pasteboardTypes: [UTType.pdf.identifier]),
              let data = pb.data(forPasteboardType: UTType.pdf.identifier),
              !data.isEmpty,
              data.count <= SharedInbox.maxFileBytes,
              data.starts(with: pdfHeader) else { return nil }
        let name: String = {
            if let urlName = pb.url?.lastPathComponent, urlName.lowercased().hasSuffix(".pdf") { return urlName }
            if let str = pb.string?.trimmingCharacters(in: .whitespacesAndNewlines),
               !str.contains("\n"), str.count <= 100, str.lowercased().hasSuffix(".pdf") { return str }
            return "pasted.pdf"
        }()
        return SharedAttachItem(name: name, mediaType: "application/pdf", base64: data.base64EncodedString())
    }
}

struct ChatWebView: UIViewRepresentable {
    @ObservedObject var bridge: ChatBridge
    let pairing: Pairing
    let hostId: String

    static func pageURL(_ pairing: Pairing) -> URL { pairing.baseURL.appendingPathComponent("mobile/mobile-chat.html") }

    func makeUIView(context: Context) -> WKWebView {
        let config = WKWebViewConfiguration()
        let boot = "window.SD = { token: \(Keys.jsLiteral(pairing.token)), hostId: \(Keys.jsLiteral(hostId)) };"
        config.userContentController.addUserScript(WKUserScript(source: boot, injectionTime: .atDocumentStart, forMainFrameOnly: true))
        config.userContentController.add(bridge, name: "sd")
        let view = WKWebView(frame: .zero, configuration: config)
        view.isOpaque = false
        view.backgroundColor = UIColor(red: 0.110, green: 0.118, blue: 0.133, alpha: 1)
        view.scrollView.backgroundColor = view.backgroundColor
        view.scrollView.bounces = false
        view.scrollView.contentInsetAdjustmentBehavior = .never
        view.accessibilityIdentifier = "chat-page"
        FormBar.remove(from: view, bridge: bridge)
        bridge.pageBase = pairing.baseURL
        bridge.webView = view
        view.load(URLRequest(url: Self.pageURL(pairing)))
        return view
    }

    /// The path changed under an open chat (the phone left or reached home): the page is reloaded from
    /// the new base, since its socket only ever goes back to the origin it was served from.
    func updateUIView(_ uiView: WKWebView, context: Context) {
        guard bridge.pageBase != pairing.baseURL else { return }
        bridge.pageBase = pairing.baseURL
        LaunchOptions.log("chat page reloaded via \(pairing.host)")
        uiView.load(URLRequest(url: Self.pageURL(pairing)))
    }

    static func dismantleUIView(_ uiView: WKWebView, coordinator: ()) {
        uiView.configuration.userContentController.removeScriptMessageHandler(forName: "sd")
    }
}
