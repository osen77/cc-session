//! Exact, fail-closed authorization for Claude's project-level storage links.
//!
//! Resolutions are observations, not filesystem locks. Callers must resolve again
//! immediately before writes and keep using path_security within physical roots.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::path_security::{
    validate_directory_candidate, validate_directory_root, validate_project_component,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRootMapping {
    pub project_dir: String,
    pub target: PathBuf,
    pub trusted_root: PathBuf,
    pub volume_uuid: String,
}

/// Local-only authorization for the entire Claude projects root.
///
/// The logical `~/.claude/projects` directory remains the stable identity while
/// all physical I/O is redirected to `target` after the volume and link are
/// revalidated. This is intentionally separate from the legacy per-project
/// `project_roots` array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalProjectsRoot {
    pub target: PathBuf,
    pub trusted_root: PathBuf,
    pub volume_uuid: String,
}

pub(crate) const EXTERNAL_ROOT_PROJECT_DIR: &str = "__ccs_external_projects_root__";

impl ExternalProjectsRoot {
    pub(crate) fn as_mapping(&self) -> ProjectRootMapping {
        ProjectRootMapping {
            project_dir: EXTERNAL_ROOT_PROJECT_DIR.to_string(),
            target: self.target.clone(),
            trusted_root: self.trusted_root.clone(),
            volume_uuid: self.volume_uuid.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProjectRoot {
    pub project_dir: String,
    pub logical_root: PathBuf,
    pub physical_root: PathBuf,
    pub is_mapped: bool,
}

/// A probe must establish the mounted volume's identity, not infer it from a path.
#[derive(Debug, Clone)]
pub struct VolumeIdentity {
    pub mount_point: PathBuf,
    pub volume_uuid: String,
    pub device_id: u64,
}

pub trait VolumeProbe {
    fn probe(&self, path: &Path) -> Result<VolumeIdentity>;
}

impl<F: Fn(&Path) -> Result<VolumeIdentity>> VolumeProbe for F {
    fn probe(&self, path: &Path) -> Result<VolumeIdentity> {
        self(path)
    }
}

#[cfg(test)]
thread_local! {
    static TEST_VOLUME: std::cell::RefCell<Option<VolumeIdentity>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_test_volume<T>(volume: VolumeIdentity, run: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_VOLUME.with(|slot| *slot.borrow_mut() = None);
        }
    }
    TEST_VOLUME.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(volume);
    });
    let _reset = Reset;
    run()
}

fn volume_probe(path: &Path) -> Result<VolumeIdentity> {
    #[cfg(test)]
    if let Some(volume) = TEST_VOLUME.with(|slot| slot.borrow().clone()) {
        return Ok(volume);
    }
    system_volume_probe(path)
}

pub fn enumerate(
    projects_root: &Path,
    mappings: &[ProjectRootMapping],
) -> Result<Vec<ResolvedProjectRoot>> {
    enumerate_with_probe(projects_root, mappings, &volume_probe)
}

pub fn resolve(
    projects_root: &Path,
    mappings: &[ProjectRootMapping],
    logical_project: &Path,
) -> Result<ResolvedProjectRoot> {
    resolve_with_probe(projects_root, mappings, logical_project, &volume_probe)
}

/// One operation's validated configuration and project inventory. Resolutions
/// still probe the selected mapping on every call; this is not a volume cache.
pub(crate) struct ProjectRootIndex<'a> {
    projects_root: &'a Path,
    mappings: std::collections::HashMap<&'a str, &'a ProjectRootMapping>,
    roots: Vec<ResolvedProjectRoot>,
}

impl<'a> ProjectRootIndex<'a> {
    pub(crate) fn new(projects_root: &'a Path, mappings: &'a [ProjectRootMapping]) -> Result<Self> {
        Self::with_probe(projects_root, mappings, &volume_probe)
    }

    fn with_probe(projects_root: &'a Path, mappings: &'a [ProjectRootMapping], probe: &dyn VolumeProbe) -> Result<Self> {
        let roots = enumerate_with_probe(projects_root, mappings, probe)?;
        Ok(Self { projects_root, mappings: mappings.iter().map(|m| (m.project_dir.as_str(), m)).collect(), roots })
    }

    pub(crate) fn roots(&self) -> &[ResolvedProjectRoot] { &self.roots }

    pub(crate) fn resolve(&self, logical_project: &Path) -> Result<ResolvedProjectRoot> {
        self.resolve_with_probe(logical_project, &volume_probe)
    }

    fn resolve_with_probe(&self, logical_project: &Path, probe: &dyn VolumeProbe) -> Result<ResolvedProjectRoot> {
        let name = logical_project.strip_prefix(self.projects_root)?.to_str().context("project is not UTF-8")?;
        validate_project_component(name)?;
        let position = self.roots.binary_search_by(|root| root.project_dir.as_str().cmp(name))
            .map_err(|_| anyhow!("project was not present at operation preflight"))?;
        let expected = &self.roots[position];
        if let Some(mapping) = self.mappings.get(name) {
            validate_directory_root(self.projects_root)?;
            strict_absolute_directory(self.projects_root)?;
            let observed = validate_mapping(self.projects_root, mapping, probe)?;
            anyhow::ensure!(observed == *expected, "project mapping changed during operation");
            Ok(observed)
        } else if let Some(mapping) = self.mappings.get(EXTERNAL_ROOT_PROJECT_DIR) {
            let observed = validate_external_project(self.projects_root, mapping, name, probe)?;
            anyhow::ensure!(observed == *expected, "external project root changed during operation");
            Ok(observed)
        } else {
            validate_directory_root(self.projects_root)?;
            validate_directory_candidate(self.projects_root, logical_project)?;
            Ok(expected.clone())
        }
    }

    pub(crate) fn file_boundary(&self, relative: &Path) -> Result<(PathBuf, PathBuf)> {
        let mut components = relative.components();
        let Some(Component::Normal(project)) = components.next() else { bail!("invalid logical project path"); };
        let root = self.resolve(&self.projects_root.join(project))?;
        let tail = components.as_path().to_path_buf();
        crate::path_security::safe_join_within_root(&root.physical_root, &tail)?;
        Ok((root.physical_root, tail))
    }

    pub(crate) fn session_project_root(&self, session: &Path) -> Result<ResolvedProjectRoot> {
        let relative = session.strip_prefix(self.projects_root)?;
        let mut components = relative.components();
        let Some(Component::Normal(project)) = components.next() else { bail!("invalid session project component"); };
        let root = self.resolve(&self.projects_root.join(project))?;
        let physical = crate::path_security::safe_join_within_root(&root.physical_root, components.as_path())?;
        crate::path_security::validate_regular_candidate(&root.physical_root, &physical)?;
        Ok(root)
    }
}
/// Resolve a logical file destination without creating anything. New ordinary
/// projects keep the original root boundary; registered missing projects fail.
pub(crate) fn file_boundary(
    projects_root: &Path,
    mappings: &[ProjectRootMapping],
    relative: &Path,
) -> Result<(PathBuf, PathBuf)> {
    let roots = enumerate(projects_root, mappings)?;
    let mut components = relative.components();
    let Some(Component::Normal(project)) = components.next() else {
        bail!("invalid logical project path");
    };
    let tail = components.as_path();
    let root = roots
        .iter()
        .find(|root| std::ffi::OsStr::new(&root.project_dir) == project);
    let (boundary, relative) = match root {
        Some(root) => (root.physical_root.clone(), tail.to_path_buf()),
        None => {
            if let Some(external) = mappings
                .iter()
                .find(|mapping| mapping.project_dir == EXTERNAL_ROOT_PROJECT_DIR)
            {
                (external.target.clone(), relative.to_path_buf())
            } else {
                (projects_root.to_path_buf(), relative.to_path_buf())
            }
        }
    };
    crate::path_security::safe_join_within_root(&boundary, &relative)?;
    Ok((boundary, relative))
}


pub fn resolve_with_probe(
    projects_root: &Path,
    mappings: &[ProjectRootMapping],
    logical_project: &Path,
    probe: &dyn VolumeProbe,
) -> Result<ResolvedProjectRoot> {
    let relative = logical_project
        .strip_prefix(projects_root)
        .context("logical project must be below the Claude projects root")?;
    let name = relative
        .to_str()
        .ok_or_else(|| anyhow!("project name is not UTF-8"))?;
    validate_project_component(name)?;
    // Enumeration also rejects unknown links before any consumer can mutate state.
    enumerate_with_probe(projects_root, mappings, probe)?
        .into_iter()
        .find(|root| root.project_dir == name)
        .ok_or_else(|| {
            anyhow!(
                "Claude project does not exist: {}",
                logical_project.display()
            )
        })
}

pub fn enumerate_with_probe(
    projects_root: &Path,
    mappings: &[ProjectRootMapping],
    probe: &dyn VolumeProbe,
) -> Result<Vec<ResolvedProjectRoot>> {
    crate::sync::push_diagnostics::enumerate();
    let external = mappings
        .iter()
        .find(|mapping| mapping.project_dir == EXTERNAL_ROOT_PROJECT_DIR);
    if let Some(external) = external {
        if mappings.len() != 1 {
            bail!("external projects root cannot be mixed with project mappings");
        }
        return enumerate_external_root(projects_root, external, probe);
    }

    validate_directory_root(projects_root)?;
    if !mappings.is_empty() {
        strict_absolute_directory(projects_root)?;
    }
    let mut names = HashSet::with_capacity(mappings.len());
    let mut targets: Vec<PathBuf> = Vec::with_capacity(mappings.len());
    let mut roots = Vec::new();
    // Validate every mapping, including entries absent from read_dir, first.
    for mapping in mappings {
        validate_project_component(&mapping.project_dir)?;
        if !names.insert(mapping.project_dir.as_str()) {
            bail!("duplicate project root mapping: {}", mapping.project_dir);
        }
        let root = validate_mapping(projects_root, mapping, probe)?;
        let canonical = fs::canonicalize(&root.physical_root)?;
        if targets.iter().any(|target| canonical.starts_with(target) || target.starts_with(&canonical)) {
            bail!("overlapping canonical project root mappings: {}", mapping.project_dir);
        }
        targets.push(canonical);
        roots.push(root);
    }
    for entry in fs::read_dir(projects_root).context("failed to enumerate Claude projects")? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let name = entry.file_name();
        if names.contains(name.to_str().unwrap_or_default()) {
            continue;
        }
        if file_type.is_symlink() {
            bail!(
                "unregistered Claude project symlink: {}",
                entry.path().display()
            );
        }
        if !file_type.is_dir() {
            continue;
        }
        let project_dir = name
            .into_string()
            .map_err(|_| anyhow!("project name is not UTF-8"))?;
        validate_project_component(&project_dir)?;
        validate_directory_candidate(projects_root, &entry.path())?;
        roots.push(ResolvedProjectRoot {
            project_dir,
            logical_root: entry.path(),
            physical_root: entry.path(),
            is_mapped: false,
        });
    }
    roots.sort_by(|a, b| a.project_dir.cmp(&b.project_dir));
    Ok(roots)
}

fn strict_absolute_directory(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
    {
        bail!(
            "mapped directory must be an absolute, normalized path: {}",
            path.display()
        );
    }
    // Check from the filesystem root: no ancestor may redirect an authorization.
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        validate_directory_root(&current)?;
    }
    Ok(())
}

fn enumerate_external_root(
    projects_root: &Path,
    mapping: &ProjectRootMapping,
    probe: &dyn VolumeProbe,
) -> Result<Vec<ResolvedProjectRoot>> {
    validate_external_root_link(projects_root, mapping, probe)?;
    let mut roots = Vec::new();
    for entry in fs::read_dir(&mapping.target).context("failed to enumerate external Claude projects")? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            bail!("external Claude project symlink is not allowed: {}", entry.path().display());
        }
        if !file_type.is_dir() {
            continue;
        }
        let project_dir = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow!("external project name is not UTF-8"))?;
        validate_project_component(&project_dir)?;
        validate_directory_candidate(&mapping.target, &entry.path())?;
        roots.push(ResolvedProjectRoot {
            project_dir: project_dir.clone(),
            logical_root: projects_root.join(&project_dir),
            physical_root: entry.path(),
            is_mapped: true,
        });
    }
    roots.sort_by(|a, b| a.project_dir.cmp(&b.project_dir));
    Ok(roots)
}

fn validate_external_project(
    projects_root: &Path,
    mapping: &ProjectRootMapping,
    project_dir: &str,
    probe: &dyn VolumeProbe,
) -> Result<ResolvedProjectRoot> {
    validate_external_root_link(projects_root, mapping, probe)?;
    let logical_root = projects_root.join(project_dir);
    let physical_root = mapping.target.join(project_dir);
    validate_directory_candidate(&mapping.target, &physical_root)?;
    Ok(ResolvedProjectRoot {
        project_dir: project_dir.to_owned(),
        logical_root,
        physical_root,
        is_mapped: true,
    })
}

fn validate_external_root_link(
    projects_root: &Path,
    mapping: &ProjectRootMapping,
    probe: &dyn VolumeProbe,
) -> Result<()> {
    let metadata = fs::symlink_metadata(projects_root)
        .with_context(|| format!("failed to inspect Claude projects root: {}", projects_root.display()))?;
    if !metadata.file_type().is_symlink() {
        bail!("external projects root must be a single-hop symlink: {}", projects_root.display());
    }
    strict_absolute_directory(&mapping.trusted_root)?;
    strict_absolute_directory(&mapping.target)?;
    if mapping.target == mapping.trusted_root || !mapping.target.starts_with(&mapping.trusted_root) {
        bail!("external projects target must remain below trusted root");
    }
    let link_target = fs::read_link(projects_root)?;
    if !link_target.is_absolute() || link_target != mapping.target {
        bail!("external projects root symlink target changed or is not absolute");
    }
    validate_directory_candidate(&mapping.trusted_root, &mapping.target)?;
    let expected_uuid = uuid::Uuid::parse_str(&mapping.volume_uuid).context("invalid external volume UUID")?;
    if expected_uuid.is_nil() {
        bail!("nil external volume UUID is not allowed");
    }
    crate::sync::push_diagnostics::probe();
    let volume = probe.probe(&mapping.trusted_root)?;
    strict_absolute_directory(&volume.mount_point)?;
    if volume.mount_point.parent().is_none()
        || !mapping.trusted_root.starts_with(&volume.mount_point)
        || uuid::Uuid::parse_str(&volume.volume_uuid).context("invalid probed volume UUID")? != expected_uuid
    {
        bail!("external volume mount point or UUID does not match");
    }
    let relative = mapping.target.strip_prefix(&volume.mount_point)?;
    let mut current = volume.mount_point.clone();
    ensure_device(&current, volume.device_id)?;
    for component in relative.components() {
        current.push(component.as_os_str());
        ensure_device(&current, volume.device_id)?;
    }
    if fs::read_link(projects_root)? != mapping.target {
        bail!("external projects root symlink changed during volume validation");
    }
    Ok(())
}

fn validate_mapping(
    projects_root: &Path,
    mapping: &ProjectRootMapping,
    probe: &dyn VolumeProbe,
) -> Result<ResolvedProjectRoot> {
    let expected_uuid =
        uuid::Uuid::parse_str(&mapping.volume_uuid).context("invalid mapped volume UUID")?;
    if expected_uuid.is_nil() {
        bail!("nil mapped volume UUID is not allowed");
    }
    strict_absolute_directory(&mapping.trusted_root)?;
    strict_absolute_directory(&mapping.target)?;
    if mapping.target == mapping.trusted_root
        || !mapping.target.starts_with(&mapping.trusted_root)
        || mapping.target.file_name() != Some(std::ffi::OsStr::new(&mapping.project_dir))
    {
        bail!("mapped target must retain its project name below the trusted root");
    }
    validate_directory_candidate(&mapping.trusted_root, &mapping.target)?;
    let logical_root = projects_root.join(&mapping.project_dir);
    if !fs::symlink_metadata(&logical_root)?
        .file_type()
        .is_symlink()
    {
        bail!(
            "registered project must be a single-hop symlink: {}",
            logical_root.display()
        );
    }
    if fs::read_link(&logical_root)? != mapping.target {
        bail!(
            "registered project symlink target changed: {}",
            logical_root.display()
        );
    }
    crate::sync::push_diagnostics::probe();
    let volume = probe.probe(&mapping.trusted_root)?;
    strict_absolute_directory(&volume.mount_point)?;
    if volume.mount_point.parent().is_none()
        || !mapping.trusted_root.starts_with(&volume.mount_point)
        || uuid::Uuid::parse_str(&volume.volume_uuid).context("invalid probed volume UUID")?
            != expected_uuid
    {
        bail!("mapped volume mount point or UUID does not match");
    }
    let relative = mapping.target.strip_prefix(&volume.mount_point)?;
    let mut current = volume.mount_point.clone();
    ensure_device(&current, volume.device_id)?;
    for component in relative.components() {
        current.push(component.as_os_str());
        ensure_device(&current, volume.device_id)?;
    }
    // Recheck the link after probing (which makes several system calls).
    if fs::read_link(&logical_root)? != mapping.target {
        bail!("registered project symlink changed during volume validation");
    }
    Ok(ResolvedProjectRoot {
        project_dir: mapping.project_dir.clone(),
        logical_root,
        physical_root: mapping.target.clone(),
        is_mapped: true,
    })
}

fn ensure_device(path: &Path, expected: u64) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() || device_id(&metadata)? != expected
    {
        bail!(
            "mapped path is not a real directory on the authorized device: {}",
            path.display()
        );
    }
    Ok(())
}

#[cfg(unix)]
fn device_id(metadata: &fs::Metadata) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(metadata.dev())
}

#[cfg(not(unix))]
fn device_id(_: &fs::Metadata) -> Result<u64> {
    bail!("mapped volume device verification is unsupported")
}

#[cfg(not(target_os = "macos"))]
fn system_volume_probe(_: &Path) -> Result<VolumeIdentity> {
    bail!("project root mappings require macOS mounted-volume verification")
}

/// Verify the volume holding `path` from the kernel's own view of the mount.
///
/// Every call observes the volume again. Nothing is cached, and stat results are
/// only accepted together with the mount table entry and the APFS volume UUID.
#[cfg(target_os = "macos")]
fn system_volume_probe(path: &Path) -> Result<VolumeIdentity> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let started = std::time::Instant::now();
    strict_absolute_directory(path)?;
    let expected_device = fs::metadata(path)?.dev();
    let mut mount_point = path.to_path_buf();
    loop {
        let parent = mount_point
            .parent()
            .ok_or_else(|| anyhow!("no non-root mount boundary for mapped directory"))?;
        if fs::metadata(parent)?.dev() != expected_device {
            break;
        }
        mount_point = parent.to_path_buf();
    }
    let mounted_fs = mounted_filesystem(&mount_point)?;
    validate_mounted_filesystem(&mounted_fs, &mount_point)?;
    let volume_uuid = mounted_volume_uuid(&mount_point, expected_device)?;
    strict_absolute_directory(&mount_point)?;
    if !path.starts_with(&mount_point) || mount_point.parent().is_none() {
        bail!("mapped directory is not on an external mounted filesystem");
    }
    let device = fs::symlink_metadata(&mounted_fs.device_node)?;
    if !device.file_type().is_block_device() {
        bail!("volume device is not a block device");
    }
    let mounted = fs::metadata(&mount_point)?;
    if mounted.dev() != expected_device {
        bail!("mapped device changed during volume verification");
    }
    let mut component_path = mount_point.clone();
    for component in path.strip_prefix(&mount_point)?.components() {
        component_path.push(component.as_os_str());
        ensure_device(&component_path, expected_device)?;
    }
    if device.rdev() != mounted.dev() {
        bail!("volume device and mounted filesystem differ");
    }
    let parent = fs::metadata(mount_point.parent().unwrap())?;
    if parent.dev() == mounted.dev() {
        bail!("reported mount point is not a filesystem boundary");
    }
    crate::sync::push_diagnostics::volume_check(started.elapsed());
    Ok(VolumeIdentity {
        mount_point,
        volume_uuid: format!("{volume_uuid:X}"),
        device_id: mounted.dev(),
    })
}

/// The mount table entry reported by statfs(2).
#[cfg(target_os = "macos")]
#[derive(Debug, Clone)]
struct MountedFilesystem {
    mount_point: PathBuf,
    filesystem_type: String,
    read_only: bool,
    device_node: PathBuf,
}

#[cfg(target_os = "macos")]
fn c_path(path: &Path) -> Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).context("path contains a NUL byte")
}

#[cfg(target_os = "macos")]
fn mounted_filesystem(path: &Path) -> Result<MountedFilesystem> {
    use std::os::unix::ffi::OsStringExt;
    fn text(field: &[libc::c_char]) -> Result<std::ffi::OsString> {
        // A field without a terminator was truncated and cannot be trusted.
        let end = field
            .iter()
            .position(|&c| c == 0)
            .context("statfs returned an unterminated string")?;
        Ok(std::ffi::OsString::from_vec(
            field[..end].iter().map(|&c| c as u8).collect(),
        ))
    }
    let c_path = c_path(path)?;
    let mut raw = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `c_path` is NUL-terminated and outlives the call, and `raw` is a
    // writable, correctly sized and aligned `struct statfs`.
    if unsafe { libc::statfs(c_path.as_ptr(), raw.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error()).context("statfs failed for mapped volume");
    }
    // SAFETY: `raw` was zeroed, every field is an integer or integer array (so
    // all bit patterns are valid), and statfs reported success.
    let raw = unsafe { raw.assume_init() };
    Ok(MountedFilesystem {
        mount_point: text(&raw.f_mntonname)?.into(),
        filesystem_type: text(&raw.f_fstypename)?.to_string_lossy().into_owned(),
        read_only: raw.f_flags & libc::MNT_RDONLY as u32 != 0,
        device_node: text(&raw.f_mntfromname)?.into(),
    })
}

#[cfg(target_os = "macos")]
fn validate_mounted_filesystem(info: &MountedFilesystem, mount: &Path) -> Result<()> {
    if info.mount_point != mount {
        bail!("mount table entry differs from observed device boundary");
    }
    if !info.filesystem_type.eq_ignore_ascii_case("apfs") {
        bail!("mapped volume must be APFS");
    }
    if info.read_only {
        bail!("mapped volume is not writable");
    }
    if info.device_node.parent() != Some(Path::new("/dev")) {
        bail!("mounted volume has an invalid device node");
    }
    Ok(())
}

/// getattrlist(2) result for `ATTR_CMN_DEVID` + `ATTR_VOL_UUID`.
///
/// The kernel writes a 4-byte total length, then the attributes in mask order
/// (common before volume), each aligned to 4 bytes. `ATTR_VOL_INFO` must be
/// requested but produces no data. All fields have an alignment of at most 4, so
/// `repr(C)` adds no padding and matches that layout exactly.
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Default)]
struct VolumeUuidBuffer {
    length: u32,
    device: libc::dev_t,
    uuid: [u8; 16],
}

#[cfg(target_os = "macos")]
const _: () = assert!(std::mem::size_of::<VolumeUuidBuffer>() == 24);

/// Read the volume UUID, tied to the device it was read from so that a remount
/// between system calls cannot pair one volume's UUID with another's mount.
#[cfg(target_os = "macos")]
fn mounted_volume_uuid(mount: &Path, expected_device: u64) -> Result<uuid::Uuid> {
    let c_path = c_path(mount)?;
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_DEVID,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut buffer = VolumeUuidBuffer::default();
    // SAFETY: `c_path` is NUL-terminated, `request` is an initialized attrlist,
    // and `buffer` is writable for exactly the size passed, so the kernel cannot
    // write past it. All pointers outlive the call.
    let status = unsafe {
        libc::getattrlist(
            c_path.as_ptr(),
            (&mut request as *mut libc::attrlist).cast(),
            (&mut buffer as *mut VolumeUuidBuffer).cast(),
            std::mem::size_of::<VolumeUuidBuffer>(),
            libc::FSOPT_NOFOLLOW | libc::FSOPT_REPORT_FULLSIZE,
        )
    };
    if status != 0 {
        return Err(std::io::Error::last_os_error()).context("failed to read volume UUID");
    }
    validate_volume_uuid(&buffer, expected_device)
}

#[cfg(target_os = "macos")]
fn validate_volume_uuid(buffer: &VolumeUuidBuffer, expected_device: u64) -> Result<uuid::Uuid> {
    if buffer.length as usize != std::mem::size_of::<VolumeUuidBuffer>() {
        bail!("volume UUID result has an unexpected length");
    }
    if buffer.device as u64 != expected_device {
        bail!("volume UUID was read from a different device");
    }
    let uuid = uuid::Uuid::from_bytes(buffer.uuid);
    if uuid.is_nil() {
        bail!("nil volume UUID");
    }
    Ok(uuid)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    #[cfg(target_os = "macos")]
    #[test]
    fn mounted_filesystem_requires_matching_writable_apfs_mount() {
        // Values captured from a real external APFS volume.
        let valid = MountedFilesystem {
            mount_point: "/Volumes/Data".into(),
            filesystem_type: "apfs".into(),
            read_only: false,
            device_node: "/dev/disk5s1".into(),
        };
        let mount = Path::new("/Volumes/Data");
        validate_mounted_filesystem(&valid, mount).unwrap();
        for (case, invalid) in [
            (
                "mount",
                MountedFilesystem {
                    mount_point: "/Volumes/Other".into(),
                    ..valid.clone()
                },
            ),
            (
                "type",
                MountedFilesystem {
                    filesystem_type: "exfat".into(),
                    ..valid.clone()
                },
            ),
            (
                "read-only",
                MountedFilesystem {
                    read_only: true,
                    ..valid.clone()
                },
            ),
            (
                "network",
                MountedFilesystem {
                    device_node: "//user@host/share".into(),
                    ..valid.clone()
                },
            ),
            (
                "snapshot",
                MountedFilesystem {
                    device_node: "com.apple.snap@/dev/disk5s1".into(),
                    ..valid.clone()
                },
            ),
            (
                "no device",
                MountedFilesystem {
                    device_node: "".into(),
                    ..valid.clone()
                },
            ),
        ] {
            assert!(
                validate_mounted_filesystem(&invalid, mount).is_err(),
                "{case}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn volume_uuid_result_requires_full_length_same_device_and_non_nil() {
        let buffer = |length, device, uuid| VolumeUuidBuffer {
            length,
            device,
            uuid,
        };
        assert!(validate_volume_uuid(&buffer(24, 7, [1; 16]), 7).is_ok());
        assert!(validate_volume_uuid(&buffer(8, 7, [1; 16]), 7).is_err());
        assert!(validate_volume_uuid(&buffer(28, 7, [1; 16]), 7).is_err());
        assert!(validate_volume_uuid(&buffer(24, 8, [1; 16]), 7).is_err());
        assert!(validate_volume_uuid(&buffer(24, 7, [0; 16]), 7).is_err());
    }

    /// The writable APFS mount outside the boot device that every Mac has.
    /// Tests only read its metadata.
    #[cfg(target_os = "macos")]
    const REAL_MOUNT: &str = "/System/Volumes/Preboot";

    #[cfg(target_os = "macos")]
    fn diskutil_volume_uuid(mount: &Path) -> String {
        let plist = std::process::Command::new("/usr/sbin/diskutil")
            .args(["info", "-plist"])
            .arg(mount)
            .output()
            .unwrap()
            .stdout;
        let text = String::from_utf8(plist).unwrap();
        let value = text.split("<key>VolumeUUID</key>").nth(1).unwrap();
        value
            .split("<string>")
            .nth(1)
            .unwrap()
            .split('<')
            .next()
            .unwrap()
            .to_owned()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_probe_matches_diskutil_and_rejects_wrong_uuid_and_links() {
        let mount = Path::new(REAL_MOUNT);
        let identity = system_volume_probe(mount).unwrap();
        assert_eq!(identity.mount_point, mount);
        assert_eq!(identity.volume_uuid, diskutil_volume_uuid(mount));
        assert_eq!(
            identity.device_id,
            device_id(&fs::metadata(mount).unwrap()).unwrap()
        );

        // Drive a real mapping through the real probe.
        let target = fs::read_dir(mount)
            .unwrap()
            .map(|entry| entry.unwrap())
            .find(|entry| {
                entry.file_type().unwrap().is_dir()
                    && !entry.file_name().to_string_lossy().starts_with('.')
            })
            .unwrap()
            .path();
        let project_dir = target.file_name().unwrap().to_str().unwrap().to_owned();
        let temp = tempfile::tempdir().unwrap();
        let projects = temp.path().canonicalize().unwrap();
        symlink(&target, projects.join(&project_dir)).unwrap();
        let mapping = ProjectRootMapping {
            project_dir,
            target: target.clone(),
            trusted_root: mount.into(),
            volume_uuid: identity.volume_uuid,
        };
        validate_mapping(&projects, &mapping, &system_volume_probe).unwrap();
        let wrong = ProjectRootMapping {
            volume_uuid: "AF9C9871-18AE-40C9-8D18-624E415520C7".into(),
            ..mapping
        };
        let error = validate_mapping(&projects, &wrong, &system_volume_probe).unwrap_err();
        assert!(
            error.to_string().contains("UUID does not match"),
            "{error:#}"
        );

        let alias = projects.join("alias");
        symlink(mount, &alias).unwrap();
        assert!(system_volume_probe(&alias).is_err());
        assert!(system_volume_probe(&alias.join(target.file_name().unwrap())).is_err());
        assert!(system_volume_probe(&mount.join("ccs-missing")).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_probe_rejects_boot_volume_and_non_mount_points() {
        // The sealed system volume and its data volume share one device up to `/`.
        for path in ["/", "/System/Library", "/Users", "/System/Volumes/Data"] {
            let error = system_volume_probe(Path::new(path)).unwrap_err();
            assert!(
                error.to_string().contains("no non-root mount boundary"),
                "{path}: {error:#}"
            );
        }
        // An ordinary directory reports the enclosing mount, not itself.
        let temp = tempfile::tempdir().unwrap();
        let info = mounted_filesystem(temp.path()).unwrap();
        let error = validate_mounted_filesystem(&info, temp.path()).unwrap_err();
        assert!(
            error.to_string().contains("observed device boundary"),
            "{error:#}"
        );
        // A UUID read from a device other than the observed one is refused.
        assert!(mounted_volume_uuid(Path::new(REAL_MOUNT), 0).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "prints timings; set CCS_PROBE_BENCH to a directory on an external volume"]
    fn probe_benchmark() {
        let path = PathBuf::from(std::env::var_os("CCS_PROBE_BENCH").unwrap());
        let mut micros: Vec<_> = (0..1001)
            .map(|_| {
                let started = std::time::Instant::now();
                system_volume_probe(&path).unwrap();
                started.elapsed().as_nanos() as f64 / 1000.0
            })
            .collect();
        micros.sort_by(f64::total_cmp);
        println!(
            "{:?} median_us={:.1} p99_us={:.1}",
            system_volume_probe(&path).unwrap(),
            micros[500],
            micros[990]
        );
    }

    #[test]
    fn session_root_rejects_internal_links_and_traversal_suffixes() {
        let f = Fixture::new();
        let project = f.root.join("-local-project");
        fs::create_dir_all(project.join("session/subagents")).unwrap();
        fs::write(project.join("session/subagents/agent.jsonl"), b"{}\n").unwrap();
        fs::remove_file(f.root.join(&f.mapping.project_dir)).unwrap();
        let roots = ProjectRootIndex::new(&f.root, &[]).unwrap();
        assert_eq!(roots.session_project_root(&project.join("session/subagents/agent.jsonl")).unwrap().logical_root, project);
        assert!(roots.session_project_root(&project.join("session/../session/subagents/agent.jsonl")).is_err());
        symlink(project.join("session/subagents"), project.join("alias")).unwrap();
        assert!(roots.session_project_root(&project.join("alias/agent.jsonl")).is_err());
    }
    use tempfile::TempDir;

    struct Fixture {
        _temp: TempDir,
        root: PathBuf,
        mapping: ProjectRootMapping,
        volume: VolumeIdentity,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let root = base.join("local/projects");
            let mount = base.join("volume");
            let trusted_root = mount.join("Claude/projects");
            let target = trusted_root.join("-external-project");
            fs::create_dir_all(&root).unwrap();
            fs::create_dir_all(&target).unwrap();
            fs::create_dir(root.join("-local-project")).unwrap();
            symlink(&target, root.join("-external-project")).unwrap();
            let mapping = ProjectRootMapping {
                project_dir: "-external-project".into(),
                target,
                trusted_root,
                volume_uuid: "AF9C9871-18AE-40C9-8D18-624E415520C6".into(),
            };
            let volume = VolumeIdentity {
                mount_point: mount.clone(),
                volume_uuid: mapping.volume_uuid.clone(),
                device_id: device_id(&fs::metadata(&mount).unwrap()).unwrap(),
            };
            Self {
                _temp: temp,
                root,
                mapping,
                volume,
            }
        }

        fn probe(&self) -> impl VolumeProbe + '_ {
            move |_: &Path| Ok(self.volume.clone())
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires isolated-validation.py --root-parent /Volumes/Data and explicit --ignored"]
    fn production_probe_accepts_private_fixture_subdirectory() {
        let path = std::env::var_os("CCS_TEST_VOLUME_FIXTURE").expect("isolated volume fixture is required");
        let path = PathBuf::from(path);
        let identity = system_volume_probe(&path).unwrap();
        assert_eq!(identity.mount_point, Path::new("/Volumes/Data"));
        assert_eq!(device_id(&fs::metadata(&path).unwrap()).unwrap(), identity.device_id);
    }

    #[test]
    fn rejects_nested_targets_across_distinct_trusted_roots_in_any_order() {
        let f = Fixture::new();
        let child = ProjectRootMapping {
            project_dir: "-nested".into(),
            target: f.mapping.target.join("-nested"),
            trusted_root: f.mapping.target.clone(),
            volume_uuid: f.mapping.volume_uuid.clone(),
        };
        fs::create_dir(&child.target).unwrap();
        symlink(&child.target, f.root.join(&child.project_dir)).unwrap();
        for mappings in [vec![f.mapping.clone(), child.clone()], vec![child.clone(), f.mapping.clone()]] {
            assert!(enumerate_with_probe(&f.root, &mappings, &f.probe()).is_err());
        }
    }

    #[test]
    fn accepts_disjoint_targets_across_distinct_trusted_roots() {
        let f = Fixture::new();
        let trusted = f.volume.mount_point.join("other");
        let other = ProjectRootMapping { project_dir: "-other".into(), target: trusted.join("-other"), trusted_root: trusted, volume_uuid: f.mapping.volume_uuid.clone() };
        fs::create_dir_all(&other.target).unwrap();
        symlink(&other.target, f.root.join(&other.project_dir)).unwrap();
        let roots = enumerate_with_probe(&f.root, &[f.mapping.clone(), other.clone()], &f.probe()).unwrap();
        assert!(roots.iter().any(|root| root.physical_root == other.target));
        assert!(roots.iter().any(|root| root.physical_root == f.mapping.target));
    }

    #[test]
    fn operation_index_probes_selected_mapping_not_every_mapping() {
        let f = Fixture::new();
        let mut mappings = vec![f.mapping.clone()];
        for number in 1..27 {
            let name = format!("-synthetic-{number}");
            let target = f.mapping.trusted_root.join(&name);
            fs::create_dir(&target).unwrap();
            symlink(&target, f.root.join(&name)).unwrap();
            mappings.push(ProjectRootMapping { project_dir: name, target, ..f.mapping.clone() });
        }
        let calls = std::cell::Cell::new(0);
        let probe = |_: &Path| { calls.set(calls.get() + 1); Ok(f.volume.clone()) };
        let roots = ProjectRootIndex::with_probe(&f.root, &mappings, &probe).unwrap();
        assert_eq!(calls.get(), 27);
        for _ in 0..54 {
            assert_eq!(roots.resolve_with_probe(&f.root.join(&f.mapping.project_dir), &probe).unwrap().physical_root, f.mapping.target);
        }
        assert_eq!(calls.get(), 27 + 54);
    }

    #[test]
    fn operation_index_rejects_mapping_changes_after_preflight() {
        for failure in ["uuid", "device", "mount", "target", "link"] {
            let f = Fixture::new();
            let mappings = [f.mapping.clone()];
            let roots = ProjectRootIndex::with_probe(&f.root, &mappings, &f.probe()).unwrap();
            let mut volume = f.volume.clone();
            match failure {
                "uuid" => volume.volume_uuid = uuid::Uuid::nil().to_string(),
                "device" => volume.device_id = volume.device_id.wrapping_add(1),
                "mount" => volume.mount_point = f.root.clone(),
                "target" => fs::remove_dir(&f.mapping.target).unwrap(),
                "link" => {
                    fs::remove_file(f.root.join(&f.mapping.project_dir)).unwrap();
                    symlink(f.root.join("-local-project"), f.root.join(&f.mapping.project_dir)).unwrap();
                }
                _ => unreachable!(),
            }
            assert!(roots.resolve_with_probe(&f.root.join(&f.mapping.project_dir), &|_: &Path| Ok(volume.clone())).is_err(), "{failure}");
        }
    }

    #[test]
    fn missing_or_wrong_volume_blocks_even_unrelated_local_resolution() {
        let f = Fixture::new();
        let local = f.root.join("-local-project");
        let absent = |_: &Path| -> Result<VolumeIdentity> { anyhow::bail!("volume absent") };
        assert!(resolve_with_probe(&f.root, std::slice::from_ref(&f.mapping), &local, &absent).is_err());
        let wrong = |_: &Path| {
            Ok(VolumeIdentity {
                volume_uuid: uuid::Uuid::nil().to_string(),
                ..f.volume.clone()
            })
        };
        assert!(resolve_with_probe(&f.root, std::slice::from_ref(&f.mapping), &local, &wrong).is_err());
        fs::remove_dir(&f.mapping.target).unwrap();
        assert!(resolve_with_probe(&f.root, std::slice::from_ref(&f.mapping), &local, &f.probe()).is_err());
    }

    #[test]
    fn rejects_unknown_links_root_links_and_link_chains() {
        let f = Fixture::new();
        assert!(enumerate_with_probe(&f.root, &[], &f.probe()).is_err());
        let alias = f.root.with_file_name("alias");
        symlink(&f.root, &alias).unwrap();
        assert!(enumerate_with_probe(&alias, std::slice::from_ref(&f.mapping), &f.probe()).is_err());
        fs::remove_dir(&f.mapping.target).unwrap();
        symlink(f.root.join("-local-project"), &f.mapping.target).unwrap();
        assert!(enumerate_with_probe(&f.root, std::slice::from_ref(&f.mapping), &f.probe()).is_err());
    }

    #[test]
    fn rejects_duplicates_escape_changed_link_and_cross_device() {
        let f = Fixture::new();
        assert!(
            enumerate_with_probe(&f.root, &[f.mapping.clone(), f.mapping.clone()], &f.probe())
                .is_err()
        );
        let mut bad = f.mapping.clone();
        bad.project_dir = "../escape".into();
        assert!(enumerate_with_probe(&f.root, &[bad], &f.probe()).is_err());
        let wrong_device = |_: &Path| {
            Ok(VolumeIdentity {
                device_id: f.volume.device_id.wrapping_add(1),
                ..f.volume.clone()
            })
        };
        assert!(enumerate_with_probe(&f.root, std::slice::from_ref(&f.mapping), &wrong_device).is_err());
        fs::remove_file(f.root.join(&f.mapping.project_dir)).unwrap();
        symlink(
            f.root.join("-local-project"),
            f.root.join(&f.mapping.project_dir),
        )
        .unwrap();
        assert!(enumerate_with_probe(&f.root, std::slice::from_ref(&f.mapping), &f.probe()).is_err());
    }

    #[test]
    fn ordinary_projects_do_not_require_a_supported_volume_probe() {
        let f = Fixture::new();
        fs::remove_file(f.root.join(&f.mapping.project_dir)).unwrap();
        let unsupported = |_: &Path| -> Result<VolumeIdentity> { bail!("unsupported") };
        let roots = enumerate_with_probe(&f.root, &[], &unsupported).unwrap();
        assert_eq!(roots[0].project_dir, "-local-project");
        assert!(!roots[0].is_mapped);
    }

    #[test]
    fn rejects_target_outside_trust_missing_link_and_relative_link() {
        let f = Fixture::new();
        let mut outside = f.mapping.clone();
        outside.trusted_root = f.root.clone();
        assert!(enumerate_with_probe(&f.root, &[outside], &f.probe()).is_err());
        let mut invalid_uuid = f.mapping.clone();
        invalid_uuid.volume_uuid = "not-a-uuid".into();
        assert!(enumerate_with_probe(&f.root, &[invalid_uuid], &f.probe()).is_err());
        fs::remove_file(f.root.join(&f.mapping.project_dir)).unwrap();
        assert!(enumerate_with_probe(&f.root, std::slice::from_ref(&f.mapping), &f.probe()).is_err());
        symlink(
            Path::new("../../volume/Claude/projects/-external-project"),
            f.root.join(&f.mapping.project_dir),
        )
        .unwrap();
        assert!(enumerate_with_probe(&f.root, std::slice::from_ref(&f.mapping), &f.probe()).is_err());
    }

    #[test]
    fn external_root_discovers_existing_and_future_projects_with_logical_identity() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let projects_root = base.join("home/.claude/projects");
        let mount = base.join("volume");
        let trusted_root = mount.join("Claude");
        let target = trusted_root.join("projects");
        fs::create_dir_all(projects_root.parent().unwrap()).unwrap();
        fs::create_dir_all(target.join("first")).unwrap();
        fs::create_dir_all(target.join("second")).unwrap();
        symlink(&target, &projects_root).unwrap();
        let external = ExternalProjectsRoot {
            target: target.clone(),
            trusted_root,
            volume_uuid: "AF9C9871-18AE-40C9-8D18-624E415520C6".into(),
        };
        let volume = VolumeIdentity {
            mount_point: mount,
            volume_uuid: external.volume_uuid.clone(),
            device_id: device_id(&fs::metadata(&base).unwrap()).unwrap(),
        };
        with_test_volume(volume, || {
            let mappings = [external.as_mapping()];
            let roots = enumerate(&projects_root, &mappings).unwrap();
            assert_eq!(
                roots.iter().map(|root| root.project_dir.as_str()).collect::<Vec<_>>(),
                vec!["first", "second"]
            );
            assert!(roots.iter().all(|root| root.is_mapped));
            assert!(roots.iter().all(|root| root.logical_root.starts_with(&projects_root)));
            assert!(roots.iter().all(|root| root.physical_root.starts_with(&target)));

            fs::create_dir_all(target.join("future")).unwrap();
            let index = ProjectRootIndex::new(&projects_root, &mappings).unwrap();
            assert!(index.roots().iter().any(|root| root.project_dir == "future"));
            let (boundary, relative) = index.file_boundary(Path::new("future/session.jsonl")).unwrap();
            assert_eq!(boundary, target.join("future"));
            assert_eq!(relative, PathBuf::from("session.jsonl"));
            let (boundary, relative) = file_boundary(
                &projects_root,
                &mappings,
                Path::new("new-project/session.jsonl"),
            )
            .unwrap();
            assert_eq!(boundary, target);
            assert_eq!(relative, PathBuf::from("new-project/session.jsonl"));
        });
    }

    #[test]
    fn external_root_rejects_wrong_link_missing_target_and_mixed_modes() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let projects_root = base.join("home/.claude/projects");
        let mount = base.join("volume");
        let trusted_root = mount.join("Claude");
        let target = trusted_root.join("projects");
        fs::create_dir_all(projects_root.parent().unwrap()).unwrap();
        fs::create_dir_all(target.join("project")).unwrap();
        symlink(&target, &projects_root).unwrap();
        let external = ExternalProjectsRoot {
            target: target.clone(),
            trusted_root: trusted_root.clone(),
            volume_uuid: "AF9C9871-18AE-40C9-8D18-624E415520C6".into(),
        };
        let volume = VolumeIdentity {
            mount_point: mount.clone(),
            volume_uuid: external.volume_uuid.clone(),
            device_id: device_id(&fs::metadata(&base).unwrap()).unwrap(),
        };
        with_test_volume(volume, || {
            let mapping = external.as_mapping();
            fs::remove_file(&projects_root).unwrap();
            fs::create_dir(&projects_root).unwrap();
            assert!(enumerate(&projects_root, std::slice::from_ref(&mapping)).is_err());
            fs::remove_dir(&projects_root).unwrap();
            symlink(&target, &projects_root).unwrap();
            fs::remove_dir_all(&target).unwrap();
            assert!(enumerate(&projects_root, std::slice::from_ref(&mapping)).is_err());
            fs::create_dir_all(target.join("project")).unwrap();
            let legacy = ProjectRootMapping {
                project_dir: "legacy".into(),
                target: target.join("legacy"),
                trusted_root: trusted_root.clone(),
                volume_uuid: external.volume_uuid.clone(),
            };
            assert!(enumerate(&projects_root, &[mapping, legacy]).is_err());
        });
    }

    #[test]
    fn mixed_external_and_legacy_filter_config_is_rejected() {
        let mut config = crate::filter::FilterConfig {
            external_projects_root: Some(ExternalProjectsRoot {
                target: PathBuf::from("/Volumes/Data/Claude/projects"),
                trusted_root: PathBuf::from("/Volumes/Data/Claude"),
                volume_uuid: "AF9C9871-18AE-40C9-8D18-624E415520C6".into(),
            }),
            ..crate::filter::FilterConfig::default()
        };
        config.project_roots.push(ProjectRootMapping {
            project_dir: "legacy".into(),
            target: PathBuf::from("/Volumes/Data/Claude/projects/legacy"),
            trusted_root: PathBuf::from("/Volumes/Data/Claude/projects"),
            volume_uuid: "AF9C9871-18AE-40C9-8D18-624E415520C6".into(),
        });
        assert!(config.root_mappings().is_err());
        assert!(config.validate().is_err());
    }

    #[test]
    fn mixed_projects_preserve_identity_and_internal_links_remain_forbidden() {
        let f = Fixture::new();
        let roots = enumerate_with_probe(&f.root, std::slice::from_ref(&f.mapping), &f.probe()).unwrap();
        assert_eq!(
            roots
                .iter()
                .map(|r| r.project_dir.as_str())
                .collect::<Vec<_>>(),
            vec!["-external-project", "-local-project"]
        );
        let external = resolve_with_probe(
            &f.root,
            std::slice::from_ref(&f.mapping),
            &f.root.join(&f.mapping.project_dir),
            &f.probe(),
        )
        .unwrap();
        assert_eq!(external.physical_root, f.mapping.target);
        assert_eq!(external.logical_root, f.root.join(&f.mapping.project_dir));
        symlink(
            f.root.join("-local-project"),
            external.physical_root.join("memory"),
        )
        .unwrap();
        assert!(crate::path_security::safe_join_within_root(
            &external.physical_root,
            Path::new("memory/file.md")
        )
        .is_err());
        assert!(resolve_with_probe(
            &f.root,
            std::slice::from_ref(&f.mapping),
            &f.root.join("../outside"),
            &f.probe()
        )
        .is_err());
    }
}
