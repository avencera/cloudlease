//! The binary's local diagnostics and Worker-facing commands against local fake Workers

use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead as _, BufReader, Write as _},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Arc, Mutex},
    thread,
};

use serde_json::{Value, json};

const MACHINES_OPERATOR: &str = "machines-operator-token-0123456789abcdef";
const MACHINES_CLIENT: &str = "machines-client-token-0123456789abcdefgh";
const QUEUE_OPERATOR: &str = "queue-operator-token-0123456789abcdefghi";
const RUN_ID: &str = "run_0123456789abcdef01234567";
/// Whether the binary was built outside a git checkout, so it carries no commit
const BUILT_OUTSIDE_GIT: bool = env!("CLOUDLEASE_GIT_SHA_SHORT").is_empty();

/// One request a fake Worker saw
#[derive(Clone, Debug)]
struct Seen {
    target: String,
    bearer: Option<String>,
}

type Handler = dyn Fn(&str, Option<&str>) -> (u16, Value) + Send + Sync;

/// A fake Worker on a loopback port, answering each GET through a handler
struct FakeWorker {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl FakeWorker {
    fn start(handler: impl Fn(&str, Option<&str>) -> (u16, Value) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let handler = Arc::clone(&handler);
                let log = Arc::clone(&log);
                thread::spawn(move || serve(stream, &*handler, &log));
            }
        });
        Self { url, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn serve(stream: TcpStream, handler: &Handler, log: &Mutex<Vec<Seen>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let target = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_owned();
    let mut bearer = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("authorization")
        {
            bearer = value.trim().strip_prefix("Bearer ").map(ToOwned::to_owned);
        }
    }
    log.lock().unwrap().push(Seen {
        target: target.clone(),
        bearer: bearer.clone(),
    });
    let (status, body) = handler(&target, bearer.as_deref());
    let body = body.to_string();
    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    );
}

fn path_of(target: &str) -> &str {
    target.split('?').next().unwrap_or(target)
}

fn health() -> Value {
    json!({
        "ok": true, "version": "0.1.0+0123456789ab", "config": true, "client_tokens": true,
        "digitalocean": true, "phoenixnap": null, "latitude": null, "aws": null, "gcp": null,
        "ntfy": true, "operator": true
    })
}

fn scope_for(bearer: Option<&str>) -> Option<Value> {
    match bearer {
        Some(MACHINES_OPERATOR) => Some(json!({"role": "operator"})),
        Some(MACHINES_CLIENT) => Some(json!({"role": "client", "app": "homebased"})),
        _ => None,
    }
}

fn unauthorized() -> (u16, Value) {
    (
        401,
        json!({"error": {"code": "unauthorized", "message": "a valid bearer token is required",
            "retryable": false}}),
    )
}

fn classes(scope: Value, with_classes: bool) -> Value {
    let classes = if with_classes {
        json!([
            {"name": "do-small", "provider": "digitalocean",
             "specs": {"region": "nyc3", "size": "s-2vcpu-4gb", "image": "ubuntu-24-04-x64"},
             "price_per_hour_usd": "0.035700", "max_hours": 24, "needs_raised_cap": false,
             "boot_grace_secs": 600, "apps": ["homebased"]},
            {"name": "pnap-big", "provider": "phoenixnap",
             "specs": {"server_type": "s2.c2.large", "locations": ["PHX", "ASH"], "os": "ubuntu/jammy"},
             "price_per_hour_usd": "1.250000", "max_hours": 12, "needs_raised_cap": true,
             "boot_grace_secs": 1200, "apps": []}
        ])
    } else {
        json!([])
    };
    json!({
        "version": "0.1.0+0123456789ab", "api_base": "https://machines.example", "scope": scope,
        "caps": {"hourly_spend_cap_cents": 500, "run_spend_cap_usd": "50.000000",
            "max_run_hours": 24, "max_machines_per_run": 8, "heartbeat_ttl_secs": 120},
        "classes": classes
    })
}

fn run_summary() -> Value {
    json!({
        "run_id": RUN_ID, "app": "homebased", "name": "build-1", "class": "do-small",
        "provider": "digitalocean", "state": "open", "created_at": "2026-12-07T15:00:00Z",
        "ended_at": null, "accrued_usd": "0.071400", "per_hour_usd": "0.035700",
        "deadline_at": "2026-12-07T21:00:00Z", "max_machines": 2, "live_machines": 1,
        "spend_cap_usd": "50.000000"
    })
}

fn unanswered() -> Value {
    json!({
        "run_id": "run_ffffffffffffffffffffffff", "app": "homebased", "name": "lost",
        "class": "do-small", "provider": "digitalocean", "created_at": "2026-12-07T14:00:00Z",
        "error": "run object timed out"
    })
}

/// Answers the machines Worker's read routes: `runs` empty or one run, complete or not
fn machines_worker(with_classes: bool, with_runs: bool, complete: bool) -> FakeWorker {
    FakeWorker::start(move |target, bearer| match path_of(target) {
        "/v1/health" => (200, health()),
        "/v1/classes" => match scope_for(bearer) {
            Some(scope) => (200, classes(scope, with_classes)),
            None => unauthorized(),
        },
        "/v1/runs" => match scope_for(bearer) {
            Some(scope) => {
                let filter = if target.contains("state=all") {
                    json!({"state": "all", "since": "2026-11-30T15:00:00Z"})
                } else {
                    json!({"state": "active"})
                };
                (
                    200,
                    json!({
                        "version": "0.1.0+0123456789ab", "scope": scope, "filter": filter,
                        "as_of": "2026-12-07T16:00:00Z", "complete": complete,
                        "runs": if with_runs { json!([run_summary()]) } else { json!([]) },
                        "unanswered": if complete { json!([]) } else { json!([unanswered()]) },
                    }),
                )
            }
            None => unauthorized(),
        },
        "/v1/spend" => match bearer {
            Some(MACHINES_OPERATOR) => {
                let mut run = run_summary();
                let run = run.as_object_mut().unwrap();
                for key in [
                    "deadline_at",
                    "max_machines",
                    "live_machines",
                    "spend_cap_usd",
                ] {
                    run.remove(key);
                }
                (
                    200,
                    json!({
                        "since": "2026-12-06T16:00:00Z", "until": "2026-12-07T16:00:00Z",
                        "complete": complete,
                        "providers": [{"provider": "digitalocean", "accrued_usd": "0.071400",
                            "per_hour_usd": "0.035700", "runs": 1,
                            "unanswered": if complete { 0 } else { 1 }, "complete": complete}],
                        "runs": [run],
                        "unanswered": if complete { json!([]) } else { json!([unanswered()]) },
                    }),
                )
            }
            Some(MACHINES_CLIENT) => (
                403,
                json!({"error": {"code": "forbidden", "message": "the spend report needs the operator token", "retryable": false}}),
            ),
            _ => unauthorized(),
        },
        _ => (
            404,
            json!({"error": {"code": "not_found", "message": "no such route"}}),
        ),
    })
}

fn queue_worker(profiles: Value) -> FakeWorker {
    FakeWorker::start(move |target, bearer| {
        if bearer != Some(QUEUE_OPERATOR) {
            return (
                401,
                json!({"error": "unauthorized", "message": "needs the operator token"}),
            );
        }
        match path_of(target) {
            "/v1/ready" => (200, json!({"ready": true})),
            "/v1/worker-profiles" => (
                200,
                json!({"profiles": profiles.clone(), "next_after_profile_id": null}),
            ),
            "/v1/queue-overviews" => (200, json!({"queues": [], "next_before_queue_id": null})),
            _ => (
                404,
                json!({"error": "not_found", "message": "unknown route"}),
            ),
        }
    })
}

/// A private home with an optional config at the XDG default path
struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn config_path(&self) -> PathBuf {
        self.path().join(".config/cloudlease/config.toml")
    }

    fn write_config(&self, contents: &str, mode: u32) -> PathBuf {
        let path = self.config_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    fn write_token(&self, name: &str, token: &str, mode: u32) -> PathBuf {
        let path = self.config_path().parent().unwrap().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("{token}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    /// Runs the binary in `cwd` with only `HOME`, `PATH` and `vars` set
    fn run_in(&self, cwd: &Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cloudlease"))
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("HOME", self.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .envs(vars.iter().copied())
            .output()
            .unwrap()
    }

    fn run(&self, args: &[&str], vars: &[(&str, &str)]) -> Output {
        self.run_in(self.path(), args, vars)
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn json_out(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}: {}{}", stdout(output), stderr(output)))
}

fn machines_env<'a>(url: &'a str, token: &'a str) -> Vec<(&'a str, &'a str)> {
    let variable = if token == MACHINES_OPERATOR {
        "CLOUDLEASE_MACHINES_OPERATOR_TOKEN"
    } else {
        "CLOUDLEASE_MACHINES_CLIENT_TOKEN"
    };
    vec![("CLOUDLEASE_MACHINES_URL", url), (variable, token)]
}

#[test]
fn cpu_samples_this_host_without_loading_worker_config() {
    let home = Home::new();
    home.write_config("invalid TOML", 0o600);
    let output = home.run(
        &["report", "usage", "--seconds", "1", "--no-save", "--json"],
        &[],
    );
    if cfg!(target_os = "linux") {
        assert!(output.status.success(), "{}", stderr(&output));
        let report = json_out(&output);
        assert_eq!(report["scope"], "linux_host");
        assert_eq!(report["history"]["status"], "local");
        assert_eq!(report["samples"], 1);
        assert!(report["elapsed_seconds"].as_f64().unwrap() >= 1.0);
        let cpus = report["logical_cpus"].as_u64().unwrap();
        assert!(cpus > 0);
        let busy = report["average_busy_cpus"].as_f64().unwrap();
        assert!((0.0..=cpus as f64).contains(&busy));
        assert_eq!(report["average_busy_cpus"], report["peak_busy_cpus"]);
        assert_eq!(report["average_busy_cpus"], report["p90_busy_cpus"]);
    } else {
        assert_eq!(output.status.code(), Some(6));
        assert!(output.stdout.is_empty());
        assert!(stderr(&output).contains("Linux"));
    }
}

#[test]
fn cpu_rejects_conflicting_save_options() {
    let output = Home::new().run(&["report", "usage", "--save", "--no-save"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("--no-save"));
}

#[test]
fn cpu_rejects_worker_selection() {
    let output = Home::new().run(&["--context", "lab", "report", "usage", "--json"], &[]);
    assert_eq!(output.status.code(), Some(2));
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"], "invalid_request");
    assert!(error["message"].as_str().unwrap().contains("--context"));
}

#[test]
fn cpu_rejects_an_empty_sample_window() {
    let output = Home::new().run(&["report", "usage", "--seconds", "0"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("--seconds"));
}

#[test]
fn version_names_the_package_and_commit() {
    let home = Home::new();
    let output = home.run(&["--version"], &[]);
    assert!(output.status.success());
    let text = stdout(&output);
    // a build from a source archive, outside git, has no commit to name
    if BUILT_OUTSIDE_GIT {
        assert_eq!(
            text.trim(),
            format!("cloudlease {}", env!("CARGO_PKG_VERSION"))
        );
        return;
    }
    let version = text.trim().strip_prefix("cloudlease ").unwrap();
    let (package, rest) = version.split_once(' ').unwrap();
    assert_eq!(package, env!("CARGO_PKG_VERSION"));
    let commit = rest
        .strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap();
    let sha = commit.strip_suffix("-dirty").unwrap_or(commit);
    assert_eq!(sha.len(), 12, "{text}");
    assert!(sha.bytes().all(|byte| byte.is_ascii_hexdigit()), "{text}");
}

#[test]
fn removed_names_fail_as_usage_errors() {
    let home = Home::new();
    let queue = "00000000-0000-7000-8000-000000000000";
    for args in [
        &["cpu"][..],
        &["--profile", "prod", "queue", "status", queue][..],
        &["profile", "list"][..],
        &["pool", "status", queue][..],
    ] {
        let output = home.run(args, &[]);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(stdout(&output).is_empty(), "{args:?}");
    }
    // the profile variables are ignored, not read as a context
    let output = home.run(&["status", "--json"], &[("CLOUDLEASE_PROFILE", "prod")]);
    assert!(output.status.success());
    assert_eq!(json_out(&output)["config"]["context"], Value::Null);
}

#[test]
fn operations_commands_still_refuse_the_operator_flags() {
    let home = Home::new();
    let output = home.run(
        &["--context", "prod", "deploy", "check", "/nonexistent"],
        &[],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output).trim(),
        "cloudlease deploy: --context applies only to the queue operator commands"
    );
}

#[test]
fn status_reports_unconfigured_workers_and_exits_zero() {
    let home = Home::new();
    let output = home.run(&["status", "--json"], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report = json_out(&output);
    assert_eq!(report["config"]["state"], "not_found");
    // macOS looks in Application Support first, then where Linux looks
    let first = if cfg!(target_os = "macos") {
        home.path()
            .join("Library/Application Support/cloudlease/config.toml")
    } else {
        home.config_path()
    };
    assert_eq!(
        report["config"]["searched_paths"][0],
        first.display().to_string()
    );
    assert_eq!(report["machines"]["state"], "unconfigured");
    assert!(
        report["machines"]["reason"]
            .as_str()
            .unwrap()
            .contains("CLOUDLEASE_MACHINES_URL")
    );
    assert_eq!(report["queue"]["state"], "unconfigured");
    assert_eq!(report["cli"]["staleness"]["state"], "not_in_repo");

    let text = stdout(&home.run(&["status"], &[]));
    assert!(text.contains("machines Worker: not configured"), "{text}");
    assert!(text.contains("`homebased pool`"), "{text}");
    assert!(text.contains("`cloudlease queue pools`"), "{text}");
}

#[test]
fn status_reports_ready_workers_through_contexts_and_token_files() {
    let machines = machines_worker(true, true, true);
    let queue = queue_worker(json!([]));
    let home = Home::new();
    home.write_token("client.token", MACHINES_CLIENT, 0o600);
    home.write_token("queue.token", QUEUE_OPERATOR, 0o600);
    home.write_config(
        &format!(
            r#"
default_context = "lab"

[queue]
api_base_url = "{queue}"
operator_token_file = "queue.token"

[machines]
api_base_url = "https://unused.example"
client_token_file = "client.token"

[contexts.lab.machines]
api_base_url = "{machines}"
client_token_file = "client.token"
"#,
            queue = queue.url,
            machines = machines.url
        ),
        0o644,
    );
    let output = home.run(&["status", "--json"], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report = json_out(&output);
    assert_eq!(report["config"]["state"], "loaded");
    assert_eq!(report["config"]["context"]["name"], "lab");
    assert_eq!(report["config"]["context"]["source"], "default_context");
    assert_eq!(report["config"]["available_contexts"], json!(["lab"]));

    let machines_report = &report["machines"];
    assert_eq!(machines_report["state"], "ready", "{machines_report}");
    assert_eq!(machines_report["endpoint"], machines.url);
    assert_eq!(
        machines_report["auth_scope"],
        json!({"role": "client", "app": "homebased"})
    );
    assert_eq!(machines_report["worker_version"], "0.1.0+0123456789ab");
    assert_eq!(machines_report["class_count"], 2);
    assert_eq!(
        machines_report["providers"],
        json!(["digitalocean", "phoenixnap"])
    );
    assert_eq!(machines_report["active_run_count"], 1);
    assert_eq!(machines_report["runs_complete"], true);
    assert_eq!(machines_report["health"]["state"], "answered");
    assert_eq!(machines_report["health"]["report"]["ok"], true);

    let queue_report = &report["queue"];
    assert_eq!(queue_report["state"], "ready", "{queue_report}");
    assert!(queue_report.get("ready").is_none());
    assert_eq!(queue_report["role"], "operator");
    assert_eq!(queue_report["worker_profile_count"], 0);
    assert_eq!(queue_report["active_queue_count"], 0);
    assert_eq!(queue_report["queues_truncated"], false);
    assert!(
        queue_report["worker_profiles_note"]
            .as_str()
            .unwrap()
            .contains("Vast.ai and Modal")
    );
    // the health check sends no token, the reports the client token
    let seen = machines.seen();
    assert!(
        seen.iter()
            .any(|seen| seen.target == "/v1/health" && seen.bearer.is_none())
    );
    assert!(seen.iter().any(|seen| {
        seen.target == "/v1/runs?state=active" && seen.bearer.as_deref() == Some(MACHINES_CLIENT)
    }));
    let text = stdout(&output);
    assert!(!text.contains(MACHINES_CLIENT));
    assert!(!text.contains(QUEUE_OPERATOR));
}

#[test]
fn status_tells_refused_unreachable_and_misconfigured_apart() {
    let machines = machines_worker(true, false, true);
    let home = Home::new();
    let wrong = "wrong-token-wrong-token-wrong-token-0001";
    let report = json_out(&home.run(
        &["status", "--json"],
        &[
            ("CLOUDLEASE_MACHINES_URL", machines.url.as_str()),
            ("CLOUDLEASE_MACHINES_CLIENT_TOKEN", wrong),
            // a closed port
            ("CLOUDLEASE_QUEUE_URL", "http://127.0.0.1:9"),
            ("CLOUDLEASE_QUEUE_OPERATOR_TOKEN", QUEUE_OPERATOR),
        ],
    ));
    assert_eq!(report["machines"]["state"], "auth_failed");
    assert_eq!(report["machines"]["role"], "client");
    assert_eq!(report["machines"]["health"]["report"]["ok"], true);
    assert_eq!(report["queue"]["state"], "unreachable");
    assert_eq!(report["queue"]["endpoint"], "http://127.0.0.1:9");

    // a group-readable token file is refused, and health still shows the Worker answers
    home.write_token("op.token", MACHINES_OPERATOR, 0o644);
    home.write_config(
        &format!(
            "[machines]\napi_base_url = \"{}\"\noperator_token_file = \"op.token\"\n",
            machines.url
        ),
        0o644,
    );
    let report = json_out(&home.run(&["status", "--json"], &[]));
    assert_eq!(report["machines"]["state"], "misconfigured", "{report}");
    assert!(
        report["machines"]["error"]
            .as_str()
            .unwrap()
            .contains("must deny group and other access")
    );
    assert_eq!(report["machines"]["health"]["state"], "answered");
    let output = home.run(&["machines", "classes"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("[machines] operator_token_file"));

    // the old layout is invalid config, which status reports and exits 0
    home.write_config(
        "default_profile = \"prod\"\n[profiles.prod]\napi_base_url = \"https://q.example\"\n",
        0o600,
    );
    let output = home.run(&["status", "--json"], &[]);
    assert!(output.status.success());
    let report = json_out(&output);
    assert_eq!(report["config"]["state"], "invalid");
    assert!(
        report["config"]["error"]
            .as_str()
            .unwrap()
            .contains("[contexts.<name>.queue]")
    );
    assert_eq!(report["machines"]["state"], "misconfigured");
    let output = home.run(
        &["queue", "status", "00000000-0000-7000-8000-000000000000"],
        &[],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("old single-Worker layout"));
}

#[test]
fn inline_tokens_need_a_private_config() {
    let home = Home::new();
    home.write_config(
        &format!(
            "[queue]\napi_base_url = \"https://q.example\"\noperator_token = \"{QUEUE_OPERATOR}\"\n"
        ),
        0o640,
    );
    let output = home.run(&["queue", "profiles", "list"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("contains an inline token"));
    assert!(!stderr(&output).contains(QUEUE_OPERATOR));
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.test")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.test")
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
}

#[test]
fn status_compares_the_binary_with_the_checkout_it_runs_in() {
    if BUILT_OUTSIDE_GIT {
        return;
    }
    let home = Home::new();
    let checkout = tempfile::tempdir().unwrap();
    fs::create_dir_all(checkout.path().join("crates/cloudlease-cli")).unwrap();
    fs::write(checkout.path().join("crates/cloudlease-cli/Cargo.toml"), "").unwrap();
    git(checkout.path(), &["init", "-q"]);
    git(checkout.path(), &["add", "."]);
    git(checkout.path(), &["commit", "-q", "-m", "init"]);
    let report = json_out(&home.run_in(checkout.path(), &["status", "--json"], &[]));
    let staleness = &report["cli"]["staleness"];
    assert_eq!(staleness["state"], "stale", "{staleness}");
    assert_eq!(staleness["binary_sha"], report["cli"]["git_sha"]);
    assert_ne!(staleness["head_sha"], report["cli"]["git_sha"]);
    let text = stdout(&home.run_in(checkout.path(), &["status"], &[]));
    assert!(text.contains("STALE"), "{text}");
    assert!(text.contains("cargo install --locked --path crates/cloudlease-cli"));

    // another repository is not a cloudlease checkout
    let other = tempfile::tempdir().unwrap();
    git(other.path(), &["init", "-q"]);
    let report = json_out(&home.run_in(other.path(), &["status", "--json"], &[]));
    assert_eq!(report["cli"]["staleness"]["state"], "not_in_repo");

    // this checkout built the binary under test
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let report = json_out(&home.run_in(&repo, &["status", "--json"], &[]));
    assert_eq!(report["cli"]["staleness"]["state"], "current", "{report}");
}

#[test]
fn machines_classes_shows_scope_caps_and_rows() {
    let machines = machines_worker(true, false, true);
    let home = Home::new();
    let output = home.run(
        &["machines", "classes"],
        &machines_env(&machines.url, MACHINES_OPERATOR),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains(&format!("on machines Worker {}", machines.url)),
        "{text}"
    );
    assert!(text.contains("operator token: every app"), "{text}");
    assert!(
        text.contains("caps: $5.00/h across all machines, $50.00 per run"),
        "{text}"
    );
    assert!(text.contains("APPS"), "{text}");
    let row = text
        .lines()
        .find(|line| line.starts_with("do-small"))
        .unwrap();
    for cell in [
        "digitalocean",
        "$0.0357",
        "24",
        "no",
        "s-2vcpu-4gb in nyc3",
        "homebased",
    ] {
        assert!(row.contains(cell), "{row}");
    }
    let row = text
        .lines()
        .find(|line| line.starts_with("pnap-big"))
        .unwrap();
    assert!(
        row.contains("s2.c2.large in PHX/ASH (ubuntu/jammy)"),
        "{row}"
    );
    assert!(row.contains("yes"), "{row}");

    // a client sees no apps column; --provider filters client-side; JSON names the scope
    let output = home.run(
        &["machines", "classes", "--provider", "phoenixnap", "--json"],
        &machines_env(&machines.url, MACHINES_CLIENT),
    );
    let report = json_out(&output);
    assert_eq!(report["scope"], "machines_classes");
    assert_eq!(report["endpoint"], machines.url);
    assert_eq!(report["provider_filter"], "phoenixnap");
    assert_eq!(
        report["auth_scope"],
        json!({"role": "client", "app": "homebased"})
    );
    assert_eq!(report["caps"]["max_machines_per_run"], 8);
    assert_eq!(report["classes"].as_array().unwrap().len(), 1);
    assert_eq!(report["classes"][0]["name"], "pnap-big");
    let text = stdout(&home.run(
        &["machines", "classes"],
        &machines_env(&machines.url, MACHINES_CLIENT),
    ));
    assert!(!text.contains("APPS"), "{text}");

    // with both tokens the operator's is sent
    let both = [
        ("CLOUDLEASE_MACHINES_URL", machines.url.as_str()),
        ("CLOUDLEASE_MACHINES_OPERATOR_TOKEN", MACHINES_OPERATOR),
        ("CLOUDLEASE_MACHINES_CLIENT_TOKEN", MACHINES_CLIENT),
    ];
    assert!(home.run(&["machines", "classes"], &both).status.success());
    assert_eq!(
        machines.seen().last().unwrap().bearer.as_deref(),
        Some(MACHINES_OPERATOR)
    );
}

#[test]
fn empty_machines_listings_name_their_scope() {
    let machines = machines_worker(false, false, true);
    let home = Home::new();
    let vars = machines_env(&machines.url, MACHINES_CLIENT);
    let text = stdout(&home.run(&["machines", "classes"], &vars));
    assert_eq!(
        text,
        format!(
            "No machine classes on machines Worker {} for the client token of app homebased. \
             Classes come from MACHINES_CONFIG on that Worker. Rent temporary cloud machines \
             with `homebased pool`; Vast.ai and Modal queue pools are under `cloudlease queue \
             pools` and `cloudlease queue profiles`.\n",
            machines.url
        )
    );
    let text = stdout(&home.run(&["machines", "runs"], &vars));
    assert!(
        text.starts_with(&format!(
            "No active runs on machines Worker {} for the client token of app homebased",
            machines.url
        )),
        "{text}"
    );
    assert!(text.contains("`homebased pool`"), "{text}");
    let report = json_out(&home.run(&["machines", "runs", "--json"], &vars));
    assert_eq!(report["scope"], "machines_runs");
    assert_eq!(report["endpoint"], machines.url);
    assert_eq!(report["filter"], json!({"state": "active"}));
    assert_eq!(report["runs"], json!([]));
}

#[test]
fn machines_runs_keeps_saved_cpu_windows_with_their_lease() {
    let machines = FakeWorker::start(|_, _| {
        let mut run = run_summary();
        run["cpu_checks"] = json!([{
            "lease_id": format!("{RUN_ID}-2"), "recorded_at": "2026-12-07T15:30:00Z",
            "window": { "logical_cpus": 64, "samples": 30, "average_millicpus": 4300,
                "p90_millicpus": 5600, "peak_millicpus": 9200, "peak_memory_mib": 7680 }
        }]);
        (
            200,
            json!({
                "version":"0.3.0", "scope":{"role":"operator"}, "filter":{"state":"active"},
                "as_of":"2026-12-07T16:00:00Z", "complete":true, "runs":[run], "unanswered":[]
            }),
        )
    });
    let home = Home::new();
    let vars = machines_env(&machines.url, MACHINES_OPERATOR);
    let output = home.run(&["machines", "runs"], &vars);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    let row = text
        .lines()
        .find(|line| line.starts_with(&format!("{RUN_ID}-2")))
        .unwrap();
    assert_eq!(
        row.split_whitespace().skip(2).collect::<Vec<_>>(),
        ["30", "64", "4.3", "5.6", "9.2", "7.5"]
    );
    let output = home.run(&["machines", "runs", "--json"], &vars);
    assert_eq!(
        json_out(&output)["runs"][0]["cpu_checks"][0]["window"]["average_millicpus"],
        4300
    );
}

#[test]
fn machines_runs_sends_its_filter_and_warns_when_incomplete() {
    let machines = machines_worker(true, true, false);
    let home = Home::new();
    let vars = machines_env(&machines.url, MACHINES_OPERATOR);
    let output = home.run(&["machines", "runs"], &vars);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        machines.seen().last().unwrap().target,
        "/v1/runs?state=active"
    );
    let text = stdout(&output);
    let row = text.lines().find(|line| line.starts_with(RUN_ID)).unwrap();
    for cell in ["homebased", "build-1", "do-small", "open", "1/2", "$0.0714"] {
        assert!(row.contains(cell), "{row}");
    }
    assert!(
        text.contains("warning: incomplete: 1 run(s) did not answer"),
        "{text}"
    );
    assert!(
        text.contains("run_ffffffffffffffffffffffff app=homebased name=lost"),
        "{text}"
    );

    assert!(
        home.run(
            &[
                "machines",
                "runs",
                "--all",
                "--since",
                "2026-11-30T15:00:00Z"
            ],
            &vars
        )
        .status
        .success()
    );
    assert_eq!(
        machines.seen().last().unwrap().target,
        "/v1/runs?state=all&since=2026-11-30T15:00:00Z"
    );
    assert!(
        home.run(&["machines", "runs", "--all"], &vars)
            .status
            .success()
    );
    let target = machines.seen().last().unwrap().target.clone();
    assert!(
        target.starts_with("/v1/runs?state=all&since=20"),
        "{target}"
    );

    let output = home.run(&["machines", "runs", "--since", "7d"], &vars);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("--since needs --all"));

    let report = json_out(&home.run(&["machines", "runs", "--all", "--json"], &vars));
    assert_eq!(report["complete"], false);
    assert_eq!(report["unanswered"][0]["name"], "lost");
    assert_eq!(report["runs"][0]["run_id"], RUN_ID);
}

#[test]
fn machines_spend_needs_the_operator_token() {
    let machines = machines_worker(true, true, false);
    let home = Home::new();
    let output = home.run(
        &["machines", "spend"],
        &machines_env(&machines.url, MACHINES_CLIENT),
    );
    assert_eq!(output.status.code(), Some(2));
    let error = stderr(&output);
    assert!(
        error.contains("needs the machines operator token"),
        "{error}"
    );
    assert!(
        error.contains("CLOUDLEASE_MACHINES_OPERATOR_TOKEN"),
        "{error}"
    );
    assert!(
        machines
            .seen()
            .iter()
            .all(|seen| !seen.target.starts_with("/v1/spend"))
    );

    let vars = machines_env(&machines.url, MACHINES_OPERATOR);
    let output = home.run(
        &["machines", "spend", "--since", "2026-12-06T16:00:00Z"],
        &vars,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        machines.seen().last().unwrap().target,
        "/v1/spend?since=2026-12-06T16:00:00Z"
    );
    let text = stdout(&output);
    let row = text
        .lines()
        .find(|line| line.starts_with("digitalocean"))
        .unwrap();
    assert!(row.contains("$0.0714"), "{row}");
    assert!(text.contains("warning: incomplete"), "{text}");

    assert!(home.run(&["machines", "spend"], &vars).status.success());
    let target = machines.seen().last().unwrap().target.clone();
    assert!(target.starts_with("/v1/spend?since=20"), "{target}");

    let report = json_out(&home.run(&["machines", "spend", "--json"], &vars));
    assert_eq!(report["scope"], "machines_spend");
    assert_eq!(report["auth_scope"], json!({"role": "operator"}));
    assert_eq!(report["providers"][0]["provider"], "digitalocean");
    assert_eq!(report["complete"], false);
}

#[test]
fn empty_queue_profiles_say_what_profiles_are() {
    let queue = queue_worker(json!([]));
    let home = Home::new();
    let vars = [
        ("CLOUDLEASE_QUEUE_URL", queue.url.as_str()),
        ("CLOUDLEASE_QUEUE_OPERATOR_TOKEN", QUEUE_OPERATOR),
    ];
    let output = home.run(&["queue", "profiles", "list"], &vars);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "No worker profiles on queue Worker {} (these describe Vast.ai/Modal managed queue \
             pools; for cloud machine classes run `cloudlease machines classes` or `homebased \
             pool`).\n",
            queue.url
        )
    );
    let report = json_out(&home.run(&["queue", "profiles", "list", "--json"], &vars));
    let expected: BTreeMap<&str, Value> = BTreeMap::from([
        ("scope", json!("queue_worker_profiles")),
        ("endpoint", json!(queue.url)),
        ("profiles", json!([])),
        ("next_after_profile_id", Value::Null),
    ]);
    for (key, value) in expected {
        assert_eq!(report[key], value, "{key}");
    }
    assert!(
        report["scope_description"]
            .as_str()
            .unwrap()
            .contains("Vast.ai and Modal")
    );

    // the old env names still reach the queue Worker
    let legacy = [
        ("CLOUDECK_API_BASE_URL", queue.url.as_str()),
        ("CLOUDLEASE_OPERATOR_TOKEN", QUEUE_OPERATOR),
    ];
    assert!(
        home.run(&["queue", "profiles", "list"], &legacy)
            .status
            .success()
    );
}

#[test]
fn empty_worker_list_names_its_queue_and_endpoint() {
    let queue_id = "01912345-6789-7abc-8def-0123456789ab";
    let worker = FakeWorker::start(|target, _| match path_of(target) {
        "/v1/work" => (
            200,
            json!({"version": 3, "result": "worker_summaries", "payload": []}),
        ),
        _ => (
            404,
            json!({"error": "not_found", "message": "unknown route"}),
        ),
    });
    let home = Home::new();
    let vars = [
        ("CLOUDLEASE_QUEUE_URL", worker.url.as_str()),
        ("CLOUDLEASE_QUEUE_OPERATOR_TOKEN", QUEUE_OPERATOR),
    ];
    let output = home.run(&["worker", "list", queue_id], &vars);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "No workers have registered for queue {queue_id} on queue Worker {} (external or \
             Vast.ai/Modal pool workers of this queue; for cloud machines run `cloudlease \
             machines runs`).\n",
            worker.url
        )
    );
    let report = json_out(&home.run(&["worker", "list", queue_id, "--json"], &vars));
    assert_eq!(report["scope"], "queue_workers");
    assert_eq!(report["endpoint"], worker.url);
    assert_eq!(report["queue_id"], queue_id);
    assert_eq!(report["workers"], json!([]));
}

#[test]
fn queue_profiles_list_rows_and_survive_an_unusable_admin_token() {
    let profile = json!({
        "profile": {
            "profile_id": "modal-cpu",
            "provider": {"provider": "modal", "app_name": "cloudeck-workers",
                "runtime": "sandbox", "region": "us-east"},
            "image": {"repository": "registry.example/worker", "digest": "1".repeat(64)},
            "command": ["/usr/local/bin/worker"], "cpu_millis": 2000, "memory_mib": 4096,
            "timeout_seconds": 3600, "network": "egress", "registry_auth_secret": null,
            "allowed_secrets": [], "capacity_limit": 4, "capability_digest": "07".repeat(32)
        },
        "profile_digest": "a".repeat(64),
        "created_at_unix_seconds": 1_765_000_000
    });
    let queue = queue_worker(json!([profile]));
    let home = Home::new();
    // the admin token is malformed, but listing profiles needs only the operator token
    let vars = [
        ("CLOUDLEASE_QUEUE_URL", queue.url.as_str()),
        ("CLOUDLEASE_QUEUE_OPERATOR_TOKEN", QUEUE_OPERATOR),
        ("CLOUDLEASE_QUEUE_ADMIN_TOKEN", "short"),
    ];
    let output = home.run(&["queue", "profiles", "list"], &vars);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "profile modal-cpu provider=modal image=registry.example/worker@sha256:{} cpu=2000m",
            "1".repeat(64)
        )),
        "{text}"
    );

    // status still uses the operator token and names the unusable one
    let report = json_out(&home.run(&["status", "--json"], &vars));
    assert_eq!(report["queue"]["state"], "ready", "{report}");
    assert!(
        report["queue"]["unusable_token"]
            .as_str()
            .unwrap()
            .contains("CLOUDLEASE_QUEUE_ADMIN_TOKEN"),
        "{report}"
    );
}

#[test]
fn status_calls_a_worker_with_failing_health_degraded() {
    let machines = FakeWorker::start(|target, bearer| match path_of(target) {
        "/v1/health" => {
            let mut report = health();
            report["ok"] = json!(false);
            report["aws"] = json!(false);
            (503, report)
        }
        "/v1/classes" => (200, classes(scope_for(bearer).unwrap(), true)),
        "/v1/runs" => (
            200,
            json!({
                "version": "0.1.0+0123456789ab", "scope": scope_for(bearer).unwrap(),
                "filter": {"state": "active"}, "as_of": "2026-12-07T16:00:00Z",
                "complete": true, "runs": [], "unanswered": []
            }),
        ),
        _ => (404, json!({})),
    });
    let queue = FakeWorker::start(|target, _| match path_of(target) {
        "/v1/ready" => (503, json!({"ready": false})),
        // a gateway without its settings refuses its other routes too
        _ => (
            503,
            json!({"error": "not_configured", "message": "the gateway lacks a setting"}),
        ),
    });
    let home = Home::new();
    let mut vars = machines_env(&machines.url, MACHINES_OPERATOR);
    vars.extend([
        ("CLOUDLEASE_QUEUE_URL", queue.url.as_str()),
        ("CLOUDLEASE_QUEUE_OPERATOR_TOKEN", QUEUE_OPERATOR),
    ]);
    let output = home.run(&["status", "--json"], &vars);
    assert!(output.status.success(), "{}", stderr(&output));
    let report = json_out(&output);
    assert_eq!(report["machines"]["state"], "degraded", "{report}");
    assert_eq!(report["machines"]["health"]["http_status"], 503);
    assert_eq!(report["machines"]["class_count"], 2);
    assert_eq!(report["queue"]["state"], "not_ready", "{report}");
    assert_eq!(report["queue"]["role"], "operator");
    let text = stdout(&home.run(&["status"], &vars));
    assert!(text.contains("machines Worker: DEGRADED at"), "{text}");
    assert!(text.contains("queue Worker: NOT ready at"), "{text}");
    // the readiness answer is the diagnosis; no other route is read
    assert!(
        queue
            .seen()
            .iter()
            .all(|seen| path_of(&seen.target) == "/v1/ready")
    );
}

#[test]
fn status_reports_a_config_path_that_is_not_utf8() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

    let home = Home::new();
    let path = home.path().join(OsStr::from_bytes(b"conf\xffig.toml"));
    let output = Command::new(env!("CARGO_BIN_EXE_cloudlease"))
        .arg("--config")
        .arg(&path)
        .args(["status", "--json"])
        .current_dir(home.path())
        .env_clear()
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let report = json_out(&output);
    assert_eq!(
        report["config"]["resolved_path"],
        path.to_string_lossy().as_ref()
    );
}

const REPORT_START: &str = "2026-12-07T15:00:00Z";
const REPORT_END: &str = "2026-12-07T16:00:00Z";

fn saved_check(lease: u16, at: &str) -> Value {
    json!({"lease_id":format!("{RUN_ID}-{lease}"),"recorded_at":at,
        "window":{"logical_cpus":16,"samples":30,"average_millicpus":2150,
        "p90_millicpus":2900,"peak_millicpus":3201,"peak_memory_mib":6401}})
}

fn report_worker(checks: Vec<Value>, complete: bool, aws: Option<Value>) -> FakeWorker {
    FakeWorker::start(move |target, bearer| {
        let Some(scope) = scope_for(bearer) else {
            return unauthorized();
        };
        if target == "/v1/classes" {
            return (200, aws.clone().unwrap());
        }
        let Some(since) = target.strip_prefix("/v1/runs?state=all&since=") else {
            return (404, json!({}));
        };
        let mut run = run_summary();
        run["class"] = json!(if aws.is_some() { "aws-16c" } else { "gcp-16c" });
        run["provider"] = json!(if aws.is_some() { "aws" } else { "gcp" });
        run["state"] = json!("released");
        run["ended_at"] = json!(REPORT_END);
        run["live_machines"] = json!(0);
        run["per_hour_usd"] = json!("0.000000");
        run["cpu_checks"] = json!(checks);
        let mut missing = unanswered();
        missing["error"] = json!(format!("timeout {MACHINES_CLIENT}"));
        (
            200,
            json!({"scope":scope,"version":"0.4.0","as_of":REPORT_END,"complete":complete,
            "filter":{"state":"all","since":since},"runs":[run],
            "unanswered":if complete{json!([])}else{json!([missing])}}),
        )
    })
}

fn saved_report(worker: &FakeWorker, view: &str) -> Value {
    let output = Home::new().run(
        &["report", view, "--since", REPORT_START, "--json"],
        &machines_env(&worker.url, MACHINES_CLIENT),
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!stdout(&output).contains(MACHINES_CLIENT));
    json_out(&output)
}

#[test]
fn history_filters_receipt_times_inclusively_and_keeps_missing_ram() {
    let mut end = saved_check(1, REPORT_END);
    end["window"]["peak_memory_mib"] = Value::Null;
    let worker = report_worker(
        vec![
            saved_check(1, "2026-12-07T16:00:00.001Z"),
            end,
            saved_check(1, REPORT_START),
            saved_check(2, "2026-12-07T14:59:59.999Z"),
        ],
        true,
        None,
    );
    let report = saved_report(&worker, "history");
    assert_eq!(report["check_count"], 2);
    assert_eq!(report["runs_with_checks"], 1);
    assert_eq!(report["leases"].as_array().unwrap().len(), 1);
    let row = &report["leases"][0];
    assert_eq!(row["run_id"], RUN_ID);
    assert_eq!(row["class"], "gcp-16c");
    assert_eq!(row["app"], "homebased");
    assert_eq!(row["state"], "released");
    assert_eq!(row["checks"][0]["recorded_at"], REPORT_END);
    assert_eq!(row["checks"][0]["window"]["peak_memory_mib"], Value::Null);
    assert_eq!(row["checks"][1], saved_check(1, REPORT_START));
    let text = stdout(&Home::new().run(
        &["report", "history", "--since", REPORT_START],
        &machines_env(&worker.url, MACHINES_CLIENT),
    ));
    assert!(
        text.contains("peak RAM unknown") && text.contains("p90 2.900"),
        "{text}"
    );
}

#[test]
fn sizing_separates_leases_and_protects_peaks_and_missing_data() {
    let mut checks = Vec::new();
    for lease in 1..=7 {
        let mut end = saved_check(lease, REPORT_END);
        let window = &mut end["window"];
        match lease {
            1 => {
                window["p90_millicpus"] = json!(3000);
                window["average_millicpus"] = json!(2500);
            }
            2 => window["peak_millicpus"] = json!(15900),
            3 => window["peak_memory_mib"] = Value::Null,
            4 => window["samples"] = json!(10),
            5 => window["logical_cpus"] = json!(8),
            6 => {
                window["average_millicpus"] = json!(14000);
                window["p90_millicpus"] = json!(15000);
                window["peak_millicpus"] = json!(15800);
            }
            _ => {}
        }
        checks.push(end);
        if lease != 7 {
            checks.push(saved_check(lease, REPORT_START));
        }
    }
    let worker = report_worker(checks, true, None);
    let report = saved_report(&worker, "sizing");
    let leases = &report["leases"];
    let trial = &leases[0]["sizing"];
    assert_eq!(trial["action"], "try_smaller");
    assert_eq!(trial["windows"], 2);
    assert_eq!(trial["samples"], 60);
    assert_eq!(trial["max_average_millicpus"], 2500);
    assert_eq!(trial["max_p90_millicpus"], 3000);
    assert_eq!(trial["peak_millicpus"], 3201);
    assert_eq!(trial["candidate_cpus"], 5);
    assert_eq!(trial["minimum_ram_mib"], 8002);
    assert_eq!(trial["candidate_class"], Value::Null);
    for index in [1, 5] {
        assert_eq!(leases[index]["sizing"]["action"], "retain");
    }
    for index in [2, 3, 4, 6] {
        assert_eq!(leases[index]["sizing"]["action"], "collect_more");
    }
    assert_eq!(leases[2]["sizing"]["peak_memory_mib"], Value::Null);
    assert_eq!(leases[4]["sizing"]["logical_cpus"], Value::Null);
    let text = stdout(&Home::new().run(
        &["report", "sizing", "--since", REPORT_START],
        &machines_env(&worker.url, MACHINES_CLIENT),
    ));
    assert!(
        text.contains("Try 5 CPUs and at least 8002 MiB RAM")
            && text.contains("Retain.")
            && text.contains("Collect more data."),
        "{text}"
    );
}

#[test]
fn reports_show_incomplete_empty_and_bounded_history() {
    let worker = report_worker(
        vec![saved_check(1, REPORT_END), saved_check(1, REPORT_START)],
        false,
        None,
    );
    let report = saved_report(&worker, "sizing");
    assert_eq!(report["complete"], false);
    assert_eq!(report["unanswered"].as_array().unwrap().len(), 1);
    assert_eq!(report["leases"][0]["sizing"]["action"], "collect_more");
    let worker = report_worker(vec![saved_check(1, REPORT_END); 200], true, None);
    let report = saved_report(&worker, "sizing");
    assert_eq!(report["possibly_truncated_runs"], json!([RUN_ID]));
    assert!(
        report["leases"][0]["sizing"]["reason"]
            .as_str()
            .unwrap()
            .contains("200")
    );
    let worker = report_worker(vec![], true, None);
    for view in ["history", "sizing"] {
        let report = saved_report(&worker, view);
        assert_eq!(report["check_count"], 0);
        assert!(
            report["next_step"]
                .as_str()
                .unwrap()
                .contains("report usage")
        );
    }
}

fn aws_class(name: &str, price: &str, cpus: u32, memory: u32) -> Value {
    json!({"name":name,"provider":"aws","apps":["homebased"],"max_hours":12,"boot_grace_secs":600,
    "needs_raised_cap":false,"price_per_hour_usd":price,"specs":{
    "region":"us-east-1","architectures":["x86_64","arm64"],"vcpus":{"min":cpus,"max":cpus},
    "memory_gib":{"min":memory},"local_storage":{"mode":"excluded"},"min_network_gbps":null,
    "allow_burstable":false,"allow_bare_metal":false,"allow_accelerators":false,"exclude_types":[],
    "instance_types":["c6a.2xlarge"],"zones":["us-east-1a"],"pools":1,"root_volume_gib":200,
    "root_volume_performance":{"iops":6000,"throughput_mibps":500},
    "spot_max_price_usd":price}})
}

#[test]
fn sizing_only_names_a_cheaper_eligible_aws_class_with_proven_capacity() {
    let catalog = classes(scope_for(Some(MACHINES_CLIENT)).unwrap(), false);
    let mut choices = vec![
        aws_class("aws-16c", "0.930000", 16, 32),
        aws_class("aws-8c", "0.530000", 8, 16),
        aws_class("too-small", "0.280000", 4, 8),
        aws_class("low-ram", "0.290000", 8, 7),
    ];
    for (index, (path, value)) in [
        ("/apps", json!(["other"])),
        ("/needs_raised_cap", json!(true)),
        ("/specs/root_volume_gib", json!(50)),
        ("/specs/root_volume_performance/iops", json!(3000)),
        (
            "/specs/root_volume_performance/throughput_mibps",
            json!(125),
        ),
        ("/specs/architectures", json!(["arm64"])),
        ("/specs/allow_accelerators", json!(true)),
        ("/specs/local_storage", json!({"mode":"any"})),
        ("/specs/vcpus/max", Value::Null),
    ]
    .into_iter()
    .enumerate()
    {
        let mut class = aws_class(&format!("mismatch-{index}"), "0.300000", 8, 16);
        *class.pointer_mut(path).unwrap() = value;
        choices.push(class);
    }
    let check = |choices: &[Value]| {
        let mut catalog = catalog.clone();
        catalog["classes"] = json!(choices);
        let worker = report_worker(
            vec![saved_check(1, REPORT_END), saved_check(1, REPORT_START)],
            true,
            Some(catalog),
        );
        let report = saved_report(&worker, "sizing");
        assert_eq!(worker.seen()[1].bearer.as_deref(), Some(MACHINES_CLIENT));
        report["leases"][0]["sizing"].clone()
    };
    assert_eq!(check(&choices)["candidate_class"], "aws-8c");
    let mut pair = choices[..2].to_vec();
    pair[1]["specs"]["root_volume_performance"] = json!({"iops":8000,"throughput_mibps":750});
    assert_eq!(check(&pair)["candidate_class"], "aws-8c");
    for index in 0..2 {
        let mut legacy = pair.clone();
        legacy[index]["specs"]
            .as_object_mut()
            .unwrap()
            .remove("root_volume_performance");
        let trial = check(&legacy);
        assert_eq!(trial["candidate_cpus"], 5);
        assert_eq!(trial["candidate_class"], Value::Null);
    }
    choices[1]["price_per_hour_usd"] = json!("0.930000");
    let trial = check(&choices);
    assert_eq!(trial["candidate_class"], Value::Null);
    assert_eq!(trial["candidate_cpus"], 5);
}

#[test]
fn saved_reports_use_a_week_by_default_and_surface_read_errors() {
    use cloudlease_machines::time::Timestamp;
    use std::time::{SystemTime, UNIX_EPOCH};

    let worker = FakeWorker::start(|_, _| unauthorized());
    let home = Home::new();
    let vars = machines_env(&worker.url, MACHINES_CLIENT);
    let week_ago = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis()
            - 604_800_000
    };
    for view in ["history", "sizing"] {
        let before = week_ago();
        let output = home.run(&["report", view, "--json"], &vars);
        assert_eq!(output.status.code(), Some(3));
        assert!(!stderr(&output).contains(MACHINES_CLIENT));
        let seen = worker.seen();
        let since = seen
            .last()
            .unwrap()
            .target
            .strip_prefix("/v1/runs?state=all&since=")
            .unwrap();
        let millis = Timestamp::parse(since).unwrap().0.as_millis();
        assert!((before..=week_ago()).contains(&u128::from(millis)));
        assert_eq!(
            home.run(&["report", view, "--since", "0d"], &vars)
                .status
                .code(),
            Some(2)
        );
    }
    assert_eq!(worker.seen().len(), 2);
}

#[test]
fn overlapping_receipts_and_failed_catalog_reads_have_distinct_outcomes() {
    let overlap = report_worker(
        vec![
            saved_check(1, REPORT_END),
            saved_check(1, "2026-12-07T15:59:31Z"),
        ],
        true,
        None,
    );
    let report = saved_report(&overlap, "sizing");
    assert!(
        report["leases"][0]["sizing"]["reason"]
            .as_str()
            .unwrap()
            .contains("overlap")
    );
    let separate = report_worker(
        vec![
            saved_check(1, REPORT_END),
            saved_check(1, "2026-12-07T15:59:30Z"),
        ],
        true,
        Some(json!({})),
    );
    let report = saved_report(&separate, "sizing");
    let advice = &report["leases"][0]["sizing"];
    assert_eq!(advice["candidate_cpus"], 5);
    assert!(
        advice["reason"]
            .as_str()
            .unwrap()
            .contains("Catalog unavailable")
    );
}

#[test]
fn report_github_renders_metrics_and_enforces_operator_token() {
    let worker = FakeWorker::start(|target, bearer| match (path_of(target), bearer) {
        ("/v1/github/metrics", Some(MACHINES_OPERATOR)) => (
            200,
            json!({
                "version": "0.4.0+0123456789ab",
                "since": "2026-12-13T00:00:00Z",
                "as_of": "2026-12-14T00:00:00Z",
                "repo": "praveenperera/warpspec",
                "provider": "gcp",
                "complete": true,
                "timing": {
                    "queue_to_job_start": { "samples": 2, "missing": 0, "p50_secs": 45, "p90_secs": 80, "p95_secs": 80, "max_secs": 80, "mean_secs": 63 },
                    "coordinator_queue_wait": { "samples": 2, "missing": 0, "p50_secs": 2, "p90_secs": 4, "p95_secs": 4, "max_secs": 4, "mean_secs": 3 },
                    "webhook_ingest_delay": { "samples": 2, "missing": 0, "p50_secs": 1, "p90_secs": 2, "p95_secs": 2, "max_secs": 2, "mean_secs": 2 },
                    "job_total_duration": { "samples": 2, "missing": 0, "p50_secs": 210, "p90_secs": 300, "p95_secs": 300, "max_secs": 300, "mean_secs": 255 },
                    "job_execution_duration": { "samples": 2, "missing": 0, "p50_secs": 165, "p90_secs": 220, "p95_secs": 220, "max_secs": 220, "mean_secs": 193 },
                    "workflow_run_wall_clock": { "samples": 1, "missing": 0, "p50_secs": 310, "p90_secs": 310, "p95_secs": 310, "max_secs": 310, "mean_secs": 310 },
                    "completed_workflow_runs": 1,
                    "in_progress_workflow_runs": 0
                },
                "cold_start": {
                    "claim_to_provisioned": { "samples": 3, "missing": 0, "p50_secs": 9, "p90_secs": 14, "p95_secs": 14, "max_secs": 14, "mean_secs": 11 },
                    "vm_create_to_first_heartbeat": { "samples": 3, "missing": 0, "p50_secs": 28, "p90_secs": 35, "p95_secs": 35, "max_secs": 35, "mean_secs": 31 },
                    "vm_create_to_job_pickup": { "samples": 3, "missing": 0, "p50_secs": 40, "p90_secs": 52, "p95_secs": 52, "max_secs": 52, "mean_secs": 45 },
                    "claim_to_job_pickup": { "samples": 3, "missing": 0, "p50_secs": 43, "p90_secs": 58, "p95_secs": 58, "max_secs": 58, "mean_secs": 49 }
                },
                "cost": {
                    "pricing_basis": "estimated_ceiling_only",
                    "basis_note": "Estimated from configured class hourly ceilings (for GCP Spot, ceilings are ~2x live Spot rates; live GCP billing is not queried).",
                    "total_estimated_ceiling_usd": "0.090000",
                    "cost_per_successful_job_estimated_usd": "0.045000",
                    "cost_per_successful_job_complete": true,
                    "successful_job_runs_estimated_usd": "0.060000",
                    "failed_or_cancelled_job_runs_estimated_usd": "0.000000",
                    "spot_interrupted_runs_estimated_usd": "0.030000",
                    "boot_failed_or_idle_runs_estimated_usd": "0.000000",
                    "in_progress_or_other_runs_estimated_usd": "0.000000"
                },
                "compute_time": {
                    "total_vm_secs": 600,
                    "productive_success_secs": 380,
                    "failed_or_cancelled_job_secs": 0,
                    "in_progress_or_other_secs": 0,
                    "startup_overhead_secs": 80,
                    "teardown_overhead_secs": 20,
                    "spot_interrupted_secs": 120,
                    "boot_or_provision_failed_secs": 0,
                    "idle_unassigned_secs": 0,
                    "wasted_infra_secs": 220,
                    "productive_share_bps": 6333,
                    "wasted_infra_share_bps": 3667
                },
                "reliability": {
                    "total_jobs": 2,
                    "successful_jobs": 2,
                    "failed_jobs": 0,
                    "cancelled_jobs": 0,
                    "other_completed_jobs": 0,
                    "in_progress_jobs": 0,
                    "waiting_jobs": 0,
                    "policy_rejected_jobs": 0,
                    "queue_expired_jobs": 0,
                    "total_runner_attempts": 3,
                    "answered_runner_vms": 3,
                    "spot_interruptions": 1,
                    "spot_interruption_rate_bps": 3333,
                    "jobs_with_retries": 1,
                    "total_retry_attempts": 1,
                    "stockout_fallbacks": 0,
                    "requeued_after_executor_loss": 1,
                    "boot_or_provision_failures": 0,
                    "idle_canceled_runners": 0
                },
                "cache": {
                    "jobs_with_step_data": 2,
                    "jobs_missing_step_data": 0,
                    "jobs_with_cache_steps": 2,
                    "restore_duration": { "samples": 2, "missing": 0, "p50_secs": 14, "p90_secs": 18, "p95_secs": 18, "max_secs": 18, "mean_secs": 16 },
                    "save_duration": { "samples": 2, "missing": 0, "p50_secs": 9, "p90_secs": 12, "p95_secs": 12, "max_secs": 12, "mean_secs": 11 },
                    "failed_cache_steps": 0,
                    "hit_rate_measurable": false,
                    "note": "Derived from completed workflow_job webhook steps."
                },
                "by_class": [{
                    "provider": "gcp",
                    "class": "gcp-8c",
                    "runner_attempts": 3,
                    "successful_jobs": 2,
                    "spot_interruptions": 1,
                    "stockouts": 0,
                    "boot_or_provision_failures": 0,
                    "estimated_ceiling_usd": "0.090000",
                    "total_vm_secs": 600,
                    "wasted_infra_secs": 220,
                    "vm_create_to_first_heartbeat": { "samples": 3, "missing": 0, "p50_secs": 28, "p90_secs": 35, "p95_secs": 35, "max_secs": 35, "mean_secs": 31 },
                    "vm_create_to_job_pickup": { "samples": 3, "missing": 0, "p50_secs": 40, "p90_secs": 52, "p95_secs": 52, "max_secs": 52, "mean_secs": 45 }
                }],
                "missing_data": {
                    "unanswered_runs": 0,
                    "legacy_untracked_runs": 4,
                    "legacy_untracked_estimated_usd": "0.120000",
                    "runners_missing_first_heartbeat": 0,
                    "jobs_missing_github_timestamps": 0,
                    "jobs_missing_step_data": 0,
                    "runs_without_actual_billing": 3,
                    "retention_days": 30
                },
                "unanswered": []
            }),
        ),
        _ => unauthorized(),
    });

    let home = Home::new();
    // client-only token is refused locally before hitting the Worker
    let client_vars = machines_env(&worker.url, MACHINES_CLIENT);
    let refused = home.run(&["report", "github"], &client_vars);
    assert_eq!(refused.status.code(), Some(2));
    assert!(stderr(&refused).contains("operator token"));
    assert!(!stderr(&refused).contains(MACHINES_CLIENT));
    assert!(worker.seen().is_empty());

    // operator token reads /v1/github/metrics with query filters
    let op_vars = [
        ("CLOUDLEASE_MACHINES_URL", worker.url.as_str()),
        ("CLOUDLEASE_MACHINES_OPERATOR_TOKEN", MACHINES_OPERATOR),
    ];
    let text = home.run(
        &[
            "report",
            "github",
            "--since",
            "2026-12-13T00:00:00Z",
            "--repo",
            "praveenperera/warpspec",
            "--provider",
            "gcp",
        ],
        &op_vars,
    );
    assert_eq!(text.status.code(), Some(0), "stderr: {}", stderr(&text));
    let out = stdout(&text);
    assert!(out.contains("Queue -> job start"));
    assert!(out.contains("Total job duration (queue -> complete)"));
    assert!(out.contains("ESTIMATED CEILING ONLY"));
    assert!(out.contains("$0.045"));
    assert!(out.contains("Spot interruptions: 1 / 3 answered VMs (33.3%)"));
    assert!(out.contains("Cache hit/miss ratio: not measurable from GitHub webhooks"));
    assert!(out.contains("Legacy pre-metrics runs:         4"));

    let json_out = home.run(
        &[
            "report",
            "github",
            "--since",
            "2026-12-13T00:00:00Z",
            "--repo",
            "praveenperera/warpspec",
            "--provider",
            "gcp",
            "--json",
        ],
        &op_vars,
    );
    assert_eq!(json_out.status.code(), Some(0));
    let parsed: Value = serde_json::from_str(&stdout(&json_out)).unwrap();
    assert_eq!(
        parsed["cost"]["cost_per_successful_job_estimated_usd"],
        "0.045000"
    );
    assert_eq!(parsed["reliability"]["spot_interruptions"], 1);
    assert_eq!(parsed["cache"]["hit_rate_measurable"], false);

    let seen = worker.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[0].target,
        "/v1/github/metrics?since=2026-12-13T00%3A00%3A00Z&repo=praveenperera%2Fwarpspec&provider=gcp"
    );
}
