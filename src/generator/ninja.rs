use core::default::Default;
use std::{
	collections::{HashMap, HashSet},
	hash::Hash,
	io::Write,
	path,
	path::{Path, PathBuf}, //
	sync::Arc,
};

use log;

use super::{TargetPlatform, Toolchain};
use crate::{
	GlobalOptions,
	cpp_modules::{
		STD_MODULE_COMPAT, //
		STD_MODULE_STD,
		is_std_target_name,
		std_logical_name_for_target,
	},
	executable::Executable,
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
			CppStdModuleProvider,
			ExeLinker,
		},
	},
};

fn input_path(src: &Path, project_path: &Path) -> String {
	if src.is_relative() {
		project_path.join(src)
	} else {
		src.to_owned()
	}
	.to_str()
	.unwrap()
	.trim_start_matches(r"\\?\")
	.to_owned()
}

fn output_path(build_dir: &Path, project_name: &str, src: &str, ext: &str) -> String {
	build_dir
		.join(project_name)
		.join(src.to_owned() + ext)
		.to_str()
		.unwrap()
		.trim_start_matches(r"\\?\")
		.to_owned()
}

fn output_subfolder_path(build_dir: &Path, project_name: &str, subfolder: &str, src: &str, ext: &str) -> String {
	let filepath = PathBuf::from(src)
		.components()
		.filter(|c| !matches!(c, path::Component::RootDir | path::Component::Prefix(_)))
		.collect::<PathBuf>()
		.to_string_lossy()
		.to_string();
	build_dir
		.join(project_name)
		.join(subfolder.to_owned() + ".dir")
		.join(filepath + ext)
		.to_str()
		.unwrap()
		.trim_start_matches(r"\\?\")
		.to_owned()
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
	compile_gcc_std_module: Option<NinjaRule>,
	assemble_nasm_object: Option<NinjaRule>,
	link_static_lib: Option<NinjaRule>,
	link_shared: Option<NinjaRule>,
	link_exe: Option<NinjaRule>,
}

struct NinjaBuild {
	inputs: Vec<String>,
	implicit_inputs: Vec<String>,
	order_only_inputs: Vec<String>,
	output_targets: Vec<String>,
	implicit_outputs: Vec<String>,
	rule_name: String,
	keyval_set: HashMap<String, Vec<String>>,
	dyndep: Option<String>,
}

impl NinjaBuild {
	fn as_string(&self) -> String {
		let escape_paths = |paths: &[String]| paths.iter().map(|p| escape_ninja_path(p)).collect::<Vec<_>>().join(" ");
		let mut ret = String::new();
		ret += &format!("build {}", escape_paths(&self.output_targets));
		if !self.implicit_outputs.is_empty() {
			ret += " | ";
			ret += &escape_paths(&self.implicit_outputs);
		}
		ret += &format!(": {} {}", self.rule_name, escape_paths(&self.inputs));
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
			ret += &format!("  dyndep = {}\n", escape_ninja_path(dyndep));
		}
		for (key, values) in &self.keyval_set {
			if !values.is_empty() {
				ret += &format!("  {key} = {}\n", values.join(" ").replace(':', "$:"));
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
const COMPILE_GCC_STD_MODULE_RULE_NAME: &str = "compile_gcc_std_module";

pub(crate) fn escape_ninja_path(path: &str) -> String {
	let mut escaped = String::with_capacity(path.len());
	for ch in path.chars() {
		match ch {
			'$' => escaped.push_str("$$"),
			':' => escaped.push_str("$:"),
			' ' => escaped.push_str("$ "),
			'\n' => escaped.push_str("$\n"),
			_ => escaped.push(ch),
		}
	}
	escaped
}

fn quote_ninja_cmd_arg(arg: &str) -> String {
	let escaped = arg.replace('$', "$$");
	if escaped.chars().any(|ch| ch.is_whitespace() || ch == '"') {
		format!("\"{}\"", escaped.replace('"', "\\\""))
	} else {
		escaped
	}
}

fn scan_cpp_deps(compiler: &dyn Compiler, cap: &CppModulesCapability, scan_deps: &[String]) -> NinjaRule {
	NinjaRule {
		name: SCAN_DEPS_RULE_NAME.to_owned(),
		command: cap.scan_deps_cmd(scan_deps, compiler),
		depfile: Some("$DEP_FILE".to_owned()),
		deps: Some(NinjaDeps::Gcc),
		description: Some("Scanning C++ module deps $in".to_owned()),
		..Default::default()
	}
}
fn collate_cpp_modules() -> Result<NinjaRule, String> {
	let exe = std::env::current_exe()
		.map_err(|e| format!("Could not resolve current executable path: {}", e))?
		.to_string_lossy()
		.into_owned();
	let command = vec![
		quote_ninja_cmd_arg(&exe),
		"collate".to_owned(),
		"--dd-out".to_owned(),
		"$out".to_owned(),
		"$DEPS".to_owned(),
		"$TRANSITIVE_DEPS".to_owned(),
		"$PROVIDED_MODULES".to_owned(),
		"$TRANSITIVE_PROVIDED_MODULES".to_owned(),
		"$MODULE_FILE_FLAG".to_owned(),
		"$GCM_CACHE_DIR".to_owned(),
		"--in".to_owned(),
		"$in".to_owned(),
	];
	Ok(NinjaRule {
		name: COLLATE_RULE_NAME.to_owned(),
		command,
		description: Some("Collating C++ module deps".to_owned()),
		restat: Some("1".to_owned()),
		..Default::default()
	})
}
fn precompile_cpp_mod(
	compiler: &dyn Compiler,
	precompile_flag: String,
	interface_lang_flags: Vec<String>,
) -> NinjaRule {
	let mut command = compiler.cmd();
	command.extend(vec![
		"$DEFINES".to_owned(),
		"$INCLUDES".to_owned(),
		"$FLAGS".to_owned(),
		"@$MODULE_MAP".to_owned(),
	]);
	command.extend(compiler.depfile_flags("$out", "$DEP_FILE"));
	command.extend(vec![compiler.out_flag(), "$out".to_owned(), precompile_flag]);
	command.extend(interface_lang_flags);
	command.push("$in".to_owned());
	NinjaRule {
		name: PRECOMPILE_CPP_MOD_RULE_NAME.to_owned(),
		command,
		depfile: Some("$DEP_FILE".to_owned()),
		deps: Some(NinjaDeps::Gcc),
		description: Some("Precompiling C++ module $out".to_owned()),
		..Default::default()
	}
}
fn compile_cpp_bmi_object(compiler: &dyn Compiler) -> NinjaRule {
	let mut command = compiler.cmd();
	command.extend(vec![
		"$FLAGS".to_owned(),
		"$MODULE_MAP".to_owned(),
		"-Wno-unused-command-line-argument".to_owned(),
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
	let mut command = compiler.cmd();
	command.extend(vec!["$DEFINES".to_string(), "$INCLUDES".to_string(), "$FLAGS".to_string()]);
	// command.extend(compiler.compiler_flags(msvc_runtime));
	command.extend(compiler.depfile_flags("$out", "$DEP_FILE"));
	command.extend(vec![
		compiler.out_flag(),
		"$out".to_owned(),
		"-c".to_string(),
		"$in".to_string(),
	]);
	NinjaRule {
		name: String::from("compile_c_object"),
		command,
		depfile: Some("$DEP_FILE".to_owned()),
		deps: Some(NinjaDeps::Gcc),
		description: Some("Compiling C object $out".to_owned()),
		..Default::default()
	}
}
fn compile_cpp_object(compiler: &dyn Compiler) -> NinjaRule {
	let mut command = compiler.cmd();
	command.extend(vec![
		"$DEFINES".to_owned(),
		"$INCLUDES".to_owned(),
		"$FLAGS".to_owned(),
		"$MODULE_MAP".to_owned(),
	]);
	command.extend(compiler.depfile_flags("$out", "$DEP_FILE"));
	command.extend(vec![
		compiler.out_flag(),
		"$out".to_owned(),
		"-c".to_string(),
		"$in".to_string(),
	]);
	NinjaRule {
		name: COMPILE_CPP_OBJECT_RULE_NAME.to_owned(),
		command,
		depfile: Some("$DEP_FILE".to_owned()),
		deps: Some(NinjaDeps::Gcc),
		description: Some("Compiling C++ object $out".to_owned()),
		..Default::default()
	}
}
fn compile_gcc_std_module(compiler: &dyn Compiler) -> NinjaRule {
	let mut command = Vec::new();
	command.extend(compiler.cmd());
	command.extend(vec!["$FLAGS".to_owned(), "-c".to_owned(), "--compile-std-module".to_owned()]);
	NinjaRule {
		name: COMPILE_GCC_STD_MODULE_RULE_NAME.to_owned(),
		command,
		description: Some("Compiling GCC standard library modules".to_owned()),
		..Default::default()
	}
}
fn assemble_nasm_object(assembler: &dyn Assembler) -> NinjaRule {
	let mut command = assembler.cmd();
	command.extend(vec!["$DEFINES".to_string(), "$INCLUDES".to_string(), "$FLAGS".to_string()]);
	command.extend(assembler.depfile_flags("$out", "$DEP_FILE"));
	command.extend(vec![assembler.out_flag(), "$out".to_owned()]);
	command.extend(vec!["$in".to_string()]);
	NinjaRule {
		name: String::from("assemble_nasm_object"),
		command,
		depfile: Some("$DEP_FILE".to_owned()),
		deps: Some(NinjaDeps::Gcc),
		description: Some("Assembling NASM object $out".to_owned()),
		..Default::default()
	}
}
fn link_static_lib(static_linker: &[String]) -> NinjaRule {
	let mut command = static_linker.to_owned();
	command.extend(vec!["$out".to_string(), "$LINK_FLAGS".to_string(), "$in".to_string()]);
	NinjaRule {
		name: String::from("link_static_lib"),
		command,
		description: Some("Linking static library $out".to_owned()),
		..Default::default()
	}
}
fn link_shared(shared_linker: &[String]) -> NinjaRule {
	let mut command = shared_linker.to_owned();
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
	let mut command = exe_linker.cmd();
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
	std_modules: Option<StdModuleProvider>,
}

struct SourceData {
	includes: Vec<PathBuf>,
	system_includes: Vec<PathBuf>,
	defines: Vec<String>,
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
		if let Some(c) = state.rules.compile_gcc_std_module {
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

#[derive(Default)]
struct CollateArg {
	input: Vec<String>,
	interface_inputs: Vec<String>,
	modmap_targets: Vec<String>,
	provided_modules: Vec<(String, String)>,
	transitive_provided_modules: Vec<(String, String)>,
	module_file_flag: Option<String>,
	gcm_cache_dir: Option<String>,
}

#[derive(Clone, Default)]
struct StdModuleProvider {
	mappings: Vec<(String, String)>,
	link_inputs: Vec<String>,
}

#[derive(Default)]
struct TargetModuleDeps {
	direct_dep_scans: Vec<String>,
	transitive_dep_scans: Vec<String>,
	direct_std_modules: Vec<String>,
	transitive_std_modules: Vec<String>,
}

struct LinkArg {
	libs: Vec<String>,
	public_cpp20_deps: Vec<String>,
	transitive_cpp20_deps: Vec<String>,
	public_std_modules: Vec<String>,
	transitive_std_modules: Vec<String>,
}

fn collate_build_vars(
	collate: &CollateArg,
	direct_dep_scans: &[String],
	transitive_dep_scans: &[String],
) -> HashMap<String, Vec<String>> {
	let deps = if direct_dep_scans.is_empty() {
		Vec::new()
	} else {
		let mut args = vec!["--dep".to_owned()];
		args.extend(
			deduplicate(direct_dep_scans.to_vec())
				.into_iter()
				.map(|p| quote_ninja_cmd_arg(&p)),
		);
		args
	};
	let transitive_deps = if transitive_dep_scans.is_empty() {
		Vec::new()
	} else {
		let mut args = vec!["--transitive-dep".to_owned()];
		args.extend(
			deduplicate(transitive_dep_scans.to_vec())
				.into_iter()
				.map(|p| quote_ninja_cmd_arg(&p)),
		);
		args
	};
	let provided_modules = collate
		.provided_modules
		.iter()
		.flat_map(|(logical_name, path)| {
			vec![
				"--provided-module".to_owned(),
				quote_ninja_cmd_arg(&format!("{}={}", logical_name, path)),
			]
		})
		.collect();
	let transitive_provided_modules = collate
		.transitive_provided_modules
		.iter()
		.flat_map(|(logical_name, path)| {
			vec![
				"--transitive-provided-module".to_owned(),
				quote_ninja_cmd_arg(&format!("{}={}", logical_name, path)),
			]
		})
		.collect();
	let module_file_flag = collate
		.module_file_flag
		.as_ref()
		.map(|flag| vec!["--module-file-flag".to_owned(), quote_ninja_cmd_arg(flag)])
		.unwrap_or_default();
	let gcm_cache_dir = collate
		.gcm_cache_dir
		.as_ref()
		.map(|dir| vec!["--gcm-cache-dir".to_owned(), quote_ninja_cmd_arg(dir)])
		.unwrap_or_default();

	HashMap::from([
		("DEPS".to_owned(), deps),
		("TRANSITIVE_DEPS".to_owned(), transitive_deps),
		("PROVIDED_MODULES".to_owned(), provided_modules),
		("TRANSITIVE_PROVIDED_MODULES".to_owned(), transitive_provided_modules),
		("MODULE_FILE_FLAG".to_owned(), module_file_flag),
		("GCM_CACHE_DIR".to_owned(), gcm_cache_dir),
	])
}

fn collect_target_module_deps<'a>(
	direct_links: impl IntoIterator<Item = &'a LinkPtr>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<TargetModuleDeps, String> {
	let direct_links = direct_links.into_iter().cloned().collect::<Vec<_>>();
	for link in &direct_links {
		ensure_link_target(link, generator_opts, state)?;
	}

	let mut direct_dep_scans = Vec::new();
	let mut all_transitive_dep_scans = Vec::new();
	let mut direct_std_modules = Vec::new();
	let mut all_transitive_std_modules = Vec::new();

	for link in &direct_links {
		let arg = state.link_targets.get(link).unwrap();
		direct_dep_scans.extend(arg.public_cpp20_deps.iter().cloned());
		all_transitive_dep_scans.extend(arg.transitive_cpp20_deps.iter().cloned());
		direct_std_modules.extend(arg.public_std_modules.iter().cloned());
		all_transitive_std_modules.extend(arg.transitive_std_modules.iter().cloned());
	}

	let direct_dep_scans = deduplicate(direct_dep_scans);
	let direct_dep_set = direct_dep_scans.iter().cloned().collect::<HashSet<_>>();
	let transitive_dep_scans = deduplicate(
		all_transitive_dep_scans
			.into_iter()
			.filter(|dep| !direct_dep_set.contains(dep))
			.collect(),
	);

	let direct_std_modules = deduplicate(direct_std_modules);
	let direct_std_set = direct_std_modules.iter().cloned().collect::<HashSet<_>>();
	let transitive_std_modules = deduplicate(
		all_transitive_std_modules
			.into_iter()
			.filter(|m| !direct_std_set.contains(m))
			.collect(),
	);

	Ok(TargetModuleDeps {
		direct_dep_scans,
		transitive_dep_scans,
		direct_std_modules,
		transitive_std_modules,
	})
}

fn build_link_arg(
	libs: Vec<String>,
	own_interface_scans: &[String],
	link_public: &[LinkPtr],
	link_private: &[LinkPtr],
	state: &NinjaGenerationState,
) -> LinkArg {
	let mut public_cpp20_deps = own_interface_scans.to_vec();
	let mut public_std_modules = Vec::new();
	for link in link_public {
		let arg = state.link_targets.get(link).unwrap();
		public_cpp20_deps.extend(arg.public_cpp20_deps.iter().cloned());
		public_std_modules.extend(arg.public_std_modules.iter().cloned());
	}
	let public_cpp20_deps = deduplicate(public_cpp20_deps);
	let public_std_modules = deduplicate(public_std_modules);

	let mut transitive_cpp20_deps = public_cpp20_deps.clone();
	let mut transitive_std_modules = public_std_modules.clone();
	for link in link_public {
		let arg = state.link_targets.get(link).unwrap();
		transitive_cpp20_deps.extend(arg.transitive_cpp20_deps.iter().cloned());
		transitive_std_modules.extend(arg.transitive_std_modules.iter().cloned());
	}
	if !own_interface_scans.is_empty() {
		for link in link_private {
			let arg = state.link_targets.get(link).unwrap();
			transitive_cpp20_deps.extend(arg.transitive_cpp20_deps.iter().cloned());
			transitive_std_modules.extend(arg.transitive_std_modules.iter().cloned());
		}
	}

	LinkArg {
		libs,
		public_cpp20_deps,
		transitive_cpp20_deps: deduplicate(transitive_cpp20_deps),
		public_std_modules,
		transitive_std_modules: deduplicate(transitive_std_modules),
	}
}

fn emit_collate_build(
	out_name: &str,
	collate: &CollateArg,
	module_deps: &TargetModuleDeps,
	state: &mut NinjaGenerationState,
) {
	if collate.input.is_empty() {
		return;
	}
	let implicit_inputs = deduplicate(
		module_deps
			.direct_dep_scans
			.iter()
			.chain(module_deps.transitive_dep_scans.iter())
			.cloned()
			.collect(),
	);
	let implicit_outputs = if collate.module_file_flag.is_some() {
		collate
			.modmap_targets
			.iter()
			.map(|x| x.to_owned() + ".modmap")
			.collect()
	} else {
		Vec::new()
	};
	state.build_lines.push(NinjaBuild {
		inputs: collate.input.clone(),
		implicit_inputs,
		order_only_inputs: Vec::new(),
		output_targets: vec![out_name.to_owned() + ".dd"],
		implicit_outputs,
		dyndep: None,
		rule_name: COLLATE_RULE_NAME.to_owned(),
		keyval_set: collate_build_vars(collate, &module_deps.direct_dep_scans, &module_deps.transitive_dep_scans),
	});
}

fn add_static_lib_target(
	lib: &Arc<StaticLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<Vec<String>, String> {
	let GeneratorOpts { toolchain, build_dir, target_platform, star_context, .. } = generator_opts;
	let mut collate = CollateArg::default();
	let mut linker_inputs = Vec::<String>::new();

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

	let source_data = SourceData { includes, system_includes: Vec::new(), defines };
	let out_name = output_path(build_dir, &lib.project().info.name, lib.output_name(), &target_platform.static_lib_ext);
	let module_deps =
		collect_target_module_deps(lib.link_private.iter().chain(lib.link_public.iter()), generator_opts, state)?;

	add_obj_sources(
		TargetType::Lib,
		&sources,
		generator_opts,
		lib.as_ref(),
		&out_name,
		&source_data,
		&module_deps,
		state,
		&mut collate,
		&mut linker_inputs,
	)?;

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
	emit_collate_build(&out_name, &collate, &module_deps, state);
	let link_flags = Vec::new();
	state.build_lines.push(NinjaBuild {
		inputs: linker_inputs,
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: output_targets.clone(),
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name,
		keyval_set: HashMap::from([("LINK_FLAGS".to_string(), link_flags)]),
	});
	state.build_lines.push(NinjaBuild {
		inputs: vec![out_name],
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![lib.name.clone()],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name: "phony".to_owned(),
		keyval_set: HashMap::new(),
	});
	let link_arg =
		build_link_arg(output_targets.clone(), &collate.interface_inputs, &lib.link_public, &lib.link_private, state);
	state.link_targets.insert(LinkPtr::Static(lib.clone()), link_arg);
	Ok(output_targets)
}

fn add_object_lib_target(
	lib: &Arc<ObjectLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<Vec<String>, String> {
	let GeneratorOpts { build_dir, target_platform, star_context, .. } = generator_opts;
	let mut collate = CollateArg::default();
	let mut linker_inputs = Vec::<String>::new();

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

	let source_data = SourceData { includes, system_includes: Vec::new(), defines };

	let output = output_path(build_dir, &lib.project().info.name, lib.output_name(), "");
	let module_deps =
		collect_target_module_deps(lib.link_private.iter().chain(lib.link_public.iter()), generator_opts, state)?;

	add_obj_sources(
		TargetType::Lib,
		&sources,
		generator_opts,
		lib.as_ref(),
		&output,
		&source_data,
		&module_deps,
		state,
		&mut collate,
		&mut linker_inputs,
	)?;

	emit_collate_build(&output, &collate, &module_deps, state);

	for link in &lib.public_links_recursive() {
		match link {
			LinkPtr::Static(_) => {
				let link_path = output_path(
					build_dir,
					&link.project().info.name,
					link.output_name(),
					&target_platform.static_lib_ext,
				);
				if !linker_inputs.contains(&link_path) {
					linker_inputs.push(link_path);
				}
			}
			LinkPtr::Shared(_) => {
				let link_path = output_path(
					build_dir,
					&link.project().info.name,
					link.output_name(),
					&target_platform.shared_link_ext,
				);
				if !linker_inputs.contains(&link_path) {
					linker_inputs.push(link_path);
				}
			}
			LinkPtr::Object(_) => {}
			LinkPtr::Interface(_) => {}
		}
	}
	let link_arg =
		build_link_arg(linker_inputs.clone(), &collate.interface_inputs, &lib.link_public, &lib.link_private, state);
	state.link_targets.insert(LinkPtr::Object(lib.clone()), link_arg);
	Ok(linker_inputs)
	// Omit phony rules for object libraries
}

fn add_interface_lib_target(
	lib: &Arc<InterfaceLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<(), String> {
	for link in &lib.links {
		ensure_link_target(link, generator_opts, state)?;
	}

	if is_std_target_name(lib.name()) {
		let provider = ensure_std_module_provider(generator_opts, state)?;
		let mut link_arg = build_link_arg(provider.link_inputs.clone(), &[], &lib.links, &[], state);
		if let Some(logical_name) = std_logical_name_for_target(lib.name()) {
			let logical_name = logical_name.to_owned();
			link_arg.public_std_modules.insert(0, logical_name.clone());
			link_arg.public_std_modules = deduplicate(link_arg.public_std_modules);
			link_arg.transitive_std_modules.insert(0, logical_name);
			link_arg.transitive_std_modules = deduplicate(link_arg.transitive_std_modules);
		}
		state.link_targets.insert(LinkPtr::Interface(lib.clone()), link_arg);
		return Ok(());
	}

	let link_arg = build_link_arg(Vec::new(), &[], &lib.links, &[], state);
	state.link_targets.insert(LinkPtr::Interface(lib.clone()), link_arg);
	Ok(())
}

fn add_shared_lib_target(
	lib: &Arc<SharedLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<(), String> {
	let GeneratorOpts { toolchain, build_dir, target_platform, star_context, .. } = generator_opts;

	log::debug!("   shared lib target: {}", lib.name);
	let mut linker_inputs = Vec::<String>::new();
	let mut collate = CollateArg::default();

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

	let source_data = SourceData { includes, system_includes: Vec::new(), defines };

	let runtime_artifact_path =
		output_path(build_dir, &lib.project().info.name, lib.output_name(), &target_platform.shared_lib_ext); // foo.dll
	let link_artifact_path =
		output_path(build_dir, &lib.project().info.name, lib.output_name(), &target_platform.shared_link_ext); // foo.lib
	let implicit_outputs = if link_artifact_path != runtime_artifact_path {
		vec![link_artifact_path.clone()]
	} else {
		Vec::new()
	};
	let module_deps =
		collect_target_module_deps(lib.link_private.iter().chain(lib.link_public.iter()), generator_opts, state)?;

	add_obj_sources(
		TargetType::Lib,
		&sources,
		generator_opts,
		lib.as_ref(),
		&runtime_artifact_path,
		&source_data,
		&module_deps,
		state,
		&mut collate,
		&mut linker_inputs,
	)?;

	emit_collate_build(&runtime_artifact_path, &collate, &module_deps, state);

	for link in &lib.internal_links() {
		ensure_link_target(link, generator_opts, state)?;
		let link_outputs = match state.link_targets.get(link) {
			Some(x) => &x.libs,
			None => return Err(format!("Output target not found: {} ({})", link.name(), lib.name())),
		};
		linker_inputs.extend_from_slice(link_outputs);
	}
	// Prevent the same lib from being added to the command more than once.
	let linker_inputs = deduplicate(linker_inputs);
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
	let mut link_flags = Vec::new();
	link_flags.extend(lib.internal_link_flags());
	if let Some(soname_flag) = target_platform.shared_runtime_identity_flags(lib.output_name()) {
		link_flags.push(soname_flag);
	}
	let link_arg =
		build_link_arg(vec![link_artifact_path], &collate.interface_inputs, &lib.link_public, &lib.link_private, state);
	state.link_targets.insert(LinkPtr::Shared(lib.clone()), link_arg);
	state.build_lines.push(NinjaBuild {
		inputs: linker_inputs,
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![runtime_artifact_path.clone()],
		implicit_outputs,
		dyndep: None,
		rule_name,
		keyval_set: HashMap::from([("LINK_FLAGS".to_string(), link_flags)]),
	});
	state.build_lines.push(NinjaBuild {
		inputs: vec![runtime_artifact_path],
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![lib.name.clone()],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name: "phony".to_owned(),
		keyval_set: HashMap::new(),
	});
	Ok(())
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
	let source_data = SourceData { includes, system_includes: Vec::new(), defines };
	let mut linker_inputs = Vec::<String>::new();
	let mut collate = CollateArg::default();
	let out_name = output_path(build_dir, &exe.project().info.name, exe.name.as_ref(), &target_platform.exe_ext);
	let module_deps = collect_target_module_deps(exe.links.iter(), generator_opts, state)?;

	add_obj_sources(
		TargetType::Exe,
		&sources,
		generator_opts,
		exe.as_ref(),
		&out_name,
		&source_data,
		&module_deps,
		state,
		&mut collate,
		&mut linker_inputs,
	)?;

	emit_collate_build(&out_name, &collate, &module_deps, state);

	let mut rpaths = IndexSet::new();
	for link in &exe.links {
		ensure_link_target(link, generator_opts, state)?;
		let link_outputs = match state.link_targets.get(link) {
			Some(x) => &x.libs,
			None => return Err(format!("Output target not found1: {}", link.name())),
		};
		linker_inputs.extend_from_slice(link_outputs);

		match link {
			LinkPtr::Shared(_) => {
				rpaths.extend(link_outputs.iter().map(|p| {
					std::path::PathBuf::from(p)
						.parent()
						.unwrap()
						.to_string_lossy()
						.into_owned()
				}));
			}
			_ => {}
		};

		for translink in &link.public_links_recursive() {
			ensure_link_target(translink, generator_opts, state)?;
			let link_outputs = match state.link_targets.get(translink) {
				Some(x) => &x.libs,
				None => return Err(format!("Transitive output target not found: {} ({})", translink.name(), exe.name)),
			};
			linker_inputs.extend_from_slice(link_outputs);
		}
	}
	// Prevent the same lib from being added to the command more than once.
	let linker_inputs = deduplicate(linker_inputs);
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
	let mut link_exe_flags = Vec::new();
	if !rpaths.is_empty() {
		let rpaths = rpaths.into_iter().collect::<Vec<_>>();
		link_exe_flags.extend(target_platform.runtime_search_path_flags(&rpaths));
	}
	if let Some(true) = global_opts.position_independent_code {
		if let Some(pie_flag) = toolchain
			.exe_linker
			.as_ref()
			.unwrap()
			.position_independent_executable_flag()
		{
			link_exe_flags.push(pie_flag);
		}
	}
	let mut link_flags = link_exe_flags.clone();
	link_flags.extend(exe.internal_link_flags());
	state.build_lines.push(NinjaBuild {
		inputs: linker_inputs,
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![out_name.clone()],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name,
		keyval_set: HashMap::from([("LINK_FLAGS".to_string(), link_flags)]),
	});
	state.build_lines.push(NinjaBuild {
		inputs: vec![out_name],
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![exe.name.clone()],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name: "phony".to_owned(),
		keyval_set: HashMap::new(),
	});
	Ok(())
}

fn ensure_link_target(
	link: &LinkPtr,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<(), String> {
	if state.link_targets.contains_key(link) {
		return Ok(());
	}
	match link {
		LinkPtr::Static(lib) => {
			add_static_lib_target(lib, generator_opts, state)?;
		}
		LinkPtr::Object(lib) => {
			add_object_lib_target(lib, generator_opts, state)?;
		}
		LinkPtr::Interface(lib) => add_interface_lib_target(lib, generator_opts, state)?,
		LinkPtr::Shared(lib) => add_shared_lib_target(lib, generator_opts, state)?,
	}
	Ok(())
}

fn add_std_provider_mappings_for_target(
	module_deps: &TargetModuleDeps,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
	collate: &mut CollateArg,
) -> Result<(), String> {
	if module_deps.direct_std_modules.is_empty() && module_deps.transitive_std_modules.is_empty() {
		return Ok(());
	}

	let direct_set = module_deps
		.direct_std_modules
		.iter()
		.map(String::as_str)
		.collect::<HashSet<_>>();
	let transitive_set = module_deps
		.transitive_std_modules
		.iter()
		.map(String::as_str)
		.collect::<HashSet<_>>();

	let provider = ensure_std_module_provider(generator_opts, state)?;
	for (logical_name, path) in &provider.mappings {
		if direct_set.contains(logical_name.as_str()) {
			collate.provided_modules.push((logical_name.clone(), path.clone()));
		} else if transitive_set.contains(logical_name.as_str()) {
			collate
				.transitive_provided_modules
				.push((logical_name.clone(), path.clone()));
		}
	}
	Ok(())
}

fn ensure_std_module_provider(
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<StdModuleProvider, String> {
	if let Some(provider) = &state.std_modules {
		return Ok(provider.clone());
	}

	let provider = match get_cpp_compiler(&generator_opts.toolchain, "std module provider") {
		Ok(cpp_compiler) => {
			if let Some(cpp_modules_cap) = cpp_compiler.cpp_modules() {
				let scan_deps = get_scan_deps(&generator_opts.toolchain, "std module provider")?;
				ensure_cpp_module_rules(cpp_compiler, &cpp_modules_cap, scan_deps, state)?;
				let compile_opts = std_provider_compile_opts(generator_opts, cpp_compiler, &cpp_modules_cap)?;
				match &cpp_modules_cap.std_module_provider {
					Some(CppStdModuleProvider::LibCxx) => emit_libcxx_std_module_provider(
						generator_opts,
						state,
						cpp_compiler,
						&cpp_modules_cap,
						compile_opts,
					)?,
					Some(CppStdModuleProvider::GccCompilerGenerated) => {
						emit_gcc_std_module_provider(generator_opts, state, cpp_compiler, compile_opts)?
					}
					None => return Err(format!("Compiler does not support std modules: {}", cpp_compiler.id())),
				}
			} else {
				return Err(format!("Compiler does not support C++ modules: {}", cpp_compiler.id()));
			}
		}
		Err(e) => return Err(e),
	};

	state.std_modules = Some(provider.clone());
	Ok(provider)
}

fn get_scan_deps<'a>(toolchain: &'a Toolchain, target_name: &str) -> Result<&'a [String], String> {
	match toolchain.scan_deps.as_deref() {
		Some(cmd) if !cmd.is_empty() => Ok(cmd),
		_ => Err(format!(
			"No scan_deps specified in toolchain. \"scan_deps\" is required to build C++ modules for target: {}",
			target_name
		)),
	}
}

fn ensure_cpp_module_rules(
	compiler: &dyn Compiler,
	cap: &CppModulesCapability,
	scan_deps: &[String],
	state: &mut NinjaGenerationState,
) -> Result<(), String> {
	if state.rules.scan_cpp_deps.is_none() {
		state.rules.scan_cpp_deps = Some(scan_cpp_deps(compiler, cap, scan_deps));
	}
	if state.rules.collate_cpp_modules.is_none() {
		state.rules.collate_cpp_modules = Some(collate_cpp_modules()?);
	}
	if state.rules.compile_cpp_object.is_none() {
		state.rules.compile_cpp_object = Some(compile_cpp_object(compiler));
	}
	if let CppModuleBmiStrategy::Precompile { precompile_flag, interface_lang_flags, .. } = &cap.bmi_strategy {
		if state.rules.precompile_cpp_mod.is_none() {
			state.rules.precompile_cpp_mod =
				Some(precompile_cpp_mod(compiler, precompile_flag.clone(), interface_lang_flags.clone()));
		}
		if state.rules.compile_cpp_bmi_object.is_none() {
			state.rules.compile_cpp_bmi_object = Some(compile_cpp_bmi_object(compiler));
		}
	}
	Ok(())
}

fn std_provider_compile_opts(
	generator_opts: &GeneratorOpts,
	cpp_compiler: &dyn Compiler,
	cpp_modules_cap: &CppModulesCapability,
) -> Result<Vec<String>, String> {
	let mut cpp_compile_opts = generator_opts.profile.cpp_compile_flags.clone();
	if let Some(cpp_std) = &generator_opts.global_opts.cpp_standard {
		cpp_compile_opts.push(cpp_compiler.cpp_std_flag(cpp_std)?);
	}
	if let Some(true) = generator_opts.global_opts.position_independent_code {
		if let Some(fpic_flag) = cpp_compiler.position_independent_code_flag() {
			cpp_compile_opts.push(fpic_flag);
		}
	}
	if let Some(modules_flag) = &cpp_modules_cap.modules_flag {
		cpp_compile_opts.extend(modules_flag.iter().cloned());
	}
	Ok(cpp_compile_opts)
}

fn emit_libcxx_std_module_provider(
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
	cpp_compiler: &dyn Compiler,
	cpp_modules_cap: &CppModulesCapability,
	compile_opts: Vec<String>,
) -> Result<StdModuleProvider, String> {
	let sources = cpp_compiler
		.std_module_sources(&CppStdModuleProvider::LibCxx, &compile_opts)?
		.ok_or_else(|| format!("Compiler does not provide libc++ module sources: {}", cpp_compiler.id()))?;
	let std_cppm = sources.std;
	let compat_cppm = sources.compat;
	let missing = [std_cppm.as_path(), compat_cppm.as_path()]
		.iter()
		.filter(|path| !path.exists())
		.map(|path| path.display().to_string())
		.collect::<Vec<_>>();
	if !missing.is_empty() {
		return Err(format!("Missing libc++ module sources: {}", missing.join(", ")));
	}
	let (precompile_flag, interface_lang_flags, module_file_flag, bmi_extension) = match &cpp_modules_cap.bmi_strategy {
		CppModuleBmiStrategy::Precompile {
			precompile_flag,
			interface_lang_flags,
			module_file_flag,
			bmi_extension,
		} => (
			precompile_flag.as_str(),
			interface_lang_flags.as_slice(),
			module_file_flag.as_str(),
			bmi_extension.as_str(),
		),
		CppModuleBmiStrategy::CompilerCache { .. } => {
			return Err("Clang std provider requires precompile support".to_owned());
		}
	};
	let static_linker = match &generator_opts.toolchain.static_linker {
		Some(static_linker) => static_linker,
		None => return Err("Std provider requires a static linker".to_owned()),
	};
	if state.rules.link_static_lib.is_none() {
		state.rules.link_static_lib = Some(link_static_lib(static_linker));
	}

	let source_data = SourceData {
		includes: Vec::new(),
		system_includes: sources.include_dirs,
		defines: Vec::new(),
	};
	let std_archive =
		output_path(&generator_opts.build_dir, "std", "std", &generator_opts.target_platform.static_lib_ext);
	let std_dd = std_archive.clone() + ".dd";
	let mut scan_outputs = Vec::new();
	let mut object_outputs = Vec::new();
	let mut module_mappings = Vec::new();

	for (logical_name, source) in [(STD_MODULE_STD, std_cppm), (STD_MODULE_COMPAT, compat_cppm)] {
		let source_str = source.to_string_lossy().to_string();
		let output_base = output_subfolder_path(&generator_opts.build_dir, "std", "std", logical_name, "");
		let json = output_base.clone() + ".json";
		let pcm = output_base + bmi_extension;
		let obj = pcm.clone() + &generator_opts.target_platform.obj_ext;
		let modmap = pcm.clone() + ".modmap";

		state.build_lines.push(NinjaBuild {
			inputs: vec![source_str.clone()],
			implicit_inputs: Vec::new(),
			order_only_inputs: Vec::new(),
			output_targets: vec![json.clone()],
			implicit_outputs: Vec::new(),
			dyndep: None,
			rule_name: SCAN_DEPS_RULE_NAME.to_owned(),
			keyval_set: HashMap::from([
				("DEFINES".to_string(), transform_defines(&source_data.defines)),
				("FLAGS".to_string(), compile_opts.clone()),
				("INCLUDES".to_owned(), include_flags(&source_data)),
				("DEP_FILE".to_owned(), vec![quote_ninja_cmd_arg(&(json.clone() + ".d"))]),
				("LANG_FLAG".to_owned(), interface_lang_flags.to_vec()),
				("OBJ_OUT".to_owned(), vec![quote_ninja_cmd_arg(&pcm)]),
				("COMPILE_FLAG".to_owned(), vec![precompile_flag.to_owned()]),
			]),
		});
		state.build_lines.push(NinjaBuild {
			inputs: vec![source_str],
			implicit_inputs: vec![modmap.clone()],
			order_only_inputs: vec![std_dd.clone()],
			output_targets: vec![pcm.clone()],
			implicit_outputs: Vec::new(),
			dyndep: Some(std_dd.clone()),
			rule_name: PRECOMPILE_CPP_MOD_RULE_NAME.to_owned(),
			keyval_set: HashMap::from([
				("DEFINES".to_string(), transform_defines(&source_data.defines)),
				("FLAGS".to_string(), compile_opts.clone()),
				("INCLUDES".to_owned(), include_flags(&source_data)),
				("DEP_FILE".to_owned(), vec![quote_ninja_cmd_arg(&(pcm.clone() + ".d"))]),
				("MODULE_MAP".to_owned(), vec![quote_ninja_cmd_arg(&modmap)]),
			]),
		});
		state.build_lines.push(NinjaBuild {
			inputs: vec![pcm.clone()],
			implicit_inputs: Vec::new(),
			order_only_inputs: Vec::new(),
			output_targets: vec![obj.clone()],
			implicit_outputs: Vec::new(),
			dyndep: None,
			rule_name: COMPILE_CPP_BMI_OBJECT_RULE_NAME.to_owned(),
			keyval_set: HashMap::from([
				("FLAGS".to_string(), compile_opts.clone()),
				("MODULE_MAP".to_owned(), vec![quote_ninja_cmd_arg(&("@".to_owned() + &modmap))]),
			]),
		});
		scan_outputs.push(json);
		object_outputs.push(obj);
		module_mappings.push((logical_name.to_owned(), pcm));
	}

	let std_collate = CollateArg {
		input: scan_outputs,
		interface_inputs: Vec::new(),
		modmap_targets: module_mappings.iter().map(|(_, path)| path.clone()).collect(),
		provided_modules: Vec::new(),
		transitive_provided_modules: Vec::new(),
		module_file_flag: Some(module_file_flag.to_owned()),
		gcm_cache_dir: None,
	};
	emit_collate_build(&std_archive, &std_collate, &TargetModuleDeps::default(), state);
	state.build_lines.push(NinjaBuild {
		inputs: object_outputs,
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![std_archive.clone()],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name: state.rules.link_static_lib.as_ref().unwrap().name.clone(),
		keyval_set: HashMap::from([("LINK_FLAGS".to_string(), Vec::new())]),
	});

	Ok(StdModuleProvider { mappings: module_mappings, link_inputs: vec![std_archive] })
}

fn emit_gcc_std_module_provider(
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
	cpp_compiler: &dyn Compiler,
	compile_opts: Vec<String>,
) -> Result<StdModuleProvider, String> {
	if state.rules.compile_gcc_std_module.is_none() {
		state.rules.compile_gcc_std_module = Some(compile_gcc_std_module(cpp_compiler));
	}
	let static_linker = match &generator_opts.toolchain.static_linker {
		Some(static_linker) => static_linker,
		None => return Err("Std provider requires a static linker".to_owned()),
	};
	if state.rules.link_static_lib.is_none() {
		state.rules.link_static_lib = Some(link_static_lib(static_linker));
	}
	let std_build_dir = generator_opts.build_dir.clone();
	let std_gcm = std_build_dir.join("gcm.cache").join("std.gcm");
	let compat_gcm = std_build_dir.join("gcm.cache").join("std.compat.gcm");
	let std_o = std_build_dir.join("std.o");
	let compat_o = std_build_dir.join("std.compat.o");
	let std_archive_str =
		output_path(&generator_opts.build_dir, "std", "std", &generator_opts.target_platform.static_lib_ext);
	let std_gcm_str = std_gcm.to_string_lossy().to_string();
	let compat_gcm_str = compat_gcm.to_string_lossy().to_string();
	let std_o_str = std_o.to_string_lossy().to_string();
	let compat_o_str = compat_o.to_string_lossy().to_string();
	state.build_lines.push(NinjaBuild {
		inputs: Vec::new(),
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![
			std_gcm_str.clone(),
			compat_gcm_str.clone(),
			std_o_str.clone(),
			compat_o_str.clone(),
		],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name: COMPILE_GCC_STD_MODULE_RULE_NAME.to_owned(),
		keyval_set: HashMap::from([("FLAGS".to_owned(), compile_opts)]),
	});
	state.build_lines.push(NinjaBuild {
		inputs: vec![std_o_str, compat_o_str],
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![std_archive_str.clone()],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name: state.rules.link_static_lib.as_ref().unwrap().name.clone(),
		keyval_set: HashMap::from([("LINK_FLAGS".to_string(), Vec::new())]),
	});
	Ok(StdModuleProvider {
		mappings: vec![
			(STD_MODULE_STD.to_owned(), std_gcm_str),
			(STD_MODULE_COMPAT.to_owned(), compat_gcm_str),
		],
		link_inputs: vec![std_archive_str],
	})
}

fn include_flags(source_data: &SourceData) -> Vec<String> {
	let mut flags: Vec<String> = source_data
		.includes
		.iter()
		.map(|x| quote_ninja_cmd_arg(&("-I".to_owned() + x.to_string_lossy().trim_start_matches(r"\\?\"))))
		.collect();
	for dir in &source_data.system_includes {
		flags.push("-isystem".to_owned());
		flags.push(quote_ninja_cmd_arg(dir.to_string_lossy().trim_start_matches(r"\\?\")));
	}
	flags
}

enum TargetType {
	Exe,
	Lib,
}

fn add_obj_sources(
	target_type: TargetType,
	sources: &Sources,
	generator_opts: &GeneratorOpts,
	target: &dyn Target,
	target_output: &str,
	source_data: &SourceData,
	module_deps: &TargetModuleDeps,
	state: &mut NinjaGenerationState,
	collate: &mut CollateArg,
	linker_inputs: &mut Vec<String>,
) -> Result<(), String> {
	let GeneratorOpts {
		toolchain, build_dir, profile, global_opts, target_platform, ..
	} = generator_opts;

	if !sources.c.is_empty() {
		let c_compiler = get_c_compiler(toolchain, target.name())?;
		let rule_compile_c = if let Some(rule) = &state.rules.compile_c_object {
			rule
		} else {
			state.rules.compile_c_object = Some(compile_c_object(c_compiler));
			state.rules.compile_c_object.as_ref().unwrap()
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
			state.build_lines.push(add_obj_source(
				input_path(&src.full, &target.project().info.path),
				source_data,
				output_subfolder_path(
					build_dir,
					&target.project().info.name,
					target.name(),
					&src.name,
					&target_platform.obj_ext,
				),
				rule_compile_c.name.clone(),
				c_compile_opts.clone(),
				linker_inputs,
			));
		}
	}
	if !sources.cpp.is_empty() || !sources.cppm.is_empty() {
		let cpp_compiler = get_cpp_compiler(toolchain, target.name())?;
		let rule_compile_cpp_name = if let Some(rule) = &state.rules.compile_cpp_object {
			rule.name.clone()
		} else {
			let rule = compile_cpp_object(cpp_compiler);
			let name = rule.name.clone();
			state.rules.compile_cpp_object = Some(rule);
			name
		};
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

		let uses_cpp_modules = !sources.cppm.is_empty()
			|| !module_deps.direct_dep_scans.is_empty()
			|| !module_deps.direct_std_modules.is_empty();
		if uses_cpp_modules {
			let cpp_modules_cap = match cpp_compiler.cpp_modules() {
				Some(cap) => cap,
				None => {
					return Err(format!(
						"C++ modules are present but not supported by the compiler: {}",
						cpp_compiler.id()
					));
				}
			};
			let scan_deps = get_scan_deps(toolchain, target.name())?;
			ensure_cpp_module_rules(cpp_compiler, &cpp_modules_cap, scan_deps, state)?;
			if let Some(modules_flag) = &cpp_modules_cap.modules_flag {
				cpp_compile_opts.extend(modules_flag.iter().cloned());
			}
			let mut cpp_module_compile_opts = cpp_compile_opts.clone();
			match &cpp_modules_cap.bmi_strategy {
				CppModuleBmiStrategy::Precompile { module_file_flag, .. } => {
					collate.module_file_flag.get_or_insert_with(|| module_file_flag.clone());
				}
				CppModuleBmiStrategy::CompilerCache { compile_flags, .. } => {
					cpp_module_compile_opts.extend(compile_flags.iter().cloned());
					collate
						.gcm_cache_dir
						.get_or_insert_with(|| build_dir.join("gcm.cache").to_string_lossy().into_owned());
				}
			}

			add_std_provider_mappings_for_target(module_deps, generator_opts, state, collate)?;

			for src in &sources.cppm {
				match &cpp_modules_cap.bmi_strategy {
					CppModuleBmiStrategy::Precompile {
						precompile_flag, interface_lang_flags, bmi_extension, ..
					} => {
						state.build_lines.push(add_scan_deps_source(
							target,
							build_dir,
							src,
							source_data,
							precompile_flag.clone(),
							interface_lang_flags.clone(),
							bmi_extension.as_str(),
							cpp_compile_opts.clone(),
							true,
							collate,
						));
						let precompile = add_precompile_source(
							target,
							target_output,
							build_dir,
							src,
							source_data,
							bmi_extension,
							cpp_compile_opts.clone(),
						);
						let mut precomp_objs = Vec::new();
						for bmi in &precompile.output_targets {
							precomp_objs.push(add_bmi_source(
								bmi,
								&target_platform.obj_ext,
								cpp_compile_opts.clone(),
								linker_inputs,
							));
						}
						state.build_lines.push(precompile);
						state.build_lines.extend(precomp_objs);
					}
					CppModuleBmiStrategy::CompilerCache { .. } => {
						state.build_lines.push(add_scan_deps_source(
							target,
							build_dir,
							src,
							source_data,
							"-c".to_owned(),
							Vec::new(),
							&target_platform.obj_ext,
							cpp_compile_opts.clone(),
							true,
							collate,
						));
						state.build_lines.push(add_cpp_mod_source(
							target,
							target_output,
							build_dir,
							&src.name,
							&src.full,
							source_data,
							&target_platform.obj_ext,
							cpp_module_compile_opts.clone(),
							false,
							linker_inputs,
						));
					}
				}
			}
			let use_module_map = matches!(&cpp_modules_cap.bmi_strategy, CppModuleBmiStrategy::Precompile { .. });
			for src in &sources.cpp {
				state.build_lines.push(add_scan_deps_source(
					target,
					build_dir,
					src,
					source_data,
					"-c".to_owned(),
					Vec::new(),
					&target_platform.obj_ext,
					cpp_compile_opts.clone(),
					false,
					collate,
				));
				state.build_lines.push(add_cpp_mod_source(
					target,
					target_output,
					build_dir,
					&src.name,
					&src.full,
					source_data,
					&target_platform.obj_ext,
					cpp_module_compile_opts.clone(),
					use_module_map,
					linker_inputs,
				));
			}
		} else {
			for src in &sources.cpp {
				state.build_lines.push(add_obj_source(
					input_path(&src.full, &target.project().info.path),
					source_data,
					output_subfolder_path(
						build_dir,
						&target.project().info.name,
						target.name(),
						&src.name,
						&target_platform.obj_ext,
					),
					rule_compile_cpp_name.clone(),
					cpp_compile_opts.clone(),
					linker_inputs,
				));
			}
		}
	}
	if !sources.nasm.is_empty() {
		let nasm_assembler = get_nasm_assembler(toolchain, target.name())?;
		let rule = if let Some(rule) = &state.rules.assemble_nasm_object {
			rule
		} else {
			state.rules.assemble_nasm_object = Some(assemble_nasm_object(nasm_assembler));
			state.rules.assemble_nasm_object.as_ref().unwrap()
		};
		let nasm_assemble_opts = &profile.nasm_assemble_flags;
		for src in &sources.nasm {
			state.build_lines.push(add_obj_source(
				input_path(&src.full, &target.project().info.path),
				source_data,
				output_subfolder_path(
					build_dir,
					&target.project().info.name,
					target.name(),
					&src.name,
					&target_platform.obj_ext,
				),
				rule.name.clone(),
				nasm_assemble_opts.clone(),
				linker_inputs,
			));
		}
	}
	Ok(())
}

fn add_scan_deps_source(
	target: &dyn Target,
	build_dir: &Path,
	src: &SourcePath,
	source_data: &SourceData,
	compile_flag: String,
	lang_flags: Vec<String>,
	obj_ext: &str,
	compile_options: Vec<String>,
	is_interface: bool,
	collate: &mut CollateArg,
) -> NinjaBuild {
	log::debug!("Ninja::add_scan_deps_source() {}", src.name);
	let output_path = output_subfolder_path(build_dir, &target.project().info.name, target.name(), &src.name, "");
	let obj_out = output_path.clone() + obj_ext;
	let output_target = output_path + ".json";
	collate.input.push(output_target.clone());
	if is_interface {
		collate.interface_inputs.push(output_target.clone());
	}
	collate.modmap_targets.push(obj_out.clone());
	NinjaBuild {
		inputs: vec![input_path(&src.full, &target.project().info.path)],
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![output_target.clone()],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name: SCAN_DEPS_RULE_NAME.to_owned(),
		keyval_set: HashMap::from([
			("DEFINES".to_string(), transform_defines(&source_data.defines)),
			("FLAGS".to_string(), compile_options),
			("INCLUDES".to_owned(), include_flags(source_data)),
			("DEP_FILE".to_owned(), vec![output_target + ".d"]),
			("LANG_FLAG".to_owned(), lang_flags),
			("OBJ_OUT".to_owned(), vec![obj_out]),
			("COMPILE_FLAG".to_owned(), vec![compile_flag]),
		]),
	}
}

fn add_precompile_source(
	target: &dyn Target,
	target_output: &str,
	build_dir: &Path,
	src: &SourcePath,
	source_data: &SourceData,
	bmi_extension: &str,
	compile_options: Vec<String>,
) -> NinjaBuild {
	log::debug!("Ninja::add_precompile_source() {}", src.name);
	let output_path =
		output_subfolder_path(build_dir, &target.project().info.name, target.name(), &src.name, bmi_extension);
	let modmap_file = output_path.clone() + ".modmap";
	let dyndep_file = target_output.to_owned() + ".dd";
	NinjaBuild {
		inputs: vec![input_path(&src.full, &target.project().info.path)],
		implicit_inputs: vec![modmap_file.clone()],
		order_only_inputs: vec![dyndep_file.clone()],
		output_targets: vec![output_path.clone()],
		implicit_outputs: Vec::new(),
		dyndep: Some(dyndep_file),
		rule_name: PRECOMPILE_CPP_MOD_RULE_NAME.to_owned(),
		keyval_set: HashMap::from([
			("DEFINES".to_string(), transform_defines(&source_data.defines)),
			("FLAGS".to_string(), compile_options),
			("INCLUDES".to_owned(), include_flags(source_data)),
			("DEP_FILE".to_owned(), vec![output_path + ".d"]),
			("MODULE_MAP".to_owned(), vec![modmap_file]),
		]),
	}
}

fn add_bmi_source(
	bmi_path: &str,
	obj_ext: &str,
	compile_options: Vec<String>,
	linker_inputs: &mut Vec<String>,
) -> NinjaBuild {
	log::debug!("Ninja::add_bmi_source() {}", bmi_path);
	let modmap_file = format!("{}.modmap", bmi_path);
	let output_target_path = format!("{}{}", bmi_path, obj_ext);
	linker_inputs.push(output_target_path.clone());
	NinjaBuild {
		inputs: vec![bmi_path.to_owned()],
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![output_target_path],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name: COMPILE_CPP_BMI_OBJECT_RULE_NAME.to_owned(),
		keyval_set: HashMap::from([
			("FLAGS".to_string(), compile_options),
			("MODULE_MAP".to_owned(), vec![quote_ninja_cmd_arg(&("@".to_owned() + &modmap_file))]),
		]),
	}
}

fn add_cpp_mod_source(
	target: &dyn Target,
	target_output: &str,
	build_dir: &Path,
	src_name: &str,
	src_full: &Path,
	source_data: &SourceData,
	obj_ext: &str,
	compile_options: Vec<String>,
	use_module_map: bool,
	linker_inputs: &mut Vec<String>,
) -> NinjaBuild {
	log::debug!("Ninja::add_cpp_mod_source() {}", src_name);
	let output_base = output_subfolder_path(build_dir, &target.project().info.name, target.name(), src_name, "");
	let obj_out = output_base + obj_ext;
	let modmap_file = obj_out.clone() + ".modmap";
	let dyndep_file = target_output.to_owned() + ".dd";
	linker_inputs.push(obj_out.clone());
	NinjaBuild {
		inputs: vec![input_path(src_full, &target.project().info.path)],
		implicit_inputs: if use_module_map {
			vec![modmap_file.clone()]
		} else {
			Vec::new()
		},
		order_only_inputs: vec![dyndep_file.clone()],
		output_targets: vec![obj_out.clone()],
		implicit_outputs: Vec::new(),
		dyndep: Some(dyndep_file),
		rule_name: COMPILE_CPP_OBJECT_RULE_NAME.to_owned(),
		keyval_set: HashMap::from([
			("DEFINES".to_string(), transform_defines(&source_data.defines)),
			("FLAGS".to_string(), compile_options),
			("INCLUDES".to_owned(), include_flags(source_data)),
			("DEP_FILE".to_owned(), vec![obj_out + ".d"]),
			(
				"MODULE_MAP".to_owned(),
				if use_module_map {
					vec!["@".to_owned() + &modmap_file]
				} else {
					Vec::new()
				},
			),
		]),
	}
}

fn add_obj_source(
	input: String,
	source_data: &SourceData,
	out_tgt: String,
	rule_name: String,
	compile_options: Vec<String>,
	linker_inputs: &mut Vec<String>,
) -> NinjaBuild {
	log::debug!("Ninja::add_obj_source() {out_tgt}");
	linker_inputs.push(out_tgt.clone());
	NinjaBuild {
		inputs: vec![input],
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![out_tgt.clone()],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name,
		keyval_set: HashMap::from([
			("DEFINES".to_string(), transform_defines(&source_data.defines)),
			("FLAGS".to_string(), compile_options),
			("INCLUDES".to_owned(), include_flags(source_data)),
			("DEP_FILE".to_owned(), vec![out_tgt + ".d"]),
		]),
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

fn deduplicate<T: Clone + Eq + Hash>(mut inputs: Vec<T>) -> Vec<T> {
	let mut unique_inputs: HashSet<T> = HashSet::new();
	inputs.retain(|x| unique_inputs.insert(x.clone()));
	inputs
}

#[test]
fn test_position_independent_code() {
	use crate::misc::{SourcePath, Sources};
	use core::default::Default;
	use std::path::PathBuf;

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
		fn depfile_flags(&self, out_file: &str, dep_file: &str) -> Vec<String> {
			vec![
				"-MD".to_owned(),
				dep_file.to_owned(),
				"-MT".to_owned(),
				out_file.to_owned(),
			]
		}
	}

	struct TestCompiler {}
	impl Compiler for TestCompiler {
		fn id(&self) -> String {
			"clang".to_owned()
		}
		fn version(&self) -> String {
			"17.0.0".to_owned()
		}
		fn target(&self) -> String {
			"x86_64-unknown-linux-gnu".to_owned()
		}
		fn cmd(&self) -> Vec<String> {
			vec!["clang".to_owned()]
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
			None
		}
	}
	impl ExeLinker for TestCompiler {
		fn cmd(&self) -> Vec<String> {
			vec!["clang".to_owned()]
		}
		fn position_independent_executable_flag(&self) -> Option<String> {
			Some("-pie".to_owned())
		}
	}
	let mut add_lib: Option<Arc<StaticLibrary>> = None;
	let mut create_lib = |weak_parent: &std::sync::Weak<Project>| -> Arc<StaticLibrary> {
		match &add_lib {
			Some(x) => x.clone(),
			None => {
				add_lib = Some(Arc::new(StaticLibrary {
					parent_project: weak_parent.clone(),
					name: "add".to_owned(),
					sources: Sources {
						cpp: vec![SourcePath { full: PathBuf::from("add.cpp"), name: "add.cpp".to_owned() }],
						..Default::default()
					},
					link_public: Vec::new(),
					link_private: Vec::new(),
					include_dirs_public: Vec::new(),
					include_dirs_private: Vec::new(),
					defines_private: Vec::new(),
					defines_public: Vec::new(),
					link_flags_public: Vec::new(),
					generator_vars: None,
					output_name: None,
				}));
				add_lib.as_ref().unwrap().clone()
			}
		}
	};
	let project = Arc::new_cyclic(|weak_parent| Project {
		info: Arc::new(crate::project::ProjectInfo { name: "test_project".to_owned(), path: PathBuf::from(".") }),
		dependencies: Vec::new(),
		executables: vec![Arc::new(Executable {
			parent_project: weak_parent.clone(),
			name: "main".to_owned(),
			sources: Sources {
				cpp: vec![SourcePath { full: PathBuf::from("main.cpp"), name: "main.cpp".to_owned() }],
				..Default::default()
			},
			links: vec![LinkPtr::Static(create_lib(weak_parent))],
			include_dirs: Vec::new(),
			defines: Vec::new(),
			link_flags: Vec::new(),
			generator_vars: None,
			output_name: None,
		})],
		link_targets: vec![LinkPtr::Static(create_lib(weak_parent))],
	});
	let toolchain = Toolchain {
		msvc_platforms: vec!["x64".to_owned(), "Win32".to_owned(), "ARM64".to_owned()],
		c_compiler: Some(Box::new(TestCompiler {})),
		cpp_compiler: Some(Box::new(TestCompiler {})),
		nasm_assembler: Some(Box::new(TestAssembler {})),
		static_linker: Some(vec!["llvm-ar".to_owned()]),
		exe_linker: Some(Box::new(TestCompiler {})),
		..Default::default()
	};
	let profile = Default::default();
	let global_opts = GlobalOptions {
		c_standard: Some("17".to_owned()),
		cpp_standard: Some("17".to_owned()),
		position_independent_code: Some(true),
	};
	let target_platform = TargetPlatform::from_target_triple("x86_64-unknown-linux-gnu");
	let generator_opts = GeneratorOpts {
		build_dir: PathBuf::from("build"),
		profile,
		global_opts,
		target_platform,
		toolchain,
		star_context: StarContext { c_compiler: None, cpp_compiler: None },
	};
	let mut state = NinjaGenerationState::default();
	let result = Ninja::generate_inner(&project, &generator_opts, &mut state);

	assert!(result.is_ok(), "{}", result.unwrap_err());

	assert_eq!(state.build_lines.len(), 6);

	let add_cpp_path = PathBuf::from(".").join("add.cpp").to_string_lossy().to_string();
	let add_cpp_rules = state
		.build_lines
		.iter()
		.filter(|x| x.inputs.first().unwrap() == &add_cpp_path)
		.collect::<Vec<_>>();
	assert_eq!(add_cpp_rules.len(), 1);

	assert_eq!(
		add_cpp_rules
			.first()
			.unwrap()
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
		.filter(|x| x.inputs.first().unwrap() == &main_cpp_path)
		.collect::<Vec<_>>();
	assert_eq!(add_cpp_rules.len(), 1);

	assert_eq!(
		main_cpp_rules
			.first()
			.unwrap()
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
		.filter(|x| x.output_targets.first().unwrap() == &main_out_path)
		.collect::<Vec<_>>();
	assert_eq!(main_exe_rules.len(), 1);

	assert_eq!(
		main_exe_rules
			.first()
			.unwrap()
			.keyval_set
			.get("LINK_FLAGS")
			.unwrap()
			.iter()
			.filter(|x| *x == "-pie")
			.count(),
		1
	);
}

#[cfg(test)]
struct ModuleTestCompiler {
	target: &'static str,
	pic: bool,
}

#[cfg(test)]
impl Compiler for ModuleTestCompiler {
	fn id(&self) -> String {
		"clang".to_owned()
	}
	fn version(&self) -> String {
		"20.0.0".to_owned()
	}
	fn target(&self) -> String {
		self.target.to_owned()
	}
	fn cmd(&self) -> Vec<String> {
		vec!["clang++".to_owned()]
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
		Ok(format!("-std=c{std}"))
	}
	fn cpp_std_flag(&self, std: &str) -> Result<String, String> {
		Ok(format!("-std=c++{std}"))
	}
	fn position_independent_code_flag(&self) -> Option<String> {
		self.pic.then(|| "-fPIC".to_owned())
	}
	fn position_independent_executable_flag(&self) -> Option<String> {
		self.pic.then(|| "-fPIE".to_owned())
	}
	fn cpp_modules(&self) -> Option<CppModulesCapability> {
		Some(CppModulesCapability {
			scan_deps: crate::toolchain::compiler::ScanDeps::External {
				driver_args: vec!["--format=p1689".to_owned()],
				output_flag: Some("-o".to_owned()),
				compiler_cmd: vec!["clang++".to_owned()],
			},
			modules_flag: None,
			bmi_strategy: CppModuleBmiStrategy::Precompile {
				precompile_flag: "--precompile".to_owned(),
				interface_lang_flags: vec!["-x".to_owned(), "c++-module".to_owned()],
				module_file_flag: "-fmodule-file={}={}".to_owned(),
				bmi_extension: ".pcm".to_owned(),
			},
			std_module_provider: None,
		})
	}
}

#[cfg(test)]
impl ExeLinker for ModuleTestCompiler {
	fn cmd(&self) -> Vec<String> {
		vec!["clang++".to_owned()]
	}
	fn position_independent_executable_flag(&self) -> Option<String> {
		self.pic.then(|| "-pie".to_owned())
	}
}

#[test]
fn test_windows_shared_lib_implicit_import_lib_and_module_skipping() {
	assert_eq!(escape_ninja_path(r"C:\build dir\a$b.pcm"), r"C$:\build$ dir\a$$b.pcm");
	use crate::misc::{SourcePath, Sources};

	let project = Arc::new_cyclic(|weak_parent| Project {
		info: Arc::new(crate::project::ProjectInfo { name: "win_proj".to_owned(), path: PathBuf::from(".") }),
		dependencies: Vec::new(),
		executables: Vec::new(),
		link_targets: vec![LinkPtr::Shared(Arc::new(SharedLibrary {
			parent_project: weak_parent.clone(),
			name: "mylib".to_owned(),
			sources: Sources {
				cpp: vec![SourcePath {
					full: PathBuf::from("mylib.cpp"),
					name: "mylib.cpp".to_owned(),
				}],
				..Default::default()
			},
			link_public: Vec::new(),
			link_private: Vec::new(),
			include_dirs_public: Vec::new(),
			include_dirs_private: Vec::new(),
			defines_private: Vec::new(),
			defines_public: Vec::new(),
			link_flags_public: Vec::new(),
			generator_vars: None,
			output_name: None,
		}))],
	});

	let generator_opts = GeneratorOpts {
		build_dir: PathBuf::from("build"),
		profile: Profile::default(),
		global_opts: GlobalOptions {
			c_standard: None,
			cpp_standard: Some("23".to_owned()),
			position_independent_code: None,
		},
		target_platform: TargetPlatform::from_target_triple("x86_64-pc-windows-msvc"),
		toolchain: Toolchain {
			cpp_compiler: Some(Box::new(ModuleTestCompiler { target: "x86_64-pc-windows-msvc", pic: false })),
			shared_linker: Some(vec!["clang++".to_owned(), "-shared".to_owned()]),
			// Deliberately omit scan_deps: non-module target must not require it or emit scan rules.
			scan_deps: None,
			..Default::default()
		},
		star_context: StarContext { c_compiler: None, cpp_compiler: None },
	};

	let mut state = NinjaGenerationState::default();
	Ninja::generate_inner(&project, &generator_opts, &mut state).unwrap();

	assert!(state.rules.scan_cpp_deps.is_none());
	assert!(state.rules.collate_cpp_modules.is_none());

	let link_rule = state
		.build_lines
		.iter()
		.find(|b| b.rule_name == "link_shared")
		.expect("expected link_shared build line");
	assert_eq!(link_rule.output_targets.len(), 1);
	assert!(link_rule.output_targets[0].ends_with(".dll"));
	assert_eq!(link_rule.implicit_outputs.len(), 1);
	assert!(link_rule.implicit_outputs[0].ends_with(".lib"));
}

#[test]
fn test_cpp_module_private_transitive_and_scan_deps_requirement() {
	use crate::misc::{SourcePath, Sources};

	let project = Arc::new_cyclic(|weak_parent| {
		let lib_a = Arc::new(StaticLibrary {
			parent_project: weak_parent.clone(),
			name: "lib_a".to_owned(),
			sources: Sources {
				cppm: vec![SourcePath { full: PathBuf::from("a.cppm"), name: "a.cppm".to_owned() }],
				..Default::default()
			},
			link_public: Vec::new(),
			link_private: Vec::new(),
			include_dirs_public: Vec::new(),
			include_dirs_private: Vec::new(),
			defines_private: Vec::new(),
			defines_public: Vec::new(),
			link_flags_public: Vec::new(),
			generator_vars: None,
			output_name: None,
		});
		let lib_b = Arc::new(StaticLibrary {
			parent_project: weak_parent.clone(),
			name: "lib_b".to_owned(),
			sources: Sources {
				cppm: vec![SourcePath { full: PathBuf::from("b.cppm"), name: "b.cppm".to_owned() }],
				..Default::default()
			},
			link_public: Vec::new(),
			link_private: vec![LinkPtr::Static(lib_a.clone())],
			include_dirs_public: Vec::new(),
			include_dirs_private: Vec::new(),
			defines_private: Vec::new(),
			defines_public: Vec::new(),
			link_flags_public: Vec::new(),
			generator_vars: None,
			output_name: None,
		});
		let exe = Arc::new(Executable {
			parent_project: weak_parent.clone(),
			name: "app".to_owned(),
			sources: Sources {
				cpp: vec![SourcePath { full: PathBuf::from("main.cpp"), name: "main.cpp".to_owned() }],
				..Default::default()
			},
			links: vec![LinkPtr::Static(lib_b.clone())],
			include_dirs: Vec::new(),
			defines: Vec::new(),
			link_flags: Vec::new(),
			generator_vars: None,
			output_name: None,
		});
		Project {
			info: Arc::new(crate::project::ProjectInfo { name: "mod_proj".to_owned(), path: PathBuf::from(".") }),
			dependencies: Vec::new(),
			executables: vec![exe],
			link_targets: vec![LinkPtr::Static(lib_a), LinkPtr::Static(lib_b)],
		}
	});

	let linux_compiler = || Box::new(ModuleTestCompiler { target: "x86_64-unknown-linux-gnu", pic: true });

	// Missing scan_deps should fail cleanly.
	let missing_opts = GeneratorOpts {
		build_dir: PathBuf::from("build"),
		profile: Profile::default(),
		global_opts: GlobalOptions {
			c_standard: None,
			cpp_standard: Some("23".to_owned()),
			position_independent_code: None,
		},
		target_platform: TargetPlatform::from_target_triple("x86_64-unknown-linux-gnu"),
		toolchain: Toolchain {
			cpp_compiler: Some(linux_compiler()),
			static_linker: Some(vec!["llvm-ar".to_owned(), "qc".to_owned()]),
			exe_linker: Some(linux_compiler()),
			scan_deps: None,
			..Default::default()
		},
		star_context: StarContext { c_compiler: None, cpp_compiler: None },
	};
	assert!(Ninja::generate_inner(&project, &missing_opts, &mut NinjaGenerationState::default()).is_err());

	// With scan_deps, exe should get lib_b as --dep and lib_a as --transitive-dep.
	let ok_opts = GeneratorOpts {
		toolchain: Toolchain {
			cpp_compiler: Some(linux_compiler()),
			static_linker: Some(vec!["llvm-ar".to_owned(), "qc".to_owned()]),
			exe_linker: Some(linux_compiler()),
			scan_deps: Some(vec!["clang-scan-deps".to_owned()]),
			..Default::default()
		},
		..missing_opts
	};
	let mut state = NinjaGenerationState::default();
	Ninja::generate_inner(&project, &ok_opts, &mut state).unwrap();

	let scan_rule = state.rules.scan_cpp_deps.as_ref().unwrap();
	assert!(scan_rule.depfile.is_some());
	assert!(!scan_rule.command.iter().any(|arg| arg == ">"));

	let collate_rule = state.rules.collate_cpp_modules.as_ref().unwrap();
	assert_eq!(collate_rule.restat.as_deref(), Some("1"));

	// Verify relative build_dir .pcm -> .o edge connects directly to the .pcm output path.
	let pcm_build = state
		.build_lines
		.iter()
		.find(|b| b.rule_name == PRECOMPILE_CPP_MOD_RULE_NAME && b.output_targets[0].ends_with("a.cppm.pcm"))
		.expect("expected a.cppm.pcm build line");
	let bmi_obj_build = state
		.build_lines
		.iter()
		.find(|b| b.rule_name == COMPILE_CPP_BMI_OBJECT_RULE_NAME && b.output_targets[0].ends_with("a.cppm.pcm.o"))
		.expect("expected a.cppm.pcm.o BMI object build line");
	assert_eq!(bmi_obj_build.inputs, pcm_build.output_targets);

	let app_collate = state
		.build_lines
		.iter()
		.find(|b| b.rule_name == COLLATE_RULE_NAME && b.output_targets[0].ends_with("app.dd"))
		.expect("expected app.dd collate rule");
	let deps = app_collate.keyval_set.get("DEPS").unwrap();
	let trans_deps = app_collate.keyval_set.get("TRANSITIVE_DEPS").unwrap();
	assert!(deps.iter().any(|s| s.ends_with("b.cppm.json")), "DEPS={:?}", deps);
	assert!(!deps.iter().any(|s| s.ends_with("a.cppm.json")), "DEPS={:?}", deps);
	assert!(trans_deps.iter().any(|s| s.ends_with("a.cppm.json")), "TRANSITIVE_DEPS={:?}", trans_deps);
}
