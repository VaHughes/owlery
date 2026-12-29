// SPDX-License-Identifier: GPL-3.0-or-later

//! Local download staging, shared by every transport. The names are predictable
//! and can be in a directory someone else writes to. A length of zero never
//! means a path is safe to open, and an open file can be replaced by name.

use std::fs::Metadata;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use tokio::fs::{self, File, OpenOptions};

fn unsafe_part(path: &Path) -> io::Error {
    io::Error::other(format!(
        "{} is linked, is not a regular file or changed during the transfer. Check it and retry.",
        path.display()
    ))
}

async fn inspect(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path).await {
        Ok(m) if m.is_file() && m.nlink() == 1 => Ok(Some(m)),
        Ok(_) => Err(unsafe_part(path)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) async fn length(path: &Path) -> io::Result<u64> {
    Ok(inspect(path).await?.map_or(0, |m| m.len()))
}

/// A WebDAV or S3 identity file can also be substituted. Bound the read
/// and use the same checks even if the sibling part has length zero.
pub(super) async fn matches(path: &Path, key: &str) -> io::Result<bool> {
    use tokio::io::AsyncReadExt as _;
    let expected = key.len() as u64;
    if length(path).await? != expected {
        return Ok(false);
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .await?;
    let mut bytes = Vec::new();
    file.take(expected + 1).read_to_end(&mut bytes).await?;
    Ok(bytes == key.as_bytes())
}

/// Only a resume opens an existing file. Fresh starts create a new inode
/// exclusively, so even a link substituted after the check cannot take writes.
pub(super) async fn open(path: &Path, offset: u64) -> io::Result<File> {
    if offset == 0 && inspect(path).await?.is_some() {
        fs::remove_file(path).await?;
    }
    let file = OpenOptions::new()
        .write(true)
        .append(offset > 0)
        .create_new(offset == 0)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .await?;
    if checked_len(&file, path).await? != offset {
        return Err(unsafe_part(path));
    }
    Ok(file)
}

/// Check the name still refers to the file we actually wrote before committing.
pub(super) async fn checked_len(file: &File, path: &Path) -> io::Result<u64> {
    let handle = file.metadata().await?;
    let named = inspect(path).await?.ok_or_else(|| unsafe_part(path))?;
    if (named.dev(), named.ino()) != (handle.dev(), handle.ino()) {
        return Err(unsafe_part(path));
    }
    Ok(handle.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_hard_link_cannot_be_truncated_or_resumed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.filepart");
        let other = dir.path().join("another");
        fs::write(&other, b"keep").await.unwrap();
        fs::hard_link(&other, &path).await.unwrap();
        assert!(open(&path, 0).await.is_err());
        assert!(open(&path, 4).await.is_err());
        assert_eq!(fs::read(other).await.unwrap(), b"keep");
    }

    #[tokio::test]
    async fn a_substituted_file_of_the_right_length_cannot_be_committed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.filepart");
        let file = open(&path, 0).await.unwrap();
        fs::remove_file(&path).await.unwrap();
        fs::write(&path, b"").await.unwrap();
        assert!(checked_len(&file, &path).await.is_err());
    }
}
