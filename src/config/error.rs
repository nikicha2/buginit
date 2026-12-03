use std::path::PathBuf;

#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    Parse { path: PathBuf, message: String },
    Validation { path: PathBuf, message: String },
    DuplicateServiceName { path: PathBuf, name: String },
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Parse { path, message } => {
                write!(f, "Failed to parse {}: {message}", path.display())
            }
            Self::Validation { path, message } => write!(
                f,
                "Configuration validation error in {}: {message}",
                path.display()
            ),
            Self::DuplicateServiceName { path, name } => write!(
                f,
                "Duplicate service name '{}' found in configuration file: {}",
                name,
                path.display()
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<std::io::Error> for ConfigError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}
