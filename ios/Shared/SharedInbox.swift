import Foundation

/// Shared types and Gateway staging client used by both the iOS Share Extension and the main app.
/// Files and text shared from other apps are staged via `POST /share` on the authenticated Gateway
/// and consumed by the main app (`GET /share/<id>` or `GET /share/latest`) into the most recent chat.
enum SharedInbox {
    static let urlScheme = "sessiondeck"
    static let maxFileBytes = 20 * 1024 * 1024
    private static let lastSessionKey = "sd.lastSession"

    struct LastSession: Codable, Equatable {
        let hostId: String
        let sessionId: String
        let name: String
        let updatedAt: TimeInterval
    }

    struct RemoteShareFile: Codable, Equatable {
        let name: String
        let mediaType: String
        let data: String
    }

    struct RemoteSharePayload: Codable, Equatable {
        let id: String
        let text: String
        let files: [RemoteShareFile]
    }

    private struct StageRequest: Encodable {
        let text: String
        let files: [RemoteShareFile]
    }

    private struct StageResponse: Decodable {
        let id: String
    }

    static func recordLastSession(hostId: String, sessionId: String, name: String, defaults: UserDefaults = .standard) {
        guard !hostId.isEmpty else { return }
        let value = LastSession(hostId: hostId, sessionId: sessionId, name: name, updatedAt: Date().timeIntervalSince1970)
        if let encoded = try? JSONEncoder().encode(value) {
            defaults.set(encoded, forKey: lastSessionKey)
        }
    }

    static func lastSession(defaults: UserDefaults = .standard) -> LastSession? {
        guard let data = defaults.data(forKey: lastSessionKey) else { return nil }
        return try? JSONDecoder().decode(LastSession.self, from: data)
    }

    static func shareURL(id: String) -> URL? {
        var comps = URLComponents()
        comps.scheme = urlScheme
        comps.host = "share"
        comps.queryItems = [URLQueryItem(name: "id", value: id)]
        return comps.url
    }

    static func shareId(from url: URL) -> String? {
        guard url.scheme?.lowercased() == urlScheme, url.host?.lowercased() == "share" else { return nil }
        let comps = URLComponents(url: url, resolvingAgainstBaseURL: false)
        let id = comps?.queryItems?.first(where: { $0.name == "id" })?.value?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return isSafeId(id) ? id : nil
    }

    static func stageRemote(
        baseURL: URL,
        token: String,
        text: String,
        files: [(name: String, mediaType: String, data: Data)],
        session: URLSession = .shared
    ) async throws -> String {
        let encodedFiles: [RemoteShareFile] = files.compactMap { item in
            guard !item.data.isEmpty, item.data.count <= maxFileBytes else { return nil }
            let cleanName = sanitizedFilename(item.name, mediaType: item.mediaType)
            return RemoteShareFile(name: cleanName, mediaType: item.mediaType, data: item.data.base64EncodedString())
        }
        let cleanText = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !cleanText.isEmpty || !encodedFiles.isEmpty else {
            throw NSError(domain: "SharedInbox", code: 1, userInfo: [NSLocalizedDescriptionKey: "Nothing to share"])
        }

        var request = URLRequest(url: baseURL.appendingPathComponent("share"))
        request.httpMethod = "POST"
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.timeoutInterval = 30
        request.httpBody = try JSONEncoder().encode(StageRequest(text: cleanText, files: encodedFiles))

        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw NSError(domain: "SharedInbox", code: 2, userInfo: [NSLocalizedDescriptionKey: "Gateway unreachable"])
        }
        guard http.statusCode == 201 else {
            throw NSError(domain: "SharedInbox", code: http.statusCode, userInfo: [NSLocalizedDescriptionKey: "Gateway returned HTTP \(http.statusCode)"])
        }
        return try JSONDecoder().decode(StageResponse.self, from: data).id
    }

    static func fetchRemote(
        baseURL: URL,
        token: String,
        id: String?,
        session: URLSession = .shared
    ) async -> RemoteSharePayload? {
        let path: String
        if let id, isSafeId(id) {
            path = "share/\(id)"
        } else {
            path = "share/latest"
        }
        var request = URLRequest(url: baseURL.appendingPathComponent(path))
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        request.timeoutInterval = 15
        guard let (data, response) = try? await session.data(for: request),
              let http = response as? HTTPURLResponse,
              http.statusCode == 200 else { return nil }
        return try? JSONDecoder().decode(RemoteSharePayload.self, from: data)
    }

    static func sanitizedFilename(_ raw: String, mediaType: String) -> String {
        let base = (raw as NSString).lastPathComponent.trimmingCharacters(in: .whitespacesAndNewlines)
        let allowed = CharacterSet.alphanumerics.union(CharacterSet(charactersIn: "._- ()"))
        let cleaned = String(base.unicodeScalars.filter { allowed.contains($0) }).trimmingCharacters(in: CharacterSet(charactersIn: ". "))
        let fallbackExt: String
        switch mediaType.lowercased() {
        case "application/pdf": fallbackExt = "pdf"
        case "image/jpeg": fallbackExt = "jpg"
        case "image/gif": fallbackExt = "gif"
        case "image/webp": fallbackExt = "webp"
        default: fallbackExt = "png"
        }
        var name = cleaned.isEmpty ? "shared.\(fallbackExt)" : cleaned
        if mediaType.lowercased() == "application/pdf", !name.lowercased().hasSuffix(".pdf") {
            name += ".pdf"
        }
        if name.count > 100 {
            let ext = (name as NSString).pathExtension
            let stem = String(name.prefix(ext.isEmpty ? 100 : max(1, 99 - ext.count)))
            name = ext.isEmpty ? stem : "\(stem).\(ext)"
        }
        return name
    }

    private static func isSafeId(_ id: String) -> Bool {
        !id.isEmpty && id.count <= 64 && id.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-") }
    }
}
