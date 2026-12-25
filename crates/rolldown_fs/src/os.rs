use std::{
  fmt,
  io::{self, Write as _},
  path::{Path, PathBuf},
  sync::Arc,
};

use oxc_resolver::{FileMetadata, FileSystem as OxcResolverFileSystem, FileSystemOs, ResolveError};

use crate::file_system::{FileStat, FileSystem};

/// Operating System
#[derive(Clone)]
pub struct OsFileSystem {
  inner: Arc<FileSystemOs>,
  #[cfg(target_os = "linux")]
  cached_reads: Arc<crate::cached_read::CachedReads>,
}

impl fmt::Debug for OsFileSystem {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "OsFileSystem")
  }
}

impl FileSystem for OsFileSystem {
  fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
    std::fs::remove_dir_all(path)
  }

  fn create_dir_all(&self, path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)
  }

  fn write(&self, path: &Path, content: &[u8]) -> io::Result<()> {
    // `std::fs::write` truncates first. On ext4, closing a file that was truncated to nothing and
    // rewritten starts writing it to disk at once, which makes replacing an output directory
    // several times slower than creating it. Overwrite the old bytes instead, and cut off the rest.
    // Devices and pipes have no length, so they are never cut.
    // See internal-docs/fs-and-io-scaling/implementation.md.
    if content.is_empty() {
      return std::fs::write(path, content);
    }
    let mut file =
      std::fs::OpenOptions::new().write(true).create(true).truncate(false).open(path)?;
    let old_len = file.metadata()?.len();
    if let Err(error) = file.write_all(content) {
      if old_len > 0 {
        // Do not leave the end of the old file after the part that was written.
        let _ = file.set_len(0);
      }
      return Err(error);
    }
    if old_len > content.len() as u64 {
      file.set_len(content.len() as u64)?;
    }
    Ok(())
  }

  fn exists(&self, path: &Path) -> bool {
    path.exists()
  }

  fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = std::fs::read_dir(path)?;
    let mut paths = Vec::new();
    for entry in entries {
      let entry = entry?;
      paths.push(entry.path());
    }
    Ok(paths)
  }

  fn remove_file(&self, path: &Path) -> io::Result<()> {
    std::fs::remove_file(path)
  }

  // A path inside a Yarn PnP zip archive goes through a file, so the OS reports
  // `NotADirectory` for it. It gives `None`, as a missing path does.
  fn stat(&self, path: &Path) -> io::Result<Option<FileStat>> {
    let metadata = match std::fs::metadata(path) {
      Ok(metadata) => metadata,
      Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
        return Ok(None);
      }
      Err(err) => return Err(err),
    };
    #[cfg(unix)]
    let (changed, inode) = {
      use std::os::unix::fs::MetadataExt as _;
      let changed = u64::try_from(metadata.ctime()).ok().and_then(|secs| {
        let nanos = u32::try_from(metadata.ctime_nsec()).ok()?;
        std::time::SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::new(secs, nanos))
      });
      (changed, Some(metadata.ino()))
    };
    #[cfg(not(unix))]
    let (changed, inode) = (None, None);
    Ok(Some(FileStat { modified: metadata.modified().ok(), changed, len: metadata.len(), inode }))
  }

  #[cfg(target_os = "linux")]
  fn read_if_cached(&self, path: &Path) -> Option<Vec<u8>> {
    self.cached_reads.read(path)
  }
}

impl OxcResolverFileSystem for OsFileSystem {
  fn new(yarn_pnp: bool) -> Self {
    Self {
      inner: Arc::new(FileSystemOs::new(yarn_pnp)),
      // A Yarn PnP path can name a file inside a zip archive, which only `inner` can read.
      #[cfg(target_os = "linux")]
      cached_reads: Arc::new(crate::cached_read::CachedReads::new(!yarn_pnp)),
    }
  }

  fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
    self.inner.read(path)
  }

  fn read_to_string(&self, path: &Path) -> io::Result<String> {
    self.inner.read_to_string(path)
  }

  fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
    self.inner.metadata(path)
  }

  fn symlink_metadata(&self, path: &Path) -> io::Result<FileMetadata> {
    self.inner.symlink_metadata(path)
  }

  fn read_link(&self, path: &Path) -> Result<PathBuf, ResolveError> {
    self.inner.read_link(path)
  }

  fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
    self.inner.canonicalize(path)
  }
}

#[cfg(test)]
mod tests {
  use super::{FileSystem as _, OsFileSystem, OxcResolverFileSystem as _};

  #[test]
  fn write_replaces_longer_and_shorter_files() {
    let dir = std::env::temp_dir().join(format!("rolldown_fs_write_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("out.js");
    let fs = OsFileSystem::new(false);
    for content in ["first", "a longer second", "third", "", "last"] {
      fs.write(&path, content.as_bytes()).unwrap();
      assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    }
    std::fs::remove_dir_all(&dir).unwrap();
  }

  #[cfg(unix)]
  #[test]
  fn write_accepts_a_device() {
    OsFileSystem::new(false).write("/dev/null".as_ref(), b"code").unwrap();
  }
}
