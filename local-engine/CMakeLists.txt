cmake_minimum_required(VERSION 3.21)
if(CMAKE_HOST_APPLE)
    set(CMAKE_OSX_DEPLOYMENT_TARGET "13.3" CACHE STRING "Echo's minimum macOS version")
endif()
project(echo_local_engine LANGUAGES CXX)

if(CMAKE_SYSTEM_NAME STREQUAL "Darwin")
    # Keep absolute source and build paths out of embedded __FILE__ strings.
    add_compile_options("-ffile-prefix-map=${CMAKE_CURRENT_SOURCE_DIR}=local-engine"
                        "-ffile-prefix-map=${CMAKE_CURRENT_BINARY_DIR}=build")
endif()

option(ECHO_ENGINE_FAKE_ONLY "Build without transcribe.cpp" OFF)
set(ECHO_TRANSCRIBE_GIT "" CACHE PATH "Local transcribe.cpp Git checkout or bare repository")

find_package(Threads REQUIRED)
function(add_engine target adapter)
    add_executable(${target} src/main.cpp src/protocol.cpp ${adapter})
    target_include_directories(${target} PRIVATE src)
    target_link_libraries(${target} PRIVATE Threads::Threads)
    set_target_properties(${target} PROPERTIES
        CXX_STANDARD 17 CXX_STANDARD_REQUIRED ON CXX_EXTENSIONS OFF)
endfunction()

include(CTest)
if(BUILD_TESTING)
    add_engine(echo-engine-fake tests/fake.cpp)
    find_package(Python3 REQUIRED COMPONENTS Interpreter)
    add_test(NAME eipc COMMAND "${Python3_EXECUTABLE}"
        "${CMAKE_CURRENT_SOURCE_DIR}/tests/smoke.py" "$<TARGET_FILE:echo-engine-fake>")
    set_tests_properties(eipc PROPERTIES TIMEOUT 90)
endif()

if(ECHO_ENGINE_FAKE_ONLY)
    return()
endif()

if(NOT UNIX)
    message(FATAL_ERROR "Production OPEN requires /dev/fd. Use ECHO_ENGINE_FAKE_ONLY for portable protocol tests.")
endif()
if(NOT IS_DIRECTORY "${ECHO_TRANSCRIBE_GIT}")
    message(FATAL_ERROR "ECHO_TRANSCRIBE_GIT must name a local Git repository")
endif()
set(pin fcdf11ce393741db1bf7a84c9d3b6d74c6684866)
file(REAL_PATH "${ECHO_TRANSCRIBE_GIT}" repo)
if(EXISTS "${repo}/.git")
    set(repo "${repo}/.git")
endif()

# Reconfiguration gets a fresh export and upstream build directory. Never
# clean an existing path or overlay stale files from a previous configuration.
string(RANDOM LENGTH 16 ALPHABET 0123456789abcdef nonce)
set(stage "${CMAKE_CURRENT_BINARY_DIR}/transcribe-${nonce}")
if(EXISTS "${stage}" OR IS_SYMLINK "${stage}")
    message(FATAL_ERROR "Expected unused export directory")
endif()
set(source "${stage}/source")
file(MAKE_DIRECTORY "${source}")

# Ignore inherited Git configuration and attributes. Use a real empty file
# on every platform. Without GIT_CONFIG_COUNT the KEY/VALUE pairs are inert.
foreach(key GIT_DIR GIT_COMMON_DIR GIT_WORK_TREE GIT_OBJECT_DIRECTORY
            GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_INDEX_FILE GIT_ATTR_SOURCE
            GIT_CONFIG GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT)
    unset(ENV{${key}})
endforeach()
set(empty "${stage}/empty")
file(WRITE "${empty}" "")
set(ENV{GIT_CONFIG_NOSYSTEM} 1)
set(ENV{GIT_CONFIG_SYSTEM} "${empty}")
set(ENV{GIT_CONFIG_GLOBAL} "${empty}")
set(ENV{GIT_ATTR_NOSYSTEM} 1)

# Use an explicit gitdir even for a bare repository. Never discover a parent
# checkout or fetch missing objects from a partial clone.
set(ENV{GIT_NO_LAZY_FETCH} 1)
# Empty transport allowlist also covers Git versions predating GIT_NO_LAZY_FETCH.
set(ENV{GIT_ALLOW_PROTOCOL} ":")
set(ENV{GIT_NO_REPLACE_OBJECTS} 1)
find_package(Git 2.32 REQUIRED)
set(git "${GIT_EXECUTABLE}" "--git-dir=${repo}" -c protocol.allow=never
    -c "core.attributesFile=${empty}" -c core.autocrlf=false)
execute_process(COMMAND ${git} rev-parse --verify "${pin}^{commit}"
    OUTPUT_VARIABLE commit OUTPUT_STRIP_TRAILING_WHITESPACE
    COMMAND_ERROR_IS_FATAL ANY)
if(NOT commit STREQUAL pin)
    message(FATAL_ERROR "Local transcribe.cpp commit does not match the pin")
endif()

# The pin has no .gitattributes. Repository overrides can still apply filters
# during archive. Ask Git for their location, including in linked worktrees.
execute_process(COMMAND ${git} rev-parse --path-format=absolute --git-path info/attributes
    OUTPUT_VARIABLE attributes OUTPUT_STRIP_TRAILING_WHITESPACE COMMAND_ERROR_IS_FATAL ANY)
if(IS_SYMLINK "${attributes}" OR IS_DIRECTORY "${attributes}")
    message(FATAL_ERROR "Expected a regular repository info/attributes file or none")
elseif(EXISTS "${attributes}")
    file(SIZE "${attributes}" attributes_size)
    if(attributes_size GREATER 0)
        message(FATAL_ERROR "Cannot export with nonempty repository info/attributes")
    endif()
endif()
# Keep upstream binding tests, samples and tools out of Echo's workspace.
set(inputs CMakeLists.txt LICENSE cmake ggml include src)
execute_process(COMMAND ${git} archive --format=tar "--output=${stage}/source.tar" "${pin}" -- ${inputs}
    COMMAND_ERROR_IS_FATAL ANY)
file(ARCHIVE_EXTRACT INPUT "${stage}/source.tar" DESTINATION "${source}")

# An export-ignore attribute can silently omit a tracked file.
execute_process(COMMAND ${git} -c core.quotePath=false ls-tree -r --name-only "${pin}" -- ${inputs}
    OUTPUT_VARIABLE entries OUTPUT_STRIP_TRAILING_WHITESPACE COMMAND_ERROR_IS_FATAL ANY)
string(REPLACE "\n" ";" entries "${entries}")
foreach(path IN LISTS entries)
    if(NOT EXISTS "${source}/${path}" AND NOT IS_SYMLINK "${source}/${path}")
        message(FATAL_ERROR "Incomplete transcribe.cpp export")
    endif()
endforeach()
foreach(path CMakeLists.txt include/transcribe.h ggml/CMakeLists.txt
             ggml/include/ggml.h ggml/src/CMakeLists.txt)
    if(NOT EXISTS "${source}/${path}" OR IS_DIRECTORY "${source}/${path}")
        message(FATAL_ERROR "Missing transcribe.cpp or vendored ggml source")
    endif()
endforeach()
file(READ "${source}/include/transcribe.h" header)
foreach(part MAJOR MINOR PATCH)
    string(REGEX MATCH "define +TRANSCRIBE_VERSION_${part} +([0-9]+)" match "${header}")
    set(version_${part} "${CMAKE_MATCH_1}")
endforeach()
if(NOT "${version_MAJOR}.${version_MINOR}.${version_PATCH}" STREQUAL "0.6.0")
    message(FATAL_ERROR "Expected transcribe.cpp 0.6.0")
endif()

foreach(flag TRANSCRIBE_BUILD_TESTS TRANSCRIBE_BUILD_EXAMPLES TRANSCRIBE_BUILD_TOOLS
             TRANSCRIBE_BUILD_SHARED TRANSCRIBE_INSTALL TRANSCRIBE_ENABLE_VALIDATION_HOOKS
             TRANSCRIBE_GGML_BACKEND_DL TRANSCRIBE_VULKAN TRANSCRIBE_CUDA TRANSCRIBE_HIP
             GGML_NATIVE GGML_BACKEND_DL GGML_BUILD_TESTS GGML_BUILD_EXAMPLES
             GGML_CUDA GGML_HIP GGML_VULKAN)
    set(${flag} OFF CACHE BOOL "" FORCE)
endforeach()
set(TRANSCRIBE_X86_CONSERVATIVE ON CACHE BOOL "" FORCE)
set(metal OFF)
if(APPLE AND (CMAKE_OSX_ARCHITECTURES STREQUAL "arm64" OR
              (NOT CMAKE_OSX_ARCHITECTURES AND CMAKE_SYSTEM_PROCESSOR STREQUAL "arm64")))
    set(metal ON)
endif()
set(TRANSCRIBE_METAL ${metal} CACHE BOOL "" FORCE)
set(GGML_METAL_EMBED_LIBRARY ON CACHE BOOL "" FORCE)
set(GGML_METAL ${metal} CACHE BOOL "" FORCE)

# Upstream probes Git for build metadata. The export must not inherit Echo's HEAD.
file(REAL_PATH "${stage}" ceiling)
set(ENV{GIT_CEILING_DIRECTORIES} "${ceiling}")
enable_language(C)
if(metal)
    find_package(Python3 3.8 REQUIRED COMPONENTS Interpreter)
    set(echo_metal "${CMAKE_CURRENT_SOURCE_DIR}/metal.py")
    set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${echo_metal}")
    execute_process(COMMAND "${Python3_EXECUTABLE}" -I "${echo_metal}" prepare
        "${source}/ggml/src/ggml-metal" COMMAND_ERROR_IS_FATAL ANY)
endif()
add_subdirectory("${source}" "${stage}/build" EXCLUDE_FROM_ALL)
target_include_directories(transcribe PUBLIC "${source}/include")
add_engine(echo-local-engine src/parakeet.cpp)
target_link_libraries(echo-local-engine PRIVATE transcribe)

if(metal)
    target_include_directories(ggml-metal PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/src")
    target_link_libraries(ggml-metal PRIVATE z)
    target_compile_options(transcribe PRIVATE "$<$<AND:$<CONFIG:Release>,$<COMPILE_LANGUAGE:CXX>>:-Os>")
    target_link_options(echo-local-engine PRIVATE "$<$<CONFIG:Release>:LINKER:-dead_strip>")

    if(BUILD_TESTING)
        # Reference the same linked symbols as ggml and compare with the
        # flattened sources before compression.
        get_target_property(inputs ggml-metal SOURCES)
        get_target_property(metal_dir ggml-metal BINARY_DIR)
        set(kernels "")
        foreach(input IN LISTS inputs)
            if(input MATCHES "/ggml-metal-embed-([a-z0-9_]+)\\.s$")
                string(APPEND kernels "KERNEL(${CMAKE_MATCH_1})\n")
            endif()
        endforeach()
        file(WRITE "${stage}/kernels.inc" "${kernels}")
        add_executable(metal-sources tests/metal_sources.m)
        target_include_directories(metal-sources PRIVATE src "${stage}")
        target_link_libraries(metal-sources PRIVATE ggml-metal)
        add_test(NAME metal-sources COMMAND metal-sources
            WORKING_DIRECTORY "${metal_dir}/autogenerated")
        set_tests_properties(metal-sources PROPERTIES TIMEOUT 15)
    endif()
endif()

if(NOT CMAKE_SYSTEM_NAME STREQUAL "Darwin")
    return()
endif()

# Only redirect the pinned loader's header and Parakeet tensor catalog reads.
# ggml itself and the adapter still call the original gguf API.
set_property(SOURCE "${source}/src/transcribe-loader.cpp" "${source}/src/arch/parakeet/model.cpp"
    TARGET_DIRECTORY transcribe APPEND PROPERTY COMPILE_DEFINITIONS
    gguf_init_from_file=echo_gguf_init_from_file)
target_sources(echo-local-engine PRIVATE src/gguf_darwin.cpp)
target_include_directories(echo-local-engine PRIVATE "${source}/ggml/include")

if(BUILD_TESTING)
    add_executable(gguf-offset tests/gguf_offset.cpp src/gguf_darwin.cpp)
    target_compile_features(gguf-offset PRIVATE cxx_std_17)
    target_link_libraries(gguf-offset PRIVATE ggml-base)
    add_test(NAME gguf-offset COMMAND gguf-offset)
    add_test(NAME production-open COMMAND "${Python3_EXECUTABLE}" -B
        "${CMAKE_CURRENT_SOURCE_DIR}/tests/production_open.py" "$<TARGET_FILE:echo-local-engine>")
    set_tests_properties(gguf-offset production-open PROPERTIES TIMEOUT 15)
endif()
