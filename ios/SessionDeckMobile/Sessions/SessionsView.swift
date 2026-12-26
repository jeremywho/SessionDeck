import SwiftUI

struct SessionsView: View {
    @EnvironmentObject var gateway: GatewayStore
    @Environment(\.colorScheme) private var colorScheme
    @State private var showForget = false
    @State private var path: [CatalogEntry] = []
    @State private var autoOpened = false
    @State private var awaitingHost: String?
    @State private var startError: String?
    @State private var confirmEnd: CatalogEntry?
    @State private var endError: String?
    @State private var activePage: PhonePageInfo?

    /// "0.1.0 (57) 905e217": marketing version, commit count, commit, as build.sh stamps them.
    static var buildLabel: String {
        let info = Bundle.main.infoDictionary ?? [:]
        let version = info["CFBundleShortVersionString"] as? String ?? "?"
        let build = info["CFBundleVersion"] as? String ?? "?"
        let commit = info["SDCommit"] as? String ?? "dev"
        return "Build \(version) (\(build)) \(commit)"
    }

    private func routePendingShareIfReady() {
        guard gateway.pendingShare != nil else { return }
        if path.last?.opensAsChat == true { return }
        let recent = SharedInbox.lastSession()
        guard let target = GatewayStore.mostRecentChatSession(
            in: gateway.sessions,
            preferredHostId: recent?.hostId,
            preferredSessionId: recent?.sessionId
        ) else { return }
        path = [target]
    }

    private func start(_ provider: String, chat: Bool = false) {
        Task {
            do { awaitingHost = try await gateway.startSession(provider: provider, cwd: "", name: "", prompt: "", chat: chat) }
            catch { startError = error.localizedDescription }
        }
    }

    private func end(_ entry: CatalogEntry) {
        Task {
            do { try await gateway.endSession(entry) }
            catch { endError = error.localizedDescription }
        }
    }

    private var grouped: [(name: String, order: Int, entries: [CatalogEntry])] {
        var byGroup: [String: (order: Int, entries: [CatalogEntry])] = [:]
        for e in gateway.sessions {
            var slot = byGroup[e.group] ?? (e.groupOrder, [])
            slot.entries.append(e)
            byGroup[e.group] = slot
        }
        return byGroup.map { (name: $0.key, order: $0.value.order, entries: $0.value.entries) }.sorted { $0.order < $1.order }
    }

    var body: some View {
        NavigationStack(path: $path) {
            List {
                if !gateway.connected {
                    Section {
                        HStack {
                            Label(gateway.lastError ?? "Connecting to the gateway…", systemImage: "wifi.exclamationmark").foregroundStyle(.orange)
                            Spacer()
                            Button("Retry") { Task { await gateway.reconnectNow() } }.buttonStyle(.bordered)
                        }
                    }
                }
                if let load = gateway.machine {
                    Section { MachineLoadView(load: load).padding(.vertical, 2) }
                }
                if let awaitingHost, !gateway.sessions.contains(where: { $0.hostId == awaitingHost }) {
                    Section { Label("Starting the session on the deck…", systemImage: "hourglass").foregroundStyle(.secondary) }
                }
                ForEach(grouped, id: \.name) { group in
                    Section(group.name.isEmpty ? "" : group.name) {
                        ForEach(group.entries) { entry in
                            let isUnread = entry.opens && gateway.isUnread(entry)
                            Group {
                                if entry.opens {
                                    NavigationLink(value: entry) { SessionRowView(entry: entry, unread: isUnread) }
                                } else {
                                    SessionRowView(entry: entry, unread: false)
                                        .opacity(0.45)
                                        .overlay(alignment: .bottomTrailing) {
                                            Text(entry.closedReason ?? "")
                                                .font(.caption2).foregroundStyle(.secondary)
                                        }
                                }
                            }
                            .listRowBackground(isUnread ? SessionRowView.unreadRowTint(for: colorScheme) : nil)
                            .swipeActions(edge: .leading, allowsFullSwipe: true) {
                                if isUnread {
                                    Button { gateway.markViewed(entry.sessionId) } label: { Label("Read", systemImage: "checkmark.circle") }
                                        .tint(SessionRowView.unreadAccent(for: colorScheme))
                                        .accessibilityLabel("Mark as read")
                                }
                            }
                            // Close and end the session. Something still at work is asked about first; anything else just goes.
                            .swipeActions(edge: .trailing, allowsFullSwipe: true) {
                                Button {
                                    if entry.endNeedsConfirmation { confirmEnd = entry } else { end(entry) }
                                } label: { Label("End", systemImage: "xmark") }
                                .tint(.red)
                                .accessibilityLabel("Close and end session")
                            }
                        }
                    }
                }
            }
            .listStyle(.insetGrouped)
            .navigationTitle("Sessions")
            .navigationDestination(for: CatalogEntry.self) { entry in
                if entry.opensAsChat { ChatScreen(entry: entry) } else { TerminalScreen(entry: entry) }
            }
            .refreshable { await gateway.refresh(); await gateway.loadPage() }
            .sheet(item: $activePage) { page in
                PageSheet(page: page).environmentObject(gateway)
            }
            .toolbar {
                if gateway.pages.count <= 2 {
                    ForEach(gateway.pages) { page in
                        ToolbarItem(placement: .topBarTrailing) {
                            Button { activePage = page } label: { Image(systemName: page.effectiveIcon) }
                                .accessibilityLabel(page.name)
                        }
                    }
                } else {
                    ToolbarItem(placement: .topBarTrailing) {
                        Menu {
                            ForEach(gateway.pages) { page in
                                Button { activePage = page } label: { Label(page.name, systemImage: page.effectiveIcon) }
                            }
                        } label: { Image(systemName: "chart.bar") }
                            .accessibilityLabel("Dashboards")
                    }
                }
                ToolbarItem(placement: .topBarTrailing) {
                    // The deck's own "+" right-click: a new session in the home folder with the deck's flags.
                    Menu {
                        Section {
                            Button { start("Claude", chat: true) } label: { Label("New Claude chat", systemImage: "bubble.left") }
                            Button { start("Heretic", chat: true) } label: { Label("New Claude Heretic chat", systemImage: "bubble.left") }
                            Button { start("Codex", chat: true) } label: { Label("New Codex chat", systemImage: "bubble.left") }
                            Button { start("Agy", chat: true) } label: { Label("New AGY chat", systemImage: "bubble.left") }
                            Button { start("OpenCode", chat: true) } label: { Label("New OpenCode chat", systemImage: "bubble.left") }
                            Button { start("Aeh", chat: true) } label: { Label("New AEH chat", systemImage: "bubble.left") }
                        }
                        Section {
                            Button { start("Claude") } label: { Label("New Claude session", systemImage: "sparkle") }
                            Button { start("Heretic") } label: { Label("New Claude Heretic session", systemImage: "sparkle") }
                            Button { start("Codex") } label: { Label("New Codex session", systemImage: "diamond") }
                            Button { start("Agy") } label: { Label("New AGY session", systemImage: "diamond.inset.filled") }
                            Button { start("Shell") } label: { Label("New terminal", systemImage: "terminal") }
                        }
                    } label: { Image(systemName: "plus") }
                        .disabled(!gateway.connected)
                        .accessibilityLabel("New session")
                }
                ToolbarItem(placement: .topBarTrailing) {
                    Menu {
                        if gateway.sessions.contains(where: { $0.opens && gateway.isUnread($0) }) {
                            Button { gateway.markAllRead() } label: { Label("Mark all as read", systemImage: "checkmark.circle") }
                        }
                        Text(Self.buildLabel)
                        if gateway.usesRelay {
                            Text(gateway.pathLabel ?? "")
                        } else {
                            Button(role: .destructive) { showForget = true } label: { Label("Forget this deck", systemImage: "xmark.circle") }
                        }
                    } label: { Image(systemName: "ellipsis.circle") }
                }
                ToolbarItem(placement: .topBarLeading) {
                    Circle().fill(gateway.connected ? Color.green : Color.gray).frame(width: 8, height: 8)
                        .accessibilityLabel(gateway.connected ? "Live" : "Disconnected")
                }
            }
            .confirmationDialog("Forget this deck?", isPresented: $showForget, titleVisibility: .visible) {
                Button("Forget", role: .destructive) { gateway.forgetPairing() }
            }
            .confirmationDialog(confirmEnd.map { $0.state == "Awaiting" ? "It is waiting for an answer. End it anyway?" : "It is still working. End it anyway?" } ?? "",
                                isPresented: Binding(get: { confirmEnd != nil }, set: { if !$0 { confirmEnd = nil } }), titleVisibility: .visible) {
                Button("Close and end session", role: .destructive) { if let entry = confirmEnd { end(entry) }; confirmEnd = nil }
                Button("Cancel", role: .cancel) { confirmEnd = nil }
            } message: { Text(confirmEnd.map { $0.name.isEmpty ? $0.provider : $0.name } ?? "") }
            .alert("Could not end the session", isPresented: Binding(get: { endError != nil }, set: { if !$0 { endError = nil } })) {
                Button("OK") { endError = nil }
            } message: { Text(endError ?? "") }
            .alert("Could not start the session", isPresented: Binding(get: { startError != nil }, set: { if !$0 { startError = nil } })) {
                Button("OK") { startError = nil }
            } message: { Text(startError ?? "") }
            .task { await gateway.refresh(); await gateway.loadPage(); routePendingShareIfReady() }
            .onChange(of: gateway.connected) { _, connected in
                if connected { Task { await gateway.loadPage() } }
            }
            .onChange(of: gateway.pendingShare) { _, _ in
                routePendingShareIfReady()
            }
            .onChange(of: gateway.sessions) { _, sessions in
                if let hostId = awaitingHost, let entry = sessions.first(where: { $0.hostId == hostId }) {
                    awaitingHost = nil
                    if entry.opens { path = [entry] }
                }
                routePendingShareIfReady()
                guard !autoOpened, let hostId = LaunchOptions.open, let entry = sessions.first(where: { $0.hostId == hostId }) else { return }
                autoOpened = true
                LaunchOptions.log("listed \(sessions.count) sessions, opening \(hostId)")
                path = [entry]
                if let after = LaunchOptions.closeAfter {
                    DispatchQueue.main.asyncAfter(deadline: .now() + after) { LaunchOptions.log("closing the session screen"); path = [] }
                }
            }
        }
    }
}

struct SessionRowView: View {
    @Environment(\.colorScheme) private var colorScheme
    let entry: CatalogEntry
    let unread: Bool

    static func unreadAccent(for scheme: ColorScheme) -> Color {
        scheme == .light
            ? Color(red: 0x6E / 255.0, green: 0x3B / 255.0, blue: 0xD6 / 255.0)
            : Color(red: 0xB3 / 255.0, green: 0x88 / 255.0, blue: 0xFF / 255.0)
    }

    static func unreadRowTint(for scheme: ColorScheme) -> Color {
        scheme == .light
            ? Color(red: 0xEF / 255.0, green: 0xE8 / 255.0, blue: 0xFC / 255.0)
            : Color(red: 0x2A / 255.0, green: 0x24 / 255.0, blue: 0x40 / 255.0)
    }

    static func color(for state: String, unread: Bool = false, scheme: ColorScheme = .dark) -> Color {
        if state == "Completed" && unread { return unreadAccent(for: scheme) }
        switch state {
        case "Working", "Scheduled":
            return scheme == .light
                ? Color(red: 0x2F / 255.0, green: 0x7F / 255.0, blue: 0xE0 / 255.0)
                : Color(red: 0x4F / 255.0, green: 0x9B / 255.0, blue: 0xF0 / 255.0)
        case "Awaiting":
            return scheme == .light
                ? Color(red: 0xB9 / 255.0, green: 0x81 / 255.0, blue: 0x1A / 255.0)
                : Color(red: 0xD6 / 255.0, green: 0xA2 / 255.0, blue: 0x3C / 255.0)
        case "Completed":
            return scheme == .light
                ? Color(red: 0x1F / 255.0, green: 0x9D / 255.0, blue: 0x57 / 255.0)
                : Color(red: 0x47 / 255.0, green: 0xB5 / 255.0, blue: 0x6E / 255.0)
        case "Error":
            return scheme == .light
                ? Color(red: 0xCF / 255.0, green: 0x4B / 255.0, blue: 0x32 / 255.0)
                : Color(red: 0xE2 / 255.0, green: 0x66 / 255.0, blue: 0x4E / 255.0)
        default:
            return scheme == .light
                ? Color(red: 0x6C / 255.0, green: 0x72 / 255.0, blue: 0x7C / 255.0)
                : Color(red: 0x82 / 255.0, green: 0x88 / 255.0, blue: 0x92 / 255.0)
        }
    }

    private var showUnread: Bool { entry.state == "Completed" && unread }

    var body: some View {
        let accent = Self.unreadAccent(for: colorScheme)
        HStack(spacing: 10) {
            SessionStatusGlyph(state: entry.state, unread: showUnread, colorScheme: colorScheme)
            Text(entry.providerGlyph).font(.system(size: 13)).foregroundStyle(.secondary).frame(width: 14)
            VStack(alignment: .leading, spacing: 2) {
                Text(entry.name.isEmpty ? entry.provider : entry.name)
                    .font(.body.weight(showUnread ? .semibold : .regular))
                    .foregroundStyle(showUnread ? accent : .primary)
                    .lineLimit(1)
                HStack(spacing: 6) {
                    if !entry.modelChip.isEmpty { Text(entry.modelChip) }
                    if !entry.effort.isEmpty { Text(entry.effort) }
                    if showUnread {
                        Text("Unread").fontWeight(.semibold).foregroundStyle(accent)
                    } else {
                        Text(entry.state)
                    }
                    if entry.subagents > 0 { Text("\(entry.subagents) working") }
                }
                .font(.caption).foregroundStyle(.secondary)
            }
            Spacer()
        }
        .padding(.vertical, 2)
    }
}

private struct SessionStatusGlyph: View {
    let state: String
    let unread: Bool
    let colorScheme: ColorScheme

    var body: some View {
        let color = SessionRowView.color(for: state, unread: unread, scheme: colorScheme)
        ZStack {
            switch state {
            case "Completed":
                Circle().fill(color)
                Image(systemName: "checkmark")
                    .font(.system(size: 9.5, weight: .bold))
                    .foregroundStyle(.white)
            case "Working":
                Circle().fill(color)
                Image(systemName: "play.fill")
                    .font(.system(size: 8))
                    .foregroundStyle(.white)
                    .offset(x: 0.75)
            case "Awaiting":
                Circle().strokeBorder(color, lineWidth: 2)
            case "Scheduled":
                Circle().strokeBorder(color, lineWidth: 2)
                Circle().fill(color).frame(width: 6, height: 6)
            case "Error":
                Circle().fill(color)
                Text("!")
                    .font(.system(size: 11, weight: .bold))
                    .foregroundStyle(.white)
            default:
                Circle().strokeBorder(color, lineWidth: 2)
            }
        }
        .frame(width: 18, height: 18)
        .accessibilityLabel(state == "Completed" && unread ? "Unread" : state)
    }
}
