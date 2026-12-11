//! Configuration for watch mode execution.

use std::time::Duration;

use crate::model::LangId;

/// Floor for the debounce duration. Zero turns the watcher into a hot loop on
/// chatty file systems.
pub const MIN_DEBOUNCE: Duration = Duration::from_millis(50);

/// Configuration parameters governing the debounced file-system watcher.
#[derive(Debug, Clone)]
pub struct WatchConfig {
    /// Debounce duration before triggering re-analysis after file changes.
    pub debounce: Duration,
    /// Optional language filter applied to discovered files.
    pub languages: Option<Vec<LangId>>,
}

impl WatchConfig {
    /// Create a new WatchConfig with a default 200 ms debounce duration.
    pub fn new() -> Self {
        Self {
            debounce: Duration::from_millis(200),
            languages: None,
        }
    }

    /// Effective debounce duration, never below [`MIN_DEBOUNCE`].
    pub fn debounce(&self) -> Duration {
        self.debounce.max(MIN_DEBOUNCE)
    }
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_config_default_values() {
        let cfg = WatchConfig::default();
        assert_eq!(cfg.debounce, Duration::from_millis(200));
        assert_eq!(cfg.debounce(), Duration::from_millis(200));
        assert!(cfg.languages.is_none());
    }

    #[test]
    fn debounce_has_a_floor() {
        let cfg = WatchConfig {
            debounce: Duration::ZERO,
            ..WatchConfig::new()
        };
        assert_eq!(cfg.debounce(), MIN_DEBOUNCE);
    }
}
