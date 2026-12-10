use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use async_imap::{Client, Session};
use lettre::{
    AsyncSmtpTransport, Tokio1Executor,
    transport::smtp::{
        authentication::{Credentials, Mechanism},
        client::{Tls, TlsParameters},
    },
};
use serde_json::{Value, json};
use tokio::{net::TcpStream, time::timeout};
use tokio_rustls::{TlsConnector, client::TlsStream};

use super::settings::Account;

pub(crate) const TIMEOUT: Duration = Duration::from_secs(45);
pub(super) type Imap = Session<TlsStream<TcpStream>>;
// Use the same provider on every mobile and desktop target.
#[allow(deprecated)]
static TLS: LazyLock<Arc<rustls::ClientConfig>> = LazyLock::new(|| {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("supported TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth(),
    )
});

pub(super) async fn imap(account: &Account) -> Result<Imap, String> {
    connect_imap(account, TLS.clone()).await
}

pub(super) async fn connect_imap(
    account: &Account,
    config: Arc<rustls::ClientConfig>,
) -> Result<Imap, String> {
    let name = rustls::pki_types::ServerName::try_from(account.imap_host.clone())
        .map_err(|_| "收信服务器地址无效")?;
    let tcp = TcpStream::connect((account.imap_host.as_str(), account.imap_port))
        .await
        .map_err(|_| "连不上收信服务器")?;
    let implicit = account.imap_port == 993;
    let tcp = if implicit {
        tcp
    } else {
        let mut plain = Client::new(tcp);
        plain
            .read_response()
            .await
            .map_err(|_| "收信服务器握手失败")?
            .ok_or("收信服务器已断开")?;
        plain
            .run_command_and_check_ok("STARTTLS", None)
            .await
            .map_err(|_| "收信服务器未提供 STARTTLS")?;
        plain.into_inner()
    };
    let tls = TlsConnector::from(config)
        .connect(name, tcp)
        .await
        .map_err(|_| "收信服务器 TLS 验证失败")?;
    let mut client = Client::new(tls);
    if implicit {
        client
            .read_response()
            .await
            .map_err(|_| "收信服务器握手失败")?
            .ok_or("收信服务器已断开")?;
    }
    let mut session = client
        .login(&account.username, &account.password)
        .await
        .map_err(|_| "收信服务器拒绝登录，请检查授权码及 IMAP 设置")?;
    if session
        .capabilities()
        .await
        .is_ok_and(|caps| caps.has_str("ID"))
    {
        let _ = session
            .id([("name", Some("AIClaw")), ("vendor", Some("AIClaw"))])
            .await;
    }
    Ok(session)
}

pub(super) fn smtp(account: &Account) -> Result<AsyncSmtpTransport<Tokio1Executor>, String> {
    let tls =
        TlsParameters::new(account.smtp_host.clone()).map_err(|_| "发信服务器 TLS 配置无效")?;
    Ok(smtp_with_tls(account, tls))
}

fn smtp_with_tls(account: &Account, tls: TlsParameters) -> AsyncSmtpTransport<Tokio1Executor> {
    let tls = if account.smtp_port == 465 {
        Tls::Wrapper(tls)
    } else {
        Tls::Required(tls)
    };
    AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&account.smtp_host)
        .tls(tls)
        .port(account.smtp_port)
        .credentials(Credentials::new(
            account.username.clone(),
            account.password.clone(),
        ))
        .authentication(vec![Mechanism::Plain, Mechanism::Login])
        .timeout(Some(TIMEOUT))
        .build()
}

pub(super) async fn test(account: &Account) -> Value {
    let incoming = async {
        let mut imap = imap(account).await?;
        imap.examine("INBOX")
            .await
            .map_err(|_| "无法打开收件箱".to_owned())?;
        Ok(())
    };
    let outgoing = async {
        if smtp(account)?.test_connection().await.unwrap_or(false) {
            Ok(())
        } else {
            Err("发信服务器连接或认证失败，请检查授权码及 SMTP 设置".to_owned())
        }
    };
    let (incoming, outgoing) = tokio::join!(timeout(TIMEOUT, incoming), timeout(TIMEOUT, outgoing));
    let status = |result| match result {
        Ok(Ok(())) => json!({"ok":true}),
        Ok(Err(error)) => json!({"ok":false,"error":error}),
        Err(_) => json!({"ok":false,"error":"连接超时"}),
    };
    json!({"imap":status(incoming),"smtp":status(outgoing)})
}

pub(super) async fn select(imap: &mut Imap, folder: &str, read_only: bool) -> Result<(), String> {
    let result = if read_only {
        imap.examine(folder).await
    } else {
        imap.select(folder).await
    };
    if result.is_ok() {
        return Ok(());
    }
    let folders = folders(imap).await.unwrap_or_default();
    Err(format!(
        "无法打开邮件文件夹。可用文件夹：{}",
        folders
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>()
            .join("、")
    ))
}

async fn folders(imap: &mut Imap) -> Result<Vec<(String, bool)>, String> {
    use async_imap::types::NameAttribute;
    use futures_util::TryStreamExt;

    let mut names = imap
        .list(None, Some("*"))
        .await
        .map_err(|_| "无法列出邮件文件夹")?;
    let mut results = Vec::new();
    while let Some(folder) = names.try_next().await.map_err(|_| "无法列出邮件文件夹")? {
        if !folder.attributes().contains(&NameAttribute::NoSelect) && results.len() < 80 {
            results.push((
                folder.name().to_owned(),
                folder.attributes().contains(&NameAttribute::Sent),
            ));
        }
    }
    Ok(results)
}

pub(super) async fn save_sent(account: &Account, message: &[u8]) -> Result<Option<String>, String> {
    if matches!(
        account.domain().to_ascii_lowercase().as_str(),
        "gmail.com" | "googlemail.com" | "hotmail.com" | "outlook.com" | "live.com"
    ) || account.smtp_host.ends_with(".gmail.com")
        || account.smtp_host.ends_with(".office365.com")
        || account.smtp_host.ends_with(".outlook.com")
    {
        return Ok(None);
    }
    let mut imap = imap(account).await?;
    let folders = folders(&mut imap).await?;
    let (name, _) = folders
        .iter()
        .find(|(_, sent)| *sent)
        .or_else(|| {
            folders.iter().find(|(name, _)| {
                matches!(
                    name.to_ascii_lowercase().as_str(),
                    "sent" | "sent mail" | "sent items" | "sent messages" | "已发送"
                )
            })
        })
        .ok_or("没有找到已发送文件夹")?;
    imap.append(name, Some("(\\Seen)"), None, message)
        .await
        .map_err(|_| "无法存入已发送文件夹")?;
    Ok(Some(name.clone()))
}

pub(super) fn has_attachments(body: &async_imap::imap_proto::BodyStructure<'_>) -> bool {
    use async_imap::imap_proto::BodyStructure;
    let common = match body {
        BodyStructure::Basic { common, .. }
        | BodyStructure::Text { common, .. }
        | BodyStructure::Message { common, .. } => common,
        BodyStructure::Multipart { common, bodies, .. } => {
            if bodies.iter().any(has_attachments) {
                return true;
            }
            common
        }
    };
    common.disposition.as_ref().is_some_and(|disposition| {
        disposition.ty.eq_ignore_ascii_case("attachment")
            || disposition
                .params
                .iter()
                .flatten()
                .any(|(key, _)| key.eq_ignore_ascii_case("filename"))
    }) || common
        .ty
        .params
        .iter()
        .flatten()
        .any(|(key, _)| key.eq_ignore_ascii_case("name"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::message::{self, Query};
    use lettre::{AsyncTransport, transport::smtp::client::Certificate};
    use rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    use tokio_rustls::TlsAcceptor;

    #[allow(deprecated)]
    fn fixture_tls() -> (TlsAcceptor, Arc<rustls::ClientConfig>, Vec<u8>) {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let client = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (
            TlsAcceptor::from(Arc::new(server)),
            Arc::new(client),
            cert.der().to_vec(),
        )
    }

    #[tokio::test]
    async fn imap_and_smtp_authenticate_only_after_tls_upgrade() {
        const INBOUND: &str = concat!(
            "From: Sender <sender@example.org>\r\nTo: me@example.org\r\nSubject: Fixture subject\r\n",
            "Content-Type: multipart/mixed; boundary=local\r\n\r\n",
            "--local\r\nContent-Type: text/plain\r\n\r\nfixture body\r\n",
            "--local\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=notes.txt\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\nSGVsbG8=\r\n--local--\r\n",
        );
        let (acceptor, tls, cert) = fixture_tls();
        let (imap, smtp) = tokio::join!(
            TcpListener::bind("127.0.0.1:0"),
            TcpListener::bind("127.0.0.1:0")
        );
        let imap = imap.unwrap();
        let smtp = smtp.unwrap();
        let account = Account {
            address: "me@example.org".into(),
            imap_host: "localhost".into(),
            smtp_host: "localhost".into(),
            imap_port: imap.local_addr().unwrap().port(),
            smtp_port: smtp.local_addr().unwrap().port(),
            username: "fixture-user".into(),
            password: "fixture-key".into(),
            ..Account::default()
        };
        let imap_tls = acceptor.clone();
        let incoming = tokio::spawn(async move {
            let mut raw = BufReader::new(imap.accept().await.unwrap().0);
            raw.write_all(b"* OK fixture\r\n").await.unwrap();
            let mut line = String::new();
            raw.read_line(&mut line).await.unwrap();
            let (tag, command) = line.trim_end().split_once(' ').unwrap();
            assert_eq!(command, "STARTTLS");
            raw.write_all(format!("{tag} OK begin TLS\r\n").as_bytes())
                .await
                .unwrap();
            let mut stream = BufReader::new(imap_tls.accept(raw.into_inner()).await.unwrap());
            loop {
                line.clear();
                if stream.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let (tag, command) = line.trim_end().split_once(' ').unwrap();
                if command.starts_with("LOGIN ") {
                    assert!(command.contains("fixture-user") && command.contains("fixture-key"));
                } else if command == "CAPABILITY" {
                    stream
                        .write_all(b"* CAPABILITY IMAP4rev1 ID\r\n")
                        .await
                        .unwrap();
                } else if command.starts_with("ID ") {
                    stream.write_all(b"* ID NIL\r\n").await.unwrap();
                } else if command.starts_with("EXAMINE ") || command.starts_with("SELECT ") {
                    stream
                        .write_all(b"* 1 EXISTS\r\n* OK [UIDVALIDITY 42] stable\r\n")
                        .await
                        .unwrap();
                } else if command.starts_with("UID SEARCH ") {
                    stream.write_all(b"* SEARCH 7\r\n").await.unwrap();
                } else if command.starts_with("UID FETCH 7 ") {
                    let header = command.contains("BODY.PEEK[HEADER]");
                    let section = if header { "HEADER" } else { "" };
                    let data = if header {
                        INBOUND.split_once("\r\n\r\n").unwrap().0.to_owned() + "\r\n\r\n"
                    } else {
                        INBOUND.to_owned()
                    };
                    stream.write_all(format!("* 1 FETCH (UID 7 FLAGS () BODY[{section}]<0> {{{}}}\r\n{data})\r\n",data.len()).as_bytes()).await.unwrap();
                } else if command.starts_with("UID STORE 7 ") {
                    assert!(command.contains("\\Seen"));
                } else if command == "LOGOUT" {
                    stream
                        .write_all(format!("* BYE fixture\r\n{tag} OK done\r\n").as_bytes())
                        .await
                        .unwrap();
                    let _ = stream.shutdown().await;
                    break;
                } else {
                    panic!("unexpected IMAP command: {command}");
                }
                stream
                    .write_all(format!("{tag} OK completed\r\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let outgoing = tokio::spawn(async move {
            let mut raw = BufReader::new(smtp.accept().await.unwrap().0);
            let mut line = String::new();
            raw.write_all(b"220 localhost fixture\r\n").await.unwrap();
            raw.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("EHLO "));
            raw.write_all(b"250-localhost\r\n250 STARTTLS\r\n")
                .await
                .unwrap();
            line.clear();
            raw.read_line(&mut line).await.unwrap();
            assert_eq!(line, "STARTTLS\r\n");
            raw.write_all(b"220 Begin TLS\r\n").await.unwrap();
            let mut stream = BufReader::new(acceptor.accept(raw.into_inner()).await.unwrap());
            let mut data = false;
            let mut authenticated = false;
            let mut delivered = false;
            let mut body = String::new();
            loop {
                line.clear();
                if stream.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                if data && line != ".\r\n" {
                    body.push_str(&line);
                    continue;
                }
                let answer: &[u8] = if data {
                    assert!(body.contains("fixture email body"));
                    delivered = true;
                    data = false;
                    b"250 Queued\r\n"
                } else if line.starts_with("EHLO ") {
                    b"250-localhost\r\n250 AUTH PLAIN\r\n"
                } else if let Some(encoded) = line.trim_end().strip_prefix("AUTH PLAIN ") {
                    use base64::{Engine, engine::general_purpose::STANDARD};
                    assert_eq!(
                        STANDARD.decode(encoded).unwrap(),
                        b"\0fixture-user\0fixture-key"
                    );
                    authenticated = true;
                    b"235 Authenticated\r\n"
                } else if line.starts_with("MAIL FROM:") || line.starts_with("RCPT TO:") {
                    assert!(authenticated);
                    b"250 Accepted\r\n"
                } else if line.starts_with("DATA") {
                    data = true;
                    b"354 Send message\r\n"
                } else if line.starts_with("QUIT") {
                    stream.write_all(b"221 Bye\r\n").await.unwrap();
                    break;
                } else {
                    panic!("unexpected SMTP command: {line}");
                };
                stream.write_all(answer).await.unwrap();
            }
            assert!(delivered);
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut session = connect_imap(&account, tls).await.unwrap();
            let list = message::list_on(
                &mut session,
                &Query::parse(r#"{"query":"fixture"}"#).unwrap(),
            )
            .await
            .unwrap();
            assert!(list.contains("Fixture subject"), "{list}");
            let bytes =
                message::load_on(&mut session, &Query::parse(r#"{"uid":7}"#).unwrap(), true)
                    .await
                    .unwrap();
            let received = message::describe(&bytes, 7).unwrap();
            assert!(
                received.contains("fixture body") && received.contains("notes.txt"),
                "{received}"
            );
            session.logout().await.unwrap();
            let parameters = TlsParameters::builder("localhost".into())
                .add_root_certificate(Certificate::from_der(cert).unwrap())
                .build()
                .unwrap();
            let transport = smtp_with_tls(&account, parameters);
            let prepared = message::prepare(
                &account,
                Query::parse(
                    r#"{
                "to":"user@example.org","bcc":"hidden@example.org",
                "subject":"Fixture","body":"fixture email body"
            }"#,
                )
                .unwrap(),
                None,
                false,
            )
            .await
            .unwrap();
            let encoded = prepared.message.formatted();
            assert!(!String::from_utf8_lossy(&encoded).contains("hidden@example.org"));
            assert_eq!(prepared.message.envelope().to().len(), 2);
            transport
                .send_raw(prepared.message.envelope(), &encoded)
                .await
                .unwrap();
            incoming.await.unwrap();
            outgoing.await.unwrap();
        })
        .await
        .unwrap();
    }
}
