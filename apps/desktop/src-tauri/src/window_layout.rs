use std::sync::Mutex;

use tauri::{PhysicalPosition, PhysicalSize, WebviewWindow};

const PREVIEW_WIDTH: f64 = 730.0;

struct RestoreBounds {
    width: f64,
    x: Option<i32>,
    monitor_x: i32,
}

#[derive(Default)]
pub(crate) struct PreviewLayout {
    restore: Mutex<Option<RestoreBounds>>,
}

impl PreviewLayout {
    pub(crate) fn set_open(&self, window: &WebviewWindow, open: bool) -> tauri::Result<()> {
        let Ok(mut restore) = self.restore.lock() else {
            return Ok(());
        };
        if open == restore.is_some() {
            return Ok(());
        }
        if window.is_maximized()? || window.is_fullscreen()? {
            *restore = None;
            return Ok(());
        }
        let Some(monitor) = window.current_monitor()? else {
            return Ok(());
        };
        let area = monitor.work_area();
        let scale = monitor.scale_factor();
        let inner = window.inner_size()?;
        let outer = window.outer_size()?;
        let position = window.outer_position().ok();
        let frame = outer.width.saturating_sub(inner.width);
        let original_width = f64::from(inner.width) / scale;
        let desired_width = restore
            .as_ref()
            .map_or(original_width + PREVIEW_WIDTH, |bounds| bounds.width);
        let width =
            ((desired_width * scale).round() as u32).min(area.size.width.saturating_sub(frame));
        if width == 0 || (open && width <= inner.width) {
            return Ok(());
        }
        window.set_size(PhysicalSize::new(width, inner.height))?;
        if let Some(position) = position {
            let desired_x = restore
                .as_ref()
                .filter(|bounds| bounds.monitor_x == area.position.x)
                .and_then(|bounds| bounds.x)
                .unwrap_or(position.x);
            let x = fit_x(desired_x, area.position.x, area.size.width, width + frame);
            if x != position.x {
                // Wayland may leave placement to the compositor.
                let _ = window.set_position(PhysicalPosition::new(x, position.y));
            }
        }
        *restore = open.then_some(RestoreBounds {
            width: original_width,
            x: position.map(|position| position.x),
            monitor_x: area.position.x,
        });
        Ok(())
    }
}

fn fit_x(desired: i32, left: i32, available: u32, width: u32) -> i32 {
    let right = left.saturating_add(available.saturating_sub(width) as i32);
    desired.clamp(left, right)
}

#[cfg(test)]
mod tests {
    use super::fit_x;

    #[test]
    fn widened_window_stays_inside_current_work_area() {
        assert_eq!(fit_x(850, 0, 1440, 1300), 140);
        assert_eq!(fit_x(-400, -1600, 1600, 1250), -1250);
        assert_eq!(fit_x(-900, -1600, 1600, 620), -900);
        assert_eq!(fit_x(-800, -600, 600, 900), -600);
    }
}
