use crate::workers::SortColumn;
use directories::ProjectDirs;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq)]
pub struct UserPrefs {
    pub preview_visible: bool,
    pub sort_col: SortColumn,
    pub sort_asc: bool,
    pub window_width: f32,
    pub window_height: f32,
}

impl Default for UserPrefs {
    fn default() -> Self {
        Self {
            preview_visible: true,
            sort_col: SortColumn::Name,
            sort_asc: true,
            window_width: 1280.0,
            window_height: 820.0,
        }
    }
}

fn prefs_path() -> Option<PathBuf> {
    ProjectDirs::from("com", "HyperExplorer", "HyperExplorer")
        .map(|d| d.config_dir().join("prefs.ini"))
}

impl UserPrefs {
    pub fn load() -> Self {
        let Some(path) = prefs_path() else {
            return Self::default();
        };
        let Ok(content) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        Self::parse(&content)
    }

    pub fn save(&self) {
        let Some(path) = prefs_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, self.serialize());
    }

    pub fn serialize(&self) -> String {
        let col = match self.sort_col {
            SortColumn::Name => "name",
            SortColumn::Path => "path",
            SortColumn::Size => "size",
            SortColumn::Modified => "modified",
        };
        format!(
            "preview_visible={}\nsort_col={col}\nsort_asc={}\nwindow_width={:.0}\nwindow_height={:.0}\n",
            self.preview_visible, self.sort_asc, self.window_width, self.window_height
        )
    }

    pub fn parse(raw: &str) -> Self {
        let mut p = Self::default();
        for line in raw.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim();
            match k.trim() {
                "preview_visible" => {
                    if let Ok(b) = v.parse::<bool>() {
                        p.preview_visible = b;
                    }
                }
                "sort_col" => {
                    p.sort_col = match v {
                        "path" => SortColumn::Path,
                        "size" => SortColumn::Size,
                        "modified" => SortColumn::Modified,
                        _ => SortColumn::Name,
                    };
                }
                "sort_asc" => {
                    if let Ok(b) = v.parse::<bool>() {
                        p.sort_asc = b;
                    }
                }
                "window_width" => {
                    if let Ok(w) = v.parse::<f32>() {
                        if w.is_finite() && (600.0..=7680.0).contains(&w) {
                            p.window_width = w;
                        }
                    }
                }
                "window_height" => {
                    if let Ok(h) = v.parse::<f32>() {
                        if h.is_finite() && (380.0..=4320.0).contains(&h) {
                            p.window_height = h;
                        }
                    }
                }
                _ => {}
            }
        }
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_user_prefs_roundtrip_and_invalid_bounds() {
        let prefs = UserPrefs {
            preview_visible: false,
            sort_col: SortColumn::Size,
            sort_asc: false,
            window_width: 1440.0,
            window_height: 900.0,
        };
        let encoded = prefs.serialize();
        assert_eq!(UserPrefs::parse(&encoded), prefs);

        // Out-of-bounds / garbage values fall back cleanly to defaults
        let broken = UserPrefs::parse("window_width=NaN\nwindow_height=-50\nsort_col=bogus\n");
        assert_eq!(broken.window_width, 1280.0);
        assert_eq!(broken.window_height, 820.0);
        assert_eq!(broken.sort_col, SortColumn::Name);
    }
}
