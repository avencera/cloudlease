//! `stage put`: uploads one file whole or as parts, with the old shape of its name removed
//! first

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::s3::{Bucket, Metadata};
use super::{StageEnv, StageError};
use crate::hash::{self, FileHashes};
use crate::output;
use crate::types::{Blake3Hex, ObjectName, PartCount, PartIndex};

/// The metadata one staged object carries
#[derive(Debug, Clone, PartialEq, Eq)]
struct ObjectMeta {
    hash: Blake3Hex,
    /// The whole file's hash and part count, on a part of a split file
    whole: Option<(Blake3Hex, PartCount)>,
}

impl ObjectMeta {
    // field by field with absent fields as "", so a part's whole-file fields never match a
    // whole object's, nor the other way round
    fn matches(&self, staged: &Metadata) -> bool {
        let (whole, parts) = match &self.whole {
            Some((whole, parts)) => (whole.to_string(), parts.to_string()),
            None => (String::new(), String::new()),
        };
        staged.field("blake3") == self.hash.to_string()
            && staged.field("whole-blake3") == whole
            && staged.field("whole-parts") == parts
    }

    fn to_map(&self) -> HashMap<String, String> {
        let mut map = HashMap::from([("blake3".to_owned(), self.hash.to_string())]);
        if let Some((whole, parts)) = &self.whole {
            map.insert("whole-blake3".to_owned(), whole.to_string());
            map.insert("whole-parts".to_owned(), parts.to_string());
        }
        map
    }
}

/// Stages `file` as `name`, or as its basename when no name is given
pub(super) async fn put(
    stage: &StageEnv,
    bucket: &Bucket,
    file: &Path,
    name: Option<String>,
) -> Result<(), StageError> {
    let name = ObjectName::parse(&name.unwrap_or_else(|| basename(file.as_os_str())))?;
    let shown = file.display().to_string();
    // a symlink stages its target's bytes, as [[ -f ]] and stat -L followed it
    let size = match std::fs::metadata(file) {
        Ok(meta) if meta.is_file() => meta.len(),
        _ => return Err(StageError::NotAFile(shown)),
    };
    let part_bytes = stage.part_bytes.get();
    let key = stage.root.key(name.as_str());

    if size <= part_bytes {
        let hashes = hash_file(file, size, part_bytes, &shown).await?;
        remove_stale(stage, bucket, &name, Shape::Whole).await?;
        let meta = ObjectMeta {
            hash: hashes.whole.into(),
            whole: None,
        };
        return upload(stage, bucket, file, 0, size, &key, &meta).await;
    }

    let parts = PartCount::new(size.div_ceil(part_bytes))
        .map_err(|_| StageError::TooManyParts(shown.clone()))?;
    let hashes = hash_file(file, size, part_bytes, &shown).await?;
    // the old shape goes first, so a machine stopped partway leaves a name has refuses, never
    // one has accepts and seal rejects
    remove_stale(stage, bucket, &name, Shape::Split(parts)).await?;
    let whole = Blake3Hex::from(hashes.whole);
    for (index, hash) in parts.indices().zip(hashes.parts) {
        let offset = u64::from(index.get()) * part_bytes;
        let part_key = format!("{key}{}", index.suffix());
        let meta = ObjectMeta {
            hash: hash.into(),
            whole: Some((whole, parts)),
        };
        let length = part_bytes.min(size - offset);
        upload(stage, bucket, file, offset, length, &part_key, &meta).await?;
    }
    Ok(())
}

// the name `basename` gives: the last segment once trailing slashes go
fn basename(path: &OsStr) -> String {
    let bytes = path.as_bytes();
    let trimmed = match bytes.iter().rposition(|b| *b != b'/') {
        Some(last) => &bytes[..=last],
        None if bytes.is_empty() => bytes,
        None => b"/",
    };
    let segment = match trimmed.iter().rposition(|b| *b == b'/') {
        Some(slash) if trimmed.len() > 1 => &trimmed[slash + 1..],
        _ => trimmed,
    };
    String::from_utf8_lossy(segment).into_owned()
}

async fn hash_file(
    file: &Path,
    size: u64,
    part_bytes: u64,
    shown: &str,
) -> Result<FileHashes, StageError> {
    let path = file.to_owned();
    let hashed = tokio::task::spawn_blocking(move || hash::file_parts(&path, size, part_bytes))
        .await
        .map_err(|error| StageError::Read(shown.to_owned(), error.into()))?;
    hashed.map_err(|error| StageError::Read(shown.to_owned(), error))
}

/// The shape a name is being staged in
#[derive(Debug, Clone, Copy)]
enum Shape {
    Whole,
    Split(PartCount),
}

/// Removes what a name was staged as before: its whole object when it is now split, and
/// every part past what it now has (all of them when it is now whole)
///
/// Only keys `<root><name>.part-NNNN` count, so another name sharing the prefix, such as a
/// split file named `<name>.part-x`, is never touched
async fn remove_stale(
    stage: &StageEnv,
    bucket: &Bucket,
    name: &ObjectName,
    shape: Shape,
) -> Result<(), StageError> {
    let whole_key = stage.root.key(name.as_str());
    let prefix = format!("{whole_key}.part-");
    // listed before anything is deleted, so a listing S3 refuses leaves the old shape whole
    // rather than passing for one with no parts
    let listed = bucket.list(&prefix).await?;
    let keep = match shape {
        Shape::Whole => 0,
        Shape::Split(parts) => {
            let staged_whole = bucket.head(&whole_key).await?;
            if staged_whole.is_some_and(|meta| !meta.field("blake3").is_empty()) {
                bucket.delete(&whole_key).await?;
            }
            parts.get()
        }
    };
    for key in listed {
        let index = key
            .strip_prefix(&prefix)
            .filter(|digits| digits.len() == 4 && digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| digits.parse::<u64>().ok())
            .and_then(|index| PartIndex::new(index).ok());
        if index.is_some_and(|index| index.get() >= keep) {
            bucket.delete(&key).await?;
        }
    }
    Ok(())
}

// uploads a range unless the object already holds the same bytes with the same metadata
async fn upload(
    stage: &StageEnv,
    bucket: &Bucket,
    file: &Path,
    offset: u64,
    length: u64,
    key: &str,
    meta: &ObjectMeta,
) -> Result<(), StageError> {
    if bucket
        .head(key)
        .await?
        .is_some_and(|staged| meta.matches(&staged))
    {
        output::line(&format!("already staged: {key}"))?;
        return Ok(());
    }
    bucket
        .put_range(file, offset, length, key, meta.to_map(), stage.upload)
        .await?;
    output::line(&format!("staged: {key}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::basename;

    #[test]
    fn basename_takes_the_last_segment() {
        for (path, name) in [
            ("/work/src/a.bin", "a.bin"),
            ("a.bin", "a.bin"),
            ("dir/", "dir"),
            ("dir//", "dir"),
            ("/", "/"),
            ("//", "/"),
            ("..", ".."),
            ("x/..", ".."),
            ("", ""),
        ] {
            assert_eq!(basename(OsStr::new(path)), name, "{path:?}");
        }
    }
}
