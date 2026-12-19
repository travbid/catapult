use std::{fs, io::Write, path};

use clap::ArgMatches;
use serde::Deserialize;
use serde_json;

use catapult::misc::index_map::IndexMap;

const STD_STD_TARGET: &str = "std";
const STD_COMPAT_TARGET: &str = "std.compat";

#[derive(Deserialize)]
struct ScanDeps {
	pub rules: Vec<Rule>,
}

#[derive(Deserialize)]
struct Rule {
	#[serde(rename = "primary-output")]
	pub primary_output: String,
	#[serde(rename = "requires", default)]
	pub requires: Vec<Require>,
	#[serde(rename = "provides", default)]
	pub provides: Vec<Provide>,
}

#[derive(Deserialize)]
struct Require {
	#[serde(rename = "logical-name")]
	pub logical_name: String,
}

#[derive(Deserialize)]
struct Provide {
	// #[serde(rename = "is-interface")]
	// pub is_interface: bool,
	#[serde(rename = "logical-name")]
	pub logical_name: String,
	// #[serde(rename = "source-path")]
	// pub source_path: Option<String>,
}

pub(crate) fn handle_collate_command(matches: &ArgMatches) -> Result<(), ()> {
	let out_dd_path = matches.get_one::<String>("dd-out").unwrap();
	// let out_mm_path = matches.get_one::<String>("modmap-out").unwrap();
	let inputs = matches.get_many::<String>("in").unwrap();
	let deps = matches.get_many::<String>("dep").unwrap();
	let provided_modules = matches
		.get_many::<String>("provided-module")
		.into_iter()
		.flatten()
		.map(|x| parse_module_arg(x, "provided-module"))
		.collect::<Result<Vec<_>, _>>()?;
	let module_file_flag = matches.get_one::<String>("module-file-flag");

	let tmp_dd_path = path::PathBuf::from(out_dd_path).with_added_extension("tmp");
	let mut out_dd_file = match fs::File::create(&tmp_dd_path) {
		Ok(x) => x,
		Err(e) => {
			eprintln!("Error creating file at \"{}\": {}", tmp_dd_path.display(), e);
			return Err(());
		}
	};

	if let Err(e) = out_dd_file.write(b"ninja_dyndep_version = 1\n\n") {
		eprintln!("Error writing file at \"{}\": {}", tmp_dd_path.display(), e);
		return Err(());
	}

	let mut pcm_map = IndexMap::new();
	let mut require_map = IndexMap::new();

	for (logical_name, path) in provided_modules {
		pcm_map.insert(logical_name, path);
	}

	for dep in deps {
		println!("Dep: {}", dep);
		let json_path = path::PathBuf::from(dep);
		let in_file = match fs::File::open(&json_path) {
			Ok(f) => f,
			Err(e) => {
				eprintln!("Error opening file at \"{}\": {}", json_path.display(), e);
				return Err(());
			}
		};
		let scan_deps = match serde_json::from_reader::<fs::File, ScanDeps>(in_file) {
			Ok(data) => data,
			Err(e) => {
				eprintln!("Error reading file at \"{}\": {}", json_path.display(), e);
				return Err(());
			}
		};
		for rule in scan_deps.rules {
			println!("Rule: {}", rule.primary_output);
			for provide in &rule.provides {
				println!("  Provide: {}", provide.logical_name);
			}
			if rule.provides.is_empty() {
				// eprintln!("Error: No provides for dep rule: {}", rule.primary_output);
				// return Err(());
				continue;
			}
			if rule.provides.len() > 1 {
				eprintln!("Error: Multiple provides for deprule: {}", rule.primary_output);
				return Err(());
			}
			let provide = &rule.provides[0];
			pcm_map.insert(provide.logical_name.clone(), rule.primary_output.clone());
		}
	}

	for input in inputs {
		println!("Input: {}", input);
		let json_path = path::PathBuf::from(input);
		let in_file = match fs::File::open(&json_path) {
			Ok(f) => f,
			Err(e) => {
				eprintln!("Error opening file at \"{}\": {}", json_path.display(), e);
				return Err(());
			}
		};
		let scan_deps = match serde_json::from_reader::<fs::File, ScanDeps>(in_file) {
			Ok(data) => data,
			Err(e) => {
				eprintln!("Error reading file at \"{}\": {}", json_path.display(), e);
				return Err(());
			}
		};
		for rule in scan_deps.rules {
			println!("Rule: {}", rule.primary_output);
			for provide in &rule.provides {
				println!("  Provide: {}", provide.logical_name);
			}
			if !rule.provides.is_empty() {
				if rule.provides.len() > 1 {
					eprintln!("Error: Multiple provides for rule: {}", rule.primary_output);
					return Err(());
				}
				let provide = &rule.provides[0];
				pcm_map.insert(provide.logical_name.clone(), rule.primary_output.clone());
			}
			let mut require_names = Vec::new();
			for require in rule.requires {
				println!("  Require: {}", require.logical_name);
				if is_header_unit_require(&require.logical_name) {
					continue;
				}
				require_names.push(require.logical_name);
			}
			require_map.insert(rule.primary_output, require_names);
		}
	}

	for (primary_output, require_names) in require_map {
		let out_mm_path = path::PathBuf::from(&primary_output).with_added_extension("modmap");
		let tmp_mm_path = path::PathBuf::from(&primary_output).with_added_extension("tmp");
		let mut out_mm_file = match fs::File::create(&tmp_mm_path) {
			Ok(x) => x,
			Err(e) => {
				eprintln!("Error creating file at \"{}\": {}", tmp_mm_path.display(), e);
				return Err(());
			}
		};

		if let Err(e) = write!(out_dd_file, "build {}: dyndep", primary_output) {
			eprintln!("Error writing file at \"{}\": {}", tmp_dd_path.display(), e);
			return Err(());
		}
		if !require_names.is_empty() {
			if let Err(e) = write!(out_dd_file, " |") {
				eprintln!("Error writing file at \"{}\": {}", tmp_dd_path.display(), e);
				return Err(());
			}
		}

		for logical_name in require_names {
			let require_path = match pcm_map.get(&logical_name) {
				Some(path) => path,
				None => {
					if logical_name == STD_STD_TARGET {
						eprintln!("Error: Require not found: std. Add std.std to this target's links.");
					} else if logical_name == STD_COMPAT_TARGET {
						eprintln!("Error: Require not found: std.compat. Add std.compat to this target's links.");
					} else {
						eprintln!("Error: Require not found: {}", logical_name);
					}
					return Err(());
				}
			};
			if let Some(module_file_flag) = module_file_flag {
				if let Err(e) =
					writeln!(out_mm_file, "{}", format_module_file_flag(module_file_flag, &logical_name, require_path))
				{
					eprintln!("Error writing file at \"{}\": {}", tmp_mm_path.display(), e);
					return Err(());
				}
			}
			if let Err(e) = write!(out_dd_file, " {}", require_path) {
				eprintln!("Error writing file at \"{}\": {}", tmp_dd_path.display(), e);
				return Err(());
			}
		}
		if let Err(e) = write!(out_dd_file, "\n\n") {
			eprintln!("Error writing file at \"{}\": {}", tmp_dd_path.display(), e);
			return Err(());
		}

		if let Err(e) = out_mm_file.sync_all() {
			eprintln!("Error syncing file at \"{}\": {}", tmp_mm_path.display(), e);
			return Err(());
		}
		if let Err(e) = fs::rename(&tmp_mm_path, &out_mm_path) {
			let _ = fs::remove_file(&tmp_mm_path);
			eprintln!("Error saving {}: {}", out_mm_path.display(), e);
			return Err(());
		}
	}

	if let Err(e) = out_dd_file.sync_all() {
		eprintln!("Error syncing file at \"{}\": {}", tmp_dd_path.to_string_lossy(), e);
		return Err(());
	}
	if let Err(e) = fs::rename(&tmp_dd_path, &out_dd_path) {
		let _ = fs::remove_file(&tmp_dd_path);
		eprintln!("Error saving {}: {}", out_dd_path, e);
		return Err(());
	}

	Ok(())
}

fn is_header_unit_require(logical_name: &str) -> bool {
	path::Path::new(logical_name).is_absolute()
}

fn format_module_file_flag(template: &str, logical_name: &str, path: &str) -> String {
	template.replacen("{}", logical_name, 1).replacen("{}", path, 1)
}

fn parse_module_arg(arg: &str, flag: &str) -> Result<(String, String), ()> {
	match arg.split_once('=') {
		Some((logical_name, value)) if !logical_name.is_empty() && !value.is_empty() => {
			Ok((logical_name.to_owned(), value.to_owned()))
		}
		_ => {
			eprintln!("Error: --{} expects <logical-name>=<value>, got \"{}\"", flag, arg);
			Err(())
		}
	}
}
