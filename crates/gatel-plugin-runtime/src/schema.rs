//! Adapt runtime plugins at registration. Standalone schema bundles can also
//! be used directly by the compiler, but require an executor to be served.
use std::sync::Arc;

use gatel_model::{Diagnostics, Hasher, Node, ResourceId};
use gatel_plugin_api::{CompiledConfig, DirectiveSchema, StateSpec};

use super::{Bundle, Directive, DirectiveConfig, DirectiveMeta};

struct Adapter(Arc<dyn Directive>);
struct Compiled {
    config: Arc<dyn DirectiveConfig>,
    state: Option<StateSpec>,
}
impl Compiled {
    fn new(config: Arc<dyn DirectiveConfig>) -> Self {
        let state = config
            .state_compatibility()
            .map(|compatibility| StateSpec { compatibility });
        Self { config, state }
    }
}

impl From<Bundle> for gatel_plugin_api::Bundle {
    fn from(bundle: Bundle) -> Self {
        let mut schemas = Self::new(bundle.name, bundle.version);
        schemas.path_compiler = Some(compile_path);
        bundle
            .directives
            .into_iter()
            .fold(schemas, |schemas, directive| schemas.with(Adapter(directive)))
    }
}

#[derive(Debug)]
struct NativePath(salvo_core::routing::PathFilter);

fn compile_path(raw: &str) -> Result<Arc<dyn gatel_plugin_api::PathPattern>, String> {
    let filter = salvo_core::routing::PathFilter::try_new(raw)?;
    Ok(Arc::new(NativePath(filter)))
}

impl gatel_plugin_api::PathPattern for NativePath {
    fn parts(&self) -> Vec<gatel_plugin_api::PathPart> {
        use gatel_plugin_api::PathPart as Part;
        use salvo_core::routing::PathSegment as Segment;
        self.0
            .segments()
            .map(|segment| match segment {
                Segment::Literal(text) => Part::Literal(text.to_owned()),
                Segment::Parameter => Part::Parameter,
                Segment::Constrained => Part::Constrained,
                Segment::Tail => Part::Tail,
                Segment::NonEmptyTail => Part::NonEmptyTail,
                Segment::Optional => Part::Optional,
            })
            .collect()
    }

    fn matches_decoded(&self, path: &str) -> bool {
        self.0.capture_decoded(path).is_some()
    }
}

/// Reuse the parsed filter in Salvo's router and canonical fallback.
pub fn path_filter(pattern: &dyn gatel_plugin_api::PathPattern) -> Option<&salvo_core::routing::PathFilter> {
    (pattern as &dyn std::any::Any)
        .downcast_ref::<NativePath>()
        .map(|path| &path.0)
}

impl DirectiveSchema for Adapter {
    fn meta(&self) -> &DirectiveMeta {
        self.0.meta()
    }
    fn decode(&self, node: &Node, diagnostics: &mut Diagnostics) -> Option<Arc<dyn CompiledConfig>> {
        Some(Arc::new(Compiled::new(self.0.decode(node, diagnostics)?)))
    }
}
impl CompiledConfig for Compiled {
    fn hash_into(&self, h: &mut Hasher) {
        self.config.hash_into(h);
    }
    fn state(&self) -> Option<StateSpec> {
        self.state
    }
    fn upstreams(&self) -> Vec<ResourceId> {
        self.config.upstreams()
    }
    fn describe(&self) -> String {
        self.config.describe()
    }
}
pub fn executor(config: &dyn CompiledConfig) -> Option<&dyn DirectiveConfig> {
    (config as &dyn std::any::Any)
        .downcast_ref::<Compiled>()
        .map(|c| c.config.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Probe;
    impl DirectiveConfig for Probe {
        fn hash_into(&self, _: &mut Hasher) {}
        fn describe(&self) -> String {
            "probe".into()
        }
        fn state_compatibility(&self) -> Option<gatel_model::Fingerprint> {
            Some(Hasher::new().finish())
        }
        fn state(&self) -> Option<crate::DirectiveState> {
            panic!("schema inspection constructed a runtime factory")
        }
    }
    #[test]
    fn schema_state_reads_only_the_pure_fingerprint() {
        let compiled = Compiled::new(Arc::new(Probe));
        assert_eq!(compiled.state().unwrap().compatibility, Hasher::new().finish());
        assert!(executor(&compiled).is_some());
    }
}
