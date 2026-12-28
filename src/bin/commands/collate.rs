use std::path::PathBuf;

use clap::ArgMatches;

use catapult::cpp_modules::{CollateArgs, CollateBmiMode, collate_modules};

pub(crate) fn handle_collate_command(matches: &ArgMatches) -> Result<(), ()> {
	let dyndep_out = PathBuf::from(matches.get_one::<String>("dyndep-file").unwrap());
	let module_inputs = matches
		.get_many::<String>("module-in")
		.into_iter()
		.flatten()
		.map(PathBuf::from)
		.collect();
	let cpp_inputs = matches
		.get_many::<String>("cpp-in")
		.into_iter()
		.flatten()
		.map(PathBuf::from)
		.collect();
	let deps = matches
		.get_many::<String>("dependency")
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
	let bmi_mode = match (
		matches.get_one::<String>("module-file-flag"),
		matches.get_one::<String>("module-mapper-ext"),
		matches.get_one::<String>("gcm-cache-dir"),
	) {
		(Some(flag), None, None) => CollateBmiMode::ModuleFileFlag(flag.clone()),
		(None, Some(ext), None) => CollateBmiMode::ModuleMapperExt(ext.clone()),
		(None, None, Some(dir)) => CollateBmiMode::GcmCacheDir(PathBuf::from(dir)),
		_ => unreachable!("bmi-strategy ArgGroup requires exactly one flag"),
	};

	let args = CollateArgs {
		dyndep_out,
		module_inputs,
		cpp_inputs,
		deps,
		transitive_deps,
		bmi_mode,
	};

	if let Err(err) = collate_modules(&args) {
		for line in err.lines() {
			eprintln!("Error: {}", line);
		}
		return Err(());
	}

	Ok(())
}
