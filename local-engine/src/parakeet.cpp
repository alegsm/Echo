#include "backend.h"
#include "model_descriptor.h"

#include <transcribe.h>

namespace echo {
namespace {

class Parakeet final : public Model {
public:
    ~Parakeet() override {
        finish();
        transcribe_model_free(model);
    }

    bool finish() override {
        transcribe_session_free(session);
        session = nullptr;
        return true;
    }

    const char* architecture() const override {
        return model ? transcribe_model_arch_string(model) : nullptr;
    }

    const char* run(const float* samples, int count) override {
        if (!session) {
            transcribe_session_params init;
            transcribe_session_params_init(&init);
            if (transcribe_session_init(model, &init, &session) != TRANSCRIBE_OK || !session) {
                return nullptr;
            }
        }
        transcribe_run_params params;
        transcribe_run_params_init(&params);
        if (transcribe_run(session, samples, count, &params) != TRANSCRIBE_OK) {
            return nullptr;
        }
        return transcribe_full_text(session);
    }

    transcribe_model* model = nullptr;
    transcribe_session* session = nullptr;
};

} // namespace

void disable_logging() {
    transcribe_log_set(nullptr, nullptr);
}

std::unique_ptr<Model> open_model(const char* path) {
    transcribe_model_load_params load;
    transcribe_model_load_params_init(&load);
    load.backend = TRANSCRIBE_BACKEND_AUTO;

    auto backend = std::make_unique<Parakeet>();
    if (!rewind_model_descriptor(path) ||
        transcribe_model_load_file(path, &load, &backend->model) != TRANSCRIBE_OK ||
        !backend->model) {
        return nullptr;
    }
    return backend;
}

} // namespace echo
