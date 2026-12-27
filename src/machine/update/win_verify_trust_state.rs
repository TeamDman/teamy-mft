use std::ffi::c_void;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Foundation::HWND;
use windows::Win32::Security::WinTrust::WINTRUST_DATA;
use windows::Win32::Security::WinTrust::WTD_STATEACTION_CLOSE;
use windows::Win32::Security::WinTrust::WinVerifyTrust;
use windows::core::GUID;

/// RAII guard guaranteeing `WinVerifyTrust(..., WTD_STATEACTION_CLOSE)` runs after any
/// `WTD_STATEACTION_VERIFY` call, releasing `hWVTStateData` on every return or unwind path.
pub(super) struct WinVerifyTrustState<'a> {
    action: GUID,
    trust_data: &'a mut WINTRUST_DATA,
}

impl std::fmt::Debug for WinVerifyTrustState<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinVerifyTrustState")
            .field("state_data", &self.trust_data.hWVTStateData)
            .finish_non_exhaustive()
    }
}

impl<'a> WinVerifyTrustState<'a> {
    pub(super) fn new(action: GUID, trust_data: &'a mut WINTRUST_DATA) -> Self {
        Self { action, trust_data }
    }

    pub(super) fn state_data(&self) -> HANDLE {
        self.trust_data.hWVTStateData
    }
}

impl Drop for WinVerifyTrustState<'_> {
    fn drop(&mut self) {
        self.trust_data.dwStateAction = WTD_STATEACTION_CLOSE;
        // SAFETY: `self.action` and `self.trust_data` (along with the `WINTRUST_FILE_INFO`
        // and wide path that outlive `'a`) remain valid for closing `hWVTStateData`.
        let _ = unsafe {
            WinVerifyTrust(
                HWND::default(),
                &raw mut self.action,
                std::ptr::from_mut(self.trust_data).cast::<c_void>(),
            )
        };
    }
}
