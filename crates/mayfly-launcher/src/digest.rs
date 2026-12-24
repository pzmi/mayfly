//! SHA-256 of a file.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

/// The lowercase hex SHA-256 of the file at `path`, read in pieces. Pinned by
/// `tests::should_name_the_known_digest_when_a_file_is_hashed`.
///
/// # Errors
/// Any I/O error of reading it.
pub fn sha256_of(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut piece = vec![0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut piece)?;
        if count == 0 {
            break;
        }
        hash.update(&piece[..count]);
    }
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_name_the_known_digest_when_a_file_is_hashed() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("a directory");
        let path = dir.path().join("abc");
        std::fs::write(&path, "abc").expect("written");

        // when
        let digest = sha256_of(&path);

        // then
        assert_eq!(
            digest.ok().as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }
}
