mod compiler;

use core::{cmp, hash};

use std::{
	collections::{BTreeMap, HashMap}, //
	fmt::Write as FmtWrite,
	fs,
	io::Write as IoWrite,
	path,
	path::Path,
	sync::Arc,
};

use starlark::values::OwnedFrozenValue;

use crate::{
	GlobalOptions,
	executable::Executable,
	link_type::LinkPtr,
	misc::{
		Sources, //
		index_map::IndexMap,
		index_set::IndexSet,
	},
	project::{Project, ProjectInfo},
	shared_library::SharedLibrary,
	target::{LinkTarget, Target},
	toolchain::{
		PbxItem,
		Toolchain,
		XcodeprojectProfile,
		compiler::Compiler, //
	},
};

#[derive(Clone)]
// TODO: Is there a better way?
struct ProjectPtr(Arc<Project>);
impl cmp::PartialEq for ProjectPtr {
	fn eq(&self, other: &ProjectPtr) -> bool {
		Arc::ptr_eq(&self.0, &other.0)
	}
}
impl cmp::Eq for ProjectPtr {}
impl cmp::PartialOrd for ProjectPtr {
	fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
		Some(self.cmp(other))
	}
}
impl cmp::Ord for ProjectPtr {
	fn cmp(&self, other: &Self) -> cmp::Ordering {
		self.0.info.name.cmp(&other.0.info.name)
	}
}
impl hash::Hash for ProjectPtr {
	fn hash<H: hash::Hasher>(&self, hasher: &mut H) {
		Arc::as_ptr(&self.0).hash(hasher)
	}
}

type ProjectMap = IndexMap<ProjectPtr, XcodeprojGraph>;

pub struct Xcode {}

impl Xcode {
	pub fn generate(
		project: Arc<Project>,
		build_dir: &Path,
		toolchain: Toolchain,
		global_opts: GlobalOptions,
	) -> Result<(), String> {
		generate_xcodeproj(&project, build_dir, toolchain, global_opts)
	}
}

type Key = i32;
type Map<T> = IndexMap<Key, T>;

struct XcodeprojGraph {
	// Roughly in hierarchical order (the *.xcodeproj file lists them in alphabetical order)
	project: PBXProject,
	groups: Map<PBXGroup>,
	native_targets: Map<PBXNativeTarget>,
	build_rules: Map<PBXBuildRule>,
	headers_build_phases: Map<PBXHeadersBuildPhase>,
	sources_build_phases: Map<PBXSourcesBuildPhase>,
	copy_files_build_phases: Map<PBXCopyFilesBuildPhase>,
	frameworks_build_phases: Map<PBXFrameworksBuildPhase>,
	build_files: Map<PBXBuildFile>,
	file_references: Map<PBXFileReference>,
	reference_proxies: Map<PBXReferenceProxy>,
	container_item_proxies: Map<PBXContainerItemProxy>,
	target_dependencies: Map<PBXTargetDependency>,
	configuration_lists: Map<XCConfigurationList>,
	build_configurations: Map<XCBuildConfiguration>,
}

impl XcodeprojGraph {
	fn write<W: IoWrite>(self, mut writer: W, project_name: &str) -> std::io::Result<()> {
		writer.write(
			br#"// !$*UTF8*$!
{
	archiveVersion = 1;
	classes = {
	};
	objectVersion = 77;
	objects = {

"#,
		)?;

		// /* Begin PBXAggregateTarget section */";
		// /* End PBXAggregateTarget section */";

		writer.write(b"/* Begin PBXBuildFile section */\n")?;
		for (_, build_file) in &self.build_files {
			match &build_file.file_ref {
				Reference::File(file_ref_ix) => {
					let file_ref = self.file_references.get(file_ref_ix).unwrap();
					write!(
						writer,
						"		{} /* {} in {} */ = {{isa = PBXBuildFile; fileRef = {} /* {} */; }};\n",
						build_file.id, file_ref.path, build_file.x_build_phase, file_ref.id, file_ref.path,
					)?;
				}
				Reference::Proxy(proxy_ix) => {
					let proxy = self.reference_proxies.get(proxy_ix).unwrap();
					write!(
						writer,
						"		{} /* {} in {} */ = {{isa = PBXBuildFile; fileRef = {} /* {} */; }};\n",
						build_file.id, build_file.x_name, build_file.x_build_phase, proxy.id, proxy.path
					)?;
				}
			}
		}
		writer.write(b"/* End PBXBuildFile section */\n\n")?;

		if !self.build_rules.is_empty() {
			writer.write(b"/* Begin PBXBuildRules section */\n\n")?;

			for (_, build_rule) in &self.build_rules {
				let PBXBuildRule { id, compiler_spec, file_type, .. } = build_rule;
				let script = build_rule.script.replace(r#"""#, r#"\""#);
				let is_editable = build_rule.is_editable as u8;
				write!(
					writer,
					r#"		{id} /* PBXBuildRule */ = {{
			isa = PBXBuildRule;
			compilerSpec = {compiler_spec};
			fileType = {file_type};
			inputFiles = (
"#
				)?;
				for input in &build_rule.input_files {
					write!(writer, "\t\t\t\t\"{input}\",\n")?;
				}
				write!(
					writer,
					r#"			);
			isEditable = {is_editable};
			outputFiles = (
"#
				)?;
				for output in &build_rule.output_files {
					write!(writer, "\t\t\t\t\"{output}\",\n")?;
				}
				write!(
					writer,
					r#"			);
			script = "{script}";
		}};"#
				)?;
			}
			writer.write(b"/* End PBXBuildRules section */\n\n")?;
		}

		if !self.container_item_proxies.is_empty() {
			writer.write(b"/* Begin PBXContainerItemProxy section */\n")?;
			for (_, proxy) in &self.container_item_proxies {
				let (container_portal_id, container_portal_name): (&str, &str) = match &proxy.container_portal {
					ContainerPortal::Project => (&self.project.id, "Project object"),
					ContainerPortal::FileReference(fr_ix) => {
						let file_reference = self.file_references.get(fr_ix).unwrap();
						(&file_reference.id, file_reference.name.as_ref().unwrap_or(&file_reference.path))
					}
				};
				write!(
					writer,
					r#"		{} /* PBXContainerItemProxy */ = {{
			isa = PBXContainerItemProxy;
			containerPortal = {} /* {} */;
			proxyType = {};
			remoteGlobalIDString = {};
			remoteInfo = {};
		}};
"#,
					proxy.id,
					container_portal_id,
					container_portal_name,
					proxy.proxy_type,
					proxy.remote_global_id_string,
					proxy.remote_info
				)?;
			}
			writer.write(b"/* End PBXContainerItemProxy section */\n\n")?;
		}
		if !self.copy_files_build_phases.is_empty() {
			writer.write(b"/* Begin PBXCopyFilesBuildPhase section */\n")?;
			for (_, build_phase) in &self.copy_files_build_phases {
				write!(
					writer,
					r#"		{} /* CopyFiles */ = {{
			isa = PBXCopyFilesBuildPhase;
			buildActionMask = {};
			dstPath = {};
			dstSubfolderSpec = {};
			files = (
"#,
					build_phase.base.id,
					build_phase.base.build_action_mask,
					build_phase.dst_path,
					build_phase.dst_subfolder_spec
				)?;
				for file_id in &build_phase.base.files {
					let file = self.build_files.get(file_id).unwrap();
					let file_ref_path = match &file.file_ref {
						Reference::File(file_ref) => &self.file_references.get(file_ref).unwrap().path,
						Reference::Proxy(proxy) => &self.reference_proxies.get(proxy).unwrap().path,
					};
					write!(writer, "\t\t\t\t{} /* {file_ref_path} in CopyFiles */,\n", file.id)?;
				}
				write!(
					writer,
					r#"			);
			runOnlyForDeploymentPostprocessing = {};
		}};
"#,
					build_phase.base.run_only_for_deployment_postprocessing as u8
				)?;
			}
			writer.write(b"/* End PBXCopyFilesBuildPhase section */\n\n")?;
		}

		writer.write(b"/* Begin PBXFileReference section */\n")?;
		for (_, file_ref) in &self.file_references {
			write_pbx_file_reference(&mut writer, file_ref)?;
		}
		writer.write(b"/* End PBXFileReference section */\n\n")?;

		if !self.frameworks_build_phases.is_empty() {
			writer.write(b"/* Begin PBXFrameworksBuildPhase section */\n")?;
			for (_, build_phase) in &self.frameworks_build_phases {
				write!(
					writer,
					r#"		{} /* Frameworks */ = {{
			isa = PBXFrameworksBuildPhase;
			buildActionMask = {};
			files = (
"#,
					build_phase.id, build_phase.build_action_mask
				)?;
				for file_id in &build_phase.files {
					let file = self.build_files.get(file_id).unwrap();
					let file_ref_path = match &file.file_ref {
						Reference::File(file_ref_id) => {
							let file_ref = self.file_references.get(file_ref_id).unwrap();
							&file_ref.path
						}
						Reference::Proxy(proxy_id) => &self.reference_proxies.get(proxy_id).unwrap().path,
					};
					write!(writer, "\t\t\t\t{} /* {} in Frameworks */,\n", file.id, file_ref_path)?;
				}
				write!(
					writer,
					r#"			);
			runOnlyForDeploymentPostprocessing = {};
		}};
"#,
					build_phase.run_only_for_deployment_postprocessing as u8
				)?;
			}
			writer.write(b"/* End PBXFrameworksBuildPhase section */\n\n")?;
		}

		writer.write(b"/* Begin PBXGroup section */\n")?;
		for (_, group) in &self.groups {
			self.write_pbx_group(&mut writer, group)?;
		}
		writer.write(b"/* End PBXGroup section */\n\n")?;

		if !self.headers_build_phases.is_empty() {
			writer.write(b"/* Begin PBXHeadersBuildPhase section */\n")?;
			for (_, build_phase) in &self.headers_build_phases {
				write!(
					writer,
					r#"		{} /* Headers */ = {{
			isa = PBXHeadersBuildPhase;
			buildActionMask = {};
			files = (
"#,
					build_phase.id, build_phase.build_action_mask
				)?;
				for file_id in &build_phase.files {
					let file = self.build_files.get(file_id).unwrap();
					let file_ref = match &file.file_ref {
						Reference::File(file_ref) => self.file_references.get(file_ref).unwrap(),
						Reference::Proxy(_) => panic!("TODO"),
					};
					write!(writer, "\t\t\t\t{} /* {} in Headers */,\n", file.id, file_ref.path)?;
				}
				write!(
					writer,
					r#"			);
			runOnlyForDeploymentPostprocessing = {};
		}};
"#,
					build_phase.run_only_for_deployment_postprocessing as u8
				)?;
			}
			writer.write(b"/* End PBXHeadersBuildPhase section */\n\n")?;
		}

		writer.write(b"/* Begin PBXNativeTarget section */\n")?;
		for (_, native_target) in &self.native_targets {
			self.write_pbx_native_target(&mut writer, native_target)?;
		}
		writer.write(b"/* End PBXNativeTarget section */\n\n")?;

		writer.write(b"/* Begin PBXProject section */\n")?;
		let pbx_project = &self.project;
		write!(
			writer,
			r#"		{} /* Project object */ = {{
			isa = PBXProject;
			attributes = {{
				BuildIndependentTargetsInParallel = {};
				LastUpgradeCheck = {};
				TargetAttributes = {{
"#,
			pbx_project.id,
			pbx_project.attribute_build_indpendent_targets_in_parallel as u8,
			pbx_project.attribute_last_upgrade_check
		)?;
		for target_attribute in &pbx_project.attribute_target_attributes {
			write!(
				writer,
				r#"					{} = {{
						{};
					}};
"#,
				target_attribute.0, target_attribute.1
			)?;
		}
		write!(
			writer,
			r#"				}};
			}};
			buildConfigurationList = {} /* Build configuration list for PBXProject "{project_name}" */;
			developmentRegion = {};
			hasScannedForEncodings = {};
			knownRegions = (
"#,
			self.configuration_lists
				.get(&pbx_project.build_configuration_list)
				.unwrap()
				.id,
			// pbx_project.compatibility_version,
			pbx_project.development_region,
			pbx_project.has_scanned_for_encodings as u8,
		)?;
		for region in &pbx_project.known_regions {
			write!(writer, "				{region},\n")?;
		}
		let product_ref_group = self.groups.get(&pbx_project.product_ref_group).unwrap();
		write!(
			writer,
			r#"			);
			mainGroup = {};
			minimizedProjectReferenceProxies = 1;
			preferredProjectObjectVersion = 77;
			productRefGroup = {} /* {} */;
			projectDirPath = {};
"#,
			self.groups.get(&pbx_project.main_group).unwrap().id,
			product_ref_group.id,
			product_ref_group.name.as_ref().unwrap(),
			pbx_project.project_dir_path,
		)?;
		if !pbx_project.project_references.is_empty() {
			writer.write(b"			projectReferences = (\n")?;
			for (product_group, project_ref) in &pbx_project.project_references {
				let project_ref = self.file_references.get(project_ref).unwrap();
				write!(
					writer,
					r#"				{{
					ProductGroup = {} /* Products */;
					ProjectRef = {} /* {} */;
				}},
"#,
					self.groups.get(product_group).unwrap().id,
					project_ref.id,
					project_ref.name.as_ref().unwrap()
				)?;
			}
			writer.write(b"			);\n")?;
		}
		write!(
			writer,
			r#"			projectRoot = "{}";
			targets = (
"#,
			pbx_project.project_root,
		)?;
		for target_id in &pbx_project.targets {
			let target = self.native_targets.get(target_id).unwrap();
			write!(writer, "				{} /* {} */,\n", target.id, target.name)?;
		}
		writer.write(b"			);\n		};\n")?;
		writer.write(b"/* End PBXProject section */\n\n")?;

		if !self.reference_proxies.is_empty() {
			writer.write(b"/* Begin PBXReferenceProxy section */\n")?;
			for (_, ref_proxy) in &self.reference_proxies {
				write!(
					writer,
					r#"		{} /* {} */ = {{
			isa = PBXReferenceProxy;
			fileType = {};
"#,
					ref_proxy.id, ref_proxy.path, ref_proxy.file_type,
				)?;
				if let Some(name) = &ref_proxy.name {
					write!(writer, "\t\t\tname = {name};\n")?;
				}
				write!(
					writer,
					r#"			path = {};
			remoteRef = {} /* PBXContainerItemProxy */;
			sourceTree = {};
		}};
"#,
					ref_proxy.path,
					self.container_item_proxies.get(&ref_proxy.remote_ref).unwrap().id,
					ref_proxy.source_tree
				)?;
			}
			writer.write(b"/* End PBXReferenceProxy section */\n\n")?;
		}

		writer.write(b"/* Begin PBXSourcesBuildPhase section */\n")?;
		for (_, build_phase) in &self.sources_build_phases {
			write!(
				writer,
				r#"		{} /* Sources */ = {{
			isa = PBXSourcesBuildPhase;
			buildActionMask = {};
			files = (
"#,
				build_phase.id, build_phase.build_action_mask
			)?;
			for file_id in &build_phase.files {
				let file = self.build_files.get(file_id).unwrap();
				let file_ref = match &file.file_ref {
					Reference::File(file_ref) => self.file_references.get(file_ref).unwrap(),
					Reference::Proxy(_) => panic!("Unexpected PBXReferenceProxy"),
				};
				write!(
					writer,
					"\t\t\t\t{} /* {} in Sources */,\n",
					file.id,
					file_ref.name.as_ref().unwrap_or(&file_ref.path)
				)?;
			}
			write!(
				writer,
				r#"			);
			runOnlyForDeploymentPostprocessing = {};
		}};
"#,
				build_phase.run_only_for_deployment_postprocessing as u8
			)?;
		}
		writer.write(b"/* End PBXSourcesBuildPhase section */\n\n")?;

		if !self.target_dependencies.is_empty() {
			writer.write(b"/* Begin PBXTargetDependency section */\n")?;
			for (_, target_dependency) in &self.target_dependencies {
				let target_proxy = self
					.container_item_proxies
					.get(&target_dependency.target_proxy)
					.unwrap();
				write!(
					writer,
					"		{} /* PBXTargetDependency */ = {{\n			isa = PBXTargetDependency;\n",
					target_dependency.id
				)?;
				if let Some(target_key) = target_dependency.target {
					let target = self.native_targets.get(&target_key).unwrap();
					write!(writer, "			target = {} /* {} */;\n", target.id, target.name)?;
				}
				write!(writer, "			targetProxy = {} /* PBXContainerItemProxy */;\n		}};\n", target_proxy.id)?;
			}
			writer.write(b"/* End PBXTargetDependency section */\n\n")?;
		}

		writer.write(b"/* Begin XCBuildConfiguration section */\n")?;
		for (_, build_configuration) in &self.build_configurations {
			write_xc_build_configuration(&mut writer, build_configuration)?;
		}
		writer.write(b"/* End XCBuildConfiguration section */\n\n")?;

		writer.write(b"/* Begin XCConfigurationList section */\n")?;
		for (_, configuration_list) in &self.configuration_lists {
			self.write_xc_configuration_list(&mut writer, configuration_list)?;
		}
		writer.write(b"/* End XCConfigurationList section */\n")?;

		write!(
			writer,
			r#"	}};
	rootObject = {} /* Project object */;
}}
"#,
			pbx_project.id
		)
	}

	fn write_pbx_group<W: IoWrite>(&self, mut writer: W, group: &PBXGroup) -> std::io::Result<()> {
		let comment = if let Some(name) = &group.name {
			"/* ".to_owned() + name + " */ "
		} else if let Some(path) = &group.path {
			"/* ".to_owned() + path + " */ "
		} else {
			String::new()
		};
		write!(
			writer,
			r#"		{} {}= {{
			isa = PBXGroup;
			children = (
"#,
			group.id, comment
		)?;
		for child_id in &group.children {
			if let Some(group) = self.groups.get(child_id) {
				if let Some(name) = group.name.as_ref() {
					write!(writer, "\t\t\t\t{} /* {name} */,\n", group.id)?;
				} else if let Some(path) = group.path.as_ref() {
					write!(writer, "\t\t\t\t{} /* {path} */,\n", group.id)?;
				} else {
					write!(writer, "\t\t\t\t{},\n", group.id)?;
				}
			} else if let Some(file_ref) = self.file_references.get(child_id) {
				let file_ref_name = file_ref.name.as_ref().unwrap_or(&file_ref.path);
				write!(writer, "\t\t\t\t{} /* {} */,\n", file_ref.id, file_ref_name)?;
			} else if let Some(proxy) = self.reference_proxies.get(child_id) {
				write!(writer, "\t\t\t\t{} /* {} */,\n", proxy.id, proxy.path)?;
			} else {
				panic!("Could not find {child_id}");
			}
		}
		writer.write(b"			);\n")?;
		if let Some(name) = &group.name {
			write!(writer, "			name = {};\n", name)?;
		}
		if let Some(path) = &group.path {
			write!(writer, "			path = {};\n", path)?;
		}
		write!(
			writer,
			r#"			sourceTree = {};
		}};
"#,
			group.source_tree
		)
	}

	fn write_pbx_native_target<W: IoWrite>(
		&self,
		mut writer: W,
		native_target: &PBXNativeTarget,
	) -> std::io::Result<()> {
		let build_configuration_list = self
			.configuration_lists
			.get(&native_target.build_configuration_list)
			.unwrap();
		write!(
			writer,
			r#"		{} /* {} */ = {{
			isa = PBXNativeTarget;
			buildConfigurationList = {} /* Build configuration list for PBXNativeTarget "{}" */;
			buildPhases = (
"#,
			native_target.id, native_target.name, build_configuration_list.id, native_target.name
		)?;
		for build_phase_id in &native_target.build_phases {
			if let Some(build_phase) = self.headers_build_phases.get(build_phase_id) {
				write!(writer, "				{} /* Headers */,\n", build_phase.id)?;
			} else if let Some(build_phase) = self.sources_build_phases.get(build_phase_id) {
				write!(writer, "				{} /* Sources */,\n", build_phase.id)?;
			} else if let Some(build_phase) = self.frameworks_build_phases.get(build_phase_id) {
				write!(writer, "				{} /* Frameworks */,\n", build_phase.id)?;
			} else if let Some(build_phase) = self.copy_files_build_phases.get(build_phase_id) {
				write!(writer, "				{} /* CopyFiles */,\n", build_phase.base.id)?;
			} else {
				panic!("TODO");
			}
		}
		writer.write(
			br#"			);
			buildRules = (
"#,
		)?;
		for build_rule_key in &native_target.build_rules {
			let build_rule = self.build_rules.get(build_rule_key).unwrap();
			write!(writer, "				{},\n", build_rule.id)?;
		}
		writer.write(
			br#"			);
			dependencies = (
"#,
		)?;
		for dependency in &native_target.dependencies {
			let target_dependency = self.target_dependencies.get(dependency).unwrap();
			write!(writer, "				{} /* PBXTargetDependency */,\n", target_dependency.id)?;
		}
		let product_reference = self.file_references.get(&native_target.product_reference).unwrap();
		write!(
			writer,
			r#"			);
			name = {};
			packageProductDependencies = (
			);
			productName = {};
			productReference = {} /* {} */;
			productType = "{}";
		}};
"#,
			native_target.name,
			native_target.product_name,
			product_reference.id,
			product_reference.path,
			native_target.product_type
		)
	}

	fn write_xc_configuration_list<W: IoWrite>(
		&self,
		mut writer: W,
		build_configuration_list: &XCConfigurationList,
	) -> std::io::Result<()> {
		write!(
			writer,
			r#"		{} /* Build configuration list for {} "{}" */ = {{
			isa = XCConfigurationList;
			buildConfigurations = (
"#,
			build_configuration_list.id, build_configuration_list.x_target_type, build_configuration_list.x_target_name
		)?;
		for build_config_id in &build_configuration_list.build_configurations {
			let build_config = self.build_configurations.get(build_config_id).unwrap();
			write!(writer, "				{} /* {} */,\n", build_config.id, build_config.name)?;
		}
		write!(
			writer,
			r#"			);
			defaultConfigurationIsVisible = {};
			defaultConfigurationName = {};
		}};
"#,
			build_configuration_list.default_configuration_is_visible as u8,
			build_configuration_list.default_configuration_name
		)
	}
} // impl XcodeprojGraph

fn write_pbx_file_reference<W: IoWrite>(mut writer: W, file_ref: &PBXFileReference) -> std::io::Result<()> {
	let file_ref_name = file_ref.name.as_ref().unwrap_or(&file_ref.path);
	write!(writer, "		{} /* {} */ = {{isa = PBXFileReference; ", file_ref.id, file_ref_name)?;
	match &file_ref.file_type {
		FileRefType::Explicit(file_type) => write!(writer, "explicitFileType = {file_type}; ")?,
		FileRefType::LastKnown(file_type) => write!(writer, "lastKnownFileType = {file_type}; ")?,
	};
	if let Some(include) = file_ref.include_in_index {
		write!(writer, "includeInIndex = {}; ", include as u8)?;
	}
	if let Some(name) = &file_ref.name {
		write!(writer, "name = {name}; ")?;
	}
	write!(writer, "path = {}; sourceTree = {}; }};\n", file_ref.path, file_ref.source_tree)
}

fn write_xc_build_configuration<W: IoWrite>(mut writer: W, build_config: &XCBuildConfiguration) -> std::io::Result<()> {
	write!(
		writer,
		r#"		{} /* {} */ = {{
			isa = XCBuildConfiguration;
			buildSettings = {{
"#,
		build_config.id, build_config.name,
	)?;
	for (key, value) in &build_config.build_settings {
		write!(writer, "				{} = {:\t>4};\n", key, value)?;
	}
	write!(
		writer,
		r#"			}};
			name = {};
		}};
"#,
		build_config.name
	)
}

fn generate_xcodeproj(
	project: &Arc<Project>,
	build_dir: &Path,
	toolchain: Toolchain,
	global_opts: GlobalOptions,
) -> Result<(), String> {
	let pbx_projects = transform_build_graph_to_xcode_graphs(project.clone(), toolchain, &global_opts, build_dir)?;
	for (subproject, xcodeproj) in pbx_projects {
		let pbxproj_path = build_dir
			.join(&subproject.0.info.name)
			.join(subproject.0.info.name.clone() + ".xcodeproj")
			.join("project.pbxproj");
		if let Err(e) = fs::create_dir_all(pbxproj_path.parent().unwrap()) {
			return Err(format!("Error creating directory for \"{}\": {}", pbxproj_path.to_string_lossy(), e));
		};

		let tmp_pbxproj_path = pbxproj_path.with_added_extension(".tmp");
		let mut f = match fs::File::create(&tmp_pbxproj_path) {
			Ok(x) => x,
			Err(e) => return Err(format!("Error creating file at \"{}\": {}", pbxproj_path.to_string_lossy(), e)),
		};
		if let Err(e) = xcodeproj.write(&mut f, &subproject.0.info.name) {
			return Err(format!("Error writing file at \"{}\": {}", pbxproj_path.to_string_lossy(), e));
		};
		if let Err(e) = f.sync_all() {
			return Err(format!("Error syncing file at \"{}\": {}", pbxproj_path.to_string_lossy(), e));
		}
		if let Err(e) = fs::rename(&tmp_pbxproj_path, &pbxproj_path) {
			let _ = fs::remove_file(&tmp_pbxproj_path);
			return Err(format!("Error saving {}: {}", pbxproj_path.to_string_lossy(), e));
		}
	}
	Ok(())
}

struct IdGenerator {
	str_counter: i32,
	int_counter: i32,
}

impl IdGenerator {
	fn next(&mut self) -> i32 {
		self.int_counter += 1;
		self.int_counter
	}
	fn new_id(&mut self) -> String {
		let ret = format!("{:024X}", self.str_counter);
		self.str_counter += 1;
		ret
	}
}

struct SubGraph {
	// project: PBXProject,
	groups: Map<PBXGroup>,
	native_targets: Map<PBXNativeTarget>,
	build_rules: Map<PBXBuildRule>,
	headers_build_phases: Map<PBXHeadersBuildPhase>,
	sources_build_phases: Map<PBXSourcesBuildPhase>,
	copy_files_build_phases: Map<PBXCopyFilesBuildPhase>,
	frameworks_build_phases: Map<PBXFrameworksBuildPhase>,
	build_files: Map<PBXBuildFile>,
	file_references: Map<PBXFileReference>,
	reference_proxies: Map<PBXReferenceProxy>,
	container_item_proxies: Map<PBXContainerItemProxy>,
	target_dependencies: Map<PBXTargetDependency>,
	configuration_lists: Map<XCConfigurationList>,
	build_configurations: Map<XCBuildConfiguration>,
}

struct GlobalTargetMeta {
	project_info: Arc<ProjectInfo>,
	native_target_id: String,
	product_reference_id: String,
	target_name: String,
	product_name: String,
	local_key: Key,
	product_kind: XcodeProductKind,
}

#[derive(Clone, Copy)]
enum XcodeProductKind {
	StaticArchive,
	DynamicLibrary,
	Executable,
}

impl XcodeProductKind {
	fn built_products_filename(self, output_basename: &str) -> String {
		match self {
			Self::StaticArchive => format!("lib{}.a", output_basename),
			Self::DynamicLibrary => format!("{}.dylib", output_basename),
			Self::Executable => output_basename.to_owned(),
		}
	}

	fn reference_proxy_explicit_type(self) -> ExplicitFileType {
		match self {
			XcodeProductKind::StaticArchive => ExplicitFileType::Archive,
			XcodeProductKind::DynamicLibrary => ExplicitFileType::Dylib,
			XcodeProductKind::Executable => ExplicitFileType::Executable,
		}
	}
}

fn transform_build_graph_to_xcode_graphs(
	project: Arc<Project>,
	toolchain: Toolchain,
	global_opts: &GlobalOptions,
	build_dir: &Path,
) -> Result<ProjectMap, String> {
	let mut profiles = toolchain
		.profile
		.iter()
		.filter_map(|x| x.1.xcodeproj.as_ref().map(|prof| (x.0.clone(), prof.clone())))
		.collect::<BTreeMap<String, XcodeprojectProfile>>();
	if profiles.is_empty() {
		return Err(
			"Toolchain doesn't contain any profiles with a \"xcodeproj\" section, required for Xcode generator"
				.to_owned(),
		);
	}
	let compiler = compiler::Xcode {};
	if let Some(c_std) = &global_opts.c_standard {
		for profile in profiles.values_mut() {
			profile
				.project
				.insert("GCC_C_LANGUAGE_STANDARD".to_owned(), PbxItem::String(compiler.c_std_flag(c_std)?));
		}
	}
	if let Some(cpp_std) = &global_opts.cpp_standard {
		for profile in profiles.values_mut() {
			profile
				.project
				.insert("CLANG_CXX_LANGUAGE_STANDARD".to_owned(), PbxItem::String(compiler.cpp_std_flag(cpp_std)?));
		}
	}
	let mut global_targets = HashMap::new();
	let mut projects = ProjectMap::new();
	let mut id_gen = IdGenerator { str_counter: 0, int_counter: 0 };
	transform_graph_inner(
		&project,
		&profiles,
		global_opts,
		build_dir,
		&toolchain,
		&mut global_targets,
		&mut projects,
		&mut id_gen,
	)?;
	Ok(projects)
}

fn transform_graph_inner(
	project: &Arc<Project>,
	profiles: &BTreeMap<String, XcodeprojectProfile>,
	global_opts: &GlobalOptions,
	build_dir: &Path,
	toolchain: &Toolchain,
	global_targets: &mut HashMap<*const dyn Target, GlobalTargetMeta>,
	projects: &mut ProjectMap,
	id_gen: &mut IdGenerator,
) -> Result<(), String> {
	for dep in &project.dependencies {
		if projects.contains_key(&ProjectPtr(dep.clone())) {
			continue;
		}
		transform_graph_inner(dep, profiles, global_opts, build_dir, toolchain, global_targets, projects, id_gen)?;
	}
	let mut graph = SubGraph {
		groups: Map::new(),
		native_targets: Map::new(),
		build_rules: Map::new(),
		headers_build_phases: Map::new(),
		sources_build_phases: Map::new(),
		copy_files_build_phases: Map::new(),
		frameworks_build_phases: Map::new(),
		build_files: Map::new(),
		file_references: Map::new(),
		reference_proxies: Map::new(),
		container_item_proxies: Map::new(),
		target_dependencies: Map::new(),
		configuration_lists: Map::new(),
		build_configurations: Map::new(),
	};
	let project_build_configuration_list_id = id_gen.next();
	{
		let mut project_xc_build_configurations = Vec::new();
		for (profile_name, profile) in profiles {
			let key = id_gen.next();
			graph.build_configurations.insert(
				key,
				XCBuildConfiguration {
					id: id_gen.new_id(),
					name: profile_name.clone(),
					build_settings: profile
						.project
						.iter()
						.map(|(key, value)| {
							(
								key.clone(),
								match value {
									PbxItem::String(item) => BuildSetting::Single(item.clone()),
									PbxItem::Vec(item) => BuildSetting::Array(item.clone()),
								},
							)
						})
						.collect(),
				},
			);
			project_xc_build_configurations.push(key);
		}
		let project_build_configuration_list = XCConfigurationList {
			id: id_gen.new_id(),
			build_configurations: project_xc_build_configurations,
			default_configuration_is_visible: false,
			default_configuration_name: profiles.first_key_value().unwrap().0.clone(), // TODO(Travers)
			x_target_name: project.info.name.clone(),
			x_target_type: "PBXProject".to_owned(),
		};
		graph
			.configuration_lists
			.insert(project_build_configuration_list_id, project_build_configuration_list);
	}

	let native_target_build_configurations: Vec<XCBuildConfiguration> = profiles
		.iter()
		.map(|(profile_name, profile)| XCBuildConfiguration {
			id: "-".to_owned(),
			name: profile_name.clone(),
			build_settings: profile
				.native_target
				.iter()
				.map(|(key, value)| {
					(
						key.clone(),
						match value {
							PbxItem::String(item) => BuildSetting::Single(item.clone()),
							PbxItem::Vec(item) => BuildSetting::Array(item.clone()),
						},
					)
				})
				.collect(),
		})
		.collect();

	let (native_targets, external_projects) = project_targets(
		&project,
		&native_target_build_configurations,
		toolchain,
		&mut graph,
		id_gen,
		global_targets,
		build_dir,
	)?;

	let product_group_key = id_gen.next();
	{
		let mut children = Vec::new();
		for target in &native_targets {
			let nt = graph.native_targets.get(target).unwrap();
			children.push(nt.product_reference);
		}
		let product_group = PBXGroup {
			id: id_gen.new_id(),
			children,
			name: Some("Products".to_owned()),
			path: None,
			source_tree: "\"<group>\"".to_owned(),
		};
		graph.groups.insert(product_group_key, product_group);
	}
	let mut main_group_children: Vec<Key> = external_projects
		.iter()
		.map(|(_, project_ref_key)| *project_ref_key)
		.collect();
	for nt_id in &native_targets {
		let target = graph.native_targets.get(nt_id).unwrap();
		let mut children = Vec::new();
		for build_phase_key in &target.build_phases {
			let file_keys = if let Some(build_phase) = graph.headers_build_phases.get(build_phase_key) {
				build_phase.files.clone()
			} else if let Some(build_phase) = graph.sources_build_phases.get(build_phase_key) {
				build_phase.files.clone()
			} else if graph.frameworks_build_phases.contains_key(build_phase_key) {
				continue;
			} else {
				panic!("TODO");
			};
			if file_keys.is_empty() {
				continue;
			}
			children.extend(
				file_keys
					.iter()
					.map(|key| match graph.build_files.get(key).unwrap().file_ref {
						Reference::File(x) => x,
						Reference::Proxy(x) => x,
					}),
			);
		}
		let child_id = id_gen.next();
		graph.groups.insert(
			child_id,
			PBXGroup {
				id: id_gen.new_id(),
				children,
				name: Some(target.name.clone()),
				path: None,
				source_tree: "\"<group>\"".to_owned(),
			},
		);
		main_group_children.push(child_id);
	}
	main_group_children.push(product_group_key);
	// main_group_children.push(frameworks_group_key);

	let main_group_key = id_gen.next();
	graph.groups.insert(
		main_group_key,
		PBXGroup {
			id: id_gen.new_id(),
			children: main_group_children,
			name: None,
			path: None,
			source_tree: "\"<group>\"".to_owned(),
		},
	);

	let pbx_project = PBXProject {
		id: id_gen.new_id(),
		attribute_build_indpendent_targets_in_parallel: true,
		attribute_last_upgrade_check: 2610,
		attribute_target_attributes: native_targets
			.iter()
			.map(|x| (graph.native_targets.get(x).unwrap().id.clone(), "CreatedOnToolsVersion = 26.1.1".to_owned()))
			.collect(),
		build_configuration_list: project_build_configuration_list_id,
		compatibility_version: "\"Xcode 16.0\"".to_owned(),
		development_region: "en".to_owned(),
		has_scanned_for_encodings: false,
		known_regions: vec!["en".to_owned(), "Base".to_owned()],
		main_group: main_group_key,
		product_ref_group: product_group_key,
		project_dir_path: path::absolute(&project.info.path)
			.unwrap()
			.to_string_lossy()
			.to_string(),
		project_references: external_projects,
		project_root: String::new(),
		targets: graph.native_targets.keys().collect(),
	};

	projects.insert(
		ProjectPtr(project.clone()),
		XcodeprojGraph {
			project: pbx_project,
			groups: graph.groups,
			native_targets: graph.native_targets,
			build_rules: graph.build_rules,
			headers_build_phases: graph.headers_build_phases,
			sources_build_phases: graph.sources_build_phases,
			copy_files_build_phases: graph.copy_files_build_phases,
			frameworks_build_phases: graph.frameworks_build_phases,
			build_files: graph.build_files,
			file_references: graph.file_references,
			reference_proxies: graph.reference_proxies,
			container_item_proxies: graph.container_item_proxies,
			target_dependencies: graph.target_dependencies,
			configuration_lists: graph.configuration_lists,
			build_configurations: graph.build_configurations,
		},
	);
	Ok(())
}

#[inline]
fn as_key<T: Target + 'static>(target: &Arc<T>) -> *const dyn Target {
	Arc::<T>::as_ptr(target) as *const dyn Target
}

fn link_as_key(link: &LinkPtr) -> *const dyn Target {
	match link {
		LinkPtr::Static(x) => as_key(x),
		LinkPtr::Object(x) => as_key(x),
		LinkPtr::Interface(x) => as_key(x),
		LinkPtr::Shared(x) => as_key(x),
	}
}

fn project_targets(
	project: &Project,
	native_target_build_configs: &[XCBuildConfiguration],
	toolchain: &Toolchain,
	graph: &mut SubGraph,
	id_gen: &mut IdGenerator,
	global_targets: &mut HashMap<*const dyn Target, GlobalTargetMeta>,
	build_dir: &Path,
) -> Result<(Vec<Key>, Vec<(Key, Key)>), String> {
	let mut native_target_keys = Vec::new();
	let mut external_projects = HashMap::<String, (Key, Key)>::new();

	for lib in &project.link_targets {
		match lib {
			LinkPtr::Static(lib) => {
				let key = new_native_target_archive(
					lib.as_ref(),
					&lib.sources,
					&lib.generator_vars,
					native_target_build_configs,
					toolchain,
					graph,
					id_gen,
					global_targets,
					&mut external_projects,
					build_dir,
				)?;
				let nt = graph.native_targets.get(&key).unwrap();
				let prod_ref = graph.file_references.get(&nt.product_reference).unwrap();
				global_targets.insert(
					as_key(lib),
					GlobalTargetMeta {
						project_info: project.info.clone(),
						native_target_id: nt.id.clone(),
						product_reference_id: prod_ref.id.clone(),
						target_name: nt.name.clone(),
						product_name: nt.product_name.clone(),
						local_key: key,
						product_kind: XcodeProductKind::StaticArchive,
					},
				);
				native_target_keys.push(key);
			}
			LinkPtr::Object(lib) => {
				let key = new_native_target_archive(
					lib.as_ref(),
					&lib.sources,
					&lib.generator_vars,
					native_target_build_configs,
					toolchain,
					graph,
					id_gen,
					global_targets,
					&mut external_projects,
					build_dir,
				)?;
				let nt = graph.native_targets.get(&key).unwrap();
				let prod_ref = graph.file_references.get(&nt.product_reference).unwrap();
				global_targets.insert(
					as_key(lib),
					GlobalTargetMeta {
						project_info: project.info.clone(),
						native_target_id: nt.id.clone(),
						product_reference_id: prod_ref.id.clone(),
						target_name: nt.name.clone(),
						product_name: nt.product_name.clone(),
						local_key: key,
						product_kind: XcodeProductKind::StaticArchive,
					},
				);
				native_target_keys.push(key);
			}
			LinkPtr::Shared(lib) => {
				let key = new_native_target_shared(
					lib,
					native_target_build_configs,
					toolchain,
					graph,
					id_gen,
					global_targets,
					&mut external_projects,
					build_dir,
				)?;
				let nt = graph.native_targets.get(&key).unwrap();
				let prod_ref = graph.file_references.get(&nt.product_reference).unwrap();
				global_targets.insert(
					as_key(lib),
					GlobalTargetMeta {
						project_info: project.info.clone(),
						native_target_id: nt.id.clone(),
						product_reference_id: prod_ref.id.clone(),
						target_name: nt.name.clone(),
						product_name: nt.product_name.clone(),
						local_key: key,
						product_kind: XcodeProductKind::DynamicLibrary,
					},
				);
				native_target_keys.push(key);
			}
			LinkPtr::Interface(_) => {}
		}
	}

	for exe in &project.executables {
		let key = new_native_target_executable(
			exe.as_ref(),
			native_target_build_configs,
			toolchain,
			graph,
			id_gen,
			global_targets,
			&mut external_projects,
			build_dir,
		)?;
		let nt = graph.native_targets.get(&key).unwrap();
		let prod_ref = graph.file_references.get(&nt.product_reference).unwrap();
		global_targets.insert(
			as_key(exe),
			GlobalTargetMeta {
				project_info: project.info.clone(),
				native_target_id: nt.id.clone(),
				product_reference_id: prod_ref.id.clone(),
				target_name: nt.name.clone(),
				product_name: nt.product_name.clone(),
				local_key: key,
				product_kind: XcodeProductKind::Executable,
			},
		);
		native_target_keys.push(key);
	}
	Ok((native_target_keys, external_projects.into_values().collect()))
}

fn new_native_target_archive(
	target: &dyn LinkTarget,
	sources: &Sources,
	generator_vars: &Option<OwnedFrozenValue>,
	native_target_build_configs: &[XCBuildConfiguration],
	toolchain: &Toolchain,
	graph: &mut SubGraph,
	id_gen: &mut IdGenerator,
	global_targets: &HashMap<*const dyn Target, GlobalTargetMeta>,
	external_projects: &mut HashMap<String, (Key, Key)>,
	build_dir: &Path,
) -> Result<Key, String> {
	let product_reference = id_gen.next();
	graph.file_references.insert(
		product_reference,
		PBXFileReference {
			id: id_gen.new_id(),
			file_type: FileRefType::Explicit(ExplicitFileType::Archive),
			include_in_index: Some(false),
			name: None,
			path: XcodeProductKind::StaticArchive.built_products_filename(target.output_name()),
			source_tree: "BUILT_PRODUCTS_DIR".to_owned(),
		},
	);

	let (dependencies, build_phases, build_rules, _has_shared_runtime_deps) = new_native_target_common(
		target,
		sources,
		generator_vars,
		toolchain,
		graph,
		id_gen,
		global_targets,
		external_projects,
		build_dir,
	)?;

	let include_dirs = target
		.internal_includes()
		.into_iter()
		.map(|src| src.to_string_lossy().to_string())
		.collect::<Vec<String>>();
	let defines = target.internal_defines();

	let native_target_key = id_gen.next();
	let native_target = PBXNativeTarget {
		id: id_gen.new_id(),
		build_configuration_list: clone_xc_with(
			native_target_build_configs,
			graph,
			include_dirs,
			defines,
			target.name().to_owned(),
			XcodeProductKind::StaticArchive,
			target.output_name().to_owned(),
			false,
			id_gen,
		),
		build_phases,
		build_rules,
		dependencies,
		name: target.name().to_owned(),
		product_name: target.output_name().to_owned(),
		product_reference,
		product_type: ProductType::LibraryStatic,
	};
	graph.native_targets.insert(native_target_key, native_target);
	Ok(native_target_key)
}

fn new_native_target_shared(
	lib: &Arc<SharedLibrary>,
	native_target_build_configs: &[XCBuildConfiguration],
	toolchain: &Toolchain,
	graph: &mut SubGraph,
	id_gen: &mut IdGenerator,
	global_targets: &HashMap<*const dyn Target, GlobalTargetMeta>,
	external_projects: &mut HashMap<String, (Key, Key)>,
	build_dir: &Path,
) -> Result<Key, String> {
	let product_reference = id_gen.next();
	let out_name = lib.output_name();
	graph.file_references.insert(
		product_reference,
		PBXFileReference {
			id: id_gen.new_id(),
			file_type: FileRefType::Explicit(ExplicitFileType::Dylib),
			include_in_index: Some(false),
			name: None,
			path: XcodeProductKind::DynamicLibrary.built_products_filename(out_name),
			source_tree: "BUILT_PRODUCTS_DIR".to_owned(),
		},
	);

	let (dependencies, build_phases, build_rules, has_shared_runtime_deps) = new_native_target_common(
		lib.as_ref(),
		&lib.sources,
		&lib.generator_vars,
		toolchain,
		graph,
		id_gen,
		global_targets,
		external_projects,
		build_dir,
	)?;

	let include_dirs = lib
		.internal_includes()
		.into_iter()
		.map(|src| src.to_string_lossy().to_string())
		.collect::<Vec<String>>();
	let defines = lib.internal_defines();

	let native_target_key = id_gen.next();
	let native_target = PBXNativeTarget {
		id: id_gen.new_id(),
		build_configuration_list: clone_xc_with(
			native_target_build_configs,
			graph,
			include_dirs,
			defines,
			lib.name.clone(),
			XcodeProductKind::DynamicLibrary,
			lib.output_name().to_owned(),
			has_shared_runtime_deps,
			id_gen,
		),
		build_phases,
		build_rules,
		dependencies,
		name: lib.name.clone(),
		product_name: lib.output_name().to_owned(),
		product_reference,
		product_type: ProductType::LibraryDynamic,
	};
	graph.native_targets.insert(native_target_key, native_target);
	Ok(native_target_key)
}

fn new_native_target_executable(
	exe: &Executable,
	native_target_build_configs: &[XCBuildConfiguration],
	toolchain: &Toolchain,
	graph: &mut SubGraph,
	id_gen: &mut IdGenerator,
	global_targets: &HashMap<*const dyn Target, GlobalTargetMeta>,
	external_projects: &mut HashMap<String, (Key, Key)>,
	build_dir: &Path,
) -> Result<Key, String> {
	let product_reference = id_gen.next();
	graph.file_references.insert(
		product_reference,
		PBXFileReference {
			id: id_gen.new_id(),
			file_type: FileRefType::Explicit(ExplicitFileType::Executable),
			include_in_index: Some(false),
			name: None,
			path: XcodeProductKind::Executable.built_products_filename(exe.name()),
			source_tree: "BUILT_PRODUCTS_DIR".to_owned(),
		},
	);

	let (dependencies, build_phases, build_rules, needs_shared_runtime) = new_native_target_common(
		exe,
		&exe.sources,
		&exe.generator_vars,
		toolchain,
		graph,
		id_gen,
		global_targets,
		external_projects,
		build_dir,
	)?;

	let include_dirs = exe
		.internal_includes()
		.into_iter()
		.map(|src| src.to_string_lossy().to_string())
		.collect::<Vec<String>>();
	let defines = exe.internal_defines();

	let native_target_key = id_gen.next();
	let native_target = PBXNativeTarget {
		id: id_gen.new_id(),
		build_configuration_list: clone_xc_with(
			native_target_build_configs,
			graph,
			include_dirs,
			defines,
			exe.name.clone(),
			XcodeProductKind::Executable,
			exe.output_name().to_owned(),
			needs_shared_runtime,
			id_gen,
		),
		build_phases,
		build_rules,
		dependencies,
		name: exe.name.clone(),
		product_name: exe.output_name().to_owned(),
		product_reference,
		product_type: ProductType::Tool,
	};
	graph.native_targets.insert(native_target_key, native_target);
	Ok(native_target_key)
}

fn new_native_target_common(
	target: &dyn Target,
	sources: &Sources,
	generator_vars: &Option<OwnedFrozenValue>,
	toolchain: &Toolchain,
	graph: &mut SubGraph,
	id_gen: &mut IdGenerator,
	global_targets: &HashMap<*const dyn Target, GlobalTargetMeta>,
	external_projects: &mut HashMap<String, (Key, Key)>,
	build_dir: &Path,
) -> Result<(Vec<Key>, Vec<Key>, Vec<Key>, bool), String> {
	if generator_vars.is_some() {
		return Err("generator_vars are not supported with Xcode generator".to_owned());
	}
	if !sources.cppm.is_empty() {
		return Err(format!("C++20 modules are not supported by the Xcode generator in target: {}", target.name()));
	}

	let mut dependencies = Vec::new();
	let mut framework_build_files = Vec::new();

	let mut physical_links = IndexSet::new();
	for link in target.internal_links() {
		match link {
			LinkPtr::Interface(_) => {}
			_ => physical_links.insert(link),
		}
	}
	let has_shared_runtime_deps = physical_links.iter().any(|link| matches!(link, LinkPtr::Shared(_)));
	for link in physical_links {
		let dep_meta = match global_targets.get(&link_as_key(&link)) {
			Some(k) => k,
			None => {
				return Err(format!("Could not find target for link '{}' in target '{}'", link.name(), target.name()));
			}
		};

		let is_local = Arc::ptr_eq(&dep_meta.project_info, &target.project().info);

		if is_local {
			let dep_target_key = dep_meta.local_key;
			let dep_target = graph.native_targets.get(&dep_target_key).unwrap();

			let container_item_proxy_key = id_gen.next();
			graph.container_item_proxies.insert(
				container_item_proxy_key,
				PBXContainerItemProxy {
					id: id_gen.new_id(),
					container_portal: ContainerPortal::Project,
					proxy_type: 1,
					remote_global_id_string: dep_meta.native_target_id.clone(),
					remote_info: dep_target.name.clone(),
				},
			);

			let target_dependency_key = id_gen.next();
			graph.target_dependencies.insert(
				target_dependency_key,
				PBXTargetDependency {
					id: id_gen.new_id(),
					target: Some(dep_target_key),
					target_proxy: container_item_proxy_key,
				},
			);
			dependencies.push(target_dependency_key);

			let build_file_key = id_gen.next();
			let dep_product_ref = graph.file_references.get(&dep_target.product_reference).unwrap();
			graph.build_files.insert(
				build_file_key,
				PBXBuildFile {
					id: id_gen.new_id(),
					file_ref: Reference::File(dep_target.product_reference),
					x_name: dep_product_ref.path.clone(),
					x_build_phase: "Frameworks".to_owned(),
				},
			);
			framework_build_files.push(build_file_key);
		} else {
			let (product_group_key, project_ref_key) =
				get_or_create_external_project(&dep_meta.project_info, graph, id_gen, external_projects, build_dir);

			let target_proxy_key = id_gen.next();
			graph.container_item_proxies.insert(
				target_proxy_key,
				PBXContainerItemProxy {
					id: id_gen.new_id(),
					container_portal: ContainerPortal::FileReference(project_ref_key),
					proxy_type: 1,
					remote_global_id_string: dep_meta.native_target_id.clone(),
					remote_info: dep_meta.target_name.clone(),
				},
			);

			let target_dependency_key = id_gen.next();
			graph.target_dependencies.insert(
				target_dependency_key,
				PBXTargetDependency {
					id: id_gen.new_id(),
					target: None,
					target_proxy: target_proxy_key,
				},
			);
			dependencies.push(target_dependency_key);

			let file_proxy_key = id_gen.next();
			graph.container_item_proxies.insert(
				file_proxy_key,
				PBXContainerItemProxy {
					id: id_gen.new_id(),
					container_portal: ContainerPortal::FileReference(project_ref_key),
					proxy_type: 2,
					remote_global_id_string: dep_meta.product_reference_id.clone(),
					remote_info: dep_meta.target_name.clone(),
				},
			);

			let reference_proxy_key = id_gen.next();
			let ref_proxy_path = dep_meta.product_kind.built_products_filename(&dep_meta.product_name);
			let ref_proxy_file_type = dep_meta.product_kind.reference_proxy_explicit_type();
			graph.reference_proxies.insert(
				reference_proxy_key,
				PBXReferenceProxy {
					id: id_gen.new_id(),
					file_type: ref_proxy_file_type,
					name: None,
					path: ref_proxy_path.clone(),
					remote_ref: file_proxy_key,
					source_tree: "BUILT_PRODUCTS_DIR".to_owned(),
				},
			);

			graph
				.groups
				.get_mut(&product_group_key)
				.unwrap()
				.children
				.push(reference_proxy_key);

			let build_file_key = id_gen.next();
			graph.build_files.insert(
				build_file_key,
				PBXBuildFile {
					id: id_gen.new_id(),
					file_ref: Reference::Proxy(reference_proxy_key),
					x_name: ref_proxy_path,
					x_build_phase: "Frameworks".to_owned(),
				},
			);
			framework_build_files.push(build_file_key);
		}
	}

	let mut build_phase_keys = add_build_phases(sources, graph, id_gen);
	if !framework_build_files.is_empty() {
		let frameworks_build_phase_key = id_gen.next();
		graph.frameworks_build_phases.insert(
			frameworks_build_phase_key,
			PBXFrameworksBuildPhase {
				id: id_gen.new_id(),
				build_action_mask: 0x7F_FF_FF_FF,
				files: framework_build_files,
				run_only_for_deployment_postprocessing: false,
			},
		);
		build_phase_keys.push(frameworks_build_phase_key);
	}
	let mut build_rule_keys = Vec::new();
	if !sources.nasm.is_empty() {
		for platform in &toolchain.xcode_platforms {
			if platform != "x86_64" {
				return Err(format!("NASM sources can not be built for xcode platform {platform}"));
			}
		}
		let nasm_cmd = match &toolchain.nasm_assembler {
			None => {
				return Err(
					"Toolchain does not contain a NASM assembler, required for files in this project".to_owned()
				);
			}
			Some(x) => x,
		}
		.cmd()
		.join(" ");
		let build_rule_key = id_gen.next();
		graph.build_rules.insert(
			build_rule_key,
			PBXBuildRule {
				id: id_gen.new_id(),
				compiler_spec: CompilerSpec::ProxyScript,
				file_type: FileType::Nasm,
				input_files: sources
					.nasm
					.iter()
					.map(|src| src.full.to_string_lossy().to_string())
					.collect(),
				is_editable: true,
				output_files: sources
					.nasm
					.iter()
					.map(|src| format!("$(DERIVED_FILE_DIR)/{}.o", src.name))
					.collect(),
				script: format!("set -x\n{nasm_cmd} -o \"$SCRIPT_OUTPUT_FILE_0\" \"$SCRIPT_INPUT_FILE\"\n"),
			},
		);
		build_rule_keys.push(build_rule_key);
	}

	Ok((dependencies, build_phase_keys, build_rule_keys, has_shared_runtime_deps))
}

fn get_or_create_external_project(
	dep_project_info: &Arc<ProjectInfo>,
	graph: &mut SubGraph,
	id_gen: &mut IdGenerator,
	external_projects: &mut HashMap<String, (Key, Key)>,
	build_dir: &Path,
) -> (Key, Key) {
	if let Some(&keys) = external_projects.get(&dep_project_info.name) {
		return keys;
	}

	let product_group_key = id_gen.next();
	graph.groups.insert(
		product_group_key,
		PBXGroup {
			id: id_gen.new_id(),
			children: Vec::new(),
			name: Some("Products".to_owned()),
			path: None,
			source_tree: "\"<group>\"".to_owned(),
		},
	);

	let ext_project_path = path::absolute(build_dir)
		.unwrap()
		.join(&dep_project_info.name)
		.join(format!("{}.xcodeproj", dep_project_info.name));

	let project_ref_key = id_gen.next();
	graph.file_references.insert(
		project_ref_key,
		PBXFileReference {
			id: id_gen.new_id(),
			file_type: FileRefType::LastKnown(FileType::PbProject),
			include_in_index: None,
			name: Some(format!("{}.xcodeproj", dep_project_info.name)),
			path: ext_project_path.to_string_lossy().to_string(),
			source_tree: "\"<absolute>\"".to_owned(),
		},
	);

	external_projects.insert(dep_project_info.name.clone(), (product_group_key, project_ref_key));
	(product_group_key, project_ref_key)
}

fn add_build_phases(sources: &Sources, graph: &mut SubGraph, id_gen: &mut IdGenerator) -> Vec<Key> {
	let mut build_phase_keys = Vec::new();
	if !sources.h.is_empty() {
		let mut files = Vec::new();
		for src_path in &sources.h {
			let file_ref_key = id_gen.next();
			graph.file_references.insert(
				file_ref_key,
				PBXFileReference {
					id: id_gen.new_id(),
					file_type: FileRefType::LastKnown(FileType::Header),
					include_in_index: None,
					name: None,                  //Some(src_path.name.clone()),
					path: src_path.name.clone(), //.full.to_string_lossy().to_string(), // TODO: relative?
					source_tree: "SOURCE_ROOT".to_owned(),
				},
			);
			let build_file_key = id_gen.next();
			graph.build_files.insert(
				build_file_key,
				PBXBuildFile {
					id: id_gen.new_id(),
					file_ref: Reference::File(file_ref_key),
					x_name: src_path.name.clone(),
					x_build_phase: "Headers".to_owned(),
				},
			);
			files.push(build_file_key);
		}
		let build_phase_key = id_gen.next();
		graph.headers_build_phases.insert(
			build_phase_key,
			PBXHeadersBuildPhase {
				id: id_gen.new_id(),
				build_action_mask: 0x7F_FF_FF_FF, // 2147483647
				files,
				run_only_for_deployment_postprocessing: false,
			},
		);
		build_phase_keys.push(build_phase_key);
	}
	{
		let mut files = Vec::new();
		for src_path in &sources.c {
			let file_ref_key = id_gen.next();
			graph.file_references.insert(
				file_ref_key,
				PBXFileReference {
					id: id_gen.new_id(),
					file_type: FileRefType::LastKnown(FileType::C),
					include_in_index: None,
					name: None,                  //Some(src_path.name.clone()),
					path: src_path.name.clone(), //.full.to_string_lossy().to_string(), // TODO: relative?
					source_tree: "SOURCE_ROOT".to_owned(),
				},
			);
			let build_file_key = id_gen.next();
			graph.build_files.insert(
				build_file_key,
				PBXBuildFile {
					id: id_gen.new_id(),
					file_ref: Reference::File(file_ref_key),
					x_name: src_path.name.clone(),
					x_build_phase: "Sources".to_owned(),
				},
			);
			files.push(build_file_key);
		}
		for src_path in &sources.cpp {
			let file_ref_key = id_gen.next();
			graph.file_references.insert(
				file_ref_key,
				PBXFileReference {
					id: id_gen.new_id(),
					file_type: FileRefType::LastKnown(FileType::Cpp),
					include_in_index: None,
					name: None,                  //Some(src_path.name.clone()),
					path: src_path.name.clone(), //.full.to_string_lossy().to_string(), // TODO: relative?
					source_tree: "SOURCE_ROOT".to_owned(),
				},
			);
			let build_file_key = id_gen.next();
			graph.build_files.insert(
				build_file_key,
				PBXBuildFile {
					id: id_gen.new_id(),
					file_ref: Reference::File(file_ref_key),
					x_name: src_path.name.clone(),
					x_build_phase: "Sources".to_owned(),
				},
			);
			files.push(build_file_key);
		}
		if !files.is_empty() {
			let build_phase_key = id_gen.next();
			graph.sources_build_phases.insert(
				build_phase_key,
				BuildPhaseBase {
					id: id_gen.new_id(),
					build_action_mask: 0x7F_FF_FF_FF, // 2147483647
					files,
					run_only_for_deployment_postprocessing: false,
				},
			);
			build_phase_keys.push(build_phase_key);
		}
	}
	// CopyFiles
	build_phase_keys
}

fn clone_xc_with(
	native_target_build_configs: &[XCBuildConfiguration],
	graph: &mut SubGraph,
	include_dirs: Vec<String>,
	defines: Vec<String>,
	target_name: String,
	product_kind: XcodeProductKind,
	product_output_name: String,
	add_runtime_runpaths: bool,
	id_gen: &mut IdGenerator,
) -> Key {
	let mut build_configuration_keys = Vec::new();
	for build_cfg in native_target_build_configs {
		let mut build_settings = build_cfg.build_settings.clone();
		if let Some(sett) = build_settings.get_mut("HEADER_SEARCH_PATHS") {
			match sett {
				BuildSetting::Array(arr) => arr.extend(include_dirs.clone()),
				BuildSetting::Single(item) => {
					let mut inc_dirs = vec![item.clone()];
					inc_dirs.extend(include_dirs.clone());
					*sett = BuildSetting::Array(inc_dirs);
				}
			}
		} else if !include_dirs.is_empty() {
			build_settings.insert("HEADER_SEARCH_PATHS".to_owned(), BuildSetting::Array(include_dirs.clone()));
		}

		if let Some(sett) = build_settings.get_mut("GCC_PREPROCESSOR_DEFINITIONS") {
			match sett {
				BuildSetting::Array(arr) => arr.extend(defines.clone()),
				BuildSetting::Single(item) => {
					let mut defs = vec![item.clone()];
					defs.extend(defines.clone());
					*sett = BuildSetting::Array(defs);
				}
			}
		} else if !defines.is_empty() {
			build_settings.insert("GCC_PREPROCESSOR_DEFINITIONS".to_owned(), BuildSetting::Array(defines.clone()));
		}
		match product_kind {
			XcodeProductKind::DynamicLibrary => {
				ensure_dylib_install_name(&mut build_settings, product_kind, &product_output_name);
				if add_runtime_runpaths {
					append_deduplicated_runpaths(&mut build_settings, &["@loader_path"]);
				}
			}
			XcodeProductKind::Executable if add_runtime_runpaths => {
				append_deduplicated_runpaths(&mut build_settings, &["@executable_path"]);
			}
			XcodeProductKind::Executable => {}
			XcodeProductKind::StaticArchive => {}
		}

		let build_cfg_key = id_gen.next();
		graph.build_configurations.insert(
			build_cfg_key,
			XCBuildConfiguration {
				id: id_gen.new_id(),
				build_settings,
				name: build_cfg.name.clone(),
			},
		);
		build_configuration_keys.push(build_cfg_key);
	}

	let cfg_list_key = id_gen.next();
	let default_configuration_name = graph
		.build_configurations
		.get(build_configuration_keys.first().unwrap())
		.unwrap()
		.name
		.clone();
	graph.configuration_lists.insert(
		cfg_list_key,
		XCConfigurationList {
			id: id_gen.new_id(),
			build_configurations: build_configuration_keys,
			default_configuration_is_visible: false,
			default_configuration_name,
			x_target_name: target_name,
			x_target_type: "PBXNativeTarget".to_owned(),
		},
	);
	cfg_list_key
}

fn ensure_dylib_install_name(
	build_settings: &mut BTreeMap<String, BuildSetting>,
	product_kind: XcodeProductKind,
	product_output_name: &str,
) {
	let dylib_name = product_kind.built_products_filename(product_output_name);
	build_settings
		.entry("LD_DYLIB_INSTALL_NAME".to_owned())
		.or_insert(BuildSetting::Single(format!("@rpath/{dylib_name}")));
}

fn append_deduplicated_runpaths(build_settings: &mut BTreeMap<String, BuildSetting>, additional_runpaths: &[&str]) {
	let mut runpaths = existing_runpaths(build_settings);
	for runpath in additional_runpaths {
		runpaths.insert((*runpath).to_owned());
	}
	build_settings.insert("LD_RUNPATH_SEARCH_PATHS".to_owned(), BuildSetting::Array(runpaths.into_iter().collect()));
}

fn existing_runpaths(build_settings: &BTreeMap<String, BuildSetting>) -> IndexSet<String> {
	let mut runpaths = IndexSet::new();
	match build_settings.get("LD_RUNPATH_SEARCH_PATHS") {
		Some(BuildSetting::Single(existing)) => {
			runpaths.insert(existing.clone());
		}
		Some(BuildSetting::Array(existing)) => {
			for p in existing {
				runpaths.insert(p.clone());
			}
		}
		None => {}
	}
	runpaths
}

struct PBXProject {
	pub id: String,
	// isa = PBXProject;
	// attributes = {
	// 	BuildIndependentTargetsInParallel = 1;
	pub attribute_build_indpendent_targets_in_parallel: bool,
	// 	LastUpgradeCheck = 1640;
	pub attribute_last_upgrade_check: u32, // = 1640;
	// 	TargetAttributes = {
	// 		5D654BE92C4CCF39003465E3 = {
	// 			CreatedOnToolsVersion = 15.4;
	// 		};
	// 		5DEA4D542C43D053008D0969 = {
	// 			CreatedOnToolsVersion = 15.4;
	// 		};
	// 	};
	pub attribute_target_attributes: Vec<(String, String)>, // PBXNativeTarget, String
	// };
	// buildConfigurationList = 5DEA4D502C43D053008D0969 /* Build configuration list for PBXProject "example" */;
	pub build_configuration_list: Key, // XCConfigurationList
	// compatibilityVersion = "Xcode 14.0";
	pub compatibility_version: String,
	// developmentRegion = en;
	pub development_region: String,
	// hasScannedForEncodings = 0;
	pub has_scanned_for_encodings: bool,
	// knownRegions = (en,Base);
	pub known_regions: Vec<String>,
	// mainGroup = 5DEA4D4C2C43D053008D0969;
	pub main_group: Key, // PBXGroup
	// productRefGroup = 5DEA4D562C43D053008D0969 /* Products */;
	pub product_ref_group: Key, // PBXGroup
	// projectDirPath = "";
	pub project_dir_path: String,
	pub project_references: Vec<(
		Key, // PBXGroup // ProductGroup
		Key, // PBXFileReference // ProjectRef
	)>,
	// projectRoot = "";
	pub project_root: String,
	// targets = (
	// 	5DEA4D542C43D053008D0969 /* example */,
	// 	5D654BE92C4CCF39003465E3 /* exmath */,
	// );
	pub targets: Vec<Key>, // PBXNativeTarget[]
}

struct PBXNativeTarget {
	pub id: String,
	// isa = PBXNativeTarget;
	// buildConfigurationList = 5D654BED2C4CCF39003465E3 /* Build configuration list for PBXNativeTarget "exmath" */;
	pub build_configuration_list: Key, // XCConfigurationList
	// buildPhases = (
	// 	5D654BE62C4CCF39003465E3 /* Headers */,
	// 	5D654BE72C4CCF39003465E3 /* Sources */,
	// 	5D654BE82C4CCF39003465E3 /* Frameworks */,
	// );
	pub build_phases: Vec<Key>, // BuildPhase[]
	// buildRules = ();
	pub build_rules: Vec<Key>, // PBXBuildRule[]
	// dependencies = ();
	pub dependencies: Vec<Key>, // PBXTargetDependency[]
	// name = exmath;
	pub name: String,
	// productName = exmath;
	pub product_name: String,
	// productReference = 5D654BEA2C4CCF39003465E3 /* libexmath.a */;
	pub product_reference: Key, // PBXFileReference
	// productType = "com.apple.product-type.library.static";
	pub product_type: ProductType,
}

struct PBXBuildRule {
	pub id: String,
	// isa = PBXBuildRule;
	// compilerSpec = com.apple.compilers.proxy.script;
	pub compiler_spec: CompilerSpec,
	// fileType = sourcecode.nasm;
	pub file_type: FileType,
	// inputFiles = ("$(SRCROOT)/submodules/nasmproj/nasmsrc.asm",);
	pub input_files: Vec<String>,
	// isEditable = 1;
	is_editable: bool,
	// outputFiles = ("$(DERIVED_FILE_DIR)/$(INPUT_FILE_BASE).o",);
	pub output_files: Vec<String>,
	// script = "set -x\nprintenv\nprintenv | grep 86\nprintenv | grep 64\nls -l /Users/travers/Downloads/nasm-2.16.03/nasm\nwhoami\n/Users/travers/Downloads/nasm-2.16.03/nasm \"-fmacho64\" \"-o\" $SCRIPT_OUTPUT_FILE_0 $SCRIPT_INPUT_FILE\npwd\n";
	pub script: String,
}

enum CompilerSpec {
	ProxyScript,
}

impl core::fmt::Display for CompilerSpec {
	fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
		match self {
			CompilerSpec::ProxyScript => f.write_str("com.apple.compilers.proxy.script"),
		}
	}
}

enum ProductType {
	LibraryStatic,
	LibraryDynamic,
	Tool,
}

impl core::fmt::Display for ProductType {
	fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
		match self {
			ProductType::LibraryStatic => f.write_str("com.apple.product-type.library.static"),
			ProductType::LibraryDynamic => f.write_str("com.apple.product-type.library.dynamic"),
			ProductType::Tool => f.write_str("com.apple.product-type.tool"),
		}
	}
}

struct XCConfigurationList {
	pub id: String,
	// isa = XCConfigurationList;
	// buildConfigurations = (
	// 	5DEA4D5D2C43D053008D0969 /* Debug */,
	// 	5DEA4D5E2C43D053008D0969 /* Release */,
	// );
	pub build_configurations: Vec<Key>, // XCBuildConfiguration
	// defaultConfigurationIsVisible = 0;
	pub default_configuration_is_visible: bool,
	// defaultConfigurationName = Release;
	pub default_configuration_name: String,
	// --------------
	pub x_target_type: String,
	pub x_target_name: String,
}

struct XCBuildConfiguration {
	pub id: String,
	// isa = XCBuildConfiguration;
	// buildSettings = {
	// 	CODE_SIGN_STYLE = Automatic;
	// 	EXECUTABLE_PREFIX = lib;
	// 	PRODUCT_NAME = "$(TARGET_NAME)";
	// 	SKIP_INSTALL = YES;
	//  CLANG_CXX_LANGUAGE_STANDARD = "c++20";
	//  GCC_C_LANGUAGE_STANDARD = c17;
	//  GCC_OPTIMIZATION_LEVEL = 2;
	//  STRINGS_FILE_OUTPUT_ENCODING = "UTF-8";
	//  ARCHS = (x86_64,arm64);
	// };
	pub build_settings: BTreeMap<String, BuildSetting>,
	// name = Debug;
	pub name: String,
}

#[derive(Clone)]
enum BuildSetting {
	Single(String),
	Array(Vec<String>),
}

impl BuildSetting {
	fn is_safe_char(c: char) -> bool {
		c.is_ascii_digit() | c.is_ascii_alphabetic() | matches!(c, '_' | '/' | '.')
	}
}

impl core::fmt::Display for BuildSetting {
	fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
		match self {
			BuildSetting::Single(s) => {
				if s.chars().all(BuildSetting::is_safe_char) {
					f.write_str(s)
				} else {
					f.write_char('"')?;
					f.write_str(&s.replace('"', r#"\""#))?;
					f.write_char('"')
				}
			}
			BuildSetting::Array(arr) => {
				if arr.len() == 1 {
					let quoted_item = if arr[0].chars().all(BuildSetting::is_safe_char) {
						&arr[0]
					} else {
						&("\"".to_owned() + &arr[0] + "\"")
					};
					write!(f, "{quoted_item}")
				} else {
					let pad = f.fill();
					let width = f.width().unwrap_or(0);
					f.write_str("(\n")?;
					for element in arr {
						let quoted_item = if element.chars().all(BuildSetting::is_safe_char) {
							element
						} else {
							&("\"".to_owned() + &element.replace('"', r#"\""#) + "\"")
						};
						writeln!(f, "{}{quoted_item},", pad.to_string().repeat(width + 1))?;
					}
					write!(f, "{})", pad.to_string().repeat(width))
				}
			}
		}
	}
}

struct PBXGroup {
	pub id: String,
	pub children: Vec<Key>, // GroupChild[] // PBXGroup or PBXReference
	pub name: Option<String>,
	pub path: Option<String>,
	pub source_tree: String, // Valid values are: "<group>", "<absolute>", SOURCE_ROOT, BUILT_PRODUCTS_DIR, DEVELOPER_DIR, SDKROOT
}

struct BuildPhaseBase {
	pub id: String,
	pub build_action_mask: u32,
	pub files: Vec<Key>,
	pub run_only_for_deployment_postprocessing: bool,
}

type PBXHeadersBuildPhase = BuildPhaseBase;
type PBXSourcesBuildPhase = BuildPhaseBase;
type PBXFrameworksBuildPhase = BuildPhaseBase;
struct PBXCopyFilesBuildPhase {
	base: BuildPhaseBase,
	dst_path: String,
	dst_subfolder_spec: u32,
}

#[derive(Clone)]
enum Reference {
	File(Key),  // PBXFileReference
	Proxy(Key), // PBXReferenceProxy
}

struct PBXBuildFile {
	pub id: String,
	// isa = PBXBuildFile;
	// fileRef = 5D654BEE2C4CCFA3003465E3 /* add.cpp */;
	pub file_ref: Reference,
	// ---------------------
	pub x_name: String,
	pub x_build_phase: String,
}

struct PBXFileReference {
	pub id: String,
	// isa = PBXFileReference;
	// explicitFileType = archive.ar;
	pub file_type: FileRefType,
	// includeInIndex = 0;
	pub include_in_index: Option<bool>,
	// lastKnownFileType = sourcecode.cpp.cpp;
	// pub last_known_file_type: Option<LastKnownFileType>,
	// name = add.cpp
	pub name: Option<String>,
	// path = libexmath.a;
	pub path: String,
	// sourceTree = BUILT_PRODUCTS_DIR;
	pub source_tree: String, // <group> or BUILT_PRODUCTS_DIR ?
}

enum FileRefType {
	Explicit(ExplicitFileType),
	LastKnown(FileType),
}

enum ExplicitFileType {
	Archive,    // archive.ar
	Dylib,      // compiled.mach-o.dylib
	Executable, // compiled.mach-o.executable
}

impl core::fmt::Display for ExplicitFileType {
	fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
		match self {
			// Why is only compiled.mach-o.executable surrounded in quotes?
			ExplicitFileType::Executable => f.write_str("\"compiled.mach-o.executable\""),
			ExplicitFileType::Dylib => f.write_str("\"compiled.mach-o.dylib\""),
			ExplicitFileType::Archive => f.write_str("archive.ar"),
		}
	}
}

enum FileType {
	Header,    // sourcecode.cpp.h
	C,         // sourcecode.c.c
	Cpp,       // sourcecode.cpp.cpp
	Nasm,      // sourcecode.nasm
	PbProject, // wrapper.pb-project
}

impl core::fmt::Display for FileType {
	fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
		match self {
			FileType::Header => f.write_str("sourcecode.cpp.h"),
			FileType::C => f.write_str("sourcecode.c.c"),
			FileType::Cpp => f.write_str("sourcecode.cpp.cpp"),
			FileType::Nasm => f.write_str("sourcecode.nasm"),
			FileType::PbProject => f.write_str("\"wrapper.pb-project\""),
		}
	}
}

struct PBXTargetDependency {
	pub id: String,
	// isa = PBXTargetDependency;
	// target = 5D654BE92C4CCF39003465E3 /* exmath */;
	pub target: Option<Key>, // PBXNativeTarget
	// targetProxy = 5D654BF72C4CD166003465E3 /* PBXContainerItemProxy */;
	pub target_proxy: Key, // PBXContainerItemProxy
}

struct PBXContainerItemProxy {
	pub id: String,
	// isa = PBXContainerItemProxy;
	// containerPortal = 5DEA4D4D2C43D053008D0969 /* Project object */;
	pub container_portal: ContainerPortal, // PBXFileReference // PBXProject,
	// proxyType = 1;
	pub proxy_type: u32,
	// remoteGlobalIDString = 5D654BE92C4CCF39003465E3;
	pub remote_global_id_string: String, // PBXFileReference or PBXNativeTarget
	// remoteInfo = exmath;
	pub remote_info: String,
}

enum ContainerPortal {
	Project,
	FileReference(Key),
}

struct PBXReferenceProxy {
	pub id: String,
	// isa = PBXReferenceProxy;
	// fileType = "compiled.mach-o.executable";
	pub file_type: ExplicitFileType,
	pub name: Option<String>,
	// path = example;
	pub path: String,
	// remoteRef = 5DF03FB52C70B2E50045F06D /* PBXContainerItemProxy */;
	pub remote_ref: Key, // PBXContainerItemProxy
	// sourceTree = BUILT_PRODUCTS_DIR;
	pub source_tree: String,
}

#[test]
fn test_pbxproj_generation() {
	use crate::{
		executable::Executable,
		interface_library::InterfaceLibrary,
		object_library::ObjectLibrary,
		static_library::StaticLibrary, //
		toolchain::Profile,
	};
	use std::path::PathBuf;

	fn diff_at(a: &str, b: &str) -> String {
		let mut line = 1;
		let mut i: usize = 0;
		let mut a_chars = a.chars();
		let mut b_chars = b.chars();
		let mut a_next = a_chars.next();
		while a_next == b_chars.next() {
			i += 1;
			match a_next {
				None => break,
				Some(c) => {
					if c == '\n' {
						line += 1;
					}
				}
			};
			a_next = a_chars.next();
		}
		let a_str: String = a
			.chars()
			.skip(i.saturating_sub(15))
			.take(30)
			.filter(|x| *x != '\n')
			.collect();
		let b_str: String = b
			.chars()
			.skip(i.saturating_sub(15))
			.take(30)
			.filter(|x| *x != '\n')
			.collect();
		format!("line {}:\n{}\n{}\n", line, a_str, b_str)
	}
	use crate::{
		misc::SourcePath,
		toolchain::compiler::{Compiler, ExeLinker},
	};

	struct TestCompiler {}
	impl Compiler for TestCompiler {
		fn id(&self) -> String {
			"clang".to_owned()
		}
		fn version(&self) -> String {
			"17.0.0".to_owned()
		}
		fn target(&self) -> String {
			"x86_64-unknown-linux-gnu".to_owned()
		}
		fn cmd(&self) -> Vec<String> {
			vec!["clang".to_owned()]
		}
		fn out_flag(&self) -> String {
			"-o".to_owned()
		}
		fn depfile_flags(&self, out_file: &str, dep_file: &str) -> Vec<String> {
			vec![
				"-MD".to_owned(),
				"-MT".to_owned(),
				out_file.to_owned(),
				"-MF".to_owned(),
				dep_file.to_owned(),
			]
		}
		fn c_std_flag(&self, std: &str) -> Result<String, String> {
			match std {
				"11" => Ok("-std=c11".to_owned()),
				"17" => Ok("-std=c17".to_owned()),
				_ => Err(format!("C standard not supported by compiler: {std}")),
			}
		}
		fn cpp_std_flag(&self, std: &str) -> Result<String, String> {
			match std {
				"11" => Ok("c++11".to_owned()),
				"14" => Ok("c++14".to_owned()),
				"17" => Ok("c++17".to_owned()),
				"20" => Ok("c++20".to_owned()),
				"23" => Ok("c++23".to_owned()),
				_ => Err(format!("C++ standard not supported by compiler: {std}")),
			}
		}
		fn position_independent_code_flag(&self) -> Option<String> {
			Some("-fPIC".to_owned())
		}
		fn position_independent_executable_flag(&self) -> Option<String> {
			Some("-fPIE".to_owned())
		}
		fn cpp_modules(&self) -> Option<crate::toolchain::compiler::CppModulesCapability> {
			None
		}
	}
	impl ExeLinker for TestCompiler {
		fn cmd(&self) -> Vec<String> {
			vec!["clang".to_owned()]
		}
		fn position_independent_executable_flag(&self) -> Option<String> {
			Some("-pie".to_owned())
		}
	}

	let project = Arc::new_cyclic(|weak_parent| {
		let adder = Arc::new(StaticLibrary {
			parent_project: weak_parent.clone(),
			name: "adder".to_owned(),
			sources: Sources {
				cpp: vec![SourcePath { full: PathBuf::from("add.cpp"), name: "add.cpp".to_owned() }],
				..Default::default()
			},
			link_public: Vec::new(),
			link_private: Vec::new(),
			include_dirs_public: Vec::new(),
			include_dirs_private: Vec::new(),
			defines_private: Vec::new(),
			defines_public: Vec::new(),
			link_flags_public: Vec::new(),
			generator_vars: None,
			output_name: None,
		});
		let subtracter = Arc::new(ObjectLibrary {
			parent_project: weak_parent.clone(),
			name: "subtracter".to_owned(),
			sources: Sources {
				cpp: vec![SourcePath {
					full: PathBuf::from("subtract.cpp"),
					name: "subtract.cpp".to_owned(),
				}],
				..Default::default()
			},
			link_public: Vec::new(),
			link_private: Vec::new(),
			include_dirs_public: Vec::new(),
			include_dirs_private: Vec::new(),
			defines_private: Vec::new(),
			defines_public: Vec::new(),
			link_flags_public: Vec::new(),
			generator_vars: None,
			output_name: None,
		});
		let arithmetic = Arc::new(InterfaceLibrary {
			parent_project: weak_parent.clone(),
			name: "arithmetic".to_owned(),
			links: vec![LinkPtr::Static(adder.clone()), LinkPtr::Object(subtracter.clone())],
			include_dirs: Vec::new(),
			defines: Vec::new(),
			link_flags: Vec::new(),
		});
		let exe = Arc::new(Executable {
			parent_project: weak_parent.clone(),
			name: "basic.exe".to_owned(),
			sources: Sources {
				cpp: vec![SourcePath { full: PathBuf::from("main.cpp"), name: "main.cpp".to_owned() }],
				..Default::default()
			},
			links: vec![LinkPtr::Interface(arithmetic.clone())],
			include_dirs: Vec::new(),
			defines: Vec::new(),
			link_flags: Vec::new(),
			generator_vars: None,
			output_name: None,
		});
		Project {
			info: Arc::new(crate::project::ProjectInfo {
				name: "basic".to_owned(),
				path: PathBuf::from("/path/to/basic"),
			}),
			dependencies: Vec::new(),
			executables: vec![exe],
			link_targets: vec![
				LinkPtr::Object(subtracter.clone()),
				LinkPtr::Static(adder.clone()),
				LinkPtr::Interface(arithmetic.clone()),
			],
		}
	});

	let toolchain = Toolchain {
		msvc_platforms: Vec::new(),
		xcode_platforms: vec!["arm64".to_owned(), "x86_64".to_owned()],
		c_compiler: None,
		cpp_compiler: Some(Box::new(TestCompiler {})),
		scan_deps: None,
		nasm_assembler: None,
		static_linker: Some(vec!["llvm-ar".to_owned()]),
		shared_linker: None,
		exe_linker: Some(Box::new(TestCompiler {})),
		profile: BTreeMap::<String, Profile>::from([(
			"Debug".to_owned(),
			Profile {
				c_compile_flags: Vec::new(),
				cpp_compile_flags: Vec::new(),
				nasm_assemble_flags: Vec::new(),
				vcxproj: None,
				xcodeproj: Some(XcodeprojectProfile {
					native_target: BTreeMap::from([(
						"STRINGS_FILE_OUTPUT_ENCODING".to_owned(),
						PbxItem::String("UTF-8".to_owned()),
					)]),
					project: BTreeMap::from([(
						"ALWAYS_SEARCH_USER_PATHS".to_owned(),
						PbxItem::String("NO".to_owned()),
					)]),
				}),
			},
		)]),
	};
	let global_opts = GlobalOptions {
		c_standard: Some("17".to_owned()),
		cpp_standard: Some("20".to_owned()),
		position_independent_code: Some(true),
	};
	let xcodeprojs =
		match transform_build_graph_to_xcode_graphs(project.clone(), toolchain, &global_opts, Path::new("")) {
			Err(e) => panic!("{}", e),
			Ok(x) => x,
		};
	let (_, project_nodes) = xcodeprojs.into_iter().next().unwrap();
	let mut buf = Vec::new();
	project_nodes.write(&mut buf, &project.info.name).unwrap();
	let xcodeproj_str = String::from_utf8(buf).unwrap();
	// The generator resolves project.info.path with std::path::absolute.
	// On Windows, std::path::absolute rewrites "/path/to/basic" to a path with a drive letter and backslashes.
	let expected_project_dir = std::path::absolute(&project.info.path)
		.unwrap()
		.to_string_lossy()
		.into_owned();
	let expected = include_str!("./xcode_test_01.pbxproj").replace("/path/to/basic", &expected_project_dir);
	// for (counter, line) in xcodeproj_str.lines().enumerate() {
	// 	println!("{}:{}", counter, line);
	// }
	assert_eq!(xcodeproj_str, expected, "{}", diff_at(&xcodeproj_str, &expected));
}

#[test]
fn test_xcode_transform() {
	use crate::{
		executable::Executable, interface_library::InterfaceLibrary, misc::SourcePath, static_library::StaticLibrary,
		toolchain::Profile,
	};
	use std::path::PathBuf;

	let project = Arc::new_cyclic(|weak_parent| {
		let adder = Arc::new(StaticLibrary {
			parent_project: weak_parent.clone(),
			name: "adder".to_owned(),
			sources: crate::misc::Sources::default(),
			link_public: Vec::new(),
			link_private: Vec::new(),
			include_dirs_public: Vec::new(),
			include_dirs_private: Vec::new(),
			defines_private: Vec::new(),
			defines_public: Vec::new(),
			link_flags_public: Vec::new(),
			generator_vars: None,
			output_name: None,
		});
		let iface = Arc::new(InterfaceLibrary {
			parent_project: weak_parent.clone(),
			name: "iface".to_owned(),
			links: vec![LinkPtr::Static(adder.clone())],
			include_dirs: vec![SourcePath {
				full: PathBuf::from("iface_inc"),
				name: "iface_inc".to_owned(),
			}],
			defines: vec!["IFACE_DEF=1".to_owned()],
			link_flags: Vec::new(),
		});
		let exe = Arc::new(Executable {
			parent_project: weak_parent.clone(),
			name: "basic.exe".to_owned(),
			sources: crate::misc::Sources::default(),
			links: vec![LinkPtr::Interface(iface.clone())],
			include_dirs: Vec::new(),
			defines: Vec::new(),
			link_flags: Vec::new(),
			generator_vars: None,
			output_name: None,
		});
		Project {
			info: Arc::new(crate::project::ProjectInfo {
				name: "basic".to_owned(),
				path: PathBuf::from("/path/to/basic"),
			}),
			dependencies: Vec::new(),
			executables: vec![exe],
			link_targets: vec![LinkPtr::Static(adder.clone()), LinkPtr::Interface(iface.clone())],
		}
	});

	let toolchain = Toolchain {
		xcode_platforms: vec!["arm64".to_owned(), "x86_64".to_owned()],
		profile: BTreeMap::<String, Profile>::from([(
			"Debug".to_owned(),
			Profile {
				c_compile_flags: Vec::new(),
				cpp_compile_flags: Vec::new(),
				nasm_assemble_flags: Vec::new(),
				vcxproj: None,
				xcodeproj: Some(XcodeprojectProfile { native_target: BTreeMap::new(), project: BTreeMap::new() }),
			},
		)]),
		..Default::default()
	};
	let global_opts = GlobalOptions {
		c_standard: Some("17".to_owned()),
		cpp_standard: Some("20".to_owned()),
		position_independent_code: Some(true),
	};
	let xcodeprojs =
		transform_build_graph_to_xcode_graphs(project.clone(), toolchain, &global_opts, Path::new("")).unwrap();
	let (_, project_nodes) = xcodeprojs.into_iter().next().unwrap();

	// Assert no native target is created for the InterfaceLibrary
	assert!(
		project_nodes
			.native_targets
			.iter()
			.find(|(_, t)| t.name == "iface")
			.is_none()
	);

	// Find the basic.exe native target
	let exe_target = &project_nodes
		.native_targets
		.iter()
		.find(|(_, t)| t.name == "basic.exe")
		.unwrap()
		.1;

	// Assert the build configuration for basic.exe contains the correctly propagated properties
	let config_list = project_nodes
		.configuration_lists
		.get(&exe_target.build_configuration_list)
		.unwrap();
	let config_id = config_list.build_configurations[0];
	let config = project_nodes.build_configurations.get(&config_id).unwrap();

	match config.build_settings.get("GCC_PREPROCESSOR_DEFINITIONS").unwrap() {
		BuildSetting::Array(arr) => assert!(arr.contains(&"IFACE_DEF=1".to_owned())),
		_ => panic!("Expected array"),
	}
	match config.build_settings.get("HEADER_SEARCH_PATHS").unwrap() {
		BuildSetting::Array(arr) => assert!(arr.contains(&"iface_inc".to_owned())),
		_ => panic!("Expected array"),
	}

	// Assert that basic.exe natively depends on the transitive underlying physical target (adder)
	let dep_id = exe_target.dependencies[0];
	let dep = project_nodes.target_dependencies.get(&dep_id).unwrap();
	let dep_target = project_nodes.native_targets.get(&dep.target.unwrap()).unwrap();
	assert_eq!(dep_target.name, "adder");
}
