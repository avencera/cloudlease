//! The sidecar a ranged download keeps beside its partial, `.pull/<line>.ranges`, so a rerun
//! fetches only the ranges that never finished
//!
//! A partial with no sidecar, as bash `pull.sh` or a single-stream download leaves it, holds
//! a contiguous prefix of the object, which is what curl `-C -` assumed

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::Path;

const HEADER: &str = "cloudlease-pull-ranges 1";

/// How an object is cut into ranges: range `i` is
/// `[base + i * range_bytes, min(base + (i + 1) * range_bytes, total))`
///
/// `base` is how much of the partial was already there, a contiguous prefix, when the ranged
/// download began
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// The object's size
    pub total: u64,
    /// Where the first range starts
    pub base: u64,
    /// How many bytes each range holds, the last one fewer
    pub range_bytes: u64,
}

impl Layout {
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

/// Which ranges of a layout are on disk
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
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
    /// It is unreadable or does not fit the partial, so neither can be trusted
    Invalid,
}

impl Progress {
    /// A layout with nothing done
    pub fn new(layout: Layout) -> Self {
        Self {
            layout,
            done: BTreeSet::new(),
        }
    }

    /// Starts a ranged download: sizes the partial to the whole object, keeping its prefix,
    /// and writes the sidecar before any range lands
    pub fn start(layout: Layout, partial: &Path, sidecar: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(partial)?;
        file.set_len(layout.total)?;
        let progress = Self::new(layout);
        progress.save(sidecar)?;
        Ok(progress)
    }

    /// Reads the sidecar and checks it against the partial's size
    pub fn load(sidecar: &Path, partial: &Path) -> Loaded {
        let text = match fs::read_to_string(sidecar) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Loaded::Absent,
            Err(_) => return Loaded::Invalid,
        };
        let partial_len = fs::metadata(partial).map(|meta| meta.len()).ok();
        match Self::parse(&text) {
            Some(progress) if partial_len == Some(progress.layout.total) => Loaded::Valid(progress),
            _ => Loaded::Invalid,
        }
    }

    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        if lines.next()? != HEADER {
            return None;
        }
        let mut number = |key: &str| -> Option<u64> {
            lines
                .next()?
                .strip_prefix(key)?
                .strip_prefix(' ')?
                .parse()
                .ok()
        };
        let layout = Layout {
            total: number("total")?,
            base: number("base")?,
            range_bytes: number("range-bytes")?,
        };
        if layout.range_bytes == 0 || layout.base > layout.total {
            return None;
        }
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
        lines.next().is_none().then_some(Self { layout, done })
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
        let layout = &self.layout;
        format!(
            "{HEADER}\ntotal {}\nbase {}\nrange-bytes {}\ndone {}\n",
            layout.total,
            layout.base,
            layout.range_bytes,
            spans.join(" ")
        )
    }

    /// Writes the sidecar whole and renames it into place, so a kill never leaves half of it
    pub fn save(&self, sidecar: &Path) -> io::Result<()> {
        let mut temp = sidecar.as_os_str().to_owned();
        temp.push(".new");
        fs::write(&temp, self.render())?;
        fs::rename(&temp, sidecar)
    }

    /// The layout
    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Records range `index` as on disk
    pub fn mark(&mut self, index: u64) {
        self.done.insert(index);
    }

    /// The ranges not yet on disk, in order
    pub fn pending(&self) -> Vec<u64> {
        (0..self.layout.count())
            .filter(|index| !self.done.contains(index))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{Layout, Loaded, Progress};

    const LAYOUT: Layout = Layout {
        total: 1050,
        base: 50,
        range_bytes: 100,
    };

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
    fn progress_round_trips_through_the_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let (partial, sidecar) = (temp.path().join("3.partial"), temp.path().join("3.ranges"));
        fs::write(&partial, vec![7; 50]).unwrap();
        let mut progress = Progress::start(LAYOUT, &partial, &sidecar).unwrap();
        assert_eq!(fs::read(&partial).unwrap()[..50], [7; 50]);
        assert_eq!(fs::metadata(&partial).unwrap().len(), 1050);
        for index in [0, 1, 2, 5, 7, 8] {
            progress.mark(index);
        }
        progress.save(&sidecar).unwrap();
        assert_eq!(
            fs::read_to_string(&sidecar).unwrap(),
            "cloudlease-pull-ranges 1\ntotal 1050\nbase 50\nrange-bytes 100\ndone 0-2 5 7-8\n"
        );
        match Progress::load(&sidecar, &partial) {
            Loaded::Valid(loaded) => {
                assert_eq!(loaded, progress);
                assert_eq!(loaded.pending(), [3, 4, 6, 9]);
            }
            other => panic!("expected a valid sidecar, got {other:?}"),
        }
    }

    #[test]
    fn a_sidecar_that_does_not_fit_is_invalid() {
        let temp = tempfile::tempdir().unwrap();
        let (partial, sidecar) = (temp.path().join("p"), temp.path().join("s"));
        assert!(matches!(Progress::load(&sidecar, &partial), Loaded::Absent));
        Progress::start(LAYOUT, &partial, &sidecar).unwrap();
        fs::write(&partial, b"short").unwrap();
        assert!(matches!(
            Progress::load(&sidecar, &partial),
            Loaded::Invalid
        ));
        fs::write(&partial, vec![0; 1050]).unwrap();
        for bad in [
            "nonsense\n",
            "cloudlease-pull-ranges 1\ntotal 1050\nbase 50\nrange-bytes 0\ndone\n",
            "cloudlease-pull-ranges 1\ntotal 1050\nbase 50\nrange-bytes 100\ndone 10\n",
            "cloudlease-pull-ranges 1\ntotal 1050\nbase 50\nrange-bytes 100\ndone 3-2\n",
            "cloudlease-pull-ranges 1\ntotal 1050\nbase 50\nrange-bytes 100\n",
        ] {
            fs::write(&sidecar, bad).unwrap();
            assert!(
                matches!(Progress::load(&sidecar, &partial), Loaded::Invalid),
                "{bad:?}"
            );
        }
    }
}
