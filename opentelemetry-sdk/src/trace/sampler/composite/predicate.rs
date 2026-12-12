//! Predicates and rules for [`ComposableSampler::RuleBased`](super::ComposableSampler::RuleBased).

use super::{SamplingParameters, ShouldSampleComposable};
use opentelemetry::{trace::SpanKind, Key, Value};
use std::borrow::Cow;
use std::fmt;

/// Decides whether a [`SamplingRule`] applies to a span.
///
/// Implement it on a type deriving [`Clone`] and [`Debug`](fmt::Debug), or wrap a closure with
/// [`predicate_fn`]. Built-in predicates cover span names, span kinds, the parent's kind and
/// attribute values, and can be combined with [`NotPredicate`], [`AllPredicate`] and
/// [`AnyPredicate`].
pub trait SamplingPredicate: CloneSamplingPredicate + Send + Sync + fmt::Debug {
    /// Returns `true` if the rule applies to the span described by `params`.
    fn matches(&self, params: &SamplingParameters<'_>) -> bool;
}

/// This trait should not be used directly; implement [`SamplingPredicate`] and derive [`Clone`]
/// instead.
pub trait CloneSamplingPredicate {
    /// Clones the predicate into a new box.
    fn box_clone(&self) -> Box<dyn SamplingPredicate>;
}

impl<T> CloneSamplingPredicate for T
where
    T: SamplingPredicate + Clone + 'static,
{
    fn box_clone(&self) -> Box<dyn SamplingPredicate> {
        Box::new(self.clone())
    }
}

impl Clone for Box<dyn SamplingPredicate> {
    fn clone(&self) -> Self {
        self.box_clone()
    }
}

impl<T: SamplingPredicate + 'static> From<T> for Box<dyn SamplingPredicate> {
    #[inline]
    fn from(value: T) -> Self {
        Box::new(value)
    }
}

/// A predicate and the sampler to delegate to when it matches. See
/// [`ComposableSampler::rule_based`](super::ComposableSampler::rule_based).
#[derive(Clone, Debug)]
pub struct SamplingRule {
    predicate: Box<dyn SamplingPredicate>,
    sampler: Box<dyn ShouldSampleComposable>,
}

impl SamplingRule {
    /// A rule delegating to `sampler` for spans matching `predicate`.
    pub fn new(
        predicate: impl Into<Box<dyn SamplingPredicate>>,
        sampler: impl Into<Box<dyn ShouldSampleComposable>>,
    ) -> Self {
        SamplingRule {
            predicate: predicate.into(),
            sampler: sampler.into(),
        }
    }

    /// The rule's predicate.
    pub fn predicate(&self) -> &dyn SamplingPredicate {
        self.predicate.as_ref()
    }

    /// The sampler the rule delegates to.
    pub fn sampler(&self) -> &dyn ShouldSampleComposable {
        self.sampler.as_ref()
    }
}

/// Matches every span. Useful as the last, catch-all rule.
#[derive(Clone, Copy, Debug, Default)]
pub struct AlwaysMatchPredicate;

impl SamplingPredicate for AlwaysMatchPredicate {
    fn matches(&self, _params: &SamplingParameters<'_>) -> bool {
        true
    }
}

/// Matches spans with exactly the given name.
#[derive(Clone, Debug)]
pub struct SpanNamePredicate {
    name: Cow<'static, str>,
}

impl SpanNamePredicate {
    /// Matches spans named `name`.
    pub fn new(name: impl Into<Cow<'static, str>>) -> Self {
        SpanNamePredicate { name: name.into() }
    }
}

impl SamplingPredicate for SpanNamePredicate {
    fn matches(&self, params: &SamplingParameters<'_>) -> bool {
        params.name() == self.name
    }
}

/// Matches spans of any of the given kinds.
#[derive(Clone, Debug)]
pub struct SpanKindPredicate {
    kinds: Vec<SpanKind>,
}

impl SpanKindPredicate {
    /// Matches spans whose kind is one of `kinds`.
    pub fn new(kinds: impl IntoIterator<Item = SpanKind>) -> Self {
        SpanKindPredicate {
            kinds: kinds.into_iter().collect(),
        }
    }
}

impl SamplingPredicate for SpanKindPredicate {
    fn matches(&self, params: &SamplingParameters<'_>) -> bool {
        self.kinds.contains(params.span_kind())
    }
}

/// The relationship between a span and its parent, for [`ParentPredicate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ParentKind {
    /// The span has no valid parent in the same trace.
    Root,
    /// The parent span was created in this process.
    Local,
    /// The parent span context was propagated from another process.
    Remote,
}

impl ParentKind {
    fn of(params: &SamplingParameters<'_>) -> Self {
        match params.parent_span_context() {
            None => ParentKind::Root,
            Some(parent) if parent.is_remote() => ParentKind::Remote,
            Some(_) => ParentKind::Local,
        }
    }
}

/// Matches spans whose parent is of any of the given [`ParentKind`]s.
#[derive(Clone, Debug)]
pub struct ParentPredicate {
    kinds: Vec<ParentKind>,
}

impl ParentPredicate {
    /// Matches spans whose parent kind is one of `kinds`.
    pub fn new(kinds: impl IntoIterator<Item = ParentKind>) -> Self {
        ParentPredicate {
            kinds: kinds.into_iter().collect(),
        }
    }
}

impl SamplingPredicate for ParentPredicate {
    fn matches(&self, params: &SamplingParameters<'_>) -> bool {
        self.kinds.contains(&ParentKind::of(params))
    }
}

/// Matches spans whose initial attributes contain `key` with exactly the given value.
#[derive(Clone, Debug)]
pub struct AttributeEqualsPredicate {
    key: Key,
    value: Value,
}

impl AttributeEqualsPredicate {
    /// Matches spans with the attribute `key` equal to `value`.
    pub fn new(key: impl Into<Key>, value: impl Into<Value>) -> Self {
        AttributeEqualsPredicate {
            key: key.into(),
            value: value.into(),
        }
    }
}

impl SamplingPredicate for AttributeEqualsPredicate {
    fn matches(&self, params: &SamplingParameters<'_>) -> bool {
        params
            .attributes()
            .iter()
            .any(|kv| kv.key == self.key && kv.value == self.value)
    }
}

/// Matches spans whose initial attributes contain `key` with any of the given values.
///
/// Values are compared exactly; an array-valued attribute matches only an equal array.
#[derive(Clone, Debug)]
pub struct AttributeValuesPredicate {
    key: Key,
    values: Vec<Value>,
}

impl AttributeValuesPredicate {
    /// Matches spans with the attribute `key` equal to one of `values`.
    pub fn new<V: Into<Value>>(key: impl Into<Key>, values: impl IntoIterator<Item = V>) -> Self {
        AttributeValuesPredicate {
            key: key.into(),
            values: values.into_iter().map(Into::into).collect(),
        }
    }
}

impl SamplingPredicate for AttributeValuesPredicate {
    fn matches(&self, params: &SamplingParameters<'_>) -> bool {
        params
            .attributes()
            .iter()
            .any(|kv| kv.key == self.key && self.values.contains(&kv.value))
    }
}

/// Matches spans the inner predicate does not match.
#[derive(Clone, Debug)]
pub struct NotPredicate {
    inner: Box<dyn SamplingPredicate>,
}

impl NotPredicate {
    /// Negates `predicate`.
    pub fn new(predicate: impl Into<Box<dyn SamplingPredicate>>) -> Self {
        NotPredicate {
            inner: predicate.into(),
        }
    }
}

impl SamplingPredicate for NotPredicate {
    fn matches(&self, params: &SamplingParameters<'_>) -> bool {
        !self.inner.matches(params)
    }
}

/// Matches spans every inner predicate matches. With no predicates, matches every span.
#[derive(Clone, Debug)]
pub struct AllPredicate {
    predicates: Vec<Box<dyn SamplingPredicate>>,
}

impl AllPredicate {
    /// Matches when all of `predicates` match.
    ///
    /// Predicates of different types can be combined by boxing them, e.g.
    /// `[Box::new(a) as Box<dyn SamplingPredicate>, Box::new(b)]`.
    pub fn new<P: Into<Box<dyn SamplingPredicate>>>(
        predicates: impl IntoIterator<Item = P>,
    ) -> Self {
        AllPredicate {
            predicates: predicates.into_iter().map(Into::into).collect(),
        }
    }
}

impl SamplingPredicate for AllPredicate {
    fn matches(&self, params: &SamplingParameters<'_>) -> bool {
        self.predicates.iter().all(|p| p.matches(params))
    }
}

/// Matches spans any inner predicate matches. With no predicates, matches no span.
#[derive(Clone, Debug)]
pub struct AnyPredicate {
    predicates: Vec<Box<dyn SamplingPredicate>>,
}

impl AnyPredicate {
    /// Matches when any of `predicates` matches. See [`AllPredicate::new`] for mixing types.
    pub fn new<P: Into<Box<dyn SamplingPredicate>>>(
        predicates: impl IntoIterator<Item = P>,
    ) -> Self {
        AnyPredicate {
            predicates: predicates.into_iter().map(Into::into).collect(),
        }
    }
}

impl SamplingPredicate for AnyPredicate {
    fn matches(&self, params: &SamplingParameters<'_>) -> bool {
        self.predicates.iter().any(|p| p.matches(params))
    }
}

/// A predicate backed by a closure. Build it with [`predicate_fn`].
#[derive(Clone)]
pub struct FnPredicate<F> {
    description: Cow<'static, str>,
    matches: F,
}

/// Wraps a closure as a [`SamplingPredicate`]. The `description` is used as its
/// [`Debug`](fmt::Debug) representation, since closures cannot implement it.
///
/// ```
/// use opentelemetry_sdk::trace::predicate_fn;
///
/// let is_health_check = predicate_fn("is_health_check", |params| {
///     params.name().starts_with("GET /health")
/// });
/// ```
pub fn predicate_fn<F>(description: impl Into<Cow<'static, str>>, matches: F) -> FnPredicate<F>
where
    F: Fn(&SamplingParameters<'_>) -> bool + Clone + Send + Sync + 'static,
{
    FnPredicate {
        description: description.into(),
        matches,
    }
}

impl<F> SamplingPredicate for FnPredicate<F>
where
    F: Fn(&SamplingParameters<'_>) -> bool + Clone + Send + Sync + 'static,
{
    fn matches(&self, params: &SamplingParameters<'_>) -> bool {
        (self.matches)(params)
    }
}

impl<F> fmt::Debug for FnPredicate<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("FnPredicate")
            .field(&self.description)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::sampler::composite::{Randomness, SamplingIntent, Threshold};
    use opentelemetry::{
        trace::{SpanContext, SpanId, TraceFlags, TraceId, TraceState},
        KeyValue,
    };

    fn params<'a>(
        parent: Option<&'a SpanContext>,
        name: &'a str,
        kind: &'a SpanKind,
        attributes: &'a [KeyValue],
    ) -> SamplingParameters<'a> {
        SamplingParameters {
            parent_context: None,
            parent_span_context: parent,
            trace_state: &EMPTY,
            name,
            span_kind: kind,
            attributes,
            links: &[],
            parent_threshold: None,
            randomness: Randomness::from_trace_id(TraceId::from(1)),
        }
    }

    static EMPTY: TraceState = TraceState::NONE;

    fn span_context(remote: bool) -> SpanContext {
        SpanContext::new(
            TraceId::from(1),
            SpanId::from(1),
            TraceFlags::default(),
            remote,
            TraceState::NONE,
        )
    }

    #[test]
    fn span_name_and_kind() {
        let p = params(None, "GET /health", &SpanKind::Server, &[]);
        assert!(SpanNamePredicate::new("GET /health").matches(&p));
        assert!(!SpanNamePredicate::new("GET").matches(&p));
        assert!(SpanKindPredicate::new([SpanKind::Client, SpanKind::Server]).matches(&p));
        assert!(!SpanKindPredicate::new([SpanKind::Client]).matches(&p));
        assert!(!SpanKindPredicate::new([]).matches(&p));
    }

    #[test]
    fn parent_kind() {
        let local = span_context(false);
        let remote = span_context(true);
        let kind = SpanKind::Internal;
        for (parent, want) in [
            (None, ParentKind::Root),
            (Some(&local), ParentKind::Local),
            (Some(&remote), ParentKind::Remote),
        ] {
            let p = params(parent, "s", &kind, &[]);
            for candidate in [ParentKind::Root, ParentKind::Local, ParentKind::Remote] {
                assert_eq!(
                    ParentPredicate::new([candidate]).matches(&p),
                    candidate == want,
                    "parent {want:?}, predicate {candidate:?}"
                );
            }
            assert!(ParentPredicate::new([ParentKind::Local, want]).matches(&p));
        }
    }

    #[test]
    fn attributes() {
        let attrs = [
            KeyValue::new("http.route", "/health"),
            KeyValue::new("http.status_code", 200),
        ];
        let p = params(None, "s", &SpanKind::Internal, &attrs);
        assert!(AttributeEqualsPredicate::new("http.route", "/health").matches(&p));
        assert!(!AttributeEqualsPredicate::new("http.route", "/").matches(&p));
        assert!(!AttributeEqualsPredicate::new("http.status_code", "200").matches(&p));
        assert!(AttributeEqualsPredicate::new("http.status_code", 200).matches(&p));
        assert!(AttributeValuesPredicate::new("http.route", ["/", "/health"]).matches(&p));
        assert!(!AttributeValuesPredicate::new("http.route", ["/"]).matches(&p));
        assert!(!AttributeValuesPredicate::new("missing", ["/health"]).matches(&p));
    }

    #[test]
    fn combinators() {
        let p = params(None, "a", &SpanKind::Server, &[]);
        let yes = || SpanNamePredicate::new("a");
        let no = || SpanNamePredicate::new("b");
        assert!(AlwaysMatchPredicate.matches(&p));
        assert!(NotPredicate::new(no()).matches(&p));
        assert!(!NotPredicate::new(yes()).matches(&p));
        assert!(AllPredicate::new([yes(), yes()]).matches(&p));
        assert!(!AllPredicate::new([yes(), no()]).matches(&p));
        assert!(AllPredicate::new(Vec::<AlwaysMatchPredicate>::new()).matches(&p));
        assert!(AnyPredicate::new([no(), yes()]).matches(&p));
        assert!(!AnyPredicate::new([no(), no()]).matches(&p));
        assert!(!AnyPredicate::new(Vec::<AlwaysMatchPredicate>::new()).matches(&p));

        let mixed = AllPredicate::new([
            Box::new(yes()) as Box<dyn SamplingPredicate>,
            Box::new(SpanKindPredicate::new([SpanKind::Server])),
            Box::new(ParentPredicate::new([ParentKind::Root])),
        ]);
        assert!(mixed.matches(&p));
        let cloned: Box<dyn SamplingPredicate> = Box::new(mixed).clone();
        assert!(cloned.matches(&p));
    }

    #[test]
    fn closure_predicate() {
        let p = params(None, "GET /health/live", &SpanKind::Server, &[]);
        let health = predicate_fn("health", |params| params.name().starts_with("GET /health"));
        assert!(health.matches(&p));
        assert_eq!(format!("{health:?}"), r#"FnPredicate("health")"#);
        let rule = SamplingRule::new(health, crate::trace::ComposableSampler::AlwaysOff);
        assert!(rule.predicate().matches(&p));
        let intent: SamplingIntent<'_> = rule.sampler().sampling_intent(&p);
        assert_eq!(intent.threshold, None::<Threshold>);
    }
}
