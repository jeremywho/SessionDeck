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
                    PageWebView(pairing: pairing, pageId: current.slug, interactive: current.isInteractive, reloads: reloads)
                        .id("\(current.id)-\(current.isInteractive)")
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
/// `GET /page/x` (or `GET /pages/<id>/x`) there, with this phone's credential. When `interactive`
/// is true, same-origin POST requests are forwarded to the gateway's whitelisted `postPaths`.
@MainActor
final class PageLoader: NSObject, WKURLSchemeHandler {
    static let scheme = "sdpage"
    static let home = URL(string: "sdpage://page/")!
    static let postMessageName = "sdPost"

    var pairing: Pairing
    let pageId: String?
    let interactive: Bool
    private var running: [ObjectIdentifier: Task<Void, Never>] = [:]

    init(pairing: Pairing, pageId: String? = nil, interactive: Bool = false) {
        self.pairing = pairing
        self.pageId = pageId
        self.interactive = interactive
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

    nonisolated static func postRequest(for url: URL, via pairing: Pairing, pageId: String? = nil, headers: [String: String] = [:], body: Data = Data()) -> URLRequest {
        var request = Self.request(for: url, via: pairing, pageId: pageId)
        request.httpMethod = "POST"
        for (rawKey, value) in headers {
            let lower = rawKey.lowercased()
            let allowed = lower == "content-type"
                || (lower.hasPrefix("x-")
                    && !lower.hasPrefix("x-forwarded-")
                    && !lower.hasPrefix("x-admin-")
                    && !lower.hasPrefix("x-relay-")
                    && lower != "x-real-ip")
            if allowed {
                request.setValue(value, forHTTPHeaderField: rawKey)
            }
        }
        request.httpBody = body
        return request
    }

    /// What is shown in place of the page when it cannot be had, in words, readable in light and dark.
    nonisolated static func message(_ text: String) -> Data {
        let safe = text.replacingOccurrences(of: "&", with: "&amp;").replacingOccurrences(of: "<", with: "&lt;")
        return Data("<!doctype html><meta name=viewport content='width=device-width, initial-scale=1'><meta name=color-scheme content='light dark'><body style='font: -apple-system-body; padding: 28px 22px; opacity: .75'>\(safe)</body>".utf8)
    }

    func performPost(url: URL, headers: [String: String], body: Data) async -> [String: Any] {
        guard interactive, url.scheme?.lowercased() == Self.scheme else {
            return ["status": 405, "contentType": "text/plain; charset=utf-8", "body": "This page is read-only here."]
        }
        let req = Self.postRequest(for: url, via: pairing, pageId: pageId, headers: headers, body: body)
        do {
            let (data, response) = try await URLSession.shared.data(for: req)
            let http = response as? HTTPURLResponse
            let status = http?.statusCode ?? 502
            let type = http?.value(forHTTPHeaderField: "Content-Type") ?? "text/plain; charset=utf-8"
            return ["status": status, "contentType": type, "body": String(decoding: data, as: UTF8.self)]
        } catch {
            return ["status": 502, "contentType": "text/plain; charset=utf-8", "body": "The deck could not be reached: \(error.localizedDescription)"]
        }
    }

    func webView(_ webView: WKWebView, start task: WKURLSchemeTask) {
        guard let url = task.request.url else { task.didFailWithError(URLError(.badURL)); return }
        let method = (task.request.httpMethod ?? "GET").uppercased()
        let request: URLRequest
        if method == "GET" {
            request = Self.request(for: url, via: pairing, pageId: pageId)
        } else if method == "POST" && interactive {
            request = Self.postRequest(for: url, via: pairing, pageId: pageId, headers: task.request.allHTTPHeaderFields ?? [:], body: task.request.httpBody ?? Data())
        } else {
            answer(task, url, 405, "text/plain; charset=utf-8", Data("This page is read-only here.".utf8))
            return
        }
        let id = ObjectIdentifier(task)
        let document = method == "GET" && (url.path.isEmpty || url.path == "/")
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

@MainActor
private final class WeakPagePostHandler: NSObject, WKScriptMessageHandlerWithReply {
    weak var loader: PageLoader?

    init(loader: PageLoader) {
        self.loader = loader
    }

    func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) async -> (Any?, String?) {
        guard let loader,
              let dict = message.body as? [String: Any],
              let urlString = dict["url"] as? String,
              let url = URL(string: urlString) else {
            return (["status": 400, "contentType": "text/plain; charset=utf-8", "body": "Invalid request."], nil)
        }
        let headers = dict["headers"] as? [String: String] ?? [:]
        let bodyText = dict["body"] as? String ?? ""
        let result = await loader.performPost(url: url, headers: headers, body: Data(bodyText.utf8))
        return (result, nil)
    }
}

struct PageWebView: UIViewRepresentable {
    let pairing: Pairing
    let pageId: String?
    let interactive: Bool
    let reloads: Int

    private static let interactiveFetchBridge = """
    window.__sdInteractive = true;
    (function () {
      const origFetch = window.fetch.bind(window);
      window.fetch = function (input, init) {
        const req = input instanceof Request ? input : null;
        const method = String((init && init.method) || (req && req.method) || 'GET').toUpperCase();
        const rawUrl = typeof input === 'string' ? input : (req ? req.url : String(input));
        const resolved = new URL(rawUrl, window.location.href);
        if (method === 'POST' && resolved.protocol === 'sdpage:' && window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.sdPost) {
          const headers = {};
          const src = (init && init.headers) || (req && req.headers);
          if (src instanceof Headers) { src.forEach(function (v, k) { headers[k] = v; }); }
          else if (Array.isArray(src)) { src.forEach(function (p) { headers[p[0]] = String(p[1]); }); }
          else if (src && typeof src === 'object') { Object.keys(src).forEach(function (k) { headers[k] = String(src[k]); }); }
          const body = init && init.body != null ? String(init.body) : '';
          return window.webkit.messageHandlers.sdPost.postMessage({ url: resolved.href, headers: headers, body: body }).then(function (res) {
            return new Response(res.body || '', {
              status: res.status || 502,
              headers: { 'Content-Type': res.contentType || 'text/plain; charset=utf-8' }
            });
          });
        }
        return origFetch(input, init);
      };
    })();
    """

    final class Coordinator {
        var loader: PageLoader?
        var reloads = 0
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeUIView(context: Context) -> WKWebView {
        let loader = PageLoader(pairing: pairing, pageId: pageId, interactive: interactive)
        context.coordinator.loader = loader
        context.coordinator.reloads = reloads
        let config = WKWebViewConfiguration()
        config.setURLSchemeHandler(loader, forURLScheme: PageLoader.scheme)
        if interactive {
            config.userContentController.addScriptMessageHandler(WeakPagePostHandler(loader: loader), contentWorld: .page, name: PageLoader.postMessageName)
            config.userContentController.addUserScript(WKUserScript(source: Self.interactiveFetchBridge, injectionTime: .atDocumentStart, forMainFrameOnly: true))
        } else {
            let still = "var s = document.createElement('style'); s.textContent = 'button, input[type=button], input[type=submit] { pointer-events: none !important; opacity: .4 !important; }'; document.documentElement.appendChild(s);"
            config.userContentController.addUserScript(WKUserScript(source: still, injectionTime: .atDocumentEnd, forMainFrameOnly: true))
        }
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
