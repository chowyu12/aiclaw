use std::collections::HashMap;

pub(super) fn split(text: &str) -> (HashMap<String, String>, &str) {
    let mut meta = HashMap::new();
    let Some(rest) = text.trim_start_matches('\u{feff}').strip_prefix("---\n") else {
        return (meta, text);
    };
    let Some((header, body)) = rest
        .split_once("\n---\n")
        .or_else(|| rest.strip_suffix("\n---").map(|header| (header, "")))
    else {
        return (meta, text);
    };
    let mut lines = header.lines().peekable();
    while let Some(line) = lines.next() {
        if line.starts_with([' ', '\t']) {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        if !matches!(key.as_str(), "name" | "description") {
            continue;
        }
        let value = value.trim();
        let scalar = value.starts_with(['|', '>'])
            && value[1..]
                .chars()
                .all(|char| matches!(char, '-' | '+' | '0'..='9'));
        let value = if scalar {
            let mut indent = None;
            let mut block = Vec::new();
            while let Some(&part) = lines.peek() {
                if part.trim().is_empty() {
                    block.push("");
                } else {
                    let width = part.len() - part.trim_start_matches([' ', '\t']).len();
                    if width == 0 || width < *indent.get_or_insert(width) {
                        break;
                    }
                    block.push(part[*indent.as_ref().unwrap()..].trim_end());
                }
                lines.next();
            }
            if value.starts_with('>') {
                let mut result = String::new();
                for line in block {
                    if line.is_empty() {
                        result.push('\n');
                    } else {
                        if !result.is_empty() && !result.ends_with('\n') {
                            result.push(' ');
                        }
                        result.push_str(line);
                    }
                }
                result.trim().to_owned()
            } else {
                block.join("\n").trim_end().to_owned()
            }
        } else {
            value.trim_matches(['\'', '"']).to_owned()
        };
        meta.insert(key, value);
    }
    (meta, body.trim())
}
