use std::{collections::BTreeMap, fmt::Write, ops::RangeInclusive};

use quick_xml::escape::escape;
use roxmltree::Node;
use serde_json::Value;

use super::{
    MAX_COL, MAX_ROW, Mode, Sheet, address, cell_address, child, named, number, parse, patch,
    replace_children, set_attribute,
};

pub(super) fn render(
    xml: &str,
    ns: &str,
    spec: &Sheet,
    bold: Option<usize>,
    auto_width: bool,
) -> Result<String, String> {
    let document = parse(xml)?;
    let root = document.root_element();
    if !named(root, ns, "worksheet") {
        return Err("Excel 工作表 XML 无效".into());
    }
    let data = child(root, "sheetData").ok_or("Excel 工作表缺少单元格数据")?;
    let mut rows = BTreeMap::<u32, Row>::new();
    let mut last_row = 0;
    for row in data.children().filter(|row| named(*row, ns, "row")) {
        let index = row
            .attribute("r")
            .map(number)
            .transpose()?
            .unwrap_or(last_row + 1);
        if index > MAX_ROW {
            return Err("已有工作表行号超出范围".into());
        }
        last_row = index;
        if rows
            .insert(index, Row::existing(xml, ns, row, index, &spec.mode)?)
            .is_some()
        {
            return Err("已有工作表包含重复行号".into());
        }
    }
    let mut widths = BTreeMap::new();
    let (start_row, start_col) = spec.origin()?;
    let mut updates = BTreeMap::new();
    let merges = if spec.mode == Mode::Update {
        child(root, "mergeCells")
            .into_iter()
            .flat_map(|merges| {
                merges
                    .children()
                    .filter(|node| named(*node, ns, "mergeCell"))
            })
            .map(|node| Area::parse(node.attribute("ref").unwrap_or_default()))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };
    let cells = spec.rows.iter().map(Vec::len).sum::<usize>();
    if cells.saturating_mul(merges.len()) > 5_000_000 {
        return Err("合并单元格较多，请缩小此次更新范围".into());
    }
    for (row, values) in spec.rows.iter().enumerate() {
        if values.is_empty() {
            continue;
        }
        let index = start_row + row as u32;
        for (col, value) in values.iter().enumerate() {
            let col = start_col + col as u32;
            if auto_width {
                let width = display_width(value);
                widths
                    .entry(col)
                    .and_modify(|previous: &mut usize| *previous = (*previous).max(width))
                    .or_insert(width);
            }
            let at = merges
                .iter()
                .find(|area| area.contains((index, col)))
                .map_or((index, col), |area| area.first);
            updates.insert(at, (value, (row == 0).then_some(bold).flatten()));
        }
    }
    if spec.mode == Mode::Update {
        preserve_formula_groups(data, ns, &updates)?;
    }
    for ((row, col), (value, bold)) in updates {
        let target = rows.entry(row).or_default();
        let style = bold.or_else(|| target.cells.get(&col).and_then(|cell| cell.style));
        target.cells.insert(
            col,
            Cell {
                style,
                xml: cell_xml(ns, row, col, style, value),
            },
        );
    }
    let mut body = String::new();
    for (index, row) in rows {
        body.push_str(&row.finish(xml, ns, index));
    }

    let mut patches = vec![(data.range(), replace_children(xml, data, &body))];
    if let Some(dimension) = child(root, "dimension") {
        // A dimension is optional, and its old bounds can omit newly written areas.
        patches.push((dimension.range(), String::new()));
    }
    if spec.mode == Mode::Replace
        && let Some(merged) = child(root, "mergeCells")
    {
        patches.push((merged.range(), String::new()));
    }
    if !widths.is_empty() {
        let old = child(root, "cols");
        let sizing = column_widths(xml, ns, old, widths)?;
        if let Some(old) = old {
            patches.push((old.range(), sizing));
        } else {
            let at = data.range().start;
            patches.push((at..at, sizing));
        }
    }
    patch(xml, patches)
}

struct Area {
    first: (u32, u32),
    last: (u32, u32),
}

impl Area {
    fn parse(raw: &str) -> Result<Self, String> {
        let (first, last) = raw.split_once(':').unwrap_or((raw, raw));
        let (first, last) = (address(first)?, address(last)?);
        if first.0 > last.0 || first.1 > last.1 {
            return Err(format!("Excel 区域无效：{raw}"));
        }
        Ok(Self { first, last })
    }

    fn contains(&self, (row, col): (u32, u32)) -> bool {
        (self.first.0..=self.last.0).contains(&row) && (self.first.1..=self.last.1).contains(&col)
    }
}

fn preserve_formula_groups(
    data: Node<'_, '_>,
    ns: &str,
    updates: &BTreeMap<(u32, u32), (&Value, Option<usize>)>,
) -> Result<(), String> {
    if updates.is_empty() {
        return Ok(());
    }
    for formula in data.descendants().filter(|node| named(*node, ns, "f")) {
        if !matches!(
            formula.attribute("t"),
            Some("array" | "shared" | "dataTable")
        ) {
            continue;
        }
        let Some(reference) = formula.attribute("ref") else {
            continue;
        };
        let area = Area::parse(reference)?;
        let touched = updates
            .range((area.first.0, 0)..=(area.last.0, MAX_COL))
            .filter(|(cell, _)| area.contains(**cell))
            .count() as u64;
        let total =
            u64::from(area.last.0 - area.first.0 + 1) * u64::from(area.last.1 - area.first.1 + 1);
        if touched > 0 && touched < total {
            return Err(format!(
                "无法更新共享或数组公式 {reference} 的一部分，请覆盖完整区域"
            ));
        }
    }
    Ok(())
}

#[derive(Default)]
struct Row<'a, 'i> {
    original: Option<Node<'a, 'i>>,
    cells: BTreeMap<u32, Cell>,
    other: String,
}

struct Cell {
    style: Option<usize>,
    xml: String,
}

impl<'a, 'i> Row<'a, 'i> {
    fn existing(
        xml: &str,
        ns: &str,
        row: Node<'a, 'i>,
        index: u32,
        mode: &Mode,
    ) -> Result<Self, String> {
        let mut output = Self {
            original: Some(row),
            ..Self::default()
        };
        let mut last_col = 0;
        for cell in row.children().filter(Node::is_element) {
            if !named(cell, ns, "c") {
                output.other.push_str(&xml[cell.range()]);
                continue;
            }
            let column = if let Some(reference) = cell.attribute("r") {
                let (row, column) = address(reference)?;
                if row != index {
                    return Err("已有单元格地址与行号不一致".into());
                }
                column
            } else {
                last_col + 1
            };
            if column > MAX_COL {
                return Err("已有单元格列号超出范围".into());
            }
            last_col = column;
            let style: Option<usize> = cell
                .attribute("s")
                .map(str::parse)
                .transpose()
                .map_err(|_| "已有单元格样式无效")?;
            let value = if *mode == Mode::Replace {
                if style.is_none() {
                    continue;
                }
                cell_xml(ns, index, column, style, &Value::Null)
            } else if cell.attribute("r").is_none() {
                set_attribute(xml, cell, "r", &cell_address(index, column))
            } else {
                xml[cell.range()].to_owned()
            };
            if output
                .cells
                .insert(column, Cell { style, xml: value })
                .is_some()
            {
                return Err("已有工作表包含重复单元格地址".into());
            }
        }
        Ok(output)
    }

    fn finish(self, xml: &str, ns: &str, index: u32) -> String {
        let contents = self
            .cells
            .into_values()
            .map(|cell| cell.xml)
            .collect::<String>()
            + &self.other;
        if let Some(original) = self.original {
            // Resolve originally implicit rows before reordering them around inserted rows.
            let rendered = replace_children(xml, original, &contents);
            if original.attribute("r").is_some() {
                return rendered;
            }
            let id = index.to_string();
            let end = super::opening(&rendered);
            return format!("{} r=\"{id}\"{}", &rendered[..end], &rendered[end..]);
        }
        format!(r#"<row xmlns="{ns}" r="{index}">{contents}</row>"#)
    }
}

fn cell_xml(ns: &str, row: u32, col: u32, style: Option<usize>, value: &Value) -> String {
    let style = style.map_or_else(String::new, |id| format!(" s=\"{id}\""));
    let reference = cell_address(row, col);
    let start = format!(r#"<c xmlns="{ns}" r="{reference}"{style}"#);
    match value {
        Value::Null => format!("{start}/>"),
        Value::Bool(value) => format!("{start} t=\"b\"><v>{}</v></c>", u8::from(*value)),
        Value::Number(value) => format!("{start}><v>{value}</v></c>"),
        Value::String(value) if value.starts_with('=') && value.len() > 1 => {
            format!("{start}><f>{}</f></c>", escape(&value[1..]))
        }
        Value::String(value) => {
            let text = if value.starts_with("'=") {
                &value[1..]
            } else {
                value
            };
            string_cell(&start, text)
        }
        value => string_cell(&start, &value.to_string()),
    }
}

fn string_cell(start: &str, text: &str) -> String {
    // Excel treats literal _xHHHH_ as an escape, and XML normalizes bare CR.
    static ESCAPE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)_x[0-9a-f]{4}_").unwrap());
    let literal = ESCAPE
        .replace_all(text, |matched: &regex::Captures<'_>| {
            format!("_x005F_{}", &matched[0][1..])
        })
        .replace('\r', "_x000D_");
    format!(
        r#"{start} t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
        escape(&literal)
    )
}

fn display_width(value: &Value) -> usize {
    match value {
        Value::String(text) if text.starts_with('=') && text.len() > 1 => 10,
        Value::String(text) => text
            .lines()
            .map(|line| {
                line.chars()
                    .map(|ch| if ch > '\u{2E80}' { 2 } else { 1 })
                    .sum()
            })
            .max()
            .unwrap_or_default(),
        Value::Null => 0,
        value => value.to_string().len(),
    }
}

fn column_widths(
    xml: &str,
    ns: &str,
    old: Option<Node<'_, '_>>,
    widths: BTreeMap<u32, usize>,
) -> Result<String, String> {
    let mut segments = BTreeMap::new();
    let mut remaining = widths;
    for old in old
        .into_iter()
        .flat_map(|cols| cols.children().filter(|col| named(*col, ns, "col")))
    {
        let (min, max) = (
            number(old.attribute("min").unwrap_or_default())?,
            number(old.attribute("max").unwrap_or_default())?,
        );
        if max < min
            || max > MAX_COL
            || segments
                .range(..=max)
                .next_back()
                .is_some_and(|(_, (last, _)): (&u32, &(u32, String))| *last >= min)
        {
            return Err("已有 Excel 列宽区间无效或重叠".into());
        }
        let updates = remaining
            .range(min..=max)
            .map(|(&col, &width)| (col, width))
            .collect::<Vec<_>>();
        let mut cursor = min;
        for (col, width) in updates {
            remaining.remove(&col);
            if cursor < col {
                let range = cursor..=col - 1;
                segments.insert(cursor, (col - 1, column(xml, ns, range, Some(old), None)));
            }
            segments.insert(
                col,
                (col, column(xml, ns, col..=col, Some(old), Some(width))),
            );
            cursor = col + 1;
        }
        if cursor <= max {
            segments.insert(
                cursor,
                (max, column(xml, ns, cursor..=max, Some(old), None)),
            );
        }
    }
    for (col, width) in remaining {
        segments.insert(col, (col, column(xml, ns, col..=col, None, Some(width))));
    }
    let children = segments
        .into_values()
        .map(|(_, xml)| xml)
        .collect::<String>();
    Ok(if let Some(old) = old {
        replace_children(xml, old, &children)
    } else {
        format!(r#"<cols xmlns="{ns}">{children}</cols>"#)
    })
}

fn column(
    xml: &str,
    ns: &str,
    range: RangeInclusive<u32>,
    old: Option<Node<'_, '_>>,
    width: Option<usize>,
) -> String {
    let mut result = format!(
        r#"<col xmlns="{ns}" min="{}" max="{}""#,
        range.start(),
        range.end()
    );
    if let Some(old) = old {
        for attr in old.attributes() {
            if matches!(attr.name(), "min" | "max")
                || (width.is_some() && matches!(attr.name(), "width" | "customWidth"))
            {
                continue;
            }
            result.push(' ');
            result.push_str(&xml[attr.range()]);
        }
    }
    if let Some(width) = width {
        let _ = write!(
            result,
            r#" width="{}" customWidth="1""#,
            (width + 2).clamp(8, 60)
        );
    }
    result.push_str("/>");
    result
}
