use core::fmt;

use allocative::Allocative;
use starlark::{
	environment::{Methods, MethodsBuilder},
	methods_static, starlark_module, starlark_simple_value,
	values::{
		NoSerialize, //
		ProvidesStaticType,
		StarlarkValue,
		none::NoneOr,
	},
};

const PAD: &str = "";
const INDENT_SIZE: usize = 4;

#[derive(Clone, Debug, Allocative, ProvidesStaticType, NoSerialize)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct StarContext {
	pub c_compiler: Option<StarContextCompiler>,
	pub cpp_compiler: Option<StarContextCompiler>,
}

impl fmt::Display for StarContext {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
		let width = f.width().unwrap_or(0);
		let width_plus = width + INDENT_SIZE;
		writeln!(f, "Context {{")?;
		write!(f, "{PAD:width_plus$}c_compiler: ")?;
		if let Some(compiler) = &self.c_compiler {
			writeln!(f, "{:width_plus$}", compiler)?;
		} else {
			writeln!(f, "None")?;
		}
		write!(f, "{PAD:width_plus$}cpp_compiler: ")?;
		if let Some(compiler) = &self.cpp_compiler {
			writeln!(f, "{:width_plus$}", compiler)?;
		} else {
			writeln!(f, "None")?;
		}
		write!(f, "{PAD:width$}}}")
	}
}

#[starlark_module]
fn context_methods(builder: &mut MethodsBuilder) {
	#[starlark(attribute)]
	fn c_compiler(this: &StarContext) -> anyhow::Result<NoneOr<StarContextCompiler>> {
		Ok(NoneOr::from_option(this.c_compiler.clone()))
	}

	#[starlark(attribute)]
	fn cpp_compiler(this: &StarContext) -> anyhow::Result<NoneOr<StarContextCompiler>> {
		Ok(NoneOr::from_option(this.cpp_compiler.clone()))
	}
}

methods_static!(CONTEXT_METHODS = context_methods);

#[starlark::values::starlark_value(type = "Context")]
impl<'v> StarlarkValue<'v> for StarContext {
	fn get_methods() -> Option<&'static Methods> {
		Some(CONTEXT_METHODS.methods())
	}
}

starlark_simple_value!(StarContext);

#[derive(Clone, Debug, Allocative, ProvidesStaticType, NoSerialize)]
pub(crate) struct StarContextCompiler {
	pub target_triple: String,
}

impl fmt::Display for StarContextCompiler {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
		let width = f.width().unwrap_or(0);
		let width_plus = width + INDENT_SIZE;
		write!(
			f,
			r#"ContextCompiler {{
{PAD:width_plus$}target_triple: {:width_plus$},
{PAD:width$}}}"#,
			self.target_triple,
		)
	}
}

#[starlark_module]
fn context_compiler_methods(builder: &mut MethodsBuilder) {
	#[starlark(attribute)]
	fn target_triple(this: &StarContextCompiler) -> anyhow::Result<String> {
		Ok(this.target_triple.clone())
	}
}

methods_static!(CONTEXT_COMPILER_METHODS = context_compiler_methods);

#[starlark::values::starlark_value(type = "ContextCompiler")]
impl<'v> StarlarkValue<'v> for StarContextCompiler {
	fn get_methods() -> Option<&'static Methods> {
		Some(CONTEXT_COMPILER_METHODS.methods())
	}
}

starlark_simple_value!(StarContextCompiler);
