//! Composable samplers, as defined by the OpenTelemetry specification's
//! [CompositeSampler](https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/trace/sdk.md#compositesampler).
//!
//! A [`ShouldSampleComposable`] does not decide whether a span is sampled. It returns a
//! [`SamplingIntent`]: the [`Threshold`] it would like to sample at, whether that threshold can be
//! used for adjusted-count estimation and the attributes and TraceState changes to apply. A
//! [`CompositeSampler`] turns the intent into a [`SamplingDecision`] and maintains the
//! consistent-probability `th` value in the OpenTelemetry `ot` TraceState entry.

mod composable_sampler;
mod composite_sampler;
mod threshold;
mod trace_state;

pub use composable_sampler::ComposableSampler;
pub use composite_sampler::CompositeSampler;
pub use threshold::{Randomness, Threshold};

use crate::trace::SamplingDecision;
use opentelemetry::{
    trace::{Link, SpanContext, SpanKind, TraceState},
    Context, KeyValue,
};
use std::fmt;

/// A sampler that can be composed with others inside a [`CompositeSampler`].
///
/// Instead of a [`SamplingDecision`], a composable sampler returns a [`SamplingIntent`]. This lets
/// samplers be nested (for example, a rule-based sampler delegating to a probability sampler)
/// while a single [`CompositeSampler`] makes the final decision and keeps the consistent
/// probability sampling TraceState correct.
///
/// Implementations must not modify the `ot` TraceState entry. The [`CompositeSampler`] owns it.
/// Like [`ShouldSample`](crate::trace::ShouldSample), implementations must be [`Clone`] (through
/// the blanket [`CloneShouldSampleComposable`] implementation) so samplers can be boxed and cloned.
pub trait ShouldSampleComposable: CloneShouldSampleComposable + Send + Sync + fmt::Debug {
    /// Returns the [`SamplingIntent`] for a span about to be created.
    fn sampling_intent(&self, params: &SamplingParameters<'_>) -> SamplingIntent<'_>;
}

/// This trait should not be used directly; implement [`ShouldSampleComposable`] and derive
/// [`Clone`] instead.
pub trait CloneShouldSampleComposable {
    /// Clones the sampler into a new box.
    fn box_clone(&self) -> Box<dyn ShouldSampleComposable>;
}

impl<T> CloneShouldSampleComposable for T
where
    T: ShouldSampleComposable + Clone + 'static,
{
    fn box_clone(&self) -> Box<dyn ShouldSampleComposable> {
        Box::new(self.clone())
    }
}

impl Clone for Box<dyn ShouldSampleComposable> {
    fn clone(&self) -> Self {
        self.box_clone()
    }
}

impl<T: ShouldSampleComposable + 'static> From<T> for Box<dyn ShouldSampleComposable> {
    #[inline]
    fn from(value: T) -> Self {
        Box::new(value)
    }
}

/// A function computing the TraceState of a new span from its parent's TraceState and the final
/// sampling decision. See [`SamplingIntent::with_trace_state_provider`].
pub type TraceStateProvider<'a> =
    Box<dyn FnOnce(&TraceState, &SamplingDecision) -> TraceState + 'a>;

/// What a [`ShouldSampleComposable`] would like to happen to a span.
///
/// Construct it with [`SamplingIntent::new`] or [`SamplingIntent::non_sampling`], then add
/// attributes or a TraceState provider with the `with_*` methods. The fields are public so that
/// composing samplers can inspect and adjust a delegate's intent.
#[non_exhaustive]
pub struct SamplingIntent<'a> {
    /// The rejection threshold to sample at, or `None` to drop the span.
    ///
    /// A lower threshold samples more spans; [`Threshold::ALWAYS_SAMPLE`] samples every span.
    pub threshold: Option<Threshold>,

    /// Whether the threshold reflects a consistent probability decision, so that it can be used
    /// to estimate adjusted counts (for example, span-to-metrics).
    ///
    /// When `false`, the [`CompositeSampler`] compares the threshold against fresh randomness
    /// instead of the trace's randomness, and removes `th` from the outgoing TraceState.
    pub adjusted_count_reliable: bool,

    /// Attributes to add to the span if it is sampled.
    ///
    /// They are only evaluated after a positive sampling decision, so a dropped span does not pay
    /// for building them.
    pub attributes: IntentAttributes<'a>,

    /// Computes the span's TraceState from the parent's TraceState and the final decision.
    ///
    /// It must not modify the `ot` entry: the [`CompositeSampler`] overwrites it afterwards.
    pub trace_state_provider: Option<TraceStateProvider<'a>>,
}

impl<'a> SamplingIntent<'a> {
    /// An intent with the given threshold and reliability, no attributes and no TraceState
    /// changes.
    pub fn new(threshold: Option<Threshold>, adjusted_count_reliable: bool) -> Self {
        SamplingIntent {
            threshold,
            adjusted_count_reliable,
            attributes: IntentAttributes::default(),
            trace_state_provider: None,
        }
    }

    /// An intent that drops the span: no threshold, not reliable.
    pub fn non_sampling() -> Self {
        Self::new(None, false)
    }

    /// Sets the attributes to add to the span if it is sampled.
    ///
    /// The attributes are collected immediately. Prefer
    /// [`with_borrowed_attributes`](Self::with_borrowed_attributes) or
    /// [`with_attributes_provider`](Self::with_attributes_provider) on hot paths, so dropped
    /// spans do not allocate.
    pub fn with_attributes(mut self, attributes: impl IntoIterator<Item = KeyValue>) -> Self {
        self.attributes = IntentAttributes::from_vec(attributes.into_iter().collect());
        self
    }

    /// Sets attributes, borrowed from the sampler, to add to the span if it is sampled. They are
    /// only cloned if the span is sampled.
    pub fn with_borrowed_attributes(mut self, attributes: &'a [KeyValue]) -> Self {
        self.attributes = IntentAttributes::borrowed(attributes);
        self
    }

    /// Sets a function computing the attributes to add to the span. It is only called if the
    /// span is sampled.
    pub fn with_attributes_provider(
        mut self,
        provider: impl FnOnce() -> Vec<KeyValue> + 'a,
    ) -> Self {
        self.attributes = IntentAttributes::from_provider(provider);
        self
    }

    /// Sets a function computing the span's TraceState from the parent's TraceState and the final
    /// sampling decision. It is called whatever the decision, and must not modify the `ot` entry.
    pub fn with_trace_state_provider(
        mut self,
        provider: impl FnOnce(&TraceState, &SamplingDecision) -> TraceState + 'a,
    ) -> Self {
        self.trace_state_provider = Some(Box::new(provider));
        self
    }
}

impl fmt::Debug for SamplingIntent<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SamplingIntent")
            .field("threshold", &self.threshold)
            .field("adjusted_count_reliable", &self.adjusted_count_reliable)
            .field("attributes", &self.attributes)
            .field(
                "trace_state_provider",
                &self.trace_state_provider.as_ref().map(|_| "<fn>"),
            )
            .finish()
    }
}

/// The attributes a [`SamplingIntent`] adds to a span if it is sampled.
///
/// The attributes can be owned, borrowed from the sampler, or computed by a provider function.
/// Borrowed attributes are only cloned, and providers only called, when the
/// [`CompositeSampler`] samples the span.
#[derive(Default)]
pub struct IntentAttributes<'a>(AttributesRepr<'a>);

#[derive(Default)]
enum AttributesRepr<'a> {
    #[default]
    Empty,
    Borrowed(&'a [KeyValue]),
    Owned(Vec<KeyValue>),
    Provider(Box<dyn FnOnce() -> Vec<KeyValue> + 'a>),
}

impl<'a> IntentAttributes<'a> {
    /// Attributes that are already collected.
    pub fn from_vec(attributes: Vec<KeyValue>) -> Self {
        if attributes.is_empty() {
            Self::default()
        } else {
            IntentAttributes(AttributesRepr::Owned(attributes))
        }
    }

    /// Attributes borrowed from the sampler, cloned only if the span is sampled.
    pub fn borrowed(attributes: &'a [KeyValue]) -> Self {
        if attributes.is_empty() {
            Self::default()
        } else {
            IntentAttributes(AttributesRepr::Borrowed(attributes))
        }
    }

    /// Attributes computed by `provider`, called only if the span is sampled.
    pub fn from_provider(provider: impl FnOnce() -> Vec<KeyValue> + 'a) -> Self {
        IntentAttributes(AttributesRepr::Provider(Box::new(provider)))
    }

    /// Returns `true` if no attributes were set. A provider counts as set, even if it would
    /// return no attributes.
    pub fn is_empty(&self) -> bool {
        matches!(self.0, AttributesRepr::Empty)
    }

    /// Combines these attributes with `overrides`, whose values win on key conflicts.
    ///
    /// Nothing is evaluated until the result is: when both sides are set, the merge happens
    /// lazily.
    pub fn merge(self, overrides: IntentAttributes<'a>) -> Self {
        if self.is_empty() {
            return overrides;
        }
        if overrides.is_empty() {
            return self;
        }
        Self::from_provider(move || {
            let mut attributes = self.into_vec();
            let overrides = overrides.into_vec();
            attributes.retain(|kv| !overrides.iter().any(|o| o.key == kv.key));
            attributes.extend(overrides);
            attributes
        })
    }

    /// Evaluates the attributes, calling the provider if there is one.
    ///
    /// The [`CompositeSampler`] calls this only for sampled spans. Composing samplers should
    /// usually [`merge`](Self::merge) instead, to keep the evaluation deferred.
    pub fn into_vec(self) -> Vec<KeyValue> {
        match self.0 {
            AttributesRepr::Empty => Vec::new(),
            AttributesRepr::Borrowed(attributes) => attributes.to_vec(),
            AttributesRepr::Owned(attributes) => attributes,
            AttributesRepr::Provider(provider) => provider(),
        }
    }
}

impl From<Vec<KeyValue>> for IntentAttributes<'_> {
    fn from(attributes: Vec<KeyValue>) -> Self {
        Self::from_vec(attributes)
    }
}

impl<'a> From<&'a [KeyValue]> for IntentAttributes<'a> {
    fn from(attributes: &'a [KeyValue]) -> Self {
        Self::borrowed(attributes)
    }
}

impl fmt::Debug for IntentAttributes<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut f = f.debug_tuple("IntentAttributes");
        match &self.0 {
            AttributesRepr::Empty => f.field(&Vec::<KeyValue>::new()),
            AttributesRepr::Borrowed(attributes) => f.field(attributes),
            AttributesRepr::Owned(attributes) => f.field(attributes),
            AttributesRepr::Provider(_) => f.field(&format_args!("<fn>")),
        };
        f.finish()
    }
}

/// The inputs available to a [`ShouldSampleComposable`], with the parent's consistent sampling
/// state already parsed and validated by the [`CompositeSampler`].
#[derive(Debug)]
#[non_exhaustive]
pub struct SamplingParameters<'a> {
    parent_context: Option<&'a Context>,
    parent_span_context: Option<&'a SpanContext>,
    trace_state: &'a TraceState,
    name: &'a str,
    span_kind: &'a SpanKind,
    attributes: &'a [KeyValue],
    links: &'a [Link],
    parent_threshold: Option<Threshold>,
    randomness: Randomness,
}

impl<'a> SamplingParameters<'a> {
    /// The parent context passed to the sampler, if any.
    pub fn parent_context(&self) -> Option<&'a Context> {
        self.parent_context
    }

    /// The parent's span context, if it is valid and belongs to the trace being sampled.
    ///
    /// `None` means the span is a root span.
    pub fn parent_span_context(&self) -> Option<&'a SpanContext> {
        self.parent_span_context
    }

    /// The parent's TraceState, or an empty one.
    ///
    /// For root spans this can still be non-empty when the parent context carries a TraceState
    /// without a valid span context.
    pub fn trace_state(&self) -> &'a TraceState {
        self.trace_state
    }

    /// The name of the span.
    pub fn name(&self) -> &'a str {
        self.name
    }

    /// The kind of the span.
    pub fn span_kind(&self) -> &'a SpanKind {
        self.span_kind
    }

    /// The initial attributes of the span.
    pub fn attributes(&self) -> &'a [KeyValue] {
        self.attributes
    }

    /// The links of the span.
    pub fn links(&self) -> &'a [Link] {
        self.links
    }

    /// The parent's threshold from its `ot` TraceState `th` value.
    ///
    /// Only returned for a valid parent whose threshold agrees with its sampled flag (the parent
    /// is sampled exactly when its randomness is at or above the threshold), so a returned value
    /// is reliable for adjusted-count estimation.
    pub fn parent_threshold(&self) -> Option<Threshold> {
        self.parent_threshold
    }

    /// The randomness of the trace: the `rv` value from the `ot` TraceState entry if present,
    /// otherwise the least significant 56 bits of the trace ID.
    pub fn randomness(&self) -> Randomness {
        self.randomness
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn kv(key: &'static str, value: &'static str) -> KeyValue {
        KeyValue::new(key, value)
    }

    #[test]
    fn empty_attributes_are_empty() {
        assert!(IntentAttributes::default().is_empty());
        assert!(IntentAttributes::from_vec(Vec::new()).is_empty());
        assert!(IntentAttributes::borrowed(&[]).is_empty());
        assert!(!IntentAttributes::from_provider(Vec::new).is_empty());
        assert!(IntentAttributes::default().into_vec().is_empty());
    }

    #[test]
    fn merge_lets_overrides_win_and_defers_evaluation() {
        let base = [kv("a", "base"), kv("b", "base")];
        let called = Cell::new(false);
        let merged =
            IntentAttributes::borrowed(&base).merge(IntentAttributes::from_provider(|| {
                called.set(true);
                vec![kv("b", "over"), kv("c", "over")]
            }));
        assert!(!called.get(), "merging does not evaluate");
        assert_eq!(
            merged.into_vec(),
            [kv("a", "base"), kv("b", "over"), kv("c", "over")]
        );
        assert!(called.get());

        let only_base = IntentAttributes::borrowed(&base).merge(IntentAttributes::default());
        assert_eq!(
            format!("{only_base:?}"),
            format!("IntentAttributes({base:?})")
        );
        let only_over = IntentAttributes::default().merge(vec![kv("c", "over")].into());
        assert_eq!(only_over.into_vec(), [kv("c", "over")]);
    }

    #[test]
    fn attributes_debug() {
        assert_eq!(
            format!("{:?}", IntentAttributes::default()),
            "IntentAttributes([])"
        );
        assert_eq!(
            format!("{:?}", IntentAttributes::from_provider(Vec::new)),
            "IntentAttributes(<fn>)"
        );
        let intent = SamplingIntent::new(None, false).with_attributes([kv("a", "b")]);
        assert!(format!("{intent:?}").contains(r#"attributes: IntentAttributes([KeyValue"#));
    }
}
