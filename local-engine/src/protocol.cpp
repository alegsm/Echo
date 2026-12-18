#include "protocol.h"
#include "backend.h"

#include <cstdint>
#include <cstring>
#include <optional>
#include <string>
#include <string_view>
#include <vector>

namespace echo {
namespace {

using Byte = unsigned char;
constexpr std::size_t max_path = 32768;
constexpr std::size_t max_pcm = 61 * 16000 * 2;
constexpr std::size_t max_text = 65536;
constexpr std::uint16_t version = 2;
constexpr std::uint16_t open = 1;
constexpr std::uint16_t run = 2;
constexpr std::uint16_t finish = 3;

enum Reply : std::uint16_t {
    ready = 0x8001, text = 0x8002, silence = 0x8003, reset = 0x8004,
    open_failed = 0x8101, protocol_error = 0x8102, run_failed = 0x8103,
};

std::uint16_t little16(const Byte* bytes) {
    return bytes[0] | (bytes[1] << 8);
}

std::uint32_t little32(const Byte* bytes) {
    return little16(bytes) | (std::uint32_t{little16(bytes + 2)} << 16);
}

enum class Read { complete, eof, partial, error };

Read read_exact(std::FILE* input, Byte* dest, std::size_t size) {
    std::size_t offset = 0;
    while (offset < size) {
        const auto count = std::fread(dest + offset, 1, size - offset, input);
        if (std::ferror(input)) {
            return Read::error;
        }
        if (!count) {
            if (!std::feof(input)) {
                return Read::error;
            }
            return offset ? Read::partial : Read::eof;
        }
        offset += count;
    }
    return Read::complete;
}

bool write_exact(std::FILE* output, const Byte* data, std::size_t size) {
    while (size) {
        const auto count = std::fwrite(data, 1, size, output);
        if (!count || std::ferror(output)) {
            return false;
        }
        data += count;
        size -= count;
    }
    return true;
}

bool reply(std::FILE* output, Reply code, std::string_view payload = {}) {
    const auto size = payload.size();
    const Byte header[] = {
        'E', 'I', 'P', 'C', Byte(version), Byte(version >> 8), Byte(code), Byte(code >> 8),
        Byte(size), Byte(size >> 8), Byte(size >> 16), Byte(size >> 24),
    };
    return write_exact(output, header, sizeof(header)) &&
           write_exact(output, reinterpret_cast<const Byte*>(payload.data()), size) &&
           std::fflush(output) == 0;
}

int fail(std::FILE* output, Reply code) {
    reply(output, code);
    return 1;
}

bool valid_utf8(std::string_view value) {
    const auto* bytes = reinterpret_cast<const Byte*>(value.data());
    for (std::size_t i = 0; i < value.size();) {
        const auto lead = bytes[i++];
        if (lead < 0x80) {
            continue;
        }
        if (lead < 0xc2 || lead > 0xf4) {
            return false;
        }
        const std::size_t extra = lead < 0xe0 ? 1 : lead < 0xf0 ? 2 : 3;
        if (value.size() - i < extra) {
            return false;
        }
        // Exclude overlong sequences, UTF-16 surrogates and values above U+10FFFF.
        if ((lead == 0xe0 && bytes[i] < 0xa0) || (lead == 0xed && bytes[i] > 0x9f) ||
            (lead == 0xf0 && bytes[i] < 0x90) || (lead == 0xf4 && bytes[i] > 0x8f)) {
            return false;
        }
        for (std::size_t j = 0; j < extra; ++j) {
            if ((bytes[i++] & 0xc0) != 0x80) {
                return false;
            }
        }
    }
    return true;
}

std::optional<std::string_view> recognize(Model& model, const Byte* pcm, std::size_t size) {
    std::vector<float> samples(size / 2);
    for (std::size_t i = 0; i < samples.size(); ++i) {
        const int bits = little16(pcm + 2 * i);
        samples[i] = (bits >= 32768 ? bits - 65536 : bits) / 32768.0f;
    }
    const char* result = model.run(samples.data(), static_cast<int>(samples.size()));
    if (!result) {
        return std::nullopt;
    }
    std::size_t length = 0;
    while (length <= max_text && result[length] != '\0') {
        ++length;
    }
    if (length > max_text) {
        return std::nullopt;
    }
    const std::string_view value(result, length);
    if (!valid_utf8(value)) {
        return std::nullopt;
    }
    if (value.find_first_not_of(" \t\n\r\v\f") == std::string_view::npos) {
        return std::string_view{};
    }
    return value;
}

} // namespace

int serve(std::FILE* input, std::FILE* output) {
    std::unique_ptr<Model> model;
    for (;;) {
        Byte header[12];
        switch (read_exact(input, header, sizeof(header))) {
            case Read::eof: return 0;
            case Read::error: return 1;
            case Read::partial: return fail(output, protocol_error);
            case Read::complete: break;
        }
        const auto opcode = little16(header + 6);
        const auto size = little32(header + 8);
        const bool valid = (!model && opcode == open && size && size <= max_path) ||
                           (model && opcode == run && size >= 2 && size <= max_pcm && !(size % 2)) ||
                           (model && opcode == finish && size == 0);
        if (std::memcmp(header, "EIPC", 4) || little16(header + 4) != version || !valid) {
            return fail(output, protocol_error);
        }

        try {
            std::string payload(size, '\0');
            auto* bytes = reinterpret_cast<Byte*>(payload.data());
            const auto state = read_exact(input, bytes, size);
            if (state == Read::error) {
                return 1;
            }
            if (state != Read::complete) {
                return fail(output, protocol_error);
            }
            if (opcode == open) {
                if (payload.find('\0') != std::string::npos || !valid_utf8(payload)) {
                    return fail(output, open_failed);
                }
                model = open_model(payload.c_str());
                const auto* arch = model ? model->architecture() : nullptr;
                if (!arch || std::strcmp(arch, "parakeet") != 0) {
                    return fail(output, open_failed);
                }
                if (!reply(output, ready)) {
                    return 1;
                }
            } else {
                if (opcode == finish) {
                    if (!model->finish()) {
                        return fail(output, run_failed);
                    }
                    if (!reply(output, reset)) {
                        return 1;
                    }
                    continue;
                }
                const auto result = recognize(*model, bytes, size);
                if (!result) {
                    return fail(output, run_failed);
                }
                if (!reply(output, result->empty() ? silence : text, *result)) {
                    return 1;
                }
            }
        } catch (...) {
            return fail(output, opcode == open ? open_failed : run_failed);
        }
    }
}

} // namespace echo
