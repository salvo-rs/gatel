//! Strict validation for `tls` and `client-auth` blocks.

use std::sync::Arc;

use gatel_model::{Code, Diagnostics, Hasher, Node, Snapshot, SourceId, SourceRev, SourceSnapshot};
use gatel_plan::{Bundle, Directive, DirectiveConfig, DirectiveMeta, Registry, Spec, normalize};
use salvo_core::Handler;

struct Respond(DirectiveMeta);
struct RespondConfig;

impl DirectiveConfig for RespondConfig {
    fn hash_into(&self, hasher: &mut Hasher) {
        hasher.update_str("respond");
    }

    fn build(&self, _cx: gatel_plan::BuildContext<'_>) -> Result<Arc<dyn Handler>, String> {
        Err("not built in compiler tests".into())
    }

    fn describe(&self) -> String {
        "respond".into()
    }
}

impl Directive for Respond {
    fn meta(&self) -> &DirectiveMeta {
        &self.0
    }

    fn decode(&self, _node: &Node, _diagnostics: &mut Diagnostics) -> Option<Arc<dyn DirectiveConfig>> {
        Some(Arc::new(RespondConfig))
    }
}

fn registry() -> Registry {
    Registry::builder()
        .bundle(Bundle::new("std", "1").with(Respond(DirectiveMeta::terminal("respond"))))
        .build()
        .unwrap()
}

fn snapshot(text: &str) -> Snapshot {
    let nodes = gatel_kdl::lower(text, "gatel.kdl").expect("valid KDL");
    let mut hasher = Hasher::new();
    hasher.update_str(text);
    Snapshot::new().with(SourceSnapshot::new(
        SourceId::file("main"),
        SourceRev(1),
        hasher.finish(),
        nodes,
    ))
}

fn spec(text: &str) -> Spec {
    match normalize(&snapshot(text), &registry()) {
        Ok(spec) => spec,
        Err(diagnostics) => panic!("expected valid configuration, got:\n{diagnostics}"),
    }
}

fn errors(text: &str) -> Diagnostics {
    normalize(&snapshot(text), &registry()).expect_err("expected configuration error")
}

#[test]
fn client_auth_accepts_default_required_and_explicit_optional() {
    let default_mode = spec(
        r#"
global { https ":8443" }
site "api.internal" {
    tls internal {
        client-auth ca="clients.pem"
    }
    route "/" { respond "ok" }
}
"#,
    );
    assert!(
        default_mode.sites[0]
            .tls
            .as_ref()
            .unwrap()
            .client_auth
            .as_ref()
            .unwrap()
            .required
    );

    let explicit_required = spec(
        r#"
global { https ":8443" }
site "api.internal" {
    tls internal {
        client-auth "required" ca="clients.pem"
    }
    route "/" { respond "ok" }
}
"#,
    );
    assert!(
        explicit_required.sites[0]
            .tls
            .as_ref()
            .unwrap()
            .client_auth
            .as_ref()
            .unwrap()
            .required
    );

    let optional = spec(
        r#"
global { https ":8443" }
site "api.internal" {
    tls internal {
        client-auth "optional" ca="clients.pem"
    }
    route "/" { respond "ok" }
}
"#,
    );
    assert!(
        !optional.sites[0]
            .tls
            .as_ref()
            .unwrap()
            .client_auth
            .as_ref()
            .unwrap()
            .required
    );
}

#[test]
fn client_auth_mode_typo_is_rejected_instead_of_silently_downgrading_to_optional() {
    for misspelled in ["require", "strict", "true", "mandatory"] {
        let diagnostics = errors(&format!(
            r#"
global {{ https ":8443" }}
site "api.internal" {{
    tls internal {{
        client-auth "{misspelled}" ca="clients.pem"
    }}
    route "/" {{ respond "ok" }}
}}
"#
        ));
        assert!(
            diagnostics.iter().any(|d| d.code == Code::InvalidValue),
            "mode `{misspelled}` must fail with InvalidValue, got:\n{diagnostics}"
        );
    }
}

#[test]
fn tls_and_client_auth_reject_unknown_or_duplicate_children_props_and_args() {
    let mixed_source = errors(
        r#"
global { https ":8443" }
site "api.internal" {
    tls internal cert="cert.pem" key="key.pem"
    route "/" { respond "ok" }
}
"#,
    );
    assert!(mixed_source.iter().any(|d| d.code == Code::InvalidValue));

    let unknown_child = errors(
        r#"
global { https ":8443" }
site "api.internal" {
    tls internal {
        unknown-child
    }
    route "/" { respond "ok" }
}
"#,
    );
    assert!(unknown_child.iter().any(|d| d.code == Code::UnknownNode));

    let duplicate_auth = errors(
        r#"
global { https ":8443" }
site "api.internal" {
    tls internal {
        client-auth ca="one.pem"
        client-auth ca="two.pem"
    }
    route "/" { respond "ok" }
}
"#,
    );
    assert!(duplicate_auth.iter().any(|d| d.code == Code::Duplicate));

    let extra_auth_prop = errors(
        r#"
global { https ":8443" }
site "api.internal" {
    tls internal {
        client-auth "required" ca="clients.pem" verify="strict"
    }
    route "/" { respond "ok" }
}
"#,
    );
    assert!(extra_auth_prop.iter().any(|d| d.code == Code::UnknownProperty));
}
