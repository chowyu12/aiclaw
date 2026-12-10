use std::{
    io::{Cursor, Write},
    path::Path,
};

use quick_xml::escape::escape;
use serde::Deserialize;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use super::display;

mod presentation;
mod word;
mod word_edit;
mod workbook;

const WORD: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const PKG_REL: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const CONTENT_TYPES: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
const XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;
const MAIN: &str = "word/document.xml";

pub(crate) enum OfficeWrite {
    Word(Word),
    EditWord(EditWord),
    Workbook(workbook::Workbook),
    Presentation(presentation::Presentation),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Word {
    path: String,
    content: String,
    #[serde(default)]
    title: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditWord {
    path: String,
    old_text: String,
    new_text: String,
}

impl OfficeWrite {
    pub(crate) fn parse(tool: &str, args: &str) -> Result<Self, String> {
        let bad_args = |_| "无效的 Word 工具参数";
        let input = match tool {
            "write_docx" => {
                let args: Word = serde_json::from_str(args).map_err(bad_args)?;
                validate_xml_text(&args.content, 512 * 1024)?;
                validate_xml_text(&args.title, 4096)?;
                Self::Word(args)
            }
            "edit_docx" => {
                let args: EditWord = serde_json::from_str(args).map_err(bad_args)?;
                validate_xml_text(&args.old_text, 512 * 1024)?;
                validate_xml_text(&args.new_text, 512 * 1024)?;
                if args.old_text.is_empty() || args.old_text.contains(['\r', '\n']) {
                    return Err("old_text 必须非空且不能跨段".into());
                }
                Self::EditWord(args)
            }
            "write_xlsx" => return workbook::Workbook::parse(args).map(Self::Workbook),
            "write_pptx" => return presentation::Presentation::parse(args).map(Self::Presentation),
            _ => return Err("未知的 Office 写入工具".into()),
        };
        let extension = Path::new(input.path())
            .extension()
            .and_then(|ext| ext.to_str());
        if !extension.is_some_and(|ext| {
            ext.eq_ignore_ascii_case("docx")
                || (matches!(&input, Self::EditWord(_)) && ext.eq_ignore_ascii_case("docm"))
        }) {
            return Err("Word 文件扩展名无效".into());
        }
        Ok(input)
    }

    pub(crate) fn path(&self) -> &str {
        match self {
            Self::Word(args) => &args.path,
            Self::EditWord(args) => &args.path,
            Self::Workbook(args) => &args.path,
            Self::Presentation(args) => &args.path,
        }
    }

    pub(crate) fn render(self, before: Option<&[u8]>) -> Result<Vec<u8>, String> {
        match self {
            Self::Word(args) => word::package(&args.content, &args.title),
            Self::EditWord(args) => word_edit::replace(
                before.ok_or("要修改的 Word 文档不存在")?,
                &args.old_text,
                &args.new_text,
            ),
            Self::Workbook(args) => args.render(before),
            Self::Presentation(args) => args.render(),
        }
    }
}

fn validate_xml_text(text: &str, limit: usize) -> Result<(), String> {
    if text.len() > limit || text.chars().any(|ch| matches!(ch, '\0'..='\u{8}' | '\u{B}'..='\u{C}' | '\u{E}'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}')) {
        return Err("Office 内容过长或包含不支持的控制字符".into());
    }
    Ok(())
}

fn write_part(zip: &mut ZipWriter<Cursor<Vec<u8>>>, name: &str, xml: &str) -> Result<(), String> {
    zip.start_file(
        name,
        SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
    )
    .map_err(display)?;
    zip.write_all(xml.as_bytes()).map_err(display)
}

fn core_properties(title: &str) -> String {
    format!(
        r#"{XML}<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>{}</dc:title><dc:creator>AIClaw</dc:creator></cp:coreProperties>"#,
        escape(title)
    )
}

fn run_content(output: &mut String, prefix: &str, namespace: &str, text: &str) {
    use std::fmt::Write;
    for chunk in text.split_inclusive(['\t', '\n']) {
        let content = chunk.trim_end_matches(['\t', '\n']);
        if !content.is_empty() {
            let _ = write!(
                output,
                "<{prefix}t{namespace} xml:space=\"preserve\">{}</{prefix}t>",
                escape(content)
            );
        }
        match chunk.as_bytes().last() {
            Some(b'\t') => {
                let _ = write!(output, "<{prefix}tab{namespace}/>");
            }
            Some(b'\n') => {
                let _ = write!(output, "<{prefix}br{namespace}/>");
            }
            _ => {}
        }
    }
}
