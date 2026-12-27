cmake_minimum_required(VERSION 3.28)

set(CMAKE_CXX_EXTENSIONS OFF)
set(CMAKE_CXX_STANDARD 23)
set(CMAKE_EXPORT_COMPILE_COMMANDS ON)
set(CMAKE_MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")

project(test_two C CXX ASM_NASM)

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
target_compile_definitions(mylib PRIVATE MYLIB_SHARED)
target_link_libraries(mylib PRIVATE mylib_helper my_depend_lib)

add_executable(myexe main.cpp)
target_compile_definitions(myexe PRIVATE MY_DEFINE="abc def")
target_link_libraries(myexe PRIVATE mylib my_depend_lib blobject nasmobjs zstd)
