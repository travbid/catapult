use std::path::PathBuf;

use clap::ArgMatches;

use catapult::cpp_modules::{CollateArgs, collate_modules};

pub(crate) fn handle_collate_command(matches: &ArgMatches) -> Result<(), ()> {
	let dd_out = PathBuf::from(matches.get_one::<String>("dd-out").unwrap());
	let inputs = matches
		.get_many::<String>("in")
		.into_iter()
		.flatten()
		.map(PathBuf::from)
		.collect();
	let deps = matches
		.get_many::<String>("dep")
		.into_iter()
		.flatten()
		.map(PathBuf::from)
		.collect();
	let transitive_deps = matches
		.get_many::<String>("transitive-dep")
		.into_iter()
		.flatten()
		.map(PathBuf::from)
		.collect();
	let provided_modules = matches
		.get_many::<String>("provided-module")
		.into_iter()
		.flatten()
		.map(|x| parse_module_arg(x, "provided-module"))
		.collect::<Result<Vec<_>, _>>()?;
	let transitive_provided_modules = matches
		.get_many::<String>("transitive-provided-module")
		.into_iter()
		.flatten()
		.map(|x| parse_module_arg(x, "transitive-provided-module"))
		.collect::<Result<Vec<_>, _>>()?;
	let module_file_flag = matches.get_one::<String>("module-file-flag").cloned();
	let gcm_cache_dir = matches.get_one::<String>("gcm-cache-dir").map(PathBuf::from);

	let args = CollateArgs {
		dd_out,
		inputs,
		deps,
		transitive_deps,
		provided_modules,
		transitive_provided_modules,
		module_file_flag,
		gcm_cache_dir,
	};

	if let Err(err) = collate_modules(&args) {
		eprintln!("Error: {}", err);
		return Err(());
	}

	Ok(())
}

fn parse_module_arg(arg: &str, flag: &str) -> Result<(String, String), ()> {
	match arg.split_once('=') {
		Some((logical_name, value)) if !logical_name.is_empty() && !value.is_empty() => {
			Ok((logical_name.to_owned(), value.to_owned()))
		}
		_ => {
			eprintln!("Error: Invalid collate option argument: --{} {}", flag, arg);
			Err(())
		}
	}
}
