use std::{
  io::IoSliceMut,
  path::Path,
  sync::atomic::{AtomicBool, Ordering},
};

use rustix::{
  fs::{AtFlags, CWD, FileType, Mode, OFlags, StatxFlags},
  io::{Errno, ReadWriteFlags},
};

/// Reads files that the page cache holds, without waiting for the disk.
/// See internal-docs/fs-and-io-scaling/design.md.
pub struct CachedReads {
  /// Off for good once the kernel or a file system does not support `RWF_NOWAIT`, so that such a
  /// setup opens only a few files twice.
  enabled: AtomicBool,
}

impl CachedReads {
  pub fn new(enabled: bool) -> Self {
    Self { enabled: AtomicBool::new(enabled) }
  }

  pub fn read(&self, path: &Path) -> Option<Vec<u8>> {
    if !self.enabled.load(Ordering::Relaxed) {
      return None;
    }
    // Stat before the open, because opening a FIFO waits for a writer.
    let stat =
      rustix::fs::statx(CWD, path, AtFlags::STATX_DONT_SYNC, StatxFlags::TYPE | StatxFlags::SIZE)
        .ok()?;
    // Files in `/proc` have size 0 and contents.
    if stat.stx_size == 0 || !FileType::from_raw_mode(stat.stx_mode.into()).is_file() {
      return None;
    }
    let len = usize::try_from(stat.stx_size).ok()?;
    let file = rustix::fs::open(path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty()).ok()?;
    // One more byte than the file has: a full buffer means that the file grew after the stat.
    let mut bytes = vec![0; len.checked_add(1)?];
    match rustix::io::preadv2(&file, &mut [IoSliceMut::new(&mut bytes)], 0, ReadWriteFlags::NOWAIT)
    {
      // The read stops at the first page that is not in memory, or at the end of a file that
      // shrank after the stat.
      Ok(read) if read == len => {
        bytes.truncate(len);
        Some(bytes)
      }
      Ok(_) | Err(Errno::AGAIN | Errno::INTR) => None,
      Err(_) => {
        self.enabled.store(false, Ordering::Relaxed);
        None
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::path::Path;

  use super::CachedReads;

  #[test]
  fn reads_the_whole_file_or_nothing() {
    let reads = CachedReads::new(true);
    let manifest = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));
    let expected = std::fs::read(manifest).unwrap();
    // `None` where the file system does not support the read.
    if let Some(bytes) = reads.read(manifest) {
      assert_eq!(bytes, expected);
    }
  }

  #[test]
  fn leaves_other_paths_to_the_normal_read() {
    let reads = CachedReads::new(true);
    assert!(reads.read(Path::new(env!("CARGO_MANIFEST_DIR"))).is_none());
    assert!(reads.read(Path::new("/no/such/file.js")).is_none());
    assert!(reads.read(Path::new("/proc/self/status")).is_none());
    assert!(CachedReads::new(false).read(Path::new(file!())).is_none());
  }
}
