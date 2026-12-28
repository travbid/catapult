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
	let bmi_mode = match (matches.get_one::<String>("module-file-flag"), matches.get_one::<String>("gcm-cache-dir")) {
		(Some(flag), None) => Some(CollateBmiMode::ModuleFileFlag(flag.clone())),
		(None, Some(dir)) => Some(CollateBmiMode::GcmCacheDir(PathBuf::from(dir))),
		(None, None) => None,
		(Some(_), Some(_)) => unreachable!("bmi-strategy ArgGroup enforces mutual exclusion"),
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
