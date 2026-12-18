#include "backend.h"
#include "protocol.h"

#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#else
#include <csignal>
#include <chrono>
#include <thread>
#include <unistd.h>
#endif

namespace {

// Reserve the original pipe for frames. Native libraries may bypass their log sink.
std::FILE* reserve_output() {
#ifdef _WIN32
    constexpr auto sink = "NUL";
    if (_setmode(_fileno(stdin), _O_BINARY) == -1 ||
        _setmode(_fileno(stdout), _O_BINARY) == -1) {
        return nullptr;
    }
    const int pipe = _dup(_fileno(stdout));
#else
    constexpr auto sink = "/dev/null";
    if (std::signal(SIGPIPE, SIG_IGN) == SIG_ERR) {
        return nullptr;
    }
    const int pipe = dup(STDOUT_FILENO);
#endif
    if (pipe < 0 || !std::freopen(sink, "wb", stderr) || !std::freopen(sink, "wb", stdout)) {
        return nullptr;
    }
#ifdef _WIN32
    return _fdopen(pipe, "wb");
#else
    return fdopen(pipe, "wb");
#endif
}

} // namespace

int main() {
#ifndef _WIN32
    // EOF can be a normal half-close while a reply is still pending. Watch
    // the parent independently, even while the backend blocks in OPEN/RUN.
    const auto parent = getppid();
    if (parent <= 1) return 1;
    std::thread([parent] {
        for (;;) {
            std::this_thread::sleep_for(std::chrono::milliseconds(250));
            if (getppid() != parent) _exit(1);
        }
    }).detach();
#endif
    auto* output = reserve_output();
    if (!output) {
        return 1;
    }
    echo::disable_logging();
    const int status = echo::serve(stdin, output);
    return std::fclose(output) == 0 ? status : 1;
}
