#pragma once

#include <memory>

namespace echo {

class Session {
public:
    virtual ~Session() = default;
    virtual const char* architecture() const = 0;

    // Borrowed until the next run or destruction. A failure never returns old text.
    virtual const char* run(const float* samples, int count) = 0;
};

void disable_logging();
std::unique_ptr<Session> open_session(const char* path);

} // namespace echo
