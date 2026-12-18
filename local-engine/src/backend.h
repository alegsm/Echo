#pragma once

#include <memory>

namespace echo {

class Model {
public:
    virtual ~Model() = default;
    virtual const char* architecture() const = 0;

    // Borrowed until the next run or destruction. A failure never returns old text.
    virtual bool finish() = 0;
    virtual const char* run(const float* samples, int count) = 0;
};

void disable_logging();
std::unique_ptr<Model> open_model(const char* path);

} // namespace echo
