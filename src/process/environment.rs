use std::fs;
use std::io;
use std::path::Path;

#[derive(Debug)]
pub(super) enum EnvironmentFileError {
    Read(io::Error),
    Parse(io::Error),
}

impl EnvironmentFileError {
    pub(super) fn into_io_error(self) -> io::Error {
        match self {
            Self::Read(error) | Self::Parse(error) => error,
        }
    }
}

impl std::fmt::Display for EnvironmentFileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(error) => write!(formatter, "{error}"),
            Self::Parse(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for EnvironmentFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) | Self::Parse(error) => Some(error),
        }
    }
}

fn is_valid_environment_name(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(|first| first.is_ascii_alphabetic() || *first == b'_')
        && name
            .bytes()
            .all(|character| character.is_ascii_alphanumeric() || character == b'_')
}

pub(super) fn parse_environment_file(
    contents: &str,
    path: &Path,
) -> Result<Vec<(String, String)>, EnvironmentFileError> {
    let mut variables = Vec::new();

    for (line_number, line) in contents.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }

        let Some((name, value)) = line.split_once('=') else {
            return Err(EnvironmentFileError::Parse(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid environment assignment in {} at line {}",
                    path.display(),
                    line_number + 1
                ),
            )));
        };

        let name = name.trim();
        if !is_valid_environment_name(name) {
            return Err(EnvironmentFileError::Parse(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid environment variable name '{name}' in {} at line {}",
                    path.display(),
                    line_number + 1
                ),
            )));
        }

        let value = value.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('\'') && value.ends_with('\''))
                || (value.starts_with('"') && value.ends_with('"')))
        {
            &value[1..value.len() - 1]
        } else {
            value
        };

        if value.contains('\0') {
            return Err(EnvironmentFileError::Parse(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "NUL byte in environment variable value for '{name}' in {}",
                    path.display()
                ),
            )));
        }

        variables.push((name.to_string(), value.to_string()));
    }

    Ok(variables)
}

pub(super) fn load_environment_file(
    path: &Path,
) -> Result<Vec<(String, String)>, EnvironmentFileError> {
    let contents = fs::read_to_string(path).map_err(|error| {
        EnvironmentFileError::Read(io::Error::new(
            error.kind(),
            format!("failed to read EnvironmentFile {}: {error}", path.display()),
        ))
    })?;
    parse_environment_file(&contents, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_assignment_reports_path_and_line() {
        let path = Path::new("/tmp/malformed-environment");
        let error = parse_environment_file("VALID=one\nmalformed line\n", path).unwrap_err();

        assert!(matches!(
            &error,
            EnvironmentFileError::Parse(parse_error)
                if parse_error.kind() == io::ErrorKind::InvalidData
        ));
    }
}
