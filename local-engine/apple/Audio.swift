import AVFAudio
import Foundation

// A nil piece is a provisional result. A stream failure invalidates all preceding text.
func collectFinals(_ results: some AsyncSequence<String?, any Error>) async throws -> Data {
    var bytes = Data()
    var provisional = false
    for try await result in results {
        provisional = result == nil
        guard let piece = result else { continue }
        guard piece.utf8.count <= replyLimit - bytes.count, !piece.utf8.contains(0) else {
            throw Reply.failed
        }
        bytes.append(contentsOf: piece.utf8)
    }
    guard !provisional else { throw Reply.failed }
    return bytes
}

func pcmBuffers(_ data: Data, compatible formats: [AVAudioFormat]) throws -> [AVAudioPCMBuffer] {
    let frames = AVAudioFrameCount(data.count / 2)
    guard let native = AVAudioFormat(commonFormat: .pcmFormatInt16, sampleRate: 16_000,
                                     channels: 1, interleaved: true),
          let input = AVAudioPCMBuffer(pcmFormat: native, frameCapacity: frames),
          let samples = input.int16ChannelData?[0] else { throw Reply.failed }
    input.frameLength = frames
    data.copyBytes(to: UnsafeMutableRawBufferPointer(start: samples, count: data.count))
    if formats.contains(native) { return [input] }

    guard let target = formats.first,
          let converter = AVAudioConverter(from: native, to: target) else { throw Reply.failed }
    var supplied = false
    var output = [AVAudioPCMBuffer]()
    while true {
        guard let buffer = AVAudioPCMBuffer(pcmFormat: target, frameCapacity: 8192) else {
            throw Reply.failed
        }
        let status = converter.convert(to: buffer, error: nil) { _, state in
            if supplied {
                state.pointee = .endOfStream
                return nil
            }
            supplied = true
            state.pointee = .haveData
            return input
        }
        if buffer.frameLength > 0 { output.append(buffer) }
        switch status {
        case .endOfStream:
            guard !output.isEmpty else { throw Reply.failed }
            return output
        case .haveData, .inputRanDry:
            guard buffer.frameLength > 0 else { throw Reply.failed }
        default: throw Reply.failed
        }
    }
}
