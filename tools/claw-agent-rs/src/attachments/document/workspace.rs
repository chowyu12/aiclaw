use std::fmt::Write;

use super::{
    Cursor, Event, MAX_TEXT, OfficeContent, Reader, WorkbookReader, Xlsx, XmlVersion,
    append_entity, checked_zip, display, extension, extract_xml, json, open_workbook_from_rs,
    read_expanded, slide_order, speaker_notes,
};
use serde::Deserialize;
use serde_json::Value;

const PAGE_BYTES: usize = 60 * 1024;
const SHEET_ROWS: u32 = 200;
const SHEET_COLUMNS: u32 = 32;
const LAST_ROW: u32 = 1_048_575;
const LAST_COLUMN: u32 = 16_383;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OfficeRead {
    pub path: String,
    sheet: Option<String>,
    range: Option<String>,
    slides: Option<String>,
    offset: Option<usize>,
}

pub(crate) fn read_workspace_office(bytes: &[u8], args: &OfficeRead) -> Result<Value, String> {
    match extension(&args.path).as_str() {
        "docx" | "docm" | "dotx" | "dotm" => {
            let mut archive = checked_zip(bytes)?;
            let part = archive.by_name("word/document.xml").map_err(display)?;
            let text = word_markdown(&read_expanded(part)?)?;
            character_page(&text, args.offset.unwrap_or(0))
        }
        "pptx" | "pptm" | "potx" | "potm" | "ppsx" => presentation(bytes, args),
        "xlsx" | "xlsm" | "xltx" | "xltm" => workbook(bytes, args),
        _ => Err("请选择 Word、Excel 或 PowerPoint 的 Office Open XML 文件".into()),
    }
}

fn character_page(text: &str, offset: usize) -> Result<Value, String> {
    let mut characters = text.char_indices();
    let start = match characters.nth(offset) {
        Some((start, _)) => start,
        None if offset == text.chars().count() => text.len(),
        None => return Err("正文偏移无效，请使用上一页返回的 nextOffset".into()),
    };
    let end = text.floor_char_boundary(start.saturating_add(PAGE_BYTES).min(text.len()));
    let mut page = json!({"text": &text[start..end], "truncated": end < text.len()});
    if end < text.len() {
        page["nextOffset"] = json!(offset + text[start..end].chars().count());
    }
    Ok(page)
}

fn presentation(bytes: &[u8], args: &OfficeRead) -> Result<Value, String> {
    let mut archive = checked_zip(bytes)?;
    let parts = slide_order(&mut archive)?;
    let total = parts.len();
    if total == 0 {
        return Err("演示文稿没有幻灯片".into());
    }
    let (start, end) = match nonempty(args.slides.as_deref()) {
        Some(input) => {
            let (first, last) = input.split_once('-').unwrap_or((input, input));
            let first = first.trim().parse::<usize>().map_err(display)?;
            let last = last.trim().parse::<usize>().map_err(display)?;
            if first == 0 || first > last || last > total {
                return Err(format!("幻灯片范围无效，文件共有 {total} 页"));
            }
            (first, last)
        }
        None => (1, total),
    };
    let mut text = String::new();
    for number in start..=end {
        let part = &parts[number - 1];
        let item = archive.by_name(part).map_err(display)?;
        let body = extract_xml(&read_expanded(item)?, OfficeContent::Slide)?;
        let notes = speaker_notes(&mut archive, part)?;
        let mut slide = format!("## Slide {number}\n\n{}", body.trim());
        if !notes.trim().is_empty() {
            let _ = write!(slide, "\n\n### Speaker notes\n\n{}", notes.trim());
        }
        slide.push_str("\n\n");
        if number == start && (slide.len() > PAGE_BYTES || args.offset.is_some()) {
            let mut page = character_page(&slide, args.offset.unwrap_or(0))?;
            page["totalSlides"] = json!(total);
            if page["truncated"] == true {
                page["nextSlides"] = json!(format!("{number}-{end}"));
            } else if number < end {
                page["truncated"] = json!(true);
                page["nextSlides"] = json!(format!("{}-{end}", number + 1));
            }
            return Ok(page);
        }
        if text.len() + slide.len() > PAGE_BYTES {
            return Ok(json!({"text":text, "truncated":true, "totalSlides":total,
                "nextSlides":format!("{number}-{end}")}));
        }
        text.push_str(&slide);
    }
    Ok(json!({"text":text, "truncated":false, "totalSlides":total}))
}

fn workbook(bytes: &[u8], args: &OfficeRead) -> Result<Value, String> {
    checked_zip(bytes)?;
    let mut workbook = open_workbook_from_rs::<Xlsx<_>, _>(Cursor::new(bytes)).map_err(display)?;
    let sheets = workbook.sheet_names();
    let Some(sheet) =
        nonempty(args.sheet.as_deref()).or_else(|| sheets.first().map(String::as_str))
    else {
        return Err("工作簿没有工作表".into());
    };
    if !sheets.iter().any(|name| name == sheet) {
        return Err(format!(
            "找不到工作表 {sheet}。可选工作表：{}",
            sheets.join("、")
        ));
    }
    let requested = nonempty(args.range.as_deref())
        .map(CellRange::parse)
        .transpose()?;
    let values = workbook.worksheet_range(sheet).map_err(display)?;
    let formulas = workbook.worksheet_formula(sheet).map_err(display)?;
    let extent = match (values.end(), formulas.end()) {
        (Some((row, column)), Some((formula_row, formula_column))) => {
            (row.max(formula_row), column.max(formula_column))
        }
        (Some(end), None) | (None, Some(end)) => end,
        (None, None) => {
            return Ok(json!({"sheet":sheet,"sheets":sheets,"text":"","truncated":false}));
        }
    };
    let mut range = requested.unwrap_or(CellRange {
        first: (0, 0),
        last: extent,
    });
    range.last = (range.last.0.min(extent.0), range.last.1.min(extent.1));
    let mut page = json!({"sheet":sheet,"sheets":sheets,"text":"","truncated":false,
        "rows":extent.0 + 1,"columns":extent.1 + 1});
    if range.first.0 > range.last.0 || range.first.1 > range.last.1 {
        return Ok(page);
    }
    let (start_row, start_column) = range.first;
    let end_row = range.last.0.min(start_row + SHEET_ROWS - 1);
    let end_column = range.last.1.min(start_column + SHEET_COLUMNS - 1);
    let mut table = String::from("| 行 |");
    for column in start_column..=end_column {
        let _ = write!(table, " {} |", column_name(column));
    }
    table.push_str("\n| --- |");
    table.push_str(&" --- |".repeat((end_column - start_column + 1) as usize));
    table.push('\n');
    let mut next_row = start_row;
    let mut clipped_cells = false;
    for row in start_row..=end_row {
        let mut line = format!("| {} |", row + 1);
        let mut clipped_row = false;
        for column in start_column..=end_column {
            let mut cell = values
                .get_value((row, column))
                .map(cell_text)
                .unwrap_or_default();
            if let Some(formula) = formulas
                .get_value((row, column))
                .filter(|text| !text.is_empty())
            {
                let _ = write!(cell, " (={})", formula.trim_start_matches('='));
            }
            // Fit even a row of maximum-length cells on an otherwise empty page.
            let limit = (PAGE_BYTES - 4096) / (end_column - start_column + 1) as usize;
            let escaped = table_cell(&cell);
            let end = escaped.floor_char_boundary(limit.min(escaped.len()));
            let _ = write!(line, " {}", &escaped[..end]);
            if end < escaped.len() {
                line.push('…');
                clipped_row = true;
            }
            line.push_str(" |");
        }
        if table.len() + line.len() + 1 > PAGE_BYTES {
            break;
        }
        clipped_cells |= clipped_row;
        table.push_str(&line);
        table.push('\n');
        next_row = row + 1;
    }
    page["text"] = json!(table);
    page["range"] = json!(cell_range(range.first, (next_row - 1, end_column)));
    if next_row <= range.last.0 {
        page["nextRange"] = json!(cell_range(
            (next_row, start_column),
            (range.last.0, end_column)
        ));
    }
    if end_column < range.last.1 {
        page["nextColumnRange"] = json!(cell_range((start_row, end_column + 1), range.last));
    }
    if clipped_cells {
        page["clippedCells"] = json!(true);
    }
    page["truncated"] =
        json!(next_row <= range.last.0 || end_column < range.last.1 || clipped_cells);
    Ok(page)
}

fn cell_text(cell: &calamine::Data) -> String {
    match cell {
        calamine::Data::DateTime(date) => date
            .as_datetime()
            .map(|date| date.to_string())
            .unwrap_or_else(|| cell.to_string()),
        _ => cell.to_string(),
    }
}

#[derive(Clone, Copy)]
struct CellRange {
    first: (u32, u32),
    last: (u32, u32),
}

impl CellRange {
    fn parse(input: &str) -> Result<Self, String> {
        let input = input.rsplit('!').next().unwrap_or(input);
        let (first, last) = input.split_once(':').unwrap_or((input, input));
        let parse = |address: &str, default_row: u32, default_column: u32| {
            let address = address.trim().replace('$', "");
            let split = address
                .find(|c: char| !c.is_ascii_alphabetic())
                .unwrap_or(address.len());
            let (letters, digits) = address.split_at(split);
            if address.is_empty()
                || letters.len() > 3
                || !digits.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let row = if digits.is_empty() {
                default_row
            } else {
                digits.parse::<u32>().ok()?.checked_sub(1)?
            };
            let column = if letters.is_empty() {
                default_column
            } else {
                letters.bytes().fold(0u32, |sum, b| {
                    sum * 26 + u32::from(b.to_ascii_uppercase() - b'A' + 1)
                }) - 1
            };
            (row <= LAST_ROW && column <= LAST_COLUMN).then_some((row, column))
        };
        let invalid = "Excel 范围无效，请使用 A1:F200 这样的单元格范围";
        let a = parse(first, 0, 0).ok_or(invalid)?;
        let b = parse(last, LAST_ROW, LAST_COLUMN).ok_or(invalid)?;
        Ok(Self {
            first: (a.0.min(b.0), a.1.min(b.1)),
            last: (a.0.max(b.0), a.1.max(b.1)),
        })
    }
}

pub(super) fn column_name(mut column: u32) -> String {
    let mut name = Vec::with_capacity(3);
    loop {
        name.push(char::from(b'A' + (column % 26) as u8));
        if column < 26 {
            return name.into_iter().rev().collect();
        }
        column = column / 26 - 1;
    }
}

fn cell_range(first: (u32, u32), last: (u32, u32)) -> String {
    format!(
        "{}{}:{}{}",
        column_name(first.1),
        first.0 + 1,
        column_name(last.1),
        last.0 + 1
    )
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn table_cell(text: &str) -> String {
    text.trim()
        .replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace(['\r', '\n'], " ")
}

#[derive(Default)]
struct Paragraph {
    text: String,
    heading: Option<usize>,
    list_level: Option<usize>,
    numbered: bool,
}

fn word_markdown(bytes: &[u8]) -> Result<String, String> {
    let mut reader = Reader::from_reader(bytes);
    let mut output = String::new();
    let mut paragraph = None::<Paragraph>;
    let mut in_text = false;
    let mut table_depth = 0usize;
    let mut row = String::new();
    let mut cell_count = 0;
    let mut cell = String::new();
    let mut first_row = true;
    loop {
        match reader.read_event().map_err(display)? {
            Event::Start(tag) => match tag.local_name().as_ref() {
                "p" => paragraph = Some(Paragraph::default()),
                "t" => in_text = true,
                "tbl" => {
                    table_depth += 1;
                    if table_depth == 1 {
                        if output.ends_with('\n') && !output.ends_with("\n\n") {
                            output.push('\n');
                        }
                        first_row = true;
                    }
                }
                "tr" if table_depth == 1 => {
                    row.clear();
                    cell_count = 0;
                }
                "tc" if table_depth == 1 => cell.clear(),
                "numPr" => {
                    if let Some(p) = paragraph.as_mut() {
                        p.numbered = true;
                    }
                }
                _ => word_marker(&tag, paragraph.as_mut())?,
            },
            Event::Empty(tag) => word_marker(&tag, paragraph.as_mut())?,
            Event::End(tag) => match tag.local_name().as_ref() {
                "t" => in_text = false,
                "p" => {
                    if let Some(p) = paragraph.take() {
                        let text = p.text.trim();
                        if table_depth > 0 {
                            if !cell.is_empty() && !text.is_empty() {
                                cell.push(' ');
                            }
                            cell.push_str(text);
                        } else {
                            if let Some(level) = p.heading {
                                let _ = write!(output, "{} ", "#".repeat(level));
                            } else if p.numbered {
                                let _ =
                                    write!(output, "{}- ", "  ".repeat(p.list_level.unwrap_or(0)));
                            }
                            output.push_str(text);
                            output.push_str(if p.numbered { "\n" } else { "\n\n" });
                        }
                    }
                }
                "tc" if table_depth == 1 => {
                    let _ = write!(row, "| {} ", table_cell(&cell));
                    cell_count += 1;
                    cell.clear();
                }
                "tr" if table_depth == 1 && !row.is_empty() => {
                    let _ = writeln!(output, "{row}|");
                    if first_row {
                        let _ = writeln!(output, "|{}", " --- |".repeat(cell_count));
                        first_row = false;
                    }
                    row.clear();
                    cell.clear();
                }
                "tbl" => {
                    table_depth = table_depth.saturating_sub(1);
                    if table_depth == 0 {
                        output.push('\n');
                    }
                }
                _ => {}
            },
            Event::Text(value) if in_text => {
                if let Some(p) = paragraph.as_mut() {
                    p.text.push_str(&value.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Event::CData(value) if in_text => {
                if let Some(p) = paragraph.as_mut() {
                    p.text.push_str(&value.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Event::GeneralRef(value) if in_text => {
                if let Some(p) = paragraph.as_mut() {
                    append_entity(&mut p.text, value)?;
                }
            }
            Event::DocType(_) => return Err("文档包含不支持的 XML 文档类型声明".into()),
            Event::Eof => return Ok(output),
            _ => {}
        }
        if output.len() + cell.len() + row.len() + paragraph.as_ref().map_or(0, |p| p.text.len())
            > MAX_TEXT
        {
            return Err("Word 正文超过读取上限".into());
        }
    }
}

fn word_marker(
    tag: &quick_xml::events::BytesStart<'_>,
    paragraph: Option<&mut Paragraph>,
) -> Result<(), String> {
    let Some(paragraph) = paragraph else {
        return Ok(());
    };
    let name = tag.local_name();
    match name.as_ref() {
        "ta" => paragraph.text.push('\t'),
        "br" | "cr" => paragraph.text.push('\n'),
        "pStyle" | "ilvl" => {
            for attr in tag.attributes() {
                let attr = attr.map_err(display)?;
                if attr.key.local_name().as_ref() != "val" {
                    continue;
                }
                let value = attr
                    .normalized_value(XmlVersion::Implicit1_0)
                    .map_err(display)?;
                if name.as_ref() == "pStyle" {
                    paragraph.heading = value
                        .to_ascii_lowercase()
                        .strip_prefix("heading")
                        .and_then(|level| level.trim().parse::<usize>().ok())
                        .filter(|level| (1..=6).contains(level));
                } else {
                    paragraph.list_level = value.parse::<usize>().ok().filter(|level| *level <= 8);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paginates_word_markdown_by_character_and_keeps_structure() {
        let body = "正文".repeat(PAGE_BYTES / 6 + 1);
        let xml = format!(
            r#"<w:body>
            <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:t>标题</w:t></w:p>
            <w:p><w:pPr><w:numPr><w:ilvl w:val="1"/></w:numPr></w:pPr><w:t>条目</w:t></w:p>
            <w:tbl><w:tr><w:tc><w:p><w:t>名称</w:t></w:p></w:tc><w:tc><w:p><w:t>A|B</w:t></w:p></w:tc></w:tr></w:tbl>
            <w:p><w:t>{body}</w:t></w:p>
        </w:body>"#
        );
        let text = word_markdown(xml.as_bytes()).unwrap();
        assert!(text.contains("# 标题\n\n  - 条目\n"));
        assert!(text.contains("| 名称 | A\\|B |\n| --- | --- |"));
        let first = character_page(&text, 0).unwrap();
        let offset = first["nextOffset"].as_u64().unwrap() as usize;
        let second = character_page(&text, offset).unwrap();
        assert_eq!(second["truncated"], false);
        assert_eq!(
            format!(
                "{}{}",
                first["text"].as_str().unwrap(),
                second["text"].as_str().unwrap()
            ),
            text
        );
    }
}
