//! `cloudlease scratch`: mounts build scratch on an AWS machine, as root, from its boot commands
//!
//! Every local NVMe instance-store disk is striped into one RAID 0 array (a single disk is used
//! as is) and formatted ext4. A type without instance store, such as c8a or c7a, gets a plain
//! directory on its root volume instead, so one boot works for every type a class offers.
//! Instance store is erased when the instance stops or terminates, which a one-time Spot
//! machine only does at its end, so nothing on it outlives the lease. It survives a reboot,
//! though, so a filesystem labelled `scratch` already there is mounted, never formatted again.
//!
//! `mountpoint`, `lsblk`, `blkid`, `mdadm`, `mkfs.ext4`, `mount`, `df` and `apt-get` stay
//! subprocesses
//! found on `PATH`; only the choice of disks is done here

use std::ffi::{OsStr, OsString};
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use thiserror::Error;

use crate::env::Env;

/// The mount point when none is given
pub const DEFAULT_MOUNT: &str = "/scratch";

/// The RAID 0 array two or more disks are striped into
pub const RAID_DEVICE: &str = "/dev/md/scratch";

/// The model EC2 reports for instance-store disks; EBS volumes report Amazon Elastic Block
/// Store, so the root volume is never picked up
pub const INSTANCE_STORE_MODEL: &str = "Amazon EC2 NVMe Instance Storage";

/// Where scratch is mounted
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountPoint(PathBuf);

impl MountPoint {
    /// The mount point from the command line, where an absent or empty argument means
    /// `/scratch`, as `${1:-/scratch}` read it
    pub fn from_arg(arg: Option<OsString>) -> Self {
        match arg {
            Some(path) if !path.is_empty() => Self(PathBuf::from(path)),
            _ => Self(PathBuf::from(DEFAULT_MOUNT)),
        }
    }

    /// The mount point as a path
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// One instance-store disk, as `lsblk -p` names it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsblkDisk(String);

impl LsblkDisk {
    /// The device path, such as `/dev/nvme1n1`
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for LsblkDisk {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An `lsblk` line naming instance store whose first column is not a device path
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("lsblk listed instance store as {0:?}, which is not a /dev path")]
pub struct NotADevice(pub String);

/// Picks the local NVMe scratch disks (AWS instance store or GCP local SSD) from
/// `lsblk -dnpo NAME,MODEL` output, in lsblk's order
///
/// Matches AWS's `Amazon EC2 NVMe Instance Storage`, GCP's `Google EphemeralDisk`, and GCP's
/// exact NVMe local SSD model `nvme_card` (never `nvme_card-pd` Persistent Disks).
pub fn instance_store_disks(lsblk: &str) -> Result<Vec<LsblkDisk>, NotADevice> {
    lsblk
        .lines()
        .filter(|line| {
            line.contains(INSTANCE_STORE_MODEL) || line.contains("Google EphemeralDisk") || {
                let mut cols = line.split_whitespace();
                cols.next().is_some() && cols.next() == Some("nvme_card") && cols.next().is_none()
            }
        })
        .map(|line| match line.split_whitespace().next() {
            Some(device) if device.starts_with("/dev/") => Ok(LsblkDisk(device.to_owned())),
            _ => Err(NotADevice(line.to_owned())),
        })
        .collect()
}

/// Two or more disks to stripe into one array
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaidMembers(Vec<LsblkDisk>);

impl RaidMembers {
    /// The disks, in lsblk's order
    pub fn disks(&self) -> &[LsblkDisk] {
        &self.0
    }
}

/// What scratch is built on, chosen by how many instance-store disks there are
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiskPlan {
    /// No instance store: a directory on the root volume
    RootVolume,
    /// One disk, formatted as is
    Single(LsblkDisk),
    /// Several disks, striped into [`RAID_DEVICE`]
    Raid(RaidMembers),
}

impl DiskPlan {
    /// Chooses the plan for these disks
    pub fn from_disks(mut disks: Vec<LsblkDisk>) -> Self {
        match disks.len() {
            0 => Self::RootVolume,
            1 => Self::Single(disks.remove(0)),
            _ => Self::Raid(RaidMembers(disks)),
        }
    }

    /// How many instance-store disks the plan uses
    pub fn disk_count(&self) -> usize {
        match self {
            Self::RootVolume => 0,
            Self::Single(_) => 1,
            Self::Raid(members) => members.0.len(),
        }
    }
}

/// What a scratch run did, which prints as its last line
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScratchReport {
    /// Something is already mounted there, so nothing was done and nothing prints
    AlreadyMounted,
    /// No instance store, so scratch is a world-writable directory on the root volume
    RootVolume {
        /// Where scratch is
        mount: MountPoint,
    },
    /// Scratch made before a reboot is mounted again as it was
    Remounted {
        /// The device labelled `scratch`
        device: String,
        /// Where it is mounted
        mount: MountPoint,
    },
    /// Instance store is formatted and mounted
    Mounted {
        /// How many disks it spans
        disks: usize,
        /// Where it is mounted
        mount: MountPoint,
        /// Its size as `df -h` prints it, such as `6.9T`
        size: String,
    },
}

impl ScratchReport {
    /// The line to print on stdout, if any
    pub fn line(&self) -> Option<String> {
        match self {
            Self::AlreadyMounted => None,
            Self::RootVolume { mount } => Some(format!(
                "scratch: no instance store, using the root volume at {}",
                mount.as_path().display()
            )),
            Self::Remounted { device, mount } => Some(format!(
                "scratch: mounted the existing scratch {device} at {}",
                mount.as_path().display()
            )),
            Self::Mounted { disks, mount, size } => Some(format!(
                "scratch: {disks} instance-store disk(s) mounted at {} ({size})",
                mount.as_path().display()
            )),
        }
    }
}

/// Why scratch could not be mounted
#[derive(Debug, Error)]
pub enum ScratchError {
    /// A tool could not be started
    #[error("cannot run {program}: {source}")]
    Spawn {
        /// The tool
        program: &'static str,
        /// Why it would not start
        source: io::Error,
    },
    /// A tool exited unsuccessfully
    #[error("{program} failed: {status}")]
    Failed {
        /// The tool
        program: &'static str,
        /// How it exited
        status: ExitStatus,
    },
    /// lsblk printed something other than a device for instance store
    #[error(transparent)]
    Lsblk(#[from] NotADevice),
    /// The mount point could not be created or opened up
    #[error("cannot prepare {path}: {source}")]
    MountDir {
        /// The mount point
        path: PathBuf,
        /// What went wrong
        source: io::Error,
    },
}

/// Mounts scratch at `mount`, finding the tools on the `PATH` of `env`
pub fn run(mount: MountPoint, env: &Env) -> Result<ScratchReport, ScratchError> {
    let mount_arg = mount.as_path().as_os_str();
    if probe("mountpoint", [OsStr::new("-q"), mount_arg])? {
        return Ok(ScratchReport::AlreadyMounted);
    }

    let lsblk = capture("lsblk", ["-dnpo", "NAME,MODEL"].map(OsStr::new))?;
    let plan = DiskPlan::from_disks(instance_store_disks(&lsblk)?);

    fs::create_dir_all(mount.as_path()).map_err(|source| ScratchError::MountDir {
        path: mount.as_path().to_owned(),
        source,
    })?;

    // udev reassembles an array after a reboot, though perhaps under another md name
    if plan.disk_count() > 0
        && let Some(device) = existing_scratch()?
    {
        call(
            Command::new("mount")
                .args(["-o", "noatime"])
                .arg(&device)
                .arg(mount_arg),
            "mount",
        )?;
        return Ok(ScratchReport::Remounted { device, mount });
    }

    let device: &OsStr = match &plan {
        DiskPlan::RootVolume => {
            open_up(&mount)?;
            return Ok(ScratchReport::RootVolume { mount });
        }
        DiskPlan::Single(disk) => OsStr::new(disk.as_str()),
        DiskPlan::Raid(members) => {
            if env.find_program("mdadm").is_none() {
                call(Command::new("apt-get").args(["update", "-q"]), "apt-get")?;
                call(
                    Command::new("apt-get")
                        .args(["install", "-y", "-q", "mdadm"])
                        .env("DEBIAN_FRONTEND", "noninteractive"),
                    "apt-get",
                )?;
            }
            let raid_devices = format!("--raid-devices={}", members.disks().len());
            call(
                Command::new("mdadm")
                    .args(["--create", RAID_DEVICE, "--run", "--level=0", &raid_devices])
                    .args(members.disks().iter().map(LsblkDisk::as_str)),
                "mdadm",
            )?;
            OsStr::new(RAID_DEVICE)
        }
    };

    // instance store arrives trimmed, so skipping discard makes mkfs take seconds on terabytes
    call(
        Command::new("mkfs.ext4")
            .args(["-F", "-q", "-m", "0", "-L", "scratch", "-E"])
            .arg("nodiscard,lazy_itable_init=1,lazy_journal_init=1")
            .arg(device),
        "mkfs.ext4",
    )?;
    call(
        Command::new("mount")
            .args(["-o", "noatime"])
            .arg(device)
            .arg(mount_arg),
        "mount",
    )?;
    open_up(&mount)?;

    let df = capture(
        "df",
        [OsStr::new("-h"), OsStr::new("--output=size"), mount_arg],
    )?;
    Ok(ScratchReport::Mounted {
        disks: plan.disk_count(),
        size: df_size(&df),
        mount,
    })
}

// the device of a filesystem labelled `scratch`, which only an earlier run makes; blkid exits
// non-zero when there is none
fn existing_scratch() -> Result<Option<String>, ScratchError> {
    let output = Command::new("blkid")
        .args(["-L", "scratch"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|source| ScratchError::Spawn {
            program: "blkid",
            source,
        })?;
    let device = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((output.status.success() && !device.is_empty()).then_some(device))
}

/// The size column of `df -h --output=size` output, as `tail -n 1 | tr -d ' '` takes it
pub fn df_size(df: &str) -> String {
    df.lines().last().unwrap_or_default().replace(' ', "")
}

// scratch is shared by every build user on the machine, like /tmp
fn open_up(mount: &MountPoint) -> Result<(), ScratchError> {
    fs::set_permissions(mount.as_path(), fs::Permissions::from_mode(0o1777)).map_err(|source| {
        ScratchError::MountDir {
            path: mount.as_path().to_owned(),
            source,
        }
    })
}

// runs a tool with inherited stdio and fails unless it exits 0
fn call(command: &mut Command, program: &'static str) -> Result<(), ScratchError> {
    let status = command
        .status()
        .map_err(|source| ScratchError::Spawn { program, source })?;
    if status.success() {
        Ok(())
    } else {
        Err(ScratchError::Failed { program, status })
    }
}

// runs a yes/no tool, where any exit but 0 means no
fn probe<'a>(
    program: &'static str,
    args: impl IntoIterator<Item = &'a OsStr>,
) -> Result<bool, ScratchError> {
    Command::new(program)
        .args(args)
        .status()
        .map(|status| status.success())
        .map_err(|source| ScratchError::Spawn { program, source })
}

// runs a tool for its stdout, passing its stderr through
fn capture<'a>(
    program: &'static str,
    args: impl IntoIterator<Item = &'a OsStr>,
) -> Result<String, ScratchError> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|source| ScratchError::Spawn { program, source })?;
    if !output.status.success() {
        return Err(ScratchError::Failed {
            program,
            status: output.status,
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
