use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::agent_error::AgentError;
use crate::image_file::{ImageFile, Prepared};

/// Largest file kept per stream; a runaway command must not fill the disk.
const MAX_BYTES: usize = 256 * 1024 * 1024;

/// The directory of a session's full command outputs, created with the first of them. The model
/// gets a shortened text and the path, and reads the rest when it needs to.
pub(crate) struct Outputs {
    dir: PathBuf,
    next: AtomicU32,
}

impl Outputs {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            next: AtomicU32::new(1),
        }
    }

    /// A new file for `stream`. `None` when it cannot be created: the command matters more.
    pub(crate) fn create(&self, stream: &str) -> Option<Spill> {
        let (file, path) = self.file(&format!("{stream}.txt")).ok()?;
        Some(Spill {
            file,
            path,
            room: MAX_BYTES,
            cut: false,
            failed: false,
            keep: false,
        })
    }

    pub(crate) fn image(&self, image: &Prepared) -> Result<ImageFile, AgentError> {
        let (mut file, path) = self.file(&format!("image.{}", image.extension))?;
        file.write_all(&image.bytes)?;
        Ok(ImageFile {
            path: path.to_string_lossy().into(),
            media_type: image.media_type.into(),
        })
    }

    /// A new file `<n>-<name>`.
    fn file(&self, name: &str) -> io::Result<(File, PathBuf)> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        loop {
            let n = self.next.fetch_add(1, Ordering::Relaxed);
            let path = self.dir.join(format!("{n}-{name}"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(file) => return Ok((file, path)),
                // Written before the session was resumed.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }
}

/// One output file being written; removed on drop unless [`Spill::keep`] was called.
pub(crate) struct Spill {
    file: File,
    path: PathBuf,
    room: usize,
    cut: bool,
    failed: bool,
    keep: bool,
}

impl Spill {
    pub(crate) fn write(&mut self, bytes: &[u8]) {
        if self.failed {
            return;
        }
        let part = &bytes[..bytes.len().min(self.room)];
        self.cut |= part.len() < bytes.len();
        self.room -= part.len();
        self.failed = self.file.write_all(part).is_err();
    }

    /// Keep the file and say where it is; `None` when it could not be written.
    pub(crate) fn keep(mut self) -> Option<String> {
        if self.failed {
            return None;
        }
        self.keep = true;
        Some(format!(
            "[{} output: {}]\n",
            if self.cut {
                "first 256 MiB of the"
            } else {
                "full"
            },
            self.path.display()
        ))
    }
}

impl Drop for Spill {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
