use tracing::debug;
use tracing::instrument;
use windows::Win32::UI::WindowsAndMessaging::HICON;
use windows::Win32::UI::WindowsAndMessaging::IDI_APPLICATION;
use windows::Win32::UI::WindowsAndMessaging::LoadIconW;

#[instrument]
pub fn get_application_icon() -> eyre::Result<HICON> {
    debug!("Loading stock application icon");
    // SAFETY: `IDI_APPLICATION` is a predefined Win32 stock icon identifier, which
    // `LoadIconW` resolves from the system when `hInstance` is `None`.
    let icon = unsafe { LoadIconW(None, IDI_APPLICATION) };
    match icon {
        Ok(icon) => {
            debug!("Successfully loaded stock application icon");
            Ok(icon)
        }
        Err(e) => Err(eyre::eyre!("Failed to load stock application icon: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::get_application_icon;

    #[test]
    fn loads_system_stock_application_icon() -> eyre::Result<()> {
        let icon = get_application_icon()?;
        assert!(
            !icon.is_invalid(),
            "IDI_APPLICATION should resolve to a valid stock HICON"
        );
        Ok(())
    }
}
