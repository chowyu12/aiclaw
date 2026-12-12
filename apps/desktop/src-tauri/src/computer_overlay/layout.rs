use aiclaw_app_server::computer::WindowFrame;

pub(super) struct Display {
    pub(super) bounds: WindowFrame,
    pub(super) work: WindowFrame,
    pub(super) scale: f64,
}

fn valid(frame: WindowFrame) -> bool {
    [
        frame.x,
        frame.y,
        frame.x + frame.width,
        frame.y + frame.height,
    ]
    .into_iter()
    .all(f64::is_finite)
        && frame.width > 0.0
        && frame.height > 0.0
}

fn intersection(a: WindowFrame, b: WindowFrame) -> f64 {
    ((a.x + a.width).min(b.x + b.width) - a.x.max(b.x)).max(0.0)
        * ((a.y + a.height).min(b.y + b.height) - a.y.max(b.y)).max(0.0)
}

pub(super) fn placement(target: WindowFrame, displays: &[Display]) -> Option<WindowFrame> {
    if !valid(target) {
        return None;
    }
    let display = displays
        .iter()
        .filter(|display| {
            valid(display.bounds)
                && valid(display.work)
                && display.scale.is_finite()
                && display.scale > 0.0
        })
        .max_by(|left, right| {
            intersection(target, left.bounds).total_cmp(&intersection(target, right.bounds))
        })?;
    if intersection(target, display.bounds) <= 0.0 {
        return None;
    }
    let gap = 8.0 * display.scale;
    let width = (370.0 * display.scale).min(display.work.width - 2.0 * gap);
    let height = 58.0 * display.scale;
    if width < 180.0 * display.scale || display.work.height < height + 2.0 * gap {
        return None;
    }
    let x = (target.x + target.width - width).clamp(
        display.work.x + gap,
        display.work.x + display.work.width - width - gap,
    );
    let above = target.y - height - gap;
    let y = if above >= display.work.y + gap {
        above
    } else {
        target.y + gap
    }
    .clamp(
        display.work.y + gap,
        display.work.y + display.work.height - height - gap,
    );
    Some(WindowFrame {
        x: x.round(),
        y: y.round(),
        width: width.round(),
        height: height.round(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(x: f64, y: f64, width: f64, height: f64) -> WindowFrame {
        WindowFrame {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn positioning_selects_the_target_display_and_uses_its_scale() {
        let left = frame(-1600.0, 0.0, 1600.0, 900.0);
        let main = frame(0.0, 0.0, 1600.0, 1200.0);
        let displays = [
            Display {
                bounds: left,
                work: left,
                scale: 1.0,
            },
            Display {
                bounds: main,
                work: main,
                scale: 2.0,
            },
        ];
        assert_eq!(
            placement(frame(-600.0, 30.0, 640.0, 400.0), &displays),
            Some(frame(-378.0, 38.0, 370.0, 58.0))
        );
        assert_eq!(
            placement(frame(40.0, 300.0, 1000.0, 600.0), &displays),
            Some(frame(300.0, 168.0, 740.0, 116.0))
        );
        assert!(placement(frame(3000.0, 0.0, 100.0, 200.0), &displays).is_none());
    }
}
