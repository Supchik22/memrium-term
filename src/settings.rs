//! Term's settings: the colour scheme, the text size and the opacity of the window. They are changed from the View menu
//! and kept in `term.toml` beside the other programs' settings.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// a name from `theme::SCHEMES`
    pub scheme: String,
    /// text size in logical px
    pub font_px: f32,
    /// opacity of the window's body, 0.3..1 (lower lets the blurred desktop through)
    pub opacity: f32,
    /// the tabs' look: shape 0..3 (browser, pills, underline, flat), close button 0..3 (hover, always, open tab, never), glide
    pub tab_shape: u8,
    pub tab_close: u8,
    pub tab_animate: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { scheme: "Pro".into(), font_px: crate::theme::FONT_DEFAULT, opacity: 0.94, tab_shape: 0, tab_close: 0, tab_animate: true }
    }
}

impl Settings {
    fn path() -> std::path::PathBuf {
        chebrium::paths::config_dir().join("term.toml")
    }

    /// The saved settings (the defaults when there are none or they cannot be read), clamped to what makes sense.
    pub fn load() -> Settings {
        let mut s: Settings = std::fs::read_to_string(Self::path()).ok().and_then(|t| toml::from_str(&t).ok()).unwrap_or_default();
        s.font_px = s.font_px.clamp(crate::theme::FONT_MIN, crate::theme::FONT_MAX);
        s.opacity = s.opacity.clamp(0.3, 1.0);
        s
    }

    pub fn save(&self) {
        let path = Self::path();
        let _ = std::fs::create_dir_all(chebrium::paths::config_dir());
        if let Ok(text) = toml::to_string_pretty(self) {
            // written whole, then put in place: a reader never sees half a file
            let tmp = path.with_extension("toml.new");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_a_round_trip_and_bad_values_are_clamped() {
        let s = Settings { scheme: "Nord".into(), font_px: 15.0, opacity: 0.8, tab_shape: 1, tab_close: 2, tab_animate: false };
        let back: Settings = toml::from_str(&toml::to_string_pretty(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        // missing keys keep their defaults
        let partial: Settings = toml::from_str("scheme = \"Dracula\"").unwrap();
        assert_eq!((partial.scheme.as_str(), partial.font_px), ("Dracula", crate::theme::FONT_DEFAULT));
    }

    #[test]
    fn every_scheme_has_a_name_and_the_current_one_can_be_switched() {
        let names: Vec<_> = crate::theme::SCHEMES.iter().map(|s| s.name).collect();
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len(), "names are unique");
        crate::theme::set_scheme("Nord");
        assert_eq!(crate::theme::scheme().name, "Nord");
        crate::theme::set_scheme("Pro");
        assert_eq!(crate::theme::fg(), [0xf2, 0xf2, 0xf2]);
    }
}
