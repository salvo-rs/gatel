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
        bundle
            .directives
            .into_iter()
            .fold(Self::new(bundle.name, bundle.version), |schemas, directive| {
                schemas.with(Adapter(directive))
            })
    }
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
