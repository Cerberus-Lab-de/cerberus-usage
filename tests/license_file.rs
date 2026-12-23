//! `release.ps1` refuses to publish when the license file was generated for another Cargo.lock.
//! This reports the same mismatch in `cargo test` and CI, before a release is attempted.

use sha2::{Digest, Sha256};

#[test]
fn third_party_licenses_match_cargo_lock() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut lock = std::fs::read(root.join("Cargo.lock")).unwrap();
    // Line endings are normalised to LF, like in the generator and in release.ps1.
    lock.retain(|&byte| byte != b'\r');
    let hash: String = Sha256::digest(&lock)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let licenses =
        std::fs::read_to_string(root.join("installer/THIRD-PARTY-LICENSES.txt")).unwrap();
    assert_eq!(
        licenses.lines().next(),
        Some(format!("Cargo.lock SHA-256: {hash}").as_str()),
        "out of date: run `python tools/third_party_licenses.py` and commit the result"
    );
}
