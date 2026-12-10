use std::io::Cursor;

use serde_json::Value;

use super::{
    MAX_ENTRIES, MAX_EXPANDED, Member, Query, display, document, document_supported, member_index,
};

const ARCHIVE_TOO_LARGE: &str = "压缩包解压大小或条目数超过上限";

pub(super) fn rar(bytes: &[u8], query: &Query) -> Result<Value, String> {
    let options = rars::ArchiveReadOptions::default()
        .with_max_header_count((MAX_ENTRIES + 32) as u64)
        .with_max_header_bytes(4 * 1024 * 1024)
        .with_max_reader_workspace_bytes(MAX_EXPANDED)
        .with_max_member_output_bytes(MAX_EXPANDED)
        .with_max_total_output_bytes(MAX_EXPANDED)
        .with_max_rar50_dictionary_bytes(MAX_EXPANDED)
        .with_max_rar50_buffered_member_bytes(MAX_EXPANDED);
    let archive = rars::ArchiveReader::read_with_options(bytes, options).map_err(display)?;
    let encoding = archive.detect_legacy_name_encoding();
    let mut members = Vec::new();
    let mut expanded = 0;
    for (index, entry) in archive.members().enumerate() {
        let meta = &entry.meta;
        check_size(index, &mut expanded, meta.unpacked_size)?;
        if meta.is_directory
            || meta.is_redirection
            || (meta.attr_source() == rars::AttrSource::Unix
                && special_unix_file(meta.file_attr as u32))
        {
            continue;
        }
        let name = entry.decoded_name(encoding).map_err(display)?;
        let name = String::from_utf8_lossy(&name);
        if !safe_name(&name) {
            continue;
        }
        let supported = !meta.is_encrypted
            && !meta.is_split_before
            && !meta.is_split_after
            && document_supported(&name);
        members.push((
            index,
            Member {
                name: name.into_owned(),
                size: meta.unpacked_size,
                supported,
            },
        ));
    }
    read_selection(members, query, |index, _| {
        archive
            .read_member_at_with_options(index, options)
            .map_err(display)?
            .ok_or_else(|| "压缩包成员没有可读取的内容".into())
    })
}

pub(super) fn seven_zip(bytes: &[u8], query: &Query) -> Result<Value, String> {
    let mut reader = sevenz_rust2::ArchiveReader::new_with_memory_limit(
        Cursor::new(bytes),
        sevenz_rust2::Password::empty(),
        (MAX_EXPANDED / 1024) as usize,
    )
    .map_err(display)?;
    reader.set_thread_count(1);
    let mut members = Vec::new();
    let mut expanded = 0;
    for (index, entry) in reader.archive().files.iter().enumerate() {
        check_size(index, &mut expanded, entry.size)?;
        let attributes = entry.windows_attributes;
        let is_link = entry.has_windows_attributes
            && (attributes & 0x0400 != 0
                || (attributes & 0x8000 != 0 && special_unix_file(attributes >> 16)));
        if entry.is_directory || entry.is_anti_item || is_link || !safe_name(&entry.name) {
            continue;
        }
        let supported =
            !reader.archive().is_file_encrypted(index) && document_supported(&entry.name);
        members.push((
            index,
            Member {
                name: entry.name.clone(),
                size: entry.size,
                supported,
            },
        ));
    }
    read_selection(members, query, |_, name| {
        if reader
            .archive()
            .files
            .iter()
            .filter(|entry| entry.name == name)
            .count()
            != 1
        {
            return Err("压缩包包含重名成员".into());
        }
        reader.read_file(name).map_err(display)
    })
}

fn read_selection(
    members: Vec<(usize, Member)>,
    query: &Query,
    read: impl FnOnce(usize, &str) -> Result<Vec<u8>, String>,
) -> Result<Value, String> {
    if let Some(name) = query.member.as_deref() {
        let mut selected = members.iter().filter(|(_, member)| member.name == name);
        let (index, member) = selected.next().ok_or("压缩包成员不存在")?;
        if selected.next().is_some() {
            return Err("压缩包包含重名成员".into());
        }
        if !member.supported {
            return Err("成员格式不受支持、已加密或需要其他分卷".into());
        }
        let bytes = read(*index, name)?;
        if bytes.len() as u64 != member.size || bytes.len() as u64 > MAX_EXPANDED {
            return Err("压缩包成员大小无效".into());
        }
        return document(name, &bytes, query);
    }
    member_index(
        members.into_iter().map(|(_, member)| member).collect(),
        query,
    )
}

fn check_size(index: usize, total: &mut u64, size: u64) -> Result<(), String> {
    *total = total.saturating_add(size);
    if index >= MAX_ENTRIES || *total > MAX_EXPANDED {
        return Err(ARCHIVE_TOO_LARGE.into());
    }
    Ok(())
}

fn special_unix_file(mode: u32) -> bool {
    !matches!(mode & 0o170000, 0 | 0o100000)
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['/', '\\'])
        && !name.contains(':')
        && !name.chars().any(char::is_control)
        && !name.split(['/', '\\']).any(|part| part == "..")
}
