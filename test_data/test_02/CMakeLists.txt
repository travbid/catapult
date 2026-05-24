cmake_minimum_required(VERSION 4.3)

set(CMAKE_CXX_EXTENSIONS OFF)
set(CMAKE_CXX_MODULE_STD ON)
set(CMAKE_EXPERIMENTAL_CXX_IMPORT_STD "451f2fe2-a8a2-47c3-bc32-94786d8fc91b")
set(CMAKE_CXX_STANDARD 23)
set(CMAKE_CXX_FLAGS_INIT -stdlib=libc++)
set(CMAKE_EXE_LINKER_FLAGS_INIT -stdlib=libc++)
set(CMAKE_SHARED_LINKER_FLAGS_INIT -stdlib=libc++)
set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")

project(test_two C CXX ASM_NASM)

message(STATUS "CMAKE_CXX_COMPILER_IMPORT_STD='${CMAKE_CXX_COMPILER_IMPORT_STD}'")

add_subdirectory(submodules/blobject)
add_subdirectory(submodules/my_depend)
add_subdirectory(submodules/nasmproj)

add_library(mylib_helper STATIC)
target_sources(mylib_helper
  PUBLIC FILE_SET CXX_MODULES FILES mylib_helper.cppm
  PRIVATE mylib_helper.cpp
)

add_library(mylib SHARED)
target_sources(mylib
  PUBLIC FILE_SET CXX_MODULES FILES mylib.cppm
  PRIVATE mylib.cpp
)
target_link_libraries(mylib PRIVATE mylib_helper my_depend_lib)

add_executable(myexe main.cpp)
target_compile_definitions(myexe PRIVATE MY_DEFINE="abc def")
target_link_libraries(myexe PRIVATE mylib my_depend_lib blobject nasmobjs zstd)
