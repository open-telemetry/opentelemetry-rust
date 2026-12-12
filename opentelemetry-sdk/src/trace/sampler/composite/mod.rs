//! Composable samplers, as defined by the OpenTelemetry specification's
//! [CompositeSampler](https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/trace/sdk.md#compositesampler).
//!
//! A [`ShouldSampleComposable`] does not decide whether a span is sampled. It returns a
//! [`SamplingIntent`]: the [`Threshold`] it would like to sample at, whether that threshold can be
//! used for adjusted-count estimation, and the attributes and TraceState changes to apply. A
//! [`CompositeSampler`] turns the intent into a [`SamplingDecision`] and maintains the
//! consistent-probability `th` value in the OpenTelemetry `ot` TraceState entry.

mod composable_sampler;
mod composite_sampler;
mod predicate;
mod threshold;
mod trace_state;

pub use composable_sampler::ComposableSampler;
pub use composite_sampler::CompositeSampler;
pub use predicate::{
    predicate_fn, AllPredicate, AlwaysMatchPredicate, AnyPredicate, AttributeEqualsPredicate,
    AttributeValuesPredicate, CloneSamplingPredicate, FnPredicate, NotPredicate, ParentKind,
    ParentPredicate, SamplingPredicate, SamplingRule, SpanKindPredicate, SpanNamePredicate,
};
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
/// Implementations must not modify the `ot` TraceState entry; the [`CompositeSampler`] owns it.
/// Like [`ShouldSample`](crate::trace::ShouldSample), implementations must be [`Clone`] (through
/// the blanket [`CloneShouldSampleComposable`] implementation) so samplers can be boxed and cloned.
///
/// # Example
///
/// A sampler that samples `GET /health` spans at 1% and delegates everything else:
///
/// ```
/// use opentelemetry_sdk::trace::{
///     ComposableSampler, CompositeSampler, SamplingIntent, SamplingParameters,
///     ShouldSampleComposable, Threshold,
/// };
///
/// #[derive(Clone, Debug)]
/// struct HealthCheckSampler {
///     health: Option<Threshold>,
///     fallback: ComposableSampler,
/// }
///
/// impl ShouldSampleComposable for HealthCheckSampler {
///     fn sampling_intent(&self, params: &SamplingParameters<'_>) -> SamplingIntent<'_> {
///         if params.name() == "GET /health" {
///             // `adjusted_count_reliable` is true: the threshold is applied consistently.
///             SamplingIntent::new(self.health, true)
///         } else {
///             self.fallback.sampling_intent(params)
///         }
///     }
/// }
///
/// let sampler = CompositeSampler::new(HealthCheckSampler {
///     health: Threshold::from_probability(0.01),
///     fallback: ComposableSampler::parent_threshold(ComposableSampler::AlwaysOn),
/// });
/// ```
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
    pub attributes: Vec<KeyValue>,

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
            attributes: Vec::new(),
            trace_state_provider: None,
        }
    }

    /// An intent that drops the span: no threshold, not reliable.
    pub fn non_sampling() -> Self {
        Self::new(None, false)
    }

    /// Sets the attributes to add to the span if it is sampled.
    pub fn with_attributes(mut self, attributes: impl IntoIterator<Item = KeyValue>) -> Self {
        self.attributes = attributes.into_iter().collect();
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
