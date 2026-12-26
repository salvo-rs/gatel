//! Gatel's pure configuration compiler. No host, sockets or transaction state.
//!
//! The pipeline is one directed path, and everything else in the project sits
//! on one side of it or the other:
//!
//! ```text
//! Snapshot ──normalize──> Spec ──compile──> Plan ──prepare──> Generation
//!            (resolve,             (order,          (bind,      (published
//!             validate)             bind state)      build)      atomically)
//! ```
//!
//! `Spec` answers "what was asked for", `Plan` answers "how it will behave",
//! and their two fingerprints are what let an unchanged reload stop early and
//! a differently-built binary refuse to reuse a plan that is not its own.

#![forbid(unsafe_code)]

pub mod directive;
pub mod matcher;
pub mod normalize;
pub mod ordering;
pub mod plan;
mod request_path;
pub mod spec;

pub mod upstream;

pub use directive::{
    Bundle, Directive, DirectiveConfig, DirectiveInstance, DirectiveMeta, DirectiveState, Effect,
    FailurePolicy, Phase, Registry, RegistryBuilder, Role, Scope, Scopes,
};
pub use matcher::{
    HeaderLookup, HostMatch, MatchContext, Matcher, MethodMatch, PathMatch, ip_in_network, parse_cidr,
};
pub use normalize::normalize;
pub use plan::{
    BindingChange, ListenerPlan, Plan, ResetPolicy, RoutePlan, SitePlan, StateBinding, StateKind, compile,
    diff_bindings,
};
pub use request_path::routing_path;
pub use spec::{
    Acme, CertificateSource, ClientAuth, Global, Limits, Listener, ListenerProtocol, Route, Site, SiteTls,
    Spec, Terminal,
};
pub use upstream::{
    Balance, Endpoint, Family, Health, HealthKind, PassiveHealth, Pool, Resolve, Retry, RetryMode, Target,
    Timeouts, Upstream, UpstreamProtocol, UpstreamTls,
};

// The core compiler only needs flat property and argument readers. Use the
// same strict NodeReader as derived plugin schemas, without a proc-macro
// dependency. Finish validation even when a required argument was missing.
fn read_fields<T>(
    node: &gatel_model::Node,
    diagnostics: &mut gatel_model::Diagnostics,
    read: impl FnOnce(&mut gatel_model::NodeReader<'_>) -> Option<T>,
) -> Option<T> {
    let before = diagnostics.error_count();
    let mut reader = gatel_model::NodeReader::new(node, diagnostics);
    let fields = read(&mut reader);
    reader.finish();
    if diagnostics.error_count() == before {
        fields
    } else {
        None
    }
}
