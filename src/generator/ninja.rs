use core::default::Default;
use std::{
	collections::HashMap,
	io::Write,
	path::{Path, PathBuf}, //
	sync::Arc,
};

use log;

use super::{TargetPlatform, Toolchain};
use crate::{
	GlobalOptions,
	executable::Executable,
	imported_library::{ImportedConfig, ImportedLibrary, ImportedModuleUnit, ImportedOrigin},
	interface_library::InterfaceLibrary,
	link_type::LinkPtr,
	misc::{
		SourcePath,
		Sources,
		index_set::IndexSet, //
		join_parent,
	},
	object_library::ObjectLibrary,
	project::Project,
	shared_library::SharedLibrary,
	starlark_context::{StarContext, StarContextCompiler},
	starlark_generator::eval_vars,
	starlark_object_library::StarGeneratorVars,
	static_library::StaticLibrary,
	target::{LinkTarget, Target},
	toolchain::{
		Profile,
		compiler::{
			Assembler, //
			Compiler,
			CppModuleBmiStrategy,
			CppModulesCapability,
			ExeLinker,
			ScanDeps,
			ScanDepsOutput,
		},
	},
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct NinjaPath(String);

impl NinjaPath {
	pub(crate) fn new(path: &str) -> Result<Self, String> {
		if path.is_empty() {
			return Err("Ninja paths cannot be empty".to_owned());
		}
		if path.contains(['\n', '\r', '|']) {
			return Err(format!("Ninja paths cannot contain newline or '|' characters: {path:?}"));
		}
		Ok(Self(path.to_owned()))
	}

	fn from_path(path: &Path) -> Result<Self, String> {
		let path = path
			.to_str()
			.ok_or_else(|| format!("Path is not valid UTF-8: {}", path.display()))?
			.trim_start_matches(r"\\?\");
		Self::new(path)
	}

	fn as_str(&self) -> &str {
		&self.0
	}

	fn with_suffix(&self, suffix: &str) -> Result<Self, String> {
		Self::new(&format!("{}{}", self.0, suffix))
	}

	pub(crate) fn escape(&self) -> String {
		let mut escaped = String::with_capacity(self.0.len());
		for ch in self.0.chars() {
			match ch {
				'$' => escaped.push_str("$$"),
				':' => escaped.push_str("$:"),
				' ' => escaped.push_str("$ "),
				_ => escaped.push(ch),
			}
		}
		escaped
	}
}

fn input_path(src: &Path, project_path: &Path) -> Result<NinjaPath, String> {
	if src.is_relative() {
		NinjaPath::from_path(&project_path.join(src))
	} else {
		NinjaPath::from_path(src)
	}
}

fn output_path(build_dir: &Path, project_name: &str, src: &str, ext: &str) -> Result<NinjaPath, String> {
	NinjaPath::from_path(&build_dir.join(project_name).join(src.to_owned() + ext))
}

fn output_subfolder_path(
	build_dir: &Path,
	project_name: &str,
	subfolder: &str,
	src: &str,
	ext: &str,
) -> Result<NinjaPath, String> {
	NinjaPath::from_path(
		&build_dir
			.join(project_name)
			.join(subfolder.to_owned() + ".dir")
			.join(src.to_owned() + ext),
	)
}

fn transform_defines(defines: &[String]) -> Vec<String> {
	defines
		.iter()
		.map(|x| {
			let mut s = x.split('=');
			let def_name = s.next().unwrap(); // MY_DEFINE
			let def_value = s.collect::<Vec<_>>();
			let def = if def_value.is_empty() {
				x.clone()
			} else {
				let def_value = def_value.join("=").replace('"', r#"\""#); // \"abc def\"
				if def_value.contains(char::is_whitespace) {
					def_name.to_owned() + r#"=""# + &def_value + r#"""# // MY_DEFINE="\"abc def\""
				} else {
					def_name.to_owned() + "=" + &def_value // MY_DEFINE=\"abcdef\"
				}
			};
			"-D".to_string() + &def
		})
		.collect()
}

#[derive(Clone)]
#[allow(dead_code)]
enum NinjaDeps {
	Gcc,
	Msvc, // `deps = msvc` is unused until catapult supports using cl.exe with Ninja
}

impl NinjaDeps {
	fn as_str(&self) -> &'static str {
		match self {
			Self::Gcc => "gcc",
			Self::Msvc => "msvc",
		}
	}
}

#[derive(Clone)]
struct NinjaRspFile {
	rspfile: String,
	rspfilecontent: String,
}

#[derive(Clone, Default)]
struct NinjaRule {
	name: String,
	command: Vec<String>,
	depfile: Option<String>,
	deps: Option<NinjaDeps>,
	description: Option<String>,
	dyndep: Option<String>,
	generator: bool,
	restat: Option<String>,
	rspfile: Option<NinjaRspFile>,
}

impl NinjaRule {
	fn as_string(&self) -> String {
		let mut ret = format!(
			r#"rule {}
  command = {}"#,
			self.name,
			self.command.join(" ")
		);
		if let Some(depfile) = &self.depfile {
			ret += "\n  depfile = ";
			ret += depfile;
		}
		if let Some(dep) = &self.deps {
			ret += "\n  deps = ";
			ret += dep.as_str();
		}
		if let Some(desc) = &self.description {
			ret += "\n  description = ";
			ret += desc;
		}
		if let Some(dyndep) = &self.dyndep {
			ret += "\n  dyndep = ";
			ret += dyndep;
		}
		if self.generator {
			ret += "\n  generator = 1";
		}
		if let Some(restat) = &self.restat {
			ret += "\n  restat = ";
			ret += restat;
		}
		if let Some(rspfile) = &self.rspfile {
			ret += "\n  rspfile = ";
			ret += &rspfile.rspfile;
			ret += "\n  rspfilecontent = ";
			ret += &rspfile.rspfilecontent;
		}
		ret += "\n\n";
		ret
	}
}

#[derive(Default)]
struct NinjaRules {
	scan_cpp_deps: Option<NinjaRule>,
	collate_cpp_modules: Option<NinjaRule>,
	precompile_cpp_mod: Option<NinjaRule>,
	compile_cpp_bmi_object: Option<NinjaRule>,
	compile_c_object: Option<NinjaRule>,
	compile_cpp_object: Option<NinjaRule>,
	assemble_nasm_object: Option<NinjaRule>,
	link_static_lib: Option<NinjaRule>,
	link_shared: Option<NinjaRule>,
	link_exe: Option<NinjaRule>,
}

#[derive(Default)]
struct NinjaBuild {
	inputs: Vec<NinjaPath>,
	implicit_inputs: Vec<NinjaPath>,
	order_only_inputs: Vec<NinjaPath>,
	output_targets: Vec<NinjaPath>,
	implicit_outputs: Vec<NinjaPath>,
	rule_name: String,
	keyval_set: HashMap<String, Vec<String>>,
	dyndep: Option<NinjaPath>,
}

impl NinjaBuild {
	fn as_string(&self) -> String {
		let escape_paths = |paths: &[NinjaPath]| paths.iter().map(NinjaPath::escape).collect::<Vec<_>>().join(" ");
		let mut ret = String::new();
		ret += &format!("build {}", escape_paths(&self.output_targets));
		if !self.implicit_outputs.is_empty() {
			ret += " | ";
			ret += &escape_paths(&self.implicit_outputs);
		}
		ret += &format!(": {}", self.rule_name);
		if !self.inputs.is_empty() {
			ret += " ";
			ret += &escape_paths(&self.inputs);
		}
		if !self.implicit_inputs.is_empty() {
			ret += " | ";
			ret += &escape_paths(&self.implicit_inputs);
		}
		if !self.order_only_inputs.is_empty() {
			ret += " || ";
			ret += &escape_paths(&self.order_only_inputs);
		}
		ret += "\n";
		if let Some(dyndep) = &self.dyndep {
			ret += &format!("  dyndep = {}\n", dyndep.escape());
		}
		for (key, values) in &self.keyval_set {
			if !values.is_empty() {
				ret += &format!("  {key} = {}\n", values.join(" ").replace('$', "$$"));
			}
		}
		ret += "\n";
		ret
	}
}

const SCAN_DEPS_RULE_NAME: &str = "scan_cpp_deps";
const COLLATE_RULE_NAME: &str = "collate_cpp_modules";
const PRECOMPILE_CPP_MOD_RULE_NAME: &str = "precompile_cpp_module";
const COMPILE_CPP_BMI_OBJECT_RULE_NAME: &str = "compile_cpp_bmi_object";
const COMPILE_CPP_OBJECT_RULE_NAME: &str = "compile_cpp_object";

fn quote_shell_arg(arg: &str) -> String {
	#[cfg(windows)]
	{
		if !arg.is_empty()
			&& !arg.chars().any(|ch| {
				ch.is_whitespace()
					|| matches!(ch, '"' | '&' | '|' | '<' | '>' | '^' | '(' | ')' | '%' | '!' | ';' | ',')
			}) {
			return arg.to_owned();
		}
		let mut quoted = String::with_capacity(arg.len() + 2);
		quoted.push('"');
		let mut backslashes = 0usize;
		for ch in arg.chars() {
			if ch == '\\' {
				backslashes += 1;
			} else if ch == '"' {
				for _ in 0..(backslashes * 2 + 1) {
					quoted.push('\\');
				}
				quoted.push('"');
				backslashes = 0;
			} else {
				for _ in 0..backslashes {
					quoted.push('\\');
				}
				backslashes = 0;
				quoted.push(ch);
			}
		}
		for _ in 0..(backslashes * 2) {
			quoted.push('\\');
		}
		quoted.push('"');
		quoted
	}
	#[cfg(not(windows))]
	{
		if !arg.is_empty()
			&& arg.chars().all(|ch| {
				ch.is_ascii_alphanumeric() || matches!(ch, '/' | '.' | '_' | '-' | '+' | '=' | ':' | '@' | ',')
			}) {
			return arg.to_owned();
		}
		format!("'{}'", arg.replace('\'', "'\\''"))
	}
}

fn quote_rule_arg(arg: &str) -> String {
	quote_shell_arg(arg).replace('$', "$$")
}

fn scan_cpp_deps(
	compiler: &dyn Compiler,
	cap: &CppModulesCapability,
	toolchain: &Toolchain,
	target_name: &str,
) -> Result<NinjaRule, String> {
	let command = match &cap.scan_deps {
		ScanDeps::External { driver_args, output } => {
			let scan_deps = match toolchain.scan_deps.as_deref() {
				Some(cmd) => cmd,
				_ => {
					return Err(format!(
						"No scan_deps specified in toolchain. \"scan_deps\" is required to build C++ modules for target: {}",
						target_name
					));
				}
			};
			let mut cmd: Vec<String> = scan_deps.iter().map(|arg| quote_rule_arg(arg)).collect();
			cmd.extend(driver_args.iter().cloned());
			if let ScanDepsOutput::Flag(flag) = output {
				cmd.extend([flag.clone(), "$out".to_owned()]);
			}
			cmd.push("--".to_owned());
			cmd.extend(compiler.cmd().into_iter().map(|arg| quote_rule_arg(&arg)));
			cmd.extend(["$DEFINES".to_owned(), "$INCLUDES".to_owned(), "$FLAGS".to_owned()]);
			// The scanner writes $OBJ_OUT as the depfile target instead of $out because this rule omits -MT.
			// Ninja's `deps = gcc` parser ignores the depfile target name when a depfile has a single rule.
			cmd.extend(compiler.depfile_flags("$out.d"));
			cmd.extend([
				"$LANG_FLAG".to_owned(),
				compiler.out_flag(),
				"$OBJ_OUT".to_owned(),
				"$COMPILE_FLAG".to_owned(),
				"$in".to_owned(),
			]);
			if matches!(output, ScanDepsOutput::Stdout) {
				cmd.extend([">".to_owned(), "$out".to_owned()]);
				#[cfg(windows)]
				{
					// Ninja on Windows runs commands via `CreateProcessA` without a shell, so Catapult
					// wraps stdout redirection in `cmd /s /c "..."` (matching CMake's Ninja generator).
					// TODO: `cmd.exe` does not treat `\"` as an escape and expands `%VAR%` inside quotes,
					// so defines containing shell operators can break here. Revisit this when Ninja
					// `rspfile` support moves `$DEFINES` and `$INCLUDES` out of the command line (or
					// when `emscan-deps` supports `-o`).
					cmd = vec![
						"cmd".to_owned(),
						"/s".to_owned(),
						"/c".to_owned(),
						format!("\"{}\"", cmd.join(" ")),
					];
				}
			}
			cmd
		}
		ScanDeps::Integrated { args, depfile_flag, output_arg, target_arg } => {
			let mut cmd: Vec<String> = compiler.cmd().into_iter().map(|arg| quote_rule_arg(&arg)).collect();
			cmd.extend(args.iter().cloned());
			cmd.extend([depfile_flag.clone(), "$out.d".to_owned()]);
			cmd.push(output_arg.clone() + "$out");
			cmd.push(target_arg.clone() + "$OBJ_OUT");
			cmd.extend([
				"$DEFINES".to_owned(),
				"$INCLUDES".to_owned(),
				"$FLAGS".to_owned(),
				"$in".to_owned(),
			]);
			cmd
		}
	};
	Ok(NinjaRule {
		name: SCAN_DEPS_RULE_NAME.to_owned(),
		command,
		depfile: Some("$out.d".to_owned()),
		deps: Some(NinjaDeps::Gcc),
		description: Some("Scanning C++ module deps $in".to_owned()),
		..Default::default()
	})
}

fn collate_cpp_modules() -> Result<NinjaRule, String> {
	let exe_path = std::env::current_exe().map_err(|e| format!("Could not resolve current executable path: {}", e))?;
	let exe = NinjaPath::from_path(&exe_path)?;
	// Quote the executable path for the shell first, then escape '$' for Ninja rule expansion.
	let command = vec![
		quote_rule_arg(exe.as_str()),
		"collate".to_owned(),
		"--dd-out".to_owned(),
		"$out".to_owned(),
		"$DEPS".to_owned(),
		"$TRANSITIVE_DEPS".to_owned(),
		// BMI_MODE will be one of:
		// - --module-file-flag -fmodule-file={}={}       (clang, `Precompile` strategy)
		// - --module-mapper-ext .gcm                     (gcc, `ModuleMapper` strategy)
		// - --gcm-cache-dir /path/to/build_dir/gcm.cache (gcc, `CompilerCache` strategy)
		"$BMI_MODE".to_owned(),
		"$MODULE_IN".to_owned(),
		"$CPP_IN".to_owned(),
	];
	Ok(NinjaRule {
		name: COLLATE_RULE_NAME.to_owned(),
		command,
		description: Some("Collating C++ module deps $out".to_owned()),
		restat: Some("1".to_owned()),
		..Default::default()
	})
}

fn precompile_cpp_mod(
	compiler: &dyn Compiler,
	precompile_flag: String,
	interface_lang_flags: Vec<String>,
) -> NinjaRule {
	let mut command: Vec<String> = compiler.cmd().into_iter().map(|arg| quote_rule_arg(&arg)).collect();
	command.extend(vec![
		"$DEFINES".to_owned(),
		"$INCLUDES".to_owned(),
		"$FLAGS".to_owned(),
		"$MODULE_MAP".to_owned(),
	]);
	command.extend(compiler.depfile_flags("$out.d"));
	command.extend([compiler.out_flag(), "$out".to_owned(), precompile_flag]);
	command.extend(interface_lang_flags);
	command.push("$in".to_owned());
	NinjaRule {
		name: PRECOMPILE_CPP_MOD_RULE_NAME.to_owned(),
		command,
		depfile: Some("$out.d".to_owned()),
		deps: Some(NinjaDeps::Gcc),
		description: Some("Precompiling C++ module $out".to_owned()),
		..Default::default()
	}
}

fn compile_cpp_bmi_object(compiler: &dyn Compiler, bmi_object_flags: &[String]) -> NinjaRule {
	let mut command: Vec<String> = compiler.cmd().into_iter().map(|arg| quote_rule_arg(&arg)).collect();
	// Lowering a .pcm to .o skips preprocessing, so omit preprocessor and depfile flags.
	command.extend(vec!["$FLAGS".to_owned(), "$MODULE_MAP".to_owned()]);
	command.extend(bmi_object_flags.iter().map(|arg| quote_rule_arg(arg)));
	command.extend(vec![
		compiler.out_flag(),
		"$out".to_owned(),
		"-c".to_owned(),
		"$in".to_owned(),
	]);
	NinjaRule {
		name: COMPILE_CPP_BMI_OBJECT_RULE_NAME.to_owned(),
		command,
		description: Some("Compiling C++ module object $out".to_owned()),
		..Default::default()
	}
}

fn compile_c_object(compiler: &dyn Compiler) -> NinjaRule {
	let mut command: Vec<String> = compiler.cmd().into_iter().map(|arg| quote_rule_arg(&arg)).collect();
	command.extend(vec!["$DEFINES".to_string(), "$INCLUDES".to_string(), "$FLAGS".to_string()]);
	// command.extend(compiler.compiler_flags(msvc_runtime));
	command.extend(compiler.depfile_flags("$out.d"));
	command.extend(vec![compiler.out_flag(), "$out".to_owned()]);
	command.extend(vec!["-c".to_string(), "$in".to_string()]);
	NinjaRule {
		name: String::from("compile_c_object"),
		command,
		depfile: Some("$out.d".to_owned()),
		deps: Some(NinjaDeps::Gcc),
		description: Some("Compiling C object $out".to_owned()),
		..Default::default()
	}
}
fn compile_cpp_object(compiler: &dyn Compiler) -> NinjaRule {
	let mut command: Vec<String> = compiler.cmd().into_iter().map(|arg| quote_rule_arg(&arg)).collect();
	command.extend(vec![
		"$DEFINES".to_owned(),
		"$INCLUDES".to_owned(),
		"$FLAGS".to_owned(),
		"$MODULE_MAP".to_owned(),
	]);
	command.extend(compiler.depfile_flags("$out.d"));
	command.extend(vec![compiler.out_flag(), "$out".to_owned()]);
	command.extend(vec!["-c".to_string(), "$in".to_string()]);
	NinjaRule {
		name: COMPILE_CPP_OBJECT_RULE_NAME.to_owned(),
		command,
		depfile: Some("$out.d".to_owned()),
		deps: Some(NinjaDeps::Gcc),
		description: Some("Compiling C++ object $out".to_owned()),
		..Default::default()
	}
}
fn assemble_nasm_object(assembler: &dyn Assembler) -> NinjaRule {
	let mut command: Vec<String> = assembler.cmd().into_iter().map(|arg| quote_rule_arg(&arg)).collect();
	command.extend(vec!["$DEFINES".to_string(), "$INCLUDES".to_string(), "$FLAGS".to_string()]);
	command.extend(assembler.depfile_flags("$out.d"));
	command.extend(vec![assembler.out_flag(), "$out".to_owned()]);
	command.extend(vec!["$in".to_string()]);
	NinjaRule {
		name: String::from("assemble_nasm_object"),
		command,
		depfile: Some("$out.d".to_owned()),
		deps: Some(NinjaDeps::Gcc),
		description: Some("Assembling NASM object $out".to_owned()),
		..Default::default()
	}
}
fn link_static_lib(static_linker: &[String]) -> NinjaRule {
	let mut command: Vec<String> = static_linker.iter().map(|arg| quote_rule_arg(arg)).collect();
	command.extend(vec!["$out".to_string(), "$LINK_FLAGS".to_string(), "$in".to_string()]);
	NinjaRule {
		name: String::from("link_static_lib"),
		command,
		description: Some("Linking static library $out".to_owned()),
		..Default::default()
	}
}
fn link_shared(shared_linker: &[String]) -> NinjaRule {
	let mut command: Vec<String> = shared_linker.iter().map(|arg| quote_rule_arg(arg)).collect();
	command.extend(vec![
		"$LINK_FLAGS".to_string(),
		"$in".to_string(),
		"-o".to_string(),
		"$out".to_string(),
		"$LINK_PATH".to_string(),
	]);
	NinjaRule {
		name: String::from("link_shared"),
		command,
		description: Some("Linking shared lib $out".to_owned()),
		..Default::default()
	}
}
fn link_exe(exe_linker: &dyn ExeLinker) -> NinjaRule {
	let mut command: Vec<String> = exe_linker.cmd().into_iter().map(|arg| quote_rule_arg(&arg)).collect();
	command.extend(vec![
		"$LINK_FLAGS".to_string(),
		"$in".to_string(),
		"-o".to_string(),
		"$out".to_string(),
		"$LINK_PATH".to_string(),
	]);
	NinjaRule {
		name: String::from("link_exe"),
		command,
		description: Some("Linking executable $out".to_owned()),
		..Default::default()
	}
}

pub struct Ninja {}

struct GeneratorOpts {
	build_dir: PathBuf,
	toolchain: Toolchain,
	profile: Profile,
	global_opts: GlobalOptions,
	target_platform: TargetPlatform,
	star_context: StarContext,
}

#[derive(Default)]
struct NinjaGenerationState {
	rules: NinjaRules,
	build_lines: Vec<NinjaBuild>,
	link_targets: HashMap<LinkPtr, LinkArg>,
	std_module_units: Option<Vec<ImportedModuleUnit>>,
}

#[derive(Default)]
struct SourceData {
	includes: Vec<PathBuf>,
	system_includes: Vec<PathBuf>,
	defines: Vec<String>,
	cpp_compile_flags: Vec<String>,
}

impl Ninja {
	pub fn generate(
		project: Arc<Project>,
		build_dir: &Path,
		toolchain: Toolchain,
		profile: Profile,
		global_opts: GlobalOptions,
		target_platform: TargetPlatform,
	) -> Result<(), String> {
		let mut state = NinjaGenerationState::default();
		let star_context = StarContext {
			c_compiler: toolchain
				.c_compiler
				.as_ref()
				.map(|compiler| StarContextCompiler { target_triple: compiler.target() }),
			cpp_compiler: toolchain
				.cpp_compiler
				.as_ref()
				.map(|compiler| StarContextCompiler { target_triple: compiler.target() }),
		};
		let generator_opts = GeneratorOpts {
			build_dir: build_dir.to_owned(),
			toolchain,
			profile,
			global_opts,
			target_platform,
			star_context,
		};
		Ninja::generate_inner(&project, &generator_opts, &mut state)?;
		let mut rules_str = String::new();
		if let Some(c) = state.rules.scan_cpp_deps {
			rules_str += &c.as_string();
		}
		if let Some(c) = state.rules.collate_cpp_modules {
			rules_str += &c.as_string();
		}
		if let Some(c) = state.rules.precompile_cpp_mod {
			rules_str += &c.as_string();
		}
		if let Some(c) = state.rules.compile_cpp_bmi_object {
			rules_str += &c.as_string();
		}
		if let Some(c) = state.rules.compile_c_object {
			rules_str += &c.as_string();
		}
		if let Some(c) = state.rules.compile_cpp_object {
			rules_str += &c.as_string();
		}
		if let Some(c) = state.rules.assemble_nasm_object {
			rules_str += &c.as_string();
		}
		if let Some(c) = state.rules.link_static_lib {
			rules_str += &c.as_string();
		}
		if let Some(c) = state.rules.link_shared {
			rules_str += &c.as_string();
		}
		if let Some(c) = state.rules.link_exe {
			rules_str += &c.as_string();
		}
		let build_ninja_path = build_dir.join("build.ninja");
		let mut f = match std::fs::File::create(build_ninja_path) {
			Ok(x) => x,
			Err(e) => return Err(format!("Error creating build.ninja: {}", e)),
		};
		if let Err(e) = f.write_all(rules_str.as_bytes()) {
			return Err(format!("Error writing to build.ninja: {}", e));
		}
		for line in state.build_lines {
			if let Err(e) = f.write_all(line.as_string().as_bytes()) {
				return Err(format!("Error writing to build.ninja: {}", e));
			}
		}
		Ok(())
	}

	fn generate_inner(
		project: &Arc<Project>,
		generator_opts: &GeneratorOpts,
		state: &mut NinjaGenerationState,
	) -> Result<(), String> {
		log::debug!("Ninja::generate_inner() build_dir: {}", generator_opts.build_dir.display());

		for subproject in &project.dependencies {
			Ninja::generate_inner(subproject, generator_opts, state)?;
		}

		for lib in &project.link_targets {
			ensure_link_target(lib, generator_opts, state)?;
		}

		for exe in &project.executables {
			add_executable_target(exe, generator_opts, state)?;
		}
		Ok(())
	}
}

struct CompiledSources {
	build_lines: Vec<NinjaBuild>,
	linker_inputs: Vec<NinjaPath>,
	module_scans: Vec<NinjaPath>,
}

#[derive(Default)]
struct TargetModuleDeps {
	direct_dep_scans: Vec<NinjaPath>,
	transitive_dep_scans: Vec<NinjaPath>,
}

struct LinkArg {
	libs: Vec<NinjaPath>,
	public_cpp20_deps: Vec<NinjaPath>,
	transitive_cpp20_deps: Vec<NinjaPath>,
}

fn collect_target_module_deps<'a>(
	direct_links: impl IntoIterator<Item = &'a LinkPtr>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<TargetModuleDeps, String> {
	let direct_links = direct_links.into_iter().cloned().collect::<Vec<_>>();
	let mut direct_dep_scans = IndexSet::new();
	let mut all_transitive_dep_scans = IndexSet::new();

	for link in &direct_links {
		let arg = ensure_link_target(link, generator_opts, state)?;
		direct_dep_scans.extend(arg.public_cpp20_deps.iter().cloned());
		all_transitive_dep_scans.extend(arg.transitive_cpp20_deps.iter().cloned());
	}

	let transitive_dep_scans = all_transitive_dep_scans
		.into_iter()
		.filter(|dep| !direct_dep_scans.contains_key(dep))
		.collect();

	Ok(TargetModuleDeps {
		direct_dep_scans: direct_dep_scans.into_iter().collect(),
		transitive_dep_scans,
	})
}

fn build_link_arg(
	libs: Vec<NinjaPath>,
	own_module_scans: &[NinjaPath],
	link_public: &[LinkPtr],
	link_private: &[LinkPtr],
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<LinkArg, String> {
	let mut public_cpp20_deps: IndexSet<_> = own_module_scans.iter().cloned().collect();
	let mut transitive_cpp20_deps = public_cpp20_deps.clone();
	for link in link_public {
		let arg = ensure_link_target(link, generator_opts, state)?;
		public_cpp20_deps.extend(arg.public_cpp20_deps.iter().cloned());
		transitive_cpp20_deps.extend(arg.transitive_cpp20_deps.iter().cloned());
	}
	// Downstream consumers importing this target's module interfaces also need BMIs for private module dependencies.
	if !own_module_scans.is_empty() {
		for link in link_private {
			let arg = ensure_link_target(link, generator_opts, state)?;
			transitive_cpp20_deps.extend(arg.transitive_cpp20_deps.iter().cloned());
		}
	}

	Ok(LinkArg {
		libs,
		public_cpp20_deps: public_cpp20_deps.into_iter().collect(),
		transitive_cpp20_deps: transitive_cpp20_deps.into_iter().collect(),
	})
}

struct ResolvedLinkInputs {
	linker_inputs: Vec<NinjaPath>,
	rpaths: Vec<String>,
}

fn collect_link_inputs(
	own_linker_inputs: Vec<NinjaPath>,
	internal_links: &[LinkPtr],
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<ResolvedLinkInputs, String> {
	let mut linker_inputs: IndexSet<_> = own_linker_inputs.into_iter().collect();
	let mut rpaths = IndexSet::new();
	for link in internal_links {
		let link_outputs = &ensure_link_target(link, generator_opts, state)?.libs;
		linker_inputs.extend(link_outputs.iter().cloned());
		if matches!(link, LinkPtr::Shared(_)) {
			rpaths.extend(link_outputs.iter().map(|path| {
				Path::new(path.as_str())
					.parent()
					.expect("shared library output path has a parent directory")
					.to_string_lossy()
					.into_owned()
			}));
		}
	}
	Ok(ResolvedLinkInputs {
		linker_inputs: linker_inputs.into_iter().collect(),
		rpaths: rpaths.into_iter().collect(),
	})
}

fn add_static_lib_target(
	lib: &Arc<StaticLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<LinkArg, String> {
	let GeneratorOpts { toolchain, build_dir, target_platform, star_context, .. } = generator_opts;

	let generator_vars = if let Some(gen_func) = &lib.generator_vars {
		eval_vars(gen_func, star_context.clone(), "generator_vars")?
	} else {
		StarGeneratorVars::default()
	};
	let mut includes = lib.internal_includes();
	includes.extend(
		generator_vars
			.include_dirs
			.iter()
			.map(|x| join_parent(&lib.project().info.path, x).full),
	);
	let sources = lib
		.sources
		.extended_with(Sources::from_slice(&generator_vars.sources, &lib.project().info.path)?);
	let mut defines = lib.internal_defines();
	defines.extend_from_slice(&generator_vars.defines);

	let source_data = SourceData { includes, defines, ..Default::default() };
	let module_deps =
		collect_target_module_deps(lib.link_private.iter().chain(lib.link_public.iter()), generator_opts, state)?;

	let compiled = compile_target_sources(
		TargetType::Lib,
		&sources,
		generator_opts,
		lib.as_ref(),
		&source_data,
		&module_deps,
		&mut state.rules,
	)?;

	let out_name =
		output_path(build_dir, &lib.project().info.name, lib.output_name(), &target_platform.static_lib_ext)?;
	let output_targets = vec![out_name.clone()];
	let rule_name = match &state.rules.link_static_lib {
		Some(x) => x.name.clone(),
		None => {
			let static_linker = match &toolchain.static_linker {
				Some(x) => x,
				None => {
					return Err(format!(
						"No static linker specified in toolchain. A static linker is required to build \"{}\".",
						lib.name()
					));
				}
			};
			let link_static_lib_rule = link_static_lib(static_linker);
			let rule_name = link_static_lib_rule.name.clone();
			state.rules.link_static_lib = Some(link_static_lib_rule);
			rule_name
		}
	};
	let link_flags = Vec::new();
	state.build_lines.extend(compiled.build_lines);
	state.build_lines.push(NinjaBuild {
		inputs: compiled.linker_inputs,
		output_targets: output_targets.clone(),
		rule_name,
		keyval_set: HashMap::from([("LINK_FLAGS".to_string(), link_flags)]),
		..Default::default()
	});
	state.build_lines.push(NinjaBuild {
		inputs: vec![out_name],
		output_targets: vec![NinjaPath::new(&lib.name)?],
		rule_name: "phony".to_owned(),
		..Default::default()
	});
	build_link_arg(output_targets, &compiled.module_scans, &lib.link_public, &lib.link_private, generator_opts, state)
}

fn add_object_lib_target(
	lib: &Arc<ObjectLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<LinkArg, String> {
	let GeneratorOpts { star_context, .. } = generator_opts;

	let generator_vars = if let Some(gen_func) = &lib.generator_vars {
		eval_vars(gen_func, star_context.clone(), "generator_vars")?
	} else {
		StarGeneratorVars::default()
	};
	let mut includes = lib.internal_includes();
	includes.extend(
		generator_vars
			.include_dirs
			.iter()
			.map(|x| join_parent(&lib.project().info.path, x).full),
	);
	let sources = lib
		.sources
		.extended_with(Sources::from_slice(&generator_vars.sources, &lib.project().info.path)?);
	let mut defines = lib.internal_defines();
	defines.extend_from_slice(&generator_vars.defines);

	let source_data = SourceData { includes, defines, ..Default::default() };
	let module_deps =
		collect_target_module_deps(lib.link_private.iter().chain(lib.link_public.iter()), generator_opts, state)?;

	let compiled = compile_target_sources(
		TargetType::Lib,
		&sources,
		generator_opts,
		lib.as_ref(),
		&source_data,
		&module_deps,
		&mut state.rules,
	)?;

	state.build_lines.extend(compiled.build_lines);
	build_link_arg(
		compiled.linker_inputs,
		&compiled.module_scans,
		&lib.link_public,
		&lib.link_private,
		generator_opts,
		state,
	)
	// Omit phony rules for object libraries
}

fn add_interface_lib_target(
	lib: &Arc<InterfaceLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<LinkArg, String> {
	build_link_arg(Vec::new(), &[], &lib.links, &[], generator_opts, state)
}

fn add_shared_lib_target(
	lib: &Arc<SharedLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<LinkArg, String> {
	let GeneratorOpts { toolchain, build_dir, target_platform, star_context, .. } = generator_opts;

	log::debug!("   shared lib target: {}", lib.name);

	let generator_vars = if let Some(gen_func) = &lib.generator_vars {
		eval_vars(gen_func, star_context.clone(), "generator_vars")?
	} else {
		StarGeneratorVars::default()
	};
	let mut includes = lib.internal_includes();
	includes.extend(
		generator_vars
			.include_dirs
			.iter()
			.map(|x| join_parent(&lib.project().info.path, x).full),
	);
	let sources = lib
		.sources
		.extended_with(Sources::from_slice(&generator_vars.sources, &lib.project().info.path)?);
	let mut defines = lib.internal_defines();
	defines.extend_from_slice(&generator_vars.defines);

	let source_data = SourceData { includes, defines, ..Default::default() };
	let module_deps =
		collect_target_module_deps(lib.link_private.iter().chain(lib.link_public.iter()), generator_opts, state)?;

	let compiled = compile_target_sources(
		TargetType::Lib,
		&sources,
		generator_opts,
		lib.as_ref(),
		&source_data,
		&module_deps,
		&mut state.rules,
	)?;

	let resolved_links = collect_link_inputs(compiled.linker_inputs, &lib.internal_links(), generator_opts, state)?;
	let rule_name = match &state.rules.link_shared {
		Some(x) => x.name.clone(),
		None => {
			let linker = match &toolchain.shared_linker {
				Some(x) => x,
				None => {
					return Err(format!(
						"No shared linker specified in toolchain. A shared linker is required to build \"{}\".",
						lib.name()
					));
				}
			};
			let link_rule = link_shared(linker.as_ref());
			let rule_name = link_rule.name.clone();
			state.rules.link_shared = Some(link_rule);
			rule_name
		}
	};
	let mut link_flags: Vec<String> = target_platform
		.runtime_search_path_flags(&resolved_links.rpaths)
		.iter()
		.map(|flag| quote_shell_arg(flag))
		.collect();
	link_flags.extend(lib.internal_link_flags());
	if let Some(soname_flag) = target_platform.shared_runtime_identity_flags(lib.output_name()) {
		link_flags.push(quote_shell_arg(&soname_flag));
	}
	let runtime_artifact_path =
		output_path(build_dir, &lib.project().info.name, lib.output_name(), &target_platform.shared_lib_ext)?; // foo.dll
	let link_artifact_path =
		output_path(build_dir, &lib.project().info.name, lib.output_name(), &target_platform.shared_link_ext)?; // foo.lib
	let implicit_outputs = if link_artifact_path != runtime_artifact_path {
		vec![link_artifact_path.clone()]
	} else {
		Vec::new()
	};
	state.build_lines.extend(compiled.build_lines);
	state.build_lines.push(NinjaBuild {
		inputs: resolved_links.linker_inputs,
		output_targets: vec![runtime_artifact_path.clone()],
		implicit_outputs,
		rule_name,
		keyval_set: HashMap::from([("LINK_FLAGS".to_string(), link_flags)]),
		..Default::default()
	});
	state.build_lines.push(NinjaBuild {
		inputs: vec![runtime_artifact_path],
		output_targets: vec![NinjaPath::new(&lib.name)?],
		rule_name: "phony".to_owned(),
		..Default::default()
	});
	build_link_arg(
		vec![link_artifact_path],
		&compiled.module_scans,
		&lib.link_public,
		&lib.link_private,
		generator_opts,
		state,
	)
}

fn add_executable_target(
	exe: &Arc<Executable>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<(), String> {
	let GeneratorOpts {
		toolchain,
		build_dir,
		global_opts,
		target_platform,
		star_context,
		..
	} = generator_opts;

	log::debug!("   exe target: {}", exe.name);

	let generator_vars = if let Some(gen_func) = &exe.generator_vars {
		eval_vars(gen_func, star_context.clone(), "generator_vars")?
	} else {
		StarGeneratorVars::default()
	};
	let mut includes = exe.internal_includes();
	includes.extend(
		generator_vars
			.include_dirs
			.iter()
			.map(|x| join_parent(&exe.project().info.path, x).full),
	);
	let sources = exe
		.sources
		.extended_with(Sources::from_slice(&generator_vars.sources, &exe.project().info.path)?);
	let mut defines = exe.internal_defines();
	defines.extend_from_slice(&generator_vars.defines);

	let source_data = SourceData { includes, defines, ..Default::default() };
	let module_deps = collect_target_module_deps(exe.links.iter(), generator_opts, state)?;

	let compiled = compile_target_sources(
		TargetType::Exe,
		&sources,
		generator_opts,
		exe.as_ref(),
		&source_data,
		&module_deps,
		&mut state.rules,
	)?;

	let resolved_links = collect_link_inputs(compiled.linker_inputs, &exe.internal_links(), generator_opts, state)?;
	let rule_name = match &state.rules.link_exe {
		Some(x) => x.name.clone(),
		None => {
			let exe_linker = match &toolchain.exe_linker {
				Some(x) => x,
				None => {
					return Err(format!(
						"No executable linker specified in toolchain. An executable linker is required to build \"{}\".",
						exe.name()
					));
				}
			};
			let exe_link_rule = link_exe(exe_linker.as_ref());
			let rule_name = exe_link_rule.name.clone();
			state.rules.link_exe = Some(exe_link_rule);
			rule_name
		}
	};
	let mut link_flags: Vec<String> = target_platform
		.runtime_search_path_flags(&resolved_links.rpaths)
		.iter()
		.map(|flag| quote_shell_arg(flag))
		.collect();
	if let Some(true) = global_opts.position_independent_code {
		if let Some(pie_flag) = toolchain
			.exe_linker
			.as_ref()
			.unwrap()
			.position_independent_executable_flag()
		{
			link_flags.push(pie_flag);
		}
	}
	link_flags.extend(exe.internal_link_flags());
	let out_name = output_path(build_dir, &exe.project().info.name, exe.output_name(), &target_platform.exe_ext)?;
	state.build_lines.extend(compiled.build_lines);
	state.build_lines.push(NinjaBuild {
		inputs: resolved_links.linker_inputs,
		output_targets: vec![out_name.clone()],
		rule_name,
		keyval_set: HashMap::from([("LINK_FLAGS".to_string(), link_flags)]),
		..Default::default()
	});
	state.build_lines.push(NinjaBuild {
		inputs: vec![out_name],
		output_targets: vec![NinjaPath::new(&exe.name)?],
		rule_name: "phony".to_owned(),
		..Default::default()
	});
	Ok(())
}

fn add_imported_lib_target(
	lib: &Arc<ImportedLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<LinkArg, String> {
	// TODO: Add a Common Package Specification (CPS) arm here to resolve per-configuration CPS targets.
	let config = match &lib.origin {
		ImportedOrigin::StdModule(std_mod) => {
			let std_units = if let Some(units) = &state.std_module_units {
				units
			} else {
				let cpp_compiler = get_cpp_compiler(&generator_opts.toolchain, &lib.name)?;
				let mut probe_opts = generator_opts.profile.cpp_compile_flags.clone();
				if let Some(cpp_std) = &generator_opts.global_opts.cpp_standard {
					probe_opts.push(cpp_compiler.cpp_std_flag(cpp_std)?);
				}
				if let Some(true) = generator_opts.global_opts.position_independent_code {
					if let Some(fpic_flag) = cpp_compiler.position_independent_code_flag() {
						probe_opts.push(fpic_flag);
					}
				}
				let units = cpp_compiler.std_module_sources(&probe_opts)?.ok_or_else(|| {
					format!("C++ standard library modules are not supported by the compiler: {}", cpp_compiler.id())
				})?;
				state.std_module_units.insert(units)
			};
			let unit = std_units
				.iter()
				.find(|unit| unit.logical_name == std_mod.logical_name())
				.cloned()
				.ok_or_else(|| format!("Standard library module not found in compiler manifest: {}", lib.name))?;
			ImportedConfig { requires: lib.public_links(), cpp_modules: vec![unit] }
		}
	};

	let module_deps = collect_target_module_deps(config.requires.iter(), generator_opts, state)?;
	let mut linker_inputs = Vec::new();
	let mut module_scans = Vec::new();
	// TODO: Append prebuilt CPS archive or shared library artifacts to linker_inputs here.
	if !config.cpp_modules.is_empty() {
		let mut cppm = Vec::with_capacity(config.cpp_modules.len());
		let mut system_includes = IndexSet::new();
		let mut cpp_compile_flags = Vec::new();
		for unit in config.cpp_modules {
			cppm.push(SourcePath { full: unit.source_path, name: unit.logical_name });
			system_includes.extend(unit.system_include_dirs);
			cpp_compile_flags.extend(unit.extra_compile_flags);
		}
		let sources = Sources { cppm, ..Default::default() };
		let source_data = SourceData {
			system_includes: system_includes.into_iter().collect(),
			cpp_compile_flags,
			..Default::default()
		};
		let compiled = compile_target_sources(
			TargetType::Lib,
			&sources,
			generator_opts,
			lib.as_ref(),
			&source_data,
			&module_deps,
			&mut state.rules,
		)?;
		state.build_lines.extend(compiled.build_lines);
		linker_inputs.extend(compiled.linker_inputs);
		module_scans = compiled.module_scans;
	}
	build_link_arg(linker_inputs, &module_scans, &config.requires, &[], generator_opts, state)
}

fn ensure_link_target<'a>(
	link: &LinkPtr,
	generator_opts: &GeneratorOpts,
	state: &'a mut NinjaGenerationState,
) -> Result<&'a LinkArg, String> {
	if !state.link_targets.contains_key(link) {
		let link_arg = match link {
			LinkPtr::Static(lib) => add_static_lib_target(lib, generator_opts, state)?,
			LinkPtr::Object(lib) => add_object_lib_target(lib, generator_opts, state)?,
			LinkPtr::Interface(lib) => add_interface_lib_target(lib, generator_opts, state)?,
			LinkPtr::Shared(lib) => add_shared_lib_target(lib, generator_opts, state)?,
			LinkPtr::Imported(lib) => add_imported_lib_target(lib, generator_opts, state)?,
		};
		state.link_targets.insert(link.clone(), link_arg);
	}
	Ok(&state.link_targets[link])
}

fn include_flags(source_data: &SourceData) -> Vec<String> {
	let mut flags: Vec<String> = source_data
		.includes
		.iter()
		.map(|x| quote_shell_arg(&("-I".to_owned() + x.to_string_lossy().trim_start_matches(r"\\?\"))))
		.collect();
	for dir in &source_data.system_includes {
		flags.push("-isystem".to_owned());
		flags.push(quote_shell_arg(dir.to_string_lossy().trim_start_matches(r"\\?\")));
	}
	flags
}

enum TargetType {
	Exe,
	Lib,
}

fn compile_target_sources(
	target_type: TargetType,
	sources: &Sources,
	generator_opts: &GeneratorOpts,
	target: &dyn Target,
	source_data: &SourceData,
	module_deps: &TargetModuleDeps,
	rules: &mut NinjaRules,
) -> Result<CompiledSources, String> {
	let GeneratorOpts {
		toolchain, build_dir, profile, global_opts, target_platform, ..
	} = generator_opts;
	let mut build_lines = Vec::<NinjaBuild>::new();
	let mut linker_inputs = Vec::<NinjaPath>::new();
	let mut module_scans = Vec::<NinjaPath>::new();

	if !sources.c.is_empty() {
		let c_compiler = get_c_compiler(toolchain, target.name())?;
		let rule_compile_c = if let Some(rule) = &rules.compile_c_object {
			rule
		} else {
			rules.compile_c_object = Some(compile_c_object(c_compiler));
			rules.compile_c_object.as_ref().unwrap()
		};
		let mut c_compile_opts = profile.c_compile_flags.clone();
		if let Some(c_std) = &global_opts.c_standard {
			c_compile_opts.push(c_compiler.c_std_flag(c_std)?);
		}
		if let Some(true) = global_opts.position_independent_code {
			if let Some(fpic_flag) = match target_type {
				TargetType::Exe => c_compiler.position_independent_executable_flag(),
				TargetType::Lib => c_compiler.position_independent_code_flag(),
			} {
				c_compile_opts.push(fpic_flag);
			}
		}
		for src in &sources.c {
			let input = input_path(&src.full, &target.project().info.path)?;
			let out_tgt = output_subfolder_path(
				build_dir,
				&target.project().info.name,
				target.name(),
				&src.name,
				&target_platform.obj_ext,
			)?;
			linker_inputs.push(out_tgt.clone());
			build_lines.push(compile_obj_source(
				input,
				source_data,
				out_tgt,
				rule_compile_c.name.clone(),
				c_compile_opts.clone(),
			));
		}
	}
	if !sources.cpp.is_empty() || !sources.cppm.is_empty() {
		let cpp_compiler = get_cpp_compiler(toolchain, target.name())?;
		if !sources.cpp.is_empty() && rules.compile_cpp_object.is_none() {
			rules.compile_cpp_object = Some(compile_cpp_object(cpp_compiler));
		}
		let mut cpp_compile_opts = profile.cpp_compile_flags.clone();
		if let Some(cpp_std) = &global_opts.cpp_standard {
			cpp_compile_opts.push(cpp_compiler.cpp_std_flag(cpp_std)?);
		}
		if let Some(true) = global_opts.position_independent_code {
			if let Some(fpic_flag) = match target_type {
				TargetType::Exe => cpp_compiler.position_independent_executable_flag(),
				TargetType::Lib => cpp_compiler.position_independent_code_flag(),
			} {
				cpp_compile_opts.push(fpic_flag);
			}
		}
		cpp_compile_opts.extend(source_data.cpp_compile_flags.iter().cloned());
		let uses_cpp_modules = !sources.cppm.is_empty() || !module_deps.direct_dep_scans.is_empty();
		if uses_cpp_modules {
			let cpp_modules_cap = cpp_compiler.cpp_modules().ok_or_else(|| {
				format!("C++ modules are present but not supported by the compiler: {}", cpp_compiler.id())
			})?;
			if rules.scan_cpp_deps.is_none() {
				rules.scan_cpp_deps = Some(scan_cpp_deps(cpp_compiler, &cpp_modules_cap, toolchain, target.name())?);
			}
			if rules.collate_cpp_modules.is_none() {
				rules.collate_cpp_modules = Some(collate_cpp_modules()?);
			}
			cpp_compile_opts.extend(cpp_modules_cap.modules_flags.iter().cloned());

			let dyndep_file =
				output_subfolder_path(build_dir, &target.project().info.name, target.name(), target.name(), ".dd")?;
			let mut cpp_scans = Vec::<NinjaPath>::new();
			let mut modmap_files = Vec::<NinjaPath>::new();
			// Compile steps depend on the collate step's output dyndep file. Emit compile steps
			// after the collate step to help keep build.ninja loosely in execution order.
			let mut compile_builds = Vec::<NinjaBuild>::new();
			let mut collate_keyvals = HashMap::<String, Vec<String>>::new();

			match &cpp_modules_cap.bmi_strategy {
				CppModuleBmiStrategy::Precompile {
					precompile_flag,
					interface_lang_flags,
					module_file_flag,
					bmi_extension,
					bmi_object_flags,
				} => {
					if !sources.cppm.is_empty() {
						if rules.precompile_cpp_mod.is_none() {
							rules.precompile_cpp_mod = Some(precompile_cpp_mod(
								cpp_compiler,
								precompile_flag.clone(),
								interface_lang_flags.clone(),
							));
						}
						if rules.compile_cpp_bmi_object.is_none() {
							rules.compile_cpp_bmi_object = Some(compile_cpp_bmi_object(cpp_compiler, bmi_object_flags));
						}
					}
					collate_keyvals.insert(
						"BMI_MODE".to_owned(),
						vec!["--module-file-flag".to_owned(), quote_shell_arg(module_file_flag)],
					);
					for src in &sources.cppm {
						let src_input = input_path(&src.full, &target.project().info.path)?;
						let output_base = output_subfolder_path(
							build_dir,
							&target.project().info.name,
							target.name(),
							&src.name,
							"",
						)?;
						let scan_out = output_base.with_suffix(".json")?;
						let bmi_path = output_base.with_suffix(bmi_extension)?;
						module_scans.push(scan_out.clone());
						build_lines.push(add_scan_deps_source(
							&cpp_modules_cap.scan_deps,
							src_input.clone(),
							scan_out,
							bmi_path.clone(),
							source_data,
							precompile_flag,
							interface_lang_flags,
							cpp_compile_opts.clone(),
						));
						let modmap_file = bmi_path.with_suffix(".modmap")?;
						modmap_files.push(modmap_file.clone());
						let modmap_arg = quote_shell_arg(&format!("@{}", modmap_file.as_str()));
						let precompile = NinjaBuild {
							inputs: vec![src_input],
							implicit_inputs: vec![modmap_file.clone()],
							order_only_inputs: vec![dyndep_file.clone()],
							output_targets: vec![bmi_path.clone()],
							dyndep: Some(dyndep_file.clone()),
							rule_name: PRECOMPILE_CPP_MOD_RULE_NAME.to_owned(),
							keyval_set: HashMap::from([
								("DEFINES".to_string(), transform_defines(&source_data.defines)),
								("FLAGS".to_string(), cpp_compile_opts.clone()),
								("INCLUDES".to_owned(), include_flags(source_data)),
								("MODULE_MAP".to_owned(), vec![modmap_arg.clone()]),
							]),
							..Default::default()
						};
						let obj_out = bmi_path.with_suffix(&target_platform.obj_ext)?;
						linker_inputs.push(obj_out.clone());
						let bmi_obj = NinjaBuild {
							inputs: vec![bmi_path],
							implicit_inputs: vec![modmap_file],
							output_targets: vec![obj_out],
							rule_name: COMPILE_CPP_BMI_OBJECT_RULE_NAME.to_owned(),
							keyval_set: HashMap::from([
								("FLAGS".to_string(), cpp_compile_opts.clone()),
								("MODULE_MAP".to_owned(), vec![modmap_arg]),
							]),
							..Default::default()
						};
						compile_builds.push(precompile);
						compile_builds.push(bmi_obj);
					}
					for src in &sources.cpp {
						let src_input = input_path(&src.full, &target.project().info.path)?;
						let output_base = output_subfolder_path(
							build_dir,
							&target.project().info.name,
							target.name(),
							&src.name,
							"",
						)?;
						let scan_out = output_base.with_suffix(".json")?;
						let obj_out = output_base.with_suffix(&target_platform.obj_ext)?;
						cpp_scans.push(scan_out.clone());
						build_lines.push(add_scan_deps_source(
							&cpp_modules_cap.scan_deps,
							src_input.clone(),
							scan_out,
							obj_out.clone(),
							source_data,
							"-c",
							&[],
							cpp_compile_opts.clone(),
						));
						let modmap_file = obj_out.with_suffix(".modmap")?;
						modmap_files.push(modmap_file.clone());
						linker_inputs.push(obj_out.clone());
						compile_builds.push(NinjaBuild {
							inputs: vec![src_input],
							implicit_inputs: vec![modmap_file.clone()],
							order_only_inputs: vec![dyndep_file.clone()],
							output_targets: vec![obj_out],
							dyndep: Some(dyndep_file.clone()),
							rule_name: COMPILE_CPP_OBJECT_RULE_NAME.to_owned(),
							keyval_set: HashMap::from([
								("DEFINES".to_string(), transform_defines(&source_data.defines)),
								("FLAGS".to_string(), cpp_compile_opts.clone()),
								("INCLUDES".to_owned(), include_flags(source_data)),
								("MODULE_MAP".to_owned(), vec![quote_shell_arg(&format!("@{}", modmap_file.as_str()))]),
							]),
							..Default::default()
						});
					}
				}
				CppModuleBmiStrategy::ModuleMapper { .. } | CppModuleBmiStrategy::CompilerCache { .. } => {
					let (compile_flags, mapper_flag) = match &cpp_modules_cap.bmi_strategy {
						CppModuleBmiStrategy::ModuleMapper { compile_flags, mapper_flag, bmi_extension } => {
							collate_keyvals.insert(
								"BMI_MODE".to_owned(),
								vec!["--module-mapper-ext".to_owned(), quote_shell_arg(bmi_extension)],
							);
							(compile_flags, Some(mapper_flag.as_str()))
						}
						CppModuleBmiStrategy::CompilerCache { compile_flags, cache_dir_name } => {
							let gcm_cache_dir = NinjaPath::from_path(&build_dir.join(cache_dir_name))?;
							collate_keyvals.insert(
								"BMI_MODE".to_owned(),
								vec!["--gcm-cache-dir".to_owned(), quote_shell_arg(gcm_cache_dir.as_str())],
							);
							(compile_flags, None)
						}
						CppModuleBmiStrategy::Precompile { .. } => unreachable!(),
					};
					if !sources.cppm.is_empty() && rules.compile_cpp_object.is_none() {
						rules.compile_cpp_object = Some(compile_cpp_object(cpp_compiler));
					}
					let mut cpp_module_compile_opts = cpp_compile_opts.clone();
					cpp_module_compile_opts.extend(compile_flags.iter().cloned());

					for (src, is_module) in sources
						.cppm
						.iter()
						.map(|src| (src, true))
						.chain(sources.cpp.iter().map(|src| (src, false)))
					{
						let src_input = input_path(&src.full, &target.project().info.path)?;
						let output_base = output_subfolder_path(
							build_dir,
							&target.project().info.name,
							target.name(),
							&src.name,
							"",
						)?;
						let scan_out = output_base.with_suffix(".json")?;
						let obj_out = output_base.with_suffix(&target_platform.obj_ext)?;
						if is_module {
							module_scans.push(scan_out.clone());
						} else {
							cpp_scans.push(scan_out.clone());
						}
						build_lines.push(add_scan_deps_source(
							&cpp_modules_cap.scan_deps,
							src_input.clone(),
							scan_out,
							obj_out.clone(),
							source_data,
							"-c",
							&[],
							cpp_compile_opts.clone(),
						));
						let mut implicit_inputs = Vec::new();
						let mut keyval_set = HashMap::from([
							("DEFINES".to_string(), transform_defines(&source_data.defines)),
							("FLAGS".to_string(), cpp_module_compile_opts.clone()),
							("INCLUDES".to_owned(), include_flags(source_data)),
						]);
						if let Some(mapper_flag) = mapper_flag {
							let modmap_file = obj_out.with_suffix(".modmap")?;
							modmap_files.push(modmap_file.clone());
							implicit_inputs.push(modmap_file.clone());
							keyval_set.insert(
								"MODULE_MAP".to_owned(),
								vec![quote_shell_arg(&format!("{}{}", mapper_flag, modmap_file.as_str()))],
							);
						}
						linker_inputs.push(obj_out.clone());
						compile_builds.push(NinjaBuild {
							inputs: vec![src_input],
							implicit_inputs,
							order_only_inputs: vec![dyndep_file.clone()],
							output_targets: vec![obj_out],
							dyndep: Some(dyndep_file.clone()),
							rule_name: COMPILE_CPP_OBJECT_RULE_NAME.to_owned(),
							keyval_set,
							..Default::default()
						});
					}
				}
			}

			let collate_inputs = module_scans.iter().chain(cpp_scans.iter()).cloned().collect();
			let collate_implicit_inputs = module_deps
				.direct_dep_scans
				.iter()
				.chain(module_deps.transitive_dep_scans.iter())
				.cloned()
				.collect();
			let deps = if module_deps.direct_dep_scans.is_empty() {
				Vec::new()
			} else {
				let mut args = vec!["--dep".to_owned()];
				args.extend(module_deps.direct_dep_scans.iter().map(|p| quote_shell_arg(p.as_str())));
				args
			};
			let transitive_deps = if module_deps.transitive_dep_scans.is_empty() {
				Vec::new()
			} else {
				let mut args = vec!["--transitive-dep".to_owned()];
				args.extend(
					module_deps
						.transitive_dep_scans
						.iter()
						.map(|p| quote_shell_arg(p.as_str())),
				);
				args
			};
			let module_in = if module_scans.is_empty() {
				Vec::new()
			} else {
				let mut args = vec!["--module-in".to_owned()];
				args.extend(module_scans.iter().map(|p| quote_shell_arg(p.as_str())));
				args
			};
			let cpp_in = if cpp_scans.is_empty() {
				Vec::new()
			} else {
				let mut args = vec!["--cpp-in".to_owned()];
				args.extend(cpp_scans.iter().map(|p| quote_shell_arg(p.as_str())));
				args
			};
			collate_keyvals.extend([
				("DEPS".to_owned(), deps),
				("TRANSITIVE_DEPS".to_owned(), transitive_deps),
				("MODULE_IN".to_owned(), module_in),
				("CPP_IN".to_owned(), cpp_in),
			]);
			build_lines.push(NinjaBuild {
				inputs: collate_inputs,
				implicit_inputs: collate_implicit_inputs,
				output_targets: vec![dyndep_file],
				implicit_outputs: modmap_files,
				rule_name: COLLATE_RULE_NAME.to_owned(),
				keyval_set: collate_keyvals,
				..Default::default()
			});
			build_lines.extend(compile_builds);
		} else {
			for src in &sources.cpp {
				let input = input_path(&src.full, &target.project().info.path)?;
				let out_tgt = output_subfolder_path(
					build_dir,
					&target.project().info.name,
					target.name(),
					&src.name,
					&target_platform.obj_ext,
				)?;
				linker_inputs.push(out_tgt.clone());
				build_lines.push(compile_obj_source(
					input,
					source_data,
					out_tgt,
					COMPILE_CPP_OBJECT_RULE_NAME.to_owned(),
					cpp_compile_opts.clone(),
				));
			}
		}
	}
	if !sources.nasm.is_empty() {
		let nasm_assembler = get_nasm_assembler(toolchain, target.name())?;
		let rule = if let Some(rule) = &rules.assemble_nasm_object {
			rule
		} else {
			rules.assemble_nasm_object = Some(assemble_nasm_object(nasm_assembler));
			rules.assemble_nasm_object.as_ref().unwrap()
		};
		let nasm_assemble_opts = &profile.nasm_assemble_flags;
		for src in &sources.nasm {
			let input = input_path(&src.full, &target.project().info.path)?;
			let out_tgt = output_subfolder_path(
				build_dir,
				&target.project().info.name,
				target.name(),
				&src.name,
				&target_platform.obj_ext,
			)?;
			linker_inputs.push(out_tgt.clone());
			build_lines.push(compile_obj_source(
				input,
				source_data,
				out_tgt,
				rule.name.clone(),
				nasm_assemble_opts.clone(),
			));
		}
	}
	Ok(CompiledSources { build_lines, linker_inputs, module_scans })
}

fn add_scan_deps_source(
	scan_deps: &ScanDeps,
	input: NinjaPath,
	output_target: NinjaPath,
	obj_out: NinjaPath,
	source_data: &SourceData,
	compile_flag: &str,
	lang_flags: &[String],
	compile_options: Vec<String>,
) -> NinjaBuild {
	log::debug!("Ninja::add_scan_deps_source() {}", input.as_str());
	let mut keyval_set = HashMap::from([
		("DEFINES".to_string(), transform_defines(&source_data.defines)),
		("FLAGS".to_string(), compile_options),
		("INCLUDES".to_owned(), include_flags(source_data)),
		("OBJ_OUT".to_owned(), vec![quote_shell_arg(obj_out.as_str())]),
	]);
	if matches!(scan_deps, ScanDeps::External { .. }) {
		keyval_set.insert("LANG_FLAG".to_owned(), lang_flags.to_vec());
		keyval_set.insert("COMPILE_FLAG".to_owned(), vec![compile_flag.to_owned()]);
	}
	NinjaBuild {
		inputs: vec![input],
		output_targets: vec![output_target],
		rule_name: SCAN_DEPS_RULE_NAME.to_owned(),
		keyval_set,
		..Default::default()
	}
}

fn compile_obj_source(
	input: NinjaPath,
	source_data: &SourceData,
	out_tgt: NinjaPath,
	rule_name: String,
	compile_options: Vec<String>,
) -> NinjaBuild {
	log::debug!("compile_obj_source() {}", out_tgt.as_str());
	NinjaBuild {
		inputs: vec![input],
		output_targets: vec![out_tgt],
		rule_name,
		keyval_set: HashMap::from([
			("DEFINES".to_string(), transform_defines(&source_data.defines)),
			("FLAGS".to_string(), compile_options),
			("INCLUDES".to_owned(), include_flags(source_data)),
		]),
		..Default::default()
	}
}

fn get_c_compiler<'a>(toolchain: &'a Toolchain, name: &str) -> Result<&'a dyn Compiler, String> {
	match toolchain.c_compiler {
		Some(ref x) => Ok(x.as_ref()),
		None => Err(format!(
			"No C compiler specified in toolchain. A C compiler is required to build C sources in \"{}\".",
			name
		)),
	}
}

fn get_cpp_compiler<'a>(toolchain: &'a Toolchain, name: &str) -> Result<&'a dyn Compiler, String> {
	match toolchain.cpp_compiler {
		Some(ref x) => Ok(x.as_ref()),
		None => Err(format!(
			"No C++ compiler specified in toolchain. A C++ compiler is required to build C++ sources in \"{}\".",
			name
		)),
	}
}

fn get_nasm_assembler<'a>(toolchain: &'a Toolchain, name: &str) -> Result<&'a dyn Assembler, String> {
	match toolchain.nasm_assembler {
		Some(ref x) => Ok(x.as_ref()),
		None => Err(format!(
			"No NASM assembler specified in toolchain. A NASM assembler is required to build NASM sources in \"{}\".",
			name
		)),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		misc::{SourcePath, Sources},
		toolchain::compiler::{test_clang, test_emscripten, test_gcc},
	};
	use std::sync::Weak;

	const LINUX_TARGET: &str = "x86_64-unknown-linux-gnu";

	fn src_path(name: &str) -> SourcePath {
		SourcePath { full: PathBuf::from(name), name: name.to_owned() }
	}

	fn static_lib(
		parent: &Weak<Project>,
		name: &str,
		sources: Sources,
		link_private: Vec<LinkPtr>,
	) -> Arc<StaticLibrary> {
		Arc::new(StaticLibrary {
			parent_project: parent.clone(),
			name: name.to_owned(),
			sources,
			link_private,
			..Default::default()
		})
	}

	fn shared_lib(
		parent: &Weak<Project>,
		name: &str,
		sources: Sources,
		link_private: Vec<LinkPtr>,
	) -> Arc<SharedLibrary> {
		Arc::new(SharedLibrary {
			parent_project: parent.clone(),
			name: name.to_owned(),
			sources,
			link_private,
			..Default::default()
		})
	}

	fn executable(parent: &Weak<Project>, name: &str, sources: Sources, links: Vec<LinkPtr>) -> Arc<Executable> {
		Arc::new(Executable {
			parent_project: parent.clone(),
			name: name.to_owned(),
			sources,
			links,
			..Default::default()
		})
	}

	#[test]
	fn test_position_independent_code() {
		struct TestAssembler {}
		impl Assembler for TestAssembler {
			fn id(&self) -> String {
				"nasm".to_owned()
			}
			fn version(&self) -> String {
				"2.16.0".to_owned()
			}
			fn cmd(&self) -> Vec<String> {
				vec!["nasm".to_owned()]
			}
			fn out_flag(&self) -> String {
				"-o".to_owned()
			}
			fn depfile_flags(&self, dep_file: &str) -> Vec<String> {
				vec!["-MD".to_owned(), dep_file.to_owned()]
			}
		}

		let project = Arc::new_cyclic(|weak_parent| {
			let add_lib = static_lib(
				weak_parent,
				"add",
				Sources { cpp: vec![src_path("add.cpp")], ..Default::default() },
				Vec::new(),
			);
			let shared = shared_lib(
				weak_parent,
				"dynlib",
				Sources { cpp: vec![src_path("dyn.cpp")], ..Default::default() },
				vec![LinkPtr::Static(add_lib.clone())],
			);
			Project {
				info: Arc::new(crate::project::ProjectInfo {
					name: "test_project".to_owned(),
					path: PathBuf::from("."),
				}),
				executables: vec![executable(
					weak_parent,
					"main",
					Sources { cpp: vec![src_path("main.cpp")], ..Default::default() },
					vec![LinkPtr::Static(add_lib.clone()), LinkPtr::Shared(shared.clone())],
				)],
				// List shared before add_lib to verify on-demand link resolution without duplication.
				link_targets: vec![LinkPtr::Shared(shared), LinkPtr::Static(add_lib)],
				..Default::default()
			}
		});
		let toolchain = Toolchain {
			msvc_platforms: vec!["x64".to_owned(), "Win32".to_owned(), "ARM64".to_owned()],
			c_compiler: Some(test_clang(LINUX_TARGET)),
			cpp_compiler: Some(test_clang(LINUX_TARGET)),
			nasm_assembler: Some(Box::new(TestAssembler {})),
			static_linker: Some(vec!["llvm-ar".to_owned()]),
			shared_linker: Some(vec!["clang".to_owned(), "-shared".to_owned()]),
			exe_linker: Some(test_clang(LINUX_TARGET)),
			..Default::default()
		};
		let generator_opts = GeneratorOpts {
			build_dir: PathBuf::from("build"),
			profile: Profile::default(),
			global_opts: GlobalOptions {
				c_standard: Some("17".to_owned()),
				cpp_standard: Some("17".to_owned()),
				position_independent_code: Some(true),
			},
			target_platform: TargetPlatform::from_target_triple("x86_64-unknown-linux-gnu"),
			toolchain,
			star_context: StarContext::default(),
		};
		let mut state = NinjaGenerationState::default();
		let result = Ninja::generate_inner(&project, &generator_opts, &mut state);

		assert!(result.is_ok(), "{}", result.unwrap_err());
		assert_eq!(state.build_lines.len(), 9);

		let add_cpp_path = PathBuf::from(".").join("add.cpp").to_string_lossy().to_string();
		let add_cpp_rules = state
			.build_lines
			.iter()
			.filter(|x| x.inputs.first().unwrap().as_str() == add_cpp_path)
			.collect::<Vec<_>>();
		assert_eq!(add_cpp_rules.len(), 1);
		assert_eq!(
			add_cpp_rules[0]
				.keyval_set
				.get("FLAGS")
				.unwrap()
				.iter()
				.filter(|x| *x == "-fPIC")
				.count(),
			1
		);

		let dyn_cpp_path = PathBuf::from(".").join("dyn.cpp").to_string_lossy().to_string();
		let dyn_cpp_rules = state
			.build_lines
			.iter()
			.filter(|x| x.inputs.first().unwrap().as_str() == dyn_cpp_path)
			.collect::<Vec<_>>();
		assert_eq!(dyn_cpp_rules.len(), 1);
		assert_eq!(
			dyn_cpp_rules[0]
				.keyval_set
				.get("FLAGS")
				.unwrap()
				.iter()
				.filter(|x| *x == "-fPIC")
				.count(),
			1
		);

		let main_cpp_path = PathBuf::from(".").join("main.cpp").to_string_lossy().to_string();
		let main_cpp_rules = state
			.build_lines
			.iter()
			.filter(|x| x.inputs.first().unwrap().as_str() == main_cpp_path)
			.collect::<Vec<_>>();
		assert_eq!(main_cpp_rules.len(), 1);
		assert_eq!(
			main_cpp_rules[0]
				.keyval_set
				.get("FLAGS")
				.unwrap()
				.iter()
				.filter(|x| *x == "-fPIE")
				.count(),
			1
		);

		let main_out_path = PathBuf::from("build")
			.join("test_project")
			.join("main")
			.to_string_lossy()
			.to_string();
		let main_exe_rules = state
			.build_lines
			.iter()
			.filter(|x| x.output_targets.first().unwrap().as_str() == main_out_path)
			.collect::<Vec<_>>();
		assert_eq!(main_exe_rules.len(), 1);
		assert_eq!(
			main_exe_rules[0]
				.keyval_set
				.get("LINK_FLAGS")
				.unwrap()
				.iter()
				.filter(|x| *x == "-pie")
				.count(),
			1
		);
	}

	#[test]
	fn test_ninja_path_escaping() {
		assert_eq!(NinjaPath::new(r"C:\build dir\a$b.pcm").unwrap().escape(), r"C$:\build$ dir\a$$b.pcm");
		assert!(NinjaPath::new("bad\npath").is_err());
		assert!(NinjaPath::new("bad\rpath").is_err());
		assert!(NinjaPath::new("bad|path").is_err());
	}

	#[test]
	fn test_ninja_build_formatting() {
		let build = NinjaBuild {
			inputs: vec![NinjaPath::new("in.cpp").unwrap()],
			implicit_inputs: vec![NinjaPath::new("in.modmap").unwrap()],
			order_only_inputs: vec![NinjaPath::new("target.dd").unwrap()],
			output_targets: vec![NinjaPath::new("out.o").unwrap()],
			implicit_outputs: vec![NinjaPath::new("out.gcm").unwrap()],
			rule_name: "compile_cpp_object".to_owned(),
			dyndep: Some(NinjaPath::new("target.dd").unwrap()),
			..Default::default()
		};
		assert_eq!(
			build.as_string(),
			"build out.o | out.gcm: compile_cpp_object in.cpp | in.modmap || target.dd\n  dyndep = target.dd\n\n"
		);

		let empty_inputs_build = NinjaBuild {
			order_only_inputs: vec![NinjaPath::new("target.dd").unwrap()],
			output_targets: vec![NinjaPath::new("out.o").unwrap()],
			rule_name: "compile_cpp_object".to_owned(),
			..Default::default()
		};
		assert_eq!(empty_inputs_build.as_string(), "build out.o: compile_cpp_object || target.dd\n\n");

		let obj_build = compile_obj_source(
			NinjaPath::new(r"C:\src\a$b.cpp").unwrap(),
			&SourceData {
				includes: vec![PathBuf::from("my include dir")],
				..Default::default()
			},
			NinjaPath::new(r"C:\build\a$b.o").unwrap(),
			"compile_cpp_object".to_owned(),
			vec!["-DFOO=a$b".to_owned()],
		);
		let obj_build_str = obj_build.as_string();
		assert!(obj_build_str.contains("  FLAGS = -DFOO=a$$b\n"));
		assert!(obj_build_str.contains(&format!("  INCLUDES = {}\n", quote_shell_arg("-Imy include dir"))));

		let cpp_rule_str = compile_cpp_object(test_clang(LINUX_TARGET).as_ref()).as_string();
		assert!(cpp_rule_str.contains("  depfile = $out.d\n"));
	}

	#[test]
	fn test_windows_shared_lib_implicit_import_lib() {
		let project = Arc::new_cyclic(|weak_parent| Project {
			info: Arc::new(crate::project::ProjectInfo { name: "win_proj".to_owned(), path: PathBuf::from(".") }),
			link_targets: vec![LinkPtr::Shared(shared_lib(
				weak_parent,
				"mylib",
				Sources { cpp: vec![src_path("mylib.cpp")], ..Default::default() },
				Vec::new(),
			))],
			..Default::default()
		});

		let generator_opts = GeneratorOpts {
			build_dir: PathBuf::from("build"),
			profile: Profile::default(),
			global_opts: GlobalOptions { cpp_standard: Some("23".to_owned()), ..Default::default() },
			target_platform: TargetPlatform::from_target_triple("x86_64-pc-windows-msvc"),
			toolchain: Toolchain {
				cpp_compiler: Some(test_clang("x86_64-pc-windows-msvc")),
				shared_linker: Some(vec!["clang++".to_owned(), "-shared".to_owned()]),
				..Default::default()
			},
			star_context: StarContext::default(),
		};

		let mut state = NinjaGenerationState::default();
		Ninja::generate_inner(&project, &generator_opts, &mut state).unwrap();

		// Non-module targets must not require scan_deps or emit module rules.
		assert!(state.rules.scan_cpp_deps.is_none());
		assert!(state.rules.collate_cpp_modules.is_none());

		let shared_rule_str = state.rules.link_shared.as_ref().unwrap().as_string();
		assert!(shared_rule_str.contains("-o $out"));

		let link_build = state
			.build_lines
			.iter()
			.find(|b| b.rule_name == "link_shared")
			.expect("expected link_shared build line");
		let dll_path = PathBuf::from("build").join("win_proj").join("mylib.dll");
		let lib_path = PathBuf::from("build").join("win_proj").join("mylib.lib");
		let link_build_str = link_build.as_string();
		assert!(link_build_str.starts_with(&format!(
			"build {} | {}: link_shared ",
			dll_path.display(),
			lib_path.display()
		)));
	}

	#[test]
	fn test_quote_shell_and_rule_args() {
		#[cfg(windows)]
		{
			assert_eq!(quote_shell_arg(r"C:\plain\path.json"), r"C:\plain\path.json");
			assert_eq!(quote_shell_arg(r"C:\my dir\file.json"), r#""C:\my dir\file.json""#);
			assert_eq!(quote_shell_arg(r"C:\my dir\"), r#""C:\my dir\\""#);
			assert_eq!(quote_shell_arg(r#"a "b" c"#), r#""a \"b\" c""#);
			assert_eq!(quote_rule_arg(r"C:\my $dir\tool.exe"), r#""C:\my $$dir\tool.exe""#);
		}
		#[cfg(not(windows))]
		{
			assert_eq!(quote_shell_arg("/tmp/my $dir/o'brien"), "'/tmp/my $dir/o'\\''brien'");
			assert_eq!(quote_shell_arg("/tmp/plain/path.json"), "/tmp/plain/path.json");
			assert_eq!(quote_rule_arg("/tmp/my $dir/tool"), "'/tmp/my $$dir/tool'");
		}
		assert!(
			link_static_lib(&["/my dir/$ar".to_owned(), "qc".to_owned()])
				.as_string()
				.contains(&format!("  command = {} qc ", quote_rule_arg("/my dir/$ar")))
		);
	}

	#[test]
	fn test_link_inputs_and_rpaths_propagation() {
		let subproj = Arc::new_cyclic(|weak_sub| Project {
			info: Arc::new(crate::project::ProjectInfo { name: "sub_proj".to_owned(), path: PathBuf::from("sub") }),
			link_targets: vec![LinkPtr::Shared(shared_lib(
				weak_sub,
				"sub_dyn",
				Sources::default(),
				Vec::new(),
			))],
			..Default::default()
		});
		let sub_dyn = subproj.link_targets[0].clone();

		let project = Arc::new_cyclic(|weak_parent| {
			let obj_priv = static_lib(weak_parent, "obj_priv", Sources::default(), Vec::new());
			let iface_dep = static_lib(weak_parent, "iface_dep", Sources::default(), Vec::new());
			let iface = Arc::new(InterfaceLibrary {
				parent_project: weak_parent.clone(),
				name: "iface".to_owned(),
				links: vec![sub_dyn.clone(), LinkPtr::Static(iface_dep.clone())],
				..Default::default()
			});
			let obj = Arc::new(ObjectLibrary {
				parent_project: weak_parent.clone(),
				name: "obj".to_owned(),
				sources: Sources { cpp: vec![src_path("obj.cpp")], ..Default::default() },
				link_private: vec![LinkPtr::Static(obj_priv.clone())],
				link_public: vec![LinkPtr::Interface(iface.clone())],
				..Default::default()
			});
			let shared_priv = static_lib(weak_parent, "shared_priv", Sources::default(), Vec::new());
			let direct_dyn = shared_lib(
				weak_parent,
				"direct_dyn",
				Sources::default(),
				vec![LinkPtr::Static(shared_priv.clone()), sub_dyn.clone()],
			);
			let exe = executable(
				weak_parent,
				"app",
				Sources::default(),
				vec![LinkPtr::Object(obj.clone()), LinkPtr::Shared(direct_dyn.clone())],
			);
			Project {
				info: Arc::new(crate::project::ProjectInfo { name: "main_proj".to_owned(), path: PathBuf::from(".") }),
				dependencies: vec![subproj.clone()],
				executables: vec![exe],
				// Place iface and obj before their local dependencies to exercise on-demand resolution.
				link_targets: vec![
					LinkPtr::Interface(iface),
					LinkPtr::Object(obj),
					LinkPtr::Shared(direct_dyn),
					LinkPtr::Static(iface_dep),
					LinkPtr::Static(obj_priv),
					LinkPtr::Static(shared_priv),
				],
			}
		});

		let opts = GeneratorOpts {
			build_dir: PathBuf::from("build dir"),
			profile: Profile::default(),
			global_opts: GlobalOptions { cpp_standard: Some("17".to_owned()), ..Default::default() },
			target_platform: TargetPlatform::from_target_triple("x86_64-unknown-linux-gnu"),
			toolchain: Toolchain {
				cpp_compiler: Some(test_clang(LINUX_TARGET)),
				static_linker: Some(vec!["llvm-ar".to_owned(), "qc".to_owned()]),
				shared_linker: Some(vec!["clang++".to_owned(), "-shared".to_owned()]),
				exe_linker: Some(test_clang(LINUX_TARGET)),
				..Default::default()
			},
			star_context: StarContext::default(),
		};

		let mut state = NinjaGenerationState::default();
		Ninja::generate_inner(&project, &opts, &mut state).unwrap();

		fn file_names(build: &NinjaBuild) -> Vec<&str> {
			build
				.inputs
				.iter()
				.map(|p| Path::new(p.as_str()).file_name().unwrap().to_str().unwrap())
				.collect()
		}
		let main_rpath =
			quote_shell_arg(&format!("-Wl,-rpath,{}", PathBuf::from("build dir").join("main_proj").display()));
		let sub_rpath =
			quote_shell_arg(&format!("-Wl,-rpath,{}", PathBuf::from("build dir").join("sub_proj").display()));

		let exe_build = state.build_lines.iter().find(|b| b.rule_name == "link_exe").unwrap();
		assert_eq!(file_names(exe_build), ["obj.cpp.o", "sub_dyn.so", "iface_dep.a", "obj_priv.a", "direct_dyn.so"]);
		let exe_flags = exe_build.keyval_set["LINK_FLAGS"].clone();
		assert_eq!(exe_flags, [sub_rpath.clone(), main_rpath]);

		let shared_build = state
			.build_lines
			.iter()
			.find(|b| b.rule_name == "link_shared" && b.output_targets[0].as_str().ends_with("direct_dyn.so"))
			.unwrap();
		assert_eq!(file_names(shared_build), ["shared_priv.a", "sub_dyn.so"]);
		assert!(shared_build.keyval_set["LINK_FLAGS"].contains(&sub_rpath));
	}

	mod cpp_modules {
		use super::*;

		fn generate_module_chain(
			cpp_compiler: Box<dyn Compiler>,
			scan_deps: Option<Vec<String>>,
		) -> Result<NinjaGenerationState, String> {
			let project = Arc::new_cyclic(|weak_parent| {
				let lib_a = static_lib(
					weak_parent,
					"lib_a",
					Sources { cppm: vec![src_path("a.cppm")], ..Default::default() },
					Vec::new(),
				);
				let lib_b = static_lib(
					weak_parent,
					"lib_b",
					Sources { cppm: vec![src_path("b.cppm")], ..Default::default() },
					vec![LinkPtr::Static(lib_a.clone())],
				);
				let exe = executable(
					weak_parent,
					"app",
					Sources { cpp: vec![src_path("main.cpp")], ..Default::default() },
					vec![LinkPtr::Static(lib_b.clone())],
				);
				Project {
					info: Arc::new(crate::project::ProjectInfo {
						name: "mod_proj".to_owned(),
						path: PathBuf::from("."),
					}),
					executables: vec![exe],
					link_targets: vec![LinkPtr::Static(lib_a), LinkPtr::Static(lib_b)],
					..Default::default()
				}
			});
			let target_platform = TargetPlatform::from_target_triple(&cpp_compiler.target());
			let opts = GeneratorOpts {
				build_dir: PathBuf::from("build"),
				profile: Profile::default(),
				global_opts: GlobalOptions {
					cpp_standard: Some("23".to_owned()),
					position_independent_code: Some(true),
					..Default::default()
				},
				target_platform,
				toolchain: Toolchain {
					exe_linker: Some(if cpp_compiler.id() == "emscripten" {
						test_emscripten()
					} else {
						test_clang(LINUX_TARGET)
					}),
					cpp_compiler: Some(cpp_compiler),
					static_linker: Some(vec!["llvm-ar".to_owned(), "qc".to_owned()]),
					scan_deps,
					..Default::default()
				},
				star_context: StarContext::default(),
			};
			let mut state = NinjaGenerationState::default();
			Ninja::generate_inner(&project, &opts, &mut state)?;
			Ok(state)
		}

		#[test]
		fn requires_scan_deps_in_toolchain() {
			assert!(generate_module_chain(test_clang(LINUX_TARGET), None).is_err());
			assert!(generate_module_chain(test_emscripten(), None).is_err());
		}

		#[test]
		fn emits_module_rules_and_bmi_compile_chain() {
			let state =
				generate_module_chain(test_clang(LINUX_TARGET), Some(vec!["clang-scan-deps".to_owned()])).unwrap();

			let scan_rule = state.rules.scan_cpp_deps.as_ref().unwrap();
			assert_eq!(scan_rule.depfile.as_deref(), Some("$out.d"));
			assert!(!scan_rule.command.iter().any(|arg| arg == ">"));

			let collate_rule = state.rules.collate_cpp_modules.as_ref().unwrap();
			assert_eq!(collate_rule.restat.as_deref(), Some("1"));

			let bmi_obj_rule = state.rules.compile_cpp_bmi_object.as_ref().unwrap();
			assert!(bmi_obj_rule.depfile.is_none());

			// Verify relative build_dir .pcm -> .o connects directly to the .pcm output without preprocessor/depfile flags.
			let pcm_build = state
				.build_lines
				.iter()
				.find(|b| {
					b.rule_name == PRECOMPILE_CPP_MOD_RULE_NAME && b.output_targets[0].as_str().ends_with("a.cppm.pcm")
				})
				.expect("expected a.cppm.pcm build line");
			let bmi_obj_build = state
				.build_lines
				.iter()
				.find(|b| {
					b.rule_name == COMPILE_CPP_BMI_OBJECT_RULE_NAME
						&& b.output_targets[0].as_str().ends_with("a.cppm.pcm.o")
				})
				.expect("expected a.cppm.pcm.o BMI object build line");
			assert_eq!(bmi_obj_build.inputs, pcm_build.output_targets);
			assert!(!bmi_obj_build.keyval_set.contains_key("DEFINES"));
			assert!(!bmi_obj_build.keyval_set.contains_key("INCLUDES"));

			// Emscripten uses the same Precompile BMI pipeline, redirects `emscan-deps` stdout to `$out`,
			// and passes `-fPIC` to both libraries and executables (without `-pie` on the linker).
			let em_state = generate_module_chain(test_emscripten(), Some(vec!["emscan-deps".to_owned()])).unwrap();
			let em_scan_rule = em_state.rules.scan_cpp_deps.as_ref().unwrap();
			#[cfg(windows)]
			{
				assert_eq!(em_scan_rule.command[..3], ["cmd", "/s", "/c"]);
				let inner = &em_scan_rule.command[3];
				assert!(inner.starts_with("\"emscan-deps --format=p1689 -- "));
				assert!(inner.ends_with(" > $out\""));
			}
			#[cfg(not(windows))]
			{
				let sep_idx = em_scan_rule.command.iter().position(|arg| arg == "--").unwrap();
				assert_eq!(em_scan_rule.command.first().map(String::as_str), Some("emscan-deps"));
				assert!(!em_scan_rule.command[..sep_idx].iter().any(|arg| arg == "-o"));
				assert_eq!(em_scan_rule.command[em_scan_rule.command.len() - 2..], [">", "$out"]);
			}
			assert!(em_state.rules.precompile_cpp_mod.is_some());
			assert!(
				em_state
					.rules
					.compile_cpp_bmi_object
					.as_ref()
					.unwrap()
					.command
					.iter()
					.any(|arg| arg == "-Wno-unused-command-line-argument")
			);
			let em_lib_pcm = em_state
				.build_lines
				.iter()
				.find(|b| {
					b.rule_name == PRECOMPILE_CPP_MOD_RULE_NAME && b.output_targets[0].as_str().ends_with("a.cppm.pcm")
				})
				.unwrap();
			let em_exe_obj = em_state
				.build_lines
				.iter()
				.find(|b| {
					b.rule_name == COMPILE_CPP_OBJECT_RULE_NAME && b.output_targets[0].as_str().ends_with("main.cpp.o")
				})
				.unwrap();
			let em_exe_link = em_state.build_lines.iter().find(|b| b.rule_name == "link_exe").unwrap();
			assert!(em_lib_pcm.keyval_set["FLAGS"].iter().any(|f| f == "-fPIC"));
			assert!(em_exe_obj.keyval_set["FLAGS"].iter().any(|f| f == "-fPIC"));
			assert!(!em_exe_link.keyval_set["LINK_FLAGS"].iter().any(|f| f == "-pie"));
		}

		#[test]
		fn wires_collate_inputs_and_transitive_deps() {
			let state =
				generate_module_chain(test_clang(LINUX_TARGET), Some(vec!["clang-scan-deps".to_owned()])).unwrap();

			let expected_app_dd = PathBuf::from("build")
				.join("mod_proj")
				.join("app.dir")
				.join("app.dd")
				.to_string_lossy()
				.into_owned();
			let app_collate = state
				.build_lines
				.iter()
				.find(|b| b.rule_name == COLLATE_RULE_NAME && b.output_targets[0].as_str() == expected_app_dd)
				.expect("expected app.dir/app.dd collate rule");
			let module_in = app_collate.keyval_set.get("MODULE_IN").unwrap();
			let cpp_in = app_collate.keyval_set.get("CPP_IN").unwrap();
			assert!(module_in.is_empty(), "MODULE_IN={:?}", module_in);
			assert!(cpp_in.iter().any(|s| s.ends_with("main.cpp.json")), "CPP_IN={:?}", cpp_in);

			let lib_a_collate = state
				.build_lines
				.iter()
				.find(|b| b.rule_name == COLLATE_RULE_NAME && b.output_targets[0].as_str().ends_with("lib_a.dd"))
				.expect("expected lib_a.dd collate rule");
			assert!(
				lib_a_collate
					.keyval_set
					.get("MODULE_IN")
					.unwrap()
					.iter()
					.any(|s| s.ends_with("a.cppm.json"))
			);
			assert!(lib_a_collate.keyval_set.get("CPP_IN").unwrap().is_empty());

			let deps = app_collate.keyval_set.get("DEPS").unwrap();
			let trans_deps = app_collate.keyval_set.get("TRANSITIVE_DEPS").unwrap();
			assert!(deps.iter().any(|s| s.ends_with("b.cppm.json")), "DEPS={:?}", deps);
			assert!(!deps.iter().any(|s| s.ends_with("a.cppm.json")), "DEPS={:?}", deps);
			assert!(trans_deps.iter().any(|s| s.ends_with("a.cppm.json")), "TRANSITIVE_DEPS={:?}", trans_deps);
		}

		#[test]
		fn emits_module_mapper_rules_for_gcc_without_scan_deps() {
			assert!(generate_module_chain(test_gcc("13.3.0", LINUX_TARGET), None).is_err());

			let gcc14_state = generate_module_chain(test_gcc("14.2.0", LINUX_TARGET), None).unwrap();
			let gcc14_scan = gcc14_state
				.build_lines
				.iter()
				.find(|b| b.rule_name == SCAN_DEPS_RULE_NAME && b.output_targets[0].as_str().ends_with("a.cppm.json"))
				.expect("expected a.cppm.json scan build line");
			assert!(gcc14_scan.keyval_set["FLAGS"].iter().any(|f| f == "-fmodules-ts"));

			let state = generate_module_chain(test_gcc("15.1.0", LINUX_TARGET), None).unwrap();

			let scan_rule = state.rules.scan_cpp_deps.as_ref().unwrap();
			assert_eq!(scan_rule.command.first().map(String::as_str), Some("g++"));
			assert!(scan_rule.command.iter().any(|arg| arg == "-fdeps-file=$out"));
			assert!(scan_rule.command.iter().any(|arg| arg == "-fdeps-target=$OBJ_OUT"));
			assert!(state.rules.precompile_cpp_mod.is_none());
			assert!(state.rules.compile_cpp_bmi_object.is_none());
			assert!(state.rules.compile_cpp_object.is_some());

			let a_scan = state
				.build_lines
				.iter()
				.find(|b| b.rule_name == SCAN_DEPS_RULE_NAME && b.output_targets[0].as_str().ends_with("a.cppm.json"))
				.expect("expected a.cppm.json scan build line");
			assert!(a_scan.keyval_set["FLAGS"].iter().any(|f| f == "-fmodules"));
			assert!(!a_scan.keyval_set["FLAGS"].iter().any(|f| f == "-Mno-modules"));

			let a_obj = state
				.build_lines
				.iter()
				.find(|b| {
					b.rule_name == COMPILE_CPP_OBJECT_RULE_NAME && b.output_targets[0].as_str().ends_with("a.cppm.o")
				})
				.expect("expected a.cppm.o compile build line");
			assert!(a_obj.dyndep.is_some());
			assert_eq!(a_obj.implicit_inputs.len(), 1);
			assert!(a_obj.implicit_inputs[0].as_str().ends_with("a.cppm.o.modmap"));
			assert_eq!(
				a_obj.keyval_set.get("MODULE_MAP"),
				Some(&vec![format!("-fmodule-mapper={}", a_obj.implicit_inputs[0].as_str())])
			);
			assert!(a_obj.keyval_set["FLAGS"].iter().any(|f| f == "-fmodules"));
			assert!(a_obj.keyval_set["FLAGS"].iter().any(|f| f == "-Mno-modules"));

			let app_collate = state
				.build_lines
				.iter()
				.find(|b| b.rule_name == COLLATE_RULE_NAME && b.output_targets[0].as_str().ends_with("app.dd"))
				.expect("expected app.dd collate build line");
			assert_eq!(app_collate.implicit_outputs.len(), 1);
			assert!(app_collate.implicit_outputs[0].as_str().ends_with("main.cpp.o.modmap"));
			assert_eq!(
				app_collate.keyval_set.get("BMI_MODE"),
				Some(&vec!["--module-mapper-ext".to_owned(), ".gcm".to_owned()])
			);
		}

		#[test]
		fn emits_std_and_compat_targets_on_demand_for_clang_and_gcc() {
			use crate::imported_library::StdModule;

			struct StdStubCompiler {
				inner: Box<dyn Compiler>,
				std_units: Vec<ImportedModuleUnit>,
			}
			impl Compiler for StdStubCompiler {
				fn id(&self) -> String {
					self.inner.id()
				}
				fn version(&self) -> String {
					self.inner.version()
				}
				fn target(&self) -> String {
					self.inner.target()
				}
				fn cmd(&self) -> Vec<String> {
					self.inner.cmd()
				}
				fn out_flag(&self) -> String {
					self.inner.out_flag()
				}
				fn depfile_flags(&self, dep_file: &str) -> Vec<String> {
					self.inner.depfile_flags(dep_file)
				}
				fn c_std_flag(&self, std: &str) -> Result<String, String> {
					self.inner.c_std_flag(std)
				}
				fn cpp_std_flag(&self, std: &str) -> Result<String, String> {
					self.inner.cpp_std_flag(std)
				}
				fn position_independent_code_flag(&self) -> Option<String> {
					self.inner.position_independent_code_flag()
				}
				fn position_independent_executable_flag(&self) -> Option<String> {
					self.inner.position_independent_executable_flag()
				}
				fn cpp_modules(&self) -> Option<CppModulesCapability> {
					self.inner.cpp_modules()
				}
				fn std_module_sources(
					&self,
					_compile_opts: &[String],
				) -> Result<Option<Vec<ImportedModuleUnit>>, String> {
					Ok(Some(self.std_units.clone()))
				}
			}

			fn generate_with_std_links(
				cpp_compiler: Box<dyn Compiler>,
				scan_deps: Option<Vec<String>>,
				exe_links: Vec<LinkPtr>,
			) -> NinjaGenerationState {
				let project = Arc::new_cyclic(|weak_parent| Project {
					info: Arc::new(crate::project::ProjectInfo {
						name: "std_proj".to_owned(),
						path: PathBuf::from("."),
					}),
					executables: vec![executable(
						weak_parent,
						"app",
						Sources { cpp: vec![src_path("main.cpp")], ..Default::default() },
						exe_links,
					)],
					..Default::default()
				});
				let opts = GeneratorOpts {
					build_dir: PathBuf::from("build"),
					profile: Profile::default(),
					global_opts: GlobalOptions { cpp_standard: Some("23".to_owned()), ..Default::default() },
					target_platform: TargetPlatform::from_target_triple(LINUX_TARGET),
					toolchain: Toolchain {
						cpp_compiler: Some(cpp_compiler),
						exe_linker: Some(test_clang(LINUX_TARGET)),
						scan_deps,
						..Default::default()
					},
					star_context: StarContext::default(),
				};
				let mut state = NinjaGenerationState::default();
				Ninja::generate_inner(&project, &opts, &mut state).unwrap();
				state
			}

			let clang_std = vec![
				ImportedModuleUnit {
					logical_name: "std".to_owned(),
					source_path: PathBuf::from("/usr/share/libc++ dir/v1/std.cppm"),
					system_include_dirs: vec![PathBuf::from("/usr/share/libc++ dir/v1")],
					extra_compile_flags: vec!["-Wno-reserved-module-identifier".to_owned()],
				},
				ImportedModuleUnit {
					logical_name: "std.compat".to_owned(),
					source_path: PathBuf::from("/usr/share/libc++ dir/v1/std.compat.cppm"),
					system_include_dirs: vec![PathBuf::from("/usr/share/libc++ dir/v1")],
					extra_compile_flags: vec!["-Wno-reserved-module-identifier".to_owned()],
				},
			];

			// Linking only std.std builds std without building std.compat, using logical output paths.
			let clang_std_only = generate_with_std_links(
				Box::new(StdStubCompiler { inner: test_clang(LINUX_TARGET), std_units: clang_std }),
				Some(vec!["clang-scan-deps".to_owned()]),
				vec![LinkPtr::Imported(ImportedLibrary::std_target(StdModule::Std))],
			);
			assert!(
				clang_std_only
					.rules
					.compile_cpp_bmi_object
					.as_ref()
					.unwrap()
					.command
					.iter()
					.any(|arg| arg == "-Wno-unused-command-line-argument")
			);
			let std_pcm = clang_std_only
				.build_lines
				.iter()
				.find(|b| {
					b.rule_name == PRECOMPILE_CPP_MOD_RULE_NAME && b.output_targets[0].as_str().ends_with("std.pcm")
				})
				.expect("expected std.pcm precompile build line");
			assert!(!std_pcm.output_targets[0].as_str().contains("libc++ dir"));
			assert!(
				std_pcm.keyval_set["FLAGS"]
					.iter()
					.any(|f| f == "-Wno-reserved-module-identifier")
			);
			assert_eq!(
				std_pcm.keyval_set["INCLUDES"],
				vec!["-isystem".to_owned(), quote_shell_arg("/usr/share/libc++ dir/v1")]
			);
			assert!(
				!clang_std_only
					.build_lines
					.iter()
					.any(|b| b.output_targets.iter().any(|p| p.as_str().contains("std.compat")))
			);

			// Linking std.compat on GCC builds std first and wires both scans and objects into the executable.
			let gcc_std = vec![
				ImportedModuleUnit {
					logical_name: "std".to_owned(),
					source_path: PathBuf::from("/usr/include/c++/16/bits/std.cc"),
					system_include_dirs: Vec::new(),
					extra_compile_flags: Vec::new(),
				},
				ImportedModuleUnit {
					logical_name: "std.compat".to_owned(),
					source_path: PathBuf::from("/usr/include/c++/16/bits/std.compat.cc"),
					system_include_dirs: Vec::new(),
					extra_compile_flags: Vec::new(),
				},
			];
			let gcc_compat = generate_with_std_links(
				Box::new(StdStubCompiler { inner: test_gcc("15.2.0", LINUX_TARGET), std_units: gcc_std }),
				None,
				vec![LinkPtr::Imported(ImportedLibrary::std_target(StdModule::Compat))],
			);
			let compat_collate = gcc_compat
				.build_lines
				.iter()
				.find(|b| b.rule_name == COLLATE_RULE_NAME && b.output_targets[0].as_str().ends_with("std.compat.dd"))
				.expect("expected std.compat.dd collate build line");
			assert!(
				compat_collate.keyval_set["DEPS"]
					.iter()
					.any(|s| s.ends_with("std.json"))
			);

			let app_collate = gcc_compat
				.build_lines
				.iter()
				.find(|b| b.rule_name == COLLATE_RULE_NAME && b.output_targets[0].as_str().ends_with("app.dd"))
				.expect("expected app.dd collate build line");
			assert!(app_collate.keyval_set["DEPS"].iter().any(|s| s.ends_with("std.json")));
			assert!(
				app_collate.keyval_set["DEPS"]
					.iter()
					.any(|s| s.ends_with("std.compat.json"))
			);

			let exe_link = gcc_compat
				.build_lines
				.iter()
				.find(|b| b.rule_name == "link_exe")
				.expect("expected link_exe build line");
			assert!(exe_link.inputs.iter().any(|p| p.as_str().ends_with("std.o")));
			assert!(exe_link.inputs.iter().any(|p| p.as_str().ends_with("std.compat.o")));
		}
	}
}
