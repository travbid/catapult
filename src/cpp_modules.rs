use std::{
	fs,
	path::{Path, PathBuf},
};

use serde::Deserialize;

pub const STD_STD_TARGET: &str = "std.std";
pub const STD_COMPAT_TARGET: &str = "std.compat";
pub const STD_MODULE_STD: &str = "std";
pub const STD_MODULE_COMPAT: &str = "std.compat";

pub struct CppStdModuleSources {
	pub std: PathBuf,
	pub compat: PathBuf,
	pub include_dirs: Vec<PathBuf>,
}

pub fn is_std_target_name(name: &str) -> bool {
	matches!(name, STD_STD_TARGET | STD_COMPAT_TARGET)
}

pub fn std_logical_name_for_target(target_name: &str) -> Option<&'static str> {
	match target_name {
		STD_STD_TARGET => Some(STD_MODULE_STD),
		STD_COMPAT_TARGET => Some(STD_MODULE_COMPAT),
		_ => None,
	}
}

pub fn std_target_name_for_logical_name(logical_name: &str) -> Option<&'static str> {
	match logical_name {
		STD_MODULE_STD => Some(STD_STD_TARGET),
		STD_MODULE_COMPAT => Some(STD_COMPAT_TARGET),
		_ => None,
	}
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

pub fn parse_std_modules_json(json_path: &Path) -> Result<CppStdModuleSources, String> {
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
		std_source.ok_or_else(|| format!("Missing \"{}\" module entry in {}", STD_MODULE_STD, json_path.display()))?;
	let compat = compat_source
		.ok_or_else(|| format!("Missing \"{}\" module entry in {}", STD_MODULE_COMPAT, json_path.display()))?;

	Ok(CppStdModuleSources { std, compat, include_dirs })
}

fn resolve_manifest_path(base_dir: &Path, raw: &str) -> PathBuf {
	let joined = base_dir.join(raw);
	fs::canonicalize(&joined).unwrap_or(joined)
}
