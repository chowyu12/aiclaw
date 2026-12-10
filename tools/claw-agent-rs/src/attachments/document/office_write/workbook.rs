use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write,
    io::Cursor,
    ops::Range,
    path::Path,
};

use quick_xml::escape::escape;
use roxmltree::{Document, Node, ParsingOptions};
use serde::Deserialize;
use serde_json::Value;

use super::{REL, XML, ZipWriter, display, validate_xml_text, write_part};
use crate::attachments::document::{Zip, checked_zip, read_expanded, resolve_office_target};

mod sheet;

const SHEET_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const STRICT_SHEET_NS: &str = "http://purl.oclc.org/ooxml/spreadsheetml/main";
const STRICT_REL: &str = "http://purl.oclc.org/ooxml/officeDocument/relationships";
const PKG_REL: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const CONTENT_TYPES: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
const XLSX_PART: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml";
const MACRO_PART: &str = "application/vnd.ms-excel.sheet.macroEnabled.main+xml";
const MAX_ROW: u32 = 1_048_576;
const MAX_COL: u32 = 16_384;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Workbook {
    pub(super) path: String,
    sheets: Vec<Sheet>,
    #[serde(default)]
    header_bold: bool,
    auto_width: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sheet {
    name: String,
    rows: Vec<Vec<Value>>,
    #[serde(default)]
    start: String,
    #[serde(default)]
    mode: Mode,
}

#[derive(Deserialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    #[serde(alias = "")]
    Replace,
    Update,
}

impl Workbook {
    pub(super) fn parse(args: &str) -> Result<Self, String> {
        if args.len() > 1024 * 1024 {
            return Err("Excel 写入参数超过 1 MiB".into());
        }
        let mut book: Self = serde_json::from_str(args).map_err(|_| "无效的 Excel 写入参数")?;
        let extension = Path::new(&book.path)
            .extension()
            .and_then(|ext| ext.to_str());
        if !extension
            .is_some_and(|ext| ext.eq_ignore_ascii_case("xlsx") || ext.eq_ignore_ascii_case("xlsm"))
        {
            return Err("Excel 文件扩展名必须是 .xlsx 或 .xlsm".into());
        }
        if book.sheets.is_empty() || book.sheets.len() > 100 {
            return Err("每次需要指定 1 到 100 张工作表".into());
        }
        let mut names = HashSet::new();
        let mut cells = 0;
        for sheet in &mut book.sheets {
            sheet.name = sheet.name.trim().to_owned();
            if sheet.name.is_empty()
                || sheet.name.chars().count() > 31
                || sheet.name.contains([':', '/', '\\', '?', '*', '[', ']'])
                || sheet.name.starts_with('\'')
                || sheet.name.ends_with('\'')
            {
                return Err(format!("工作表名称无效：{}", sheet.name));
            }
            validate_xml_text(&sheet.name, 124)?;
            if !names.insert(sheet.name.to_lowercase()) {
                return Err(format!("工作表重复：{}", sheet.name));
            }
            let (row, col) = sheet.origin()?;
            let width = sheet.rows.iter().map(Vec::len).max().unwrap_or_default();
            if (row as usize - 1) + sheet.rows.len() > MAX_ROW as usize
                || (col as usize - 1) + width > MAX_COL as usize
            {
                return Err(format!("单元格超出 Excel 范围：{}", sheet.name));
            }
            for value in sheet.rows.iter().flatten() {
                cells += 1;
                if cells > 50_000 {
                    return Err("每次 Excel 写入支持最多 50000 个单元格".into());
                }
                if let Some(text) = value.as_str() {
                    validate_xml_text(text, 131_068)?;
                    if text.encode_utf16().count() > 32_767 {
                        return Err("Excel 单元格文本超过 32767 个字符".into());
                    }
                } else if matches!(value, Value::Array(_) | Value::Object(_)) {
                    let encoded = value.to_string();
                    validate_xml_text(&encoded, 131_068)?;
                    if encoded.encode_utf16().count() > 32_767 {
                        return Err("Excel 单元格文本超过 32767 个字符".into());
                    }
                }
            }
        }
        Ok(book)
    }

    pub(super) fn render(self, existing: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let mut zip = existing.map(checked_zip).transpose()?;
        let root_rel = if let Some(zip) = &mut zip {
            part(zip, "_rels/.rels")?
        } else {
            format!(
                r#"{XML}<Relationships xmlns="{PKG_REL}"><Relationship Id="rId1" Type="{REL}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#
            )
        };
        let root_doc = parse(&root_rel)?;
        let root_link = root_doc
            .root_element()
            .children()
            .find(|node| relation_kind(*node, "officeDocument"))
            .ok_or("找不到 Excel 工作簿主部件")?;
        let workbook_path = target("", root_link)?;
        let folder = workbook_path
            .rsplit_once('/')
            .map_or("", |(folder, _)| folder);
        let book_name = workbook_path.rsplit('/').next().unwrap_or_default();
        let link_path = join(folder, &format!("_rels/{book_name}.rels"));
        let (workbook, rels, types) = if let Some(zip) = &mut zip {
            (
                part(zip, &workbook_path)?,
                part(zip, &link_path)?,
                part(zip, "[Content_Types].xml")?,
            )
        } else {
            let mime = if self.path.to_ascii_lowercase().ends_with(".xlsm") {
                MACRO_PART.to_owned()
            } else {
                format!("{XLSX_PART}.sheet.main+xml")
            };
            (
                format!(
                    r#"{XML}<workbook xmlns="{SHEET_NS}" xmlns:r="{REL}"><sheets/></workbook>"#
                ),
                format!(r#"{XML}<Relationships xmlns="{PKG_REL}"/>"#),
                format!(
                    r#"{XML}<Types xmlns="{CONTENT_TYPES}"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/{workbook_path}" ContentType="{mime}"/></Types>"#
                ),
            )
        };
        let content = parse(&workbook)?;
        let book = content.root_element();
        let ns = book
            .tag_name()
            .namespace()
            .filter(|ns| matches!(*ns, SHEET_NS | STRICT_SHEET_NS))
            .ok_or("Excel 工作簿 XML 命名空间无效")?;
        let rel_ns = if ns == STRICT_SHEET_NS {
            STRICT_REL
        } else {
            REL
        };
        let rel_doc = parse(&rels)?;
        let relations = rel_doc.root_element();
        let type_doc = parse(&types)?;
        let type_root = type_doc.root_element();
        let sheets = child(book, "sheets").ok_or("Excel 工作簿缺少工作表列表")?;
        let mut parts = BTreeMap::new();
        let mut removed = HashSet::new();
        let mut new_sheets = String::new();
        let mut new_links = String::new();
        let mut new_types = String::new();
        let mut existing_sheets = HashMap::new();
        let mut sheet_id = 0;
        for node in sheets.children().filter(|node| named(*node, ns, "sheet")) {
            let name = node.attribute("name").ok_or("工作表缺少名称")?;
            let id = number(node.attribute("sheetId").ok_or("工作表缺少 ID")?)?;
            sheet_id = sheet_id.max(id);
            if existing_sheets.insert(name.to_lowercase(), node).is_some() {
                return Err("Excel 工作簿有重名工作表".into());
            }
        }
        let mut used_paths = HashSet::new();
        if let Some(zip) = &mut zip {
            for index in 0..zip.len() {
                let entry = zip.by_index_raw(index).map_err(display)?;
                let name = entry.name().map_err(display)?.into_owned();
                if !used_paths.insert(name) {
                    return Err("Excel 工作簿有重名 ZIP 部件".into());
                }
            }
        }

        let mut next_part = 1;
        let bold = if self.header_bold {
            let style_link = relations
                .children()
                .find(|node| relation_kind(*node, "styles"));
            let style_path = if let Some(link) = style_link {
                target(folder, link)?
            } else {
                let path = reserve_path(&mut used_paths, folder, "styles", &mut next_part);
                link_part(
                    &mut new_links,
                    &mut new_types,
                    rel_ns,
                    "styles",
                    folder,
                    &path,
                );
                path
            };
            let styles = if style_link.is_some() {
                part(zip.as_mut().ok_or("找不到 Excel 样式部件")?, &style_path)?
            } else {
                default_styles(ns)
            };
            let (styles, index) = bold_style(&styles, ns)?;
            parts.insert(style_path, styles);
            Some(index)
        } else {
            None
        };

        for spec in &self.sheets {
            let old = existing_sheets.get(&spec.name.to_lowercase());
            let (path, data) = if let Some(old) = old {
                let id = old.attribute((rel_ns, "id")).ok_or("工作表缺少关系 ID")?;
                let link = relations
                    .children()
                    .find(|node| {
                        relation_kind(*node, "worksheet") && node.attribute("Id") == Some(id)
                    })
                    .ok_or("找不到工作表关系")?;
                let path = target(folder, link)?;
                let data = part(zip.as_mut().ok_or("找不到工作表部件")?, &path)?;
                (path, data)
            } else {
                sheet_id = sheet_id.checked_add(1).ok_or("工作表 ID 超出范围")?;
                let path =
                    reserve_path(&mut used_paths, folder, "worksheets/sheet", &mut next_part);
                let id = link_part(
                    &mut new_links,
                    &mut new_types,
                    rel_ns,
                    "worksheet",
                    folder,
                    &path,
                );
                let _ = write!(
                    new_sheets,
                    r#"<sheet xmlns="{ns}" xmlns:r="{rel_ns}" name="{}" sheetId="{sheet_id}" r:id="{id}"/>"#,
                    escape(&spec.name)
                );
                (
                    path,
                    format!(r#"{XML}<worksheet xmlns="{ns}"><sheetData/></worksheet>"#),
                )
            };
            if parts
                .insert(
                    path,
                    sheet::render(&data, ns, spec, bold, self.auto_width.unwrap_or(true))?,
                )
                .is_some()
            {
                return Err("多个工作表关系指向同一部件".into());
            }
        }

        let mut book_changes = Vec::new();
        if !new_sheets.is_empty() {
            book_changes.push((
                sheets.range(),
                append_children(&workbook, sheets, &new_sheets),
            ));
        }
        let mut rel_changes = Vec::new();
        let mut type_changes = Vec::new();
        for link in relations
            .children()
            .filter(|link| relation_kind(*link, "calcChain"))
        {
            let path = target(folder, link)?;
            if let Some(item) = type_root
                .children()
                .find(|node| node.attribute("PartName") == Some(&format!("/{path}")))
            {
                type_changes.push((item.range(), String::new()));
            }
            removed.insert(path);
            rel_changes.push((link.range(), String::new()));
        }
        if let Some(calc) = child(book, "calcPr") {
            book_changes.push((
                calc.range(),
                set_attribute(&workbook, calc, "fullCalcOnLoad", "1"),
            ));
        } else {
            insert_child(
                &workbook,
                book,
                &mut book_changes,
                &[
                    "oleSize",
                    "customWorkbookViews",
                    "pivotCaches",
                    "smartTagPr",
                    "smartTagTypes",
                    "webPublishing",
                    "fileRecoveryPr",
                    "webPublishObjects",
                    "extLst",
                ],
                format!(r#"<calcPr xmlns="{ns}" fullCalcOnLoad="1"/>"#),
            );
        }

        if !new_links.is_empty() {
            append_at_end(&rels, relations, &mut rel_changes, &new_links);
        }
        if !new_types.is_empty() {
            append_at_end(&types, type_root, &mut type_changes, &new_types);
        }
        parts.insert(workbook_path, patch(&workbook, book_changes)?);
        parts.insert(link_path, patch(&rels, rel_changes)?);
        parts.insert(
            "[Content_Types].xml".to_owned(),
            patch(&types, type_changes)?,
        );
        if zip.is_none() {
            parts.insert("_rels/.rels".to_owned(), root_rel);
        }
        let mut output = ZipWriter::new(Cursor::new(Vec::new()));
        if let Some(zip) = &mut zip {
            output
                .set_raw_comment(zip.comment().into())
                .map_err(display)?;
            for index in 0..zip.len() {
                let entry = zip.by_index_raw(index).map_err(display)?;
                let name = entry.name().map_err(display)?.into_owned();
                if removed.contains(&name) {
                    continue;
                }
                if let Some(updated) = parts.remove(&name) {
                    write_part(&mut output, &name, &updated)?;
                } else {
                    output.raw_copy_file(entry).map_err(display)?;
                }
            }
        }
        for (name, xml) in parts {
            write_part(&mut output, &name, &xml)?;
        }
        output.finish().map(Cursor::into_inner).map_err(display)
    }
}

impl Sheet {
    fn origin(&self) -> Result<(u32, u32), String> {
        address(if self.start.trim().is_empty() {
            "A1"
        } else {
            self.start.trim()
        })
    }
}

fn part(zip: &mut Zip<'_>, path: &str) -> Result<String, String> {
    let bytes = read_expanded(zip.by_name(path).map_err(display)?)?;
    String::from_utf8(bytes).map_err(|_| format!("Excel 部件 {path} 必须使用 UTF-8"))
}

fn parse(xml: &str) -> Result<Document<'_>, String> {
    Document::parse_with_options(
        xml,
        ParsingOptions {
            nodes_limit: 2_000_000,
            ..ParsingOptions::default()
        },
    )
    .map_err(display)
}

fn relation_kind(node: Node<'_, '_>, kind: &str) -> bool {
    named(node, PKG_REL, "Relationship")
        && node
            .attribute("Type")
            .and_then(|value| value.rsplit_once('/'))
            .is_some_and(|(namespace, name)| {
                (namespace == REL || namespace == STRICT_REL) && name == kind
            })
        && node.attribute("TargetMode") != Some("External")
}

fn target(folder: &str, link: Node<'_, '_>) -> Result<String, String> {
    let raw = link.attribute("Target").ok_or("Excel 部件关系缺少地址")?;
    resolve_office_target(folder, raw)
        .map(|value| value.trim_start_matches('/').to_owned())
        .filter(|value| !value.is_empty() && !value.contains(['?', '#', '%']))
        .ok_or_else(|| "Excel 部件关系地址无效".into())
}

fn join(folder: &str, file: &str) -> String {
    if folder.is_empty() {
        file.to_owned()
    } else {
        format!("{folder}/{file}")
    }
}

fn reserve_path(used: &mut HashSet<String>, folder: &str, stem: &str, next: &mut u32) -> String {
    loop {
        let path = join(folder, &format!("{stem}{next}.xml"));
        *next += 1;
        if used.insert(path.clone()) {
            return path;
        }
    }
}

fn link_part(
    links: &mut String,
    types: &mut String,
    rel_ns: &str,
    kind: &str,
    folder: &str,
    path: &str,
) -> String {
    let id = format!("rId{}", uuid::Uuid::new_v4().simple());
    let relative = if folder.is_empty() {
        path
    } else {
        &path[folder.len() + 1..]
    };
    let _ = write!(
        links,
        r#"<Relationship xmlns="{PKG_REL}" Id="{id}" Type="{rel_ns}/{kind}" Target="{}"/>"#,
        escape(relative)
    );
    let _ = write!(
        types,
        r#"<Override xmlns="{CONTENT_TYPES}" PartName="/{}" ContentType="{XLSX_PART}.{kind}+xml"/>"#,
        escape(path)
    );
    id
}

fn named(node: Node<'_, '_>, namespace: &str, name: &str) -> bool {
    node.has_tag_name((namespace, name))
}

fn child<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    let namespace = node.tag_name().namespace()?;
    node.children().find(|node| named(*node, namespace, name))
}

fn number(raw: &str) -> Result<u32, String> {
    raw.parse::<u32>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| format!("Excel 编号无效：{raw}"))
}

fn address(raw: &str) -> Result<(u32, u32), String> {
    let raw = raw.replace('$', "");
    let split = raw
        .find(|ch: char| !ch.is_ascii_alphabetic())
        .unwrap_or(raw.len());
    let (letters, digits) = raw.split_at(split);
    let row = if digits.bytes().all(|byte| byte.is_ascii_digit()) {
        number(digits).unwrap_or_default()
    } else {
        0
    };
    let col = if letters.len() <= 3 {
        letters.bytes().fold(0, |n, ch| {
            n * 26 + u32::from(ch.to_ascii_uppercase() - b'A' + 1)
        })
    } else {
        0
    };
    if (1..=MAX_ROW).contains(&row) && (1..=MAX_COL).contains(&col) {
        Ok((row, col))
    } else {
        Err(format!("Excel 单元格地址无效：{raw}"))
    }
}

fn cell_address(row: u32, col: u32) -> String {
    format!(
        "{}{row}",
        crate::attachments::document::workspace::column_name(col - 1)
    )
}

type Patch = (Range<usize>, String);

fn patch(xml: &str, mut patches: Vec<Patch>) -> Result<String, String> {
    patches.sort_by_key(|(range, _)| (range.start, range.end));
    let mut cursor = 0;
    let mut output = String::with_capacity(xml.len());
    for (range, value) in patches {
        if range.start < cursor {
            return Err("Excel 部件的写入位置重叠".into());
        }
        output.push_str(&xml[cursor..range.start]);
        output.push_str(&value);
        cursor = range.end;
    }
    output.push_str(&xml[cursor..]);
    Ok(output)
}

fn opening(raw: &str) -> usize {
    let mut quote = None;
    for (index, byte) in raw.bytes().enumerate() {
        match (quote, byte) {
            (Some(delimiter), byte) if delimiter == byte => quote = None,
            (None, b'\'' | b'"') => quote = Some(byte),
            (None, b'>') => return index,
            _ => {}
        }
    }
    unreachable!("XML was already parsed")
}

fn replace_children(xml: &str, node: Node<'_, '_>, content: &str) -> String {
    replace_inner(&xml[node.range()], content)
}

fn replace_inner(raw: &str, content: &str) -> String {
    let end = opening(raw);
    if raw.as_bytes()[end - 1] == b'/' {
        let name = raw[1..end - 1].split_ascii_whitespace().next().unwrap();
        format!("{}>{content}</{name}>", &raw[..end - 1])
    } else {
        let close = raw.rfind("</").unwrap();
        format!("{}{content}{}", &raw[..end + 1], &raw[close..])
    }
}

fn content_range(xml: &str, node: Node<'_, '_>) -> Option<Range<usize>> {
    let span = node.range();
    let raw = &xml[span.clone()];
    let end = opening(raw);
    (raw.as_bytes()[end - 1] != b'/')
        .then(|| span.start + end + 1..span.start + raw.rfind("</").unwrap())
}

fn append_children(xml: &str, node: Node<'_, '_>, addition: &str) -> String {
    let children = content_range(xml, node).map_or("", |r| &xml[r]);
    replace_children(xml, node, &format!("{children}{addition}"))
}

fn append_at_end(xml: &str, node: Node<'_, '_>, edits: &mut Vec<Patch>, addition: &str) {
    if let Some(range) = content_range(xml, node) {
        edits.push((range.end..range.end, addition.to_owned()));
    } else {
        edits.push((node.range(), replace_children(xml, node, addition)));
    }
}

fn insert_child(
    xml: &str,
    parent: Node<'_, '_>,
    edits: &mut Vec<Patch>,
    before: &[&str],
    addition: String,
) {
    if let Some(anchor) = parent
        .children()
        .find(|node| before.contains(&node.tag_name().name()))
    {
        let at = anchor.range().start;
        edits.push((at..at, addition));
    } else {
        append_at_end(xml, parent, edits, &addition);
    }
}

fn set_attribute(xml: &str, node: Node<'_, '_>, key: &str, value: &str) -> String {
    let raw = &xml[node.range()];
    let pos = node.range().start;
    if let Some(attr) = node.attribute_node(key) {
        let range = attr.range();
        return format!(
            "{}{key}=\"{}\"{}",
            &raw[..range.start - pos],
            escape(value),
            &raw[range.end - pos..]
        );
    }
    let mut end = opening(raw);
    if raw.as_bytes()[end - 1] == b'/' {
        end -= 1;
    }
    format!("{} {key}=\"{}\"{}", &raw[..end], escape(value), &raw[end..])
}

fn default_styles(ns: &str) -> String {
    format!(
        r#"{XML}<styleSheet xmlns="{ns}">
    <fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>
    <fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>
    <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
    <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
    <cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>
    <cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles>
    </styleSheet>"#
    )
}

fn bold_style(xml: &str, ns: &str) -> Result<(String, usize), String> {
    let document = parse(xml)?;
    let root = document.root_element();
    let fonts = child(root, "fonts").ok_or("Excel 样式表缺少字体")?;
    let xfs = child(root, "cellXfs").ok_or("Excel 样式表缺少单元格样式")?;
    let font_id = fonts
        .children()
        .filter(|node| named(*node, ns, "font"))
        .count();
    let style = xfs.children().filter(|node| named(*node, ns, "xf")).count();
    let bold = format!(r#"<font xmlns="{ns}"><b/><sz val="11"/><name val="Calibri"/></font>"#);
    let base_style = if child(root, "cellStyleXfs").is_some() {
        r#" xfId="0""#
    } else {
        ""
    };
    let xf = format!(
        r#"<xf xmlns="{ns}" numFmtId="0" fontId="{font_id}" fillId="0" borderId="0"{base_style} applyFont="1"/>"#
    );
    let update = |node, extra: &str, count: usize| -> String {
        let content = content_range(xml, node).map_or("", |range| &xml[range]);
        let styled = set_attribute(xml, node, "count", &count.to_string());
        replace_inner(&styled, &format!("{content}{extra}"))
    };
    let updated = patch(
        xml,
        vec![
            (fonts.range(), update(fonts, &bold, font_id + 1)),
            (xfs.range(), update(xfs, &xf, style + 1)),
        ],
    )?;
    Ok((updated, style))
}

#[cfg(test)]
mod tests {
    use calamine::{Data, Reader, Xlsx, open_workbook_from_rs};
    use serde_json::json;

    use super::*;

    fn build(spec: Value, existing: Option<&[u8]>) -> Vec<u8> {
        Workbook::parse(&spec.to_string())
            .unwrap()
            .render(existing)
            .unwrap()
    }

    #[test]
    fn creates_and_updates_workbook_without_rewriting_unlisted_sheets() {
        let initial = build(
            json!({"path":"forecast.xlsx","header_bold":true,"sheets":[
                {"name":"收入","rows":[["名称","金额"],["销售",5],["保留",true],["引用","'=SKU"]]},
                {"name":"Keep","rows":[["=SUM('收入'!B2:B3)"]]}
            ]}),
            None,
        );
        let updated = build(
            json!({"path":"forecast.xlsx","header_bold":true,"sheets":[
                {"name":"收入","mode":"update","start":"$B$2","rows":[[12],[null]]},
                {"name":"Costs","start":"C3","rows":[["=SUM(1,2)"]]}
            ]}),
            Some(&initial),
        );
        let mut workbook = open_workbook_from_rs::<Xlsx<_>, _>(Cursor::new(&updated)).unwrap();
        assert_eq!(workbook.sheet_names(), ["收入", "Keep", "Costs"]);
        let values = workbook.worksheet_range("收入").unwrap();
        assert_eq!(values.get_value((1, 1)), Some(&Data::Float(12.0)));
        assert!(matches!(values.get_value((2, 1)), Some(Data::Empty)));
        assert_eq!(values.get_value((2, 0)), Some(&Data::String("保留".into())));
        assert_eq!(values.get_value((3, 1)), Some(&Data::String("=SKU".into())));
        assert_eq!(
            workbook
                .worksheet_formula("Costs")
                .unwrap()
                .get_value((2, 2))
                .map(String::as_str),
            Some("SUM(1,2)")
        );
        let raw_initial = part(
            &mut checked_zip(&initial).unwrap(),
            "xl/worksheets/sheet3.xml",
        )
        .unwrap();
        let raw_updated = part(
            &mut checked_zip(&updated).unwrap(),
            "xl/worksheets/sheet3.xml",
        )
        .unwrap();
        assert_eq!(raw_updated, raw_initial);
        assert!(raw_updated.contains("SUM("));
        let replaced = build(
            json!({"path":"forecast.xlsx","sheets":[{"name":"收入","rows":[["新值"]]}]}),
            Some(&updated),
        );
        let mut workbook = open_workbook_from_rs::<Xlsx<_>, _>(Cursor::new(&replaced)).unwrap();
        let values = workbook.worksheet_range("收入").unwrap();
        assert_eq!(values.get_value((0, 0)), Some(&Data::String("新值".into())));
        assert!(matches!(values.get_value((1, 1)), None | Some(Data::Empty)));
        assert_eq!(workbook.sheet_names(), ["收入", "Keep", "Costs"]);
    }

    #[test]
    fn refuses_partial_formula_replacement_and_preserves_merged_cell_anchor() {
        let xml = format!(
            r#"<worksheet xmlns="{SHEET_NS}"><sheetData>
            <row r="1"><c r="A1"><f t="array" ref="A1:A2">ROW(A1:A2)</f><v>1</v></c></row>
            <row r="2"><c r="A2"><v>2</v></c></row>
            <row r="4"><c r="B4" t="inlineStr"><is><t>old</t></is></c></row>
            </sheetData><mergeCells><mergeCell ref="B4:C4"/></mergeCells></worksheet>"#
        );
        let spec = |start| {
            serde_json::from_value(
                json!({"name":"Sheet1","mode":"update","start":start,"rows":[["new"]]}),
            )
            .unwrap()
        };
        assert!(sheet::render(&xml, SHEET_NS, &spec("A2"), None, false).is_err());
        let result = sheet::render(&xml, SHEET_NS, &spec("C4"), None, false).unwrap();
        assert!(
            result.contains(r#"r="B4" t="inlineStr""#)
                && result.contains(">new</t>")
                && !result.contains(r#"r="C4""#)
        );
        assert!(result.contains(r#"<mergeCell ref="B4:C4"/>"#));
    }
}
