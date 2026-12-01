//! The plugin seam: the always-compiled surface other domains consume.
//!
//! Consumers (slash commands, skills, MCP config, agent definitions) scan
//! installed plugins' directories through [`installed`] and carry the
//! [`InstalledPlugin`] handle. The real registry lives in the gated `plugin`
//! module (`plugins` feature); with the feature off the scan yields an empty
//! list and plugin features degrade off — same degradation shape as goal
//! without a db. The journal schema stays untouched (plugin facts are
//! loader-scanned state, not journal rows).

use std::path::PathBuf;

/// A plugin root that loaders should scan: the installed plugin's directory
/// plus the marketplace slug it was installed from (for namespacing and
/// `plugin:` qualified lookups).
#[derive(Debug, Clone)]
pub struct InstalledPlugin {
    pub name: String,
    pub root: PathBuf,
    pub marketplace: String,
    /// The full registry key (`name@marketplace`) this install was read
    /// from — the identity `enabledPlugins` toggles are keyed by.
    pub key: String,
}

/// Installed plugins, in stable (alphabetical) order. Re-read from disk on
/// every call in the real registry (Claude Code may rewrite it at any time);
/// empty when the `plugins` feature is off.
pub fn installed() -> Vec<InstalledPlugin> {
    #[cfg(feature = "plugins")]
    {
        crate::plugin::PluginManager::installed()
    }
    #[cfg(not(feature = "plugins"))]
    {
        Vec::new()
    }
}
