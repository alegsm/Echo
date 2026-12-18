#pragma once

#include <cstdio>

namespace echo {

// Serve consecutive recordings. Only EOF at a frame boundary is a successful shutdown.
int serve(std::FILE* input, std::FILE* output);

} // namespace echo
