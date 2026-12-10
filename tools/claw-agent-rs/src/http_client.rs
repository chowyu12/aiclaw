pub(crate) fn builder() -> reqwest::ClientBuilder {
    let client = reqwest::Client::builder();
    // The embedded Tauri host does not initialize the Android JVM verifier.
    #[cfg(target_os = "android")]
    let client = client.tls_certs_only(
        webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .filter_map(|root| reqwest::Certificate::from_der(root.as_ref()).ok()),
    );
    client
}
