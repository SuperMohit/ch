//! Executors run shell commands for tools (local process, Docker, ...).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

/// Environment variables that hold secrets, which executors remove from commands'
/// environment so the model can't print them: a [`SecretKind::Key`] always, a
/// [`SecretKind::Credential`] unless the user gives it back.
///
/// Plugins add to it while registering. Executors keep a clone from
/// [`RegisterCx::secret_env`](crate::RegisterCx::secret_env) and read it when they run
/// a command, so it doesn't matter which plugin registers first.
///
/// Clones share one set: a name added through any clone is seen by all of them.
#[derive(Debug, Clone, Default)]
pub struct SecretEnv(Arc<RwLock<BTreeMap<String, SecretKind>>>);

/// What kind of secret a variable holds, which decides whether the user can give it
/// back to commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SecretKind {
    /// A credential a plugin passes on, such as the token an MCP server's config reads.
    /// The user may give it back to commands (`gh` needs `GITHUB_TOKEN` too).
    Credential,
    /// A model provider's API key. Commands never get it.
    Key,
}

impl SecretEnv {
    /// Adds `name`, exactly as the variable is named, as a provider's key (an empty
    /// name is ignored).
    pub fn add(&self, name: &str) {
        self.add_kind(name, SecretKind::Key);
    }

    /// Adds `name` as a credential the user may give back to commands. A name also
    /// added as a key stays a key, whichever came first.
    pub fn add_credential(&self, name: &str) {
        self.add_kind(name, SecretKind::Credential);
    }

    fn add_kind(&self, name: &str, kind: SecretKind) {
        if !name.is_empty() {
            let mut map = self.0.write().unwrap_or_else(|p| p.into_inner());
            let entry = map.entry(name.to_string()).or_insert(kind);
            *entry = (*entry).max(kind);
        }
    }

    /// The names declared so far, sorted.
    pub fn names(&self) -> Vec<String> {
        self.entries().into_iter().map(|(name, _)| name).collect()
    }

    /// The names declared so far with their kind, sorted by name.
    pub fn entries(&self) -> Vec<(String, SecretKind)> {
        // A panic can't leave the map half-updated (each change is one entry).
        let map = self.0.read().unwrap_or_else(|p| p.into_inner());
        map.iter()
            .map(|(name, kind)| (name.clone(), *kind))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecRequest {
    /// Passed to `/bin/sh -c`.
    pub command: String,
    pub cwd: PathBuf,
    pub timeout: Duration,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// Optional stdin contents.
    #[serde(default)]
    pub stdin: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExecResult {
    /// `None` when killed by a signal, timeout or cancellation.
    pub exit_code: Option<i32>,
    /// The signal that terminated the process, if it was killed by one.
    #[serde(default)]
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
}

impl ExecResult {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

#[async_trait]
pub trait Executor: Send + Sync {
    fn id(&self) -> &str;
    /// Runs the command. On timeout or cancellation the whole process group is killed
    /// and the partial output is returned. `Err` is only for failures to start.
    async fn run(
        &self,
        request: ExecRequest,
        cancel: CancellationToken,
    ) -> anyhow::Result<ExecResult>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_env_is_shared_by_its_clones_and_ignores_blank_names() {
        let declared = SecretEnv::default();
        let held_by_an_executor = declared.clone();
        declared.add("B_KEY");
        declared.add("A_KEY");
        declared.add("");
        declared.add("B_KEY");
        assert_eq!(held_by_an_executor.names(), ["A_KEY", "B_KEY"]);
    }

    #[test]
    fn a_name_declared_as_both_kinds_is_a_key() {
        let declared = SecretEnv::default();
        declared.add_credential("TOKEN");
        declared.add("KEY");
        declared.add_credential("KEY");
        declared.add_credential("BOTH");
        declared.add("BOTH");
        assert_eq!(
            declared.entries(),
            [
                ("BOTH".to_string(), SecretKind::Key),
                ("KEY".to_string(), SecretKind::Key),
                ("TOKEN".to_string(), SecretKind::Credential),
            ]
        );
    }
}
