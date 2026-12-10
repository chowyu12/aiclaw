use std::path::PathBuf;

use lettre::Address;
use rusqlite::{Connection, TransactionBehavior};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::plugin_configs::{self, Key};

use super::transport;

const KEY: Key<'_> = Key("mobile-mail", "", "accounts");
const MISSING: &str = "邮箱不存在";

#[derive(Clone, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub(crate) struct Account {
    pub(super) address: String,
    pub(super) name: String,
    pub(super) username: String,
    pub(super) password: String,
    #[serde(rename = "IMAPHost")]
    pub(super) imap_host: String,
    #[serde(rename = "IMAPPort", deserialize_with = "port")]
    pub(super) imap_port: u16,
    #[serde(rename = "SMTPHost")]
    pub(super) smtp_host: String,
    #[serde(rename = "SMTPPort", deserialize_with = "port")]
    pub(super) smtp_port: u16,
}

fn port<'de, D: Deserializer<'de>>(de: D) -> Result<u16, D::Error> {
    match Value::deserialize(de)? {
        Value::Null => Ok(0),
        Value::String(text) if text.is_empty() => Ok(0),
        value => serde_json::from_value::<u16>(value).map_err(serde::de::Error::custom),
    }
}

impl Account {
    pub(super) fn domain(&self) -> &str {
        self.address
            .rsplit_once('@')
            .map_or("", |(_, domain)| domain)
    }

    pub(super) fn normalize(mut self) -> Result<Self, String> {
        self.address = self.address.trim().to_owned();
        if self.address.len() > 320 || self.address.parse::<Address>().is_err() {
            return Err("邮箱地址无效".into());
        }
        self.name = self.name.trim().to_owned();
        self.username = self.username.trim().to_owned();
        if self.username.is_empty() {
            self.username.clone_from(&self.address);
        }
        if self.name.len() > 256
            || self.username.len() > 512
            || self.password.len() > 4096
            || [&self.name, &self.username, &self.password]
                .iter()
                .any(|value| value.contains(['\r', '\n', '\0']))
        {
            return Err("邮箱登录信息格式无效".into());
        }
        let domain = self.domain().to_ascii_lowercase();
        let (imap, smtp, default_port) = match domain.as_str() {
            "qq.com" | "foxmail.com" | "vip.qq.com" => ("imap.qq.com", "smtp.qq.com", 465),
            "vip.163.com" => ("imap.vip.163.com", "smtp.vip.163.com", 465),
            "gmail.com" | "googlemail.com" => ("imap.gmail.com", "smtp.gmail.com", 465),
            "outlook.com" | "hotmail.com" | "live.com" => {
                ("outlook.office365.com", "smtp-mail.outlook.com", 587)
            }
            "icloud.com" | "me.com" => ("imap.mail.me.com", "smtp.mail.me.com", 587),
            "yahoo.com" => ("imap.mail.yahoo.com", "smtp.mail.yahoo.com", 465),
            _ => ("", "", 465),
        };
        let default_imap = if imap.is_empty() {
            format!("imap.{domain}")
        } else {
            imap.into()
        };
        let default_smtp = if smtp.is_empty() {
            format!("smtp.{domain}")
        } else {
            smtp.into()
        };
        self.imap_host = host(&self.imap_host, &default_imap)?;
        self.smtp_host = host(&self.smtp_host, &default_smtp)?;
        if self.imap_port == 0 {
            self.imap_port = 993;
        }
        if self.smtp_port == 0 {
            self.smtp_port = if self.smtp_host == default_smtp {
                default_port
            } else {
                465
            };
        }
        if self.password.is_empty() {
            return Err("请输入邮箱授权码".into());
        }
        Ok(self)
    }
}

fn host(value: &str, default: &str) -> Result<String, String> {
    let value = value.trim();
    let value = if value.is_empty() { default } else { value };
    let value = value
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(value);
    if value.len() > 253 || rustls::pki_types::ServerName::try_from(value).is_err() {
        return Err("邮箱服务器地址无效".into());
    }
    Ok(value.to_ascii_lowercase())
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct State {
    accounts: Vec<Account>,
    selected: String,
}

impl State {
    fn public(mut self) -> Value {
        for account in &mut self.accounts {
            account.password.clear();
        }
        json!(self)
    }
}

#[derive(Clone)]
pub(crate) struct Settings(PathBuf);

#[derive(Clone)]
pub(crate) struct Mailbox {
    pub(super) source: MailboxSource,
    address: String,
}

#[derive(Clone)]
pub(super) enum MailboxSource {
    Mobile(Settings),
    Desktop(super::desktop::Desktop, String),
}

impl Settings {
    pub(crate) fn new(db: PathBuf) -> Self {
        Self(db)
    }

    fn read_from(&self, connection: &Connection) -> Result<State, String> {
        plugin_configs::read(&self.0, connection, KEY)?
            .map(|value| serde_json::from_str(&value).map_err(|_| "邮箱配置格式无效".to_owned()))
            .transpose()
            .map(Option::unwrap_or_default)
    }

    fn load(&self) -> Result<State, String> {
        if let Some(connection) = plugin_configs::open(&self.0, false)? {
            self.read_from(&connection)
        } else {
            Ok(State::default())
        }
    }

    pub(crate) fn mailbox(&self) -> Option<Mailbox> {
        let state = self.load().ok()?;
        state
            .accounts
            .into_iter()
            .find(|account| account.address == state.selected && !account.password.is_empty())
            .map(|account| Mailbox {
                source: MailboxSource::Mobile(self.clone()),
                address: account.address,
            })
    }

    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        if method == "mobile/mail/list" {
            return Ok(self.load()?.public());
        }
        let mut account: Account = serde_json::from_value(params).map_err(|_| "邮箱参数无效")?;
        account.address = account.address.trim().to_owned();
        if method == "mobile/mail/test" {
            let saved = self
                .load()?
                .accounts
                .into_iter()
                .find(|a| a.address == account.address)
                .ok_or(MISSING)?;
            return Ok(transport::test(&saved).await);
        }
        let mut db = plugin_configs::open(&self.0, true)?.ok_or("邮箱配置库无法打开")?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| "邮箱配置无法保存")?;
        let mut state = self.read_from(&tx)?;
        let existing = state
            .accounts
            .iter()
            .position(|saved| saved.address == account.address);
        match method {
            "mobile/mail/save" => {
                if account.password.is_empty()
                    && let Some(index) = existing
                {
                    account.password.clone_from(&state.accounts[index].password);
                }
                let account = account.normalize()?;
                if state.selected.is_empty() {
                    state.selected.clone_from(&account.address);
                }
                if let Some(index) = existing {
                    state.accounts[index] = account;
                } else {
                    state.accounts.push(account);
                }
            }
            "mobile/mail/select" => {
                state
                    .selected
                    .clone_from(&state.accounts[existing.ok_or(MISSING)?].address);
            }
            "mobile/mail/delete" => {
                let saved = state.accounts.remove(existing.ok_or(MISSING)?);
                if state.selected == saved.address {
                    state.selected.clear();
                }
            }
            _ => return Err("未知的邮箱配置操作".into()),
        }
        if state.accounts.is_empty() {
            plugin_configs::delete(&tx, KEY)?;
        } else {
            let value = serde_json::to_string(&state).map_err(|_| "邮箱配置无法保存")?;
            plugin_configs::write(&self.0, &tx, KEY, &value)?;
        }
        tx.commit().map_err(|_| "邮箱配置无法保存")?;
        Ok(state.public())
    }
}

impl Mailbox {
    pub(super) fn desktop(
        settings: super::desktop::Desktop,
        uuid: String,
        address: String,
    ) -> Self {
        Self {
            source: MailboxSource::Desktop(settings, uuid),
            address,
        }
    }

    pub(crate) fn account(&self) -> Result<Account, String> {
        let settings = match &self.source {
            MailboxSource::Mobile(settings) => settings,
            MailboxSource::Desktop(settings, uuid) => {
                return settings.selected_account(uuid, &self.address);
            }
        };
        let state = settings.load()?;
        if state.selected != self.address {
            return Err("对话使用的邮箱已变更，请重试".into());
        }
        state
            .accounts
            .into_iter()
            .find(|account| account.address == self.address && !account.password.is_empty())
            .ok_or_else(|| "请先选择用于对话的邮箱".into())
    }

    pub(crate) async fn resolve(&self, account: Account) -> Result<Account, String> {
        match self.source {
            MailboxSource::Mobile(_) => Ok(account),
            MailboxSource::Desktop(..) => super::resolve_desktop_account(account).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::runtime::Runtime;

    #[tokio::test]
    async fn mobile_mail_keeps_legacy_accounts_encrypted_and_revokes_the_old_selection() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("aiclaw.db");
        let runtime = Runtime::new(directory.path().into(), Some(db.clone())).with_mobile_mail();
        let rpc = |method: &'static str, params| {
            let input = json!({"id":1,"method":method,"params":params});
            runtime
                .background_request(input.to_string().as_bytes(), Arc::new(|_| {}))
                .unwrap()
        };
        assert_eq!(
            rpc("mobile/mail/list", json!({})).await["result"]["accounts"],
            json!([])
        );
        let connection = plugin_configs::open(&db, true).unwrap().unwrap();
        let old = r#"{"accounts":[{"Address":"me@outlook.com","Name":"Old Name","Username":"mailbox-user","Password":"fixture-key","IMAPHost":"outlook.office365.com","IMAPPort":993,"SMTPHost":"smtp-mail.outlook.com","SMTPPort":587}],"selected":"me@outlook.com"}"#;
        plugin_configs::write(&db, &connection, KEY, old).unwrap();
        let settings = Settings::new(db.clone());
        let first = settings.mailbox().unwrap();
        assert_eq!(first.account().unwrap().password, "fixture-key");
        let edited = rpc(
            "mobile/mail/save",
            json!({
                "Address":"me@outlook.com","Name":"New Name","Username":"mailbox-user",
                "Password":"","SMTPPort":""
            }),
        )
        .await;
        assert_eq!(
            edited["result"]["accounts"][0]["Name"], "New Name",
            "{edited}"
        );
        assert_eq!(edited["result"]["accounts"][0]["Password"], "");
        assert_eq!(edited["result"]["accounts"][0]["SMTPPort"], 587);
        assert!(!edited.to_string().contains("fixture-key"));
        assert_eq!(first.account().unwrap().password, "fixture-key");
        let raw: String = connection
            .query_row("SELECT value FROM plugin_configs", [], |row| row.get(0))
            .unwrap();
        assert!(raw.starts_with("enc:v1:") && !raw.contains("fixture-key"));

        let next = rpc(
            "mobile/mail/save",
            json!({"Address":"other@qq.com","Password":"fixture-other"}),
        )
        .await;
        assert_eq!(next["result"]["accounts"][1]["IMAPHost"], "imap.qq.com");
        let chosen = rpc("mobile/mail/select", json!({"Address":"other@qq.com"})).await;
        assert_eq!(chosen["result"]["selected"], "other@qq.com");
        assert!(first.account().is_err());
        assert_eq!(
            settings.mailbox().unwrap().account().unwrap().address,
            "other@qq.com"
        );
        rpc("mobile/mail/delete", json!({"Address":"other@qq.com"})).await;
        assert!(settings.mailbox().is_none());
        rpc("mobile/mail/delete", json!({"Address":"me@outlook.com"})).await;
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM plugin_configs", [], |row| row
                    .get::<_, usize>(0))
                .unwrap(),
            0
        );
    }
}
