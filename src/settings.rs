//! The dock's own preferences, kept in `state/settings.txt` as `key=value` lines:
//! auto-hide, the size lock and the icon size (set by dragging the dock's top edge).

pub const ICON_DEFAULT: f32 = 40.0;
pub const ICON_MIN: f32 = 32.0;
pub const ICON_MAX: f32 = 72.0;

#[derive(Clone, Debug)]
pub struct Settings {
    pub autohide: bool,
    pub locked: bool,
    /// App icon size in logical pixels.
    pub icon: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { autohide: false, locked: false, icon: ICON_DEFAULT }
    }
}

fn path() -> std::path::PathBuf {
    crate::util::state_dir().join("settings.txt")
}

impl Settings {
    pub fn load() -> Self {
        let mut s = Settings::default();
        let Ok(text) = std::fs::read_to_string(path()) else { return s };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            match k {
                "autohide" => s.autohide = v == "1",
                "locked" => s.locked = v == "1",
                "icon" => {
                    if let Ok(n) = v.parse::<f32>() {
                        s.icon = n.clamp(ICON_MIN, ICON_MAX).round();
                    }
                }
                _ => {}
            }
        }
        s
    }

    pub fn save(&self) {
        let text = format!("autohide={}\nlocked={}\nicon={}\n", self.autohide as u8, self.locked as u8, self.icon);
        if let Err(e) = std::fs::write(path(), text) {
            crate::log!("settings: could not save: {e}");
        }
    }
}
