#include "model_descriptor.h"

#include <gguf.h>

extern "C" gguf_context* echo_gguf_init_from_file(const char* path, gguf_init_params params) {
    // Darwin opens /dev/fd/N as a duplicate. Header and tensor catalog reads
    // share an offset even though gguf closes its own stream after each read.
    if (!echo::rewind_model_descriptor(path)) {
        return nullptr;
    }
    return gguf_init_from_file(path, params);
}
