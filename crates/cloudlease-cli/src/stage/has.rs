//! `stage has`: whether a name is staged whole, or as every part of one file

use super::StageEnv;
use super::s3::{Bucket, S3Error};
use crate::types::{Blake3Hex, ObjectName, PartCount, PartIndex};

/// Whether `name` is staged in full; an S3 failure other than "not found" is an error, never
/// a "no"
///
/// Like the bash, this checks that every part names the same whole file, not each part's own
/// hash or stale parts past the count: `seal` is the full check
pub(super) async fn has(
    stage: &StageEnv,
    bucket: &Bucket,
    name: &ObjectName,
) -> Result<bool, S3Error> {
    let key = stage.root.key(name.as_str());
    let whole = bucket.head(&key).await?;
    if whole.is_some_and(|meta| Blake3Hex::parse(meta.field("blake3")).is_ok()) {
        return Ok(true);
    }
    let part_key = |index: PartIndex| format!("{key}{}", index.suffix());
    let Some(first) = bucket.head(&part_key(PartIndex::FIRST)).await? else {
        return Ok(false);
    };
    let (Ok(whole), Ok(parts)) = (
        Blake3Hex::parse(first.field("whole-blake3")),
        PartCount::parse(first.field("whole-parts")),
    ) else {
        return Ok(false);
    };
    for index in parts.indices().skip(1) {
        let part = bucket.head(&part_key(index)).await?;
        if !part.is_some_and(|meta| meta.field("whole-blake3") == whole.to_string()) {
            return Ok(false);
        }
    }
    Ok(true)
}
