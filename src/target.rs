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

pub(crate) fn collect_links_topological<'a>(
	direct_links: impl DoubleEndedIterator<Item = &'a LinkPtr>,
) -> Vec<LinkPtr> {
	fn visit(link: &LinkPtr, visited: &mut HashSet<LinkPtr>, post_order: &mut Vec<LinkPtr>) {
		if !visited.insert(link.clone()) {
			return;
		}
		let (public_links, private_links) = link.propagated_links();
		for dep in private_links.iter().rev().chain(public_links.iter().rev()) {
			visit(dep, visited, post_order);
		}
		post_order.push(link.clone());
	}

	let mut visited = HashSet::new();
	let mut post_order = Vec::new();
	// Visit children in reverse so reversing the post-order preserves declared sibling order.
	for link in direct_links.rev() {
		visit(link, &mut visited, &mut post_order);
	}
	post_order.reverse();
	post_order
}

pub(crate) fn collect_link_flags(links: Vec<LinkPtr>, own_flags: &[String]) -> Vec<String> {
	let mut flags = own_flags.to_vec();
	for link in links {
		flags.extend(link.public_link_flags().iter().cloned());
	}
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
	fn propagated_link_flags_recursive(&self) -> Vec<String> {
		collect_link_flags(self.propagated_links_recursive(), self.public_link_flags())
	}

	// This method returns the direct public dependencies of this target without recursing. It doesn't
	// include private dependencies, even for static libraries and object libraries.
	fn public_links(&self) -> Vec<LinkPtr>;

	// This method returns the direct dependencies that downstream linkers must also link when they
	// consume this target, ordered as `(public_links, private_links)`. Static libraries and object
	// libraries don't run a linker, so they return both their public links and their private links.
	// Shared libraries and interface libraries return their public links with an empty second slice.
	// The two-slice return type lets a target expose both lists without allocating a Vec.
	fn propagated_links(&self) -> (&[LinkPtr], &[LinkPtr]);

	// This method walks `propagated_links()` recursively to collect every dependency that a
	// downstream linker must link when it consumes this target. It removes duplicate targets from the
	// result. It also orders each dependent before the targets that it depends on.
	fn propagated_links_recursive(&self) -> Vec<LinkPtr> {
		let (public_links, private_links) = self.propagated_links();
		collect_links_topological(public_links.iter().chain(private_links.iter()))
	}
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

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{executable::Executable, static_library::StaticLibrary};

	fn static_lib(name: &str, link_public: Vec<LinkPtr>) -> LinkPtr {
		LinkPtr::Static(Arc::new(StaticLibrary { name: name.to_owned(), link_public, ..Default::default() }))
	}

	#[test]
	fn topological_link_order_handles_uneven_diamond() {
		let c = static_lib("c", vec![]);
		let x = static_lib("x", vec![c.clone()]);
		let a = static_lib("a", vec![c]);
		let b = static_lib("b", vec![x]);
		let exe = Executable {
			name: "exe".to_owned(),
			links: vec![a, b],
			..Default::default()
		};

		let links = exe.internal_links();
		let names: Vec<_> = links.iter().map(Target::name).collect();
		assert_eq!(names, ["a", "b", "x", "c"]);
	}
}
