use crate::imported_library::ImportedModuleUnit;

use super::{Compiler, CppModulesCapability, ExeLinker, ScanDepsOutput, clang};

pub(crate) struct Emscripten {
	pub(super) cmd: Vec<String>,
	pub(super) version: String,
	pub(super) target: String,
}

impl Compiler for Emscripten {
	fn id(&self) -> String {
		"emscripten".to_owned()
	}

	fn version(&self) -> String {
		self.version.clone()
	}

	fn target(&self) -> String {
		self.target.clone()
	}

	fn cmd(&self) -> Vec<String> {
		self.cmd.clone()
	}

	fn out_flag(&self) -> String {
		"-o".to_owned()
	}

	fn depfile_flags(&self, dep_file: &str) -> Vec<String> {
		vec!["-MD".to_owned(), "-MF".to_owned(), dep_file.to_owned()]
	}

	fn c_std_flag(&self, std: &str) -> Result<String, String> {
		match std {
			"11" => Ok("-std=c11".to_owned()),
			"17" => Ok("-std=c17".to_owned()),
			"23" => Ok("-std=c23".to_owned()),
			_ => Err(format!("C standard not supported by compiler: {std}")),
		}
	}

	fn cpp_std_flag(&self, std: &str) -> Result<String, String> {
		match std {
			"11" => Ok("-std=c++11".to_owned()),
			"14" => Ok("-std=c++14".to_owned()),
			"17" => Ok("-std=c++17".to_owned()),
			"20" => Ok("-std=c++20".to_owned()),
			"23" => Ok("-std=c++23".to_owned()),
			_ => Err(format!("C++ standard not supported by compiler: {std}")),
		}
	}

	fn position_independent_code_flag(&self) -> Option<String> {
		// Static libraries must be compiled with `-fPIC` so `wasm-ld` can link them into
		// Emscripten `-shared` side modules without non-PIC relocation errors.
		Some("-fPIC".to_owned())
	}

	fn position_independent_executable_flag(&self) -> Option<String> {
		// Emscripten uses `-fPIC` (rather than `-fPIE`) for `MAIN_MODULE` executables so
		// `em++` injects `-fvisibility=default`. Passing `-fPIC` also enables `+mutable-globals`,
		// matching `.pcm` files built for libraries when `position_independent_code` is enabled.
		Some("-fPIC".to_owned())
	}

	fn cpp_modules(&self) -> Option<CppModulesCapability> {
		// `emscan-deps` parses arguments through Emscripten's driver, which joins `-o $out`
		// into `-o$out` that `clang-scan-deps` rejects. Redirecting stdout to `$out` avoids
		// that rewriting.
		Some(clang::cpp_modules_capability(ScanDepsOutput::Stdout))
	}

	fn std_module_sources(&self, compile_opts: &[String]) -> Result<Option<Vec<ImportedModuleUnit>>, String> {
		clang::std_module_sources(&self.cmd, compile_opts)
	}
}

impl ExeLinker for Emscripten {
	fn cmd(&self) -> Vec<String> {
		self.cmd.clone()
	}

	fn position_independent_executable_flag(&self) -> Option<String> {
		None
	}
}
