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
    let link = h.fakes.object("staging/run-8/link.bin").unwrap();
    let a_bytes = fs::read(&a).unwrap();
    assert_eq!(link.body, a_bytes);
    assert_eq!(link.meta, meta(&[("blake3", &b3(&a_bytes))]));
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
        h.fakes.object(&staged("a.bin")).unwrap().meta,
        meta(&[("blake3", &b3(&a_bytes))])
    );
    assert_eq!(
        h.fakes.object(&staged("big.bin.part-0001")).unwrap().meta,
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
    assert_eq!(sums.meta, meta(&[("blake3", &b3(&sums.body))]));
    let assemble = h.fakes.object(&staged("ASSEMBLE")).unwrap();
    assert_eq!(
        String::from_utf8(assemble.body.clone()).unwrap(),
        format!("{}  big.bin  2\n", b3(&big_bytes))
    );
    assert_eq!(assemble.meta, meta(&[("blake3", &b3(&assemble.body))]));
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
        ["staging/run-4/BLAKE3SUMS"],
        "a joined file that checks out needs no parts and no ASSEMBLE download"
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
    let quick = [("AWS_MAX_ATTEMPTS", "1")];
    let head_status = |key: &str, status: u16| {
        lock(&h.fakes.state.head_status).insert(key.to_owned(), status);
    };
    // a 403 on a key the listing shows is a real denial
    h.fakes.put("staging/run-1/a.bin", b"old", &[]);
    head_status("staging/run-1/a.bin", 403);
    let output = fails(h.stage_with("run-1", &quick, &[OsStr::new("put"), a.as_os_str()]));
    assert!(
        stderr(&output)
            .starts_with("cloudlease stage: cannot read s3://bucket/staging/run-1/a.bin: "),
        "{}",
        stderr(&output)
    );
    assert!(!h.fakes.s3_log().iter().any(|op| op.starts_with("PUT")));
    assert!(
        h.fakes
            .s3_log()
            .contains(&"LIST staging/run-1/a.bin".to_owned())
    );

    let output = fails(h.stage_with("run-1", &quick, &[OsStr::new("has"), OsStr::new("a.bin")]));
    assert!(
        stderr(&output)
            .starts_with("cloudlease stage: cannot read s3://bucket/staging/run-1/a.bin: ")
    );

    head_status("staging/run-1/b.bin.part-0000", 500);
    let output = fails(h.stage_with("run-1", &quick, &[OsStr::new("has"), OsStr::new("b.bin")]));
    assert!(
        stderr(&output).starts_with(
            "cloudlease stage: cannot read s3://bucket/staging/run-1/b.bin.part-0000: "
        ),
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
            .starts_with("cloudlease stage: cannot read s3://bucket/staging/run-1/a.bin: ")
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
    let quick = [("AWS_MAX_ATTEMPTS", "1")];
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

// N-S3: 8 MiB and up goes multipart, with STAGE_CONCURRENCY chunks in flight
#[test]
fn large_objects_upload_in_concurrent_chunks() {
    let h = Harness::new();
    h.fakes.set_part_delay(Duration::from_millis(40));
    let large = bytes("large", 9 * 1024 * 1024 + 5);
    let file = h.write("src/large.bin", &large);
    let settings = [
        ("STAGE_PART_BYTES", "25769803776"),
        ("STAGE_CONCURRENCY", "3"),
        ("STAGE_CHUNK_BYTES", "1048576"),
    ];
    ok(h.stage_with("run-1", &settings, &[OsStr::new("put"), file.as_os_str()]));
    let object = h.fakes.object("staging/run-1/large.bin").unwrap();
    assert!(object.body == large, "the chunks should join to the file");
    assert_eq!(object.meta, meta(&[("blake3", &b3(&large))]));
    let log = h.fakes.s3_log();
    let parts = log.iter().filter(|op| op.starts_with("PART")).count();
    assert_eq!(parts, 10);
    assert!(log.contains(&"CREATE staging/run-1/large.bin".to_owned()));
    assert!(log.contains(&"COMPLETE staging/run-1/large.bin".to_owned()));
    let max = h.fakes.state.max_parts_in_flight.load(Ordering::SeqCst);
    assert!(
        (2..=3).contains(&max),
        "{max} chunks were in flight at once"
    );

    // just under the threshold is one PutObject; at it, one multipart chunk of 128 MiB
    h.fakes.clear_logs();
    let under = h.write("src/under.bin", &bytes("under", 8 * 1024 * 1024 - 1));
    let at = h.write("src/at.bin", &bytes("at", 8 * 1024 * 1024));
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
            "cloudlease stage: not a file: {}\n",
            h.path("src/missing.bin").display()
        )
    );
    let output = fails(h.put("run-1", &h.path("src"), Some("x")));
    assert_eq!(
        stderr(&output),
        format!(
            "cloudlease stage: not a file: {}\n",
            h.path("src").display()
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
        let expected: BTreeSet<&str> = [
            "pulled: a.bin",
            "pulled: sub/b.bin",
            "pulled: big.bin.part-0000",
            "pulled: big.bin.part-0001",
            "pulled: big.bin.part-0002",
            "pulled: c.bin.part-0000",
            "pulled: c.bin.part-0001",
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
        assert_eq!(left, [".pull", "a.bin", "big.bin", "c.bin", "sub"]);
        let state: BTreeSet<String> = fs::read_dir(out.join(".pull"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            state,
            BTreeSet::from([".lock".into(), "ASSEMBLE".into(), "BLAKE3SUMS".into()])
        );

        // T-P04, T-P05: a rerun repairs a damaged file and a damaged joined file
        for name in ["a.bin", "big.bin"] {
            let mut damaged = fs::read(out.join(name)).unwrap();
            damaged.push(b'x');
            fs::write(out.join(name), damaged).unwrap();
        }
        let output = ok(h.pull("run-1", &out, &env));
        sample.same(&out);
        assert!(!out.join("big.bin.part-0000").exists());
        assert_eq!(
            stderr(&output),
            format!(
                "cloudlease pull: {} does not match its blake3 hash; fetching it again\n",
                out.join("a.bin").display()
            )
        );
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
    let output = fails(h.pull("run-1", &linked, &pinned));
    assert!(stderr(&output).contains(&format!(
        "cloudlease pull: {}/sub is a symlink; refusing to follow it out of {}\n",
        linked.display(),
        linked.display()
    )));
    assert!(
        stderr(&output).ends_with("cloudlease pull: some downloads failed; rerun to resume them\n")
    );
    assert_eq!(fs::read(&outside).unwrap(), b"keep");

    let target = h.write("outside/target", b"keep");
    let out = h.path("final-link");
    fs::create_dir_all(&out).unwrap();
    symlink(&target, out.join("a.bin")).unwrap();
    let output = fails(h.pull("run-1", &out, &pinned));
    assert!(stderr(&output).contains(&format!(
        "{}/a.bin is a symlink; refusing to follow it out of",
        out.display()
    )));
    assert_eq!(fs::read(&target).unwrap(), b"keep");
    assert!(
        fs::symlink_metadata(out.join("a.bin"))
            .unwrap()
            .is_symlink()
    );

    // a symlinked .pull is refused before anything is downloaded
    let out = h.path("linked-state");
    fs::create_dir_all(&out).unwrap();
    symlink(h.path("outside"), out.join(".pull")).unwrap();
    h.fakes.clear_logs();
    let output = fails(h.pull("run-1", &out, &pinned));
    assert_eq!(
        stderr(&output),
        format!(
            "cloudlease pull: {}/.pull is a symlink; refusing to follow it out of {}\n",
            out.display(),
            out.display()
        )
    );
    assert!(h.fakes.origin_log().is_empty());
}

// N-P5: no symlink in .pull is followed, whichever state file it stands in for
#[test]
fn pull_never_follows_a_symlink_in_its_state() {
    let h = Harness::new();
    let sample = h.stage_sample("run-1");
    let env = [
        ("STAGE_SUMS_BLAKE3", sample.sums_b3.as_str()),
        ("STAGE_RANGE_JOBS", "4"),
        ("STAGE_RANGE_BYTES", "100000"),
    ];
    // line 1 of the run's BLAKE3SUMS is ASSEMBLE, so its partial and sidecar are 1.*; a
    // dangling link must not create its target either
    let states = [
        ("BLAKE3SUMS.partial", true),
        ("1.partial", true),
        ("1.partial", false),
        ("1.ranges", true),
        ("join.partial", true),
        ("join.partial", false),
        (".lock", true),
        (".lock", false),
    ];
    for (index, (state, target_exists)) in states.into_iter().enumerate() {
        let target = h.path(&format!("outside/{index}"));
        if target_exists {
            h.write(&format!("outside/{index}"), b"keep");
        }
        let out = h.path(&format!("out-{index}"));
        fs::create_dir_all(out.join(".pull")).unwrap();
        let link = out.join(".pull").join(state);
        symlink(&target, &link).unwrap();
        let output = fails(h.pull("run-1", &out, &env));
        assert!(
            stderr(&output).contains(&format!(
                "cloudlease pull: {} is a symlink; refusing to follow it out of {}\n",
                link.display(),
                out.display()
            )),
            "{state}: {}",
            stderr(&output)
        );
        if target_exists {
            assert_eq!(fs::read(&target).unwrap(), b"keep", "{state}");
        } else {
            assert!(!target.exists(), "{state}");
        }
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink(), "{state}");
    }

    // a sidecar's temporary file has a fresh name, so a link at the old fixed name is never
    // written through
    let target = h.write("outside/new", b"keep");
    let out = h.path("out-new");
    fs::create_dir_all(out.join(".pull")).unwrap();
    symlink(&target, out.join(".pull/1.ranges.new")).unwrap();
    ok(h.pull("run-1", &out, &env));
    sample.same(&out);
    assert_eq!(fs::read(&target).unwrap(), b"keep");
}

// one pull at a time writes to a directory; another fails at once and touches nothing
#[test]
fn a_second_pull_of_one_directory_fails_without_touching_it() {
    let h = Harness::new();
    let body = one_file_run(&h, "run-l");
    let out = h.path("out");
    fs::create_dir_all(out.join(".pull")).unwrap();
    fs::write(out.join(".pull/1.partial"), &body[..300_000]).unwrap();
    let held = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(out.join(".pull/.lock"))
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
    assert!(fs::read(out.join(".pull/1.partial")).unwrap() == body[..300_000]);
    let state: BTreeSet<String> = fs::read_dir(out.join(".pull"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(state, BTreeSet::from([".lock".into(), "1.partial".into()]));

    // once the first pull lets go, the next resumes the partial
    drop(held);
    ok(h.pull("run-l", &out, &[("STAGE_RANGE_JOBS", "1")]));
    assert!(fs::read(out.join("big.bin")).unwrap() == body);
    assert_eq!(
        ranges_of(&h, "staging/run-l/big.bin"),
        [Some("bytes=300000-".to_owned())]
    );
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
    assert_eq!(
        stderr(&output),
        "cloudlease pull: BLAKE3SUMS is larger than the 67108864 bytes a manifest may hold\n"
    );
    assert!(!out.join(".pull/BLAKE3SUMS").exists());
    // it is not retried
    assert_eq!(h.fakes.origin_log().len(), 1);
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
        stderr(&output).contains("cloudlease pull: cannot move a.bin into place at "),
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

    // T-P12: nine tries, as curl --retry 8 made, then the refusal
    h.fakes.clear_logs();
    let output = fails(h.pull("run-2", &h.path("unsealed"), &[]));
    assert!(stderr(&output).ends_with(
        "cloudlease pull: no BLAKE3SUMS for run run-2: it is not sealed yet, or the run name is wrong\n"
    ));
    assert_eq!(h.fakes.origin_log().len(), 9);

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
        stderr(&output)
            .contains("cloudlease pull: big.bin does not match its blake3 hash once joined\n")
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
    assert!(stderr(&output).contains(
        "cloudlease pull: sub/b.bin does not match its blake3 hash; rerun to fetch it again\n"
    ));
    assert!(
        stderr(&output).ends_with("cloudlease pull: some downloads failed; rerun to resume them\n")
    );
    assert!(!tampered.join("sub/b.bin").exists());
    assert!(tampered.join("a.bin").is_file());
    let line = String::from_utf8(h.fakes.body("staging/run-9/BLAKE3SUMS").unwrap())
        .unwrap()
        .lines()
        .position(|line| line.ends_with("  sub/b.bin"))
        .unwrap()
        + 1;
    assert!(!tampered.join(format!(".pull/{line}.partial")).exists());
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
        assert!(
            ["big.bin", "a", "Report.bin", "report.bin", "Dir", "dir"]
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
    use rsa::pkcs1v15::{Signature, VerifyingKey};
    use rsa::pkcs8::DecodePublicKey;
    use rsa::sha2::Sha256;
    use rsa::signature::Verifier;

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
    let public = VerifyingKey::<Sha256>::new(
        rsa::PublicKey::from_public_key_pem(
            &fs::read_to_string(fixture("signer.pub.pem")).unwrap(),
        )
        .unwrap(),
    );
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
        let signature = Signature::try_from(decode("Signature", query).as_slice()).unwrap();
        public.verify(&policy, &signature).unwrap();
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
            format!("{query}\n"),
            fs::read_to_string(fixture("signed-query.txt")).unwrap()
        );
    }
}

/// A run of one 1 MB file staged whole, so its partial is `.pull/1.partial`
fn one_file_run(h: &Harness, run: &str) -> Vec<u8> {
    let body = bytes(run, 1_000_000);
    let file = h.write(&format!("src-{run}/big.bin"), &body);
    ok(h.stage_with(
        run,
        &[("STAGE_PART_BYTES", "25769803776")],
        &[OsStr::new("put"), file.as_os_str()],
    ));
    h.seal(run);
    body
}

fn ranges_of(h: &Harness, key: &str) -> Vec<Option<String>> {
    h.fakes
        .origin_log()
        .into_iter()
        .filter(|request| request.key == key)
        .map(|request| request.range)
        .collect()
}

fn done_ranges(sidecar: &Path) -> BTreeSet<u64> {
    let text = fs::read_to_string(sidecar).unwrap_or_default();
    let Some(done) = text.lines().find_map(|line| line.strip_prefix("done")) else {
        return BTreeSet::new();
    };
    done.split_whitespace()
        .flat_map(|span| match span.split_once('-') {
            Some((a, b)) => a.parse::<u64>().unwrap()..=b.parse().unwrap(),
            None => span.parse::<u64>().unwrap()..=span.parse().unwrap(),
        })
        .collect()
}

// N-P2: ranges download at once, and a rerun fetches only the ranges that never finished
#[test]
fn ranged_pulls_resume_only_the_missing_ranges() {
    let h = Harness::new();
    let body = one_file_run(&h, "run-r");
    let key = "staging/run-r/big.bin";
    h.fakes.set_origin_delay(Duration::from_millis(20));
    h.fakes.fault(Fault {
        key: key.into(),
        offset: Some(300_000),
        kind: FaultKind::Status(500),
        times: None,
    });
    let out = h.path("out");
    let ranged = [("STAGE_RANGE_JOBS", "4"), ("STAGE_RANGE_BYTES", "100000")];
    let output = fails(h.pull("run-r", &out, &ranged));
    assert!(stderr(&output).contains(
        "cloudlease pull: cannot download big.bin: the origin answered 500 Internal Server Error\n"
    ));
    let max = h.fakes.state.max_origin_in_flight.load(Ordering::SeqCst);
    assert!(
        (2..=4).contains(&max),
        "{max} requests were in flight at once"
    );
    let failing = ranges_of(&h, key)
        .into_iter()
        .filter(|range| range.as_deref() == Some("bytes=300000-399999"))
        .count();
    assert_eq!(failing, 9, "a range gets curl's nine tries");
    let sidecar = out.join(".pull/1.ranges");
    let done = done_ranges(&sidecar);
    assert!(!done.contains(&3) && done.contains(&0), "{done:?}");
    assert_eq!(
        fs::metadata(out.join(".pull/1.partial")).unwrap().len(),
        1_000_000
    );
    assert!(!out.join("big.bin").exists());

    h.fakes.clear_faults();
    h.fakes.clear_logs();
    let output = ok(h.pull("run-r", &out, &ranged));
    assert_eq!(
        stdout(&output),
        format!("pulled: big.bin\nrun run-r pulled to {}\n", out.display())
    );
    assert!(fs::read(out.join("big.bin")).unwrap() == body);
    let expected: Vec<Option<String>> = (0..10)
        .filter(|index| !done.contains(index))
        .map(|index| {
            Some(format!(
                "bytes={}-{}",
                index * 100_000,
                index * 100_000 + 99_999
            ))
        })
        .collect();
    let mut requested = ranges_of(&h, key);
    requested.sort();
    assert_eq!(requested, expected);
    assert!(!sidecar.exists() && !out.join(".pull/1.partial").exists());
}

// a pull killed mid-range resumes from its sidecar
#[test]
fn a_killed_ranged_pull_resumes_where_it_stopped() {
    let h = Harness::new();
    let body = one_file_run(&h, "run-k");
    let key = "staging/run-k/big.bin";
    h.fakes.fault(Fault {
        key: key.into(),
        offset: Some(500_000),
        kind: FaultKind::Stall,
        times: None,
    });
    let out = h.path("out");
    let ranged = [("STAGE_RANGE_JOBS", "2"), ("STAGE_RANGE_BYTES", "100000")];
    let mut child = h
        .pull_command(&ranged)
        .arg("run-k")
        .arg(&out)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let sidecar = out.join(".pull/1.ranges");
    let everything_else: BTreeSet<u64> = (0..10).filter(|index| *index != 5).collect();
    let deadline = Instant::now() + Duration::from_secs(60);
    while done_ranges(&sidecar) != everything_else {
        assert!(Instant::now() < deadline, "the other ranges never finished");
        assert!(
            child.try_wait().unwrap().is_none(),
            "the pull ended on its own"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();

    h.fakes.clear_faults();
    h.fakes.clear_logs();
    ok(h.pull("run-k", &out, &ranged));
    assert!(fs::read(out.join("big.bin")).unwrap() == body);
    assert_eq!(ranges_of(&h, key), [Some("bytes=500000-599999".to_owned())]);
}

// N-P1, N-P3, G15: a partial with no sidecar is a contiguous prefix, as an older pull left it;
// an origin that ignores Range gets the object afresh
#[test]
fn single_streams_resume_prefixes_and_survive_origins_without_ranges() {
    let h = Harness::new();
    let body = one_file_run(&h, "run-s");
    let key = "staging/run-s/big.bin";
    let seed = |out: &Path| {
        fs::create_dir_all(out.join(".pull")).unwrap();
        fs::write(out.join(".pull/1.partial"), &body[..300_000]).unwrap();
    };

    // one stream resumes after the prefix
    let out = h.path("single");
    seed(&out);
    ok(h.pull("run-s", &out, &[("STAGE_RANGE_JOBS", "1")]));
    assert!(fs::read(out.join("big.bin")).unwrap() == body);
    assert_eq!(ranges_of(&h, key), [Some("bytes=300000-".to_owned())]);

    // ranges start after the prefix
    h.fakes.clear_logs();
    let out = h.path("ranged");
    seed(&out);
    ok(h.pull(
        "run-s",
        &out,
        &[("STAGE_RANGE_JOBS", "4"), ("STAGE_RANGE_BYTES", "300000")],
    ));
    assert!(fs::read(out.join("big.bin")).unwrap() == body);
    let mut requested = ranges_of(&h, key);
    requested.sort();
    assert_eq!(
        requested,
        [
            Some("bytes=300000-599999".to_owned()),
            Some("bytes=600000-899999".to_owned()),
            Some("bytes=900000-999999".to_owned()),
        ]
    );

    // an origin that ignores Range sends it all, which replaces the prefix
    h.fakes.set_origin_mode(OriginMode::IgnoreRange);
    for (index, jobs) in ["1", "4"].into_iter().enumerate() {
        h.fakes.clear_logs();
        let out = h.path(&format!("ignored-{index}"));
        seed(&out);
        fs::write(out.join(".pull/1.partial"), b"garbage that is no prefix").unwrap();
        ok(h.pull(
            "run-s",
            &out,
            &[("STAGE_RANGE_JOBS", jobs), ("STAGE_RANGE_BYTES", "100000")],
        ));
        assert!(fs::read(out.join("big.bin")).unwrap() == body);
        let statuses: Vec<u16> = h
            .fakes
            .origin_log()
            .into_iter()
            .filter(|request| request.key == key)
            .map(|request| request.status)
            .collect();
        assert_eq!(statuses, [200]);
    }

    // a complete partial left by a failed move is done once the origin says nothing is left
    h.fakes.set_origin_mode(OriginMode::Ranges);
    h.fakes.clear_logs();
    let out = h.path("complete");
    fs::create_dir_all(out.join(".pull")).unwrap();
    fs::write(out.join(".pull/1.partial"), &body).unwrap();
    ok(h.pull("run-s", &out, &[("STAGE_RANGE_JOBS", "1")]));
    assert!(fs::read(out.join("big.bin")).unwrap() == body);
    let statuses: Vec<u16> = h
        .fakes
        .origin_log()
        .into_iter()
        .filter(|request| request.key == key)
        .map(|request| request.status)
        .collect();
    assert_eq!(statuses, [416]);
}

/// A sidecar for `big.bin` of `run`, as a ranged pull writes it
fn sidecar(run: &str, hash: &str, total: u64, done: &str) -> String {
    format!(
        "cloudlease-pull-ranges 2\nrun {run}\nname big.bin\nblake3 {hash}\ntotal {total}\nbase 0\nrange-bytes 100000\ndone {done}\n"
    )
}

// a ranged partial that no longer fits what the origin serves starts over once, cleanly
#[test]
fn stale_ranged_partials_start_over() {
    let h = Harness::new();
    let body = one_file_run(&h, "run-o");
    let key = "staging/run-o/big.bin";
    let hash = b3(&body);
    let ranged = [("STAGE_RANGE_JOBS", "4"), ("STAGE_RANGE_BYTES", "100000")];
    let plant = |out: &Path, sidecar_text: &str, len: usize| {
        fs::create_dir_all(out.join(".pull")).unwrap();
        fs::write(out.join(".pull/1.partial"), vec![0; len]).unwrap();
        fs::write(out.join(".pull/1.ranges"), sidecar_text).unwrap();
    };

    // (a) a sidecar for a larger object: its pending ranges answer 416
    let out = h.path("unsatisfiable");
    plant(&out, &sidecar("run-o", &hash, 2_000_000, "0-9"), 2_000_000);
    h.fakes.clear_logs();
    let output = ok(h.pull("run-o", &out, &ranged));
    assert!(fs::read(out.join("big.bin")).unwrap() == body);
    assert!(
        stderr(&output).contains("cloudlease pull: big.bin: the origin has no such range"),
        "{}",
        stderr(&output)
    );
    let log = h.fakes.origin_log();
    let statuses: Vec<u16> = log
        .iter()
        .filter(|r| r.key == key)
        .map(|r| r.status)
        .collect();
    assert!(statuses.contains(&416), "{statuses:?}");
    // after the 416s, all ten ranges of the real object come down afresh
    let fresh: BTreeSet<String> = log
        .iter()
        .filter(|r| r.key == key && r.status == 206)
        .filter_map(|r| r.range.clone())
        .collect();
    assert_eq!(fresh.len(), 10, "{fresh:?}");
    assert!(!out.join(".pull/1.ranges").exists() && !out.join(".pull/1.partial").exists());

    // (d) a sidecar from another run, object or hash, or an older format, is reset rather than
    // trusted: trusted, its "every range done" would hash a partial of zeros
    let zeros = "0".repeat(64);
    let cases = [
        sidecar("run-other", &hash, 1_000_000, "0-9"),
        sidecar("run-o", &hash, 1_000_000, "0-9").replace("name big.bin", "name other.bin"),
        sidecar("run-o", &zeros, 1_000_000, "0-9"),
        "cloudlease-pull-ranges 1\ntotal 1000000\nbase 0\nrange-bytes 100000\ndone 0-9\n"
            .to_owned(),
    ];
    for (index, text) in cases.iter().enumerate() {
        let out = h.path(&format!("foreign-{index}"));
        plant(&out, text, 1_000_000);
        h.fakes.clear_logs();
        ok(h.pull("run-o", &out, &ranged));
        assert!(fs::read(out.join("big.bin")).unwrap() == body, "{text}");
        assert_eq!(ranges_of(&h, key).len(), 10, "{text}");
    }
    // the same sidecar with the right run, name and hash is trusted: nothing is fetched,
    // and the zeros fail the hash
    let out = h.path("trusted");
    plant(&out, &sidecar("run-o", &hash, 1_000_000, "0-9"), 1_000_000);
    h.fakes.clear_logs();
    let output = fails(h.pull("run-o", &out, &ranged));
    assert!(stderr(&output).contains("big.bin does not match its blake3 hash"));
    assert!(ranges_of(&h, key).is_empty());
}

// a ranged partial resumes only through its sidecar: an origin that stops serving ranges, or
// STAGE_RANGE_JOBS=1, starts the object over as one stream
#[test]
fn ranged_partials_start_over_as_one_stream() {
    let h = Harness::new();
    let body = one_file_run(&h, "run-d");
    let key = "staging/run-d/big.bin";
    let ranged = [("STAGE_RANGE_JOBS", "4"), ("STAGE_RANGE_BYTES", "100000")];
    // a pull whose range at 300000 never comes leaves a sparse partial and its sidecar
    let interrupted = |out: &Path| {
        h.fakes.fault(Fault {
            key: key.into(),
            offset: Some(300_000),
            kind: FaultKind::Status(500),
            times: None,
        });
        fails(h.pull("run-d", out, &ranged));
        h.fakes.clear_faults();
        let done = done_ranges(&out.join(".pull/1.ranges"));
        assert!(!done.is_empty() && !done.contains(&3), "{done:?}");
        h.fakes.clear_logs();
    };

    // (c) one stream never reads the holes as data
    let out = h.path("single");
    interrupted(&out);
    ok(h.pull("run-d", &out, &[("STAGE_RANGE_JOBS", "1")]));
    assert!(fs::read(out.join("big.bin")).unwrap() == body);
    assert_eq!(ranges_of(&h, key), [None]);
    assert!(!out.join(".pull/1.ranges").exists());

    // (b) an origin that now ignores Range answers the ranges 200, and the object comes whole
    let out = h.path("dropped");
    interrupted(&out);
    h.fakes.set_origin_mode(OriginMode::IgnoreRange);
    let output = ok(h.pull("run-d", &out, &ranged));
    assert!(fs::read(out.join("big.bin")).unwrap() == body);
    assert!(
        stderr(&output).contains(
            "cloudlease pull: big.bin: the origin stopped serving byte ranges; starting it again\n"
        ),
        "{}",
        stderr(&output)
    );
    let statuses: Vec<u16> = h
        .fakes
        .origin_log()
        .into_iter()
        .filter(|request| request.key == key)
        .map(|request| request.status)
        .collect();
    assert!(statuses.iter().all(|status| *status == 200), "{statuses:?}");
    assert!(!out.join(".pull/1.ranges").exists() && !out.join(".pull/1.partial").exists());
}

// the smallest STAGE_RANGE_BYTES still cuts an object into ranges of that size
#[test]
fn the_smallest_range_size_pulls_in_small_ranges() {
    let h = Harness::new();
    let body = bytes("small", 20_000);
    h.publish(
        "run-t",
        &[("small.bin", &body)],
        &line_for("small.bin", &body),
    );
    let out = h.path("out");
    ok(h.pull(
        "run-t",
        &out,
        &[("STAGE_RANGE_JOBS", "8"), ("STAGE_RANGE_BYTES", "1024")],
    ));
    assert!(fs::read(out.join("small.bin")).unwrap() == body);
    let mut requested = ranges_of(&h, "staging/run-t/small.bin");
    requested.sort();
    let mut expected: Vec<Option<String>> = (0..20_u64)
        .map(|index| {
            let start = index * 1024;
            Some(format!("bytes={start}-{}", (start + 1023).min(19_999)))
        })
        .collect();
    expected.sort();
    assert_eq!(requested, expected);
}

// a stream cut mid-body resumes after what arrived; failures are retried
#[test]
fn single_streams_retry_and_resume_after_a_cut() {
    let h = Harness::new();
    let body = one_file_run(&h, "run-c");
    let key = "staging/run-c/big.bin";
    for kind in [
        FaultKind::Status(500),
        FaultKind::Status(503),
        FaultKind::Cut(250_000),
    ] {
        h.fakes.fault(Fault {
            key: key.into(),
            offset: None,
            kind,
            times: Some(1),
        });
    }
    let out = h.path("out");
    ok(h.pull("run-c", &out, &[("STAGE_RANGE_JOBS", "1")]));
    assert!(fs::read(out.join("big.bin")).unwrap() == body);
    let requests: Vec<(Option<String>, u16)> = h
        .fakes
        .origin_log()
        .into_iter()
        .filter(|request| request.key == key)
        .map(|request| (request.range, request.status))
        .collect();
    assert_eq!(
        requests,
        [
            (None, 500),
            (None, 503),
            (None, 200),
            (Some("bytes=250000-".to_owned()), 206),
        ]
    );

    // in ranges, a cut range resumes inside itself
    h.fakes.clear_logs();
    h.fakes.fault(Fault {
        key: key.into(),
        offset: Some(200_000),
        kind: FaultKind::Cut(30_000),
        times: Some(1),
    });
    let out = h.path("ranged");
    ok(h.pull(
        "run-c",
        &out,
        &[("STAGE_RANGE_JOBS", "3"), ("STAGE_RANGE_BYTES", "100000")],
    ));
    assert!(fs::read(out.join("big.bin")).unwrap() == body);
    let ranges = ranges_of(&h, key);
    assert!(
        ranges.contains(&Some("bytes=230000-299999".to_owned())),
        "{ranges:?}"
    );
    assert_eq!(ranges.len(), 11);
}

// a reader that goes away mid-pull stops it starting more downloads, rather than letting the
// rest of a large run transfer before it exits
#[test]
fn a_closed_stdout_stops_a_pull_starting_downloads() {
    let h = Harness::new();
    let names = ["a.bin", "b.bin", "c.bin", "d.bin"];
    for name in names {
        let file = h.write(&format!("src/{name}"), &bytes(name, 100));
        ok(h.put("run-1", &file, None));
    }
    let sums = h.seal("run-1");
    h.fakes.clear_logs();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = h
        .pull_command(&[("STAGE_SUMS_BLAKE3", sums.as_str()), ("STAGE_JOBS", "1")])
        .arg("run-1")
        .arg(h.path("closed"))
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stderr(&output), "");
    let fetched: Vec<String> = h
        .fakes
        .origin_log()
        .into_iter()
        .map(|request| request.key)
        .filter(|key| key.ends_with(".bin"))
        .collect();
    assert_eq!(
        fetched,
        ["staging/run-1/a.bin"],
        "only the first download, whose line failed"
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
