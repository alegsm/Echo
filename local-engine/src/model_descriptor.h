#pragma once

#include <charconv>
#include <string_view>

#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>

namespace echo {

// OPEN names a borrowed descriptor. Never consult a caller-supplied filesystem path.
inline bool rewind_model_descriptor(const char* path) {
    constexpr std::string_view prefix = "/dev/fd/";
    if (!path) {
        return false;
    }
    std::string_view name(path);
    if (name.substr(0, prefix.size()) != prefix) {
        return false;
    }
    name.remove_prefix(prefix.size());
    if (name.empty() || name.front() == '0') {
        return false;
    }
    int fd;
    const auto end = name.data() + name.size();
    const auto parsed = std::from_chars(name.data(), end, fd);
    if (parsed.ec != std::errc{} || parsed.ptr != end || fd < 3) {
        return false;
    }

    const int flags = fcntl(fd, F_GETFL);
    struct stat info{};
    if (flags < 0 || (flags & O_ACCMODE) != O_RDONLY ||
        fstat(fd, &info) != 0 || !S_ISREG(info.st_mode)) {
        return false;
    }
    return lseek(fd, 0, SEEK_SET) == 0;
}

} // namespace echo
