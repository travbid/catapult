use core::fmt;
use std::sync::{Arc, Mutex};

use allocative::Allocative;
use starlark::{
	environment::{GlobalsBuilder, Methods, MethodsBuilder},
	eval::Evaluator,
	methods_static, starlark_module, starlark_simple_value,
	typing::Ty,
	values::{
		AllocValue, //
		Heap,
		NoSerialize,
		ProvidesStaticType,
		StarlarkValue,
		UnpackValue,
		Value,
		list::{AllocList, ListRef, UnpackList},
		none::NoneOr,
		type_repr::StarlarkTypeRepr,
		typing::StarlarkCallableChecked,
	},
};

use crate::{
	imported_library::{ImportedLibrary, StdModule},
	starlark_context::StarContext,
	starlark_executable::{StarExecutable, StarExecutableWrapper},
	starlark_imported_library::{StarImportedLibWrapper, StarImportedLibrary},
	starlark_interface_library::{StarIfaceLibWrapper, StarIfaceLibrary},
	starlark_link_target::{StarLinkTarget, StarLinkTargetRef},
	starlark_object_library::{StarGeneratorVars, StarObjLibWrapper, StarObjectLibrary},
	starlark_project::StarProject,
	starlark_shared_library::{StarSharedLibWrapper, StarSharedLibrary},
	starlark_static_library::{StarStaticLibWrapper, StarStaticLibrary},
};

type GeneratorVarsCallable<'v> = StarlarkCallableChecked<'v, (StarContext,), StarGeneratorVars>;

#[derive(ProvidesStaticType)]
pub(crate) struct ProjectState {
	pub(crate) project: Arc<Mutex<StarProject>>,
}

#[derive(Debug, Clone, ProvidesStaticType, NoSerialize, Allocative)]
pub struct Context {
	pub compiler_id: String,
}
impl fmt::Display for Context {
	fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
		write!(fmt, "Context")
	}
}
impl<'v> AllocValue<'v> for Context {
	fn alloc_value(self, heap: starlark::values::Heap<'v>) -> starlark::values::Value<'v> {
		heap.alloc_simple(self)
	}
}

#[starlark::values::starlark_value(type = "Context")]
impl<'v> StarlarkValue<'v> for Context {
	fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
		match attribute {
			"compiler_id" => Some(heap.alloc(self.compiler_id.clone())),
			_ => None,
		}
	}
	fn has_attr(&self, attribute: &str, _: Heap<'v>) -> bool {
		attribute == "compiler_id"
	}

	fn dir_attr(&self) -> Vec<String> {
		let attrs = vec!["compiler_id".to_owned()];
		attrs
	}
}

#[derive(Debug, Clone, ProvidesStaticType, NoSerialize, Allocative)]
pub struct StdModuleNamespace;

impl fmt::Display for StdModuleNamespace {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "std")
	}
}

starlark_simple_value!(StdModuleNamespace);

#[starlark_module]
fn std_module_namespace_methods(builder: &mut MethodsBuilder) {
	#[starlark(attribute)]
	fn std(this: &StdModuleNamespace) -> anyhow::Result<StarImportedLibWrapper> {
		let _ = this;
		let lib = Arc::new(StarImportedLibrary { lib: ImportedLibrary::std_target(StdModule::Std) });
		Ok(StarImportedLibWrapper(lib))
	}

	#[starlark(attribute)]
	fn compat(this: &StdModuleNamespace) -> anyhow::Result<StarImportedLibWrapper> {
		let _ = this;
		let lib = Arc::new(StarImportedLibrary { lib: ImportedLibrary::std_target(StdModule::Compat) });
		Ok(StarImportedLibWrapper(lib))
	}
}

methods_static!(STD_MODULE_NAMESPACE_METHODS = std_module_namespace_methods);

#[starlark::values::starlark_value(type = "StdModuleNamespace")]
impl<'v> StarlarkValue<'v> for StdModuleNamespace {
	fn get_methods() -> Option<&'static Methods> {
		Some(STD_MODULE_NAMESPACE_METHODS.methods())
	}
}

struct LinkTargetArg(Arc<dyn StarLinkTarget>);

impl StarlarkTypeRepr for LinkTargetArg {
	type Canonical = Self;

	fn starlark_type_repr() -> Ty {
		Ty::unions(vec![
			StarIfaceLibWrapper::starlark_type_repr(),
			StarStaticLibWrapper::starlark_type_repr(),
			StarSharedLibWrapper::starlark_type_repr(),
			StarObjLibWrapper::starlark_type_repr(),
			StarImportedLibWrapper::starlark_type_repr(),
		])
	}
}

impl<'v> UnpackValue<'v> for LinkTargetArg {
	type Error = std::convert::Infallible;

	fn unpack_value_impl(value: Value<'v>) -> Result<Option<Self>, Self::Error> {
		if let Some(x) = StarIfaceLibWrapper::from_value(value) {
			Ok(Some(Self(x.0.clone())))
		} else if let Some(x) = StarStaticLibWrapper::from_value(value) {
			Ok(Some(Self(x.0.clone())))
		} else if let Some(x) = StarSharedLibWrapper::from_value(value) {
			Ok(Some(Self(x.0.clone())))
		} else if let Some(x) = StarObjLibWrapper::from_value(value) {
			Ok(Some(Self(x.0.clone())))
		} else if let Some(x) = StarImportedLibWrapper::from_value(value) {
			Ok(Some(Self(x.0.clone())))
		} else {
			Ok(None)
		}
	}
}

fn into_link_targets(links: UnpackList<LinkTargetArg>) -> Vec<Arc<dyn StarLinkTarget>> {
	links.items.into_iter().map(|x| x.0).collect()
}

#[starlark::starlark_module]
pub(crate) fn build_api(builder: &mut GlobalsBuilder) {
	fn add_static_library<'v>(
		name: String,
		sources: UnpackList<String>,
		#[starlark(default = Default::default())] link_private: UnpackList<LinkTargetArg>,
		#[starlark(default = Default::default())] link_public: UnpackList<LinkTargetArg>,
		#[starlark(default = Default::default())] include_dirs_private: UnpackList<String>,
		#[starlark(default = Default::default())] include_dirs_public: UnpackList<String>,
		#[starlark(default = Default::default())] defines_private: UnpackList<String>,
		#[starlark(default = Default::default())] defines_public: UnpackList<String>,
		#[starlark(default = Default::default())] link_flags_public: UnpackList<String>,
		#[starlark(default = NoneOr::None)] generator_vars: NoneOr<GeneratorVarsCallable<'v>>,
		eval: &mut Evaluator<'v, '_, '_>,
	) -> anyhow::Result<StarStaticLibWrapper> {
		let state = eval
			.extra
			.unwrap()
			.downcast_ref::<ProjectState>()
			.ok_or(anyhow::anyhow!("No state"))?;
		let lib = Arc::new(StarStaticLibrary {
			parent_project: Arc::downgrade(&state.project),
			name,
			sources: sources.items,
			link_private: into_link_targets(link_private),
			link_public: into_link_targets(link_public),
			include_dirs_private: include_dirs_private.items,
			include_dirs_public: include_dirs_public.items,
			defines_private: defines_private.items,
			defines_public: defines_public.items,
			link_flags_public: link_flags_public.items,
			generator_vars: generator_func(generator_vars, eval)?,
			output_name: None, // TODO(Travers)
		});
		let mut project = state.project.lock().map_err(|e| anyhow::anyhow!(e.to_string()))?;
		project.link_targets.push(StarLinkTargetRef::Static(lib.clone()));
		Ok(StarStaticLibWrapper(lib))
	}

	fn add_object_library<'v>(
		name: String,
		sources: UnpackList<String>,
		#[starlark(default = Default::default())] link_private: UnpackList<LinkTargetArg>,
		#[starlark(default = Default::default())] link_public: UnpackList<LinkTargetArg>,
		#[starlark(default = Default::default())] include_dirs_private: UnpackList<String>,
		#[starlark(default = Default::default())] include_dirs_public: UnpackList<String>,
		#[starlark(default = Default::default())] defines_private: UnpackList<String>,
		#[starlark(default = Default::default())] defines_public: UnpackList<String>,
		#[starlark(default = Default::default())] link_flags_public: UnpackList<String>,
		#[starlark(default = NoneOr::None)] generator_vars: NoneOr<GeneratorVarsCallable<'v>>,
		eval: &mut Evaluator<'v, '_, '_>,
	) -> anyhow::Result<StarObjLibWrapper> {
		let state = eval
			.extra
			.unwrap()
			.downcast_ref::<ProjectState>()
			.ok_or(anyhow::anyhow!("No state"))?;
		let lib = Arc::new(StarObjectLibrary {
			parent_project: Arc::downgrade(&state.project),
			name,
			sources: sources.items,
			link_private: into_link_targets(link_private),
			link_public: into_link_targets(link_public),
			include_dirs_private: include_dirs_private.items,
			include_dirs_public: include_dirs_public.items,
			defines_private: defines_private.items,
			defines_public: defines_public.items,
			link_flags_public: link_flags_public.items,
			generator_vars: generator_func(generator_vars, eval)?,
			output_name: None, // TODO(Travers)
		});
		let mut project = state.project.lock().map_err(|e| anyhow::anyhow!(e.to_string()))?;
		project.link_targets.push(StarLinkTargetRef::Object(lib.clone()));
		Ok(StarObjLibWrapper(lib))
	}

	fn add_interface_library<'v>(
		name: String,
		#[starlark(default = Default::default())] link: UnpackList<LinkTargetArg>,
		#[starlark(default = Default::default())] include_dirs: UnpackList<String>,
		#[starlark(default = Default::default())] defines: UnpackList<String>,
		#[starlark(default = Default::default())] link_flags: UnpackList<String>,
		// generator_vars: Option<StarGeneratorVars>,
		eval: &mut Evaluator<'v, '_, '_>,
	) -> anyhow::Result<StarIfaceLibWrapper> {
		let state = eval
			.extra
			.unwrap()
			.downcast_ref::<ProjectState>()
			.ok_or(anyhow::anyhow!("No state"))?;
		let lib = Arc::new(StarIfaceLibrary {
			parent_project: Arc::downgrade(&state.project),
			name,
			links: into_link_targets(link),
			include_dirs: include_dirs.items,
			defines: defines.items,
			link_flags: link_flags.items,
			// generator_vars: generator_func(generator_vars, eval)?,
		});
		let mut project = state.project.lock().map_err(|e| anyhow::anyhow!(e.to_string()))?;
		project.link_targets.push(StarLinkTargetRef::Interface(lib.clone()));
		Ok(StarIfaceLibWrapper(lib))
	}

	fn add_shared_library<'v>(
		name: String,
		sources: UnpackList<String>,
		#[starlark(default = Default::default())] link_private: UnpackList<LinkTargetArg>,
		#[starlark(default = Default::default())] link_public: UnpackList<LinkTargetArg>,
		#[starlark(default = Default::default())] include_dirs_private: UnpackList<String>,
		#[starlark(default = Default::default())] include_dirs_public: UnpackList<String>,
		#[starlark(default = Default::default())] defines_private: UnpackList<String>,
		#[starlark(default = Default::default())] defines_public: UnpackList<String>,
		#[starlark(default = Default::default())] link_flags_public: UnpackList<String>,
		#[starlark(default = NoneOr::None)] generator_vars: NoneOr<GeneratorVarsCallable<'v>>,
		eval: &mut Evaluator<'v, '_, '_>,
	) -> anyhow::Result<StarSharedLibWrapper> {
		let state = eval
			.extra
			.unwrap()
			.downcast_ref::<ProjectState>()
			.ok_or(anyhow::anyhow!("No state"))?;
		let lib = Arc::new(StarSharedLibrary {
			parent_project: Arc::downgrade(&state.project),
			name,
			sources: sources.items,
			link_private: into_link_targets(link_private),
			link_public: into_link_targets(link_public),
			include_dirs_private: include_dirs_private.items,
			include_dirs_public: include_dirs_public.items,
			defines_private: defines_private.items,
			defines_public: defines_public.items,
			link_flags_public: link_flags_public.items,
			generator_vars: generator_func(generator_vars, eval)?,
			output_name: None, // TODO(Travers)
		});
		let mut project = state.project.lock().map_err(|e| anyhow::anyhow!(e.to_string()))?;
		project.link_targets.push(StarLinkTargetRef::Shared(lib.clone()));
		Ok(StarSharedLibWrapper(lib))
	}

	fn add_executable<'v>(
		name: String,
		sources: UnpackList<String>,
		#[starlark(default = Default::default())] link: UnpackList<LinkTargetArg>,
		#[starlark(default = Default::default())] include_dirs: UnpackList<String>,
		#[starlark(default = Default::default())] defines: UnpackList<String>,
		#[starlark(default = Default::default())] link_flags: UnpackList<String>,
		#[starlark(default = NoneOr::None)] generator_vars: NoneOr<GeneratorVarsCallable<'v>>,
		eval: &mut Evaluator<'v, '_, '_>,
	) -> anyhow::Result<StarExecutableWrapper> {
		let state = eval
			.extra
			.unwrap()
			.downcast_ref::<ProjectState>()
			.ok_or(anyhow::anyhow!("No state"))?;
		let exe = Arc::new(StarExecutable {
			parent_project: Arc::downgrade(&state.project),
			name,
			sources: sources.items,
			links: into_link_targets(link),
			include_dirs: include_dirs.items,
			defines: defines.items,
			link_flags: link_flags.items,
			generator_vars: generator_func(generator_vars, eval)?,
			output_name: None, // TODO(Travers)
		});
		let mut project = state.project.lock().map_err(|e| anyhow::anyhow!(e.to_string()))?;
		project.executables.push(exe.clone());
		Ok(StarExecutableWrapper(exe))
	}
	fn generator_vars(
		#[starlark(default = Default::default())] sources: UnpackList<String>,
		#[starlark(default = Default::default())] include_dirs: UnpackList<String>,
		#[starlark(default = Default::default())] defines: UnpackList<String>,
		#[starlark(default = Default::default())] link_flags: UnpackList<String>,
		// eval: &mut Evaluator<'v, '_, '_>,
	) -> anyhow::Result<StarGeneratorVars> {
		Ok(StarGeneratorVars {
			sources: sources.items,
			include_dirs: include_dirs.items,
			defines: defines.items,
			link_flags: link_flags.items,
		})
	}
}

fn generator_func<'module>(
	arg: NoneOr<GeneratorVarsCallable<'module>>,
	eval: &mut Evaluator<'module, '_, '_>,
) -> anyhow::Result<Option<usize>> {
	let Some(callable) = arg.into_option() else {
		return Ok(None);
	};
	let mut items = match eval.module().extra_value() {
		Some(extra) => ListRef::from_value(extra)
			.ok_or_else(|| anyhow::anyhow!("Unexpected extra value type in module: {}", extra.get_type()))?
			.content()
			.to_vec(),
		None => Vec::new(),
	};
	let idx = items.len();
	items.push(callable.0);
	eval.module().set_extra_value(eval.heap().alloc(AllocList(items)));
	Ok(Some(idx))
}
