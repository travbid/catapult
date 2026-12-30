use core::fmt;
use std::collections::HashMap;

use allocative::Allocative;
use serde::Deserialize;
use starlark::{
	environment::{Methods, MethodsBuilder},
	methods_static, starlark_module, starlark_simple_value,
	values::{
		AllocValue,
		Heap, //
		NoSerialize,
		ProvidesStaticType,
		StarlarkValue,
		Value,
		none::NoneOr,
	},
};

use super::GlobalOptions;
use crate::toolchain::Toolchain;

const PAD: &str = "";
const INDENT_SIZE: usize = 4;

#[derive(Clone, Debug, Allocative)]
pub enum PkgOpt {
	Bool(bool),
	Int(i64),
	Float(f64),
	String(String),
}

impl fmt::Display for PkgOpt {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
		match self {
			PkgOpt::Bool(b) => write!(f, "{}", b),
			PkgOpt::Int(i) => write!(f, "{}", i),
			PkgOpt::Float(x) => write!(f, "{}", x),
			PkgOpt::String(s) => write!(f, "{}", s),
		}
	}
}

impl<'de> Deserialize<'de> for PkgOpt {
	fn deserialize<D>(d: D) -> Result<Self, <D as serde::Deserializer<'de>>::Error>
	where
		D: serde::Deserializer<'de>,
	{
		struct PkgOptVisitor;

		impl<'de> serde::de::Visitor<'de> for PkgOptVisitor {
			type Value = PkgOpt;

			fn expecting(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
				write!(f, "bool|int|float|str")
			}

			fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E>
			where
				E: serde::de::Error,
			{
				Ok(PkgOpt::Bool(v))
			}

			fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
			where
				E: serde::de::Error,
			{
				Ok(PkgOpt::Int(v))
			}

			fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
			where
				E: serde::de::Error,
			{
				Ok(PkgOpt::Float(v))
			}

			fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
			where
				E: serde::de::Error,
			{
				Ok(PkgOpt::String(v.to_owned()))
			}

			fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
			where
				E: serde::de::Error,
			{
				Ok(PkgOpt::String(v))
			}
		}
		d.deserialize_any(PkgOptVisitor)
	}
}

#[derive(Debug, Allocative, ProvidesStaticType, NoSerialize)]
pub(super) struct StarGlobal {
	global_options: StarGlobalOptions,
	package_options: StarPackageOptions,
	toolchain: StarToolchain,
}

impl StarGlobal {
	pub(super) fn new(
		options: &GlobalOptions,
		package_options: HashMap<String, PkgOpt>,
		toolchain: &Toolchain,
	) -> StarGlobal {
		let c_compiler = toolchain.c_compiler.as_ref().map(|compiler| StarCompiler {
			id: compiler.id(),
			version: StarVersion::from_str(compiler.version()),
		});
		let cpp_compiler = toolchain.cpp_compiler.as_ref().map(|compiler| StarCompiler {
			id: compiler.id(),
			version: StarVersion::from_str(compiler.version()),
		});
		let nasm_assembler = toolchain.nasm_assembler.as_ref().map(|assembler| StarAssembler {
			id: assembler.id(),
			version: StarVersion::from_str(assembler.version()),
		});
		StarGlobal {
			global_options: StarGlobalOptions {
				c_standard: options.c_standard.clone(),
				cpp_standard: options.cpp_standard.clone(),
				position_independent_code: options.position_independent_code,
			},
			package_options: StarPackageOptions(package_options),
			toolchain: StarToolchain { c_compiler, cpp_compiler, nasm_assembler },
		}
	}
}

impl fmt::Display for StarGlobal {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
		let width = f.width().unwrap_or(0);
		let width_plus = width + INDENT_SIZE;
		write!(
			f,
			r#"Global {{
{PAD:width_plus$}global_options: {:width_plus$},
{PAD:width_plus$}package_options: {:width_plus$},
{PAD:width_plus$}toolchain: {:width_plus$},
{PAD:width$}}}"#,
			self.global_options, self.package_options, self.toolchain,
		)
	}
}

#[starlark_module]
fn global_methods(builder: &mut MethodsBuilder) {
	#[starlark(attribute)]
	fn global_options(this: &StarGlobal) -> anyhow::Result<StarGlobalOptions> {
		Ok(this.global_options.clone())
	}

	#[starlark(attribute)]
	fn package_options(this: &StarGlobal) -> anyhow::Result<StarPackageOptions> {
		Ok(this.package_options.clone())
	}

	#[starlark(attribute)]
	fn toolchain(this: &StarGlobal) -> anyhow::Result<StarToolchain> {
		Ok(this.toolchain.clone())
	}
}

methods_static!(GLOBAL_METHODS = global_methods);

#[starlark::values::starlark_value(type = "Global")]
impl<'v> StarlarkValue<'v> for StarGlobal {
	fn get_methods() -> Option<&'static Methods> {
		Some(GLOBAL_METHODS.methods())
	}
}

starlark_simple_value!(StarGlobal);

#[derive(Clone, Debug, Allocative, ProvidesStaticType, NoSerialize)]
pub(super) struct StarGlobalOptions {
	c_standard: Option<String>,
	cpp_standard: Option<String>,
	position_independent_code: Option<bool>,
}

impl fmt::Display for StarGlobalOptions {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
		let width = f.width().unwrap_or(0);
		let width_plus = width + INDENT_SIZE;
		write!(
			f,
			r#"GlobalOptions {{
{PAD:width_plus$}c_standard: {},
{PAD:width_plus$}cpp_standard: {},
{PAD:width_plus$}position_independent_code: {},
{PAD:width$}}}"#,
			self.c_standard.as_deref().unwrap_or("None"),
			self.cpp_standard.as_deref().unwrap_or("None"),
			self.position_independent_code
				.map(|x| x.to_string())
				.unwrap_or("None".to_owned())
		)
	}
}

#[starlark_module]
fn global_options_methods(builder: &mut MethodsBuilder) {
	#[starlark(attribute)]
	fn c_standard(this: &StarGlobalOptions) -> anyhow::Result<NoneOr<String>> {
		Ok(NoneOr::from_option(this.c_standard.clone()))
	}

	#[starlark(attribute)]
	fn cpp_standard(this: &StarGlobalOptions) -> anyhow::Result<NoneOr<String>> {
		Ok(NoneOr::from_option(this.cpp_standard.clone()))
	}

	#[starlark(attribute)]
	fn position_independent_code(this: &StarGlobalOptions) -> anyhow::Result<NoneOr<bool>> {
		Ok(NoneOr::from_option(this.position_independent_code))
	}
}

methods_static!(GLOBAL_OPTIONS_METHODS = global_options_methods);

#[starlark::values::starlark_value(type = "GlobalOptions")]
impl<'v> StarlarkValue<'v> for StarGlobalOptions {
	fn get_methods() -> Option<&'static Methods> {
		Some(GLOBAL_OPTIONS_METHODS.methods())
	}
}

starlark_simple_value!(StarGlobalOptions);

#[derive(Clone, Debug, Allocative, ProvidesStaticType, NoSerialize)]
struct StarPackageOptions(HashMap<String, PkgOpt>);

impl fmt::Display for StarPackageOptions {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
		if self.0.is_empty() {
			return write!(f, "PackageOptions {{}}");
		}
		let width = f.width().unwrap_or(0);
		let width_plus = width + INDENT_SIZE;
		writeln!(f, "PackageOptions {{")?;
		for (key, val) in &self.0 {
			writeln!(f, "{PAD:width_plus$}{}: {}", key, val)?;
		}
		write!(f, "{PAD:width$}}}")
	}
}

#[starlark::values::starlark_value(type = "PackageOptions")]
impl<'v> StarlarkValue<'v> for StarPackageOptions {
	fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
		match self.0.get(attribute) {
			None => None,
			Some(x) => match x {
				PkgOpt::Bool(b) => Some(Value::new_bool(*b)),
				PkgOpt::Int(i) => Some(i.alloc_value(heap)),
				PkgOpt::Float(f) => Some(f.alloc_value(heap)),
				PkgOpt::String(s) => Some(s.alloc_value(heap)),
			},
		}
	}

	fn has_attr(&self, attribute: &str, _: Heap<'v>) -> bool {
		self.0.contains_key(attribute)
	}

	fn dir_attr(&self) -> Vec<String> {
		self.0.keys().cloned().collect()
	}
}

starlark_simple_value!(StarPackageOptions);

#[derive(Clone, Debug, Allocative, ProvidesStaticType, NoSerialize)]
pub(super) struct StarToolchain {
	c_compiler: Option<StarCompiler>,
	cpp_compiler: Option<StarCompiler>,
	nasm_assembler: Option<StarAssembler>,
}

impl fmt::Display for StarToolchain {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
		let width = f.width().unwrap_or(0);
		let width_plus = width + INDENT_SIZE;
		writeln!(f, "Toolchain {{")?;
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
		write!(f, "{PAD:width_plus$}nasm_assembler: ")?;
		if let Some(assembler) = &self.nasm_assembler {
			writeln!(f, "{:width_plus$}", assembler)?;
		} else {
			writeln!(f, "None")?;
		}
		write!(f, "{PAD:width$}}}")
	}
}

#[starlark_module]
fn toolchain_methods(builder: &mut MethodsBuilder) {
	#[starlark(attribute)]
	fn c_compiler(this: &StarToolchain) -> anyhow::Result<NoneOr<StarCompiler>> {
		Ok(NoneOr::from_option(this.c_compiler.clone()))
	}

	#[starlark(attribute)]
	fn cpp_compiler(this: &StarToolchain) -> anyhow::Result<NoneOr<StarCompiler>> {
		Ok(NoneOr::from_option(this.cpp_compiler.clone()))
	}

	#[starlark(attribute)]
	fn nasm_assembler(this: &StarToolchain) -> anyhow::Result<NoneOr<StarAssembler>> {
		Ok(NoneOr::from_option(this.nasm_assembler.clone()))
	}
}

methods_static!(TOOLCHAIN_METHODS = toolchain_methods);

#[starlark::values::starlark_value(type = "Toolchain")]
impl<'v> StarlarkValue<'v> for StarToolchain {
	fn get_methods() -> Option<&'static Methods> {
		Some(TOOLCHAIN_METHODS.methods())
	}
}

starlark_simple_value!(StarToolchain);

#[derive(Clone, Debug, Allocative, ProvidesStaticType, NoSerialize)]
pub(super) struct StarCompiler {
	id: String,
	version: StarVersion,
}

impl fmt::Display for StarCompiler {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
		let width = f.width().unwrap_or(0);
		let width_plus = width + INDENT_SIZE;
		write!(
			f,
			r#"Compiler {{
{PAD:width_plus$}id: "{}",
{PAD:width_plus$}version: {:width_plus$},
{PAD:width$}}}"#,
			self.id, self.version
		)
	}
}

#[starlark_module]
fn compiler_methods(builder: &mut MethodsBuilder) {
	#[starlark(attribute)]
	fn id(this: &StarCompiler) -> anyhow::Result<String> {
		Ok(this.id.clone())
	}

	#[starlark(attribute)]
	fn version(this: &StarCompiler) -> anyhow::Result<StarVersion> {
		Ok(this.version.clone())
	}
}

methods_static!(COMPILER_METHODS = compiler_methods);

#[starlark::values::starlark_value(type = "Compiler")]
impl<'v> StarlarkValue<'v> for StarCompiler {
	fn get_methods() -> Option<&'static Methods> {
		Some(COMPILER_METHODS.methods())
	}
}

starlark_simple_value!(StarCompiler);

#[derive(Clone, Debug, Allocative, ProvidesStaticType, NoSerialize)]
pub(super) struct StarAssembler {
	id: String,
	version: StarVersion,
}

impl fmt::Display for StarAssembler {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
		let width = f.width().unwrap_or(0);
		let width_plus = width + INDENT_SIZE;
		write!(
			f,
			r#"Assembler {{
{PAD:width_plus$}id: "{}",
{PAD:width_plus$}version: {:width_plus$},
{PAD:width$}}}"#,
			self.id, self.version
		)
	}
}

#[starlark_module]
fn assembler_methods(builder: &mut MethodsBuilder) {
	#[starlark(attribute)]
	fn id(this: &StarAssembler) -> anyhow::Result<String> {
		Ok(this.id.clone())
	}

	#[starlark(attribute)]
	fn version(this: &StarAssembler) -> anyhow::Result<StarVersion> {
		Ok(this.version.clone())
	}
}

methods_static!(ASSEMBLER_METHODS = assembler_methods);

#[starlark::values::starlark_value(type = "Assembler")]
impl<'v> StarlarkValue<'v> for StarAssembler {
	fn get_methods() -> Option<&'static Methods> {
		Some(ASSEMBLER_METHODS.methods())
	}
}

starlark_simple_value!(StarAssembler);

#[derive(Clone, Debug, Allocative, ProvidesStaticType, NoSerialize)]
pub(super) struct StarVersion {
	str: String,
	major: u32,
	minor: u32,
	patch: u32,
	revision: String,
}

impl StarVersion {
	fn from_str(ver: String) -> StarVersion {
		let str = ver.clone();
		let (semver, revision) = ver.split_once('-').unwrap_or((&ver, ""));
		let mut semver = semver.split('.');
		let major = semver.next().map_or(0, |x| x.parse().unwrap_or(0));
		let minor = semver.next().map_or(0, |x| x.parse().unwrap_or(0));
		let patch = semver.next().map_or(0, |x| x.parse().unwrap_or(0));
		StarVersion { str, major, minor, patch, revision: revision.to_owned() }
	}
}

impl fmt::Display for StarVersion {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> fmt::Result {
		let width = f.width().unwrap_or(0);
		let width_plus = width + INDENT_SIZE;
		write!(
			f,
			r#"Version {{
{PAD:width_plus$}str: "{}",
{PAD:width_plus$}major: {},
{PAD:width_plus$}minor: {},
{PAD:width_plus$}patch: {},
{PAD:width_plus$}revision: "{}",
{PAD:width$}}}"#,
			self.str, self.major, self.minor, self.patch, self.revision,
		)
	}
}

#[starlark_module]
fn version_methods(builder: &mut MethodsBuilder) {
	#[starlark(attribute)]
	fn str(this: &StarVersion) -> anyhow::Result<String> {
		Ok(this.str.clone())
	}

	#[starlark(attribute)]
	fn major(this: &StarVersion) -> anyhow::Result<u32> {
		Ok(this.major)
	}

	#[starlark(attribute)]
	fn minor(this: &StarVersion) -> anyhow::Result<u32> {
		Ok(this.minor)
	}

	#[starlark(attribute)]
	fn patch(this: &StarVersion) -> anyhow::Result<u32> {
		Ok(this.patch)
	}

	#[starlark(attribute)]
	fn revision(this: &StarVersion) -> anyhow::Result<String> {
		Ok(this.revision.clone())
	}
}

methods_static!(VERSION_METHODS = version_methods);

#[starlark::values::starlark_value(type = "Version")]
impl<'v> StarlarkValue<'v> for StarVersion {
	fn get_methods() -> Option<&'static Methods> {
		Some(VERSION_METHODS.methods())
	}
}

starlark_simple_value!(StarVersion);
