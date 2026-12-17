//! Zero-`unsafe` RAII advisory file locks built on Rust stdlib `std::fs::File::lock`.

use std::fs::{File, OpenOptions};
use std::io;
use std::ops::{Deref, DerefMut};
use std::path::Path;

/// RAII guard holding an OS-level exclusive advisory lock (`File::lock`) on an open file.
///
/// The lock is automatically released when the guard is dropped.
#[derive(Debug)]
pub struct FileLock {
    file: File,
}

impl FileLock {
    /// Open or create `path` for read/write without truncating and acquire an exclusive lock.
    pub fn lock_exclusive(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        Self::from_file(file)
    }

    /// Acquire an exclusive lock on an already-opened [`File`].
    pub fn from_file(file: File) -> io::Result<Self> {
        file.lock()?;
        Ok(Self { file })
    }

    /// Borrow the underlying locked [`File`].
    pub fn file(&self) -> &File {
        &self.file
    }

    /// Mutably borrow the underlying locked [`File`].
    pub fn file_mut(&mut self) -> &mut File {
        &mut self.file
    }
}

impl Deref for FileLock {
    type Target = File;

    fn deref(&self) -> &Self::Target {
        &self.file
    }
}

impl DerefMut for FileLock {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.file
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// RAII guard holding an OS-level shared advisory lock (`File::lock_shared`) on an open file.
///
/// The lock is automatically released when the guard is dropped.
#[derive(Debug)]
pub struct SharedFileLock {
    file: File,
}

impl SharedFileLock {
    /// Open an existing `path` for reading and acquire a shared lock.
    pub fn lock_shared(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).open(path)?;
        Self::from_file(file)
    }

    /// Open or create `path` without truncating and acquire a shared lock.
    pub fn lock_shared_or_create(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        Self::from_file(file)
    }

    /// Acquire a shared lock on an already-opened [`File`].
    pub fn from_file(file: File) -> io::Result<Self> {
        file.lock_shared()?;
        Ok(Self { file })
    }

    /// Borrow the underlying locked [`File`].
    pub fn file(&self) -> &File {
        &self.file
    }
}

impl Deref for SharedFileLock {
    type Target = File;

    fn deref(&self) -> &Self::Target {
        &self.file
    }
}

impl Drop for SharedFileLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}
