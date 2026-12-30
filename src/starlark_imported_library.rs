use core::fmt;
use std::{
	collections::HashMap,
	path::Path,
	sync::{Arc, Weak},
};

use allocative::Allocative;
use starlark::{
	environment::{Methods, MethodsBuilder},
	methods_static, starlark_module, starlark_simple_value,
	values::{Heap, NoSerialize, OwnedFrozenValue, ProvidesStaticType, StarlarkValue, StringValue},
};

use crate::{
	imported_library::ImportedLibrary,
	link_type::LinkPtr,
	project::Project,
	starlark_link_target::{PtrLinkTarget, StarLinkTarget},
	starlark_project::StarLinkTargetCache,
};

// TODO: Reuse StarImportedLibrary for Common Package Specification (CPS) components returned by import_cps().
#[derive(Clone, Debug, ProvidesStaticType, Allocative)]
pub(super) struct StarImportedLibrary {
	#[allocative(skip)]
	pub lib: Arc<ImportedLibrary>,
}

impl fmt::Display for StarImportedLibrary {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "ImportedLibrary {{ name: \"{}\" }}", self.lib.name)
	}
}

impl StarLinkTarget for StarImportedLibrary {
	fn as_link_target(
		&self,
		_parent: Weak<Project>,
		_parent_path: &Path,
		ptr: PtrLinkTarget,
		link_map: &mut StarLinkTargetCache,
		_gen_name_map: &HashMap<String, OwnedFrozenValue>,
	) -> Result<LinkPtr, String> {
		let link = LinkPtr::Imported(self.lib.clone());
		link_map.insert(ptr, link.clone());
		Ok(link)
	}

	fn name(&self) -> String {
		self.lib.name.clone()
	}

	fn public_includes_recursive(&self) -> Vec<String> {
		Vec::new()
	}
}

#[derive(Clone, Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub(super) struct StarImportedLibWrapper(pub(super) Arc<StarImportedLibrary>);

impl fmt::Display for StarImportedLibWrapper {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.0.fmt(f)
	}
}

#[starlark::values::starlark_value(type = "ImportedLibrary")]
impl<'v> StarlarkValue<'v> for StarImportedLibWrapper {
	fn get_methods() -> Option<&'static Methods> {
		Some(IMPORTED_LIBRARY_METHODS.methods())
	}
}

#[starlark_module]
fn imported_library_methods_impl(builder: &mut MethodsBuilder) {
	fn name<'v>(this: &'v StarImportedLibWrapper, heap: Heap<'v>) -> anyhow::Result<StringValue<'v>> {
		Ok(heap.alloc_str(&format!(":{}", this.0.lib.name)))
	}
}

methods_static!(IMPORTED_LIBRARY_METHODS = imported_library_methods_impl);

starlark_simple_value!(StarImportedLibWrapper);
