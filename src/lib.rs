pub mod cpp_modules;
mod executable;
pub mod generator;
pub mod imported_library;
mod interface_library;
pub mod link_type;
mod misc;
mod object_library;
pub mod project;
mod shared_library;
mod starlark_api;
mod starlark_context;
mod starlark_executable;
mod starlark_fmt;
mod starlark_generator;
mod starlark_global;
mod starlark_imported_library;
mod starlark_interface_library;
mod starlark_link_target;
mod starlark_object_library;
mod starlark_project;
mod starlark_shared_library;
mod starlark_static_library;
mod static_library;
pub mod target;
pub mod toolchain;

use std::{
	collections::{BTreeMap, HashMap},
	fs,
	path::{Path, PathBuf},
	sync::{Arc, Mutex},
	time::Duration,
};

use anyhow::anyhow;
use base64::Engine;
use flate2::read::GzDecoder;
use reqwest::StatusCode;
use serde::Deserialize;
use starlark::{
	environment::{
		GlobalsBuilder, //
		Module,
	},
	eval::Evaluator,
	syntax::{
		AstModule, //
		Dialect,
		DialectTypes,
	},
	values::list::ListRef,
};
use tar::Archive;

use project::Project;
use starlark_api::ProjectState;
use starlark_global::{PkgOpt, StarGlobal};
use starlark_project::StarProject;
use toolchain::Toolchain;

fn err_msg<T>(msg: String) -> Result<T, anyhow::Error> {
	Err(anyhow::Error::msg(msg))
}

type PkgOptMap = HashMap<String, HashMap<String, PkgOpt>>;

const CATAPULT_TOML: &str = "catapult.toml";
const BUILD_CATAPULT: &str = "build.catapult";

#[derive(Debug, Deserialize)]
struct Manifest {
	package: PackageManifest,
	dependencies: Option<BTreeMap<String, DependencyManifest>>,
	options: Option<ManifestOptions>,
	package_options: Option<HashMap<String, PkgOpt>>,
}

#[derive(Debug, Deserialize)]
struct PackageManifest {
	name: String,
	// version: Option<String>,
	source: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DependencyManifest {
	version: Option<String>,
	registry: Option<String>,
	channel: Option<String>,
	// ---
	path: Option<String>,
	// ---
	git: Option<String>,
	// branch: Option<String>,
	// tag: Option<String>,
	// rev: Option<String>,
	options: Option<HashMap<String, PkgOpt>>,
}

#[derive(Debug, Default, Deserialize)]
struct ManifestOptions {
	c_standard: Option<String>,
	cpp_standard: Option<String>,
	position_independent_code: Option<bool>,
}

#[derive(Debug)]
#[cfg_attr(test, derive(Default))]
pub struct GlobalOptions {
	pub c_standard: Option<String>,
	pub cpp_standard: Option<String>,
	pub position_independent_code: Option<bool>,
}

fn read_manifest(src_dir: &Path) -> Result<Manifest, anyhow::Error> {
	let manifest_path = src_dir.join(CATAPULT_TOML);
	let catapult_toml = match fs::read_to_string(&manifest_path) {
		Ok(x) => x,
		Err(e) => return err_msg(format!("Error opening {}: {}", manifest_path.display(), e)),
	};

	let manifest = match toml::from_str::<Manifest>(&catapult_toml) {
		Ok(x) => x,
		Err(e) => return err_msg(format!("Error reading {}: {}", manifest_path.display(), e)),
	};

	Ok(manifest)
}

fn map_to_pkg_opt_map(opt_map: BTreeMap<String, BTreeMap<String, String>>) -> Result<PkgOptMap, anyhow::Error> {
	type SerdeErr = toml::de::Error;

	fn deserialize_pkg_opt(kv: (String, String)) -> Result<(String, PkgOpt), SerdeErr> {
		let deserializer = toml::de::ValueDeserializer::parse(&kv.1)?;
		let opt_val = PkgOpt::deserialize(deserializer)?;
		Ok((kv.0, opt_val))
	}

	match opt_map
		.into_iter()
		.map(|(k, im)| {
			let val = im
				.into_iter()
				.map(deserialize_pkg_opt)
				.collect::<Result<HashMap<String, PkgOpt>, _>>()?;
			Ok((k, val))
		})
		.collect::<Result<PkgOptMap, SerdeErr>>()
	{
		Ok(x) => Ok(x),
		Err(e) => Err(anyhow!(format!("Could not deserialize package option: {}", e))),
	}
}

pub fn parse_project(
	toolchain: &Toolchain,
	package_options: BTreeMap<String, BTreeMap<String, String>>,
) -> Result<(Arc<Project>, GlobalOptions), anyhow::Error> {
	let src_dir = PathBuf::from(".");
	let manifest_options = read_manifest(&src_dir)?.options.unwrap_or_default();
	let global_options = GlobalOptions {
		c_standard: manifest_options.c_standard,
		cpp_standard: manifest_options.cpp_standard,
		position_independent_code: manifest_options.position_independent_code,
	};
	let mut combined_deps = BTreeMap::new();
	let package_options = map_to_pkg_opt_map(package_options)?;
	let project =
		parse_project_inner(src_dir, &global_options, &package_options, HashMap::new(), toolchain, &mut combined_deps)?;

	match project.into_project() {
		Ok(x) => Ok((x, global_options)),
		Err(e) => Err(anyhow!(e)),
	}
}

#[derive(Deserialize)]
struct PackageRecord {
	// pkg_name: String,
	// version: String,
	hash: String,
	manifest: String,
	recipe: String,
	// datetime_added: i64,
}

fn download_from_registry(
	mut registry: String,
	name: &str,
	info_version: Option<String>,
	info_channel: Option<String>,
) -> Result<PathBuf, anyhow::Error> {
	// Download to tmp dir
	let version = match &info_version {
		Some(x) => x,
		None => return Err(anyhow::anyhow!("Field \"version\" required for dependency \"{}\"", name)),
	};
	let channel = match &info_channel {
		Some(x) => x,
		None => return Err(anyhow::anyhow!("Field \"channel\" required for dependency \"{}\"", name)),
	};
	if !registry.ends_with('/') {
		registry += "/";
	}
	let url = match reqwest::Url::parse(&registry) {
		Ok(x) => x,
		Err(e) => return Err(anyhow::anyhow!(e)),
	};
	let url = match url.join(&("get".to_owned() + "/" + name + "/" + version + "/" + channel)) {
		Ok(x) => x,
		Err(e) => return Err(anyhow::anyhow!(e)),
	};
	println!("Fetching dependency \"{}\" from {} ...", name, url);
	let resp = match reqwest::blocking::Client::builder()
		.build()?
		.get(url.clone())
		.timeout(Duration::from_secs(10))
		.send()
	{
		Ok(resp) => resp,
		Err(err) => return Err(anyhow!("Error trying to fetch \"{}\" from {}:\n    {}", name, url, err)),
	};
	match resp.status() {
		StatusCode::OK => (),
		x => return Err(anyhow!("Request GET \"{}\" returned status {}", url, x)),
	}
	let resp_json = match resp.json::<PackageRecord>() {
		Ok(x) => x,
		Err(e) => return Err(anyhow!(e)),
	};
	let cache_dir = match dirs::cache_dir() {
		Some(x) => x,
		None => return Err(anyhow!("Could not find a HOME directory")),
	};
	let pkg_cache_path = cache_dir.join("catapult").join("cache").join(name).join(channel);
	println!("pkg_cache_path: {:?}", pkg_cache_path);

	let hash_path = pkg_cache_path.join("catapult.hash");
	if let Ok(hash) = fs::read_to_string(&hash_path) {
		if hash.trim() == resp_json.hash.trim() {
			// This package already exists in the cache. Don't download it again.
			log::debug!("Package found in cache. It will not be downloaded: {name}");
			return Ok(pkg_cache_path);
		} else {
			log::info!(
				r#"A cached package was found but its hash does not match the one reported by the registry. It will be re-downloaded.
      Package: {name}
 On-disk hash: {}
Registry hash: {}"#,
				hash.trim(),
				resp_json.hash
			);
		}
	}

	let manifest_bytes = base64::engine::general_purpose::STANDARD_NO_PAD.decode(resp_json.manifest)?;
	let manifest_str = std::str::from_utf8(&manifest_bytes)?;
	let manifest = match toml::from_str::<Manifest>(manifest_str) {
		Ok(x) => x,
		Err(e) => return err_msg(format!("Error reading dependency manifest of {}: {}", name, e)),
	};
	let pkg_source_url = match manifest.package.source {
		Some(x) => x,
		None => return Err(anyhow!("Dependency manifest did not contain source. ({})", name)),
	};
	let src_data_resp = match reqwest::blocking::get(&pkg_source_url) {
		Ok(resp) => resp,
		Err(err) => panic!("Error: {}", err),
	};
	match src_data_resp.status() {
		StatusCode::OK => (),
		x => return Err(anyhow!("Request GET \"{}\" returned status {}", pkg_source_url, x)),
	}
	let tar = GzDecoder::new(src_data_resp);
	let mut archive = Archive::new(tar);
	unpack_archive(&mut archive, &pkg_cache_path)?;

	let manifest_path = pkg_cache_path.join(CATAPULT_TOML);

	match fs::write(manifest_path, manifest_bytes) {
		Ok(x) => x,
		Err(e) => return Err(anyhow!(e)),
	};
	let recipe_path = pkg_cache_path.join(BUILD_CATAPULT);
	let recipe_bytes = base64::engine::general_purpose::STANDARD_NO_PAD.decode(resp_json.recipe)?;
	match fs::write(recipe_path, recipe_bytes) {
		Ok(x) => x,
		Err(e) => return Err(anyhow!(e)),
	};

	match fs::write(hash_path, resp_json.hash.as_bytes()) {
		Ok(x) => x,
		Err(e) => return Err(anyhow!(e)),
	}

	Ok(pkg_cache_path)
}

#[cfg(windows)]
fn is_privilege_not_held_error(err: &std::io::Error) -> bool {
	const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
	let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
	while let Some(e) = current {
		// `tar` stringifies Windows symlink errors, which drops `raw_os_error()`.
		if e.downcast_ref::<std::io::Error>()
			.is_some_and(|io_err| io_err.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD))
			|| e.to_string().contains("(os error 1314)")
		{
			return true;
		}
		current = e.source();
	}
	false
}

#[cfg(not(windows))]
fn unpack_archive<R: std::io::Read>(archive: &mut Archive<R>, dst: &Path) -> Result<(), anyhow::Error> {
	archive.unpack(dst)?;
	Ok(())
}

// Windows requires Administrator privileges or Developer Mode to create symlinks.
// `tar::Archive::unpack` aborts the whole extraction on `ERROR_PRIVILEGE_NOT_HELD`.
#[cfg(windows)]
fn unpack_archive<R: std::io::Read>(archive: &mut Archive<R>, dst: &Path) -> Result<(), anyhow::Error> {
	if dst.symlink_metadata().is_err() {
		fs::create_dir_all(dst)?;
	}
	let unpack_dst = dst.canonicalize().unwrap_or_else(|_| dst.to_path_buf());

	let mut directories = Vec::new();
	let mut skipped_symlinks = Vec::new();

	for entry in archive.entries()? {
		let mut entry = entry?;
		if entry.header().entry_type() == tar::EntryType::Directory {
			directories.push(entry);
			continue;
		}

		let is_symlink = entry.header().entry_type().is_symlink();
		let entry_path = entry.path().ok().map(|p| p.into_owned());

		match entry.unpack_in(&unpack_dst) {
			Ok(_) => {}
			Err(e) if is_symlink && is_privilege_not_held_error(&e) => {
				let path = entry_path.unwrap_or_else(|| PathBuf::from("<unknown>"));
				log::info!("Skipping symlink `{}`: {e}", path.display());
				skipped_symlinks.push(path);
			}
			Err(e) => return Err(e.into()),
		}
	}

	directories.sort_by(|a, b| b.path_bytes().cmp(&a.path_bytes()));
	for mut dir in directories {
		dir.unpack_in(&unpack_dst)?;
	}

	if !skipped_symlinks.is_empty() {
		let skipped_list = skipped_symlinks
			.iter()
			.map(|p| format!("  - {}", p.display()))
			.collect::<Vec<_>>()
			.join("\n");
		log::warn!(
			"Skipped {} symlink(s) while unpacking into `{}` due to missing Windows symlink privileges \
			 (enable Developer Mode or run as Administrator, then delete that cache directory to \
			 re-extract them):\n{skipped_list}",
			skipped_symlinks.len(),
			dst.display(),
		);
	}

	Ok(())
}

fn parse_project_inner(
	src_dir: PathBuf,
	global_options: &GlobalOptions,
	package_options: &PkgOptMap,
	mut pkg_opt_underrides: HashMap<String, PkgOpt>,
	toolchain: &Toolchain,
	dep_map: &mut BTreeMap<String, Arc<StarProject>>,
) -> Result<StarProject, anyhow::Error> {
	log::debug!("parse_project_inner {}", src_dir.display());

	let manifest = read_manifest(&src_dir)?;

	if let Some(pkg_opts) = package_options.get(&manifest.package.name) {
		for (opt_name, opt_val) in pkg_opts {
			pkg_opt_underrides.insert(opt_name.clone(), opt_val.clone());
		}
	}
	let mut pkg_opts = package_options.clone();
	pkg_opts.insert(manifest.package.name.clone(), pkg_opt_underrides);

	let mut dependent_projects = Vec::new();

	// Parse dependencies before parsing the dependent
	for (name, info) in manifest.dependencies.unwrap_or(BTreeMap::new()) {
		if let Some(dep_proj) = dep_map.get(&name) {
			dependent_projects.push(dep_proj.clone());
		}

		let pkg_opt_underrides = info.options.unwrap_or_default();

		if let Some(registry) = info.registry {
			let dep_path = download_from_registry(registry, &name, info.version, info.channel)?;
			let dep_proj =
				parse_project_inner(dep_path, global_options, &pkg_opts, pkg_opt_underrides, toolchain, dep_map)?;
			let dep_proj = Arc::new(dep_proj);
			dependent_projects.push(dep_proj.clone());
			dep_map.insert(name, dep_proj);
		} else if info.git.is_some() {
			// Checkout to tmp dir
			todo!();
		} else if let Some(dep_path) = info.path {
			let dep_proj = parse_project_inner(
				PathBuf::from(&dep_path),
				global_options,
				&pkg_opts,
				pkg_opt_underrides,
				toolchain,
				dep_map,
			)?; //, globals)?;
			let dep_proj = Arc::new(dep_proj);
			dependent_projects.push(dep_proj.clone());
			dep_map.insert(name, dep_proj);
		} else {
			return err_msg("Dependency must specify either \"registry\" or \"git\" or \"path\"".to_owned());
		}
	}

	let mut option_overrides = manifest.package_options.unwrap_or_default();
	if let Some(pkg_opts) = pkg_opts.get(&manifest.package.name) {
		for (opt_name, opt_val) in pkg_opts {
			log::debug!("Override option: {opt_name}");
			if option_overrides.contains_key(opt_name) {
				option_overrides.insert(opt_name.clone(), opt_val.clone());
			} else {
				log::error!("Package \"{}\" does not provide option \"{opt_name}\"", manifest.package.name);
			}
		}
	}

	let recipe_path = src_dir.join(BUILD_CATAPULT);
	let starlark_code = match fs::read_to_string(&recipe_path) {
		Ok(x) => x,
		Err(e) => return err_msg(format!("Error reading \"{}\": {e}", recipe_path.display())),
	};
	let this_project = parse_module(
		manifest.package.name.clone(),
		dependent_projects,
		global_options,
		option_overrides,
		toolchain,
		src_dir,
		starlark_code,
		// context.clone(),
	)?;

	Ok(this_project)
}

pub(crate) fn parse_module(
	name: String,
	deps: Vec<Arc<StarProject>>,
	global_options: &GlobalOptions,
	package_options: HashMap<String, PkgOpt>,
	toolchain: &Toolchain,
	current_dir: PathBuf,
	starlark_code: String,
) -> Result<StarProject, anyhow::Error> {
	let dialect = Dialect {
		enable_types: DialectTypes::Enable,
		enable_f_strings: true,
		..Dialect::default()
	};
	let recipe_path = current_dir.join(BUILD_CATAPULT);
	let ast = match AstModule::parse(&recipe_path.to_string_lossy(), starlark_code, &dialect) {
		Ok(x) => x,
		Err(e) => return err_msg(format!("Error parsing {}:\n{e}", recipe_path.display())),
	};
	let project_writable = Arc::new(Mutex::new(StarProject::new(name, current_dir, deps.clone())));

	let frozen_module = Module::with_temp_heap(|module| -> Result<_, anyhow::Error> {
		for dep_proj in deps {
			let proj_value = module.heap().alloc(StarProject::clone(&dep_proj));
			module.set(&dep_proj.name, proj_value);
		}
		{
			let state = ProjectState { project: project_writable.clone() };
			let mut eval = Evaluator::new(&module);
			eval.extra = Some(&state);
			eval.enable_static_typechecking(true);
			// eval.enable_profile(&starlark::eval::ProfileMode::Typecheck)?;
			let mut globals_builder = GlobalsBuilder::standard();
			starlark::environment::LibraryExtension::Print.add(&mut globals_builder);
			globals_builder.set("GLOBAL", StarGlobal::new(global_options, package_options, toolchain));
			globals_builder.set("std", starlark_api::StdModuleNamespace);
			starlark_api::build_api(&mut globals_builder);
			let globals = globals_builder.build();
			if let Err(e) = eval.eval_module(ast, &globals) {
				return err_msg(format!("Error evaluating {}:\n{e}", recipe_path.display()));
			}
		}
		Ok(module.freeze()?)
	})?;
	let mut project = match project_writable.lock() {
		Ok(x) => x.clone(),
		Err(e) => return err_msg(format!("Could not lock project mutex: {e}")),
	};
	project.generator_funcs = match frozen_module.owned_extra_value() {
		Some(extra) => {
			let list = ListRef::from_value(extra.value())
				.ok_or_else(|| anyhow!("Unexpected extra value type in frozen module: {}", extra.value().get_type()))?;
			list.iter()
				.map(|v| {
					let fv = v
						.unpack_frozen()
						.ok_or_else(|| anyhow!("Generator function in frozen module was not frozen"))?;
					Ok(extra.map(|_| fv))
				})
				.collect::<Result<Vec<_>, anyhow::Error>>()?
		}
		None => Vec::new(),
	};
	Ok(project)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		imported_library::{ImportedLibrary, StdModule},
		link_type::LinkPtr,
		target::Target,
	};

	#[test]
	fn starlark_std_namespace_resolves_std_and_compat_links() {
		let star_proj = parse_module(
			"std_test".to_owned(),
			Vec::new(),
			&GlobalOptions::default(),
			HashMap::new(),
			&Toolchain::default(),
			PathBuf::from("."),
			r#"
lib = add_static_library(name = "lib", sources = [], link_private = [std.std])
exe = add_executable(name = "app", sources = [], link = [lib, std.compat])
"#
			.to_owned(),
		)
		.unwrap();
		let project = star_proj.into_project().unwrap();
		let std_link = LinkPtr::Imported(ImportedLibrary::std_target(StdModule::Std));
		let compat_link = LinkPtr::Imported(ImportedLibrary::std_target(StdModule::Compat));
		assert_eq!(project.executables[0].links[1], compat_link);
		let internal = project.executables[0].internal_links();
		assert!(internal.contains(&std_link));
		assert!(internal.contains(&compat_link));
	}

	#[test]
	fn parse_module_returns_err_on_syntax_error() {
		let res = parse_module(
			"bad_syntax".to_owned(),
			Vec::new(),
			&GlobalOptions::default(),
			HashMap::new(),
			&Toolchain::default(),
			PathBuf::from("."),
			"def (".to_owned(),
		);
		assert!(res.is_err());
	}

	#[test]
	fn parse_module_validates_generator_vars() {
		let parse = |code: &str| {
			parse_module(
				"gen_test".to_owned(),
				Vec::new(),
				&GlobalOptions::default(),
				HashMap::new(),
				&Toolchain::default(),
				PathBuf::from("."),
				code.to_owned(),
			)
		};

		// Valid callback and explicit None both succeed.
		let ok = parse(
			r#"
a = add_object_library(name = "a", sources = [], generator_vars = lambda ctx: generator_vars(sources = ["x.c"]))
b = add_object_library(name = "b", sources = [], generator_vars = None)
"#,
		);
		assert!(ok.is_ok(), "unexpected error: {:?}", ok.err());

		// Non-callable value is rejected during build.catapult parsing.
		assert!(parse(r#"a = add_object_library(name = "a", sources = [], generator_vars = "oops")"#).is_err());
		// Wrong-arity callable is rejected during argument unpacking (StarlarkCallableChecked).
		assert!(
			parse(r#"a = add_object_library(name = "a", sources = [], generator_vars = lambda: generator_vars())"#)
				.is_err()
		);
	}

	#[test]
	fn parse_module_exposes_global_and_context_attributes() {
		let mut pkg_opts = HashMap::new();
		pkg_opts.insert("flag".to_owned(), PkgOpt::Bool(true));
		let toolchain = Toolchain {
			c_compiler: Some(toolchain::compiler::test_clang("x86_64-unknown-linux-gnu")),
			..Toolchain::default()
		};
		let star_proj = parse_module(
			"attr_test".to_owned(),
			Vec::new(),
			&GlobalOptions {
				c_standard: Some("17".to_owned()),
				cpp_standard: Some("20".to_owned()),
				position_independent_code: Some(true),
			},
			pkg_opts,
			&toolchain,
			PathBuf::from("."),
			r#"
def check():
    if GLOBAL.global_options.c_standard != "17":
        fail("bad c_standard")
    if not GLOBAL.package_options.flag:
        fail("bad package option")
    if GLOBAL.toolchain.cpp_compiler != None:
        fail("expected None cpp_compiler")
    c = GLOBAL.toolchain.c_compiler
    if c.id != "clang":
        fail("bad compiler id")
    if (c.version.str, c.version.major, c.version.minor, c.version.patch, c.version.revision) != ("20.0.0", 20, 0, 0, ""):
        fail("bad compiler version")
    if sorted(dir(c.version)) != ["major", "minor", "patch", "revision", "str"]:
        fail("bad version dir")
    lib = add_static_library(
        name = "lib",
        sources = [],
        include_dirs_private = ["inc"],
        generator_vars = lambda ctx: generator_vars(sources = [ctx.c_compiler.target_triple]),
    )
    if lib.include_dirs != ["inc"]:
        fail("bad include_dirs")
check()
"#
			.to_owned(),
		)
		.unwrap();
		let project = star_proj.into_project().unwrap();
		let LinkPtr::Static(lib) = &project.link_targets[0] else {
			panic!("expected static library");
		};
		let ctx = starlark_context::StarContext {
			c_compiler: Some(starlark_context::StarContextCompiler { target_triple: "x86_64-linux".to_owned() }),
			cpp_compiler: None,
		};
		let vars = starlark_generator::eval_vars(lib.generator_vars.as_ref().unwrap(), ctx, "lib").unwrap();
		assert_eq!(vars.sources, vec!["x86_64-linux"]);
	}

	#[test]
	fn parse_module_maps_multiple_generator_vars_callbacks() {
		let dep = Arc::new(
			parse_module(
				"dep".to_owned(),
				Vec::new(),
				&GlobalOptions::default(),
				HashMap::new(),
				&Toolchain::default(),
				PathBuf::from("."),
				r#"dep_lib = add_static_library(name = "dep_lib", sources = [], generator_vars = lambda ctx: generator_vars(defines = ["DEP"]))"#
					.to_owned(),
			)
			.unwrap(),
		);
		let root = parse_module(
			"root".to_owned(),
			vec![dep],
			&GlobalOptions::default(),
			HashMap::new(),
			&Toolchain::default(),
			PathBuf::from("."),
			r#"
lib_a = add_static_library(name = "lib_a", sources = [], generator_vars = lambda ctx: generator_vars(sources = ["a.c"]))
lib_b = add_static_library(name = "lib_b", sources = [], generator_vars = None)
app = add_executable(name = "app", sources = [], link = [dep.dep_lib, lib_a, lib_b], generator_vars = lambda ctx: generator_vars(defines = ["APP"]))
"#
			.to_owned(),
		)
		.unwrap();

		let project = root.into_project().unwrap();
		let ctx = starlark_context::StarContext::default();

		let LinkPtr::Static(dep_lib) = &project.dependencies[0].link_targets[0] else {
			panic!("expected dep static library");
		};
		let LinkPtr::Static(lib_a) = &project.link_targets[0] else {
			panic!("expected lib_a");
		};
		let LinkPtr::Static(lib_b) = &project.link_targets[1] else {
			panic!("expected lib_b");
		};
		let app = &project.executables[0];

		assert_eq!(
			starlark_generator::eval_vars(dep_lib.generator_vars.as_ref().unwrap(), ctx.clone(), "dep_lib")
				.unwrap()
				.defines,
			vec!["DEP"]
		);
		assert_eq!(
			starlark_generator::eval_vars(lib_a.generator_vars.as_ref().unwrap(), ctx.clone(), "lib_a")
				.unwrap()
				.sources,
			vec!["a.c"]
		);
		assert!(lib_b.generator_vars.is_none());
		assert_eq!(
			starlark_generator::eval_vars(app.generator_vars.as_ref().unwrap(), ctx, "app")
				.unwrap()
				.defines,
			vec!["APP"]
		);
	}

	#[test]
	fn unpack_archive_extracts_files_and_handles_symlinks() {
		let mut tar_bytes = Vec::new();
		{
			let mut builder = tar::Builder::new(&mut tar_bytes);

			let mut dir_header = tar::Header::new_gnu();
			dir_header.set_entry_type(tar::EntryType::Directory);
			dir_header.set_size(0);
			dir_header.set_mode(0o755);
			dir_header.set_cksum();
			builder
				.append_data(&mut dir_header, "pkg/bin", std::io::empty())
				.unwrap();

			let mut link_header = tar::Header::new_gnu();
			link_header.set_entry_type(tar::EntryType::Symlink);
			link_header.set_size(0);
			link_header.set_mode(0o777);
			builder.append_link(&mut link_header, "pkg/bin/unzstd", "zstd").unwrap();

			let content = b"hello zstd";
			let mut file_header = tar::Header::new_gnu();
			file_header.set_entry_type(tar::EntryType::Regular);
			file_header.set_size(content.len() as u64);
			file_header.set_mode(0o644);
			file_header.set_cksum();
			builder
				.append_data(&mut file_header, "pkg/bin/zstd", &content[..])
				.unwrap();

			builder.finish().unwrap();
		}

		let tmp_dir = std::env::temp_dir().join(format!("catapult_unpack_test_{}", uuid::Uuid::new_v4()));
		let mut archive = Archive::new(&tar_bytes[..]);
		let unpack_result = unpack_archive(&mut archive, &tmp_dir);
		let extracted = fs::read(tmp_dir.join("pkg/bin/zstd"));
		let _ = fs::remove_dir_all(&tmp_dir);

		unpack_result.expect("unpack_archive should succeed");
		assert_eq!(extracted.unwrap(), b"hello zstd");
	}

	#[cfg(windows)]
	#[test]
	fn is_privilege_not_held_error_detects_direct_and_wrapped_os_error_1314() {
		#[derive(Debug)]
		struct WrapperError(std::io::Error);
		impl std::fmt::Display for WrapperError {
			fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
				write!(f, "failed to unpack")
			}
		}
		impl std::error::Error for WrapperError {
			fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
				Some(&self.0)
			}
		}

		let direct = std::io::Error::from_raw_os_error(1314);
		assert!(is_privilege_not_held_error(&direct));

		let wrapped = std::io::Error::other(WrapperError(std::io::Error::from_raw_os_error(1314)));
		assert!(is_privilege_not_held_error(&wrapped));

		let stringified = std::io::Error::other(WrapperError(std::io::Error::other(
			"A required privilege is not held by the client. (os error 1314) when symlinking a to b",
		)));
		assert!(is_privilege_not_held_error(&stringified));

		let other = std::io::Error::from_raw_os_error(5);
		assert!(!is_privilege_not_held_error(&other));
	}
}
