use core::default::Default;
use std::{
	collections::{HashMap, HashSet},
	hash::Hash,
	io::Write,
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
		},
	},
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct NinjaPath(String);

impl NinjaPath {
	pub(crate) fn new(path: &str) -> Result<Self, String> {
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

fn scan_cpp_deps(compiler: &dyn Compiler, cap: &CppModulesCapability, scan_deps: &[String]) -> NinjaRule {
	let command = match &cap.scan_deps {
		ScanDeps::External { driver_args, output_flag } => {
			let mut cmd = Vec::new();
			cmd.extend(scan_deps.iter().map(|arg| quote_rule_arg(arg)));
			cmd.extend(driver_args.iter().cloned());
			cmd.push(output_flag.clone());
			cmd.push("$out".to_owned());
			cmd.push("--".to_owned());
			cmd.extend(compiler.cmd().into_iter().map(|arg| quote_rule_arg(&arg)));
			cmd.extend(["$DEFINES".to_owned(), "$INCLUDES".to_owned(), "$FLAGS".to_owned()]);
			cmd.extend(compiler.depfile_flags("$out", "$out.d"));
			cmd.extend([
				"$LANG_FLAG".to_owned(),
				compiler.out_flag(),
				"$OBJ_OUT".to_owned(),
				"$COMPILE_FLAG".to_owned(),
				"$in".to_owned(),
			]);
			cmd
		}
	};
	NinjaRule {
		name: SCAN_DEPS_RULE_NAME.to_owned(),
		command,
		depfile: Some("$out.d".to_owned()),
		deps: Some(NinjaDeps::Gcc),
		description: Some("Scanning C++ module deps $in".to_owned()),
		..Default::default()
	}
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
		"$MODULE_FILE_FLAG".to_owned(),
		"$MODULE_IN".to_owned(),
		"$CPP_IN".to_owned(),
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
	let mut command: Vec<String> = compiler.cmd().into_iter().map(|arg| quote_rule_arg(&arg)).collect();
	command.extend(vec![
		"$DEFINES".to_owned(),
		"$INCLUDES".to_owned(),
		"$FLAGS".to_owned(),
		"$MODULE_MAP".to_owned(),
	]);
	command.extend(compiler.depfile_flags("$out", "$out.d"));
	command.extend(vec![compiler.out_flag(), "$out".to_owned(), precompile_flag]);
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
fn compile_cpp_bmi_object(compiler: &dyn Compiler, bmi_obj_flags: Vec<String>) -> NinjaRule {
	let mut command: Vec<String> = compiler.cmd().into_iter().map(|arg| quote_rule_arg(&arg)).collect();
	// Lowering a .pcm to .o skips preprocessing, so omit preprocessor and depfile flags.
	command.extend(vec!["$FLAGS".to_owned(), "$MODULE_MAP".to_owned()]);
	command.extend(bmi_obj_flags);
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
	command.extend(compiler.depfile_flags("$out", "$out.d"));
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
	command.extend(compiler.depfile_flags("$out", "$out.d"));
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
	command.extend(assembler.depfile_flags("$out", "$out.d"));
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

#[derive(Default)]
struct CollateArg {
	module_inputs: Vec<NinjaPath>,
	cpp_inputs: Vec<NinjaPath>,
	modmap_targets: Vec<NinjaPath>,
	module_file_flag: Option<String>,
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
	let mut direct_dep_scans = Vec::new();
	let mut all_transitive_dep_scans = Vec::new();

	for link in &direct_links {
		let arg = ensure_link_target(link, generator_opts, state)?;
		direct_dep_scans.extend(arg.public_cpp20_deps.iter().cloned());
		all_transitive_dep_scans.extend(arg.transitive_cpp20_deps.iter().cloned());
	}

	let direct_dep_scans = deduplicate(direct_dep_scans);
	let direct_dep_set = direct_dep_scans.iter().cloned().collect::<HashSet<_>>();
	let transitive_dep_scans = deduplicate(
		all_transitive_dep_scans
			.into_iter()
			.filter(|dep| !direct_dep_set.contains(dep))
			.collect(),
	);

	Ok(TargetModuleDeps { direct_dep_scans, transitive_dep_scans })
}

fn build_link_arg(
	libs: Vec<NinjaPath>,
	own_module_scans: &[NinjaPath],
	link_public: &[LinkPtr],
	link_private: &[LinkPtr],
	state: &NinjaGenerationState,
) -> LinkArg {
	let mut public_cpp20_deps = own_module_scans.to_vec();
	for link in link_public {
		let arg = &state.link_targets[link];
		public_cpp20_deps.extend(arg.public_cpp20_deps.iter().cloned());
	}
	let public_cpp20_deps = deduplicate(public_cpp20_deps);

	let mut transitive_cpp20_deps = public_cpp20_deps.clone();
	for link in link_public {
		let arg = &state.link_targets[link];
		transitive_cpp20_deps.extend(arg.transitive_cpp20_deps.iter().cloned());
	}
	// Downstream consumers importing this target's module interfaces also need BMIs for private module dependencies.
	if !own_module_scans.is_empty() {
		for link in link_private {
			let arg = &state.link_targets[link];
			transitive_cpp20_deps.extend(arg.transitive_cpp20_deps.iter().cloned());
		}
	}

	LinkArg {
		libs,
		public_cpp20_deps,
		transitive_cpp20_deps: deduplicate(transitive_cpp20_deps),
	}
}

fn emit_collate_build(
	dd_path: &NinjaPath,
	collate: &CollateArg,
	module_deps: &TargetModuleDeps,
	state: &mut NinjaGenerationState,
) -> Result<(), String> {
	if collate.module_inputs.is_empty() && collate.cpp_inputs.is_empty() {
		return Ok(());
	}
	let inputs = collate
		.module_inputs
		.iter()
		.chain(collate.cpp_inputs.iter())
		.cloned()
		.collect();
	let implicit_inputs = module_deps
		.direct_dep_scans
		.iter()
		.chain(module_deps.transitive_dep_scans.iter())
		.cloned()
		.collect();
	let implicit_outputs = if collate.module_file_flag.is_some() {
		collate
			.modmap_targets
			.iter()
			.map(|x| x.with_suffix(".modmap"))
			.collect::<Result<Vec<_>, _>>()?
	} else {
		Vec::new()
	};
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
	let module_file_flag = collate
		.module_file_flag
		.as_ref()
		.map(|flag| vec!["--module-file-flag".to_owned(), quote_shell_arg(flag)])
		.unwrap_or_default();
	let module_in = if collate.module_inputs.is_empty() {
		Vec::new()
	} else {
		let mut args = vec!["--module-in".to_owned()];
		args.extend(collate.module_inputs.iter().map(|p| quote_shell_arg(p.as_str())));
		args
	};
	let cpp_in = if collate.cpp_inputs.is_empty() {
		Vec::new()
	} else {
		let mut args = vec!["--cpp-in".to_owned()];
		args.extend(collate.cpp_inputs.iter().map(|p| quote_shell_arg(p.as_str())));
		args
	};

	state.build_lines.push(NinjaBuild {
		inputs,
		implicit_inputs,
		output_targets: vec![dd_path.clone()],
		implicit_outputs,
		rule_name: COLLATE_RULE_NAME.to_owned(),
		keyval_set: HashMap::from([
			("DEPS".to_owned(), deps),
			("TRANSITIVE_DEPS".to_owned(), transitive_deps),
			("MODULE_FILE_FLAG".to_owned(), module_file_flag),
			("MODULE_IN".to_owned(), module_in),
			("CPP_IN".to_owned(), cpp_in),
		]),
		..Default::default()
	});
	Ok(())
}

fn add_static_lib_target(
	lib: &Arc<StaticLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<LinkArg, String> {
	let GeneratorOpts { toolchain, build_dir, target_platform, star_context, .. } = generator_opts;
	let mut collate = CollateArg::default();
	let mut linker_inputs = Vec::<NinjaPath>::new();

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
	let out_name =
		output_path(build_dir, &lib.project().info.name, lib.output_name(), &target_platform.static_lib_ext)?;
	let dyndep_file = output_subfolder_path(build_dir, &lib.project().info.name, lib.name(), lib.name(), ".dd")?;
	let module_deps =
		collect_target_module_deps(lib.link_private.iter().chain(lib.link_public.iter()), generator_opts, state)?;

	add_obj_sources(
		TargetType::Lib,
		&sources,
		generator_opts,
		lib.as_ref(),
		&dyndep_file,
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
	emit_collate_build(&dyndep_file, &collate, &module_deps, state)?;
	let link_flags = Vec::new();
	state.build_lines.push(NinjaBuild {
		inputs: linker_inputs,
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
	Ok(build_link_arg(output_targets, &collate.module_inputs, &lib.link_public, &lib.link_private, state))
}

fn add_object_lib_target(
	lib: &Arc<ObjectLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<LinkArg, String> {
	let GeneratorOpts { build_dir, star_context, .. } = generator_opts;
	let mut collate = CollateArg::default();
	let mut linker_inputs = Vec::<NinjaPath>::new();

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
	let dyndep_file = output_subfolder_path(build_dir, &lib.project().info.name, lib.name(), lib.name(), ".dd")?;
	let module_deps =
		collect_target_module_deps(lib.link_private.iter().chain(lib.link_public.iter()), generator_opts, state)?;

	add_obj_sources(
		TargetType::Lib,
		&sources,
		generator_opts,
		lib.as_ref(),
		&dyndep_file,
		&source_data,
		&module_deps,
		state,
		&mut collate,
		&mut linker_inputs,
	)?;

	emit_collate_build(&dyndep_file, &collate, &module_deps, state)?;

	for link in &lib.public_links_recursive() {
		match link {
			LinkPtr::Static(_) | LinkPtr::Shared(_) => {
				for link_path in &ensure_link_target(link, generator_opts, state)?.libs {
					if !linker_inputs.contains(link_path) {
						linker_inputs.push(link_path.clone());
					}
				}
			}
			LinkPtr::Object(_) | LinkPtr::Interface(_) => {}
		}
	}
	Ok(build_link_arg(linker_inputs, &collate.module_inputs, &lib.link_public, &lib.link_private, state))
	// Omit phony rules for object libraries
}

fn add_interface_lib_target(
	lib: &Arc<InterfaceLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<LinkArg, String> {
	for link in &lib.links {
		ensure_link_target(link, generator_opts, state)?;
	}
	Ok(build_link_arg(Vec::new(), &[], &lib.links, &[], state))
}

fn add_shared_lib_target(
	lib: &Arc<SharedLibrary>,
	generator_opts: &GeneratorOpts,
	state: &mut NinjaGenerationState,
) -> Result<LinkArg, String> {
	let GeneratorOpts { toolchain, build_dir, target_platform, star_context, .. } = generator_opts;

	log::debug!("   shared lib target: {}", lib.name);
	let mut linker_inputs = Vec::<NinjaPath>::new();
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
		output_path(build_dir, &lib.project().info.name, lib.output_name(), &target_platform.shared_lib_ext)?; // foo.dll
	let link_artifact_path =
		output_path(build_dir, &lib.project().info.name, lib.output_name(), &target_platform.shared_link_ext)?; // foo.lib
	let implicit_outputs = if link_artifact_path != runtime_artifact_path {
		vec![link_artifact_path.clone()]
	} else {
		Vec::new()
	};
	let dyndep_file = output_subfolder_path(build_dir, &lib.project().info.name, lib.name(), lib.name(), ".dd")?;
	let module_deps =
		collect_target_module_deps(lib.link_private.iter().chain(lib.link_public.iter()), generator_opts, state)?;

	add_obj_sources(
		TargetType::Lib,
		&sources,
		generator_opts,
		lib.as_ref(),
		&dyndep_file,
		&source_data,
		&module_deps,
		state,
		&mut collate,
		&mut linker_inputs,
	)?;

	emit_collate_build(&dyndep_file, &collate, &module_deps, state)?;

	for link in &lib.internal_links() {
		let link_outputs = &ensure_link_target(link, generator_opts, state)?.libs;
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
	state.build_lines.push(NinjaBuild {
		inputs: linker_inputs,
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
	Ok(build_link_arg(
		vec![link_artifact_path],
		&collate.module_inputs,
		&lib.link_public,
		&lib.link_private,
		state,
	))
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
	let mut linker_inputs = Vec::<NinjaPath>::new();
	let mut collate = CollateArg::default();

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

	let source_data = SourceData { includes, defines };
	let out_name = output_path(build_dir, &exe.project().info.name, exe.output_name(), &target_platform.exe_ext)?;
	let dyndep_file = output_subfolder_path(build_dir, &exe.project().info.name, exe.name(), exe.name(), ".dd")?;
	let module_deps = collect_target_module_deps(exe.links.iter(), generator_opts, state)?;

	add_obj_sources(
		TargetType::Exe,
		&sources,
		generator_opts,
		exe.as_ref(),
		&dyndep_file,
		&source_data,
		&module_deps,
		state,
		&mut collate,
		&mut linker_inputs,
	)?;

	emit_collate_build(&dyndep_file, &collate, &module_deps, state)?;

	let mut rpaths = IndexSet::new();
	for link in &exe.links {
		let link_outputs = &ensure_link_target(link, generator_opts, state)?.libs;
		linker_inputs.extend_from_slice(link_outputs);

		match link {
			LinkPtr::Shared(_) => {
				rpaths.extend(link_outputs.iter().map(|p| {
					std::path::PathBuf::from(p.as_str())
						.parent()
						.unwrap()
						.to_string_lossy()
						.into_owned()
				}));
			}
			_ => {}
		};

		for translink in &link.public_links_recursive() {
			let link_outputs = &ensure_link_target(translink, generator_opts, state)?.libs;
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
		};
		state.link_targets.insert(link.clone(), link_arg);
	}
	Ok(&state.link_targets[link])
}

fn include_flags(source_data: &SourceData) -> Vec<String> {
	source_data
		.includes
		.iter()
		.map(|x| quote_shell_arg(&("-I".to_owned() + x.to_string_lossy().trim_start_matches(r"\\?\"))))
		.collect()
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
	dyndep_file: &NinjaPath,
	source_data: &SourceData,
	module_deps: &TargetModuleDeps,
	state: &mut NinjaGenerationState,
	collate: &mut CollateArg,
	linker_inputs: &mut Vec<NinjaPath>,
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
				input_path(&src.full, &target.project().info.path)?,
				source_data,
				output_subfolder_path(
					build_dir,
					&target.project().info.name,
					target.name(),
					&src.name,
					&target_platform.obj_ext,
				)?,
				rule_compile_c.name.clone(),
				c_compile_opts.clone(),
				linker_inputs,
			));
		}
	}
	if !sources.cpp.is_empty() || !sources.cppm.is_empty() {
		let cpp_compiler = get_cpp_compiler(toolchain, target.name())?;
		if !sources.cpp.is_empty() && state.rules.compile_cpp_object.is_none() {
			state.rules.compile_cpp_object = Some(compile_cpp_object(cpp_compiler));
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

		let uses_cpp_modules = !sources.cppm.is_empty() || !module_deps.direct_dep_scans.is_empty();
		if uses_cpp_modules {
			let cpp_modules_cap = cpp_compiler.cpp_modules().ok_or_else(|| {
				format!("C++ modules are present but not supported by the compiler: {}", cpp_compiler.id())
			})?;
			let scan_deps = match toolchain.scan_deps.as_deref() {
				Some(cmd) if !cmd.is_empty() => cmd,
				_ => {
					return Err(format!(
						"No scan_deps specified in toolchain. \"scan_deps\" is required to build C++ modules for target: {}",
						target.name()
					));
				}
			};
			if state.rules.scan_cpp_deps.is_none() {
				state.rules.scan_cpp_deps = Some(scan_cpp_deps(cpp_compiler, &cpp_modules_cap, scan_deps));
			}
			if state.rules.collate_cpp_modules.is_none() {
				state.rules.collate_cpp_modules = Some(collate_cpp_modules()?);
			}
			let CppModuleBmiStrategy::Precompile {
				precompile_flag,
				interface_lang_flags,
				bmi_obj_flags,
				module_file_flag,
				bmi_extension,
			} = &cpp_modules_cap.bmi_strategy;
			if !sources.cppm.is_empty() {
				if state.rules.precompile_cpp_mod.is_none() {
					state.rules.precompile_cpp_mod =
						Some(precompile_cpp_mod(cpp_compiler, precompile_flag.clone(), interface_lang_flags.clone()));
				}
				if state.rules.compile_cpp_bmi_object.is_none() {
					state.rules.compile_cpp_bmi_object =
						Some(compile_cpp_bmi_object(cpp_compiler, bmi_obj_flags.clone()));
				}
			}
			collate.module_file_flag.get_or_insert_with(|| module_file_flag.clone());

			for src in &sources.cppm {
				let src_input = input_path(&src.full, &target.project().info.path)?;
				let output_base =
					output_subfolder_path(build_dir, &target.project().info.name, target.name(), &src.name, "")?;
				let scan_out = output_base.with_suffix(".json")?;
				let bmi_path = output_base.with_suffix(bmi_extension)?;
				state.build_lines.push(add_scan_deps_source(
					src_input.clone(),
					scan_out,
					bmi_path.clone(),
					source_data,
					precompile_flag.clone(),
					interface_lang_flags.clone(),
					cpp_compile_opts.clone(),
					true,
					collate,
				));
				let modmap_file = bmi_path.with_suffix(".modmap")?;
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
				state.build_lines.push(precompile);
				state.build_lines.push(bmi_obj);
			}
			for src in &sources.cpp {
				let src_input = input_path(&src.full, &target.project().info.path)?;
				let output_base =
					output_subfolder_path(build_dir, &target.project().info.name, target.name(), &src.name, "")?;
				let scan_out = output_base.with_suffix(".json")?;
				let obj_out = output_base.with_suffix(&target_platform.obj_ext)?;
				state.build_lines.push(add_scan_deps_source(
					src_input.clone(),
					scan_out,
					obj_out.clone(),
					source_data,
					"-c".to_owned(),
					Vec::new(),
					cpp_compile_opts.clone(),
					false,
					collate,
				));
				let modmap_file = obj_out.with_suffix(".modmap")?;
				linker_inputs.push(obj_out.clone());
				state.build_lines.push(NinjaBuild {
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
		} else {
			for src in &sources.cpp {
				state.build_lines.push(add_obj_source(
					input_path(&src.full, &target.project().info.path)?,
					source_data,
					output_subfolder_path(
						build_dir,
						&target.project().info.name,
						target.name(),
						&src.name,
						&target_platform.obj_ext,
					)?,
					COMPILE_CPP_OBJECT_RULE_NAME.to_owned(),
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
				input_path(&src.full, &target.project().info.path)?,
				source_data,
				output_subfolder_path(
					build_dir,
					&target.project().info.name,
					target.name(),
					&src.name,
					&target_platform.obj_ext,
				)?,
				rule.name.clone(),
				nasm_assemble_opts.clone(),
				linker_inputs,
			));
		}
	}
	Ok(())
}

fn add_scan_deps_source(
	input: NinjaPath,
	output_target: NinjaPath,
	obj_out: NinjaPath,
	source_data: &SourceData,
	compile_flag: String,
	lang_flags: Vec<String>,
	compile_options: Vec<String>,
	is_module_unit: bool,
	collate: &mut CollateArg,
) -> NinjaBuild {
	log::debug!("Ninja::add_scan_deps_source() {}", input.as_str());
	if is_module_unit {
		collate.module_inputs.push(output_target.clone());
	} else {
		collate.cpp_inputs.push(output_target.clone());
	}
	collate.modmap_targets.push(obj_out.clone());
	NinjaBuild {
		inputs: vec![input],
		output_targets: vec![output_target],
		rule_name: SCAN_DEPS_RULE_NAME.to_owned(),
		keyval_set: HashMap::from([
			("DEFINES".to_string(), transform_defines(&source_data.defines)),
			("FLAGS".to_string(), compile_options),
			("INCLUDES".to_owned(), include_flags(source_data)),
			("LANG_FLAG".to_owned(), lang_flags),
			("OBJ_OUT".to_owned(), vec![quote_shell_arg(obj_out.as_str())]),
			("COMPILE_FLAG".to_owned(), vec![compile_flag]),
		]),
		..Default::default()
	}
}

fn add_obj_source(
	input: NinjaPath,
	source_data: &SourceData,
	out_tgt: NinjaPath,
	rule_name: String,
	compile_options: Vec<String>,
	linker_inputs: &mut Vec<NinjaPath>,
) -> NinjaBuild {
	log::debug!("Ninja::add_obj_source() {}", out_tgt.as_str());
	linker_inputs.push(out_tgt.clone());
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

fn deduplicate<T: Clone + Eq + Hash>(mut inputs: Vec<T>) -> Vec<T> {
	let mut unique_inputs: HashSet<T> = HashSet::new();
	inputs.retain(|x| unique_inputs.insert(x.clone()));
	inputs
}

#[cfg(test)]
struct TestCompiler {
	target: &'static str,
	pic: bool,
}

#[cfg(test)]
impl Compiler for TestCompiler {
	fn id(&self) -> String {
		"clang".to_owned()
	}
	fn version(&self) -> String {
		"17.0.0".to_owned()
	}
	fn target(&self) -> String {
		self.target.to_owned()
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
		self.pic.then(|| "-fPIC".to_owned())
	}
	fn position_independent_executable_flag(&self) -> Option<String> {
		self.pic.then(|| "-fPIE".to_owned())
	}
	fn cpp_modules(&self) -> Option<CppModulesCapability> {
		Some(CppModulesCapability {
			scan_deps: crate::toolchain::compiler::ScanDeps::External {
				driver_args: vec!["--format=p1689".to_owned()],
				output_flag: "-o".to_owned(),
			},
			bmi_strategy: CppModuleBmiStrategy::Precompile {
				precompile_flag: "--precompile".to_owned(),
				interface_lang_flags: vec!["-x".to_owned(), "c++-module".to_owned()],
				bmi_obj_flags: vec!["-Wno-unused-command-line-argument".to_owned()],
				module_file_flag: "-fmodule-file={}={}".to_owned(),
				bmi_extension: ".pcm".to_owned(),
			},
		})
	}
}

#[cfg(test)]
impl ExeLinker for TestCompiler {
	fn cmd(&self) -> Vec<String> {
		vec!["clang".to_owned()]
	}
	fn position_independent_executable_flag(&self) -> Option<String> {
		self.pic.then(|| "-pie".to_owned())
	}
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

	let project = Arc::new_cyclic(|weak_parent| {
		let add_lib = Arc::new(StaticLibrary {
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
		});
		let shared_lib = Arc::new(SharedLibrary {
			parent_project: weak_parent.clone(),
			name: "dynlib".to_owned(),
			sources: Sources {
				cpp: vec![SourcePath { full: PathBuf::from("dyn.cpp"), name: "dyn.cpp".to_owned() }],
				..Default::default()
			},
			link_public: Vec::new(),
			link_private: vec![LinkPtr::Static(add_lib.clone())],
			include_dirs_public: Vec::new(),
			include_dirs_private: Vec::new(),
			defines_private: Vec::new(),
			defines_public: Vec::new(),
			link_flags_public: Vec::new(),
			generator_vars: None,
			output_name: None,
		});
		Project {
			info: Arc::new(crate::project::ProjectInfo { name: "test_project".to_owned(), path: PathBuf::from(".") }),
			dependencies: Vec::new(),
			executables: vec![Arc::new(Executable {
				parent_project: weak_parent.clone(),
				name: "main".to_owned(),
				sources: Sources {
					cpp: vec![SourcePath { full: PathBuf::from("main.cpp"), name: "main.cpp".to_owned() }],
					..Default::default()
				},
				links: vec![LinkPtr::Static(add_lib.clone()), LinkPtr::Shared(shared_lib.clone())],
				include_dirs: Vec::new(),
				defines: Vec::new(),
				link_flags: Vec::new(),
				generator_vars: None,
				output_name: None,
			})],
			// List shared_lib before add_lib to verify on-demand link resolution without duplication.
			link_targets: vec![LinkPtr::Shared(shared_lib), LinkPtr::Static(add_lib)],
		}
	});
	let linux_compiler = || Box::new(TestCompiler { target: "x86_64-unknown-linux-gnu", pic: true });
	let toolchain = Toolchain {
		msvc_platforms: vec!["x64".to_owned(), "Win32".to_owned(), "ARM64".to_owned()],
		c_compiler: Some(linux_compiler()),
		cpp_compiler: Some(linux_compiler()),
		nasm_assembler: Some(Box::new(TestAssembler {})),
		static_linker: Some(vec!["llvm-ar".to_owned()]),
		shared_linker: Some(vec!["clang".to_owned(), "-shared".to_owned()]),
		exe_linker: Some(linux_compiler()),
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

	let mut obj_inputs = Vec::new();
	let obj_build = add_obj_source(
		NinjaPath::new(r"C:\src\a$b.cpp").unwrap(),
		&SourceData {
			includes: vec![PathBuf::from("my include dir")],
			defines: Vec::new(),
		},
		NinjaPath::new(r"C:\build\a$b.o").unwrap(),
		"compile_cpp_object".to_owned(),
		vec!["-DFOO=a$b".to_owned()],
		&mut obj_inputs,
	);
	let obj_build_str = obj_build.as_string();
	assert!(obj_build_str.contains("  FLAGS = -DFOO=a$$b\n"));
	assert!(obj_build_str.contains(&format!("  INCLUDES = {}\n", quote_shell_arg("-Imy include dir"))));

	let cpp_rule_str = compile_cpp_object(&TestCompiler { target: "x86_64-unknown-linux-gnu", pic: false }).as_string();
	assert!(cpp_rule_str.contains("  depfile = $out.d\n"));
}

#[test]
fn test_windows_shared_lib_implicit_import_lib() {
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
			cpp_compiler: Some(Box::new(TestCompiler { target: "x86_64-pc-windows-msvc", pic: false })),
			shared_linker: Some(vec!["clang++".to_owned(), "-shared".to_owned()]),
			..Default::default()
		},
		star_context: StarContext { c_compiler: None, cpp_compiler: None },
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
fn test_cpp20_module_transitive_visibility_and_scan_deps_requirement() {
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

	let linux_compiler = || Box::new(TestCompiler { target: "x86_64-unknown-linux-gnu", pic: true });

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
		.find(|b| b.rule_name == PRECOMPILE_CPP_MOD_RULE_NAME && b.output_targets[0].as_str().ends_with("a.cppm.pcm"))
		.expect("expected a.cppm.pcm build line");
	let bmi_obj_build = state
		.build_lines
		.iter()
		.find(|b| {
			b.rule_name == COMPILE_CPP_BMI_OBJECT_RULE_NAME && b.output_targets[0].as_str().ends_with("a.cppm.pcm.o")
		})
		.expect("expected a.cppm.pcm.o BMI object build line");
	assert_eq!(bmi_obj_build.inputs, pcm_build.output_targets);
	assert!(!bmi_obj_build.keyval_set.contains_key("DEFINES"));
	assert!(!bmi_obj_build.keyval_set.contains_key("INCLUDES"));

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
