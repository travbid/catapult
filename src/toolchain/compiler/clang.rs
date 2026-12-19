use std::{
	fs,
	io::Write,
	path::{Path, PathBuf},
	process::{Command, Stdio},
};

use serde::Deserialize;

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
		let compiler_path = std::path::PathBuf::from(self.cmd.first().unwrap());
		let scan_deps_path = compiler_path
			.with_file_name("clang-scan-deps")
			.to_string_lossy()
			.to_string();
		Some(CppModulesCapability {
			scan_deps: ScanDeps::External {
				driver_cmd: vec![scan_deps_path, "--format=p1689".to_owned(), "-o".to_owned()],
				compiler_cmd: Compiler::cmd(self),
			},
			modules_flag: None,
			bmi_strategy: CppModuleBmiStrategy::Precompile {
				precompile_flag: "--precompile".to_owned(),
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

#[derive(Deserialize)]
struct StdModulesManifest {
	#[serde(default)]
	modules: Vec<StdModuleEntry>,
}

#[derive(Deserialize)]
struct StdModuleEntry {
	#[serde(rename = "logical-name")]
	logical_name: String,
	#[serde(rename = "source-path")]
	source_path: String,
	#[serde(rename = "local-arguments", default)]
	local_arguments: Option<StdModuleLocalArgs>,
}

#[derive(Deserialize, Default)]
struct StdModuleLocalArgs {
	#[serde(rename = "system-include-directories", default)]
	system_include_directories: Vec<String>,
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
		.map_err(|e| format!("Could not run C++ stdlib probe \"{}\": {}", cmd.join(" "), e))?;
	if let Some(mut stdin) = child.stdin.take() {
		stdin
			.write_all(STDLIB_PROBE_SRC.as_bytes())
			.map_err(|e| format!("Could not write C++ stdlib probe stdin: {}", e))?;
	}
	let output = child
		.wait_with_output()
		.map_err(|e| format!("Could not read C++ stdlib probe output: {}", e))?;
	if !output.status.success() {
		return Err(format!("C++ stdlib probe failed for \"{}\": {}", cmd.join(" "), output.status));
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
		.map_err(|e| format!("Could not query {} with \"{}\": {}", LIBCXX_MODULES_JSON, cmd.join(" "), e))?;
	if !output.status.success() {
		return Err(format!("Querying {} failed for \"{}\": {}", LIBCXX_MODULES_JSON, cmd.join(" "), output.status));
	}
	let raw_path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
	if raw_path.is_empty() || raw_path == LIBCXX_MODULES_JSON {
		return Err(format!("Could not find {} with \"{}\"", LIBCXX_MODULES_JSON, cmd.join(" ")));
	}
	let path = PathBuf::from(raw_path);
	Ok(fs::canonicalize(&path).unwrap_or(path))
}

fn parse_std_modules_json(json_path: &Path) -> Result<CppStdModuleSources, String> {
	let base_dir = json_path
		.parent()
		.ok_or_else(|| format!("Invalid modules manifest path: {}", json_path.display()))?;
	let content =
		fs::read_to_string(json_path).map_err(|e| format!("Could not read {}: {}", json_path.display(), e))?;
	let manifest: StdModulesManifest =
		serde_json::from_str(&content).map_err(|e| format!("Could not parse {}: {}", json_path.display(), e))?;

	let mut std_source = None;
	let mut compat_source = None;
	let mut include_dirs = Vec::new();

	for module in manifest.modules {
		let resolved_src = resolve_manifest_path(base_dir, &module.source_path);
		match module.logical_name.as_str() {
			"std" => std_source = Some(resolved_src),
			"std.compat" => compat_source = Some(resolved_src),
			_ => continue,
		}
		if let Some(local_args) = module.local_arguments {
			for dir in local_args.system_include_directories {
				let resolved_dir = resolve_manifest_path(base_dir, &dir);
				if !include_dirs.contains(&resolved_dir) {
					include_dirs.push(resolved_dir);
				}
			}
		}
	}

	let std = std_source.ok_or_else(|| format!("Missing \"std\" module entry in {}", json_path.display()))?;
	let compat =
		compat_source.ok_or_else(|| format!("Missing \"std.compat\" module entry in {}", json_path.display()))?;

	Ok(CppStdModuleSources { std, compat, include_dirs })
}

fn resolve_manifest_path(base_dir: &Path, raw: &str) -> PathBuf {
	let joined = base_dir.join(raw);
	fs::canonicalize(&joined).unwrap_or(joined)
}
