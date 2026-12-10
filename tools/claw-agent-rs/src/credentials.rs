use std::{
    io::{ErrorKind, Write},
    path::Path,
};

use rusqlite::{Connection, params};

use base64::{Engine, engine::general_purpose::STANDARD};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};

const PREFIX: &str = "enc:v1:";

pub(crate) fn open_credential(db_path: &Path, stored: &str) -> Result<String, String> {
    let Some(encoded) = stored.strip_prefix(PREFIX) else {
        if stored.starts_with("enc:") {
            return Err("模型凭据版本不受支持".into());
        }
        return Ok(stored.to_owned());
    };
    let unreadable = || "模型凭据解不开：请检查主密钥或保存新的凭据".to_owned();
    let mut ciphertext = STANDARD.decode(encoded).map_err(|_| unreadable())?;
    if ciphertext.len() < 12 + 16 {
        return Err(unreadable());
    }
    let nonce = Nonce::try_assume_unique_for_key(&ciphertext[..12]).map_err(|_| unreadable())?;
    let key = load_key(db_path, false).map_err(|_| unreadable())?;
    let cipher = cipher(&key).map_err(|_| unreadable())?;
    let plain = cipher
        .open_in_place(nonce, Aad::empty(), &mut ciphertext[12..])
        .map_err(|_| unreadable())?;
    String::from_utf8(plain.to_vec()).map_err(|_| unreadable())
}

pub(crate) fn seal_credential(
    db_path: &Path,
    plain: &str,
    can_create_key: bool,
) -> Result<String, String> {
    if plain.is_empty() {
        return Ok(String::new());
    }
    let key = load_key(db_path, can_create_key)?;
    let mut nonce = [0; 12];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| "无法生成凭据随机数")?;
    let mut body = plain.as_bytes().to_vec();
    cipher(&key)?
        .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut body)
        .map_err(|_| "无法加密模型凭据")?;
    let mut bytes = nonce.to_vec();
    bytes.extend_from_slice(&body);
    Ok(format!("{PREFIX}{}", STANDARD.encode(bytes)))
}

fn cipher(key: &[u8; 32]) -> Result<LessSafeKey, String> {
    UnboundKey::new(&AES_256_GCM, key)
        .map(LessSafeKey::new)
        .map_err(|_| "无法初始化凭据加密".into())
}

fn load_key(db_path: &Path, can_create: bool) -> Result<[u8; 32], String> {
    if let Some(raw) = std::env::var("AICLAW_MASTER_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())
    {
        return parse_key(&raw);
    }
    let path = db_path.with_file_name("secret.key");
    match std::fs::read_to_string(&path) {
        Ok(raw) => parse_key(&raw),
        Err(error) if error.kind() == ErrorKind::NotFound && can_create => {
            let mut key = [0; 32];
            SystemRandom::new()
                .fill(&mut key)
                .map_err(|_| "无法生成模型主密钥")?;
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let mut temp =
                tempfile::NamedTempFile::new_in(parent).map_err(|_| "无法写入模型主密钥")?;
            for byte in key {
                write!(temp, "{byte:02x}").map_err(|_| "无法写入模型主密钥")?;
            }
            writeln!(temp).map_err(|_| "无法写入模型主密钥")?;
            temp.as_file()
                .sync_all()
                .map_err(|_| "无法写入模型主密钥")?;
            match temp.persist_noclobber(path.as_path()) {
                Ok(_) => Ok(key),
                Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                    std::fs::read_to_string(&path)
                        .map_err(|_| "无法读取模型主密钥".to_owned())
                        .and_then(|raw| parse_key(&raw))
                }
                Err(_) => Err("无法写入模型主密钥".into()),
            }
        }
        Err(_) => Err("无法读取模型主密钥，请恢复现有密钥后再保存模型服务".into()),
    }
}

fn parse_key(raw: &str) -> Result<[u8; 32], String> {
    let raw = raw.trim().as_bytes();
    let invalid = || "模型主密钥必须是 64 位十六进制字符".to_owned();
    if raw.len() != 64 || !raw.iter().all(u8::is_ascii_hexdigit) {
        return Err(invalid());
    }
    let mut key = [0; 32];
    for (byte, pair) in key.iter_mut().zip(raw.chunks_exact(2)) {
        *byte = std::str::from_utf8(pair)
            .ok()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            .ok_or_else(invalid)?;
    }
    Ok(key)
}

pub(crate) fn contains_encrypted_credentials(connection: &Connection) -> Result<bool, String> {
    for (table, column) in [
        ("providers", "api_key"),
        ("search_engine_configs", "api_key"),
        ("plugin_configs", "value"),
    ] {
        let exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
                params![table, column],
                |row| row.get(0),
            )
            .map_err(|_| "无法检查已有凭据")?;
        if exists
            && connection
                .query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE CAST({column} AS TEXT) LIKE 'enc:%')"),
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(|_| "无法检查已有凭据")?
        {
            return Ok(true);
        }
    }
    Ok(false)
}
