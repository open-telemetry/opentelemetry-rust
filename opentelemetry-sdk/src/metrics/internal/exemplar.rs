//! Exemplar sampling for the metrics pipeline.
//!
//! Without `metrics_exemplars`, the sampler and reservoir are zero-sized.

#[cfg(feature = "metrics_exemplars")]
mod enabled;
#[cfg(feature = "metrics_exemplars")]
pub(crate) use enabled::*;

#[cfg(not(feature = "metrics_exemplars"))]
mod disabled;
#[cfg(not(feature = "metrics_exemplars"))]
pub(crate) use disabled::*;

use opentelemetry::KeyValue;

use super::aggregate::AttributeSetFilter;

/// Measurement attributes missing from the point after filtering or overflow.
///
/// Borrowed and lazy: nothing is resolved or cloned unless a reservoir decides
/// to keep the measurement.
#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "metrics_exemplars"), allow(dead_code))]
pub(crate) enum DroppedAttributes<'a> {
    /// The measurement's full attribute set and the filter about to be applied
    /// to it. Used by unbound recordings, which see the attributes per call.
    Unresolved {
        attrs: &'a [KeyValue],
        filter: &'a AttributeSetFilter,
    },
    /// All original attributes on overflow, or those resolved at bind time.
    Resolved(&'a [KeyValue]),
}

#[cfg(feature = "metrics_exemplars")]
impl DroppedAttributes<'_> {
    fn to_vec(self) -> Vec<KeyValue> {
        match self {
            DroppedAttributes::Unresolved { attrs, filter } => filter.dropped(attrs),
            DroppedAttributes::Resolved(dropped) => dropped.to_vec(),
        }
    }
}

impl std::fmt::Debug for DroppedAttributes<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DroppedAttributes")
    }
}
