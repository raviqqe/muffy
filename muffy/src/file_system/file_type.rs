/// A file type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileType {
    /// A directory.
    Directory,
    /// A regular file.
    File,
    /// Any other file, such as a device or a named pipe.
    Other,
}
