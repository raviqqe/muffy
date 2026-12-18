use super::FileSystem;
use async_trait::async_trait;
use std::{
    collections::HashMap,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub struct StubFileSystem {
    files: HashMap<PathBuf, Vec<u8>>,
}

impl StubFileSystem {
    pub const fn new(files: HashMap<PathBuf, Vec<u8>>) -> Self {
        Self { files }
    }
}

#[async_trait]
impl FileSystem for StubFileSystem {
    async fn exists(&self, path: &Path) -> Result<bool, io::Error> {
        Ok(self.files.keys().any(|file| file.starts_with(path)))
    }

    async fn read(&self, path: &Path) -> Result<Vec<u8>, io::Error> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| ErrorKind::NotFound.into())
    }
}
