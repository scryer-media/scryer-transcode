//! The languages the person set for their account, the one they like best
//! first, as tags such as `pt-BR`. Empty where the system does not say.

#[cfg(target_os = "macos")]
pub fn preferred() -> Vec<String> {
    objc2_foundation::NSLocale::preferredLanguages().iter().map(|tag| tag.to_string()).collect()
}

#[cfg(windows)]
pub fn preferred() -> Vec<String> {
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    let (mut count, mut size) = (0u32, 0u32);
    // SAFETY: with no buffer the call only says how many units it needs.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, std::ptr::null_mut(), &mut size) } == 0 {
        return Vec::new();
    }
    let mut names = vec![0u16; size as usize];
    // SAFETY: the buffer holds the `size` units it is said to.
    if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, names.as_mut_ptr(), &mut size) } == 0 {
        return Vec::new();
    }
    names.split(|unit| *unit == 0).filter(|tag| !tag.is_empty()).map(String::from_utf16_lossy).collect()
}

#[cfg(not(any(target_os = "macos", windows)))]
pub fn preferred() -> Vec<String> {
    Vec::new()
}
