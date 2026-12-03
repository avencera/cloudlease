//! Compares a deployed version, as `wrangler versions view --json` prints it, with a config

use crate::deploy::config::WranglerConfig;
use crate::deploy::json::{JsValue, js_display};

/// The fields of a deployed version the check reads
#[derive(Debug, Clone, PartialEq)]
pub struct DeployedVersion {
    /// The version's ID
    pub id: String,
    /// The `plain_text` and `json` bindings by name, in binding order; a binding without a
    /// value holds `None`, which matches nothing
    pub vars: Vec<(String, Option<JsValue>)>,
    /// `resources.script_runtime.compatibility_date`
    pub compatibility_date: Option<JsValue>,
}

/// Why the Wrangler output is not a version
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotAVersion(pub String);

fn field<'a>(value: Option<&'a JsValue>, key: &str) -> Option<&'a JsValue> {
    value?.as_object()?.get(key)
}

impl DeployedVersion {
    /// Reads a version from Wrangler's JSON: an object with a string `id` and a `resources`
    /// object, so an empty answer never passes for a version without vars; the fields under
    /// `resources` read as absent when missing
    pub fn parse(text: &str) -> Result<Self, NotAVersion> {
        let deployed = JsValue::parse_json(text).map_err(NotAVersion)?;
        let Some(JsValue::String(id)) = field(Some(&deployed), "id") else {
            return Err(NotAVersion("it has no string id".to_owned()));
        };
        let resources = match field(Some(&deployed), "resources") {
            Some(resources @ JsValue::Object(_)) => Some(resources),
            _ => return Err(NotAVersion("it has no resources object".to_owned())),
        };
        let bindings = match field(resources, "bindings") {
            None | Some(JsValue::Null) => &[][..],
            Some(JsValue::Array(bindings)) => bindings.as_slice(),
            Some(_) => return Err(NotAVersion("resources.bindings is not a list".to_owned())),
        };
        let mut vars: Vec<(String, Option<JsValue>)> = Vec::new();
        for binding in bindings {
            let value_key = match field(Some(binding), "type") {
                Some(JsValue::String(kind)) if kind == "plain_text" => "text",
                Some(JsValue::String(kind)) if kind == "json" => "json",
                _ => continue,
            };
            let Some(JsValue::String(name)) = field(Some(binding), "name") else {
                return Err(NotAVersion(format!(
                    "a {value_key} binding has no string name"
                )));
            };
            let value = field(Some(binding), value_key).cloned();
            // a later binding of the same name replaces an earlier one, as `live[name] =` did
            match vars.iter_mut().find(|(existing, _)| existing == name) {
                Some((_, slot)) => *slot = value,
                None => vars.push((name.clone(), value)),
            }
        }
        Ok(Self {
            id: id.clone(),
            vars,
            compatibility_date: field(field(resources, "script_runtime"), "compatibility_date")
                .cloned(),
        })
    }

    /// Every way this version differs from `config`, in this order: config vars missing
    /// or different, deployed vars the config lacks, then the compatibility date
    pub fn problems(&self, config: &WranglerConfig) -> Vec<String> {
        let live = |name: &str| {
            self.vars
                .iter()
                .find(|(existing, _)| existing == name)
                .map(|(_, value)| value)
        };
        let mut problems = Vec::new();
        for (name, intended) in config.vars.iter() {
            match live(name) {
                None => problems.push(format!("{name} is missing")),
                Some(value)
                    if !value
                        .as_ref()
                        .is_some_and(|value| value.same_json(intended)) =>
                {
                    problems.push(format!("{name} differs"));
                }
                Some(_) => {}
            }
        }
        for (name, _) in &self.vars {
            if config.vars.get(name).is_none() {
                problems.push(format!("{name} is deployed but not in the config"));
            }
        }
        if let Some(intended) = &config.compatibility_date {
            let matches =
                matches!(&self.compatibility_date, Some(JsValue::String(date)) if date == intended);
            if !matches {
                problems.push(format!(
                    "compatibility_date is {}, not {intended}",
                    js_display(self.compatibility_date.as_ref())
                ));
            }
        }
        problems
    }
}

#[cfg(test)]
mod tests {
    use super::DeployedVersion;
    use crate::deploy::config::parse_config;

    #[test]
    fn problems_come_in_deploy_sh_order() {
        let config = parse_config(
            r#"{ "name": "w", "compatibility_date": "2026-08-06",
                 "vars": { "A": "1", "B": { "x": 3 }, "C": "c" } }"#,
        )
        .unwrap();
        let deployed = DeployedVersion::parse(
            r#"{ "id": "v1", "resources": {
                 "script_runtime": { "compatibility_date": "2026-01-01" },
                 "bindings": [
                   { "type": "plain_text", "name": "A", "text": "2" },
                   { "type": "json", "name": "B", "json": { "x": 3.0 } },
                   { "type": "secret_text", "name": "S" },
                   { "type": "plain_text", "name": "D", "text": "d" }
                 ] } }"#,
        )
        .unwrap();
        assert_eq!(deployed.id, "v1");
        assert_eq!(
            deployed.problems(&config),
            [
                "A differs",
                "C is missing",
                "D is deployed but not in the config",
                "compatibility_date is 2026-01-01, not 2026-08-06",
            ]
        );
    }

    #[test]
    fn missing_fields_read_as_undefined() {
        let config =
            parse_config(r#"{ "name": "w", "compatibility_date": "2026-08-06", "vars": {} }"#)
                .unwrap();
        let deployed = DeployedVersion::parse(r#"{ "id": "v", "resources": {} }"#).unwrap();
        assert_eq!(deployed.id, "v");
        assert_eq!(
            deployed.problems(&config),
            ["compatibility_date is undefined, not 2026-08-06"]
        );
        let no_text = DeployedVersion::parse(
            r#"{ "id": "v", "resources": { "bindings": [ { "type": "plain_text", "name": "A" } ] } }"#,
        )
        .unwrap();
        let config = parse_config(r#"{ "name": "w", "vars": { "A": "" } }"#).unwrap();
        assert_eq!(no_text.problems(&config), ["A differs"]);
    }

    #[test]
    fn output_that_is_not_a_version_is_refused() {
        for bad in [
            "not json",
            "{}",
            "[]",
            r#"{ "id": "v" }"#,
            r#"{ "id": 3, "resources": {} }"#,
            r#"{ "id": "v", "resources": [] }"#,
            r#"{ "id": "v", "resources": { "bindings": 3 } }"#,
            r#"{ "id": "v", "resources": {}, }"#,
        ] {
            assert!(DeployedVersion::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(
            DeployedVersion::parse("{}").unwrap_err().0,
            "it has no string id"
        );
    }
}
