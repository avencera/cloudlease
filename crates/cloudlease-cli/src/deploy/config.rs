//! The parts of a `wrangler.jsonc` the deploy check compares: the Worker's name, its
//! compatibility date and its vars

use jsonc_parser::{CollectOptions, ParseOptions, parse_to_ast};

use crate::deploy::json::{JsObject, JsValue};

/// The parse options for JSONC as Wrangler and deploy.sh read it: JSON plus comments and
/// trailing commas, and none of jsonc-parser's JSON5 extras, which `JSON.parse` refuses
pub fn strict_jsonc() -> ParseOptions {
    ParseOptions {
        allow_comments: true,
        allow_trailing_commas: true,
        allow_loose_object_property_names: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
        allow_bare_decimal_point_numbers: false,
        allow_non_finite_numbers: false,
        allow_extended_string_escapes: false,
    }
}

/// What a config holds for the deploy check
#[derive(Debug, Clone, PartialEq)]
pub struct WranglerConfig {
    /// The Worker's name
    pub name: String,
    /// The compatibility date, when set to a non-empty string
    pub compatibility_date: Option<String>,
    /// The vars, in the config's order
    pub vars: JsObject,
}

/// Why a config cannot be checked
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// The text is not JSONC, or a field the check reads has the wrong type
    Syntax(String),
    /// It has no string `name` or no `vars` object
    NoWorkerOrVars,
}

/// Parses a config's text
pub fn parse_config(text: &str) -> Result<WranglerConfig, ConfigError> {
    let parsed = parse_to_ast(text, &CollectOptions::default(), &strict_jsonc())
        .map_err(|error| ConfigError::Syntax(error.to_string()))?;
    // JSON.parse refuses text holding no value, comments alone included
    let root = parsed
        .value
        .ok_or_else(|| ConfigError::Syntax("Unexpected end of input".to_owned()))?;
    let JsValue::Object(mut config) = JsValue::from_jsonc(root).map_err(ConfigError::Syntax)?
    else {
        return Err(ConfigError::NoWorkerOrVars);
    };
    let Some(JsValue::String(name)) = config.take("name") else {
        return Err(ConfigError::NoWorkerOrVars);
    };
    // an array passed deploy.sh's typeof check, but Wrangler reads vars only as an object
    let Some(JsValue::Object(vars)) = config.take("vars") else {
        return Err(ConfigError::NoWorkerOrVars);
    };
    let compatibility_date = match config.take("compatibility_date") {
        None | Some(JsValue::Null) => None,
        Some(JsValue::String(date)) if date.is_empty() => None,
        Some(JsValue::String(date)) => Some(date),
        Some(_) => {
            return Err(ConfigError::Syntax(
                "compatibility_date must be a string".to_owned(),
            ));
        }
    };
    Ok(WranglerConfig {
        name,
        compatibility_date,
        vars,
    })
}

#[cfg(test)]
mod tests {
    use super::{ConfigError, parse_config};
    use crate::deploy::json::JsValue;

    #[test]
    fn jsonc_comments_and_trailing_commas_parse() {
        let config = parse_config(
            r#"{
  // the machines Worker
  "name": "cloudlease-machines",
  "compatibility_date": "2026-08-06",
  "vars": {
    "A": "clm", /* a block comment */
    "B": { "note": "// not a comment, }", "n": 3, },
  },
}"#,
        )
        .unwrap();
        assert_eq!(config.name, "cloudlease-machines");
        assert_eq!(config.compatibility_date.as_deref(), Some("2026-08-06"));
        let names: Vec<&str> = config.vars.iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["A", "B"]);
        let note = config
            .vars
            .get("B")
            .and_then(JsValue::as_object)
            .unwrap()
            .get("note");
        assert_eq!(note, Some(&JsValue::String("// not a comment, }".into())));
    }

    #[test]
    fn json5_extras_are_refused() {
        for extra in [
            r#"{ name: "w", "vars": {} }"#,
            r#"{ 'name': "w", "vars": {} }"#,
            r#"{ "name": "w", "vars": { "A": 0x10 } }"#,
            r#"{ "name": "w", "vars": { "A": +1 } }"#,
            r#"{ "name": "w", "vars": { "A": .5 } }"#,
            r#"{ "name": "w", "vars": { "A": 5. } }"#,
            r#"{ "name": "w", "vars": { "A": Infinity } }"#,
            r#"{ "name": "w", "vars": { "A": NaN } }"#,
            r#"{ "name": "w" "vars": {} }"#,
            r#"{ "name": "w", "vars": { "A": "\x41" } }"#,
            r#"{ "name": "w", "vars": { "A": "\v" } }"#,
        ] {
            assert!(
                matches!(parse_config(extra), Err(ConfigError::Syntax(_))),
                "{extra}"
            );
        }
    }

    #[test]
    fn broken_or_empty_text_does_not_parse() {
        for broken in [
            r#"{ "name": "cloudlease-machines", "vars": { "#,
            "",
            "  // only a comment\n",
            "{} {}",
        ] {
            assert!(
                matches!(parse_config(broken), Err(ConfigError::Syntax(_))),
                "{broken:?}"
            );
        }
    }

    #[test]
    fn a_config_needs_a_string_name_and_a_vars_object() {
        for shape in [
            r#"{ "vars": {} }"#,
            r#"{ "name": 3, "vars": {} }"#,
            r#"{ "name": "w" }"#,
            r#"{ "name": "w", "vars": null }"#,
            r#"{ "name": "w", "vars": [] }"#,
            r#"{ "name": "w", "vars": "x" }"#,
            "null",
            "[]",
        ] {
            assert_eq!(
                parse_config(shape),
                Err(ConfigError::NoWorkerOrVars),
                "{shape}"
            );
        }
        let empty =
            parse_config(r#"{ "name": "", "vars": {}, "compatibility_date": "" }"#).unwrap();
        assert_eq!(empty.name, "");
        assert!(empty.vars.is_empty());
        assert_eq!(empty.compatibility_date, None);
        assert!(matches!(
            parse_config(r#"{ "name": "w", "vars": {}, "compatibility_date": 3 }"#),
            Err(ConfigError::Syntax(_))
        ));
    }
}
