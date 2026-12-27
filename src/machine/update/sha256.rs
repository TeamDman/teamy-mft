use eyre::WrapErr;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use windows::Win32::Security::Cryptography::BCRYPT_ALG_HANDLE;
use windows::Win32::Security::Cryptography::BCRYPT_HANDLE;
use windows::Win32::Security::Cryptography::BCRYPT_HASH_HANDLE;
use windows::Win32::Security::Cryptography::BCRYPT_OBJECT_LENGTH;
use windows::Win32::Security::Cryptography::BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS;
use windows::Win32::Security::Cryptography::BCRYPT_SHA256_ALGORITHM;
use windows::Win32::Security::Cryptography::BCryptCreateHash;
use windows::Win32::Security::Cryptography::BCryptFinishHash;
use windows::Win32::Security::Cryptography::BCryptGetProperty;
use windows::Win32::Security::Cryptography::BCryptHashData;
use windows::Win32::Security::Cryptography::BCryptOpenAlgorithmProvider;
use windows::core::Owned;
use windows::core::PCWSTR;

const SHA256_DIGEST_LEN: usize = 32;
pub const SHA256_HEX_LEN: usize = 64;
const STREAM_BUFFER_LEN: usize = 64 * 1024;

/// Validate a 64-character SHA-256 hex digest and normalize it to lowercase.
///
/// # Errors
///
/// Returns an error if `value` is not exactly 64 ASCII hexadecimal characters.
pub fn normalize_sha256_hex(value: &str) -> eyre::Result<String> {
    eyre::ensure!(
        value.len() == SHA256_HEX_LEN,
        "Expected a 64-character SHA-256 hex digest, got {} characters",
        value.len()
    );
    eyre::ensure!(
        value.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "SHA-256 digest contains non-hexadecimal characters"
    );
    Ok(value.to_ascii_lowercase())
}

/// Compare two hexadecimal digest strings in constant time with respect to byte values.
///
/// Returns `false` if lengths differ, either string is empty, or any non-hex character is present.
#[must_use]
pub fn constant_time_eq_hex(left: &str, right: &str) -> bool {
    if left.is_empty() || left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    let mut all_hex = true;
    for (&left_byte, &right_byte) in left.as_bytes().iter().zip(right.as_bytes()) {
        all_hex &= left_byte.is_ascii_hexdigit() && right_byte.is_ascii_hexdigit();
        diff |= left_byte.to_ascii_lowercase() ^ right_byte.to_ascii_lowercase();
    }
    all_hex && diff == 0
}

/// Encode raw bytes as lowercase hexadecimal text.
#[must_use]
pub fn encode_lower_hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// Compute the raw 32-byte SHA-256 digest of an in-memory byte slice using Windows CNG.
///
/// # Errors
///
/// Returns an error if CNG algorithm or hash operations fail.
pub fn sha256_bytes_raw(bytes: &[u8]) -> eyre::Result<[u8; SHA256_DIGEST_LEN]> {
    sha256_reader(bytes)
}

/// Compute the lowercase 64-character SHA-256 hex digest of an in-memory byte slice using Windows CNG.
///
/// # Errors
///
/// Returns an error if CNG algorithm or hash operations fail.
pub fn sha256_bytes(bytes: &[u8]) -> eyre::Result<String> {
    Ok(encode_lower_hex(&sha256_bytes_raw(bytes)?))
}

/// Stream a file from disk and compute its lowercase 64-character SHA-256 hex digest via Windows CNG.
///
/// # Errors
///
/// Returns an error if the file cannot be opened/read or if CNG hashing fails.
pub fn sha256_file(path: &Path) -> eyre::Result<String> {
    let file = File::open(path)
        .wrap_err_with(|| format!("Failed opening {} for SHA-256 hashing", path.display()))?;
    let digest = sha256_reader(file)
        .wrap_err_with(|| format!("Failed computing SHA-256 for {}", path.display()))?;
    Ok(encode_lower_hex(&digest))
}

fn sha256_reader<R: Read>(mut reader: R) -> eyre::Result<[u8; SHA256_DIGEST_LEN]> {
    let mut alg_raw = BCRYPT_ALG_HANDLE::default();
    // SAFETY: `alg_raw` is valid writable storage for CNG to initialize, and the
    // returned algorithm handle is immediately wrapped in `Owned` for cleanup via
    // `BCryptCloseAlgorithmProvider`.
    unsafe {
        BCryptOpenAlgorithmProvider(
            &raw mut alg_raw,
            BCRYPT_SHA256_ALGORITHM,
            PCWSTR::null(),
            BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
        )
    }
    .ok()
    .wrap_err("BCryptOpenAlgorithmProvider(SHA256) failed")?;
    // SAFETY: `BCryptOpenAlgorithmProvider` succeeded so `alg_raw` is an owned CNG algorithm handle.
    let alg = unsafe { Owned::new(alg_raw) };

    let mut object_len_bytes = [0u8; 4];
    let mut result_len = 0u32;
    // SAFETY: `*alg` is a valid algorithm handle, `object_len_bytes` is a 4-byte writable buffer
    // matching `DWORD`, and `result_len` points at valid writable storage.
    unsafe {
        BCryptGetProperty(
            BCRYPT_HANDLE((*alg).0),
            BCRYPT_OBJECT_LENGTH,
            Some(&mut object_len_bytes),
            &raw mut result_len,
            0,
        )
    }
    .ok()
    .wrap_err("BCryptGetProperty(BCRYPT_OBJECT_LENGTH) failed")?;
    let object_len = u32::from_ne_bytes(object_len_bytes) as usize;
    eyre::ensure!(
        object_len > 0,
        "CNG returned zero SHA-256 hash object length"
    );

    // Declare `hash_object` before `hash` so Rust drops `hash` (`BCryptDestroyHash`)
    // before deallocating `hash_object`, even on early return or unwind.
    let mut hash_object = vec![0u8; object_len];
    let mut hash_raw = BCRYPT_HASH_HANDLE::default();
    // SAFETY: `*alg` is valid, `hash_object` has the exact length reported by CNG and
    // strictly outlives `hash` by reverse declaration order.
    unsafe { BCryptCreateHash(*alg, &raw mut hash_raw, Some(&mut hash_object), None, 0) }
        .ok()
        .wrap_err("BCryptCreateHash(SHA256) failed")?;
    // SAFETY: `BCryptCreateHash` succeeded so `hash_raw` is an owned CNG hash handle
    // backed by `hash_object`, which outlives it.
    let hash = unsafe { Owned::new(hash_raw) };

    let mut chunk = vec![0u8; STREAM_BUFFER_LEN].into_boxed_slice();
    loop {
        let bytes_read = reader.read(&mut chunk)?;
        if bytes_read == 0 {
            break;
        }
        // SAFETY: `*hash` is a live CNG hash handle and `&chunk[..bytes_read]` is valid memory.
        unsafe { BCryptHashData(*hash, &chunk[..bytes_read], 0) }
            .ok()
            .wrap_err("BCryptHashData failed")?;
    }

    let mut digest = [0u8; SHA256_DIGEST_LEN];
    // SAFETY: `*hash` is a live CNG hash handle and `digest` is exactly 32 bytes for SHA-256.
    unsafe { BCryptFinishHash(*hash, &mut digest, 0) }
        .ok()
        .wrap_err("BCryptFinishHash failed")?;
    drop(hash);
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::constant_time_eq_hex;
    use super::normalize_sha256_hex;
    use super::sha256_bytes;
    use super::sha256_file;

    #[test]
    fn cng_sha256_matches_nist_vectors() -> eyre::Result<()> {
        assert_eq!(
            sha256_bytes(b"")?,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc")?,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        Ok(())
    }

    #[test]
    fn streaming_sha256_file_matches_in_memory_hash_across_multiple_chunks() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let path = temp_dir.path().join("payload.bin");
        let payload: Vec<u8> = (0..200_000u32)
            .map(|index| u8::try_from(index % 251).unwrap())
            .collect();
        std::fs::write(&path, &payload)?;

        assert_eq!(sha256_file(&path)?, sha256_bytes(&payload)?);
        Ok(())
    }

    #[test]
    fn normalize_and_constant_time_eq_hex_enforce_strict_hex() -> eyre::Result<()> {
        let upper = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
        let lower = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(normalize_sha256_hex(upper)?, lower);
        assert!(constant_time_eq_hex(upper, lower));
        assert!(!constant_time_eq_hex(
            lower,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdee"
        ));
        assert!(!constant_time_eq_hex("", ""));
        let _ = normalize_sha256_hex("short").expect_err("short hex must fail");
        let _ = normalize_sha256_hex(&"z".repeat(64)).expect_err("non-hex must fail");
        Ok(())
    }
}
