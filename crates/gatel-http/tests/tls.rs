//! Terminating TLS.

mod support;

use std::net::SocketAddr;

use gatel_plan::Outcome;
use support::*;

// ---------------------------------------------------------------------------
// TLS
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_manual_certificate_serves_https() {
    let gateway = Gateway::new("tls-manual");
    let port = free_port();
    let tls = manual_certificate(&gateway, "secure.example.com");

    let outcome = gateway
        .apply(&format!(
            r#"
global {{ https "127.0.0.1:{port}" }}
site "secure.example.com" {{
    {tls}
    route "/" {{ respond "over tls" }}
}}
"#
        ))
        .await;
    assert!(matches!(outcome, Outcome::Started { .. }), "{outcome:?}");

    let committed = gateway.store.current().unwrap();
    let listener = committed.runtime.listeners.values().next().unwrap();
    assert!(listener.is_tls(), "an https listener must terminate TLS");
    // Offering h2 first is what lets a modern client skip a round trip.
    let (_, config) = listener
        .tls
        .as_ref()
        .unwrap()
        .select(Some("secure.example.com"))
        .unwrap();
    assert_eq!(config.alpn_protocols, vec![b"h2".to_vec(), b"http/1.1".to_vec()]);
}

#[tokio::test]
async fn a_plaintext_request_to_a_tls_port_is_refused_not_answered() {
    let gateway = Gateway::new("tls-plaintext");
    let port = free_port();
    let tls = manual_certificate(&gateway, "secure.example.com");
    gateway
        .apply(&format!(
            r#"
global {{ https "127.0.0.1:{port}" }}
site "secure.example.com" {{
    {tls}
    route "/" {{ respond "over tls" }}
}}
"#
        ))
        .await;

    let response = get(gateway.address(), "/").await;
    // rustls answers with a fatal alert record (0x15) rather than parsing the
    // bytes as a request. What matters is that it is not an HTTP response.
    assert!(
        !response.starts_with("HTTP/"),
        "a TLS port must not answer plaintext: {response:?}"
    );
    assert!(
        response.is_empty() || response.as_bytes()[0] == 0x15,
        "expected a TLS alert, got {response:?}"
    );
}

#[tokio::test]
async fn a_certificate_that_will_not_load_stops_the_reload() {
    let gateway = Gateway::new("tls-bad");
    let port = free_port();
    let tls = manual_certificate(&gateway, "secure.example.com");
    gateway
        .apply(&format!(
            "global {{ https \"127.0.0.1:{port}\" }}\nsite \"secure.example.com\" {{ {tls}\n route \"/\" {{ respond \"good\" }} }}\n"
        ))
        .await;
    assert_eq!(gateway.store.status().generation.number(), 1);

    // Replace the key with one from a different certificate.
    let other = rcgen::generate_simple_self_signed(vec!["other.example.com".to_string()]).unwrap();
    write_key(
        &gateway.directory.join("key.pem"),
        &other.signing_key.serialize_pem(),
    );

    let outcome = gateway
        .apply(&format!(
            "global {{ https \"127.0.0.1:{port}\" }}\nsite \"secure.example.com\" {{ {tls}\n route \"/\" {{ respond \"changed\" }} }}\n"
        ))
        .await;
    assert!(matches!(outcome, Outcome::PrepareFailed(_)), "{outcome:?}");
    assert_eq!(
        gateway.store.status().generation.number(),
        1,
        "the previous generation still serves"
    );
}

#[tokio::test]
async fn the_development_authority_issues_for_a_named_site() {
    let gateway = Gateway::new("tls-internal");
    let port = free_port();

    let outcome = gateway
        .apply(&format!(
            r#"
global {{ https "127.0.0.1:{port}" }}
site "app.localhost" {{
    tls internal
    route "/" {{ respond "issued locally" }}
}}
"#
        ))
        .await;
    assert!(matches!(outcome, Outcome::Started { .. }), "{outcome:?}");
    assert_eq!(gateway.certificates.len(), 1);
    assert!(
        gateway.directory.join("ca").join("root.pem").exists(),
        "the root must be on disk to trust"
    );
}

#[tokio::test]
async fn a_site_on_a_tls_listener_without_a_certificate_is_rejected() {
    let gateway = Gateway::new("tls-nocert");
    let port = free_port();
    let outcome = gateway
        .apply(&format!(
            "global {{ https \"127.0.0.1:{port}\" }}\nsite \"secure.example.com\" {{ route \"/\" {{ respond \"x\" }} }}\n"
        ))
        .await;
    // The compiler catches this before preparation: a site with no `tls` is
    // not served on an https listener at all, so it has no listener.
    assert!(matches!(outcome, Outcome::Rejected(_)), "{outcome:?}");
}

#[tokio::test]
async fn plaintext_and_tls_listeners_coexist() {
    let gateway = Gateway::new("tls-both");
    let plain = free_port();
    let secure = free_port();
    let tls = manual_certificate(&gateway, "secure.example.com");

    gateway
        .apply(&format!(
            r#"
global {{
    http "plain" "127.0.0.1:{plain}"
    https "secure" "127.0.0.1:{secure}"
}}
site "secure.example.com" {{
    {tls}
    route "/" {{ respond "secure" }}
}}
site "*" {{
    route "/" {{ respond "plain" }}
}}
"#
        ))
        .await;

    let committed = gateway.store.current().unwrap();
    assert_eq!(committed.runtime.listeners.len(), 2);
    let plain_address: SocketAddr = format!("127.0.0.1:{plain}").parse().unwrap();
    assert!(get(plain_address, "/").await.contains("plain"));

    let secure_address: SocketAddr = format!("127.0.0.1:{secure}").parse().unwrap();
    assert!(
        committed.runtime.listeners.get(&secure_address).unwrap().is_tls(),
        "only the https listener terminates TLS"
    );
}

#[tokio::test]
async fn a_local_name_is_served_over_tls_without_being_asked() {
    // What a test environment should feel like: an https listener, a site, and
    // nothing about certificates.
    let gateway = Gateway::new("tls-automatic");
    let port = free_port();
    let outcome = gateway
        .apply(&format!(
            r#"
global {{ https "127.0.0.1:{port}" }}
site "localhost" id="local" {{
    route "/*" id="root" {{ respond "over tls\n" }}
}}
"#
        ))
        .await;
    assert!(
        matches!(outcome, gatel_plan::Outcome::Started { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        gateway.certificates.len(),
        1,
        "the development authority issued one during prepare"
    );
}

#[tokio::test]
async fn a_development_certificate_is_issued_once_and_then_kept() {
    let gateway = Gateway::new("tls-automatic-reload");
    let port = free_port();
    let config = |body: &str| {
        format!(
            r#"
global {{ https "127.0.0.1:{port}" }}
site "localhost" id="local" {{
    route "/*" id="root" {{ respond "{body}" }}
}}
"#
        )
    };
    gateway.apply(&config("first")).await;
    let first = gateway
        .certificates
        .get(&gatel_model::ResourceId::new(
            gatel_model::ResourceKind::Site,
            "local",
        ))
        .expect("a certificate");

    gateway.apply(&config("second")).await;
    let second = gateway
        .certificates
        .get(&gatel_model::ResourceId::new(
            gatel_model::ResourceKind::Site,
            "local",
        ))
        .expect("still a certificate");

    // A new certificate on every reload would make browsers re-prompt and
    // would defeat session resumption.
    assert!(
        std::sync::Arc::ptr_eq(&first.certified, &second.certified),
        "the same certificate survived the reload"
    );
}

#[tokio::test]
async fn a_public_name_with_no_certificate_is_refused_at_compile_time() {
    let gateway = Gateway::new("tls-public");
    let port = free_port();
    let outcome = gateway
        .apply(&format!(
            r#"
global {{ https "127.0.0.1:{port}" }}
site "example.com" id="public" {{
    route "/*" id="root" {{ respond "hi\n" }}
}}
"#
        ))
        .await;
    // Not a prepare failure and not a bad handshake later: nothing this
    // process could sign would be accepted for that name.
    let gatel_plan::Outcome::Rejected(diagnostics) = outcome else {
        panic!("expected the configuration to be refused: {outcome:?}");
    };
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("has no certificate")),
        "{diagnostics}"
    );
}

#[tokio::test]
async fn public_sni_does_not_inherit_or_bypass_private_client_auth() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let gateway = Gateway::new("tls-isolated");
    let port = free_port();
    let generated =
        rcgen::generate_simple_self_signed(vec!["public.example.com".into(), "private.example.com".into()])
            .unwrap();
    std::fs::write(gateway.directory.join("cert.pem"), generated.cert.pem()).unwrap();
    write_key(
        &gateway.directory.join("key.pem"),
        &generated.signing_key.serialize_pem(),
    );
    let tls = r#"tls cert="cert.pem" key="key.pem""#;
    let outcome = gateway
        .apply(&format!(
            r#"
global {{ https "127.0.0.1:{port}" }}
site "public.example.com" {{
    {tls}
    route "/" {{ respond "public" }}
}}
site "private.example.com" {{
    {tls} {{ client-auth "required" ca="cert.pem"; }}
    route "/" {{ respond "private" }}
}}
"#
        ))
        .await;
    assert!(matches!(outcome, Outcome::Started { .. }), "{outcome:?}");
    let cert = gatel_tls::Certificate::from_pem_files(
        &gateway.directory.join("cert.pem"),
        &gateway.directory.join("key.pem"),
    )
    .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.certified.cert[0].clone()).unwrap();
    let config = rustls::ClientConfig::builder_with_provider(gatel_tls::crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
    for (host, status) in [("public.example.com", 200), ("private.example.com", 421)] {
        let tcp = tokio::net::TcpStream::connect(gateway.address()).await.unwrap();
        let mut stream = connector
            .connect("public.example.com".try_into().unwrap(), tcp)
            .await
            .unwrap();
        stream
            .write_all(format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with(&format!("HTTP/1.1 {status}")), "{answer}");
        assert!(!answer.ends_with("private"));
    }
    // Both names match the server certificate. Only the private SNI must
    // fail without a client identity. In TLS 1.3 the alert may arrive on read.
    let tcp = tokio::net::TcpStream::connect(gateway.address()).await.unwrap();
    if let Ok(mut stream) = connector
        .connect("private.example.com".try_into().unwrap(), tcp)
        .await
    {
        let _ = stream
            .write_all(b"GET / HTTP/1.1\r\nHost: private.example.com\r\nConnection: close\r\n\r\n")
            .await;
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer).await;
        assert!(answer.is_empty(), "private site accepted anonymous request");
    }
    gateway.stop().await;
}
