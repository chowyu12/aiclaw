use std::{collections::HashMap, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use url::Url;

pub(crate) async fn read_fields(
    stream: &mut TcpStream,
    redirect: &Url,
    accepted: &[&str],
) -> Result<HashMap<String, String>, ()> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 1024];
    while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
        let count = stream.read(&mut buffer).await.map_err(|_| ())?;
        if count == 0 || bytes.len() + count > 16 * 1024 {
            return Err(());
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    if !matches!(request.parse(&bytes), Ok(httparse::Status::Complete(_)))
        || request.method != Some("GET")
    {
        return Err(());
    }
    let expected_host = format!("127.0.0.1:{}", redirect.port_or_known_default().ok_or(())?);
    let mut hosts = request
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("host"));
    if hosts.next().map(|header| header.value) != Some(expected_host.as_bytes())
        || hosts.next().is_some()
    {
        return Err(());
    }
    let target = request.path.ok_or(())?;
    let (path, query) = target.split_once('?').ok_or(())?;
    if path != redirect.path() || query.contains('#') {
        return Err(());
    }
    let mut fields = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if accepted.contains(&key.as_ref())
            && fields
                .insert(key.into_owned(), value.into_owned())
                .is_some()
        {
            return Err(());
        }
    }
    Ok(fields)
}

pub(crate) async fn respond(stream: &mut TcpStream, status: &str, message: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{message}",
        message.len(),
    );
    let _ = timeout(
        Duration::from_secs(1),
        stream.write_all(response.as_bytes()),
    )
    .await;
}
