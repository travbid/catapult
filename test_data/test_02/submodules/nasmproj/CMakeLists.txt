
add_library(nasmobjs OBJECT
    nasmproj.h
    nasmsrc.asm
)

target_include_directories(nasmobjs
  PUBLIC .
)
