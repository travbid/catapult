use std::path::PathBuf;

use clap::ArgMatches;

use catapult::cpp_modules::{CollateArgs, collate_modules};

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
	let module_file_flag = matches.get_one::<String>("module-file-flag").cloned();

	let args = CollateArgs {
		dyndep_out,
		module_inputs,
		cpp_inputs,
		deps,
		transitive_deps,
		module_file_flag,
	};

	if let Err(err) = collate_modules(&args) {
		for line in err.lines() {
			eprintln!("Error: {}", line);
		}
		return Err(());
	}

	Ok(())
}
