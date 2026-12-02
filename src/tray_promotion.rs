//! Windows 11 "Other system tray icons" visibility for this executable.
//!
//! Explorer keeps one undocumented `NotifyIconSettings\<id>` subkey per tray
//! icon it has seen, keyed by `ExecutablePath`; `IsPromoted = 1` shows the icon
//! on the taskbar. The key is absent on Windows 10, so every function here
//! treats missing data as "not available" rather than an error.

use std::os::windows::ffi::OsStrExt;

use crate::registry::{KEY_ENUMERATE_SUB_KEYS, KEY_QUERY_VALUE, KEY_SET_VALUE, Key, REG_DWORD};

const NOTIFY_ICON_SETTINGS: &str = "Control Panel\\NotifyIconSettings";
const CSTR_EQUAL: i32 = 2;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CompareStringOrdinal(
        left: *const u16,
        left_len: i32,
        right: *const u16,
        right_len: i32,
        ignore_case: i32,
    ) -> i32;
}

/// Whether all of this exe's tray icons are shown, or `None` when Explorer
/// has no entry for this exe.
pub fn is_promoted() -> Option<bool> {
    combined(matching_keys(KEY_QUERY_VALUE).iter().map(promoted))
}

/// Shows or hides every tray icon Explorer recorded for this exe. Does
/// nothing when there is no entry.
pub fn set_promoted(promoted: bool) {
    let data = u32::from(promoted).to_le_bytes();
    for key in matching_keys(KEY_QUERY_VALUE | KEY_SET_VALUE) {
        key.set("IsPromoted", REG_DWORD, &data);
    }
}

fn matching_keys(access: u32) -> Vec<Key> {
    let Ok(executable) = std::env::current_exe() else {
        return Vec::new();
    };
    let executable = executable.as_os_str().encode_wide().collect::<Vec<_>>();
    let Some(root) = Key::open(NOTIFY_ICON_SETTINGS, KEY_ENUMERATE_SUB_KEYS) else {
        return Vec::new();
    };
    root.subkeys()
        .into_iter()
        .filter_map(|name| Key::open(&format!("{NOTIFY_ICON_SETTINGS}\\{name}"), access))
        .filter(|key| {
            key.query_wide("ExecutablePath")
                .is_some_and(|path| same_path(&path, &executable))
        })
        .collect()
}

fn promoted(key: &Key) -> bool {
    let mut data = [0u8; 4];
    matches!(
        key.query("IsPromoted", &mut data),
        Some((REG_DWORD, 4)) if u32::from_le_bytes(data) == 1
    )
}

/// Compares like the file system does: ordinal, ignoring case across Unicode.
fn same_path(left: &[u16], right: &[u16]) -> bool {
    let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
    else {
        return false;
    };
    let result =
        unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) };
    result == CSTR_EQUAL
}

fn combined(mut values: impl Iterator<Item = bool>) -> Option<bool> {
    let first = values.next()?;
    Some(values.fold(first, |all, value| all && value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_needs_every_icon_promoted() {
        assert_eq!(combined([].into_iter()), None);
        assert_eq!(combined([true, true].into_iter()), Some(true));
        assert_eq!(combined([true, false].into_iter()), Some(false));
    }

    fn same(left: &str, right: &str) -> bool {
        same_path(
            &left.encode_utf16().collect::<Vec<_>>(),
            &right.encode_utf16().collect::<Vec<_>>(),
        )
    }

    #[test]
    fn paths_compare_case_insensitively() {
        assert!(same(
            "C:\\Tools\\Quota-Tray.exe",
            "c:\\tools\\quota-tray.exe"
        ));
        assert!(same(
            "C:\\Élodie\\quota-tray.exe",
            "c:\\élodie\\quota-tray.exe"
        ));
        assert!(!same(
            "C:\\Tools\\quota-tray.exe",
            "C:\\Other\\quota-tray.exe"
        ));
    }

    #[test]
    fn unpaired_surrogates_stay_distinct() {
        let path = |unit: u16| [b'C' as u16, unit, b'.' as u16];
        assert!(!same_path(&path(0xD800), &path(0xD801)));
    }
}
