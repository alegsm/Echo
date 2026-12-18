import Foundation

enum AssetState: String {
    case unsupported, supported, downloading, installed
}

func validLabel(_ label: String) -> Bool {
    (1...labelLimit).contains(label.utf8.count) && label.utf8.allSatisfy {
        (65...90).contains($0) || (97...122).contains($0) || (48...57).contains($0) || $0 == 45
    }
}

func label(_ locale: Locale) -> String {
    locale.identifier(.bcp47)
}

private func supported() async throws -> [String: Locale] {
    guard Backend.available else { throw Reply.unavailable }
    var locales = [String: Locale]()
    for locale in await Backend.supported() {
        let tag = label(locale)
        guard validLabel(tag), locales.updateValue(locale, forKey: tag) == nil else {
            throw Reply.unavailable
        }
    }
    return locales
}

private func exact(_ locale: Locale) throws -> Module {
    let module = Module(locale: locale)
    guard module.selectedLocales.map(label) == [label(locale)] else { throw Reply.unknown }
    return module
}

func exactModule(_ tag: String) async throws -> Module {
    guard let locale = try await supported()[tag] else { throw Reply.unknown }
    return try exact(locale)
}

func catalog() async throws -> Data {
    var rows = Data()
    for (tag, locale) in try await supported().sorted(by: { $0.key < $1.key }) {
        let status = await (try? exact(locale))?.status() ?? .unsupported
        rows.append(contentsOf: "\(tag)\t\(status.rawValue)\n".utf8)
        guard rows.count <= replyLimit else { throw Reply.unavailable }
    }
    return rows
}

func installAssets(_ tag: String) async throws {
    let module = try await exactModule(tag)
    switch await module.status() {
    case .installed: return
    case .supported: break
    case .downloading, .unsupported: throw Reply.installFailed
    }
    let reserved = await Backend.reserved()
    if !reserved.map(label).contains(tag) {
        guard reserved.count < Backend.limit else { throw Reply.full }
        try Task.checkCancellation()
        guard try await Backend.reserve(module.locale) else { throw Reply.installFailed }
    }
    try Task.checkCancellation()
    guard let request = try await module.installationRequest() else { return }
    try await withTaskCancellationHandler {
        try Task.checkCancellation()
        try await request.downloadAndInstall()
    } onCancel: {
        request.progress.cancel()
    }
}
