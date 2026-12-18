import Darwin
import Foundation
import Synchronization

let replyLimit = 65_536
let labelLimit = 128
private let preamble = Data("EASP\u{1}\0".utf8)

enum Command: UInt16 {
    case open = 1, run, finish, catalog, status, install, cancel

    func accepts(_ count: Int) -> Bool {
        switch self {
        case .open, .status, .install: (1...labelLimit).contains(count)
        case .run: (2...1_952_000).contains(count) && count.isMultiple(of: 2)
        case .finish, .catalog, .cancel: count == 0
        }
    }
}

enum Reply: UInt16, Error {
    case ready = 0x8001, text, silence, finished, locales, state, installed
    case notReady = 0x8101, invalid, failed, unavailable, unknown, installFailed, cancelled, full
}

struct Frame {
    let command: Command
    let payload: Data

    init(allow: Set<Command>) throws {
        let header = try Self.read(12)
        guard header.starts(with: preamble),
              let op = Command(rawValue: header.withUnsafeBytes {
                  $0.loadUnaligned(fromByteOffset: 6, as: UInt16.self)
              }), allow.contains(op) else { throw Reply.invalid }
        let count = header.withUnsafeBytes { Int($0.loadUnaligned(fromByteOffset: 8, as: UInt32.self)) }
        guard op.accepts(count) else { throw Reply.invalid }
        command = op
        payload = try Self.read(count)
    }

    private static func read(_ count: Int) throws -> Data {
        var bytes = Data(count: count)
        try bytes.withUnsafeMutableBytes { buffer in
            var offset = 0
            while offset < count {
                let n = Darwin.read(STDIN_FILENO, buffer.baseAddress! + offset, count - offset)
                if n < 0 && errno == EINTR { continue }
                guard n > 0 else { throw Reply.invalid }
                offset += n
            }
        }
        return bytes
    }

    func label() throws -> String {
        guard let tag = String(data: payload, encoding: .ascii), validLabel(tag) else {
            throw Reply.invalid
        }
        return tag
    }
}

struct Pipe: Sendable {
    let output: Int32

    func send(_ reply: Reply, _ payload: Data = Data()) {
        guard payload.count <= replyLimit else { _exit(1) }
        var frame = preamble
        withUnsafeBytes(of: reply.rawValue.littleEndian) { frame.append(contentsOf: $0) }
        withUnsafeBytes(of: UInt32(payload.count).littleEndian) { frame.append(contentsOf: $0) }
        frame.append(payload)
        frame.withUnsafeBytes { bytes in
            var offset = 0
            while offset < bytes.count {
                let n = Darwin.write(output, bytes.baseAddress! + offset, bytes.count - offset)
                if n < 0 && errno == EINTR { continue }
                guard n > 0 else { _exit(1) }
                offset += n
            }
        }
    }

    func end(_ reply: Reply, _ status: AssetState? = nil) -> Never {
        send(reply, Data((status?.rawValue ?? "").utf8))
        _exit(reply.rawValue >= Reply.notReady.rawValue ? 1 : 0)
    }

    // The download may be suspended in the framework. Keep control input off its executor.
    func install(_ tag: String) async -> Never {
        let task = Task { try await installAssets(tag) }
        let interruption = Mutex<Reply?>(nil)
        Thread.detachNewThread {
            let reason: Reply
            do {
                _ = try Frame(allow: [.cancel])
                reason = .cancelled
            } catch {
                reason = .invalid
            }
            interruption.withLock { $0 = reason }
            task.cancel()
        }
        let result = await task.result
        // This task was never cancelled. Probe anew even after failure or cancellation.
        let state = try? await exactModule(tag).status()
        if let reason = interruption.withLock({ $0 }) {
            end(reason, reason == .invalid ? nil : state)
        }
        switch result {
        case .success: end(state == .installed ? .installed : .installFailed, state)
        case .failure(let error):
            let reply = error as? Reply ?? .installFailed
            end(reply, reply == .unknown || reply == .unavailable ? nil : state)
        }
    }

    func serve() async throws {
        let request = try Frame(allow: [.catalog, .status, .install, .open])
        switch request.command {
        case .catalog:
            send(.locales, try await catalog())
            return
        case .status:
            end(.state, try await exactModule(request.label()).status())
        case .install:
            await install(try request.label())
        case .open:
            let tag = try request.label()
            _ = try await readyModule(tag)
            send(.ready)
            while true {
                let next = try Frame(allow: [.run, .finish])
                if next.command == .finish { end(.finished) }
                let module = try await readyModule(tag)
                let buffers = try pcmBuffers(next.payload, compatible: await module.formats())
                let text = try await module.recognize(buffers)
                if text.allSatisfy({ $0 == 32 || (9...13).contains($0) }) {
                    send(.silence)
                } else {
                    send(.text, text)
                }
            }
        default: throw Reply.invalid
        }
    }

    private func readyModule(_ tag: String) async throws -> Module {
        let module = try await exactModule(tag)
        let status = await module.status()
        guard status == .installed else { end(.notReady, status) }
        return module
    }
}

@main
enum Helper {
    static func main() async {
        let parent = getppid()
        guard parent > 1, CommandLine.arguments.count == 1 else { _exit(1) }
        Thread.detachNewThread {
            while getppid() == parent { usleep(200_000) }
            _exit(1)
        }
        signal(SIGPIPE, SIG_IGN)
        let output = dup(STDOUT_FILENO)
        let sink = Darwin.open("/dev/null", O_WRONLY)
        guard output >= 3, sink >= 3, dup2(sink, STDOUT_FILENO) >= 0,
              dup2(sink, STDERR_FILENO) >= 0 else { _exit(1) }
        close(sink)
        let pipe = Pipe(output: output)
        do {
            try await pipe.serve()
            _exit(0)
        } catch {
            pipe.end(error as? Reply ?? .failed)
        }
    }
}
