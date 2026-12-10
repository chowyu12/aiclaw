use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    os::unix::{
        fs::OpenOptionsExt,
        io::{AsRawFd, FromRawFd},
    },
    path::Path,
};

pub fn media_type(name: &str) -> Option<&'static str> {
    match name.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "mp3" => Some("audio/mpeg"),
        "wav" => Some("audio/wav"),
        "m4a" => Some("audio/mp4"),
        "ogg" | "opus" => Some("audio/ogg"),
        "webm" => Some("audio/webm"),
        "flac" => Some("audio/flac"),
        "aac" => Some("audio/aac"),
        _ => None,
    }
}

pub fn open(root: &Path, name: &str) -> Result<File, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)
        .map_err(|e| e.to_string())?;
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty()
            || part.starts_with('.')
            || part.contains(['\\', ':'])
            || part.chars().any(char::is_control)
        {
            return Err("Invalid workspace path".into());
        }
        let part = CString::new(part).map_err(|e| e.to_string())?;
        let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        if parts.peek().is_some() {
            flags |= libc::O_DIRECTORY;
        }
        // Resolve each component relative to the already-open directory, including the leaf.
        let fd = unsafe { libc::openat(file.as_raw_fd(), part.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        file = unsafe { File::from_raw_fd(fd) };
    }
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Expected a workspace file".into());
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Read, os::unix::fs::symlink};

    #[test]
    fn opens_root_and_nested_files_without_following_links() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("workspace");
        fs::create_dir_all(root.join("reports/month")).unwrap();
        fs::write(root.join("photo.PNG"), "png").unwrap();
        fs::write(root.join("reports/month/摘要.pdf"), "pdf").unwrap();
        fs::write(tmp.path().join("outside"), "private").unwrap();
        symlink(tmp.path(), root.join("link")).unwrap();
        symlink(tmp.path().join("outside"), root.join("reports/link")).unwrap();
        for (name, expected) in [("photo.PNG", "png"), ("reports/month/摘要.pdf", "pdf")] {
            let mut contents = String::new();
            open(&root, name)
                .unwrap()
                .read_to_string(&mut contents)
                .unwrap();
            assert_eq!(contents, expected);
        }
        for invalid in [
            "link/outside",
            "reports/link",
            "../outside",
            "/outside",
            "reports/../photo.PNG",
            ".hidden",
            "reports/.secret",
            "reports",
            "reports//month/摘要.pdf",
        ] {
            assert!(open(&root, invalid).is_err(), "{invalid}");
        }
        assert_eq!(media_type("photo.PNG"), Some("image/png"));
        assert_eq!(media_type("reports/x.pdf"), None);
        assert_eq!(media_type("image.svg"), None);
    }
}
