//! The sidecar a ranged download keeps beside its partial, `.pull/<line>.ranges`, so a rerun
//! fetches only the ranges that never finished
//!
//! A partial with no sidecar, as a single-stream download or an older pull leaves it, holds
//! a contiguous prefix of the object. A sidecar names the run, the object and the hash it must
//! come to, so a sidecar left by another run or an older manifest never vouches for a partial

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Write};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::tree::no_follow;
use crate::types::{Blake3Hex, ManifestName, RunName};

const HEADER: &str = "cloudlease-pull-ranges 2";

/// The most ranges one object is cut into, so a tiny `STAGE_RANGE_BYTES` against a huge object
/// widens its ranges rather than queueing millions of requests
pub const MAX_RANGES: u64 = 65_536;

// a sidecar for MAX_RANGES ranges, every other one done, stays well under this
const MAX_SIDECAR_BYTES: u64 = 1024 * 1024;

/// How an object is cut into ranges: range `i` is
/// `[base + i * range_bytes, min(base + (i + 1) * range_bytes, total))`
///
/// `base` is how much of the partial was already there, a contiguous prefix, when the ranged
/// download began
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    total: u64,
    base: u64,
    range_bytes: u64,
}

impl Layout {
    /// Cuts `[base, total)` into ranges of `range_bytes`, or into [`MAX_RANGES`] wider ones
    /// when that many would not cover it
    pub fn new(total: u64, base: u64, range_bytes: NonZeroU64) -> Self {
        let base = base.min(total);
        let widest = (total - base).div_ceil(MAX_RANGES);
        Self {
            total,
            base,
            range_bytes: range_bytes.get().max(widest),
        }
    }

    // the layout a sidecar states, refused when no download would have made it
    fn parsed(total: u64, base: u64, range_bytes: u64) -> Option<Self> {
        let layout = Self {
            total,
            base,
            range_bytes,
        };
        (range_bytes > 0 && base <= total && layout.count() <= MAX_RANGES).then_some(layout)
    }

    /// The object's size
    pub fn total(&self) -> u64 {
        self.total
    }

    /// How many ranges there are
    pub fn count(&self) -> u64 {
        (self.total - self.base).div_ceil(self.range_bytes)
    }

    /// Range `index` as `(start, end)`, end exclusive
    pub fn range(&self, index: u64) -> (u64, u64) {
        let start = self.base + index * self.range_bytes;
        (
            start,
            start.saturating_add(self.range_bytes).min(self.total),
        )
    }
}

/// What a sidecar belongs to: one object of one run, and the hash it must come to
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeKey {
    /// The run
    pub run: RunName,
    /// The object's name in the run's `BLAKE3SUMS`
    pub name: ManifestName,
    /// The object's hash in the run's `BLAKE3SUMS`
    pub hash: Blake3Hex,
}

/// Which ranges of a layout are on disk
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    key: RangeKey,
    layout: Layout,
    done: BTreeSet<u64>,
}

/// What a sidecar on disk says
#[derive(Debug)]
pub enum Loaded {
    /// There is none, so the partial is a contiguous prefix
    Absent,
    /// It describes the partial
    Valid(Progress),
    /// It is unreadable, belongs to another object or does not fit the partial, so neither can
    /// be trusted
    Invalid,
}

impl Progress {
    /// A layout with nothing done
    pub fn new(key: RangeKey, layout: Layout) -> Self {
        Self {
            key,
            layout,
            done: BTreeSet::new(),
        }
    }

    /// Starts a ranged download: sizes the partial to the whole object, keeping its prefix,
    /// and writes the sidecar before any range lands
    pub fn start(
        key: RangeKey,
        layout: Layout,
        partial: &Path,
        sidecar: &Path,
    ) -> io::Result<Self> {
        let file = no_follow()
            .write(true)
            .create(true)
            .truncate(false)
            .open(partial)?;
        file.set_len(layout.total)?;
        let progress = Self::new(key, layout);
        progress.save(sidecar)?;
        Ok(progress)
    }

    /// Reads the sidecar and checks it against `key` and the partial's size
    pub fn load(sidecar: &Path, partial: &Path, key: &RangeKey) -> Loaded {
        let mut text = String::new();
        let read = no_follow()
            .read(true)
            .open(sidecar)
            .and_then(|file| file.take(MAX_SIDECAR_BYTES + 1).read_to_string(&mut text));
        match read {
            Ok(read) if read as u64 <= MAX_SIDECAR_BYTES => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Loaded::Absent,
            _ => return Loaded::Invalid,
        }
        // a symlinked partial is never read through
        let partial_len = fs::symlink_metadata(partial)
            .ok()
            .filter(|meta| meta.is_file())
            .map(|meta| meta.len());
        match Self::parse(&text) {
            Some(progress)
                if progress.key == *key && partial_len == Some(progress.layout.total) =>
            {
                Loaded::Valid(progress)
            }
            _ => Loaded::Invalid,
        }
    }

    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        if lines.next()? != HEADER {
            return None;
        }
        let key = RangeKey {
            run: RunName::parse(value(lines.next(), "run")?).ok()?,
            name: ManifestName::parse(value(lines.next(), "name")?).ok()?,
            hash: Blake3Hex::parse(value(lines.next(), "blake3")?).ok()?,
        };
        let mut number = |key: &str| -> Option<u64> { value(lines.next(), key)?.parse().ok() };
        let layout = Layout::parsed(number("total")?, number("base")?, number("range-bytes")?)?;
        let done_line = lines.next()?.strip_prefix("done")?;
        let mut done = BTreeSet::new();
        for span in done_line.split_whitespace() {
            let (first, last): (u64, u64) = match span.split_once('-') {
                Some((first, last)) => (first.parse().ok()?, last.parse().ok()?),
                None => {
                    let only = span.parse().ok()?;
                    (only, only)
                }
            };
            if first > last || last >= layout.count() {
                return None;
            }
            done.extend(first..=last);
        }
        lines.next().is_none().then_some(Self { key, layout, done })
    }

    /// The text the sidecar holds, done ranges as `a-b` spans
    pub fn render(&self) -> String {
        let mut spans: Vec<String> = Vec::new();
        let mut done = self.done.iter().copied().peekable();
        while let Some(first) = done.next() {
            let mut last = first;
            while done.next_if_eq(&(last + 1)).is_some() {
                last += 1;
            }
            spans.push(if first == last {
                first.to_string()
            } else {
                format!("{first}-{last}")
            });
        }
        let (key, layout) = (&self.key, &self.layout);
        format!(
            "{HEADER}\nrun {}\nname {}\nblake3 {}\ntotal {}\nbase {}\nrange-bytes {}\ndone {}\n",
            key.run,
            key.name,
            key.hash,
            layout.total,
            layout.base,
            layout.range_bytes,
            spans.join(" ")
        )
    }

    /// Writes the sidecar to a new file of its own and renames it into place, so a kill never
    /// leaves half of it and no symlink in `.pull` is ever written through
    pub fn save(&self, sidecar: &Path) -> io::Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut temp = sidecar.as_os_str().to_owned();
        temp.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let temp = PathBuf::from(temp);
        let written = no_follow()
            .write(true)
            .create_new(true)
            .open(&temp)
            .and_then(|mut file| file.write_all(self.render().as_bytes()))
            .and_then(|()| fs::rename(&temp, sidecar));
        if written.is_err() {
            let _ = fs::remove_file(&temp);
        }
        written
    }

    /// The layout
    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Records range `index` as on disk
    pub fn mark(&mut self, index: u64) {
        self.done.insert(index);
    }

    /// The ranges not yet on disk, in order, as they stand now
    pub fn pending(&self) -> impl Iterator<Item = u64> + use<> {
        let done = self.done.clone();
        (0..self.layout.count()).filter(move |index| !done.contains(index))
    }
}

// the value of a `<key> <value>` line
fn value<'a>(line: Option<&'a str>, key: &str) -> Option<&'a str> {
    line?.strip_prefix(key)?.strip_prefix(' ')
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::num::NonZeroU64;
    use std::os::unix::fs::symlink;

    use super::{Layout, Loaded, MAX_RANGES, Progress, RangeKey};
    use crate::types::{Blake3Hex, ManifestName, RunName};

    const LAYOUT: Layout = Layout {
        total: 1050,
        base: 50,
        range_bytes: 100,
    };

    fn key(run: &str, name: &str, hash: char) -> RangeKey {
        RangeKey {
            run: RunName::parse(run).unwrap(),
            name: ManifestName::parse(name).unwrap(),
            hash: Blake3Hex::parse(&hash.to_string().repeat(64)).unwrap(),
        }
    }

    #[test]
    fn ranges_start_after_the_prefix_and_the_last_is_short() {
        let layout = Layout {
            total: 1030,
            ..LAYOUT
        };
        assert_eq!(layout.count(), 10);
        assert_eq!(layout.range(0), (50, 150));
        assert_eq!(layout.range(9), (950, 1030));
        assert_eq!(LAYOUT.count(), 10);
        assert_eq!(LAYOUT.range(9), (950, 1050));
    }

    #[test]
    fn a_tiny_range_size_widens_to_the_range_cap() {
        let one = NonZeroU64::MIN;
        let layout = Layout::new(1 << 40, 0, one);
        assert_eq!(layout.count(), MAX_RANGES);
        assert_eq!(layout.range(0), (0, (1 << 40) / MAX_RANGES));
        let layout = Layout::new(10_000_001, 1, one);
        assert!(layout.count() <= MAX_RANGES);
        assert_eq!(layout.range(layout.count() - 1).1, 10_000_001);
        // small objects keep the size asked for
        let layout = Layout::new(1050, 50, NonZeroU64::new(100).unwrap());
        assert_eq!(layout, LAYOUT);
    }

    #[test]
    fn progress_round_trips_through_the_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let (partial, sidecar) = (temp.path().join("3.partial"), temp.path().join("3.ranges"));
        fs::write(&partial, vec![7; 50]).unwrap();
        let key = key("run-1", "sub/a.bin", 'a');
        let mut progress = Progress::start(key.clone(), LAYOUT, &partial, &sidecar).unwrap();
        assert_eq!(fs::read(&partial).unwrap()[..50], [7; 50]);
        assert_eq!(fs::metadata(&partial).unwrap().len(), 1050);
        for index in [0, 1, 2, 5, 7, 8] {
            progress.mark(index);
        }
        progress.save(&sidecar).unwrap();
        assert_eq!(
            fs::read_to_string(&sidecar).unwrap(),
            format!(
                "cloudlease-pull-ranges 2\nrun run-1\nname sub/a.bin\nblake3 {}\ntotal 1050\nbase 50\nrange-bytes 100\ndone 0-2 5 7-8\n",
                "a".repeat(64)
            )
        );
        // the temporary files are all renamed away
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
        match Progress::load(&sidecar, &partial, &key) {
            Loaded::Valid(loaded) => {
                assert_eq!(loaded, progress);
                assert_eq!(loaded.pending().collect::<Vec<_>>(), [3, 4, 6, 9]);
            }
            other => panic!("expected a valid sidecar, got {other:?}"),
        }
    }

    #[test]
    fn a_sidecar_for_another_object_or_that_does_not_fit_is_invalid() {
        let temp = tempfile::tempdir().unwrap();
        let (partial, sidecar) = (temp.path().join("p"), temp.path().join("s"));
        let ours = key("run-1", "a", 'a');
        assert!(matches!(
            Progress::load(&sidecar, &partial, &ours),
            Loaded::Absent
        ));
        Progress::start(ours.clone(), LAYOUT, &partial, &sidecar).unwrap();
        for other in [
            key("run-2", "a", 'a'),
            key("run-1", "b", 'a'),
            key("run-1", "a", 'b'),
        ] {
            assert!(matches!(
                Progress::load(&sidecar, &partial, &other),
                Loaded::Invalid
            ));
        }
        fs::write(&partial, b"short").unwrap();
        assert!(matches!(
            Progress::load(&sidecar, &partial, &ours),
            Loaded::Invalid
        ));
        fs::write(&partial, vec![0; 1050]).unwrap();
        let head = format!(
            "cloudlease-pull-ranges 2\nrun run-1\nname a\nblake3 {}\n",
            "a".repeat(64)
        );
        for bad in [
            "nonsense\n".to_owned(),
            "cloudlease-pull-ranges 1\ntotal 1050\nbase 50\nrange-bytes 100\ndone\n".to_owned(),
            format!("{head}total 1050\nbase 50\nrange-bytes 0\ndone\n"),
            format!("{head}total 1050\nbase 50\nrange-bytes 100\ndone 10\n"),
            format!("{head}total 1050\nbase 50\nrange-bytes 100\ndone 3-2\n"),
            format!("{head}total 1050\nbase 50\nrange-bytes 100\n"),
        ] {
            fs::write(&sidecar, &bad).unwrap();
            assert!(
                matches!(Progress::load(&sidecar, &partial, &ours), Loaded::Invalid),
                "{bad:?}"
            );
        }

        // a layout of more ranges than a download ever makes
        let wide = |range_bytes: u64| {
            Progress::parse(&format!(
                "{head}total {}\nbase 0\nrange-bytes {range_bytes}\ndone\n",
                MAX_RANGES * 100
            ))
        };
        assert!(wide(99).is_none());
        assert_eq!(wide(100).unwrap().layout().count(), MAX_RANGES);

        // a symlinked partial or sidecar is never read through
        Progress::start(ours.clone(), LAYOUT, &partial, &sidecar).unwrap();
        let linked = temp.path().join("linked");
        symlink(&partial, &linked).unwrap();
        assert!(matches!(
            Progress::load(&sidecar, &linked, &ours),
            Loaded::Invalid
        ));
        symlink(&sidecar, temp.path().join("linked-sidecar")).unwrap();
        assert!(matches!(
            Progress::load(&temp.path().join("linked-sidecar"), &partial, &ours),
            Loaded::Invalid
        ));
    }
}
