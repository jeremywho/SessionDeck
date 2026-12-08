import XCTest
import SwiftUI
@testable import SessionDeckMobile

final class ReadSyncTests: XCTestCase {
    private func entry(state: String = "Completed", sinceMs: Int64, readAtMs: Int64?, exited: Bool = false, provider: String = "Claude", sessionId: String = "s1", kind: String? = nil, mobileReady: Bool = true, chatReady: Bool? = nil) throws -> CatalogEntry {
        let read = readAtMs.map { ",\"readAtMs\":\($0)" } ?? ""
        let kindJson = kind.map { ",\"kind\":\"\($0)\"" } ?? ""
        let chatJson = chatReady.map { ",\"chatReady\":\($0)" } ?? ""
        let json = """
        {"hostId":"h1","sessionId":"\(sessionId)","provider":"\(provider)","name":"alpha","modelChip":"","effort":"","state":"\(state)","stateSinceMs":\(sinceMs),"subagents":0,"group":"","groupOrder":0,"sortPriority":0,"cwd":"","hostExited":\(exited),"mobileReady":\(mobileReady)\(read)\(kindJson)\(chatJson)}
        """
        return try JSONDecoder().decode(CatalogEntry.self, from: Data(json.utf8))
    }

    private func at(_ ms: Int64) -> Date { Date(timeIntervalSince1970: Double(ms) / 1000) }

    func testAnOlderGatewaysEntryDecodesWithoutAReadTime() throws {
        XCTAssertNil(try entry(sinceMs: 1000, readAtMs: nil).readAtMs)
        XCTAssertEqual(try entry(sinceMs: 1000, readAtMs: 900).readAtMs, 900)
    }

    func testReadOnTheDesktopIsReadHere() throws {
        // Finished at 1000; the deck says someone looked at 1500; this phone never opened it.
        XCTAssertFalse(GatewayStore.unread(try entry(sinceMs: 1000, readAtMs: 1500), seenHere: nil))
        // Finished again at 2000, after that look: unread once more.
        XCTAssertTrue(GatewayStore.unread(try entry(sinceMs: 2000, readAtMs: 1500), seenHere: nil))
    }

    func testTheLaterOfThisPhonesLookAndTheDecksCounts() throws {
        XCTAssertFalse(GatewayStore.unread(try entry(sinceMs: 2000, readAtMs: 1500), seenHere: at(2500)))
        XCTAssertFalse(GatewayStore.unread(try entry(sinceMs: 2000, readAtMs: 2500), seenHere: at(100)))
        XCTAssertTrue(GatewayStore.unread(try entry(sinceMs: 3000, readAtMs: 2500), seenHere: at(100)))
    }

    func testNeverSeenAnywhereIsUnreadAndOnlyFinishedLiveSessionsBadge() throws {
        XCTAssertTrue(GatewayStore.unread(try entry(sinceMs: 1000, readAtMs: nil), seenHere: nil))
        XCTAssertTrue(GatewayStore.unread(try entry(sinceMs: 1000, readAtMs: 0), seenHere: nil))
        XCTAssertFalse(GatewayStore.unread(try entry(state: "Working", sinceMs: 1000, readAtMs: nil), seenHere: nil))
        XCTAssertFalse(GatewayStore.unread(try entry(sinceMs: 1000, readAtMs: nil, exited: true), seenHere: nil))
        XCTAssertFalse(GatewayStore.unread(try entry(sinceMs: 1000, readAtMs: nil, sessionId: ""), seenHere: nil))
        XCTAssertFalse(GatewayStore.unread(try entry(sinceMs: 0, readAtMs: nil), seenHere: nil))
    }

    func testAgyChatSessionsBadgeUnreadTheSameWayAsDesktop() throws {
        let agyUnread = try entry(sinceMs: 2000, readAtMs: 1500, provider: "Agy", kind: "chat", mobileReady: false, chatReady: true)
        XCTAssertTrue(agyUnread.opens)
        XCTAssertTrue(agyUnread.opensAsChat)
        XCTAssertTrue(GatewayStore.unread(agyUnread, seenHere: nil))

        let agyRead = try entry(sinceMs: 1000, readAtMs: 1500, provider: "Agy", kind: "chat", mobileReady: false, chatReady: true)
        XCTAssertFalse(GatewayStore.unread(agyRead, seenHere: nil))
    }

    func testUnreadRowUsesDesktopUnreadColorsInsteadOfCompletedGreen() {
        XCTAssertEqual(SessionRowView.color(for: "Completed", unread: true, scheme: .dark), SessionRowView.unreadAccent(for: .dark))
        XCTAssertNotEqual(SessionRowView.color(for: "Completed", unread: true, scheme: .dark), SessionRowView.color(for: "Completed", unread: false, scheme: .dark))
        XCTAssertEqual(SessionRowView.color(for: "Completed", unread: true, scheme: .light), SessionRowView.unreadAccent(for: .light))
        XCTAssertNotEqual(SessionRowView.color(for: "Completed", unread: true, scheme: .light), SessionRowView.color(for: "Completed", unread: false, scheme: .light))
        XCTAssertNotEqual(SessionRowView.unreadRowTint(for: .dark), SessionRowView.unreadRowTint(for: .light))
    }
}
