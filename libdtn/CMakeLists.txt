cmake_minimum_required(VERSION 3.10)
include(ExternalProject)
cmake_policy(SET CMP0135 NEW)
project(dtn)

if(NOT CMAKE_BUILD_TYPE)
  # Default to Release builds
  set(CMAKE_BUILD_TYPE Release)
endif()

find_program(GIT NAMES git)

execute_process(
  COMMAND ${GIT} describe --abbrev=8 --dirty
  WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
  OUTPUT_VARIABLE ver
  OUTPUT_STRIP_TRAILING_WHITESPACE
)

#set(CMAKE_C_FLAGS_RELEASE "-g -march=sandybridge -O3 -pthread")
#set(CMAKE_C_FLAGS_DEBUG "-g -march=sandybridge -O3 -pthread")

set(CMAKE_C_FLAGS_RELEASE "-g -march=sandybridge -pthread -O -fPIC")
set(CMAKE_C_FLAGS_DEBUG "-g -march=native -pthread -O -fPIC")

#set(CMAKE_C_FLAGS_RELEASE "-g -march=sandybridge -pthread -fPIC")
#set(CMAKE_C_FLAGS_DEBUG "-g -march=native -pthread -fPIC")

add_definitions("-Wall -Wno-unused-result -Wno-stringop-truncation")

#add_compile_options(-fsanitize=address)
#add_link_options(-fsanitize=address)

# Package defines

message(STATUS "version=${ver} src=${CMAKE_CURRENT_SOURCE_DIR}")

set(CPACK_PACKAGE_VERSION ${ver})
set(CPACK_GENERATOR "RPM;DEB;TGZ")
set(CPACK_PACKAGE_NAME "dtn")
set(CPACK_PACKAGE_RELEASE 1)
set(CPACK_PACKAGE_CONTACT "Charles Shiflett")
set(CPACK_PACKAGE_VENDOR "ESnet")
set(CPACK_DEBIAN_PACKAGE_DEPENDS "")
set(CPACK_PACKAGING_INSTALL_PREFIX ${CMAKE_INSTALL_PREFIX})
set(CPACK_PACKAGE_FILE_NAME "${CPACK_PACKAGE_NAME}-${CPACK_PACKAGE_VERSION}-${CPACK_PACKAGE_RELEASE}.${CMAKE_SYSTEM_PROCESSOR}")
include(CPack)


ExternalProject_Add(zstd_project
  URL https://github.com/facebook/zstd/releases/download/v1.6.0/zstd-1.6.0.tar.gz
  URL_HASH SHA256=2ba599ae2a257976278e7e71e998433a387bfd18aa7b78678229fd5d84f5e9b8
  CONFIGURE_COMMAND echo
  BUILD_COMMAND     cd lib && make ZSTD_LEGACY_SUPPORT=0 ZSTD_LIB_DEPRECATED=0  ZSTD_LIB_DICTBUILDER=0  -j 24 lib-nomt
  INSTALL_COMMAND   make -j 24 PREFIX=${CMAKE_CURRENT_BINARY_DIR}/zstd ZSTD_LEGACY_SUPPORT=0 ZSTD_LIB_DEPRECATED=0  ZSTD_LIB_DICTBUILDER=0  lib-nomt install
  BUILD_BYPRODUCTS  libzstd.a
  BUILD_IN_SOURCE   1
  DOWNLOAD_EXTRACT_TIMESTAMP true
)

add_library(zstd STATIC IMPORTED)
set_property(TARGET zstd PROPERTY IMPORTED_LOCATION ${CMAKE_CURRENT_BINARY_DIR}/zstd/lib/libzstd.a)
add_dependencies(zstd zstd_project)

ExternalProject_Add(isa-l_crypto_project
  URL https://github.com/intel/isa-l_crypto/archive/refs/tags/v2.26.1.zip
  URL_HASH SHA256=1a5f20fd0f48552783d9132380d184107d300f37c830b2859f321fbd41292b0e
  CONFIGURE_COMMAND ./autogen.sh && ./configure --prefix=${CMAKE_CURRENT_BINARY_DIR}/isal
  BUILD_COMMAND     make -j 24
  INSTALL_COMMAND   make install
  BUILD_BYPRODUCTS  libisal_crypto.a
  BUILD_IN_SOURCE   1
  DOWNLOAD_EXTRACT_TIMESTAMP true
)


add_library(isal STATIC IMPORTED)
set_property(TARGET isal PROPERTY IMPORTED_LOCATION ${CMAKE_CURRENT_BINARY_DIR}/isal/lib/libisal_crypto.a)
add_dependencies(isal isa-l_crypto_project)

ExternalProject_Add(ck_project
  URL https://github.com/concurrencykit/ck/archive/refs/tags/0.7.2.zip
  URL_HASH SHA256=b558c9f92d8ee8c115ce41dc1f6e4d08f0ec3c38401a3aa3f75017a0383eccfc
  CONFIGURE_COMMAND ./configure --prefix=${CMAKE_CURRENT_BINARY_DIR}/ck
  BUILD_COMMAND     make -j 24
  INSTALL_COMMAND   make install
  BUILD_BYPRODUCTS  libck.a
  BUILD_IN_SOURCE   1
  DOWNLOAD_EXTRACT_TIMESTAMP true
)

include(FetchContent)
FetchContent_Declare(
  blake3
  URL https://github.com/BLAKE3-team/BLAKE3/archive/refs/tags/1.8.9.tar.gz
  URL_HASH SHA256=e5c4e4cc0cf38530aa34ed9db3579e0bcfb8a130029f724196a7e8ec9be69748
  SOURCE_SUBDIR c
)
FetchContent_MakeAvailable(blake3)
FetchContent_GetProperties(blake3 SOURCE_DIR blake3_SOURCE_DIR BINARY_DIR blake3_BINARY_DIR)

# Create link_libraries.txt for RUST application
set(OUTPUT_FILE "${CMAKE_CURRENT_BINARY_DIR}/link_libraries.txt")
file(WRITE "${OUTPUT_FILE}" "${CMAKE_CURRENT_BINARY_DIR}/libdtn.a\n")
file(APPEND "${OUTPUT_FILE}" "${CMAKE_CURRENT_BINARY_DIR}/isal/lib/libisal_crypto.a\n")
file(APPEND "${OUTPUT_FILE}" "${CMAKE_CURRENT_BINARY_DIR}/zstd/lib/libzstd.a\n")
file(APPEND "${OUTPUT_FILE}" "${CMAKE_CURRENT_BINARY_DIR}/ck/lib/libck.a\n")
file(APPEND "${OUTPUT_FILE}" "${blake3_BINARY_DIR}/libblake3.a\n")

# Build test
include_directories(include ${CMAKE_CURRENT_BINARY_DIR}/ck/include)

add_executable(ck_test test/ck.c)
add_dependencies(ck_test ck_project)

add_executable(blake3_test test/test_blake3.c)
target_link_libraries(blake3_test blake3)


# Build libdtn.a
include_directories(include ${CMAKE_CURRENT_BINARY_DIR}/isal/include)
include_directories(${CMAKE_CURRENT_BINARY_DIR}/zstd/include)
include_directories(${CMAKE_CURRENT_BINARY_DIR}/ck/include)
include_directories(${blake3_SOURCE_DIR}/c)

set(SOURCES src/file_io.c src/args.c
            src/engine_shmem.c
            src/engine_posix.c
            src/engine_dummy.c)
set (ENGINES __ENGINE_POSIX__ __ENGINE_DUMMY__ __ENGINE_SHMEM__ )

set(CMAKE_FIND_LIBRARY_SUFFIXES ".a")
find_library(LIBURING_LIBRARY uring)
if (LIBURING_LIBRARY)
  message(STATUS "Found liburing at: ${LIBURING_LIBRARY}")
  file(APPEND "${OUTPUT_FILE}" "${LIBURING_LIBRARY}\n")
  list(APPEND SOURCES src/engine_uring.c)
  list(APPEND ENGINES __ENGINE_URING__)
else()
  message(WARNING "liburing not found. uring support disabled.")
endif()


add_library(dtn STATIC ${SOURCES} src/dtn.c)
add_dependencies(dtn isa-l_crypto_project zstd_project ck_project)

target_compile_definitions(dtn PUBLIC ${ENGINES})
