use super::*;

#[test]
fn two_routes_matching_the_same_requests_are_rejected() {
    let diagnostics = errors(
        r#"
global { http ":8080" }
site "*" {
    route "/api/*" { respond "a" }
    route "/api/*" { respond "b" }
}
"#,
    );
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code == Code::Duplicate && d.message.contains("exactly the same requests"))
    );
}

#[test]
fn a_match_condition_makes_two_routes_distinguishable() {
    let spec = spec(
        r#"
global { http ":8080" }
site "*" {
    route "/api/*" {
        match header="x-canary=1"
        respond "canary"
    }
    route "/api/*" { respond "stable" }
}
"#,
    );
    assert_eq!(spec.sites[0].routes.len(), 2);
    // The one with an extra condition is tried first.
    assert_eq!(spec.sites[0].routes[0].matchers.len(), 1);
}

#[test]
fn equal_rank_overlapping_headers_require_an_exclusion_proof() {
    let text = r#"
global { http ":8080" }
site "*" {
    route "/api" id="one" {
        match header="x-a=1"
        respond "a"
    }
    route "/api" id="two" {
        match header="x-b=1"
        respond "b"
    }
}
"#;
    let conflicts = errors(text);
    assert!(
        conflicts
            .iter()
            .any(|d| d.code == Code::Duplicate && d.message.contains("may match"))
    );
    assert_eq!(spec(&text.replace("x-b=1", "x-a=2")).sites[0].routes.len(), 2);
    assert_eq!(
        spec(&text.replace("header=\"x-b=1\"", "not-header=\"x-a=1\"")).sites[0]
            .routes
            .len(),
        2
    );
}

#[test]
fn priority_breaks_ties_but_never_overrides_specificity_or_legalizes_duplicates() {
    let text = r#"
global { http ":8080" }
site "*" {
    route "/api" id="a" { match header="x-a"; respond "a" }
    route "/api" id="z" priority=1 { match header="x-b"; respond "b" }
    route "/api" id="both" priority=-10 { match header="x-a" query="test"; respond "both" }
    route "/*" id="prefix" priority=20 { respond "prefix" }
}
"#;
    let parsed = spec(text);
    let routes = &parsed.sites[0].routes;
    assert_eq!(
        routes.iter().map(|r| r.id.name()).collect::<Vec<_>>(),
        ["both", "z", "a", "prefix"]
    );
    assert_eq!(
        parsed.fingerprint(),
        spec(&text.replace("id=\"a\"", "id=\"a\" priority=0")).fingerprint()
    );
    assert_ne!(
        parsed.fingerprint(),
        spec(&text.replace("priority=1", "priority=2")).fingerprint()
    );
    assert!(has(&errors(&text.replace("x-b", "x-a")), Code::Duplicate));
    for bad in ["2147483648", "\"1\"", "#true"] {
        assert!(has(
            &errors(&text.replace("priority=1", &format!("priority={bad}"))),
            Code::InvalidValue
        ));
    }
}

#[test]
fn negative_predicates_exclude_only_proven_subsets() {
    let source = |a: &str, b: &str| {
        format!(
            r#"
global {{ http ":8080" }}
site "*" {{
    route "/" {{ match {a}; respond "a" }}
    route "/" {{ match {b}; respond "b" }}
}}
"#
        )
    };
    for key in ["header", "query", "cookie"] {
        let exact = format!("{key}=\"name=1\"");
        let any = format!("{key}=\"name\"");
        spec(&source(&exact, &format!("not-{any}")));
        assert!(has(
            &errors(&source(&any, &format!("not-{exact}"))),
            Code::Duplicate
        ));
    }
    spec(&source("not-tls=#true", "not-tls=#false"));
    spec(&source(
        r#"client-ip="10.0.1.0/24""#,
        r#"not-client-ip="10.0.0.0/8""#,
    ));
    assert!(has(
        &errors(&source(
            r#"client-ip="10.0.0.0/8""#,
            r#"not-client-ip="10.0.1.0/24""#
        )),
        Code::Duplicate
    ));
}
