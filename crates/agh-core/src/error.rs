use thiserror::Error;

/// Unified error type for AgentGithub operations.
#[derive(Debug, Error)]
pub enum AghError {
    #[error("git command failed ({cmd}): {stderr}")]
    GitCommand { cmd: String, stderr: String },

    #[error("not inside a git repository: {0}")]
    NotAGitRepo(String),

    #[error("entity not found: {kind} #{id}")]
    NotFound { kind: String, id: String },

    #[error("scope admission rejected: {0}")]
    AdmissionRejected(String),

    #[error("fencing token stale: expected >= {expected}, got {actual}")]
    StaleFencingToken { expected: u64, actual: u64 },

    #[error("undeclared scope mutation blocked (fail-closed): {0}")]
    ScopeViolation(String),

    #[error("verification gate failed: {0}")]
    VerificationFailed(String),

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    SerdeJson(#[from] serde_json::Error),

    #[error("toml parse error: {0}")]
    TomlDe(#[from] toml::de::Error),

    #[error("toml serialize error: {0}")]
    TomlSer(#[from] toml::ser::Error),

    #[error("storage error: {0}")]
    Storage(String),
}

pub type Result<T> = std::result::Result<T, AghError>;
