//! Local process executor (plugin `executor-local`, executor id `local`).
//!
//! Runs `/bin/sh -c <command>` in a new process group. Stdout and stderr are captured
//! concurrently and capped (keeping the tail). On timeout or cancellation the whole
//! group gets SIGTERM, then SIGKILL after a short grace, and the partial output is
//! returned. Background processes that keep the pipes open don't hang the call: once
//! the shell exits, reading stops after a short drain timeout.
//!
//! Secrets are removed from the commands' environment: every variable a plugin declared
//! (`RegisterCx::add_secret_env` for a provider's key, `add_credential_env` for the
//! `${VAR}`s that `mcp-bridge` and `external-host` configs read), and, whether or not
//! their provider is enabled, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` and any variable a
//! `[plugins.<id>] api_key_env` setting names.
//!
//! `keep_env` gives named credentials back to commands, for a token that a server's
//! config reads and a command needs too, such as `GITHUB_TOKEN` for `gh`. It never
//! applies to a provider's key: naming `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` or a
//! variable an `api_key_env` setting names is an error at startup, and a key the
//! check doesn't see (declared under a fixed name, or set through a list-form config)
//! stays hidden anyway. A project's
//! `.ch/config.toml` can set it only once the user trusts the project.
//!
//! This hides them from a command's own environment. `ch`'s own is kept out of
//! `/proc/<pid>/environ` and `ps` at startup: on Linux `ch` makes itself non-dumpable;
//! on macOS, where any process of the same user can read another's starting
//! environment (`ps -wwE -p <pid>`), `ch` re-executes itself with its environment in a
//! socket (`crates/ch-cli/src/env_handoff.rs`).
//!
//! ```toml
//! [plugins.executor-local]
//! max_output_bytes = 2097152   # per stream
//! kill_grace_ms = 1000
//! drain_timeout_ms = 500
//! keep_env = ["GITHUB_TOKEN"]   # declared secret, but commands get it
//! ```

mod capture;
mod executor;
pub mod group;

use std::sync::Arc;

use ch_kernel::{Config, Plugin, PluginManifest, RegisterCx};
use serde::Deserialize;

pub use executor::{DEFAULT_KEY_VARS, LocalExecutor};

/// `[plugins.executor-local]` settings.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalExecutorConfig {
    /// Cap per stream (stdout, stderr). Overflow keeps the tail.
    pub max_output_bytes: usize,
    /// Time between SIGTERM and SIGKILL when stopping a process group.
    pub kill_grace_ms: u64,
    /// How long to keep reading the pipes after the shell exits.
    pub drain_timeout_ms: u64,
    /// Variables plugins declared secret that commands get anyway. Not provider keys.
    pub keep_env: Vec<String>,
}

impl Default for LocalExecutorConfig {
    fn default() -> Self {
        Self {
            max_output_bytes: 2 * 1024 * 1024,
            kill_grace_ms: 1000,
            drain_timeout_ms: 500,
            keep_env: Vec::new(),
        }
    }
}

/// Registers the `local` executor.
pub struct ExecutorLocalPlugin;

impl Plugin for ExecutorLocalPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(
            "executor-local",
            "Runs shell commands as local processes (/bin/sh -c, own process group)",
        )
        .version(env!("CARGO_PKG_VERSION"))
        .provides(&["executor:local"])
        .project_settings(&["max_output_bytes", "kill_grace_ms", "drain_timeout_ms"])
    }

    fn register(&self, cx: &mut RegisterCx<'_>) -> anyhow::Result<()> {
        let config: LocalExecutorConfig = cx.config()?;
        let keys = api_key_vars(cx.full_config());
        if let Some(name) = config
            .keep_env
            .iter()
            .find(|n| DEFAULT_KEY_VARS.contains(&n.as_str()) || keys.contains(n))
        {
            anyhow::bail!(
                "plugins.executor-local.keep_env lists `{}`, which holds a provider's API \
                 key; commands never get one",
                ch_kernel::util::printable(name)
            );
        }
        // The backstop names go into the shared set too, so it lists everything hidden.
        let secrets = cx.secret_env();
        cx.add_executor(
            LocalExecutor::new(config)
                .hide_env(keys)
                .hide_secrets(secrets),
        );
        Ok(())
    }
}

/// The variables named by `api_key_env` in any `[plugins.<id>]` section.
pub fn api_key_vars(config: &Config) -> Vec<String> {
    let Some(plugins) = config.get_value("plugins").and_then(|v| v.as_table()) else {
        return Vec::new();
    };
    plugins
        .values()
        .filter_map(|section| section.get("api_key_env")?.as_str())
        .map(str::to_string)
        .collect()
}

/// The plugin, for the CLI's plugin list.
pub fn plugin() -> Arc<dyn Plugin> {
    Arc::new(ExecutorLocalPlugin)
}
