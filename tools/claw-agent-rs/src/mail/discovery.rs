use std::{net::IpAddr, sync::LazyLock, time::Duration};

use hickory_resolver::{
    TokioResolver,
    config::{NameServerConfigGroup, ResolverConfig},
    name_server::TokioConnectionProvider,
    proto::rr::{RData, RecordType},
};

use super::settings::Account;

static SYSTEM: LazyLock<Option<TokioResolver>> = LazyLock::new(|| {
    TokioResolver::builder_tokio()
        .ok()
        .map(|builder| builder.build())
});
static PUBLIC: LazyLock<TokioResolver> = LazyLock::new(|| {
    let servers = NameServerConfigGroup::from_ips_clear(&[IpAddr::from([223, 5, 5, 5])], 53, false);
    TokioResolver::builder_with_config(
        ResolverConfig::from_parts(None, vec![], servers),
        TokioConnectionProvider::default(),
    )
    .build()
});

type Servers = (String, String, u16);

const PERSONAL: &[&str] = &[
    "qq.com",
    "foxmail.com",
    "vip.qq.com",
    "163.com",
    "126.com",
    "yeah.net",
    "vip.163.com",
    "sina.com",
    "sohu.com",
    "aliyun.com",
    "139.com",
    "gmail.com",
    "googlemail.com",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "icloud.com",
    "me.com",
    "yahoo.com",
];

pub(super) async fn resolve(mut account: Account) -> Result<Account, String> {
    if account.imap_host.trim().is_empty() && account.smtp_host.trim().is_empty() {
        let domain = account.domain().to_ascii_lowercase();
        if !domain.is_empty()
            && !PERSONAL.contains(&domain.as_str())
            && let Ok(Some((imap, smtp, smtp_port))) =
                tokio::time::timeout(Duration::from_secs(6), discover(&domain)).await
        {
            account.imap_host = imap;
            account.smtp_host = smtp;
            if account.smtp_port == 0 {
                account.smtp_port = smtp_port;
            }
        }
    }
    account.normalize()
}

async fn discover(domain: &str) -> Option<Servers> {
    let qualified = format!("{domain}.");
    if let Some(resolver) = SYSTEM.as_ref() {
        let imap = format!("imap.{qualified}");
        let smtp = format!("smtp.{qualified}");
        let (incoming, outgoing) = tokio::join!(cname(resolver, &imap), cname(resolver, &smtp));
        if let (Some(incoming), Some(outgoing)) = (incoming, outgoing) {
            return Some((incoming, outgoing, 465));
        }
        if let Ok(records) = resolver.mx_lookup(qualified.as_str()).await
            && records.iter().next().is_some()
        {
            return records
                .iter()
                .find_map(|record| from_mx(&record.exchange().to_utf8()));
        }
    }
    let records = PUBLIC.mx_lookup(qualified.as_str()).await.ok()?;
    records
        .iter()
        .find_map(|record| from_mx(&record.exchange().to_utf8()))
}

async fn cname(resolver: &TokioResolver, name: &str) -> Option<String> {
    let lookup = resolver.lookup(name, RecordType::CNAME).await.ok()?;
    lookup
        .iter()
        .filter_map(|record| {
            let RData::CNAME(alias) = record else {
                return None;
            };
            let target = alias.to_utf8();
            (target != name).then(|| target.trim_end_matches('.').to_ascii_lowercase())
        })
        .last()
}

fn from_mx(host: &str) -> Option<Servers> {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let ends = |suffix: &str| {
        host == suffix
            || host
                .strip_suffix(suffix)
                .is_some_and(|prefix| prefix.ends_with('.'))
    };
    let (imap, smtp, port) = if ends("mxmail.netease.com") || ends("qiye.163.com") {
        ("imap.qiye.163.com", "smtp.qiye.163.com", 465)
    } else if ends("exmail.qq.com") || matches!(host.as_str(), "mxbiz1.qq.com" | "mxbiz2.qq.com") {
        ("imap.exmail.qq.com", "smtp.exmail.qq.com", 465)
    } else if ends("mxhichina.com") || ends("qiye.aliyun.com") {
        ("imap.qiye.aliyun.com", "smtp.qiye.aliyun.com", 465)
    } else if ends("feishu.cn") {
        ("imap.feishu.cn", "smtp.feishu.cn", 465)
    } else if ends("larksuite.com") {
        ("imap.larksuite.com", "smtp.larksuite.com", 465)
    } else if ends("google.com") || ends("googlemail.com") {
        ("imap.gmail.com", "smtp.gmail.com", 465)
    } else if ends("mail.protection.outlook.com") {
        ("outlook.office365.com", "smtp.office365.com", 587)
    } else if ends("zoho.com") {
        ("imap.zoho.com", "smtp.zoho.com", 465)
    } else if ends("zoho.com.cn") {
        ("imap.zoho.com.cn", "smtp.zoho.com.cn", 465)
    } else {
        return None;
    };
    Some((imap.into(), smtp.into(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mx_matches_the_provider_domain_on_a_label_boundary() {
        assert_eq!(
            from_mx("EXAMPLE.MAIL.PROTECTION.OUTLOOK.COM."),
            Some((
                "outlook.office365.com".into(),
                "smtp.office365.com".into(),
                587
            ))
        );
        assert_eq!(
            from_mx("mxbiz1.qq.com"),
            Some((
                "imap.exmail.qq.com".into(),
                "smtp.exmail.qq.com".into(),
                465
            ))
        );
        assert!(from_mx("notgoogle.com").is_none());
        assert!(from_mx("google.com.example.org").is_none());
    }
}
