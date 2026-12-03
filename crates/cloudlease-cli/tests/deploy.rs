//! `cloudlease deploy` against a fake Wrangler: it refuses every file that would shadow
//! wrangler.jsonc, deploys with that file named explicitly, passes Wrangler only a message and
//! tag, and fails when the version Cloudflare serves does not carry the file's vars. Touches no
//! Cloudflare account

use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

use tempfile::TempDir;

const VERSION: &str = "3bba3163-0000-4000-8000-000000000001";

const CONFIG: &str = r#"{
  // the machines Worker
  "name": "cloudlease-machines",
  "compatibility_date": "2026-08-06",
  "vars": {
    "CLOUDLEASE_TAG_PREFIX": "clm", /* a block comment */
    "HOURLY_SPEND_CAP_CENTS": "550",
    "MACHINES_CONFIG": { "api_base": "https://machines.test", "max_run_hours": 3, "note": "// not a comment, }", },
  },
}
"#;

// answers deploy with a version ID (or $FAKE_DEPLOY_OUTPUT) and `versions view` with
// $FAKE_VERSION, logging each call's words, and the variables that pick a Wrangler environment
// or Worker name to $FAKE_ENV_LOG when that is set
const FAKE_WRANGLER: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" >>"$FAKE_LOG"
if [[ -n ${FAKE_ENV_LOG:-} ]]; then
	printf '%s CLOUDFLARE_ENV=%s WRANGLER_CI_OVERRIDE_NAME=%s\n' "$1" "${CLOUDFLARE_ENV-unset}" "${WRANGLER_CI_OVERRIDE_NAME-unset}" >>"$FAKE_ENV_LOG"
fi
case $1 in
deploy)
	if [[ -n ${FAKE_DEPLOY_OUTPUT:-} ]]; then printf '%s\n' "$FAKE_DEPLOY_OUTPUT"; else
		echo "Uploaded cloudlease-machines"; echo "Current Version ID: 3bba3163-0000-4000-8000-000000000001" >&2; fi
	exit "${FAKE_DEPLOY_EXIT:-0}" ;;
versions) cat "$FAKE_VERSION"; exit "${FAKE_VIEW_EXIT:-0}" ;;
*) echo "fake wrangler: unsupported: $*" >&2; exit 2 ;;
esac
"#;

/// The fake Wrangler, installed once per test process
///
/// A script written by one test thread while another forks stays open for writing in the
/// forked child until it execs, and exec of a file open for writing fails with ETXTBSY. So the
/// script is written under a unique name, closed, and renamed into place before any test runs
/// a command
fn fake_wrangler() -> &'static Path {
    static WRANGLER: OnceLock<PathBuf> = OnceLock::new();
    WRANGLER.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("deploy-fakes");
        fs::create_dir_all(&dir).unwrap();
        let staged = tempfile::Builder::new()
            .tempfile_in(&dir)
            .unwrap()
            .into_temp_path();
        fs::write(&staged, FAKE_WRANGLER).unwrap();
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).unwrap();
        let wrangler = dir.join("wrangler");
        staged.persist(&wrangler).unwrap();
        wrangler
    })
}

struct Fixture {
    temp: TempDir,
}

impl Fixture {
    fn new() -> Self {
        fake_wrangler();
        let fixture = Self {
            temp: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(fixture.dir()).unwrap();
        fs::write(fixture.dir().join("wrangler.jsonc"), CONFIG).unwrap();
        fixture.version("\"550\"", "3");
        fixture
    }

    fn wrangler(&self) -> PathBuf {
        fake_wrangler().to_owned()
    }

    fn dir(&self) -> PathBuf {
        self.temp.path().join("deploy")
    }

    fn dir_arg(&self) -> String {
        self.dir().to_str().unwrap().to_owned()
    }

    fn config(&self) -> String {
        format!("{}/wrangler.jsonc", self.dir_arg())
    }

    /// Writes the deployed version, with shuffled keys and a secret the check ignores
    fn version(&self, cap: &str, hours: &str) {
        self.raw_version(&format!(
            r#"{{
  "id": "{VERSION}",
  "resources": {{
    "script_runtime": {{ "compatibility_date": "2026-08-06" }},
    "bindings": [
      {{ "type": "plain_text", "name": "CLOUDLEASE_TAG_PREFIX", "text": "clm" }},
      {{ "type": "plain_text", "name": "HOURLY_SPEND_CAP_CENTS", "text": {cap} }},
      {{ "type": "secret_text", "name": "CLIENT_TOKENS" }},
      {{ "type": "json", "name": "MACHINES_CONFIG", "json": {{ "note": "// not a comment, }}", "max_run_hours": {hours}, "api_base": "https://machines.test" }} }}
    ]
  }}
}}"#
        ));
    }

    fn raw_version(&self, json: &str) {
        fs::write(self.temp.path().join("version.json"), json).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cloudlease"));
        command
            .arg("deploy")
            .args(args)
            .env("WRANGLER", self.wrangler())
            .env("FAKE_LOG", self.temp.path().join("calls"))
            .env("FAKE_VERSION", self.temp.path().join("version.json"))
            // the guard reads dotenv files from where it runs and refuses redirecting
            // variables, so neither the test runner's directory nor its shell leaks in
            .current_dir(self.temp.path())
            .env_remove("CLOUDFLARE_ENV")
            .env_remove("WRANGLER_CI_OVERRIDE_NAME")
            .env_remove("FAKE_DEPLOY_OUTPUT")
            .env_remove("FAKE_DEPLOY_EXIT")
            .env_remove("FAKE_VIEW_EXIT");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn deploy(&self, extra: &[&str]) -> Output {
        let dir = self.dir_arg();
        let mut args = vec!["deploy", dir.as_str()];
        args.extend_from_slice(extra);
        self.run(&args)
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.temp.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn clear_calls(&self) {
        let _ = fs::remove_file(self.temp.path().join("calls"));
    }

    fn deploy_call(&self) -> String {
        format!("deploy --config {}", self.config())
    }

    fn view_call(&self) -> String {
        format!(
            "versions view {VERSION} --name cloudlease-machines --json --config {}",
            self.config()
        )
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

// Wrangler's echoed output may come first, so the reason is any line with the prefix
fn assert_refused(output: &Output) -> String {
    assert_eq!(output.status.code(), Some(1), "{}", stderr(output));
    let err = stderr(output);
    assert!(
        err.lines()
            .any(|line| line.starts_with("cloudlease deploy: ")),
        "the refusal should say why: {err}"
    );
    err
}

// T-D1, T-D2, T-D3
#[test]
fn a_matching_deploy_names_its_config_and_reads_back_its_version() {
    let fixture = Fixture::new();
    let output = fixture.deploy(&[]);
    assert!(
        output.status.success(),
        "a matching deploy should pass: {}",
        stderr(&output)
    );
    assert_eq!(
        fixture.calls(),
        [fixture.deploy_call(), fixture.view_call()]
    );
    assert_eq!(
        stdout(&output),
        format!("cloudlease deploy: version {VERSION} carries the config's 3 vars\n")
    );
    // Wrangler's own output, both streams, goes to stderr
    assert_eq!(
        stderr(&output),
        format!("Uploaded cloudlease-machines\nCurrent Version ID: {VERSION}\n")
    );
}

// T-D4
#[test]
fn a_message_and_tag_reach_wrangler_as_single_words() {
    let fixture = Fixture::new();
    let output = fixture.deploy(&["--message", "afv rollout", "--tag=r6"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fixture.calls()[0],
        format!(
            "deploy --config {} --message=afv rollout --tag=r6",
            fixture.config()
        )
    );
}

// T-D5 to T-D15, plus the smuggled flag (G7), flags after `--`, `--tag -x` and a repeat
#[test]
fn every_other_deploy_argument_is_refused_before_wrangler_runs() {
    let fixture = Fixture::new();
    let other_config = format!("--config={}/other.jsonc", fixture.dir_arg());
    let cases: Vec<Vec<&str>> = vec![
        vec!["--name", "other"],
        vec![other_config.as_str()],
        vec!["-c", "other.jsonc"],
        vec!["--env", "staging"],
        vec!["-e", "staging"],
        vec!["--cwd", "/tmp"],
        vec!["--script", "build/index.js"],
        vec!["build/index.js"],
        vec!["--var", "MACHINES_CONFIG:{}"],
        vec!["--keep-vars"],
        vec!["--message"],
        vec!["--message", "--keep-vars"],
        // clap takes a bare `--` as the end of options, so what follows still meets the guard
        vec!["--", "--keep-vars"],
        vec!["--message=x", "--", "--keep-vars"],
        vec!["--tag", "-x"],
        vec!["--tag=a", "--tag", "b"],
        vec!["--message=ok", "--keep-vars"],
    ];
    for args in cases {
        fixture.clear_calls();
        let output = fixture.deploy(&args);
        assert_refused(&output);
        assert!(
            fixture.calls().is_empty(),
            "nothing should reach wrangler with {args:?}"
        );
    }

    let refusal = |args: &[&str]| stderr(&fixture.deploy(args));
    assert_eq!(
        refusal(&["--name", "other"]),
        "cloudlease deploy: deploy passes wrangler only --message and --tag, not '--name'; set everything else in wrangler.jsonc\n"
    );
    assert_eq!(
        refusal(&["--message"]),
        "cloudlease deploy: --message needs a value\n"
    );
    assert_eq!(
        refusal(&["--message", "--keep-vars"]),
        "cloudlease deploy: --message needs a value, not '--keep-vars'; pass --message=--keep-vars for one starting with '-'\n"
    );
    assert_eq!(
        refusal(&["--tag=a", "--tag", "b"]),
        "cloudlease deploy: --tag is given more than once\n"
    );
}

// N-D1: a value starting with '-' given with '=' stays the message
#[test]
fn a_dash_message_with_equals_stays_one_word() {
    let fixture = Fixture::new();
    let output = fixture.deploy(&["--message=--keep-vars"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fixture.calls()[0],
        format!("deploy --config {} --message=--keep-vars", fixture.config())
    );
}

// T-D16
#[test]
fn a_stale_deployed_config_fails_with_a_rollback_hint() {
    let fixture = Fixture::new();
    fixture.version("\"550\"", "2");
    let output = fixture.deploy(&[]);
    let err = assert_refused(&output);
    assert_eq!(stdout(&output), "");
    let wrangler = fixture.wrangler().display().to_string();
    let config = fixture.config();
    assert!(
        err.ends_with(&format!(
            "cloudlease deploy: version {VERSION} does not match the config: MACHINES_CONFIG differs\n\
             cloudlease deploy: version {VERSION} is live but does not carry {config}; roll back with '{wrangler} rollback <previous version> --config {config}'\n"
        )),
        "{err}"
    );
}

// T-D17
#[test]
fn verify_catches_a_changed_cap() {
    let fixture = Fixture::new();
    fixture.version("\"96\"", "3");
    let dir = fixture.dir_arg();
    let output = fixture.run(&["verify", &dir, VERSION]);
    let err = assert_refused(&output);
    assert_eq!(
        err,
        format!(
            "cloudlease deploy: version {VERSION} does not match the config: HOURLY_SPEND_CAP_CENTS differs\n"
        )
    );
    assert_eq!(fixture.calls(), [fixture.view_call()]);
}

// T-D18 to T-D21
#[test]
fn every_shadowing_file_is_refused_before_anything_runs() {
    let fixture = Fixture::new();
    let dir = fixture.dir_arg();
    for shadow in [
        "wrangler.json",
        "wrangler.toml",
        ".wrangler/deploy/config.json",
    ] {
        fixture.clear_calls();
        let path = fixture.dir().join(shadow);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{}\n").unwrap();
        let err = assert_refused(&fixture.deploy(&[]));
        assert_eq!(
            err,
            format!(
                "cloudlease deploy: {dir}/{shadow} would replace wrangler.jsonc for any wrangler command run there; move it out of {dir} (json5 -c writes a wrangler.json)\n"
            )
        );
        assert!(
            fixture.calls().is_empty(),
            "nothing should reach wrangler with {shadow}"
        );
        assert_refused(&fixture.run(&["check", &dir]));
        assert_refused(&fixture.run(&["verify", &dir, VERSION]));
        assert!(
            fixture.calls().is_empty(),
            "verify should check first with {shadow}"
        );
        fs::remove_file(&path).unwrap();
    }
    let output = fixture.run(&["check", &dir]);
    assert!(output.status.success(), "{}", stderr(&output));
    // N-D6: the success line goes to stdout
    assert_eq!(
        stdout(&output),
        format!("cloudlease deploy: {dir}/wrangler.jsonc is the only config there\n")
    );
    assert_eq!(stderr(&output), "");
}

// N-D2
#[test]
fn a_dangling_symlink_shadow_is_refused() {
    let fixture = Fixture::new();
    symlink(
        fixture.temp.path().join("nowhere.json"),
        fixture.dir().join("wrangler.json"),
    )
    .unwrap();
    let err = assert_refused(&fixture.deploy(&[]));
    assert!(
        err.contains("wrangler.json would replace wrangler.jsonc"),
        "{err}"
    );
    assert!(fixture.calls().is_empty());
}

#[test]
fn a_symlinked_config_counts_and_a_missing_one_is_refused() {
    let fixture = Fixture::new();
    let dir = fixture.dir_arg();
    let real = fixture.temp.path().join("real.jsonc");
    fs::rename(fixture.dir().join("wrangler.jsonc"), &real).unwrap();
    assert_eq!(
        assert_refused(&fixture.run(&["check", &dir])),
        format!("cloudlease deploy: {dir} has no wrangler.jsonc\n")
    );
    symlink(&real, fixture.dir().join("wrangler.jsonc")).unwrap();
    assert!(fixture.run(&["check", &dir]).status.success());
}

// T-D22
#[test]
fn a_config_that_does_not_parse_never_deploys() {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("wrangler.jsonc"),
        r#"{ "name": "cloudlease-machines", "vars": { "#,
    )
    .unwrap();
    let err = assert_refused(&fixture.deploy(&[]));
    assert!(
        err.starts_with(&format!(
            "cloudlease deploy: {} does not parse: ",
            fixture.config()
        )),
        "{err}"
    );
    assert!(
        fixture.calls().is_empty(),
        "nothing should reach wrangler with a broken config"
    );
}

#[test]
fn json5_extras_in_the_config_are_refused() {
    let fixture = Fixture::new();
    for config in [
        r#"{ name: "cloudlease-machines", "vars": {} }"#,
        r#"{ "name": 'cloudlease-machines', "vars": {} }"#,
        r#"{ "name": "cloudlease-machines", "vars": { "A": 0x1F } }"#,
        r#"{ "name": "cloudlease-machines", "vars": { "A": Infinity } }"#,
        r#"{ "name": "cloudlease-machines" "vars": {} }"#,
    ] {
        fs::write(fixture.dir().join("wrangler.jsonc"), config).unwrap();
        let err = assert_refused(&fixture.deploy(&[]));
        assert!(err.contains("does not parse: "), "{config}: {err}");
    }
    assert!(fixture.calls().is_empty());
}

#[test]
fn a_config_without_a_name_or_vars_is_refused() {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("wrangler.jsonc"),
        r#"{ "name": "w", "vars": [] }"#,
    )
    .unwrap();
    let dir = fixture.dir_arg();
    assert_eq!(
        assert_refused(&fixture.run(&["check", &dir])),
        format!(
            "cloudlease deploy: {} names no Worker or no vars\n",
            fixture.config()
        )
    );
}

// Wrangler picks an environment from CLOUDFLARE_ENV and a Worker name from
// WRANGLER_CI_OVERRIDE_NAME, so a shell that sets either is refused before anything runs
#[test]
fn a_shell_override_of_the_environment_or_worker_is_refused() {
    let fixture = Fixture::new();
    let dir = fixture.dir_arg();
    for (name, value) in [
        ("CLOUDFLARE_ENV", "staging"),
        ("WRANGLER_CI_OVERRIDE_NAME", "cloudlease-machines-staging"),
    ] {
        for args in [
            &["deploy", dir.as_str()][..],
            &["check", dir.as_str()][..],
            &["verify", dir.as_str(), VERSION][..],
        ] {
            let output = fixture.command(args).env(name, value).output().unwrap();
            let err = assert_refused(&output);
            assert_eq!(
                err,
                format!(
                    "cloudlease deploy: {name} is set, so wrangler would deploy another environment or Worker than {} names; unset it\n",
                    fixture.config()
                ),
                "{args:?}"
            );
            assert!(fixture.calls().is_empty(), "{name} with {args:?}");
        }
    }
}

// so is one set only in a dotenv file Wrangler would load from the working directory, with or
// without `export`
#[test]
fn a_dotenv_override_in_the_working_directory_is_refused() {
    let fixture = Fixture::new();
    let dir = fixture.dir_arg();
    for dotenv in [".env", ".env.local"] {
        for line in [
            "export WRANGLER_CI_OVERRIDE_NAME=cloudlease-machines-staging",
            "  CLOUDFLARE_ENV = staging",
        ] {
            let path = fixture.temp.path().join(dotenv);
            fs::write(&path, format!("CLOUDFLARE_API_TOKEN=unrelated\n{line}\n")).unwrap();
            let name = line.trim_start_matches(' ').trim_start_matches("export ");
            let name = &name[..name.find([' ', '=']).unwrap()];
            for args in [&["deploy", dir.as_str()][..], &["check", dir.as_str()][..]] {
                let output = fixture.run(args);
                let err = assert_refused(&output);
                assert_eq!(
                    err,
                    format!(
                        "cloudlease deploy: {} sets {name}, which wrangler loads from there; remove it or run from another directory\n",
                        // the guard names the file under the directory the OS reports, which
                        // resolves a symlinked temp directory
                        fs::canonicalize(fixture.temp.path())
                            .unwrap()
                            .join(dotenv)
                            .display()
                    ),
                    "{dotenv}: {line}"
                );
                assert!(fixture.calls().is_empty(), "{dotenv}: {line}");
            }
            fs::remove_file(&path).unwrap();
        }
    }

    // a dotenv file without an override, or one naming a longer variable, passes
    fs::write(
        fixture.temp.path().join(".env"),
        "CLOUDFLARE_API_TOKEN=unrelated\n# CLOUDFLARE_ENV=staging\nCLOUDFLARE_ENVIRONMENT=x\nexportCLOUDFLARE_ENV=x\n",
    )
    .unwrap();
    let output = fixture.run(&["check", &dir]);
    assert!(output.status.success(), "{}", stderr(&output));
}

// an override set but empty passes the guard, as `${VAR:-}` read it, and still never reaches
// Wrangler
#[test]
fn wrangler_never_inherits_an_empty_override() {
    let fixture = Fixture::new();
    let env_log = fixture.temp.path().join("env");
    let output = fixture
        .command(&["deploy", &fixture.dir_arg()])
        .env("CLOUDFLARE_ENV", "")
        .env("WRANGLER_CI_OVERRIDE_NAME", "")
        .env("FAKE_ENV_LOG", &env_log)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(&env_log).unwrap(),
        "deploy CLOUDFLARE_ENV=unset WRANGLER_CI_OVERRIDE_NAME=unset\nversions CLOUDFLARE_ENV=unset WRANGLER_CI_OVERRIDE_NAME=unset\n"
    );
}

// an answer that is not the version asked for never verifies, even for a config with no vars
// and no compatibility date, where nothing else would differ
#[test]
fn verify_needs_the_version_it_asked_for() {
    let fixture = Fixture::new();
    fs::write(
        fixture.dir().join("wrangler.jsonc"),
        r#"{ "name": "cloudlease-machines", "vars": {} }"#,
    )
    .unwrap();
    let dir = fixture.dir_arg();
    let cases = [
        (
            "{}".to_owned(),
            "wrangler versions view printed no version: it has no string id".to_owned(),
        ),
        (
            format!(r#"{{ "id": "{VERSION}" }}"#),
            "wrangler versions view printed no version: it has no resources object".to_owned(),
        ),
        (
            r#"{ "id": "3bba3163-0000-4000-8000-000000000002", "resources": {} }"#.to_owned(),
            format!(
                "wrangler versions view printed version 3bba3163-0000-4000-8000-000000000002, not {VERSION}"
            ),
        ),
    ];
    for (json, message) in cases {
        fixture.raw_version(&json);
        assert_eq!(
            assert_refused(&fixture.run(&["verify", &dir, VERSION])),
            format!("cloudlease deploy: {message}\n"),
            "{json}"
        );
    }
    fixture.raw_version(&format!(r#"{{ "id": "{VERSION}", "resources": {{}} }}"#));
    let output = fixture.run(&["verify", &dir, VERSION]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!("cloudlease deploy: version {VERSION} carries the config's 0 vars\n")
    );
}

// N-D3
#[test]
fn numbers_match_by_value() {
    let fixture = Fixture::new();
    fixture.version("\"550\"", "3.0");
    let output = fixture.deploy(&[]);
    assert!(
        output.status.success(),
        "3 and 3.0 are the same JSON number: {}",
        stderr(&output)
    );

    // the config and the deployed version round a long decimal to the same double
    let precise = "0.12345678901234567";
    let config = fs::read_to_string(fixture.dir().join("wrangler.jsonc"))
        .unwrap()
        .replace(
            r#""max_run_hours": 3"#,
            &format!(r#""max_run_hours": {precise}"#),
        );
    fs::write(fixture.dir().join("wrangler.jsonc"), config).unwrap();
    fixture.version("\"550\"", precise);
    let output = fixture.deploy(&[]);
    assert!(
        output.status.success(),
        "{precise} is one double on both sides: {}",
        stderr(&output)
    );
}

// a plain_text "550" is not the number 550
#[test]
fn a_string_never_matches_a_number() {
    let fixture = Fixture::new();
    fixture.version("550", "3");
    let dir = fixture.dir_arg();
    let err = assert_refused(&fixture.run(&["verify", &dir, VERSION]));
    assert!(err.contains("HOURLY_SPEND_CAP_CENTS differs"), "{err}");
}

// N-D4
#[test]
fn missing_extra_and_dated_vars_are_each_named() {
    let fixture = Fixture::new();
    fixture.raw_version(&format!(
        r#"{{ "id": "{VERSION}", "resources": {{
  "script_runtime": {{ "compatibility_date": "2026-01-01" }},
  "bindings": [
    {{ "type": "plain_text", "name": "CLOUDLEASE_TAG_PREFIX", "text": "clm" }},
    {{ "type": "plain_text", "name": "EXTRA", "text": "x" }},
    {{ "type": "json", "name": "MACHINES_CONFIG", "json": {{ "note": "// not a comment, }}", "max_run_hours": 3, "api_base": "https://machines.test" }} }}
  ] }} }}"#
    ));
    let dir = fixture.dir_arg();
    assert_eq!(
        assert_refused(&fixture.run(&["verify", &dir, VERSION])),
        format!(
            "cloudlease deploy: version {VERSION} does not match the config: HOURLY_SPEND_CAP_CENTS is missing; EXTRA is deployed but not in the config; compatibility_date is 2026-01-01, not 2026-08-06\n"
        )
    );
}

// N-D5
#[test]
fn a_deploy_that_prints_no_version_stops_before_verify() {
    let fixture = Fixture::new();
    let dir = fixture.dir_arg();
    let output = fixture
        .command(&["deploy", &dir])
        .env("FAKE_DEPLOY_OUTPUT", "Uploaded, but no ID")
        .output()
        .unwrap();
    let err = assert_refused(&output);
    assert!(
        err.ends_with(&format!(
            "cloudlease deploy: wrangler deploy printed no version ID; check the deployed vars with 'cloudlease deploy verify {dir} <version>'\n"
        )),
        "{err}"
    );
    assert_eq!(fixture.calls(), [fixture.deploy_call()]);
}

#[test]
fn a_failed_wrangler_deploy_is_reported() {
    let fixture = Fixture::new();
    let dir = fixture.dir_arg();
    let output = fixture
        .command(&["deploy", &dir])
        .env("FAKE_DEPLOY_EXIT", "4")
        .output()
        .unwrap();
    let err = assert_refused(&output);
    assert!(
        err.ends_with("cloudlease deploy: wrangler deploy failed\n"),
        "{err}"
    );
    assert_eq!(fixture.calls(), [fixture.deploy_call()]);
}

#[test]
fn a_failed_versions_view_fails_verify_and_hints_rollback_after_deploy() {
    let fixture = Fixture::new();
    let dir = fixture.dir_arg();
    let output = fixture
        .command(&["verify", &dir, VERSION])
        .env("FAKE_VIEW_EXIT", "5")
        .output()
        .unwrap();
    assert_eq!(
        assert_refused(&output),
        "cloudlease deploy: wrangler versions view failed: exit status: 5\n"
    );
    let output = fixture
        .command(&["deploy", &dir])
        .env("FAKE_VIEW_EXIT", "5")
        .output()
        .unwrap();
    let err = assert_refused(&output);
    assert!(
        err.contains("wrangler versions view failed: exit status: 5\n"),
        "{err}"
    );
    assert!(err.contains("rollback <previous version>"), "{err}");
}

// N-D7
#[test]
fn a_wrangler_of_several_words_is_split_on_whitespace() {
    let fixture = Fixture::new();
    let wrangler = format!("bash  {}", fixture.wrangler().display());
    let dir = fixture.dir_arg();
    let output = fixture
        .command(&["deploy", &dir])
        .env("WRANGLER", &wrangler)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fixture.calls(),
        [fixture.deploy_call(), fixture.view_call()]
    );

    fixture.version("\"1\"", "3");
    let output = fixture
        .command(&["deploy", &dir])
        .env("WRANGLER", &wrangler)
        .output()
        .unwrap();
    let err = assert_refused(&output);
    // the hint joins the words with single spaces, as ${wrangler[*]} did
    assert!(
        err.contains(&format!(
            "roll back with 'bash {} rollback",
            fixture.wrangler().display()
        )),
        "{err}"
    );
}

#[test]
fn a_trailing_slash_is_kept_as_given() {
    let fixture = Fixture::new();
    let dir = format!("{}/", fixture.dir_arg());
    let output = fixture.run(&["check", &dir]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!("cloudlease deploy: {dir}/wrangler.jsonc is the only config there\n")
    );
}

// N-C1: usage errors exit 1, as the script's did; help exits 0
#[test]
fn usage_errors_exit_1_and_help_exits_0() {
    let fixture = Fixture::new();
    for args in [
        &["check"][..],
        &["verify", "dir"][..],
        &["deploy"][..],
        &["nope"][..],
        &[][..],
    ] {
        let output = fixture.run(args);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    let help = fixture.run(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(stdout(&help).contains("check"), "{}", stdout(&help));
    assert!(fixture.calls().is_empty());
}

// N-C2: a reader that went away ends the command with exit 1, not a panic
#[test]
fn a_closed_stdout_exits_1_without_a_panic() {
    let fixture = Fixture::new();
    let (reader, writer) = io::pipe().unwrap();
    drop(reader);
    let dir = fixture.dir_arg();
    let output = fixture
        .command(&["check", &dir])
        .stdout(Stdio::from(writer))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stderr(&output), "");
}

// a bare `--` is clap's end of options, never an argument Wrangler gets
#[test]
fn a_bare_double_dash_reaches_no_wrangler_call() {
    let fixture = Fixture::new();
    let output = fixture.deploy(&["--"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fixture.calls(),
        [fixture.deploy_call(), fixture.view_call()]
    );
}
