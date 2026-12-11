//! Mints a run's credentials against a fake STS, stages the run into a fake S3 with
//! `cloudlease stage`, pulls it with `cloudlease pull` from a fake CloudFront origin that
//! checks the signature, and checks the round trip, the BLAKE3 metadata, manifest and
//! ASSEMBLE, restaging, reruns, ranged and resumed downloads, refusals and the URL signature.
//! Touches no AWS account
//!
//! Every command runs with a `PATH` holding nothing at all, so none of them needs another
//! tool installed (T-B1 to T-B5). That no hash ever maps a file (T-P02) is a build
//! property: blake3 is built without its `mmap` feature (`cargo tree -e features -i blake3`)
//!
//! IDs in comments (T-*, N-*) label the assertions

#[path = "staging/fakes.rs"]
mod fakes;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use cloudlease_cli::pull::sign::{Domain, KeyPairId, UrlSigner};
use cloudlease_cli::types::{RunName, StagePrefix};
use tempfile::TempDir;

use crate::fakes::{DOMAIN, EXPIRATION, Fakes, Fault, FaultKind, KEY_PAIR_ID, OriginMode, lock};

const POLICY: &str = r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["s3:AbortMultipartUpload","s3:DeleteObject","s3:GetObject","s3:ListMultipartUploadParts","s3:PutObject"],"Resource":"arn:aws:s3:::bucket/staging/run-1/*","Condition":{"StringEquals":{"aws:SourceVpce":"vpce-0123456789abcdef0"}}},{"Effect":"Allow","Action":"s3:ListBucket","Resource":"arn:aws:s3:::bucket","Condition":{"StringEquals":{"aws:SourceVpce":"vpce-0123456789abcdef0"},"StringLike":{"s3:prefix":"staging/run-1/*"}}}]}"#;

const ENV_FILE: &str = "STAGE_BUCKET=bucket\nSTAGE_REGION=us-east-1\nSTAGE_PREFIX=staging/\nSTAGE_RUN=run-1\nAWS_ACCESS_KEY_ID=ASIAFAKE\nAWS_SECRET_ACCESS_KEY=fake-secret\nAWS_SESSION_TOKEN=fake-token\n";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// Bytes that differ per seed, from BLAKE3's extendable output
fn bytes(seed: &str, len: usize) -> Vec<u8> {
    let mut out = vec![0; len];
    blake3::Hasher::new()
        .update(seed.as_bytes())
        .finalize_xof()
        .fill(&mut out);
    out
}

fn b3(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[track_caller]
fn ok(output: Output) -> Output {
    assert!(
        output.status.success(),
        "expected success, got {:?}\nstdout: {}\nstderr: {}",
        output.status,
        stdout(&output),
        stderr(&output)
    );
    output
}

#[track_caller]
fn fails(output: Output) -> Output {
    assert_eq!(
        output.status.code(),
        Some(1),
        "expected exit 1\nstdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    output
}

fn meta(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

struct Harness {
    fakes: Fakes,
    temp: TempDir,
}

impl Harness {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        for dir in ["bin", "home", "src"] {
            fs::create_dir_all(temp.path().join(dir)).unwrap();
        }
        fs::write(temp.path().join("aws-config"), "").unwrap();
        Self {
            fakes: Fakes::start(),
            temp,
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.temp.path().join(rel)
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }

    /// The binary with an empty `PATH` and no AWS profile, IMDS credentials or home config
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cloudlease"));
        command
            .env_clear()
            .env("PATH", self.path("bin"))
            .env("HOME", self.path("home"))
            .env("AWS_CONFIG_FILE", self.path("aws-config"))
            .env("AWS_SHARED_CREDENTIALS_FILE", self.path("aws-config"))
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .stdin(Stdio::null());
        command
    }

    fn mint(&self, run: &str, out: &OsStr, extra: &[(&str, &str)]) -> Output {
        self.command()
            .envs([
                ("STAGE_BUCKET", "bucket"),
                ("STAGE_REGION", "us-east-1"),
                ("STAGE_PREFIX", "staging/"),
                ("STAGE_VPC_ENDPOINT", "vpce-0123456789abcdef0"),
                ("AWS_ACCESS_KEY_ID", "AKIAOPERATOR"),
                ("AWS_SECRET_ACCESS_KEY", "operator-secret"),
                ("AWS_ENDPOINT_URL_STS", &self.fakes.sts),
            ])
            .envs(extra.iter().copied())
            .args([
                OsStr::new("stage"),
                OsStr::new("mint"),
                OsStr::new(run),
                out,
            ])
            .output()
            .unwrap()
    }

    /// The env lines a run's machines get, as `stage mint` writes them
    fn minted(&self, run: &str) -> Vec<(String, String)> {
        let file = self.path(&format!("{run}.env"));
        ok(self.mint(run, file.as_os_str(), &[]));
        fs::read_to_string(file)
            .unwrap()
            .lines()
            .map(|line| {
                let (name, value) = line.split_once('=').unwrap();
                (name.to_owned(), value.to_owned())
            })
            .collect()
    }

    fn stage_command(&self, run: &str, extra: &[(&str, &str)]) -> Command {
        let mut command = self.command();
        command
            .envs([
                ("STAGE_BUCKET", "bucket"),
                ("STAGE_REGION", "us-east-1"),
                ("STAGE_PREFIX", "staging/"),
                ("STAGE_RUN", run),
                ("AWS_ACCESS_KEY_ID", "ASIAFAKE"),
                ("AWS_SECRET_ACCESS_KEY", "fake-secret"),
                ("AWS_SESSION_TOKEN", "fake-token"),
                ("STAGE_S3_ENDPOINT", &self.fakes.s3),
                ("STAGE_IMDS_URL", &self.fakes.imds),
                // smaller parts only exercise the split in tests
                ("STAGE_PART_BYTES", "1000000"),
                ("STAGE_RETRY_DELAY_MS", "1"),
            ])
            .envs(extra.iter().copied())
            .arg("stage");
        command
    }

    fn stage(&self, run: &str, args: &[&OsStr]) -> Output {
        self.stage_with(run, &[], args)
    }

    fn stage_with(&self, run: &str, extra: &[(&str, &str)], args: &[&OsStr]) -> Output {
        self.stage_command(run, extra).args(args).output().unwrap()
    }

    fn put(&self, run: &str, file: &Path, name: Option<&str>) -> Output {
        let mut args = vec![OsStr::new("put"), file.as_os_str()];
        args.extend(name.map(OsStr::new));
        self.stage(run, &args)
    }

    fn seal(&self, run: &str) -> String {
        let output = ok(self.stage(run, &[OsStr::new("seal")]));
        let printed = stdout(&output);
        printed.strip_suffix('\n').unwrap().to_owned()
    }

    fn pull_command(&self, extra: &[(&str, &str)]) -> Command {
        let mut command = self.command();
        command
            .envs([
                ("STAGE_DOMAIN", DOMAIN),
                ("STAGE_KEY_PAIR_ID", KEY_PAIR_ID),
                ("STAGE_ORIGIN", &self.fakes.origin),
                ("STAGE_RETRY_DELAY_MS", "1"),
            ])
            .env("STAGE_PRIVATE_KEY", fixture("signer.pem"))
            .envs(extra.iter().copied())
            .arg("pull");
        command
    }

    fn pull(&self, run: &str, out: &Path, extra: &[(&str, &str)]) -> Output {
        self.pull_command(extra).arg(run).arg(out).output().unwrap()
    }

    /// Stages the sample run: two whole files, and two split ones
    fn stage_sample(&self, run: &str) -> Sample {
        let src = self.path(&format!("sample-{run}"));
        let files = [
            ("a.bin", 700),
            ("sub/b.bin", 300),
            ("big.bin", 2_500_000),
            ("c.bin", 1_500_000),
        ];
        for (name, len) in files {
            let path = src.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes(&format!("{run}/{name}"), len)).unwrap();
            ok(self.put(run, &path, Some(name)));
        }
        Sample {
            sums_b3: self.seal(run),
            src,
        }
    }

    /// Writes objects and a `BLAKE3SUMS` listing them straight into the bucket, as a bucket
    /// nobody trusts might hold them
    fn publish(&self, run: &str, objects: &[(&str, &[u8])], sums: &str) {
        for (name, body) in objects {
            self.fakes.put(
                &format!("staging/{run}/{name}"),
                body,
                &[("blake3", &b3(body))],
            );
        }
        self.fakes
            .put(&format!("staging/{run}/BLAKE3SUMS"), sums.as_bytes(), &[]);
    }
}

struct Sample {
    src: PathBuf,
    sums_b3: String,
}

impl Sample {
    #[track_caller]
    fn same(&self, out: &Path) {
        for name in ["a.bin", "sub/b.bin", "big.bin", "c.bin"] {
            assert!(
                fs::read(self.src.join(name)).unwrap() == fs::read(out.join(name)).unwrap(),
                "{name} should arrive byte for byte"
            );
        }
    }
}

fn line_for(name: &str, body: &[u8]) -> String {
    format!("{}  {name}\n", b3(body))
}

// T-M1 to T-M5, N-M1: the session policy reaches one run's prefix, through the endpoint only
#[test]
fn mint_writes_one_runs_credentials_to_a_private_env_file() {
    let h = Harness::new();
    let env_file = h.path("run-1.env");
    let output = ok(h.mint("run-1", env_file.as_os_str(), &[]));
    // T-M1
    assert_eq!(
        fs::metadata(&env_file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // T-M3, all seven lines byte for byte
    assert_eq!(fs::read_to_string(&env_file).unwrap(), ENV_FILE);
    assert_eq!(stdout(&output), "");
    assert_eq!(
        stderr(&output),
        format!("cloudlease stage mint: credentials for run run-1 expire {EXPIRATION}\n")
    );
    // T-M4, byte for byte and field by field
    let calls = lock(&h.fakes.state.sts_calls).clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["Action"], "GetFederationToken");
    assert_eq!(calls[0]["Name"], "stage-run-1");
    assert_eq!(calls[0]["DurationSeconds"], "43200");
    assert_eq!(calls[0]["Policy"], POLICY);
    let policy: serde_json::Value = serde_json::from_str(&calls[0]["Policy"]).unwrap();
    let (objects, listing) = (&policy["Statement"][0], &policy["Statement"][1]);
    assert_eq!(objects["Resource"], "arn:aws:s3:::bucket/staging/run-1/*");
    let actions = objects["Action"].as_array().unwrap();
    assert!(!actions.contains(&"s3:DeleteBucket".into()) && !actions.contains(&"s3:*".into()));
    assert_eq!(
        objects["Condition"]["StringEquals"]["aws:SourceVpce"],
        "vpce-0123456789abcdef0"
    );
    assert_eq!(listing["Resource"], "arn:aws:s3:::bucket");
    assert_eq!(
        listing["Condition"]["StringLike"]["s3:prefix"],
        "staging/run-1/*"
    );
    assert_eq!(
        listing["Condition"]["StringEquals"]["aws:SourceVpce"],
        "vpce-0123456789abcdef0"
    );

    // T-M2: a new file replaces the old, so its looser mode never carries over
    let loose = h.write("loose.env", b"old\n");
    fs::set_permissions(&loose, fs::Permissions::from_mode(0o644)).unwrap();
    ok(h.mint("run-1", loose.as_os_str(), &[]));
    assert_eq!(
        fs::metadata(&loose).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read_to_string(&loose).unwrap(), ENV_FILE);
    let leftovers: Vec<_> = fs::read_dir(h.temp.path())
        .unwrap()
        .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
        .filter(|name| name.contains(".env."))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

    // `-` writes to stdout, for ssh
    let output = ok(h.mint("run-1", OsStr::new("-"), &[("STAGE_HOURS", "36")]));
    assert_eq!(stdout(&output), ENV_FILE);
    assert_eq!(
        lock(&h.fakes.state.sts_calls)[2]["DurationSeconds"],
        "129600"
    );

    // the federated user's name is cut to the 32 characters STS allows
    let long = "r".repeat(40);
    ok(h.mint(&long, OsStr::new("-"), &[]));
    assert_eq!(
        lock(&h.fakes.state.sts_calls)[3]["Name"],
        format!("stage-{}", "r".repeat(26))
    );

    // T-M5 and the other refusals happen before STS is asked for anything
    let refusals = [
        (
            "../run",
            vec![],
            "run must be letters, digits, '.', '_' and '-': ../run",
        ),
        (
            "run-1",
            vec![("STAGE_HOURS", "0")],
            "STAGE_HOURS must be 1 to 36",
        ),
        (
            "run-1",
            vec![("STAGE_HOURS", "37")],
            "STAGE_HOURS must be 1 to 36",
        ),
        (
            "run-1",
            vec![("STAGE_HOURS", "x")],
            "STAGE_HOURS must be 1 to 36",
        ),
        (
            "run-1",
            vec![("STAGE_REGION", "us-east-1\nX=1")],
            "STAGE_REGION is not an AWS region: us-east-1\nX=1",
        ),
        (
            "run-1",
            vec![("STAGE_VPC_ENDPOINT", "")],
            "STAGE_VPC_ENDPOINT is required",
        ),
    ];
    for (run, extra, message) in refusals {
        let output = fails(h.mint(run, h.path("bad.env").as_os_str(), &extra));
        assert_eq!(
            stderr(&output),
            format!("cloudlease stage mint: {message}\n")
        );
        assert!(!h.path("bad.env").exists());
    }
    let missing_dir = h.path("missing/run-1.env");
    let output = fails(h.mint("run-1", missing_dir.as_os_str(), &[]));
    assert!(
        stderr(&output).starts_with(&format!(
            "cloudlease stage mint: cannot write {}: ",
            missing_dir.display()
        )),
        "{}",
        stderr(&output)
    );
    assert_eq!(lock(&h.fakes.state.sts_calls).len(), 4);
}

// staging the sample run, whole and split
#[test]
fn stage_uploads_whole_and_split_files_with_their_hashes() {
    let h = Harness::new();
    let env = h.minted("run-1");
    let with_env = |run: &str, extra: &[(&str, &str)], args: &[&OsStr]| {
        let mut command = h.command();
        command
            .envs(
                env.iter()
                    .map(|(name, value)| (name.as_str(), value.as_str())),
            )
            .env("STAGE_RUN", run)
            .env("STAGE_S3_ENDPOINT", &h.fakes.s3)
            .env("STAGE_PART_BYTES", "1000000")
            .env("STAGE_RETRY_DELAY_MS", "1")
            .envs(extra.iter().copied())
            .arg("stage")
            .args(args)
            .output()
            .unwrap()
    };
    let run = |args: &[&OsStr]| with_env("run-1", &[], args);
    let put = |file: &Path, name: Option<&str>| {
        let mut args = vec![OsStr::new("put"), file.as_os_str()];
        args.extend(name.map(OsStr::new));
        run(&args)
    };
    let a = h.write("src/a.bin", &bytes("a", 700));
    let b = h.write("src/sub/b.bin", &bytes("b", 300));
    let big = h.write("src/big.bin", &bytes("big", 2_500_000));
    let c = h.write("src/c.bin", &bytes("c", 1_500_000));
    symlink("a.bin", h.path("src/link.bin")).unwrap();

    assert_eq!(stdout(&ok(put(&a, None))), "staged: staging/run-1/a.bin\n");
    ok(put(&b, Some("sub/b.bin")));
    assert_eq!(
        stdout(&ok(put(&big, None))),
        "staged: staging/run-1/big.bin.part-0000\nstaged: staging/run-1/big.bin.part-0001\nstaged: staging/run-1/big.bin.part-0002\n"
    );
    // T-S1
    let staged = |name: &str| format!("staging/run-1/{name}");
    assert!(h.fakes.exists(&staged("big.bin.part-0002")));
    assert!(!h.fakes.exists(&staged("big.bin.part-0003")));
    assert!(!h.fakes.exists(&staged("big.bin")));
    // T-S2: each part holds exactly its range
    let big_bytes = fs::read(&big).unwrap();
    assert_eq!(
        h.fakes.body(&staged("big.bin.part-0000")).unwrap(),
        big_bytes[..1_000_000]
    );
    assert_eq!(
        h.fakes.body(&staged("big.bin.part-0001")).unwrap(),
        big_bytes[1_000_000..2_000_000]
    );
    assert_eq!(
        h.fakes.body(&staged("big.bin.part-0002")).unwrap(),
        big_bytes[2_000_000..]
    );

    // T-S3, T-S4: a symlink stages its target's bytes as one object named after the link
    ok(with_env(
        "run-8",
        &[],
        &[OsStr::new("put"), h.path("src/link.bin").as_os_str()],
    ));
    let a_bytes = fs::read(&a).unwrap();
    assert_eq!(h.fakes.body("staging/run-8/link.bin").unwrap(), a_bytes);
    assert_eq!(
        h.fakes.meta("staging/run-8/link.bin").unwrap(),
        meta(&[("blake3", &b3(&a_bytes))])
    );
    // T-S5
    assert_eq!(
        stdout(&ok(put(&a, None))),
        "already staged: staging/run-1/a.bin\n"
    );
    // T-S6, T-S7, T-S8: has answers with its exit code alone
    for name in ["sub/b.bin", "big.bin"] {
        let output = ok(run(&[OsStr::new("has"), OsStr::new(name)]));
        assert_eq!(
            (stdout(&output), stderr(&output)),
            (String::new(), String::new())
        );
    }
    let output = fails(run(&[OsStr::new("has"), OsStr::new("missing.bin")]));
    assert_eq!(
        (stdout(&output), stderr(&output)),
        (String::new(), String::new())
    );
    // T-S9, T-S10
    let output = fails(put(&a, Some("../escape")));
    assert_eq!(
        stderr(&output),
        "cloudlease stage: name must not have a '.' or '..' segment: ../escape\n"
    );
    let output = fails(put(&a, Some("BLAKE3SUMS")));
    assert_eq!(
        stderr(&output),
        "cloudlease stage: BLAKE3SUMS is reserved for the seal\n"
    );
    // T-S11: no session token, no upload
    fails(with_env(
        "run-1",
        &[("AWS_SESSION_TOKEN", "")],
        &[OsStr::new("put"), c.as_os_str()],
    ));
    assert!(h.fakes.keys("staging/run-1/c.bin").is_empty());

    // T-S12: a split file that shrinks drops its extra parts
    ok(put(&c, None));
    assert!(h.fakes.exists(&staged("c.bin.part-0001")));
    let big_bytes = bytes("big-2", 1_500_000);
    fs::write(&big, &big_bytes).unwrap();
    ok(put(&big, None));
    assert!(h.fakes.exists(&staged("big.bin.part-0001")));
    assert!(!h.fakes.exists(&staged("big.bin.part-0002")));
    // T-S13: one staged whole after being split drops all of them
    let c_bytes = bytes("c-2", 900);
    fs::write(&c, &c_bytes).unwrap();
    ok(put(&c, None));
    assert_eq!(h.fakes.body(&staged("c.bin")).unwrap(), c_bytes);
    assert!(h.fakes.keys("staging/run-1/c.bin.part-").is_empty());

    // T-S17, T-S18
    assert_eq!(
        h.fakes.meta(&staged("a.bin")).unwrap(),
        meta(&[("blake3", &b3(&a_bytes))])
    );
    assert_eq!(
        h.fakes.meta(&staged("big.bin.part-0001")).unwrap(),
        meta(&[
            ("blake3", &b3(&big_bytes[1_000_000..])),
            ("whole-blake3", &b3(&big_bytes)),
            ("whole-parts", "2"),
        ])
    );

    // T-S19 to T-S22 (T-S20, T-S21 field by field): seal prints the hash of exactly the BLAKE3SUMS it staged, sorted by name
    let output = ok(run(&[OsStr::new("seal")]));
    let sums = h.fakes.object(&staged("BLAKE3SUMS")).unwrap();
    assert_eq!(stdout(&output), format!("{}\n", b3(&sums.body)));
    assert_eq!(
        h.fakes.meta(&staged("BLAKE3SUMS")).unwrap(),
        meta(&[("blake3", &b3(&sums.body))])
    );
    let assemble = h.fakes.object(&staged("ASSEMBLE")).unwrap();
    assert_eq!(
        String::from_utf8(assemble.body.clone()).unwrap(),
        format!("{}  big.bin  2\n", b3(&big_bytes))
    );
    assert_eq!(
        h.fakes.meta(&staged("ASSEMBLE")).unwrap(),
        meta(&[("blake3", &b3(&assemble.body))])
    );
    let expected = [
        line_for("ASSEMBLE", &assemble.body),
        line_for("a.bin", &a_bytes),
        line_for("big.bin.part-0000", &big_bytes[..1_000_000]),
        line_for("big.bin.part-0001", &big_bytes[1_000_000..]),
        line_for("c.bin", &c_bytes),
        line_for("sub/b.bin", &fs::read(&b).unwrap()),
    ]
    .concat();
    assert_eq!(String::from_utf8(sums.body).unwrap(), expected);
}

// T-S14 to T-S16, T-P09, T-P10: a machine stopped mid-restage never leaves a name has accepts
// and seal then rejects
#[test]
fn an_interrupted_restage_leaves_the_old_shape_whole() {
    let h = Harness::new();
    let fail_deletes = |on: bool| h.fakes.state.fail_deletes.store(on, Ordering::SeqCst);
    let old = bytes("shrink-old", 2_500_000);
    let shrink = h.write("src/shrink.bin", &old);
    ok(h.put("run-4", &shrink, None));
    fs::write(&shrink, bytes("shrink-new", 1_500_000)).unwrap();
    fail_deletes(true);
    let output = fails(h.put("run-4", &shrink, None));
    assert!(
        stderr(&output).starts_with(
            "cloudlease stage: cannot delete s3://bucket/staging/run-4/shrink.bin.part-0002: "
        ),
        "{}",
        stderr(&output)
    );
    fail_deletes(false);
    // T-S15: nothing was uploaded, so the old three parts are all there
    ok(h.stage("run-4", &[OsStr::new("has"), OsStr::new("shrink.bin")]));
    let shrink_b3 = h.seal("run-4");

    // T-S16: a file staged whole after being split goes up only once its old parts are gone
    let whole = h.write("src/whole.bin", &bytes("whole", 900));
    ok(h.put("run-5", &shrink, Some("whole.bin")));
    fail_deletes(true);
    fails(h.put("run-5", &whole, None));
    fail_deletes(false);
    assert!(!h.fakes.exists("staging/run-5/whole.bin"));

    // T-P09: the run pulls the old file whole; T-P10: a second pull has nothing to fetch
    let out = h.path("only-split");
    let pinned = [("STAGE_SUMS_BLAKE3", shrink_b3.as_str())];
    let output = ok(h.pull("run-4", &out, &pinned));
    assert_eq!(fs::read(out.join("shrink.bin")).unwrap(), old);
    assert!(stdout(&output).contains("joined: shrink.bin\n"));
    h.fakes.clear_logs();
    let output = ok(h.pull("run-4", &out, &pinned));
    assert_eq!(
        stdout(&output),
        format!("run run-4 pulled to {}\n", out.display())
    );
    let fetched: Vec<String> = h.fakes.origin_log().into_iter().map(|r| r.key).collect();
    assert_eq!(
        fetched,
        ["staging/run-4/BLAKE3SUMS", "staging/run-4/ASSEMBLE"],
        "a joined file that checks out needs only the manifests, not its parts"
    );
}

// a listing S3 refuses is not an empty one: a restage stops before it deletes or uploads
// anything, so the old shape stays the only one, and seal stops rather than seal what it could
// not see
#[test]
fn a_refused_listing_stops_a_restage_and_a_seal() {
    let h = Harness::new();
    let deny_lists = |on: bool| h.fakes.state.deny_lists.store(on, Ordering::SeqCst);

    // a split file restaged whole keeps its parts and gains no whole object
    let file = h.write("src/whole.bin", &bytes("split", 2_500_000));
    ok(h.put("run-5", &file, None));
    let split = h.fakes.keys("staging/run-5/");
    assert_eq!(split.len(), 3, "{split:?}");
    fs::write(&file, bytes("whole", 900)).unwrap();
    deny_lists(true);
    fails(h.put("run-5", &file, None));
    deny_lists(false);
    assert_eq!(h.fakes.keys("staging/run-5/"), split);

    // a whole file restaged split keeps its whole object and gains no parts
    let small = h.write("src/small.bin", &bytes("small", 900));
    ok(h.put("run-6", &small, None));
    fs::write(&small, bytes("now-split", 2_500_000)).unwrap();
    deny_lists(true);
    fails(h.put("run-6", &small, None));
    assert_eq!(h.fakes.keys("staging/run-6/"), ["staging/run-6/small.bin"]);
    fails(h.stage("run-6", &[OsStr::new("seal")]));
    deny_lists(false);
    assert!(!h.fakes.exists("staging/run-6/BLAKE3SUMS"));
    ok(h.stage("run-6", &[OsStr::new("has"), OsStr::new("small.bin")]));
}

// N-S1: only `<name>.part-NNNN` keys are a name's parts
#[test]
fn staging_a_name_whole_keeps_the_parts_of_a_longer_name() {
    let h = Harness::new();
    let longer = h.write("src/longer.bin", &bytes("longer", 1_500_000));
    ok(h.put("run-1", &longer, Some("a.part-x")));
    let short = h.write("src/a", &bytes("short", 10));
    ok(h.put("run-1", &short, Some("a")));
    assert_eq!(
        h.fakes.keys("staging/run-1/"),
        [
            "staging/run-1/a",
            "staging/run-1/a.part-x.part-0000",
            "staging/run-1/a.part-x.part-0001",
        ]
    );
    // and a split restage of `a` leaves them too
    fs::write(&short, bytes("short-split", 1_200_000)).unwrap();
    ok(h.put("run-1", &short, Some("a")));
    assert_eq!(
        h.fakes.keys("staging/run-1/"),
        [
            "staging/run-1/a.part-0000",
            "staging/run-1/a.part-0001",
            "staging/run-1/a.part-x.part-0000",
            "staging/run-1/a.part-x.part-0001",
        ]
    );
    ok(h.stage("run-1", &[OsStr::new("seal")]));
}

// N-S2: a denied, failing or unanswered S3 request is an error, never "not staged"
#[test]
fn s3_failures_are_errors_not_absence() {
    let h = Harness::new();
    let a = h.write("src/a.bin", &bytes("a", 700));
    let quick: [(&str, &str); 0] = [];
    let head_status = |key: &str, status: u16| {
        lock(&h.fakes.state.head_status).insert(key.to_owned(), status);
    };
    // a 403 on a key the listing shows is a real denial; put cannot tell the object is
    // staged already, so it stages it again rather than skip it
    h.fakes.put("staging/run-1/a.bin", b"old", &[]);
    head_status("staging/run-1/a.bin", 403);
    let output = ok(h.stage_with("run-1", &quick, &[OsStr::new("put"), a.as_os_str()]));
    assert_eq!(stdout(&output), "staged: staging/run-1/a.bin\n");
    assert_eq!(
        h.fakes.body("staging/run-1/a.bin").unwrap(),
        bytes("a", 700)
    );

    let output = fails(h.stage_with("run-1", &quick, &[OsStr::new("has"), OsStr::new("a.bin")]));
    assert!(
        stderr(&output)
            .starts_with("cloudlease stage: cannot read s3://bucket/staging/run-1/a.bin: ")
    );

    // a server error is retried, then fails
    head_status("staging/run-1/b.bin.part-0000", 500);
    let output = fails(h.stage_with("run-1", &quick, &[OsStr::new("has"), OsStr::new("b.bin")]));
    let last = stderr(&output).lines().last().unwrap().to_owned();
    assert!(
        last.starts_with(
            "cloudlease stage: cannot read s3://bucket/staging/run-1/b.bin.part-0000: "
        ) && last.ends_with("(gave up after 9 attempts)"),
        "{}",
        stderr(&output)
    );

    lock(&h.fakes.state.head_status).clear();
    h.fakes.clear_logs();
    ok(h.put("run-1", &a, None));
    head_status("staging/run-1/a.bin", 500);
    let output = fails(h.stage_with("run-1", &quick, &[OsStr::new("seal")]));
    assert!(
        stderr(&output)
            .lines()
            .last()
            .unwrap()
            .starts_with("cloudlease stage: cannot read s3://bucket/staging/run-1/a.bin: "),
        "{}",
        stderr(&output)
    );
    assert!(!h.fakes.exists("staging/run-1/BLAKE3SUMS"));

    // the same with no session token at all: denied, not absent
    lock(&h.fakes.state.head_status).clear();
    let output = fails(h.stage_with(
        "run-1",
        &[("AWS_SESSION_TOKEN", "")],
        &[OsStr::new("has"), OsStr::new("a.bin")],
    ));
    assert!(stderr(&output).contains("cannot read s3://bucket/staging/run-1/a.bin"));
}

// S3 answers HeadObject of a missing key with 403 when the caller may list only the run's
// prefix, as mint's credentials may; a listing of the key tells absent from denied
#[test]
fn a_403_on_a_missing_key_is_absence_when_the_listing_agrees() {
    let h = Harness::new();
    h.fakes
        .state
        .head_missing_forbidden
        .store(true, Ordering::SeqCst);
    let quick: [(&str, &str); 0] = [];
    let a = h.write("src/a.bin", &bytes("a", 700));
    let big = h.write("src/big.bin", &bytes("big", 2_500_000));

    // nothing staged yet: has says no, and put stages whole and split files
    let output = h.stage_with("run-1", &quick, &[OsStr::new("has"), OsStr::new("a.bin")]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
    ok(h.put("run-1", &a, None));
    ok(h.put("run-1", &big, None));
    assert_eq!(
        h.fakes.body("staging/run-1/a.bin").unwrap(),
        bytes("a", 700)
    );
    assert_eq!(
        h.fakes.keys("staging/run-1/big.bin"),
        [
            "staging/run-1/big.bin.part-0000",
            "staging/run-1/big.bin.part-0001",
            "staging/run-1/big.bin.part-0002",
        ]
    );
    assert!(
        h.fakes
            .s3_log()
            .contains(&"LIST staging/run-1/a.bin".to_owned())
    );
    for name in ["a.bin", "big.bin"] {
        ok(h.stage_with("run-1", &quick, &[OsStr::new("has"), OsStr::new(name)]));
    }
    // a rerun finds what it staged and skips it
    let output = ok(h.put("run-1", &a, None));
    assert_eq!(stdout(&output), "already staged: staging/run-1/a.bin\n");

    // a key the listing shows is denied, not absent
    lock(&h.fakes.state.head_status).insert("staging/run-1/a.bin".to_owned(), 403);
    let output = fails(h.stage_with("run-1", &quick, &[OsStr::new("has"), OsStr::new("a.bin")]));
    assert!(
        stderr(&output)
            .starts_with("cloudlease stage: cannot read s3://bucket/staging/run-1/a.bin: "),
        "{}",
        stderr(&output)
    );

    // a listing that is denied as well leaves the 403 an error
    lock(&h.fakes.state.head_status).clear();
    h.fakes.state.deny_lists.store(true, Ordering::SeqCst);
    let c = h.write("src/c.bin", &bytes("c", 700));
    h.fakes.clear_logs();
    let output = fails(h.stage_with("run-1", &quick, &[OsStr::new("has"), OsStr::new("c.bin")]));
    assert!(
        stderr(&output)
            .starts_with("cloudlease stage: cannot read s3://bucket/staging/run-1/c.bin: "),
        "{}",
        stderr(&output)
    );
    fails(h.stage_with("run-1", &quick, &[OsStr::new("put"), c.as_os_str()]));
    assert!(!h.fakes.s3_log().iter().any(|op| op.starts_with("PUT")));
}

// N-S3: past 8 MiB goes multipart, with STAGE_CONCURRENCY chunks in flight
#[test]
fn large_objects_upload_in_concurrent_chunks() {
    let h = Harness::new();
    h.fakes.set_part_delay(Duration::from_millis(40));
    let large = bytes("large", 20 * 1024 * 1024 + 5);
    let file = h.write("src/large.bin", &large);
    let settings = [
        ("STAGE_PART_BYTES", "25769803776"),
        ("STAGE_CONCURRENCY", "3"),
        ("STAGE_CHUNK_BYTES", "5242880"),
    ];
    ok(h.stage_with("run-1", &settings, &[OsStr::new("put"), file.as_os_str()]));
    let object = h.fakes.object("staging/run-1/large.bin").unwrap();
    assert!(object.body == large, "the chunks should join to the file");
    assert_eq!(
        h.fakes.meta("staging/run-1/large.bin").unwrap(),
        meta(&[("blake3", &b3(&large))])
    );
    let log = h.fakes.s3_log();
    let parts = log.iter().filter(|op| op.starts_with("PART")).count();
    assert_eq!(parts, 5);
    assert!(log.contains(&"CREATE staging/run-1/large.bin".to_owned()));
    assert!(log.contains(&"COMPLETE staging/run-1/large.bin".to_owned()));
    let max = h.fakes.state.max_parts_in_flight.load(Ordering::SeqCst);
    assert!(
        (2..=3).contains(&max),
        "{max} chunks were in flight at once"
    );

    // up to the threshold is one PutObject; past it, one multipart chunk of 128 MiB
    h.fakes.clear_logs();
    let under = h.write("src/under.bin", &bytes("under", 8 * 1024 * 1024));
    let at = h.write("src/at.bin", &bytes("at", 8 * 1024 * 1024 + 1));
    let settings = [("STAGE_PART_BYTES", "25769803776")];
    ok(h.stage_with("run-1", &settings, &[OsStr::new("put"), under.as_os_str()]));
    ok(h.stage_with("run-1", &settings, &[OsStr::new("put"), at.as_os_str()]));
    let writes: Vec<String> = h
        .fakes
        .s3_log()
        .into_iter()
        .filter(|op| !op.starts_with("HEAD") && !op.starts_with("LIST"))
        .collect();
    assert_eq!(
        writes,
        [
            "PUT staging/run-1/under.bin",
            "CREATE staging/run-1/at.bin",
            "PART1 staging/run-1/at.bin",
            "COMPLETE staging/run-1/at.bin",
        ]
    );
    assert_eq!(
        h.fakes.body("staging/run-1/at.bin").unwrap(),
        fs::read(&at).unwrap()
    );
}

// N-S4: seal refuses a run pull could not trust, and stages nothing for it
#[test]
fn seal_refuses_inconsistent_runs() {
    let h = Harness::new();
    let hash = |seed: &str| b3(seed.as_bytes());
    let part = |whole: &str, parts: &str| {
        vec![
            ("blake3".to_owned(), hash("part")),
            ("whole-blake3".to_owned(), hash(whole)),
            ("whole-parts".to_owned(), parts.to_owned()),
        ]
    };
    // a run, the objects in it with their metadata, and the refusal
    type Case<'a> = (&'a str, Vec<(&'a str, Vec<(String, String)>)>, &'a str);
    let cases: Vec<Case> = vec![
        ("empty", vec![], "nothing staged under staging/empty/"),
        (
            "nohash",
            vec![("a.bin", vec![])],
            "staging/nohash/a.bin has no blake3 hash; stage it with cloudlease stage put",
        ),
        (
            "nowhole",
            vec![("x.part-0000", vec![("blake3".into(), hash("part"))])],
            "staging/nowhole/x.part-0000 is a part without its file's blake3 hash; stage it with cloudlease stage put",
        ),
        (
            "different",
            vec![
                ("x.part-0000", part("one", "2")),
                ("x.part-0001", part("two", "2")),
            ],
            "x was staged from different files; stage it again",
        ),
        (
            "both",
            vec![
                ("x", vec![("blake3".into(), hash("x"))]),
                ("x.part-0000", part("one", "1")),
            ],
            "x is staged both whole and as parts; stage it again",
        ),
        (
            "missing",
            vec![("x.part-0000", part("one", "2"))],
            "x has missing parts; stage it again",
        ),
        (
            "gap",
            vec![
                ("x.part-0000", part("one", "2")),
                ("x.part-0002", part("one", "2")),
            ],
            "x has missing parts; stage it again",
        ),
        (
            "pullstate",
            vec![(".pull/x", vec![("blake3".into(), hash("x"))])],
            "staging/pullstate/.pull/x is not a name stage put writes",
        ),
        (
            "spaces",
            vec![("a b", vec![("blake3".into(), hash("x"))])],
            "staging/spaces/a b is not a name stage put writes",
        ),
        // pull refuses names that cannot all land, so the seal refuses them first
        (
            "nested",
            vec![
                ("a", vec![("blake3".into(), hash("a"))]),
                ("a/b", vec![("blake3".into(), hash("b"))]),
            ],
            "a is both a file and a directory; stage one of them under another name",
        ),
        (
            "joineddir",
            vec![
                ("x.part-0000", part("one", "1")),
                ("x/y", vec![("blake3".into(), hash("y"))]),
            ],
            "x is both a file and a directory; stage one of them under another name",
        ),
        (
            "partdir",
            vec![
                ("x.part-0000", part("one", "1")),
                ("x.part-0000/y", vec![("blake3".into(), hash("y"))]),
            ],
            "x.part-0000 is both a file and a directory; stage one of them under another name",
        ),
        (
            "case",
            vec![
                ("Report.bin", vec![("blake3".into(), hash("R"))]),
                ("report.bin", vec![("blake3".into(), hash("r"))]),
            ],
            "Report.bin and report.bin differ only in case; stage one of them under another name",
        ),
        (
            "casedir",
            vec![
                ("Dir", vec![("blake3".into(), hash("D"))]),
                ("dir/file", vec![("blake3".into(), hash("f"))]),
            ],
            "Dir is both a file and a directory; stage one of them under another name",
        ),
        (
            "casejoined",
            vec![
                ("big.bin.part-0000", part("one", "1")),
                ("BIG.BIN", vec![("blake3".into(), hash("B"))]),
            ],
            "BIG.BIN and big.bin differ only in case; stage one of them under another name",
        ),
    ];
    for (run, objects, message) in cases {
        for (name, fields) in &objects {
            let fields: Vec<(&str, &str)> = fields
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            h.fakes.put(&format!("staging/{run}/{name}"), b"x", &fields);
        }
        let output = fails(h.stage(run, &[OsStr::new("seal")]));
        assert_eq!(
            stderr(&output),
            format!("cloudlease stage: {message}\n"),
            "{run}"
        );
        assert!(
            !h.fakes.exists(&format!("staging/{run}/BLAKE3SUMS")),
            "{run}"
        );
        assert!(!h.fakes.exists(&format!("staging/{run}/ASSEMBLE")), "{run}");
    }
}

// the manifests sort by bytes, as LC_ALL=C sort did, whatever the locale
#[test]
fn seal_sorts_both_manifests_by_their_bytes() {
    let h = Harness::new();
    // C.bin sorts before b.bin by bytes but after it in most locales; names equal but for
    // case are refused, so this one differs in more than case
    let names = ["b.bin", "C.bin", "a-b", "a.b", "a/b", "Z/z.bin"];
    for name in names {
        let file = h.write(&format!("src/{name}"), &bytes(name, 1_200_000));
        ok(h.put("run-1", &file, Some(name)));
    }
    let printed = h.seal("run-1");
    let assemble = h.fakes.body("staging/run-1/ASSEMBLE").unwrap();
    let mut lines: Vec<String> = names
        .iter()
        .map(|name| {
            let whole = bytes(name, 1_200_000);
            format!("{}  {name}  2\n", b3(&whole))
        })
        .collect();
    lines.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    assert_eq!(String::from_utf8(assemble.clone()).unwrap(), lines.concat());

    let sums = h.fakes.body("staging/run-1/BLAKE3SUMS").unwrap();
    assert_eq!(printed, b3(&sums));
    let listed: Vec<String> = String::from_utf8(sums)
        .unwrap()
        .lines()
        .map(|line| line[66..].to_owned())
        .collect();
    assert_eq!(
        listed,
        [
            "ASSEMBLE",
            "C.bin.part-0000",
            "C.bin.part-0001",
            "Z/z.bin.part-0000",
            "Z/z.bin.part-0001",
            "a-b.part-0000",
            "a-b.part-0001",
            "a.b.part-0000",
            "a.b.part-0001",
            "a/b.part-0000",
            "a/b.part-0001",
            "b.bin.part-0000",
            "b.bin.part-0001",
        ]
    );
}

// N-S5: a 404 is no notice, a 401 means a new token, a 200 is the notice
#[test]
fn watch_creates_its_flag_on_a_spot_notice() {
    let h = Harness::new();
    lock(&h.fakes.state.imds_script).extend([404, 401, 200]);
    let flag = h.path("interrupted");
    let started = Instant::now();
    let output = ok(h.stage("run-1", &[OsStr::new("watch"), flag.as_os_str()]));
    assert_eq!(
        stdout(&output),
        format!("Spot interruption notice: {} created\n", flag.display())
    );
    assert!(flag.is_file());
    assert_eq!(h.fakes.state.imds_tokens_issued.load(Ordering::SeqCst), 2);
    assert_eq!(
        *lock(&h.fakes.state.imds_tokens_seen),
        ["token-1", "token-1", "token-2"]
    );
    // it polls every 5 s
    assert!(started.elapsed() >= Duration::from_secs(10));

    // a flag that cannot be created fails the watch
    lock(&h.fakes.state.imds_script).push_back(200);
    let flag = h.path("missing/interrupted");
    let output = fails(h.stage("run-1", &[OsStr::new("watch"), flag.as_os_str()]));
    assert!(
        stderr(&output).starts_with(&format!(
            "cloudlease stage: cannot create {}: ",
            flag.display()
        )),
        "{}",
        stderr(&output)
    );
}

// the metadata service is always reached directly: a proxy in the environment is not used, and
// a redirect is no notice
#[test]
fn watch_ignores_proxies_and_never_follows_redirects() {
    let h = Harness::new();
    lock(&h.fakes.state.imds_script).push_back(200);
    let flag = h.path("proxied");
    let proxy = "http://127.0.0.1:1";
    let started = Instant::now();
    let output = ok(h.stage_with(
        "run-1",
        &[
            ("HTTP_PROXY", proxy),
            ("http_proxy", proxy),
            ("ALL_PROXY", proxy),
            ("all_proxy", proxy),
        ],
        &[OsStr::new("watch"), flag.as_os_str()],
    ));
    assert_eq!(
        stdout(&output),
        format!("Spot interruption notice: {} created\n", flag.display())
    );
    assert!(flag.is_file());
    assert!(started.elapsed() < Duration::from_secs(5));

    lock(&h.fakes.state.imds_tokens_seen).clear();
    lock(&h.fakes.state.imds_script).extend([302, 200]);
    let flag = h.path("redirected");
    ok(h.stage("run-1", &[OsStr::new("watch"), flag.as_os_str()]));
    assert_eq!(
        h.fakes.state.imds_redirects_followed.load(Ordering::SeqCst),
        0
    );
    // the 302 was one more poll, not the notice
    assert_eq!(lock(&h.fakes.state.imds_tokens_seen).len(), 2);
    assert!(flag.is_file());
}

// N-S6: the environment is checked before any command runs
#[test]
fn stage_checks_its_environment_before_any_command() {
    let h = Harness::new();
    let file = h.write("src/a.bin", b"a");
    let commands: [Vec<&OsStr>; 4] = [
        vec![OsStr::new("put"), file.as_os_str()],
        vec![OsStr::new("has"), OsStr::new("a.bin")],
        vec![OsStr::new("seal")],
        vec![OsStr::new("watch"), OsStr::new("flag")],
    ];
    let cases = [
        (("STAGE_RUN", ""), "STAGE_RUN is required"),
        (("STAGE_BUCKET", ""), "STAGE_BUCKET is required"),
        (
            ("STAGE_RUN", "../run"),
            "STAGE_RUN must be letters, digits, '.', '_' and '-': ../run",
        ),
        (
            ("STAGE_REGION", "us-east-1/x"),
            "STAGE_REGION is not an AWS region: us-east-1/x",
        ),
        (
            ("STAGE_PREFIX", "a/b/"),
            "STAGE_PREFIX must be one path segment ending in a slash: a/b/",
        ),
        (
            ("STAGE_PART_BYTES", "0"),
            "STAGE_PART_BYTES must be 1 to 25769803776",
        ),
        (
            ("STAGE_PART_BYTES", "abc"),
            "STAGE_PART_BYTES must be 1 to 25769803776",
        ),
        (
            ("STAGE_PART_BYTES", "25769803777"),
            "STAGE_PART_BYTES must be 1 to 25769803776",
        ),
        (
            ("STAGE_CONCURRENCY", "0"),
            "STAGE_CONCURRENCY must be a positive number",
        ),
    ];
    for (setting, message) in cases {
        for args in &commands {
            let output = fails(h.stage_with("run-1", &[setting], args));
            assert_eq!(
                stderr(&output),
                format!("cloudlease stage: {message}\n"),
                "{setting:?} {args:?}"
            );
        }
    }
    assert!(h.fakes.s3_log().is_empty());
    assert_eq!(lock(&h.fakes.state.imds_tokens_seen).len(), 0);

    // an empty variable takes its default
    ok(h.stage_with(
        "run-1",
        &[("STAGE_PREFIX", ""), ("STAGE_REGION", "")],
        &[OsStr::new("put"), file.as_os_str()],
    ));
    assert!(h.fakes.exists("staging/run-1/a.bin"));
    let output = fails(h.put("run-1", &h.path("src/missing.bin"), None));
    assert_eq!(
        stderr(&output),
        format!(
            "cloudlease stage: not a file or a directory: {}\n",
            h.path("src/missing.bin").display()
        )
    );
    fs::create_dir_all(h.path("empty/inner")).unwrap();
    let output = fails(h.put("run-1", &h.path("empty"), Some("x")));
    assert_eq!(
        stderr(&output),
        format!(
            "cloudlease stage: no file to stage under {}\n",
            h.path("empty").display()
        )
    );
}

// T-P01, T-P03 to T-P05, in one stream and in ranges
#[test]
fn pull_checks_joins_and_repairs_a_run() {
    let h = Harness::new();
    let sample = h.stage_sample("run-1");
    let modes: [&[(&str, &str)]; 2] = [
        &[("STAGE_RANGE_JOBS", "1")],
        &[("STAGE_RANGE_JOBS", "4"), ("STAGE_RANGE_BYTES", "100000")],
    ];
    for (index, mode) in modes.into_iter().enumerate() {
        let out = h.path(&format!("out-{index}"));
        let mut env = vec![("STAGE_SUMS_BLAKE3", sample.sums_b3.as_str())];
        env.extend_from_slice(mode);
        let output = ok(h.pull("run-1", &out, &env));
        sample.same(&out);
        let lines: BTreeSet<&str> = stdout(&output).leak().lines().collect();
        // split files are written straight into place from their parts
        let expected: BTreeSet<&str> = [
            "pulled: a.bin",
            "pulled: sub/b.bin",
            "joined: big.bin",
            "joined: c.bin",
        ]
        .into_iter()
        .chain([format!("run run-1 pulled to {}", out.display()).leak() as &str])
        .collect();
        assert_eq!(lines, expected);
        assert!(stdout(&output).ends_with(&format!("run run-1 pulled to {}\n", out.display())));
        // T-P03: only the run's files are left in the output
        let mut left: Vec<String> = Vec::new();
        for entry in fs::read_dir(&out).unwrap() {
            left.push(entry.unwrap().file_name().into_string().unwrap());
        }
        left.sort();
        assert_eq!(
            left,
            [
                ".cloudlease-pull.lock",
                "ASSEMBLE",
                "BLAKE3SUMS",
                "a.bin",
                "big.bin",
                "c.bin",
                "sub"
            ]
        );
        // the manifests are as readable as the files they list, under whatever umask
        let mode = |name: &str| fs::metadata(out.join(name)).unwrap().permissions().mode();
        assert_eq!(mode("ASSEMBLE"), mode("a.bin"));
        assert_eq!(mode("BLAKE3SUMS"), mode("a.bin"));

        // T-P04, T-P05: a rerun repairs a damaged file and a damaged joined file
        for name in ["a.bin", "big.bin"] {
            let mut damaged = fs::read(out.join(name)).unwrap();
            damaged.push(b'x');
            fs::write(out.join(name), damaged).unwrap();
        }
        let output = ok(h.pull("run-1", &out, &env));
        sample.same(&out);
        assert!(!out.join("big.bin.part-0000").exists());
        assert!(stdout(&output).contains("pulled: a.bin\n"));
        assert!(stdout(&output).contains("joined: big.bin\n"));
        assert!(
            !stdout(&output).contains("c.bin"),
            "a joined file that checks out is skipped"
        );
    }
    // every hash, the URL and every range request went through the signed query
    assert!(
        h.fakes
            .origin_log()
            .iter()
            .all(|request| request.status != 403)
    );
}

// T-P06, T-P07, N-P5: no symlink inside the output is ever followed
#[test]
fn pull_never_touches_anything_outside_its_output() {
    let h = Harness::new();
    let sample = h.stage_sample("run-1");
    let pinned = [("STAGE_SUMS_BLAKE3", sample.sums_b3.as_str())];
    let outside = h.write("outside/b.bin", b"keep");
    let linked = h.path("linked");
    fs::create_dir_all(&linked).unwrap();
    symlink(h.path("outside"), linked.join("sub")).unwrap();
    h.fakes.clear_logs();
    let output = fails(h.pull("run-1", &linked, &pinned));
    assert!(
        stderr(&output).contains(&format!("{}/sub is a symlink;", linked.display())),
        "{}",
        stderr(&output)
    );
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
    // refused before any file is fetched
    let fetched: Vec<String> = h.fakes.origin_log().into_iter().map(|r| r.key).collect();
    assert_eq!(fetched, ["staging/run-1/BLAKE3SUMS"]);

    let target = h.write("outside/target", b"keep");
    let out = h.path("final-link");
    fs::create_dir_all(&out).unwrap();
    symlink(&target, out.join("a.bin")).unwrap();
    let output = fails(h.pull("run-1", &out, &pinned));
    assert!(
        stderr(&output).contains(&format!("{}/a.bin is a symlink;", out.display())),
        "{}",
        stderr(&output)
    );
    assert_eq!(fs::read(&target).unwrap(), b"keep");
    assert!(
        fs::symlink_metadata(out.join("a.bin"))
            .unwrap()
            .is_symlink()
    );

    // a symlinked lock is refused before anything is downloaded
    let out = h.path("linked-lock");
    fs::create_dir_all(&out).unwrap();
    symlink(h.path("outside/b.bin"), out.join(".cloudlease-pull.lock")).unwrap();
    h.fakes.clear_logs();
    let output = fails(h.pull("run-1", &out, &pinned));
    assert!(
        stderr(&output).starts_with(&format!(
            "cloudlease pull: cannot open {}/.cloudlease-pull.lock: ",
            out.display()
        )),
        "{}",
        stderr(&output)
    );
    assert!(h.fakes.origin_log().is_empty());
    assert_eq!(fs::read(&outside).unwrap(), b"keep");
}

// N-P5: no symlink standing in for a manifest or a download's working file is followed
#[test]
fn pull_never_follows_a_symlink_in_its_state() {
    let h = Harness::new();
    let sample = h.stage_sample("run-1");
    let env = [("STAGE_SUMS_BLAKE3", sample.sums_b3.as_str())];
    // a dangling link must not create its target either
    let states = [
        "BLAKE3SUMS",
        "ASSEMBLE",
        "a.bin.blob-beam.part",
        "a.bin.blob-beam.state.json",
        "big.bin.blob-beam.partial",
    ];
    for (index, state) in states.into_iter().enumerate() {
        for target_exists in [true, false] {
            let target = h.path(&format!("outside/{index}-{target_exists}"));
            if target_exists {
                fs::create_dir_all(target.parent().unwrap()).unwrap();
                fs::write(&target, b"keep").unwrap();
            }
            let out = h.path(&format!("out-{index}-{target_exists}"));
            fs::create_dir_all(&out).unwrap();
            symlink(&target, out.join(state)).unwrap();
            // whether the pull refuses the link or replaces it, nothing outside is touched
            let _ = h.pull("run-1", &out, &env);
            if target_exists {
                assert_eq!(fs::read(&target).unwrap(), b"keep", "{state}");
            } else {
                assert!(!target.exists(), "{state}");
            }
            // and a rerun with the link gone lands the run
            if fs::symlink_metadata(out.join(state)).is_ok_and(|meta| meta.is_symlink()) {
                fs::remove_file(out.join(state)).unwrap();
            }
            ok(h.pull("run-1", &out, &env));
            sample.same(&out);
        }
    }
}

// one pull at a time writes to a directory; another fails at once and touches nothing
#[test]
fn a_second_pull_of_one_directory_fails_without_touching_it() {
    let h = Harness::new();
    let body = one_file_run(&h, "run-l");
    let out = h.path("out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("big.bin"), b"older").unwrap();
    let held = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(out.join(".cloudlease-pull.lock"))
        .unwrap();
    held.try_lock().unwrap();
    h.fakes.clear_logs();
    let output = fails(h.pull("run-l", &out, &[]));
    assert_eq!(
        stderr(&output),
        format!(
            "cloudlease pull: another cloudlease pull is writing to {}; wait for it to finish\n",
            out.display()
        )
    );
    assert!(h.fakes.origin_log().is_empty());
    assert_eq!(fs::read(out.join("big.bin")).unwrap(), b"older");
    let left: BTreeSet<String> = fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(
        left,
        BTreeSet::from([".cloudlease-pull.lock".into(), "big.bin".into()])
    );

    // once the first pull lets go, the next replaces the stale file
    drop(held);
    ok(h.pull("run-l", &out, &[]));
    assert!(fs::read(out.join("big.bin")).unwrap() == body);
}

// an unpinned BLAKE3SUMS larger than any sealed run's is refused while it downloads
#[test]
fn an_oversized_manifest_is_refused() {
    let h = Harness::new();
    h.fakes.put(
        "staging/huge/BLAKE3SUMS",
        &vec![b'a'; 64 * 1024 * 1024 + 1],
        &[],
    );
    let out = h.path("out");
    let output = fails(h.pull("huge", &out, &[]));
    assert!(
        stderr(&output).starts_with("cloudlease pull: cannot fetch BLAKE3SUMS: ")
            && stderr(&output).ends_with(" exceeds 67108864 bytes\n"),
        "{}",
        stderr(&output)
    );
    assert!(!out.join("BLAKE3SUMS").exists());
    // it is not retried
    assert_eq!(h.fakes.origin_log().len(), 1);

    // an ASSEMBLE over the cap is refused the same way, and never lands
    let huge = vec![b'a'; 64 * 1024 * 1024 + 1];
    h.publish(
        "huge-assemble",
        &[("ASSEMBLE", &huge)],
        &line_for("ASSEMBLE", &huge),
    );
    let out = h.path("huge-assemble");
    let output = fails(h.pull("huge-assemble", &out, &[]));
    assert!(
        stderr(&output).starts_with("cloudlease pull: cannot fetch ASSEMBLE: ")
            && stderr(&output).ends_with(" exceeds 67108864 bytes\n"),
        "{}",
        stderr(&output)
    );
    assert!(!out.join("ASSEMBLE").exists());

    // so is one that does not match its line in BLAKE3SUMS
    let text = b"0000  big.bin  2\n";
    h.publish(
        "wrong-assemble",
        &[("ASSEMBLE", text)],
        &line_for("ASSEMBLE", b"another ASSEMBLE"),
    );
    let out = h.path("wrong-assemble");
    let output = fails(h.pull("wrong-assemble", &out, &[]));
    assert_eq!(
        stderr(&output),
        "cloudlease pull: ASSEMBLE does not match its hash in BLAKE3SUMS\n"
    );
    assert!(!out.join("ASSEMBLE").exists());
}

// T-P08: a destination that cannot be replaced fails the pull rather than going missing
#[test]
fn pull_fails_when_a_file_cannot_land() {
    let h = Harness::new();
    let sample = h.stage_sample("run-1");
    let blocked = h.path("blocked");
    fs::create_dir_all(blocked.join("a.bin/inside")).unwrap();
    let output = fails(h.pull("run-1", &blocked, &[("STAGE_SUMS_BLAKE3", &sample.sums_b3)]));
    assert!(
        stderr(&output).starts_with(
            "cloudlease pull: 1 of 4 downloads failed; rerun to resume them:\n  a.bin: "
        ) && stderr(&output).contains("into place: Is a directory"),
        "{}",
        stderr(&output)
    );
    assert!(blocked.join("a.bin/inside").is_dir());
    // the other files still land
    assert!(blocked.join("sub/b.bin").is_file());
}

// T-P11 to T-P15: refusals
#[test]
fn pull_refuses_runs_it_cannot_trust() {
    let h = Harness::new();
    let sample = h.stage_sample("run-1");
    let zeros = "0".repeat(64);

    // T-P11
    let out = h.path("wrong-sums");
    let output = fails(h.pull("run-1", &out, &[("STAGE_SUMS_BLAKE3", &zeros)]));
    assert_eq!(
        stderr(&output),
        "cloudlease pull: BLAKE3SUMS does not match STAGE_SUMS_BLAKE3\n"
    );
    assert_eq!(fs::read_dir(&out).unwrap().count(), 1);

    // T-P12: a missing BLAKE3SUMS is an answer, not a failure to retry
    h.fakes.clear_logs();
    let output = fails(h.pull("run-2", &h.path("unsealed"), &[]));
    assert!(stderr(&output).ends_with(
        "cloudlease pull: no BLAKE3SUMS for run run-2: it is not sealed yet, or the run name is wrong\n"
    ));
    assert_eq!(h.fakes.origin_log().len(), 1);

    // T-P13: an ASSEMBLE naming another whole hash, listed consistently in an unpinned
    // BLAKE3SUMS, still fails once the parts are joined
    h.fakes.copy_prefix("staging/run-1/", "staging/run-6/");
    let assemble = String::from_utf8(h.fakes.body("staging/run-6/ASSEMBLE").unwrap()).unwrap();
    let big_whole = b3(&fs::read(sample.src.join("big.bin")).unwrap());
    let rewritten = assemble.replace(&big_whole, &zeros);
    assert_ne!(rewritten, assemble);
    let sums = String::from_utf8(h.fakes.body("staging/run-6/BLAKE3SUMS").unwrap())
        .unwrap()
        .replace(&b3(assemble.as_bytes()), &b3(rewritten.as_bytes()));
    h.fakes
        .put("staging/run-6/ASSEMBLE", rewritten.as_bytes(), &[]);
    h.fakes
        .put("staging/run-6/BLAKE3SUMS", sums.as_bytes(), &[]);
    let rejoined = h.path("rejoined");
    let output = fails(h.pull("run-6", &rejoined, &[]));
    assert!(
        stderr(&output).contains(&format!(
            "\n  big.bin: {}/big.bin from ",
            rejoined.display()
        )) && stderr(&output).contains(&format!(
            " does not match its blake3: expected blake3:{zeros}, got blake3:{big_whole}; "
        )),
        "{}",
        stderr(&output)
    );
    assert!(!rejoined.join("big.bin").exists());

    // T-P14: a name that is also another's directory is refused before anything lands
    let file = b"file";
    let other = b"other";
    h.publish(
        "run-3",
        &[("x/y", file)],
        &format!("{}{}", line_for("x", other), line_for("x/y", file)),
    );
    let nested = h.path("nested");
    let output = fails(h.pull("run-3", &nested, &[]));
    assert_eq!(
        stderr(&output),
        "cloudlease pull: x is both a file and a directory\n"
    );
    assert!(!nested.join("x").exists());

    // T-P15: a changed object is refused, and only it is missing afterwards
    h.fakes.copy_prefix("staging/run-1/", "staging/run-9/");
    let mut tampered_body = h.fakes.body("staging/run-9/sub/b.bin").unwrap();
    tampered_body.extend_from_slice(b"tampered");
    h.fakes.put("staging/run-9/sub/b.bin", &tampered_body, &[]);
    let tampered = h.path("tampered");
    let output = fails(h.pull("run-9", &tampered, &[]));
    assert!(
        stderr(&output).starts_with(
            "cloudlease pull: 1 of 4 downloads failed; rerun to resume them:\n  sub/b.bin: "
        ) && stderr(&output).contains(&format!(
            " does not match its blake3: expected blake3:{}, got blake3:{}; ",
            b3(&fs::read(sample.src.join("sub/b.bin")).unwrap()),
            b3(&tampered_body)
        )),
        "{}",
        stderr(&output)
    );
    assert!(!tampered.join("sub/b.bin").exists());
    assert!(tampered.join("a.bin").is_file());
    assert!(!tampered.join("sub/b.bin.blob-beam.part").exists());
}

// N-P4: manifests are untrusted input
#[test]
fn pull_parses_manifests_strictly() {
    let h = Harness::new();
    let a: &[u8] = b"alpha";
    let part0 = bytes("p0", 1000);
    let part1 = bytes("p1", 500);
    let whole = [part0.clone(), part1.clone()].concat();
    let assemble_for = |text: &str| -> (String, Vec<u8>) {
        (
            line_for("ASSEMBLE", text.as_bytes()),
            text.as_bytes().to_vec(),
        )
    };

    // a run, the objects in it, its BLAKE3SUMS, and the refusal
    type Case<'a> = (&'a str, Vec<(&'a str, Vec<u8>)>, String, String);
    let cases: Vec<Case> = vec![
        (
            "line",
            vec![],
            "zzz\n".into(),
            "bad BLAKE3SUMS line: zzz".into(),
        ),
        (
            "dots",
            vec![],
            line_for("../x", a),
            "bad BLAKE3SUMS name: ../x".into(),
        ),
        (
            "state",
            vec![],
            line_for(".pull/x", a),
            "bad BLAKE3SUMS name: .pull/x".into(),
        ),
        (
            "sums",
            vec![],
            line_for("BLAKE3SUMS", a),
            "bad BLAKE3SUMS name: BLAKE3SUMS".into(),
        ),
        (
            "upperstate",
            vec![],
            line_for(".PULL", a),
            "bad BLAKE3SUMS name: .PULL".into(),
        ),
        (
            "mixedstate",
            vec![],
            line_for(".Pull/foo", a),
            "bad BLAKE3SUMS name: .Pull/foo".into(),
        ),
        (
            "working",
            vec![],
            line_for("report.blob-beam.part", a),
            "bad BLAKE3SUMS name: report.blob-beam.part".into(),
        ),
        (
            "long",
            vec![],
            line_for(&"l".repeat(231), a),
            format!("bad BLAKE3SUMS name: {}", "l".repeat(231)),
        ),
        (
            "case",
            vec![("Report.bin", a.to_vec()), ("report.bin", a.to_vec())],
            [line_for("Report.bin", a), line_for("report.bin", a)].concat(),
            "Report.bin and report.bin differ only in case".into(),
        ),
        (
            "casedir",
            vec![("Dir", a.to_vec()), ("dir/file", a.to_vec())],
            [line_for("Dir", a), line_for("dir/file", a)].concat(),
            "Dir is both a file and a directory".into(),
        ),
        (
            "twice",
            vec![],
            [line_for("a", a), line_for("a", a)].concat(),
            "a is listed twice in BLAKE3SUMS".into(),
        ),
        {
            let text = format!("{}  big.bin  10000\n", b3(&whole));
            let (line, body) = assemble_for(&text);
            (
                "parts",
                vec![("ASSEMBLE", body)],
                line,
                format!("bad ASSEMBLE line: {} big.bin 10000", b3(&whole)),
            )
        },
        {
            let text = format!("{}  a  1\n", b3(&whole));
            let (line, body) = assemble_for(&text);
            (
                "joinedfile",
                vec![("ASSEMBLE", body), ("a", a.to_vec())],
                [line, line_for("a", a)].concat(),
                "a is both a file and a joined file".into(),
            )
        },
        {
            let text = format!("{}  big.bin  2\n", b3(&whole));
            let (line, body) = assemble_for(&text);
            (
                "lacks",
                vec![("ASSEMBLE", body), ("big.bin.part-0000", part0.clone())],
                [line, line_for("big.bin.part-0000", &part0)].concat(),
                "big.bin lacks big.bin.part-0001 in BLAKE3SUMS".into(),
            )
        },
    ];
    for (run, objects, sums, message) in cases {
        let objects: Vec<(&str, &[u8])> = objects.iter().map(|(n, b)| (*n, b.as_slice())).collect();
        h.publish(run, &objects, &sums);
        let out = h.path(&format!("out-{run}"));
        let output = fails(h.pull(run, &out, &[]));
        assert_eq!(
            stderr(&output),
            format!("cloudlease pull: {message}\n"),
            "{run}"
        );
        // the manifests too, even when the refusal comes only once ASSEMBLE is read
        assert!(
            [
                "big.bin",
                "a",
                "Report.bin",
                "report.bin",
                "Dir",
                "dir",
                "BLAKE3SUMS",
                "ASSEMBLE"
            ]
            .iter()
            .all(|name| !out.join(name).exists()),
            "{run}"
        );
    }

    // a final line without its newline counts in both manifests
    let text = format!("{}  big.bin  2", b3(&whole));
    let sums = format!(
        "{}{}{}",
        line_for("ASSEMBLE", text.as_bytes()),
        line_for("big.bin.part-0000", &part0),
        line_for("big.bin.part-0001", &part1).trim_end()
    );
    h.publish(
        "unterminated",
        &[
            ("ASSEMBLE", text.as_bytes()),
            ("big.bin.part-0000", &part0),
            ("big.bin.part-0001", &part1),
        ],
        &sums,
    );
    let out = h.path("out-unterminated");
    ok(h.pull("unterminated", &out, &[]));
    assert_eq!(fs::read(out.join("big.bin")).unwrap(), whole);
}

// N-P6, N-P8: the output directory and the run arguments
#[test]
fn pull_checks_its_output_and_run_arguments() {
    let h = Harness::new();
    h.publish("-x", &[("a", b"alpha")], &line_for("a", b"alpha"));
    h.publish("run-1", &[("a", b"alpha")], &line_for("a", b"alpha"));
    let output = fails(h.pull_command(&[]).args(["run-1", "/"]).output().unwrap());
    assert_eq!(
        stderr(&output),
        "cloudlease pull: the output directory must not be /\n"
    );

    // one trailing slash goes
    let out = h.path("out");
    let output = ok(h
        .pull_command(&[])
        .arg("run-1")
        .arg(format!("{}/", out.display()))
        .output()
        .unwrap());
    assert!(stdout(&output).ends_with(&format!("run run-1 pulled to {}\n", out.display())));

    // a run starting with '-' pulls after `--`
    let dashed = h.path("dashed");
    let output = ok(h
        .pull_command(&[])
        .args([OsStr::new("--"), OsStr::new("-x"), dashed.as_os_str()])
        .output()
        .unwrap());
    assert_eq!(
        stdout(&output),
        format!("pulled: a\nrun -x pulled to {}\n", dashed.display())
    );

    let output = fails(h.pull("../run", &h.path("bad"), &[]));
    assert_eq!(
        stderr(&output),
        "cloudlease pull: run must be letters, digits, '.', '_' and '-': ../run\n"
    );

    // the environment is checked first, for sign too
    let cases = [
        (("STAGE_DOMAIN", ""), "STAGE_DOMAIN is required"),
        (
            ("STAGE_URL_HOURS", "169"),
            "STAGE_URL_HOURS must be 1 to 168",
        ),
        (("STAGE_URL_HOURS", "0"), "STAGE_URL_HOURS must be 1 to 168"),
        (("STAGE_JOBS", "0"), "STAGE_JOBS must be a positive number"),
        (
            ("STAGE_PRIVATE_KEY", "/nonexistent/key"),
            "cannot read /nonexistent/key",
        ),
        (
            ("STAGE_SUMS_BLAKE3", "ABC"),
            "STAGE_SUMS_BLAKE3 must be 64 lowercase hex digits",
        ),
        (
            ("STAGE_RANGE_JOBS", "0"),
            "STAGE_RANGE_JOBS must be a positive number",
        ),
        (
            ("STAGE_RANGE_BYTES", "x"),
            "STAGE_RANGE_BYTES must be a number of bytes, at least 1024",
        ),
        (
            ("STAGE_RANGE_BYTES", "1023"),
            "STAGE_RANGE_BYTES must be a number of bytes, at least 1024",
        ),
        (
            ("STAGE_DOMAIN", "a/b"),
            "STAGE_DOMAIN is not a host name: a/b",
        ),
    ];
    for (setting, message) in cases {
        for args in [&["sign", "run-1"][..], &["run-1", "never"][..]] {
            let output = fails(h.pull_command(&[setting]).args(args).output().unwrap());
            assert_eq!(
                stderr(&output),
                format!("cloudlease pull: {message}\n"),
                "{setting:?}"
            );
        }
    }
    assert!(!h.path("never").exists());
    let not_a_key = h.write(
        "not-a-key.pem",
        b"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
    );
    let output = fails(
        h.pull_command(&[])
            .env("STAGE_PRIVATE_KEY", &not_a_key)
            .args(["sign", "run-1"])
            .output()
            .unwrap(),
    );
    assert!(stderr(&output).starts_with(&format!(
        "cloudlease pull: {} is not an unencrypted RSA private key in PEM: ",
        not_a_key.display()
    )));
}

// T-P17, T-P18, T-P19, T-B5, N-P7: the signature verifies against the public key over the exact
// policy it carries
#[test]
fn sign_prints_a_query_the_public_key_verifies() {
    use base64::Engine;
    use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

    let h = Harness::new();
    let decode = |field: &str, query: &str| -> Vec<u8> {
        let value = query
            .split('&')
            .find_map(|pair| pair.strip_prefix(&format!("{field}=")))
            .unwrap();
        let standard: String = value
            .chars()
            .map(|c| match c {
                '-' => '+',
                '_' => '=',
                '~' => '/',
                c => c,
            })
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(standard)
            .unwrap()
    };
    // the PEM's SubjectPublicKeyInfo wraps the PKCS#1 key ring reads behind a fixed 24-byte
    // header for a 2048-bit RSA key
    let pem = fs::read_to_string(fixture("signer.pub.pem")).unwrap();
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let spki = base64::engine::general_purpose::STANDARD
        .decode(body)
        .unwrap();
    let (header, pkcs1) = spki.split_at(24);
    assert_eq!(
        header,
        b"\x30\x82\x01\x22\x30\x0d\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x01\x05\x00\x03\x82\x01\x0f\x00"
    );
    let public = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, pkcs1);
    for key in ["signer.pem", "signer-pkcs1.pem"] {
        let output = ok(h
            .pull_command(&[])
            .env("STAGE_PRIVATE_KEY", fixture(key))
            .args(["sign", "run-1"])
            .output()
            .unwrap());
        let printed = stdout(&output);
        let query = printed.strip_suffix('\n').unwrap();
        let policy = decode("Policy", query);
        public.verify(&policy, &decode("Signature", query)).unwrap();
        let policy = String::from_utf8(policy).unwrap();
        assert!(
            policy
                .contains(r#""Resource":"https://d111111abcdef8.cloudfront.net/staging/run-1/*""#)
        );
        assert!(query.ends_with("&Key-Pair-Id=K2JCJMDEHXQW5F&Hash-Algorithm=SHA256"));
        // six hours from now by default
        let expires: u64 = policy
            .split("\"AWS:EpochTime\":")
            .nth(1)
            .unwrap()
            .trim_end_matches("}}}]}")
            .parse()
            .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!((now + 6 * 3600 - 60..=now + 6 * 3600 + 60).contains(&expires));
    }

    // byte for byte what `openssl dgst -sha256 -sign` and `base64 | tr` made for a fixed expiry
    for key in ["signer.pem", "signer-pkcs1.pem"] {
        let path = fixture(key);
        let signer = UrlSigner::from_pem(
            &fs::read_to_string(&path).unwrap(),
            &path,
            KeyPairId::parse(KEY_PAIR_ID).unwrap(),
            Domain::parse(DOMAIN).unwrap(),
        )
        .unwrap();
        let query = signer.query(
            &StagePrefix::default(),
            &RunName::parse("run-1").unwrap(),
            1_700_000_000,
        );
        assert_eq!(
            format!("{}\n", query.unwrap().expose()),
            fs::read_to_string(fixture("signed-query.txt")).unwrap()
        );
    }
}

/// A run of one 1 MB file staged whole
fn one_file_run(h: &Harness, run: &str) -> Vec<u8> {
    let body = bytes(run, 1_000_000);
    let file = h.write(&format!("src-{run}/big.bin"), &body);
    ok(h.stage_with(
        run,
        &[("STAGE_PART_BYTES", "2000000")],
        &[OsStr::new("put"), file.as_os_str()],
    ));
    h.seal(run);
    body
}

fn ranges_of(h: &Harness, key: &str) -> Vec<Option<String>> {
    let mut ranges: Vec<Option<String>> = h
        .fakes
        .origin_gets()
        .into_iter()
        .filter(|request| request.key == key)
        .map(|request| request.range)
        .collect();
    ranges.sort();
    ranges
}

// N-P2: a large object comes in ranges at once, and a failed or cut range is fetched again
#[test]
fn large_objects_pull_in_ranges_and_survive_failures() {
    let h = Harness::new();
    let body = bytes("ranged", 9 * 1024 * 1024 + 7);
    h.publish("run-r", &[("big.bin", &body)], &line_for("big.bin", &body));
    h.fakes.fault(Fault {
        key: "staging/run-r/big.bin".into(),
        offset: Some(0),
        kind: FaultKind::Cut(1000),
        times: Some(1),
    });
    h.fakes.fault(Fault {
        key: "staging/run-r/big.bin".into(),
        offset: Some(1024 * 1024),
        kind: FaultKind::Status(503),
        times: Some(1),
    });
    let out = h.path("out");
    let env = [("STAGE_RANGE_JOBS", "4"), ("STAGE_RANGE_BYTES", "1048576")];
    let output = ok(h.pull("run-r", &out, &env));
    assert!(fs::read(out.join("big.bin")).unwrap() == body);
    assert_eq!(
        stdout(&output),
        format!("pulled: big.bin\nrun run-r pulled to {}\n", out.display())
    );
    let ranges = ranges_of(&h, "staging/run-r/big.bin");
    assert!(
        ranges.len() > 2 && ranges.iter().all(|range| range.is_some()),
        "{ranges:?}"
    );
    assert!(
        h.fakes
            .origin_log()
            .iter()
            .any(|request| request.status == 503)
    );
    // nothing but the run's files and the manifests is left behind
    let left: BTreeSet<String> = fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(
        left,
        BTreeSet::from([
            ".cloudlease-pull.lock".into(),
            "BLAKE3SUMS".into(),
            "big.bin".into()
        ])
    );

    // an origin that ignores Range still serves the object whole
    h.fakes.set_origin_mode(OriginMode::IgnoreRange);
    let single = h.path("single");
    ok(h.pull("run-r", &single, &env));
    assert!(fs::read(single.join("big.bin")).unwrap() == body);
}

// T-P16: the flags: --keep-parts, --force, --no-verify, and a signed query in place of a key
#[test]
fn pull_flags_keep_parts_force_and_skip_checks() {
    let h = Harness::new();
    let sample = h.stage_sample("run-1");
    let pinned = [("STAGE_SUMS_BLAKE3", sample.sums_b3.as_str())];

    // --keep-parts leaves each part beside its joined file
    let out = h.path("kept");
    let output = ok(h
        .pull_command(&pinned)
        .args([
            OsStr::new("--keep-parts"),
            OsStr::new("run-1"),
            out.as_os_str(),
        ])
        .output()
        .unwrap());
    sample.same(&out);
    assert!(stdout(&output).contains("joined: big.bin\n"));
    for part in ["big.bin.part-0000", "big.bin.part-0002", "c.bin.part-0001"] {
        assert!(out.join(part).is_file(), "{part}");
    }

    // a rerun fetches only the manifests; --force fetches everything again
    let out = h.path("forced");
    ok(h.pull("run-1", &out, &pinned));
    h.fakes.clear_logs();
    let output = ok(h.pull("run-1", &out, &pinned));
    assert_eq!(
        stdout(&output),
        format!("run run-1 pulled to {}\n", out.display())
    );
    let fetched: BTreeSet<String> = h.fakes.origin_gets().into_iter().map(|r| r.key).collect();
    assert_eq!(
        fetched,
        BTreeSet::from([
            "staging/run-1/ASSEMBLE".into(),
            "staging/run-1/BLAKE3SUMS".into()
        ])
    );
    h.fakes.clear_logs();
    let output = ok(h
        .pull_command(&pinned)
        .args([OsStr::new("--force"), OsStr::new("run-1"), out.as_os_str()])
        .output()
        .unwrap());
    sample.same(&out);
    assert!(stdout(&output).contains("pulled: a.bin\n"));
    assert!(stdout(&output).contains("joined: big.bin\n"));
    let fetched: BTreeSet<String> = h.fakes.origin_gets().into_iter().map(|r| r.key).collect();
    for key in ["a.bin", "sub/b.bin", "big.bin.part-0001", "c.bin.part-0000"] {
        assert!(fetched.contains(&format!("staging/run-1/{key}")), "{key}");
    }

    // --no-verify lands bytes that no longer match their hash; a checked pull refuses them
    h.fakes.copy_prefix("staging/run-1/", "staging/run-9/");
    let mut tampered = h.fakes.body("staging/run-9/a.bin").unwrap();
    tampered[0] ^= 1;
    h.fakes.put("staging/run-9/a.bin", &tampered, &[]);
    fails(h.pull("run-9", &h.path("checked"), &[]));
    let out = h.path("unchecked");
    ok(h.pull_command(&[])
        .args([
            OsStr::new("--no-verify"),
            OsStr::new("run-9"),
            out.as_os_str(),
        ])
        .output()
        .unwrap());
    assert_eq!(fs::read(out.join("a.bin")).unwrap(), tampered);
    // BLAKE3SUMS is still checked against its pin
    let zeros = "0".repeat(64);
    let output = fails(
        h.pull_command(&[("STAGE_SUMS_BLAKE3", &zeros)])
            .args([
                OsStr::new("--no-verify"),
                OsStr::new("run-9"),
                h.path("pinned").as_os_str(),
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(
        stderr(&output),
        "cloudlease pull: BLAKE3SUMS does not match STAGE_SUMS_BLAKE3\n"
    );

    // a query signed elsewhere opens the run with no private key on the pull host
    let signed = stdout(&ok(h
        .pull_command(&[])
        .args(["sign", "run-1"])
        .output()
        .unwrap()));
    let query_file = h.write("query.txt", signed.as_bytes());
    let out = h.path("by-file");
    ok(h.pull_command(&pinned)
        .env_remove("STAGE_PRIVATE_KEY")
        .env_remove("STAGE_KEY_PAIR_ID")
        .arg("--signed-query-file")
        .arg(&query_file)
        .arg("run-1")
        .arg(&out)
        .output()
        .unwrap());
    sample.same(&out);
    let out = h.path("by-env");
    ok(h.pull_command(&pinned)
        .env_remove("STAGE_PRIVATE_KEY")
        .env_remove("STAGE_KEY_PAIR_ID")
        .env("STAGE_SIGNED_QUERY", signed.trim_end())
        .arg("run-1")
        .arg(&out)
        .output()
        .unwrap());
    sample.same(&out);
    // a query for another run opens nothing of this one
    let other = stdout(&ok(h
        .pull_command(&[])
        .args(["sign", "run-9"])
        .output()
        .unwrap()));
    let output = fails(
        h.pull_command(&[])
            .env_remove("STAGE_PRIVATE_KEY")
            .env("STAGE_SIGNED_QUERY", other.trim_end())
            .arg("run-1")
            .arg(h.path("wrong-query"))
            .output()
            .unwrap(),
    );
    assert!(
        stderr(&output).ends_with(
            "cloudlease pull: no BLAKE3SUMS for run run-1: it is not sealed yet, or the run name is wrong\n"
        ),
        "{}",
        stderr(&output)
    );
    // and without a query, the key is required
    let output = fails(
        h.pull_command(&[])
            .env_remove("STAGE_PRIVATE_KEY")
            .arg("run-1")
            .arg(h.path("no-key"))
            .output()
            .unwrap(),
    );
    assert_eq!(
        stderr(&output),
        "cloudlease pull: STAGE_PRIVATE_KEY is required\n"
    );
}

// a directory stages each of its files under `<name>/<relative path>`, or its relative path
// alone, split ones as parts, and pulls back byte for byte
#[test]
fn a_directory_stages_whole_and_pulls_back() {
    let h = Harness::new();
    let files = [
        ("a.bin", 700),
        ("sub/b.bin", 300),
        ("sub/deep/big.bin", 2_500_000),
    ];
    for (name, len) in files {
        h.write(&format!("tree/{name}"), &bytes(name, len));
    }
    let tree = h.path("tree");
    let output = ok(h.stage(
        "run-1",
        &[OsStr::new("put"), tree.as_os_str(), OsStr::new("data")],
    ));
    let lines: BTreeSet<&str> = stdout(&output).leak().lines().collect();
    assert_eq!(
        lines,
        BTreeSet::from([
            "staged: staging/run-1/data/a.bin",
            "staged: staging/run-1/data/sub/b.bin",
            "staged: staging/run-1/data/sub/deep/big.bin.part-0000",
            "staged: staging/run-1/data/sub/deep/big.bin.part-0001",
            "staged: staging/run-1/data/sub/deep/big.bin.part-0002",
        ])
    );
    for name in ["data/a.bin", "data/sub/b.bin", "data/sub/deep/big.bin"] {
        ok(h.stage("run-1", &[OsStr::new("has"), OsStr::new(name)]));
    }
    // a rerun skips every object
    let output = ok(h.stage(
        "run-1",
        &[OsStr::new("put"), tree.as_os_str(), OsStr::new("data")],
    ));
    assert!(
        stdout(&output)
            .lines()
            .all(|line| line.starts_with("already staged: ")),
        "{}",
        stdout(&output)
    );
    let sums_b3 = h.seal("run-1");
    let out = h.path("out");
    let output = ok(h.pull("run-1", &out, &[("STAGE_SUMS_BLAKE3", &sums_b3)]));
    assert!(stdout(&output).contains("joined: data/sub/deep/big.bin\n"));
    for (name, len) in files {
        assert!(
            fs::read(out.join("data").join(name)).unwrap() == bytes(name, len),
            "{name}"
        );
    }

    // with no name, the files keep their relative paths
    ok(h.stage("run-2", &[OsStr::new("put"), tree.as_os_str()]));
    assert_eq!(
        h.fakes.keys("staging/run-2/"),
        [
            "staging/run-2/a.bin",
            "staging/run-2/sub/b.bin",
            "staging/run-2/sub/deep/big.bin.part-0000",
            "staging/run-2/sub/deep/big.bin.part-0001",
            "staging/run-2/sub/deep/big.bin.part-0002",
        ]
    );

    // a tree whose names differ only in case is refused before anything is sent; a
    // case-insensitive volume keeps one spelling, so there is no such tree to refuse
    // (check_tree's own tests cover the rule on every host)
    h.write("cased/Data/a", b"a");
    h.write("cased/data/b", b"b");
    if fs::read_dir(h.path("cased")).unwrap().count() == 2 {
        let output = fails(h.stage("run-3", &[OsStr::new("put"), h.path("cased").as_os_str()]));
        assert_eq!(
            stderr(&output),
            "cloudlease stage: Data and data differ only in case; stage one of them under another name\n"
        );
        assert!(h.fakes.keys("staging/run-3/").is_empty());
    }

    // so are names seal would refuse once it adds its own: a directory where BLAKE3SUMS goes,
    // and one where a split file's part goes
    h.write("sealed/BLAKE3SUMS/child", b"child");
    let output = fails(h.stage("run-6", &[OsStr::new("put"), h.path("sealed").as_os_str()]));
    assert_eq!(
        stderr(&output),
        "cloudlease stage: BLAKE3SUMS is both a file and a directory; stage one of them under another name\n"
    );
    assert!(h.fakes.keys("staging/run-6/").is_empty());
    h.write("parted/data", &bytes("data", 2_500_000));
    h.write("parted/data.part-0000/child", b"child");
    let output = fails(h.stage("run-7", &[OsStr::new("put"), h.path("parted").as_os_str()]));
    assert_eq!(
        stderr(&output),
        "cloudlease stage: data.part-0000 is both a file and a directory; stage one of them under another name\n"
    );
    assert!(h.fakes.keys("staging/run-7/").is_empty());

    // so is a file named like a split part's working file, which a pull would write over
    h.write("working/data", &bytes("data", 2_500_000));
    h.write("working/data.part-0000.blob-beam.part", b"mine");
    let output = fails(h.stage("run-4", &[OsStr::new("put"), h.path("working").as_os_str()]));
    assert_eq!(
        stderr(&output),
        "cloudlease stage: names ending in .blob-beam.part, .blob-beam.state.json, .blob-beam.state.json.tmp or .blob-beam.partial are reserved for pull's working files: data.part-0000.blob-beam.part\n"
    );
    assert!(h.fakes.keys("staging/run-4/").is_empty());

    // and a name too long to land with its working files beside it
    let long = "l".repeat(221);
    h.write(&format!("long/{long}"), b"long");
    let output = fails(h.stage("run-5", &[OsStr::new("put"), h.path("long").as_os_str()]));
    assert_eq!(
        stderr(&output),
        format!(
            "cloudlease stage: name segments must be at most 255 bytes, the last at most 220: {long}\n"
        )
    );
    assert!(h.fakes.keys("staging/run-5/").is_empty());
}

// put skips an object whose size, CRC-64/NVME and metadata match, uploads again one an older
// upload left without a CRC, and --force uploads regardless
#[test]
fn put_skips_matching_objects_and_restages_the_rest() {
    let h = Harness::new();
    let body = bytes("a", 700);
    let a = h.write("src/a.bin", &body);
    let put_count = |h: &Harness| {
        h.fakes
            .s3_log()
            .iter()
            .filter(|op| op.starts_with("PUT ") || op.starts_with("CREATE "))
            .count()
    };
    assert_eq!(
        stdout(&ok(h.put("run-1", &a, None))),
        "staged: staging/run-1/a.bin\n"
    );
    assert_eq!(
        h.fakes.object("staging/run-1/a.bin").unwrap().crc,
        Some(blob_beam::checksum::Crc64Nvme::of(&body))
    );
    h.fakes.clear_logs();
    assert_eq!(
        stdout(&ok(h.put("run-1", &a, None))),
        "already staged: staging/run-1/a.bin\n"
    );
    assert_eq!(put_count(&h), 0);

    // an object with the same bytes and hash but no CRC, as the AWS SDK left it, goes again
    // once, then is skipped
    h.fakes
        .put("staging/run-1/a.bin", &body, &[("blake3", &b3(&body))]);
    h.fakes.clear_logs();
    assert_eq!(
        stdout(&ok(h.put("run-1", &a, None))),
        "staged: staging/run-1/a.bin\n"
    );
    assert_eq!(put_count(&h), 1);
    h.fakes.clear_logs();
    assert_eq!(
        stdout(&ok(h.put("run-1", &a, None))),
        "already staged: staging/run-1/a.bin\n"
    );
    assert_eq!(put_count(&h), 0);

    // the same bytes and CRC under other metadata go again
    assert!(h.fakes.object("staging/run-1/a.bin").unwrap().crc.is_some());
    h.fakes.set_meta("staging/run-1/a.bin", "blake3", "other");
    assert_eq!(
        stdout(&ok(h.put("run-1", &a, None))),
        "staged: staging/run-1/a.bin\n"
    );

    // --force uploads what matches
    h.fakes.clear_logs();
    let output = ok(h.stage(
        "run-1",
        &[OsStr::new("put"), OsStr::new("--force"), a.as_os_str()],
    ));
    assert_eq!(stdout(&output), "staged: staging/run-1/a.bin\n");
    assert_eq!(put_count(&h), 1);

    // a split file skips each part that matches
    let big = h.write("src/big.bin", &bytes("big", 2_500_000));
    ok(h.put("run-1", &big, None));
    let output = ok(h.put("run-1", &big, None));
    assert_eq!(
        stdout(&output),
        "already staged: staging/run-1/big.bin.part-0000\nalready staged: staging/run-1/big.bin.part-0001\nalready staged: staging/run-1/big.bin.part-0002\n"
    );
}

/// The most parts any upload journal under `dir` records
fn journaled_parts(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .map(|entry| entry.unwrap().path())
        .map(|path| {
            if path.is_dir() {
                journaled_parts(&path)
            } else if path.extension() == Some(OsStr::new("json")) {
                fs::read_to_string(&path).map_or(0, |text| text.matches("\"etag\"").count())
            } else {
                0
            }
        })
        .max()
        .unwrap_or(0)
}

// a multipart upload killed partway resumes from its journal: the parts S3 holds are not sent
// again
#[test]
fn an_interrupted_multipart_upload_resumes() {
    let h = Harness::new();
    let large = bytes("resume", 20 * 1024 * 1024 + 3);
    let file = h.write("src/large.bin", &large);
    let settings = [
        ("STAGE_PART_BYTES", "25769803776"),
        ("STAGE_CHUNK_BYTES", "5242880"),
    ];
    // two parts land, the rest never get an answer, and the upload is killed
    h.fakes.state.stall_parts_after.store(2, Ordering::SeqCst);
    let mut put = h
        .stage_command("run-1", &settings)
        .args([OsStr::new("put"), file.as_os_str()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // the journal, under $HOME/.local/state, records both acknowledgments within a second
    let journals = h.path("home/.local/state/cloudlease/stage-uploads");
    let started = Instant::now();
    while journaled_parts(&journals) < 2 {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the journal never held two parts"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    put.kill().unwrap();
    put.wait().unwrap();
    assert!(!h.fakes.exists("staging/run-1/large.bin"));
    assert_eq!(h.fakes.open_uploads(), 1);

    h.fakes.state.stall_parts_after.store(0, Ordering::SeqCst);
    h.fakes.clear_logs();
    let output = ok(h.stage_with("run-1", &settings, &[OsStr::new("put"), file.as_os_str()]));
    assert_eq!(stdout(&output), "staged: staging/run-1/large.bin\n");
    let log = h.fakes.s3_log();
    assert!(
        log.contains(&"LISTPARTS staging/run-1/large.bin".to_owned()),
        "{log:?}"
    );
    assert!(!log.iter().any(|op| op.starts_with("CREATE ")), "{log:?}");
    let sent = log.iter().filter(|op| op.starts_with("PART")).count();
    assert_eq!(sent, 3, "{log:?}");
    assert!(h.fakes.body("staging/run-1/large.bin").unwrap() == large);
    assert_eq!(h.fakes.open_uploads(), 0);
    assert_eq!(
        h.fakes.object("staging/run-1/large.bin").unwrap().crc,
        Some(blob_beam::checksum::Crc64Nvme::of(&large))
    );
}

// N-C1, N-C2 (T-X1): usage errors exit 1 as the scripts' did, and a closed stdout is no panic
#[test]
fn usage_errors_exit_1_and_a_closed_stdout_ends_quietly() {
    let h = Harness::new();
    for args in [
        &["stage"][..],
        &["stage", "put"],
        &["stage", "has"],
        &["stage", "seal", "extra"],
        &["stage", "mint", "run-1"],
        &["stage", "nope"],
        &["pull"],
        &["pull", "run-1"],
        &["pull", "sign"],
        &["pull", "run-1", "out", "extra"],
    ] {
        let output = h.command().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(stderr(&output).contains("Usage:"), "{args:?}");
    }
    ok(h.command().args(["stage", "--help"]).output().unwrap());

    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = h
        .pull_command(&[])
        .args(["sign", "run-1"])
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stderr(&output), "");
}
