// SPDX-License-Identifier: GPL-3.0-or-later
//! A branching tree that exposes accumulating DFS prefetch caches.
use owlery_transport::{Entry, Progress, Transferred, Transport, TransportError};
use std::path::Path;
#[derive(Default)]
pub struct WalkTransport {
    pub batches: Vec<Vec<String>>,
    pub trace: std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>,
    pub fail: Option<String>,
}
fn unsupported() -> TransportError {
    TransportError::Close {
        source: "unexpected operation in walk fixture".into(),
    }
}
impl WalkTransport {
    fn listing(&self, path: &str) -> Result<Vec<Entry>, TransportError> {
        if self.fail.as_deref() == Some(path) {
            return Err(TransportError::ListDir {
                path: path.into(),
                source: "unreadable test directory".into(),
            });
        }
        let depth = path.split('/').filter(|s| !s.is_empty()).count();
        if depth >= 6 || path.ends_with("/b") || path.ends_with("/c") {
            return Ok(Vec::new());
        }
        Ok(["a", "b", "c", "d"]
            .iter()
            .map(|name| Entry {
                name: (*name).into(),
                len: 0,
                is_dir: true,
                mode: None,
                modified: None,
            })
            .collect())
    }
}
#[async_trait::async_trait]
impl Transport for WalkTransport {
    fn describe(&self) -> &'static str {
        "walk test fixture"
    }
    async fn list_dir(&mut self, path: &str) -> Result<Vec<Entry>, TransportError> {
        assert_eq!(path, "/", "recursive walk bypassed list_dirs");
        self.listing(path)
    }
    async fn list_dirs(&mut self, paths: &[String]) -> Vec<Result<Vec<Entry>, TransportError>> {
        self.batches.push(paths.to_vec());
        self.trace.lock().unwrap().push(paths.to_vec());
        paths.iter().map(|p| self.listing(p)).collect()
    }
    async fn realpath(&mut self, p: &str) -> Result<String, TransportError> {
        Ok(p.into())
    }
    async fn create_dir(&mut self, _: &str) -> Result<(), TransportError> {
        Err(unsupported())
    }
    async fn remove_file(&mut self, _: &str) -> Result<(), TransportError> {
        Err(unsupported())
    }
    async fn remove_dir(&mut self, _: &str) -> Result<(), TransportError> {
        Err(unsupported())
    }
    async fn rename(&mut self, _: &str, _: &str) -> Result<(), TransportError> {
        Err(unsupported())
    }
    async fn size_of(&mut self, _: &str) -> Result<u64, TransportError> {
        Err(unsupported())
    }
    async fn file_version(
        &mut self,
        _: &str,
    ) -> Result<owlery_transport::RemoteVersion, TransportError> {
        Err(unsupported())
    }
    async fn read_checked(
        &mut self,
        _: &str,
        _: owlery_transport::ReadCheck<'_>,
        _: u64,
        _: &mut Progress<'_>,
    ) -> Result<Option<owlery_transport::RemoteVersion>, TransportError> {
        Err(unsupported())
    }
    async fn download(
        &mut self,
        _: &str,
        _: &Path,
        _: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError> {
        Err(unsupported())
    }
    async fn upload(
        &mut self,
        _: &Path,
        _: &str,
        _: &mut Progress<'_>,
    ) -> Result<Transferred, TransportError> {
        Err(unsupported())
    }
    async fn close(self: Box<Self>) -> Result<(), TransportError> {
        Ok(())
    }
}
