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
//! 2. writes each client file, then runs each client command, stopping at the first failure
//!
//! Everything goes to `/var/log/cloudlease-boot.log`. File contents travel base64-encoded and
//! every path and argument is single-quoted, so nothing the client sends is parsed by the
//! shell. User data stays readable through the metadata service, which is why boot data may
//! hold nothing secret beyond the lease token, which can only renew or release its own lease.

use std::fmt::Write as _;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use cloudlease_core::time::UnixMillis;
use cloudlease_provider::digitalocean::BootScript;
pub use cloudlease_provider::trust::{BootFile, BootPayload, TrustedBoot, TrustedBootError};
use serde::Serialize;
use thiserror::Error;

use crate::time::Timestamp;

/// Where the machine finds its lease and lease token
pub const LEASE_FILE: &str = "/etc/cloudlease/lease.json";

/// Where the boot script logs
pub const BOOT_LOG: &str = "/var/log/cloudlease-boot.log";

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

/// Renders the droplet's user data
pub fn render_user_data(
    lease: &LeaseFile<'_>,
    boot: &TrustedBoot,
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

/// Checks that boot data renders within the user data limit for any lease, and returns the
/// largest script it can render
///
/// It renders with the longest lease ID, token and deadline a run can produce,
/// so boot data too large once rendered is refused before a machine is admitted or anything
/// is created. A provider that wraps the script checks the result again with
/// [`ProviderClass::check_user_data`](crate::config::ProviderClass::check_user_data).
pub fn check_fits(boot: &TrustedBoot, api_base: &str) -> Result<BootScript, BootError> {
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

    render_user_data(&lease, boot)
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
        BootError, BootFile, BootPayload, LeaseFile, TrustedBoot, check_fits, quote,
        render_user_data,
    };
    use crate::time::Timestamp;

    fn payload() -> BootPayload {
        BootPayload {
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
            check_fits(&TrustedBoot::new(payload()).unwrap(), api_base).map(drop),
            Ok(())
        );

        // within the 32 KiB JSON limit, but every quote becomes four bytes once quoted
        let quotes = BootPayload {
            files: Vec::new(),
            run: vec![vec!["'".repeat(3_900); 8]],
        };
        let boot = TrustedBoot::new(quotes).unwrap();
        assert_eq!(
            check_fits(&boot, api_base).map(drop),
            Err(BootError::UserDataTooLarge)
        );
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
        let script = render_user_data(&lease(), &TrustedBoot::new(payload()).unwrap()).unwrap();
        let script = script.as_str();

        let lease_at = script.find("'/etc/cloudlease/lease.json' 0600").unwrap();
        let file_at = script.find("'/etc/homebased/config.toml' '0600'").unwrap();
        let run_at = script
            .find("'/bin/sh' '/usr/local/lib/homebased/boot.sh'")
            .unwrap();
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(lease_at < file_at && file_at < run_at);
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
}
