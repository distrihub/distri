#[allow(unused_imports)]
pub use distri_types::filesystem::*;
use anyhow::Result;
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Legacy filesystem operations interface for tool compatibility
#[async_trait]
pub trait FileSystemOps: Send + Sync + std::fmt::Debug {
    /// Read file with optional line range (includes line numbers)
    async fn read(&self, path: &str, params: ReadParams) -> Result<FileReadResult>;

    /// Read file as raw string without line numbers
    async fn read_raw(&self, path: &str) -> Result<String> {
        // Default implementation: use read() and strip line numbers
        let result = self.read(path, ReadParams::default()).await?;
        // Strip line number prefixes if present
        if result.content.contains("→") {
            Ok(result
                .content
                .lines()
                .map(|line| {
                    if let Some(pos) = line.find("→") {
                        &line[pos + 1..]
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"))
        } else {
            Ok(result.content)
        }
    }

    /// Read file with line numbers and optional line range
    async fn read_with_line_numbers(
        &self,
        path: &str,
        params: ReadParams,
    ) -> Result<FileReadResult> {
        self.read(path, params).await
    }

    /// Write content to file
    async fn write(&self, path: &str, content: &str) -> Result<()>;

    /// List directory contents with metadata
    async fn list(&self, path: &str) -> Result<DirectoryListing>;

    /// Delete file or directory
    async fn delete(&self, path: &str, recursive: bool) -> Result<()>;

    /// Search files and content
    async fn search(
        &self,
        path: &str,
        content_pattern: Option<&str>,
        file_pattern: Option<&str>,
    ) -> Result<SearchResult>;

    /// Copy file (legacy - should use shell commands)
    async fn copy(&self, from: &str, to: &str) -> Result<()>;

    /// Move file (legacy - should use shell commands)
    async fn move_file(&self, from: &str, to: &str) -> Result<()>;

    /// Create directory (legacy - directories created automatically)
    async fn mkdir(&self, path: &str) -> Result<()>;

    /// Get file metadata
    async fn info(&self, path: &str) -> Result<FileMetadata>;

    /// List directory tree (legacy - same as list)
    async fn tree(&self, path: &str) -> Result<DirectoryListing>;
}

/// What a multi-tenant host decides about the per-conversation state the server keeps beside its
/// stores: the session filesystem (artifacts, large tool results) and session values.
///
/// Without one, a server is single-tenant: one session filesystem tree and one session value
/// space shared by every caller. A hosted server installs one so that every artifact read and
/// write lands under the current tenant's prefix, and a caller reaches only the artifacts and
/// session values of conversations it can read.
#[async_trait]
pub trait TenantScope: Send + Sync + std::fmt::Debug {
    /// The prefix under which the current request's (or run's) artifacts live, such as
    /// `workspaces/{id}`. An error when no tenant is in context: never fall back to the shared
    /// root.
    fn artifact_root_prefix(&self) -> Result<String>;

    /// Whether the current caller may list, read or write the artifacts of `namespace` (an
    /// artifact id such as `threads/{hash}/tasks/{hash}` or `shared/{name}`), within its tenant's
    /// prefix.
    async fn allows_artifact_namespace(&self, namespace: &str) -> Result<bool>;

    /// Whether the current caller may read or write the session values of `session_id` (a
    /// thread id, or a task id for a task's todos).
    async fn allows_session(&self, session_id: &str) -> Result<bool>;
}
