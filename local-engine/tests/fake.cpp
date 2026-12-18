#include "backend.h"

#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <thread>
#ifndef _WIN32
#include <unistd.h>
#endif
#include <new>
#include <string>
#include <string_view>

namespace echo {
namespace {

void block_for_parent_test() {
#ifndef _WIN32
    if (const auto* pipe = std::getenv("ECHO_TEST_BARRIER")) {
        if (write(std::atoi(pipe), "!", 1) == 1) {
            std::this_thread::sleep_for(std::chrono::seconds(10));
        }
    }
#endif
}

class Fake final : public Model {
public:
    explicit Fake(bool wrong_arch) : wrong_arch_(wrong_arch) {}

    const char* architecture() const override {
        return wrong_arch_ ? "other" : "parakeet";
    }

    bool finish() override {
        std::string{}.swap(large_);
        return !fail_reset_;
    }

    const char* run(const float* samples, int count) override {
        if (count == 1) {
            // Single-sample requests select synthetic recognition outcomes.
            switch (static_cast<int>(samples[0] * 32768.0f)) {
                case 0: return "";
                case 1: return " \t\v\f\r\n";
                case 2: return u8" \t\u00e9\r\n\u6f22\U0001f30d\x1a ";
                case 3: return u8"\u00a0";
                case 4: return large_.assign(65536, 'a').c_str();
                case 5: return large_.assign(65537, 'a').c_str();
                case 6: return "\xed\xa0\x80";
                case 7: return nullptr;
                case 8: throw std::bad_alloc{};
                case 9: throw InferenceFailure{};
                case 11: block_for_parent_test(); return nullptr;
                case 10: fail_reset_ = true; return "ok";
            }
        }

        // The same PCM pattern spans piece, repair and whole-recording sizes.
        constexpr int pattern[] = {-32768, 32767, -1, 0, 0x0a0d, 0x1a, -256, 1};
        for (int i = 0; i < count; ++i) {
            if (samples[i] != pattern[i % 8] / 32768.0f) {
                return nullptr;
            }
        }
        large_ = std::to_string(count);
        return large_.c_str();
    }

private:
    struct InferenceFailure {};
    bool fail_reset_ = false;
    bool wrong_arch_;
    std::string large_;
};

} // namespace

void disable_logging() {
    // Simulate native diagnostics outside the library callback.
    std::fputs("synthetic", stdout);
    std::fputs("synthetic", stderr);
}

std::unique_ptr<Model> open_model(const char* path) {
    const std::string_view name(path);
    if (name == "block-open") block_for_parent_test();
    if (name == "init-failure") {
        throw std::bad_alloc{};
    }
    if (name == "load-failure") {
        return nullptr;
    }
    return std::make_unique<Fake>(name == "other-arch");
}

} // namespace echo
