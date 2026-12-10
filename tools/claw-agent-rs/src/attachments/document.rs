use std::io::{Cursor, Read};

use calamine::{Reader as WorkbookReader, Xls, Xlsx, open_workbook_from_rs};
use flate2::read::MultiGzDecoder;
use quick_xml::{Reader, XmlVersion, events::Event};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX_EXPANDED: u64 = 64 * 1024 * 1024;
const MAX_TEXT: usize = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 512;
const MAX_PAGE: usize = 128 * 1024;
const DOCUMENTS: &[&str] = &["pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx"];
const ARCHIVES: &[&str] = &["zip", "7z", "rar", "tar", "gz", "tgz"];
const TEXT: &[&str] = &[
    "txt",
    "md",
    "markdown",
    "json",
    "jsonl",
    "yaml",
    "yml",
    "toml",
    "ini",
    "conf",
    "env",
    "csv",
    "tsv",
    "log",
    "sql",
    "sh",
    "bash",
    "zsh",
    "py",
    "go",
    "rs",
    "java",
    "kt",
    "c",
    "h",
    "cc",
    "cpp",
    "hpp",
    "cs",
    "rb",
    "php",
    "swift",
    "ts",
    "tsx",
    "js",
    "jsx",
    "mjs",
    "cjs",
    "vue",
    "css",
    "scss",
    "less",
    "html",
    "htm",
    "xml",
    "svg",
    "gradle",
    "properties",
    "diff",
    "patch",
    "gitignore",
    "dockerfile",
    "makefile",
];

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Query {
    pub attachment_id: Option<String>,
    mode: Option<Mode>,
    section: Option<usize>,
    member: Option<String>,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

#[derive(Deserialize, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
enum Mode {
    #[default]
    Index,
    Read,
}

#[derive(Serialize)]
struct Section {
    number: usize,
    kind: &'static str,
    label: String,
}

#[derive(Serialize)]
struct Member {
    name: String,
    size: u64,
    supported: bool,
}

fn extension(name: &str) -> String {
    name.rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub(super) fn can_store(name: &str) -> bool {
    let extension = extension(name);
    DOCUMENTS.contains(&extension.as_str())
        || ARCHIVES.contains(&extension.as_str())
        || TEXT.contains(&extension.as_str())
}

pub(super) fn parse(name: &str, bytes: &[u8], query: &Query) -> Result<Value, String> {
    if query.section == Some(0) || query.limit == Some(0) {
        return Err("附件范围无效".into());
    }
    match extension(name).as_str() {
        "zip" => zip_contents(bytes, query),
        "tar" => tar_contents(Cursor::new(bytes), query),
        "gz" | "tgz" => gzip_contents(name, bytes, query),
        "rar" | "7z" => Err("此附件已保存原件，Rust 内核暂不支持读取这种压缩格式".into()),
        _ if query.member.is_some() => Err("只有压缩包支持指定成员".into()),
        _ => document(name, bytes, query),
    }
}

fn document(name: &str, bytes: &[u8], query: &Query) -> Result<Value, String> {
    let ext = extension(name);
    match ext.as_str() {
        "pdf" => pdf(bytes, query),
        "docx" | "pptx" => office(bytes, query, ext == "pptx"),
        "xls" => spreadsheet::<Xls<_>>(bytes, query),
        "xlsx" => {
            checked_zip(bytes)?;
            spreadsheet::<Xlsx<_>>(bytes, query)
        }
        "doc" | "ppt" => Err("此附件已保存原件，转换为 DOCX 或 PPTX 后可读取内容".into()),
        _ if TEXT.contains(&ext.as_str()) => {
            let text = decode_text(bytes)?;
            sections(query, "text", vec![name.into()], |_| Ok(text))
        }
        _ => Err("不支持读取这种附件格式".into()),
    }
}

fn pdf(bytes: &[u8], query: &Query) -> Result<Value, String> {
    let pdf = lopdf::Document::load_mem_with_options(
        bytes,
        lopdf::LoadOptions {
            max_decompressed_size: Some(MAX_EXPANDED as usize),
            ..Default::default()
        },
    )
    .map_err(display)?;
    let pages = pdf.get_pages().into_keys().collect::<Vec<_>>();
    sections(
        query,
        "page",
        pages.iter().map(|page| format!("Page {page}")).collect(),
        |index| {
            let text = pdf
                .extract_text_with_limit(&[pages[index]], MAX_TEXT)
                .map_err(display)?;
            if text.trim().is_empty() {
                return Err("此 PDF 页没有可提取的文字，扫描页需要 OCR".into());
            }
            Ok(text)
        },
    )
}

fn spreadsheet<'a, R: WorkbookReader<Cursor<&'a [u8]>>>(
    bytes: &'a [u8],
    query: &Query,
) -> Result<Value, String>
where
    R::Error: std::fmt::Display,
{
    let mut workbook = open_workbook_from_rs::<R, _>(Cursor::new(bytes)).map_err(display)?;
    let names = workbook.sheet_names();
    sections(query, "sheet", names.clone(), |index| {
        let cells = workbook.worksheet_range(&names[index]).map_err(display)?;
        let mut output = String::new();
        for row in cells.rows() {
            for (column, cell) in row.iter().enumerate() {
                if column > 0 {
                    output.push('\t');
                }
                let value = match cell {
                    calamine::Data::DateTime(date) => date
                        .as_datetime()
                        .map(|date| date.to_string())
                        .unwrap_or_else(|| cell.to_string()),
                    _ => cell.to_string(),
                };
                if output.len().saturating_add(value.len()) > MAX_TEXT {
                    return Err("工作表正文超过读取上限".into());
                }
                output.push_str(&value);
            }
            output.push('\n');
        }
        Ok(output)
    })
}

fn office(bytes: &[u8], query: &Query, slides: bool) -> Result<Value, String> {
    let mut zip = checked_zip(bytes)?;
    let mut parts = if slides {
        slide_order(&mut zip)?
    } else {
        let mut parts = vec!["word/document.xml".into()];
        let mut supplemental = zip
            .file_names()
            .collect::<Result<Vec<_>, _>>()
            .map_err(display)?
            .into_iter()
            .filter(|name| {
                ["word/header", "word/footer"]
                    .iter()
                    .any(|prefix| numbered_part(name, prefix).is_some())
                    || matches!(name.as_ref(), "word/footnotes.xml" | "word/endnotes.xml")
            })
            .map(std::borrow::Cow::into_owned)
            .collect::<Vec<_>>();
        supplemental.sort();
        parts.extend(supplemental);
        parts
    };
    if parts.is_empty() {
        return Err("文档没有可读取的内容".into());
    }
    parts.truncate(MAX_ENTRIES);
    let labels = if slides {
        (1..=parts.len())
            .map(|number| format!("Slide {number}"))
            .collect()
    } else {
        parts
            .iter()
            .map(|part| part.trim_start_matches("word/").to_owned())
            .collect()
    };
    sections(
        query,
        if slides { "slide" } else { "part" },
        labels,
        |index| {
            let item = zip.by_name(&parts[index]).map_err(display)?;
            extract_xml(&read_expanded(item)?, slides)
        },
    )
}

fn slide_order(zip: &mut zip::ZipArchive<Cursor<&[u8]>>) -> Result<Vec<String>, String> {
    let presentation = read_expanded(zip.by_name("ppt/presentation.xml").map_err(display)?)?;
    let relationships = read_expanded(
        zip.by_name("ppt/_rels/presentation.xml.rels")
            .map_err(display)?,
    )?;
    let mut targets = std::collections::HashMap::new();
    let mut reader = Reader::from_reader(relationships.as_slice());
    loop {
        match reader.read_event().map_err(display)? {
            Event::Start(tag) | Event::Empty(tag)
                if tag.local_name().as_ref() == "Relationship" =>
            {
                let mut id = None;
                let mut target = None;
                let mut external = false;
                for attr in tag.attributes() {
                    let attr = attr.map_err(display)?;
                    match attr.key.as_ref() {
                        "Id" => {
                            id = Some(
                                attr.normalized_value(XmlVersion::Implicit1_0)
                                    .map_err(display)?
                                    .into_owned(),
                            )
                        }
                        "Target" => {
                            target = Some(
                                attr.normalized_value(XmlVersion::Implicit1_0)
                                    .map_err(display)?
                                    .into_owned(),
                            )
                        }
                        "TargetMode" => external = attr.value.as_ref() == "External",
                        _ => {}
                    }
                }
                if !external && let (Some(id), Some(path)) = (id, target) {
                    let path = if path.starts_with('/') {
                        path.trim_start_matches('/').into()
                    } else {
                        format!("ppt/{path}")
                    };
                    if numbered_part(&path, "ppt/slides/slide").is_some() {
                        targets.insert(id, path);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let mut reader = Reader::from_reader(presentation.as_slice());
    let mut slides = Vec::new();
    loop {
        match reader.read_event().map_err(display)? {
            Event::Start(tag) | Event::Empty(tag) if tag.local_name().as_ref() == "sldId" => {
                let relation = tag
                    .attributes()
                    .filter_map(Result::ok)
                    .find(|attr| {
                        attr.key.as_ref().contains(':') && attr.key.local_name().as_ref() == "id"
                    })
                    .ok_or("幻灯片缺少关系记录")?;
                let id = relation
                    .normalized_value(XmlVersion::Implicit1_0)
                    .map_err(display)?;
                slides.push(targets.get(id.as_ref()).ok_or("幻灯片关系无效")?.clone());
                if slides.len() > MAX_ENTRIES {
                    return Err("幻灯片数量超过上限".into());
                }
            }
            Event::Eof => return Ok(slides),
            _ => {}
        }
    }
}

fn numbered_part(name: &str, prefix: &str) -> Option<usize> {
    name.strip_prefix(prefix)?
        .strip_suffix(".xml")?
        .parse()
        .ok()
}

fn extract_xml(bytes: &[u8], slides: bool) -> Result<String, String> {
    let mut reader = Reader::from_reader(bytes);
    let mut output = String::new();
    let mut text = false;
    loop {
        match reader.read_event().map_err(display)? {
            Event::Start(tag) if tag.local_name().as_ref() == "t" => text = true,
            Event::End(tag) if tag.local_name().as_ref() == "t" => text = false,
            Event::Text(value) if text => {
                output.push_str(&value.xml_content(XmlVersion::Implicit1_0))
            }
            Event::CData(value) if text => {
                output.push_str(&value.xml_content(XmlVersion::Implicit1_0))
            }
            Event::GeneralRef(value) if text => {
                if let Some(character) = value.resolve_char_ref().map_err(display)? {
                    output.push(character);
                } else {
                    let entity = value.as_ref();
                    output.push_str(
                        quick_xml::escape::resolve_predefined_entity(entity)
                            .ok_or("文档包含未知的 XML 实体")?,
                    );
                }
            }
            Event::End(tag) if tag.local_name().as_ref() == "p" => output.push('\n'),
            Event::Empty(tag) if !slides && tag.local_name().as_ref() == "tab" => output.push('\t'),
            Event::Empty(tag) if tag.local_name().as_ref() == "br" => output.push('\n'),
            Event::DocType(_) => return Err("文档包含不支持的 XML 文档类型声明".into()),
            Event::Eof => return Ok(output),
            _ => {}
        }
        if output.len() > MAX_TEXT {
            return Err("文档正文超过读取上限".into());
        }
    }
}

fn sections(
    query: &Query,
    kind: &'static str,
    labels: Vec<String>,
    read: impl FnOnce(usize) -> Result<String, String>,
) -> Result<Value, String> {
    if query.mode == Some(Mode::Read) {
        let index = query.section.unwrap_or(1) - 1;
        if index >= labels.len() {
            return Err("附件分段不存在".into());
        }
        return text_page(&read(index)?, query);
    }
    let sections = labels
        .into_iter()
        .enumerate()
        .map(|(index, label)| Section {
            number: index + 1,
            kind,
            label,
        })
        .collect::<Vec<_>>();
    list_page("sections", sections, query)
}

fn checked_zip(bytes: &[u8]) -> Result<zip::ZipArchive<Cursor<&[u8]>>, String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(display)?;
    if archive.len() > MAX_ENTRIES {
        return Err("压缩包条目超过上限".into());
    }
    let mut size = 0u64;
    for index in 0..archive.len() {
        let file = archive.by_index_raw(index).map_err(display)?;
        size = size.saturating_add(file.size());
        if size > MAX_EXPANDED {
            return Err("压缩包解压大小超过上限".into());
        }
    }
    Ok(archive)
}

fn zip_contents(bytes: &[u8], query: &Query) -> Result<Value, String> {
    let mut archive = checked_zip(bytes)?;
    let mut members = Vec::new();
    let mut selected = None;
    for index in 0..archive.len() {
        let entry = archive.by_index_raw(index).map_err(display)?;
        if !entry.is_file() || entry.is_symlink() || entry.enclosed_name().is_none() {
            continue;
        }
        let name = entry.name().map_err(display)?.into_owned();
        let supported = document_supported(&name);
        if query.member.as_deref() == Some(&name) {
            if selected.is_some() {
                return Err("压缩包包含重名成员".into());
            }
            if !supported {
                return Err("不支持读取这个压缩包成员".into());
            }
            selected = Some(index);
        }
        members.push(Member {
            name,
            size: entry.size(),
            supported,
        });
    }
    if let Some(index) = selected {
        let member = archive.by_index(index).map_err(display)?;
        let name = member.name().map_err(display)?.into_owned();
        return document(&name, &read_expanded(member)?, query);
    }
    member_index(members, query)
}

fn tar_contents(reader: impl Read, query: &Query) -> Result<Value, String> {
    let mut archive = tar::Archive::new(reader);
    let mut members = Vec::new();
    let mut selected = None;
    for (index, entry) in archive.entries().map_err(display)?.enumerate() {
        let entry = entry.map_err(display)?;
        if index >= MAX_ENTRIES
            || entry.raw_file_position().saturating_add(entry.size()) > MAX_EXPANDED
        {
            return Err("压缩包解压大小或条目数超过上限".into());
        }
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let name = entry.path().map_err(display)?.into_owned();
        if name.is_absolute()
            || name.components().any(|part| {
                !matches!(
                    part,
                    std::path::Component::Normal(_) | std::path::Component::CurDir
                )
            })
        {
            continue;
        }
        let Some(name) = name.to_str() else {
            continue;
        };
        let name = name.to_owned();
        let supported = document_supported(&name);
        let size = entry.size();
        if query.member.as_deref() == Some(&name) {
            if selected.is_some() {
                return Err("压缩包包含重名成员".into());
            }
            if !supported {
                return Err("不支持读取这个压缩包成员".into());
            }
            selected = Some((name.clone(), read_expanded(entry)?));
        }
        members.push(Member {
            name,
            size,
            supported,
        });
    }
    if let Some((name, bytes)) = selected {
        return document(&name, &bytes, query);
    }
    member_index(members, query)
}

fn gzip_contents(name: &str, bytes: &[u8], query: &Query) -> Result<Value, String> {
    let contents = read_expanded(MultiGzDecoder::new(bytes))?;
    let (name, suffix) = name.rsplit_once('.').ok_or("压缩文件名无效")?;
    if suffix.eq_ignore_ascii_case("tgz")
        || extension(name) == "tar"
        || contents.get(257..262) == Some(b"ustar")
    {
        return tar_contents(Cursor::new(contents), query);
    }
    let supported = document_supported(name);
    if query.member.as_deref() == Some(name) {
        return document(name, &contents, query);
    }
    member_index(
        vec![Member {
            name: name.into(),
            size: contents.len() as u64,
            supported,
        }],
        query,
    )
}

fn member_index(members: Vec<Member>, query: &Query) -> Result<Value, String> {
    if query.member.is_some() {
        return Err("压缩包成员不存在".into());
    }
    if query.mode == Some(Mode::Read) {
        return Err("请指定压缩包成员名称".into());
    }
    list_page("members", members, query)
}

fn document_supported(name: &str) -> bool {
    let ext = extension(name);
    TEXT.contains(&ext.as_str()) || matches!(ext.as_str(), "pdf" | "docx" | "pptx" | "xls" | "xlsx")
}

fn read_expanded(input: impl Read) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    input
        .take(MAX_EXPANDED + 1)
        .read_to_end(&mut bytes)
        .map_err(display)?;
    if bytes.len() as u64 > MAX_EXPANDED {
        return Err("压缩包解压大小超过上限".into());
    }
    Ok(bytes)
}

fn decode_text(bytes: &[u8]) -> Result<String, String> {
    if let Some((bom, content)) = bytes.split_at_checked(2)
        && [b"\xff\xfe", b"\xfe\xff"]
            .iter()
            .any(|candidate| *candidate == bom)
    {
        if content.len() % 2 != 0 {
            return Err("UTF-16 附件编码无效".into());
        }
        return char::decode_utf16(content.chunks_exact(2).map(|pair| {
            let pair = [pair[0], pair[1]];
            if bom[0] == 0xff {
                u16::from_le_bytes(pair)
            } else {
                u16::from_be_bytes(pair)
            }
        }))
        .collect::<Result<String, _>>()
        .map_err(display);
    }
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if bytes.contains(&0) {
        return Err("二进制文件无法作为文本读取".into());
    }
    String::from_utf8(bytes.to_vec()).map_err(display)
}

fn list_page(key: &str, values: Vec<impl Serialize>, query: &Query) -> Result<Value, String> {
    let offset = query.offset.unwrap_or(0);
    let limit = query.limit.unwrap_or(50).min(100);
    let count = values.len();
    let rows = values
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect::<Vec<_>>();
    let mut page = json!({key:rows,"total":count,"text":"","truncated":offset.saturating_add(rows.len()) < count});
    if page["truncated"] == true {
        page["nextOffset"] = json!(offset + rows.len());
    }
    Ok(page)
}

fn text_page(text: &str, query: &Query) -> Result<Value, String> {
    let offset = query.offset.unwrap_or(0);
    let limit = query.limit.unwrap_or(MAX_PAGE).min(MAX_PAGE);
    if !text.is_char_boundary(offset) {
        return Err("正文偏移无效，请使用上一页返回的 nextOffset".into());
    }
    let end = text.floor_char_boundary(offset.saturating_add(limit).min(text.len()));
    let end = if end == offset {
        text.ceil_char_boundary(offset.saturating_add(limit).min(text.len()))
    } else {
        end
    };
    let mut result =
        json!({"text":&text[offset..end],"truncated":end < text.len(),"total":text.len()});
    if end < text.len() {
        result["nextOffset"] = json!(end);
    }
    Ok(result)
}

fn display(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn pack(files: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, text) in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn read() -> Query {
        Query {
            mode: Some(Mode::Read),
            ..Default::default()
        }
    }

    #[test]
    fn reads_word_parts_and_presentation_order() {
        let word = pack(&[
            (
                "word/document.xml",
                r#"<w:body><w:p><w:t>文档 &amp; &#x6587;</w:t><w:tab/><w:t>表格</w:t></w:p></w:body>"#,
            ),
            ("word/header1.xml", "<w:p><w:t>标题</w:t></w:p>"),
        ]);
        let index = parse("file.docx", &word, &Query::default()).unwrap();
        assert_eq!(index["sections"][1]["label"], "header1.xml");
        assert_eq!(
            parse("file.docx", &word, &read()).unwrap()["text"],
            "文档 & 文\t表格\n"
        );
        assert_eq!(
            parse(
                "file.docx",
                &word,
                &Query {
                    section: Some(2),
                    ..read()
                }
            )
            .unwrap()["text"],
            "标题\n"
        );

        let slides = pack(&[
            (
                "ppt/presentation.xml",
                r#"<p:sldIdLst><p:sldId r:id="r2"/><p:sldId r:id="r1"/></p:sldIdLst>"#,
            ),
            (
                "ppt/_rels/presentation.xml.rels",
                r#"<Relationships><Relationship Id="r1" Target="slides/slide1.xml"/><Relationship Id="r2" Target="slides/slide2.xml"/></Relationships>"#,
            ),
            ("ppt/slides/slide1.xml", "<a:p><a:t>第二页</a:t></a:p>"),
            ("ppt/slides/slide2.xml", "<a:p><a:t>第一页</a:t></a:p>"),
        ]);
        assert_eq!(
            parse("file.pptx", &slides, &read()).unwrap()["text"],
            "第一页\n"
        );
        let broken = pack(&[(
            "word/document.xml",
            "<!DOCTYPE x [<!ENTITY r 'unsafe'>]><x/>",
        )]);
        assert!(parse("file.docx", &broken, &read()).is_err());
    }

    #[test]
    fn lists_zip_members_and_paginates_utf8() {
        let bytes = pack(&[("docs/notes.txt", "甲乙丙"), ("skip.bin", "unavailable")]);
        let index = parse("file.zip", &bytes, &Query::default()).unwrap();
        assert_eq!(index["members"][0]["name"], "docs/notes.txt");
        assert_eq!(index["members"][1]["supported"], false);
        let query = Query {
            member: Some("docs/notes.txt".into()),
            limit: Some(4),
            ..read()
        };
        let page = parse("file.zip", &bytes, &query).unwrap();
        assert_eq!(page["text"], "甲");
        assert_eq!(page["nextOffset"], 3);
        let second = parse(
            "file.zip",
            &bytes,
            &Query {
                offset: Some(3),
                ..query
            },
        )
        .unwrap();
        assert_eq!(second["text"], "乙");
        assert!(
            parse(
                "file.zip",
                &bytes,
                &Query {
                    member: Some("missing.txt".into()),
                    ..read()
                }
            )
            .is_err()
        );
    }

    #[test]
    fn reads_tar_and_gzip_without_extracting_members_to_disk() {
        let mut archive = tar::Builder::new(Vec::new());
        let content = "归档正文".as_bytes();
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o600);
        header.set_size(content.len() as u64);
        archive
            .append_data(&mut header, "docs/note.txt", content)
            .unwrap();
        let tar = archive.into_inner().unwrap();
        let index = parse("archive.tar", &tar, &Query::default()).unwrap();
        assert_eq!(index["members"][0]["name"], "docs/note.txt");

        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&tar).unwrap();
        let gzip = gzip.finish().unwrap();
        let query = Query {
            member: Some("docs/note.txt".into()),
            ..read()
        };
        assert_eq!(
            parse("archive.tgz", &gzip, &query).unwrap()["text"],
            "归档正文"
        );
    }

    #[test]
    fn reads_excel_cached_values_and_legacy_spreadsheet() {
        let xlsx = pack(&[
            (
                "_rels/.rels",
                r#"<Relationships><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
            ),
            (
                "xl/workbook.xml",
                r#"<workbook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="收入" sheetId="1" r:id="r1" /></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<Relationships><Relationship Id="r1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<worksheet><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>金额</t></is></c><c r="B1"><f>1+1</f><v>2</v></c></row></sheetData></worksheet>"#,
            ),
        ]);
        assert_eq!(
            parse("income.xlsx", &xlsx, &Query::default()).unwrap()["sections"][0]["label"],
            "收入"
        );
        assert_eq!(
            parse("income.xlsx", &xlsx, &read()).unwrap()["text"],
            "金额\t2\n"
        );
        let xls = include_bytes!("../../../../scripts/fixtures/document-attachments/sample.xls");
        assert!(
            parse("sample.xls", xls, &Query::default()).unwrap()["total"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert!(
            !parse("sample.xls", xls, &read()).unwrap()["text"]
                .as_str()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn reads_pdf_page_text() {
        use lopdf::{Document, Object, Stream, dictionary};
        let mut pdf = Document::with_version("1.4");
        let pages = pdf.new_object_id();
        let font = pdf.add_object(dictionary! {"Type"=>"Font","Subtype"=>"Type1","BaseFont"=>"Helvetica","Encoding"=>"WinAnsiEncoding"});
        let contents = pdf.add_object(Stream::new(
            dictionary! {},
            b"BT /F1 12 Tf 20 100 Td (PDF attachment works) Tj ET".to_vec(),
        ));
        let page = pdf.add_object(dictionary! {"Type"=>"Page","Parent"=>pages,"MediaBox"=>vec![0.into(),0.into(),300.into(),200.into()],
            "Resources"=>dictionary!{"Font"=>dictionary!{"F1"=>font}},"Contents"=>contents});
        pdf.objects.insert(
            pages,
            Object::Dictionary(
                dictionary! {"Type"=>"Pages","Kids"=>vec![Object::Reference(page)],"Count"=>1},
            ),
        );
        let catalog = pdf.add_object(dictionary! {"Type"=>"Catalog","Pages"=>pages});
        pdf.trailer.set("Root", catalog);
        let mut bytes = Vec::new();
        pdf.save_to(&mut bytes).unwrap();
        assert_eq!(
            parse("sample.pdf", &bytes, &Query::default()).unwrap()["sections"][0]["kind"],
            "page"
        );
        assert!(
            parse("sample.pdf", &bytes, &read()).unwrap()["text"]
                .as_str()
                .unwrap()
                .contains("PDF attachment works")
        );
    }
}
