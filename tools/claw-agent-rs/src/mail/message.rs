use std::{collections::HashSet, io::Read, path::Path};

use async_imap::types::Flag;
use futures_util::{StreamExt, TryStreamExt};
use lettre::{
    Address, AsyncTransport, Message as Outgoing,
    message::{
        Attachment, Mailbox as Recipient, Mailboxes, MultiPart, SinglePart, header::ContentType,
    },
};
use mail_parser::{Message, MessageParser, MimeHeaders};
use serde::Deserialize;
use serde_json::json;
use tokio::time::timeout;

use super::{
    settings::Account,
    transport::{self, TIMEOUT},
};
use crate::agent_tools::Workspace;

const MAX_BODY: usize = 64 * 1024;
const MAX_ATTACHMENTS: usize = 18 * 1024 * 1024;
const MAX_MESSAGE: usize = 26 * 1024 * 1024;
const MAX_HEADERS: usize = 16 * 1024;

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Query {
    folder: String,
    unread: bool,
    query: String,
    days: u32,
    limit: usize,
    pub(crate) uid: u32,
    index: usize,
    pub(crate) path: String,
    to: String,
    cc: String,
    bcc: String,
    subject: String,
    body: String,
    reply_all: bool,
    attachments: Vec<String>,
}

impl Query {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        serde_json::from_str(raw).map_err(|_| "邮件工具参数无效".into())
    }

    fn folder(&self) -> Result<&str, String> {
        let folder = self.folder.trim();
        if folder.len() > 512 || folder.chars().any(char::is_control) {
            return Err("邮件文件夹名称无效".into());
        }
        Ok(if folder.is_empty() { "INBOX" } else { folder })
    }
}

fn truncate(value: &str, limit: usize) -> &str {
    &value[..value.floor_char_boundary(value.len().min(limit))]
}

fn addresses(value: Option<&mail_parser::Address<'_>>) -> Vec<String> {
    value
        .into_iter()
        .flat_map(|list| list.iter())
        .filter_map(|entry| entry.address())
        .map(str::to_owned)
        .collect()
}

pub(crate) async fn list(account: &Account, query: &Query) -> Result<String, String> {
    let mut imap = transport::imap(account).await?;
    list_on(&mut imap, query).await
}

pub(super) async fn list_on(imap: &mut transport::Imap, query: &Query) -> Result<String, String> {
    let folder = query.folder()?;
    transport::select(imap, folder, true).await?;
    let mut search = if query.unread {
        "UNSEEN".to_owned()
    } else {
        "ALL".to_owned()
    };
    if query.days > 0 {
        let days = chrono::Duration::days(i64::from(query.days.min(36500)));
        search.push_str(&format!(
            " SINCE {}",
            (chrono::Utc::now() - days).format("%d-%b-%Y")
        ));
    }
    let mut uids = imap
        .uid_search(search)
        .await
        .map_err(|_| "邮箱搜索失败")?
        .into_iter()
        .collect::<Vec<_>>();
    uids.sort_unstable_by(|a, b| b.cmp(a));
    let total = uids.len();
    let limit = if query.limit == 0 {
        20
    } else {
        query.limit.min(50)
    };
    let term = query.query.trim().to_lowercase();
    let scanned = if term.is_empty() { limit } else { 500 };
    let mut entries = Vec::new();
    let mut inspected = 0;
    for chunk in uids[..uids.len().min(scanned)].chunks(50) {
        inspected += chunk.len();
        let set = chunk
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let query =
            format!("(UID FLAGS INTERNALDATE BODYSTRUCTURE BODY.PEEK[HEADER]<0.{MAX_HEADERS}>)");
        let mut responses = imap
            .uid_fetch(set, query)
            .await
            .map_err(|_| "无法读取邮件列表")?;
        while let Some(row) = responses.try_next().await.map_err(|_| "无法读取邮件列表")? {
            let Some(uid) = row.uid.filter(|uid| chunk.contains(uid)) else {
                continue;
            };
            let Some(headers) = row
                .header()
                .and_then(|header| MessageParser::default().parse(header))
            else {
                continue;
            };
            let from = addresses(headers.from());
            let subject = headers.subject().unwrap_or("");
            if !term.is_empty()
                && !subject.to_lowercase().contains(&term)
                && !headers
                    .from()
                    .into_iter()
                    .flat_map(|value| value.iter())
                    .any(|entry| {
                        [entry.name(), entry.address()]
                            .into_iter()
                            .flatten()
                            .any(|s| s.to_lowercase().contains(&term))
                    })
            {
                continue;
            }
            entries.push(
                json!({"uid":uid,"from":from,"subject":truncate(subject, 1024),
                    "date":row.internal_date().map(|date| date.to_rfc3339()),
                    "unread":!row.flags().any(|flag| flag == Flag::Seen),
                    "hasAttachments": row.bodystructure().is_some_and(transport::has_attachments)
                }),
            );
        }
        if entries.len() >= limit {
            break;
        }
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry["uid"].as_u64()));
    let has_more = entries.len() > limit || total > inspected;
    entries.truncate(limit);
    Ok(json!({"folder":folder,"messages":entries,"hasMore":has_more}).to_string())
}

async fn load(account: &Account, query: &Query, mark_read: bool) -> Result<Vec<u8>, String> {
    let mut imap = transport::imap(account).await?;
    load_on(&mut imap, query, mark_read).await
}

pub(super) async fn load_on(
    imap: &mut transport::Imap,
    query: &Query,
    mark_read: bool,
) -> Result<Vec<u8>, String> {
    if query.uid == 0 {
        return Err("必须给出邮件 UID".into());
    }
    let folder = query.folder()?;
    transport::select(imap, folder, !mark_read).await?;
    let set = query.uid.to_string();
    let fetch = format!("(UID BODY.PEEK[]<0.{}>)", MAX_MESSAGE + 1);
    let mut responses = imap
        .uid_fetch(&set, fetch)
        .await
        .map_err(|_| "无法读取邮件")?;
    let mut bytes = None;
    while let Some(row) = responses.next().await {
        let row = row.map_err(|_| "无法读取邮件")?;
        if row.uid == Some(query.uid) {
            bytes = row.body().map(<[u8]>::to_vec);
        }
    }
    drop(responses);
    let bytes = bytes.ok_or("邮件不存在")?;
    if bytes.len() > MAX_MESSAGE {
        return Err("邮件原件超过 26 MiB".into());
    }
    if mark_read {
        let mut flags = imap
            .uid_store(&set, "+FLAGS.SILENT (\\Seen)")
            .await
            .map_err(|_| "无法标记邮件为已读")?;
        while flags
            .try_next()
            .await
            .map_err(|_| "无法标记邮件为已读")?
            .is_some()
        {}
    }
    Ok(bytes)
}

fn parse(bytes: &[u8]) -> Result<Message<'_>, String> {
    MessageParser::default()
        .parse(bytes)
        .ok_or_else(|| "无法解析邮件".into())
}

pub(crate) async fn read(account: &Account, query: &Query) -> Result<String, String> {
    let bytes = load(account, query, true).await?;
    describe(&bytes, query.uid)
}

pub(super) fn describe(bytes: &[u8], uid: u32) -> Result<String, String> {
    let message = parse(bytes)?;
    let body = message.body_text(0).unwrap_or_default();
    let attachments = message
        .attachments()
        .enumerate()
        .map(|(index, part)| {
            json!({"index":index + 1,"name":part.attachment_name().unwrap_or("attachment"),
            "size":part.contents().len()})
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "uid":uid,"from":addresses(message.from()),"to":addresses(message.to()),"cc":addresses(message.cc()),
        "subject":message.subject().unwrap_or(""),"date":message.date().map(|date| date.to_rfc3339()),
        "body":truncate(&body, MAX_BODY),"truncated":body.len() > MAX_BODY,"attachments":attachments,
    }).to_string())
}

pub(crate) async fn download(
    account: &Account,
    query: &Query,
) -> Result<(String, Vec<u8>), String> {
    if query.index == 0 {
        return Err("必须给出附件编号".into());
    }
    let bytes = load(account, query, false).await?;
    let message = parse(&bytes)?;
    let part = message
        .attachments()
        .nth(query.index - 1)
        .ok_or("邮件附件不存在")?;
    let basename = part
        .attachment_name()
        .unwrap_or("attachment")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    let safe = basename
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, ':' | '<' | '>' | '|' | '?' | '*' | '"'))
        .take(100)
        .collect::<String>();
    let name = if safe.trim_matches(['.', ' ']).is_empty() {
        "attachment".to_owned()
    } else {
        safe
    };
    if part.contents().len() > MAX_ATTACHMENTS {
        return Err("邮件附件超过 18 MiB".into());
    }
    Ok((name, part.contents().to_vec()))
}

pub(crate) struct Prepared {
    pub(crate) detail: String,
    pub(super) message: Outgoing,
}

pub(crate) async fn prepare(
    account: &Account,
    mut query: Query,
    workspace: Option<&Workspace>,
    reply: bool,
) -> Result<Prepared, String> {
    if query.body.len() > MAX_BODY
        || query.subject.len() > 998
        || query.subject.contains(['\r', '\n', '\0'])
    {
        return Err("邮件主题或正文超出限制".into());
    }
    if reply && query.body.trim().is_empty()
        || !reply && query.body.trim().is_empty() && query.subject.trim().is_empty()
    {
        return Err("请填写邮件主题和正文".into());
    }
    let mut to = recipients(&query.to)?;
    let mut cc = recipients(&query.cc)?;
    let bcc = if reply {
        Vec::new()
    } else {
        recipients(&query.bcc)?
    };
    let mut subject = query.subject.trim().to_owned();
    let mut body = std::mem::take(&mut query.body);
    let from = account
        .address
        .parse::<Address>()
        .map_err(|_| "邮箱地址无效")?;
    let mut builder = Outgoing::builder()
        .from(Recipient::new(
            (!account.name.is_empty()).then(|| account.name.clone()),
            from,
        ))
        .message_id(None);
    if reply {
        let bytes = load(account, &query, false).await?;
        let original = parse(&bytes)?;
        let target = original.reply_to().or_else(|| original.from());
        to = addresses(target)
            .into_iter()
            .map(|a| a.parse::<Recipient>().map_err(|_| "原信回复地址无效"))
            .collect::<Result<_, _>>()?;
        if query.reply_all {
            for address in addresses(original.to())
                .into_iter()
                .chain(addresses(original.cc()))
            {
                if let Ok(recipient) = address.parse() {
                    cc.push(recipient);
                }
            }
        }
        let mut seen = HashSet::from([account.address.to_ascii_lowercase()]);
        to.retain(|recipient| seen.insert(recipient.email.to_string().to_ascii_lowercase()));
        cc.retain(|recipient| seen.insert(recipient.email.to_string().to_ascii_lowercase()));
        let original_subject = original.subject().unwrap_or_default();
        let original_subject = truncate(original_subject, 512).replace(['\r', '\n'], " ");
        subject = if original_subject
            .get(..3)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("re:"))
        {
            original_subject
        } else {
            format!("Re: {original_subject}")
        };
        let quoted = original.body_text(0).unwrap_or_default();
        body.push_str("\n\n");
        for line in truncate(&quoted, MAX_BODY / 2).lines() {
            body.push_str("> ");
            body.push_str(line);
            body.push('\n');
        }
        if let Some(id) = original.message_id().and_then(message_id) {
            let header = original.references();
            let list = header
                .as_text_list()
                .into_iter()
                .flatten()
                .map(|value| value.as_ref())
                .chain(header.as_text())
                .filter_map(message_id)
                .take(24)
                .collect::<Vec<_>>();
            builder = builder
                .in_reply_to(id.clone())
                .references([list.join(" "), id].join(" ").trim().to_owned());
        }
    }
    if to.is_empty() {
        return Err("邮件需要至少一个收件人".into());
    }
    let display = |recipients: &[Recipient]| {
        recipients
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let detail = format!(
        "发件人：{}\n收件人：{}\n抄送：{}\n密送：{}\n主题：{subject}\n附件：{}\n\n{body}",
        account.address,
        display(&to),
        display(&cc),
        display(&bcc),
        query.attachments.join(", ")
    );
    for recipient in to {
        builder = builder.to(recipient);
    }
    for recipient in cc {
        builder = builder.cc(recipient);
    }
    for recipient in bcc {
        builder = builder.bcc(recipient);
    }
    builder = builder.subject(subject);
    let mut mixed = MultiPart::mixed().singlepart(SinglePart::plain(body));
    let mut total: usize = 0;
    if query.attachments.len() > 32 {
        return Err("每封邮件最多 32 个附件".into());
    }
    for path in query.attachments {
        let workspace = workspace.ok_or("此会话没有可用工作区")?;
        let name = Path::new(&path)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.chars().any(char::is_control))
            .ok_or("附件名称无效")?;
        let mut bytes = Vec::new();
        workspace
            .open_binary_file(&path)?
            .take((MAX_ATTACHMENTS.saturating_sub(total) + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| "无法读取邮件附件")?;
        total += bytes.len();
        if total > MAX_ATTACHMENTS {
            return Err("邮件附件共超过 18 MiB".into());
        }
        mixed = mixed.singlepart(Attachment::new(name.to_owned()).body(
            bytes,
            ContentType::parse("application/octet-stream").expect("valid attachment MIME type"),
        ));
    }
    let message = builder.multipart(mixed).map_err(|_| "无法构建邮件")?;
    Ok(Prepared { detail, message })
}

fn recipients(raw: &str) -> Result<Vec<Recipient>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    if raw.len() > 8192 || raw.contains(['\r', '\n', '\0']) {
        return Err("邮件收件人格式无效".into());
    }
    let recipients: Mailboxes = raw.parse().map_err(|_| "邮件收件人地址无效")?;
    Ok(recipients.into_iter().collect())
}

fn message_id(id: &str) -> Option<String> {
    let id = id.trim_matches(['<', '>']);
    (!id.is_empty()
        && id.len() <= 256
        && !id.contains(['<', '>'])
        && !id.chars().any(char::is_whitespace))
    .then(|| format!("<{id}>"))
}

pub(crate) async fn send(account: &Account, prepared: Prepared) -> Result<String, String> {
    let smtp = transport::smtp(account)?;
    let formatted = prepared.message.formatted();
    let result = timeout(
        TIMEOUT,
        smtp.send_raw(prepared.message.envelope(), &formatted),
    )
    .await;
    match result {
        Ok(Ok(_)) => (),
        Ok(Err(error)) if error.is_permanent() || error.is_transient() => {
            return Err("发信服务器拒绝了邮件，请检查邮箱设置或收件地址".into());
        }
        _ => return Err("发信结果待核对，请先检查已发送邮件，再决定是否重试".into()),
    }
    match timeout(TIMEOUT, transport::save_sent(account, &formatted)).await {
        Ok(Ok(Some(folder))) => Ok(format!("邮件已发送并存入「{folder}」。")),
        Ok(Ok(None)) => Ok("邮件已发送。".into()),
        _ => Ok("邮件已发送，保存到已发送文件夹失败。".into()),
    }
}
