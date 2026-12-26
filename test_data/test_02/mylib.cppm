export module mylib;

import mylib_helper;

// Static builds leave SYMBOL_EXPORT empty so object files do not carry export directives.
// On Windows, __declspec(dllexport) in a static library causes binaries that link it to re-export those symbols.
// On Unix, __attribute__((visibility("default"))) causes shared libraries that build with hidden visibility to
// re-export those symbols.
#if defined(MYLIB_SHARED)
#if defined(_WIN32) || defined(__CYGWIN__)
#define SYMBOL_EXPORT __declspec(dllexport)
#else
#define SYMBOL_EXPORT __attribute__((visibility("default")))
#endif
#else
#define SYMBOL_EXPORT
#endif

export SYMBOL_EXPORT int add_two(int a);
