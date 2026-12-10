use std::{fmt::Write, io::Cursor, path::Path};

use quick_xml::escape::escape;
use serde::Deserialize;

use super::{
    CONTENT_TYPES, PKG_REL, REL, XML, ZipWriter, core_properties, display, validate_xml_text,
    write_part,
};

const MAIN: &str = "ppt/presentation.xml";
const DRAW: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const PRESENT: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const MIME: &str = "application/vnd.openxmlformats-officedocument.presentationml";
const GROUP_HEADER: &str = r#"<p:nvGrpSpPr><p:cNvPr id="1" name=""/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/><a:chOff x="0" y="0"/><a:chExt cx="0" cy="0"/></a:xfrm></p:grpSpPr>"#;
const END_PARAGRAPH: &str = r#"<a:endParaRPr lang="zh-CN" altLang="en-US" dirty="0"/>"#;

// These static Open XML parts preserve the original AIClaw layouts and theme.
const SLIDE_MASTER: &str = include_str!("presentation/slide_master.xml");
const COVER_LAYOUT: &str = include_str!("presentation/cover_layout.xml");
const CONTENT_LAYOUT: &str = include_str!("presentation/content_layout.xml");
const NOTES_MASTER: &str = include_str!("presentation/notes_master.xml");
const THEME: &str = include_str!("presentation/theme.xml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Presentation {
    pub(super) path: String,
    #[serde(default)]
    title: String,
    slides: Vec<Slide>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Slide {
    title: String,
    bullets: Vec<String>,
    notes: String,
    layout: Layout,
}

#[derive(Default, Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Layout {
    #[default]
    #[serde(alias = "")]
    Content,
    Title,
}

impl Presentation {
    pub(super) fn parse(args: &str) -> Result<Self, String> {
        if args.len() > 1024 * 1024 {
            return Err("PowerPoint 写入参数超过 1 MiB".into());
        }
        let deck: Self = serde_json::from_str(args).map_err(|_| "无效的 PowerPoint 写入参数")?;
        let extension = Path::new(&deck.path)
            .extension()
            .and_then(|ext| ext.to_str());
        if !extension.is_some_and(|value| value.eq_ignore_ascii_case("pptx")) {
            return Err("PowerPoint 文件扩展名必须是 .pptx".into());
        }
        if deck.slides.is_empty() || deck.slides.len() > 120 {
            return Err("PowerPoint 演示文稿支持 1 至 120 张幻灯片".into());
        }
        validate_xml_text(&deck.title, 4096)?;
        for slide in &deck.slides {
            for text in [&slide.title, &slide.notes]
                .into_iter()
                .chain(&slide.bullets)
            {
                validate_xml_text(text, 512 * 1024)?;
            }
        }
        Ok(deck)
    }

    pub(super) fn render(&self) -> Result<Vec<u8>, String> {
        let mut package = Package::new();
        let notes = self.slides.iter().any(Slide::has_notes);
        package.part(
            "ppt/slideMasters/slideMaster1.xml",
            &format!("{MIME}.slideMaster+xml"),
            SLIDE_MASTER,
        )?;
        package.part(
            "ppt/slideLayouts/slideLayout1.xml",
            &format!("{MIME}.slideLayout+xml"),
            COVER_LAYOUT,
        )?;
        package.part(
            "ppt/slideLayouts/slideLayout2.xml",
            &format!("{MIME}.slideLayout+xml"),
            CONTENT_LAYOUT,
        )?;
        package.part(
            "ppt/theme/theme1.xml",
            "application/vnd.openxmlformats-officedocument.theme+xml",
            THEME,
        )?;
        package.relationships(
            "ppt/slideMasters/_rels/slideMaster1.xml.rels",
            &[
                ("slideLayout", "../slideLayouts/slideLayout1.xml"),
                ("slideLayout", "../slideLayouts/slideLayout2.xml"),
                ("theme", "../theme/theme1.xml"),
            ],
        )?;
        for number in [1, 2] {
            package.relationships(
                &format!("ppt/slideLayouts/_rels/slideLayout{number}.xml.rels"),
                &[("slideMaster", "../slideMasters/slideMaster1.xml")],
            )?;
        }
        package.part(
            "ppt/presProps.xml",
            &format!("{MIME}.presProps+xml"),
            &format!(r#"{XML}<p:presentationPr xmlns:p="{PRESENT}"/>"#),
        )?;
        package.part("ppt/viewProps.xml", &format!("{MIME}.viewProps+xml"),
            &format!(r#"{XML}<p:viewPr xmlns:p="{PRESENT}"><p:gridSpacing cx="72008" cy="72008"/></p:viewPr>"#))?;
        package.part("ppt/tableStyles.xml", &format!("{MIME}.tableStyles+xml"),
            &format!(r#"{XML}<a:tblStyleLst xmlns:a="{DRAW}" def="{{5C22544A-7EE6-4342-B048-85BDC9FD1C3A}}"/>"#))?;
        let mut presentation_rels = String::new();
        let mut slide_ids = String::new();
        relationship(
            &mut presentation_rels,
            1,
            &format!("{REL}/slideMaster"),
            "slideMasters/slideMaster1.xml",
        );
        for (index, slide) in self.slides.iter().enumerate() {
            let number = index + 1;
            let rel_id = index + 2;
            relationship(
                &mut presentation_rels,
                rel_id,
                &format!("{REL}/slide"),
                &format!("slides/slide{number}.xml"),
            );
            let _ = write!(
                slide_ids,
                r#"<p:sldId id="{}" r:id="rId{rel_id}"/>"#,
                256 + index
            );
            slide.write(&mut package, number)?;
        }
        let mut next_rel_id = self.slides.len() + 2;
        for (kind, target) in [
            ("theme", "theme/theme1.xml"),
            ("presProps", "presProps.xml"),
            ("viewProps", "viewProps.xml"),
            ("tableStyles", "tableStyles.xml"),
        ] {
            relationship(
                &mut presentation_rels,
                next_rel_id,
                &format!("{REL}/{kind}"),
                target,
            );
            next_rel_id += 1;
        }
        let notes_ids = if notes {
            package.part(
                "ppt/theme/theme2.xml",
                "application/vnd.openxmlformats-officedocument.theme+xml",
                THEME,
            )?;
            package.part(
                "ppt/notesMasters/notesMaster1.xml",
                &format!("{MIME}.notesMaster+xml"),
                NOTES_MASTER,
            )?;
            package.relationships(
                "ppt/notesMasters/_rels/notesMaster1.xml.rels",
                &[("theme", "../theme/theme2.xml")],
            )?;
            relationship(
                &mut presentation_rels,
                next_rel_id,
                &format!("{REL}/notesMaster"),
                "notesMasters/notesMaster1.xml",
            );
            format!(
                r#"<p:notesMasterIdLst><p:notesMasterId r:id="rId{next_rel_id}"/></p:notesMasterIdLst>"#
            )
        } else {
            String::new()
        };
        let main = format!(
            r#"{XML}<p:presentation xmlns:a="{DRAW}" xmlns:r="{REL}" xmlns:p="{PRESENT}" saveSubsetFonts="1">
<p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst>
{notes_ids}<p:sldIdLst>{slide_ids}</p:sldIdLst><p:sldSz cx="12192000" cy="6858000"/><p:notesSz cx="6858000" cy="9144000"/>
<p:defaultTextStyle><a:defPPr><a:defRPr lang="zh-CN"/></a:defPPr></p:defaultTextStyle></p:presentation>"#
        );
        package.part(MAIN, &format!("{MIME}.presentation.main+xml"), &main)?;
        package.raw_relationships("ppt/_rels/presentation.xml.rels", &presentation_rels)?;
        package.part(
            "docProps/core.xml",
            "application/vnd.openxmlformats-package.core-properties+xml",
            &core_properties(&self.title),
        )?;
        package.part("docProps/app.xml", "application/vnd.openxmlformats-officedocument.extended-properties+xml",
            &format!(r#"{XML}<Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/extended-properties"><Application>AIClaw</Application><PresentationFormat>On-screen Show (16:9)</PresentationFormat><Slides>{}</Slides><Notes>{}</Notes></Properties>"#,
                self.slides.len(), self.slides.iter().filter(|slide| slide.has_notes()).count()))?;
        let mut root = String::new();
        relationship(&mut root, 1, &format!("{REL}/officeDocument"), MAIN);
        relationship(
            &mut root,
            2,
            &format!("{PKG_REL}/metadata/core-properties"),
            "docProps/core.xml",
        );
        relationship(
            &mut root,
            3,
            &format!("{REL}/extended-properties"),
            "docProps/app.xml",
        );
        package.raw_relationships("_rels/.rels", &root)?;
        package.finish()
    }
}

impl Slide {
    fn has_notes(&self) -> bool {
        !self.notes.trim().is_empty()
    }

    fn write(&self, package: &mut Package, number: usize) -> Result<(), String> {
        let cover = self.layout == Layout::Title;
        let (title_slot, body_slot, layout_target) = if cover {
            (
                r#"<p:ph type="ctrTitle"/>"#,
                r#"<p:ph type="subTitle" idx="1"/>"#,
                "../slideLayouts/slideLayout1.xml",
            )
        } else {
            (
                r#"<p:ph type="title"/>"#,
                r#"<p:ph idx="1"/>"#,
                "../slideLayouts/slideLayout2.xml",
            )
        };
        let mut shapes = String::new();
        if !self.title.trim().is_empty() {
            let mut body = String::new();
            paragraph(&mut body, self.title.trim(), None);
            shape(&mut shapes, 2, "标题", title_slot, &body);
        }
        if !self.bullets.is_empty() {
            let mut body = String::new();
            for bullet in &self.bullets {
                let start = bullet.trim_start_matches([' ', '\t']);
                let width: usize = bullet[..bullet.len() - start.len()]
                    .bytes()
                    .map(|byte| if byte == b'\t' { 2 } else { 1 })
                    .sum();
                let clean = ["- ", "* ", "• ", "· "]
                    .into_iter()
                    .find_map(|prefix| start.strip_prefix(prefix))
                    .unwrap_or(start)
                    .trim();
                paragraph(
                    &mut body,
                    clean,
                    (!cover && width >= 2).then_some((width / 2).min(4)),
                );
            }
            shape(
                &mut shapes,
                3,
                if cover { "副标题" } else { "内容" },
                body_slot,
                &body,
            );
        }
        let slide = format!(
            r#"{XML}<p:sld xmlns:a="{DRAW}" xmlns:p="{PRESENT}"><p:cSld><p:spTree>{GROUP_HEADER}{shapes}</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sld>"#
        );
        package.part(
            &format!("ppt/slides/slide{number}.xml"),
            &format!("{MIME}.slide+xml"),
            &slide,
        )?;
        let mut rels = vec![("slideLayout", layout_target)];
        let notes_target = format!("../notesSlides/notesSlide{number}.xml");
        if self.has_notes() {
            let mut body = String::new();
            for line in self.notes.trim().lines() {
                paragraph(&mut body, line, None);
            }
            let mut shapes = String::from(
                r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="幻灯片图像"/><p:cNvSpPr><a:spLocks noGrp="1" noRot="1" noChangeAspect="1"/></p:cNvSpPr><p:nvPr><p:ph type="sldImg" idx="2"/></p:nvPr></p:nvSpPr><p:spPr/></p:sp>"#,
            );
            shape(
                &mut shapes,
                3,
                "演讲者备注",
                r#"<p:ph type="body" idx="3"/>"#,
                &body,
            );
            let notes = format!(
                r#"{XML}<p:notes xmlns:a="{DRAW}" xmlns:p="{PRESENT}"><p:cSld><p:spTree>{GROUP_HEADER}{shapes}</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:notes>"#
            );
            package.part(
                &format!("ppt/notesSlides/notesSlide{number}.xml"),
                &format!("{MIME}.notesSlide+xml"),
                &notes,
            )?;
            package.relationships(
                &format!("ppt/notesSlides/_rels/notesSlide{number}.xml.rels"),
                &[
                    ("notesMaster", "../notesMasters/notesMaster1.xml"),
                    ("slide", &format!("../slides/slide{number}.xml")),
                ],
            )?;
            rels.push(("notesSlide", &notes_target));
        }
        package.relationships(&format!("ppt/slides/_rels/slide{number}.xml.rels"), &rels)
    }
}

fn paragraph(output: &mut String, text: &str, level: Option<usize>) {
    output.push_str("<a:p>");
    if let Some(level) = level {
        let _ = write!(output, r#"<a:pPr lvl="{level}"/>"#);
    }
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            output.push_str(r#"<a:br><a:rPr lang="zh-CN" altLang="en-US"/></a:br>"#);
        }
        if !line.is_empty() {
            let _ = write!(
                output,
                r#"<a:r><a:rPr lang="zh-CN" altLang="en-US" dirty="0"/><a:t>{}</a:t></a:r>"#,
                escape(line)
            );
        }
    }
    let _ = write!(output, "{END_PARAGRAPH}</a:p>");
}

fn shape(output: &mut String, id: usize, name: &str, placeholder: &str, paragraphs: &str) {
    let _ = write!(
        output,
        r#"<p:sp><p:nvSpPr><p:cNvPr id="{id}" name="{name}"/><p:cNvSpPr><a:spLocks noGrp="1"/></p:cNvSpPr><p:nvPr>{placeholder}</p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:lstStyle/>{paragraphs}</p:txBody></p:sp>"#
    );
}

fn relationship(output: &mut String, id: usize, kind: &str, target: &str) {
    let _ = write!(
        output,
        r#"<Relationship Id="rId{id}" Type="{kind}" Target="{target}"/>"#
    );
}

struct Package {
    zip: ZipWriter<Cursor<Vec<u8>>>,
    overrides: String,
}

impl Package {
    fn new() -> Self {
        Self {
            zip: ZipWriter::new(Cursor::new(Vec::new())),
            overrides: String::new(),
        }
    }

    fn part(&mut self, path: &str, kind: &str, xml: &str) -> Result<(), String> {
        let _ = write!(
            self.overrides,
            r#"<Override PartName="/{path}" ContentType="{kind}"/>"#
        );
        write_part(&mut self.zip, path, xml)
    }

    fn relationships(&mut self, path: &str, links: &[(&str, &str)]) -> Result<(), String> {
        let mut xml = String::new();
        for (index, (kind, target)) in links.iter().enumerate() {
            relationship(&mut xml, index + 1, &format!("{REL}/{kind}"), target);
        }
        self.raw_relationships(path, &xml)
    }

    fn raw_relationships(&mut self, path: &str, links: &str) -> Result<(), String> {
        write_part(
            &mut self.zip,
            path,
            &format!(r#"{XML}<Relationships xmlns="{PKG_REL}">{links}</Relationships>"#),
        )
    }

    fn finish(mut self) -> Result<Vec<u8>, String> {
        let types = format!(
            r#"{XML}<Types xmlns="{CONTENT_TYPES}"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/>{}</Types>"#,
            self.overrides
        );
        write_part(&mut self.zip, "[Content_Types].xml", &types)?;
        self.zip.finish().map(Cursor::into_inner).map_err(display)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::attachments::{OfficeWrite, read_workspace_office};

    #[test]
    fn powerpoint_round_trips_cover_nested_bullets_and_notes() {
        let args = json!({"path":"deck.pptx","title":"项目 <进展>","slides":[
            {"title":"封面","layout":"title","bullets":["副标题"]},
            {"title":"下一步","bullets":["要点一","  - 子要点","• 要点三\n同一段"],"notes":"第一行\n第二行"},
            {"title":"总结 & 问答"}
        ]});
        let bytes = OfficeWrite::parse("write_pptx", &args.to_string())
            .unwrap()
            .render(None)
            .unwrap();
        let request = serde_json::from_value(json!({"path":"deck.pptx"})).unwrap();
        let report = read_workspace_office(&bytes, &request).unwrap();
        assert_eq!(report["totalSlides"], 3);
        assert_eq!(report["truncated"], false);
        let text = report["text"].as_str().unwrap();
        assert_eq!(
            text,
            "## Slide 1: 封面\n\n副标题\n\n## Slide 2: 下一步\n\n- 要点一\n  - 子要点\n- 要点三\n同一段\n\n### Speaker notes\n\n第一行\n第二行\n\n## Slide 3: 总结 & 问答\n\n\n\n"
        );
        let mut zip = crate::attachments::document::checked_zip(&bytes).unwrap();
        assert!(zip.by_name("ppt/notesSlides/notesSlide1.xml").is_err());
        assert!(zip.by_name("ppt/notesSlides/notesSlide2.xml").is_ok());
        assert!(zip.by_name("ppt/notesMasters/notesMaster1.xml").is_ok());
    }

    #[test]
    fn omits_note_parts_from_a_presentation_without_speaker_notes() {
        let bytes = Presentation::parse(
            r#"{"path":"blank.pptx","slides":[{"layout":""}, {"title":"Done","notes":" "}]}"#,
        )
        .unwrap()
        .render()
        .unwrap();
        let mut zip = crate::attachments::document::checked_zip(&bytes).unwrap();
        assert!(zip.by_name("ppt/notesMasters/notesMaster1.xml").is_err());
        assert!(zip.by_name("ppt/theme/theme2.xml").is_err());
        assert!(zip.by_name("ppt/slides/slide1.xml").is_ok());
        assert!(zip.by_name("ppt/slides/slide2.xml").is_ok());
        assert!(Presentation::parse(r#"{"path":"blank.pptx","slides":[]}"#).is_err());
    }
}
