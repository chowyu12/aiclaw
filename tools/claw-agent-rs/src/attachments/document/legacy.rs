// Text extraction from the CFB streams defined in MS-DOC and MS-PPT.
use std::{
    collections::{HashMap, HashSet},
    io::Cursor,
    ops::Range,
};

use serde_json::Value;

use super::{MAX_ENTRIES, MAX_TEXT, Query, display, read_expanded, sections};

const MALFORMED: &str = "旧版 Office 文档的结构无效";

type Compound<'a> = cfb::CompoundFile<Cursor<&'a [u8]>>;
type ParseResult<T> = Result<T, &'static str>;

fn u16_at(bytes: &[u8], offset: usize) -> ParseResult<u16> {
    let bytes = slice(bytes, offset, 2)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn u32_at(bytes: &[u8], offset: usize) -> ParseResult<u32> {
    let bytes = slice(bytes, offset, 4)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn offset_at(bytes: &[u8], offset: usize) -> ParseResult<usize> {
    Ok(u32_at(bytes, offset)? as usize)
}

fn slice(bytes: &[u8], start: usize, len: usize) -> ParseResult<&[u8]> {
    bytes
        .get(start..start.checked_add(len).ok_or(MALFORMED)?)
        .ok_or(MALFORMED)
}

fn stream(file: &mut Compound<'_>, name: &str) -> Result<Vec<u8>, String> {
    read_expanded(file.open_stream(name).map_err(display)?)
}

pub(super) fn word(bytes: &[u8], query: &Query) -> Result<Value, String> {
    let mut file = cfb::CompoundFile::open(Cursor::new(bytes)).map_err(display)?;
    let main = stream(&mut file, "/WordDocument")?;
    if u16_at(&main, 0)? != 0xa5ec {
        return Err(MALFORMED.into());
    }
    let flags = u16_at(&main, 10)?;
    if flags & 0x8100 != 0 {
        return Err("无法读取加密的 DOC 文件".into());
    }
    let table = stream(
        &mut file,
        if flags & 0x0200 == 0 {
            "/0Table"
        } else {
            "/1Table"
        },
    )?;
    let longs = 34 + usize::from(u16_at(&main, 32)?) * 2;
    let long_count = usize::from(u16_at(&main, longs)?);
    let pairs = longs + 2 + 4 * long_count;
    let pair_count = usize::from(u16_at(&main, pairs)?);
    if long_count < 11 || pair_count <= 33 {
        return Err(MALFORMED.into());
    }
    // The fc/lcb pair at index 33 locates the CLX in the table stream. The ccp values
    // count UTF-16 units in each successive story in the reconstructed text.
    let clx_pair = pairs + 2 + 33 * 8;
    let clx = slice(
        &table,
        offset_at(&main, clx_pair)?,
        offset_at(&main, clx_pair + 4)?,
    )?;
    let mut story_start = 0usize;
    let mut stories = Vec::<(&str, Range<usize>)>::new();
    for (index, label) in [
        (3, "Document"),
        (4, "Footnotes"),
        (5, "Headers and footers"),
        (7, "Comments"),
        (8, "Endnotes"),
        (9, "Text boxes"),
        (10, "Header text boxes"),
    ] {
        let count = offset_at(&main, longs + 2 + index * 4)?;
        let end = story_start.checked_add(count).ok_or(MALFORMED)?;
        if end > MAX_TEXT {
            return Err("DOC 正文超过读取上限".into());
        }
        if count > 0 || index == 3 {
            stories.push((label, story_start..end));
        }
        story_start = end;
    }
    let text = word_text(&main, clx, story_start)?;
    let labels = stories
        .iter()
        .map(|(label, _)| (*label).to_owned())
        .collect();
    sections(query, "part", labels, |index| {
        let story = text.get(stories[index].1.clone()).ok_or(MALFORMED)?;
        Ok(clean_word(&String::from_utf16_lossy(story)))
    })
}

fn word_text(main: &[u8], mut clx: &[u8], expected_units: usize) -> ParseResult<Vec<u16>> {
    while clx.first() == Some(&1) {
        let length = usize::from(u16_at(clx, 1)?);
        clx = clx.get(3 + length..).ok_or(MALFORMED)?;
    }
    if clx.first() != Some(&2) {
        return Err(MALFORMED);
    }
    let plc = slice(clx, 5, offset_at(clx, 1)?)?;
    if plc.len() < 4 || (plc.len() - 4) % 12 != 0 || u32_at(plc, 0)? != 0 {
        return Err(MALFORMED);
    }
    let pieces = (plc.len() - 4) / 12;
    let descriptors = 4 * (pieces + 1);
    let mut text = Vec::new();
    for index in 0..pieces {
        let start = offset_at(plc, 4 * index)?;
        let end = offset_at(plc, 4 * (index + 1))?;
        let count = end.checked_sub(start).ok_or(MALFORMED)?;
        if end > MAX_TEXT || count == 0 {
            return Err(MALFORMED);
        }
        let source = u32_at(plc, descriptors + 8 * index + 2)?;
        let position = (source & 0x3fff_ffff) as usize;
        if source & 0x4000_0000 != 0 {
            let compressed = slice(main, position / 2, count)?;
            text.extend(
                encoding_rs::WINDOWS_1252
                    .decode(compressed)
                    .0
                    .encode_utf16(),
            );
        } else {
            let unicode = slice(main, position, count * 2)?;
            text.extend(
                unicode
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
            );
        }
    }
    if text.len() < expected_units {
        return Err(MALFORMED);
    }
    Ok(text)
}

fn clean_word(value: &str) -> String {
    let mut result = String::new();
    let mut fields = Vec::new();
    let mut hidden = 0usize;
    for character in value.chars() {
        match character {
            '\u{13}' => {
                fields.push(false);
                hidden += 1;
            }
            '\u{14}' => {
                if let Some(visible) = fields.last_mut()
                    && !*visible
                {
                    *visible = true;
                    hidden -= 1;
                }
            }
            '\u{15}' => {
                if fields.pop() == Some(false) {
                    hidden -= 1;
                }
            }
            _ if hidden > 0 => {}
            '\r' | '\u{b}' | '\u{c}' => result.push('\n'),
            '\u{7}' | '\t' => result.push('\t'),
            '\u{1e}' => result.push('\u{2011}'),
            '\u{1f}' => result.push('\u{ad}'),
            character if !character.is_control() => result.push(character),
            _ => {}
        }
    }
    result
}

const DOCUMENT: u16 = 1000;
const SLIDE: u16 = 1006;
const SLIDE_ATOM: u16 = 1007;
const NOTES: u16 = 1008;
const SLIDE_PERSIST: u16 = 1011;
const TEXT_CHARS: u16 = 4000;
const TEXT_BYTES: u16 = 4008;
const SLIDE_LIST: u16 = 4080;
const USER_EDIT: u16 = 4085;
const CURRENT_USER: u16 = 4086;
const PERSIST_DIRECTORY: u16 = 6002;
const FULL_PERSIST_DIRECTORY: u16 = 6001;
const CLIENT_TEXTBOX: u16 = 0xf00d;

#[derive(Clone, Copy)]
struct Record<'a> {
    flags: u16,
    kind: u16,
    data: &'a [u8],
}

impl<'a> Record<'a> {
    fn next(input: &mut &'a [u8]) -> ParseResult<Self> {
        let flags = u16_at(input, 0)?;
        let kind = u16_at(input, 2)?;
        let size = offset_at(input, 4)?;
        let data = slice(input, 8, size)?;
        *input = input.get(8 + size..).ok_or(MALFORMED)?;
        Ok(Self { flags, kind, data })
    }

    fn at(input: &'a [u8], offset: usize, kind: u16) -> ParseResult<Self> {
        let record = Self::next(&mut input.get(offset..).ok_or(MALFORMED)?)?;
        if record.kind != kind {
            return Err(MALFORMED);
        }
        Ok(record)
    }

    fn children(self) -> impl Iterator<Item = ParseResult<Self>> {
        let mut remaining = self.data;
        std::iter::from_fn(move || {
            if remaining.is_empty() {
                return None;
            }
            let result = Self::next(&mut remaining);
            if result.is_err() {
                remaining = &[];
            }
            Some(result)
        })
    }
}

pub(super) fn powerpoint(bytes: &[u8], query: &Query) -> Result<Value, String> {
    let mut file = cfb::CompoundFile::open(Cursor::new(bytes)).map_err(display)?;
    let current = stream(&mut file, "/Current User")?;
    let slides = stream(&mut file, "/PowerPoint Document")?;
    let current = Record::at(&current, 0, CURRENT_USER)?;
    match u32_at(current.data, 4)? {
        0xe391_c05f => {}
        0xf3d1_c4df => return Err("无法读取加密的 PPT 文件".into()),
        _ => return Err(MALFORMED.into()),
    }
    let mut edit_offset = offset_at(current.data, 8)?;
    let last_edit = Record::at(&slides, edit_offset, USER_EDIT)?;
    let document_id = u32_at(last_edit.data, 16)?;
    let mut records = HashMap::new();
    // Incremental saves can redefine a persist ID. Newest offsets win.
    for generation in 0..MAX_ENTRIES {
        let edit = Record::at(&slides, edit_offset, USER_EDIT)?;
        let mut directory = slides.get(offset_at(edit.data, 12)?..).ok_or(MALFORMED)?;
        let directory = Record::next(&mut directory)?;
        if !matches!(directory.kind, PERSIST_DIRECTORY | FULL_PERSIST_DIRECTORY) {
            return Err(MALFORMED.into());
        }
        persist_offsets(directory.data, &mut records)?;
        let older = offset_at(edit.data, 8)?;
        if older == 0 {
            break;
        }
        if older >= edit_offset || generation + 1 == MAX_ENTRIES {
            return Err(MALFORMED.into());
        }
        edit_offset = older;
    }
    let document = Record::at(
        &slides,
        *records.get(&document_id).ok_or(MALFORMED)?,
        DOCUMENT,
    )?;
    let mut pages: Vec<(u32, Vec<Record<'_>>)> = Vec::new();
    let mut notes = HashMap::new();
    let mut text_records = 0;
    for record in document.children() {
        let record = record?;
        if record.kind != SLIDE_LIST {
            continue;
        }
        if record.flags == 0x2f {
            for item in record.children() {
                let item = item?;
                if item.kind == SLIDE_PERSIST {
                    if notes.len() == MAX_ENTRIES {
                        return Err("幻灯片备注数量超过上限".into());
                    }
                    notes.insert(u32_at(item.data, 12)?, u32_at(item.data, 0)?);
                }
            }
            continue;
        }
        if record.flags != 0x0f {
            continue;
        }
        for item in record.children() {
            let item = item?;
            if item.kind == SLIDE_PERSIST {
                if pages.len() == MAX_ENTRIES {
                    return Err("幻灯片数量超过上限".into());
                }
                pages.push((u32_at(item.data, 0)?, Vec::new()));
            } else if matches!(item.kind, TEXT_CHARS | TEXT_BYTES)
                && let Some((_, text)) = pages.last_mut()
            {
                text_records += 1;
                if text_records > 65_536 {
                    return Err("PPT 记录数量超过上限".into());
                }
                text.push(item);
            }
        }
    }
    let labels = (1..=pages.len())
        .map(|index| format!("Slide {index}"))
        .collect();
    sections(query, "slide", labels, |index| {
        let (persist_id, records_in_list) = &pages[index];
        let offset = *records.get(persist_id).ok_or(MALFORMED)?;
        let slide = Record::at(&slides, offset, SLIDE)?;
        let mut text = Vec::new();
        let mut seen = HashSet::new();
        let mut total = 0;
        for record in records_in_list.iter().copied() {
            append_text(record, &mut text, &mut seen, &mut total)?;
        }
        collect_shape_text(slide, 0, &mut text, &mut seen, &mut total)?;
        let notes_id = slide
            .children()
            .find_map(|item| match item {
                Ok(record) if record.kind == SLIDE_ATOM => Some(u32_at(record.data, 16)),
                Err(error) => Some(Err(error)),
                _ => None,
            })
            .transpose()?
            .unwrap_or(0);
        if let Some(note) = notes.get(&notes_id) {
            let offset = *records.get(note).ok_or(MALFORMED)?;
            let note = Record::at(&slides, offset, NOTES)?;
            let mut note_text = Vec::new();
            collect_shape_text(note, 0, &mut note_text, &mut HashSet::new(), &mut total)?;
            if !note_text.is_empty() {
                text.push("Speaker notes".into());
                text.extend(note_text);
            }
        }
        Ok(text.join("\n"))
    })
}

fn persist_offsets(mut bytes: &[u8], records: &mut HashMap<u32, usize>) -> ParseResult<()> {
    while !bytes.is_empty() {
        let prefix = u32_at(bytes, 0)?;
        let start = prefix & 0x000f_ffff;
        let count = prefix >> 20;
        let length = 4 + count as usize * 4;
        let entry = slice(bytes, 0, length)?;
        for index in 0..count {
            if records.len() >= 65_536 {
                return Err("PPT 记录数量超过上限");
            }
            let offset = offset_at(entry, 4 + index as usize * 4)?;
            records.entry(start + index).or_insert(offset);
        }
        bytes = &bytes[length..];
    }
    Ok(())
}

fn collect_shape_text(
    record: Record<'_>,
    depth: usize,
    text: &mut Vec<String>,
    seen: &mut HashSet<String>,
    total: &mut usize,
) -> ParseResult<()> {
    if depth >= 64 {
        return Err(MALFORMED);
    }
    if matches!(record.kind, TEXT_CHARS | TEXT_BYTES) {
        append_text(record, text, seen, total)?;
    } else if record.flags & 0x0f == 0x0f || record.kind == CLIENT_TEXTBOX {
        for child in record.children() {
            collect_shape_text(child?, depth + 1, text, seen, total)?;
        }
    }
    Ok(())
}

fn append_text(
    record: Record<'_>,
    text: &mut Vec<String>,
    seen: &mut HashSet<String>,
    total: &mut usize,
) -> ParseResult<()> {
    if record.data.len() > MAX_TEXT {
        return Err("幻灯片正文超过读取上限");
    }
    let value = if record.kind == TEXT_CHARS {
        if record.data.len() % 2 != 0 {
            return Err(MALFORMED);
        }
        let units = record
            .data
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        String::from_utf16_lossy(&units)
    } else {
        record.data.iter().map(|byte| char::from(*byte)).collect()
    }
    .replace(['\r', '\u{b}'], "\n");
    let value =
        value.trim_matches(|character: char| character.is_whitespace() || character == '\0');
    if !value.is_empty() && seen.insert(value.into()) {
        *total += value.len() + 1;
        if *total > MAX_TEXT {
            return Err("幻灯片正文超过读取上限");
        }
        text.push(value.into());
    }
    Ok(())
}
