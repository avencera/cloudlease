//! The two manifests a sealed run carries, parsed as untrusted input, more strictly than
//! blob-beam's own parsers: a `\r` stays part of a name (and so is refused), lists are capped
//! at [`MAX_ENTRIES`] lines, and the names pull reserves are refused
//!
//! A final line without a newline counts like any other line; the seal always writes one, so
//! only a hand-made manifest lacks it

use std::collections::{HashMap, HashSet};

use thiserror::Error;

use crate::types::{
    ASSEMBLE_NAME, Blake3Hex, ManifestName, ManifestNameError, PartCount, SUMS_NAME, TreeConflict,
};

/// The most lines `BLAKE3SUMS` or `ASSEMBLE` may hold, so an unpinned manifest cannot make
/// pull track an unbounded number of names
pub const MAX_ENTRIES: usize = 500_000;

/// One `BLAKE3SUMS` line
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The object's BLAKE3 hash
    pub hash: Blake3Hex,
    /// The object's name
    pub name: ManifestName,
}

/// A run's `BLAKE3SUMS`: every object it holds, by name
#[derive(Debug, Clone, Default)]
pub struct Manifest {
    entries: Vec<Entry>,
    by_name: HashMap<String, usize>,
}

/// One `ASSEMBLE` line: a split file and the hash it must have once joined
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joined {
    /// The whole file's hash
    pub hash: Blake3Hex,
    /// Where the joined file lands
    pub base: ManifestName,
    /// How many parts it is joined from
    pub parts: PartCount,
}

/// A manifest pull refuses, which stops the pull before anything lands
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ManifestError {
    /// A line that is not `<hash>  <name>`
    #[error("bad BLAKE3SUMS line: {0}")]
    SumsLine(String),
    /// A name that would leave the tree or reach pull's state
    #[error(transparent)]
    SumsName(#[from] ManifestNameError),
    /// The same name twice
    #[error("{0} is listed twice in BLAKE3SUMS")]
    Twice(String),
    /// An `ASSEMBLE` line that is not `<hash> <base> <parts>`
    #[error("bad ASSEMBLE line: {0} {1} {2}")]
    AssembleLine(String, String, String),
    /// A joined file that is also listed as an object, or joined twice
    #[error("{0} is both a file and a joined file")]
    FileAndJoined(String),
    /// Two names that cannot both land: one inside the other, or equal but for case
    #[error(transparent)]
    Tree(#[from] TreeConflict),
    /// More lines than [`MAX_ENTRIES`]
    #[error("{0} lists more than {MAX_ENTRIES} entries")]
    TooManyEntries(&'static str),
}

// lines split at '\n', keeping a final line without one and any '\r', as `read -r` keeps it
fn lines(bytes: &[u8]) -> impl Iterator<Item = String> + '_ {
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    // empty input holds no lines, where "\n" holds one empty line
    (!bytes.is_empty())
        .then(|| body.split(|b| *b == b'\n'))
        .into_iter()
        .flatten()
        .map(|line| String::from_utf8_lossy(line).into_owned())
}

impl Manifest {
    /// Parses `BLAKE3SUMS`: `^([0-9a-f]{64})  (.+)$` per line, each name a [`ManifestName`]
    /// listed once
    pub fn parse(bytes: &[u8]) -> Result<Self, ManifestError> {
        let mut manifest = Self::default();
        for (index, line) in lines(bytes).enumerate() {
            if index >= MAX_ENTRIES {
                return Err(ManifestError::TooManyEntries("BLAKE3SUMS"));
            }
            let parsed = line.get(..64).zip(line.get(64..)).and_then(|(hash, rest)| {
                let name = rest.strip_prefix("  ").filter(|name| !name.is_empty())?;
                Some((Blake3Hex::parse(hash).ok()?, name))
            });
            let Some((hash, name)) = parsed else {
                return Err(ManifestError::SumsLine(line));
            };
            let name = ManifestName::parse(name)?;
            if manifest.by_name.contains_key(name.as_str()) {
                return Err(ManifestError::Twice(name.to_string()));
            }
            manifest
                .by_name
                .insert(name.as_str().to_owned(), manifest.entries.len());
            manifest.entries.push(Entry { hash, name });
        }
        Ok(manifest)
    }

    /// Every entry, in manifest order
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The entry for `name`
    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.by_name.get(name).map(|index| &self.entries[*index])
    }

    /// The `ASSEMBLE` entry, when the run has split files
    pub fn assemble(&self) -> Option<&Entry> {
        self.get(ASSEMBLE_NAME)
    }

    /// Parses `ASSEMBLE` as shell's `read -r whole base parts` splits it: whitespace-separated,
    /// with the rest of the line in the last field
    ///
    /// A joined file may not also be listed in `BLAKE3SUMS` or joined twice
    pub fn joined(&self, bytes: &[u8]) -> Result<Vec<Joined>, ManifestError> {
        let mut joined: Vec<Joined> = Vec::new();
        let mut bases = HashSet::new();
        for (index, line) in lines(bytes).enumerate() {
            if index >= MAX_ENTRIES {
                return Err(ManifestError::TooManyEntries(ASSEMBLE_NAME));
            }
            let (hash, rest) = field(line.trim_matches(is_blank));
            let (base, parts) = field(rest);
            let bad = || ManifestError::AssembleLine(hash.into(), base.into(), parts.into());
            let hash = Blake3Hex::parse(hash).map_err(|_| bad())?;
            let parts = (parts.len() <= 4)
                .then(|| PartCount::parse(parts).ok())
                .flatten()
                .ok_or_else(bad)?;
            let base = ManifestName::parse(base).map_err(|_| bad())?;
            if self.by_name.contains_key(base.as_str()) || !bases.insert(base.clone()) {
                return Err(ManifestError::FileAndJoined(base.to_string()));
            }
            joined.push(Joined { hash, base, parts });
        }
        Ok(joined)
    }

    /// Refuses names that cannot all land, before anything does: a name or joined file that
    /// is also a directory of another, two equal but for case (files or directories), which a
    /// case-insensitive file system would land in one place, or one that is another's
    /// download working file
    ///
    /// `BLAKE3SUMS` and `ASSEMBLE` land in the output beside the files, so they count too
    pub fn check_tree(&self, joined: &[Joined]) -> Result<(), ManifestError> {
        let names = self
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .chain(joined.iter().map(|joined| joined.base.as_str()))
            .chain([SUMS_NAME]);
        Ok(crate::types::check_landing(names)?)
    }
}

fn is_blank(c: char) -> bool {
    c == ' ' || c == '\t'
}

// the first blank-separated field and what follows it with leading blanks dropped
fn field(text: &str) -> (&str, &str) {
    match text.find(is_blank) {
        Some(end) => (&text[..end], text[end..].trim_start_matches(is_blank)),
        None => (text, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_ENTRIES, Manifest, ManifestError};
    use crate::types::TreeConflict;

    fn hex(byte: char) -> String {
        byte.to_string().repeat(64)
    }

    #[test]
    fn sums_lines_parse_with_or_without_a_final_newline() {
        let text = format!("{}  a.bin\n{}  sub/b.bin", hex('a'), hex('b'));
        let manifest = Manifest::parse(text.as_bytes()).unwrap();
        let names: Vec<&str> = manifest
            .entries()
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["a.bin", "sub/b.bin"]);
        assert_eq!(
            manifest.get("sub/b.bin").unwrap().hash.to_string(),
            hex('b')
        );
        assert!(manifest.assemble().is_none());
        assert!(Manifest::parse(b"").unwrap().entries().is_empty());
    }

    #[test]
    fn bad_sums_are_refused() {
        let cases = [
            (format!("{}  a\n\n", hex('a')), "bad BLAKE3SUMS line: "),
            (
                format!("{} a", hex('a')),
                &*format!("bad BLAKE3SUMS line: {} a", hex('a')),
            ),
            (
                format!("{}  ", hex('a')),
                &*format!("bad BLAKE3SUMS line: {}  ", hex('a')),
            ),
            (
                format!("{}  a", hex('A')),
                &*format!("bad BLAKE3SUMS line: {}  a", hex('A')),
            ),
            (format!("{}  ../x", hex('a')), "bad BLAKE3SUMS name: ../x"),
            (
                format!("{}  .pull/x", hex('a')),
                "bad BLAKE3SUMS name: .pull/x",
            ),
            (
                format!("{}  BLAKE3SUMS", hex('a')),
                "bad BLAKE3SUMS name: BLAKE3SUMS",
            ),
            (format!("{}  a\r", hex('a')), "bad BLAKE3SUMS name: a\r"),
            (
                format!("{}  a\n{}  a\n", hex('a'), hex('b')),
                "a is listed twice in BLAKE3SUMS",
            ),
        ]
        .map(|(text, message)| (text, message.to_owned()));
        for (text, message) in cases {
            let error = Manifest::parse(text.as_bytes()).unwrap_err();
            assert_eq!(error.to_string(), message, "{text:?}");
        }
    }

    #[test]
    fn assemble_lines_split_like_read() {
        let sums = format!("{}  big.bin.part-0000\n{}  ASSEMBLE\n", hex('a'), hex('b'));
        let manifest = Manifest::parse(sums.as_bytes()).unwrap();
        let joined = manifest
            .joined(format!(" {}\t big.bin  2 ", hex('c')).as_bytes())
            .unwrap();
        assert_eq!(joined.len(), 1);
        assert_eq!(joined[0].base.as_str(), "big.bin");
        assert_eq!(joined[0].parts.get(), 2);
        assert_eq!(joined[0].hash.to_string(), hex('c'));

        let error = |text: String| manifest.joined(text.as_bytes()).unwrap_err().to_string();
        assert_eq!(
            error(format!("{}  big.bin  10000\n", hex('c'))),
            format!("bad ASSEMBLE line: {} big.bin 10000", hex('c'))
        );
        assert_eq!(
            error(format!("{}  big.bin  0002\n", hex('c'))),
            format!("bad ASSEMBLE line: {} big.bin 0002", hex('c'))
        );
        assert_eq!(
            error(format!("{}  ../x  2\n", hex('c'))),
            format!("bad ASSEMBLE line: {} ../x 2", hex('c'))
        );
        assert_eq!(error("\n".into()), "bad ASSEMBLE line:   ");
        assert_eq!(
            error(format!("{}  big.bin.part-0000  2\n", hex('c'))),
            "big.bin.part-0000 is both a file and a joined file"
        );
        assert_eq!(
            error(format!("{h}  x  2\n{h}  x  3\n", h = hex('c'))),
            "x is both a file and a joined file"
        );
    }

    #[test]
    fn a_name_cannot_also_be_a_directory() {
        let sums = format!("{}  x\n{}  x/y\n", hex('a'), hex('b'));
        let manifest = Manifest::parse(sums.as_bytes()).unwrap();
        assert_eq!(
            manifest.check_tree(&[]).unwrap_err(),
            ManifestError::Tree(TreeConflict::FileAndDirectory("x".into()))
        );
        let sums = format!("{}  a/b/c.part-0000\n{}  ASSEMBLE\n", hex('a'), hex('b'));
        let manifest = Manifest::parse(sums.as_bytes()).unwrap();
        let joined = manifest
            .joined(format!("{}  a/b  1\n", hex('c')).as_bytes())
            .unwrap();
        assert_eq!(
            manifest.check_tree(&joined).unwrap_err().to_string(),
            "a/b is both a file and a directory"
        );
        let ok =
            Manifest::parse(format!("{}  a/b\n{}  a/c\n", hex('a'), hex('b')).as_bytes()).unwrap();
        assert_eq!(ok.check_tree(&[]), Ok(()));
    }

    #[test]
    fn names_equal_but_for_case_collide() {
        let check = |sums: String| Manifest::parse(sums.as_bytes()).unwrap().check_tree(&[]);
        assert_eq!(
            check(format!(
                "{}  Report.bin\n{}  report.bin\n",
                hex('a'),
                hex('b')
            ))
            .unwrap_err()
            .to_string(),
            "Report.bin and report.bin differ only in case"
        );
        assert_eq!(
            check(format!("{}  Dir\n{}  dir/file\n", hex('a'), hex('b')))
                .unwrap_err()
                .to_string(),
            "Dir is both a file and a directory"
        );
        // ASSEMBLE lands in the output beside the files, as does BLAKE3SUMS
        assert_eq!(
            check(format!("{}  ASSEMBLE\n{}  assemble\n", hex('a'), hex('b')))
                .unwrap_err()
                .to_string(),
            "ASSEMBLE and assemble differ only in case"
        );
        assert_eq!(
            check(format!("{}  blake3sums\n", hex('a')))
                .unwrap_err()
                .to_string(),
            "blake3sums and BLAKE3SUMS differ only in case"
        );
        // two spellings of one directory
        assert_eq!(
            check(format!("{}  Data/a\n{}  data/b\n", hex('a'), hex('b')))
                .unwrap_err()
                .to_string(),
            "Data and data differ only in case"
        );
        // a name that is another's download working file never parses, with or without it
        let working = format!("{}  a\n{}  a.blob-beam.part\n", hex('a'), hex('b'));
        assert!(
            Manifest::parse(working.as_bytes())
                .unwrap_err()
                .to_string()
                .contains("bad BLAKE3SUMS name: a.blob-beam.part")
        );
        // a joined file and another file's parts are checked together
        let sums = format!(
            "{}  ASSEMBLE\n{}  Big.bin.part-0000\n{}  big.bin\n",
            hex('a'),
            hex('b'),
            hex('c')
        );
        let manifest = Manifest::parse(sums.as_bytes()).unwrap();
        let joined = manifest
            .joined(format!("{}  BIG.BIN  1\n", hex('d')).as_bytes())
            .unwrap();
        assert_eq!(
            manifest.check_tree(&joined).unwrap_err().to_string(),
            "big.bin and BIG.BIN differ only in case"
        );
    }

    #[test]
    fn manifests_hold_at_most_max_entries_lines() {
        let lines = |count: usize, tail: &str| -> String {
            (0..count)
                .map(|index| format!("{}  f{index}{tail}\n", hex('a')))
                .collect()
        };
        assert_eq!(
            Manifest::parse(lines(MAX_ENTRIES, "").as_bytes())
                .unwrap()
                .entries()
                .len(),
            MAX_ENTRIES
        );
        assert_eq!(
            Manifest::parse(lines(MAX_ENTRIES + 1, "").as_bytes())
                .unwrap_err()
                .to_string(),
            "BLAKE3SUMS lists more than 500000 entries"
        );
        let manifest = Manifest::parse(b"").unwrap();
        assert_eq!(
            manifest
                .joined(lines(MAX_ENTRIES + 1, "  1").as_bytes())
                .unwrap_err(),
            ManifestError::TooManyEntries("ASSEMBLE")
        );
    }
}
