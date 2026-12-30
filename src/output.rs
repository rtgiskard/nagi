use std::sync::Arc;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct OutputId(pub(crate) Arc<str>);
