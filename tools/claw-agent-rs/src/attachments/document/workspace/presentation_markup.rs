use std::fmt::Write;

use roxmltree::{Document, Node, ParsingOptions};

use super::{MAX_TEXT, OfficeContent, extract_xml, table_cell};

pub(super) fn slide(bytes: &[u8], number: usize) -> Result<String, String> {
    let doc = std::str::from_utf8(bytes).ok().and_then(|xml| {
        Document::parse_with_options(
            xml,
            ParsingOptions {
                nodes_limit: 500_000,
                ..ParsingOptions::default()
            },
        )
        .ok()
    });
    let root = doc.as_ref().map(Document::root_element);
    let tree = root
        .and_then(|root| child(root, "cSld"))
        .and_then(|slide| child(slide, "spTree"));
    let Some(tree) = tree else {
        // Some older documents supply a fragment containing only text runs.
        let body = extract_xml(bytes, OfficeContent::Slide)?;
        return Ok(format!("## Slide {number}\n\n{}", body.trim()));
    };

    let mut body = String::new();
    let mut title = String::new();
    let mut current = tree.first_element_child();
    let mut parents = Vec::new();
    loop {
        let node = match current {
            Some(node) => node,
            None => {
                if let Some(sibling) = parents.pop() {
                    current = sibling;
                    continue;
                }
                break;
            }
        };
        current = node.next_sibling_element();
        match node.tag_name().name() {
            "grpSp" | "AlternateContent" => {
                let group = if node.has_tag_name("AlternateContent") {
                    child(node, "Choice").or_else(|| child(node, "Fallback"))
                } else {
                    Some(node)
                };
                if let Some(group) = group {
                    parents.push(current);
                    current = group.first_element_child();
                }
            }
            "sp" => shape(node, &mut title, &mut body),
            "graphicFrame" => {
                if let Some(table) = child(node, "graphic")
                    .and_then(|graphic| child(graphic, "graphicData"))
                    .and_then(|data| child(data, "tbl"))
                {
                    append_table(table, &mut body)?;
                }
            }
            _ => {}
        }
        if body.len() + title.len() > MAX_TEXT {
            return Err("幻灯片正文超过读取上限".into());
        }
    }
    let mut output = format!("## Slide {number}");
    if !title.is_empty() {
        let _ = write!(output, ": {}", title.replace('\n', " "));
    }
    if root
        .and_then(|root| root.attribute("show"))
        .is_some_and(|show| matches!(show, "0" | "false"))
    {
        output.push_str(" (hidden)");
    }
    output.push_str("\n\n");
    output.push_str(body.trim_end());
    Ok(output)
}

fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children().find(|child| child.has_tag_name(name))
}

fn shape(node: Node<'_, '_>, title: &mut String, body: &mut String) {
    let placeholder = child(node, "nvSpPr")
        .and_then(|props| child(props, "nvPr"))
        .and_then(|props| child(props, "ph"));
    let kind = placeholder
        .and_then(|props| props.attribute("type"))
        .unwrap_or_default();
    if matches!(kind, "sldNum" | "dt" | "ftr" | "hdr" | "sldImg") {
        return;
    }
    let Some(text_box) = child(node, "txBody") else {
        return;
    };
    let paragraphs = paragraphs(text_box);
    if title.is_empty() && matches!(kind, "title" | "ctrTitle") {
        *title = paragraphs
            .into_iter()
            .map(|(text, _, _)| text)
            .collect::<Vec<_>>()
            .join(" ");
        return;
    }
    for (text, level, bullet) in paragraphs {
        let marked = bullet
            .unwrap_or(placeholder.is_some() && !matches!(kind, "title" | "ctrTitle" | "subTitle"));
        if marked {
            let _ = write!(body, "{}- ", "  ".repeat(level));
        }
        let _ = writeln!(body, "{text}");
    }
}

fn paragraphs(body: Node<'_, '_>) -> Vec<(String, usize, Option<bool>)> {
    let mut result = Vec::new();
    for paragraph in body.children().filter(|node| node.has_tag_name("p")) {
        let mut text = String::new();
        for part in paragraph.children() {
            if part.has_tag_name("br") {
                text.push('\n');
            } else if (part.has_tag_name("r") || part.has_tag_name("fld"))
                && let Some(value) = child(part, "t").and_then(|value| value.text())
            {
                text.push_str(value);
            }
        }
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let style = child(paragraph, "pPr");
        let level = style
            .and_then(|node| node.attribute("lvl"))
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0)
            .min(8);
        let bullet = style.and_then(|node| {
            node.children()
                .find_map(|child| match child.tag_name().name() {
                    "buNone" => Some(false),
                    "buChar" | "buAutoNum" | "buBlip" => Some(true),
                    _ => None,
                })
        });
        result.push((text.to_owned(), level, bullet));
    }
    result
}

fn append_table(table: Node<'_, '_>, body: &mut String) -> Result<(), String> {
    let rows = table
        .children()
        .filter(|node| node.has_tag_name("tr"))
        .map(|row| {
            row.children()
                .filter(|node| node.has_tag_name("tc"))
                .map(|cell| {
                    let text = child(cell, "txBody").map_or_else(String::new, |text| {
                        paragraphs(text)
                            .into_iter()
                            .map(|(text, _, _)| text)
                            .collect::<Vec<_>>()
                            .join(" ")
                    });
                    table_cell(&text)
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    if width == 0 {
        return Ok(());
    }
    if width.saturating_mul(rows.len()).saturating_mul(3) > MAX_TEXT {
        return Err("幻灯片表格超过读取上限".into());
    }
    body.push('\n');
    for (index, mut row) in rows.into_iter().enumerate() {
        row.resize(width, String::new());
        let _ = writeln!(body, "| {} |", row.join(" | "));
        if index == 0 {
            let _ = writeln!(body, "|{}", " --- |".repeat(width));
        }
    }
    body.push('\n');
    Ok(())
}
