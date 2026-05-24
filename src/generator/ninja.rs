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
			CppModulesCapability,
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

fn scan_cpp_deps(compiler: &dyn Compiler, cap: &CppModulesCapability) -> NinjaRule {
	let mut command = cap.scan_deps_cmd("$out");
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
fn collate_cpp_modules(cap: &CppModulesCapability) -> NinjaRule {
	let command = vec![
		std::env::current_exe().unwrap().to_string_lossy().to_string(),
		"collate".to_owned(),
		"--dd-out".to_owned(),
		"$out".to_owned(),
		// "--modmap-out".to_owned(),
		// "$MODMAP".to_owned(),
		"--dep".to_owned(),
		"$DEPS".to_owned(),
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
		let mut rules = NinjaRules::default();
		let mut build_lines = Vec::new();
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
		let mut link_targets = HashMap::new();
		Ninja::generate_inner(&project, &generator_opts, &mut rules, &mut build_lines, &mut link_targets)?;
		let mut rules_str = String::new();
		if let Some(c) = rules.scan_cpp_deps {
			rules_str += &c.as_string();
		}
		if let Some(c) = rules.collate_cpp_modules {
			rules_str += &c.as_string();
		}
		if let Some(c) = rules.precompile_cpp_mod {
			rules_str += &c.as_string();
		}
		if let Some(c) = rules.compile_c_object {
			rules_str += &c.as_string();
		}
		if let Some(c) = rules.compile_cpp_object {
			rules_str += &c.as_string();
		}
		if let Some(c) = rules.assemble_nasm_object {
			rules_str += &c.as_string();
		}
		if let Some(c) = rules.link_static_lib {
			rules_str += &c.as_string();
		}
		if let Some(c) = rules.link_shared {
			rules_str += &c.as_string();
		}
		if let Some(c) = rules.link_exe {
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
		for line in build_lines {
			if let Err(e) = f.write_all(line.as_string().as_bytes()) {
				return Err(format!("Error writing to build.ninja: {}", e));
			}
		}
		Ok(())
	}

	fn generate_inner(
		project: &Arc<Project>,
		generator_opts: &GeneratorOpts,
		rules: &mut NinjaRules,
		build_lines: &mut Vec<NinjaBuild>,
		link_targets: &mut HashMap<LinkPtr, LinkArg>,
	) -> Result<(), String> {
		log::debug!("Ninja::generate_inner() build_dir: {}", generator_opts.build_dir.display());

		for subproject in &project.dependencies {
			Ninja::generate_inner(subproject, generator_opts, rules, build_lines, link_targets)?;
		}

		for lib in &project.link_targets {
			match lib {
				LinkPtr::Static(lib) => {
					if !link_targets.contains_key(&LinkPtr::Static(lib.clone())) {
						add_static_lib_target(lib, generator_opts, rules, build_lines, link_targets)?;
					}
				}
				LinkPtr::Object(lib) => {
					if !link_targets.contains_key(&LinkPtr::Object(lib.clone())) {
						add_object_lib_target(lib, generator_opts, rules, build_lines, link_targets)?;
					}
				}
				LinkPtr::Interface(lib) => {
					if !link_targets.contains_key(&LinkPtr::Interface(lib.clone())) {
						add_interface_lib_target(lib, link_targets)?;
					}
				}
				LinkPtr::Shared(lib) => {
					add_shared_lib_target(lib, generator_opts, rules, build_lines, link_targets)?;
				}
			}
		}

		for exe in &project.executables {
			add_executable_target(exe, generator_opts, rules, build_lines, link_targets)?;
		}
		Ok(())
	}
}

struct CollateArg {
	input: Vec<String>,
	dep: Vec<String>,
}

struct LinkArg {
	libs: Vec<String>,
	cpp20_deps: Vec<String>,
}

fn add_static_lib_target(
	lib: &Arc<StaticLibrary>,
	generator_opts: &GeneratorOpts,
	rules: &mut NinjaRules,
	build_lines: &mut Vec<NinjaBuild>,
	link_targets: &mut HashMap<LinkPtr, LinkArg>,
) -> Result<Vec<String>, String> {
	let GeneratorOpts { toolchain, build_dir, target_platform, star_context, .. } = generator_opts;
	let mut collate = CollateArg { input: Vec::new(), dep: Vec::new() };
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
		rules,
		build_lines,
		&mut collate,
		&mut linker_inputs,
	)?;

	let output_targets = vec![out_name.clone()];
	let rule_name = match &rules.link_static_lib {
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
			rules.link_static_lib = Some(link_static_lib_rule);
			rule_name
		}
	};
	if !collate.input.is_empty() {
		let get_deps = |ptr: &LinkPtr| -> &[String] { &link_targets.get(ptr).unwrap().cpp20_deps };
		build_lines.push(NinjaBuild {
			inputs: collate.input.clone(),
			implicit_inputs: Vec::new(),
			order_only_inputs: Vec::new(),
			output_targets: vec![out_name.clone() + ".dd"],
			implicit_outputs: collate.dep.iter().map(|x| x.to_owned() + ".modmap").collect(),
			dyndep: None,
			rule_name: COLLATE_RULE_NAME.to_owned(),
			keyval_set: HashMap::from([(
				"DEPS".to_owned(),
				collate
					.input
					.iter()
					.cloned()
					.chain(
						lib.link_private
							.iter()
							.chain(lib.link_public.iter())
							.flat_map(|x| get_deps(x).iter().cloned()),
					)
					.collect(),
			)]),
		});
	}
	let link_flags = Vec::new();
	build_lines.push(NinjaBuild {
		inputs: linker_inputs,
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: output_targets.clone(),
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name,
		keyval_set: HashMap::from([("LINK_FLAGS".to_string(), link_flags)]),
	});
	build_lines.push(NinjaBuild {
		inputs: vec![out_name],
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![lib.name.clone()],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name: "phony".to_owned(),
		keyval_set: HashMap::new(),
	});
	link_targets
		.insert(LinkPtr::Static(lib.clone()), LinkArg { libs: output_targets.clone(), cpp20_deps: collate.input });
	Ok(output_targets)
}

fn add_object_lib_target(
	lib: &Arc<ObjectLibrary>,
	generator_opts: &GeneratorOpts,
	rules: &mut NinjaRules,
	build_lines: &mut Vec<NinjaBuild>,
	link_targets: &mut HashMap<LinkPtr, LinkArg>,
) -> Result<Vec<String>, String> {
	let GeneratorOpts { build_dir, target_platform, star_context, .. } = generator_opts;
	let mut collate = CollateArg { input: Vec::new(), dep: Vec::new() };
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
		rules,
		build_lines,
		&mut collate,
		&mut linker_inputs,
	)?;

	if !collate.input.is_empty() {
		log::info!("link_targets: {:?}", link_targets.keys().collect::<Vec<_>>());
		let get_deps = |ptr: &LinkPtr| -> &[String] {
			log::warn!(" unwrap {:?}", ptr.name());
			&link_targets.get(ptr).unwrap().cpp20_deps
		};
		build_lines.push(NinjaBuild {
			inputs: collate.input.clone(),
			implicit_inputs: Vec::new(),
			order_only_inputs: Vec::new(),
			output_targets: vec![output + ".dd"],
			implicit_outputs: collate.dep.iter().map(|x| x.to_owned() + ".modmap").collect(),
			dyndep: None,
			rule_name: COLLATE_RULE_NAME.to_owned(),
			keyval_set: HashMap::from([(
				"DEPS".to_owned(),
				collate
					.input
					.iter()
					.cloned()
					.chain(
						lib.link_private
							.iter()
							.chain(lib.link_public.iter())
							.flat_map(|x| get_deps(x).iter().cloned()),
					)
					.collect(),
			)]),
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
	link_targets
		.insert(LinkPtr::Object(lib.clone()), LinkArg { libs: linker_inputs.clone(), cpp20_deps: collate.input });
	Ok(linker_inputs)
	// Omit phony rules for object libraries
}

fn add_interface_lib_target(
	lib: &Arc<InterfaceLibrary>,
	link_targets: &mut HashMap<LinkPtr, LinkArg>,
) -> Result<(), String> {
	let mut link_arg = LinkArg { libs: Vec::new(), cpp20_deps: Vec::new() };
	for link in &lib.links {
		let link_target = match link_targets.get(link) {
			Some(x) => x,
			None => return Err(format!("Output target not found: {} ({})", link.name(), lib.name())),
		};
		// link_arg.libs: Interface libs don't have outputs - nothing to add to link_arg.libs
		link_arg.cpp20_deps.extend_from_slice(&link_target.cpp20_deps);
	}
	link_targets.insert(LinkPtr::Interface(lib.clone()), link_arg);
	Ok(())
}

fn add_shared_lib_target(
	lib: &Arc<SharedLibrary>,
	generator_opts: &GeneratorOpts,
	rules: &mut NinjaRules,
	build_lines: &mut Vec<NinjaBuild>,
	link_targets: &mut HashMap<LinkPtr, LinkArg>,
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
	let mut collate = CollateArg { input: Vec::new(), dep: Vec::new() };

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
		rules,
		build_lines,
		&mut collate,
		&mut linker_inputs,
	)?;

	if !collate.input.is_empty() {
		let get_deps = |ptr: &LinkPtr| -> &[String] { &link_targets.get(ptr).unwrap().cpp20_deps };
		build_lines.push(NinjaBuild {
			inputs: collate.input.clone(),
			implicit_inputs: Vec::new(),
			order_only_inputs: Vec::new(),
			output_targets: vec![runtime_artifact_path.clone() + ".dd"],
			implicit_outputs: collate.dep.iter().map(|x| x.to_owned() + ".modmap").collect(),
			dyndep: None,
			rule_name: COLLATE_RULE_NAME.to_owned(),
			keyval_set: HashMap::from([(
				"DEPS".to_owned(),
				collate
					.input
					.iter()
					.cloned()
					.chain(
						lib.link_private
							.iter()
							.chain(lib.link_public.iter())
							.flat_map(|x| get_deps(x).iter().cloned()),
					)
					.collect(),
			)]),
		});
	}

	for link in &lib.internal_links() {
		let link_outputs = match link_targets.get(link) {
			Some(x) => &x.libs,
			None => return Err(format!("Output target not found: {} ({})", link.name(), lib.name())),
		};
		linker_inputs.extend_from_slice(link_outputs);
	}
	// Prevent the same lib from being added to the command more than once.
	let linker_inputs = deduplicate(linker_inputs);
	let rule_name = match &rules.link_shared {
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
			rules.link_shared = Some(link_rule);
			rule_name
		}
	};
	let mut link_flags = Vec::new();
	link_flags.extend(lib.internal_link_flags());
	if let Some(soname_flag) = target_platform.shared_runtime_identity_flags(lib.output_name()) {
		link_flags.push(soname_flag);
	}
	link_targets.insert(
		LinkPtr::Shared(lib.clone()),
		LinkArg {
			libs: vec![link_artifact_path.clone()],
			cpp20_deps: collate.input,
		},
	);
	build_lines.push(NinjaBuild {
		inputs: linker_inputs,
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets,
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name,
		keyval_set: HashMap::from([("LINK_FLAGS".to_string(), link_flags)]),
	});
	build_lines.push(NinjaBuild {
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
	rules: &mut NinjaRules,
	build_lines: &mut Vec<NinjaBuild>,
	link_targets: &mut HashMap<LinkPtr, LinkArg>,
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
	let mut collate = CollateArg { input: Vec::new(), dep: Vec::new() };
	let out_name = output_path(build_dir, &exe.project().info.name, exe.name.as_ref(), &target_platform.exe_ext);

	add_obj_sources(
		TargetType::Exe,
		&exe.sources,
		generator_opts,
		exe.as_ref(),
		&out_name,
		&source_data,
		rules,
		build_lines,
		&mut collate,
		&mut linker_inputs,
	)?;

	log::debug!("Ninja::add_executable_target() collate.input:\n {:?}\n {:?}", collate.input, collate.dep);
	if !collate.input.is_empty() {
		let get_deps = |ptr: &LinkPtr| -> &[String] { &link_targets.get(ptr).unwrap().cpp20_deps };
		build_lines.push(NinjaBuild {
			inputs: collate.input.clone(),
			implicit_inputs: Vec::new(),
			order_only_inputs: Vec::new(),
			output_targets: vec![out_name.clone() + ".dd"],
			implicit_outputs: collate.dep.into_iter().map(|x| x.to_owned() + ".modmap").collect(),
			dyndep: None,
			rule_name: COLLATE_RULE_NAME.to_owned(),
			keyval_set: HashMap::from([(
				"DEPS".to_owned(),
				collate
					.input
					.iter()
					.cloned()
					.chain(exe.links.iter().flat_map(|x| get_deps(x).iter().cloned()))
					.collect(),
			)]),
		});
	}

	let mut rpaths = IndexSet::new();
	for link in &exe.links {
		let link_outputs = match link_targets.get(link) {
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
			let link_outputs = match link_targets.get(translink) {
				Some(x) => &x.libs,
				None => return Err(format!("Transitive output target not found: {} ({})", translink.name(), exe.name)),
			};
			linker_inputs.extend_from_slice(link_outputs);
		}
	}
	// Prevent the same lib from being added to the command more than once.
	let linker_inputs = deduplicate(linker_inputs);
	let rule_name = match &rules.link_exe {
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
			rules.link_exe = Some(exe_link_rule);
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
	build_lines.push(NinjaBuild {
		inputs: linker_inputs,
		implicit_inputs: Vec::new(),
		order_only_inputs: Vec::new(),
		output_targets: vec![out_name.clone()],
		implicit_outputs: Vec::new(),
		dyndep: None,
		rule_name,
		keyval_set: HashMap::from([("LINK_FLAGS".to_string(), link_flags)]),
	});
	build_lines.push(NinjaBuild {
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
	rules: &mut NinjaRules,
	build_lines: &mut Vec<NinjaBuild>,
	collate: &mut CollateArg,
	linker_inputs: &mut Vec<String>,
) -> Result<(), String> {
	let GeneratorOpts {
		toolchain, build_dir, profile, global_opts, target_platform, ..
	} = generator_opts;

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
			build_lines.push(add_obj_source(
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
		let rule_compile_cpp = if let Some(rule) = &rules.compile_cpp_object {
			rule
		} else {
			rules.compile_cpp_object = Some(compile_cpp_object(cpp_compiler));
			rules.compile_cpp_object.as_ref().unwrap()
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

		let cpp_modules_cap = cpp_compiler.cpp_modules();
		if let Some(cpp_modules_cap) = cpp_modules_cap {
			if rules.scan_cpp_deps.is_none() {
				rules.scan_cpp_deps = Some(scan_cpp_deps(cpp_compiler, &cpp_modules_cap));
			}
			if rules.collate_cpp_modules.is_none() {
				rules.collate_cpp_modules = Some(collate_cpp_modules(&cpp_modules_cap));
			}
			if rules.precompile_cpp_mod.is_none() {
				if let Some(precompile_flag) = &cpp_modules_cap.precompile_flag {
					rules.precompile_cpp_mod = Some(precompile_cpp_mod(cpp_compiler, precompile_flag.clone()));
				}
			}
			if let Some(modules_flag) = &cpp_modules_cap.modules_flag {
				cpp_compile_opts.extend(modules_flag.iter().cloned());
			}

			for src in &sources.cppm {
				build_lines.push(add_scan_deps_source(
					target,
					build_dir,
					src,
					&source_data,
					cpp_modules_cap.precompile_flag.as_deref().unwrap_or("-c").to_owned(),
					if cpp_modules_cap.precompile_flag.is_some() {
						&cpp_modules_cap.bmi_extension
					} else {
						&target_platform.obj_ext
					},
					cpp_compile_opts.clone(),
					collate,
				));
				if cpp_modules_cap.precompile_flag.is_some() {
					let precompile = add_precompile_source(
						target,
						target_output,
						build_dir,
						src,
						&source_data,
						&cpp_modules_cap.bmi_extension,
						cpp_compile_opts.clone(),
					);
					let mut precomp_objs = Vec::new();
					for bmi in &precompile.output_targets {
						precomp_objs.push(add_bmi_source(
							target,
							build_dir,
							&(src.name.clone() + &cpp_modules_cap.bmi_extension),
							&PathBuf::from(bmi),
							&source_data,
							&target_platform.obj_ext,
							cpp_compile_opts.clone(),
							linker_inputs,
						));
					}
					build_lines.push(precompile);
					build_lines.extend(precomp_objs);
				} else {
					build_lines.push(add_cpp_mod_source(
						target,
						target_output,
						build_dir,
						&src.name,
						&src.full,
						&source_data,
						&target_platform.obj_ext,
						Some(&cpp_modules_cap.bmi_extension),
						cpp_compile_opts.clone(),
						linker_inputs,
					));
				}
			}
			for src in &sources.cpp {
				build_lines.push(add_scan_deps_source(
					target,
					build_dir,
					src,
					&source_data,
					"-c".to_owned(),
					&target_platform.obj_ext,
					cpp_compile_opts.clone(),
					collate,
				));
				build_lines.push(add_cpp_mod_source(
					target,
					target_output,
					build_dir,
					&src.name,
					&src.full,
					&source_data,
					&target_platform.obj_ext,
					None,
					cpp_compile_opts.clone(),
					linker_inputs,
				));
			}
		} else if !sources.cppm.is_empty() {
			return Err(format!("C++ modules are present but not supported by the compiler: {}", cpp_compiler.id()));
		} else {
			for src in &sources.cpp {
				build_lines.push(add_obj_source(
					input_path(&src.full, &target.project().info.path),
					source_data,
					output_subfolder_path(
						build_dir,
						&target.project().info.name,
						target.name(),
						&src.name,
						&target_platform.obj_ext,
					),
					rule_compile_cpp.name.clone(),
					cpp_compile_opts.clone(),
					linker_inputs,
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
			build_lines.push(add_obj_source(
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
		implicit_outputs: if let Some(bmi) = bmi_ext {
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
			("MODULE_MAP".to_owned(), vec!["@".to_owned() + &modmap_file]),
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
	let mut rules = NinjaRules::default();
	let mut build_lines = Vec::new();
	let generator_opts = GeneratorOpts {
		build_dir: PathBuf::from("build"),
		profile,
		global_opts,
		target_platform,
		toolchain,
		star_context: StarContext { c_compiler: None, cpp_compiler: None },
	};
	let mut link_targets = HashMap::new();
	let result = Ninja::generate_inner(&project, &generator_opts, &mut rules, &mut build_lines, &mut link_targets);

	assert!(result.is_ok(), "{}", result.unwrap_err());

	assert_eq!(build_lines.len(), 6);

	let add_cpp_path = PathBuf::from(".").join("add.cpp").to_string_lossy().to_string();
	let add_cpp_rules = build_lines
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
	let main_cpp_rules = build_lines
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
	let main_exe_rules = build_lines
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
