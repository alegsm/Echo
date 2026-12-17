#pragma once

#include <Foundation/Foundation.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <zlib.h>

// Each pair of assembly labels encloses a little-endian uint32 length and
// one zlib stream. The largest source at the pin is 341061 bytes.
static NSString *echo_metal_source(const char *start, const char *end) {
    const uintptr_t first = (uintptr_t)start;
    const uintptr_t last = (uintptr_t)end;
    const size_t limit = 512 * 1024;
    uint32_t length;
    if (last <= first || last - first <= sizeof(length) || last - first > limit) {
        return nil;
    }
    // Kernels are packed without alignment padding on arm64 macOS.
    memcpy(&length, start, sizeof(length));
    if (!length || length > limit) {
        return nil;
    }
    Bytef *bytes = malloc(length);
    if (!bytes) {
        return nil;
    }

    const uLong compressed = last - first - sizeof(length);
    uLong consumed = compressed;
    uLongf written = length;
    int status = uncompress2(bytes, &written, (const Bytef *)start + sizeof(length), &consumed);
    NSString *source = nil;
    if (status == Z_OK && written == length && consumed == compressed) {
        source = [[NSString alloc] initWithBytes:bytes length:length encoding:NSUTF8StringEncoding];
    }
    free(bytes);
    return source;
}
