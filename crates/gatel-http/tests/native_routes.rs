//! Exercise the KDL parser, compiler and Salvo service over HTTP.
mod support;
use gatel_plan::Outcome;
use support::*;

async fn start(gateway: &Gateway, routes: &str) {
    let port = free_port();
    let config = format!("global {{ http \"127.0.0.1:{port}\" }}\nsite \"*\" {{\n{routes}\n}}");
    let outcome = gateway.apply(&config).await;
    assert!(matches!(outcome, Outcome::Started { .. }), "{outcome:?}");
}

async fn verify(gateway: &Gateway, cases: &[(&str, &str)]) {
    for &(path, expected) in cases {
        let response = get(gateway.address(), path).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{path} {response}");
        assert_eq!(response.split_once("\r\n\r\n").unwrap().1, expected, "{path}");
    }
}

#[tokio::test]
async fn native_patterns_and_legacy_prefixes_coexist_in_specificity_order() {
    let gateway = Gateway::new("templates");
    start(
        &gateway,
        r#"
        route "/*" { respond "fallback" }
        route "/api*" { respond "text" }
        route "/api/*" { respond "subtree" }
        route "/api/{name}/{**rest}" { respond "deep" }
        route "/api/{name}" { respond "single" }
        route "/api/{id:num}" { method "GET"; respond "number" }
        route "/api/42" { respond "exact" }
        route "/opt/{*?name}" { respond "optional" }
        route "/tree/{*+rest}" { respond "children" }
        route "/all/{**rest}" { respond "all" }
        route "/short/{*rest}" { respond "short" }
        route "/css/{name}.css" { respond "style" }
        route "/slug/{s|[a-z]+}" { respond "slug" }
        route "/fixed/{n:num[3]}" { respond "three" }
        route "/{{literal}}/{id}" { respond "escaped" }
        route "/hex/{n:hex}" { respond "hex" }
        route "/%7Bfixed%7D" { respond "braces" }
    "#,
    )
    .await;
    verify(
        &gateway,
        &[
            ("/", "fallback"),
            ("/other/a", "fallback"),
            ("/apix", "text"),
            ("/api", "subtree"),
            ("/api/", "subtree"),
            ("/api/42", "exact"),
            ("/api/42/", "number"),
            ("/api/43?x=1", "number"),
            ("/api/a", "single"),
            ("/api/a/b/c", "deep"),
            ("/api%2F43", "number"),
            ("/api%5c43", "number"),
            ("/opt", "optional"),
            ("/opt/a", "optional"),
            ("/opt/a/b", "fallback"),
            ("/tree", "fallback"),
            ("/tree/", "fallback"),
            ("/tree/a", "children"),
            ("/tree/a/b", "children"),
            ("/all", "all"),
            ("/all/a/b", "all"),
            ("/short", "short"),
            ("/short/a/b", "short"),
            ("/css/site.css", "style"),
            ("/css/sub/site.css", "fallback"),
            ("/css/site.js", "fallback"),
            ("/slug/abc", "slug"),
            ("/slug/123", "fallback"),
            ("/fixed/042", "three"),
            ("/fixed/42", "fallback"),
            ("/%7Bliteral%7D/value", "escaped"),
            ("/hex/FF01", "hex"),
            ("/hex/xyz", "fallback"),
            ("/%7Bfixed%7D", "braces"),
        ],
    )
    .await;
    gateway.stop().await;
}

#[tokio::test]
async fn mixed_wildcard_handles_literal_percent_in_the_decoded_prefix() {
    let gateway = Gateway::new("mixed-decoded-tail");
    start(
        &gateway,
        r#"
        route "/api/first{id}world{**rest}" { respond "hit" }
        route "/*" { respond "fallback" }
    "#,
    )
    .await;
    // The first request uses Salvo's wire path. Encoded separators force
    // canonical lookup, where %20 in the captured id is already literal.
    verify(
        &gateway,
        &[
            ("/api/first%2520worldx", "hit"),
            ("/api%2Ffirst%2520worldreport", "hit"),
            ("/api%2Ffirst%2520worldx", "hit"),
            ("/api%5Cfirst%2520world%E7%8C%AB", "hit"),
            ("/api%2Ffirst%2520other", "fallback"),
        ],
    )
    .await;
    gateway.stop().await;
}

#[tokio::test]
async fn real_entries_use_the_public_target_before_index_and_fallback() {
    let gateway = Gateway::new("predicate");
    let root = gateway.directory.join("www");
    std::fs::create_dir_all(root.join("v1.0")).unwrap();
    std::fs::write(root.join("LICENSE"), "file").unwrap();
    std::fs::write(root.join(".env"), "secret").unwrap();
    std::fs::write(root.join("v1.0/index.html"), "index").unwrap();
    start(
        &gateway,
        r#"
        route "/{entry}" { method "GET"; match file="exists"; file-server root="www" }
        route "/{entry}" { method "GET"; match directory="exists" root="www"; respond "dir" }
        route "/{*+path}" { match file="exists" root="www"; respond "nested" }
        route "/*" { respond "missing" }
    "#,
    )
    .await;
    verify(
        &gateway,
        &[
            ("/LICENSE", "file"),
            ("/v1.0", "dir"),
            ("/v1.0/", "dir"),
            ("/v1.0/index.html", "nested"),
            ("/v1.0%2Findex.html", "nested"),
            ("/v1.0%2Fabsent", "missing"),
            ("/absent.css", "missing"),
            ("/.env", "missing"),
            ("/%2eenv", "missing"),
            ("/v1.0/%2E%2E/LICENSE", "missing"),
            ("/", "missing"),
        ],
    )
    .await;
    gateway.stop().await;
}

#[tokio::test]
async fn reject_invalid_patterns_duplicate_shapes_and_unusable_file_conditions() {
    let gateway = Gateway::new("invalid-pattern");
    for routes in [
        r#"route "/{id}/{id}" { respond "a" }"#,
        r#"route "/{**rest}/end" { respond "a" }"#,
        r#"route "/{id|[}" { respond "a" }"#,
        r#"route "/{id:unknown}" { respond "a" }"#,
        r#"route "/{x}" { respond "a" }; route "/{y}" priority=1 { respond "b" }"#,
        r#"route "/api/*" { respond "a" }; route "/api/{**rest}" { respond "b" }"#,
        r#"route "/*" { match file="yes" root="."; respond "a" }"#,
        r#"route "/*" { match file="exists"; respond "a" }"#,
        r#"route "/*" { match file="exists" directory="exists" root="."; respond "a" }"#,
    ] {
        let config = format!(
            "global {{ http \"127.0.0.1:{}\" }}\nsite \"*\" {{ {routes} }}",
            free_port()
        );
        assert!(
            matches!(gateway.apply(&config).await, Outcome::Rejected(_)),
            "{routes}"
        );
    }
    let config = format!(
        r#"global {{ http "127.0.0.1:{}" }}
site "*" {{ route "/*" {{ match directory="exists" root="no-such-root"; respond "a" }} }}"#,
        free_port()
    );
    assert!(
        matches!(gateway.apply(&config).await, Outcome::PrepareFailed(message) if message.contains("invalid match root"))
    );
}
