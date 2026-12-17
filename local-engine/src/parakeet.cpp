#include "backend.h"
#include "model_descriptor.h"

#include <transcribe.h>

namespace echo {
namespace {

class Parakeet final : public Session {
public:
    ~Parakeet() override { transcribe_session_free(session); }

    const char* architecture() const override {
        const auto* model = transcribe_get_model(session);
        return model ? transcribe_model_arch_string(model) : nullptr;
    }

    const char* run(const float* samples, int count) override {
        transcribe_run_params params;
        transcribe_run_params_init(&params);
        if (transcribe_run(session, samples, count, &params) != TRANSCRIBE_OK) {
            return nullptr;
        }
        return transcribe_full_text(session);
    }

    transcribe_session* session = nullptr;
};

} // namespace

void disable_logging() {
    transcribe_log_set(nullptr, nullptr);
}

std::unique_ptr<Session> open_session(const char* path) {
    transcribe_model_load_params load;
    transcribe_model_load_params_init(&load);
    load.backend = TRANSCRIBE_BACKEND_AUTO;
    transcribe_session_params params;
    transcribe_session_params_init(&params);

    auto backend = std::make_unique<Parakeet>();
    // transcribe_open reads a four-byte format probe before the GGUF loader.
    if (!rewind_model_descriptor(path) ||
        transcribe_open(path, &load, &params, &backend->session) != TRANSCRIBE_OK ||
        !backend->session) {
        return nullptr;
    }
    return backend;
}

} // namespace echo
