pub mod index_map;
pub mod index_set;

use std::{
	borrow::Borrow,
	path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct SourcePath {
	pub full: PathBuf,
	pub name: String,
}

pub(crate) fn join_parent(parent_path: &Path, x: &String) -> SourcePath {
	let joined = parent_path.join(x); // If x is absolute, it replaces the current path.
	match joined.try_exists() {
		Ok(true) => match joined.canonicalize() {
			Ok(path) => SourcePath { full: path, name: x.clone() },
			Err(e) => {
				log::warn!("Could not canonicalize path \"{}\": {}", joined.to_string_lossy(), e);
				SourcePath { full: joined, name: x.clone() }
			}
		},
		Ok(false) => {
			log::warn!("Path does not exist: \"{}\"", joined.to_string_lossy());
			SourcePath { full: joined, name: x.clone() }
		}
		Err(e) => {
			log::warn!("Existence of path could not be confirmed \"{}\": {}", joined.to_string_lossy(), e);
			SourcePath { full: joined, name: x.clone() }
		}
	}
	// TODO(Travers): Check if there's a way to make clang/gcc/msvc support UNC paths
	// Implement dunce::canonicalize() ?
}

pub(crate) fn is_c_source(src_filename: &str) -> bool {
	src_filename.ends_with(".c") || src_filename.ends_with(".C")
}

pub(crate) fn is_cpp_source(src_filename: &str) -> bool {
	src_filename.ends_with(".cpp") || src_filename.ends_with(".cc")
}

pub(crate) fn is_cppm_source(src_filename: &str) -> bool {
	src_filename.ends_with(".cppm") || src_filename.ends_with(".ixx")
}

pub(crate) fn is_h_source(src_filename: &str) -> bool {
	src_filename.ends_with(".h") || src_filename.ends_with(".hpp")
}

pub(crate) fn is_nasm_source(src_filename: &str) -> bool {
	src_filename.ends_with(".asm")
}

#[derive(Clone, Debug, Default)]
pub struct Sources {
	pub c: Vec<SourcePath>,
	pub cpp: Vec<SourcePath>,
	pub cppm: Vec<SourcePath>,
	pub h: Vec<SourcePath>,
	pub nasm: Vec<SourcePath>,
}

impl Sources {
	pub fn iter(&self) -> impl Iterator<Item = &SourcePath> {
		self.c
			.iter()
			.chain(self.cpp.iter())
			.chain(self.cppm.iter())
			.chain(self.h.iter())
			.chain(self.nasm.iter())
	}

	pub fn into_iter(self) -> impl IntoIterator<Item = SourcePath> {
		self.c
			.into_iter()
			.chain(self.cpp.into_iter())
			.chain(self.cppm.into_iter())
			.chain(self.h.into_iter())
			.chain(self.nasm.into_iter())
	}

	pub fn extended_with<T: Borrow<Self>>(&self, other: T) -> Self {
		Sources {
			c: self.c.iter().chain(&other.borrow().c).cloned().collect(),
			cpp: self.cpp.iter().chain(&other.borrow().cpp).cloned().collect(),
			cppm: self.cppm.iter().chain(&other.borrow().cppm).cloned().collect(),
			h: self.h.iter().chain(&other.borrow().h).cloned().collect(),
			nasm: self.nasm.iter().chain(&other.borrow().nasm).cloned().collect(),
		}
	}

	pub(crate) fn from_slice(sources: &[String], parent_path: &Path) -> Result<Self, String> {
		sources
			.iter()
			.map(|x| join_parent(parent_path, x))
			.try_fold(Sources::default(), |mut acc, src| {
				if is_c_source(&src.name) {
					acc.c.push(src);
				} else if is_cpp_source(&src.name) {
					acc.cpp.push(src);
				} else if is_cppm_source(&src.name) {
					acc.cppm.push(src);
				} else if is_h_source(&src.name) {
					acc.h.push(src);
				} else if is_nasm_source(&src.name) {
					acc.nasm.push(src);
				} else {
					return Err(format!("Unknown source type: {}", &src.name));
				}
				Ok(acc)
			})
	}
}
