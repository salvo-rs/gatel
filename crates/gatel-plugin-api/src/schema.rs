//! Compile-time contracts. No handler, state factory, or I/O capability is
//! required to decode, validate, fingerprint or explain a directive.
use std::any::Any;
use std::sync::Arc;

use gatel_model::{Diagnostics, Fingerprint, Hasher, Node, ResourceId};

use crate::DirectiveMeta;

#[derive(Clone, Copy, Debug)]
pub struct StateSpec {
    pub compatibility: Fingerprint,
}

pub trait CompiledConfig: Any + Send + Sync {
    fn hash_into(&self, hasher: &mut Hasher);
    fn state(&self) -> Option<StateSpec> {
        None
    }
    fn upstreams(&self) -> Vec<ResourceId> {
        Vec::new()
    }
    fn describe(&self) -> String;
}

/// A directive implementation: metadata plus a decoder.
pub trait DirectiveSchema: Send + Sync + 'static {
    fn meta(&self) -> &DirectiveMeta;

    fn decode(&self, node: &Node, diagnostics: &mut Diagnostics) -> Option<Arc<dyn CompiledConfig>>;
}

/// Structural information for deterministic route ordering. The HTTP host
/// supplies the parser and the reusable matcher, keeping this layer portable.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum PathPart {
    Tail,
    Optional,
    NonEmptyTail,
    Parameter,
    Constrained,
    Literal(String),
}

pub trait PathPattern: Any + Send + Sync + std::fmt::Debug {
    fn parts(&self) -> Vec<PathPart>;
    fn matches_decoded(&self, path: &str) -> bool;
}

pub type PathCompiler = fn(&str) -> Result<Arc<dyn PathPattern>, String>;

/// A named group of directives, shipped and trimmed as a unit.
pub struct Bundle {
    pub name: &'static str,
    pub version: &'static str,
    pub directives: Vec<Arc<dyn DirectiveSchema>>,
    pub path_compiler: Option<PathCompiler>,
}

impl Bundle {
    pub fn new(name: &'static str, version: &'static str) -> Self {
        Self {
            name,
            version,
            directives: Vec::new(),
            path_compiler: None,
        }
    }

    pub fn with(mut self, directive: impl DirectiveSchema) -> Self {
        self.directives.push(Arc::new(directive));
        self
    }
}
