//! Atomic persistence for desktop window bounds, dock layout ratios, zoom, theme,
//! and open session tabs.
//!
//! Writes always go through a sibling temporary file (`tempfile::NamedTempFile`)
//! followed by atomic rename (`persist`), so abrupt exits never leave truncated JSON.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::theme::{ThemeMode, MAX_ZOOM, MIN_ZOOM};

/// Default main workstation window width in logical points (`1440px`).
pub const DEFAULT_MAIN_WIDTH: f32 = 1440.0;

/// Default main workstation window height in logical points (`900px`).
pub const DEFAULT_MAIN_HEIGHT: f32 = 900.0;

/// Default tear-off window width in logical points (`980px`).
pub const DEFAULT_TEAROFF_WIDTH: f32 = 980.0;

/// Default tear-off window height in logical points (`720px`).
pub const DEFAULT_TEAROFF_HEIGHT: f32 = 720.0;

/// Minimum valid persisted window width in logical points (`320px`).
pub const MIN_WINDOW_WIDTH: f32 = 320.0;

/// Minimum valid persisted window height in logical points (`240px`).
pub const MIN_WINDOW_HEIGHT: f32 = 240.0;

/// Minimum valid persisted main workstation window width (`728px` Focus Frame floor).
pub const MIN_MAIN_WINDOW_WIDTH: f32 = 728.0;

/// Minimum valid persisted main workstation window height (`520px`).
pub const MIN_MAIN_WINDOW_HEIGHT: f32 = 520.0;

/// Maximum valid persisted window width or height (`16384px`, preventing corrupted huge bounds).
pub const MAX_WINDOW_DIMENSION_PX: f32 = 16_384.0;

/// Maximum valid persisted absolute window coordinate (`32768px`, allowing multi-monitor spans).
pub const MAX_WINDOW_COORD_PX: f32 = 32_768.0;

/// Leaves room for the workflow label and two Inbox columns on a laptop.
pub const DEFAULT_LEFT_DOCK_PX: f32 = 224.0;

/// Minimum left dock width in logical points (`200px`).
pub const MIN_LEFT_DOCK_PX: f32 = 200.0;

/// Maximum left dock width in logical points (`420px`).
pub const MAX_LEFT_DOCK_PX: f32 = 420.0;

/// Default right agent dock width in logical points (`384px`).
pub const DEFAULT_RIGHT_DOCK_PX: f32 = 384.0;

/// Minimum right agent dock width in logical points (`300px`).
pub const MIN_RIGHT_DOCK_PX: f32 = 300.0;

/// Maximum right agent dock width in logical points (`560px`).
pub const MAX_RIGHT_DOCK_PX: f32 = 560.0;

/// Default bottom embedded PTY terminal dock height in logical points (`220px`).
pub const DEFAULT_BOTTOM_DOCK_PX: f32 = 220.0;

/// Minimum bottom dock height in logical points (`120px`).
pub const MIN_BOTTOM_DOCK_PX: f32 = 120.0;

/// Maximum bottom dock height in logical points (`520px`).
pub const MAX_BOTTOM_DOCK_PX: f32 = 520.0;

/// Logical width threshold below which the workstation enters compact Focus Frame mode (`1024px`).
pub const FOCUS_FRAME_BREAKPOINT_PX: f32 = 1024.0;

/// Minimum horizontal overlap in logical pixels required for a persisted window to count as visible on a display (`80px`).
const MIN_VISIBLE_WINDOW_OVERLAP_X_PX: f32 = 80.0;

/// Minimum vertical overlap in logical pixels required for a persisted window titlebar to remain reachable (`40px`).
const MIN_VISIBLE_WINDOW_OVERLAP_Y_PX: f32 = 40.0;

/// Serializable bounds for one OS window.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowGeometry {
    #[serde(default)]
    pub x: Option<f32>,
    #[serde(default)]
    pub y: Option<f32>,
    #[serde(default = "default_main_width")]
    pub width: f32,
    #[serde(default = "default_main_height")]
    pub height: f32,
}

const fn default_main_width() -> f32 {
    DEFAULT_MAIN_WIDTH
}

const fn default_main_height() -> f32 {
    DEFAULT_MAIN_HEIGHT
}

impl Default for WindowGeometry {
    fn default() -> Self {
        Self {
            x: None,
            y: None,
            width: DEFAULT_MAIN_WIDTH,
            height: DEFAULT_MAIN_HEIGHT,
        }
    }
}

impl WindowGeometry {
    /// Default bounds used for newly opened tear-off windows (`980x720`).
    #[must_use]
    pub const fn default_tearoff() -> Self {
        Self {
            x: None,
            y: None,
            width: DEFAULT_TEAROFF_WIDTH,
            height: DEFAULT_TEAROFF_HEIGHT,
        }
    }

    /// Returns `true` when width, height, and optional origin coordinates are finite and usable.
    #[must_use]
    pub fn is_valid(self) -> bool {
        self.width.is_finite()
            && self.height.is_finite()
            && self.width >= MIN_WINDOW_WIDTH
            && self.width <= MAX_WINDOW_DIMENSION_PX
            && self.height >= MIN_WINDOW_HEIGHT
            && self.height <= MAX_WINDOW_DIMENSION_PX
            && self
                .x
                .is_none_or(|v| v.is_finite() && v.abs() <= MAX_WINDOW_COORD_PX)
            && self
                .y
                .is_none_or(|v| v.is_finite() && v.abs() <= MAX_WINDOW_COORD_PX)
    }

    /// Clamps finite window bounds to `[min_w..=MAX_WINDOW_DIMENSION_PX]` and
    /// `[min_h..=MAX_WINDOW_DIMENSION_PX]`, falling back to `default` when invalid.
    #[must_use]
    pub fn sanitized_with(self, min_w: f32, min_h: f32, fallback: Self) -> Self {
        if !self.is_valid() {
            return fallback;
        }
        Self {
            x: self
                .x
                .map(|v| v.clamp(-MAX_WINDOW_COORD_PX, MAX_WINDOW_COORD_PX)),
            y: self
                .y
                .map(|v| v.clamp(-MAX_WINDOW_COORD_PX, MAX_WINDOW_COORD_PX)),
            width: self.width.clamp(min_w, MAX_WINDOW_DIMENSION_PX),
            height: self.height.clamp(min_h, MAX_WINDOW_DIMENSION_PX),
        }
    }

    /// Validates persisted window bounds against connected monitor rectangles `(x, y, width, height)`.
    ///
    /// When the saved origin `(x, y)` no longer overlaps any connected display with enough
    /// titlebar/body area to interact with (for example after unplugging an external monitor),
    /// clears `x` and `y` to `None` so the caller opens the window centered on an active display.
    #[must_use]
    pub fn validated_for_displays(
        self,
        min_w: f32,
        min_h: f32,
        fallback: Self,
        displays: &[(f32, f32, f32, f32)],
    ) -> Self {
        let mut geom = self.sanitized_with(min_w, min_h, fallback);
        if displays.is_empty() {
            return geom;
        }
        let (Some(wx), Some(wy)) = (geom.x, geom.y) else {
            if let Some(&(_, _, dw, dh)) = displays.first() {
                if dw.is_finite() && dw >= min_w {
                    geom.width = geom.width.min(dw);
                }
                if dh.is_finite() && dh >= min_h {
                    geom.height = geom.height.min(dh);
                }
            }
            return geom;
        };

        let matching = displays.iter().copied().find(|&(dx, dy, dw, dh)| {
            if !(dx.is_finite() && dy.is_finite() && dw.is_finite() && dh.is_finite())
                || dw <= 0.0
                || dh <= 0.0
            {
                return false;
            }
            let clamped_w = if dw >= min_w {
                geom.width.min(dw)
            } else {
                geom.width
            };
            let clamped_h = if dh >= min_h {
                geom.height.min(dh)
            } else {
                geom.height
            };
            let overlap_x = (wx + clamped_w).min(dx + dw) - wx.max(dx);
            let overlap_y = (wy + clamped_h).min(dy + dh) - wy.max(dy);
            let titlebar_reachable = wy >= dy && wy <= (dy + dh - MIN_VISIBLE_WINDOW_OVERLAP_Y_PX);
            overlap_x >= MIN_VISIBLE_WINDOW_OVERLAP_X_PX
                && overlap_y >= MIN_VISIBLE_WINDOW_OVERLAP_Y_PX
                && titlebar_reachable
        });

        if let Some((_, _, dw, dh)) = matching {
            if dw >= min_w {
                geom.width = geom.width.min(dw);
            }
            if dh >= min_h {
                geom.height = geom.height.min(dh);
            }
            geom
        } else {
            geom.x = None;
            geom.y = None;
            if let Some(&(_, _, dw, dh)) = displays.first() {
                if dw.is_finite() && dw >= min_w {
                    geom.width = geom.width.min(dw);
                }
                if dh.is_finite() && dh >= min_h {
                    geom.height = geom.height.min(dh);
                }
            }
            geom
        }
    }
}

/// Complete persisted desktop workstation layout and window geometry state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedWorkspaceGeometry {
    #[serde(flatten)]
    pub main_window: WindowGeometry,
    #[serde(default = "WindowGeometry::default_tearoff")]
    pub tearoff_window: WindowGeometry,
    #[serde(default = "default_true")]
    pub left_dock_open: bool,
    #[serde(default = "default_left_dock")]
    pub left_dock_px: f32,
    #[serde(default)]
    pub right_dock_open: bool,
    #[serde(default = "default_right_dock")]
    pub right_dock_px: f32,
    #[serde(default)]
    pub bottom_dock_open: bool,
    #[serde(default = "default_bottom_dock")]
    pub bottom_dock_px: f32,
    #[serde(default = "default_zoom")]
    pub zoom: f32,
    #[serde(default)]
    pub theme_mode: ThemeMode,
    #[serde(default)]
    pub open_sessions: Vec<String>,
    #[serde(default)]
    pub active_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_project_root: Option<String>,
}

const fn default_true() -> bool {
    true
}

const fn default_left_dock() -> f32 {
    DEFAULT_LEFT_DOCK_PX
}

const fn default_right_dock() -> f32 {
    DEFAULT_RIGHT_DOCK_PX
}

const fn default_bottom_dock() -> f32 {
    DEFAULT_BOTTOM_DOCK_PX
}

const fn default_zoom() -> f32 {
    1.0
}

impl Default for PersistedWorkspaceGeometry {
    fn default() -> Self {
        Self {
            main_window: WindowGeometry::default(),
            tearoff_window: WindowGeometry::default_tearoff(),
            left_dock_open: true,
            left_dock_px: DEFAULT_LEFT_DOCK_PX,
            right_dock_open: false,
            right_dock_px: DEFAULT_RIGHT_DOCK_PX,
            bottom_dock_open: false,
            bottom_dock_px: DEFAULT_BOTTOM_DOCK_PX,
            zoom: 1.0,
            theme_mode: ThemeMode::System,
            open_sessions: Vec::new(),
            active_session: None,
            last_project_root: None,
        }
    }
}

impl PersistedWorkspaceGeometry {
    /// Clamps every persisted dimension and zoom into valid workstation ranges.
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.main_window = self.main_window.sanitized_with(
            MIN_MAIN_WINDOW_WIDTH,
            MIN_MAIN_WINDOW_HEIGHT,
            WindowGeometry::default(),
        );
        self.tearoff_window = self.tearoff_window.sanitized_with(
            MIN_WINDOW_WIDTH,
            MIN_WINDOW_HEIGHT,
            WindowGeometry::default_tearoff(),
        );
        self.left_dock_px = clamp_finite(
            self.left_dock_px,
            MIN_LEFT_DOCK_PX,
            MAX_LEFT_DOCK_PX,
            DEFAULT_LEFT_DOCK_PX,
        );
        self.right_dock_px = clamp_finite(
            self.right_dock_px,
            MIN_RIGHT_DOCK_PX,
            MAX_RIGHT_DOCK_PX,
            DEFAULT_RIGHT_DOCK_PX,
        );
        self.bottom_dock_px = clamp_finite(
            self.bottom_dock_px,
            MIN_BOTTOM_DOCK_PX,
            MAX_BOTTOM_DOCK_PX,
            DEFAULT_BOTTOM_DOCK_PX,
        );
        self.zoom = clamp_finite(self.zoom, MIN_ZOOM, MAX_ZOOM, 1.0);
        self
    }
}

fn clamp_finite(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        fallback
    }
}

/// Default path for persisting desktop window geometry and dock layout across launches.
#[must_use]
pub fn default_geometry_path() -> PathBuf {
    if let Ok(data_dir) = std::env::var("YUNTA_DATA_DIR") {
        if !data_dir.trim().is_empty() {
            return PathBuf::from(data_dir).join("desktop-geometry.json");
        }
    }
    if let Some(dirs) = directories::BaseDirs::new() {
        return dirs.home_dir().join(".yunta").join("desktop-geometry.json");
    }
    std::env::temp_dir().join("yunta-desktop-geometry.json")
}

/// Loads persisted workstation geometry from `path`, falling back to defaults when missing,
/// unreadable, or malformed.
#[must_use]
pub fn load_workspace_geometry(path: &Path) -> PersistedWorkspaceGeometry {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<PersistedWorkspaceGeometry>(&raw).ok())
        .map(PersistedWorkspaceGeometry::sanitized)
        .unwrap_or_default()
}

/// Atomically persists workstation geometry to `path` via a sibling `NamedTempFile`.
pub fn save_workspace_geometry(
    path: &Path,
    geometry: &PersistedWorkspaceGeometry,
) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let sanitized = geometry.clone().sanitized();
    let payload = serde_json::to_string_pretty(&sanitized)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(payload.as_bytes())?;
    tmp.flush()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_geometry_persists_atomically_and_sanitizes_invalid_bounds() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = dir.path().join("nested").join("desktop-geometry.json");
        let custom = PersistedWorkspaceGeometry {
            main_window: WindowGeometry {
                x: Some(120.0),
                y: Some(80.0),
                width: 1600.0,
                height: 960.0,
            },
            tearoff_window: WindowGeometry {
                x: Some(1800.0),
                y: Some(120.0),
                width: 1020.0,
                height: 760.0,
            },
            left_dock_open: true,
            left_dock_px: 288.0,
            right_dock_open: false,
            right_dock_px: 420.0,
            bottom_dock_open: true,
            bottom_dock_px: 260.0,
            zoom: 1.1,
            theme_mode: ThemeMode::HighContrastDark,
            open_sessions: vec!["01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string()],
            active_session: Some("01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string()),
            last_project_root: Some("/tmp/repo-a".to_string()),
        };
        save_workspace_geometry(&path, &custom).expect("save geometry");
        let loaded = load_workspace_geometry(&path);
        assert_eq!(loaded, custom);

        let bad_path = dir.path().join("bad.json");
        std::fs::write(
            &bad_path,
            r#"{"width": 0.0, "height": -50.0, "left_dock_px": 9999.0, "zoom": 99.0}"#,
        )
        .expect("write bad json");
        let fallback = load_workspace_geometry(&bad_path);
        assert_eq!(fallback.main_window, WindowGeometry::default());
        assert_eq!(fallback.left_dock_px, MAX_LEFT_DOCK_PX);
        assert_eq!(fallback.zoom, MAX_ZOOM);
    }

    #[test]
    fn partial_window_geometry_deserializes_with_defaults_and_validates_monitor_bounds() {
        let partial: WindowGeometry =
            serde_json::from_str(r#"{"x": 100.0}"#).expect("partial window geometry");
        assert_eq!(partial.width, DEFAULT_MAIN_WIDTH);
        assert_eq!(partial.height, DEFAULT_MAIN_HEIGHT);
        assert_eq!(partial.x, Some(100.0));
        assert_eq!(partial.y, None);

        let displays = [(0.0, 0.0, 1920.0, 1080.0)];

        // On-screen window stays intact.
        let visible = WindowGeometry {
            x: Some(120.0),
            y: Some(80.0),
            width: 1200.0,
            height: 800.0,
        };
        assert_eq!(
            visible.validated_for_displays(
                MIN_MAIN_WINDOW_WIDTH,
                MIN_MAIN_WINDOW_HEIGHT,
                WindowGeometry::default(),
                &displays,
            ),
            visible
        );

        // Window on an unplugged secondary monitor resets coordinates to None so GPUI centers it.
        let offscreen = WindowGeometry {
            x: Some(3200.0),
            y: Some(200.0),
            width: 1440.0,
            height: 900.0,
        };
        let reset = offscreen.validated_for_displays(
            MIN_MAIN_WINDOW_WIDTH,
            MIN_MAIN_WINDOW_HEIGHT,
            WindowGeometry::default(),
            &displays,
        );
        assert_eq!(reset.x, None);
        assert_eq!(reset.y, None);
        assert_eq!(reset.width, 1440.0);
        assert_eq!(reset.height, 900.0);

        // Oversized window clamps to the display dimensions.
        let oversized = WindowGeometry {
            x: Some(10.0),
            y: Some(10.0),
            width: 2600.0,
            height: 1600.0,
        };
        let clamped = oversized.validated_for_displays(
            MIN_MAIN_WINDOW_WIDTH,
            MIN_MAIN_WINDOW_HEIGHT,
            WindowGeometry::default(),
            &displays,
        );
        assert_eq!(clamped.width, 1920.0);
        assert_eq!(clamped.height, 1080.0);

        // Wide negative-origin window that would vanish off-screen AFTER clamping width must recenter.
        let wide_negative = WindowGeometry {
            x: Some(-2000.0),
            y: Some(20.0),
            width: 3000.0,
            height: 900.0,
        };
        let recentered = wide_negative.validated_for_displays(
            MIN_MAIN_WINDOW_WIDTH,
            MIN_MAIN_WINDOW_HEIGHT,
            WindowGeometry::default(),
            &[(0.0, 0.0, 1440.0, 900.0)],
        );
        assert_eq!(recentered.x, None);
        assert_eq!(recentered.y, None);
        assert_eq!(recentered.width, 1440.0);
    }
}
