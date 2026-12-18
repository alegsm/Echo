import AVFAudio
import Foundation
import Speech

enum Backend {
    static var available: Bool { SpeechTranscriber.isAvailable }
    static var limit: Int { AssetInventory.maximumReservedLocales }

    static func supported() async -> [Locale] { await SpeechTranscriber.supportedLocales }
    static func reserved() async -> [Locale] { await AssetInventory.reservedLocales }
    static func reserve(_ locale: Locale) async throws -> Bool {
        try await AssetInventory.reserve(locale: locale)
    }
}

struct Module {
    let locale: Locale
    private let transcriber: SpeechTranscriber

    init(locale: Locale) {
        self.locale = locale
        transcriber = SpeechTranscriber(locale: locale, preset: .transcription)
    }

    var selectedLocales: [Locale] { transcriber.selectedLocales }

    func status() async -> AssetState {
        switch await AssetInventory.status(forModules: [transcriber]) {
        case .installed: .installed
        case .supported: .supported
        case .downloading: .downloading
        case .unsupported: .unsupported
        @unknown default: .unsupported
        }
    }

    func installationRequest() async throws -> AssetInstallationRequest? {
        try await AssetInventory.assetInstallationRequest(supporting: [transcriber])
    }

    func formats() async -> [AVAudioFormat] {
        await transcriber.availableCompatibleAudioFormats
    }

    func recognize(_ buffers: [AVAudioPCMBuffer]) async throws -> Data {
        let analyzer = SpeechAnalyzer(modules: [transcriber])
        let results = transcriber.results
        let reader = Task {
            try await collectFinals(results.map { result in
                result.isFinal ? String(result.text.characters) : nil
            })
        }
        do {
            let input = AsyncStream<AnalyzerInput> { continuation in
                for buffer in buffers { continuation.yield(AnalyzerInput(buffer: buffer)) }
                continuation.finish()
            }
            try await analyzer.start(inputSequence: input)
            try await analyzer.finalizeAndFinishThroughEndOfInput()
            return try await reader.value
        } catch {
            reader.cancel()
            await analyzer.cancelAndFinishNow()
            throw Reply.failed
        }
    }
}
