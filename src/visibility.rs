use crate::model::Provider;
use crate::registry::{KEY_QUERY_VALUE, KEY_SET_VALUE, Key, REG_DWORD};

const SETTINGS_KEY: &str = "Software\\QuotaTray";
/// Bits of hidden providers, so providers added later start visible.
const VALUE_NAME: &str = "HiddenProviders";
/// Bits of visible providers, written before Antigravity was added.
const LEGACY_VALUE_NAME: &str = "VisibleProviders";
const LEGACY_PROVIDERS: u8 = 0b11;
const ALL_PROVIDERS: u8 = (1 << Provider::COUNT) - 1;

/// Returns the mask of visible providers; at least one is always visible.
pub fn load() -> u8 {
    let key = Key::open(SETTINGS_KEY, KEY_QUERY_VALUE);
    let read = |name: &str| {
        let mut data = [0u8; 4];
        match key.as_ref()?.query(name, &mut data) {
            Some((REG_DWORD, 4)) => Some(data[0]),
            _ => None,
        }
    };
    let hidden = read(VALUE_NAME)
        .or_else(|| {
            read(LEGACY_VALUE_NAME)
                .map(|visible| visible & LEGACY_PROVIDERS)
                .filter(|visible| *visible != 0)
                .map(|visible| !visible & LEGACY_PROVIDERS)
        })
        .unwrap_or(0);
    visible_mask(hidden)
}

fn visible_mask(hidden: u8) -> u8 {
    match !hidden & ALL_PROVIDERS {
        0 => ALL_PROVIDERS,
        visible => visible,
    }
}

pub fn save(mask: u8) -> Result<(), String> {
    let key = Key::create(SETTINGS_KEY, KEY_SET_VALUE)
        .ok_or_else(|| "Provider visibility settings could not be opened.".to_string())?;
    let value = u32::from(!mask & ALL_PROVIDERS).to_le_bytes();
    if key.set(VALUE_NAME, REG_DWORD, &value) {
        Ok(())
    } else {
        Err("Provider visibility settings could not be saved.".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_bits_map_to_visible_providers() {
        assert_eq!(visible_mask(0), ALL_PROVIDERS);
        assert_eq!(visible_mask(0b100), 0b011);
        assert_eq!(visible_mask(ALL_PROVIDERS), ALL_PROVIDERS);
    }
}
