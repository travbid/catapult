mod clang;
mod emscripten;
mod gcc;
mod msvc;
mod nasm;

use std::{fs, path::PathBuf, process};

use crate::imported_library::ImportedModuleUnit;

const CLANG_ID: &str = "clang version ";
const EMSCRIPTEN_ID: &str = "emcc ";
const GCC_ID: &str = "gcc version ";
const NASM_ID: &str = "NASM version ";
const TARGET_PREFIX: &str = "Target: ";

pub(crate) enum ScanDepsOutput {
	Flag(String),
	Stdout,
}

pub(crate) enum ScanDeps {
	External {
		driver_args: Vec<String>,
		output: ScanDepsOutput,
	},
	Integrated {
		args: Vec<String>,
		depfile_flag: String,
		output_arg: String,
		target_arg: String,
	},
}

pub struct CppModulesCapability {
	pub(crate) scan_deps: ScanDeps,
	pub(crate) modules_flags: Vec<String>,
	pub(crate) bmi_strategy: CppModuleBmiStrategy,
}

pub(crate) enum CppModuleBmiStrategy {
	Precompile {
		precompile_flag: String,
		interface_lang_flags: Vec<String>,
		module_file_flag: String,
		bmi_extension: String,
		bmi_object_flags: Vec<String>,
	},
	ModuleMapper {
		compile_flags: Vec<String>,
		mapper_flag: String,
		bmi_extension: String,
	},
	// Currently unused, may be useful for gcc in the future.
	#[allow(dead_code)]
	CompilerCache {
		compile_flags: Vec<String>,
		cache_dir_name: String,
	},
}

pub trait Assembler {
	fn id(&self) -> String;
	fn version(&self) -> String;

	fn cmd(&self) -> Vec<String>;
	fn out_flag(&self) -> String;
	fn depfile_flags(&self, dep_file: &str) -> Vec<String>;
}

pub trait Compiler {
	fn id(&self) -> String;
	fn version(&self) -> String;
	fn target(&self) -> String;

	fn cmd(&self) -> Vec<String>;
	fn out_flag(&self) -> String;
	fn depfile_flags(&self, dep_file: &str) -> Vec<String>;
	fn c_std_flag(&self, std: &str) -> Result<String, String>;
	fn cpp_std_flag(&self, std: &str) -> Result<String, String>;
	fn position_independent_code_flag(&self) -> Option<String>;
	fn position_independent_executable_flag(&self) -> Option<String>;

	fn cpp_modules(&self) -> Option<CppModulesCapability>;
	fn std_module_sources(&self, compile_opts: &[String]) -> Result<Option<Vec<ImportedModuleUnit>>, String>;
}

pub trait StaticLinker {
	fn cmd(&self) -> Vec<String>;
}

pub trait ExeLinker {
	fn cmd(&self) -> Vec<String>;
	fn position_independent_executable_flag(&self) -> Option<String>;
}

pub(super) fn identify_assembler(cmd: Vec<String>) -> Result<Box<dyn Assembler>, String> {
	log::debug!("identify_assembler() cmd: {}", cmd.join(" "));
	let exe = match cmd.first() {
		Some(x) => x,
		None => return Err("Assembler command is empty".to_owned()),
	};
	let version_output = match process::Command::new(exe).arg("-v").output() {
		Ok(x) => {
			if !x.status.success() {
				return Err(format!("Assembler command returned non-success exit code: \"{} -v\": {}", exe, x.status));
			}
			String::from_utf8_lossy(&x.stdout).into_owned() + &String::from_utf8_lossy(&x.stderr)
		}
		Err(e) => {
			return Err(format!("Error executing assembler command \"{} -v\": {}", exe, e));
		}
	};
	log::debug!("{} -v output: {}", exe, version_output);

	let lines = version_output.lines().collect::<Vec<&str>>();
	let first_line = match lines.first() {
		None => return Err("Assembler command output empty. Could not identify assembler".to_owned()),
		Some(x) => x,
	};

	if first_line.starts_with(NASM_ID) {
		log::info!("assembler: NASM");
		let version = find_version(first_line, NASM_ID);
		log::info!("assembler version: {}", version);

		return Ok(Box::new(nasm::Nasm { cmd, version }));
	}

	Err(format!("Could not identify assembler \"{}\"", exe))
}

fn run_version_probe(cmd: &[String]) -> Result<String, String> {
	let exe = match cmd.first() {
		Some(x) => x,
		None => return Err("Command is empty".to_owned()),
	};
	// The `-v` flag is a shorthand for '--verbose' or '--version --verbose'
	// and outputs to stderr instead of stdout.
	// Forward `&cmd[1..]` so cross-compilation flags such as `--target=...`
	// report the configured target triple instead of the host triple.
	match process::Command::new(exe).args(&cmd[1..]).arg("-v").output() {
		Ok(x) => {
			let stderr = String::from_utf8_lossy(&x.stderr).into_owned();
			if !x.status.success() {
				let mut msg =
					format!("Command returned non-success exit code: \"{} -v\" ({})", cmd.join(" "), x.status);
				let stderr_trimmed = stderr.trim();
				if !stderr_trimmed.is_empty() {
					msg.push('\n');
					msg.push_str(stderr_trimmed);
				}
				return Err(msg);
			}
			Ok(stderr)
		}
		Err(e) => Err(format!("Error executing command: \"{} -v\" ({})", cmd.join(" "), e)),
	}
}

pub(super) fn identify_compiler(cmd: Vec<String>) -> Result<Box<dyn Compiler>, String> {
	log::debug!("identify_compiler() cmd: {}", cmd.join(" "));
	let version_output = run_version_probe(&cmd)?;
	log::debug!("{} -v output: {}", cmd.join(" "), version_output);
	identify_compiler_from_output(&version_output, &cmd)
}

fn identify_compiler_from_output(version_output: &str, cmd: &[String]) -> Result<Box<dyn Compiler>, String> {
	let lines = version_output.lines().collect::<Vec<&str>>();
	if lines.is_empty() {
		return Err(format!("Command output empty: \"{} -v\"", cmd.join(" ")));
	}

	// Check Emscripten before Clang because `emcc -v` also prints a `clang version ...` line.
	if let Some(emcc) = identify_emscripten(&lines, cmd)? {
		Ok(emcc)
	} else if let Some(clang) = identify_clang(&lines, cmd)? {
		Ok(clang)
	} else if let Some(gcc) = identify_gcc(&lines, cmd)? {
		Ok(gcc)
	} else {
		Err(format!("Could not identify compiler: \"{}\"", cmd.join(" ")))
	}
}

pub(super) fn identify_linker(cmd: Vec<String>) -> Result<Box<dyn ExeLinker>, String> {
	log::debug!("identify_linker() cmd: {}", cmd.join(" "));
	let version_output = run_version_probe(&cmd)?;
	log::debug!("{} -v output: {}", cmd.join(" "), version_output);

	let lines = version_output.lines().collect::<Vec<&str>>();
	if lines.is_empty() {
		return Err(format!("Command output empty: \"{} -v\"", cmd.join(" ")));
	}

	// Check Emscripten before Clang because `emcc -v` also prints a `clang version ...` line.
	if let Some(emcc) = identify_emscripten(&lines, &cmd)? {
		Ok(emcc)
	} else if let Some(clang) = identify_clang(&lines, &cmd)? {
		Ok(clang)
	} else if let Some(gcc) = identify_gcc(&lines, &cmd)? {
		Ok(gcc)
	} else {
		Err(format!("Could not identify linker: \"{}\"", cmd.join(" ")))
	}
}

fn find_target(lines: &[&str]) -> Result<String, String> {
	let target = match lines.iter().find(|l| l.starts_with(TARGET_PREFIX)) {
		None => return Err(format!("Could not find target prefix in command output: \"{}\"", TARGET_PREFIX)),
		Some(x) => x[TARGET_PREFIX.len()..].to_owned(),
	};
	log::info!("compiler target: {}", target);
	Ok(target)
}

fn identify_clang(lines: &[&str], cmd: &[String]) -> Result<Option<Box<clang::Clang>>, String> {
	let Some(version_line) = lines
		.iter()
		.find(|l| l.starts_with(CLANG_ID) || l.contains(&(String::from(" ") + CLANG_ID)))
	else {
		return Ok(None);
	};
	log::info!("compiler: clang");
	let version = find_version(version_line, CLANG_ID);
	log::info!("compiler version: {}", version);
	let target = find_target(lines)?;
	let target_windows = target.contains("-windows-");
	Ok(Some(Box::new(clang::Clang { cmd: cmd.to_vec(), version, target, target_windows })))
}

fn identify_gcc(lines: &[&str], cmd: &[String]) -> Result<Option<Box<gcc::Gcc>>, String> {
	let Some(version_line) = lines.iter().find(|l| l.starts_with(GCC_ID)) else {
		return Ok(None);
	};
	log::info!("compiler: gcc");
	let version = find_version(version_line, GCC_ID);
	log::info!("compiler version: {}", version);
	let target = find_target(lines)?;
	Ok(Some(Box::new(gcc::Gcc { cmd: cmd.to_vec(), version, target })))
}

fn identify_emscripten(lines: &[&str], cmd: &[String]) -> Result<Option<Box<emscripten::Emscripten>>, String> {
	let Some(version_line) = lines.iter().find(|l| l.starts_with(EMSCRIPTEN_ID)) else {
		return Ok(None);
	};
	log::info!("compiler: emscripten");
	let close_paren_idx = version_line
		.chars()
		.position(|x| x == ')')
		.map_or(EMSCRIPTEN_ID.len(), |x| x + 1);
	let bgn_idx = close_paren_idx
		+ version_line[close_paren_idx..]
			.chars()
			.position(|x| !x.is_whitespace())
			.unwrap_or(0);
	let version = match version_line[bgn_idx..].find(' ') {
		None => &version_line[bgn_idx..],
		Some(offset) => &version_line[bgn_idx..bgn_idx + offset],
	}
	.to_owned();
	log::info!("compiler version: {}", version);
	let target = find_target(lines)?;
	Ok(Some(Box::new(emscripten::Emscripten { cmd: cmd.to_vec(), version, target })))
}

fn find_version(line: &str, ver_str: &str) -> String {
	let bgn_idx = line.find(ver_str).unwrap() + ver_str.len();
	let version = match line[bgn_idx..].find(' ') {
		None => &line[bgn_idx..],
		Some(offset) => &line[bgn_idx..bgn_idx + offset],
	};
	version.to_owned()
}

pub(super) fn query_compiler_file_name(
	cmd: &[String],
	compile_opts: &[String],
	file_name: &str,
) -> Result<PathBuf, String> {
	log::debug!("query_compiler_file_name {}", cmd.join(" "));
	let exe = cmd.first().ok_or_else(|| "C++ compiler command is empty".to_owned())?;
	let output = process::Command::new(exe)
		.args(&cmd[1..])
		.args(compile_opts)
		.arg(format!("-print-file-name={}", file_name))
		.output()
		.map_err(|e| {
			format!("Could not query stdlib modules manifest: {} via \"{}\" ({})", file_name, cmd.join(" "), e)
		})?;
	if !output.status.success() {
		let stderr = String::from_utf8_lossy(&output.stderr);
		let stderr = stderr.trim();
		if stderr.is_empty() {
			return Err(format!(
				"Stdlib modules manifest query failed: {} via \"{}\" ({})",
				file_name,
				cmd.join(" "),
				output.status
			));
		}
		return Err(format!(
			"Stdlib modules manifest query failed: {} via \"{}\" ({}): {}",
			file_name,
			cmd.join(" "),
			output.status,
			stderr
		));
	}
	let raw_path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
	log::debug!("query_compiler_file_name raw path: {}", raw_path);
	if raw_path.is_empty() || raw_path == file_name {
		return Err(format!("Could not find stdlib modules manifest: {} via \"{}\"", file_name, cmd.join(" ")));
	}
	let path = PathBuf::from(raw_path);
	Ok(fs::canonicalize(&path).unwrap_or(path))
}

pub(super) fn msvc_compiler() -> Box<dyn Compiler> {
	Box::new(msvc::Msvc {})
}

#[cfg(test)]
pub(crate) fn test_clang(target: &str) -> Box<clang::Clang> {
	Box::new(clang::Clang {
		cmd: vec!["clang++".to_owned()],
		version: "20.0.0".to_owned(),
		target: target.to_owned(),
		target_windows: target.contains("-windows-"),
	})
}

#[cfg(test)]
pub(crate) fn test_gcc(version: &str, target: &str) -> Box<gcc::Gcc> {
	Box::new(gcc::Gcc {
		cmd: vec!["g++".to_owned()],
		version: version.to_owned(),
		target: target.to_owned(),
	})
}

#[cfg(test)]
pub(crate) fn test_emscripten() -> Box<emscripten::Emscripten> {
	Box::new(emscripten::Emscripten {
		cmd: vec!["em++".to_owned()],
		version: "4.0.0".to_owned(),
		target: "wasm32-unknown-emscripten".to_owned(),
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn identifies_cross_clang_and_emscripten_from_version_output() {
		let clang_output = "\
clang++: warning: argument unused during compilation: '-fuse-ld=lld'
clang version 21.1.8
Target: aarch64-unknown-linux-gnu
";
		let cmd = vec!["clang++".to_owned(), "--target=aarch64-linux-gnu".to_owned()];
		let clang = identify_compiler_from_output(clang_output, &cmd).unwrap();
		assert_eq!(clang.id(), "clang");
		assert_eq!(clang.version(), "21.1.8");
		assert_eq!(clang.target(), "aarch64-unknown-linux-gnu");
		assert_eq!(clang.cmd(), cmd);

		// Emscripten prints a `clang version ...` line too; dispatch must still classify it as Emscripten.
		let emcc_output = "\
emcc (Emscripten gcc/clang-like replacement + linker emulating GNU ld) 3.1.74 (abc)
clang version 20.0.0
Target: wasm32-unknown-emscripten
";
		let emcc = identify_compiler_from_output(emcc_output, &["em++".to_owned()]).unwrap();
		assert_eq!(emcc.id(), "emscripten");
		assert_eq!(emcc.version(), "3.1.74");
		assert_eq!(emcc.target(), "wasm32-unknown-emscripten");
	}
}

// # Expected outputs

// ## clang on Ubuntu
// Ubuntu clang version 17.0.0 (++20230911073219+0176e8729ea4-1~exp1~20230911073329.40)
// Target: x86_64-pc-linux-gnu
// Thread model: posix
// InstalledDir: /usr/bin
// Found candidate GCC installation: /usr/bin/../lib/gcc/x86_64-linux-gnu/11
// Found candidate GCC installation: /usr/bin/../lib/gcc/x86_64-linux-gnu/12
// Selected GCC installation: /usr/bin/../lib/gcc/x86_64-linux-gnu/12
// Candidate multilib: .;@m64
// Selected multilib: .;@m64
// Found CUDA installation: /usr/local/cuda, version

// ## clang on Windows
// clang version 16.0.1
// Target: x86_64-pc-windows-msvc
// Thread model: posix
// InstalledDir: C:\Program Files\LLVM\bin

// ## gcc on Ubuntu
// Using built-in specs.
// COLLECT_GCC=g++
// COLLECT_LTO_WRAPPER=/usr/lib/gcc/x86_64-linux-gnu/11/lto-wrapper
// OFFLOAD_TARGET_NAMES=nvptx-none:amdgcn-amdhsa
// OFFLOAD_TARGET_DEFAULT=1
// Target: x86_64-linux-gnu
// Configured with: ../src/configure -v --with-pkgversion='Ubuntu 11.4.0-1ubuntu1~22.04' --with-bugurl=file:///usr/share/doc/gcc-11/README.Bugs --enable-languages=c,ada,c++,go,brig,d,fortran,objc,obj-c++,m2 --prefix=/usr --with-gcc-major-version-only --program-suffix=-11 --program-prefix=x86_64-linux-gnu- --enable-shared --enable-linker-build-id --libexecdir=/usr/lib --without-included-gettext --enable-threads=posix --libdir=/usr/lib --enable-nls --enable-bootstrap --enable-clocale=gnu --enable-libstdcxx-debug --enable-libstdcxx-time=yes --with-default-libstdcxx-abi=new --enable-gnu-unique-object --disable-vtable-verify --enable-plugin --enable-default-pie --with-system-zlib --enable-libphobos-checking=release --with-target-system-zlib=auto --enable-objc-gc=auto --enable-multiarch --disable-werror --enable-cet --with-arch-32=i686 --with-abi=m64 --with-multilib-list=m32,m64,mx32 --enable-multilib --with-tune=generic --enable-offload-targets=nvptx-none=/build/gcc-11-XeT9lY/gcc-11-11.4.0/debian/tmp-nvptx/usr,amdgcn-amdhsa=/build/gcc-11-XeT9lY/gcc-11-11.4.0/debian/tmp-gcn/usr --without-cuda-driver --enable-checking=release --build=x86_64-linux-gnu --host=x86_64-linux-gnu --target=x86_64-linux-gnu --with-build-config=bootstrap-lto-lean --enable-link-serialization=2
// Thread model: posix
// Supported LTO compression algorithms: zlib zstd
// gcc version 11.4.0 (Ubuntu 11.4.0-1ubuntu1~22.04)
