use std::{
	collections::{HashSet, VecDeque},
	fs,
	io::Write,
	path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::{generator::ninja::escape_ninja_path, misc::index_map::IndexMap};

pub(crate) const STD_STD_TARGET: &str = "std.std";
pub(crate) const STD_COMPAT_TARGET: &str = "std.compat";
pub(crate) const STD_MODULE_STD: &str = "std";
pub(crate) const STD_MODULE_COMPAT: &str = "std.compat";

#[derive(Debug)]
pub struct CppStdModuleSources {
	pub std: PathBuf,
	pub compat: PathBuf,
	pub include_dirs: Vec<PathBuf>,
}

pub(crate) fn is_std_target_name(name: &str) -> bool {
	matches!(name, STD_STD_TARGET | STD_COMPAT_TARGET)
}

pub(crate) fn std_logical_name_for_target(target_name: &str) -> Option<&'static str> {
	match target_name {
		STD_STD_TARGET => Some(STD_MODULE_STD),
		STD_COMPAT_TARGET => Some(STD_MODULE_COMPAT),
		_ => None,
	}
}

fn std_target_name_for_logical_name(logical_name: &str) -> Option<&'static str> {
	match logical_name {
		STD_MODULE_STD => Some(STD_STD_TARGET),
		STD_MODULE_COMPAT => Some(STD_COMPAT_TARGET),
		_ => None,
	}
}

fn std_module_implicit_requires(logical_name: &str) -> &'static [&'static str] {
	match logical_name {
		STD_MODULE_COMPAT => &[STD_MODULE_STD],
		_ => &[],
	}
}

fn gcc_gcm_path(gcm_cache_dir: &Path, logical_name: &str) -> String {
	let filename = format!("{}.gcm", logical_name.replace(':', "-"));
	gcm_cache_dir.join(filename).to_string_lossy().into_owned()
}

fn escape_rsp_arg(arg: &str) -> String {
	let normalized = arg.replace('\\', "/");
	if !normalized
		.chars()
		.any(|ch| ch.is_whitespace() || ch == '"' || ch == '\'')
	{
		return normalized;
	}
	format!("\"{}\"", normalized.replace('"', "\\\""))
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

pub(crate) fn parse_std_modules_json(json_path: &Path) -> Result<CppStdModuleSources, String> {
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
			STD_MODULE_STD => std_source = Some(resolved_src),
			STD_MODULE_COMPAT => compat_source = Some(resolved_src),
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

	let std =
		std_source.ok_or_else(|| format!("Missing module entry in {}: \"{}\"", json_path.display(), STD_MODULE_STD))?;
	let compat = compat_source
		.ok_or_else(|| format!("Missing module entry in {}: \"{}\"", json_path.display(), STD_MODULE_COMPAT))?;

	Ok(CppStdModuleSources { std, compat, include_dirs })
}

fn resolve_manifest_path(base_dir: &Path, raw: &str) -> PathBuf {
	let joined = base_dir.join(raw);
	fs::canonicalize(&joined).unwrap_or(joined)
}

#[derive(Debug, Default)]
pub struct CollateArgs {
	pub dd_out: PathBuf,
	pub inputs: Vec<PathBuf>,
	pub deps: Vec<PathBuf>,
	pub transitive_deps: Vec<PathBuf>,
	pub provided_modules: Vec<(String, String)>,
	pub transitive_provided_modules: Vec<(String, String)>,
	pub module_file_flag: Option<String>,
	pub gcm_cache_dir: Option<PathBuf>,
}

#[derive(Deserialize)]
struct ScanDepsJson {
	#[serde(default)]
	rules: Vec<ScanRule>,
}

#[derive(Deserialize)]
struct ScanRule {
	#[serde(rename = "primary-output")]
	primary_output: String,
	#[serde(rename = "requires", default)]
	requires: Vec<ScanRequire>,
	#[serde(rename = "provides", default)]
	provides: Vec<ScanProvide>,
}

#[derive(Deserialize)]
struct ScanRequire {
	#[serde(rename = "logical-name")]
	logical_name: String,
	#[serde(rename = "lookup-method", default)]
	lookup_method: Option<String>,
}

#[derive(Deserialize)]
struct ScanProvide {
	#[serde(rename = "logical-name")]
	logical_name: String,
}

struct InputRuleInfo {
	primary_output: String,
	implicit_outputs: Vec<String>,
	direct_requires: Vec<String>,
}

pub fn collate_modules(args: &CollateArgs) -> Result<(), String> {
	let mut direct_pcm_map = IndexMap::<String, String>::new();
	let mut all_pcm_map = IndexMap::<String, String>::new();
	let mut module_requires = IndexMap::<String, Vec<String>>::new();

	for (logical_name, path) in &args.provided_modules {
		insert_module_provider(&mut direct_pcm_map, logical_name, path)?;
		insert_module_provider(&mut all_pcm_map, logical_name, path)?;
		let implicit_reqs = std_module_implicit_requires(logical_name);
		if !implicit_reqs.is_empty() {
			module_requires.insert(logical_name.clone(), implicit_reqs.iter().map(|s| (*s).to_owned()).collect());
		}
	}

	for (logical_name, path) in &args.transitive_provided_modules {
		insert_module_provider(&mut all_pcm_map, logical_name, path)?;
		let implicit_reqs = std_module_implicit_requires(logical_name);
		if !implicit_reqs.is_empty() && module_requires.get(logical_name).is_none() {
			module_requires.insert(logical_name.clone(), implicit_reqs.iter().map(|s| (*s).to_owned()).collect());
		}
	}

	for dep_path in &args.deps {
		let scan = read_scan_deps_json(dep_path)?;
		for rule in scan.rules {
			register_rule_providers(
				&rule,
				args.gcm_cache_dir.as_deref(),
				Some(&mut direct_pcm_map),
				&mut all_pcm_map,
				&mut module_requires,
			)?;
		}
	}

	for dep_path in &args.transitive_deps {
		let scan = read_scan_deps_json(dep_path)?;
		for rule in scan.rules {
			register_rule_providers(
				&rule,
				args.gcm_cache_dir.as_deref(),
				None,
				&mut all_pcm_map,
				&mut module_requires,
			)?;
		}
	}

	let mut input_rules = Vec::<InputRuleInfo>::new();
	for input_path in &args.inputs {
		let scan = read_scan_deps_json(input_path)?;
		for rule in scan.rules {
			let implicit_outputs = register_rule_providers(
				&rule,
				args.gcm_cache_dir.as_deref(),
				Some(&mut direct_pcm_map),
				&mut all_pcm_map,
				&mut module_requires,
			)?;
			let direct_requires = non_header_requires(&rule.requires);
			input_rules.push(InputRuleInfo {
				primary_output: rule.primary_output,
				implicit_outputs,
				direct_requires,
			});
		}
	}

	let mut dd_content = String::from("ninja_dyndep_version = 1\n\n");
	let mut pending_files = Vec::<(PathBuf, String)>::new();

	for rule in &input_rules {
		for req in &rule.direct_requires {
			if direct_pcm_map.get(req).is_none() {
				if let Some(target_name) = std_target_name_for_logical_name(req) {
					return Err(format!("Require not found: {}. Add {} to this target's links.", req, target_name));
				} else {
					return Err(format!("Require not found: {}", req));
				}
			}
		}

		let resolved = resolve_transitive_requires(&rule.direct_requires, &all_pcm_map, &module_requires)?;

		dd_content.push_str("build ");
		dd_content.push_str(&escape_ninja_path(&rule.primary_output));
		if !rule.implicit_outputs.is_empty() {
			dd_content.push_str(" |");
			for imp_out in &rule.implicit_outputs {
				dd_content.push(' ');
				dd_content.push_str(&escape_ninja_path(imp_out));
			}
		}
		dd_content.push_str(": dyndep");
		if !resolved.is_empty() {
			dd_content.push_str(" |");
			for (_, require_path) in &resolved {
				dd_content.push(' ');
				dd_content.push_str(&escape_ninja_path(require_path));
			}
		}
		dd_content.push_str("\n\n");

		if let Some(module_file_flag) = &args.module_file_flag {
			let mut mm_content = String::new();
			for (logical_name, require_path) in &resolved {
				let formatted = module_file_flag
					.replacen("{}", logical_name, 1)
					.replacen("{}", require_path, 1);
				mm_content.push_str(&escape_rsp_arg(&formatted));
				mm_content.push('\n');
			}
			let mm_path = PathBuf::from(format!("{}.modmap", rule.primary_output));
			pending_files.push((mm_path, mm_content));
		}
	}

	pending_files.push((args.dd_out.clone(), dd_content));
	write_files_via_tmp(&pending_files)
}

fn read_scan_deps_json(json_path: &Path) -> Result<ScanDepsJson, String> {
	let content =
		fs::read_to_string(json_path).map_err(|e| format!("Error reading file \"{}\": {}", json_path.display(), e))?;
	serde_json::from_str::<ScanDepsJson>(&content)
		.map_err(|e| format!("Error parsing JSON file \"{}\": {}", json_path.display(), e))
}

fn non_header_requires(requires: &[ScanRequire]) -> Vec<String> {
	requires
		.iter()
		.filter(|r| match r.lookup_method.as_deref() {
			Some("include-angle" | "include-quote") => false,
			Some("by-name") => true,
			_ => !Path::new(&r.logical_name).is_absolute(),
		})
		.map(|r| r.logical_name.clone())
		.collect()
}

fn insert_module_provider(map: &mut IndexMap<String, String>, logical_name: &str, path: &str) -> Result<(), String> {
	if let Some(existing) = map.get(logical_name) {
		if existing != path {
			return Err(format!(
				"Duplicate module provider for \"{}\": \"{}\" and \"{}\"",
				logical_name, existing, path
			));
		}
		return Ok(());
	}
	map.insert(logical_name.to_owned(), path.to_owned());
	Ok(())
}

fn register_rule_providers(
	rule: &ScanRule,
	gcm_cache_dir: Option<&Path>,
	mut direct_pcm_map: Option<&mut IndexMap<String, String>>,
	all_pcm_map: &mut IndexMap<String, String>,
	module_requires: &mut IndexMap<String, Vec<String>>,
) -> Result<Vec<String>, String> {
	let reqs = non_header_requires(&rule.requires);
	let mut implicit_outputs = Vec::new();
	for provide in &rule.provides {
		if provide.logical_name.is_empty() {
			return Err(format!("Empty module logical-name provided by: {}", rule.primary_output));
		}
		if let Some(dir) = gcm_cache_dir {
			implicit_outputs.push(gcc_gcm_path(dir, &provide.logical_name));
		}
		// Always register `primary_output` as the dependency edge target:
		// for Precompile this is the `.pcm`; for CompilerCache this is the statically-declared
		// `.o` whose build rule also produces the `.gcm` implicit output, ensuring cross-target
		// Ninja dyndep ordering works across separate `.dd` files.
		if let Some(direct) = direct_pcm_map.as_deref_mut() {
			insert_module_provider(direct, &provide.logical_name, &rule.primary_output)?;
		}
		insert_module_provider(all_pcm_map, &provide.logical_name, &rule.primary_output)?;
		module_requires.insert(provide.logical_name.clone(), reqs.clone());
	}
	Ok(implicit_outputs)
}

fn resolve_transitive_requires(
	direct_requires: &[String],
	all_pcm_map: &IndexMap<String, String>,
	module_requires: &IndexMap<String, Vec<String>>,
) -> Result<Vec<(String, String)>, String> {
	let mut visited = HashSet::<String>::new();
	let mut queue = VecDeque::<String>::new();
	let mut resolved = Vec::<(String, String)>::new();

	for req in direct_requires {
		if visited.insert(req.clone()) {
			queue.push_back(req.clone());
		}
	}

	while let Some(logical_name) = queue.pop_front() {
		let path = match all_pcm_map.get(&logical_name) {
			Some(path) => path.clone(),
			None => {
				if let Some(target_name) = std_target_name_for_logical_name(&logical_name) {
					return Err(format!(
						"Transitive require not found: {}. Add {} to this target's links.",
						logical_name, target_name
					));
				} else {
					return Err(format!("Transitive require not found: {}", logical_name));
				}
			}
		};
		resolved.push((logical_name.clone(), path));
		if let Some(trans_reqs) = module_requires.get(&logical_name) {
			for trans in trans_reqs {
				if visited.insert(trans.clone()) {
					queue.push_back(trans.clone());
				}
			}
		}
	}

	Ok(resolved)
}

fn write_files_via_tmp(files: &[(PathBuf, String)]) -> Result<(), String> {
	let mut written_tmps = Vec::<(PathBuf, PathBuf)>::with_capacity(files.len());
	for (final_path, content) in files {
		// Preserve mtime when contents are unchanged so Ninja `restat = 1` skips downstream rebuilds.
		if fs::read_to_string(final_path).ok().as_deref() == Some(content.as_str()) {
			continue;
		}
		let tmp_path = final_path.with_added_extension("tmp");
		let write_result = (|| -> Result<(), String> {
			let mut file = fs::File::create(&tmp_path)
				.map_err(|e| format!("Error creating file at \"{}\": {}", tmp_path.display(), e))?;
			file.write_all(content.as_bytes())
				.map_err(|e| format!("Error writing file at \"{}\": {}", tmp_path.display(), e))?;
			file.sync_all()
				.map_err(|e| format!("Error syncing file at \"{}\": {}", tmp_path.display(), e))?;
			Ok(())
		})();
		if let Err(err) = write_result {
			let _ = fs::remove_file(&tmp_path);
			for (old_tmp, _) in &written_tmps {
				let _ = fs::remove_file(old_tmp);
			}
			return Err(err);
		}
		written_tmps.push((tmp_path, final_path.clone()));
	}

	for (idx, (tmp_path, final_path)) in written_tmps.iter().enumerate() {
		if let Err(e) = fs::rename(tmp_path, final_path) {
			for (rem_tmp, _) in &written_tmps[idx..] {
				let _ = fs::remove_file(rem_tmp);
			}
			return Err(format!("Error renaming file \"{}\": {}", final_path.display(), e));
		}
	}

	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::time::{SystemTime, UNIX_EPOCH};

	fn make_temp_dir(prefix: &str) -> PathBuf {
		let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
		let dir = std::env::temp_dir().join(format!("catapult_test_{}_{}_{}", prefix, std::process::id(), nanos));
		fs::create_dir_all(&dir).unwrap();
		dir
	}

	#[test]
	fn test_escape_helpers() {
		assert_eq!(escape_rsp_arg("-fmodule-file=std=/usr/build/std.pcm"), "-fmodule-file=std=/usr/build/std.pcm");
		assert_eq!(escape_rsp_arg(r"-fmodule-file=std=C:\my dir\std.pcm"), r#""-fmodule-file=std=C:/my dir/std.pcm""#);
		assert_eq!(
			gcc_gcm_path(Path::new("build/gcm.cache"), "my.mod:part"),
			Path::new("build/gcm.cache").join("my.mod-part.gcm").to_string_lossy()
		);
	}

	#[test]
	fn test_parse_std_modules_json() {
		let dir = make_temp_dir("std_manifest");
		let lib_dir = dir.join("lib");
		let share_dir = dir.join("share").join("libc++").join("v1");
		fs::create_dir_all(&lib_dir).unwrap();
		fs::create_dir_all(&share_dir).unwrap();
		fs::write(share_dir.join("std.cppm"), "").unwrap();
		fs::write(share_dir.join("std.compat.cppm"), "").unwrap();

		let json_path = lib_dir.join("libc++.modules.json");
		fs::write(
			&json_path,
			r#"{
				"version": 1,
				"revision": 1,
				"modules": [
					{
						"logical-name": "std",
						"source-path": "../share/libc++/v1/std.cppm",
						"local-arguments": {
							"system-include-directories": ["../share/libc++/v1"]
						}
					},
					{
						"logical-name": "std.compat",
						"source-path": "../share/libc++/v1/std.compat.cppm",
						"local-arguments": {
							"system-include-directories": ["../share/libc++/v1"]
						}
					}
				]
			}"#,
		)
		.unwrap();

		let sources = parse_std_modules_json(&json_path).unwrap();
		assert_eq!(sources.std, fs::canonicalize(share_dir.join("std.cppm")).unwrap());
		assert_eq!(sources.compat, fs::canonicalize(share_dir.join("std.compat.cppm")).unwrap());
		assert_eq!(sources.include_dirs, vec![fs::canonicalize(&share_dir).unwrap()]);

		let missing_path = lib_dir.join("missing.modules.json");
		fs::write(&missing_path, r#"{"modules": [{"logical-name": "std", "source-path": "std.cppm"}]}"#).unwrap();
		assert!(parse_std_modules_json(&missing_path).is_err());

		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn test_collate_transitive_and_private_visibility() {
		let dir = make_temp_dir("collate_trans");
		let a_json = dir.join("a.json");
		let b_json = dir.join("b.json");
		let main_json = dir.join("main.json");
		let main_obj = dir.join("main.o");
		let dd_out = dir.join("exe.dd");

		fs::write(
			&a_json,
			r#"{"rules": [{"primary-output": "/build/a.pcm", "provides": [{"logical-name": "A", "is-interface": true}], "requires": []}]}"#,
		)
		.unwrap();
		fs::write(
			&b_json,
			r#"{"rules": [{"primary-output": "/build/b.pcm", "provides": [{"logical-name": "B", "is-interface": true}], "requires": [{"logical-name": "A", "lookup-method": "by-name"}]}]}"#,
		)
		.unwrap();
		fs::write(
			&main_json,
			format!(
				r#"{{"rules": [{{"primary-output": "{}", "provides": [], "requires": [{{"logical-name": "B", "lookup-method": "by-name"}}, {{"logical-name": "vector", "lookup-method": "include-angle"}}]}}]}}"#,
				main_obj.display()
			),
		)
		.unwrap();

		// B is directly visible, A is private-transitive: `import B;` succeeds and emits BOTH B and A!
		collate_modules(&CollateArgs {
			dd_out: dd_out.clone(),
			inputs: vec![main_json.clone()],
			deps: vec![b_json.clone()],
			transitive_deps: vec![a_json.clone()],
			provided_modules: Vec::new(),
			transitive_provided_modules: Vec::new(),
			module_file_flag: Some("-fmodule-file={}={}".to_owned()),
			gcm_cache_dir: None,
		})
		.unwrap();

		let dd = fs::read_to_string(&dd_out).unwrap();
		assert!(dd.contains("/build/b.pcm"), "dd missing b.pcm: {}", dd);
		assert!(dd.contains("/build/a.pcm"), "dd missing a.pcm: {}", dd);
		assert!(!dd.contains("vector"), "header unit should be ignored: {}", dd);

		let mm_path = PathBuf::from(format!("{}.modmap", main_obj.display()));
		let mm = fs::read_to_string(&mm_path).unwrap();
		assert!(mm.contains("-fmodule-file=B=/build/b.pcm"));
		assert!(mm.contains("-fmodule-file=A=/build/a.pcm"));

		// Re-running with identical inputs must preserve mtimes so Ninja `restat = 1` prunes rebuilds.
		let old_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
		fs::OpenOptions::new()
			.write(true)
			.open(&dd_out)
			.unwrap()
			.set_modified(old_time)
			.unwrap();
		fs::OpenOptions::new()
			.write(true)
			.open(&mm_path)
			.unwrap()
			.set_modified(old_time)
			.unwrap();
		collate_modules(&CollateArgs {
			dd_out: dd_out.clone(),
			inputs: vec![main_json],
			deps: vec![b_json.clone()],
			transitive_deps: vec![a_json.clone()],
			provided_modules: Vec::new(),
			transitive_provided_modules: Vec::new(),
			module_file_flag: Some("-fmodule-file={}={}".to_owned()),
			gcm_cache_dir: None,
		})
		.unwrap();
		assert_eq!(fs::metadata(&dd_out).unwrap().modified().unwrap(), old_time);
		assert_eq!(fs::metadata(&mm_path).unwrap().modified().unwrap(), old_time);

		// Direct import of private-transitive module A must fail!
		let direct_a_json = dir.join("direct_a.json");
		fs::write(
			&direct_a_json,
			format!(
				r#"{{"rules": [{{"primary-output": "{}", "provides": [], "requires": [{{"logical-name": "A", "lookup-method": "by-name"}}]}}]}}"#,
				main_obj.display()
			),
		)
		.unwrap();
		assert!(
			collate_modules(&CollateArgs {
				dd_out: dir.join("fail.dd"),
				inputs: vec![direct_a_json],
				deps: vec![b_json],
				transitive_deps: vec![a_json],
				provided_modules: Vec::new(),
				transitive_provided_modules: Vec::new(),
				module_file_flag: Some("-fmodule-file={}={}".to_owned()),
				gcm_cache_dir: None,
			})
			.is_err()
		);

		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn test_collate_std_compat_pulls_in_std() {
		let dir = make_temp_dir("collate_compat");
		let main_json = dir.join("main.json");
		let main_obj = dir.join("main.o");
		let dd_out = dir.join("exe.dd");

		fs::write(
			&main_json,
			format!(
				r#"{{"rules": [{{"primary-output": "{}", "provides": [], "requires": [{{"logical-name": "std.compat", "lookup-method": "by-name"}}]}}]}}"#,
				main_obj.display()
			),
		)
		.unwrap();

		collate_modules(&CollateArgs {
			dd_out: dd_out.clone(),
			inputs: vec![main_json],
			deps: Vec::new(),
			transitive_deps: Vec::new(),
			provided_modules: vec![
				("std.compat".to_owned(), "/build/std.compat.pcm".to_owned()),
				("std".to_owned(), "/build/std.pcm".to_owned()),
			],
			transitive_provided_modules: Vec::new(),
			module_file_flag: Some("-fmodule-file={}={}".to_owned()),
			gcm_cache_dir: None,
		})
		.unwrap();

		let mm = fs::read_to_string(format!("{}.modmap", main_obj.display())).unwrap();
		assert!(mm.contains("-fmodule-file=std.compat=/build/std.compat.pcm"));
		assert!(mm.contains("-fmodule-file=std=/build/std.pcm"));

		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn test_collate_gcc_dyndep_implicit_outputs_and_windows_escaping() {
		let dir = make_temp_dir("collate_gcc");
		let mod_json = dir.join("src_a.json");
		let dd_out = dir.join("lib.dd");
		let gcm_dir = PathBuf::from(r"C:\build\gcm.cache");

		fs::write(
			&mod_json,
			r#"{"rules": [{"primary-output": "C:\\build\\src_a.o", "provides": [{"logical-name": "my.mod:part", "is-interface": true}], "requires": []}]}"#,
		)
		.unwrap();

		collate_modules(&CollateArgs {
			dd_out: dd_out.clone(),
			inputs: vec![mod_json],
			deps: Vec::new(),
			transitive_deps: Vec::new(),
			provided_modules: Vec::new(),
			transitive_provided_modules: Vec::new(),
			module_file_flag: None,
			gcm_cache_dir: Some(gcm_dir),
		})
		.unwrap();

		let dd = fs::read_to_string(&dd_out).unwrap();
		assert!(dd.contains(r"build C$:\build\src_a.o |"), "unexpected dd: {}", dd);
		assert!(dd.contains("my.mod-part.gcm: dyndep"), "unexpected dd: {}", dd);
		assert!(!dir.join("src_a.o.modmap").exists(), "GCC should not write .modmap");

		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn test_collate_duplicate_provider_errors_cleanly() {
		let dir = make_temp_dir("collate_dup");
		let a1 = dir.join("a1.json");
		let a2 = dir.join("a2.json");
		let dd_out = dir.join("lib.dd");

		fs::write(
			&a1,
			r#"{"rules": [{"primary-output": "/build/a1.pcm", "provides": [{"logical-name": "dup", "is-interface": true}], "requires": []}]}"#,
		)
		.unwrap();
		fs::write(
			&a2,
			r#"{"rules": [{"primary-output": "/build/a2.pcm", "provides": [{"logical-name": "dup", "is-interface": true}], "requires": []}]}"#,
		)
		.unwrap();

		assert!(
			collate_modules(&CollateArgs {
				dd_out: dd_out.clone(),
				inputs: vec![a1, a2],
				deps: Vec::new(),
				transitive_deps: Vec::new(),
				provided_modules: Vec::new(),
				transitive_provided_modules: Vec::new(),
				module_file_flag: Some("-fmodule-file={}={}".to_owned()),
				gcm_cache_dir: None,
			})
			.is_err()
		);
		assert!(!dd_out.exists(), "should not leave partial dd file on error");

		let _ = fs::remove_dir_all(&dir);
	}
}
