use std::sync::Arc;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct OutputId(pub(crate) Arc<str>);

// Ties must go in the same direction on both sides of the output origin.
pub(crate) fn pixel_position(logical: f64, scale: f64) -> f64 {
    (logical * scale + 0.5).floor()
}
