use std::{
	fs,
	io::{ErrorKind, Write},
	path::PathBuf,
	process::{Command, Stdio},
};

use crate::cpp_modules::parse_std_modules_json;

use super::{
	Compiler, //
	CppModuleBmiStrategy,
	CppModulesCapability,
	CppStdModuleProvider,
	CppStdModuleSources,
	ExeLinker,
	ScanDeps,
};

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

	fn depfile_flags(&self, out_file: &str, dep_file: &str) -> Vec<String> {
		vec![
			"-MD".to_owned(),
			"-MT".to_owned(),
			out_file.to_owned(),
			"-MF".to_owned(),
			dep_file.to_owned(),
		]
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
		Some(CppModulesCapability {
			scan_deps: ScanDeps::External {
				driver_args: vec!["--format=p1689".to_owned()],
				output_flag: Some("-o".to_owned()),
				compiler_cmd: Compiler::cmd(self),
			},
			modules_flag: None,
			bmi_strategy: CppModuleBmiStrategy::Precompile {
				precompile_flag: "--precompile".to_owned(),
				interface_lang_flags: vec!["-x".to_owned(), "c++-module".to_owned()],
				module_file_flag: "-fmodule-file={}={}".to_owned(),
				bmi_extension: ".pcm".to_owned(),
			},
			std_module_provider: Some(CppStdModuleProvider::LibCxx),
		})
	}

	fn std_module_sources(
		&self,
		provider: &CppStdModuleProvider,
		compile_opts: &[String],
	) -> Result<Option<CppStdModuleSources>, String> {
		match provider {
			CppStdModuleProvider::LibCxx => {
				match detect_cpp_stdlib(self, compile_opts)? {
					DetectedStdLib::LibCxx => {}
					DetectedStdLib::LibStdCxx => {
						return Err("libstdc++ detected; libc++ is required for Clang std modules".to_owned());
					}
					DetectedStdLib::MsvcStl => {
						return Err("MSVC STL detected; libc++ is required for Clang std modules".to_owned());
					}
					DetectedStdLib::Unknown => {
						return Err("Could not detect C++ standard library; libc++ is required for Clang std modules"
							.to_owned());
					}
				}
				let modules_json = find_libcxx_modules_json(self, compile_opts)?;
				let sources = parse_std_modules_json(&modules_json)?;
				Ok(Some(sources))
			}
			CppStdModuleProvider::GccCompilerGenerated => Ok(None),
		}
	}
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

enum DetectedStdLib {
	LibCxx,
	LibStdCxx,
	MsvcStl,
	Unknown,
}

fn detect_cpp_stdlib(cpp_compiler: &Clang, compile_opts: &[String]) -> Result<DetectedStdLib, String> {
	let cmd = Compiler::cmd(cpp_compiler);
	let exe = cmd.first().ok_or_else(|| "C++ compiler command is empty".to_owned())?;
	let mut command = Command::new(exe);
	command
		.args(&cmd[1..])
		.args(compile_opts)
		.args(["-x", "c++", "-E", "-P", "-"])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped());
	let mut child = command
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
	for line in stdout.lines().map(str::trim) {
		match line {
			"CATAPULT_STDLIB_LIBCXX" => return Ok(DetectedStdLib::LibCxx),
			"CATAPULT_STDLIB_LIBSTDCXX" => return Ok(DetectedStdLib::LibStdCxx),
			"CATAPULT_STDLIB_MSVC" => return Ok(DetectedStdLib::MsvcStl),
			_ => {}
		}
	}
	Ok(DetectedStdLib::Unknown)
}

fn find_libcxx_modules_json(cpp_compiler: &Clang, compile_opts: &[String]) -> Result<PathBuf, String> {
	let cmd = Compiler::cmd(cpp_compiler);
	let exe = cmd.first().ok_or_else(|| "C++ compiler command is empty".to_owned())?;
	let output = Command::new(exe)
		.args(&cmd[1..])
		.args(compile_opts)
		.arg(format!("-print-file-name={}", LIBCXX_MODULES_JSON))
		.output()
		.map_err(|e| {
			format!(
				"Could not query stdlib modules manifest: {} via \"{}\" ({})",
				LIBCXX_MODULES_JSON,
				cmd.join(" "),
				e
			)
		})?;
	if !output.status.success() {
		let stderr = String::from_utf8_lossy(&output.stderr);
		let stderr = stderr.trim();
		if stderr.is_empty() {
			return Err(format!(
				"Stdlib modules manifest query failed: {} via \"{}\" ({})",
				LIBCXX_MODULES_JSON,
				cmd.join(" "),
				output.status
			));
		}
		return Err(format!(
			"Stdlib modules manifest query failed: {} via \"{}\" ({}): {}",
			LIBCXX_MODULES_JSON,
			cmd.join(" "),
			output.status,
			stderr
		));
	}
	let raw_path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
	if raw_path.is_empty() || raw_path == LIBCXX_MODULES_JSON {
		return Err(format!(
			"Could not find stdlib modules manifest: {} via \"{}\"",
			LIBCXX_MODULES_JSON,
			cmd.join(" ")
		));
	}
	let path = PathBuf::from(raw_path);
	Ok(fs::canonicalize(&path).unwrap_or(path))
}
