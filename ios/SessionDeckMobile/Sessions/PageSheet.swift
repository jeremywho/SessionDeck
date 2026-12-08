import SwiftUI
import WebKit
import UIKit

/// A dashboard sheet opened from the session list: either a loopback page of the deck's machine
/// relayed read-only through the gateway (`page.directURL == nil`), or a direct HTTPS dashboard
/// (`page.directURL != nil`, e.g. Fleet) with persistent cookies and full interactivity.
struct PageSheet: View {
    @EnvironmentObject var gateway: GatewayStore
    @Environment(\.dismiss) private var dismiss
    let page: PhonePageInfo
    @State private var reloads = 0
    @State private var backTrigger = 0
    @State private var canGoBack = false

    private var livePage: PhonePageInfo {
        gateway.pages.first(where: { $0.id == page.id }) ?? page
    }

    var body: some View {
        let current = livePage
        NavigationStack {
            Group {
                if let directURL = current.directURL {
                    DirectPageWebView(url: directURL, authURL: current.authURL, token: current.token, reloads: reloads, backTrigger: backTrigger, canGoBack: $canGoBack)
                        .ignoresSafeArea(.container, edges: .bottom)
                } else if let pairing = gateway.pairing {
                    PageWebView(pairing: pairing, pageId: current.slug, reloads: reloads)
                        .ignoresSafeArea(.container, edges: .bottom)
                } else {
                    Text("Not connected to the deck.").foregroundStyle(.secondary)
                }
            }
            .navigationTitle(current.name)
            .navigationBarTitleDisplayMode(.inline)
            .task {
                if current.directURL != nil && current.authURL == nil {
                    await gateway.loadPage()
                }
            }
            .toolbar {
                ToolbarItemGroup(placement: .topBarLeading) {
                    if canGoBack {
                        Button { backTrigger += 1 } label: { Image(systemName: "chevron.left") }.accessibilityLabel("Back")
                    }
                    Button { reloads += 1 } label: { Image(systemName: "arrow.clockwise") }.accessibilityLabel("Reload")
                }
                ToolbarItem(placement: .topBarTrailing) { Button("Done") { dismiss() } }
            }
        }
    }
}

/// Answers everything a loopback page asks for by asking the gateway: `sdpage://page/x` is
/// `GET /page/x` (or `GET /pages/<id>/x`) there, with this phone's credential. Only reads are passed on.
@MainActor
final class PageLoader: NSObject, WKURLSchemeHandler {
    static let scheme = "sdpage"
    static let home = URL(string: "sdpage://page/")!

    var pairing: Pairing
    let pageId: String?
    private var running: [ObjectIdentifier: Task<Void, Never>] = [:]

    init(pairing: Pairing, pageId: String? = nil) {
        self.pairing = pairing
        self.pageId = pageId
    }

    /// The gateway's address for something the page asks for.
    nonisolated static func request(for url: URL, via pairing: Pairing, pageId: String? = nil) -> URLRequest {
        let prefix = pageId.map { "/pages/\($0)" } ?? "/page"
        let path = (url.path.isEmpty ? "/" : url.path).addingPercentEncoding(withAllowedCharacters: .urlPathAllowed) ?? "/"
        var request = URLRequest(url: URL(string: pairing.baseURL.absoluteString + prefix + path) ?? pairing.baseURL.appendingPathComponent("page"))
        request.setValue("Bearer \(pairing.token)", forHTTPHeaderField: "Authorization")
        request.timeoutInterval = 20
        return request
    }

    /// What is shown in place of the page when it cannot be had, in words, readable in light and dark.
    nonisolated static func message(_ text: String) -> Data {
        let safe = text.replacingOccurrences(of: "&", with: "&amp;").replacingOccurrences(of: "<", with: "&lt;")
        return Data("<!doctype html><meta name=viewport content='width=device-width, initial-scale=1'><meta name=color-scheme content='light dark'><body style='font: -apple-system-body; padding: 28px 22px; opacity: .75'>\(safe)</body>".utf8)
    }

    func webView(_ webView: WKWebView, start task: WKURLSchemeTask) {
        guard let url = task.request.url else { task.didFailWithError(URLError(.badURL)); return }
        guard (task.request.httpMethod ?? "GET").uppercased() == "GET" else {
            answer(task, url, 405, "text/plain; charset=utf-8", Data("This page is read-only here.".utf8))
            return
        }
        let request = Self.request(for: url, via: pairing, pageId: pageId)
        let id = ObjectIdentifier(task)
        let document = url.path.isEmpty || url.path == "/"
        running[id] = Task { [weak self] in
            let status: Int, type: String, body: Data
            do {
                let (data, response) = try await URLSession.shared.data(for: request)
                let http = response as? HTTPURLResponse
                (status, type, body) = (http?.statusCode ?? 502, http?.value(forHTTPHeaderField: "Content-Type") ?? "text/plain; charset=utf-8", data)
            } catch {
                (status, type, body) = (502, "text/plain; charset=utf-8", Data("The deck could not be reached: \(error.localizedDescription)".utf8))
            }
            // A task WebKit stopped must not be answered: it throws.
            guard let self, self.running.removeValue(forKey: id) != nil else { return }
            if document && status != 200 {
                self.answer(task, url, 200, "text/html; charset=utf-8", Self.message(String(decoding: body, as: UTF8.self)))
            } else {
                self.answer(task, url, status, type, body)
            }
        }
    }

    func webView(_ webView: WKWebView, stop task: WKURLSchemeTask) {
        running.removeValue(forKey: ObjectIdentifier(task))?.cancel()
    }

    private func answer(_ task: WKURLSchemeTask, _ url: URL, _ status: Int, _ type: String, _ body: Data) {
        guard let response = HTTPURLResponse(url: url, statusCode: status, httpVersion: "HTTP/1.1", headerFields: ["Content-Type": type, "Cache-Control": "no-store"]) else {
            task.didFailWithError(URLError(.badServerResponse)); return
        }
        task.didReceive(response)
        task.didReceive(body)
        task.didFinish()
    }
}

struct PageWebView: UIViewRepresentable {
    let pairing: Pairing
    let pageId: String?
    let reloads: Int

    final class Coordinator {
        var loader: PageLoader?
        var reloads = 0
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeUIView(context: Context) -> WKWebView {
        let loader = PageLoader(pairing: pairing, pageId: pageId)
        context.coordinator.loader = loader
        context.coordinator.reloads = reloads
        let config = WKWebViewConfiguration()
        config.setURLSchemeHandler(loader, forURLScheme: PageLoader.scheme)
        // The page's buttons change things on the deck's machine, and nothing here can: they are shown as out of reach.
        let still = "var s = document.createElement('style'); s.textContent = 'button, input[type=button], input[type=submit] { pointer-events: none !important; opacity: .4 !important; }'; document.documentElement.appendChild(s);"
        config.userContentController.addUserScript(WKUserScript(source: still, injectionTime: .atDocumentEnd, forMainFrameOnly: true))
        let view = WKWebView(frame: .zero, configuration: config)
        view.accessibilityIdentifier = "deck-page"
        view.load(URLRequest(url: PageLoader.home))
        return view
    }

    /// The way to the deck changed (the phone left or reached home), or a reload was asked for.
    func updateUIView(_ uiView: WKWebView, context: Context) {
        guard let loader = context.coordinator.loader else { return }
        let moved = loader.pairing != pairing
        loader.pairing = pairing
        guard moved || context.coordinator.reloads != reloads else { return }
        context.coordinator.reloads = reloads
        uiView.load(URLRequest(url: PageLoader.home))
    }
}

/// Interactive HTTPS dashboard opened directly with persistent cookies (e.g. Fleet at https://fleet.0a.gg).
/// When `authURL` and `token` are configured, submits a native WebKit `POST authURL` with Bearer auth
/// (`303 See Other` → `/`) so WebKit's own network process stores the hardened session cookie directly
/// and navigates straight to the dashboard without a login prompt.
struct DirectPageWebView: UIViewRepresentable {
    let url: URL
    let authURL: URL?
    let token: String?
    let reloads: Int
    let backTrigger: Int
    @Binding var canGoBack: Bool

    @MainActor
    final class Coordinator: NSObject, WKNavigationDelegate {
        let allowedHost: String
        let startURL: URL
        var authURL: URL?
        var token: String?
        var reloads = 0
        var backTrigger = 0
        var didRetryAuth = false
        var setCanGoBack: (Bool) -> Void

        init(url: URL, authURL: URL?, token: String?, setCanGoBack: @escaping (Bool) -> Void) {
            self.allowedHost = (url.host ?? "").lowercased()
            self.startURL = url
            self.authURL = authURL
            self.token = token
            self.setCanGoBack = setCanGoBack
        }

        private func authRequest() -> URLRequest? {
            guard let authURL, let token, !token.isEmpty else { return nil }
            var req = URLRequest(url: authURL)
            req.httpMethod = "POST"
            req.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
            req.setValue("text/html", forHTTPHeaderField: "Accept")
            return req
        }

        private func hasHostCookie(in webView: WKWebView) async -> Bool {
            let cookies = await webView.configuration.websiteDataStore.httpCookieStore.allCookies()
            let now = Date()
            return cookies.contains { cookie in
                let domain = cookie.domain.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "."))
                guard domain == allowedHost else { return false }
                if let exp = cookie.expiresDate, exp <= now { return false }
                return true
            }
        }

        func startInitialLoad(in webView: WKWebView) {
            Task { [weak self, weak webView] in
                guard let self, let webView else { return }
                if let req = self.authRequest(), !(await self.hasHostCookie(in: webView)) {
                    self.didRetryAuth = true
                    webView.load(req)
                    return
                }
                webView.load(URLRequest(url: self.startURL))
            }
        }

        func retryAuthIfNeeded(in webView: WKWebView) {
            guard !didRetryAuth, let req = authRequest() else { return }
            didRetryAuth = true
            webView.load(req)
        }

        func webView(_ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction, decisionHandler: @escaping (WKNavigationActionPolicy) -> Void) {
            guard let target = navigationAction.request.url else { decisionHandler(.cancel); return }
            let scheme = target.scheme?.lowercased() ?? ""
            if scheme == "about" { decisionHandler(.allow); return }
            if scheme == "https", target.host?.lowercased() == allowedHost {
                if navigationAction.targetFrame?.isMainFrame == true,
                   target.path == "/login",
                   !didRetryAuth, let req = authRequest() {
                    didRetryAuth = true
                    decisionHandler(.cancel)
                    webView.load(req)
                    return
                }
                decisionHandler(.allow)
                return
            }
            if navigationAction.navigationType == .linkActivated, scheme == "https" || scheme == "http" {
                UIApplication.shared.open(target)
            }
            decisionHandler(.cancel)
        }

        func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
            setCanGoBack(webView.canGoBack)
        }

        func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
            setCanGoBack(webView.canGoBack)
        }

        func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
            let ns = error as NSError
            guard ns.domain != NSURLErrorDomain || ns.code != NSURLErrorCancelled else { return }
            let html = String(decoding: PageLoader.message("Could not load \(allowedHost): \(error.localizedDescription)"), as: UTF8.self)
            webView.loadHTMLString(html, baseURL: nil)
            setCanGoBack(webView.canGoBack)
        }
    }

    func makeCoordinator() -> Coordinator {
        Coordinator(url: url, authURL: authURL, token: token) { value in
            if canGoBack != value { canGoBack = value }
        }
    }

    func makeUIView(context: Context) -> WKWebView {
        context.coordinator.reloads = reloads
        context.coordinator.backTrigger = backTrigger
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .default()
        let view = WKWebView(frame: .zero, configuration: config)
        view.navigationDelegate = context.coordinator
        view.allowsBackForwardNavigationGestures = true
        view.isOpaque = false
        view.backgroundColor = UIColor(red: 0x12 / 255.0, green: 0x12 / 255.0, blue: 0x11 / 255.0, alpha: 1)
        view.scrollView.backgroundColor = view.backgroundColor
        view.accessibilityIdentifier = "deck-page"
        context.coordinator.startInitialLoad(in: view)
        return view
    }

    func updateUIView(_ uiView: WKWebView, context: Context) {
        let hadAuth = context.coordinator.authURL != nil && !(context.coordinator.token ?? "").isEmpty
        context.coordinator.authURL = authURL
        context.coordinator.token = token
        let hasAuth = authURL != nil && !(token ?? "").isEmpty
        if !hadAuth && hasAuth && (uiView.url == nil || uiView.url?.path == "/login") {
            context.coordinator.didRetryAuth = false
            context.coordinator.retryAuthIfNeeded(in: uiView)
        }
        if context.coordinator.backTrigger != backTrigger {
            context.coordinator.backTrigger = backTrigger
            if uiView.canGoBack { uiView.goBack() }
        }
        if context.coordinator.reloads != reloads {
            context.coordinator.reloads = reloads
            if uiView.url?.path == "/login", hasAuth {
                context.coordinator.didRetryAuth = false
                context.coordinator.retryAuthIfNeeded(in: uiView)
            } else if let current = uiView.url, current.scheme?.lowercased() == "https" {
                uiView.reload()
            } else {
                context.coordinator.startInitialLoad(in: uiView)
            }
        }
    }
}
