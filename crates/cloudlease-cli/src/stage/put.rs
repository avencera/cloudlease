//! `stage put`: uploads one file, or every file of a directory, whole or as parts, with the
//! old shape of each name removed first, all on one blob-beam upload plan

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use blob_beam::upload::{
    BulkUploadOptions, ContentDigest, LocalRange, ObjectMetadata, Overwrite, UploadJob,
    UploadOutcome, UploadPlan, UploadSource, WholeFileDigest, WholeFileDigestMode, walk_tree,
};

use super::bucket::{Bucket, S3Error};
use super::{PutOptions, StageEnv, StageError};
use crate::output;
use crate::types::{ASSEMBLE_NAME, ObjectName, PartCount, PartIndex, SUMS_NAME, check_landing};

/// One local file and the name it is staged as
#[derive(Debug, Clone)]
struct Source {
    name: ObjectName,
    path: PathBuf,
    size: u64,
}

/// The shape a name is staged in
#[derive(Debug, Clone, Copy)]
enum Shape {
    Whole,
    Split(PartCount),
}

/// Stages `path` as `name`: a file (a symlink stages its target's bytes) under `name` or its
/// own name, or every file of a directory under `<name>/<relative path>`, or its relative path
/// alone when no name is given
pub(super) async fn put(
    stage: &StageEnv,
    bucket: &Bucket,
    path: &Path,
    name: Option<String>,
    options: &PutOptions,
) -> Result<(), StageError> {
    let shown = path.display().to_string();
    let sources = match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            let name = ObjectName::parse(&name.unwrap_or_else(|| basename(path.as_os_str())))?;
            vec![Source {
                name,
                path: path.to_owned(),
                size: meta.len(),
            }]
        }
        Ok(meta) if meta.is_dir() => tree(path, name.as_deref(), &shown)?,
        _ => return Err(StageError::NotAFile(shown)),
    };
    let part_bytes = stage.part_bytes.get();
    let overwrite = if options.force {
        Overwrite::Always
    } else {
        Overwrite::IfChecksumDiffers
    };
    let mut plan = UploadPlan::default();
    let mut keys = Vec::new();
    let mut shapes = Vec::new();
    // every name seal will list for what this put sends, the manifests included
    let mut landing = vec![SUMS_NAME.to_owned()];
    for source in &sources {
        let key = stage.root.key(source.name.as_str());
        let shown = source.path.display().to_string();
        let read = |error: eyre::Report| StageError::Read(shown.clone(), format!("{error:#}"));
        if source.size <= part_bytes {
            plan.jobs.push(UploadJob {
                source: UploadSource::deferred(&source.path).map_err(read)?,
                target: bucket.upload_target(&key, overwrite.clone())?,
                metadata: ObjectMetadata::new(),
                digest: blake3_digest()?,
            });
            keys.push(key);
            landing.push(source.name.as_str().to_owned());
            shapes.push((source.name.clone(), Shape::Whole));
            continue;
        }
        let parts = PartCount::new(source.size.div_ceil(part_bytes))
            .map_err(|_| StageError::TooManyParts(shown.clone()))?;
        let mut metadata = ObjectMetadata::new();
        metadata
            .insert("whole-parts", &parts.to_string())
            .map_err(metadata_error)?;
        let mut group = Vec::new();
        for index in parts.indices() {
            let offset = u64::from(index.get()) * part_bytes;
            let range = LocalRange {
                offset,
                len: part_bytes.min(source.size - offset),
            };
            let part_key = format!("{key}{}", index.suffix());
            group.push(plan.jobs.len());
            plan.jobs.push(UploadJob {
                source: UploadSource::deferred_range(&source.path, range).map_err(read)?,
                target: bucket.upload_target(&part_key, overwrite.clone())?,
                metadata: metadata.clone(),
                digest: blake3_digest()?,
            });
            keys.push(part_key);
            landing.push(format!("{}{}", source.name, index.suffix()));
        }
        plan.whole_files.push(WholeFileDigest {
            jobs: group,
            mode: WholeFileDigestMode::metadata("whole-blake3").map_err(metadata_error)?,
        });
        shapes.push((source.name.clone(), Shape::Split(parts)));
    }
    if shapes
        .iter()
        .any(|(_, shape)| matches!(shape, Shape::Split(_)))
    {
        landing.push(ASSEMBLE_NAME.to_owned());
    }
    // a tree whose names cannot all land, or that seal would refuse, is refused before
    // anything is sent
    check_landing(landing.iter().map(String::as_str)).map_err(StageError::Tree)?;
    // checked before any old shape goes, so a plan that cannot run changes nothing
    bucket.check_plan(&plan)?;
    // the old shape goes first, so a machine stopped partway leaves a name has refuses, never
    // one has accepts and seal rejects
    for (name, shape) in &shapes {
        remove_stale(stage, bucket, name, *shape).await?;
    }
    let report = bucket
        .upload(
            &plan,
            BulkUploadOptions {
                max_open_uploads: options.max_open_uploads,
                small_streams: options.small_streams,
                hash_ahead_bytes: options.hash_ahead,
                progress_interval: None,
            },
        )
        .await?;
    for (key, object) in keys.iter().zip(&report.objects) {
        match &object.outcome {
            UploadOutcome::Uploaded { .. } => output::line(&format!("staged: {key}"))?,
            UploadOutcome::Skipped { .. } => output::line(&format!("already staged: {key}"))?,
            UploadOutcome::GcsUploaded { .. } | UploadOutcome::GcsSkipped { .. } => {
                return Err(StageError::Unsettled(
                    key.clone(),
                    "expected an S3 result, received a GCS result".into(),
                ));
            }
            UploadOutcome::Conflict => {
                return Err(StageError::Unsettled(
                    key.clone(),
                    "a write raced it".into(),
                ));
            }
            UploadOutcome::Unknown { reason } => {
                return Err(StageError::Unsettled(key.clone(), reason.clone()));
            }
        }
    }
    Ok(())
}

fn metadata_error(error: eyre::Report) -> StageError {
    StageError::Metadata(format!("{error:#}"))
}

fn blake3_digest() -> Result<ContentDigest, StageError> {
    ContentDigest::metadata("blake3").map_err(metadata_error)
}

// every regular file under `dir`, named `<name>/<relative path>` or its relative path alone
fn tree(dir: &Path, name: Option<&str>, shown: &str) -> Result<Vec<Source>, StageError> {
    let files =
        walk_tree(dir).map_err(|error| StageError::Read(shown.to_owned(), format!("{error:#}")))?;
    if files.is_empty() {
        return Err(StageError::EmptyDirectory(shown.to_owned()));
    }
    files
        .into_iter()
        .map(|file| {
            let full = match name {
                Some(name) => format!("{name}/{}", file.rel_path),
                None => file.rel_path,
            };
            let size = std::fs::metadata(&file.path)
                .map_err(|error| {
                    StageError::Read(file.path.display().to_string(), error.to_string())
                })?
                .len();
            Ok(Source {
                name: ObjectName::parse(&full)?,
                path: file.path,
                size,
            })
        })
        .collect()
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
) -> Result<(), S3Error> {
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
