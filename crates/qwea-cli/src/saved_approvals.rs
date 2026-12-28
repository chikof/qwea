//! What the user allowed for a whole project, kept between sessions.

use std::collections::BTreeSet;
use std::fs::{DirBuilder, File};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use qwea_agent::Sandbox;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The file of one project. Each has its own and none is locked: whoever can read a file can also
/// lock it, so a command of the agent could keep the user from taking an approval back.
#[derive(Debug)]
pub(crate) struct SavedApprovals {
    file: PathBuf,
    project: String,
    /// The agent cannot change the file. Otherwise it could allow itself everything.
    safe: bool,
}

#[derive(Default, Deserialize, Serialize)]
struct Saved {
    project: String,
    allowed: BTreeSet<String>,
}

impl SavedApprovals {
    /// Those of the project `cwd` is in, kept below the directory `data`.
    pub(crate) fn new(data: &Path, cwd: &Path, sandbox: Option<&Sandbox>) -> Option<Self> {
        let project = Sandbox::project(cwd)?.into_os_string().into_string().ok()?;
        let hash = Sha256::digest(&project);
        let name: String = hash[..16].iter().map(|b| format!("{b:02x}")).collect();
        let file = data.join("approvals").join(name + ".json");
        let safe = sandbox.is_some_and(|s| s.protects(&file));
        Some(Self {
            file,
            project,
            safe,
        })
    }

    /// Whether approvals count here and new ones can be kept.
    pub(crate) fn safe(&self) -> bool {
        self.safe
    }

    pub(crate) fn load(&self) -> io::Result<BTreeSet<String>> {
        if !self.safe {
            return Ok(BTreeSet::new());
        }
        let saved = match std::fs::read(&self.file) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Saved::default()),
            text => text.and_then(|t| Ok(serde_json::from_slice::<Saved>(&t)?)),
        };
        let saved = saved.map_err(|e| self.failed(&e))?;
        Ok(if saved.project == self.project {
            saved.allowed
        } else {
            BTreeSet::new()
        })
    }

    pub(crate) fn add(&self, kind: &str) -> io::Result<()> {
        let mut allowed = self.load()?;
        allowed.insert(kind.to_owned());
        let project = self.project.clone();
        self.write(&Saved { project, allowed })
            .map_err(|e| self.failed(&e))
    }

    pub(crate) fn clear(&self) -> io::Result<()> {
        match std::fs::remove_file(&self.file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(self.failed(&e)),
            _ => Ok(()),
        }
    }

    fn write(&self, saved: &Saved) -> io::Result<()> {
        if let Some(dir) = self.file.parent() {
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        // Another session never reads half of it.
        let tmp = self
            .file
            .with_extension(format!("tmp.{}", std::process::id()));
        let written = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| f.write_all(&serde_json::to_vec_pretty(saved)?))
            .and_then(|()| std::fs::rename(&tmp, &self.file));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }

    fn failed(&self, e: &io::Error) -> io::Error {
        io::Error::new(e.kind(), format!("{}: {e}", self.file.display()))
    }
}

#[cfg(test)]
pub(crate) mod test {
    use super::*;

    /// Those of `project`, taken as safe.
    pub(crate) fn trusted(data: &Path, project: &str) -> SavedApprovals {
        SavedApprovals {
            file: data.join(project.replace('/', "-")),
            project: project.to_owned(),
            safe: true,
        }
    }

    pub(crate) fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("qwea-saved-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create");
        dir
    }

    #[test]
    fn approvals_are_kept_until_they_are_cleared() {
        let dir = dir("kept");
        let s = trusted(&dir, "/a");
        assert!(s.load().expect("no file").is_empty());
        s.add("commands").expect("add");
        s.add("my_tool").expect("add");
        let kinds: Vec<_> = s.load().expect("load").into_iter().collect();
        assert_eq!(kinds, ["commands", "my_tool"]);
        // The file says whose it is.
        let other = SavedApprovals {
            project: "/b".into(),
            ..trusted(&dir, "/a")
        };
        assert!(other.load().expect("load").is_empty());
        s.clear().expect("clear");
        s.clear().expect("clear again");
        assert!(s.load().expect("load").is_empty());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn a_damaged_file_allows_nothing_and_can_be_cleared() {
        let dir = dir("damaged");
        let s = trusted(&dir, "/a");
        std::fs::write(&s.file, r#"{"project":"/a","allowed":["comm"#).expect("write");
        let e = s.load().expect_err("damaged").to_string();
        assert!(e.contains(&*s.file.to_string_lossy()), "{e}");
        assert!(s.add("commands").is_err());
        s.clear().expect("clear");
        s.add("commands").expect("add");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn nothing_counts_where_the_agent_can_change_it() {
        let dir = dir("sandbox");
        let sandbox = Sandbox::new("/proc/self/exe".into(), &dir, &[]).expect("sandbox");
        let new = |data: &Path, s| SavedApprovals::new(data, &dir, s).expect("project");
        assert!(new(Path::new("/usr"), Some(&sandbox)).safe());
        assert!(!new(Path::new("/usr"), None).safe());
        let mut s = new(&dir, Some(&sandbox));
        assert!(!s.safe());
        s.safe = true;
        s.add("commands").expect("add");
        s.safe = false;
        assert!(s.load().expect("load").is_empty());
        s.clear().expect("clear");
        assert!(!s.file.exists());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
