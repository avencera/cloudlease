//! `cloudlease scratch`: the pure disk choice over `lsblk` output, and the binary run against
//! fake `mountpoint`, `lsblk`, `mdadm`, `mkfs.ext4`, `mount`, `df` and `apt-get` on `PATH`
//! that log their argv, so no root or real disk is needed

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use cloudlease_cli::scratch::{DiskPlan, LsblkDisk, NotADevice, instance_store_disks};
use tempfile::TempDir;

const EBS_ROOT: &str = "/dev/nvme0n1 Amazon Elastic Block Store              ";

fn store(device: &str) -> String {
    format!("{device} Amazon EC2 NVMe Instance Storage          ")
}

fn devices(disks: &[LsblkDisk]) -> Vec<&str> {
    disks.iter().map(LsblkDisk::as_str).collect()
}

#[test]
fn only_instance_store_is_picked_in_lsblk_order() {
    assert!(instance_store_disks("").unwrap().is_empty());
    assert!(
        instance_store_disks(&format!("{EBS_ROOT}\n"))
            .unwrap()
            .is_empty()
    );
    // a loop device has an empty MODEL
    let loops = format!("/dev/loop0 \n/dev/loop1 \n{EBS_ROOT}\n");
    assert!(instance_store_disks(&loops).unwrap().is_empty());

    let one = format!("{EBS_ROOT}\n{}\n", store("/dev/nvme1n1"));
    assert_eq!(
        devices(&instance_store_disks(&one).unwrap()),
        ["/dev/nvme1n1"]
    );

    for count in [2, 4, 8] {
        let names: Vec<String> = (1..=count)
            .rev()
            .map(|n| format!("/dev/nvme{n}n1"))
            .collect();
        let mut lines = vec![EBS_ROOT.to_owned(), "/dev/loop0 ".to_owned()];
        lines.extend(names.iter().map(|name| store(name)));
        let picked = instance_store_disks(&lines.join("\n")).unwrap();
        assert_eq!(devices(&picked), names, "{count} disks");
    }

    // padded columns, a tab, and no trailing newline all read the same
    let padded = "  /dev/nvme2n1   Amazon EC2 NVMe Instance Storage\n\n/dev/nvme3n1\tAmazon EC2 NVMe Instance Storage";
    assert_eq!(
        devices(&instance_store_disks(padded).unwrap()),
        ["/dev/nvme2n1", "/dev/nvme3n1"]
    );
}

#[test]
fn a_model_line_without_a_device_is_refused() {
    let line = "  Amazon EC2 NVMe Instance Storage";
    assert_eq!(instance_store_disks(line), Err(NotADevice(line.to_owned())));
}

#[test]
fn the_plan_follows_the_disk_count() {
    let disks = |text: &str| instance_store_disks(text).unwrap();
    assert_eq!(DiskPlan::from_disks(Vec::new()), DiskPlan::RootVolume);
    assert_eq!(DiskPlan::from_disks(Vec::new()).disk_count(), 0);
    let single = DiskPlan::from_disks(disks(&store("/dev/nvme1n1")));
    let DiskPlan::Single(disk) = &single else {
        panic!("one disk is used as is: {single:?}");
    };
    assert_eq!(disk.as_str(), "/dev/nvme1n1");
    assert_eq!(single.disk_count(), 1);
    let two = format!("{}\n{}", store("/dev/nvme1n1"), store("/dev/nvme2n1"));
    let raid = DiskPlan::from_disks(disks(&two));
    let DiskPlan::Raid(members) = &raid else {
        panic!("two disks are striped: {raid:?}");
    };
    assert_eq!(devices(members.disks()), ["/dev/nvme1n1", "/dev/nvme2n1"]);
    assert_eq!(raid.disk_count(), 2);
}

/// A temp dir with a log of every call and an empty `bin` that `apt-get install` puts mdadm in,
/// ahead of the shared fake tools on `PATH`
struct Machine {
    temp: TempDir,
    with_mdadm: bool,
}

const LOGGING_TOOL: &str = r#"#!/bin/sh
printf '%s\n' "${0##*/} $*" >>"$FAKE_LOG"
"#;

const FAILABLE: &str = r#"[ "${FAKE_FAIL:-}" = "${0##*/}" ] && exit 3
exit 0"#;

/// The shared fake tools: every one but mdadm in `tools`, and mdadm alone in `mdadm`
struct FakeTools {
    tools: PathBuf,
    mdadm: PathBuf,
}

/// Installs the fake tools once per test process
///
/// A script written by one test thread while another forks stays open for writing in the
/// forked child until it execs, and exec of a file open for writing fails with ETXTBSY. So each
/// script is written under a unique name, closed, and renamed into place before any test runs
/// a command
fn fake_tools() -> &'static FakeTools {
    static TOOLS: OnceLock<FakeTools> = OnceLock::new();
    TOOLS.get_or_init(|| {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("scratch-fakes");
        let fakes = FakeTools {
            tools: root.join("tools"),
            mdadm: root.join("mdadm"),
        };
        install_tool(&fakes.tools, "mountpoint", r#"[ -n "${FAKE_MOUNTED:-}" ]"#);
        install_tool(&fakes.tools, "lsblk", r#"exec /bin/cat "$FAKE_LSBLK""#);
        install_tool(
            &fakes.tools,
            "blkid",
            r#"[ -n "${FAKE_SCRATCH:-}" ] || exit 2
echo "$FAKE_SCRATCH""#,
        );
        install_tool(&fakes.tools, "mkfs.ext4", FAILABLE);
        install_tool(&fakes.tools, "mount", FAILABLE);
        install_tool(&fakes.tools, "df", "printf 'Size\\n 6.9T\\n'");
        install_tool(
            &fakes.tools,
            "apt-get",
            r#"printf 'DEBIAN_FRONTEND=%s\n' "${DEBIAN_FRONTEND:-}" >>"$FAKE_LOG"
# installing mdadm puts it on PATH, as the real package does
[ "$1" = install ] && /bin/cp "$FAKE_MDADM" "$FAKE_BIN/mdadm"
exit 0"#,
        );
        install_tool(&fakes.mdadm, "mdadm", FAILABLE);
        fakes
    })
}

fn install_tool(dir: &Path, name: &str, body: &str) {
    fs::create_dir_all(dir).unwrap();
    let staged = tempfile::Builder::new()
        .tempfile_in(dir)
        .unwrap()
        .into_temp_path();
    fs::write(&staged, format!("{LOGGING_TOOL}{body}\n")).unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).unwrap();
    staged.persist(dir.join(name)).unwrap();
}

impl Machine {
    fn new(lsblk: &str, with_mdadm: bool) -> Self {
        fake_tools();
        let machine = Self {
            temp: tempfile::tempdir().unwrap(),
            with_mdadm,
        };
        fs::create_dir_all(machine.bin()).unwrap();
        fs::write(machine.temp.path().join("lsblk.out"), lsblk).unwrap();
        machine
    }

    fn bin(&self) -> PathBuf {
        self.temp.path().join("bin")
    }

    fn mount(&self) -> PathBuf {
        self.temp.path().join("mnt/scratch")
    }

    fn path(&self) -> OsString {
        let fakes = fake_tools();
        let mut dirs = vec![self.bin(), fakes.tools.clone()];
        if self.with_mdadm {
            dirs.push(fakes.mdadm.clone());
        }
        std::env::join_paths(dirs).unwrap()
    }

    fn run(&self, args: &[&str], env: &[(&str, &OsStr)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_cloudlease"))
            .arg("scratch")
            .args(args)
            .env_clear()
            .env("PATH", self.path())
            .env("FAKE_LOG", self.temp.path().join("calls"))
            .env("FAKE_LSBLK", self.temp.path().join("lsblk.out"))
            .env("FAKE_BIN", self.bin())
            .env("FAKE_MDADM", fake_tools().mdadm.join("mdadm"))
            .envs(env.iter().copied())
            .output()
            .unwrap()
    }

    fn run_at_mount(&self, env: &[(&str, &OsStr)]) -> Output {
        self.run(&[self.mount().to_str().unwrap()], env)
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.temp.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[test]
fn an_existing_mount_is_left_alone() {
    let machine = Machine::new(&store("/dev/nvme1n1"), true);
    let output = machine.run_at_mount(&[("FAKE_MOUNTED", OsStr::new("1"))]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    let mount = machine.mount();
    assert_eq!(
        machine.calls(),
        [format!("mountpoint -q {}", mount.display())]
    );
    assert!(!mount.exists());
}

#[test]
fn no_mount_argument_or_an_empty_one_means_slash_scratch() {
    let machine = Machine::new("", true);
    for args in [&[][..], &[""][..]] {
        let output = machine.run(args, &[("FAKE_MOUNTED", OsStr::new("1"))]);
        assert!(output.status.success(), "{}", stderr(&output));
    }
    assert_eq!(
        machine.calls(),
        ["mountpoint -q /scratch", "mountpoint -q /scratch"]
    );
}

#[test]
fn no_instance_store_uses_the_root_volume() {
    let machine = Machine::new(&format!("{EBS_ROOT}\n/dev/loop0 \n"), true);
    let output = machine.run_at_mount(&[]);
    assert!(output.status.success(), "{}", stderr(&output));
    let mount = machine.mount();
    assert_eq!(
        stdout(&output),
        format!(
            "scratch: no instance store, using the root volume at {}\n",
            mount.display()
        )
    );
    assert_eq!(
        machine.calls(),
        [
            format!("mountpoint -q {}", mount.display()),
            "lsblk -dnpo NAME,MODEL".to_owned()
        ]
    );
    assert!(mount.is_dir());
    assert_eq!(mode(&mount), 0o1777);
}

#[test]
fn one_disk_is_formatted_and_mounted_as_is() {
    let machine = Machine::new(&format!("{EBS_ROOT}\n{}\n", store("/dev/nvme1n1")), true);
    let output = machine.run_at_mount(&[]);
    assert!(output.status.success(), "{}", stderr(&output));
    let mount = machine.mount().display().to_string();
    assert_eq!(
        machine.calls(),
        [
            format!("mountpoint -q {mount}"),
            "lsblk -dnpo NAME,MODEL".to_owned(),
            "blkid -L scratch".to_owned(),
            "mkfs.ext4 -F -q -m 0 -L scratch -E nodiscard,lazy_itable_init=1,lazy_journal_init=1 /dev/nvme1n1".to_owned(),
            format!("mount -o noatime /dev/nvme1n1 {mount}"),
            format!("df -h --output=size {mount}"),
        ]
    );
    assert_eq!(
        stdout(&output),
        format!("scratch: 1 instance-store disk(s) mounted at {mount} (6.9T)\n")
    );
    assert_eq!(mode(&machine.mount()), 0o1777);
}

// instance store survives a reboot, so scratch made before one is mounted again, not formatted
#[test]
fn scratch_from_before_a_reboot_is_mounted_not_formatted() {
    for lsblk in [
        store("/dev/nvme1n1"),
        format!("{}\n{}\n", store("/dev/nvme1n1"), store("/dev/nvme2n1")),
    ] {
        let machine = Machine::new(&lsblk, true);
        let output = machine.run_at_mount(&[("FAKE_SCRATCH", OsStr::new("/dev/md127"))]);
        assert!(output.status.success(), "{}", stderr(&output));
        let mount = machine.mount().display().to_string();
        assert_eq!(
            machine.calls(),
            [
                format!("mountpoint -q {mount}"),
                "lsblk -dnpo NAME,MODEL".to_owned(),
                "blkid -L scratch".to_owned(),
                format!("mount -o noatime /dev/md127 {mount}"),
            ]
        );
        assert_eq!(
            stdout(&output),
            format!("scratch: mounted the existing scratch /dev/md127 at {mount}\n")
        );
    }
}

#[test]
fn four_disks_are_striped_in_lsblk_order() {
    let lsblk = [
        EBS_ROOT.to_owned(),
        store("/dev/nvme3n1"),
        store("/dev/nvme1n1"),
        store("/dev/nvme4n1"),
        store("/dev/nvme2n1"),
    ]
    .join("\n");
    let machine = Machine::new(&lsblk, true);
    let output = machine.run_at_mount(&[]);
    assert!(output.status.success(), "{}", stderr(&output));
    let mount = machine.mount().display().to_string();
    assert_eq!(
        machine.calls(),
        [
            format!("mountpoint -q {mount}"),
            "lsblk -dnpo NAME,MODEL".to_owned(),
            "blkid -L scratch".to_owned(),
            "mdadm --create /dev/md/scratch --run --level=0 --raid-devices=4 /dev/nvme3n1 /dev/nvme1n1 /dev/nvme4n1 /dev/nvme2n1".to_owned(),
            "mkfs.ext4 -F -q -m 0 -L scratch -E nodiscard,lazy_itable_init=1,lazy_journal_init=1 /dev/md/scratch".to_owned(),
            format!("mount -o noatime /dev/md/scratch {mount}"),
            format!("df -h --output=size {mount}"),
        ]
    );
    assert_eq!(
        stdout(&output),
        format!("scratch: 4 instance-store disk(s) mounted at {mount} (6.9T)\n")
    );
}

#[test]
fn a_missing_mdadm_is_installed_noninteractively_first() {
    let lsblk = format!("{}\n{}\n", store("/dev/nvme1n1"), store("/dev/nvme2n1"));
    let machine = Machine::new(&lsblk, false);
    let output = machine.run_at_mount(&[]);
    assert!(output.status.success(), "{}", stderr(&output));
    let calls = machine.calls();
    assert_eq!(
        calls[3..7],
        [
            "apt-get update -q",
            "DEBIAN_FRONTEND=",
            "apt-get install -y -q mdadm",
            "DEBIAN_FRONTEND=noninteractive",
        ]
    );
    assert_eq!(
        calls[7],
        "mdadm --create /dev/md/scratch --run --level=0 --raid-devices=2 /dev/nvme1n1 /dev/nvme2n1"
    );
    assert_eq!(
        stdout(&output),
        format!(
            "scratch: 2 instance-store disk(s) mounted at {} (6.9T)\n",
            machine.mount().display()
        )
    );
}

#[test]
fn a_failed_mkfs_stops_before_mount() {
    let machine = Machine::new(&store("/dev/nvme1n1"), true);
    let output = machine.run_at_mount(&[("FAKE_FAIL", OsStr::new("mkfs.ext4"))]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "scratch: mkfs.ext4 failed: exit status: 3\n"
    );
    assert_eq!(stdout(&output), "");
    let calls = machine.calls();
    assert!(calls.last().unwrap().starts_with("mkfs.ext4 "), "{calls:?}");
    assert!(
        !calls.iter().any(|call| call.starts_with("mount ")),
        "{calls:?}"
    );
}

#[test]
fn a_failed_mdadm_stops_before_mkfs() {
    let lsblk = format!("{}\n{}\n", store("/dev/nvme1n1"), store("/dev/nvme2n1"));
    let machine = Machine::new(&lsblk, true);
    let output = machine.run_at_mount(&[("FAKE_FAIL", OsStr::new("mdadm"))]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stderr(&output), "scratch: mdadm failed: exit status: 3\n");
    assert!(
        !machine
            .calls()
            .iter()
            .any(|call| call.starts_with("mkfs.ext4 "))
    );
}

#[test]
fn a_missing_tool_is_named() {
    let machine = Machine::new(&store("/dev/nvme1n1"), true);
    let bin = machine.bin();
    let output = machine.run_at_mount(&[("PATH", bin.as_os_str())]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("scratch: cannot run mountpoint: "),
        "{}",
        stderr(&output)
    );
    assert!(!machine.mount().exists());
}
