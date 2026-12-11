//! Names, hashes and indices parsed once from untrusted input, so the code that stages, seals
//! and pulls never re-checks raw strings
//!
//! Every rule is a full-string, ASCII-only match

use std::collections::HashMap;
use std::fmt::{self, Display, Formatter};
use std::str::FromStr;

use blob_beam::SafeRelPath;
use blob_beam::bulk::check_layout;
use blob_beam::engine::WORKING_SUFFIXES;
use thiserror::Error;

/// The manifest `seal` writes, which no staged name may take
pub const SUMS_NAME: &str = "BLAKE3SUMS";

/// The manifest of split files `seal` writes, which no staged name may take
pub const ASSEMBLE_NAME: &str = "ASSEMBLE";

/// The directory older pulls kept partial downloads in, still reserved so a run never lands
/// files among an old pull's leftovers
pub const PULL_STATE_DIR: &str = ".pull";

/// The lock file a pull holds in its output directory, which no staged name may take
pub const PULL_LOCK_NAME: &str = ".cloudlease-pull.lock";

/// The largest part index and part count a split file can have, set by its 4-digit suffix
pub const MAX_PART_INDEX: u16 = 9999;

/// The longest file name, in bytes, ext4, XFS and APFS store
pub const MAX_SEGMENT_BYTES: usize = 255;

/// The longest last segment a pulled name may have, so its longest working file
/// (`<name>.blob-beam.state.json.tmp`) still fits in one file name
pub const MAX_PULLED_LAST_BYTES: usize = MAX_SEGMENT_BYTES - longest(&WORKING_SUFFIXES);

/// The longest last segment a staged name may have, so a split file's part
/// (`<name>.part-NNNN`) still has room for its working files
pub const MAX_STAGED_LAST_BYTES: usize = MAX_PULLED_LAST_BYTES - ".part-0000".len();

const fn longest(suffixes: &[&str]) -> usize {
    let mut longest = 0;
    let mut index = 0;
    while index < suffixes.len() {
        if suffixes[index].len() > longest {
            longest = suffixes[index].len();
        }
        index += 1;
    }
    longest
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
}

// the shared segment rule of staged and manifest names: `^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$`
fn is_segmented(raw: &str) -> bool {
    !raw.is_empty()
        && raw
            .split('/')
            .all(|segment| !segment.is_empty() && segment.bytes().all(is_name_byte))
}

fn has_dot_segment(raw: &str) -> bool {
    raw.split('/')
        .any(|segment| segment == "." || segment == "..")
}

// any case counts, since a case-insensitive file system makes `.PULL` the same directory
fn first_segment_is(raw: &str, reserved: &str) -> bool {
    raw.split('/')
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case(reserved))
}

fn is_pull_state(raw: &str) -> bool {
    first_segment_is(raw, PULL_STATE_DIR)
}

fn is_pull_lock(raw: &str) -> bool {
    first_segment_is(raw, PULL_LOCK_NAME)
}

// any segment, in any case, since a later pull of `<name>` would take a file or directory named
// `<name>.blob-beam.part` for its own working file
fn is_working_file(raw: &str) -> bool {
    raw.split('/').any(|segment| {
        let segment = segment.to_ascii_lowercase();
        WORKING_SUFFIXES
            .iter()
            .any(|suffix| segment.ends_with(suffix))
    })
}

// every directory segment fits one file name, and the last one leaves `last_max` room
fn fits(raw: &str, last_max: usize) -> bool {
    let (directories, last) = raw.rsplit_once('/').unwrap_or(("", raw));
    last.len() <= last_max
        && directories
            .split('/')
            .all(|segment| segment.len() <= MAX_SEGMENT_BYTES)
}

// splits `<base>.part-NNNN` at the last suffix, as `\.part-([0-9]{4})$` matches; the base may be
// empty here, and part names refuse that themselves
fn split_part_suffix(raw: &str) -> Option<(&str, PartIndex)> {
    let (base, digits) = raw.rsplit_once(".part-")?;
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let index = digits.parse().ok()?;
    Some((base, PartIndex(index)))
}

/// Two paths of one run that cannot both land in one directory tree
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TreeConflict {
    /// A file is also another path's directory, so one would land inside the other
    #[error("{0} is both a file and a directory")]
    FileAndDirectory(String),
    /// Two paths, or two of their directories, differ only in the case of their letters, so
    /// a case-insensitive file system lands both in one place
    #[error("{0} and {1} differ only in case")]
    Case(String, String),
    /// A path is the working file blob-beam keeps beside another while downloading it
    #[error("{0}")]
    Layout(String),
}

/// Refuses paths that would collide once they land: a path that is also a directory of
/// another, two paths equal but for ASCII case, ancestors included, so `Dir` and `dir/file`
/// collide as well, and two spellings of one directory, so `Data/a` and `data/b` collide too
/// (a case-insensitive file system would land both in whichever spelling came first)
pub fn check_tree<'a>(paths: impl IntoIterator<Item = &'a str>) -> Result<(), TreeConflict> {
    let paths: Vec<&str> = paths.into_iter().collect();
    // each path folded once; ASCII folding keeps every byte in place, so each directory below
    // is a slice of its folded path rather than a copy of its own
    let lowered: Vec<String> = paths.iter().map(|path| path.to_ascii_lowercase()).collect();
    let mut folded: HashMap<&str, &str> = HashMap::with_capacity(paths.len());
    for (path, lower) in paths.iter().zip(&lowered) {
        if let Some(other) = folded.insert(lower, path)
            && other != *path
        {
            return Err(TreeConflict::Case(other.to_owned(), (*path).to_owned()));
        }
    }
    // in the paths' order, so the same run is always refused with the same message
    for lower in &lowered {
        for (slash, _) in lower.match_indices('/') {
            if let Some(file) = folded.get(&lower[..slash]) {
                return Err(TreeConflict::FileAndDirectory((*file).to_owned()));
            }
        }
    }
    let mut directories: HashMap<&str, &str> = HashMap::new();
    for (path, lower) in paths.iter().zip(&lowered) {
        for (slash, _) in path.match_indices('/') {
            let directory = &path[..slash];
            if let Some(other) = directories.insert(&lower[..slash], directory)
                && other != directory
            {
                return Err(TreeConflict::Case(other.to_owned(), directory.to_owned()));
            }
        }
    }
    Ok(())
}

/// [`check_tree`], then blob-beam's own layout check, which also refuses a path that is
/// another's working file (`<path>.blob-beam.part` and the like), so every run `seal` writes
/// is one `pull` lands
///
/// Every staged and manifest name is a [`SafeRelPath`] already; one that somehow is not is
/// refused as a layout conflict rather than skipped
pub fn check_landing<'a>(paths: impl IntoIterator<Item = &'a str>) -> Result<(), TreeConflict> {
    let paths: Vec<&str> = paths.into_iter().collect();
    check_tree(paths.iter().copied())?;
    let safe = paths
        .iter()
        .map(|path| path.parse::<SafeRelPath>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| TreeConflict::Layout(format!("{error:#}")))?;
    check_layout(&safe).map_err(|error| TreeConflict::Layout(format!("{error:#}")))
}

/// A staging run: letters, digits, '.', '_' and '-', not starting with '.'
///
/// A run is one path segment under the stage prefix, so it can never climb out of it
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RunName(String);

/// A run name that breaks the run rule
///
/// Displays as `must be letters, digits, '.', '_' and '-': <run>`, for the caller to prefix
/// with what named it (`STAGE_RUN` or `run`)
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("must be letters, digits, '.', '_' and '-': {0}")]
pub struct RunNameError(pub String);

impl RunName {
    /// Parses a run name, refusing anything but `^[A-Za-z0-9_-][A-Za-z0-9._-]*$`
    pub fn parse(raw: &str) -> Result<Self, RunNameError> {
        match raw.as_bytes() {
            [first, rest @ ..]
                if *first != b'.'
                    && is_name_byte(*first)
                    && rest.iter().all(|b| is_name_byte(*b)) =>
            {
                Ok(Self(raw.to_owned()))
            }
            _ => Err(RunNameError(raw.to_owned())),
        }
    }

    /// The run as text
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for RunName {
    type Err = RunNameError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl Display for RunName {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A name `stage put` may stage a file as: '/'-separated plain segments that cannot climb out
/// of the run, collide with the seal's manifests, a split file's parts, or pull's partials
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectName(String);

/// Why a name cannot be staged, in the order the checks run
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ObjectNameError {
    /// Empty, or holding an empty segment or a byte outside `[A-Za-z0-9._-]`
    #[error("name must be '/'-separated segments of letters, digits, '.', '_' and '-': {0}")]
    Segments(String),
    /// A `.` or `..` segment, which would resolve outside the name
    #[error("name must not have a '.' or '..' segment: {0}")]
    DotSegment(String),
    /// A segment too long to land with its working files beside it
    #[error(
        "name segments must be at most {MAX_SEGMENT_BYTES} bytes, the last at most {MAX_STAGED_LAST_BYTES}: {0}"
    )]
    TooLong(String),
    /// Exactly `BLAKE3SUMS` or `ASSEMBLE`
    #[error("{0} is reserved for the seal")]
    Reserved(String),
    /// Ending in `.part-NNNN`, which split files' parts use
    #[error("names ending in .part-NNNN are reserved for split files: {0}")]
    PartSuffix(String),
    /// `.pull` or under `.pull/` in any case, where older pulls kept partial downloads and
    /// so pull refuses the run
    #[error("names under .pull are reserved for pull's partial downloads: {0}")]
    PullState(String),
    /// `.cloudlease-pull.lock` or under it in any case, the lock pull holds in its output
    #[error("{PULL_LOCK_NAME} is reserved for pull's lock: {0}")]
    PullLock(String),
    /// A segment ending in a suffix of pull's working files, in any case
    #[error(
        "names ending in .blob-beam.part, .blob-beam.state.json, .blob-beam.state.json.tmp or .blob-beam.partial are reserved for pull's working files: {0}"
    )]
    WorkingFile(String),
}

impl ObjectName {
    /// Parses a staged name, refusing it with the first rule it breaks
    pub fn parse(raw: &str) -> Result<Self, ObjectNameError> {
        if !is_segmented(raw) {
            return Err(ObjectNameError::Segments(raw.to_owned()));
        }
        if has_dot_segment(raw) {
            return Err(ObjectNameError::DotSegment(raw.to_owned()));
        }
        if !fits(raw, MAX_STAGED_LAST_BYTES) {
            return Err(ObjectNameError::TooLong(raw.to_owned()));
        }
        if raw == SUMS_NAME || raw == ASSEMBLE_NAME {
            return Err(ObjectNameError::Reserved(raw.to_owned()));
        }
        if split_part_suffix(raw).is_some() {
            return Err(ObjectNameError::PartSuffix(raw.to_owned()));
        }
        if is_pull_state(raw) {
            return Err(ObjectNameError::PullState(raw.to_owned()));
        }
        if is_pull_lock(raw) {
            return Err(ObjectNameError::PullLock(raw.to_owned()));
        }
        if is_working_file(raw) {
            return Err(ObjectNameError::WorkingFile(raw.to_owned()));
        }
        Ok(Self(raw.to_owned()))
    }

    /// The name as text
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ObjectName {
    type Err = ObjectNameError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl Display for ObjectName {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A name a pulled `BLAKE3SUMS` line may carry: a path that stays inside the output tree,
/// off the names pull reserves (`.pull`, its lock and its working files) and short enough to
/// land with its working files beside it
///
/// Unlike [`ObjectName`] it allows `ASSEMBLE` and `.part-NNNN` names, which a sealed run
/// lists, and refuses `BLAKE3SUMS`, which no run lists
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ManifestName(String);

/// A `BLAKE3SUMS` name pull refuses
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("bad BLAKE3SUMS name: {0}")]
pub struct ManifestNameError(pub String);

impl ManifestName {
    /// Parses a manifest name
    pub fn parse(raw: &str) -> Result<Self, ManifestNameError> {
        let valid = is_segmented(raw)
            && !has_dot_segment(raw)
            && !is_pull_state(raw)
            && !is_pull_lock(raw)
            && !is_working_file(raw)
            && fits(raw, MAX_PULLED_LAST_BYTES)
            && raw != SUMS_NAME;
        if valid {
            Ok(Self(raw.to_owned()))
        } else {
            Err(ManifestNameError(raw.to_owned()))
        }
    }

    /// Whether this is the `ASSEMBLE` entry rather than a file to place
    pub fn is_assemble(&self) -> bool {
        self.0 == ASSEMBLE_NAME
    }

    /// The split file this name is a part of, as `^(.+)\.part-[0-9]{4}$` takes it, or `None`
    /// when it carries no part suffix
    pub fn part_base(&self) -> Option<&str> {
        split_part_suffix(&self.0)
            .map(|(base, _)| base)
            .filter(|base| !base.is_empty())
    }

    /// The name as text
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for ManifestName {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The index of one part of a split file, 0 to 9999, shown as 4 digits
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PartIndex(u16);

/// A part index above 9999
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("part index {0} is above 9999")]
pub struct PartIndexError(pub u64);

impl PartIndex {
    /// The first part
    pub const FIRST: Self = Self(0);

    /// Makes an index from a number, refusing one past 9999
    pub fn new(index: u64) -> Result<Self, PartIndexError> {
        u16::try_from(index)
            .ok()
            .filter(|index| *index <= MAX_PART_INDEX)
            .map(Self)
            .ok_or(PartIndexError(index))
    }

    /// The index as a number
    pub fn get(self) -> u16 {
        self.0
    }

    /// The suffix a part's name carries, `.part-NNNN`
    pub fn suffix(self) -> String {
        format!(".part-{self}")
    }
}

impl Display for PartIndex {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}", self.0)
    }
}

/// How many parts a split file has, 1 to 9999
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PartCount(u16);

/// A part count that is not a decimal number from 1 to 9999
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("part count must be 1 to 9999: {0}")]
pub struct PartCountError(pub String);

impl PartCount {
    /// Makes a count from a number, refusing 0 and anything past 9999
    pub fn new(count: u64) -> Result<Self, PartCountError> {
        u16::try_from(count)
            .ok()
            .filter(|count| (1..=MAX_PART_INDEX).contains(count))
            .map(Self)
            .ok_or_else(|| PartCountError(count.to_string()))
    }

    /// Parses `^[1-9][0-9]*$` up to 9999, as metadata and `ASSEMBLE` carry it
    pub fn parse(raw: &str) -> Result<Self, PartCountError> {
        let digits_only = raw.bytes().all(|b| b.is_ascii_digit());
        if !digits_only || raw.is_empty() || raw.starts_with('0') {
            return Err(PartCountError(raw.to_owned()));
        }
        raw.parse::<u64>()
            .ok()
            .and_then(|count| Self::new(count).ok())
            .ok_or_else(|| PartCountError(raw.to_owned()))
    }

    /// The count as a number
    pub fn get(self) -> u16 {
        self.0
    }

    /// Every index from 0 up to the count, in order
    pub fn indices(self) -> impl Iterator<Item = PartIndex> {
        (0..self.0).map(PartIndex)
    }
}

impl Display for PartCount {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The name of one part of a split file, `<base>.part-NNNN`, whose base is a staged name
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PartName {
    base: ObjectName,
    index: PartIndex,
}

impl PartName {
    /// Names part `index` of `base`
    pub fn new(base: ObjectName, index: PartIndex) -> Self {
        Self { base, index }
    }

    /// Splits `<base>.part-NNNN` with the longest base, or `None` when the name carries no
    /// part suffix or its base is not a name `stage put` writes
    pub fn parse(raw: &str) -> Option<Self> {
        let (base, index) = split_part_suffix(raw)?;
        // an empty base fails here, as `^(.+)` refuses it
        let base = ObjectName::parse(base).ok()?;
        Some(Self { base, index })
    }

    /// The split file this part belongs to
    pub fn base(&self) -> &ObjectName {
        &self.base
    }

    /// Which part this is
    pub fn index(&self) -> PartIndex {
        self.index
    }
}

impl Display for PartName {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}.part-{}", self.base, self.index)
    }
}

/// A BLAKE3 hash, parsed from and shown as 64 lowercase hex digits
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Blake3Hex(blake3::Hash);

/// Text that is not 64 lowercase hex digits
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("not 64 lowercase hex digits: {0}")]
pub struct Blake3HexError(pub String);

impl Blake3Hex {
    /// Parses `^[0-9a-f]{64}$`; uppercase hex is refused, as the manifests never carry it
    pub fn parse(raw: &str) -> Result<Self, Blake3HexError> {
        let lower_hex =
            raw.len() == 64 && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !lower_hex {
            return Err(Blake3HexError(raw.to_owned()));
        }
        blake3::Hash::from_hex(raw)
            .map(Self)
            .map_err(|_| Blake3HexError(raw.to_owned()))
    }

    /// The hash itself
    pub fn hash(&self) -> &blake3::Hash {
        &self.0
    }
}

impl From<blake3::Hash> for Blake3Hex {
    fn from(hash: blake3::Hash) -> Self {
        Self(hash)
    }
}

impl FromStr for Blake3Hex {
    type Err = Blake3HexError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl Display for Blake3Hex {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.to_hex().as_str())
    }
}

/// The key prefix every run is staged under: one lowercase segment ending in a slash, the
/// rule Terraform gives `staging_prefix`
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StagePrefix(String);

/// A prefix that is not one segment ending in a slash
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("STAGE_PREFIX must be one path segment ending in a slash: {0}")]
pub struct StagePrefixError(pub String);

impl StagePrefix {
    /// The prefix when `STAGE_PREFIX` is unset or empty
    pub const DEFAULT: &str = "staging/";

    /// Parses `^[a-z0-9][a-z0-9-]*/$`
    pub fn parse(raw: &str) -> Result<Self, StagePrefixError> {
        let segment = raw.strip_suffix('/').unwrap_or_default();
        let valid = match segment.as_bytes() {
            [first, rest @ ..] => {
                is_lower_alnum(*first) && rest.iter().all(|b| is_lower_alnum(*b) || *b == b'-')
            }
            [] => false,
        };
        if valid {
            Ok(Self(raw.to_owned()))
        } else {
            Err(StagePrefixError(raw.to_owned()))
        }
    }

    /// The prefix as text, with its trailing slash
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for StagePrefix {
    fn default() -> Self {
        Self(Self::DEFAULT.to_owned())
    }
}

impl Display for StagePrefix {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An S3 bucket name, the rule `mint` has always checked
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BucketName(String);

/// A bucket that is not shaped like an S3 bucket name
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("STAGE_BUCKET is not a bucket name: {0}")]
pub struct BucketNameError(pub String);

impl BucketName {
    /// Parses `^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$`
    pub fn parse(raw: &str) -> Result<Self, BucketNameError> {
        let valid = match raw.as_bytes() {
            [first, middle @ .., last] => {
                is_lower_alnum(*first)
                    && is_lower_alnum(*last)
                    && (1..=61).contains(&middle.len())
                    && middle
                        .iter()
                        .all(|b| is_lower_alnum(*b) || matches!(b, b'.' | b'-'))
            }
            _ => false,
        };
        if valid {
            Ok(Self(raw.to_owned()))
        } else {
            Err(BucketNameError(raw.to_owned()))
        }
    }

    /// The bucket as text
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Display for BucketName {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_lower_alnum(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

/// An AWS region code such as `us-east-1` or `us-gov-west-1`
///
/// The region goes into endpoint URLs and the env file `mint` writes, so a newline or slash
/// in it could inject lines or redirect requests
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AwsRegion(String);

/// A region that is not shaped like an AWS region code
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("STAGE_REGION is not an AWS region: {0}")]
pub struct AwsRegionError(pub String);

impl AwsRegion {
    /// The region when `STAGE_REGION` is unset or empty for `stage`
    pub const DEFAULT: &str = "us-east-1";

    /// Parses `^[a-z]{2}(-gov)?-[a-z]+-[0-9]$`, Terraform's region rule
    pub fn parse(raw: &str) -> Result<Self, AwsRegionError> {
        let words = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase());
        let country = |part: &str| part.len() == 2 && words(part);
        let digit = |part: &str| part.len() == 1 && part.bytes().all(|b| b.is_ascii_digit());
        let parts: Vec<&str> = raw.split('-').collect();
        let valid = match parts.as_slice() {
            [cc, area, n] => country(cc) && words(area) && digit(n),
            [cc, "gov", area, n] => country(cc) && words(area) && digit(n),
            _ => false,
        };
        if valid {
            Ok(Self(raw.to_owned()))
        } else {
            Err(AwsRegionError(raw.to_owned()))
        }
    }

    /// The region as text
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The regional S3 endpoint, which the VPC gateway endpoint routes
    pub fn s3_endpoint(&self) -> String {
        format!("https://s3.{}.amazonaws.com", self.0)
    }
}

impl Default for AwsRegion {
    fn default() -> Self {
        Self(Self::DEFAULT.to_owned())
    }
}

impl Display for AwsRegion {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AwsRegion, Blake3Hex, BucketName, MAX_PULLED_LAST_BYTES, MAX_STAGED_LAST_BYTES,
        ManifestName, ObjectName, ObjectNameError, PartCount, PartIndex, PartName, RunName,
        StagePrefix,
    };

    #[test]
    fn run_names_follow_the_run_rule() {
        for good in ["run-1", "-x", "_x", "a.b", "A9", "x..y", "a-"] {
            assert_eq!(RunName::parse(good).unwrap().as_str(), good);
        }
        for bad in ["", ".run", "../run", "a/b", "a b", "a\n", "é", "a\0"] {
            let error = RunName::parse(bad).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("must be letters, digits, '.', '_' and '-': {bad}")
            );
        }
    }

    #[test]
    fn object_names_refuse_in_check_order() {
        for good in [
            "a.bin",
            "sub/b.bin",
            "a.part-x",
            "a.part-12345",
            "x/.pullx",
            "x/.PULL",
            ".pullx",
            ".PULLx/y",
            "..a",
        ] {
            assert_eq!(ObjectName::parse(good).unwrap().as_str(), good);
        }
        let cases = [
            ("", ObjectNameError::Segments(String::new())),
            ("a//b", ObjectNameError::Segments("a//b".into())),
            ("/a", ObjectNameError::Segments("/a".into())),
            ("a/", ObjectNameError::Segments("a/".into())),
            ("a b", ObjectNameError::Segments("a b".into())),
            ("a\tb", ObjectNameError::Segments("a\tb".into())),
            ("../escape", ObjectNameError::DotSegment("../escape".into())),
            ("a/./b", ObjectNameError::DotSegment("a/./b".into())),
            ("a/..", ObjectNameError::DotSegment("a/..".into())),
            ("BLAKE3SUMS", ObjectNameError::Reserved("BLAKE3SUMS".into())),
            ("ASSEMBLE", ObjectNameError::Reserved("ASSEMBLE".into())),
            (
                "a.bin.part-0001",
                ObjectNameError::PartSuffix("a.bin.part-0001".into()),
            ),
            (
                ".part-0001",
                ObjectNameError::PartSuffix(".part-0001".into()),
            ),
            (".pull", ObjectNameError::PullState(".pull".into())),
            (".pull/x", ObjectNameError::PullState(".pull/x".into())),
            (".PULL", ObjectNameError::PullState(".PULL".into())),
            (".Pull/foo", ObjectNameError::PullState(".Pull/foo".into())),
            (
                ".cloudlease-pull.lock",
                ObjectNameError::PullLock(".cloudlease-pull.lock".into()),
            ),
            (
                ".CloudLease-Pull.LOCK/x",
                ObjectNameError::PullLock(".CloudLease-Pull.LOCK/x".into()),
            ),
            (
                "data.part-0000.blob-beam.part",
                ObjectNameError::WorkingFile("data.part-0000.blob-beam.part".into()),
            ),
            (
                "report.BLOB-BEAM.Partial",
                ObjectNameError::WorkingFile("report.BLOB-BEAM.Partial".into()),
            ),
            (
                "a.blob-beam.state.json/b",
                ObjectNameError::WorkingFile("a.blob-beam.state.json/b".into()),
            ),
        ];
        for (raw, expected) in cases {
            assert_eq!(ObjectName::parse(raw).unwrap_err(), expected, "{raw:?}");
        }
        assert_eq!(
            ObjectName::parse("../escape").unwrap_err().to_string(),
            "name must not have a '.' or '..' segment: ../escape"
        );
        assert_eq!(
            ObjectName::parse("BLAKE3SUMS").unwrap_err().to_string(),
            "BLAKE3SUMS is reserved for the seal"
        );
    }

    #[test]
    fn names_leave_room_for_their_working_files() {
        // a split part's working file is `<name>.part-NNNN.blob-beam.state.json.tmp`
        assert_eq!(MAX_STAGED_LAST_BYTES, 220);
        assert_eq!(MAX_PULLED_LAST_BYTES, 230);
        let staged = "a".repeat(220);
        assert_eq!(ObjectName::parse(&staged).unwrap().as_str(), staged);
        let long = "a".repeat(221);
        assert_eq!(
            ObjectName::parse(&long).unwrap_err(),
            ObjectNameError::TooLong(long.clone())
        );
        assert_eq!(
            ObjectName::parse(&format!("{long}/x")).unwrap().as_str(),
            format!("{long}/x")
        );
        let directory = "d".repeat(256);
        assert!(ObjectName::parse(&format!("{directory}/x")).is_err());
        assert!(
            ObjectName::parse(&long)
                .unwrap_err()
                .to_string()
                .starts_with("name segments must be at most 255 bytes, the last at most 220: ")
        );

        let pulled = format!("{}.part-0000", "a".repeat(220));
        assert_eq!(ManifestName::parse(&pulled).unwrap().as_str(), pulled);
        assert!(ManifestName::parse(&"a".repeat(231)).is_err());
        assert!(ManifestName::parse(&format!("{directory}/x")).is_err());
        for working in [
            "report.blob-beam.part",
            "x/a.BLOB-BEAM.state.json.tmp",
            "a.blob-beam.partial/b",
        ] {
            assert!(ManifestName::parse(working).is_err(), "{working}");
        }
    }

    #[test]
    fn nested_seal_names_are_ordinary_names() {
        assert_eq!(
            ObjectName::parse("x/BLAKE3SUMS").unwrap().as_str(),
            "x/BLAKE3SUMS"
        );
        assert_eq!(
            ManifestName::parse("x/BLAKE3SUMS").unwrap().as_str(),
            "x/BLAKE3SUMS"
        );
    }

    #[test]
    fn manifest_names_allow_parts_and_assemble_only() {
        assert!(ManifestName::parse("ASSEMBLE").unwrap().is_assemble());
        assert!(!ManifestName::parse("a.bin").unwrap().is_assemble());
        assert_eq!(
            ManifestName::parse("big.bin.part-0000").unwrap().as_str(),
            "big.bin.part-0000"
        );
        for bad in [
            "../x",
            ".pull",
            ".pull/x",
            ".PULL",
            ".Pull/foo",
            ".cloudlease-pull.lock",
            ".CLOUDLEASE-PULL.LOCK",
            "BLAKE3SUMS",
            "a//b",
            "a/./b",
            "",
        ] {
            assert_eq!(
                ManifestName::parse(bad).unwrap_err().to_string(),
                format!("bad BLAKE3SUMS name: {bad}")
            );
        }
    }

    #[test]
    fn trees_refuse_nesting_and_case_collisions() {
        use super::{TreeConflict, check_tree};

        assert_eq!(
            check_tree(["a/b", "a/c", "b", "C/d", "c/e.bin"]),
            Err(TreeConflict::Case("C".into(), "c".into()))
        );
        assert_eq!(check_tree(["a/b", "a/c", "B", "c/d"]), Ok(()));
        assert_eq!(check_tree([]), Ok(()));
        let cases: [(&[&str], TreeConflict); 7] = [
            (&["a", "a/b"], TreeConflict::FileAndDirectory("a".into())),
            (
                &["a/b/c", "a/b"],
                TreeConflict::FileAndDirectory("a/b".into()),
            ),
            (
                &["Report.bin", "report.bin"],
                TreeConflict::Case("Report.bin".into(), "report.bin".into()),
            ),
            (
                &["Dir", "dir/file"],
                TreeConflict::FileAndDirectory("Dir".into()),
            ),
            (
                &["x/Dir", "X/dir/f"],
                TreeConflict::FileAndDirectory("x/Dir".into()),
            ),
            // two spellings of one directory land in whichever came first
            (
                &["Data/a", "data/b"],
                TreeConflict::Case("Data".into(), "data".into()),
            ),
            (
                &["a/Sub/x", "a/sub/y"],
                TreeConflict::Case("a/Sub".into(), "a/sub".into()),
            ),
        ];
        for (paths, expected) in cases {
            assert_eq!(
                check_tree(paths.iter().copied()),
                Err(expected),
                "{paths:?}"
            );
        }
        assert_eq!(
            check_tree(["Report.bin", "report.bin"])
                .unwrap_err()
                .to_string(),
            "Report.bin and report.bin differ only in case"
        );
    }

    #[test]
    fn landing_also_refuses_download_working_files() {
        use super::{TreeConflict, check_landing};

        assert_eq!(check_landing(["a", "a.part", "b/c"]), Ok(()));
        let Err(TreeConflict::Layout(message)) = check_landing(["big", "BIG.blob-beam.partial"])
        else {
            panic!("a working file in another case must collide");
        };
        assert!(message.contains("working file of big"), "{message}");
        assert_eq!(
            check_landing(["Data/a", "data/b"]),
            Err(TreeConflict::Case("Data".into(), "data".into()))
        );
    }

    #[test]
    fn part_indices_render_four_digits_up_to_9999() {
        assert_eq!(PartIndex::new(0).unwrap().to_string(), "0000");
        assert_eq!(PartIndex::new(42).unwrap().suffix(), ".part-0042");
        assert_eq!(PartIndex::new(9999).unwrap().get(), 9999);
        assert!(PartIndex::new(10_000).is_err());
        assert!(PartIndex::new(u64::MAX).is_err());
    }

    #[test]
    fn part_counts_are_1_to_9999_without_leading_zeros() {
        assert_eq!(PartCount::parse("2").unwrap().get(), 2);
        assert_eq!(PartCount::parse("9999").unwrap().get(), 9999);
        for bad in [
            "0",
            "",
            "01",
            "10000",
            "+2",
            "-1",
            "2 ",
            "99999999999999999999999",
        ] {
            assert!(PartCount::parse(bad).is_err(), "{bad:?}");
        }
        let indices: Vec<String> = PartCount::new(3)
            .unwrap()
            .indices()
            .map(|index| index.to_string())
            .collect();
        assert_eq!(indices, ["0000", "0001", "0002"]);
    }

    #[test]
    fn part_names_split_on_the_last_suffix() {
        let part = PartName::parse("a.part-x.part-0003").unwrap();
        assert_eq!(part.base().as_str(), "a.part-x");
        assert_eq!(part.index().get(), 3);
        assert_eq!(part.to_string(), "a.part-x.part-0003");
        // the longest base ends in a part suffix itself, which put never stages
        assert_eq!(PartName::parse("a.part-0000.part-0003"), None);
        let part = PartName::parse("sub/big.bin.part-0001").unwrap();
        assert_eq!(part.base().as_str(), "sub/big.bin");
        for bad in [
            ".part-0001",
            "a.part-001",
            "a.part-00001",
            "a.part-000x",
            "../a.part-0000",
        ] {
            assert_eq!(PartName::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn blake3_hex_is_64_lowercase_digits() {
        let hash = blake3::hash(b"abc");
        let hex = hash.to_hex().to_string();
        let parsed = Blake3Hex::parse(&hex).unwrap();
        assert_eq!(parsed.to_string(), hex);
        assert_eq!(parsed.hash(), &hash);
        assert_eq!(Blake3Hex::from(hash), parsed);
        for bad in [
            hex.to_uppercase(),
            hex[..63].to_owned(),
            format!("{hex}0"),
            format!("{}g", &hex[..63]),
            String::new(),
        ] {
            assert!(Blake3Hex::parse(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn stage_prefixes_are_one_lowercase_segment_with_a_slash() {
        assert_eq!(StagePrefix::default().as_str(), "staging/");
        for good in ["staging/", "a/", "0-x/", "stage-2/"] {
            assert_eq!(StagePrefix::parse(good).unwrap().as_str(), good);
        }
        for bad in ["staging", "/", "-a/", "a/b/", "Staging/", "a_b/", "a//", ""] {
            assert_eq!(
                StagePrefix::parse(bad).unwrap_err().to_string(),
                format!("STAGE_PREFIX must be one path segment ending in a slash: {bad}")
            );
        }
    }

    #[test]
    fn bucket_names_follow_mints_rule() {
        for good in ["bucket", "a.b-c", "abc", &"a".repeat(63)] {
            assert_eq!(BucketName::parse(good).unwrap().as_str(), good);
        }
        for bad in [
            "ab",
            "-ab",
            "ab-",
            "Bucket",
            "a_b",
            "a/b",
            "",
            &"a".repeat(64),
        ] {
            assert_eq!(
                BucketName::parse(bad).unwrap_err().to_string(),
                format!("STAGE_BUCKET is not a bucket name: {bad}")
            );
        }
    }

    #[test]
    fn manifest_part_bases_take_the_longest_prefix() {
        let base = |raw: &str| {
            ManifestName::parse(raw)
                .unwrap()
                .part_base()
                .map(str::to_owned)
        };
        assert_eq!(base("big.bin.part-0001").as_deref(), Some("big.bin"));
        assert_eq!(
            base("x.part-0000.part-0001").as_deref(),
            Some("x.part-0000")
        );
        assert_eq!(base("a.bin"), None);
        assert_eq!(base(".part-0001"), None);
        assert_eq!(base("a.part-001"), None);
    }

    #[test]
    fn regions_follow_terraforms_rule() {
        assert_eq!(AwsRegion::default().as_str(), "us-east-1");
        for good in [
            "us-east-1",
            "eu-central-2",
            "us-gov-west-1",
            "us-gov-1",
            "ap-southeast-4",
        ] {
            assert_eq!(AwsRegion::parse(good).unwrap().as_str(), good);
        }
        for bad in [
            "",
            "us-east-12",
            "useast-1",
            "US-east-1",
            "us-east-1\nX=1",
            "u-east-1",
            "us--1",
        ] {
            assert_eq!(
                AwsRegion::parse(bad).unwrap_err().to_string(),
                format!("STAGE_REGION is not an AWS region: {bad}")
            );
        }
        assert_eq!(
            AwsRegion::parse("eu-west-3").unwrap().s3_endpoint(),
            "https://s3.eu-west-3.amazonaws.com"
        );
    }
}
