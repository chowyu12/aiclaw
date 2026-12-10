use std::{fmt::Write, io::Cursor, sync::LazyLock};

use quick_xml::escape::escape;
use regex::Regex;

use super::{MAIN, REL, WORD, XML, ZipWriter, display, run_content, write_part};

const DOCUMENT_TYPE: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml";
const PKG_REL: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const CORE: &str = "http://schemas.openxmlformats.org/package/2006/metadata/core-properties";

pub(super) fn package(content: &str, title: &str) -> Result<Vec<u8>, String> {
    let mut body = Body::default();
    body.render(content);
    let document = format!(
        r#"{XML}<w:document xmlns:w="{WORD}"><w:body>{}
    <w:sectPr><w:pgSz w:w="11906" w:h="16838"/><w:pgMar w:top="1440" w:right="1800" w:bottom="1440" w:left="1800" w:header="851" w:footer="992" w:gutter="0"/></w:sectPr>
    </w:body></w:document>"#,
        body.xml
    );
    let types = format!(
        r#"{XML}<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
    <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
    <Default Extension="xml" ContentType="application/xml"/>
    <Override PartName="/{MAIN}" ContentType="{DOCUMENT_TYPE}.document.main+xml"/>
    <Override PartName="/word/styles.xml" ContentType="{DOCUMENT_TYPE}.styles+xml"/>
    <Override PartName="/word/numbering.xml" ContentType="{DOCUMENT_TYPE}.numbering+xml"/>
    <Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/>
    </Types>"#
    );
    let root_relationships = format!(
        r#"{XML}<Relationships xmlns="{PKG_REL}">
    <Relationship Id="rId1" Type="{REL}/officeDocument" Target="{MAIN}"/>
    <Relationship Id="rId2" Type="{PKG_REL}/metadata/core-properties" Target="docProps/core.xml"/>
    </Relationships>"#
    );
    let document_relationships = format!(
        r#"{XML}<Relationships xmlns="{PKG_REL}">
    <Relationship Id="rId1" Type="{REL}/styles" Target="styles.xml"/>
    <Relationship Id="rId2" Type="{REL}/numbering" Target="numbering.xml"/>
    </Relationships>"#
    );
    let core = format!(
        r#"{XML}<cp:coreProperties xmlns:cp="{CORE}" xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>{}</dc:title><dc:creator>AIClaw</dc:creator></cp:coreProperties>"#,
        escape(title)
    );
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, value) in [
        ("[Content_Types].xml", types),
        ("_rels/.rels", root_relationships),
        (MAIN, document),
        ("word/_rels/document.xml.rels", document_relationships),
        ("word/styles.xml", styles()),
        ("word/numbering.xml", numbering(body.ordered)),
        ("docProps/core.xml", core),
    ] {
        write_part(&mut zip, name, &value)?;
    }
    zip.finish().map(Cursor::into_inner).map_err(display)
}

static LIST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([ \t]*)([-*+]\s+|[0-9]+(?:[.)]\s+|、\s*))(.*)$").unwrap());
static HEADING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(#{1,6})\s+(.*)$").unwrap());
static INLINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\\[^\p{L}\p{N}\s]|\x60[^\x60]+\x60|\*\*[^\n]+?\*\*|\*[^*]+\*").unwrap()
});

#[derive(Default)]
struct Body {
    xml: String,
    ordered: usize,
    in_ordered: bool,
}

impl Body {
    fn render(&mut self, content: &str) {
        let mut lines = content.lines().peekable();
        while let Some(line) = lines.next() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(parts) = LIST.captures(line) {
                let ordered = parts[2].starts_with(|ch: char| ch.is_ascii_digit());
                if ordered && !self.in_ordered {
                    self.ordered += 1;
                    self.in_ordered = true;
                }
                let level = parts[1]
                    .chars()
                    .map(|ch| if ch == '\t' { 2 } else { 1 })
                    .sum::<usize>()
                    / 2;
                let num_id = if ordered { self.ordered + 1 } else { 1 };
                self.paragraph("", Some((level.min(8), num_id)), &parts[3], false);
                continue;
            }
            self.in_ordered = false;
            if trimmed.starts_with("```") {
                for code in lines
                    .by_ref()
                    .take_while(|line| !line.trim_start().starts_with("```"))
                {
                    self.paragraph("CodeBlock", None, code, true);
                }
            } else if matches!(trimmed, "---" | "***" | "___") {
                self.xml
                    .push_str(r#"<w:p><w:r><w:br w:type="page"/></w:r></w:p>"#);
            } else if let Some(parts) = HEADING.captures(line) {
                self.paragraph(
                    &format!("Heading{}", parts[1].len()),
                    None,
                    parts[2].trim(),
                    false,
                );
            } else if let Some(quote) = trimmed.strip_prefix('>') {
                self.paragraph("Quote", None, quote.trim_start(), false);
            } else if trimmed.starts_with('|') {
                let mut rows = vec![cells(trimmed)];
                while lines
                    .peek()
                    .is_some_and(|line| line.trim_start().starts_with('|'))
                {
                    rows.push(cells(lines.next().unwrap().trim()));
                }
                self.table(&rows);
            } else {
                self.paragraph("", None, line, false);
            }
        }
        if self.xml.is_empty() {
            self.xml.push_str("<w:p/>");
        }
    }

    fn paragraph(
        &mut self,
        style: &str,
        numbering: Option<(usize, usize)>,
        text: &str,
        code: bool,
    ) {
        self.xml.push_str("<w:p>");
        if !style.is_empty() {
            let _ = write!(self.xml, r#"<w:pPr><w:pStyle w:val="{style}"/></w:pPr>"#);
        } else if let Some((level, id)) = numbering {
            let _ = write!(
                self.xml,
                r#"<w:pPr><w:numPr><w:ilvl w:val="{level}"/><w:numId w:val="{id}"/></w:numPr></w:pPr>"#
            );
        }
        if code {
            run(&mut self.xml, text, "");
        } else {
            inline(&mut self.xml, text);
        }
        self.xml.push_str("</w:p>");
    }

    fn table(&mut self, rows: &[Vec<String>]) {
        let header = rows.get(1).is_some_and(|row| {
            row.iter().all(|cell| {
                let rule = cell.trim().trim_matches(':');
                !rule.is_empty() && rule.bytes().all(|ch| ch == b'-')
            })
        });
        let columns = rows.iter().map(Vec::len).max().unwrap_or(1);
        let width = (8306 / columns).max(1);
        self.xml.push_str(r#"<w:tbl><w:tblPr><w:tblStyle w:val="TableGrid"/><w:tblW w:w="0" w:type="auto"/></w:tblPr><w:tblGrid>"#);
        for _ in 0..columns {
            let _ = write!(self.xml, r#"<w:gridCol w:w="{width}"/>"#);
        }
        self.xml.push_str("</w:tblGrid>");
        for (index, row) in rows.iter().enumerate() {
            if header && index == 1 {
                continue;
            }
            self.xml.push_str("<w:tr>");
            if header && index == 0 {
                self.xml.push_str("<w:trPr><w:tblHeader/></w:trPr>");
            }
            // A short row stays short when the input omitted trailing cells.
            for cell in row {
                self.xml.push_str("<w:tc>");
                if header && index == 0 {
                    self.xml
                        .push_str(r#"<w:tcPr><w:shd w:val="clear" w:fill="E7EDF6"/></w:tcPr>"#);
                    self.paragraph("TableHeader", None, cell, false);
                } else {
                    self.paragraph("", None, cell, false);
                }
                self.xml.push_str("</w:tc>");
            }
            self.xml.push_str("</w:tr>");
        }
        self.xml.push_str("</w:tbl>");
    }
}

fn cells(text: &str) -> Vec<String> {
    let text = text.strip_prefix('|').unwrap_or(text);
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if matches!(chars.peek(), Some('|' | '\\')) => cell.push(chars.next().unwrap()),
            '|' => cells.push(std::mem::take(&mut cell).trim().to_owned()),
            _ => cell.push(ch),
        }
    }
    if !cell.is_empty() || cells.is_empty() {
        cells.push(cell.trim().to_owned());
    }
    cells
}

fn inline(xml: &mut String, text: &str) {
    let mut end = 0;
    for token in INLINE.find_iter(text) {
        run(xml, &text[end..token.start()], "");
        let token_text = token.as_str();
        let (content, properties) = if let Some(escaped) = token_text.strip_prefix('\\') {
            (escaped, "")
        } else if token_text.starts_with("**") {
            (&token_text[2..token_text.len() - 2], "<w:b/><w:bCs/>")
        } else if token_text.starts_with('`') {
            (
                &token_text[1..token_text.len() - 1],
                r#"<w:rFonts w:ascii="Consolas" w:hAnsi="Consolas"/><w:shd w:val="clear" w:fill="F2F2F2"/>"#,
            )
        } else {
            (&token_text[1..token_text.len() - 1], "<w:i/><w:iCs/>")
        };
        run(xml, content, properties);
        end = token.end();
    }
    run(xml, &text[end..], "");
}

fn run(xml: &mut String, text: &str, properties: &str) {
    if text.is_empty() {
        return;
    }
    xml.push_str("<w:r>");
    if !properties.is_empty() {
        let _ = write!(xml, "<w:rPr>{properties}</w:rPr>");
    }
    run_content(xml, "w:", "", text);
    xml.push_str("</w:r>");
}

fn styles() -> String {
    let mut styles = format!(
        r#"{XML}<w:styles xmlns:w="{WORD}">
    <w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri" w:eastAsia="等线"/><w:sz w:val="22"/></w:rPr></w:rPrDefault>
    <w:pPrDefault><w:pPr><w:spacing w:after="120" w:line="300" w:lineRule="auto"/></w:pPr></w:pPrDefault></w:docDefaults>
    <w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/><w:qFormat/></w:style>
    <w:style w:type="paragraph" w:styleId="Quote"><w:name w:val="Quote"/><w:basedOn w:val="Normal"/><w:pPr><w:ind w:left="420" w:right="420"/></w:pPr><w:rPr><w:i/><w:color w:val="595959"/></w:rPr></w:style>
    <w:style w:type="paragraph" w:styleId="CodeBlock"><w:name w:val="Code Block"/><w:basedOn w:val="Normal"/><w:pPr><w:spacing w:after="0"/><w:shd w:val="clear" w:fill="F2F2F2"/></w:pPr><w:rPr><w:rFonts w:ascii="Consolas" w:hAnsi="Consolas"/><w:sz w:val="20"/></w:rPr></w:style>
    <w:style w:type="paragraph" w:styleId="TableHeader"><w:name w:val="Table Header"/><w:basedOn w:val="Normal"/><w:rPr><w:b/></w:rPr></w:style>
    <w:style w:type="table" w:styleId="TableGrid"><w:name w:val="Table Grid"/><w:tblPr><w:tblBorders><w:top w:val="single" w:sz="4"/><w:left w:val="single" w:sz="4"/><w:bottom w:val="single" w:sz="4"/><w:right w:val="single" w:sz="4"/><w:insideH w:val="single" w:sz="4"/><w:insideV w:val="single" w:sz="4"/></w:tblBorders></w:tblPr></w:style>"#
    );
    for (index, size) in [44, 36, 32, 28, 24, 22].into_iter().enumerate() {
        let level = index + 1;
        let _ = write!(
            styles,
            r#"<w:style w:type="paragraph" w:styleId="Heading{level}"><w:name w:val="heading {level}"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:qFormat/><w:pPr><w:keepNext/><w:keepLines/><w:spacing w:before="220" w:after="120"/><w:outlineLvl w:val="{index}"/></w:pPr><w:rPr><w:b/><w:bCs/><w:sz w:val="{size}"/><w:szCs w:val="{size}"/></w:rPr></w:style>"#
        );
    }
    styles.push_str("</w:styles>");
    styles
}

fn numbering(ordered: usize) -> String {
    let mut xml = format!(r#"{XML}<w:numbering xmlns:w="{WORD}">"#);
    for style in 0..2 {
        let _ = write!(
            xml,
            r#"<w:abstractNum w:abstractNumId="{style}"><w:multiLevelType w:val="hybridMultilevel"/>"#
        );
        for level in 0..9 {
            let marker = if style == 0 {
                ["•", "◦", "▪"][level % 3].to_owned()
            } else {
                format!("%{}.", level + 1)
            };
            let kind = if style == 0 {
                "bullet"
            } else {
                ["decimal", "lowerLetter", "lowerRoman"][level % 3]
            };
            let indent = 420 * (level + 1);
            let _ = write!(
                xml,
                r#"<w:lvl w:ilvl="{level}"><w:start w:val="1"/><w:numFmt w:val="{kind}"/><w:lvlText w:val="{marker}"/><w:lvlJc w:val="left"/><w:pPr><w:ind w:left="{indent}" w:hanging="300"/></w:pPr></w:lvl>"#
            );
        }
        xml.push_str("</w:abstractNum>");
    }
    xml.push_str(r#"<w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>"#);
    for id in 2..ordered + 2 {
        let _ = write!(
            xml,
            r#"<w:num w:numId="{id}"><w:abstractNumId w:val="1"/><w:lvlOverride w:ilvl="0"><w:startOverride w:val="1"/></w:lvlOverride></w:num>"#
        );
    }
    xml.push_str("</w:numbering>");
    xml
}
