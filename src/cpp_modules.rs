use std::{
	collections::{HashSet, VecDeque},
	fs,
	io::{self, Write},
	path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::{generator::ninja::NinjaPath, misc::index_map::IndexMap};

#[derive(Debug, Default)]
pub struct CollateArgs {
	pub dd_out: PathBuf,
	pub module_inputs: Vec<PathBuf>,
	pub cpp_inputs: Vec<PathBuf>,
	pub deps: Vec<PathBuf>,
	pub transitive_deps: Vec<PathBuf>,
	pub module_file_flag: Option<String>,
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
	direct_requires: Vec<String>,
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
	let module_file_flag_parts = match &args.module_file_flag {
		Some(template) => {
			let parts: Vec<&str> = template.split("{}").collect();
			if parts.len() != 3 {
				return Err(format!("Module file flag must contain exactly two '{{}}' placeholders: {}", template));
			}
			Some((parts[0], parts[1], parts[2]))
		}
		None => None,
	};

	let mut direct_pcm_map = IndexMap::<String, String>::new();
	let mut all_pcm_map = IndexMap::<String, String>::new();
	let mut module_requires = IndexMap::<String, Vec<String>>::new();

	for dep_path in &args.deps {
		let scan = read_scan_deps_json(dep_path)?;
		for rule in scan.rules {
			register_rule_providers(&rule, Some(&mut direct_pcm_map), &mut all_pcm_map, &mut module_requires)?;
		}
	}

	for dep_path in &args.transitive_deps {
		let scan = read_scan_deps_json(dep_path)?;
		for rule in scan.rules {
			register_rule_providers(&rule, None, &mut all_pcm_map, &mut module_requires)?;
		}
	}

	let mut input_rules = Vec::<InputRuleInfo>::new();
	let mut seen_primary_outputs = HashSet::<String>::new();
	for input_path in &args.module_inputs {
		let scan = read_scan_deps_json(input_path)?;
		for rule in scan.rules {
			if !seen_primary_outputs.insert(rule.primary_output.clone()) {
				return Err(format!("Duplicate scan primary-output: {}", rule.primary_output));
			}
			register_rule_providers(&rule, Some(&mut direct_pcm_map), &mut all_pcm_map, &mut module_requires)?;
			let direct_requires = named_module_requires(&rule.requires)?;
			input_rules.push(InputRuleInfo { primary_output: rule.primary_output, direct_requires });
		}
	}
	for input_path in &args.cpp_inputs {
		let scan = read_scan_deps_json(input_path)?;
		for rule in scan.rules {
			if !seen_primary_outputs.insert(rule.primary_output.clone()) {
				return Err(format!("Duplicate scan primary-output: {}", rule.primary_output));
			}
			if let Some(provide) = rule.provides.first() {
				return Err(format!(
					"Source file provides a C++ module but is not configured as a module unit: {} ({})",
					provide.logical_name, rule.primary_output
				));
			}
			let direct_requires = named_module_requires(&rule.requires)?;
			input_rules.push(InputRuleInfo { primary_output: rule.primary_output, direct_requires });
		}
	}

	let mut dd_content = String::from("ninja_dyndep_version = 1\n\n");
	let mut pending_files = Vec::<(PathBuf, String)>::new();
	let mut missing_errors = Vec::<String>::new();

	for rule in &input_rules {
		let mut rule_missing = false;
		let mut seen_missing = HashSet::<&str>::new();
		for req in &rule.direct_requires {
			if direct_pcm_map.get(req).is_none() {
				rule_missing = true;
				if seen_missing.insert(req.as_str()) {
					if all_pcm_map.get(req).is_some() {
						missing_errors.push(format!(
							"Required module is a private transitive dependency: {} (required by {})",
							req, rule.primary_output
						));
					} else {
						missing_errors
							.push(format!("Required module not found: {} (required by {})", req, rule.primary_output));
					}
				}
			}
		}
		if rule_missing {
			continue;
		}

		// Expand transitive module requirements because Clang needs BMI mappings for indirect imports.
		let mut visited = HashSet::<String>::new();
		let mut queue = VecDeque::<String>::new();
		let mut resolved = Vec::<(String, String)>::new();
		for req in &rule.direct_requires {
			if visited.insert(req.clone()) {
				queue.push_back(req.clone());
			}
		}
		while let Some(logical_name) = queue.pop_front() {
			let path = match all_pcm_map.get(&logical_name) {
				Some(path) => path.clone(),
				None => {
					rule_missing = true;
					missing_errors.push(format!(
						"Transitive required module not found: {} (required by {})",
						logical_name, rule.primary_output
					));
					continue;
				}
			};
			if path == rule.primary_output {
				return Err(format!("Cyclic module dependency: {}", logical_name));
			}
			resolved.push((logical_name.clone(), path));
			if let Some(trans_reqs) = module_requires.get(&logical_name) {
				for trans in trans_reqs {
					if visited.insert(trans.clone()) {
						queue.push_back(trans.clone());
					}
				}
			}
		}
		if rule_missing {
			continue;
		}

		dd_content.push_str("build ");
		dd_content.push_str(&NinjaPath::new(&rule.primary_output)?.escape());
		dd_content.push_str(": dyndep");
		if !resolved.is_empty() {
			dd_content.push_str(" |");
			for (_, require_path) in &resolved {
				dd_content.push(' ');
				dd_content.push_str(&NinjaPath::new(require_path)?.escape());
			}
		}
		dd_content.push_str("\n\n");

		if let Some((prefix, middle, suffix)) = module_file_flag_parts {
			let mut mm_content = String::new();
			for (logical_name, require_path) in &resolved {
				let formatted = format!("{}{}{}{}{}", prefix, logical_name, middle, require_path, suffix);
				mm_content.push_str(&escape_rsp_arg(&formatted));
				mm_content.push('\n');
			}
			let mm_path = PathBuf::from(format!("{}.modmap", rule.primary_output));
			pending_files.push((mm_path, mm_content));
		}
	}

	if !missing_errors.is_empty() {
		return Err(missing_errors.join("\n"));
	}

	pending_files.push((args.dd_out.clone(), dd_content));

	let mut written_tmps = Vec::<(PathBuf, PathBuf)>::with_capacity(pending_files.len());
	for (final_path, content) in &pending_files {
		// Skip writing identical outputs so Ninja restat can prune downstream rebuilds.
		match fs::read_to_string(final_path) {
			Ok(existing) if existing == *content => continue,
			Ok(_) => {}
			Err(e) if e.kind() == io::ErrorKind::NotFound => {}
			Err(e) => {
				// Ignore cleanup failures so the original read error is returned.
				for (old_tmp, _) in &written_tmps {
					let _ = fs::remove_file(old_tmp);
				}
				return Err(format!("Could not read existing file: {} ({})", final_path.display(), e));
			}
		}
		let tmp_path = final_path.with_added_extension("tmp");
		let write_result = (|| -> Result<(), String> {
			let mut file = fs::File::create(&tmp_path)
				.map_err(|e| format!("Could not create file: {} ({})", tmp_path.display(), e))?;
			file.write_all(content.as_bytes())
				.map_err(|e| format!("Could not write file: {} ({})", tmp_path.display(), e))?;
			Ok(())
		})();
		if let Err(err) = write_result {
			// Ignore cleanup failures so the original write error is returned.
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
			// Ignore cleanup failures so the original rename error is returned.
			for (rem_tmp, _) in &written_tmps[idx..] {
				let _ = fs::remove_file(rem_tmp);
			}
			return Err(format!("Could not rename file: {} ({})", final_path.display(), e));
		}
	}

	Ok(())
}

fn read_scan_deps_json(json_path: &Path) -> Result<ScanDepsJson, String> {
	let content = fs::read_to_string(json_path)
		.map_err(|e| format!("Could not read scan file: {} ({})", json_path.display(), e))?;
	let scan = serde_json::from_str::<ScanDepsJson>(&content)
		.map_err(|e| format!("Could not parse scan JSON: {} ({})", json_path.display(), e))?;
	if scan.rules.is_empty() {
		return Err(format!("Scan JSON has no rules: {}", json_path.display()));
	}
	if scan.rules.iter().any(|rule| rule.primary_output.is_empty()) {
		return Err(format!("Scan JSON has an empty primary-output: {}", json_path.display()));
	}
	Ok(scan)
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
	mut direct_pcm_map: Option<&mut IndexMap<String, String>>,
	all_pcm_map: &mut IndexMap<String, String>,
	module_requires: &mut IndexMap<String, Vec<String>>,
) -> Result<(), String> {
	if rule.provides.is_empty() {
		return Ok(());
	}
	let reqs = named_module_requires(&rule.requires)?;
	for provide in &rule.provides {
		if provide.logical_name.is_empty() {
			return Err(format!("Empty module logical-name provided by: {}", rule.primary_output));
		}
		// Register primary_output directly without requiring a .pcm extension.
		// Precompile strategies pass a .pcm path, while compiler-cache strategies such as GCC pass the .o target that produces the .gcm output.
		if let Some(direct) = direct_pcm_map.as_deref_mut() {
			insert_module_provider(direct, &provide.logical_name, &rule.primary_output)?;
		}
		insert_module_provider(all_pcm_map, &provide.logical_name, &rule.primary_output)?;
		module_requires.insert(provide.logical_name.clone(), reqs.clone());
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
	fn test_escape_rsp_arg() {
		assert_eq!(escape_rsp_arg("-fmodule-file=m=/usr/build/m.pcm"), "-fmodule-file=m=/usr/build/m.pcm");
		#[cfg(windows)]
		assert_eq!(escape_rsp_arg(r"-fmodule-file=m=C:\my dir\m.pcm"), r#""-fmodule-file=m=C:/my dir/m.pcm""#);
		#[cfg(not(windows))]
		assert_eq!(escape_rsp_arg(r"-fmodule-file=m=/my dir/a\b.pcm"), r#""-fmodule-file=m=/my dir/a\\b.pcm""#);
	}

	#[test]
	fn test_collate_transitive_visibility_and_restat() {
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
			serde_json::json!({
				"rules": [{
					"primary-output": main_obj.to_string_lossy(),
					"provides": [],
					"requires": [{"logical-name": "B", "lookup-method": "by-name"}]
				}]
			})
			.to_string(),
		)
		.unwrap();

		// B is directly visible and A is private-transitive, so importing B resolves both B and A.
		collate_modules(&CollateArgs {
			dd_out: dd_out.clone(),
			cpp_inputs: vec![main_json.clone()],
			deps: vec![b_json.clone()],
			transitive_deps: vec![a_json.clone()],
			module_file_flag: Some("-fmodule-file={}={}".to_owned()),
			..Default::default()
		})
		.unwrap();

		let dd = fs::read_to_string(&dd_out).unwrap();
		assert!(dd.contains("/build/b.pcm"), "dd missing b.pcm: {}", dd);
		assert!(dd.contains("/build/a.pcm"), "dd missing a.pcm: {}", dd);

		let mm_path = PathBuf::from(format!("{}.modmap", main_obj.display()));
		let mm = fs::read_to_string(&mm_path).unwrap();
		assert!(mm.contains("-fmodule-file=B=/build/b.pcm"));
		assert!(mm.contains("-fmodule-file=A=/build/a.pcm"));

		// Re-running with identical inputs preserves mtimes so Ninja restat prunes rebuilds.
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
			cpp_inputs: vec![main_json],
			deps: vec![b_json.clone()],
			transitive_deps: vec![a_json.clone()],
			module_file_flag: Some("-fmodule-file={}={}".to_owned()),
			..Default::default()
		})
		.unwrap();
		assert_eq!(fs::metadata(&dd_out).unwrap().modified().unwrap(), old_time);
		assert_eq!(fs::metadata(&mm_path).unwrap().modified().unwrap(), old_time);

		// Directly importing private-transitive module A and an unknown module reports both errors.
		let direct_a_json = dir.join("direct_a.json");
		fs::write(
			&direct_a_json,
			serde_json::json!({
				"rules": [{
					"primary-output": main_obj.to_string_lossy(),
					"provides": [],
					"requires": [
						{"logical-name": "A", "lookup-method": "by-name"},
						{"logical-name": "missing_mod", "lookup-method": "by-name"}
					]
				}]
			})
			.to_string(),
		)
		.unwrap();
		let err = collate_modules(&CollateArgs {
			dd_out: dir.join("fail.dd"),
			cpp_inputs: vec![direct_a_json],
			deps: vec![b_json],
			transitive_deps: vec![a_json],
			module_file_flag: Some("-fmodule-file={}={}".to_owned()),
			..Default::default()
		})
		.unwrap_err();
		assert_eq!(err.lines().count(), 2);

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
				module_inputs: vec![a1, a2],
				module_file_flag: Some("-fmodule-file={}={}".to_owned()),
				..Default::default()
			})
			.is_err()
		);
		assert!(!dd_out.exists(), "should not leave partial dd file on error");

		let _ = fs::remove_dir_all(&dir);
	}

	#[test]
	fn test_collate_rejects_malformed_scan_inputs() {
		let dir = make_temp_dir("collate_invalid");

		let missing_rules = dir.join("missing_rules.json");
		fs::write(&missing_rules, "{}").unwrap();
		assert!(
			collate_modules(&CollateArgs {
				dd_out: dir.join("missing.dd"),
				cpp_inputs: vec![missing_rules],
				..Default::default()
			})
			.is_err()
		);

		let empty_rules = dir.join("empty_rules.json");
		fs::write(&empty_rules, r#"{"rules": []}"#).unwrap();
		assert!(
			collate_modules(&CollateArgs {
				dd_out: dir.join("empty.dd"),
				cpp_inputs: vec![empty_rules.clone()],
				..Default::default()
			})
			.is_err()
		);

		let valid_input = dir.join("valid.json");
		fs::write(&valid_input, r#"{"rules": [{"primary-output": "/build/main.o"}]}"#).unwrap();
		assert!(
			collate_modules(&CollateArgs {
				dd_out: dir.join("empty_dep.dd"),
				cpp_inputs: vec![valid_input.clone()],
				deps: vec![empty_rules],
				..Default::default()
			})
			.is_err()
		);
		assert!(
			collate_modules(&CollateArgs {
				dd_out: dir.join("bad_flag.dd"),
				cpp_inputs: vec![valid_input],
				module_file_flag: Some("-fmodule-file={}".to_owned()),
				..Default::default()
			})
			.is_err()
		);

		let empty_primary = dir.join("empty_primary.json");
		fs::write(&empty_primary, r#"{"rules": [{"primary-output": ""}]}"#).unwrap();
		assert!(
			collate_modules(&CollateArgs {
				dd_out: dir.join("empty_primary.dd"),
				cpp_inputs: vec![empty_primary],
				..Default::default()
			})
			.is_err()
		);

		let header_unit = dir.join("header_unit.json");
		fs::write(
			&header_unit,
			r#"{"rules": [{"primary-output": "/build/main.o", "requires": [{"logical-name": "vector", "lookup-method": "include-angle"}]}]}"#,
		)
		.unwrap();
		assert!(
			collate_modules(&CollateArgs {
				dd_out: dir.join("header_unit.dd"),
				cpp_inputs: vec![header_unit],
				..Default::default()
			})
			.is_err()
		);

		let bad_lookup = dir.join("bad_lookup.json");
		fs::write(
			&bad_lookup,
			r#"{"rules": [{"primary-output": "/build/main.o", "requires": [{"logical-name": "M", "lookup-method": "unknown"}]}]}"#,
		)
		.unwrap();
		assert!(
			collate_modules(&CollateArgs {
				dd_out: dir.join("bad_lookup.dd"),
				cpp_inputs: vec![bad_lookup],
				..Default::default()
			})
			.is_err()
		);

		let dup_out_1 = dir.join("dup_out_1.json");
		let dup_out_2 = dir.join("dup_out_2.json");
		fs::write(&dup_out_1, r#"{"rules": [{"primary-output": "/build/same.o"}]}"#).unwrap();
		fs::write(&dup_out_2, r#"{"rules": [{"primary-output": "/build/same.o"}]}"#).unwrap();
		assert!(
			collate_modules(&CollateArgs {
				dd_out: dir.join("dup_out.dd"),
				cpp_inputs: vec![dup_out_1, dup_out_2],
				..Default::default()
			})
			.is_err()
		);

		let cycle_a = dir.join("cycle_a.json");
		let cycle_b = dir.join("cycle_b.json");
		fs::write(
			&cycle_a,
			r#"{"rules": [{"primary-output": "/build/a.pcm", "provides": [{"logical-name": "A"}], "requires": [{"logical-name": "B"}]}]}"#,
		)
		.unwrap();
		fs::write(
			&cycle_b,
			r#"{"rules": [{"primary-output": "/build/b.pcm", "provides": [{"logical-name": "B"}], "requires": [{"logical-name": "A"}]}]}"#,
		)
		.unwrap();
		assert!(
			collate_modules(&CollateArgs {
				dd_out: dir.join("cycle.dd"),
				module_inputs: vec![cycle_a, cycle_b],
				..Default::default()
			})
			.is_err()
		);

		let cpp_provider = dir.join("part.json");
		fs::write(
			&cpp_provider,
			r#"{"rules": [{"primary-output": "/build/part.cpp.o", "provides": [{"logical-name": "M:part", "is-interface": false}]}]}"#,
		)
		.unwrap();
		assert!(
			collate_modules(&CollateArgs {
				dd_out: dir.join("cpp_provider.dd"),
				cpp_inputs: vec![cpp_provider],
				..Default::default()
			})
			.is_err()
		);

		let _ = fs::remove_dir_all(&dir);
	}
}
