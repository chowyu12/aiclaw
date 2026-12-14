use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tauri::{LogicalSize, PhysicalPosition, PhysicalSize, WebviewWindow};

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
    fn normal_width(&self) -> Option<f64> {
        self.restore
            .lock()
            .ok()?
            .as_ref()
            .map(|bounds| bounds.width)
    }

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

#[derive(Clone, Copy, Deserialize, Serialize)]
struct WindowSize {
    width: f64,
    height: f64,
}

impl WindowSize {
    fn load(path: &Path) -> Option<Self> {
        let data = std::fs::read(path).ok()?;
        let size: Self = serde_json::from_slice(&data).ok()?;
        size.valid().then_some(size)
    }

    fn valid(self) -> bool {
        self.width.is_finite() && self.width > 0.0 && self.height.is_finite() && self.height > 0.0
    }
}

#[derive(Default)]
struct PendingSize {
    size: Option<WindowSize>,
    write: Option<tauri::async_runtime::JoinHandle<()>>,
}

pub(crate) struct WindowSizeStore {
    path: PathBuf,
    pending: Arc<Mutex<PendingSize>>,
}

impl WindowSizeStore {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            pending: Arc::default(),
        }
    }

    pub(crate) fn restore(&self, window: &WebviewWindow) -> tauri::Result<()> {
        let Some(size) = WindowSize::load(&self.path) else {
            return Ok(());
        };
        let mut size = LogicalSize::new(size.width, size.height);
        if let Some(monitor) = window.current_monitor()?.or(window.primary_monitor()?) {
            let area = monitor.work_area().size;
            let inner = window.inner_size()?;
            let outer = window.outer_size()?;
            let available = PhysicalSize::new(
                area.width
                    .saturating_sub(outer.width.saturating_sub(inner.width))
                    .max(1),
                area.height
                    .saturating_sub(outer.height.saturating_sub(inner.height))
                    .max(1),
            )
            .to_logical::<f64>(monitor.scale_factor());
            size.width = size.width.min(available.width);
            size.height = size.height.min(available.height);
        }
        window.set_size(size)
    }

    pub(crate) fn resized(
        &self,
        window: &WebviewWindow,
        physical: PhysicalSize<u32>,
        preview: &PreviewLayout,
    ) -> tauri::Result<()> {
        if window.is_maximized()? || window.is_fullscreen()? || window.is_minimized()? {
            return Ok(());
        }
        let logical = physical.to_logical::<f64>(window.scale_factor()?);
        let size = WindowSize {
            width: preview.normal_width().unwrap_or(logical.width),
            height: logical.height,
        };
        if size.valid()
            && let Ok(mut pending) = self.pending.lock()
        {
            if let Some(write) = pending.write.take() {
                write.abort();
            }
            pending.size = Some(size);
            let path = self.path.clone();
            let state = self.pending.clone();
            pending.write = Some(tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_millis(250)).await;
                flush_size(&path, &state);
            }));
        }
        Ok(())
    }

    pub(crate) fn flush(&self) {
        flush_size(&self.path, &self.pending);
    }
}

fn flush_size(path: &Path, pending: &Mutex<PendingSize>) {
    let Ok(mut pending) = pending.lock() else {
        return;
    };
    if let Some(size) = pending.size {
        let save = || -> Result<(), Box<dyn std::error::Error>> {
            let parent = path.parent().ok_or("Window size path has no parent")?;
            std::fs::create_dir_all(parent)?;
            let mut temp = tempfile::NamedTempFile::new_in(parent)?;
            serde_json::to_writer(&mut temp, &size)?;
            temp.persist(path)?;
            Ok(())
        };
        match save() {
            Ok(()) => pending.size = None,
            Err(error) => eprintln!("Could not save window size: {error}"),
        }
    }
}

fn fit_x(desired: i32, left: i32, available: u32, width: u32) -> i32 {
    let right = left.saturating_add(available.saturating_sub(width) as i32);
    desired.clamp(left, right)
}

#[cfg(test)]
mod tests {
    use super::{WindowSize, WindowSizeStore, fit_x};

    #[test]
    fn widened_window_stays_inside_current_work_area() {
        assert_eq!(fit_x(850, 0, 1440, 1300), 140);
        assert_eq!(fit_x(-400, -1600, 1600, 1250), -1250);
        assert_eq!(fit_x(-900, -1600, 1600, 620), -900);
        assert_eq!(fit_x(-800, -600, 600, 900), -600);
    }

    #[test]
    fn restores_the_last_positive_size_after_flushing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("aiclaw").join("window-size.json");
        assert!(WindowSize::load(&path).is_none());

        let store = WindowSizeStore::new(path.clone());
        store.pending.lock().unwrap().size = Some(WindowSize {
            width: 1030.5,
            height: 720.0,
        });
        store.flush();
        let restored = WindowSize::load(&path).unwrap();
        assert_eq!((restored.width, restored.height), (1030.5, 720.0));

        std::fs::write(&path, r#"{"width":0,"height":720}"#).unwrap();
        assert!(WindowSize::load(&path).is_none());
    }
}
