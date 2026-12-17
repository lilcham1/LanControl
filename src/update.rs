//! Whether a newer LanControl is out.
//!
//! GitHub sends the address of the latest release on to the page of its tag,
//! `…/releases/tag/v1.5.0`. That forward is all that is read: one small
//! request, without an account and without anything about this PC but what
//! any request carries (its address and the program's name and version).

use std::fmt;
use windows::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_DISABLE_REDIRECTS, WINHTTP_FLAG_SECURE,
    WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_QUERY_LOCATION, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen,
    WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
};
use windows::core::{HSTRING, PCWSTR, w};

const HOST: PCWSTR = w!("github.com");
const LATEST: PCWSTR = w!("/lilcham1/LanControl/releases/latest");
/// Where people download it.
pub const RELEASES: &str = "https://github.com/lilcham1/LanControl/releases/latest";
/// Milliseconds for each step of the request.
const TIMEOUT: i32 = 15_000;

/// A version: 1.4.0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);

impl Version {
    /// "1.4.0", with or without a "v" before it.
    pub fn parse(text: &str) -> Option<Version> {
        let mut parts = text.trim().trim_start_matches('v').split('.').map(|n| n.parse().ok());
        let version = Version(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }

    /// This program's.
    pub fn current() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).expect("the version in Cargo.toml")
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// The version of the latest release, from where GitHub sends its address.
fn from_location(location: &str) -> Option<Version> {
    let (_, tag) = location.trim().rsplit_once("/releases/tag/")?;
    Version::parse(tag)
}

struct Handle(*mut core::ffi::c_void);

impl Handle {
    fn new(h: *mut core::ffi::c_void, what: &str) -> Result<Handle, String> {
        if h.is_null() { Err(format!("{what}: {}", windows::core::Error::from_thread())) } else { Ok(Handle(h)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: opened by WinHTTP, and closed only here.
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

/// The latest release's version. Blocks for up to about a minute.
pub fn latest() -> Result<Version, String> {
    let agent = HSTRING::from(format!("LanControl/{}", env!("CARGO_PKG_VERSION")));
    // SAFETY: the strings live through the calls; each handle is closed by
    // its guard, the request before the connection before the session.
    unsafe {
        let session =
            Handle::new(WinHttpOpen(&agent, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0), "open")?;
        WinHttpSetTimeouts(session.0, TIMEOUT, TIMEOUT, TIMEOUT, TIMEOUT).map_err(|e| e.to_string())?;
        let connection = Handle::new(WinHttpConnect(session.0, HOST, INTERNET_DEFAULT_HTTPS_PORT, 0), "connect")?;
        let request = Handle::new(
            WinHttpOpenRequest(connection.0, w!("HEAD"), LATEST, PCWSTR::null(), PCWSTR::null(), std::ptr::null(), WINHTTP_FLAG_SECURE),
            "request",
        )?;
        let no_redirects = WINHTTP_DISABLE_REDIRECTS.to_ne_bytes();
        set_option(request.0, WINHTTP_OPTION_DISABLE_FEATURE, &no_redirects)?;
        WinHttpSendRequest(request.0, None, None, 0, 0, 0).map_err(|e| format!("send: {e}"))?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).map_err(|e| format!("answer: {e}"))?;
        let mut buffer = [0u16; 512];
        let mut size = (buffer.len() * 2) as u32;
        let mut index = 0;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_LOCATION,
            PCWSTR::null(),
            Some(buffer.as_mut_ptr().cast()),
            &mut size,
            &mut index,
        )
        .map_err(|e| format!("no forward: {e}"))?;
        let location = String::from_utf16_lossy(&buffer[..size as usize / 2]);
        from_location(&location).ok_or_else(|| format!("unexpected forward: {location}"))
    }
}

/// `WinHttpSetOption` with a buffer, as the bindings want it.
unsafe fn set_option(h: *mut core::ffi::c_void, option: u32, value: &[u8]) -> Result<(), String> {
    // SAFETY: the caller's handle; the buffer lives through the call.
    unsafe { windows::Win32::Networking::WinHttp::WinHttpSetOption(Some(h.cast_const()), option, Some(value)) }
        .map_err(|e| format!("option: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_read_and_compared() {
        assert_eq!(Version::parse("v1.4.0"), Some(Version(1, 4, 0)));
        assert_eq!(Version::parse("1.10.2"), Some(Version(1, 10, 2)));
        for bad in ["", "v1.4", "1.4.0.1", "1.x.0", "v1.4.0-beta"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert!(Version(1, 10, 0) > Version(1, 9, 9) && Version(2, 0, 0) > Version(1, 99, 99));
        assert_eq!(Version(1, 5, 0).to_string(), "1.5.0");
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn the_forward_names_the_version() {
        let at = "https://github.com/lilcham1/LanControl/releases/tag/v1.5.0";
        assert_eq!(from_location(at), Some(Version(1, 5, 0)));
        assert_eq!(from_location("https://github.com/lilcham1/LanControl/releases"), None, "no release yet");
    }

    /// Asks GitHub; needs the internet.
    #[test]
    #[ignore = "uses the internet"]
    fn ask_github() {
        let latest = latest().unwrap();
        println!("latest: {latest}");
        assert!(latest >= Version(1, 4, 0));
    }
}
