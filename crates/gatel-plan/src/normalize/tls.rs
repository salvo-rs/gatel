//! A site's TLS declaration.
//!
//! Split out because it is a whole subject of its own — manual certificates,
//! the development authority, ACME, and client authentication — and because
//! everything around it in `normalize` is about routes and names.

use gatel_model::{Code, Diagnostic, Node, SecretRef};

use super::Context;
use crate::spec::{CertificateSource, ClientAuth, SiteTls};

impl Context<'_> {
    pub(super) fn site_tls(&mut self, node: &Node) -> Option<SiteTls> {
        let mut valid = true;
        if node.args.len() > 1 {
            self.error(
                Code::ArgumentCount,
                &node.args[1].origin,
                "`tls` takes at most one argument",
            );
            valid = false;
        }

        let mut seen_props = std::collections::BTreeSet::new();
        for property in &node.props {
            if !["cert", "key"].contains(&property.name.as_str()) {
                self.error(
                    Code::UnknownProperty,
                    &property.origin,
                    format!("`tls` has no property `{}`", property.name),
                );
                valid = false;
            } else if !seen_props.insert(property.name.as_str()) {
                self.error(
                    Code::Duplicate,
                    &property.origin,
                    format!("duplicate `{}` property on `tls`", property.name),
                );
                valid = false;
            }
        }

        let secret = |context: &mut Self, name: &str| -> Option<SecretRef> {
            let property = node.prop(name)?;
            let Some(text) = property.value.as_str() else {
                context.error(
                    Code::InvalidValue,
                    &property.origin,
                    format!("`{name}` must be a string secret reference"),
                );
                return None;
            };
            match SecretRef::parse(text) {
                Ok(reference) => Some(reference),
                Err(message) => {
                    context
                        .diagnostics
                        .error(Code::InvalidSecret, property.origin.clone(), message);
                    None
                }
            }
        };

        let source = match node.args.first() {
            Some(arg) => match arg.as_str() {
                Some("internal") => {
                    if !seen_props.is_empty() {
                        self.error(
                            Code::InvalidValue,
                            &node.origin,
                            "`tls internal` cannot be combined with `cert` or `key`",
                        );
                        valid = false;
                    }
                    CertificateSource::Internal
                }
                Some("acme") => {
                    if !seen_props.is_empty() {
                        self.error(
                            Code::InvalidValue,
                            &node.origin,
                            "`tls acme` cannot be combined with `cert` or `key`",
                        );
                        valid = false;
                    }
                    CertificateSource::Acme
                }
                Some(other) => {
                    self.diagnostics.push(
                        Diagnostic::error(
                            Code::InvalidValue,
                            arg.origin.clone(),
                            format!("unknown certificate source `{other}`"),
                        )
                        .with_help("write `tls internal`, `tls acme`, or `tls cert=\"..\" key=\"..\"`"),
                    );
                    return None;
                }
                None => {
                    self.error(
                        Code::InvalidValue,
                        &arg.origin,
                        "`tls` source must be `internal` or `acme`",
                    );
                    return None;
                }
            },
            None => {
                let cert = secret(self, "cert");
                let key = secret(self, "key");
                match (cert, key) {
                    (Some(cert), Some(key)) => CertificateSource::Manual { cert, key },
                    _ => {
                        if node.prop("cert").is_none() || node.prop("key").is_none() {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    Code::MissingField,
                                    node.origin.clone(),
                                    "`tls` needs both `cert` and `key`, or one of `internal` / `acme`",
                                )
                                .with_help("certificate material is referenced, never inlined"),
                            );
                        }
                        return None;
                    }
                }
            }
        };

        let mut client_auth = None;
        let mut saw_client_auth = false;
        for child in &node.children {
            if child.name != "client-auth" {
                self.error(
                    Code::UnknownNode,
                    &child.origin,
                    format!("`tls` has no child `{}`", child.name),
                );
                valid = false;
                continue;
            }
            if saw_client_auth {
                self.error(
                    Code::Duplicate,
                    &child.origin,
                    "duplicate `client-auth` block in `tls`",
                );
                valid = false;
                continue;
            }
            saw_client_auth = true;
            match self.client_auth(child) {
                Some(parsed) => client_auth = Some(parsed),
                None => valid = false,
            }
        }

        valid.then_some(SiteTls {
            source,
            client_auth,
            automatic: false,
        })
    }

    fn client_auth(&mut self, child: &Node) -> Option<ClientAuth> {
        let mut valid = true;
        if child.args.len() > 1 {
            self.error(
                Code::ArgumentCount,
                &child.args[1].origin,
                "`client-auth` takes at most one mode argument",
            );
            valid = false;
        }
        for grandchild in &child.children {
            self.error(
                Code::UnknownNode,
                &grandchild.origin,
                format!("`client-auth` has no child `{}`", grandchild.name),
            );
            valid = false;
        }

        let mut seen_ca = false;
        for property in &child.props {
            if property.name != "ca" {
                self.error(
                    Code::UnknownProperty,
                    &property.origin,
                    format!("`client-auth` has no property `{}`", property.name),
                );
                valid = false;
            } else if seen_ca {
                self.error(
                    Code::Duplicate,
                    &property.origin,
                    "duplicate `ca` property on `client-auth`",
                );
                valid = false;
            } else {
                seen_ca = true;
            }
        }

        let required = match child.args.first() {
            None => true,
            Some(arg) => match arg.as_str() {
                Some("required") => true,
                Some("optional") => false,
                Some(other) => {
                    self.diagnostics.push(
                        Diagnostic::error(
                            Code::InvalidValue,
                            arg.origin.clone(),
                            format!("unknown client-authentication mode `{other}`"),
                        )
                        .with_help(
                            "write `client-auth \"required\" ca=\"..\"` or `client-auth \"optional\" ca=\"..\"`",
                        ),
                    );
                    valid = false;
                    true
                }
                None => {
                    self.error(
                        Code::InvalidValue,
                        &arg.origin,
                        "`client-auth` mode must be `\"required\"` or `\"optional\"`",
                    );
                    valid = false;
                    true
                }
            },
        };

        let Some(ca_prop) = child.prop("ca") else {
            self.error(Code::MissingField, &child.origin, "`client-auth` requires a `ca`");
            return None;
        };
        let Some(ca_text) = ca_prop.value.as_str() else {
            self.error(
                Code::InvalidValue,
                &ca_prop.origin,
                "`ca` must be a string secret reference",
            );
            return None;
        };
        let ca = match SecretRef::parse(ca_text) {
            Ok(reference) => reference,
            Err(message) => {
                self.error(Code::InvalidSecret, &ca_prop.origin, message);
                return None;
            }
        };

        valid.then_some(ClientAuth { required, ca })
    }
}
