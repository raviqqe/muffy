use super::{FileSystem, FileType};
use async_trait::async_trait;
use std::{
    collections::HashMap,
    io::{self, ErrorKind},
    path::{Component, Path, PathBuf},
};

const SYMBOLIC_LINK_LIMIT: usize = 8;

#[derive(Clone, Debug)]
pub enum StubEntry {
    File(Vec<u8>),
    SymbolicLink(PathBuf),
    Other,
}

impl From<&str> for StubEntry {
    fn from(content: &str) -> Self {
        Self::File(content.as_bytes().to_vec())
    }
}

#[derive(Debug)]
pub struct StubFileSystem {
    entries: HashMap<PathBuf, StubEntry>,
}

impl StubFileSystem {
    pub const fn new(entries: HashMap<PathBuf, StubEntry>) -> Self {
        Self { entries }
    }

    fn resolve(&self, path: &Path) -> Result<PathBuf, io::Error> {
        Ok(self.resolve_with_limit(path, SYMBOLIC_LINK_LIMIT)?.0)
    }

    fn resolve_with_limit(&self, path: &Path, limit: usize) -> Result<(PathBuf, usize), io::Error> {
        path.components()
            .try_fold((PathBuf::new(), limit), |(path, limit), component| {
                let path = if component == Component::ParentDir {
                    path.parent().unwrap_or(&path).to_path_buf()
                } else {
                    path.join(component)
                };

                if let Some(StubEntry::SymbolicLink(target)) = self.entries.get(&path) {
                    self.resolve_with_limit(
                        &path.with_file_name(target),
                        limit
                            .checked_sub(1)
                            .ok_or_else(|| io::Error::other("too many symbolic links"))?,
                    )
                } else {
                    Ok((path, limit))
                }
            })
    }
}

#[async_trait]
impl FileSystem for StubFileSystem {
    async fn canonicalize(&self, path: &Path) -> Result<Option<PathBuf>, io::Error> {
        let path = self.resolve(path)?;

        Ok(self
            .entries
            .keys()
            .any(|entry| entry.starts_with(&path))
            .then_some(path))
    }

    async fn file_type(&self, path: &Path) -> Result<Option<FileType>, io::Error> {
        Ok(self
            .canonicalize(path)
            .await?
            .map(|path| match self.entries.get(&path) {
                Some(StubEntry::File(_)) => FileType::File,
                Some(StubEntry::Other) => FileType::Other,
                _ => FileType::Directory,
            }))
    }

    async fn read(&self, path: &Path) -> Result<Vec<u8>, io::Error> {
        match self.entries.get(&self.resolve(path)?) {
            Some(StubEntry::File(content)) => Ok(content.clone()),
            _ => Err(ErrorKind::NotFound.into()),
        }
    }
}
