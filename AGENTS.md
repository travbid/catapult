# Catapult

Catapult is a C/C++ build system and package manager written in Rust (edition 2024; crate `ctplt`, binary `catapult`, library `catapult`). It parses `catapult.toml` manifests and `build.catapult` Starlark recipes into an immutable target graph, then generates build files for Ninja, MSVC, or Xcode.

## Codebase Map

- **CLI** (`src/bin/main.rs`, `src/bin/commands/{new,generate,collate}.rs`): The CLI dispatches the `new`, `generate`, and hidden `collate` subcommands. The `generate` subcommand changes the working directory into `--source-dir` before parsing.
- **Manifest and Starlark parsing** (`src/lib.rs`, `src/starlark_*.rs`): `src/lib.rs` resolves `[dependencies]` (`path` and `registry` are supported, while `git` is unimplemented) and evaluates each `build.catapult` file.
- **Core IR** (`src/starlark_project.rs`, `src/project.rs`, `src/target.rs`, `src/link_type.rs`): `StarProject::into_project()` lowers Starlark targets into an immutable `Project` graph. Concrete targets live in `src/{executable,static_library,shared_library,object_library,interface_library,imported_library}.rs`. `src/misc.rs` provides source classification and insertion-ordered `IndexMap` and `IndexSet` collections.
- **Toolchains and generators** (`src/toolchain.rs`, `src/toolchain/compiler/`, `src/generator.rs`, `src/generator/{ninja,msvc,xcode}.rs`, `src/cpp_modules.rs`): These modules probe compilers, map target-platform extensions and flags, and emit build files.

## Key Invariants and Gotchas

- **Immutable targets and declaration order**: Targets are immutable once Starlark creates them. Within a single `build.catapult` file, you must declare each library before any target that depends on it (`validate_library_dependency_order`).
- **Dependency namespace names**: Starlark binds each dependency under its own `[package].name`, not under the key in the parent's `[dependencies]` table.
- **Link identity (`src/link_type.rs`)**: `LinkPtr` compares and hashes targets by `Arc::as_ptr` pointer identity rather than by target name.
- **Link propagation (`src/target.rs`)**: `propagated_links()` returns a `(public, private)` pair of dependencies that a downstream linker must consume. `StaticLibrary` and `ObjectLibrary` do not run a linker, so they propagate both public and private links. `SharedLibrary`, `InterfaceLibrary`, and `ImportedLibrary` propagate only their public links. `collect_links_topological()` deduplicates links and orders each dependent before the targets that it depends on.
- **Configuration-agnostic usage requirements**: `internal_includes()`, `internal_defines()`, and `internal_link_flags()` do not vary by build profile yet.
- **Imported libraries (`src/imported_library.rs`)**: `LinkPtr::Imported` currently backs the `std.std` and `std.compat` singletons, and `std.compat` propagates `std.std`. The type is structured so future work can add Common Package Specification (CPS) libraries to it.
- **Ninja generator (`src/generator/ninja.rs`)**: The Ninja generator is single-configuration and uses `--profile`. `ensure_link_target` memoizes each `LinkPtr` in `state.link_targets`, and `collect_link_inputs` collects deduplicated linker inputs and shared-library rpaths. Route generated paths through `NinjaPath` and quote shell arguments with `quote_shell_arg` or `quote_rule_arg`. Load the `cpp-modules` skill (`.agents/skills/cpp-modules/SKILL.md`) when working on C++20 modules or `import std`.
- **MSVC and Xcode generators (`src/generator/msvc.rs`, `src/generator/xcode.rs`)**: Both generators are multi-configuration. Where possible, they should generate projects that match what Visual Studio/Xcode themselves would create. MSVC rejects `--profile` and supports C++20 modules and `import std` through MSBuild's native module scanning. `get_toolchain(..., for_msvc: true)` installs a placeholder MSVC compiler so Starlark `GLOBAL.toolchain` queries work without MSVC installed. Xcode rejects C++20 module sources (`.cppm` and `.ixx`), `ImportedOrigin::StdModule`, and `generator_vars`, and ignores `--profile`. Xcode only instantiates `src/generator/xcode/compiler.rs` during generation, not during Starlark parsing.
- **Toolchain probing (`src/toolchain/compiler.rs`)**: `identify_compiler` and `identify_linker` must check Emscripten before Clang because `emcc -v` also prints `clang version`. Compiler and linker probes forward extra command arguments before `-v` so cross-compilation flags affect target detection.

## Build, Test, and Workspace

- **Formatting**: CI enforces `cargo fmt --check`. The repository's `rustfmt.toml` uses hard tabs and a 120-character line width.
- **Offline unit tests**: Run `cargo test --lib` to execute all inline unit tests across `src/` without network access.
- **Full test suite**: `cargo test` also runs `tests/test.rs`. That integration test changes the process working directory to `test_data/test_01` and always sends an HTTP `GET` request to the `zstd` registry to verify `catapult.hash`, even when the local cache is warm.
- **Logging**: Set `CATAPULT_LOG=debug` or `CATAPULT_LOG=info` to enable log output. Logging defaults to `warn`.
- **Fixtures**: `test_data/test_01` is a C++17 project without modules. `test_data/test_02` is a C++23 project with C++20 modules and `import std`. `test_data/test_xcode_basic` tests Xcode on macOS.
- **Local Ninja check** (requires network access for `zstd`, and `toolchain_clang.toml` requires `libc++`):
  ```bash
  cargo build
  ./target/debug/catapult generate --source-dir test_data/test_02 --build-dir build_02-clang --generator Ninja --toolchain test_data/toolchain_clang.toml --profile Debug
  ninja -C build_02-clang -v myexe mytest
  ```
- **CI**: `.github/workflows/ci.yaml` ignores changes to `**.md` files.
- **Local scratch files**: Untracked root directories and files (`build_*`, `*.svg`, `*.log`, `gen_build_graph.py`, `todo.md`, and handoff notes) are local development artifacts. Leave them untouched unless the user asks about them.
