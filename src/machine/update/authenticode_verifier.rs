use crate::machine::security::verify_not_reparse_point;
use crate::machine::update::SignedUpdatePolicy;
use crate::machine::update::VerifiedSignatureInfo;
use crate::machine::update::sha256::constant_time_eq_hex;
use crate::machine::update::sha256::encode_lower_hex;
use crate::machine::update::sha256::normalize_sha256_hex;
use crate::machine::update::sha256::sha256_bytes;
use crate::machine::update::win_verify_trust_state::WinVerifyTrustState;
use crate::windows_utils::string::EasyPCWSTR;
use eyre::WrapErr;
use std::ffi::CStr;
use std::ffi::c_void;
use std::path::Path;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Foundation::HWND;
use windows::Win32::Security::Cryptography::CERT_CONTEXT;
use windows::Win32::Security::Cryptography::CERT_FIND_EXT_ONLY_ENHKEY_USAGE_FLAG;
use windows::Win32::Security::Cryptography::CERT_SHA256_HASH_PROP_ID;
use windows::Win32::Security::Cryptography::CERT_X500_NAME_STR;
use windows::Win32::Security::Cryptography::CTL_USAGE;
use windows::Win32::Security::Cryptography::CertGetCertificateContextProperty;
use windows::Win32::Security::Cryptography::CertGetEnhancedKeyUsage;
use windows::Win32::Security::Cryptography::CertNameToStrW;
use windows::Win32::Security::Cryptography::X509_ASN_ENCODING;
use windows::Win32::Security::WinTrust::WINTRUST_ACTION_GENERIC_VERIFY_V2;
use windows::Win32::Security::WinTrust::WINTRUST_DATA;
use windows::Win32::Security::WinTrust::WINTRUST_DATA_0;
use windows::Win32::Security::WinTrust::WINTRUST_FILE_INFO;
use windows::Win32::Security::WinTrust::WTD_CHOICE_FILE;
use windows::Win32::Security::WinTrust::WTD_REVOCATION_CHECK_NONE;
use windows::Win32::Security::WinTrust::WTD_REVOKE_NONE;
use windows::Win32::Security::WinTrust::WTD_STATEACTION_VERIFY;
use windows::Win32::Security::WinTrust::WTD_UI_NONE;
use windows::Win32::Security::WinTrust::WTHelperGetProvCertFromChain;
use windows::Win32::Security::WinTrust::WTHelperGetProvSignerFromChain;
use windows::Win32::Security::WinTrust::WTHelperProvDataFromStateData;
use windows::Win32::Security::WinTrust::WinVerifyTrust;

/// Pinned Authenticode verifier built directly on Win32 `WinVerifyTrust` and `CryptoAPI`.
///
/// Verification requires:
/// 1. `WinVerifyTrust` (`WINTRUST_ACTION_GENERIC_VERIFY_V2`, offline `WTD_REVOKE_NONE` +
///    `WTD_REVOCATION_CHECK_NONE`) succeeds on the file's embedded Authenticode signature.
/// 2. The leaf signing certificate explicitly includes `policy.required_eku_oid`
///    (Code Signing `1.3.6.1.5.5.7.3.3`) in its signed Enhanced Key Usage extension.
/// 3. The leaf certificate's exact SHA-256 thumbprint matches `policy.pinned_signer_sha256`
///    in constant time (unpinned trusted certificates are always rejected).
#[derive(Debug, Clone, Copy, Default)]
pub struct AuthenticodeVerifier;

impl AuthenticodeVerifier {
    /// Verify `path` against `policy` and return the verified leaf signer identity.
    ///
    /// # Errors
    ///
    /// Returns an error if the policy is invalid, `path` is a reparse point or missing,
    /// `WinVerifyTrust` rejects the embedded signature, the required EKU OID is absent,
    /// or the leaf certificate's SHA-256 thumbprint does not match `policy.pinned_signer_sha256`.
    pub fn verify_file(
        path: &Path,
        policy: &SignedUpdatePolicy,
    ) -> eyre::Result<VerifiedSignatureInfo> {
        policy.validate()?;
        let expected_thumbprint = normalize_sha256_hex(&policy.pinned_signer_sha256)?;
        let verified = verify_embedded_authenticode(path, &policy.required_eku_oid)?;
        eyre::ensure!(
            constant_time_eq_hex(&verified.signer_sha256, &expected_thumbprint),
            "Authenticode signer certificate for {} is not pinned: got {}, expected {} (subject={})",
            path.display(),
            verified.signer_sha256,
            expected_thumbprint,
            verified.subject
        );
        Ok(verified)
    }
}

fn verify_embedded_authenticode(
    path: &Path,
    required_eku_oid: &str,
) -> eyre::Result<VerifiedSignatureInfo> {
    verify_not_reparse_point(path)?;
    let metadata = std::fs::symlink_metadata(path).wrap_err_with(|| {
        format!(
            "Failed reading metadata for Authenticode candidate {}",
            path.display()
        )
    })?;
    eyre::ensure!(
        metadata.is_file(),
        "Authenticode verification target {} is not a regular file",
        path.display()
    );

    let wide_path = path.easy_pcwstr()?;
    // SAFETY: `wide_path` stays alive on this stack frame until after `state_guard` drops and
    // closes `WinVerifyTrust` state data.
    let pcwsz_file_path = unsafe { wide_path.as_ptr() };
    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: u32::try_from(std::mem::size_of::<WINTRUST_FILE_INFO>())?,
        pcwszFilePath: pcwsz_file_path,
        hFile: HANDLE::default(),
        pgKnownSubject: std::ptr::null_mut(),
    };

    let mut trust_data = WINTRUST_DATA {
        cbStruct: u32::try_from(std::mem::size_of::<WINTRUST_DATA>())?,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &raw mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_REVOCATION_CHECK_NONE,
        ..WINTRUST_DATA::default()
    };

    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `action`, `trust_data`, `file_info`, and `wide_path` are initialized and remain
    // pinned on this stack frame until after `state_guard` drops and closes `hWVTStateData`.
    let status = unsafe {
        WinVerifyTrust(
            HWND::default(),
            &raw mut action,
            std::ptr::from_mut(&mut trust_data).cast::<c_void>(),
        )
    };
    let state_guard = WinVerifyTrustState::new(action, &mut trust_data);
    eyre::ensure!(
        status == 0,
        "Authenticode WinVerifyTrust failed for {} (status=0x{:08x})",
        path.display(),
        status.cast_unsigned()
    );

    let state_data = state_guard.state_data();
    eyre::ensure!(
        !state_data.is_invalid(),
        "WinVerifyTrust succeeded for {} without returning state data",
        path.display()
    );

    // SAFETY: `state_data` is owned by `state_guard`, which stays alive for the rest of this function.
    let prov_data = unsafe { WTHelperProvDataFromStateData(state_data) };
    eyre::ensure!(
        !prov_data.is_null(),
        "WTHelperProvDataFromStateData returned null for {}",
        path.display()
    );

    // SAFETY: `prov_data` is a non-null provider data structure owned by `state_guard`.
    let prov_signer = unsafe { WTHelperGetProvSignerFromChain(prov_data, 0, false, 0) };
    eyre::ensure!(
        !prov_signer.is_null(),
        "WTHelperGetProvSignerFromChain returned null signer for {}",
        path.display()
    );
    // SAFETY: `prov_signer` was verified non-null and points into `state_guard`-owned data.
    let signer_error = unsafe { (*prov_signer).dwError };
    eyre::ensure!(
        signer_error == 0,
        "Authenticode signer verification reported error 0x{signer_error:08x} for {}",
        path.display()
    );

    // SAFETY: `prov_signer` is a non-null signer entry owned by `state_guard`.
    let prov_cert = unsafe { WTHelperGetProvCertFromChain(prov_signer, 0) };
    eyre::ensure!(
        !prov_cert.is_null(),
        "WTHelperGetProvCertFromChain returned null leaf cert for {}",
        path.display()
    );
    // SAFETY: `prov_cert` was verified non-null and points into `state_guard`-owned data.
    let (cert_error, cert_context) = unsafe { ((*prov_cert).dwError, (*prov_cert).pCert) };
    eyre::ensure!(
        cert_error == 0,
        "Authenticode leaf certificate reported error 0x{cert_error:08x} for {}",
        path.display()
    );
    eyre::ensure!(
        !cert_context.is_null(),
        "Authenticode leaf certificate context is null for {}",
        path.display()
    );

    // SAFETY: `cert_context` is non-null and remains valid until `state_guard` drops.
    unsafe {
        verify_required_eku(cert_context, required_eku_oid)?;
        let signer_sha256 = extract_cert_sha256(cert_context)?;
        let subject = extract_cert_subject(cert_context)?;
        Ok(VerifiedSignatureInfo {
            signer_sha256,
            subject,
        })
    }
}

/// # Safety
///
/// `cert_context` must point to a valid `CERT_CONTEXT` for the duration of this call.
unsafe fn extract_cert_sha256(cert_context: *const CERT_CONTEXT) -> eyre::Result<String> {
    let mut prop_hash = [0u8; 32];
    let mut prop_len = u32::try_from(prop_hash.len())?;
    // SAFETY: `cert_context` is valid per caller contract; `prop_hash` and `prop_len` are valid writable buffers.
    unsafe {
        CertGetCertificateContextProperty(
            cert_context,
            CERT_SHA256_HASH_PROP_ID,
            Some(prop_hash.as_mut_ptr().cast::<c_void>()),
            &raw mut prop_len,
        )
    }
    .wrap_err("CertGetCertificateContextProperty(CERT_SHA256_HASH_PROP_ID) failed")?;
    eyre::ensure!(
        prop_len as usize == prop_hash.len(),
        "Unexpected CERT_SHA256_HASH_PROP_ID length {prop_len}"
    );
    let prop_hex = encode_lower_hex(&prop_hash);

    // Cross-check the CryptoAPI cached property against a direct CNG SHA-256 of the DER leaf cert.
    // SAFETY: `cert_context` is valid per caller contract.
    let (encoded_ptr, encoded_len) =
        unsafe { ((*cert_context).pbCertEncoded, (*cert_context).cbCertEncoded) };
    eyre::ensure!(
        !encoded_ptr.is_null() && encoded_len > 0,
        "Authenticode leaf certificate has empty DER encoding"
    );
    // SAFETY: `pbCertEncoded` points to `cbCertEncoded` initialized DER bytes owned by `cert_context`.
    let der_bytes = unsafe { std::slice::from_raw_parts(encoded_ptr, encoded_len as usize) };
    let cng_hex = sha256_bytes(der_bytes)?;
    eyre::ensure!(
        constant_time_eq_hex(&prop_hex, &cng_hex),
        "Certificate SHA-256 property did not match CNG DER hash"
    );
    Ok(cng_hex)
}

/// # Safety
///
/// `cert_context` must point to a valid `CERT_CONTEXT` for the duration of this call.
unsafe fn verify_required_eku(
    cert_context: *const CERT_CONTEXT,
    required_eku_oid: &str,
) -> eyre::Result<()> {
    let mut required_bytes = 0u32;
    // Query only the certificate's signed EKU extension (ignoring local store property overrides).
    // SAFETY: `cert_context` is valid per caller contract and `required_bytes` is writable.
    unsafe {
        CertGetEnhancedKeyUsage(
            cert_context,
            CERT_FIND_EXT_ONLY_ENHKEY_USAGE_FLAG.0,
            None,
            &raw mut required_bytes,
        )
    }
    .wrap_err("CertGetEnhancedKeyUsage size query failed")?;
    eyre::ensure!(
        required_bytes as usize >= std::mem::size_of::<CTL_USAGE>(),
        "Authenticode leaf certificate does not contain an Enhanced Key Usage extension"
    );

    // Allocate u64-aligned storage so casting to `*mut CTL_USAGE` satisfies alignment requirements.
    let word_len = (required_bytes as usize).div_ceil(std::mem::size_of::<u64>());
    let mut aligned_buf = vec![0u64; word_len];
    let mut actual_bytes = required_bytes;
    let usage_ptr = aligned_buf.as_mut_ptr().cast::<CTL_USAGE>();
    // SAFETY: `usage_ptr` is aligned to at least 8 bytes (matching `CTL_USAGE`) and backed by
    // at least `required_bytes` bytes of writable memory.
    unsafe {
        CertGetEnhancedKeyUsage(
            cert_context,
            CERT_FIND_EXT_ONLY_ENHKEY_USAGE_FLAG.0,
            Some(usage_ptr),
            &raw mut actual_bytes,
        )
    }
    .wrap_err("CertGetEnhancedKeyUsage read failed")?;

    // SAFETY: `CertGetEnhancedKeyUsage` initialized `CTL_USAGE` inside `aligned_buf`.
    let usage = unsafe { &*usage_ptr };
    eyre::ensure!(
        usage.cUsageIdentifier > 0 && !usage.rgpszUsageIdentifier.is_null(),
        "Authenticode leaf certificate has no explicit Enhanced Key Usage OIDs; required `{required_eku_oid}`"
    );

    // SAFETY: `rgpszUsageIdentifier` points to `cUsageIdentifier` NUL-terminated ASCII OID pointers
    // inside `aligned_buf`.
    let oid_ptrs = unsafe {
        std::slice::from_raw_parts(usage.rgpszUsageIdentifier, usage.cUsageIdentifier as usize)
    };
    let mut observed_oids = Vec::with_capacity(oid_ptrs.len());
    for &oid_ptr in oid_ptrs {
        if oid_ptr.is_null() {
            continue;
        }
        // SAFETY: Each non-null entry in `CTL_USAGE` is a NUL-terminated ASCII OID C string.
        let oid = unsafe { CStr::from_ptr(oid_ptr.0.cast()) }.to_string_lossy();
        if oid == required_eku_oid {
            return Ok(());
        }
        observed_oids.push(oid.into_owned());
    }

    eyre::bail!(
        "Authenticode leaf certificate is missing required EKU OID `{required_eku_oid}` (present: [{}])",
        observed_oids.join(", ")
    );
}

/// # Safety
///
/// `cert_context` must point to a valid `CERT_CONTEXT` for the duration of this call.
unsafe fn extract_cert_subject(cert_context: *const CERT_CONTEXT) -> eyre::Result<String> {
    // SAFETY: `cert_context` is valid per caller contract.
    let cert_info = unsafe { (*cert_context).pCertInfo };
    eyre::ensure!(
        !cert_info.is_null(),
        "Authenticode leaf certificate pCertInfo is null"
    );
    // SAFETY: `cert_info` is non-null and owned by `cert_context`.
    let subject_blob = unsafe { &raw const (*cert_info).Subject };
    // SAFETY: Querying required buffer length with `None` is documented by `CertNameToStrW`.
    let required_chars =
        unsafe { CertNameToStrW(X509_ASN_ENCODING, subject_blob, CERT_X500_NAME_STR, None) };
    eyre::ensure!(
        required_chars > 0,
        "CertNameToStrW failed computing subject buffer length"
    );
    let mut wide_buf = vec![0u16; required_chars as usize];
    // SAFETY: `wide_buf` has exact length reported by `CertNameToStrW`.
    let written = unsafe {
        CertNameToStrW(
            X509_ASN_ENCODING,
            subject_blob,
            CERT_X500_NAME_STR,
            Some(&mut wide_buf),
        )
    };
    let text_len = usize::try_from(written.saturating_sub(1))?;
    Ok(String::from_utf16_lossy(&wide_buf[..text_len]))
}

#[cfg(test)]
mod tests {
    use super::AuthenticodeVerifier;
    use super::verify_embedded_authenticode;
    use crate::machine::update::SignedUpdatePolicy;
    use crate::machine::update::signed_update_policy::CODE_SIGNING_EKU_OID;
    use std::path::PathBuf;

    fn embedded_signed_windows_binary() -> PathBuf {
        let system_root = std::env::var_os("SystemRoot")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        for candidate in [
            system_root.join(r"System32\svchost.exe"),
            system_root.join("explorer.exe"),
            system_root.join(r"System32\Taskmgr.exe"),
        ] {
            if candidate.is_file() {
                return candidate;
            }
        }
        panic!("expected a built-in embedded-signed Windows binary under %SystemRoot%");
    }

    #[test]
    fn pinned_signature_passes_and_unpinned_or_wrong_eku_or_tampered_or_unsigned_fail()
    -> eyre::Result<()> {
        let signed_exe = embedded_signed_windows_binary();
        let observed = verify_embedded_authenticode(&signed_exe, CODE_SIGNING_EKU_OID)?;
        assert_eq!(observed.signer_sha256.len(), 64);
        assert_ne!(observed.subject, "");

        // (a) Valid signature with exact pinned thumbprint + Code Signing EKU passes.
        let matching_policy = SignedUpdatePolicy::new(&observed.signer_sha256)?;
        let verified = AuthenticodeVerifier::verify_file(&signed_exe, &matching_policy)?;
        assert_eq!(verified, observed);

        // (b) Valid Microsoft-signed binary is REJECTED when thumbprint does not match the pin.
        let wrong_pin = if observed.signer_sha256.starts_with('0') {
            "f".repeat(64)
        } else {
            "0".repeat(64)
        };
        let wrong_pin_policy = SignedUpdatePolicy::new(&wrong_pin)?;
        let error = AuthenticodeVerifier::verify_file(&signed_exe, &wrong_pin_policy)
            .expect_err("unpinned signed binary must be rejected");
        assert!(error.to_string().contains("not pinned"));

        // (c) Required EKU mismatch is REJECTED even when thumbprint matches.
        let mut wrong_eku_policy = matching_policy.clone();
        wrong_eku_policy.required_eku_oid = String::from("1.3.6.1.5.5.7.3.99");
        let error = AuthenticodeVerifier::verify_file(&signed_exe, &wrong_eku_policy)
            .expect_err("missing required EKU OID must be rejected");
        assert!(error.to_string().contains("missing required EKU OID"));

        // (d) Tampering with bytes after signing is REJECTED by WinVerifyTrust.
        let temp_dir = tempfile::tempdir()?;
        let tampered_path = temp_dir.path().join("tampered.exe");
        let mut bytes = std::fs::read(&signed_exe)?;
        let flip_index = bytes.len() / 2;
        bytes[flip_index] ^= 0xFF;
        std::fs::write(&tampered_path, &bytes)?;
        let error = AuthenticodeVerifier::verify_file(&tampered_path, &matching_policy)
            .expect_err("tampered PE must fail WinVerifyTrust");
        assert!(error.to_string().contains("WinVerifyTrust failed"));

        // (e) Unsigned PE (current cargo test binary) is REJECTED.
        let unsigned_copy = temp_dir.path().join("unsigned.exe");
        std::fs::copy(std::env::current_exe()?, &unsigned_copy)?;
        let error = AuthenticodeVerifier::verify_file(&unsigned_copy, &matching_policy)
            .expect_err("unsigned PE must fail WinVerifyTrust");
        assert!(error.to_string().contains("WinVerifyTrust failed"));

        // (f) Catalog-only binary (`where.exe`) without embedded signature is REJECTED.
        let system_root = std::env::var_os("SystemRoot")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let where_exe = system_root.join(r"System32\where.exe");
        if where_exe.is_file() {
            let _ = AuthenticodeVerifier::verify_file(&where_exe, &wrong_pin_policy)
                .expect_err("where.exe must never pass pinned Authenticode verification");
        }

        Ok(())
    }
}
