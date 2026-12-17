"""Adapt only the disposable ggml export and pack each flattened Metal source."""

import struct
import sys
import zlib
from pathlib import Path


def replace_once(text, old, new):
    if text.count(old) != 1:
        raise SystemExit("Unexpected pinned ggml Metal embedding code")
    return text.replace(old, new)


def prepare(directory):
    build = directory / "CMakeLists.txt"
    device = directory / "ggml-metal-device.m"
    # Keep upstream's preprocessing and assembly labels. Change only the
    # bytes between each pair of labels and the corresponding source reader.
    incbin = r'COMMAND echo .incbin "\"${EMBED}\""'
    command = 'COMMAND "${Python3_EXECUTABLE}" -I "${echo_metal}" pack "${EMBED}"'
    embed = incbin.replace('${EMBED}', '${EMBED}.z')
    cmake = replace_once(build.read_text(), incbin, f"{command}\n            {embed}")
    code = replace_once(device.read_text(), '#include <Foundation/Foundation.h>',
                        '#include <Foundation/Foundation.h>\n#include "metal_source.h"')
    reader = '''return [[NSString alloc] initWithBytes:lib_start[kind]
                                            length:(lib_end[kind] - lib_start[kind])
                                          encoding:NSUTF8StringEncoding];'''
    code = replace_once(code, reader, 'return echo_metal_source(lib_start[kind], lib_end[kind]);')
    build.write_text(cmake)
    device.write_text(code)


def pack(path):
    source = path.read_bytes()
    payload = struct.pack("<I", len(source)) + zlib.compress(source, level=9)
    path.with_suffix(".metal.z").write_bytes(payload)


if __name__ == "__main__":
    action, name = sys.argv[1:]
    {"prepare": prepare, "pack": pack}[action](Path(name))
