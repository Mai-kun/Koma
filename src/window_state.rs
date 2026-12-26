//! Save normal client size in logical units and the desktop origin in physical
//! pixels. The compositor retains placement authority on Wayland.
use crate::MainWindow;
use serde::{Deserialize, Serialize};
use slint::ComponentHandle;
use slint::winit_030::{
    WinitWindowAccessor,
    winit::dpi::{PhysicalPosition, PhysicalSize},
};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Geometry {
    width: u32,
    height: u32,
    position: Option<(i32, i32)>,
    maximized: bool,
}

pub fn capture(ui: &MainWindow, previous: Option<Geometry>) -> Option<Geometry> {
    let mut result = previous;
    ui.window().with_winit_window(|window| {
        if window.fullscreen().is_some() || window.is_minimized() == Some(true) {
            return;
        }
        if window.is_maximized() {
            // A maximized client rectangle is not a useful normal size.
            result.get_or_insert_default().maximized = true;
            return;
        }
        let size = window.inner_size().to_logical::<u32>(window.scale_factor());
        if size.width > 0 && size.height > 0 {
            result = Some(Geometry {
                width: size.width,
                height: size.height,
                position: window.outer_position().ok().map(|p| (p.x, p.y)),
                maximized: false,
            });
        }
    });
    result
}

// Keep the full title bar reachable. Winit exposes monitor bounds rather
// than usable workspace, so leave room for decorations and desktop panels.
fn fit_axis(value: u32, minimum: u32, scale: f64, screen: u32, margin: u32) -> u32 {
    let available = screen.saturating_sub((f64::from(margin) * scale).round() as u32);
    ((f64::from(value.max(minimum)) * scale).round() as u32).min(available.max(1))
}

fn contains(origin: i32, coordinate: i32, screen: u32) -> bool {
    coordinate >= origin && coordinate.abs_diff(origin) < screen
}

fn constrain(origin: i32, coordinate: i32, screen: u32, client: u32, margin: u32) -> i32 {
    let travel = screen.saturating_sub(client).saturating_sub(margin);
    coordinate.min(origin.saturating_add_unsigned(travel))
}

pub fn restore(ui: &MainWindow, geometry: &Geometry) {
    ui.window().with_winit_window(|window| {
        if geometry.width != 0 && geometry.height != 0 {
            let saved = geometry
                .position
                .filter(|_| window.outer_position().is_ok());
            let target = saved.and_then(|(x, y)| {
                window.available_monitors().find(|monitor| {
                    let origin = monitor.position();
                    let size = monitor.size();
                    contains(origin.x, x, size.width) && contains(origin.y, y, size.height)
                })
            });
            let place = saved.filter(|_| target.is_some());
            if let Some(monitor) = target
                .or_else(|| window.current_monitor())
                .or_else(|| window.primary_monitor())
                .or_else(|| window.available_monitors().next())
            {
                let scale = monitor.scale_factor();
                let size = monitor.size();
                let width = fit_axis(geometry.width, 360, scale, size.width, 24);
                let height = fit_axis(geometry.height, 280, scale, size.height, 88);
                if let Some((x, y)) = place {
                    let origin = monitor.position();
                    window.set_outer_position(PhysicalPosition::new(
                        constrain(origin.x, x, size.width, width, (24.0 * scale) as u32),
                        constrain(origin.y, y, size.height, height, (88.0 * scale) as u32),
                    ));
                }
                let _ = window.request_inner_size(PhysicalSize::new(width, height));
            }
        }
        if geometry.maximized {
            window.set_maximized(true);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removed_screen_and_extreme_positions_are_rejected() {
        assert!(contains(-1920, -1800, 1920));
        assert!(!contains(0, -1800, 1920));
        assert!(!contains(-1920, 0, 1920));
        assert!(!contains(i32::MIN, i32::MAX, 1920));
        assert_eq!(constrain(-1920, -1, 1920, 800, 24), -824);
    }

    #[test]
    fn client_size_scales_and_fits_after_monitor_changes() {
        assert_eq!(fit_axis(800, 360, 1.5, 1920, 24), 1200);
        assert_eq!(fit_axis(u32::MAX, 360, 2.0, 1280, 24), 1232);
        assert_eq!(fit_axis(1, 360, 1.0, 1920, 24), 360);
        assert_eq!(fit_axis(720, 280, 2.0, 600, 88), 424);
    }
}
