use std::{
	collections::{HashSet, VecDeque},
	fs,
	io::{self, Write},
	path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::{
	generator::ninja::NinjaPath,
	imported_library::{ImportedModuleUnit, StdModule},
	misc::{index_map::IndexMap, index_set::IndexSet},
};

#[derive(Deserialize)]
struct ModulesManifest {
	version: Option<u32>,
	library: Option<String>,
	modules: Option<Vec<P3286ModuleEntry>>,
	// MSVC STL's pre-P3286 modules.json uses `module-sources` (paired with `library`) instead of `modules`.
	#[serde(rename = "module-sources")]
	module_sources: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct P3286ModuleEntry {
	#[serde(rename = "logical-name")]
	logical_name: String,
	#[serde(rename = "source-path")]
	source_path: String,
	#[serde(rename = "is-interface", default)]
	is_interface: Option<bool>,
	#[serde(rename = "local-arguments", default)]
	local_arguments: Option<P3286LocalArgs>,
}

#[derive(Deserialize, Default)]
struct P3286LocalArgs {
	#[serde(rename = "include-directories", default)]
	include_directories: Vec<String>,
	#[serde(rename = "system-include-directories", default)]
	system_include_directories: Vec<String>,
	#[serde(default)]
	definitions: Vec<serde_json::Value>,
}

fn resolve_manifest_path(base_dir: &Path, raw: &str) -> PathBuf {
	let joined = base_dir.join(raw);
	fs::canonicalize(&joined).unwrap_or(joined)
}

// TODO: Reuse this P3286 parser for Common Package Specification (CPS) cpp_module_metadata files.
fn parse_p3286_modules(
	base_dir: &Path,
	json_path: &Path,
	version: Option<u32>,
	modules: Vec<P3286ModuleEntry>,
) -> Result<Vec<ImportedModuleUnit>, String> {
	if version != Some(1) {
		return Err(format!("Unsupported P3286 modules manifest version: {} ({:?})", json_path.display(), version));
	}

	let mut units = Vec::with_capacity(modules.len());
	let mut missing = Vec::new();
	for module in modules {
		if module.is_interface == Some(false) {
			return Err(format!(
				"Non-interface P3286 module units are not supported: {} ({})",
				module.logical_name,
				json_path.display()
			));
		}
		let source_path = resolve_manifest_path(base_dir, &module.source_path);
		if !source_path.exists() {
			missing.push(source_path.display().to_string());
		}
		let mut system_include_dirs = IndexSet::new();
		if let Some(local_args) = module.local_arguments {
			if !local_args.include_directories.is_empty() || !local_args.definitions.is_empty() {
				return Err(format!(
					"Unsupported P3286 local-arguments entries: {} ({})",
					module.logical_name,
					json_path.display()
				));
			}
			for dir in local_args.system_include_directories {
				system_include_dirs.insert(resolve_manifest_path(base_dir, &dir));
			}
		}
		units.push(ImportedModuleUnit {
			logical_name: module.logical_name,
			source_path,
			system_include_dirs: system_include_dirs.into_iter().collect(),
			extra_compile_flags: Vec::new(),
		});
	}

	if !missing.is_empty() {
		return Err(format!("Missing module sources in manifest: {} ({})", missing.join(", "), json_path.display()));
	}

	Ok(units)
}

pub(crate) fn parse_std_modules_json(json_path: &Path) -> Result<Vec<ImportedModuleUnit>, String> {
	let base_dir = json_path
		.parent()
		.ok_or_else(|| format!("Invalid modules manifest path: {}", json_path.display()))?;
	let content = fs::read_to_string(json_path)
		.map_err(|e| format!("Could not read modules manifest: {} ({})", json_path.display(), e))?;
	let manifest: ModulesManifest = serde_json::from_str(&content)
		.map_err(|e| format!("Could not parse modules manifest: {} ({})", json_path.display(), e))?;

	let units = if let Some(modules) = manifest.modules {
		parse_p3286_modules(base_dir, json_path, manifest.version, modules)?
	} else if let Some(module_sources) = manifest.module_sources {
		// MSVC STL shipped a pre-P3286 modules.json schema with `"library": "microsoft/STL"`
		// and a flat `"module-sources"` list. That schema does not include logical module names.
		// Catapult infers each logical name from the `.ixx` filename below.
		if manifest.library.as_deref() != Some("microsoft/STL") {
			return Err(format!(
				"Unsupported modules manifest library: {} ({:?})",
				json_path.display(),
				manifest.library
			));
		}
		if manifest.version != Some(1) {
			return Err(format!(
				"Unsupported MSVC STL modules manifest version: {} ({:?})",
				json_path.display(),
				manifest.version
			));
		}
		let mut units = Vec::new();
		let mut missing = Vec::new();
		for source in module_sources {
			let logical_name = match Path::new(&source).file_name().and_then(|name| name.to_str()) {
				Some(name) if name.eq_ignore_ascii_case("std.ixx") => StdModule::Std.logical_name(),
				Some(name) if name.eq_ignore_ascii_case("std.compat.ixx") => StdModule::Compat.logical_name(),
				// Catapult ignores other entries so future Visual Studio additions do not break manifest parsing.
				_ => continue,
			};
			let source_path = resolve_manifest_path(base_dir, &source);
			if !source_path.exists() {
				missing.push(source_path.display().to_string());
			}
			units.push(ImportedModuleUnit {
				logical_name: logical_name.to_owned(),
				source_path,
				system_include_dirs: Vec::new(),
				extra_compile_flags: Vec::new(),
			});
		}
		if !missing.is_empty() {
			return Err(format!(
				"Missing standard library module sources: {} ({})",
				missing.join(", "),
				json_path.display()
			));
		}
		units
	} else {
		return Err(format!("Unrecognized modules manifest format: {}", json_path.display()));
	};

	for required in [StdModule::Std, StdModule::Compat] {
		if !units.iter().any(|unit| unit.logical_name == required.logical_name()) {
			return Err(format!(
				"Missing module entry in modules manifest: {} ({})",
				required.logical_name(),
				json_path.display()
			));
		}
	}

	Ok(units)
}

#[derive(Debug)]
pub enum CollateBmiMode {
	ModuleFileFlag(String),
	ModuleMapperExt(String),
	GcmCacheDir(PathBuf),
}

#[derive(Debug)]
pub struct CollateArgs {
	pub dyndep_out: PathBuf,
	pub module_inputs: Vec<PathBuf>,
	pub cpp_inputs: Vec<PathBuf>,
	pub deps: Vec<PathBuf>,
	pub transitive_deps: Vec<PathBuf>,
	pub bmi_mode: CollateBmiMode,
}

#[derive(Deserialize)]
struct ScanDepsJson {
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
	provides: Vec<String>,
	implicit_outputs: Vec<String>,
	direct_requires: Vec<String>,
}

struct ResolvedRule<'a> {
	primary_output: &'a str,
	provides: &'a [String],
	implicit_outputs: &'a [String],
	resolved: Vec<(&'a str, &'a str)>,
}

fn escape_rsp_arg(arg: &str) -> String {
	// Replacing backslashes with forward slashes on Windows works with both Windows and GNU response-file tokenizers.
	// On non-Windows hosts, Clang parses response files with GNU-style backslash escapes.
	#[cfg(windows)]
	let escaped = arg.replace('\\', "/");
	#[cfg(not(windows))]
	let escaped = arg.replace('\\', "\\\\");
	if !escaped.chars().any(|ch| ch.is_whitespace() || ch == '"' || ch == '\'') {
		return escaped;
	}
	format!("\"{}\"", escaped.replace('"', "\\\""))
}

pub fn collate_modules(args: &CollateArgs) -> Result<(), String> {
	enum ParsedBmiMode<'a> {
		ModuleFileFlag(&'a str, &'a str, &'a str),
		ModuleMapperExt(&'a str),
		GcmCacheDir(&'a Path),
	}

	let bmi_mode = match &args.bmi_mode {
		CollateBmiMode::ModuleFileFlag(template) => {
			let parts: Vec<&str> = template.split("{}").collect();
			if parts.len() != 3 {
				return Err(format!("Module file flag must contain exactly two '{{}}' placeholders: {}", template));
			}
			ParsedBmiMode::ModuleFileFlag(parts[0], parts[1], parts[2])
		}
		CollateBmiMode::ModuleMapperExt(ext) => {
			if ext.is_empty() || ext.contains(['\n', '\r', '|']) {
				return Err(format!("Invalid module mapper extension: {ext:?}"));
			}
			ParsedBmiMode::ModuleMapperExt(ext.as_str())
		}
		CollateBmiMode::GcmCacheDir(dir) => ParsedBmiMode::GcmCacheDir(dir.as_path()),
	};

	// Both maps associate a module's logical name with its producer rule's primary output path.
	// In Clang precompile mode, that path is the precompiled .pcm file.
	// In GCC module-mapper and compiler-cache modes, that path is the .o object file that also writes the .gcm output.
	let mut direct_providers = IndexMap::<String, String>::new();
	let mut all_providers = IndexMap::<String, String>::new();
	let mut module_requires = IndexMap::<String, Vec<String>>::new();

	for dep_path in &args.deps {
		let scan = read_scan_deps_json(dep_path)?;
		for rule in scan.rules {
			register_rule_providers(&rule, Some(&mut direct_providers), &mut all_providers, &mut module_requires)?;
		}
	}

	for dep_path in &args.transitive_deps {
		let scan = read_scan_deps_json(dep_path)?;
		for rule in scan.rules {
			register_rule_providers(&rule, None, &mut all_providers, &mut module_requires)?;
		}
	}

	// Catapult trusts the scanner to emit a rule for each input file.
	// If `rules` is empty, Ninja rejects the missing entry when it loads the dyndep file.
	let mut input_rules = Vec::<InputRuleInfo>::new();
	for input_path in &args.module_inputs {
		let scan = read_scan_deps_json(input_path)?;
		for rule in scan.rules {
			register_rule_providers(&rule, Some(&mut direct_providers), &mut all_providers, &mut module_requires)?;
			let provides: Vec<String> = rule.provides.iter().map(|p| p.logical_name.clone()).collect();
			let implicit_outputs = match bmi_mode {
				ParsedBmiMode::ModuleMapperExt(ext) => {
					if provides.len() > 1 {
						return Err(format!(
							"A single module unit cannot provide multiple modules: {}",
							rule.primary_output
						));
					}
					if provides.is_empty() {
						Vec::new()
					} else {
						vec![format!("{}{}", rule.primary_output, ext)]
					}
				}
				ParsedBmiMode::GcmCacheDir(gcm_dir) => rule
					.provides
					.iter()
					.map(|provide| {
						// GCC's default module mapper replaces ':' with '-' for partition files in gcm.cache.
						// Catapult mirrors that naming so Ninja's dyndep implicit output matches the file that GCC writes.
						let filename = format!("{}.gcm", provide.logical_name.replace(':', "-"));
						let path = gcm_dir.join(filename);
						path.to_str()
							.map(str::to_owned)
							.ok_or_else(|| format!("GCM cache path is not valid UTF-8: {}", path.display()))
					})
					.collect::<Result<Vec<_>, _>>()?,
				ParsedBmiMode::ModuleFileFlag(..) => Vec::new(),
			};
			let direct_requires = named_module_requires(&rule.requires)?;
			input_rules.push(InputRuleInfo {
				primary_output: rule.primary_output,
				provides,
				implicit_outputs,
				direct_requires,
			});
		}
	}
	for input_path in &args.cpp_inputs {
		let scan = read_scan_deps_json(input_path)?;
		for rule in scan.rules {
			if let Some(provide) = rule.provides.first() {
				return Err(format!(
					"Source file provides a C++ module but is not configured as a module unit: {} ({})",
					provide.logical_name, rule.primary_output
				));
			}
			let direct_requires = named_module_requires(&rule.requires)?;
			input_rules.push(InputRuleInfo {
				primary_output: rule.primary_output,
				provides: Vec::new(),
				implicit_outputs: Vec::new(),
				direct_requires,
			});
		}
	}

	// Resolve and validate all rules before writing any files to disk.
	let mut resolved_rules = Vec::<ResolvedRule<'_>>::with_capacity(input_rules.len());
	let mut validation_errors = Vec::<String>::new();

	for rule in &input_rules {
		let mut rule_has_errors = false;
		let mut seen_missing = HashSet::<&str>::new();
		for req in &rule.direct_requires {
			if direct_providers.get(req).is_none() {
				rule_has_errors = true;
				if seen_missing.insert(req.as_str()) {
					if all_providers.get(req).is_some() {
						validation_errors.push(format!(
							"Required module is a private transitive dependency: {} (required by {})",
							req, rule.primary_output
						));
					} else if StdModule::from_logical_name(req).is_some() {
						validation_errors.push(format!(
							"Required standard library module not linked: {} (required by {})",
							req, rule.primary_output
						));
					} else {
						validation_errors
							.push(format!("Required module not found: {} (required by {})", req, rule.primary_output));
					}
				}
			}
		}
		if rule_has_errors {
			continue;
		}

		// Expand transitive module requirements because compilers need BMI mappings for indirect imports.
		let mut visited = HashSet::<&str>::new();
		let mut queue = VecDeque::<&str>::new();
		let mut resolved = Vec::<(&str, &str)>::new();
		for req in &rule.direct_requires {
			if visited.insert(req.as_str()) {
				queue.push_back(req.as_str());
			}
		}
		while let Some(logical_name) = queue.pop_front() {
			let path = match all_providers.get(logical_name) {
				Some(path) => path.as_str(),
				None => {
					rule_has_errors = true;
					if StdModule::from_logical_name(logical_name).is_some() {
						validation_errors.push(format!(
							"Transitive required standard library module not linked: {} (required by {})",
							logical_name, rule.primary_output
						));
					} else {
						validation_errors.push(format!(
							"Transitive required module not found: {} (required by {})",
							logical_name, rule.primary_output
						));
					}
					continue;
				}
			};
			if path == rule.primary_output {
				rule_has_errors = true;
				validation_errors.push(format!("Cyclic module dependency: {}", logical_name));
				continue;
			}
			resolved.push((logical_name, path));
			if let Some(trans_reqs) = module_requires.get(logical_name) {
				for trans in trans_reqs {
					if visited.insert(trans.as_str()) {
						queue.push_back(trans.as_str());
					}
				}
			}
		}
		if rule_has_errors {
			continue;
		}

		resolved_rules.push(ResolvedRule {
			primary_output: rule.primary_output.as_str(),
			provides: &rule.provides,
			implicit_outputs: &rule.implicit_outputs,
			resolved,
		});
	}

	if !validation_errors.is_empty() {
		return Err(validation_errors.join("\n"));
	}

	// Build and validate the dyndep file first so invalid Ninja paths fail before any file is written.
	let mut dyndep_content = String::from("ninja_dyndep_version = 1\n\n");
	for rule in &resolved_rules {
		dyndep_content.push_str("build ");
		dyndep_content.push_str(&NinjaPath::new(rule.primary_output)?.escape());
		if !rule.implicit_outputs.is_empty() {
			dyndep_content.push_str(" |");
			for imp_out in rule.implicit_outputs {
				dyndep_content.push(' ');
				dyndep_content.push_str(&NinjaPath::new(imp_out)?.escape());
			}
		}
		dyndep_content.push_str(": dyndep");
		if !rule.resolved.is_empty() {
			dyndep_content.push_str(" |");
			for (_, require_path) in &rule.resolved {
				dyndep_content.push(' ');
				dyndep_content.push_str(&NinjaPath::new(require_path)?.escape());
			}
		}
		dyndep_content.push_str("\n\n");
	}

	let mut staged_files = StagedFiles(VecDeque::new());
	match bmi_mode {
		ParsedBmiMode::ModuleFileFlag(prefix, middle, suffix) => {
			for rule in &resolved_rules {
				let mut modmap_content = String::new();
				for (logical_name, require_path) in &rule.resolved {
					let formatted = format!("{}{}{}{}{}", prefix, logical_name, middle, require_path, suffix);
					modmap_content.push_str(&escape_rsp_arg(&formatted));
					modmap_content.push('\n');
				}
				let modmap_path = PathBuf::from(format!("{}.modmap", rule.primary_output));
				staged_files.stage_if_changed(&modmap_path, &modmap_content)?;
			}
		}
		ParsedBmiMode::ModuleMapperExt(ext) => {
			for rule in &resolved_rules {
				let mut modmap_content = String::new();
				// GCC parses each mapper line as `<module-name> <path>` and reads the path verbatim until newline.
				for logical_name in rule.provides {
					modmap_content.push_str(&format!("{} {}{}\n", logical_name, rule.primary_output, ext));
				}
				for (logical_name, require_path) in &rule.resolved {
					modmap_content.push_str(&format!("{} {}{}\n", logical_name, require_path, ext));
				}
				let modmap_path = PathBuf::from(format!("{}.modmap", rule.primary_output));
				staged_files.stage_if_changed(&modmap_path, &modmap_content)?;
			}
		}
		ParsedBmiMode::GcmCacheDir(_) => {}
	}
	staged_files.stage_if_changed(&args.dyndep_out, &dyndep_content)?;

	while let Some((tmp_path, final_path)) = staged_files.0.front() {
		fs::rename(tmp_path, final_path)
			.map_err(|e| format!("Could not rename file: {} ({})", final_path.display(), e))?;
		staged_files.0.pop_front();
	}

	Ok(())
}

struct StagedFiles(VecDeque<(PathBuf, PathBuf)>);

impl StagedFiles {
	fn stage_if_changed(&mut self, final_path: &Path, content: &str) -> Result<(), String> {
		// Skip writing identical outputs so Ninja restat can prune downstream rebuilds.
		match fs::read_to_string(final_path) {
			Ok(existing) => {
				if existing == content {
					return Ok(());
				}
			}
			Err(e) => {
				if e.kind() != io::ErrorKind::NotFound {
					return Err(format!("Could not read existing file: {} ({})", final_path.display(), e));
				}
			}
		}
		let tmp_path = final_path.with_added_extension("tmp");
		let mut file = fs::File::create(&tmp_path)
			.map_err(|e| format!("Could not create file: {} ({})", tmp_path.display(), e))?;
		self.0.push_back((tmp_path.clone(), final_path.to_path_buf()));
		file.write_all(content.as_bytes())
			.map_err(|e| format!("Could not write file: {} ({})", tmp_path.display(), e))?;
		Ok(())
	}
}

impl Drop for StagedFiles {
	fn drop(&mut self) {
		// Ignore cleanup failures so any original error is preserved.
		for (tmp_path, _) in &self.0 {
			let _ = fs::remove_file(tmp_path);
		}
	}
}

fn read_scan_deps_json(json_path: &Path) -> Result<ScanDepsJson, String> {
	let content = fs::read_to_string(json_path)
		.map_err(|e| format!("Could not read scan file: {} ({})", json_path.display(), e))?;
	serde_json::from_str::<ScanDepsJson>(&content)
		.map_err(|e| format!("Could not parse scan JSON: {} ({})", json_path.display(), e))
}

fn named_module_requires(requires: &[ScanRequire]) -> Result<Vec<String>, String> {
	let mut result = Vec::new();
	for req in requires {
		match req.lookup_method.as_deref() {
			Some("include-angle" | "include-quote") => {
				return Err(format!("C++20 header units are not supported: {}", req.logical_name));
			}
			Some("by-name") => result.push(req.logical_name.clone()),
			// P1689R5 defaults an omitted lookup-method to "by-name", though some scanners omit it for absolute-path header units.
			None => {
				if Path::new(&req.logical_name).is_absolute() {
					return Err(format!("C++20 header units are not supported: {}", req.logical_name));
				}
				result.push(req.logical_name.clone());
			}
			Some(other) => {
				return Err(format!("Unsupported module lookup-method: {}", other));
			}
		}
	}
	Ok(result)
}

fn insert_module_provider(map: &mut IndexMap<String, String>, logical_name: &str, path: &str) -> Result<(), String> {
	if let Some(existing) = map.get(logical_name) {
		if existing != path {
			return Err(format!("Duplicate module provider: {} ({} vs {})", logical_name, existing, path));
		}
		return Ok(());
	}
	map.insert(logical_name.to_owned(), path.to_owned());
	Ok(())
}

fn register_rule_providers(
	rule: &ScanRule,
	mut direct_providers: Option<&mut IndexMap<String, String>>,
	all_providers: &mut IndexMap<String, String>,
	module_requires: &mut IndexMap<String, Vec<String>>,
) -> Result<(), String> {
	if rule.provides.is_empty() {
		return Ok(());
	}
	let reqs = named_module_requires(&rule.requires)?;
	for provide in &rule.provides {
		// Precompile strategies pass a .pcm path, while GCC strategies pass the .o target that produces the .gcm output.
		if let Some(direct) = direct_providers.as_deref_mut() {
			insert_module_provider(direct, &provide.logical_name, &rule.primary_output)?;
		}
		insert_module_provider(all_providers, &provide.logical_name, &rule.primary_output)?;
		module_requires.insert(provide.logical_name.clone(), reqs.clone());
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::atomic::{AtomicUsize, Ordering};

	const MODULE_FILE_FLAG: &str = "-fmodule-file={}={}";

	impl Default for CollateArgs {
		fn default() -> Self {
			Self {
				dyndep_out: PathBuf::new(),
				module_inputs: Vec::new(),
				cpp_inputs: Vec::new(),
				deps: Vec::new(),
				transitive_deps: Vec::new(),
				bmi_mode: CollateBmiMode::ModuleFileFlag(MODULE_FILE_FLAG.to_owned()),
			}
		}
	}

	struct TempDir(PathBuf);

	impl TempDir {
		fn new(prefix: &str) -> Self {
			static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
			let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
			let path = std::env::temp_dir().join(format!("catapult_test_{}_{}_{}", prefix, std::process::id(), id));
			fs::create_dir_all(&path).unwrap();
			Self(path)
		}

		fn join(&self, name: &str) -> PathBuf {
			self.0.join(name)
		}

		fn write_file(&self, name: &str, content: &str) -> PathBuf {
			let path = self.0.join(name);
			fs::write(&path, content).unwrap();
			path
		}
	}

	impl Drop for TempDir {
		fn drop(&mut self) {
			// Ignore cleanup failures so test panic details remain visible.
			let _ = fs::remove_dir_all(&self.0);
		}
	}

	#[test]
	fn parse_std_modules_json_supports_p3286_and_msvc_manifests() {
		let dir = TempDir::new("std_manifest");
		let lib_dir = dir.join("lib");
		let share_dir = dir.join("share").join("libc++").join("v1");
		fs::create_dir_all(&lib_dir).unwrap();
		fs::create_dir_all(&share_dir).unwrap();
		let std_cppm = share_dir.join("std.cppm");
		let compat_cppm = share_dir.join("std.compat.cppm");
		fs::write(&std_cppm, "").unwrap();
		fs::write(&compat_cppm, "").unwrap();

		let p3286_path = lib_dir.join("libc++.modules.json");
		fs::write(
			&p3286_path,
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
		let p3286 = parse_std_modules_json(&p3286_path).unwrap();
		assert_eq!(
			p3286,
			vec![
				ImportedModuleUnit {
					logical_name: "std".to_owned(),
					source_path: fs::canonicalize(&std_cppm).unwrap(),
					system_include_dirs: vec![fs::canonicalize(&share_dir).unwrap()],
					extra_compile_flags: Vec::new(),
				},
				ImportedModuleUnit {
					logical_name: "std.compat".to_owned(),
					source_path: fs::canonicalize(&compat_cppm).unwrap(),
					system_include_dirs: vec![fs::canonicalize(&share_dir).unwrap()],
					extra_compile_flags: Vec::new(),
				},
			]
		);

		let msvc_dir = dir.join("msvc_modules");
		fs::create_dir_all(&msvc_dir).unwrap();
		let std_ixx = msvc_dir.join("std.ixx");
		let compat_ixx = msvc_dir.join("std.compat.ixx");
		fs::write(&std_ixx, "").unwrap();
		fs::write(&compat_ixx, "").unwrap();
		let msvc_path = msvc_dir.join("modules.json");
		fs::write(
			&msvc_path,
			r#"{
				"version": 1,
				"revision": 0,
				"library": "microsoft/STL",
				"module-sources": ["std.ixx", "std.compat.ixx"]
			}"#,
		)
		.unwrap();
		let msvc = parse_std_modules_json(&msvc_path).unwrap();
		assert_eq!(
			msvc,
			vec![
				ImportedModuleUnit {
					logical_name: "std".to_owned(),
					source_path: fs::canonicalize(&std_ixx).unwrap(),
					system_include_dirs: Vec::new(),
					extra_compile_flags: Vec::new(),
				},
				ImportedModuleUnit {
					logical_name: "std.compat".to_owned(),
					source_path: fs::canonicalize(&compat_ixx).unwrap(),
					system_include_dirs: Vec::new(),
					extra_compile_flags: Vec::new(),
				},
			]
		);

		let invalid_cases = [
			(
				"missing_compat.json",
				r#"{"version": 1, "modules": [{"logical-name": "std", "source-path": "../share/libc++/v1/std.cppm"}]}"#,
			),
			(
				"missing_file.json",
				r#"{"version": 1, "modules": [{"logical-name": "std", "source-path": "nope.cppm"}, {"logical-name": "std.compat", "source-path": "nope2.cppm"}]}"#,
			),
			(
				"bad_p3286_ver.json",
				r#"{"version": 2, "modules": [{"logical-name": "std", "source-path": "../share/libc++/v1/std.cppm"}, {"logical-name": "std.compat", "source-path": "../share/libc++/v1/std.compat.cppm"}]}"#,
			),
			(
				"non_interface.json",
				r#"{"version": 1, "modules": [{"logical-name": "std", "source-path": "../share/libc++/v1/std.cppm", "is-interface": false}, {"logical-name": "std.compat", "source-path": "../share/libc++/v1/std.compat.cppm"}]}"#,
			),
			(
				"unsupported_include_dirs.json",
				r#"{"version": 1, "modules": [{"logical-name": "std", "source-path": "../share/libc++/v1/std.cppm", "local-arguments": {"include-directories": ["../share/libc++/v1"]}}, {"logical-name": "std.compat", "source-path": "../share/libc++/v1/std.compat.cppm"}]}"#,
			),
			(
				"unsupported_definitions.json",
				r#"{"version": 1, "modules": [{"logical-name": "std", "source-path": "../share/libc++/v1/std.cppm", "local-arguments": {"definitions": [{"name": "FOO"}]}}, {"logical-name": "std.compat", "source-path": "../share/libc++/v1/std.compat.cppm"}]}"#,
			),
			(
				"bad_msvc_ver.json",
				r#"{"version": 2, "library": "microsoft/STL", "module-sources": ["std.ixx", "std.compat.ixx"]}"#,
			),
			("unknown_fmt.json", r#"{"version": 1}"#),
		];
		for (name, json) in invalid_cases {
			let path = lib_dir.join(name);
			fs::write(&path, json).unwrap();
			assert!(parse_std_modules_json(&path).is_err(), "expected error for {name}");
		}
	}

	#[test]
	fn escape_rsp_arg_handles_special_chars() {
		assert_eq!(escape_rsp_arg("-fmodule-file=m=/usr/build/m.pcm"), "-fmodule-file=m=/usr/build/m.pcm");
		#[cfg(windows)]
		assert_eq!(escape_rsp_arg(r"-fmodule-file=m=C:\my dir\m.pcm"), r#""-fmodule-file=m=C:/my dir/m.pcm""#);
		#[cfg(not(windows))]
		assert_eq!(escape_rsp_arg(r"-fmodule-file=m=/my dir/a\b.pcm"), r#""-fmodule-file=m=/my dir/a\\b.pcm""#);
	}

	mod visibility_and_restat {
		use super::*;

		struct Fixture {
			dir: TempDir,
			a_json: PathBuf,
			b_json: PathBuf,
			main_json: PathBuf,
			main_obj: PathBuf,
			dyndep_out: PathBuf,
		}

		impl Fixture {
			fn new(name: &str) -> Self {
				let dir = TempDir::new(name);
				let main_obj = dir.join("main.o");
				let a_json = dir.write_file(
					"a.json",
					r#"{"rules": [{"primary-output": "/build/a.pcm", "provides": [{"logical-name": "A", "is-interface": true}], "requires": []}]}"#,
				);
				let b_json = dir.write_file(
					"b.json",
					r#"{"rules": [{"primary-output": "/build/b.pcm", "provides": [{"logical-name": "B", "is-interface": true}], "requires": [{"logical-name": "A", "lookup-method": "by-name"}]}]}"#,
				);
				let main_json = dir.write_file(
					"main.json",
					&serde_json::json!({
						"rules": [{
							"primary-output": main_obj.to_string_lossy(),
							"provides": [],
							"requires": [{"logical-name": "B", "lookup-method": "by-name"}]
						}]
					})
					.to_string(),
				);
				let dyndep_out = dir.join("exe.dd");
				Self { dir, a_json, b_json, main_json, main_obj, dyndep_out }
			}

			fn collate(&self, cpp_input: PathBuf) -> Result<(), String> {
				collate_modules(&CollateArgs {
					dyndep_out: self.dyndep_out.clone(),
					cpp_inputs: vec![cpp_input],
					deps: vec![self.b_json.clone()],
					transitive_deps: vec![self.a_json.clone()],
					..Default::default()
				})
			}

			fn modmap_path(&self) -> PathBuf {
				PathBuf::from(format!("{}.modmap", self.main_obj.display()))
			}
		}

		#[test]
		fn resolves_transitive_deps_into_dyndep_and_modmap() {
			let f = Fixture::new("collate_trans");
			// B is directly visible and A is private-transitive, so importing B resolves both B and A.
			f.collate(f.main_json.clone()).unwrap();

			let dd = fs::read_to_string(&f.dyndep_out).unwrap();
			assert!(dd.contains("/build/b.pcm"), "dd missing b.pcm: {}", dd);
			assert!(dd.contains("/build/a.pcm"), "dd missing a.pcm: {}", dd);

			let mm = fs::read_to_string(f.modmap_path()).unwrap();
			assert!(mm.contains("-fmodule-file=B=/build/b.pcm"));
			assert!(mm.contains("-fmodule-file=A=/build/a.pcm"));
		}

		#[test]
		fn preserves_mtimes_for_restat_on_unchanged_inputs() {
			let f = Fixture::new("collate_restat");
			f.collate(f.main_json.clone()).unwrap();

			let modmap_path = f.modmap_path();
			let old_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
			for path in [&f.dyndep_out, &modmap_path] {
				fs::OpenOptions::new()
					.write(true)
					.open(path)
					.unwrap()
					.set_modified(old_time)
					.unwrap();
			}

			// Re-running with identical inputs preserves mtimes so Ninja restat prunes rebuilds.
			f.collate(f.main_json.clone()).unwrap();
			assert_eq!(fs::metadata(&f.dyndep_out).unwrap().modified().unwrap(), old_time);
			assert_eq!(fs::metadata(&modmap_path).unwrap().modified().unwrap(), old_time);
		}

		#[test]
		fn reports_private_transitive_and_unknown_imports() {
			let f = Fixture::new("collate_missing");
			let direct_a = f.dir.write_file(
				"direct_a.json",
				&serde_json::json!({
					"rules": [{
						"primary-output": f.main_obj.to_string_lossy(),
						"provides": [],
						"requires": [
							{"logical-name": "A", "lookup-method": "by-name"},
							{"logical-name": "missing_mod", "lookup-method": "by-name"}
						]
					}]
				})
				.to_string(),
			);
			let err = f.collate(direct_a).unwrap_err();
			assert_eq!(err.lines().count(), 2);
		}

		#[test]
		fn emits_module_mapper_and_implicit_bmi_output() {
			let dir = TempDir::new("collate_gcc");
			let dep_json = dir.write_file(
				"dep.json",
				r#"{"rules": [{"primary-output": "/build dir/dep.o", "provides": [{"logical-name": "dep"}]}]}"#,
			);
			let mod_obj = dir.join("src a.o");
			let mod_json = dir.write_file(
				"src_a.json",
				&serde_json::json!({
					"rules": [{
						"primary-output": mod_obj.to_string_lossy(),
						"provides": [{"logical-name": "my.mod:part"}],
						"requires": [{"logical-name": "dep"}]
					}]
				})
				.to_string(),
			);
			let dyndep_out = dir.join("lib.dd");

			collate_modules(&CollateArgs {
				dyndep_out: dyndep_out.clone(),
				module_inputs: vec![mod_json],
				deps: vec![dep_json],
				bmi_mode: CollateBmiMode::ModuleMapperExt(".gcm".to_owned()),
				..Default::default()
			})
			.unwrap();

			let mod_obj_str = mod_obj.to_str().unwrap();
			let dd = fs::read_to_string(&dyndep_out).unwrap();
			let expected_obj = NinjaPath::new(mod_obj_str).unwrap().escape();
			let expected_gcm = NinjaPath::new(&format!("{mod_obj_str}.gcm")).unwrap().escape();
			let expected_dep = NinjaPath::new("/build dir/dep.o").unwrap().escape();
			assert!(
				dd.contains(&format!("build {expected_obj} | {expected_gcm}: dyndep | {expected_dep}")),
				"unexpected dd: {dd}"
			);

			let modmap = fs::read_to_string(format!("{mod_obj_str}.modmap")).unwrap();
			assert_eq!(modmap, format!("my.mod:part {mod_obj_str}.gcm\ndep /build dir/dep.o.gcm\n"));
		}

		#[test]
		fn emits_gcm_cache_implicit_outputs_without_modmap() {
			let dir = TempDir::new("collate_gcc_cache");
			let dep_json = dir.write_file(
				"dep.json",
				r#"{"rules": [{"primary-output": "/build/dep.o", "provides": [{"logical-name": "dep"}]}]}"#,
			);
			let mod_obj = dir.join("src_a.o");
			let mod_json = dir.write_file(
				"src_a.json",
				&serde_json::json!({
					"rules": [{
						"primary-output": mod_obj.to_string_lossy(),
						"provides": [{"logical-name": "my.mod:part"}],
						"requires": [{"logical-name": "dep"}]
					}]
				})
				.to_string(),
			);
			let dyndep_out = dir.join("lib.dd");
			let gcm_dir = PathBuf::from("/build/gcm.cache");

			collate_modules(&CollateArgs {
				dyndep_out: dyndep_out.clone(),
				module_inputs: vec![mod_json],
				deps: vec![dep_json],
				bmi_mode: CollateBmiMode::GcmCacheDir(gcm_dir.clone()),
				..Default::default()
			})
			.unwrap();

			let dd = fs::read_to_string(&dyndep_out).unwrap();
			let expected_gcm = NinjaPath::new(gcm_dir.join("my.mod-part.gcm").to_str().unwrap())
				.unwrap()
				.escape();
			let expected_obj = NinjaPath::new(mod_obj.to_str().unwrap()).unwrap().escape();
			assert!(
				dd.contains(&format!("build {expected_obj} | {expected_gcm}: dyndep | /build/dep.o")),
				"unexpected dd: {dd}"
			);
			assert!(!PathBuf::from(format!("{}.modmap", mod_obj.display())).exists());
		}
	}

	mod validation {
		use super::*;

		#[test]
		fn duplicate_provider_leaves_no_partial_dd() {
			let dir = TempDir::new("collate_dup");
			let a1 = dir.write_file(
				"a1.json",
				r#"{"rules": [{"primary-output": "/build/a1.pcm", "provides": [{"logical-name": "dup", "is-interface": true}], "requires": []}]}"#,
			);
			let a2 = dir.write_file(
				"a2.json",
				r#"{"rules": [{"primary-output": "/build/a2.pcm", "provides": [{"logical-name": "dup", "is-interface": true}], "requires": []}]}"#,
			);
			let dyndep_out = dir.join("lib.dd");

			assert!(
				collate_modules(&CollateArgs {
					dyndep_out: dyndep_out.clone(),
					module_inputs: vec![a1, a2],
					..Default::default()
				})
				.is_err()
			);
			assert!(!dyndep_out.exists(), "should not leave partial dd file on error");
		}

		#[test]
		fn rejects_cyclic_module_dependency() {
			let dir = TempDir::new("collate_cycle");
			let cycle_a = dir.write_file(
				"cycle_a.json",
				r#"{"rules": [{"primary-output": "/build/a.pcm", "provides": [{"logical-name": "A"}], "requires": [{"logical-name": "B"}]}]}"#,
			);
			let cycle_b = dir.write_file(
				"cycle_b.json",
				r#"{"rules": [{"primary-output": "/build/b.pcm", "provides": [{"logical-name": "B"}], "requires": [{"logical-name": "A"}]}]}"#,
			);
			assert!(
				collate_modules(&CollateArgs {
					dyndep_out: dir.join("cycle.dd"),
					module_inputs: vec![cycle_a, cycle_b],
					..Default::default()
				})
				.is_err()
			);
		}

		#[test]
		fn rejects_invalid_bmi_mode_config() {
			let dir = TempDir::new("collate_bad_flag");
			let valid_input = dir.write_file("valid.json", r#"{"rules": [{"primary-output": "/build/main.o"}]}"#);
			assert!(
				collate_modules(&CollateArgs {
					dyndep_out: dir.join("bad_flag.dd"),
					cpp_inputs: vec![valid_input.clone()],
					bmi_mode: CollateBmiMode::ModuleFileFlag("-fmodule-file={}".to_owned()),
					..Default::default()
				})
				.is_err()
			);
			assert!(
				collate_modules(&CollateArgs {
					dyndep_out: dir.join("empty_ext.dd"),
					cpp_inputs: vec![valid_input],
					bmi_mode: CollateBmiMode::ModuleMapperExt(String::new()),
					..Default::default()
				})
				.is_err()
			);
		}

		#[test]
		fn rejects_invalid_cpp_scan_inputs() {
			let dir = TempDir::new("collate_invalid_scans");
			let cases = [
				("missing_rules", "{}"),
				("empty_primary", r#"{"rules": [{"primary-output": ""}]}"#),
				(
					"header_unit",
					r#"{"rules": [{"primary-output": "/build/main.o", "requires": [{"logical-name": "vector", "lookup-method": "include-angle"}]}]}"#,
				),
				(
					"bad_lookup",
					r#"{"rules": [{"primary-output": "/build/main.o", "requires": [{"logical-name": "M", "lookup-method": "unknown"}]}]}"#,
				),
				(
					"cpp_provider",
					r#"{"rules": [{"primary-output": "/build/part.cpp.o", "provides": [{"logical-name": "M:part", "is-interface": false}]}]}"#,
				),
			];
			for (name, json) in cases {
				let scan = dir.write_file(&format!("{name}.json"), json);
				assert!(
					collate_modules(&CollateArgs {
						dyndep_out: dir.join(&format!("{name}.dd")),
						cpp_inputs: vec![scan],
						..Default::default()
					})
					.is_err(),
					"expected collate_modules to reject case: {}",
					name
				);
			}
		}
	}
}
