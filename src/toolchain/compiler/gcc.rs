use crate::{cpp_modules::parse_std_modules_json, imported_library::ImportedModuleUnit};

use super::{
	Compiler, //
	CppModuleBmiStrategy,
	CppModulesCapability,
	ExeLinker,
	ScanDeps,
	query_compiler_file_name,
};

const LIBSTDCXX_MODULES_JSON: &str = "libstdc++.modules.json";

pub(crate) struct Gcc {
	pub(super) cmd: Vec<String>,
	pub(super) version: String,
	pub(super) target: String,
}

impl Compiler for Gcc {
	fn id(&self) -> String {
		"gcc".to_owned()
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
		Some("-fPIC".to_owned())
	}

	fn position_independent_executable_flag(&self) -> Option<String> {
		Some("-fPIE".to_owned())
	}

	fn cpp_modules(&self) -> Option<CppModulesCapability> {
		// GCC 14 added P1689 scanning (-fdeps-format=p1689r5) with -fmodules-ts; GCC 15 added -fmodules.
		let modules_flag = match self
			.version
			.split(['.', '-'])
			.next()
			.and_then(|s| s.parse::<u32>().ok())
		{
			Some(..=13) => return None,
			Some(14) => "-fmodules-ts",
			Some(_) | None => "-fmodules",
		};
		Some(CppModulesCapability {
			scan_deps: ScanDeps::Integrated {
				args: vec!["-M".to_owned(), "-fdeps-format=p1689r5".to_owned()],
				depfile_flag: "-MF".to_owned(),
				output_arg: "-fdeps-file=".to_owned(),
				target_arg: "-fdeps-target=".to_owned(),
			},
			modules_flags: vec![modules_flag.to_owned()],
			bmi_strategy: CppModuleBmiStrategy::ModuleMapper {
				// Suppresses GCC's GNU Make `.c++-module` and `.PHONY` depfile rules that Ninja's `deps = gcc` rejects.
				compile_flags: vec!["-Mno-modules".to_owned()],
				mapper_flag: "-fmodule-mapper=".to_owned(),
				bmi_extension: ".gcm".to_owned(),
			},
		})
	}

	fn std_module_sources(&self, compile_opts: &[String]) -> Result<Option<Vec<ImportedModuleUnit>>, String> {
		if self.cpp_modules().is_none() {
			return Ok(None);
		}
		let manifest_path = query_compiler_file_name(&self.cmd, compile_opts, LIBSTDCXX_MODULES_JSON)?;
		Ok(Some(parse_std_modules_json(&manifest_path)?))
	}
}

impl ExeLinker for Gcc {
	fn cmd(&self) -> Vec<String> {
		self.cmd.clone()
	}

	fn position_independent_executable_flag(&self) -> Option<String> {
		Some("-pie".to_owned())
	}
}
