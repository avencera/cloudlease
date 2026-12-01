//! BLAKE3 over files, always streamed through a fixed buffer
//!
//! blake3 is built without its `mmap` feature, so no hash here can map a file: mapping
//! several 24 GiB parts at once once pushed a 59 GiB pull host into swap. Memory stays at one
//! buffer per hash however large the file

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// The buffer `stage` hashes through, large enough for `update_rayon` to spread over every core
pub const STAGE_BUFFER: usize = 16 * 1024 * 1024;

/// The buffer `pull` hashes through; pulls hash on one core each, `STAGE_JOBS` of them at once
pub const PULL_BUFFER: usize = 1024 * 1024;

/// The BLAKE3 hash of a whole file on one core, as pull checks a download
pub fn file(path: &Path) -> io::Result<blake3::Hash> {
    reader(File::open(path)?)
}

/// The BLAKE3 hash of everything left to read, on one core
pub fn reader(mut file: impl Read) -> io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0; PULL_BUFFER];
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize())
}

/// The hashes of a file `stage put` uploads, read once from the start
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHashes {
    /// The hash of every byte of the file
    pub whole: blake3::Hash,
    /// The hash of each `part_bytes` slice in order; one entry, equal to `whole`, for a file
    /// that fits in one part
    pub parts: Vec<blake3::Hash>,
}

/// Hashes the first `size` bytes of `path` whole and in `part_bytes` slices in one pass, on
/// every core
///
/// Fails when the file holds fewer than `size` bytes, since it changed after it was measured
pub fn file_parts(path: &Path, size: u64, part_bytes: u64) -> io::Result<FileHashes> {
    let mut file = File::open(path)?;
    let mut whole = blake3::Hasher::new();
    let mut parts = Vec::new();
    let buffer_len = usize::try_from(part_bytes.min(size).max(1))
        .unwrap_or(STAGE_BUFFER)
        .min(STAGE_BUFFER);
    let mut buffer = vec![0; buffer_len];
    let mut offset = 0;
    loop {
        let length = part_bytes.min(size - offset);
        let mut part = blake3::Hasher::new();
        let mut left = length;
        while left > 0 {
            let chunk = usize::try_from(left).map_or(buffer.len(), |left| left.min(buffer.len()));
            file.read_exact(&mut buffer[..chunk]).map_err(changed)?;
            whole.update_rayon(&buffer[..chunk]);
            part.update_rayon(&buffer[..chunk]);
            left -= chunk as u64;
        }
        parts.push(part.finalize());
        offset += length;
        if offset >= size {
            break;
        }
    }
    Ok(FileHashes {
        whole: whole.finalize(),
        parts,
    })
}

fn changed(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the file got shorter while it was hashed",
        )
    } else {
        error
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{file, file_parts};

    #[test]
    fn parts_hash_their_slices_and_the_whole_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("f");
        let bytes: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
        fs::write(&path, &bytes).unwrap();

        let hashes = file_parts(&path, 2500, 1000).unwrap();
        assert_eq!(hashes.whole, blake3::hash(&bytes));
        assert_eq!(
            hashes.parts,
            [
                blake3::hash(&bytes[..1000]),
                blake3::hash(&bytes[1000..2000]),
                blake3::hash(&bytes[2000..]),
            ]
        );
        assert_eq!(file(&path).unwrap(), blake3::hash(&bytes));

        let whole = file_parts(&path, 2500, 2500).unwrap();
        assert_eq!(whole.parts, [blake3::hash(&bytes)]);

        let empty = temp.path().join("empty");
        fs::write(&empty, b"").unwrap();
        let hashes = file_parts(&empty, 0, 1000).unwrap();
        assert_eq!(hashes.parts, [blake3::hash(b"")]);
        assert_eq!(file(&empty).unwrap(), blake3::hash(b""));
    }

    #[test]
    fn a_file_that_shrank_fails() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("f");
        fs::write(&path, b"short").unwrap();
        let error = file_parts(&path, 10, 4).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the file got shorter while it was hashed"
        );
    }
}
