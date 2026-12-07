//! `stage seal`: checks every staged object and writes the run's manifests, `BLAKE3SUMS` last
//! since its presence is what makes a run pullable
//!
//! - `BLAKE3SUMS`: `<hash>  <name>\n` per object, sorted by the bytes of the name, `ASSEMBLE`
//!   among them when any file is split
//! - `ASSEMBLE`: `<whole hash>  <base>  <part count>\n` per split file, sorted by the bytes of
//!   the line

use std::collections::{BTreeMap, HashMap};

use blob_beam::upload::ObjectMetadata;
use tokio::task::JoinSet;

use super::bucket::{Bucket, Metadata, S3Error};
use super::{StageEnv, StageError};
use crate::types::{
    ASSEMBLE_NAME, Blake3Hex, ObjectName, PartCount, PartName, SUMS_NAME, check_landing,
};

/// A listed key, as a name `put` writes
#[derive(Debug, Clone)]
enum Listed {
    Whole(ObjectName),
    Part(PartName),
}

impl Listed {
    fn parse(name: &str) -> Option<Self> {
        match ObjectName::parse(name) {
            Ok(name) => Some(Self::Whole(name)),
            Err(_) => PartName::parse(name).map(Self::Part),
        }
    }
}

/// One split file, as `ASSEMBLE` lists it
#[derive(Debug, Clone, PartialEq, Eq)]
struct Assembly {
    whole: Blake3Hex,
    base: ObjectName,
    parts: PartCount,
}

impl Assembly {
    fn line(&self) -> String {
        format!("{}  {}  {}", self.whole, self.base, self.parts)
    }
}

/// Seals the run and returns the hash of the `BLAKE3SUMS` it staged
pub(super) async fn seal(stage: &StageEnv, bucket: &Bucket) -> Result<Blake3Hex, StageError> {
    let root = stage.root.as_str();
    let mut listed = Vec::new();
    for key in bucket.list(root).await? {
        let name = key.strip_prefix(root).unwrap_or(&key);
        if name == SUMS_NAME || name == ASSEMBLE_NAME {
            continue;
        }
        // a key put never writes would make pull refuse the whole run
        let Some(name) = Listed::parse(name) else {
            return Err(StageError::ForeignKey(key));
        };
        listed.push((key, name));
    }
    let metadata = head_all(
        bucket,
        listed.iter().map(|(key, _)| key.clone()).collect(),
        stage.upload.connections.get(),
    )
    .await?;

    let mut sums: Vec<(String, Blake3Hex)> = Vec::new();
    // keyed by the line, so identical lines merge and the order is the bytes', as
    // LC_ALL=C sort -u gives
    let mut assembly: BTreeMap<String, Assembly> = BTreeMap::new();
    let mut part_indices: HashMap<&ObjectName, Vec<u16>> = HashMap::new();
    for ((key, name), meta) in listed.iter().zip(metadata) {
        let meta = meta.unwrap_or_default();
        let hash =
            Blake3Hex::parse(meta.field("blake3")).map_err(|_| StageError::NoHash(key.clone()))?;
        match name {
            Listed::Whole(name) => sums.push((name.to_string(), hash)),
            Listed::Part(part) => {
                sums.push((part.to_string(), hash));
                let (Ok(whole), Ok(parts)) = (
                    Blake3Hex::parse(meta.field("whole-blake3")),
                    PartCount::parse(meta.field("whole-parts")),
                ) else {
                    return Err(StageError::PartWithoutWhole(key.clone()));
                };
                let line = Assembly {
                    whole,
                    base: part.base().clone(),
                    parts,
                };
                assembly.insert(line.line(), line);
                part_indices
                    .entry(part.base())
                    .or_default()
                    .push(part.index().get());
            }
        }
    }
    if sums.is_empty() {
        return Err(StageError::NothingStaged(root.to_owned()));
    }

    // every part of a split file must come from the same file, and all of them must be there
    for line in assembly.values() {
        let base = &line.base;
        if assembly
            .values()
            .filter(|other| other.base == *base)
            .count()
            != 1
        {
            return Err(StageError::DifferentFiles(base.to_string()));
        }
        if sums.iter().any(|(name, _)| name == base.as_str()) {
            return Err(StageError::WholeAndParts(base.to_string()));
        }
        let mut indices = part_indices.get(base).cloned().unwrap_or_default();
        indices.sort_unstable();
        if !indices.iter().copied().eq(0..line.parts.get()) {
            return Err(StageError::MissingParts(base.to_string()));
        }
    }
    // pull lands every whole file, part and joined file in one tree beside both manifests,
    // and refuses a run where two of them collide, so neither manifest is written for one
    let landing = sums
        .iter()
        .map(|(name, _)| name.as_str())
        .chain(assembly.values().map(|line| line.base.as_str()))
        .chain([SUMS_NAME])
        .chain((!assembly.is_empty()).then_some(ASSEMBLE_NAME));
    check_landing(landing).map_err(StageError::Tree)?;

    if !assembly.is_empty() {
        let bytes: String = assembly.keys().map(|line| format!("{line}\n")).collect();
        let hash = Blake3Hex::from(blake3::hash(bytes.as_bytes()));
        bucket
            .put_bytes(
                &stage.root.key(ASSEMBLE_NAME),
                bytes.as_bytes(),
                blake3_metadata(hash)?,
            )
            .await?;
        sums.push((ASSEMBLE_NAME.to_owned(), hash));
    }
    // LC_ALL=C sort -k 2: every name follows the same two spaces, so this is the names' bytes
    sums.sort_by(|(a, _), (b, _)| a.as_bytes().cmp(b.as_bytes()));
    let bytes: String = sums
        .iter()
        .map(|(name, hash)| format!("{hash}  {name}\n"))
        .collect();
    let hash = Blake3Hex::from(blake3::hash(bytes.as_bytes()));
    bucket
        .put_bytes(
            &stage.root.key(SUMS_NAME),
            bytes.as_bytes(),
            blake3_metadata(hash)?,
        )
        .await?;
    Ok(hash)
}

fn blake3_metadata(hash: Blake3Hex) -> Result<ObjectMetadata, StageError> {
    let mut metadata = ObjectMetadata::new();
    metadata
        .insert("blake3", &hash.to_string())
        .map_err(|error| StageError::Metadata(format!("{error:#}")))?;
    Ok(metadata)
}

// HEADs every key with up to `concurrency` in flight, the results in the keys' order
async fn head_all(
    bucket: &Bucket,
    keys: Vec<String>,
    concurrency: usize,
) -> Result<Vec<Option<Metadata>>, S3Error> {
    let mut results: Vec<Option<Metadata>> = vec![None; keys.len()];
    let mut tasks = JoinSet::new();
    let mut pending = keys.into_iter().enumerate();
    loop {
        while tasks.len() < concurrency {
            let Some((index, key)) = pending.next() else {
                break;
            };
            let bucket = bucket.clone();
            tasks.spawn(async move { (index, bucket.head(&key).await) });
        }
        match tasks.join_next().await {
            None => return Ok(results),
            Some(Ok((index, head))) => results[index] = head?,
            Some(Err(error)) => return Err(error.into()),
        }
    }
}
