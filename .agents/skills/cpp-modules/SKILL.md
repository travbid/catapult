---
name: cpp-modules
description: >-
  Architecture, cross-file visibility contracts, and platform/CI quirks for Catapult's
  C++20 modules, `catapult collate`, Ninja dyndep generation, and `import std`.
  Use when investigating, modifying, debugging, or reviewing C++20 modules or `import std`.
---

# Catapult C++20 Modules and `import std`

## Ninja Dyndep Architecture

In `src/generator/ninja.rs`, `compile_target_sources` enters the two-phase Ninja module pipeline (`uses_cpp_modules`) when a target has C++ or module sources and either declares module units of its own or has direct module dependencies. Compiler capabilities come from `Compiler::cpp_modules()` in `src/toolchain/compiler/`.

1. **Scan (`scan_cpp_deps`)**: Each `.cppm`, `.ixx`, and `.cpp` unit emits a P1689 JSON scan file and a header depfile. Clang and Emscripten run an external `scan_deps` tool from the toolchain file (`clang-scan-deps` with `-o $out`, `emscan-deps` with stdout redirected to `> $out`), while GCC uses its integrated scanner without `scan_deps`.
2. **Collate (`catapult collate` → `collate_modules` in `src/cpp_modules.rs`)**: The Ninja rule invokes the current `catapult` binary to read the target's scan files along with its `--dep` and `--transitive-dep` scan files. Collation writes a Ninja dyndep file (`<target>.dd`) and one `.modmap` file per translation unit.
3. **Compile**: Clang and Emscripten use a two-step `Precompile` strategy that compiles `.cppm` to `.pcm` and then compiles `.pcm` to an object file. GCC uses a single-step `ModuleMapper` strategy that emits both the object file and an implicit `.gcm` output from one `compile_cpp_object` invocation. GCC dyndep implicit inputs point to the producer's object file, while GCC `.modmap` files point to the producer's `.gcm` file.

## Cross-File Contracts

- **Private module BMI propagation**: In `src/generator/ninja.rs`, `build_link_arg` forwards `link_private` module scans into `transitive_cpp20_deps` only when the target exports module units of its own. Downstream consumers of that target's BMI need those transitive BMIs to compile, even though those consumers cannot directly import the private modules.
- **Visibility enforcement**: `collect_target_module_deps` removes direct dependencies from the transitive scan list before invoking `catapult collate`. Inside `collate_modules`, direct imports must match `direct_providers` (populated from `--module-in` and `--dep`). After direct imports pass validation, `collate_modules` expands transitive BMI dependencies from `all_providers` via BFS so the compiler can still locate private transitive BMIs.
- **Restat preservation**: `StagedFiles` writes temporary files and skips replacing unchanged `.dd` and `.modmap` files. That behavior allows Ninja's `restat = 1` rule to prune unnecessary downstream rebuilds.
- **Standard library modules (`import std`)**: `StdModuleNamespace` (`src/starlark_api.rs`) exposes `std.std` and `std.compat`, and `std.compat` publicly requires `std.std`. In Ninja, `add_imported_lib_target` probes the C++ compiler once per generation via `Compiler::std_module_sources()` (`state.std_module_units`), parses the compiler's P3286 or MSVC STL manifest via `parse_std_modules_json`, and writes build outputs under `<build_dir>/std/<target>.dir/<logical_name>.*`.

## Visual Studio (MSVC) Generator Architecture

In `src/generator/msvc.rs`, MSBuild drives scanning, BMI compilation, and cross-project BMI resolution natively:

- **Module units**: `.cppm` and `.ixx` sources emit `<ClCompile Include="..."><CompileAs>CompileAsCppModule</CompileAs></ClCompile>` (including under `generator_vars`). Module implementation units and consumers remain regular `.cpp` items.
- **Scanning**: Targets that own `.cppm` sources or link a target exposing modules (including `std.std` or `std.compat`) emit `<ScanSourceForModuleDependencies>true</ScanSourceForModuleDependencies>` unless overridden in `profile.vcxproj.cl_compile`.
- **BMI visibility and `ProjectReference` propagation**: `DynamicLibrary` targets with `.cppm` sources emit `<AllProjectBMIsArePublic>true</AllProjectBMIsArePublic>` because MSBuild defaults that property to `false` for DLLs. `add_project_references` propagates each dependency's `public_links()` recursively (deduplicated) so consumers see public module BMIs; `link_private` is not propagated, while MSBuild follows transitive `.ifc` references automatically when a public module interface imports a private dependency.
- **Standard library modules (`import std`)**: Targets that do not link `std.std` or `std.compat` emit `<EnableStdModules>false</EnableStdModules>`. Targets that link either rely on MSBuild's built-in `ComputeStdModulesCompileInputs` (which loads both `std.ixx` and `std.compat.ixx` from `modules.json`). Static libraries that consume `std` modules without owning `.cppm` sources emit `<AllProjectBMIsArePublic>false</AllProjectBMIsArePublic>` so they do not export `std.ixx.ifc`. Libraries that both own `.cppm` sources and consume `std` modules privately still export `std.ixx.ifc` to direct consumers because MSBuild collects all `CompileAsCppModule` items when `AllProjectBMIsArePublic` is `true`.

## Platform and CI Quirks

- **Ubuntu `clang-tools`**: Ubuntu does not install an unversioned `/usr/bin/clang-scan-deps` symlink. CI appends the resolved `clang++` binary directory to `PATH`.
- **Ubuntu `libc++-21-dev`**: Ubuntu installs `libc++.modules.json` under `/usr/lib/x86_64-linux-gnu/` with relative `../share/libc++/v1/...` paths that assume `/usr/lib/llvm-21/lib/`. CI creates a `/usr/lib/share/libc++` symlink to work around that layout.
- **GCC 15 at `-O3` with `std.compat`**: Ubuntu's GCC 15 enables `_FORTIFY_SOURCE=3` at `-O3`, which triggers GCC PR 124477 when code calls fortified C functions through `import std.compat`. `test_data/toolchain_gcc.toml` disables fortify in the Release profile.
- **Windows Clang**: Visual Studio 18 ships MSVC STL 14.52+, which requires Clang 22 or newer (`STL1000`).
- **Emscripten**: `emscan-deps` runs Emscripten's argument parser, which joins `-o $out` into `-o$out` that `clang-scan-deps` rejects, so Catapult redirects `emscan-deps` stdout to `$out` (wrapped in `cmd /s /c "..."` on Windows because Ninja invokes `CreateProcessA` without a shell). `Emscripten::std_module_sources()` shares `clang::std_module_sources()`, whose `-E` stdlib probe populates a cold Emscripten sysroot before querying `libc++.modules.json`. When `position_independent_code` is enabled, both libraries and executables pass `-fPIC` so `+mutable-globals` matches across `.pcm` files.
- **Debugging**: Inspect the generated `*.json`, `<target>.dd`, and `*.modmap` files inside `<build_dir>/<project>/<target>.dir/`, or run `catapult generate` with `CATAPULT_LOG=debug`.
