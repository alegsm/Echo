#include <ggml.h>
#include <gguf.h>

#include <cstdio>
#include <cstring>
#include <memory>
#include <string>

#include <fcntl.h>
#include <unistd.h>

extern "C" gguf_context* echo_gguf_init_from_file(const char*, gguf_init_params);

namespace {

using Gguf = std::unique_ptr<gguf_context, decltype(&gguf_free)>;
constexpr char key[] = "general.architecture";

bool read_metadata(const char* path, bool request_meta) {
    ggml_context* meta = nullptr;
    const gguf_init_params params{true, request_meta ? &meta : nullptr};
    Gguf context(echo_gguf_init_from_file(path, params), gguf_free);
    std::unique_ptr<ggml_context, decltype(&ggml_free)> tensors(meta, ggml_free);
    if (!context || (request_meta && !tensors)) {
        return false;
    }
    const auto id = gguf_find_key(context.get(), key);
    return id >= 0 && gguf_get_kv_type(context.get(), id) == GGUF_TYPE_STRING &&
           std::strcmp(gguf_get_val_str(context.get(), id), "parakeet") == 0;
}

bool check_reads(int fd) {
    const auto path = "/dev/fd/" + std::to_string(fd);
    // The host may have just hashed the entire file. Do not reset the offset
    // between the loader's architecture probe and Parakeet's tensor catalog.
    if (lseek(fd, 0, SEEK_END) <= 0) {
        return false;
    }
    for (int i = 0; i < 8; ++i) {
        if (!read_metadata(path.c_str(), false) || !read_metadata(path.c_str(), true)) {
            return false;
        }
    }
    return fcntl(fd, F_GETFL) >= 0;
}

} // namespace

int main() {
    ggml_log_set([](ggml_log_level, const char*, void*) {}, nullptr);
    Gguf fixture(gguf_init_empty(), gguf_free);
    if (!fixture) {
        return 1;
    }
    gguf_set_val_str(fixture.get(), key, "parakeet");
    char path[] = "gguf-offset-XXXXXX";
    const int writer = mkstemp(path);
    if (writer < 0) {
        return 1;
    }
    const int reader = open(path, O_RDONLY);
    if (reader < 3 || unlink(path) != 0) {
        return 1;
    }
    std::unique_ptr<FILE, decltype(&std::fclose)> file(fdopen(writer, "wb"), std::fclose);
    if (!file || !gguf_write_to_file_ptr(fixture.get(), file.get(), true) ||
        std::fflush(file.get()) != 0) {
        return 1;
    }
    const auto writable = "/dev/fd/" + std::to_string(writer);
    const bool ok = !read_metadata(writable.c_str(), false) && check_reads(reader);
    return close(reader) == 0 && ok ? 0 : 1;
}
