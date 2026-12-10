use super::*;

#[test]
fn parses_signed_hosts_and_safe_original_names() {
    let origin = "https://ww-aibot-img-1258476243.cos.ap-guangzhou.myqcloud.com";
    assert!(trusted_url(&format!("{origin}/file?ticket=1")).is_ok());
    assert!(trusted_url("https://work.weixin.qq.com/attachment").is_ok());
    for rejected in [
        "https://ww-aibot-img-123.cos.ap-guangzhou.myqcloud.com/file",
        "https://ww-aibot-img-1258476243.cos.ap-guangzhou.myqcloud.com.example.org/file",
        "https://fakeweixin.qq.com/file",
        "https://work.weixin.qq.com@127.0.0.1/file",
        "http://work.weixin.qq.com/file",
        "https://work.weixin.qq.com:9000/file",
    ] {
        assert!(trusted_url(rejected).is_err(), "{rejected}");
    }

    assert_eq!(
        filename("attachment; filename*=UTF-8''%E9%97%AE%E5%80%99.txt").as_deref(),
        Some("问候.txt")
    );
    assert_eq!(
        filename("attachment; filename=\"some/path/name;part.txt\"").as_deref(),
        Some("name;part.txt")
    );
    assert!(filename("attachment; filename=..").is_none());
    assert!(filename("attachment; filename=name\r\nOther: value").is_none());
}

#[test]
fn accepts_padded_and_unpadded_keys_and_rejects_invalid_ciphertext() {
    let key = [7; 32];
    assert_eq!(decode_key(&BASE64_STANDARD.encode(key)), Ok(key));
    assert_eq!(decode_key(&BASE64_STANDARD_NO_PAD.encode(key)), Ok(key));
    assert!(decode_key("invalid").is_err());
    assert!(decrypt(&mut vec![0; 15], key).is_err());
    assert!(decrypt(&mut vec![0; 16], key).is_err());

    let expected = b"test a payload exactly 32 bytes.";
    let mut encrypted = super::super::tests::encrypt_fixture(expected);
    assert_ne!(encrypted, expected);
    decrypt(&mut encrypted, key).unwrap();
    assert_eq!(encrypted, expected);
}
