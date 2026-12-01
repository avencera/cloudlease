//! The committed Worker config must parse, since a deploy that ships a config the code
//! refuses answers `503` on every route until the next deploy

use std::{collections::BTreeSet, fmt, path::Path};

use cloudlease_machines::{
    config::MachinesConfig,
    ids::{AppName, ClassName},
};
use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

/// Drops `//` and `/* */` comments outside strings, the only JSONC the file uses besides JSON
fn strip_comments(jsonc: &str) -> String {
    let mut out = String::with_capacity(jsonc.len());
    let mut chars = jsonc.chars().peekable();
    let mut in_string = false;

    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                '\\' => out.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }

        match (c, chars.peek()) {
            ('"', _) => {
                in_string = true;
                out.push(c);
            }
            ('/', Some('/')) => {
                for skipped in chars.by_ref() {
                    if skipped == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                chars.next();
                let mut previous = ' ';
                for skipped in chars.by_ref() {
                    if previous == '*' && skipped == '/' {
                        break;
                    }
                    previous = skipped;
                }
            }
            _ => out.push(c),
        }
    }

    out
}

/// Cloudflare's limit on one Worker variable, read as 5,000 bytes rather than 5 KiB to keep
/// a margin
const VAR_SIZE_LIMIT: usize = 5_000;

fn repo_file(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {path:?}: {error}"))
}

fn wrangler_vars() -> serde_json::Map<String, Value> {
    let jsonc = repo_file("apps/machines/wrangler.jsonc");
    let wrangler: Value = serde_json::from_str(&strip_comments(&jsonc)).expect("wrangler.jsonc");

    wrangler["vars"].as_object().expect("vars").clone()
}

/// JSON in which no object names a key twice; serde_json and Wrangler both keep the last
/// value silently, so a repeated class would replace the first without a word
struct NoRepeatedKeys;

impl<'de> Deserialize<'de> for NoRepeatedKeys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(NoRepeatedKeysVisitor)
    }
}

struct NoRepeatedKeysVisitor;

impl<'de> Visitor<'de> for NoRepeatedKeysVisitor {
    type Value = NoRepeatedKeys;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<NoRepeatedKeys, E> {
        Ok(NoRepeatedKeys)
    }

    fn visit_i64<E>(self, _: i64) -> Result<NoRepeatedKeys, E> {
        Ok(NoRepeatedKeys)
    }

    fn visit_u64<E>(self, _: u64) -> Result<NoRepeatedKeys, E> {
        Ok(NoRepeatedKeys)
    }

    fn visit_f64<E>(self, _: f64) -> Result<NoRepeatedKeys, E> {
        Ok(NoRepeatedKeys)
    }

    fn visit_str<E>(self, _: &str) -> Result<NoRepeatedKeys, E> {
        Ok(NoRepeatedKeys)
    }

    fn visit_unit<E>(self) -> Result<NoRepeatedKeys, E> {
        Ok(NoRepeatedKeys)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<NoRepeatedKeys, A::Error> {
        while seq.next_element::<NoRepeatedKeys>()?.is_some() {}
        Ok(NoRepeatedKeys)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<NoRepeatedKeys, A::Error> {
        let mut keys = BTreeSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key.clone()) {
                return Err(A::Error::custom(format!("{key} is named twice")));
            }
            map.next_value::<NoRepeatedKeys>()?;
        }
        Ok(NoRepeatedKeys)
    }
}

/// Matches an IAM `StringLike` pattern, where `*` is any run of characters and `?` any one
fn iam_like(pattern: &[u8], value: &[u8]) -> bool {
    match (pattern.split_first(), value.split_first()) {
        (None, _) => value.is_empty(),
        (Some((b'*', rest)), _) => {
            iam_like(rest, value) || (!value.is_empty() && iam_like(pattern, &value[1..]))
        }
        (Some((&p, rest)), Some((&v, tail))) => (p == b'?' || p == v) && iam_like(rest, tail),
        (Some(_), None) => false,
    }
}

/// Reads one `name = value` line of `infra/aws-machines/terraform.tfvars.example` as JSON
fn tfvar(tfvars: &str, name: &str) -> Value {
    let line = tfvars
        .lines()
        .find(|line| line.split('=').next().is_some_and(|key| key.trim() == name))
        .unwrap_or_else(|| panic!("terraform.tfvars.example sets {name}"));
    let value = line.split_once('=').expect("name = value").1.trim();

    serde_json::from_str(value).unwrap_or_else(|error| panic!("{name}: {error}"))
}

#[test]
fn the_committed_machines_config_parses_and_offers_its_classes() {
    let vars = wrangler_vars();
    let raw = &vars["MACHINES_CONFIG"];

    let config = MachinesConfig::parse_with_vars(&raw.to_string(), |name| {
        vars.get(name).map(Value::to_string)
    })
    .expect("MACHINES_CONFIG parses");

    let apps = raw["apps"].as_object().expect("MACHINES_CONFIG.apps");
    assert!(!apps.is_empty());
    for (app, allowed) in apps {
        let app = AppName::parse(app.as_str()).expect("app name");
        let classes = allowed["classes"].as_array().expect("an app's classes");
        assert!(!classes.is_empty());

        for class in classes {
            let class = ClassName::parse(class.as_str().expect("class name")).expect("class");
            assert!(config.class_for(&app, &class).is_ok(), "{class:?}");
        }
    }
}

#[test]
fn the_committed_config_names_no_key_twice_in_one_object() {
    let jsonc = repo_file("apps/machines/wrangler.jsonc");
    serde_json::from_str::<NoRepeatedKeys>(&strip_comments(&jsonc))
        .unwrap_or_else(|error| panic!("wrangler.jsonc: {error}"));

    let repeated = r#"{"vars": {"classes": {"aws-c6id-l": {}, "aws-c6id-l": {}}}}"#;
    let error = serde_json::from_str::<NoRepeatedKeys>(repeated)
        .err()
        .expect("a repeated class is refused");
    assert!(error.to_string().contains("aws-c6id-l is named twice"));
}

#[test]
fn every_committed_json_var_fits_cloudflares_variable_limit() {
    for (name, value) in wrangler_vars() {
        // wrangler uploads a JSON var as compact JSON
        let size = value.to_string().len();
        assert!(size <= VAR_SIZE_LIMIT, "{name} is {size} bytes");
    }
}

/// An AWS class the launch policy refuses fails every launch with `UnauthorizedOperation`,
/// so its types and root volume must fit what `infra/aws-machines` grants; the example
/// tfvars hold the applied values
#[test]
fn every_committed_aws_class_fits_the_machines_stack_launch_policy() {
    let tfvars = repo_file("infra/aws-machines/terraform.tfvars.example");
    let patterns = tfvar(&tfvars, "allowed_instance_type_patterns");
    let patterns: Vec<&str> = patterns
        .as_array()
        .expect("a pattern list")
        .iter()
        .map(|pattern| pattern.as_str().expect("a pattern"))
        .collect();
    let max_root_gib = tfvar(&tfvars, "max_root_volume_gib").as_u64().expect("GiB");
    let max_iops = tfvar(&tfvars, "max_root_volume_iops")
        .as_u64()
        .expect("IOPS");
    let max_throughput = tfvar(&tfvars, "max_root_volume_throughput_mibps")
        .as_u64()
        .expect("MiB/s");

    let vars = wrangler_vars();
    let class_sources = std::iter::once(&vars["MACHINES_CONFIG"]["classes"]).chain(
        vars["MACHINES_CONFIG"]["class_vars"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|name| &vars[name.as_str().expect("a var name")]),
    );
    let mut checked = 0;
    for classes in class_sources {
        for (name, class) in classes.as_object().expect("classes") {
            if class["provider"] != "aws" {
                continue;
            }
            for instance_type in class["instance_types"].as_array().expect("types") {
                let instance_type = instance_type.as_str().expect("a type");
                assert!(
                    patterns
                        .iter()
                        .any(|pattern| iam_like(pattern.as_bytes(), instance_type.as_bytes())),
                    "{name}: {instance_type} matches no allowed_instance_type_patterns"
                );
            }
            let root_gib = class["root_volume_gib"].as_u64().expect("GiB");
            assert!(
                root_gib <= max_root_gib,
                "{name}: root above max_root_volume_gib"
            );
            let iops = class["root_volume_iops"].as_u64().unwrap_or(0);
            assert!(iops <= max_iops, "{name}: IOPS above max_root_volume_iops");
            let throughput = class["root_volume_throughput_mibps"].as_u64().unwrap_or(0);
            assert!(
                throughput <= max_throughput,
                "{name}: throughput above max_root_volume_throughput_mibps"
            );
            checked += 1;
        }
    }
    assert!(checked > 0, "the committed config has AWS classes");
    assert!(iam_like(b"c6id.*", b"c6id.large"));
    assert!(!iam_like(b"c6id.*", b"c6in.large"));
    assert!(iam_like(b"m?id.*", b"m6id.2xlarge"));
}
