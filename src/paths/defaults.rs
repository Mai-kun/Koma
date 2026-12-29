//! Windows Settings protocol activation. Only these two fixed URIs are accepted.
use windows::{
    Win32::{
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
            RegGetValueW,
        },
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    },
    core::{PCWSTR, w},
};

const GENERAL: &str = "ms-settings:defaultapps";
// Shell.cs registers this value name in HKCU. It contains only URI-unreserved characters.
const KOMA: &str = "ms-settings:defaultapps?registeredAppUser=org.koma.Koma";
const VERSION: PCWSTR = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");

fn value(root: HKEY, key: PCWSTR, name: PCWSTR) -> Option<String> {
    let mut buffer = [0u16; 1024];
    let mut size = std::mem::size_of_val(&buffer) as u32;
    // SAFETY: the keys and names are static NUL-terminated strings. The byte
    // count bounds the writable UTF-16 buffer. Oversized values fail closed.
    let result = unsafe {
        RegGetValueW(
            root,
            key,
            name,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if result.is_err() || !size.is_multiple_of(2) {
        return None;
    }
    let units = buffer.get(..size as usize / 2)?.strip_suffix(&[0])?;
    String::from_utf16(units).ok()
}

fn revision() -> u32 {
    let mut data = 0u32;
    let mut size = std::mem::size_of_val(&data) as u32;
    // SAFETY: only a REG_DWORD is accepted into this four-byte buffer.
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            VERSION,
            w!("UBR"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut data).cast()),
            Some(&mut size),
        )
    };
    if result.is_ok() && size == 4 { data } else { 0 }
}

fn supports_app_page(build: u32, revision: u32) -> bool {
    // Windows 11 23H2+, or 21H2/22H2 with the April 2023 cumulative update.
    build >= 22631 || (build == 22621 && revision >= 1555) || (build == 22000 && revision >= 1817)
}

pub(crate) fn build_number() -> Option<u32> {
    value(HKEY_LOCAL_MACHINE, VERSION, w!("CurrentBuildNumber"))?
        .parse()
        .ok()
}

fn registered_here() -> Option<bool> {
    let build = build_number()?;
    let exe = std::env::current_exe().ok()?;
    Some(
        supports_app_page(build, revision())
            && value(
                HKEY_CURRENT_USER,
                w!("Software\\RegisteredApplications"),
                w!("org.koma.Koma"),
            )?
            .eq_ignore_ascii_case(r"Software\org.koma.Koma\Capabilities")
            && value(
                HKEY_CURRENT_USER,
                w!("Software\\org.koma.Koma\\Capabilities"),
                w!("ApplicationName"),
            )? == "Koma"
            && value(
                HKEY_CURRENT_USER,
                w!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\org.koma.Koma"),
                w!("KomaOwner"),
            )?
            .eq_ignore_ascii_case(exe.to_str()?),
    )
}

fn launch(
    registered: bool,
    mut activate: impl FnMut(&str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if registered {
        match activate(KOMA) {
            Ok(()) => return Ok(()),
            Err(error) => tracing::warn!(%error, "Koma Default Apps page unavailable"),
        }
    }
    activate(GENERAL)
}

pub(crate) fn open() -> anyhow::Result<()> {
    launch(registered_here().unwrap_or(false), |uri| {
        let wide = windows::core::HSTRING::from(uri);
        // SAFETY: called from winit's OLE-initialized UI thread. Pass the
        // protocol as lpFile and no arguments, working directory or owner.
        let result = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                &wide,
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        }
        .0 as isize;
        if result <= 32 {
            let error = std::io::Error::last_os_error();
            anyhow::bail!("ShellExecuteW ({result}): {error}");
        }
        tracing::info!(uri, "Windows Settings activation requested");
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_page_requires_a_supported_windows_build() {
        for (build, revision) in [(19045, 6000), (22000, 1816), (22621, 1554)] {
            assert!(!supports_app_page(build, revision));
        }
        for (build, revision) in [(22000, 1817), (22621, 1555), (22631, 0), (26100, 0)] {
            assert!(supports_app_page(build, revision));
        }
    }

    #[test]
    fn defaults_targets_the_installed_app_and_falls_back_once() {
        for (registered, reject, expected) in [
            (true, false, vec![KOMA]),
            (false, false, vec![GENERAL]),
            (true, true, vec![KOMA, GENERAL]),
        ] {
            let mut attempts = Vec::new();
            launch(registered, |uri| {
                attempts.push(uri.to_owned());
                anyhow::ensure!(!reject || uri == GENERAL);
                Ok(())
            })
            .unwrap();
            assert_eq!(attempts, expected);
        }
        assert!(launch(false, |_| anyhow::bail!("blocked")).is_err());
    }
}
