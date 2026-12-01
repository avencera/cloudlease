//! The Wrangler command, the only deploy arguments it may get, and the version ID it prints

use std::fmt::{self, Display, Formatter};

use crate::env::Env;

/// The Wrangler command when `WRANGLER` is unset or empty
pub const DEFAULT_WRANGLER: &str = "npx wrangler";

/// The Wrangler command line, split into words
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WranglerCommand {
    program: String,
    args: Vec<String>,
}

/// A `WRANGLER` holding no word
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmptyWrangler;

impl WranglerCommand {
    /// Reads `WRANGLER` as `read -ra` did: its first line, split on spaces and tabs, with no
    /// quoting
    pub fn from_env(env: &Env) -> Result<Self, EmptyWrangler> {
        let raw = env.get("WRANGLER");
        let raw = raw
            .as_ref()
            .map_or(DEFAULT_WRANGLER, |value| value.as_str());
        let first_line = raw.split('\n').next().unwrap_or_default();
        let mut words = first_line
            .split([' ', '\t'])
            .filter(|word| !word.is_empty())
            .map(str::to_owned);
        let program = words.next().ok_or(EmptyWrangler)?;
        Ok(Self {
            program,
            args: words.collect(),
        })
    }

    /// The program to run
    pub fn program(&self) -> &str {
        &self.program
    }

    /// The words after the program
    pub fn args(&self) -> &[String] {
        &self.args
    }
}

impl Display for WranglerCommand {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.program)?;
        for arg in &self.args {
            write!(f, " {arg}")?;
        }
        Ok(())
    }
}

/// One deploy argument Wrangler may get: a version message or tag
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionNote {
    /// `--message`
    Message(String),
    /// `--tag`
    Tag(String),
}

impl VersionNote {
    fn flag(&self) -> &'static str {
        match self {
            Self::Message(_) => "--message",
            Self::Tag(_) => "--tag",
        }
    }

    /// The single argument Wrangler gets, always `--flag=value`, so a value starting with `-`
    /// stays a value
    pub fn to_arg(&self) -> String {
        match self {
            Self::Message(text) | Self::Tag(text) => format!("{}={text}", self.flag()),
        }
    }
}

/// The deploy arguments, at most one message and one tag, in the order given
///
/// Most other deploy flags (`--name`, `--env`, `--var`, `--keep-vars`,
/// `--compatibility-date`, a script path) change what is deployed or where, so nothing on the
/// command line can pick another Worker, environment or config, or change the vars verify
/// compares
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeployArgs(Vec<VersionNote>);

/// A deploy argument the guard refuses
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeployArgError {
    /// Anything but `--message` and `--tag`
    NotAllowed(String),
    /// `--message` or `--tag` as the last argument
    NeedsValue(&'static str),
    /// `--message -x`, whose value Wrangler would read as a flag
    HyphenValue {
        /// The flag
        flag: &'static str,
        /// The value starting with `-`
        value: String,
    },
    /// A second `--message` or `--tag`
    Repeated(&'static str),
}

impl Display for DeployArgError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAllowed(arg) => write!(
                f,
                "deploy passes wrangler only --message and --tag, not '{arg}'; set everything else in wrangler.jsonc"
            ),
            Self::NeedsValue(flag) => write!(f, "{flag} needs a value"),
            Self::HyphenValue { flag, value } => write!(
                f,
                "{flag} needs a value, not '{value}'; pass {flag}={value} for one starting with '-'"
            ),
            Self::Repeated(flag) => write!(f, "{flag} is given more than once"),
        }
    }
}

impl DeployArgs {
    /// Parses the arguments after the deploy directory
    pub fn parse(args: &[String]) -> Result<Self, DeployArgError> {
        let mut notes = Vec::new();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let note = if let Some(text) = arg.strip_prefix("--message=") {
                VersionNote::Message(text.to_owned())
            } else if let Some(tag) = arg.strip_prefix("--tag=") {
                VersionNote::Tag(tag.to_owned())
            } else if arg == "--message" || arg == "--tag" {
                let flag = if arg == "--message" {
                    "--message"
                } else {
                    "--tag"
                };
                let value = args.next().ok_or(DeployArgError::NeedsValue(flag))?;
                if value.starts_with('-') {
                    return Err(DeployArgError::HyphenValue {
                        flag,
                        value: value.clone(),
                    });
                }
                if flag == "--message" {
                    VersionNote::Message(value.clone())
                } else {
                    VersionNote::Tag(value.clone())
                }
            } else {
                return Err(DeployArgError::NotAllowed(arg.clone()));
            };
            if notes
                .iter()
                .any(|seen: &VersionNote| seen.flag() == note.flag())
            {
                return Err(DeployArgError::Repeated(note.flag()));
            }
            notes.push(note);
        }
        Ok(Self(notes))
    }

    /// The arguments Wrangler gets, in the order given
    pub fn to_args(&self) -> Vec<String> {
        self.0.iter().map(VersionNote::to_arg).collect()
    }
}

/// A version ID as `wrangler deploy` prints it: 36 lowercase hex digits and dashes
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionId(String);

impl VersionId {
    /// The ID as text
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for VersionId {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

const VERSION_MARKER: &str = "Current Version ID: ";
const VERSION_LEN: usize = 36;

/// The version ID on the last line that names one, as
/// `sed -n 's/.*Current Version ID: \([0-9a-f-]\{36\}\).*/\1/p' | tail -n 1` found it
///
/// On one line the greedy `.*` takes the rightmost marker followed by 36 ID characters
pub fn last_version_id(output: &str) -> Option<VersionId> {
    output.lines().rev().find_map(|line| {
        line.rmatch_indices(VERSION_MARKER).find_map(|(at, _)| {
            let id = line.get(at + VERSION_MARKER.len()..)?.get(..VERSION_LEN)?;
            id.bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
                .then(|| VersionId(id.to_owned()))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::{DeployArgError, DeployArgs, WranglerCommand, last_version_id};
    use crate::env::Env;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn wrangler_splits_like_read_ra() {
        let default = WranglerCommand::from_env(&Env::default()).unwrap();
        assert_eq!(default.program(), "npx");
        assert_eq!(default.args(), ["wrangler"]);
        let env = Env::from_pairs([("WRANGLER", " node\t/fake/wrangler  x\nignored line")]);
        let wrangler = WranglerCommand::from_env(&env).unwrap();
        assert_eq!(wrangler.program(), "node");
        assert_eq!(wrangler.args(), ["/fake/wrangler", "x"]);
        assert_eq!(wrangler.to_string(), "node /fake/wrangler x");
        let empty_is_default = Env::from_pairs([("WRANGLER", "")]);
        assert_eq!(
            WranglerCommand::from_env(&empty_is_default).unwrap(),
            default
        );
        assert!(WranglerCommand::from_env(&Env::from_pairs([("WRANGLER", "  ")])).is_err());
    }

    #[test]
    fn only_a_message_and_a_tag_pass_and_go_on_as_one_word() {
        let parsed = DeployArgs::parse(&args(&["--message", "afv rollout", "--tag=r6"])).unwrap();
        assert_eq!(parsed.to_args(), ["--message=afv rollout", "--tag=r6"]);
        let parsed = DeployArgs::parse(&args(&["--tag", "r6", "--message=--keep-vars"])).unwrap();
        assert_eq!(parsed.to_args(), ["--tag=r6", "--message=--keep-vars"]);
        assert_eq!(
            DeployArgs::parse(&[]).unwrap().to_args(),
            Vec::<String>::new()
        );
        assert_eq!(
            DeployArgs::parse(&args(&["--message="])).unwrap().to_args(),
            ["--message="]
        );
    }

    #[test]
    fn everything_else_is_refused() {
        assert_eq!(
            DeployArgs::parse(&args(&["--message", "--keep-vars"])),
            Err(DeployArgError::HyphenValue {
                flag: "--message",
                value: "--keep-vars".into()
            })
        );
        assert_eq!(
            DeployArgs::parse(&args(&["--tag"])),
            Err(DeployArgError::NeedsValue("--tag"))
        );
        assert_eq!(
            DeployArgs::parse(&args(&["--tag=a", "--tag", "b"])),
            Err(DeployArgError::Repeated("--tag"))
        );
        assert_eq!(
            DeployArgs::parse(&args(&["--"])).unwrap_err().to_string(),
            "deploy passes wrangler only --message and --tag, not '--'; set everything else in wrangler.jsonc"
        );
        assert_eq!(
            DeployArgs::parse(&args(&["--messages=x"])),
            Err(DeployArgError::NotAllowed("--messages=x".into()))
        );
    }

    #[test]
    fn the_last_version_id_wins() {
        let id = "3bba3163-0000-4000-8000-000000000001";
        let other = "aaaaaaaa-0000-4000-8000-000000000002";
        assert_eq!(
            last_version_id(&format!("Uploaded\nCurrent Version ID: {id}\n"))
                .unwrap()
                .as_str(),
            id
        );
        assert_eq!(
            last_version_id(&format!(
                "Current Version ID: {other}\nx Current Version ID: {id} (live)\n"
            ))
            .unwrap()
            .as_str(),
            id
        );
        // the rightmost marker on a line that is followed by an ID is the one sed keeps
        assert_eq!(
            last_version_id(&format!(
                "Current Version ID: {other} Current Version ID: nope"
            ))
            .unwrap()
            .as_str(),
            other
        );
        assert_eq!(last_version_id("Current Version ID: 3BBA3163-0000"), None);
        assert_eq!(last_version_id("no version here"), None);
    }
}
