use std::{io::Cursor, ops::Range};

use quick_xml::{NsReader, XmlVersion, events::Event, name::ResolveResult};

use super::{MAIN, WORD, ZipWriter, display, run_content, write_part};
use crate::attachments::document::{append_entity, checked_zip, read_expanded};

const STRICT_WORD: &str = "http://purl.oclc.org/ooxml/wordprocessingml/main";

pub(super) fn replace(bytes: &[u8], old: &str, new: &str) -> Result<Vec<u8>, String> {
    let mut archive = checked_zip(bytes)?;
    let document = read_expanded(archive.by_name(MAIN).map_err(display)?)?;
    let xml = std::str::from_utf8(&document).map_err(|_| "Word 正文必须是 UTF-8 XML")?;
    let updated = replace_xml(xml, old, &new.replace("\r\n", "\n").replace('\r', "\n"))?;
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.set_raw_comment(archive.comment().into())
        .map_err(display)?;
    let mut replaced = false;
    for index in 0..archive.len() {
        let part = archive.by_index_raw(index).map_err(display)?;
        if part.name_raw() == MAIN.as_bytes() {
            if replaced {
                return Err("Word 包包含重名正文".into());
            }
            write_part(&mut zip, MAIN, &updated)?;
            replaced = true;
        } else {
            zip.raw_copy_file(part).map_err(display)?;
        }
    }
    zip.finish().map(Cursor::into_inner).map_err(display)
}

struct Node {
    span: Range<usize>,
    text: Range<usize>,
    namespace: &'static str,
}

struct TextNode {
    start: usize,
    offset: usize,
    namespace: &'static str,
}

#[derive(Default)]
struct Paragraph {
    text: String,
    nodes: Vec<Node>,
}

fn replace_xml(xml: &str, old: &str, new: &str) -> Result<String, String> {
    let mut reader = NsReader::from_str(xml);
    let mut paragraphs = Vec::<Paragraph>::new();
    let mut node = None;
    let mut replacements = None;
    let mut in_body = false;
    loop {
        let start = reader.buffer_position() as usize;
        let (namespace, event) = reader.read_resolved_event().map_err(display)?;
        let word_namespace = match namespace {
            ResolveResult::Bound(namespace) if namespace.as_ref() == WORD => Some(WORD),
            ResolveResult::Bound(namespace) if namespace.as_ref() == STRICT_WORD => {
                Some(STRICT_WORD)
            }
            _ => None,
        };
        match event {
            Event::Start(tag) if word_namespace.is_some() => match tag.local_name().as_ref() {
                "body" => in_body = true,
                "p" if in_body => {
                    if let Some(outer) = paragraphs.last_mut() {
                        outer.text.push('\n');
                    }
                    paragraphs.push(Paragraph::default());
                }
                "t" if !paragraphs.is_empty() => {
                    node = Some(TextNode {
                        start,
                        offset: paragraphs.last().unwrap().text.len(),
                        namespace: word_namespace.unwrap(),
                    });
                }
                "br" | "cr" | "tab" | "drawing" | "object" => {
                    if let Some(paragraph) = paragraphs.last_mut() {
                        mark_boundary(paragraph, tag.local_name().as_ref());
                    }
                }
                _ => {}
            },
            Event::Empty(tag) if word_namespace.is_some() => {
                if let Some(paragraph) = paragraphs.last_mut() {
                    mark_boundary(paragraph, tag.local_name().as_ref());
                }
            }
            Event::End(tag) if word_namespace.is_some() => match tag.local_name().as_ref() {
                "t" => {
                    if let Some(open) = node.take()
                        && let Some(paragraph) = paragraphs.last_mut()
                    {
                        paragraph.nodes.push(Node {
                            span: open.start..reader.buffer_position() as usize,
                            text: open.offset..paragraph.text.len(),
                            namespace: open.namespace,
                        });
                    }
                }
                "p" => {
                    if let Some(paragraph) = paragraphs.pop()
                        && let Some(start) = paragraph.text.find(old)
                    {
                        let check =
                            start + old.chars().next().ok_or("old_text 不能为空")?.len_utf8();
                        if replacements.is_some() || paragraph.text[check..].contains(old) {
                            return Err("old_text 在正文中出现多次，请补充上下文".into());
                        }
                        replacements = Some(paragraph.replacements(start..start + old.len(), new)?);
                    }
                }
                "body" => in_body = false,
                _ => {}
            },
            Event::Text(value) if node.is_some() => {
                if let Some(paragraph) = paragraphs.last_mut() {
                    paragraph
                        .text
                        .push_str(&value.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Event::CData(value) if node.is_some() => {
                if let Some(paragraph) = paragraphs.last_mut() {
                    paragraph
                        .text
                        .push_str(&value.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Event::GeneralRef(value) if node.is_some() => {
                if let Some(paragraph) = paragraphs.last_mut() {
                    append_entity(&mut paragraph.text, value)?;
                }
            }
            Event::DocType(_) => return Err("Word 文档包含不支持的 XML 文档类型声明".into()),
            Event::Eof => break,
            _ => {}
        }
    }
    if !paragraphs.is_empty() || in_body {
        return Err("Word 正文 XML 不完整".into());
    }
    let replacements = replacements.ok_or("Word 正文中找不到 old_text")?;
    let mut output = String::with_capacity(xml.len());
    let mut cursor = 0;
    for (span, replacement) in replacements {
        output.push_str(&xml[cursor..span.start]);
        output.push_str(&replacement);
        cursor = span.end;
    }
    output.push_str(&xml[cursor..]);
    Ok(output)
}

fn mark_boundary(paragraph: &mut Paragraph, tag: &str) {
    match tag {
        "br" | "cr" | "drawing" | "object" => paragraph.text.push('\n'),
        "tab" => paragraph.text.push('\t'),
        _ => {}
    }
}

impl Paragraph {
    fn replacements(
        &self,
        found: Range<usize>,
        new: &str,
    ) -> Result<Vec<(Range<usize>, String)>, String> {
        let mut edits = Vec::new();
        let mut consumed = 0;
        for node in &self.nodes {
            let begin = node.text.start.max(found.start);
            let end = node.text.end.min(found.end);
            if begin >= end {
                continue;
            }
            let mut text = self.text[node.text.start..begin].to_owned();
            if edits.is_empty() {
                text.push_str(new);
            }
            text.push_str(&self.text[end..node.text.end]);
            let mut xml = String::new();
            let namespace = format!(" xmlns:aic=\"{}\"", node.namespace);
            run_content(&mut xml, "aic:", &namespace, &text);
            edits.push((node.span.clone(), xml));
            consumed += end - begin;
        }
        if consumed != found.len() {
            return Err("old_text 包含无法在文本节点中替换的制表或对象".into());
        }
        Ok(edits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ambiguous_matches_and_preserves_paragraph_boundaries() {
        let xml = format!(
            r#"<d:document xmlns:d="{WORD}"><d:body>
            <d:p><d:r><d:t>甲甲甲</d:t><d:br></d:br><d:t>乙</d:t></d:r></d:p>
            <d:p><d:r><d:t>丙&amp;丁</d:t></d:r></d:p>
        </d:body></d:document>"#
        );
        assert!(replace_xml(&xml, "甲甲", "雪").is_err());
        assert!(replace_xml(&xml, "甲乙", "雪").is_err());
        assert!(replace_xml(&xml, "乙丙", "雪").is_err());
        let changed = replace_xml(&xml, "丙&丁", "雪<风").unwrap();
        assert!(changed.contains("<d:t>甲甲甲</d:t>") && changed.contains("雪&lt;风"));
    }
}
