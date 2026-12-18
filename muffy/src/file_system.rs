mod file_type;
mod os;
#[cfg(test)]
mod stub;

#[cfg(test)]
pub use self::stub::{StubEntry, StubFileSystem};
pub use self::{file_type::FileType, os::OsFileSystem};
use async_trait::async_trait;
use std::{
    io,
    path::{Path, PathBuf},
};

/// A file system.
#[async_trait]
pub trait FileSystem: Send + Sync {
    /// Returns a canonical path with symbolic links resolved, or nothing if a
    /// file does not exist.
    async fn canonicalize(&self, path: &Path) -> Result<Option<PathBuf>, io::Error>;

    /// Returns a file type following symbolic links, or nothing if a file does
    /// not exist.
    async fn file_type(&self, path: &Path) -> Result<Option<FileType>, io::Error>;

    /// Reads a file.
    async fn read(&self, path: &Path) -> Result<Vec<u8>, io::Error>;
}
