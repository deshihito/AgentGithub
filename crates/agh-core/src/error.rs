use std::fmt;

/// Unified error type for AgentGithub operations.
#[derive(Debug)]
pub enum AghError {
    GitCommand { cmd: String, stderr: String },
    NotAGitRepo(String),
    NotFound { kind: String, id: String },
    AdmissionRejected(String),
    StaleFencingToken { expected: u64, actual: u64 },
    ScopeViolation(String),
    VerificationFailed(String),
    InvalidArgument(String),
    Io(std::io::Error),
    SerdeJson(serde_json::Error),
    TomlDe(toml::de::Error),
    TomlSer(toml::ser::Error),
    Storage(String),
}

impl fmt::Display for AghError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GitCommand { cmd, stderr } => {
                write!(f, "git command failed ({cmd}): {stderr}")
            }
            Self::NotAGitRepo(msg) => write!(f, "not inside a git repository: {msg}"),
            Self::NotFound { kind, id } => write!(f, "entity not found: {kind} #{id}"),
            Self::AdmissionRejected(msg) => write!(f, "scope admission rejected: {msg}"),
            Self::StaleFencingToken { expected, actual } => {
                write!(
                    f,
                    "fencing token stale: expected >= {expected}, got {actual}"
                )
            }
            Self::ScopeViolation(msg) => {
                write!(f, "undeclared scope mutation blocked (fail-closed): {msg}")
            }
            Self::VerificationFailed(msg) => write!(f, "verification gate failed: {msg}"),
            Self::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::SerdeJson(err) => write!(f, "serialization error: {err}"),
            Self::TomlDe(err) => write!(f, "toml parse error: {err}"),
            Self::TomlSer(err) => write!(f, "toml serialize error: {err}"),
            Self::Storage(msg) => write!(f, "storage error: {msg}"),
        }
    }
}

impl std::error::Error for AghError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::SerdeJson(err) => Some(err),
            Self::TomlDe(err) => Some(err),
            Self::TomlSer(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for AghError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for AghError {
    fn from(err: serde_json::Error) -> Self {
        Self::SerdeJson(err)
    }
}

impl From<toml::de::Error> for AghError {
    fn from(err: toml::de::Error) -> Self {
        Self::TomlDe(err)
    }
}

impl From<toml::ser::Error> for AghError {
    fn from(err: toml::ser::Error) -> Self {
        Self::TomlSer(err)
    }
}

pub type Result<T> = std::result::Result<T, AghError>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn display_and_source_parity() {
        assert_eq!(
            AghError::GitCommand {
                cmd: "status".into(),
                stderr: "boom".into(),
            }
            .to_string(),
            "git command failed (status): boom"
        );
        assert_eq!(
            AghError::NotAGitRepo("/tmp".into()).to_string(),
            "not inside a git repository: /tmp"
        );
        assert_eq!(
            AghError::NotFound {
                kind: "issue".into(),
                id: "42".into(),
            }
            .to_string(),
            "entity not found: issue #42"
        );
        assert_eq!(
            AghError::AdmissionRejected("overlap".into()).to_string(),
            "scope admission rejected: overlap"
        );
        assert_eq!(
            AghError::StaleFencingToken {
                expected: 5,
                actual: 3,
            }
            .to_string(),
            "fencing token stale: expected >= 5, got 3"
        );
        assert_eq!(
            AghError::ScopeViolation("bad hunk".into()).to_string(),
            "undeclared scope mutation blocked (fail-closed): bad hunk"
        );
        assert_eq!(
            AghError::VerificationFailed("tests failed".into()).to_string(),
            "verification gate failed: tests failed"
        );
        assert_eq!(
            AghError::InvalidArgument("empty".into()).to_string(),
            "invalid argument: empty"
        );
        assert_eq!(
            AghError::Storage("corrupt".into()).to_string(),
            "storage error: corrupt"
        );

        let io_err: AghError = std::io::Error::other("disk").into();
        assert_eq!(io_err.to_string(), "io error: disk");
        assert!(io_err.source().is_some());

        let json_err: AghError = serde_json::from_str::<serde_json::Value>("{")
            .unwrap_err()
            .into();
        assert!(json_err.to_string().starts_with("serialization error: "));
        assert!(json_err.source().is_some());

        let toml_err: AghError = toml::from_str::<toml::Value>("= bad").unwrap_err().into();
        assert!(toml_err.to_string().starts_with("toml parse error: "));
        assert!(toml_err.source().is_some());

        assert!(AghError::Storage("x".into()).source().is_none());
    }
}
