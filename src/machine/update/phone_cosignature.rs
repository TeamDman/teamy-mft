use crate::machine::update::sha256::sha256_bytes;
use crate::machine::update::sha256::sha256_bytes_raw;
use eyre::WrapErr;
use std::ffi::c_void;
use windows::Win32::Security::Cryptography::BCRYPT_ALGORITHM_NAME;
use windows::Win32::Security::Cryptography::BCRYPT_FLAGS;
use windows::Win32::Security::Cryptography::BCRYPT_HANDLE;
use windows::Win32::Security::Cryptography::BCRYPT_KEY_HANDLE;
use windows::Win32::Security::Cryptography::BCRYPT_KEY_LENGTH;
use windows::Win32::Security::Cryptography::BCryptGetProperty;
use windows::Win32::Security::Cryptography::BCryptVerifySignature;
use windows::Win32::Security::Cryptography::CERT_PUBLIC_KEY_INFO;
use windows::Win32::Security::Cryptography::CRYPT_OID_INFO_PUBKEY_SIGN_KEY_FLAG;
use windows::Win32::Security::Cryptography::CRYPT_STRING_BASE64;
use windows::Win32::Security::Cryptography::CryptDecodeObjectEx;
use windows::Win32::Security::Cryptography::CryptImportPublicKeyInfoEx2;
use windows::Win32::Security::Cryptography::CryptStringToBinaryW;
use windows::Win32::Security::Cryptography::X509_ASN_ENCODING;
use windows::Win32::Security::Cryptography::X509_PUBLIC_KEY_INFO;
use windows::core::Owned;

const P256_COORDINATE_LEN: usize = 32;
const P256_RAW_SIGNATURE_LEN: usize = 64;

/// Validate that `spki_b64` decodes to a valid Base64 X.509 DER `SubjectPublicKeyInfo`
/// ECDSA P-256 public key importable by Windows CNG.
///
/// # Errors
///
/// Returns an error if Base64 decoding, ASN.1 SPKI decoding, CNG key import, or
/// ECDSA P-256 algorithm/key-size validation fails.
pub fn validate_p256_spki_b64(spki_b64: &str) -> eyre::Result<()> {
    let (_key, _der) = import_p256_spki_b64(spki_b64)?;
    Ok(())
}

/// Validate `spki_b64` via Windows CNG as an ECDSA P-256 X.509 DER `SubjectPublicKeyInfo`
/// and return the lowercase 64-character SHA-256 hex fingerprint of the decoded DER bytes.
///
/// # Errors
///
/// Returns an error if Base64 decoding, ASN.1 SPKI decoding, CNG key import,
/// ECDSA P-256 algorithm/key-size validation, or SHA-256 hashing fails.
pub fn p256_spki_sha256_hex(spki_b64: &str) -> eyre::Result<String> {
    let (_key, der) = import_p256_spki_b64(spki_b64)?;
    sha256_bytes(&der)
}

/// Verify a Phase 4 hardware co-signature (Base64-encoded raw 64-byte IEEE P1363 `r || s`
/// or ASN.1 DER `SEQUENCE { INTEGER r, INTEGER s }`) over `payload` using the pinned
/// Base64 X.509 SPKI ECDSA P-256 public key.
///
/// # Errors
///
/// Returns an error if the key or signature cannot be decoded or if CNG rejects the signature.
pub fn verify_phone_cosignature(
    spki_b64: &str,
    payload: &[u8],
    signature_b64: &str,
) -> eyre::Result<()> {
    let (key, _der) = import_p256_spki_b64(spki_b64)?;
    let sig_bytes =
        decode_base64(signature_b64).wrap_err("Failed Base64-decoding phone co-signature")?;
    let raw_signature = normalize_ecdsa_p256_signature(&sig_bytes)?;
    let digest = sha256_bytes_raw(payload)?;

    // SAFETY: `*key` is a validated ECDSA P-256 CNG key handle, `digest` is 32 bytes (SHA-256),
    // and `raw_signature` is 64 bytes (`r || s`).
    unsafe { BCryptVerifySignature(*key, None, &digest, &raw_signature, BCRYPT_FLAGS(0)) }
        .ok()
        .wrap_err("Phone ECDSA P-256 co-signature verification failed")?;
    Ok(())
}

fn import_p256_spki_b64(spki_b64: &str) -> eyre::Result<(Owned<BCRYPT_KEY_HANDLE>, Vec<u8>)> {
    let der =
        decode_base64(spki_b64).wrap_err("Failed Base64-decoding phone_cosigner_p256_spki_b64")?;
    eyre::ensure!(
        !der.is_empty(),
        "phone_cosigner_p256_spki_b64 must not decode to empty bytes"
    );

    let mut decoded_len = 0u32;
    // SAFETY: Querying decoded buffer size for `X509_PUBLIC_KEY_INFO` with `None` output pointer.
    unsafe {
        CryptDecodeObjectEx(
            X509_ASN_ENCODING,
            X509_PUBLIC_KEY_INFO,
            &der,
            0,
            None,
            None,
            &raw mut decoded_len,
        )
    }
    .wrap_err("Failed decoding phone_cosigner_p256_spki_b64 as X.509 SubjectPublicKeyInfo")?;
    eyre::ensure!(
        decoded_len as usize >= std::mem::size_of::<CERT_PUBLIC_KEY_INFO>(),
        "Decoded SubjectPublicKeyInfo buffer is unexpectedly small"
    );

    let word_len = (decoded_len as usize).div_ceil(std::mem::size_of::<u64>());
    let mut aligned_buf = vec![0u64; word_len];
    let mut actual_len = decoded_len;
    let spki_ptr = aligned_buf.as_mut_ptr().cast::<CERT_PUBLIC_KEY_INFO>();
    // SAFETY: `aligned_buf` is 8-byte aligned and at least `decoded_len` bytes long.
    unsafe {
        CryptDecodeObjectEx(
            X509_ASN_ENCODING,
            X509_PUBLIC_KEY_INFO,
            &der,
            0,
            None,
            Some(spki_ptr.cast::<c_void>()),
            &raw mut actual_len,
        )
    }
    .wrap_err("Failed populating decoded X.509 SubjectPublicKeyInfo")?;

    let mut key_raw = BCRYPT_KEY_HANDLE::default();
    // SAFETY: `spki_ptr` points to a valid decoded `CERT_PUBLIC_KEY_INFO` inside `aligned_buf`,
    // and the imported handle is immediately wrapped in `Owned` for `BCryptDestroyKey` cleanup.
    unsafe {
        CryptImportPublicKeyInfoEx2(
            X509_ASN_ENCODING,
            spki_ptr.cast_const(),
            CRYPT_OID_INFO_PUBKEY_SIGN_KEY_FLAG,
            None,
            &raw mut key_raw,
        )
    }
    .wrap_err("Failed importing phone co-signer public key into Windows CNG")?;
    // SAFETY: `CryptImportPublicKeyInfoEx2` succeeded so `key_raw` is an owned CNG key handle.
    let key = unsafe { Owned::new(key_raw) };

    verify_is_ecdsa_p256_key(*key)?;
    Ok((key, der))
}

fn verify_is_ecdsa_p256_key(key: BCRYPT_KEY_HANDLE) -> eyre::Result<()> {
    let mut alg_bytes_len = 0u32;
    // SAFETY: Querying required byte length for `BCRYPT_ALGORITHM_NAME` on valid key handle.
    unsafe {
        BCryptGetProperty(
            BCRYPT_HANDLE(key.0),
            BCRYPT_ALGORITHM_NAME,
            None,
            &raw mut alg_bytes_len,
            0,
        )
    }
    .ok()
    .wrap_err("BCryptGetProperty(BCRYPT_ALGORITHM_NAME) size query failed")?;
    let mut alg_buf = vec![0u8; alg_bytes_len as usize];
    let mut actual_alg_len = 0u32;
    // SAFETY: `alg_buf` has the exact length reported by CNG.
    unsafe {
        BCryptGetProperty(
            BCRYPT_HANDLE(key.0),
            BCRYPT_ALGORITHM_NAME,
            Some(&mut alg_buf),
            &raw mut actual_alg_len,
            0,
        )
    }
    .ok()
    .wrap_err("BCryptGetProperty(BCRYPT_ALGORITHM_NAME) read failed")?;
    let wide_alg: Vec<u16> = alg_buf[..actual_alg_len as usize]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_ne_bytes(*chunk))
        .collect();
    let alg_name = String::from_utf16_lossy(&wide_alg);
    let alg_name = alg_name.trim_end_matches('\0');
    eyre::ensure!(
        alg_name == "ECDSA_P256",
        "Expected ECDSA_P256 co-signer public key, got CNG algorithm `{alg_name}`"
    );

    let mut key_len_bytes = [0u8; 4];
    let mut key_len_out = 0u32;
    // SAFETY: `key_len_bytes` is a 4-byte writable DWORD buffer for `BCRYPT_KEY_LENGTH`.
    unsafe {
        BCryptGetProperty(
            BCRYPT_HANDLE(key.0),
            BCRYPT_KEY_LENGTH,
            Some(&mut key_len_bytes),
            &raw mut key_len_out,
            0,
        )
    }
    .ok()
    .wrap_err("BCryptGetProperty(BCRYPT_KEY_LENGTH) failed")?;
    let key_bits = u32::from_ne_bytes(key_len_bytes);
    eyre::ensure!(
        key_bits == 256,
        "Expected 256-bit ECDSA P-256 co-signer key, got {key_bits} bits"
    );
    Ok(())
}

fn decode_base64(input: &str) -> eyre::Result<Vec<u8>> {
    let trimmed = input.trim();
    eyre::ensure!(!trimmed.is_empty(), "Base64 value must not be empty");
    let wide: Vec<u16> = trimmed.encode_utf16().collect();
    let mut decoded_len = 0u32;
    // SAFETY: `wide` is a valid UTF-16 slice and we query output size by passing `None`.
    unsafe {
        CryptStringToBinaryW(
            &wide,
            CRYPT_STRING_BASE64,
            None,
            &raw mut decoded_len,
            None,
            None,
        )
    }
    .wrap_err("CryptStringToBinaryW size query failed")?;
    let mut output = vec![0u8; decoded_len as usize];
    let mut actual_len = decoded_len;
    // SAFETY: `output` has the exact byte capacity reported by `CryptStringToBinaryW`.
    unsafe {
        CryptStringToBinaryW(
            &wide,
            CRYPT_STRING_BASE64,
            Some(output.as_mut_ptr()),
            &raw mut actual_len,
            None,
            None,
        )
    }
    .wrap_err("CryptStringToBinaryW decode failed")?;
    output.truncate(actual_len as usize);
    Ok(output)
}

/// Convert either a raw 64-byte IEEE P1363 `r || s` signature or an ASN.1 DER
/// `SEQUENCE { INTEGER r, INTEGER s }` signature into the 64-byte raw format expected by CNG.
fn normalize_ecdsa_p256_signature(bytes: &[u8]) -> eyre::Result<[u8; P256_RAW_SIGNATURE_LEN]> {
    if bytes.len() == P256_RAW_SIGNATURE_LEN {
        let mut raw = [0u8; P256_RAW_SIGNATURE_LEN];
        raw.copy_from_slice(bytes);
        return Ok(raw);
    }

    // Parse ASN.1 DER SEQUENCE { INTEGER r, INTEGER s } (emitted by Android Keystore SHA256withECDSA).
    eyre::ensure!(
        bytes.len() >= 8 && bytes[0] == 0x30,
        "ECDSA P-256 signature must be 64-byte raw r||s or ASN.1 DER SEQUENCE"
    );
    let (seq_len, mut offset) = parse_der_length(bytes, 1)?;
    eyre::ensure!(
        offset + seq_len == bytes.len(),
        "ECDSA DER signature has unexpected trailing bytes"
    );

    let (r, next_offset) = parse_der_integer_32(bytes, offset)?;
    offset = next_offset;
    let (s, end_offset) = parse_der_integer_32(bytes, offset)?;
    eyre::ensure!(
        end_offset == bytes.len(),
        "ECDSA DER signature contains extra elements after r and s"
    );

    let mut raw = [0u8; P256_RAW_SIGNATURE_LEN];
    raw[..P256_COORDINATE_LEN].copy_from_slice(&r);
    raw[P256_COORDINATE_LEN..].copy_from_slice(&s);
    Ok(raw)
}

fn parse_der_length(bytes: &[u8], offset: usize) -> eyre::Result<(usize, usize)> {
    let first = *bytes
        .get(offset)
        .ok_or_else(|| eyre::eyre!("Truncated DER length"))?;
    if first & 0x80 == 0 {
        return Ok((usize::from(first), offset + 1));
    }
    let count = usize::from(first & 0x7F);
    eyre::ensure!(
        count == 1,
        "Unsupported DER length encoding in ECDSA P-256 signature"
    );
    let len = *bytes
        .get(offset + 1)
        .ok_or_else(|| eyre::eyre!("Truncated long-form DER length"))?;
    eyre::ensure!(
        len >= 0x80,
        "Non-canonical long-form DER length in ECDSA P-256 signature"
    );
    Ok((usize::from(len), offset + 2))
}

fn parse_der_integer_32(
    bytes: &[u8],
    offset: usize,
) -> eyre::Result<([u8; P256_COORDINATE_LEN], usize)> {
    eyre::ensure!(
        bytes.get(offset) == Some(&0x02),
        "Expected ASN.1 INTEGER tag in ECDSA DER signature"
    );
    let (len, value_start) = parse_der_length(bytes, offset + 1)?;
    let value_end = value_start + len;
    let slice = bytes
        .get(value_start..value_end)
        .ok_or_else(|| eyre::eyre!("Truncated INTEGER in ECDSA DER signature"))?;
    eyre::ensure!(!slice.is_empty(), "Empty INTEGER in ECDSA DER signature");
    eyre::ensure!(
        slice[0] & 0x80 == 0,
        "Negative INTEGER in ECDSA DER signature"
    );
    // Strip a single canonical leading 0x00 padding byte when the high bit of the next byte is set.
    let trimmed = if slice.len() > 1 && slice[0] == 0x00 {
        eyre::ensure!(
            slice[1] & 0x80 != 0,
            "Non-minimal leading zero in ECDSA DER INTEGER"
        );
        &slice[1..]
    } else {
        slice
    };
    eyre::ensure!(
        trimmed.len() <= P256_COORDINATE_LEN,
        "ECDSA P-256 INTEGER exceeds 32 bytes"
    );
    let mut padded = [0u8; P256_COORDINATE_LEN];
    padded[P256_COORDINATE_LEN - trimmed.len()..].copy_from_slice(trimmed);
    Ok((padded, value_end))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::decode_base64;
    use super::p256_spki_sha256_hex;
    use super::validate_p256_spki_b64;
    use super::verify_phone_cosignature;
    use crate::machine::update::sha256::sha256_bytes;
    use crate::machine::update::sha256::sha256_bytes_raw;
    use windows::Win32::Security::Cryptography::BCRYPT_ALG_HANDLE;
    use windows::Win32::Security::Cryptography::BCRYPT_ECCKEY_BLOB;
    use windows::Win32::Security::Cryptography::BCRYPT_ECCPUBLIC_BLOB;
    use windows::Win32::Security::Cryptography::BCRYPT_ECDSA_P256_ALGORITHM;
    use windows::Win32::Security::Cryptography::BCRYPT_FLAGS;
    use windows::Win32::Security::Cryptography::BCRYPT_KEY_HANDLE;
    use windows::Win32::Security::Cryptography::BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS;
    use windows::Win32::Security::Cryptography::BCryptExportKey;
    use windows::Win32::Security::Cryptography::BCryptFinalizeKeyPair;
    use windows::Win32::Security::Cryptography::BCryptGenerateKeyPair;
    use windows::Win32::Security::Cryptography::BCryptOpenAlgorithmProvider;
    use windows::Win32::Security::Cryptography::BCryptSignHash;
    use windows::Win32::Security::Cryptography::CRYPT_STRING;
    use windows::Win32::Security::Cryptography::CRYPT_STRING_BASE64;
    use windows::Win32::Security::Cryptography::CRYPT_STRING_NOCRLF;
    use windows::Win32::Security::Cryptography::CryptBinaryToStringW;
    use windows::core::Owned;
    use windows::core::PCWSTR;
    use windows::core::PWSTR;

    pub(crate) fn generate_p256_spki_and_der_signature(
        payload: &[u8],
    ) -> eyre::Result<(String, String)> {
        let (key, spki_b64) = generate_ephemeral_p256_key()?;
        let raw_sig = sign_raw(*key, payload)?;
        let der_sig = encode_der_signature(&raw_sig);
        Ok((spki_b64, encode_base64(&der_sig)?))
    }

    // Standard X.509 SubjectPublicKeyInfo prefix for an uncompressed ECDSA P-256 public key
    // (OID 1.2.840.10045.2.1 + OID 1.2.840.10045.3.1.7 + BIT STRING 0x04 || X || Y).
    const P256_SPKI_PREFIX: [u8; 27] = [
        0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
        0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04,
    ];

    fn encode_base64(bytes: &[u8]) -> eyre::Result<String> {
        let mut chars = 0u32;
        let flags = CRYPT_STRING(CRYPT_STRING_BASE64.0 | CRYPT_STRING_NOCRLF);
        // SAFETY: Querying encoded UTF-16 length for valid `bytes`.
        unsafe { CryptBinaryToStringW(bytes, flags, None, &raw mut chars) }.ok()?;
        let mut buf = vec![0u16; chars as usize];
        // SAFETY: `buf` has exact length reported by `CryptBinaryToStringW`.
        unsafe {
            CryptBinaryToStringW(bytes, flags, Some(PWSTR(buf.as_mut_ptr())), &raw mut chars)
        }
        .ok()?;
        Ok(String::from_utf16_lossy(&buf[..chars as usize]))
    }

    fn generate_ephemeral_p256_key() -> eyre::Result<(Owned<BCRYPT_KEY_HANDLE>, String)> {
        let mut alg_raw = BCRYPT_ALG_HANDLE::default();
        // SAFETY: Opening CNG ECDSA_P256 algorithm provider and wrapping handle in `Owned`.
        unsafe {
            BCryptOpenAlgorithmProvider(
                &raw mut alg_raw,
                BCRYPT_ECDSA_P256_ALGORITHM,
                PCWSTR::null(),
                BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
            )
        }
        .ok()?;
        // SAFETY: Handle created by `BCryptOpenAlgorithmProvider`.
        let alg = unsafe { Owned::new(alg_raw) };

        let mut key_raw = BCRYPT_KEY_HANDLE::default();
        // SAFETY: Generating ephemeral 256-bit ECDSA key pair and wrapping in `Owned`.
        unsafe { BCryptGenerateKeyPair(*alg, &raw mut key_raw, 256, 0) }.ok()?;
        // SAFETY: Handle created by `BCryptGenerateKeyPair`.
        let key = unsafe { Owned::new(key_raw) };
        // SAFETY: Finalizing the newly generated CNG key pair before signing/exporting.
        unsafe { BCryptFinalizeKeyPair(*key, 0) }.ok()?;

        let mut blob_len = 0u32;
        // SAFETY: Querying exported public key blob size.
        unsafe {
            BCryptExportKey(
                *key,
                None,
                BCRYPT_ECCPUBLIC_BLOB,
                None,
                &raw mut blob_len,
                0,
            )
        }
        .ok()?;
        let mut blob = vec![0u8; blob_len as usize];
        // SAFETY: Exporting public key coordinates into `blob`.
        unsafe {
            BCryptExportKey(
                *key,
                None,
                BCRYPT_ECCPUBLIC_BLOB,
                Some(&mut blob),
                &raw mut blob_len,
                0,
            )
        }
        .ok()?;
        let header_len = std::mem::size_of::<BCRYPT_ECCKEY_BLOB>();
        assert_eq!(blob.len(), header_len + 64);

        let mut spki_der = Vec::with_capacity(P256_SPKI_PREFIX.len() + 64);
        spki_der.extend_from_slice(&P256_SPKI_PREFIX);
        spki_der.extend_from_slice(&blob[header_len..]);
        Ok((key, encode_base64(&spki_der)?))
    }

    fn sign_raw(key: BCRYPT_KEY_HANDLE, payload: &[u8]) -> eyre::Result<Vec<u8>> {
        let digest = sha256_bytes_raw(payload)?;
        let mut sig_len = 0u32;
        // SAFETY: Querying ECDSA P-256 signature size.
        unsafe { BCryptSignHash(key, None, &digest, None, &raw mut sig_len, BCRYPT_FLAGS(0)) }
            .ok()?;
        let mut sig = vec![0u8; sig_len as usize];
        // SAFETY: Writing ECDSA P-256 signature into `sig`.
        unsafe {
            BCryptSignHash(
                key,
                None,
                &digest,
                Some(&mut sig),
                &raw mut sig_len,
                BCRYPT_FLAGS(0),
            )
        }
        .ok()?;
        sig.truncate(sig_len as usize);
        Ok(sig)
    }

    fn encode_der_signature(raw_64: &[u8]) -> Vec<u8> {
        fn der_int(bytes: &[u8]) -> Vec<u8> {
            let trimmed = bytes
                .iter()
                .position(|&byte| byte != 0)
                .map_or(&bytes[bytes.len() - 1..], |idx| &bytes[idx..]);
            let needs_zero = trimmed[0] & 0x80 != 0;
            let mut out = Vec::with_capacity(2 + usize::from(needs_zero) + trimmed.len());
            out.push(0x02);
            out.push(u8::try_from(trimmed.len() + usize::from(needs_zero)).unwrap());
            if needs_zero {
                out.push(0x00);
            }
            out.extend_from_slice(trimmed);
            out
        }
        let r = der_int(&raw_64[..32]);
        let s = der_int(&raw_64[32..]);
        let mut seq = Vec::with_capacity(2 + r.len() + s.len());
        seq.push(0x30);
        seq.push(u8::try_from(r.len() + s.len()).unwrap());
        seq.extend_from_slice(&r);
        seq.extend_from_slice(&s);
        seq
    }

    #[test]
    fn verifies_raw_and_der_p256_cosignatures_and_rejects_tampering() -> eyre::Result<()> {
        let (key, spki_b64) = generate_ephemeral_p256_key()?;
        validate_p256_spki_b64(&spki_b64)?;

        let payload = b"teamy-mft-signed-update-manifest-v1\nupdate_sequence=7\n";
        let raw_sig = sign_raw(*key, payload)?;
        let raw_sig_b64 = encode_base64(&raw_sig)?;
        verify_phone_cosignature(&spki_b64, payload, &raw_sig_b64)?;

        let der_sig = encode_der_signature(&raw_sig);
        let der_sig_b64 = encode_base64(&der_sig)?;
        verify_phone_cosignature(&spki_b64, payload, &der_sig_b64)?;

        let _ = verify_phone_cosignature(&spki_b64, b"tampered-payload", &der_sig_b64)
            .expect_err("tampered payload must fail ECDSA verification");

        let (_other_key, other_spki_b64) = generate_ephemeral_p256_key()?;
        let _ = verify_phone_cosignature(&other_spki_b64, payload, &der_sig_b64)
            .expect_err("signature from another key must fail ECDSA verification");

        let _ = validate_p256_spki_b64("not-a-valid-spki")
            .expect_err("invalid SPKI must fail validation");
        Ok(())
    }

    #[test]
    fn p256_spki_sha256_hex_hashes_validated_der_bytes_and_rejects_invalid_spki() -> eyre::Result<()>
    {
        let (_key, spki_b64) = generate_ephemeral_p256_key()?;
        let der = decode_base64(&spki_b64)?;
        let expected = sha256_bytes(&der)?;

        let fingerprint = p256_spki_sha256_hex(&spki_b64)?;
        assert_eq!(fingerprint.len(), 64);
        assert!(
            fingerprint
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
        assert_eq!(fingerprint, expected);

        let padded = format!("  {spki_b64}\r\n");
        assert_eq!(p256_spki_sha256_hex(&padded)?, expected);

        let (_other_key, other_spki_b64) = generate_ephemeral_p256_key()?;
        assert_ne!(p256_spki_sha256_hex(&other_spki_b64)?, expected);

        let _ = p256_spki_sha256_hex("").expect_err("empty SPKI must fail fingerprint calculation");
        let _ = p256_spki_sha256_hex("not-valid-base64!!!")
            .expect_err("malformed Base64 must fail fingerprint calculation");
        let non_spki_b64 = encode_base64(b"definitely-not-an-x509-spki")?;
        let _ = p256_spki_sha256_hex(&non_spki_b64)
            .expect_err("non-SPKI DER bytes must fail fingerprint calculation");
        Ok(())
    }
}
