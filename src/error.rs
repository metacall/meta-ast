use std::path::PathBuf;

use crate::model::LangId;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("IO: {0}")]
    Io(#[from] std::io::Error),

    #[error("parse error in {path}: {message}")]
    Parse { path: PathBuf, message: String },

    #[error("query error ({language}): {message}")]
    Query { language: LangId, message: String },

    #[error("config: {0}")]
    Config(String),

    #[error("identifier space exhausted")]
    IdExhausted,

    #[error("analysis reported {errors} error(s) and {warnings} warning(s)")]
    Diagnostics { errors: usize, warnings: usize },

    #[error("invalid source URI '{uri}': {message}")]
    InvalidSourceUri { uri: String, message: String },

    #[error("graph error: {0}")]
    Graph(String),

    #[error("serialization: {0}")]
    Serialize(String),

    #[cfg(feature = "metacall-deploy")]
    #[error("deploy: {0}")]
    Deploy(String),

    #[cfg(feature = "watch")]
    #[error("watch: {0}")]
    Watch(String),
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Serialize(error.to_string())
    }
}

#[cfg(feature = "cli")]
impl From<yaml_serde::Error> for Error {
    fn from(error: yaml_serde::Error) -> Self {
        Self::Serialize(error.to_string())
    }
}

#[cfg(feature = "watch")]
impl From<notify_debouncer_mini::notify::Error> for Error {
    fn from(error: notify_debouncer_mini::notify::Error) -> Self {
        Self::Watch(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn io_error_from_std_io() {
        let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file not found");
        let err: Error = io_err.into();
        assert!(matches!(err, Error::Io(_)));
        assert!(err.to_string().contains("file not found"));
    }

    #[test]
    fn parse_error_display_format() {
        let err = Error::Parse {
            path: PathBuf::from("foo.bar"),
            message: "bad syntax".into(),
        };
        let displayed = err.to_string();
        assert!(displayed.contains("foo.bar"), "{displayed}");
        assert!(displayed.contains("bad syntax"), "{displayed}");
        assert!(displayed.starts_with("parse error in"), "{displayed}");
    }

    #[test]
    fn query_error_display_format() {
        let err = Error::Query {
            language: LangId::Rust,
            message: "no match".into(),
        };
        let displayed = err.to_string();
        assert!(displayed.contains("rust"), "{displayed}");
        assert!(displayed.contains("no match"), "{displayed}");
        assert!(displayed.starts_with("query error"), "{displayed}");
    }

    #[test]
    fn config_error_display() {
        let err = Error::Config("bad setting".into());
        let displayed = err.to_string();
        assert!(displayed.starts_with("config:"), "{displayed}");
        assert!(displayed.contains("bad setting"), "{displayed}");
    }

    #[test]
    fn graph_error_display_format() {
        let err = Error::Graph("cycle detected".into());
        let displayed = err.to_string();
        assert!(displayed.starts_with("graph error:"), "{displayed}");
        assert!(displayed.contains("cycle detected"), "{displayed}");
    }

    #[test]
    fn graph_error_matches() {
        let err = Error::Graph("test".into());
        assert!(matches!(err, Error::Graph(_)));
    }
}
