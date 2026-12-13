//! Rendering a machine's user data from the client's boot data
//!
//! The client's `boot` object is a [`BootPayload`], checked once into a [`TrustedBoot`]:
//! every machines provider is in the trusted zone, whose machines may write any file and run
//! any command as root at boot.
//!
//! The user data is a POSIX shell script that cloud-init runs once as root. In order, it:
//!
//! 1. writes `/etc/cloudlease/lease.json` (mode 0600): the lease ID, its token, the API base,
//!    the hard deadline and the heartbeat TTL
//! 2. raises the open-file limit to [`OPEN_FILE_LIMIT`], soft and hard, for its own commands
//!    and, through systemd's `DefaultLimitNOFILE`, for every service started after, then
//!    checks both took effect; a machine whose limit stays low stops here, so it never
//!    renews and takes no work
//! 3. on AWS or GCP, writes `/etc/cloudlease/machine.json` (mode 0644): the instance type,
//!    zone and architecture read from the instance metadata service, so the client's jobs can
//!    record what they ran on
//! 4. when the client asks for `prepare`, installs and runs cloudlease's own helpers: the
//!    scratch mount at [`SCRATCH_DIR`] and the build toolchain, so a pool's jobs need not
//!    install them each time
//! 5. writes each client file, then runs each client command, stopping at the first failure
//!
//! Everything goes to `/var/log/cloudlease-boot.log`. File contents travel base64-encoded and
//! every path and argument is single-quoted, so nothing the client sends is parsed by the
//! shell. The metadata service exposes user data. Limit secrets to the lease token,
//! which can only renew or release this lease, and, on GitHub runners, the single-use
//! just-in-time (JIT) runner configuration.

use std::fmt::Write as _;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use cloudlease_core::time::UnixMillis;
use cloudlease_provider::digitalocean::BootScript;
pub use cloudlease_provider::trust::{
    BootFile, BootPayload, Prepare, Toolchain, TrustedBoot, TrustedBootError,
};
use serde::Serialize;
use thiserror::Error;

use crate::time::Timestamp;

/// Where the machine finds its lease and lease token
pub const LEASE_FILE: &str = "/etc/cloudlease/lease.json";

/// Where an AWS or GCP machine finds the instance type, zone and architecture it launched as
pub const MACHINE_FILE: &str = "/etc/cloudlease/machine.json";

/// Where the boot script logs
pub const BOOT_LOG: &str = "/var/log/cloudlease-boot.log";

/// Where `prepare.scratch` mounts build scratch
pub const SCRATCH_DIR: &str = "/scratch";

/// The open-file limit, soft and hard, of the boot commands and of every service started
/// after them
///
/// Ubuntu's systemd gives a service a soft limit of 1024, and a pack build that opened
/// thousands of shards failed with `EMFILE` (2026-12-01). This is the kernel's default
/// `fs.nr_open`, the highest a hard limit may go.
pub const OPEN_FILE_LIMIT: u32 = 1_048_576;

/// The systemd drop-in that sets every service's default open-file limit
pub const NOFILE_DROP_IN: &str = "/etc/systemd/system.conf.d/cloudlease-nofile.conf";

/// Where `prepare.scratch` installs its helper, which a job may run again
pub const SCRATCH_HELPER: &str = "/usr/local/sbin/cloudlease-scratch";

/// Where `prepare.toolchain` installs its helper
pub const TOOLCHAIN_HELPER: &str = "/usr/local/sbin/cloudlease-toolchain";

const SCRATCH_SCRIPT: &str = include_str!("../boot/scratch.sh");
const TOOLCHAIN_SCRIPT: &str = include_str!("../boot/toolchain.sh");

// ends each helper's quoted heredoc, so the shell copies the helper byte for byte
const HELPER_END: &str = "CLOUDLEASE_HELPER_END";

/// Why rendered user data was refused
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum BootError {
    /// The rendered user data passes the provider's limit
    #[error("the rendered user data is too large for the provider")]
    UserDataTooLarge,
}

/// The machine's `lease.json`
#[derive(Clone, Debug, Serialize)]
pub struct LeaseFile<'a> {
    /// The lease
    pub lease_id: &'a str,
    /// The lease token, which can only renew or release this lease
    pub token: &'a str,
    /// The API base URL
    pub api_base: &'a str,
    /// When the lease ends whatever happens
    pub hard_deadline_at: Timestamp,
    /// How long a renew keeps the lease alive
    pub heartbeat_ttl_secs: u64,
}

/// What the boot script records about the machine it runs on, before the client's files
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MachineReport {
    /// Nothing: the class names the one machine it gets
    None,
    /// An EC2 instance's type, zone and architecture, which EC2 chose among the class's
    /// pools, read with IMDSv2 into [`MACHINE_FILE`]; a failed read is logged and the boot
    /// goes on
    Aws,
    /// A Compute Engine instance's name, machine type, zone, architecture and IPs, read from
    /// the GCE metadata server into [`MACHINE_FILE`]; a failed read is logged and the boot
    /// goes on
    Gcp,
}

// `uname -m` says aarch64 where EC2 says arm64
const AWS_MACHINE_REPORT: &str = r#"cloudlease_aws_machine() {
	imds=http://169.254.169.254/latest
	token=$(curl -fsS -m 5 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' "$imds/api/token") || return 1
	get() { curl -fsS -m 5 -H "X-aws-ec2-metadata-token: $token" "$imds/meta-data/$1"; }
	instance_id=$(get instance-id) || return 1
	instance_type=$(get instance-type) || return 1
	zone=$(get placement/availability-zone) || return 1
	case "$(uname -m)" in aarch64) architecture=arm64 ;; *) architecture=$(uname -m) ;; esac
	mkdir -p /etc/cloudlease
	printf '{"provider":"aws","instance_id":"%s","instance_type":"%s","availability_zone":"%s","architecture":"%s"}
' 		"$instance_id" "$instance_type" "$zone" "$architecture" >/etc/cloudlease/machine.json
	chmod 0644 /etc/cloudlease/machine.json
	echo "cloudlease boot: $instance_type ($architecture) in $zone"
}
cloudlease_aws_machine || echo 'cloudlease boot: no instance metadata, so no /etc/cloudlease/machine.json'
"#;

const GCP_MACHINE_REPORT: &str = r#"cloudlease_gcp_machine() {
	mds=http://metadata.google.internal/computeMetadata/v1/instance
	get() { curl -fsS -m 5 -H 'Metadata-Flavor: Google' "$mds/$1"; }
	name=$(get name) || return 1
	machine_type=$(get machine-type) || return 1
	machine_type=${machine_type##*/}
	zone=$(get zone) || return 1
	zone=${zone##*/}
	private_ip=$(get network-interfaces/0/ip 2>/dev/null || true)
	public_ip=$(get network-interfaces/0/access-configs/0/external-ip 2>/dev/null || true)
	case "$(uname -m)" in aarch64) architecture=arm64 ;; *) architecture=$(uname -m) ;; esac
	mkdir -p /etc/cloudlease
	if [ -n "$public_ip" ]; then
		pub_json=$(printf '"%s"' "$public_ip")
	else
		pub_json=null
	fi
	printf '{"provider":"gcp","instance_name":"%s","machine_type":"%s","zone":"%s","architecture":"%s","private_ip":"%s","public_ip":%s}
' 		"$name" "$machine_type" "$zone" "$architecture" "$private_ip" "$pub_json" >/etc/cloudlease/machine.json
	chmod 0644 /etc/cloudlease/machine.json
	echo "cloudlease boot: $machine_type ($architecture) in $zone"
}
cloudlease_gcp_machine || echo 'cloudlease boot: no instance metadata, so no /etc/cloudlease/machine.json'
"#;

/// Renders the machine's user data
pub fn render_user_data(
    lease: &LeaseFile<'_>,
    boot: &TrustedBoot,
    report: MachineReport,
) -> Result<BootScript, BootError> {
    let lease_json = serde_json::to_string(lease).map_err(|_| BootError::UserDataTooLarge)?;
    let mut script = String::new();

    // writes go through a function so each file is created under a 077 umask, never briefly
    // readable by others before its chmod
    let _ = write!(
        script,
        "#!/bin/sh\n\
         # written by cloudlease from the machine's lease and its client's boot data\n\
         set -eu\n\
         exec >>{log} 2>&1\n\
         echo \"cloudlease boot: start $(date -u +%Y-%m-%dT%H:%M:%SZ)\"\n\
         cloudlease_write() {{\n\
         \tmkdir -p \"$(dirname \"$1\")\"\n\
         \t(umask 077 && printf '%s' \"$3\" | base64 -d >\"$1\")\n\
         \tchmod \"$2\" \"$1\"\n\
         }}\n\
         cloudlease_write {lease_file} 0600 {lease}\n",
        log = quote(BOOT_LOG),
        lease_file = quote(LEASE_FILE),
        lease = quote(&STANDARD.encode(lease_json)),
    );
    // systemd reads its manager defaults only when it re-executes, and a service gets them
    // only when it starts, so this comes before prepare or any client command starts one
    render_open_file_limit(&mut script);

    match report {
        MachineReport::None => {}
        MachineReport::Aws => script.push_str(AWS_MACHINE_REPORT),
        MachineReport::Gcp => script.push_str(GCP_MACHINE_REPORT),
    }

    render_prepare(&mut script, boot.payload().prepare);

    for file in &boot.payload().files {
        let _ = writeln!(
            script,
            "cloudlease_write {} {} {}",
            quote(&file.path),
            quote(&file.mode),
            quote(&STANDARD.encode(&file.content)),
        );
    }
    for (index, command) in boot.payload().run.iter().enumerate() {
        let argv: Vec<String> = command.iter().map(|argument| quote(argument)).collect();
        let _ = write!(
            script,
            "echo 'cloudlease boot: command {number}'\n{argv}\n",
            number = index + 1,
            argv = argv.join(" "),
        );
    }
    script.push_str("echo 'cloudlease boot: done'\n");

    BootScript::parse(script).map_err(|_| BootError::UserDataTooLarge)
}

// the time of day in the boot log, so a smoke test can read how much of the boot grace each
// step took
const STAMP: &str = "$(date -u +%H:%M:%S)";

// the argument the toolchain helper takes
const fn toolchain_argument(toolchain: Toolchain) -> &'static str {
    match toolchain {
        Toolchain::BuildTools => "build-tools",
        Toolchain::Rust => "rust",
    }
}

/// Raises the open-file limit of the boot's own shell and systemd's default for later
/// services, stopping the boot when either stays low
fn render_open_file_limit(script: &mut String) {
    let _ = write!(
        script,
        "ulimit -n {limit}\n\
         [ \"$(ulimit -n)\" -ge {limit} ] || {{ echo 'cloudlease boot: the open-file limit is not {limit}'; exit 1; }}\n\
         if command -v systemctl >/dev/null 2>&1; then\n\
         \tmkdir -p {drop_in_dir}\n\
         \tprintf '[Manager]\\nDefaultLimitNOFILE={limit}\\n' >{drop_in}\n\
         \tsystemctl daemon-reexec\n\
         \t[ \"$(systemctl show --property=DefaultLimitNOFILESoft --value)\" -ge {limit} ] || {{ echo 'cloudlease boot: systemd did not raise DefaultLimitNOFILE'; exit 1; }}\n\
         fi\n\
         echo \"cloudlease boot: open-file limit $(ulimit -n)\"\n",
        limit = OPEN_FILE_LIMIT,
        drop_in_dir = quote(NOFILE_DROP_IN.rsplit_once('/').map_or("/", |(dir, _)| dir)),
        drop_in = quote(NOFILE_DROP_IN),
    );
}

/// Installs and runs the helpers `prepare` asks for
fn render_prepare(script: &mut String, prepare: Prepare) {
    let mut install = |path: &str, body: &str| {
        let _ = write!(
            script,
            "mkdir -p /usr/local/sbin\n\
             cat >{path} <<'{HELPER_END}'\n\
             {body}{HELPER_END}\n\
             chmod 0755 {path}\n",
            path = quote(path),
        );
    };
    if prepare.scratch {
        install(SCRATCH_HELPER, SCRATCH_SCRIPT);
    }
    if prepare.toolchain.is_some() {
        install(TOOLCHAIN_HELPER, TOOLCHAIN_SCRIPT);
    }

    if prepare.scratch {
        let _ = write!(
            script,
            "echo \"cloudlease boot: prepare scratch at {STAMP}\"\n{} {}\n",
            quote(SCRATCH_HELPER),
            quote(SCRATCH_DIR),
        );
    }
    if let Some(toolchain) = prepare.toolchain {
        let _ = write!(
            script,
            "echo \"cloudlease boot: prepare toolchain {name} at {STAMP}\"\n{helper} {name}\n",
            helper = quote(TOOLCHAIN_HELPER),
            name = toolchain_argument(toolchain),
        );
    }
    if !prepare.is_nothing() {
        let _ = writeln!(script, "echo \"cloudlease boot: prepared at {STAMP}\"");
    }
}

/// Checks that boot data renders within the user data limit for any lease, and returns the
/// largest script it can render
///
/// It renders with the longest lease ID, token and deadline a run can produce,
/// so boot data too large once rendered is refused before a machine is admitted or anything
/// is created. A provider that wraps the script checks the result again with
/// [`ProviderClass::check_user_data`](crate::config::ProviderClass::check_user_data).
pub fn check_fits(
    boot: &TrustedBoot,
    api_base: &str,
    report: MachineReport,
) -> Result<BootScript, BootError> {
    let longest_run = format!("run_{}", "f".repeat(24));
    let lease_id = format!("{longest_run}-{}", u64::MAX);
    let token = format!("cll_{}", "f".repeat(64));
    // 9999-12-31T23:59:59.999Z, the longest deadline the timestamp format writes
    let latest = UnixMillis::new(253_402_300_799_999).ok_or(BootError::UserDataTooLarge)?;
    let lease = LeaseFile {
        lease_id: &lease_id,
        token: &token,
        api_base,
        hard_deadline_at: Timestamp(latest),
        heartbeat_ttl_secs: u64::MAX,
    };

    render_user_data(&lease, boot, report)
}

/// Quotes a value for a POSIX shell: inside single quotes nothing is special except the
/// quote itself
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use cloudlease_core::time::UnixMillis;

    use super::{
        BootError, BootFile, BootPayload, HELPER_END, LeaseFile, MachineReport, NOFILE_DROP_IN,
        Prepare, SCRATCH_SCRIPT, TOOLCHAIN_SCRIPT, Toolchain, TrustedBoot, check_fits, quote,
        render_open_file_limit, render_user_data,
    };
    use crate::time::Timestamp;

    fn payload() -> BootPayload {
        BootPayload {
            prepare: Prepare::default(),
            files: vec![BootFile {
                path: "/etc/homebased/config.toml".to_owned(),
                mode: "0600".to_owned(),
                content: "join_token = \"it's $(secret)\"\n".to_owned(),
            }],
            run: vec![vec![
                "/bin/sh".to_owned(),
                "/usr/local/lib/homebased/boot.sh".to_owned(),
                "'; rm -rf / #".to_owned(),
            ]],
        }
    }

    /// The rendered script without its open-file block, for tests that run the whole script
    /// under their own shell, which may not raise its limit and must never re-exec the host's
    /// systemd
    fn without_open_file_limit(script: &str) -> String {
        let mut block = String::new();
        render_open_file_limit(&mut block);
        assert!(script.contains(&block));
        script.replace(&block, "")
    }

    fn lease() -> LeaseFile<'static> {
        LeaseFile {
            lease_id: "run_0123456789abcdef01234567-1",
            token: "cll_secret",
            api_base: "https://machines.example.test",
            hard_deadline_at: Timestamp(UnixMillis::new(1_795_572_000_000).unwrap()),
            heartbeat_ttl_secs: 600,
        }
    }

    #[test]
    fn boot_data_that_quoting_inflates_past_the_user_data_limit_is_refused_up_front() {
        let api_base = "https://machines.example.test";
        assert_eq!(
            check_fits(
                &TrustedBoot::new(payload()).unwrap(),
                api_base,
                MachineReport::Aws
            )
            .map(drop),
            Ok(())
        );

        // within the 32 KiB JSON limit, but every quote becomes four bytes once quoted
        let quotes = BootPayload {
            prepare: Prepare::default(),
            files: Vec::new(),
            run: vec![vec!["'".repeat(3_900); 8]],
        };
        let boot = TrustedBoot::new(quotes).unwrap();
        assert_eq!(
            check_fits(&boot, api_base, MachineReport::None).map(drop),
            Err(BootError::UserDataTooLarge)
        );
    }

    #[test]
    fn the_boot_script_stops_when_the_open_file_limit_stays_low() {
        let script = render_user_data(
            &lease(),
            &TrustedBoot::new(payload()).unwrap(),
            MachineReport::None,
        )
        .unwrap();
        let start = script.as_str().find("ulimit -n").unwrap();
        let end = script.as_str().find("if command -v systemctl").unwrap();
        let check = &script.as_str()[start..end];

        // an unprivileged shell whose hard limit is below the target cannot raise it, and the
        // check after the raise must stop the script rather than carry on
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!("ulimit -n 4096; set +e; {check}echo carried-on"))
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(!output.status.success());
        assert!(
            stdout.contains("the open-file limit is not 1048576"),
            "{stdout}"
        );
        assert!(!stdout.contains("carried-on"));
    }

    #[test]
    fn the_boot_script_writes_systemds_limit_and_stops_unless_systemd_reports_it() {
        let script = render_user_data(
            &lease(),
            &TrustedBoot::new(payload()).unwrap(),
            MachineReport::None,
        )
        .unwrap();
        let start = script.as_str().find("if command -v systemctl").unwrap();
        let end = start + script.as_str()[start..].find("\nfi\n").unwrap() + "\nfi\n".len();
        let work = std::env::temp_dir().join(format!("cloudlease-nofile-{}", std::process::id()));
        let drop_in_dir = NOFILE_DROP_IN.rsplit_once('/').unwrap().0;
        let block = script.as_str()[start..end].replace(drop_in_dir, work.to_str().unwrap());

        // a fake systemctl logs its calls and reports the limit the test hands it
        let bin = work.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let systemctl = bin.join("systemctl");
        std::fs::write(
            &systemctl,
            "#!/bin/sh\necho \"$*\" >>\"$CALLS\"\n[ \"$1\" = show ] && echo \"$REPORTED\"\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(
            &systemctl,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let run = |reported: &str| {
            let calls = work.join(format!("calls-{reported}"));
            let output = Command::new("sh")
                .arg("-c")
                .arg(format!("set -eu; {block}echo carried-on"))
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("CALLS", &calls)
                .env("REPORTED", reported)
                .output()
                .unwrap();
            let stdout = String::from_utf8(output.stdout).unwrap();
            let calls = std::fs::read_to_string(calls).unwrap_or_default();
            (output.status.success(), stdout, calls)
        };

        let (ok, stdout, calls) = run("1048576");
        assert!(ok, "{stdout}");
        assert!(stdout.contains("carried-on"));
        assert_eq!(
            calls,
            "daemon-reexec\nshow --property=DefaultLimitNOFILESoft --value\n"
        );
        let drop_in = work.join(NOFILE_DROP_IN.rsplit_once('/').unwrap().1);
        assert_eq!(
            std::fs::read_to_string(&drop_in).unwrap(),
            "[Manager]\nDefaultLimitNOFILE=1048576\n"
        );

        // systemd still reporting its old default stops the boot before any client command
        let (ok, stdout, _) = run("524288");
        assert!(!ok);
        assert!(
            stdout.contains("systemd did not raise DefaultLimitNOFILE"),
            "{stdout}"
        );
        assert!(!stdout.contains("carried-on"));

        std::fs::remove_dir_all(&work).unwrap();
    }

    #[test]
    fn an_aws_machine_records_its_type_zone_and_architecture_from_instance_metadata() {
        let script = render_user_data(
            &lease(),
            &TrustedBoot::new(payload()).unwrap(),
            MachineReport::Aws,
        )
        .unwrap();
        let script = script.as_str();
        // written after the lease and before the client's files, so its commands can read it
        let report_at = script.find("cloudlease_aws_machine()").unwrap();
        assert!(script.find("lease.json").unwrap() < report_at);
        assert!(report_at < script.find("'/etc/homebased/config.toml'").unwrap());

        let report = super::AWS_MACHINE_REPORT;
        let dir = std::env::temp_dir().join(format!("cloudlease-imds-{}", std::process::id()));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = |name: &str, body: &str| {
            let path = bin.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            Command::new("chmod").arg("+x").arg(&path).status().unwrap();
        };
        // IMDSv2: a token from a PUT, then each value with the token header
        fake(
            "curl",
            r#"case "$*" in
  *"-X PUT"*api/token) echo tok ;;
  *"token: tok"*instance-id) echo i-0123456789abcdef0 ;;
  *"token: tok"*instance-type) echo c7g.4xlarge ;;
  *"token: tok"*placement/availability-zone) echo us-east-1b ;;
  *) exit 22 ;;
esac"#,
        );
        fake("uname", "echo aarch64");
        let run = |script: &str| {
            let script = script.replace("/etc/cloudlease", dir.to_str().unwrap());
            Command::new("sh")
                .arg("-c")
                .arg(script)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap()
        };

        let output = run(report);
        assert!(output.status.success());
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("machine.json")).unwrap()).unwrap();
        assert_eq!(
            written,
            serde_json::json!({
                "provider": "aws",
                "instance_id": "i-0123456789abcdef0",
                "instance_type": "c7g.4xlarge",
                "availability_zone": "us-east-1b",
                "architecture": "arm64"
            })
        );

        // without the metadata service the boot goes on, and says why there is no file
        std::fs::remove_file(dir.join("machine.json")).unwrap();
        fake("curl", "exit 7");
        let output = run(&format!("set -eu\n{report}echo next"));
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("no instance metadata") && stdout.ends_with("next\n"));
        assert!(!dir.join("machine.json").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prepare_is_optional_strict_and_left_out_of_records_that_do_not_use_it() {
        // a record without prepare serializes as before, so an older build still reads it
        let plain = serde_json::to_value(payload()).unwrap();
        assert!(plain.get("prepare").is_none());
        let parsed: BootPayload = serde_json::from_value(plain).unwrap();
        assert_eq!(parsed.prepare, Prepare::default());

        let asked: BootPayload = serde_json::from_value(serde_json::json!({
            "prepare": {"scratch": true, "toolchain": "rust"}, "files": [], "run": []
        }))
        .unwrap();
        assert_eq!(
            asked.prepare,
            Prepare {
                scratch: true,
                toolchain: Some(Toolchain::Rust)
            }
        );
        assert_eq!(
            serde_json::to_value(&asked).unwrap()["prepare"],
            serde_json::json!({"scratch": true, "toolchain": "rust"})
        );
        for refused in [
            serde_json::json!({"toolchain": "go"}),
            serde_json::json!({"scratch": "yes"}),
            serde_json::json!({"packages": ["clang"]}),
        ] {
            let body = serde_json::json!({"prepare": refused, "files": [], "run": []});
            assert!(serde_json::from_value::<BootPayload>(body).is_err());
        }

        // with the lease, the AWS report and the open-file limit, both helpers leave more than
        // 8 KiB of EC2's 16 KiB of user data to the client
        let alone = TrustedBoot::new(BootPayload {
            files: Vec::new(),
            run: Vec::new(),
            ..asked
        })
        .unwrap();
        let rendered = check_fits(&alone, "https://machines.example.test", MachineReport::Aws)
            .unwrap()
            .as_str()
            .len();
        assert!(rendered < 8 * 1024, "{rendered} bytes");

        // each helper travels in a quoted heredoc, which its own text must not end early
        for helper in [SCRATCH_SCRIPT, TOOLCHAIN_SCRIPT] {
            assert!(helper.starts_with("#!/bin/sh\n") && helper.ends_with('\n'));
            assert!(!helper.lines().any(|line| line == HELPER_END));
        }
    }

    /// Runs the rendered user data under `sh` with the system paths moved into a temporary
    /// directory and apt, rustup's installer and the disk tools faked
    #[test]
    fn prepare_installs_scratch_and_rust_before_the_clients_commands_run() {
        let dir = std::env::temp_dir().join(format!("cloudlease-prepare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fakes = dir.join("fakes");
        std::fs::create_dir_all(&fakes).unwrap();
        let fake = |name: &str, body: &str| {
            let path = fakes.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            Command::new("chmod").arg("+x").arg(&path).status().unwrap();
        };
        let apt_log = dir.join("apt.log");
        fake("apt-get", &format!("echo \"$*\" >>'{}'", apt_log.display()));
        // no instance store and nothing mounted, so scratch is a directory
        fake("lsblk", "exit 0");
        fake("mountpoint", "exit 1");
        // rustup's installer, downloaded to the file after -o
        fake(
            "curl",
            r#"while [ "$1" != -o ]; do shift; done
cat >"$2" <<'INSTALLER'
mkdir -p "$CARGO_HOME/bin" "$RUSTUP_HOME"
for tool in cargo rustc rustup; do
	printf '#!/bin/sh\necho "%s 1.99.0"\n' "$tool" >"$CARGO_HOME/bin/$tool"
	chmod +x "$CARGO_HOME/bin/$tool"
done
INSTALLER"#,
        );

        let local_bin = dir.join("local-bin");
        let seen = dir.join("seen");
        let boot = TrustedBoot::new(BootPayload {
            prepare: Prepare {
                scratch: true,
                toolchain: Some(Toolchain::Rust),
            },
            files: Vec::new(),
            // the client's command finds cargo through the link prepare made
            run: vec![vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                format!("'{}/cargo' >'{}'", local_bin.display(), seen.display()),
            ]],
        })
        .unwrap();
        let script = render_user_data(&lease(), &boot, MachineReport::None).unwrap();
        let moved = |path: &str| dir.join(path).display().to_string();
        let relocate = |text: &str| {
            text.replace("/usr/local/sbin", &moved("sbin"))
                .replace("/usr/local/bin", &moved("local-bin"))
                .replace("/var/log/cloudlease-boot.log", &moved("boot.log"))
                .replace("/etc/cloudlease", &moved("etc"))
                .replace("'/scratch'", &format!("'{}'", moved("scratch")))
        };
        let script = relocate(&without_open_file_limit(script.as_str()));
        std::fs::create_dir_all(&local_bin).unwrap();

        let output = Command::new("sh")
            .arg("-c")
            .arg(&script)
            .env("PATH", format!("{}:/usr/bin:/bin", fakes.display()))
            .env("CARGO_HOME", dir.join("cargo"))
            .env("RUSTUP_HOME", dir.join("rustup"))
            .output()
            .unwrap();
        let log = std::fs::read_to_string(dir.join("boot.log")).unwrap();
        assert!(output.status.success(), "{log}");

        // the helpers are installed byte for byte, and stay for a job to run again
        assert_eq!(
            std::fs::read_to_string(dir.join("sbin/cloudlease-scratch")).unwrap(),
            relocate(SCRATCH_SCRIPT)
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("sbin/cloudlease-toolchain")).unwrap(),
            relocate(TOOLCHAIN_SCRIPT)
        );
        let apt = std::fs::read_to_string(&apt_log).unwrap();
        assert!(apt.contains("update"), "{apt}");
        assert!(
            apt.contains("install -y --no-install-recommends build-essential pkg-config clang"),
            "{apt}"
        );
        assert!(
            std::fs::symlink_metadata(local_bin.join("cargo"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&seen).unwrap(), "cargo 1.99.0\n");
        assert!(dir.join("scratch").is_dir());

        let at = |needle: &str| {
            log.find(needle)
                .unwrap_or_else(|| panic!("{needle}: {log}"))
        };
        assert!(at("prepare scratch") < at("prepare toolchain rust"));
        assert!(at("toolchain: rustc 1.99.0") < at("cloudlease boot: prepared at "));
        assert!(at("cloudlease boot: prepared at ") < at("command 1"));
        // the shell filled in each step's time
        assert!(!log.contains("$(date"), "{log}");
        assert!(at("command 1") < at("cloudlease boot: done"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Runs each helper alone under `sh` with its system tools faked
    #[test]
    fn helpers_fail_on_a_lost_download_and_keep_scratch_across_a_reboot() {
        let dir = std::env::temp_dir().join(format!("cloudlease-helpers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fakes = dir.join("fakes");
        std::fs::create_dir_all(&fakes).unwrap();
        let calls = dir.join("calls.log");
        let fake = |name: &str, body: &str| {
            let path = fakes.join(name);
            let log = format!("echo \"{name} $*\" >>'{}'", calls.display());
            std::fs::write(&path, format!("#!/bin/sh\n{log}\n{body}\n")).unwrap();
            Command::new("chmod").arg("+x").arg(&path).status().unwrap();
        };
        let run_on = |path: &str, helper: &str, argument: &str| {
            Command::new("/bin/sh")
                .arg("-c")
                .arg(helper)
                .arg("helper")
                .arg(argument)
                .env("PATH", path)
                .env("CARGO_HOME", dir.join("cargo"))
                .env("RUSTUP_HOME", dir.join("rustup"))
                .output()
                .unwrap()
        };
        let system_path = format!("{}:/usr/bin:/bin", fakes.display());
        let run = |helper: &str, argument: &str| run_on(&system_path, helper, argument);

        // rustup's installer never arrives
        fake("apt-get", "exit 0");
        fake("curl", "exit 22");
        let output = run(TOOLCHAIN_SCRIPT, "rust");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(!output.status.success(), "{stdout}");
        assert!(!stdout.contains("ready"), "{stdout}");

        // one instance-store disk that a first boot already formatted, after a reboot
        fake(
            "lsblk",
            "echo '/dev/nvme0n1 Amazon Elastic Block Store'\n\
             echo '/dev/nvme1n1 Amazon EC2 NVMe Instance Storage'",
        );
        fake("mountpoint", "exit 1");
        fake("blkid", "[ \"$*\" = '-L scratch' ] && echo /dev/nvme1n1");
        fake("mkfs.ext4", "exit 0");
        fake("mount", "exit 0");
        let scratch = dir.join("scratch");
        let output = run(SCRATCH_SCRIPT, &scratch.display().to_string());
        assert!(output.status.success());
        let log = std::fs::read_to_string(&calls).unwrap();
        assert!(!log.contains("mkfs.ext4"), "{log}");
        assert!(
            log.contains(&format!(
                "mount -o noatime /dev/nvme1n1 {}",
                scratch.display()
            )),
            "{log}"
        );

        // a fresh disk is formatted, then mounted
        fake("blkid", "exit 2");
        std::fs::remove_file(&calls).unwrap();
        let output = run(SCRATCH_SCRIPT, &scratch.display().to_string());
        assert!(output.status.success());
        let log = std::fs::read_to_string(&calls).unwrap();
        let mkfs = log.find("mkfs.ext4 ").unwrap_or_else(|| panic!("{log}"));
        assert!(
            log[mkfs..].contains("/dev/nvme1n1\nmount -o noatime /dev/nvme1n1"),
            "{log}"
        );

        // a failed disk listing stops the helper rather than settling for the root volume
        fake("lsblk", "exit 1");
        std::fs::remove_file(&calls).unwrap();
        let output = run(SCRATCH_SCRIPT, &scratch.display().to_string());
        assert!(!output.status.success());
        let log = std::fs::read_to_string(&calls).unwrap();
        assert!(!log.contains("mount "), "{log}");

        // two disks without mdadm: apt's package lists are locked at first, so the update is
        // retried, then mdadm is installed and stripes both disks
        fake(
            "lsblk",
            "echo '/dev/nvme1n1 Amazon EC2 NVMe Instance Storage'\n\
             echo '/dev/nvme2n1 Amazon EC2 NVMe Instance Storage'",
        );
        let locked = dir.join("locked-once");
        let mdadm = fakes.join("mdadm");
        fake(
            "apt-get",
            &format!(
                "case \"$*\" in\n\
                 *update) [ -e '{locked}' ] || {{ touch '{locked}'; exit 100; }} ;;\n\
                 *'install -y mdadm') printf '#!/bin/sh\\necho \"mdadm $*\" >>%s\\n' \
                 \"'{calls}'\" >'{mdadm}' && chmod +x '{mdadm}' ;;\n\
                 *) exit 1 ;;\n\
                 esac",
                locked = locked.display(),
                calls = calls.display(),
                mdadm = mdadm.display(),
            ),
        );
        fake("sleep", "exit 0");
        // only the fakes and the plain tools the helper uses, so a host's own mdadm is never
        // found and never touches a real disk
        let tools = dir.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        for tool in ["awk", "grep", "mkdir", "chmod", "touch", "df", "tail", "tr"] {
            let found = ["/usr/bin", "/bin"]
                .iter()
                .map(|bin| std::path::Path::new(bin).join(tool))
                .find(|path| path.exists())
                .unwrap_or_else(|| panic!("no {tool}"));
            std::os::unix::fs::symlink(found, tools.join(tool)).unwrap();
        }
        std::fs::remove_file(&calls).unwrap();
        let isolated = format!("{}:{}", fakes.display(), tools.display());
        let output = run_on(&isolated, SCRATCH_SCRIPT, &scratch.display().to_string());
        let log = std::fs::read_to_string(&calls).unwrap();
        assert!(output.status.success(), "{log}");
        assert_eq!(log.matches("update").count(), 2, "{log}");
        assert!(
            log.contains(
                "mdadm --create /dev/md/scratch --run --level=0 --raid-devices=2 \
                 /dev/nvme1n1 /dev/nvme2n1"
            ),
            "{log}"
        );
        assert!(
            log.contains(&format!(
                "mount -o noatime /dev/md/scratch {}",
                scratch.display()
            )),
            "{log}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_prepare_step_stops_the_boot_before_the_clients_commands() {
        let boot = TrustedBoot::new(BootPayload {
            prepare: Prepare {
                scratch: false,
                toolchain: Some(Toolchain::BuildTools),
            },
            ..payload()
        })
        .unwrap();
        let script = render_user_data(&lease(), &boot, MachineReport::None).unwrap();
        let script = script.as_str();
        // build tools alone install no scratch helper and no Rust
        assert!(!script.contains("cloudlease-scratch"));
        assert!(script.contains("'/usr/local/sbin/cloudlease-toolchain' build-tools\n"));
        let prepare_at = script.find("prepare toolchain build-tools").unwrap();
        assert!(prepare_at < script.find("'/etc/homebased/config.toml'").unwrap());

        let dir = std::env::temp_dir().join(format!("cloudlease-prepfail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("fakes")).unwrap();
        let apt = dir.join("fakes/apt-get");
        std::fs::write(
            &apt,
            "#!/bin/sh\ncase \"$*\" in *install*) exit 100 ;; esac\n",
        )
        .unwrap();
        Command::new("chmod").arg("+x").arg(&apt).status().unwrap();
        let moved = |path: &str| dir.join(path).display().to_string();
        let script = without_open_file_limit(script)
            .replace("/usr/local/sbin", &moved("sbin"))
            .replace("/var/log/cloudlease-boot.log", &moved("boot.log"))
            .replace("/etc/cloudlease", &moved("etc"))
            .replace("/etc/homebased", &moved("homebased"));
        let output = Command::new("sh")
            .arg("-c")
            .arg(&script)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", dir.join("fakes").display()),
            )
            .output()
            .unwrap();

        assert!(!output.status.success());
        assert!(!dir.join("homebased/config.toml").exists());
        let log = std::fs::read_to_string(dir.join("boot.log")).unwrap();
        assert!(!log.contains("command 1") && !log.contains("done"), "{log}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quoting_survives_a_real_shell() {
        let hostile = "it's \"$(touch /tmp/pwned)\" `id` \\ $HOME\nnext";
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!("printf '%s' {}", quote(hostile)))
            .output()
            .unwrap();

        assert_eq!(String::from_utf8(output.stdout).unwrap(), hostile);
    }

    #[test]
    fn user_data_writes_the_lease_first_then_the_files_and_commands_in_order() {
        let script = render_user_data(
            &lease(),
            &TrustedBoot::new(payload()).unwrap(),
            MachineReport::None,
        )
        .unwrap();
        let script = script.as_str();
        assert!(!script.contains("machine.json"));

        let lease_at = script.find("'/etc/cloudlease/lease.json' 0600").unwrap();
        // services the commands start must see the raised limit, so it is set before them
        let limit_at = script.find("DefaultLimitNOFILE=1048576").unwrap();
        let file_at = script.find("'/etc/homebased/config.toml' '0600'").unwrap();
        let run_at = script
            .find("'/bin/sh' '/usr/local/lib/homebased/boot.sh'")
            .unwrap();
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(lease_at < limit_at && limit_at < file_at && file_at < run_at);
        // the hostile argument stays one quoted argument
        assert!(script.contains(r"''\''; rm -rf / #'"));

        // the lease and the file travel base64-encoded, so they arrive byte for byte
        let encoded = |needle: &str| {
            let line = script.lines().find(|line| line.contains(needle)).unwrap();
            let field = line.rsplit(' ').next().unwrap().trim_matches('\'');
            String::from_utf8(STANDARD.decode(field).unwrap()).unwrap()
        };
        let lease_json: serde_json::Value = serde_json::from_str(&encoded("lease.json")).unwrap();
        assert_eq!(lease_json["token"], "cll_secret");
        assert_eq!(lease_json["hard_deadline_at"], "2026-11-25T02:00:00Z");
        assert_eq!(lease_json["heartbeat_ttl_secs"], 600);
        assert_eq!(encoded("config.toml"), payload().files[0].content);
    }

    #[test]
    fn a_gcp_machine_records_its_type_zone_and_ips_from_metadata() {
        let script = render_user_data(
            &lease(),
            &TrustedBoot::new(payload()).unwrap(),
            MachineReport::Gcp,
        )
        .unwrap();
        let script = script.as_str();
        let report_at = script.find("cloudlease_gcp_machine()").unwrap();
        assert!(script.find("lease.json").unwrap() < report_at);
        assert!(report_at < script.find("'/etc/homebased/config.toml'").unwrap());

        let report = super::GCP_MACHINE_REPORT;
        let dir = std::env::temp_dir().join(format!("cloudlease-gcp-mds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = |name: &str, body: &str| {
            let path = bin.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            Command::new("chmod").arg("+x").arg(&path).status().unwrap();
        };
        fake(
            "curl",
            r#"case "$*" in
  *"Metadata-Flavor: Google"*/instance/name) echo clm-0123456789abcdef ;;
  *"Metadata-Flavor: Google"*/instance/machine-type) echo projects/12345/machineTypes/g2-standard-4 ;;
  *"Metadata-Flavor: Google"*/instance/zone) echo projects/12345/zones/us-central1-a ;;
  *"Metadata-Flavor: Google"*/network-interfaces/0/ip) echo 10.128.0.5 ;;
  *"Metadata-Flavor: Google"*/access-configs/0/external-ip) echo 34.120.1.2 ;;
  *) exit 22 ;;
esac"#,
        );
        fake("uname", "echo x86_64");
        let run = |script: &str| {
            let script = script.replace("/etc/cloudlease", dir.to_str().unwrap());
            Command::new("sh")
                .arg("-c")
                .arg(script)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap()
        };

        let output = run(report);
        assert!(output.status.success());
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("machine.json")).unwrap()).unwrap();
        assert_eq!(
            written,
            serde_json::json!({
                "provider": "gcp",
                "instance_name": "clm-0123456789abcdef",
                "machine_type": "g2-standard-4",
                "zone": "us-central1-a",
                "architecture": "x86_64",
                "private_ip": "10.128.0.5",
                "public_ip": "34.120.1.2"
            })
        );

        // when external_ip is false, access-configs/0/external-ip returns 404 -> public_ip null
        fake(
            "curl",
            r#"case "$*" in
  *"Metadata-Flavor: Google"*/instance/name) echo clm-0123456789abcdef ;;
  *"Metadata-Flavor: Google"*/instance/machine-type) echo projects/12345/machineTypes/e2-standard-4 ;;
  *"Metadata-Flavor: Google"*/instance/zone) echo projects/12345/zones/us-east1-b ;;
  *"Metadata-Flavor: Google"*/network-interfaces/0/ip) echo 10.142.0.9 ;;
  *) exit 22 ;;
esac"#,
        );
        let output = run(report);
        assert!(output.status.success());
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("machine.json")).unwrap()).unwrap();
        assert_eq!(written["public_ip"], serde_json::Value::Null);
        assert_eq!(written["private_ip"], "10.142.0.9");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scratch_helper_formats_gcp_local_ssds_and_ignores_persistent_disks() {
        let dir = std::env::temp_dir().join(format!("cloudlease-gcp-ssd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let fakes = dir.join("fakes");
        std::fs::create_dir_all(&fakes).unwrap();
        let calls = dir.join("calls.log");
        let fake = |name: &str, body: &str| {
            let path = fakes.join(name);
            let log = format!("echo \"{name} $*\" >>'{}'", calls.display());
            std::fs::write(&path, format!("#!/bin/sh\n{log}\n{body}\n")).unwrap();
            Command::new("chmod").arg("+x").arg(&path).status().unwrap();
        };
        fake(
            "lsblk",
            "echo '/dev/nvme0n1 nvme_card-pd'\n\
             echo '/dev/sda PersistentDisk'\n\
             echo '/dev/nvme1n1 nvme_card'",
        );
        fake("mountpoint", "exit 1");
        fake("blkid", "exit 2");
        fake("mkfs.ext4", "exit 0");
        fake("mount", "exit 0");
        let scratch = dir.join("scratch");
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(SCRATCH_SCRIPT)
            .arg("helper")
            .arg(scratch.display().to_string())
            .env("PATH", format!("{}:/usr/bin:/bin", fakes.display()))
            .output()
            .unwrap();
        let log = std::fs::read_to_string(&calls).unwrap();
        assert!(output.status.success(), "{log}");
        assert!(log.contains("/dev/nvme1n1"), "{log}");
        assert!(!log.contains("/dev/nvme0n1"), "{log}");
        assert!(!log.contains("/dev/sda"), "{log}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
