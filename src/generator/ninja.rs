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
		let mut ret = String::new();
		ret += &format!("build {}", self.output_targets.join(" ").replace(':', "$:"),);
		if !self.implicit_outputs.is_empty() {
			ret += " |";
			ret += &format!(" {}", self.implicit_outputs.join(" ").replace(':', "$:"));
		}
		ret += &format!(": {} {}", self.rule_name, self.inputs.join(" ").replace(':', "$:"));
		if !self.implicit_inputs.is_empty() {
			ret += &format!(" | {}", self.implicit_inputs.join(" ").replace(':', "$:"));
		}
		if !self.order_only_inputs.is_empty() {
			ret += " ||";
			ret += &format!(" {}", self.order_only_inputs.join(" ").replace(':', "$:"));
		}
		ret += "\n";
		if let Some(dyndep) = &self.dyndep {
			ret += &format!("  dyndep = {}\n", dyndep);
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
const COMPILE_CPP_MOD_RULE_NAME: &str = "compile_cpp_module";
const COMPILE_CPP_OBJECT_RULE_NAME: &str = "compile_cpp_object";
const COMPILE_GCC_STD_MODULE_RULE_NAME: &str = "compile_gcc_std_module";

fn scan_cpp_deps(compiler: &dyn Compiler, cap: &CppModulesCapability, scan_deps: &[String]) -> NinjaRule {
	let mut command = cap.scan_deps_cmd(scan_deps, "$out");
	// command.extend(vec!["--format=p1689".to_owned(), "--".to_owned()]);
	// command.extend(compiler.cmd());
	command.extend(vec![
		"$DEFINES".to_owned(),
		"$INCLUDES".to_owned(),
		"$FLAGS".to_owned(),
		compiler.out_flag(),
		"$OBJ_OUT".to_owned(),
		"$COMPILE_FLAG".to_owned(),
		"$in".to_owned(),
		">".to_owned(),
		"$out".to_owned(),
	]);
	NinjaRule {
		name: SCAN_DEPS_RULE_NAME.to_owned(),
		command,
		description: Some("Scanning C++ module deps $in".to_owned()),
		..Default::default()
	}
}
fn collate_cpp_modules(_cap: &CppModulesCapability) -> NinjaRule {
	let command = vec![
		std::env::current_exe().unwrap().to_string_lossy().to_string(),
		"collate".to_owned(),
		"--dd-out".to_owned(),
		"$out".to_owned(),
		// "--modmap-out".to_owned(),
		// "$MODMAP".to_owned(),
		"--dep".to_owned(),
		"$DEPS".to_owned(),
		"$PROVIDED_MODULES".to_owned(),
		"$MODULE_FILE_FLAG".to_owned(),
		"--in".to_owned(),
		"$in".to_owned(),
	];
	NinjaRule {
		name: "collate_cpp_modules".to_owned(),
		command,
		description: Some("Collating C++ module deps".to_owned()),
		..Default::default()
	}
}
fn precompile_cpp_mod(compiler: &dyn Compiler, precompile_flag: String) -> NinjaRule {
	let mut command = compiler.cmd();
	command.extend(vec![
		"$DEFINES".to_owned(),
		"$INCLUDES".to_owned(),
		"$FLAGS".to_owned(),
		"@$MODULE_MAP".to_owned(),
	]);
	command.extend(compiler.depfile_flags("$out", "$DEP_FILE"));
	command.extend(vec![
		compiler.out_flag(),
		"$out".to_owned(),
		precompile_flag, // Replace with raw "--precompile"?
		"$in".to_string(),
	]);
	NinjaRule {
		name: PRECOMPILE_CPP_MOD_RULE_NAME.to_owned(),
		command,
		depfile: Some("$DEP_FILE".to_owned()),
		deps: Some(NinjaDeps::Gcc),
		description: Some("Compiling C++ object $out".to_owned()),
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
	command.extend(vec![
		"$FLAGS".to_owned(),
		"-fmodules".to_owned(),
		"-c".to_owned(),
		"--compile-std-module".to_owned(),
	]);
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
	dep: Vec<String>,
	provided_modules: Vec<(String, String)>,
	module_file_flag: Option<String>,
}

#[derive(Clone, Default)]
struct StdModuleProvider {
	mappings: Vec<(String, String)>,
	link_inputs: Vec<String>,
}

struct LinkArg {
	libs: Vec<String>,
	cpp20_deps: Vec<String>,
}

fn collate_build_vars(collate: &CollateArg, linked_cpp20_deps: &[String]) -> HashMap<String, Vec<String>> {
	let deps = deduplicate(
		collate
			.input
			.iter()
			.cloned()
			.chain(linked_cpp20_deps.iter().cloned())
			.collect(),
	);
	let provided_modules = collate
		.provided_modules
		.iter()
		.flat_map(|(logical_name, path)| vec!["--provided-module".to_owned(), format!("{}={}", logical_name, path)])
		.collect();
	let module_file_flag = collate
		.module_file_flag
		.as_ref()
		.map(|flag| vec!["--module-file-flag".to_owned(), flag.clone()])
		.unwrap_or_default();

	HashMap::from([
		("DEPS".to_owned(), deps),
		("PROVIDED_MODULES".to_owned(), provided_modules),
		("MODULE_FILE_FLAG".to_owned(), module_file_flag),
	])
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

	let source_data = SourceData { includes, defines };
	let out_name = output_path(build_dir, &lib.project().info.name, lib.output_name(), &target_platform.static_lib_ext);

	add_obj_sources(
		TargetType::Lib,
		&sources,
		generator_opts,
		lib.as_ref(),
		&out_name,
		&source_data,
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
	if !collate.input.is_empty() {
		for link in lib.link_private.iter().chain(lib.link_public.iter()) {
			ensure_link_target(link, generator_opts, state)?;
		}
		let get_deps = |ptr: &LinkPtr| -> &[String] { &state.link_targets.get(ptr).unwrap().cpp20_deps };
		let linked_cpp20_deps = lib
			.link_private
			.iter()
			.chain(lib.link_public.iter())
			.flat_map(|x| get_deps(x).iter().cloned())
			.collect::<Vec<_>>();
		state.build_lines.push(NinjaBuild {
			inputs: collate.input.clone(),
			implicit_inputs: deduplicate(linked_cpp20_deps.clone()),
			order_only_inputs: Vec::new(),
			output_targets: vec![out_name.clone() + ".dd"],
			implicit_outputs: collate.dep.iter().map(|x| x.to_owned() + ".modmap").collect(),
			dyndep: None,
			rule_name: COLLATE_RULE_NAME.to_owned(),
			keyval_set: collate_build_vars(&collate, &linked_cpp20_deps),
		});
	}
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
	state
		.link_targets
		.insert(LinkPtr::Static(lib.clone()), LinkArg { libs: output_targets.clone(), cpp20_deps: collate.input });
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

	let source_data = SourceData { includes, defines };

	let output = output_path(build_dir, &lib.project().info.name, lib.output_name(), "");

	add_obj_sources(
		TargetType::Lib,
		&sources,
		generator_opts,
		lib.as_ref(),
		&output,
		&source_data,
		state,
		&mut collate,
		&mut linker_inputs,
	)?;

	if !collate.input.is_empty() {
		log::info!("link_targets: {:?}", state.link_targets.keys().collect::<Vec<_>>());
		for link in lib.link_private.iter().chain(lib.link_public.iter()) {
			ensure_link_target(link, generator_opts, state)?;
		}
		let get_deps = |ptr: &LinkPtr| -> &[String] {
			log::warn!(" unwrap {:?}", ptr.name());
			&state.link_targets.get(ptr).unwrap().cpp20_deps
		};
		let linked_cpp20_deps = lib
			.link_private
			.iter()
			.chain(lib.link_public.iter())
			.flat_map(|x| get_deps(x).iter().cloned())
			.collect::<Vec<_>>();
		state.build_lines.push(NinjaBuild {
			inputs: collate.input.clone(),
			implicit_inputs: deduplicate(linked_cpp20_deps.clone()),
			order_only_inputs: Vec::new(),
			output_targets: vec![output + ".dd"],
			implicit_outputs: collate.dep.iter().map(|x| x.to_owned() + ".modmap").collect(),
			dyndep: None,
			rule_name: COLLATE_RULE_NAME.to_owned(),
			keyval_set: collate_build_vars(&collate, &linked_cpp20_deps),
		});
	}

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
	state
		.link_targets
		.insert(LinkPtr::Object(lib.clone()), LinkArg { libs: linker_inputs.clone(), cpp20_deps: collate.input });
	Ok(linker_inputs)
	// Omit phony rules for object libraries
}

fn add_interface_lib_target(
	lib: &Arc<InterfaceLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<(), String> {
	if is_std_target_name(lib.name()) {
		let provider = ensure_std_module_provider(generator_opts, state, None)?;
		state.link_targets.insert(
			LinkPtr::Interface(lib.clone()),
			LinkArg { libs: provider.link_inputs.clone(), cpp20_deps: Vec::new() },
		);
		return Ok(());
	}

	let mut link_arg = LinkArg { libs: Vec::new(), cpp20_deps: Vec::new() };
	for link in &lib.links {
		ensure_link_target(link, generator_opts, state)?;
		let link_target = match state.link_targets.get(link) {
			Some(x) => x,
			None => return Err(format!("Output target not found: {} ({})", link.name(), lib.name())),
		};
		// link_arg.libs: Interface libs don't have outputs - nothing to add to link_arg.libs
		link_arg.cpp20_deps.extend_from_slice(&link_target.cpp20_deps);
	}
	state.link_targets.insert(LinkPtr::Interface(lib.clone()), link_arg);
	Ok(())
}

fn add_shared_lib_target(
	lib: &Arc<SharedLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<(), String> {
	let GeneratorOpts {
		toolchain,
		build_dir,
		// profile,
		// global_opts,
		target_platform,
		star_context,
		..
	} = generator_opts;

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

	let source_data = SourceData { includes, defines };

	let runtime_artifact_path =
		output_path(build_dir, &lib.project().info.name, lib.output_name(), &target_platform.shared_lib_ext); // foo.dll
	let link_artifact_path =
		output_path(build_dir, &lib.project().info.name, lib.output_name(), &target_platform.shared_link_ext); // foo.lib
	let output_targets = if link_artifact_path != runtime_artifact_path {
		vec![runtime_artifact_path.clone(), link_artifact_path.clone()]
	} else {
		vec![runtime_artifact_path.clone()]
	};

	add_obj_sources(
		TargetType::Lib,
		&sources,
		generator_opts,
		lib.as_ref(),
		&runtime_artifact_path,
		&source_data,
		state,
		&mut collate,
		&mut linker_inputs,
	)?;

	if !collate.input.is_empty() {
		for link in lib.link_private.iter().chain(lib.link_public.iter()) {
			ensure_link_target(link, generator_opts, state)?;
		}
		let get_deps = |ptr: &LinkPtr| -> &[String] { &state.link_targets.get(ptr).unwrap().cpp20_deps };
		let linked_cpp20_deps = lib
			.link_private
			.iter()
			.chain(lib.link_public.iter())
			.flat_map(|x| get_deps(x).iter().cloned())
			.collect::<Vec<_>>();
		state.build_lines.push(NinjaBuild {
			inputs: collate.input.clone(),
			implicit_inputs: deduplicate(linked_cpp20_deps.clone()),
			order_only_inputs: Vec::new(),
			output_targets: vec![runtime_artifact_path.clone() + ".dd"],
			implicit_outputs: collate.dep.iter().map(|x| x.to_owned() + ".modmap").collect(),
			dyndep: None,
			rule_name: COLLATE_RULE_NAME.to_owned(),
			keyval_set: collate_build_vars(&collate, &linked_cpp20_deps),
		});
	}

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
	state.link_targets.insert(
		LinkPtr::Shared(lib.clone()),
		LinkArg {
			libs: vec![link_artifact_path.clone()],
			cpp20_deps: collate.input,
		},
	);
	state.build_lines.push(NinjaBuild {
		inputs: linker_inputs,
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets,
		implicit_outputs: Vec::new(),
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
		// profile,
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

	let mut defines = exe.internal_defines();
	defines.extend_from_slice(&generator_vars.defines);
	let source_data = SourceData { includes, defines };
	let mut linker_inputs = Vec::<String>::new();
	let mut collate = CollateArg::default();
	let out_name = output_path(build_dir, &exe.project().info.name, exe.name.as_ref(), &target_platform.exe_ext);

	add_obj_sources(
		TargetType::Exe,
		&exe.sources,
		generator_opts,
		exe.as_ref(),
		&out_name,
		&source_data,
		state,
		&mut collate,
		&mut linker_inputs,
	)?;

	log::debug!("Ninja::add_executable_target() collate.input:\n {:?}\n {:?}", collate.input, collate.dep);
	if !collate.input.is_empty() {
		for link in &exe.links {
			ensure_link_target(link, generator_opts, state)?;
		}
		let get_deps = |ptr: &LinkPtr| -> &[String] { &state.link_targets.get(ptr).unwrap().cpp20_deps };
		let linked_cpp20_deps = exe
			.links
			.iter()
			.flat_map(|x| get_deps(x).iter().cloned())
			.collect::<Vec<_>>();
		state.build_lines.push(NinjaBuild {
			inputs: collate.input.clone(),
			implicit_inputs: deduplicate(linked_cpp20_deps.clone()),
			order_only_inputs: Vec::new(),
			output_targets: vec![out_name.clone() + ".dd"],
			implicit_outputs: collate.dep.iter().map(|x| x.to_owned() + ".modmap").collect(),
			dyndep: None,
			rule_name: COLLATE_RULE_NAME.to_owned(),
			keyval_set: collate_build_vars(&collate, &linked_cpp20_deps),
		});
	}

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
	target: &dyn Target,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
	_collate_compile_opts: &[String],
	collate: &mut CollateArg,
) -> Result<(), String> {
	let requested_modules = target
		.internal_links()
		.iter()
		.filter_map(|link| std_logical_name_for_target(link.name()))
		.collect::<HashSet<_>>();
	if requested_modules.is_empty() {
		return Ok(());
	}

	let provider = ensure_std_module_provider(generator_opts, state, None)?;
	for (logical_name, path) in &provider.mappings {
		if requested_modules.contains(logical_name.as_str()) {
			collate.provided_modules.push((logical_name.clone(), path.clone()));
		}
	}
	Ok(())
}

fn ensure_std_module_provider(
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
	_compile_opts: Option<&[String]>,
) -> Result<StdModuleProvider, String> {
	if let Some(provider) = &state.std_modules {
		return Ok(provider.clone());
	}

	let provider = match get_cpp_compiler(&generator_opts.toolchain, "std module provider") {
		Ok(cpp_compiler) => {
			if let Some(cpp_modules_cap) = cpp_compiler.cpp_modules() {
				let scan_deps = get_scan_deps(&generator_opts.toolchain, "std module provider")?;
				ensure_cpp_module_rules(cpp_compiler, &cpp_modules_cap, scan_deps, state);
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
					None => return Err(format!("Compiler \"{}\" does not support std modules", cpp_compiler.id())),
				}
			} else {
				return Err(format!("Compiler \"{}\" does not support C++ modules", cpp_compiler.id()));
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
			"No scan_deps specified in toolchain. \"scan_deps\" is required to build C++ modules for \"{}\".",
			target_name
		)),
	}
}

fn target_uses_cpp_modules(sources: &Sources, target: &dyn Target, state: &NinjaGenerationState) -> bool {
	if !sources.cppm.is_empty() {
		return true;
	}
	target.internal_links().iter().any(|link| {
		is_std_target_name(link.name())
			|| state
				.link_targets
				.get(link)
				.is_some_and(|arg| !arg.cpp20_deps.is_empty())
	})
}

fn ensure_cpp_module_rules(
	compiler: &dyn Compiler,
	cap: &CppModulesCapability,
	scan_deps: &[String],
	state: &mut NinjaGenerationState,
) {
	if state.rules.scan_cpp_deps.is_none() {
		state.rules.scan_cpp_deps = Some(scan_cpp_deps(compiler, cap, scan_deps));
	}
	if state.rules.collate_cpp_modules.is_none() {
		state.rules.collate_cpp_modules = Some(collate_cpp_modules(cap));
	}
	if state.rules.compile_cpp_object.is_none() {
		state.rules.compile_cpp_object = Some(compile_cpp_object(compiler));
	}
	if let CppModuleBmiStrategy::Precompile { precompile_flag, .. } = &cap.bmi_strategy {
		if state.rules.precompile_cpp_mod.is_none() {
			state.rules.precompile_cpp_mod = Some(precompile_cpp_mod(compiler, precompile_flag.clone()));
		}
	}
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
		.ok_or_else(|| format!("Compiler \"{}\" does not provide libc++ module sources", cpp_compiler.id()))?;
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
	let (precompile_flag, module_file_flag, bmi_extension) = match &cpp_modules_cap.bmi_strategy {
		CppModuleBmiStrategy::Precompile { precompile_flag, module_file_flag, bmi_extension } => {
			(precompile_flag.as_str(), module_file_flag.as_str(), bmi_extension.as_str())
		}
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

	let source_data = SourceData { includes: sources.include_dirs, defines: Vec::new() };
	let std_archive = generator_opts
		.build_dir
		.join("std")
		.join("std.a")
		.to_string_lossy()
		.to_string();
	let std_dd = std_archive.clone() + ".dd";
	let mut scan_outputs = Vec::new();
	let mut object_outputs = Vec::new();
	let mut module_mappings = Vec::new();

	for (logical_name, source) in [(STD_MODULE_STD, std_cppm), (STD_MODULE_COMPAT, compat_cppm)] {
		let source_str = source.to_string_lossy().to_string();
		let output_base = output_subfolder_path(&generator_opts.build_dir, "std", "std", &source_str, "");
		let json = output_base.clone() + ".json";
		let pcm = output_base + bmi_extension;
		let obj = pcm.clone() + &generator_opts.target_platform.obj_ext;
		let modmap = pcm.clone() + ".modmap";
		ensure_parent_dirs([&json, &pcm, &obj, &modmap, &std_dd, &std_archive])?;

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
				("INCLUDES".to_owned(), include_flags(&source_data.includes)),
				("OBJ_OUT".to_owned(), vec![pcm.clone()]),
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
				("INCLUDES".to_owned(), include_flags(&source_data.includes)),
				("DEP_FILE".to_owned(), vec![pcm.clone() + ".d"]),
				("MODULE_MAP".to_owned(), vec![modmap.clone()]),
			]),
		});
		state.build_lines.push(NinjaBuild {
			inputs: vec![pcm.clone()],
			implicit_inputs: Vec::new(),
			order_only_inputs: Vec::new(),
			output_targets: vec![obj.clone()],
			implicit_outputs: Vec::new(),
			dyndep: None,
			rule_name: COMPILE_CPP_OBJECT_RULE_NAME.to_owned(),
			keyval_set: HashMap::from([
				("DEFINES".to_string(), transform_defines(&source_data.defines)),
				("FLAGS".to_string(), compile_opts.clone()),
				("INCLUDES".to_owned(), include_flags(&source_data.includes)),
				("DEP_FILE".to_owned(), vec![obj.clone() + ".d"]),
				("MODULE_MAP".to_owned(), vec!["@".to_owned() + &modmap]),
			]),
		});
		scan_outputs.push(json);
		object_outputs.push(obj);
		module_mappings.push((logical_name.to_owned(), pcm));
	}

	let modmap_outputs = module_mappings
		.iter()
		.map(|(_, path)| path.clone() + ".modmap")
		.collect::<Vec<_>>();
	state.build_lines.push(NinjaBuild {
		inputs: scan_outputs.clone(),
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![std_dd],
		implicit_outputs: modmap_outputs,
		dyndep: None,
		rule_name: COLLATE_RULE_NAME.to_owned(),
		keyval_set: collate_build_vars(
			&CollateArg {
				input: scan_outputs,
				dep: module_mappings.iter().map(|(_, path)| path.clone()).collect(),
				provided_modules: Vec::new(),
				module_file_flag: Some(module_file_flag.to_owned()),
			},
			&[],
		),
	});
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
	let std_archive = std_build_dir.join("std").join("std.a");
	let std_gcm_str = std_gcm.to_string_lossy().to_string();
	let compat_gcm_str = compat_gcm.to_string_lossy().to_string();
	let std_o_str = std_o.to_string_lossy().to_string();
	let compat_o_str = compat_o.to_string_lossy().to_string();
	let std_archive_str = std_archive.to_string_lossy().to_string();
	ensure_parent_dirs([
		&std_gcm_str,
		&compat_gcm_str,
		&std_o_str,
		&compat_o_str,
		&std_archive_str,
	])?;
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

fn include_flags(includes: &[PathBuf]) -> Vec<String> {
	includes
		.iter()
		.map(|x| "-I".to_owned() + x.to_string_lossy().trim_start_matches(r"\\?\"))
		.collect()
}

fn gcc_gcm_cache_output(build_dir: &Path, src_name: &str) -> Option<String> {
	Path::new(src_name).file_stem().map(|name| {
		build_dir
			.join("gcm.cache")
			.join(name)
			.with_extension("gcm")
			.to_string_lossy()
			.to_string()
	})
}

fn ensure_parent_dirs<'a>(paths: impl IntoIterator<Item = &'a String>) -> Result<(), String> {
	for path in paths {
		if let Some(parent) = Path::new(path).parent() {
			std::fs::create_dir_all(parent)
				.map_err(|e| format!("Error creating directory for \"{}\": {}", parent.display(), e))?;
		}
	}
	Ok(())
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

		for link in &target.internal_links() {
			ensure_link_target(link, generator_opts, state)?;
		}

		if target_uses_cpp_modules(sources, target, state) {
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
			ensure_cpp_module_rules(cpp_compiler, &cpp_modules_cap, scan_deps, state);
			if let Some(modules_flag) = &cpp_modules_cap.modules_flag {
				cpp_compile_opts.extend(modules_flag.iter().cloned());
			}
			let mut cpp_module_compile_opts = cpp_compile_opts.clone();
			if cpp_compiler.id() == "gcc"
				&& !cpp_module_compile_opts
					.iter()
					.any(|flag| flag == "-fdeps-format=p1689r5")
			{
				cpp_module_compile_opts.push("-fdeps-format=p1689r5".to_owned());
			}
			if let CppModuleBmiStrategy::Precompile { module_file_flag, .. } = &cpp_modules_cap.bmi_strategy {
				collate.module_file_flag.get_or_insert_with(|| module_file_flag.clone());
			}

			add_std_provider_mappings_for_target(target, generator_opts, state, &cpp_compile_opts, collate)?;

			for src in &sources.cppm {
				match &cpp_modules_cap.bmi_strategy {
					CppModuleBmiStrategy::Precompile { precompile_flag, bmi_extension, .. } => {
						state.build_lines.push(add_scan_deps_source(
							target,
							build_dir,
							src,
							&source_data,
							precompile_flag.clone(),
							bmi_extension.as_str(),
							cpp_compile_opts.clone(),
							collate,
						));
						let precompile = add_precompile_source(
							target,
							target_output,
							build_dir,
							src,
							&source_data,
							bmi_extension,
							cpp_module_compile_opts.clone(),
						);
						let mut precomp_objs = Vec::new();
						for bmi in &precompile.output_targets {
							precomp_objs.push(add_bmi_source(
								target,
								build_dir,
								&(src.name.clone() + bmi_extension.as_str()),
								&PathBuf::from(bmi),
								&source_data,
								&target_platform.obj_ext,
								cpp_module_compile_opts.clone(),
								linker_inputs,
							));
						}
						state.build_lines.push(precompile);
						state.build_lines.extend(precomp_objs);
					}
					CppModuleBmiStrategy::CompilerCache { bmi_extension } => {
						state.build_lines.push(add_scan_deps_source(
							target,
							build_dir,
							src,
							&source_data,
							"-c".to_owned(),
							&target_platform.obj_ext,
							cpp_compile_opts.clone(),
							collate,
						));
						state.build_lines.push(add_cpp_mod_source(
							target,
							target_output,
							build_dir,
							&src.name,
							&src.full,
							&source_data,
							&target_platform.obj_ext,
							Some(bmi_extension.as_str()),
							cpp_module_compile_opts.clone(),
							false,
							gcc_gcm_cache_output(build_dir, &src.name),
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
					&source_data,
					"-c".to_owned(),
					&target_platform.obj_ext,
					cpp_compile_opts.clone(),
					collate,
				));
				state.build_lines.push(add_cpp_mod_source(
					target,
					target_output,
					build_dir,
					&src.name,
					&src.full,
					&source_data,
					&target_platform.obj_ext,
					None,
					cpp_module_compile_opts.clone(),
					use_module_map,
					None,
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
	// input: String,
	source_data: &SourceData,
	compile_flag: String,
	obj_ext: &str,
	compile_options: Vec<String>,
	collate: &mut CollateArg,
	// collate_dep: &mut Vec<String>,
) -> NinjaBuild {
	log::debug!("Ninja::add_scan_deps_source() {}", src.name);
	let output_path = output_subfolder_path(build_dir, &target.project().info.name, &target.name(), &src.name, "");
	let obj_out = output_path.clone() + obj_ext;
	let output_target = output_path.clone() + ".json";
	collate.input.push(output_target.clone());
	collate.dep.push(obj_out.clone());
	NinjaBuild {
		inputs: vec![input_path(&src.full, &target.project().info.path)],
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![output_target],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name: SCAN_DEPS_RULE_NAME.to_owned(),
		keyval_set: HashMap::from([
			("DEFINES".to_string(), transform_defines(&source_data.defines)),
			("FLAGS".to_string(), compile_options),
			(
				"INCLUDES".to_owned(),
				source_data
					.includes
					.iter()
					.map(|x| "-I".to_owned() + x.to_string_lossy().trim_start_matches(r"\\?\"))
					.collect(),
			),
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
		output_subfolder_path(build_dir, &target.project().info.name, &target.name(), &src.name, bmi_extension);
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
			(
				"INCLUDES".to_owned(),
				source_data
					.includes
					.iter()
					.map(|x| "-I".to_owned() + x.to_string_lossy().trim_start_matches(r"\\?\"))
					.collect(),
			),
			("DEP_FILE".to_owned(), vec![output_path + ".d"]),
			("MODULE_MAP".to_owned(), vec![modmap_file]),
		]),
	}
}

fn add_bmi_source(
	target: &dyn Target,
	build_dir: &Path,
	src_name: &str,
	src_full: &Path,
	source_data: &SourceData,
	obj_ext: &str,
	compile_options: Vec<String>,
	linker_inputs: &mut Vec<String>,
) -> NinjaBuild {
	log::debug!("Ninja::add_bmi_source() {}", src_name);
	let output_base = output_subfolder_path(build_dir, &target.project().info.name, &target.name(), &src_name, "");
	let modmap_file = output_base.clone() + ".modmap";
	let output_target_path = output_base + obj_ext;
	linker_inputs.push(output_target_path.clone());
	NinjaBuild {
		inputs: vec![input_path(src_full, &target.project().info.path)],
		implicit_inputs: vec![],
		order_only_inputs: Vec::new(),
		output_targets: vec![output_target_path.clone()],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name: COMPILE_CPP_OBJECT_RULE_NAME.to_owned(),
		keyval_set: HashMap::from([
			("DEFINES".to_string(), transform_defines(&source_data.defines)),
			("FLAGS".to_string(), compile_options),
			(
				"INCLUDES".to_owned(),
				source_data
					.includes
					.iter()
					.map(|x| "-I".to_owned() + x.to_string_lossy().trim_start_matches(r"\\?\"))
					.collect(),
			),
			("DEP_FILE".to_owned(), vec![output_target_path + ".d"]),
			("MODULE_MAP".to_owned(), vec!["@".to_owned() + &modmap_file]),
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
	bmi_ext: Option<&str>,
	compile_options: Vec<String>,
	use_module_map: bool,
	bmi_output_override: Option<String>,
	linker_inputs: &mut Vec<String>,
) -> NinjaBuild {
	log::debug!("Ninja::add_cpp_mod_source() {}", src_name);
	let output_base = output_subfolder_path(build_dir, &target.project().info.name, &target.name(), &src_name, "");
	let obj_out = output_base.clone() + obj_ext;
	let modmap_file = obj_out.clone() + ".modmap";
	let dyndep_file = target_output.to_owned() + ".dd";
	linker_inputs.push(obj_out.clone());
	NinjaBuild {
		inputs: vec![input_path(src_full, &target.project().info.path)],
		implicit_inputs: vec![modmap_file.clone()],
		order_only_inputs: vec![dyndep_file.clone()],
		output_targets: vec![obj_out.clone()],
		implicit_outputs: if let Some(bmi_output) = bmi_output_override {
			vec![bmi_output]
		} else if let Some(bmi) = bmi_ext {
			vec![output_base + bmi]
		} else {
			Vec::new()
		},
		dyndep: Some(dyndep_file),
		rule_name: COMPILE_CPP_OBJECT_RULE_NAME.to_owned(),
		keyval_set: HashMap::from([
			("DEFINES".to_string(), transform_defines(&source_data.defines)),
			("FLAGS".to_string(), compile_options),
			(
				"INCLUDES".to_owned(),
				source_data
					.includes
					.iter()
					.map(|x| "-I".to_owned() + x.to_string_lossy().trim_start_matches(r"\\?\"))
					.collect(),
			),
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
			(
				"INCLUDES".to_owned(),
				source_data
					.includes
					.iter()
					.map(|x| "-I".to_owned() + x.to_string_lossy().trim_start_matches(r"\\?\"))
					.collect(),
			),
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
