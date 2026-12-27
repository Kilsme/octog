// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Parser of the supervisor configuration document (RFC 0269 §4b).
//!
//! The layer performs no IO: it turns the document text into the pairs
//! [crate::domain::decision::SupervisorConfig::from_pairs] consumes, and every failure names a
//! key or a section only, never a configured value (RFC 0269 §9).

use crate::contracts::ConfigError;
/// Parses the `supervisor` configuration document into the pairs
/// [`crate::domain::decision::SupervisorConfig::from_pairs`] consumes.
///
/// The document is strict YAML (RFC 0269 §4b): a mapping with exactly one `supervisor` key whose
/// value is a mapping of scalars, plus an optional `probe` mapping whose keys become
/// `probe.<key>`. Every other shape is a `ConfigError` that names a key or a section only, never
/// a value; the YAML parser's own message is never surfaced because it can echo the document.
pub fn parse_config_yaml(text: &str) -> Result<Vec<(String, String)>, ConfigError> {
    let document = yaml_serde::from_str::<yaml_serde::Value>(text).map_err(|error| {
        // A duplicated key is rejected by the parser before any pair exists, so the offending
        // key is not available here; the reason stays static and names no value.
        let reason = if error.to_string().contains("duplicate entry") {
            "a key is duplicated"
        } else {
            "not a valid YAML document"
        };
        ConfigError::Invalid {
            key: "config".to_owned(),
            reason,
        }
    })?;
    let yaml_serde::Value::Mapping(root) = document else {
        return Err(ConfigError::Invalid {
            key: "config".to_owned(),
            reason: "the document must be a mapping",
        });
    };

    let mut pairs = Vec::new();
    for (name, section) in root {
        let yaml_serde::Value::String(name) = name else {
            return Err(ConfigError::UnknownKey {
                key: "Redacted".to_owned(),
            });
        };
        if name != "supervisor" {
            // A section name is free text: only a key-shaped name is echoed, anything else (a
            // path, an assignment) is reported as redacted (RFC 0269 §9).
            return Err(ConfigError::UnknownKey {
                key: key_or_redacted(&name),
            });
        }
        let yaml_serde::Value::Mapping(section) = section else {
            return Err(ConfigError::Invalid {
                key: "supervisor".to_owned(),
                reason: "must be a mapping",
            });
        };
        for (key, value) in section {
            let key = key_name(&key)?;
            if key == "probe" {
                let yaml_serde::Value::Mapping(probe) = value else {
                    return Err(ConfigError::Invalid {
                        key: "probe".to_owned(),
                        reason: "must be a mapping",
                    });
                };
                for (key, value) in probe {
                    let key = key_name(&key)?;
                    let key = format!("probe.{key}");
                    pairs.push((key.clone(), scalar_text(&key, &value)?));
                }
                continue;
            }
            pairs.push((key.clone(), scalar_text(&key, &value)?));
        }
    }
    Ok(pairs)
}

/// The key of a mapping entry, or a `ConfigError` that never echoes a non-key-shaped name.
fn key_name(key: &yaml_serde::Value) -> Result<String, ConfigError> {
    match key {
        yaml_serde::Value::String(name) if is_key_name(name) => Ok(name.to_owned()),
        yaml_serde::Value::String(name) => Err(ConfigError::UnknownKey {
            key: key_or_redacted(name),
        }),
        _ => Err(ConfigError::UnknownKey {
            key: "Redacted".to_owned(),
        }),
    }
}

/// The text of a scalar value; a mapping, a sequence, a tag or an absent value is rejected
/// without echoing anything.
fn scalar_text(key: &str, value: &yaml_serde::Value) -> Result<String, ConfigError> {
    let string_key = matches!(
        key,
        "managed_root" | "checkout" | "child_command" | "child_env" | "bind" | "rebuild_command"
    );
    let integer_key = matches!(
        key,
        "rebuild_timeout_millis"
            | "probe.deadline_millis"
            | "probe.interval_millis"
            | "probe.request_timeout_millis"
    );
    match value {
        yaml_serde::Value::String(text) if !integer_key => Ok(text.clone()),
        yaml_serde::Value::Number(number)
            if integer_key && number.to_string().parse::<u64>().is_ok() =>
        {
            Ok(number.to_string())
        }
        yaml_serde::Value::Number(number) if !string_key && !integer_key => Ok(number.to_string()),
        yaml_serde::Value::Bool(flag) if !string_key && !integer_key => Ok(flag.to_string()),
        yaml_serde::Value::Null => Err(ConfigError::Invalid {
            key: key.to_owned(),
            reason: "must have a value",
        }),
        yaml_serde::Value::String(_)
        | yaml_serde::Value::Number(_)
        | yaml_serde::Value::Bool(_)
            if string_key || integer_key =>
        {
            Err(ConfigError::Invalid {
                key: key.to_owned(),
                reason: if string_key {
                    "must be a string"
                } else {
                    "must be an integer"
                },
            })
        }
        _ => Err(ConfigError::Invalid {
            key: key.to_owned(),
            reason: "must be a scalar value",
        }),
    }
}

/// Key names are `[A-Za-z0-9_.]`; a line that is not one is reported as a redacted key.
fn is_key_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'.')
}

fn key_or_redacted(value: &str) -> String {
    if is_key_name(value) && value.len() <= 64 {
        value.to_owned()
    } else {
        "Redacted".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(text: &str) -> Vec<(String, String)> {
        parse_config_yaml(text).expect("document parses")
    }

    #[test]
    fn a_supervisor_mapping_becomes_dotted_pairs() {
        let parsed = pairs(concat!(
            "supervisor:\n",
            "  managed_root: 'D:\\octog'\n",
            "  checkout: D:/octog/src\n",
            "  child_command: 'octog.exe --flag'\n",
            "  bind: 127.0.0.1:8080\n",
            "  rebuild_timeout_millis: 1800000\n",
            "  probe:\n",
            "    deadline_millis: 60000\n",
            "    interval_millis: 500\n",
            "    request_timeout_millis: 2000\n",
        ));
        assert_eq!(
            parsed,
            vec![
                ("managed_root".to_owned(), "D:\\octog".to_owned()),
                ("checkout".to_owned(), "D:/octog/src".to_owned()),
                ("child_command".to_owned(), "octog.exe --flag".to_owned()),
                ("bind".to_owned(), "127.0.0.1:8080".to_owned()),
                ("rebuild_timeout_millis".to_owned(), "1800000".to_owned()),
                ("probe.deadline_millis".to_owned(), "60000".to_owned()),
                ("probe.interval_millis".to_owned(), "500".to_owned()),
                ("probe.request_timeout_millis".to_owned(), "2000".to_owned()),
            ]
        );
    }

    #[test]
    fn an_unknown_section_is_redacted_unless_it_is_key_shaped() {
        assert_eq!(
            parse_config_yaml("'/private/config': {}\n"),
            Err(ConfigError::UnknownKey {
                key: "Redacted".to_owned()
            })
        );
        assert_eq!(
            parse_config_yaml("evolution:\n  skills_dir: skills\n"),
            Err(ConfigError::UnknownKey {
                key: "evolution".to_owned()
            })
        );
    }

    #[test]
    fn a_non_mapping_document_or_section_is_rejected_without_echoing_it() {
        for text in [
            "- /private/value\n",
            "supervisor: /private/value\n",
            "supervisor:\n  probe: /private/value\n",
        ] {
            let error = parse_config_yaml(text).expect_err("rejected");
            assert!(matches!(error, ConfigError::Invalid { .. }), "{error:?}");
            assert!(
                !error.to_string().contains("/private"),
                "the value must not be echoed: {error}"
            );
        }
    }

    #[test]
    fn a_non_scalar_value_is_rejected_and_names_its_key() {
        assert_eq!(
            parse_config_yaml("supervisor:\n  child_env:\n    - PATH\n"),
            Err(ConfigError::Invalid {
                key: "child_env".to_owned(),
                reason: "must be a scalar value",
            })
        );
        assert_eq!(
            parse_config_yaml("supervisor:\n  bind:\n"),
            Err(ConfigError::Invalid {
                key: "bind".to_owned(),
                reason: "must have a value",
            })
        );
    }

    #[test]
    fn a_syntax_error_or_a_duplicated_key_never_echoes_the_document() {
        for text in [
            "supervisor:\n  managed_root: 'unterminated\n",
            "supervisor:\n  bind: 127.0.0.1:8080\n  bind: 127.0.0.1:9090\n",
        ] {
            let error = parse_config_yaml(text).expect_err("rejected");
            assert!(
                matches!(&error, ConfigError::Invalid { key, .. } if key == "config"),
                "{error:?}"
            );
            assert!(!error.to_string().contains("unterminated"), "{error}");
            assert!(!error.to_string().contains("9090"), "{error}");
        }
    }

    #[test]
    fn a_non_key_shaped_key_inside_supervisor_is_redacted() {
        assert_eq!(
            parse_config_yaml("supervisor:\n  '/private/key': value\n"),
            Err(ConfigError::UnknownKey {
                key: "Redacted".to_owned()
            })
        );
    }

    #[test]
    fn tagged_mapping_keys_are_rejected_without_echoing_the_tag() {
        for text in [
            "!secret supervisor:\n  managed_root: D:/octog\n",
            "supervisor:\n  !secret managed_root: D:/octog\n",
            concat!(
                "!first supervisor:\n  managed_root: D:/octog\n",
                "!second supervisor:\n  checkout: D:/octog/src\n",
            ),
        ] {
            let error = parse_config_yaml(text).expect_err("tagged keys must be rejected");
            assert_eq!(
                error,
                ConfigError::UnknownKey {
                    key: "Redacted".to_owned()
                }
            );
            assert!(!error.to_string().contains("secret"), "{error}");
            assert!(!error.to_string().contains("first"), "{error}");
            assert!(!error.to_string().contains("second"), "{error}");
        }
    }

    #[test]
    fn scalar_values_use_the_type_required_by_their_key() {
        for value in ["true", "123"] {
            assert_eq!(
                parse_config_yaml(&format!("supervisor:\n  child_command: {value}\n")),
                Err(ConfigError::Invalid {
                    key: "child_command".to_owned(),
                    reason: "must be a string",
                })
            );
        }
        for value in ["'1800000'", "true", "1.5"] {
            assert_eq!(
                parse_config_yaml(&format!("supervisor:\n  rebuild_timeout_millis: {value}\n")),
                Err(ConfigError::Invalid {
                    key: "rebuild_timeout_millis".to_owned(),
                    reason: "must be an integer",
                })
            );
        }
    }
}
