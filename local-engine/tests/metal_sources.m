#include "metal_source.h"

// A valid stream must still respect the decoded size limit.
static BOOL rejects_oversized_source(void) {
    const uint32_t length = 512 * 1024 + 1;
    NSData *zeros = [NSMutableData dataWithLength:length];
    uLongf capacity = compressBound(length);
    NSMutableData *packed = [NSMutableData dataWithLength:sizeof(length) + capacity];
    char *bytes = packed.mutableBytes;
    memcpy(bytes, &length, sizeof(length));
    return compress((Bytef *)bytes + sizeof(length), &capacity, zeros.bytes, length) == Z_OK &&
           !echo_metal_source(bytes, bytes + sizeof(length) + capacity);
}

static BOOL check_source(NSString *path, const char *start, const char *end) {
    NSData *expected = [NSData dataWithContentsOfFile:path];
    NSString *source = echo_metal_source(start, end);
    BOOL equal = expected.length && [[source dataUsingEncoding:NSUTF8StringEncoding] isEqual:expected];
    [source release];
    if (!equal) {
        return NO;
    }

    // Reject truncation, extra bytes, a damaged checksum and forged lengths.
    size_t size = (uintptr_t)end - (uintptr_t)start;
    NSMutableData *copy = [NSMutableData dataWithLength:size + 1];
    char *bytes = copy.mutableBytes;
    memcpy(bytes, start, size);
    if (echo_metal_source(bytes, bytes + size - 1) || echo_metal_source(bytes, bytes + size + 1)) {
        return NO;
    }
    bytes[size - 1] ^= 1;
    if (echo_metal_source(bytes, bytes + size)) {
        return NO;
    }
    bytes[size - 1] ^= 1;
    uint32_t lengths[] = {0, (uint32_t)expected.length - 1, (uint32_t)expected.length + 1, UINT32_MAX};
    for (size_t i = 0; i < sizeof(lengths) / sizeof(lengths[0]); ++i) {
        memcpy(bytes, &lengths[i], sizeof(lengths[i]));
        if (echo_metal_source(bytes, bytes + size)) {
            return NO;
        }
    }
    return YES;
}

int main(void) {
    @autoreleasepool {
        if (!rejects_oversized_source()) {
            return 1;
        }
    }
    unsigned count = 0;
#define KERNEL(name) \
    extern const char ggml_metallib_##name##_start[], ggml_metallib_##name##_end[]; \
    @autoreleasepool { \
        if (!check_source(@"ggml-metal-embed-" #name ".metal", \
                          ggml_metallib_##name##_start, ggml_metallib_##name##_end)) { \
            return 1; \
        } \
        ++count; \
    }
#include "kernels.inc"
#undef KERNEL
    return count == 37 ? 0 : 1;
}
