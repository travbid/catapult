use std::{
	path::PathBuf, //
	sync::Arc,
};

use crate::{
	executable::Executable, //
	link_type::LinkPtr,
};

#[derive(Debug)]
#[cfg_attr(test, derive(Default))]
pub struct ProjectInfo {
	pub name: String,
	pub path: PathBuf,
}

#[derive(Debug)]
#[cfg_attr(test, derive(Default))]
pub struct Project {
	pub info: Arc<ProjectInfo>,
	pub dependencies: Vec<Arc<Project>>,
	pub executables: Vec<Arc<Executable>>,
	pub link_targets: Vec<LinkPtr>,
}
