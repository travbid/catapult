use std::{
	path::PathBuf, //
	sync::{Arc, Weak},
};

use starlark::values::OwnedFrozenValue;

use crate::{
	link_type::LinkPtr,
	misc::{SourcePath, Sources},
	project::Project, //
	target::{LinkTarget, Target, collect_link_flags},
};

#[derive(Debug)]
#[cfg_attr(test, derive(Default))]
pub struct SharedLibrary {
	pub parent_project: Weak<Project>,
	pub name: String,
	pub sources: Sources,
	pub link_private: Vec<LinkPtr>,
	pub link_public: Vec<LinkPtr>,
	pub include_dirs_public: Vec<SourcePath>,
	pub include_dirs_private: Vec<SourcePath>,
	pub defines_private: Vec<String>,
	pub defines_public: Vec<String>,
	pub link_flags_public: Vec<String>,

	pub generator_vars: Option<OwnedFrozenValue>,

	pub output_name: Option<String>,
}

impl Target for SharedLibrary {
	fn name(&self) -> &str {
		&self.name
	}
	fn output_name(&self) -> &str {
		match &self.output_name {
			Some(output_name) => output_name,
			None => &self.name,
		}
	}
	fn project(&self) -> Arc<Project> {
		self.parent_project.upgrade().unwrap()
	}
	fn internal_includes(&self) -> Vec<PathBuf> {
		let mut includes = crate::misc::index_set::IndexSet::new();
		for include in self.public_includes_recursive() {
			includes.insert(include);
		}
		for include in self.include_dirs_private.iter().map(|x| x.full.clone()) {
			includes.insert(include);
		}
		for link in &self.link_private {
			for include in link.public_includes_recursive() {
				includes.insert(include);
			}
		}
		includes.into_iter().collect()
	}
	fn internal_defines(&self) -> Vec<String> {
		let mut defines = crate::misc::index_set::IndexSet::new();
		for def in self.public_defines_recursive() {
			defines.insert(def);
		}
		for def in &self.defines_private {
			defines.insert(def.clone());
		}
		for link in &self.link_private {
			for def in link.public_defines_recursive() {
				defines.insert(def);
			}
		}
		defines.into_iter().collect()
	}
	fn internal_link_flags(&self) -> Vec<String> {
		collect_link_flags(self.internal_links(), &self.link_flags_public)
	}
	fn internal_links(&self) -> Vec<LinkPtr> {
		let mut links = Vec::new();
		// Breadth-first addition
		for link in &self.link_private {
			links.push(link.clone());
		}
		for link in &self.link_public {
			links.push(link.clone());
		}
		for link in &self.link_private {
			links.extend(link.public_links_recursive());
		}
		for link in &self.link_public {
			links.extend(link.public_links_recursive());
		}
		links
	}
}

impl LinkTarget for SharedLibrary {
	fn public_includes_recursive(&self) -> Vec<PathBuf> {
		let mut includes = crate::misc::index_set::IndexSet::new();
		for link in &self.link_public {
			for include in link.public_includes_recursive() {
				includes.insert(include);
			}
		}
		for include in &self.include_dirs_public {
			includes.insert(include.full.clone());
		}
		includes.into_iter().collect()
	}
	fn public_defines_recursive(&self) -> Vec<String> {
		let mut defines = crate::misc::index_set::IndexSet::new();
		for link in &self.link_public {
			for def in link.public_defines_recursive() {
				defines.insert(def);
			}
		}
		for def in &self.defines_public {
			defines.insert(def.clone());
		}
		defines.into_iter().collect()
	}
	fn public_link_flags(&self) -> &[String] {
		&self.link_flags_public
	}
	fn public_links(&self) -> Vec<LinkPtr> {
		self.link_public.clone()
	}
	fn public_links_recursive(&self) -> Vec<LinkPtr> {
		let mut links = Vec::new();
		// The shared library links its private dependencies itself, so they do not propagate to consumers.
		// Breadth-first addition
		for link in &self.link_public {
			links.push(link.clone());
		}
		for link in &self.link_public {
			links.extend(link.public_links_recursive());
		}
		links
	}
}

impl SharedLibrary {
	pub(crate) fn set_parent(&mut self, parent: Weak<Project>) {
		self.parent_project = parent;
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::static_library::StaticLibrary;

	fn static_lib(name: &str, link_private: Vec<LinkPtr>, link_flags_public: &[&str]) -> LinkPtr {
		LinkPtr::Static(Arc::new(StaticLibrary {
			name: name.to_owned(),
			link_private,
			link_flags_public: link_flags_public.iter().map(|s| (*s).to_owned()).collect(),
			..Default::default()
		}))
	}

	fn shared_lib(name: &str, link_private: Vec<LinkPtr>, link_public: Vec<LinkPtr>) -> Arc<SharedLibrary> {
		Arc::new(SharedLibrary {
			name: name.to_owned(),
			link_private,
			link_public,
			..Default::default()
		})
	}

	#[test]
	fn test_link_and_flag_propagation() {
		let shared_leaf =
			static_lib("shared_leaf", vec![], &["-framework", "CoreFoundation", "-framework", "Security"]);
		let priv_static = static_lib("priv_static", vec![shared_leaf.clone()], &["-lpriv"]);
		let pub_static = static_lib("pub_static", vec![shared_leaf], &["-lpub"]);
		let priv_shared = LinkPtr::Shared(shared_lib(
			"priv_shared",
			vec![static_lib("nested_hidden", vec![], &["-lhidden"])],
			vec![static_lib("nested_exposed", vec![], &["-lexposed"])],
		));
		let main_shared = shared_lib("main_shared", vec![priv_static, priv_shared], vec![pub_static]);

		let internal = main_shared.internal_links();
		let internal_names: Vec<_> = internal.iter().map(Target::name).collect();
		assert_eq!(
			internal_names,
			[
				"priv_static",
				"priv_shared",
				"pub_static",
				"shared_leaf",
				"nested_exposed",
				"shared_leaf"
			]
		);

		let public = main_shared.public_links_recursive();
		let public_names: Vec<_> = public.iter().map(Target::name).collect();
		assert_eq!(public_names, ["pub_static", "shared_leaf"]);

		assert_eq!(
			main_shared.internal_link_flags(),
			[
				"-lpriv",
				"-lpub",
				"-framework",
				"CoreFoundation",
				"-framework",
				"Security",
				"-lexposed"
			]
		);
		assert_eq!(
			main_shared.public_link_flags_recursive(),
			["-lpub", "-framework", "CoreFoundation", "-framework", "Security"]
		);
	}
}
