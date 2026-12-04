//! A node's root folders, built in one place.
//!
//! A node keeps its files under two roots, one inside the other:
//!
//! - the **control root**: the node service's own state folder (`multiplet-node --state
//!   <control>`). Its database, its link file and every fleet's run folder
//!   (`projects/<fleet>`) are in it.
//! - the **state root**: the control root's parent. The root host service keeps beside
//!   the control root what it owns alone (the storage jobs that are due).
//!
//! They are one directory apart. Code that worked one out from the other in its own way
//! read where nothing had been written. `NodePaths` is the only place that does; everything
//! else asks it for a path by its name.

use std::path::{Path, PathBuf};

/// The folder of the fleets' run folders, in the control root.
const PROJECTS: &str = "projects";
/// The node's link to a control plane, in the control root (absent on a standalone node).
pub const LINK: &str = "link.json";
/// The storage jobs that are due, in the state root.
const STORAGE_JOBS: &str = "storage-jobs";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodePaths {
    control: PathBuf,
    state: PathBuf,
}

impl NodePaths {
    /// From the control root as it is configured or passed, however it is spelled: links
    /// in it are followed, so every path of the node derives from one spelling (a run
    /// folder the host service is told is a resolved path too). None for an empty path.
    pub fn of_control(control: &Path) -> Option<Self> {
        if control.as_os_str().is_empty() {
            return None;
        }
        let named = crate::fs::normalize(control);
        let control = crate::fs::resolve(&named).unwrap_or(named);
        let state = match control.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            Some(parent) => parent.to_path_buf(),
            None if control.is_absolute() => control.clone(),
            None => PathBuf::from("."),
        };
        Some(Self { control, state })
    }

    /// From a fleet's run folder, `<control>/projects/<fleet>`. None for a folder that is
    /// not one.
    pub fn of_work(work: &Path) -> Option<Self> {
        let projects = work.parent()?;
        if projects.file_name()? != PROJECTS {
            return None;
        }
        Self::of_control(projects.parent()?)
    }

    pub fn control(&self) -> &Path {
        &self.control
    }

    pub fn state(&self) -> &Path {
        &self.state
    }

    /// A fleet's run folder.
    pub fn work(&self, fleet: &str) -> PathBuf {
        self.control.join(PROJECTS).join(fleet)
    }

    /// The node's link to a control plane; it exists on a linked node only.
    pub fn link(&self) -> PathBuf {
        self.control.join(LINK)
    }

    /// The folder of the storage jobs that are due.
    pub fn storage_jobs(&self) -> PathBuf {
        self.state.join(STORAGE_JOBS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder under the system's temporary folder, removed when dropped.
    struct Temp(PathBuf);
    impl Temp {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("multiplet-paths-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Temp(std::fs::canonicalize(&path).unwrap())
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_state_root_is_the_control_roots_parent_and_named_paths_sit_where_their_owners_write() {
        let dir = Temp::new("roots");
        let real = dir.0.clone();
        let control = real.join("node/control");
        std::fs::create_dir_all(control.join("projects/f")).unwrap();
        let paths = NodePaths::of_control(&control).unwrap();
        assert_eq!((paths.control(), paths.state()), (control.as_path(), real.join("node").as_path()));
        assert_eq!(paths.work("f"), control.join("projects/f"));
        assert_eq!(paths.link(), control.join("link.json"));
        assert_eq!(paths.storage_jobs(), real.join("node/storage-jobs"));
        // The same node from one of its run folders.
        assert_eq!(NodePaths::of_work(&control.join("projects/f")), Some(paths));
        assert_eq!(NodePaths::of_work(&control.join("elsewhere/f")), None);
        assert_eq!(NodePaths::of_control(Path::new("")), None);
    }

    /// A control root reached through a link is the same node as its target: the state
    /// root is the target's parent, not the link's.
    #[test]
    fn a_control_root_named_through_a_link_is_the_node_of_its_target() {
        let dir = Temp::new("link");
        let real = dir.0.clone();
        let control = real.join("disk/node/control");
        std::fs::create_dir_all(control.join("projects/f")).unwrap();
        std::fs::create_dir_all(real.join("etc")).unwrap();
        std::os::unix::fs::symlink(&control, real.join("etc/control")).unwrap();
        let through = NodePaths::of_control(&real.join("etc/./control")).unwrap();
        assert_eq!(through, NodePaths::of_control(&control).unwrap());
        assert_eq!(through.state(), real.join("disk/node"));
        assert_eq!(NodePaths::of_work(&real.join("etc/control/projects/f")), Some(through));
    }
}
