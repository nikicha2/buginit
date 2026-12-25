use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::{
    ConfigError, EnvironmentFile, ExecutionConfig, RestartPolicy, ServiceConfig, ServiceType,
    StartLimit, StartupConfig, SupervisionConfig,
};

/// Parse the contents of one service unit file.
pub(crate) fn parse_service_config(
    path: &Path,
    contents: &str,
) -> Result<ServiceConfig, ConfigError> {
    let name = derive_service_name(path)?;

    let mut seen_service_section = false;
    let mut current_section: Option<&str> = None;

    let mut requires = Vec::new();
    let mut wants = Vec::new();
    let mut after = Vec::new();
    let mut before = Vec::new();
    let mut on_failure = Vec::new();

    let mut service_type = ServiceType::Simple;
    let mut service_type_set = false;
    let mut restart = None;
    let mut restart_set = false;
    let mut restart_delay = None;
    let mut restart_delay_set = false;
    let mut restart_limit = None;
    let mut restart_limit_set = false;
    let mut start_limit_interval = None;
    let mut start_limit_burst = None;

    let mut program: Option<String> = None;
    let mut args = Vec::new();
    let mut exec_start_set = false;
    let mut working_directory = None;
    let mut working_directory_set = false;
    let mut environment = Vec::new();
    let mut environment_file = Vec::new();

    for (line_index, original_line) in contents.lines().enumerate() {
        let line_number = line_index + 1;
        let line = original_line.trim();

        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }

        if line.starts_with('[') {
            if !line.ends_with(']')
                || line.matches('[').count() != 1
                || line.matches(']').count() != 1
            {
                return parse_error(
                    path,
                    line_number,
                    format!("malformed section header '{line}'"),
                );
            }
            let section = line[1..line.len() - 1].trim();
            match section {
                "Unit" | "Service" => {}
                _ => {
                    return parse_error(
                        path,
                        line_number,
                        format!("unsupported section '[{section}]'"),
                    );
                }
            }
            if section == "Service" {
                seen_service_section = true;
            }
            current_section = Some(section);
            continue;
        }

        let section = match current_section {
            Some(section) => section,
            None => {
                return parse_error(
                    path,
                    line_number,
                    "attribute found before a [Unit] or [Service] section",
                );
            }
        };

        let (key, value) = match original_line.split_once('=') {
            Some(parts) => parts,
            None => {
                return parse_error(
                    path,
                    line_number,
                    format!("malformed key-value declaration '{line}' (expected KEY=value)"),
                );
            }
        };
        let key = key.trim();
        let value = if key == "ExecStart" {
            trim_exec_start_value(value)
        } else {
            value.trim()
        };

        if key.is_empty() {
            return parse_error(
                path,
                line_number,
                format!("malformed key-value declaration '{line}' (empty attribute name)"),
            );
        }

        match (section, key) {
            ("Unit", "Requires") => extend_names(&mut requires, value, path, line_number, key)?,
            ("Unit", "Wants") => extend_names(&mut wants, value, path, line_number, key)?,
            ("Unit", "After") => extend_names(&mut after, value, path, line_number, key)?,
            ("Unit", "Before") => extend_names(&mut before, value, path, line_number, key)?,
            ("Unit", "OnFailure") => extend_names(&mut on_failure, value, path, line_number, key)?,
            ("Service", "Type") => {
                if service_type_set {
                    return parse_error(path, line_number, "duplicate attribute [Service] Type");
                }
                service_type_set = true;
                service_type = match value.to_ascii_lowercase().as_str() {
                    "simple" => ServiceType::Simple,
                    "notify" => ServiceType::Notify,
                    invalid => {
                        return parse_error(
                            path,
                            line_number,
                            format!(
                                "invalid value '{invalid}' for [Service] Type (expected simple or notify)"
                            ),
                        );
                    }
                };
            }
            ("Service", "ExecStart") => {
                if exec_start_set {
                    return parse_error(
                        path,
                        line_number,
                        "duplicate attribute [Service] ExecStart",
                    );
                }
                exec_start_set = true;
                let tokens = shell_split(value).map_err(|message| ConfigError::Parse {
                    path: path.to_path_buf(),
                    message: format!("line {line_number}: invalid [Service] ExecStart: {message}"),
                })?;
                if tokens.is_empty() || tokens[0].is_empty() {
                    return parse_error(
                        path,
                        line_number,
                        "invalid [Service] ExecStart: executable declaration is empty",
                    );
                }
                if tokens[0].contains('\0') {
                    return parse_error(
                        path,
                        line_number,
                        "invalid [Service] ExecStart: executable contains a NUL character",
                    );
                }
                for argument in tokens.iter().skip(1) {
                    if argument.contains('\0') {
                        return parse_error(
                            path,
                            line_number,
                            "invalid [Service] ExecStart: argument contains a NUL character",
                        );
                    }
                }
                program = Some(tokens[0].clone());
                args = tokens.into_iter().skip(1).collect();
            }
            ("Service", "WorkingDirectory") => {
                if working_directory_set {
                    return parse_error(
                        path,
                        line_number,
                        "duplicate attribute [Service] WorkingDirectory",
                    );
                }
                working_directory_set = true;
                working_directory = Some(parse_path(value, path, line_number, key)?);
            }
            ("Service", "Environment") => {
                if value.is_empty() {
                    return parse_error(
                        path,
                        line_number,
                        "invalid value '' for [Service] Environment (expected NAME=value)",
                    );
                }
                reject_nul(value, path, line_number, "[Service] Environment entry")?;
                environment.push(value.to_string());
            }
            ("Service", "EnvironmentFile") => {
                if value.is_empty() {
                    return parse_error(
                        path,
                        line_number,
                        "invalid value '' for [Service] EnvironmentFile",
                    );
                }
                for item in value.split_whitespace() {
                    environment_file.push(parse_environment_file_path(
                        item,
                        path,
                        line_number,
                        key,
                    )?);
                }
            }
            ("Service", "Restart") => {
                if restart_set {
                    return parse_error(path, line_number, "duplicate attribute [Service] Restart");
                }
                restart_set = true;
                restart = match value.to_ascii_lowercase().as_str() {
                    "no" => None,
                    "always" => Some(RestartPolicy::Always),
                    "on-failure" => Some(RestartPolicy::OnFailure),
                    invalid => {
                        return parse_error(
                            path,
                            line_number,
                            format!(
                                "invalid value '{invalid}' for [Service] Restart (expected no, always or on-failure)"
                            ),
                        );
                    }
                };
            }
            ("Service", "RestartSec") => {
                if restart_delay_set {
                    return parse_error(
                        path,
                        line_number,
                        "duplicate attribute [Service] RestartSec",
                    );
                }
                restart_delay_set = true;
                restart_delay = Some(parse_duration(value).map_err(|reason| ConfigError::Parse {
                    path: path.to_path_buf(),
                    message: format!(
                        "line {line_number}: invalid value '{value}' for [Service] RestartSec: {reason}"
                    ),
                })?);
            }
            ("Service", "RestartLimit") => {
                if restart_limit_set {
                    return parse_error(
                        path,
                        line_number,
                        "duplicate attribute [Service] RestartLimit",
                    );
                }
                restart_limit_set = true;
                let parsed = value.parse::<u32>().map_err(|_| ConfigError::Parse {
                    path: path.to_path_buf(),
                    message: format!(
                        "line {line_number}: invalid value '{value}' for [Service] RestartLimit (expected an unsigned 32-bit integer)"
                    ),
                })?;
                restart_limit = Some(parsed);
            }
            ("Service", "StartLimitInterval") => {
                if start_limit_interval.is_some() {
                    return parse_error(
                        path,
                        line_number,
                        "duplicate attribute [Service] StartLimitInterval",
                    );
                }
                let parsed = parse_duration(value).map_err(|reason| ConfigError::Parse {
                    path: path.to_path_buf(),
                    message: format!(
                        "line {line_number}: invalid value '{value}' for [Service] StartLimitInterval: {reason}"
                    ),
                })?;
                start_limit_interval = Some(parsed);
            }
            ("Service", "StartLimitBurst") => {
                if start_limit_burst.is_some() {
                    return parse_error(
                        path,
                        line_number,
                        "duplicate attribute [Service] StartLimitBurst",
                    );
                }
                let parsed = value.parse::<u16>().map_err(|_| ConfigError::Parse {
                    path: path.to_path_buf(),
                    message: format!(
                        "line {line_number}: invalid value '{value}' for [Service] StartLimitBurst (expected an integer from 1 to 65535)"
                    ),
                })?;
                start_limit_burst = Some(parsed);
            }
            (_, unsupported_key) => {
                return parse_error(
                    path,
                    line_number,
                    format!("unsupported attribute [{section}] {unsupported_key}"),
                );
            }
        }
    }

    if !seen_service_section {
        return parse_error(path, 1, "missing required [Service] section");
    }

    let program = match program {
        Some(program) => program,
        None => return parse_error(path, 1, "missing required [Service] ExecStart attribute"),
    };

    let start_limit = match (start_limit_interval, start_limit_burst) {
        (None, None) => None,
        (Some(interval), Some(burst)) if !interval.is_zero() && burst > 0 => {
            Some(StartLimit { interval, burst })
        }
        _ => {
            return Err(ConfigError::Validation {
                path: path.to_path_buf(),
                message: "StartLimitInterval and StartLimitBurst must both be specified and greater than zero, or both be omitted".to_string(),
            });
        }
    };

    let config = ServiceConfig {
        name,
        execution: ExecutionConfig {
            program,
            args,
            working_directory,
            environment,
            environment_file,
        },
        startup: StartupConfig {
            requires,
            wants,
            after,
            before,
        },
        supervision: SupervisionConfig {
            service_type,
            restart,
            restart_delay,
            restart_limit,
            start_limit,
            on_failure,
        },
    };

    crate::config::validation::validate_service_config(&config).map_err(|message| {
        ConfigError::Validation {
            path: path.to_path_buf(),
            message,
        }
    })?;

    Ok(config)
}

fn derive_service_name(path: &Path) -> Result<String, ConfigError> {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::trim)
        .filter(|stem| !stem.is_empty())
        .ok_or_else(|| ConfigError::Parse {
            path: path.to_path_buf(),
            message: "cannot derive a service name from the configuration filename".to_string(),
        })?;
    Ok(stem.to_string())
}

fn parse_error<T>(path: &Path, line: usize, message: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError::Parse {
        path: path.to_path_buf(),
        message: format!("line {line}: {}", message.into()),
    })
}

fn reject_nul(value: &str, path: &Path, line: usize, context: &str) -> Result<(), ConfigError> {
    if value.contains('\0') {
        return parse_error(
            path,
            line,
            format!("invalid {context}: value contains a NUL character"),
        );
    }
    Ok(())
}

// Extend a vector for an attribute with whitespace-separated names
fn extend_names(
    destination: &mut Vec<String>,
    value: &str,
    path: &Path,
    line: usize,
    attribute: &str,
) -> Result<(), ConfigError> {
    if value.is_empty() {
        return parse_error(
            path,
            line,
            format!(
                "invalid value '' for attribute {attribute} (expected whitespace-separated names)"
            ),
        );
    }
    destination.extend(value.split_whitespace().map(str::to_string));
    Ok(())
}

fn parse_path(
    value: &str,
    path: &Path,
    line: usize,
    attribute: &str,
) -> Result<PathBuf, ConfigError> {
    if value.is_empty() {
        return parse_error(
            path,
            line,
            format!("invalid value '' for [Service] {attribute}"),
        );
    }
    reject_nul(value, path, line, &format!("[Service] {attribute}"))?;
    Ok(PathBuf::from(value))
}

fn parse_duration(value: &str) -> Result<Duration, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("duration is empty".to_string());
    }
    if trimmed.starts_with('-') {
        return Err("duration must not be negative".to_string());
    }

    let split = trimmed
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(trimmed.len());

    let (number_part, unit_part) = trimmed.split_at(split);
    let number_text = number_part.trim();
    let suffix = unit_part.trim().to_ascii_lowercase();

    if number_text.is_empty() {
        return Err("missing numeric value".to_string());
    }

    let number: f64 = number_text
        .parse()
        .map_err(|_| "duration is not numeric".to_string())?;

    if !number.is_finite() || number < 0.0 {
        return Err("duration must be a finite non-negative number".to_string());
    }

    let multiplier = match suffix.as_str() {
        "" | "s" | "sec" | "seconds" => 1.0,
        "ms" | "milliseconds" => 0.001,
        "m" | "min" | "minutes" => 60.0,
        "h" | "hours" => 3600.0,
        invalid => return Err(format!("unsupported duration unit '{invalid}'")),
    };

    let converted = number * multiplier;
    if !converted.is_finite() {
        return Err("duration is outside the representable range".to_string());
    }

    // A Duration can hold more than an Instant, which the restart deadline needs.
    Duration::try_from_secs_f64(converted)
        .ok()
        .filter(|duration| Instant::now().checked_add(*duration).is_some())
        .ok_or_else(|| "duration is outside the representable range".to_string())
}

fn shell_split(value: &str) -> Result<Vec<String>, String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut token = String::new();
    let mut token_started = false;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let chars = value.chars();

    for character in chars {
        if escaped {
            token.push(character);
            token_started = true;
            escaped = false;
            continue;
        }

        if let Some(active_quote) = quote {
            if active_quote == '\'' {
                if character == '\'' {
                    quote = None;
                } else {
                    token.push(character);
                }
                continue;
            }

            if character == '\\' {
                escaped = true;
                token_started = true;
            } else if character == active_quote {
                quote = None;
            } else {
                token.push(character);
            }
            continue;
        }

        if character == '\\' {
            escaped = true;
            token_started = true;
            continue;
        }

        match character {
            '\'' | '"' => {
                quote = Some(character);
                token_started = true;
            }
            character if character.is_whitespace() => {
                if token_started {
                    tokens.push(std::mem::take(&mut token));
                    token_started = false;
                }
            }
            _ => {
                token.push(character);
                token_started = true;
            }
        }
    }

    if escaped {
        token.push('\\');
    }
    if quote.is_some() {
        return Err("unterminated quoted argument".to_string());
    }
    if token_started {
        tokens.push(token);
    }

    Ok(tokens)
}

fn trim_exec_start_value(value: &str) -> &str {
    let value = value.trim_start();
    let mut end = value.len();

    while end > 0 {
        let (start, character) = value[..end].char_indices().next_back().unwrap();
        if !character.is_whitespace() {
            break;
        }

        let backslashes = value[..start]
            .chars()
            .rev()
            .take_while(|&c| c == '\\')
            .count();
        if backslashes % 2 == 1 {
            break;
        }

        end = start;
    }

    &value[..end]
}

fn parse_environment_file_path(
    value: &str,
    path: &Path,
    line: usize,
    attribute: &str,
) -> Result<EnvironmentFile, ConfigError> {
    let (optional, path_text) = if let Some(path_text) = value.strip_prefix('-') {
        (true, path_text)
    } else {
        (false, value)
    };

    if optional && path_text.is_empty() {
        return parse_error(
            path,
            line,
            format!("invalid value '-' for [Service] {attribute} (missing path)"),
        );
    }

    if path_text.is_empty() {
        return parse_error(
            path,
            line,
            format!("invalid value '' for [Service] {attribute}"),
        );
    }

    reject_nul(path_text, path, line, &format!("[Service] {attribute}"))?;

    let parsed_path = PathBuf::from(path_text);
    if !parsed_path.is_absolute() {
        return parse_error(
            path,
            line,
            format!("invalid value '{value}' for [Service] {attribute} (path must be absolute)"),
        );
    }

    Ok(EnvironmentFile {
        path: parsed_path,
        optional,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(path: &str, contents: &str) -> Result<ServiceConfig, ConfigError> {
        parse_service_config(Path::new(path), contents)
    }

    #[test]
    fn parses_minimal_and_defaults() {
        let config = parse("example.service", "[Service]\nExecStart=/bin/true\n").unwrap();
        assert_eq!(config.name, "example");
        assert_eq!(config.execution.program, "/bin/true");
        assert!(config.execution.args.is_empty());
        assert_eq!(config.supervision.service_type, ServiceType::Simple);
        assert_eq!(config.supervision.restart, None);
        assert_eq!(config.supervision.restart_delay, None);
        assert_eq!(config.supervision.restart_limit, None);
        assert_eq!(config.supervision.start_limit, None);
        assert!(config.startup.requires.is_empty());
    }

    #[test]
    fn parses_fully_populated_configuration() {
        let config = parse(
            "/units/example.service",
            r#"[Unit]
Requires=database cache
Wants=network
After=database
Before=another-service
OnFailure=notify clean-up
[Service]
Type=notify
ExecStart=/usr/bin/example --verbose --port "8080"
WorkingDirectory=/var/lib/example
Environment=MODE=production
Environment=LOG_LEVEL=debug
EnvironmentFile=/etc/example/environment /etc/example/local
Restart=on-failure
RestartSec=5
RestartLimit=3
StartLimitInterval=1min
StartLimitBurst=4
"#,
        )
        .unwrap();

        assert_eq!(config.name, "example");
        assert_eq!(config.startup.requires, vec!["database", "cache"]);
        assert_eq!(config.startup.wants, vec!["network"]);
        assert_eq!(config.execution.args, vec!["--verbose", "--port", "8080"]);
        assert_eq!(
            config.execution.environment,
            vec!["MODE=production", "LOG_LEVEL=debug"]
        );
        assert_eq!(config.execution.environment_file.len(), 2);
        assert_eq!(config.supervision.service_type, ServiceType::Notify);
        assert_eq!(config.supervision.restart, Some(RestartPolicy::OnFailure));
        assert_eq!(
            config.supervision.restart_delay,
            Some(Duration::from_secs(5))
        );
        assert_eq!(config.supervision.restart_limit, Some(3));
        assert_eq!(
            config.supervision.start_limit,
            Some(StartLimit {
                interval: Duration::from_secs(60),
                burst: 4
            })
        );
        assert_eq!(config.supervision.on_failure, vec!["notify", "clean-up"]);
    }

    #[test]
    fn parses_quoted_and_escaped_exec_arguments() {
        let config = parse(
            "demo.service",
            "[Service]\nExecStart=/bin/tool 'hello world' \"two words\" escaped\\ arg\n",
        )
        .unwrap();
        assert_eq!(
            config.execution.args,
            vec!["hello world", "two words", "escaped arg"]
        );
    }

    #[test]
    fn preserves_backslashes_and_double_quotes_inside_single_quotes() {
        let config = parse(
            "demo.service",
            r#"[Service]
ExecStart=/bin/tool 'a\b' 'a\ b' 'echo "hello"'
"#,
        )
        .unwrap();

        assert_eq!(
            config.execution.args,
            vec![r"a\b", r"a\ b", r#"echo "hello""#]
        );
    }

    #[test]
    fn preserves_backslash_escaping_unquoted_and_in_double_quotes() {
        let config = parse(
            "demo.service",
            r#"[Service]
ExecStart=/bin/tool escaped\ arg "say \"hello\"" "back\\slash"
"#,
        )
        .unwrap();

        assert_eq!(
            config.execution.args,
            vec!["escaped arg", r#"say "hello""#, r"back\slash"]
        );
    }

    #[test]
    fn preserves_escaped_trailing_whitespace_in_exec_arguments() {
        let config = parse("demo.service", "[Service]\nExecStart=/bin/echo hello\\ \n").unwrap();

        assert_eq!(config.execution.args, vec!["hello "]);
    }

    #[test]
    fn parses_duration_units_and_zero_limit() {
        let config = parse(
            "timer.service",
            "[Service]\nExecStart=/bin/true\nRestart=always\nRestartSec=250ms\nRestartLimit=0\n",
        )
        .unwrap();
        assert_eq!(config.supervision.restart, Some(RestartPolicy::Always));
        assert_eq!(
            config.supervision.restart_delay,
            Some(Duration::from_millis(250))
        );
        assert_eq!(config.supervision.restart_limit, Some(0));
    }

    #[test]
    fn restart_no_is_the_same_as_omitting_restart() {
        for value in ["no", "No"] {
            let config = parse_service_config(
                Path::new("worker.service"),
                &format!("[Service]\nExecStart=/bin/true\nRestart={value}\n"),
            )
            .unwrap();
            assert_eq!(config.supervision.restart, None);
        }

        for contents in [
            "[Service]\nExecStart=/bin/true\nRestart=no\nRestart=always\n",
            "[Service]\nExecStart=/bin/true\nRestart=no\nRestartSec=1s\n",
            "[Service]\nExecStart=/bin/true\nRestart=no\nRestartLimit=1\n",
        ] {
            assert!(parse_service_config(Path::new("worker.service"), contents).is_err());
        }
    }

    #[test]
    fn start_limit_needs_both_settings_but_no_restart_policy() {
        let parse_settings = |settings: &str| {
            let contents = format!("[Service]\nExecStart=/bin/true\n{settings}\n");
            parse("worker.service", &contents)
        };
        assert!(parse_settings("StartLimitInterval=250ms\nStartLimitBurst=65535").is_ok());

        let incomplete_or_zero = "Configuration validation error in worker.service: StartLimitInterval and StartLimitBurst must both be specified and greater than zero, or both be omitted";
        for (settings, expected) in [
            ("StartLimitInterval=10s", incomplete_or_zero),
            ("StartLimitBurst=1", incomplete_or_zero),
            (
                "StartLimitInterval=0\nStartLimitBurst=1",
                incomplete_or_zero,
            ),
            (
                "StartLimitInterval=10s\nStartLimitBurst=0",
                incomplete_or_zero,
            ),
            (
                "StartLimitInterval=soon\nStartLimitBurst=1",
                "line 3: invalid value 'soon' for [Service] StartLimitInterval",
            ),
            (
                "StartLimitInterval=10s\nStartLimitBurst=65536",
                "line 4: invalid value '65536' for [Service] StartLimitBurst",
            ),
            (
                "StartLimitInterval=1s\nStartLimitInterval=1s\nStartLimitBurst=1",
                "line 4: duplicate attribute [Service] StartLimitInterval",
            ),
            (
                "StartLimitInterval=1s\nStartLimitBurst=1\nStartLimitBurst=1",
                "line 5: duplicate attribute [Service] StartLimitBurst",
            ),
        ] {
            let error = parse_settings(settings).unwrap_err().to_string();
            assert!(error.contains(expected), "{settings}: {error}");
        }
    }

    #[test]
    fn rejects_missing_service_section() {
        let error = parse("missing.service", "[Unit]\nRequires=database\n").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("missing required [Service] section")
        );
    }

    #[test]
    fn rejects_missing_execstart() {
        let error = parse("missing.service", "[Service]\nType=simple\n").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("missing required [Service] ExecStart")
        );
    }

    #[test]
    fn rejects_invalid_enum_values_and_numbers() {
        for (contents, expected) in [
            (
                "[Service]\nExecStart=/bin/true\nType=oneshot\n",
                "invalid value",
            ),
            (
                "[Service]\nExecStart=/bin/true\nRestart=sometimes\n",
                "invalid value",
            ),
            (
                "[Service]\nExecStart=/bin/true\nRestartSec=-1\n",
                "duration must not be negative",
            ),
            (
                "[Service]\nExecStart=/bin/true\nRestartLimit=large\n",
                "unsigned 32-bit integer",
            ),
        ] {
            let error = parse("invalid.service", contents).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn rejects_malformed_unknown_and_description_attributes() {
        let cases = [
            ("[Service]\nExecStart /bin/true\n", "malformed key-value"),
            ("[Other]\nExecStart=/bin/true\n", "unsupported section"),
            (
                "[Unit]\nDescription=Example\n[Service]\nExecStart=/bin/true\n",
                "unsupported attribute",
            ),
            (
                "[Service]\nExecStart=/bin/true\nBogus=value\n",
                "unsupported attribute",
            ),
        ];
        for (contents, expected) in cases {
            let error = parse("invalid.service", contents).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn rejects_invalid_execstart() {
        for contents in [
            "[Service]\nExecStart=\n",
            "[Service]\nExecStart=\"unterminated\n",
        ] {
            let error = parse("invalid.service", contents).unwrap_err();
            assert!(
                error.to_string().contains("ExecStart") || error.to_string().contains("quoted")
            );
        }
    }

    #[test]
    fn rejects_duration_overflow() {
        for duration in [
            "999999999999999999999999999999999999h",
            "999999999999999999999999999999999999min",
        ] {
            let contents =
                format!("[Service]\nExecStart=/bin/true\nRestart=always\nRestartSec={duration}\n");
            let error = parse("overflow.service", &contents).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("duration is outside the representable range"),
                "{error}"
            );
        }

        assert!(parse_duration("NaN").is_err());
        assert!(parse_duration("inf").is_err());
    }

    #[test]
    fn rejects_restart_delay_without_a_representable_deadline() {
        // These fit in a Duration, but not when added to the current time.
        for value in [
            "10000000000000000000",
            "10000000000000000000s",
            "3000000000000000h",
        ] {
            let contents =
                format!("[Service]\nExecStart=/bin/true\nRestart=always\nRestartSec={value}\n");
            let error = parse("bad.service", &contents).unwrap_err().to_string();
            assert!(
                error.contains(&format!(
                    "line 4: invalid value '{value}' for [Service] RestartSec: duration is outside the representable range"
                )),
                "{error}"
            );
        }
    }

    #[test]
    fn accepts_restart_delays_with_a_representable_deadline() {
        for (value, expected) in [
            ("0", Duration::ZERO),
            ("5", Duration::from_secs(5)),
            ("250ms", Duration::from_millis(250)),
            ("1.5min", Duration::from_secs(90)),
            ("2h", Duration::from_secs(7200)),
            // Impractically long, but the deadline can be represented.
            (
                "9000000000000000000",
                Duration::from_secs(9_000_000_000_000_000_000),
            ),
        ] {
            assert_eq!(parse_duration(value), Ok(expected), "{value}");
        }
    }

    #[test]
    fn rejects_nul_characters_in_execstart_and_environment() {
        let cases = [
            (
                "[Service]\nExecStart=/bin/true\0ignored\n",
                "executable contains a NUL character",
            ),
            (
                "[Service]\nExecStart=/bin/true argument\0ignored\n",
                "argument contains a NUL character",
            ),
            (
                "[Service]\nExecStart=/bin/true\nEnvironment=BAD\0NAME=value\n",
                "Environment entry",
            ),
            (
                "[Service]\nExecStart=/bin/true\nEnvironment=NAME=bad\0value\n",
                "Environment entry",
            ),
        ];

        for (contents, expected) in cases {
            let error = parse("nul.service", contents).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }

        let valid = parse(
            "valid.service",
            "[Service]\nExecStart=/bin/true 'hello world'\nEnvironment=NAME=hello\n",
        );
        assert!(valid.is_ok());
    }

    #[test]
    fn semantic_validation_errors_include_the_source_path() {
        let environment_error = parse(
            "/units/environment.service",
            "[Service]\nExecStart=/bin/true\nEnvironment=9BAD=value\n",
        )
        .unwrap_err();
        assert!(
            environment_error
                .to_string()
                .contains("environment.service")
        );
        assert!(
            environment_error
                .to_string()
                .contains("invalid variable name")
        );

        let relationship_error = parse(
            "/units/relationship.service",
            "[Unit]\nBefore=relationship\n[Service]\nExecStart=/bin/true\n",
        )
        .unwrap_err();
        assert!(
            relationship_error
                .to_string()
                .contains("relationship.service")
        );
        assert!(relationship_error.to_string().contains("self-reference"));
    }

    #[test]
    fn rejects_semantic_validation_errors() {
        let cases = [
            (
                "[Service]\nExecStart=/bin/true\nEnvironment=9BAD=value\n",
                "invalid variable name",
            ),
            (
                "[Unit]\nRequires=database database\n[Service]\nExecStart=/bin/true\n",
                "duplicate",
            ),
            (
                "[Unit]\nBefore=self\n[Service]\nExecStart=/bin/true\n",
                "self-reference",
            ),
            (
                "[Service]\nExecStart=/bin/true\nRestartSec=1s\n",
                "restart_delay",
            ),
            (
                "[Service]\nExecStart=/bin/true\nRestartLimit=0\n",
                "restart_limit",
            ),
            (
                "[Unit]\nAfter=base cache\nBefore=logger base\n[Service]\nExecStart=/bin/true\n",
                "contradictory ordering",
            ),
        ];

        for (contents, expected) in cases {
            let error = parse("self.service", contents).unwrap_err();
            assert!(
                error.to_string().contains(expected),
                "expected '{expected}', got '{error}'"
            );
        }
    }

    #[test]
    fn parses_optional_environment_file_and_preserves_path() {
        let config = parse(
            "example.service",
            "[Service]\nExecStart=/bin/true\nEnvironmentFile=-/etc/example/environment\n",
        )
        .unwrap();

        assert_eq!(config.execution.environment_file.len(), 1);
        assert_eq!(
            config.execution.environment_file[0].path,
            PathBuf::from("/etc/example/environment")
        );
        assert!(config.execution.environment_file[0].optional);
    }

    #[test]
    fn rejects_bare_optional_environment_file_marker() {
        let error = parse(
            "example.service",
            "[Service]\nExecStart=/bin/true\nEnvironmentFile=-\n",
        )
        .unwrap_err();

        assert!(error.to_string().contains("missing path"));
    }

    #[test]
    fn rejects_relative_required_and_optional_environment_files() {
        for value in ["relative/env", "-relative/env"] {
            let contents = format!("[Service]\nExecStart=/bin/true\nEnvironmentFile={value}\n");
            let error = parse("example.service", &contents).unwrap_err();
            assert!(error.to_string().contains("path must be absolute"));
        }
    }
}
