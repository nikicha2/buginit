use std::fs;
use std::io;
use std::path::Path;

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
) -> io::Result<Vec<(String, String)>> {
    let mut variables = Vec::new();

    for (line_number, line) in contents.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }

        let Some((name, value)) = line.split_once('=') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid environment assignment in {} at line {}",
                    path.display(),
                    line_number + 1
                ),
            ));
        };

        let name = name.trim();
        if !is_valid_environment_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid environment variable name '{name}' in {} at line {}",
                    path.display(),
                    line_number + 1
                ),
            ));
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
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "NUL byte in environment variable value for '{name}' in {}",
                    path.display()
                ),
            ));
        }

        variables.push((name.to_string(), value.to_string()));
    }

    Ok(variables)
}

pub(super) fn load_environment_file(path: &Path) -> io::Result<Vec<(String, String)>> {
    let contents = fs::read_to_string(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("failed to read EnvironmentFile {}: {error}", path.display()),
        )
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

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("/tmp/malformed-environment"));
        assert!(error.to_string().contains("line 2"));
    }
}
