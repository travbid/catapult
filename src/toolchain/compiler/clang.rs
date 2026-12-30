use std::{
	env, fs,
	io::{ErrorKind, Write},
	path::{Path, PathBuf},
	process::{Command, Stdio},
};

use crate::{cpp_modules::parse_std_modules_json, imported_library::ImportedModuleUnit};

use super::{
	Compiler, //
	CppModuleBmiStrategy,
	CppModulesCapability,
	ExeLinker,
	ScanDeps,
	ScanDepsOutput,
	query_compiler_file_name,
};

const STDLIB_PROBE_SRC: &str = "\
#include <version>
#if defined(_LIBCPP_VERSION)
CATAPULT_STDLIB_LIBCXX
#elif defined(__GLIBCXX__)
CATAPULT_STDLIB_LIBSTDCXX
#elif defined(_MSVC_STL_VERSION)
CATAPULT_STDLIB_MSVC
#endif
";

const LIBCXX_MODULES_JSON: &str = "libc++.modules.json";
const LIBSTDCXX_MODULES_JSON: &str = "libstdc++.modules.json";
const MSVC_STL_MODULES_JSON: &str = "modules.json";

enum DetectedStdLib {
	LibCxx,
	LibStdCxx,
	MsvcStl,
}

pub(crate) struct Clang {
	pub(super) cmd: Vec<String>,
	pub(super) version: String,
	pub(super) target: String,
	pub(super) target_windows: bool,
}

impl Compiler for Clang {
	fn id(&self) -> String {
		"clang".to_owned()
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
		match self.target_windows {
			true => None,
			false => Some("-fPIC".to_owned()),
		}
	}

	fn position_independent_executable_flag(&self) -> Option<String> {
		match self.target_windows {
			true => None,
			false => Some("-fPIE".to_owned()),
		}
	}

	fn cpp_modules(&self) -> Option<CppModulesCapability> {
		Some(cpp_modules_capability(ScanDepsOutput::Flag("-o".to_owned())))
	}

	fn std_module_sources(&self, compile_opts: &[String]) -> Result<Option<Vec<ImportedModuleUnit>>, String> {
		std_module_sources(&self.cmd, compile_opts)
	}
}

pub(super) fn cpp_modules_capability(scan_deps_output: ScanDepsOutput) -> CppModulesCapability {
	CppModulesCapability {
		scan_deps: ScanDeps::External {
			driver_args: vec!["--format=p1689".to_owned()],
			output: scan_deps_output,
		},
		modules_flags: Vec::new(),
		bmi_strategy: CppModuleBmiStrategy::Precompile {
			precompile_flag: "--precompile".to_owned(),
			interface_lang_flags: vec!["-x".to_owned(), "c++-module".to_owned()],
			module_file_flag: "-fmodule-file={}={}".to_owned(),
			bmi_extension: ".pcm".to_owned(),
			// Suppresses unused-argument warnings when `cpp_compiler` carries flags like
			// `-stdlib=libc++` that the compiler does not use during `.pcm` to `.o` code generation.
			bmi_object_flags: vec!["-Wno-unused-command-line-argument".to_owned()],
		},
	}
}

pub(super) fn std_module_sources(
	cmd: &[String],
	compile_opts: &[String],
) -> Result<Option<Vec<ImportedModuleUnit>>, String> {
	let exe = cmd.first().ok_or_else(|| "C++ compiler command is empty".to_owned())?;
	let mut child = Command::new(exe)
		.args(&cmd[1..])
		.args(compile_opts)
		.args([
			// Treat stdin as C++ source because `-` does not have a file extension.
			"--language=c++",
			// Run only the preprocessor so stdout contains our stdlib marker macros.
			// Emscripten's `em++` driver checks specifically for `-E` (not `--preprocess`)
			// to enter preprocess-only mode and initialize its sysroot.
			"-E",
			// Omit `#line` markers from preprocessed output to keep stdout parsing simple.
			"--no-line-commands",
			// Print included header paths to stderr so MSVC STL discovery can locate `<version>`.
			"--trace-includes",
			// Read the probe source from stdin.
			"-",
		])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.map_err(|e| format!("Could not run C++ stdlib probe: \"{}\" ({})", cmd.join(" "), e))?;
	if let Some(mut stdin) = child.stdin.take() {
		if let Err(e) = stdin.write_all(STDLIB_PROBE_SRC.as_bytes()) {
			// Ignore BrokenPipe because the compiler can exit early on bad flags, and wait_with_output surfaces stderr.
			if e.kind() != ErrorKind::BrokenPipe {
				return Err(format!("Could not write C++ stdlib probe stdin: {}", e));
			}
		}
	}
	let output = child
		.wait_with_output()
		.map_err(|e| format!("Could not read C++ stdlib probe output: {}", e))?;
	if !output.status.success() {
		let stderr = String::from_utf8_lossy(&output.stderr);
		let stderr = stderr.trim();
		if stderr.is_empty() {
			return Err(format!("C++ stdlib probe failed: \"{}\" ({})", cmd.join(" "), output.status));
		}
		return Err(format!("C++ stdlib probe failed: \"{}\" ({}): {}", cmd.join(" "), output.status, stderr));
	}

	let stdout = String::from_utf8_lossy(&output.stdout);
	let detected = stdout
		.lines()
		.map(str::trim)
		.find_map(|line| match line {
			"CATAPULT_STDLIB_LIBCXX" => Some(DetectedStdLib::LibCxx),
			"CATAPULT_STDLIB_LIBSTDCXX" => Some(DetectedStdLib::LibStdCxx),
			"CATAPULT_STDLIB_MSVC" => Some(DetectedStdLib::MsvcStl),
			_ => None,
		})
		.ok_or_else(|| format!("Could not detect C++ standard library: \"{}\"", cmd.join(" ")))?;

	let manifest_path = match detected {
		DetectedStdLib::LibCxx => query_compiler_file_name(cmd, compile_opts, LIBCXX_MODULES_JSON)?,
		DetectedStdLib::LibStdCxx => query_compiler_file_name(cmd, compile_opts, LIBSTDCXX_MODULES_JSON)?,
		DetectedStdLib::MsvcStl => {
			// `query_compiler_file_name` does not search MSVC's `modules/` directory.
			// Instead, `--trace-includes` prints top-level includes to stderr as
			// `. <toolset>\include\version`. MSVC ships `modules\modules.json` as a
			// sibling of that `include\` directory.
			let stderr = String::from_utf8_lossy(&output.stderr);
			let version_header = stderr.lines().find_map(|line| {
				let path = Path::new(line.strip_prefix(". ")?.trim());
				let file_name = path.file_name()?.to_str()?;
				file_name.eq_ignore_ascii_case("version").then(|| path.to_path_buf())
			});
			let manifest_candidate = if let Some(version_header) = version_header {
				// Catapult only checks the toolset that owns `<version>` so it does not
				// mix headers and modules across toolsets.
				version_header
					.parent()
					.and_then(Path::parent)
					.map(|toolset_dir| toolset_dir.join("modules").join(MSVC_STL_MODULES_JSON))
			} else {
				// Visual Studio developer prompts set `VCToolsInstallDir` to the active
				// toolset root. Catapult only uses this fallback when `--trace-includes`
				// did not report `<version>`.
				log::warn!(
					"Could not locate MSVC STL <version> header via --trace-includes; falling back to VCToolsInstallDir: \"{}\"",
					cmd.join(" ")
				);
				env::var_os("VCToolsInstallDir")
					.map(|dir| PathBuf::from(dir).join("modules").join(MSVC_STL_MODULES_JSON))
			};
			match manifest_candidate {
				Some(path) => fs::canonicalize(&path).map_err(|e| {
					format!(
						"Could not find MSVC STL modules manifest: {} via \"{}\" ({})",
						path.display(),
						cmd.join(" "),
						e
					)
				})?,
				None => {
					return Err(format!(
						"Could not find MSVC STL modules manifest: {} via \"{}\"",
						MSVC_STL_MODULES_JSON,
						cmd.join(" ")
					));
				}
			}
		}
	};

	let mut units = parse_std_modules_json(&manifest_path)?;
	for unit in &mut units {
		unit.extra_compile_flags
			.push("-Wno-reserved-module-identifier".to_owned());
	}
	Ok(Some(units))
}

impl ExeLinker for Clang {
	fn cmd(&self) -> Vec<String> {
		let mut ret = self.cmd.clone();
		if self.target_windows {
			ret.push("-fuse-ld=lld-link".to_owned());
		}
		ret
	}

	fn position_independent_executable_flag(&self) -> Option<String> {
		match self.target_windows {
			true => None,
			false => Some("-pie".to_owned()),
		}
	}
}
