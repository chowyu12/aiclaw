// Appended to the pinned core's session module. Linux background mode only
// accepts AT-SPI elements. Use the same table Freefall revalidates on dispatch.
impl<T: Transport> Client<T> {
    pub fn bind_click(&self, cmd: &mut WireCommand) -> Result<(), String> {
        let mut parts = cmd.line.split_ascii_whitespace();
        if parts.next() != Some("click") {
            return Err("expected click".into());
        }
        let x: i64 = parts.next().and_then(|s| s.parse().ok()).ok_or("x")?;
        let y: i64 = parts.next().and_then(|s| s.parse().ok()).ok_or("y")?;
        if parts.next().is_some() {
            return Err("unsupported click".into());
        }
        let (table, elements) = self.tables.back().ok_or("missing table")?;
        let n = elements
            .iter()
            .filter(|e| {
                e.enabled != Some(false)
                    && e.n.is_some()
                    && x >= e.x
                    && x < e.x + e.w
                    && y >= e.y
                    && y < e.y + e.h
            })
            .min_by_key(|e| e.w.saturating_mul(e.h))
            .and_then(|e| e.n)
            .ok_or("no element")?;
        cmd.element = Some(ElementRef {
            table: table.clone(),
            n,
        });
        cmd.line = format!("press #{n}");
        Ok(())
    }
}
