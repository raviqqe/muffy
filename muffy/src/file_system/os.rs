use super::FileSystem;
use async_trait::async_trait;
use std::{io, path::Path};
use tokio::fs::{read, try_exists};

/// A file system backed by an operating system.
#[derive(Debug, Default)]
pub struct OsFileSystem {}

impl OsFileSystem {
    /// Creates a file system.
    pub const fn new() -> Self {
        Self {}
    }
}

#[async_trait]
impl FileSystem for OsFileSystem {
    async fn exists(&self, path: &Path) -> Result<bool, io::Error> {
        try_exists(path).await
    }

    async fn read(&self, path: &Path) -> Result<Vec<u8>, io::Error> {
        read(path).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use tempfile::tempdir;
    use tokio::fs::write;

    #[tokio::test]
    async fn check_file() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("foo.md");

        write(&file, "foo").await.unwrap();

        assert!(OsFileSystem::new().exists(&file).await.unwrap());
    }

    #[tokio::test]
    async fn check_directory() {
        let directory = tempdir().unwrap();

        assert!(OsFileSystem::new().exists(directory.path()).await.unwrap());
    }

    #[tokio::test]
    async fn check_missing_file() {
        let directory = tempdir().unwrap();

        assert!(
            !OsFileSystem::new()
                .exists(&directory.path().join("foo.md"))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn read_file() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("foo.md");

        write(&file, "foo").await.unwrap();

        assert_eq!(OsFileSystem::new().read(&file).await.unwrap(), b"foo");
    }

    #[tokio::test]
    async fn read_missing_file() {
        let directory = tempdir().unwrap();

        assert_eq!(
            OsFileSystem::new()
                .read(&directory.path().join("foo.md"))
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
    }
}
