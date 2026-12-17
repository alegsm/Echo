#pragma once

#include <cstdio>

namespace echo {

// Serve one session. Only EOF at a frame boundary is a successful shutdown.
int serve(std::FILE* input, std::FILE* output);

} // namespace echo
