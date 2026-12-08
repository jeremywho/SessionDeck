import SwiftUI

@main
struct SessionDeckMobileApp: App {
    @StateObject private var gateway = GatewayStore()

    var body: some Scene {
        WindowGroup {
            RootView()
                .environmentObject(gateway)
                .preferredColorScheme(.dark)
        }
    }
}

struct RootView: View {
    @EnvironmentObject var gateway: GatewayStore
    @Environment(\.scenePhase) private var scenePhase
    @State private var autoPaired = false

    var body: some View {
        Group {
            if LaunchOptions.barOnly {
                KeyBarProbe()
            } else if gateway.pairing == nil {
                PairView()
            } else {
                SessionsView()
            }
        }
        .onOpenURL { url in
            if let id = SharedInbox.shareId(from: url) {
                Task { await gateway.receiveShare(id: id) }
            }
        }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active {
                Task {
                    await gateway.choosePath()
                    await gateway.refresh()
                    await gateway.loadPage()
                    await gateway.receiveShare()
                }
            }
        }
        .task {
            AudioSessionLog.watch()
            Task { await gateway.receiveShare() }
            if let text = LaunchOptions.clipboard { UIPasteboard.general.string = text; LaunchOptions.log("clipboard set to \(text.debugDescription)") }
            if LaunchOptions.openSettings, let url = URL(string: UIApplication.openSettingsURLString) {
                try? await Task.sleep(nanoseconds: 1_000_000_000)
                await UIApplication.shared.open(url)
            }
            guard !autoPaired, gateway.pairing == nil, let p = LaunchOptions.pair else { return }
            autoPaired = true
            do {
                try await gateway.pair(host: p.host, port: p.port, code: p.code, deviceName: "launch-argument test")
                LaunchOptions.log("paired \(p.host):\(p.port)")
            } catch {
                LaunchOptions.log("pair failed: \(error.localizedDescription)")
            }
        }
    }
}
