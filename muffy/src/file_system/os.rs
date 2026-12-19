use super::{FileSystem, FileType};
use async_trait::async_trait;
use std::{
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};
use tokio::fs::{canonicalize, metadata, read};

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
    async fn canonicalize(&self, path: &Path) -> Result<Option<PathBuf>, io::Error> {
        ignore_missing_file(canonicalize(path).await)
    }

    async fn file_type(&self, path: &Path) -> Result<Option<FileType>, io::Error> {
        Ok(ignore_missing_file(metadata(path).await)?.map(|metadata| {
            if metadata.is_dir() {
                FileType::Directory
            } else if metadata.is_file() {
                FileType::File
            } else {
                FileType::Other
            }
        }))
    }

    async fn read(&self, path: &Path) -> Result<Vec<u8>, io::Error> {
        read(path).await
    }
}

fn ignore_missing_file<T>(result: Result<T, io::Error>) -> Result<Option<T>, io::Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    #[cfg(unix)]
    use tokio::fs::symlink;
    use tokio::fs::write;

    #[tokio::test]
    async fn canonicalize_file() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("foo.md");

        write(&file, "").await.unwrap();

        assert_eq!(
            OsFileSystem::new()
                .canonicalize(&directory.path().join(".").join("foo.md"))
                .await
                .unwrap(),
            Some(canonicalize(&file).await.unwrap())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn canonicalize_symbolic_link() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("foo.md");
        let link = directory.path().join("bar.md");

        write(&file, "").await.unwrap();
        symlink(&file, &link).await.unwrap();

        assert_eq!(
            OsFileSystem::new().canonicalize(&link).await.unwrap(),
            Some(canonicalize(&file).await.unwrap())
        );
    }

    #[tokio::test]
    async fn canonicalize_missing_file() {
        let directory = tempdir().unwrap();

        assert_eq!(
            OsFileSystem::new()
                .canonicalize(&directory.path().join("foo.md"))
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn canonicalize_file_in_file() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("foo.md");

        write(&file, "").await.unwrap();

        assert_eq!(
            OsFileSystem::new()
                .canonicalize(&file.join("bar.md"))
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn get_type_of_file() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("foo.md");

        write(&file, "foo").await.unwrap();

        assert_eq!(
            OsFileSystem::new().file_type(&file).await.unwrap(),
            Some(FileType::File)
        );
    }

    #[tokio::test]
    async fn get_type_of_directory() {
        let directory = tempdir().unwrap();

        assert_eq!(
            OsFileSystem::new()
                .file_type(directory.path())
                .await
                .unwrap(),
            Some(FileType::Directory)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn get_type_of_symbolic_link_to_directory() {
        let directory = tempdir().unwrap();
        let link = directory.path().join("foo");

        symlink(directory.path(), &link).await.unwrap();

        assert_eq!(
            OsFileSystem::new().file_type(&link).await.unwrap(),
            Some(FileType::Directory)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn get_type_of_device() {
        assert_eq!(
            OsFileSystem::new()
                .file_type(Path::new("/dev/null"))
                .await
                .unwrap(),
            Some(FileType::Other)
        );
    }

    #[tokio::test]
    async fn get_type_of_missing_file() {
        let directory = tempdir().unwrap();

        assert_eq!(
            OsFileSystem::new()
                .file_type(&directory.path().join("foo.md"))
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn get_type_of_file_in_file() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("foo.md");

        write(&file, "").await.unwrap();

        assert_eq!(
            OsFileSystem::new()
                .file_type(&file.join("bar.md"))
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn read_file() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("foo.md");

        write(&file, "foo").await.unwrap();

        assert_eq!(OsFileSystem::new().read(&file).await.unwrap(), b"foo");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_symbolic_link() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("foo.md");
        let link = directory.path().join("bar.md");

        write(&file, "foo").await.unwrap();
        symlink(&file, &link).await.unwrap();

        assert_eq!(OsFileSystem::new().read(&link).await.unwrap(), b"foo");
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
