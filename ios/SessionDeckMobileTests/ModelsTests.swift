import XCTest
@testable import SessionDeckMobile

final class ModelsTests: XCTestCase {
    func testPairingWithoutASchemeIsHttp() throws {
        let p = try JSONDecoder().decode(Pairing.self, from: Data(#"{"host":"10.0.0.5","port":7420,"token":"t","deviceId":"d"}"#.utf8))
        XCTAssertEqual(p.scheme, "http")
        XCTAssertEqual(p.baseURL.absoluteString, "http://10.0.0.5:7420")
        XCTAssertEqual(p.wsBaseURL.absoluteString, "ws://10.0.0.5:7420")
        XCTAssertFalse(p.isRelay)
        let again = try JSONDecoder().decode(Pairing.self, from: JSONEncoder().encode(p))
        XCTAssertEqual(again, p)
    }

    func testHttpsPairingUsesWss() {
        let p = Pairing(host: "sessiondeck.0a.gg", port: 443, token: "k", deviceId: "relay", scheme: "https")
        XCTAssertEqual(p.baseURL.absoluteString, "https://sessiondeck.0a.gg:443")
        XCTAssertEqual(p.wsBaseURL.absoluteString, "wss://sessiondeck.0a.gg:443")
        XCTAssertTrue(p.isRelay)
    }

    @MainActor func testLanPairingComesFromTheGatewaysMeta() {
        let p = GatewayStore.lan(base: "http://192.168.1.5:7420", key: "k")
        XCTAssertEqual(p?.host, "192.168.1.5")
        XCTAssertEqual(p?.port, 7420)
        XCTAssertEqual(p?.scheme, "http")
        XCTAssertEqual(p?.token, "k")
        XCTAssertEqual(p?.deviceId, "relay")
        XCTAssertNil(GatewayStore.lan(base: nil, key: "k"))
        XCTAssertNil(GatewayStore.lan(base: "https://evil.example:443", key: "k"))
        XCTAssertNil(GatewayStore.lan(base: "http://192.168.1.5", key: "k"))
        XCTAssertNil(GatewayStore.lan(base: "http://192.168.1.5:7420", key: ""))
        XCTAssertNil(GatewayStore.lan(base: "http://8.8.8.8:7420", key: "k"), "a public address is never a home gateway")
        XCTAssertNotNil(GatewayStore.lan(base: "http://10.1.2.3:7420", key: "k"))
        XCTAssertNotNil(GatewayStore.lan(base: "http://172.31.0.9:7420", key: "k"))
        XCTAssertNil(GatewayStore.lan(base: "http://172.32.0.9:7420", key: "k"))
    }

    @MainActor func testTheIdentityProofMatchesTheGateways() {
        // HMAC-SHA256("00112233445566778899aabbccddeeff") under "0123…cdef" (64 hex chars), as the C# test computes it.
        let key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        let proof = GatewayStore.proof(nonce: "00112233445566778899aabbccddeeff", key: key)
        XCTAssertEqual(proof, "030ffc11ec49be148af4e692ad06ac01633f5fcae141bab99873e78ab06db975")
        XCTAssertNotEqual(proof, GatewayStore.proof(nonce: "00112233445566778899aabbccddeeff", key: "other"))
        XCTAssertEqual(proof, GatewayStore.proof(nonce: "00112233445566778899aabbccddeeff", key: " \(key) "), "the key is trimmed like the gateway trims it")
    }

    func testMetaDecodesWithAndWithoutTheLanAddress() throws {
        let with = try JSONDecoder().decode(Meta.self, from: Data(#"{"folders":[],"providers":[],"machine":null,"lan":"http://10.0.0.2:7420"}"#.utf8))
        XCTAssertEqual(with.lan, "http://10.0.0.2:7420")
        let without = try JSONDecoder().decode(Meta.self, from: Data(#"{"folders":[],"providers":[],"machine":null}"#.utf8))
        XCTAssertNil(without.lan)
    }

    @MainActor func testRelayPairingComesFromTheSecrets() {
        let p = GatewayStore.relay(url: "https://sessiondeck.0a.gg", key: "k")
        XCTAssertEqual(p?.host, "sessiondeck.0a.gg")
        XCTAssertEqual(p?.port, 443)
        XCTAssertEqual(p?.scheme, "https")
        XCTAssertEqual(p?.token, "k")
        XCTAssertEqual(p?.deviceId, "relay")
        XCTAssertEqual(GatewayStore.relay(url: "http://talon:7420", key: "k")?.port, 7420)
        XCTAssertNil(GatewayStore.relay(url: nil, key: nil))
        XCTAssertNil(GatewayStore.relay(url: "https://x", key: ""))
    }

    /// The feed ends whenever iOS suspends the app, and a change of path reloads every open chat page: the phone
    /// leaves the home network only when it no longer answers.
    @MainActor func testAnEndedFeedGoesRoundByTheRelayOnlyWhenTheHomeNetworkNoLongerAnswers() {
        let relay = GatewayStore.relay(url: "https://sessiondeck.0a.gg", key: "k")!
        let home = GatewayStore.lan(base: "http://192.168.0.57:7420", key: "k")!
        XCTAssertEqual(GatewayStore.afterFeedEnded(on: home, relay: relay, homeAnswers: true), .retry)
        XCTAssertEqual(GatewayStore.afterFeedEnded(on: home, relay: relay, homeAnswers: false), .relay)
        XCTAssertEqual(GatewayStore.afterFeedEnded(on: relay, relay: relay, homeAnswers: false), .retry)
        XCTAssertEqual(GatewayStore.afterFeedEnded(on: home, relay: nil, homeAnswers: false), .retry)
    }

    let sample = """
    {"type":"sessions","sessions":[{"hostId":"h1","sessionId":"s1","provider":"Claude","name":"alpha","modelChip":"Opus 5","effort":"high","state":"Completed","stateSinceMs":1793300000000,"subagents":0,"group":"tr","groupOrder":1,"sortPriority":3,"cwd":"C:\\\\x","hostExited":false,"mobileReady":true},{"hostId":"h2","sessionId":"","provider":"Shell","name":"Terminal","modelChip":"","effort":"","state":"Idle","stateSinceMs":0,"subagents":0,"group":"","groupOrder":0,"sortPriority":8,"cwd":"","hostExited":false,"mobileReady":false}]}
    """

    func testTheGatewaysEventsFrameDecodes() throws {
        let frame = try JSONDecoder().decode(EventsFrame.self, from: Data(sample.utf8))
        XCTAssertEqual(frame.type, "sessions")
        XCTAssertEqual(frame.sessions.count, 2)
        let first = frame.sessions[0]
        XCTAssertEqual(first.id, "h1")
        XCTAssertEqual(first.state, "Completed")
        XCTAssertEqual(first.stateSince.timeIntervalSince1970, 1_793_300_000, accuracy: 0.001)
        XCTAssertEqual(first.providerGlyph, "✳\u{FE0E}")
        XCTAssertTrue(first.mobileReady)
        XCTAssertEqual(frame.sessions[1].providerGlyph, ">")
        XCTAssertFalse(frame.sessions[1].mobileReady)
    }

    func testARowThatCannotBeOpenedSaysWhy() throws {
        func entry(_ rest: String) throws -> CatalogEntry {
            let json = """
            {"hostId":"h","sessionId":"s","provider":"Claude","name":"n","modelChip":"","effort":"","state":"Idle","stateSinceMs":0,"subagents":0,"group":"","groupOrder":0,"sortPriority":0,"cwd":""\(rest)}
            """
            return try JSONDecoder().decode(CatalogEntry.self, from: Data(json.utf8))
        }
        XCTAssertNil(try entry(#","hostExited":false,"mobileReady":true"#).closedReason)
        XCTAssertEqual(try entry(#","hostExited":true,"mobileReady":false,"kind":"chat","chatReady":false"#).closedReason, "ended")
        XCTAssertEqual(try entry(#","hostExited":false,"mobileReady":false,"kind":"chat""#).closedReason, "update the deck to open chats here")
        XCTAssertEqual(try entry(#","hostExited":false,"mobileReady":false,"kind":"""#).closedReason, "restart from the desktop to open here")
        XCTAssertEqual(try entry(#","hostExited":false,"mobileReady":false"#).closedReason, "restart from the desktop to open here")
    }

    func testEndingASessionAsksFirstOnlyWhenSomethingIsStillAtWork() throws {
        func entry(_ state: String, subagents: Int = 0, exited: Bool = false) throws -> CatalogEntry {
            let json = """
            {"hostId":"h","sessionId":"s","provider":"Claude","name":"n","modelChip":"","effort":"","state":"\(state)","stateSinceMs":0,"subagents":\(subagents),"group":"","groupOrder":0,"sortPriority":0,"cwd":"","hostExited":\(exited),"mobileReady":true}
            """
            return try JSONDecoder().decode(CatalogEntry.self, from: Data(json.utf8))
        }
        XCTAssertTrue(try entry("Working").endNeedsConfirmation)
        XCTAssertTrue(try entry("Awaiting").endNeedsConfirmation)
        XCTAssertTrue(try entry("Completed", subagents: 2).endNeedsConfirmation)
        XCTAssertFalse(try entry("Completed").endNeedsConfirmation)
        XCTAssertFalse(try entry("Idle").endNeedsConfirmation)
        XCTAssertFalse(try entry("Error").endNeedsConfirmation)
        XCTAssertFalse(try entry("Working", exited: true).endNeedsConfirmation)
    }

    func testTheDecksPageIsOptionalInWhatTheGatewaySaysOfItself() throws {
        let named = try JSONDecoder().decode(Meta.self, from: Data(#"{"folders":[],"providers":["Claude"],"machine":null,"lan":null,"page":{"name":"Usage"}}"#.utf8))
        XCTAssertEqual(named.page, PhonePageInfo(name: "Usage"))
        XCTAssertEqual(named.allPages, [PhonePageInfo(name: "Usage")])
        XCTAssertNil(named.page?.directURL)
        XCTAssertEqual(named.page?.effectiveIcon, "chart.bar")

        let multi = try JSONDecoder().decode(Meta.self, from: Data(#"{"folders":[],"providers":[],"page":{"name":"LLM usage"},"pages":[{"id":"usage","name":"LLM usage","icon":"chart.bar","url":null},{"id":"fleet","name":"Fleet","icon":"server.rack","url":"https://fleet.0a.gg/","authPath":"/login/token","token":"t0k"},{"id":"orchestrator","name":"Orchestrator","icon":"cpu","url":null,"interactive":true}]}"#.utf8))
        XCTAssertEqual(multi.allPages.count, 3)
        XCTAssertEqual(multi.allPages[0].id, "usage")
        XCTAssertFalse(multi.allPages[0].isInteractive)
        XCTAssertNil(multi.allPages[0].directURL)
        XCTAssertNil(multi.allPages[0].authURL)
        XCTAssertEqual(multi.allPages[1].id, "fleet")
        XCTAssertFalse(multi.allPages[1].isInteractive)
        XCTAssertEqual(multi.allPages[1].effectiveIcon, "server.rack")
        XCTAssertEqual(multi.allPages[1].directURL?.absoluteString, "https://fleet.0a.gg/")
        XCTAssertEqual(multi.allPages[1].authURL?.absoluteString, "https://fleet.0a.gg/login/token")
        XCTAssertEqual(multi.allPages[1].token, "t0k")
        XCTAssertEqual(multi.allPages[2].id, "orchestrator")
        XCTAssertTrue(multi.allPages[2].isInteractive)
        XCTAssertFalse(PhonePageInfo(slug: "f", name: "Fleet", url: "https://fleet.0a.gg/", interactive: true).isInteractive)
        // Plain HTTP and protocol-relative auth paths are rejected.
        XCTAssertNil(PhonePageInfo(slug: "bad", name: "Bad", url: "http://fleet.0a.gg/").directURL)
        XCTAssertNil(PhonePageInfo(slug: "bad", name: "Bad", url: "https://fleet.0a.gg/", authPath: "//evil.example/x", token: "t").authURL)

        // None named, and a gateway from before there was such a thing.
        XCTAssertNil(try JSONDecoder().decode(Meta.self, from: Data(#"{"folders":[],"providers":[],"page":null}"#.utf8)).page)
        XCTAssertEmptyOrNilPages(try JSONDecoder().decode(Meta.self, from: Data(#"{"folders":[],"providers":[]}"#.utf8)))
    }

    private func XCTAssertEmptyOrNilPages(_ meta: Meta) {
        XCTAssertNil(meta.page)
        XCTAssertTrue(meta.allPages.isEmpty)
    }

    func testWhatThePageAsksForIsAskedOfTheGatewayUnderItsPagePathWithThisPhonesCredential() throws {
        let home = Pairing(host: "192.168.1.5", port: 7420, token: "T0KEN", deviceId: "d1")
        let away = Pairing(host: "deck.example.com", port: 443, token: "KEY", deviceId: "relay", scheme: "https")
        func asked(_ url: String, _ pairing: Pairing, pageId: String? = nil) -> (String, String?) {
            let request = PageLoader.request(for: URL(string: url)!, via: pairing, pageId: pageId)
            return (request.url!.absoluteString, request.value(forHTTPHeaderField: "Authorization"))
        }
        XCTAssertEqual(asked("sdpage://page/", home).0, "http://192.168.1.5:7420/page/")
        XCTAssertEqual(asked("sdpage://page", home).0, "http://192.168.1.5:7420/page/")
        XCTAssertEqual(asked("sdpage://page/api/usage", home).0, "http://192.168.1.5:7420/page/api/usage")
        XCTAssertEqual(asked("sdpage://page/api/usage?x=1", home).0, "http://192.168.1.5:7420/page/api/usage")
        XCTAssertEqual(asked("sdpage://page/api/usage", away).0, "https://deck.example.com:443/page/api/usage")
        XCTAssertEqual(asked("sdpage://page/api/usage", home, pageId: "usage").0, "http://192.168.1.5:7420/pages/usage/api/usage")
        XCTAssertEqual(asked("sdpage://page/", home, pageId: "usage").0, "http://192.168.1.5:7420/pages/usage/")

        let post = PageLoader.postRequest(
            for: URL(string: "sdpage://page/api/control")!,
            via: home,
            pageId: "orchestrator",
            headers: [
                "Content-Type": "application/json",
                "X-TRFleet-CSRF": "csrf123",
                "Authorization": "Bearer spoofed",
                "X-Forwarded-For": "1.2.3.4",
                "X-Admin-Token": "adm",
            ],
            body: Data(#"{"mode":"PAUSED"}"#.utf8)
        )
        XCTAssertEqual(post.httpMethod, "POST")
        XCTAssertEqual(post.url?.absoluteString, "http://192.168.1.5:7420/pages/orchestrator/api/control")
        XCTAssertEqual(post.value(forHTTPHeaderField: "Authorization"), "Bearer T0KEN")
        XCTAssertEqual(post.value(forHTTPHeaderField: "Content-Type"), "application/json")
        XCTAssertEqual(post.value(forHTTPHeaderField: "X-TRFleet-CSRF"), "csrf123")
        XCTAssertNil(post.value(forHTTPHeaderField: "X-Forwarded-For"))
        XCTAssertNil(post.value(forHTTPHeaderField: "X-Admin-Token"))
        XCTAssertEqual(post.httpBody, Data(#"{"mode":"PAUSED"}"#.utf8))
        XCTAssertEqual(asked("sdpage://page/a%20b", home).0, "http://192.168.1.5:7420/page/a%20b")
        XCTAssertEqual(asked("sdpage://page/", home).1, "Bearer T0KEN")
        XCTAssertEqual(asked("sdpage://page/", away).1, "Bearer KEY")
        XCTAssertEqual(PageLoader.home.scheme, PageLoader.scheme)
        XCTAssertTrue(String(decoding: PageLoader.message("a <b> & c"), as: UTF8.self).contains("a &lt;b> &amp; c"))
    }

    func testAChatSessionOpensAsAConversationWhenTheGatewayCanRelayIt() throws {
        func entry(_ rest: String) throws -> CatalogEntry {
            let json = """
            {"hostId":"h","sessionId":"s","provider":"Claude","name":"n","modelChip":"","effort":"","state":"Idle","stateSinceMs":0,"subagents":0,"group":"","groupOrder":0,"sortPriority":0,"cwd":""\(rest)}
            """
            return try JSONDecoder().decode(CatalogEntry.self, from: Data(json.utf8))
        }
        let chat = try entry(#","hostExited":false,"mobileReady":false,"kind":"chat","chatReady":true"#)
        XCTAssertTrue(chat.opensAsChat)
        XCTAssertTrue(chat.opens)
        XCTAssertNil(chat.closedReason)
        // A gateway from before it could relay a chat says nothing of chatReady: the row stays closed.
        XCTAssertFalse(try entry(#","hostExited":false,"mobileReady":false,"kind":"chat""#).opens)
        XCTAssertFalse(try entry(#","hostExited":true,"mobileReady":false,"kind":"chat","chatReady":true"#).opens)
        // A terminal session is never a chat, and still opens as it did.
        let terminal = try entry(#","hostExited":false,"mobileReady":true,"kind":"","chatReady":false"#)
        XCTAssertFalse(terminal.opensAsChat)
        XCTAssertTrue(terminal.opens)
    }

    @MainActor func testStartingAChatAsksForOneAndOnlyWebLinksLeaveTheApp() throws {
        let body = try JSONEncoder().encode(StartBody(provider: "Claude", cwd: "", name: "", prompt: "", chat: true))
        let sent = try JSONSerialization.jsonObject(with: body) as? [String: Any]
        XCTAssertEqual(sent?["chat"] as? Bool, true)
        XCTAssertEqual(sent?["provider"] as? String, "Claude")

        XCTAssertEqual(ChatBridge.externalURL("https://example.com/a?b=1")?.host, "example.com")
        XCTAssertNil(ChatBridge.externalURL("javascript:alert(1)"))
        XCTAssertNil(ChatBridge.externalURL("file:///etc/passwd"))
        XCTAssertNil(ChatBridge.externalURL(nil))
        let pairing = Pairing(host: "192.0.2.10", port: 7420, token: "t", deviceId: "d")
        XCTAssertEqual(ChatWebView.pageURL(pairing).absoluteString, "http://192.0.2.10:7420/mobile/mobile-chat.html")
    }

    func testThePairingQRParses() {
        let parsed = Pairing.parseQR("sessiondeck://pair?host=192.0.2.10&port=7420&code=ABCD2345")
        XCTAssertEqual(parsed?.host, "192.0.2.10")
        XCTAssertEqual(parsed?.port, 7420)
        XCTAssertEqual(parsed?.code, "ABCD2345")
        XCTAssertNil(Pairing.parseQR("https://example.com/?host=a&port=1&code=b"))
        XCTAssertNil(Pairing.parseQR("sessiondeck://pair?host=&port=7420&code=X"))
        XCTAssertNil(Pairing.parseQR("sessiondeck://pair?host=a&port=notaport&code=X"))
    }

    func testSharedInboxParsesShareURLsSanitizesFilenamesAndTracksLastSession() throws {
        let suite = "sd-inbox-test-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suite)!
        defer { defaults.removePersistentDomain(forName: suite) }

        XCTAssertEqual(SharedInbox.sanitizedFilename("../q4/report", mediaType: "application/pdf"), "report.pdf")
        XCTAssertEqual(SharedInbox.sanitizedFilename("", mediaType: "application/pdf"), "shared.pdf")
        XCTAssertEqual(SharedInbox.sanitizedFilename("photo.jpg", mediaType: "image/jpeg"), "photo.jpg")

        let shareURL = try XCTUnwrap(SharedInbox.shareURL(id: "abc123"))
        XCTAssertEqual(SharedInbox.shareId(from: shareURL), "abc123")
        XCTAssertNil(SharedInbox.shareId(from: URL(string: "sessiondeck://share?id=../escape")!))
        XCTAssertNil(SharedInbox.shareId(from: URL(string: "https://example.com/share?id=abc123")!))

        XCTAssertNil(SharedInbox.lastSession(defaults: defaults))
        SharedInbox.recordLastSession(hostId: "h-42", sessionId: "s-42", name: "My Chat", defaults: defaults)
        let saved = try XCTUnwrap(SharedInbox.lastSession(defaults: defaults))
        XCTAssertEqual(saved.hostId, "h-42")
        XCTAssertEqual(saved.sessionId, "s-42")
        XCTAssertEqual(saved.name, "My Chat")
    }

    func testMostRecentChatSessionPrefersLastOpenedThenMostRecentlyActiveChat() throws {
        func make(hostId: String, sessionId: String, stateSinceMs: Int64, readAtMs: Int64? = nil, kind: String = "chat", chatReady: Bool = true, exited: Bool = false) throws -> CatalogEntry {
            let read = readAtMs.map { ",\"readAtMs\":\($0)" } ?? ""
            let json = """
            {"hostId":"\(hostId)","sessionId":"\(sessionId)","provider":"Agy","name":"\(hostId)","modelChip":"","effort":"","state":"Completed","stateSinceMs":\(stateSinceMs),"subagents":0,"group":"","groupOrder":0,"sortPriority":0,"cwd":"","hostExited":\(exited),"mobileReady":true,"kind":"\(kind)","chatReady":\(chatReady)\(read)}
            """
            return try JSONDecoder().decode(CatalogEntry.self, from: Data(json.utf8))
        }

        let older = try make(hostId: "h-old", sessionId: "s-old", stateSinceMs: 1000)
        let newer = try make(hostId: "h-new", sessionId: "s-new", stateSinceMs: 5000)
        let term = try make(hostId: "h-term", sessionId: "s-term", stateSinceMs: 9000, kind: "", chatReady: false)
        let exited = try make(hostId: "h-dead", sessionId: "s-dead", stateSinceMs: 9999, exited: true)
        let list = [older, newer, term, exited]

        XCTAssertEqual(GatewayStore.mostRecentChatSession(in: list, preferredHostId: "h-old", preferredSessionId: nil)?.hostId, "h-old")
        XCTAssertEqual(GatewayStore.mostRecentChatSession(in: list, preferredHostId: "missing", preferredSessionId: "s-old")?.hostId, "h-old")
        XCTAssertEqual(GatewayStore.mostRecentChatSession(in: list, preferredHostId: "h-dead", preferredSessionId: nil)?.hostId, "h-new")
        XCTAssertEqual(GatewayStore.mostRecentChatSession(in: list, preferredHostId: nil, preferredSessionId: nil)?.hostId, "h-new")
        XCTAssertNil(GatewayStore.mostRecentChatSession(in: [term, exited], preferredHostId: nil, preferredSessionId: nil))
    }
}
