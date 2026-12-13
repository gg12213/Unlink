cmake_minimum_required(VERSION 3.20)
project(unlink_driver LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

# The pure codec and pose math are tested without SteamVR.
add_executable(codec_test tests/codec_test.cpp)
target_include_directories(codec_test PRIVATE src)

add_executable(pose_math_test tests/pose_math_test.cpp)
target_include_directories(pose_math_test PRIVATE src include)

add_executable(target_test tests/target_test.cpp src/link/link_client.cpp)
target_include_directories(target_test PRIVATE src)
target_link_libraries(target_test PRIVATE ws2_32)

enable_testing()
add_test(NAME codec_test COMMAND codec_test)
add_test(NAME pose_math_test COMMAND pose_math_test)
add_test(NAME target_test COMMAND target_test)

# The driver itself: SteamVR loads driver_unlink.dll from <package>/bin/win64.
add_library(driver_unlink SHARED
  src/driver.cpp
  src/link/link_client.cpp
  src/video/virtual_display.cpp
  src/video/frame_encoder.cpp
  src/video/mf_encoder.cpp)
target_include_directories(driver_unlink PRIVATE src)
target_include_directories(driver_unlink SYSTEM PRIVATE include)
target_link_libraries(driver_unlink PRIVATE ws2_32 d3d11 dxgi mfplat mf mfuuid strmiids ole32 oleaut32)
if(MSVC)
  target_compile_options(driver_unlink PRIVATE /W4 /permissive-)
endif()
set_target_properties(driver_unlink PROPERTIES PREFIX "")

# `cmake --install build --config Release --prefix <dir>` lays out a package SteamVR can load
# with `vrpathreg adddriver <dir>/unlink`.
install(TARGETS driver_unlink RUNTIME DESTINATION unlink/bin/win64)
install(DIRECTORY manifest/ DESTINATION unlink)

# Run by crates/unlink-server/tests/cpp_interop.rs against the real Rust listener (not a ctest:
# it needs that server side).
add_executable(interop_client tests/interop_client.cpp src/link/link_client.cpp)
target_include_directories(interop_client PRIVATE src)
target_link_libraries(interop_client PRIVATE ws2_32)

# Needs a GPU with a hardware HEVC encoder, so it is not a ctest. Writes an Annex B file.
add_executable(encoder_probe tests/encoder_probe.cpp src/video/frame_encoder.cpp src/video/mf_encoder.cpp)
target_include_directories(encoder_probe PRIVATE src)
target_link_libraries(encoder_probe PRIVATE d3d11 dxgi mfplat mf mfuuid strmiids ole32 oleaut32)
