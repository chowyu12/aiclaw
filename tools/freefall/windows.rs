// Compiled as a child of the pinned Freefall session module. Keep UIA elements
// on the same COM thread as capture. No handles or field values leave it.
use super::*;
use crate::privacy::AxNode;
use std::hash::{DefaultHasher, Hash, Hasher};

pub(super) fn focus_stamp(nodes: &[AxNode], target: TargetBinding) -> u64 {
    fn visit(nodes: &[AxNode], target: TargetBinding, hash: &mut DefaultHasher) {
        for node in nodes.iter().filter(|n| n.owner == Some(target)) {
            if node.focused {
                node.rect.hash(hash);
                node.secure.hash(hash);
                if !node.secure {
                    node.role.hash(hash);
                    node.id.hash(hash);
                }
            }
            if !node.secure {
                visit(&node.children, target, hash);
            }
        }
    }
    let mut hash = DefaultHasher::new();
    visit(nodes, target, &mut hash);
    hash.finish()
}

fn hit(elements: &[AxElement], x: i64, y: i64) -> Result<Option<&AxElement>, String> {
    let mut hits = elements
        .iter()
        .filter(|e| {
            !matches!(e.role.as_str(), "text" | "image")
                && x >= e.x
                && x < e.x.saturating_add(e.w)
                && y >= e.y
                && y < e.y.saturating_add(e.h)
        })
        .collect::<Vec<_>>();
    hits.sort_by_key(|e| e.w.saturating_mul(e.h));
    let Some(&first) = hits.first() else {
        return Ok(None);
    };
    // A nested control takes precedence over its container. For overlapping
    // siblings there is no reliable z-order in the element table.
    for other in hits.iter().skip(1) {
        if first.x < other.x
            || first.y < other.y
            || first.x + first.w > other.x + other.w
            || first.y + first.h > other.y + other.h
            || (first.w == other.w && first.h == other.h)
        {
            return Err("ambiguous UIA hit".into());
        }
    }
    Ok(Some(first))
}

fn focused<'a>(
    nodes: &'a [AxNode],
    target: TargetBinding,
    field: &mut Option<&'a AxNode>,
) -> Result<(), String> {
    for node in nodes {
        if node.owner != Some(target) {
            continue;
        }
        if node.secure {
            if node.focused {
                return Err(privacy::SECURE_FIELD.into());
            }
            continue;
        }
        if node.focused && node.role == "field" && field.replace(node).is_some() {
            return Err("ambiguous UIA focus".into());
        }
        focused(&node.children, target, field)?;
    }
    Ok(())
}

impl<T: Transport> Client<T> {
    // Only return to raw background messages when UIA cannot represent the
    // action. A stale target, denied access or uncertain COM result is terminal.
    pub fn execute_windows(
        &mut self,
        cmd: &WireCommand,
        current: impl Fn() -> bool,
    ) -> Result<(), String> {
        let target = self.binding().ok_or("no target")?;
        let (seq, m) = *self.frames.back().ok_or("missing frame")?;
        if self.stopped
            || self.cfg.mode != Mode::Background
            || cmd.mode != Some(Mode::Background)
            || cmd.frame_seq != Some(seq)
            || !current()
            || !self.guard.allow(Some(target), self.b.probe.as_ref())
        {
            return Err("stale target".into());
        }
        let line = lines::parse(&cmd.line)?;
        let candidate = match &line {
            Line::Click {
                x,
                y,
                button: lines::Button::Left,
                count: 1,
            } => {
                m.to_global(*x, *y)?;
                Some((Some((*x, *y)), AxAction::Press))
            }
            Line::Type { text } if !text.chars().any(char::is_control) => {
                Some((None, AxAction::Insert(text.clone())))
            }
            _ => None,
        };
        if let Some((point, action)) = candidate {
            let tree = self.b.ax.tree(target, m.region, m.frame)?;
            if focus_stamp(&tree, target) != self.focus_stamp {
                return Err("UIA focus changed".into());
            }
            let (live, _) = privacy::element_table(&tree, target, m.frame);
            let (saved, _) = self.last_table.as_ref().ok_or("missing UIA table")?;
            let element = if let Some((x, y)) = point {
                let el = hit(&live, x, y)?;
                if el != hit(saved, x, y)? {
                    return Err("stale UIA control".into());
                }
                el
            } else {
                let mut field = None;
                focused(&tree, target, &mut field)?;
                if let Some(node) = field {
                    let mut matches = live.iter().filter(|e| {
                        e.role == "field" && e.id == node.id && [e.x, e.y, e.w, e.h] == node.rect
                    });
                    let el = matches.next().ok_or("missing UIA field")?;
                    if matches.next().is_some() || !saved.contains(el) {
                        return Err("stale UIA field".into());
                    }
                    Some(el)
                } else {
                    None
                }
            };
            if let Some(el) = element {
                if el.enabled == Some(false) || el.role == privacy::SECURE_ROLE {
                    return Err("protected UIA control".into());
                }
                // Press on an edit would call SetFocus and take the foreground.
                if !(action == AxAction::Press
                    && matches!(
                        el.role.as_str(),
                        "field" | "combobox" | "document" | "slider"
                    ))
                {
                    self.check_dispatch(target, &current)?;
                    match self.b.ax.act(target, el, &action) {
                        Ok(_) => return Ok(()),
                        // These two exact errors come from v0.3.1 plan_act,
                        // before any COM action. Never retry a failed Invoke or SetValue.
                        Err(e)
                            if matches!(
                                e.as_str(),
                                "bad_command: element has no press action"
                                    | "bad_command: element takes no text"
                            ) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        self.check_dispatch(target, &current)?;
        self.run(cmd).map(|_| ())
    }

    fn check_dispatch(
        &mut self,
        target: TargetBinding,
        current: &impl Fn() -> bool,
    ) -> Result<(), String> {
        if self.poll_user()? != Decision::Ignore
            || !current()
            || !self.guard.allow(Some(target), self.b.probe.as_ref())
        {
            return Err("stopped".into());
        }
        Ok(())
    }
}
