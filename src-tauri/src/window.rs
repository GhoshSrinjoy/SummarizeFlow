//! One window that is either a small bubble or the chat panel growing out of it.

use crate::store::Store;
use std::sync::Mutex;
use tauri::{LogicalSize, PhysicalPosition, PhysicalRect, WebviewWindow};

/// Both sizes include the transparent margin that the shadow is drawn in.
const BUBBLE: LogicalSize<f64> = LogicalSize::new(76.0, 76.0);
const PANEL: LogicalSize<f64> = LogicalSize::new(424.0, 644.0);
const EDGE: i32 = 12;

#[derive(Default)]
pub struct Place(Mutex<Option<Opened>>);

/// Where the panel was put and what it grew from, so closing can go back there.
#[derive(Clone, Copy)]
struct Opened {
    bubble: (i32, i32),
    panel: (i32, i32),
    right: bool,
    bottom: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Area {
    fn of(rect: &PhysicalRect<i32, u32>) -> Self {
        Self { x: rect.position.x, y: rect.position.y, w: rect.size.width as i32, h: rect.size.height as i32 }
    }
    fn holds(&self, x: i32, y: i32) -> bool {
        (self.x..self.x + self.w).contains(&x) && (self.y..self.y + self.h).contains(&y)
    }
    fn fit(&self, (x, y): (i32, i32), w: i32, h: i32) -> (i32, i32) {
        (x.min(self.x + self.w - w).max(self.x), y.min(self.y + self.h - h).max(self.y))
    }
}

fn pixels(size: LogicalSize<f64>, scale: f64) -> (i32, i32) {
    ((size.width * scale).round() as i32, (size.height * scale).round() as i32)
}

/// Puts the panel over the bubble, growing toward the middle of the screen.
fn open_at(bubble: (i32, i32), b: (i32, i32), p: (i32, i32), screen: Area) -> Opened {
    let right = bubble.0 + b.0 / 2 > screen.x + screen.w / 2;
    let bottom = bubble.1 + b.1 / 2 > screen.y + screen.h / 2;
    let x = if right { bubble.0 + b.0 - p.0 } else { bubble.0 };
    let y = if bottom { bubble.1 + b.1 - p.1 } else { bubble.1 };
    Opened { bubble, panel: screen.fit((x, y), p.0, p.1), right, bottom }
}

/// Back to where the bubble was, or to the matching corner if the panel was moved.
fn close_at(opened: Opened, panel: (i32, i32), b: (i32, i32), p: (i32, i32), screen: Area) -> (i32, i32) {
    if panel == opened.panel {
        return opened.bubble;
    }
    let x = if opened.right { panel.0 + p.0 - b.0 } else { panel.0 };
    let y = if opened.bottom { panel.1 + p.1 - b.1 } else { panel.1 };
    screen.fit((x, y), b.0, b.1)
}

fn screen_at(window: &WebviewWindow, x: i32, y: i32) -> Option<(Area, f64)> {
    let monitors = window.available_monitors().ok()?;
    monitors
        .iter()
        .find(|m| Area { x: m.position().x, y: m.position().y, w: m.size().width as i32, h: m.size().height as i32 }.holds(x, y))
        .map(|m| (Area::of(m.work_area()), m.scale_factor()))
}

fn resize(window: &WebviewWindow, at: (i32, i32), size: LogicalSize<f64>) {
    // GTK ignores a new size for a window that can't be resized.
    #[cfg(target_os = "linux")]
    let _ = window.set_resizable(true);
    let _ = window.set_position(PhysicalPosition::new(at.0, at.1));
    let _ = window.set_size(size);
    // Crossing to a screen with another scale can shift a window; put it where it belongs.
    let _ = window.set_position(PhysicalPosition::new(at.0, at.1));
    #[cfg(target_os = "linux")]
    let _ = window.set_resizable(false);
}

impl Place {
    /// Shows the bubble where it was left, or in the bottom right corner the first time and
    /// whenever that screen is gone.
    pub fn restore(&self, window: &WebviewWindow, store: &Store) {
        let saved = store.settings().bubble.filter(|&(x, y)| screen_at(window, x + 20, y + 20).is_some());
        let at = saved.or_else(|| {
            let monitor = window.primary_monitor().ok()??;
            let screen = Area::of(monitor.work_area());
            let (w, h) = pixels(BUBBLE, monitor.scale_factor());
            Some((screen.x + screen.w - w - EDGE, screen.y + screen.h - h - EDGE))
        });
        if let Some(at) = at {
            resize(window, at, BUBBLE);
        }
        let _ = window.show();
    }

    pub fn set(&self, window: &WebviewWindow, store: &Store, open: bool) {
        let mut opened = self.0.lock().unwrap();
        let Ok(at) = window.outer_position().map(|p| (p.x, p.y)) else { return };
        if open == opened.is_some() {
            return;
        }
        // The middle of the bubble, or of the panel, decides which screen it is on.
        let half = window.outer_size().map_or((0, 0), |s| (s.width as i32 / 2, s.height as i32 / 2));
        let Some((screen, scale)) = screen_at(window, at.0 + half.0, at.1 + half.1) else {
            let _ = window.set_size(if open { PANEL } else { BUBBLE });
            return;
        };
        let (b, p) = (pixels(BUBBLE, scale), pixels(PANEL, scale));
        match opened.take() {
            None => {
                let new = open_at(at, b, p, screen);
                resize(window, new.panel, PANEL);
                *opened = Some(new);
                let _ = window.set_focus();
                store.update_settings(|s| s.bubble = Some(at));
            }
            Some(old) => {
                let to = close_at(old, at, b, p, screen);
                resize(window, to, BUBBLE);
                store.update_settings(|s| s.bubble = Some(to));
            }
        }
    }

    /// Remembers a bubble that was dragged and then left alone.
    pub fn save(&self, window: &WebviewWindow, store: &Store) {
        if self.0.lock().unwrap().is_none() {
            if let Ok(p) = window.outer_position() {
                store.update_settings(|s| s.bubble = Some((p.x, p.y)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Area = Area { x: 0, y: 0, w: 1920, h: 1040 };
    const B: (i32, i32) = (76, 76);
    const P: (i32, i32) = (424, 644);

    #[test]
    fn opens_inward_from_every_corner_and_comes_back() {
        for (bubble, panel) in [
            ((1832, 952), (1484, 384)),
            ((12, 12), (12, 12)),
            ((12, 952), (12, 384)),
            ((1832, 12), (1484, 12)),
            ((1900, 1030), (1496, 396)),
        ] {
            let opened = open_at(bubble, B, P, SCREEN);
            assert_eq!(opened.panel, panel);
            assert_eq!(close_at(opened, opened.panel, B, P, SCREEN), bubble);
        }
    }

    #[test]
    fn a_moved_panel_leaves_the_bubble_at_its_corner() {
        let opened = open_at((1832, 952), B, P, SCREEN);
        assert_eq!(close_at(opened, (700, 200), B, P, SCREEN), (1048, 768));
    }

    #[test]
    fn a_screen_to_the_left_has_negative_coordinates() {
        let left = Area { x: -1920, y: 0, w: 1920, h: 1040 };
        assert_eq!(open_at((-100, 500), B, P, left).panel, (-448, 0));
    }
}
