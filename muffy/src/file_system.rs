mod os;
#[cfg(test)]
mod stub;

pub use self::os::OsFileSystem;
#[cfg(test)]
pub use self::stub::StubFileSystem;
use async_trait::async_trait;
use std::{io, path::Path};

/// A file system.
#[async_trait]
pub trait FileSystem: Send + Sync {
    /// Returns whether a file or directory exists.
    async fn exists(&self, path: &Path) -> Result<bool, io::Error>;

    /// Reads a file.
    async fn read(&self, path: &Path) -> Result<Vec<u8>, io::Error>;
}
