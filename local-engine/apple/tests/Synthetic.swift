import AVFAudio
import Foundation
import Synchronization

private let mode = ProcessInfo.processInfo.environment["FIXTURE"]!
private let british = Locale(identifier: "en_GB")
private let britishState = Mutex(AssetState.supported)
private let americanState = Mutex(AssetState.installed)

private func trace(_ event: String) {
    let fd = Int32(ProcessInfo.processInfo.environment["TRACE"]!)!
    event.withCString { _ = write(fd, $0, 1) }
}

private func block() -> Never {
    trace("B")
    while true { sleep(60) }
}

enum Backend {
    static var available: Bool { mode != "unavailable" }
    static let limit = 1

    static func supported() async -> [Locale] {
        if mode == "catalog" { block() }
        if mode == "duplicate" { return [british, Locale(identifier: "en-GB")] }
        return [Locale(identifier: "es_ES"), Locale(identifier: "fr_FR"),
                Locale(identifier: "en_US"), british]
    }

    static func reserved() async -> [Locale] {
        switch mode {
        case "reserved": [british]
        case "full": [Locale(identifier: "en_US")]
        default: []
        }
    }

    static func reserve(_ locale: Locale) async throws -> Bool {
        trace("R")
        if mode == "reserving" {
            // An OS reservation can commit despite cancellation. Never start a download after it.
            try? await Task.sleep(for: .seconds(60))
        }
        return locale.identifier == british.identifier && mode != "reserve-failed"
    }
}

struct Request: Sendable {
    let progress = Progress(totalUnitCount: 100)

    func downloadAndInstall() async throws {
        trace("D")
        switch mode {
        case "blocked", "late":
            do {
                try await Task.sleep(for: .seconds(60))
            } catch {
                if progress.isCancelled && Task.isCancelled { trace("C") }
                britishState.withLock { $0 = mode == "late" ? .installed : .downloading }
                throw error
            }
        case "failed":
            britishState.withLock { $0 = .downloading }
            throw Reply.installFailed
        case "unchanged": break
        default: britishState.withLock { $0 = .installed }
        }
    }
}

struct Module {
    let locale: Locale

    var selectedLocales: [Locale] {
        mode == "wrong-selection" ? [Locale(identifier: "en_US")] : [locale]
    }

    func status() async -> AssetState {
        switch locale.identifier {
        case "en_GB": return britishState.withLock { $0 }
        case "en_US":
            return americanState.withLock {
                let current = $0
                if mode == "evicted" { $0 = .supported }
                return current
            }
        case "es_ES": return .downloading
        default: return .unsupported
        }
    }

    func installationRequest() async throws -> Request? {
        trace("I")
        guard locale.identifier == british.identifier else { throw Reply.unknown }
        return mode == "no-request" ? nil : Request()
    }

    func formats() async -> [AVAudioFormat] {
        let converted = AVAudioFormat(standardFormatWithSampleRate: 48_000, channels: 1)!
        let native = AVAudioFormat(commonFormat: .pcmFormatInt16, sampleRate: 16_000,
                                   channels: 1, interleaved: true)!
        return mode == "convert" ? [converted] : [converted, native]
    }

    func recognize(_ buffers: [AVAudioPCMBuffer]) async throws -> Data {
        if mode == "recognize" { block() }
        let (stream, output) = AsyncThrowingStream<String?, any Error>.makeStream()
        if mode == "convert" {
            guard buffers.count > 1,
                  let samples = buffers[1].floatChannelData?[0],
                  abs(samples[100] - 0.5) < 0.01 else { throw Reply.failed }
            output.yield(String(buffers.reduce(0) { $0 + $1.frameLength }))
            output.finish()
            return try await collectFinals(stream)
        }
        guard buffers.count == 1, let samples = buffers[0].int16ChannelData?[0],
              buffers[0].format.isInterleaved, buffers[0].format.sampleRate == 16_000 else {
            throw Reply.failed
        }
        switch samples[0] {
        case -32768:
            let count = Int(buffers[0].frameLength)
            guard samples[count - 1] == 32767 else { throw Reply.failed }
            output.yield(String(count))
        case 0: break
        case 1: output.yield(" \t\r\n")
        case 2:
            output.yield(nil)
            output.yield(" one")
            output.yield(" 二 ")
        case 3: output.yield(String(repeating: "x", count: 65_536))
        case 4:
            output.yield(String(repeating: "x", count: 65_535))
            output.yield("二")
        case 5:
            output.yield("partial")
            output.finish(throwing: Reply.failed)
        case 6: output.yield("text\0")
        case 7: output.yield(nil)
        default: throw Reply.failed
        }
        output.finish()
        return try await collectFinals(stream)
    }
}
