cmake_minimum_required(VERSION 3.16)
project(zmq-iroh VERSION 0.2.0 LANGUAGES C)

include(GNUInstallDirs)
include(CMakePackageConfigHelpers)

option(ZMQ_IROH_BUILD_TEST_TOOLS "Build test helper executables" OFF)
option(ZMQ_IROH_INSTALL_LICENSES "Install LICENSE and NOTICE files" ON)

if(NOT (UNIX OR MSVC))
  message(FATAL_ERROR "zmq-iroh requires a POSIX or MSVC toolchain")
endif()

find_program(ZMQ_IROH_CARGO cargo REQUIRED)
set(ZMQ_IROH_TARGET_DIR "${CMAKE_CURRENT_BINARY_DIR}/cargo" CACHE PATH "Cargo build directory")

set(zmi_env "")
set(zmi_target_args "")
set(zmi_target_prefix "")
set(ZMQ_IROH_ARCHIVE_NAME "libzmq_iroh.a")
set(ZMQ_IROH_NATIVE_LIBS "")
set(ZMQ_IROH_PC_LIBS_PRIVATE "")

if(ANDROID)
  if(CMAKE_ANDROID_ARCH_ABI STREQUAL "arm64-v8a")
    set(zmi_target aarch64-linux-android)
  elseif(CMAKE_ANDROID_ARCH_ABI STREQUAL "x86_64")
    set(zmi_target x86_64-linux-android)
  else()
    message(FATAL_ERROR "zmq-iroh requires Android arm64-v8a or x86_64")
  endif()
  get_filename_component(ndk_bin "${CMAKE_C_COMPILER}" DIRECTORY)
  if(CMAKE_C_COMPILER_TARGET MATCHES "android([0-9]+)$")
    set(zmi_api "${CMAKE_MATCH_1}")
  elseif(ANDROID_PLATFORM MATCHES "^(android-)?([0-9]+)$")
    set(zmi_api "${CMAKE_MATCH_2}")
  elseif(ANDROID_PLATFORM_LEVEL)
    set(zmi_api "${ANDROID_PLATFORM_LEVEL}")
  elseif(CMAKE_ANDROID_API)
    set(zmi_api "${CMAKE_ANDROID_API}")
  else()
    set(zmi_api "${CMAKE_SYSTEM_VERSION}")
  endif()
  set(ndk_cc "${ndk_bin}/${zmi_target}${zmi_api}-clang")
  if(CMAKE_HOST_WIN32)
    set(ndk_suffix ".cmd")
  else()
    set(ndk_suffix "")
  endif()
  if(NOT EXISTS "${ndk_cc}${ndk_suffix}")
    message(FATAL_ERROR "Missing NDK compiler ${ndk_cc}${ndk_suffix}")
  endif()
  string(REPLACE "-" "_" target_key "${zmi_target}")
  string(TOUPPER "${target_key}" target_upper)
  list(APPEND zmi_env
    "CC_${target_key}=${ndk_cc}${ndk_suffix}"
    "CXX_${target_key}=${ndk_cc}++${ndk_suffix}"
    "AR_${target_key}=${CMAKE_AR}"
    "CARGO_TARGET_${target_upper}_LINKER=${ndk_cc}${ndk_suffix}")
  set(zmi_target_args --target "${zmi_target}")
  set(zmi_target_prefix "${zmi_target}/")
  set(ZMQ_IROH_NATIVE_LIBS log android dl m)
  set(ZMQ_IROH_PC_LIBS_PRIVATE "-llog -landroid -ldl -lm")
elseif(MSVC)
  set(ZMQ_IROH_ARCHIVE_NAME "zmq_iroh.lib")
  set(ZMQ_IROH_NATIVE_LIBS
    legacy_stdio_definitions iphlpapi bcrypt advapi32 kernel32
    ntdll userenv ws2_32 dbghelp secur32 crypt32 ncrypt dnsapi
    powrprof ole32 shell32 user32)
  foreach(dep IN LISTS ZMQ_IROH_NATIVE_LIBS)
    string(APPEND ZMQ_IROH_PC_LIBS_PRIVATE " -l${dep}")
  endforeach()
  string(STRIP "${ZMQ_IROH_PC_LIBS_PRIVATE}" ZMQ_IROH_PC_LIBS_PRIVATE)
elseif(APPLE)
  if(CMAKE_OSX_DEPLOYMENT_TARGET)
    list(APPEND zmi_env "MACOSX_DEPLOYMENT_TARGET=${CMAKE_OSX_DEPLOYMENT_TARGET}")
  endif()
  set(ZMQ_IROH_NATIVE_LIBS
    "-framework Security"
    "-framework CoreFoundation"
    "-framework SystemConfiguration")
  set(ZMQ_IROH_PC_LIBS_PRIVATE
    "-framework Security -framework CoreFoundation -framework SystemConfiguration -lpthread -lm")
else()
  set(ZMQ_IROH_NATIVE_LIBS pthread m)
  set(ZMQ_IROH_PC_LIBS_PRIVATE "-lpthread -lm")
  if(CMAKE_DL_LIBS)
    list(APPEND ZMQ_IROH_NATIVE_LIBS ${CMAKE_DL_LIBS})
    string(APPEND ZMQ_IROH_PC_LIBS_PRIVATE " -l${CMAKE_DL_LIBS}")
  endif()
endif()

if(CMAKE_CONFIGURATION_TYPES)
  if(CMAKE_VERSION VERSION_LESS 3.20)
    message(FATAL_ERROR "Multi-config zmq-iroh builds require CMake 3.20 or later")
  endif()
  set(zmi_profile "$<IF:$<CONFIG:Debug>,debug,release>")
  set(zmi_cargo_profile "$<IF:$<CONFIG:Debug>,dev,release>")
elseif(NOT CMAKE_BUILD_TYPE OR CMAKE_BUILD_TYPE STREQUAL "Debug")
  set(zmi_profile debug)
  set(zmi_cargo_profile dev)
else()
  set(zmi_profile release)
  set(zmi_cargo_profile release)
endif()

set(zmi_build
  "${CMAKE_COMMAND}" -E env ${zmi_env} "${ZMQ_IROH_CARGO}" build --locked ${zmi_target_args}
  --profile "${zmi_cargo_profile}"
  --manifest-path "${CMAKE_CURRENT_SOURCE_DIR}/Cargo.toml"
  --target-dir "${ZMQ_IROH_TARGET_DIR}")

set(zmi_archive "${ZMQ_IROH_TARGET_DIR}/${zmi_target_prefix}${zmi_profile}/${ZMQ_IROH_ARCHIVE_NAME}")

add_custom_command(
  OUTPUT "${zmi_archive}"
  COMMAND ${zmi_build} --lib
  DEPENDS
    "${CMAKE_CURRENT_SOURCE_DIR}/Cargo.toml"
    "${CMAKE_CURRENT_SOURCE_DIR}/Cargo.lock"
    "${CMAKE_CURRENT_SOURCE_DIR}/src/lib.rs"
    "${CMAKE_CURRENT_SOURCE_DIR}/src/network.rs"
    "${CMAKE_CURRENT_SOURCE_DIR}/src/dht.rs"
    "${CMAKE_CURRENT_SOURCE_DIR}/src/platform.rs"
  VERBATIM)

add_custom_target(zmq_iroh_build ALL DEPENDS "${zmi_archive}")

if(ZMQ_IROH_BUILD_TEST_TOOLS)
  set(zmi_legacy_peer
    "${ZMQ_IROH_TARGET_DIR}/${zmi_target_prefix}${zmi_profile}/examples/legacy_greetings${CMAKE_EXECUTABLE_SUFFIX}")
  add_custom_command(
    OUTPUT "${zmi_legacy_peer}"
    COMMAND ${zmi_build} --example legacy_greetings
    DEPENDS
      "${zmi_archive}"
      "${CMAKE_CURRENT_SOURCE_DIR}/Cargo.toml"
      "${CMAKE_CURRENT_SOURCE_DIR}/Cargo.lock"
      "${CMAKE_CURRENT_SOURCE_DIR}/examples/legacy_greetings.rs"
    VERBATIM)
  add_custom_target(zmq_iroh_legacy_greetings ALL DEPENDS "${zmi_legacy_peer}")
  install(PROGRAMS "${zmi_legacy_peer}"
    DESTINATION "${CMAKE_INSTALL_BINDIR}"
    RENAME "zmq-iroh-legacy-greetings${CMAKE_EXECUTABLE_SUFFIX}")
endif()

install(FILES "${CMAKE_CURRENT_SOURCE_DIR}/include/zmq_iroh.h"
  DESTINATION "${CMAKE_INSTALL_INCLUDEDIR}")
install(FILES "${zmi_archive}"
  DESTINATION "${CMAKE_INSTALL_LIBDIR}")

if(ZMQ_IROH_INSTALL_LICENSES)
  install(FILES
    "${CMAKE_CURRENT_SOURCE_DIR}/LICENSE"
    "${CMAKE_CURRENT_SOURCE_DIR}/NOTICE"
    DESTINATION "${CMAKE_INSTALL_DATADIR}/licenses/zmq-iroh")
endif()

set(ZMQ_IROH_INSTALL_LIBDIR "${CMAKE_INSTALL_LIBDIR}")
set(ZMQ_IROH_INSTALL_INCLUDEDIR "${CMAKE_INSTALL_INCLUDEDIR}")
set(ZMQ_IROH_CMAKECONFIG_DIR "${CMAKE_INSTALL_LIBDIR}/cmake/zmq-iroh")

configure_package_config_file(
  "${CMAKE_CURRENT_SOURCE_DIR}/cmake/zmq-irohConfig.cmake.in"
  "${CMAKE_CURRENT_BINARY_DIR}/zmq-irohConfig.cmake"
  INSTALL_DESTINATION "${ZMQ_IROH_CMAKECONFIG_DIR}")
write_basic_package_version_file(
  "${CMAKE_CURRENT_BINARY_DIR}/zmq-irohConfigVersion.cmake"
  VERSION "${PROJECT_VERSION}"
  COMPATIBILITY SameMajorVersion)

install(FILES
  "${CMAKE_CURRENT_BINARY_DIR}/zmq-irohConfig.cmake"
  "${CMAKE_CURRENT_BINARY_DIR}/zmq-irohConfigVersion.cmake"
  DESTINATION "${ZMQ_IROH_CMAKECONFIG_DIR}")

set(prefix "${CMAKE_INSTALL_PREFIX}")
set(exec_prefix "\${prefix}")
set(libdir "\${prefix}/${CMAKE_INSTALL_LIBDIR}")
set(includedir "\${prefix}/${CMAKE_INSTALL_INCLUDEDIR}")
configure_file(
  "${CMAKE_CURRENT_SOURCE_DIR}/cmake/zmq-iroh.pc.in"
  "${CMAKE_CURRENT_BINARY_DIR}/zmq-iroh.pc"
  @ONLY)

install(FILES "${CMAKE_CURRENT_BINARY_DIR}/zmq-iroh.pc"
  DESTINATION "${CMAKE_INSTALL_LIBDIR}/pkgconfig")
