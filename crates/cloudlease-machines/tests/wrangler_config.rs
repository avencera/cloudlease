//! The committed Worker config must parse, since a deploy that ships a config the code
//! refuses answers `503` on every route until the next deploy

use std::{collections::BTreeSet, fmt, path::Path, time::Duration};

use cloudlease_core::capacity::CapacityLimit;
use cloudlease_machines::{
    config::{MachinesConfig, ProviderClass},
    ids::{AppName, ClassName},
    money::MicroUsd,
};
use cloudlease_provider::gcp::{GcpDiskType, GcpProvisioningModel};
use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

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

/// Reads the committed `HOURLY_SPEND_CAP_CENTS`, the cap every unmarked class must fit
fn hourly_cap(vars: &Map<String, Value>) -> CapacityLimit {
    let cents = vars["HOURLY_SPEND_CAP_CENTS"]
        .as_str()
        .expect("HOURLY_SPEND_CAP_CENTS is a string")
        .parse::<u16>()
        .expect("HOURLY_SPEND_CAP_CENTS is whole cents");

    CapacityLimit::new(cents, u16::MAX).expect("a positive hourly cap")
}

#[test]
fn the_committed_machines_config_parses_and_offers_its_classes() {
    let vars = wrangler_vars();
    let raw = &vars["MACHINES_CONFIG"];

    let config = MachinesConfig::parse_with_vars(&raw.to_string(), hourly_cap(&vars), |name| {
        vars.get(name).map(Value::to_string)
    })
    .expect("MACHINES_CONFIG parses");

    assert_eq!(config.max_machines_per_run, 8);
    assert_eq!(config.hourly_spend_cap.get(), 1_600);
    assert_eq!(
        config.run_spend_cap,
        MicroUsd::parse_dollars("120.00").unwrap()
    );
    assert_eq!(config.max_run_lifetime, Duration::from_secs(12 * 3600));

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

/// Reads a list of patterns from `infra/aws-machines/terraform.tfvars.example`
fn tfvar_patterns(tfvars: &str, name: &str) -> Vec<String> {
    tfvar(tfvars, name)
        .as_array()
        .expect("a pattern list")
        .iter()
        .map(|pattern| pattern.as_str().expect("a pattern").to_owned())
        .collect()
}

/// An AWS class the launch policy refuses fails its launches with `UnauthorizedOperation`,
/// so every type a class expands to and its root volume must fit what `infra/aws-machines`
/// grants; the example tfvars hold the applied values
#[test]
fn every_committed_aws_class_fits_the_machines_stack_launch_policy() {
    let tfvars = repo_file("infra/aws-machines/terraform.tfvars.example");
    let allowed = tfvar_patterns(&tfvars, "allowed_instance_type_patterns");
    let denied = tfvar_patterns(&tfvars, "denied_instance_type_patterns");
    let matches_any = |patterns: &[String], instance_type: &str| {
        patterns
            .iter()
            .any(|pattern| iam_like(pattern.as_bytes(), instance_type.as_bytes()))
    };
    let max_root_gib = tfvar(&tfvars, "max_root_volume_gib").as_u64().expect("GiB");
    let max_iops = tfvar(&tfvars, "max_root_volume_iops")
        .as_u64()
        .expect("IOPS");
    let max_throughput = tfvar(&tfvars, "max_root_volume_throughput_mibps")
        .as_u64()
        .expect("MiB/s");

    let vars = wrangler_vars();
    let raw = &vars["MACHINES_CONFIG"];
    let config = MachinesConfig::parse_with_vars(&raw.to_string(), hourly_cap(&vars), |name| {
        vars.get(name).map(Value::to_string)
    })
    .expect("MACHINES_CONFIG parses");
    let mut checked = BTreeSet::new();
    for (app, allowed_classes) in raw["apps"].as_object().expect("apps") {
        let app = AppName::parse(app.as_str()).expect("app name");
        for class in allowed_classes["classes"].as_array().expect("classes") {
            let name = class.as_str().expect("class name");
            let class = config
                .class_for(&app, &ClassName::parse(name).expect("class"))
                .expect("a configured class");
            let ProviderClass::Aws(aws) = &class.provider else {
                continue;
            };
            if !checked.insert(name.to_owned()) {
                continue;
            }

            let pools = aws.pools.as_slice();
            let types: BTreeSet<&str> = pools
                .iter()
                .map(|pool| pool.instance_type.as_str())
                .collect();
            for instance_type in &types {
                assert!(
                    matches_any(&allowed, instance_type) && !matches_any(&denied, instance_type),
                    "{name}: the launch policy refuses {instance_type}"
                );
            }
            let root = aws.root_volume;
            assert!(
                u64::from(root.size_gib().get()) <= max_root_gib,
                "{name}: root above max_root_volume_gib"
            );
            if let Some(performance) = root.performance() {
                assert!(
                    u64::from(performance.iops()) <= max_iops,
                    "{name}: IOPS above max_root_volume_iops"
                );
                assert!(
                    u64::from(performance.throughput_mibps()) <= max_throughput,
                    "{name}: throughput above max_root_volume_throughput_mibps"
                );
            }
            println!(
                "{name}: {} pools of {} types, {} to {}",
                pools.len(),
                types.len(),
                pools.first().expect("a pool").instance_type.as_str(),
                pools.last().expect("a pool").instance_type.as_str(),
            );
        }
    }
    assert!(!checked.is_empty(), "the committed config has AWS classes");
    assert!(iam_like(b"c*.*", b"c6id.large"));
    assert!(!iam_like(b"c6id.*", b"c6in.large"));
    assert!(iam_like(b"m?id.*", b"m6id.2xlarge"));
    assert!(matches_any(&denied, "inf2.xlarge") && matches_any(&allowed, "inf2.xlarge"));
}

/// Overnight Rust builds need room on the root for a toolchain, the cargo registry and a
/// target dir, and a big x86 class must not hang on one family's Spot capacity: each falls
/// back across the current AMD and Intel compute and general purpose families
#[test]
fn committed_aws_classes_have_build_sized_roots_and_broad_x86_fallbacks() {
    const MIN_ROOT_GIB: u16 = 150;
    const FALLBACK_FAMILIES: [&str; 4] = ["c8a", "c7a", "c7i", "m7a"];

    let vars = wrangler_vars();
    let raw = &vars["MACHINES_CONFIG"];
    let config = MachinesConfig::parse_with_vars(&raw.to_string(), hourly_cap(&vars), |name| {
        vars.get(name).map(Value::to_string)
    })
    .expect("MACHINES_CONFIG parses");
    let homebased = AppName::parse("homebased").expect("app name");
    let class = |name: &str| {
        config
            .class_for(&homebased, &ClassName::parse(name).expect("class"))
            .unwrap_or_else(|_| panic!("homebased may use {name}"))
    };

    let mut aws = 0;
    for name in raw["apps"]["homebased"]["classes"]
        .as_array()
        .expect("classes")
        .iter()
        .map(|name| name.as_str().expect("class name"))
    {
        // aws-2c is a tiny/idle burstable class, not a build class, so it keeps a 50 GiB root
        if name == "aws-2c" {
            continue;
        }
        if let ProviderClass::Aws(class) = &class(name).provider {
            aws += 1;
            assert!(
                class.root_volume.size_gib().get() >= MIN_ROOT_GIB,
                "{name}: root under {MIN_ROOT_GIB} GiB"
            );
        }
    }
    assert!(aws > 0);

    for name in [
        "aws-16c",
        "aws-32c",
        "aws-64c",
        "aws-96c",
        "aws-16c-x86",
        "aws-32c-x86",
        "aws-64c-x86",
        "aws-96c-x86",
    ] {
        let ProviderClass::Aws(aws) = &class(name).provider else {
            panic!("{name} is an AWS class");
        };
        let families: BTreeSet<&str> = aws
            .pools
            .as_slice()
            .iter()
            .filter_map(|pool| pool.instance_type.as_str().split('.').next())
            .collect();
        for family in FALLBACK_FAMILIES {
            assert!(families.contains(family), "{name} offers no {family} pool");
        }
    }
}

#[test]
fn the_starter_gcp_example_parses_with_the_committed_config_and_fits_var_limits() {
    let example_jsonc = repo_file("apps/machines/wrangler.gcp.example.jsonc");
    let stripped = strip_comments(&example_jsonc);
    serde_json::from_str::<NoRepeatedKeys>(&stripped)
        .unwrap_or_else(|error| panic!("wrangler.gcp.example.jsonc: {error}"));
    let example: Value =
        serde_json::from_str(&stripped).expect("wrangler.gcp.example.jsonc parses");

    let gcp_classes = &example["MACHINES_CLASSES_GCP"];
    assert!(
        gcp_classes.to_string().len() <= VAR_SIZE_LIMIT,
        "MACHINES_CLASSES_GCP is {} bytes",
        gcp_classes.to_string().len()
    );

    let mut vars = wrangler_vars();
    vars.insert("MACHINES_CLASSES_GCP".to_owned(), gcp_classes.clone());
    let mut raw = vars["MACHINES_CONFIG"].clone();
    raw["gcp_launch"] = example["gcp_launch"].clone();
    let class_vars = raw["class_vars"].as_array_mut().expect("class_vars");
    if !class_vars
        .iter()
        .any(|item| item.as_str() == Some("MACHINES_CLASSES_GCP"))
    {
        class_vars.push(Value::String("MACHINES_CLASSES_GCP".to_owned()));
    }
    let homebased_classes = raw["apps"]["homebased"]["classes"]
        .as_array_mut()
        .expect("homebased classes");
    for name in gcp_classes.as_object().expect("gcp classes").keys() {
        if !homebased_classes
            .iter()
            .any(|item| item.as_str() == Some(name.as_str()))
        {
            homebased_classes.push(Value::String(name.clone()));
        }
    }

    let config = MachinesConfig::parse_with_vars(&raw.to_string(), hourly_cap(&vars), |name| {
        vars.get(name).map(Value::to_string)
    })
    .expect("merged GCP starter config parses");

    let launch = config.gcp_launch().expect("gcp_launch present");
    assert_eq!(
        launch.project.as_str(),
        example["GCP_PROJECT"].as_str().expect("GCP_PROJECT")
    );
    assert_eq!(
        launch.service_account_email.as_ref().map(|e| e.as_str()),
        example["GCP_SERVICE_ACCOUNT_EMAIL"].as_str()
    );

    let app = AppName::parse("homebased").expect("app");
    for name in [
        "gcp-n2-4c-spot",
        "gcp-e2-4c-od",
        "gcp-l4-spot",
        "gcp-l4-flex",
    ] {
        let class = config
            .class_for(&app, &ClassName::parse(name).expect("class"))
            .expect("starter GCP class");
        let ProviderClass::Gcp(gcp) = &class.provider else {
            panic!("{name} is not a GCP class");
        };
        if name.contains("l4") {
            assert!(
                gcp.source_image
                    .as_str()
                    .starts_with("projects/ubuntu-os-accelerator-images/global/images/family/"),
                "{name} must use a GPU driver image, got {}",
                gcp.source_image.as_str()
            );
        }
    }
}

/// GCP build, NVMe, and G4 GPU classes require Hyperdisk Balanced roots and gVNIC; C3D -lssd
/// shapes bundle fixed Local SSDs automatically and must not request extra scratch disks
#[test]
fn committed_gcp_build_nvme_and_gpu_classes_match_hardware_requirements() {
    let vars = wrangler_vars();
    let raw = &vars["MACHINES_CONFIG"];
    let config = MachinesConfig::parse_with_vars(&raw.to_string(), hourly_cap(&vars), |name| {
        vars.get(name).map(Value::to_string)
    })
    .expect("MACHINES_CONFIG parses");
    let homebased = AppName::parse("homebased").expect("app name");
    let gcp_class = |name: &str| {
        let class = config
            .class_for(&homebased, &ClassName::parse(name).expect("class"))
            .unwrap_or_else(|_| panic!("homebased may use {name}"));
        let ProviderClass::Gcp(gcp) = &class.provider else {
            panic!("{name} is not a GCP class");
        };
        (class, gcp)
    };

    for name in [
        "gcp-4c",
        "gcp-8c",
        "gcp-16c",
        "gcp-30c",
        "gcp-60c",
        "gcp-90c",
        "gcp-32c-n4d",
        "gcp-64c-n4d",
        "gcp-16c-nvme",
        "gcp-30c-nvme",
        "gcp-60c-nvme",
        "gcp-90c-nvme",
    ] {
        let (class, gcp) = gcp_class(name);
        assert_eq!(gcp.provisioning, GcpProvisioningModel::Spot, "{name}");
        assert!(
            matches!(gcp.boot_disk.disk_type(), GcpDiskType::HyperdiskBalanced(_)),
            "{name} needs hyperdisk-balanced"
        );
        assert!(gcp.boot_disk.size_gib() >= 200, "{name} root under 200 GiB");
        assert!(gcp.network.gvnic, "{name} needs gvnic");
        assert_eq!(
            gcp.local_ssd_count, 0,
            "{name} should not attach extra scratch disks"
        );
        assert!(
            gcp.zones.as_slice().len() >= 3,
            "{name} should span at least 3 zones"
        );
        assert_eq!(
            class.max_lifetime,
            Duration::from_secs(12 * 3600),
            "{name} overnight max_hours"
        );
    }

    // the runners use separate runs but share the hourly gate with the pool
    let cents = |name| u32::from(gcp_class(name).0.gate_units.get());
    let runners = 2 * cents("gcp-60c").max(cents("gcp-64c-n4d"));
    for name in ["gcp-60c", "gcp-90c", "gcp-64c-n4d"] {
        let pool = u32::from(config.max_machines_per_run) * cents(name);
        assert!(
            pool + runners <= u32::from(config.hourly_spend_cap.get()),
            "{name} pool and two runners must fit"
        );
    }

    let (rtx_class, rtx) = gcp_class("gcp-rtx6000-spot");
    assert_eq!(rtx.machine_type.as_str(), "g4-standard-48");
    assert_eq!(rtx.provisioning, GcpProvisioningModel::Spot);
    assert!(matches!(
        rtx.boot_disk.disk_type(),
        GcpDiskType::HyperdiskBalanced(_)
    ));
    assert_eq!(rtx.boot_disk.size_gib(), 400);
    assert!(rtx.network.gvnic);
    assert!(
        rtx.source_image
            .as_str()
            .starts_with("projects/deeplearning-platform-release/global/images/family/"),
        "gcp-rtx6000-spot must use a driver-bundled image, got {}",
        rtx.source_image.as_str()
    );
    assert!(
        rtx.zones.as_slice()[0].as_str().starts_with("us-east1-"),
        "gcp-rtx6000-spot should try cheaper us-east1 before us-central1"
    );
    assert_eq!(rtx_class.max_lifetime, Duration::from_secs(12 * 3600));
}

#[test]
fn github_runners_are_optional_and_spot_only() {
    use cloudlease_machines::github::{
        config::{GithubActionsConfig, is_spot},
        types::{GithubLogin, RunnerLabel},
    };
    use serde_json::json;
    let wrangler: Value =
        serde_json::from_str(&strip_comments(&repo_file("apps/machines/wrangler.jsonc"))).unwrap();
    assert!(
        wrangler["durable_objects"]["bindings"]
            .as_array()
            .unwrap()
            .contains(&json!({"name":"GITHUB_JOBS","class_name":"GithubJobs"}))
    );
    assert!(
        wrangler["migrations"]
            .as_array()
            .unwrap()
            .contains(&json!({"tag":"v3","new_sqlite_classes":["GithubJobs"]}))
    );
    let vars = wrangler_vars();
    assert!(!vars.contains_key("GITHUB_ACTIONS_CONFIG"));
    let raw = &vars["MACHINES_CONFIG"];
    assert!(raw.to_string().len() < VAR_SIZE_LIMIT);
    let machines = MachinesConfig::parse_with_vars(&raw.to_string(), hourly_cap(&vars), |name| {
        vars.get(name).map(Value::to_string)
    })
    .unwrap();
    let app = AppName::parse("github-actions").unwrap();
    for name in raw["apps"]["github-actions"]["classes"].as_array().unwrap() {
        let name = ClassName::parse(name.as_str().unwrap()).unwrap();
        let class = machines.class_for(&app, &name).unwrap();
        assert!(is_spot(class), "{name} must be Spot");
        assert!(
            matches!(class.provider, ProviderClass::Gcp(_)),
            "{name} must be GCP-only"
        );
    }
    let example: Value = serde_json::from_str(&strip_comments(&repo_file(
        "apps/machines/wrangler.github-actions.example.jsonc",
    )))
    .unwrap();
    let config = example["GITHUB_ACTIONS_CONFIG"].to_string();
    assert!(config.len() < VAR_SIZE_LIMIT);
    let github = GithubActionsConfig::parse(&config, &machines).unwrap();
    assert_eq!(github.app, app);
    assert_eq!(
        github.allowed_actors,
        BTreeSet::from([GithubLogin::parse("praveenperera").unwrap()])
    );
    assert_eq!(github.required_pr_label.as_deref(), Some("cloudlease-ci"));
    assert!(!github.allow_non_spot);
    assert_eq!(github.labels.len(), 4);
    assert_eq!(github.max_queue_wait_secs.get(), 3600);
    for (label, primary, fallbacks) in [
        ("cloudlease-8c", "gcp-8c", &[][..]),
        ("cloudlease-16c", "gcp-16c", &[][..]),
        ("cloudlease-30c", "gcp-30c", &["gcp-32c-n4d"][..]),
        ("cloudlease-60c", "gcp-60c", &["gcp-64c-n4d"][..]),
    ] {
        let route = github
            .labels
            .get(&RunnerLabel::parse(label).unwrap())
            .unwrap();
        assert_eq!(route.class.as_str(), primary);
        let actual_fallbacks: Vec<&str> = route
            .fallback_classes
            .iter()
            .map(ClassName::as_str)
            .collect();
        assert_eq!(actual_fallbacks, fallbacks);
        assert_eq!(
            example["GITHUB_ACTIONS_CONFIG"]["labels"][label]["prepare"]["toolchain"],
            "build-tools"
        );
    }
    for name in github
        .labels
        .values()
        .flat_map(|route| route.candidate_classes())
    {
        let class = machines.class_for(&app, name).unwrap();
        assert!(is_spot(class), "{name} must be Spot");
        assert!(
            matches!(class.provider, ProviderClass::Gcp(_)),
            "{name} must be GCP-only"
        );
    }
}
