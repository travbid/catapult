use std::{
	path::PathBuf,
	sync::{Arc, OnceLock, Weak},
};

use allocative::Allocative;

use crate::{
	link_type::LinkPtr,
	misc::index_set::IndexSet,
	project::{Project, ProjectInfo},
	target::{LinkTarget, Target},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Allocative)]
pub enum StdModule {
	Std,
	Compat,
}

impl StdModule {
	pub fn target_name(self) -> &'static str {
		match self {
			Self::Std => "std.std",
			Self::Compat => "std.compat",
		}
	}

	pub fn logical_name(self) -> &'static str {
		match self {
			Self::Std => "std",
			Self::Compat => "std.compat",
		}
	}

	pub fn from_logical_name(name: &str) -> Option<Self> {
		match name {
			"std" => Some(Self::Std),
			"std.compat" => Some(Self::Compat),
			_ => None,
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedModuleUnit {
	pub logical_name: String,
	pub source_path: PathBuf,
	pub system_include_dirs: Vec<PathBuf>,
	pub extra_compile_flags: Vec<String>,
}

// TODO: Add Common Package Specification (CPS) usage and artifact fields
// (location, includes, defines, and link flags) here.
#[derive(Clone, Debug, Default)]
pub struct ImportedConfig {
	pub requires: Vec<LinkPtr>,
	pub cpp_modules: Vec<ImportedModuleUnit>,
}

// TODO: Add a CPS variant here when Catapult supports CPS imported libraries.
#[derive(Clone, Debug)]
pub enum ImportedOrigin {
	StdModule(StdModule),
}

#[derive(Debug)]
pub struct ImportedLibrary {
	pub parent_project: Weak<Project>,
	pub name: String,
	pub origin: ImportedOrigin,
}

fn std_project() -> &'static Arc<Project> {
	static STD_PROJECT: OnceLock<Arc<Project>> = OnceLock::new();
	STD_PROJECT.get_or_init(|| {
		Arc::new(Project {
			info: Arc::new(ProjectInfo { name: "std".to_owned(), path: PathBuf::new() }),
			dependencies: Vec::new(),
			executables: Vec::new(),
			link_targets: Vec::new(),
		})
	})
}

fn std_compat_requires() -> &'static [LinkPtr] {
	static LINKS: OnceLock<[LinkPtr; 1]> = OnceLock::new();
	LINKS.get_or_init(|| [LinkPtr::Imported(ImportedLibrary::std_target(StdModule::Std))])
}

impl ImportedLibrary {
	pub fn std_target(std_mod: StdModule) -> Arc<Self> {
		match std_mod {
			StdModule::Std => {
				static STD_LIB: OnceLock<Arc<ImportedLibrary>> = OnceLock::new();
				STD_LIB
					.get_or_init(|| {
						Arc::new(ImportedLibrary {
							parent_project: Arc::downgrade(std_project()),
							name: StdModule::Std.target_name().to_owned(),
							origin: ImportedOrigin::StdModule(StdModule::Std),
						})
					})
					.clone()
			}
			StdModule::Compat => {
				static COMPAT_LIB: OnceLock<Arc<ImportedLibrary>> = OnceLock::new();
				COMPAT_LIB
					.get_or_init(|| {
						Arc::new(ImportedLibrary {
							parent_project: Arc::downgrade(std_project()),
							name: StdModule::Compat.target_name().to_owned(),
							origin: ImportedOrigin::StdModule(StdModule::Compat),
						})
					})
					.clone()
			}
		}
	}

	// TODO: CPS imported libraries declared via import_cps() will use this method to bind their parent project.
	pub(crate) fn set_parent(&mut self, parent: Weak<Project>) {
		self.parent_project = parent;
	}
}

impl Target for ImportedLibrary {
	fn name(&self) -> &str {
		&self.name
	}
	fn output_name(&self) -> &str {
		&self.name
	}
	fn project(&self) -> Arc<Project> {
		self.parent_project.upgrade().unwrap()
	}
	fn internal_includes(&self) -> Vec<PathBuf> {
		self.public_includes_recursive()
	}
	fn internal_defines(&self) -> Vec<String> {
		self.public_defines_recursive()
	}
	fn internal_link_flags(&self) -> Vec<String> {
		self.propagated_link_flags_recursive()
	}
	fn internal_links(&self) -> Vec<LinkPtr> {
		self.propagated_links_recursive()
	}
}

impl LinkTarget for ImportedLibrary {
	fn public_includes_recursive(&self) -> Vec<PathBuf> {
		let mut includes = IndexSet::new();
		for link in self.propagated_links().0 {
			for include in link.public_includes_recursive() {
				includes.insert(include);
			}
		}
		includes.into_iter().collect()
	}

	fn public_defines_recursive(&self) -> Vec<String> {
		let mut defines = IndexSet::new();
		for link in self.propagated_links().0 {
			for def in link.public_defines_recursive() {
				defines.insert(def);
			}
		}
		defines.into_iter().collect()
	}

	fn public_link_flags(&self) -> &[String] {
		&[]
	}

	fn public_links(&self) -> Vec<LinkPtr> {
		self.propagated_links().0.to_vec()
	}

	fn propagated_links(&self) -> (&[LinkPtr], &[LinkPtr]) {
		match &self.origin {
			ImportedOrigin::StdModule(StdModule::Std) => (&[], &[]),
			ImportedOrigin::StdModule(StdModule::Compat) => (std_compat_requires(), &[]),
		}
	}
}
