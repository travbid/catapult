
add_library(my_depend_lib STATIC)
target_sources(my_depend_lib
  PUBLIC FILE_SET CXX_MODULES FILES my_depend.cppm
  PRIVATE my_depend.cpp
)
target_include_directories(my_depend_lib
  PRIVATE utils
)
