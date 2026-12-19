use super::{
	Compiler, //
	CppModuleBmiStrategy,
	CppModulesCapability,
	CppStdModuleProvider,
	ExeLinker,
	ScanDeps,
};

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
		Some("-fPIC".to_owned())
	}

	fn position_independent_executable_flag(&self) -> Option<String> {
		Some("-fPIE".to_owned())
	}

	fn cpp_modules(&self) -> Option<CppModulesCapability> {
		let compiler_path = std::path::PathBuf::from(self.cmd.first().unwrap());
		let scan_deps_path = compiler_path.to_string_lossy().to_string();
		Some(CppModulesCapability {
			scan_deps: ScanDeps::Integrated {
				compiler_cmd: vec![
					scan_deps_path,
					"-M".to_owned(),
					"-fdeps-format=p1689r5".to_owned(), //"--compile-std-module".to_owned()
				],
				format_arg: "-fdeps-file=".to_owned(),
			},
			modules_flag: Some(vec![
				"-fmodules".to_owned(), //"--compile-std-module".to_owned()
			]),
			bmi_strategy: CppModuleBmiStrategy::CompilerCache { bmi_extension: ".gcm".to_owned() },
			std_module_provider: Some(CppStdModuleProvider::GccCompilerGenerated),
		})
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
