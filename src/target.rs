use core::{
	cmp, //
	fmt,
	hash,
};
use std::{
	collections::HashSet,
	path::PathBuf, //
	sync::Arc,
};

use crate::{
	link_type::LinkPtr, //
	project::Project,
};

pub(crate) fn collect_link_flags(links: Vec<LinkPtr>, own_flags: &[String]) -> Vec<String> {
	let mut seen = HashSet::new();
	let mut flags = Vec::new();
	for link in links {
		if seen.insert(link.clone()) {
			flags.extend(link.public_link_flags().iter().cloned());
		}
	}
	flags.extend(own_flags.iter().cloned());
	flags
}

pub trait Target: fmt::Debug + Send + Sync {
	fn name(&self) -> &str;
	fn output_name(&self) -> &str;
	fn project(&self) -> Arc<Project>;

	fn internal_includes(&self) -> Vec<PathBuf>;
	fn internal_defines(&self) -> Vec<String>;
	fn internal_link_flags(&self) -> Vec<String>;
	fn internal_links(&self) -> Vec<LinkPtr>;
}

pub trait LinkTarget: Target {
	fn public_includes_recursive(&self) -> Vec<PathBuf>;

	fn public_defines_recursive(&self) -> Vec<String>;

	fn public_link_flags(&self) -> &[String];
	fn public_link_flags_recursive(&self) -> Vec<String> {
		collect_link_flags(self.public_links_recursive(), self.public_link_flags())
	}

	fn public_links(&self) -> Vec<LinkPtr>;
	fn public_links_recursive(&self) -> Vec<LinkPtr>;
}

#[derive(Clone)]
pub(super) struct LinkTargetPtr(pub Arc<dyn LinkTarget>);

impl cmp::PartialEq for LinkTargetPtr {
	fn eq(&self, other: &LinkTargetPtr) -> bool {
		core::ptr::eq(Arc::as_ptr(&self.0) as *const (), Arc::as_ptr(&other.0) as *const ())
	}
}
impl cmp::Eq for LinkTargetPtr {}
impl hash::Hash for LinkTargetPtr {
	fn hash<H>(&self, hasher: &mut H)
	where
		H: std::hash::Hasher,
	{
		(Arc::as_ptr(&self.0) as *const ()).hash(hasher)
	}
}
