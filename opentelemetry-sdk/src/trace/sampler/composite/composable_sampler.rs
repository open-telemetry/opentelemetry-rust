use super::{SamplingIntent, SamplingParameters, SamplingRule, ShouldSampleComposable, Threshold};
use opentelemetry::KeyValue;

/// The built-in composable samplers defined by the specification.
///
/// Wrap one in a [`CompositeSampler`](crate::trace::CompositeSampler) to use it as a tracer
/// provider's sampler. Custom samplers can be combined with these by implementing
/// [`ShouldSampleComposable`].
///
/// # Example
///
/// ```
/// use opentelemetry::KeyValue;
/// use opentelemetry_sdk::trace::{ComposableSampler, CompositeSampler, SdkTracerProvider};
///
/// // Follow the parent's decision. Sample 25% of root spans and tag them.
/// let root = ComposableSampler::annotating(
///     [KeyValue::new("sampling.rule", "root-25pct")],
///     ComposableSampler::probability(0.25),
/// );
/// let provider = SdkTracerProvider::builder()
///     .with_sampler(CompositeSampler::new(ComposableSampler::parent_threshold(root)))
///     .build();
/// ```
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ComposableSampler {
    /// Samples every span, with a threshold reliable for adjusted-count estimation (`th:0`).
    AlwaysOn,

    /// Drops every span.
    AlwaysOff,

    /// Samples spans whose randomness is at or above the given threshold. Usually built with
    /// [`ComposableSampler::probability`].
    Probability(Threshold),

    /// Uses the parent's sampling state when there is a valid parent, and the given root sampler
    /// otherwise. Usually built with [`ComposableSampler::parent_threshold`].
    ///
    /// For spans with a parent, the intent is:
    /// - the parent's threshold, as reliable, when it is consistent with the parent's sampled flag
    ///   (see [`SamplingParameters::parent_threshold`]);
    /// - otherwise "always sample" (unreliable) if the parent is sampled, and "drop" if it is not.
    ParentThreshold(Box<dyn ShouldSampleComposable>),

    /// Delegates the decision, adding the given attributes to sampled spans. On key conflicts
    /// these attributes win over the delegate's. Usually built with
    /// [`ComposableSampler::annotating`].
    Annotating(Vec<KeyValue>, Box<dyn ShouldSampleComposable>),

    /// Delegates to the sampler of the first rule whose predicate matches, and drops the span
    /// if no rule matches. Usually built with [`ComposableSampler::rule_based`].
    RuleBased(Vec<SamplingRule>),
}

impl ComposableSampler {
    /// A sampler that samples the given fraction of traces, consistently across services.
    ///
    /// - Ratios `>= 1.0`, including positive infinity, sample every span (`th:0`).
    /// - Ratios below `2^-56`, including zero, negative numbers and [`f64::NAN`], return
    ///   [`ComposableSampler::AlwaysOff`].
    ///
    /// The threshold is encoded with 4 significant hexadecimal digits; see
    /// [`Threshold::from_probability`]. Use [`ComposableSampler::Probability`] with
    /// [`Threshold::from_probability_with_precision`] for a different precision.
    pub fn probability(ratio: f64) -> Self {
        Threshold::from_probability(ratio).map_or(Self::AlwaysOff, Self::Probability)
    }

    /// A sampler that follows the parent's sampling state, using `root` for spans without a valid
    /// parent. See [`ComposableSampler::ParentThreshold`].
    pub fn parent_threshold(root: impl Into<Box<dyn ShouldSampleComposable>>) -> Self {
        Self::ParentThreshold(root.into())
    }

    /// A sampler that delegates to `delegate` and adds `attributes` to sampled spans. See
    /// [`ComposableSampler::Annotating`].
    pub fn annotating(
        attributes: impl IntoIterator<Item = KeyValue>,
        delegate: impl Into<Box<dyn ShouldSampleComposable>>,
    ) -> Self {
        Self::Annotating(attributes.into_iter().collect(), delegate.into())
    }

    /// A sampler that delegates to the first of `rules` whose predicate matches, dropping spans
    /// no rule matches. End with an [`AlwaysMatchPredicate`](crate::trace::AlwaysMatchPredicate)
    /// rule to provide a default.
    ///
    /// ```
    /// use opentelemetry::trace::SpanKind;
    /// use opentelemetry_sdk::trace::{
    ///     AlwaysMatchPredicate, ComposableSampler, CompositeSampler, ParentKind, ParentPredicate,
    ///     SamplingRule, SpanKindPredicate, SpanNamePredicate,
    /// };
    ///
    /// let sampler = CompositeSampler::new(ComposableSampler::rule_based([
    ///     // Never sample health checks.
    ///     SamplingRule::new(SpanNamePredicate::new("GET /health"), ComposableSampler::AlwaysOff),
    ///     // Sample 10% of server requests that start a trace here.
    ///     SamplingRule::new(
    ///         ParentPredicate::new([ParentKind::Root]),
    ///         ComposableSampler::probability(0.1),
    ///     ),
    ///     // Otherwise, follow the parent.
    ///     SamplingRule::new(
    ///         AlwaysMatchPredicate,
    ///         ComposableSampler::parent_threshold(ComposableSampler::AlwaysOff),
    ///     ),
    /// ]));
    /// ```
    pub fn rule_based(rules: impl IntoIterator<Item = SamplingRule>) -> Self {
        Self::RuleBased(rules.into_iter().collect())
    }
}

impl ShouldSampleComposable for ComposableSampler {
    fn sampling_intent(&self, params: &SamplingParameters<'_>) -> SamplingIntent<'_> {
        match self {
            ComposableSampler::AlwaysOn => {
                SamplingIntent::new(Some(Threshold::ALWAYS_SAMPLE), true)
            }
            ComposableSampler::AlwaysOff => SamplingIntent::non_sampling(),
            ComposableSampler::Probability(threshold) => {
                SamplingIntent::new(Some(*threshold), true)
            }
            ComposableSampler::ParentThreshold(root) => match params.parent_span_context() {
                None => root.sampling_intent(params),
                Some(parent) => match params.parent_threshold() {
                    Some(threshold) => SamplingIntent::new(Some(threshold), true),
                    None if parent.is_sampled() => {
                        SamplingIntent::new(Some(Threshold::ALWAYS_SAMPLE), false)
                    }
                    None => SamplingIntent::non_sampling(),
                },
            },
            ComposableSampler::Annotating(attributes, delegate) => {
                let mut intent = delegate.sampling_intent(params);
                if intent.threshold.is_none() {
                    // Attributes are only added to sampled spans.
                    return intent;
                }
                if intent.attributes.is_empty() {
                    intent.attributes.clone_from(attributes);
                } else {
                    intent
                        .attributes
                        .retain(|kv| !attributes.iter().any(|a| a.key == kv.key));
                    intent.attributes.extend(attributes.iter().cloned());
                }
                intent
            }
            ComposableSampler::RuleBased(rules) => rules
                .iter()
                .find(|rule| rule.predicate().matches(params))
                .map_or_else(SamplingIntent::non_sampling, |rule| {
                    rule.sampler().sampling_intent(params)
                }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::{CompositeSampler, SamplingDecision, SamplingResult, ShouldSample};
    use opentelemetry::{
        trace::{SpanContext, SpanId, SpanKind, TraceContextExt, TraceFlags, TraceId, TraceState},
        Context,
    };

    const R_HALF: u128 = 0x80000000000000;
    const R_BELOW_HALF: u128 = 0x7fffffffffffff;

    fn sample(
        sampler: impl Into<CompositeSampler>,
        cx: Option<&Context>,
        trace_id: u128,
    ) -> SamplingResult {
        sampler.into().should_sample(
            cx,
            TraceId::from(trace_id),
            "span",
            &SpanKind::Internal,
            &[],
            &[],
        )
    }

    fn parent(trace_id: u128, flags: TraceFlags, ot: Option<&str>) -> Context {
        let ts = ot.map_or(TraceState::NONE, |ot| {
            TraceState::from_key_value([("ot", ot)]).unwrap()
        });
        Context::new().with_remote_span_context(SpanContext::new(
            TraceId::from(trace_id),
            SpanId::from(1),
            flags | TraceFlags::RANDOM,
            true,
            ts,
        ))
    }

    fn ot(result: &SamplingResult) -> Option<&str> {
        result.trace_state.get("ot")
    }

    #[test]
    fn always_on_and_off() {
        let on = sample(ComposableSampler::AlwaysOn, None, 0);
        assert_eq!(on.decision, SamplingDecision::RecordAndSample);
        assert_eq!(ot(&on), Some("th:0"));

        let cx = parent(R_HALF, TraceFlags::SAMPLED, Some("th:0"));
        let off = sample(ComposableSampler::AlwaysOff, Some(&cx), R_HALF);
        assert_eq!(off.decision, SamplingDecision::Drop);
        assert_eq!(ot(&off), None, "th is erased on drop");
    }

    #[test]
    fn probability_constructor_clamps() {
        assert!(matches!(
            ComposableSampler::probability(0.0),
            ComposableSampler::AlwaysOff
        ));
        assert!(matches!(
            ComposableSampler::probability(f64::NAN),
            ComposableSampler::AlwaysOff
        ));
        assert!(matches!(
            ComposableSampler::probability(-1.0),
            ComposableSampler::AlwaysOff
        ));
        assert!(matches!(
            ComposableSampler::probability(2.0),
            ComposableSampler::Probability(Threshold::ALWAYS_SAMPLE)
        ));
        let sampled = sample(ComposableSampler::probability(0.5), None, R_HALF);
        assert_eq!(sampled.decision, SamplingDecision::RecordAndSample);
        assert_eq!(ot(&sampled), Some("th:8"));
        let dropped = sample(ComposableSampler::probability(0.5), None, R_BELOW_HALF);
        assert_eq!(dropped.decision, SamplingDecision::Drop);
        assert_eq!(ot(&dropped), None);
    }

    #[test]
    fn parent_threshold_branches() {
        let sampler = || ComposableSampler::parent_threshold(ComposableSampler::probability(0.25));
        let cases = [
            // (description, parent, trace id, decision, outgoing ot)
            (
                "root uses root sampler: sampled",
                None,
                0x00c0000000000000,
                true,
                Some("th:c"),
            ),
            ("root uses root sampler: dropped", None, R_HALF, false, None),
            (
                "consistent parent threshold propagates",
                Some((TraceFlags::SAMPLED, Some("th:8"))),
                R_HALF,
                true,
                Some("th:8"),
            ),
            (
                "consistent unsampled parent threshold drops",
                Some((TraceFlags::default(), Some("th:8"))),
                R_BELOW_HALF,
                false,
                None,
            ),
            (
                "sampled parent with inconsistent threshold samples, erases th",
                Some((TraceFlags::SAMPLED, Some("th:8"))),
                R_BELOW_HALF,
                true,
                None,
            ),
            (
                "unsampled parent with inconsistent threshold drops",
                Some((TraceFlags::default(), Some("th:8"))),
                R_HALF,
                false,
                None,
            ),
            (
                "sampled parent without threshold samples, no th",
                Some((TraceFlags::SAMPLED, None)),
                1,
                true,
                None,
            ),
            (
                "unsampled parent without threshold drops",
                Some((TraceFlags::default(), None)),
                0x00ffffffffffffff,
                false,
                None,
            ),
        ];
        for (name, parent_state, trace_id, sampled, want_ot) in cases {
            let cx = parent_state.map(|(flags, ot)| parent(trace_id, flags, ot));
            let result = sample(sampler(), cx.as_ref(), trace_id);
            assert_eq!(
                result.decision == SamplingDecision::RecordAndSample,
                sampled,
                "{name}"
            );
            assert_eq!(ot(&result), want_ot, "{name}");
        }
    }

    #[test]
    fn parent_threshold_with_invalid_parent_uses_root() {
        let cx = Context::new().with_remote_span_context(SpanContext::new(
            TraceId::INVALID,
            SpanId::from(1),
            TraceFlags::default(),
            true,
            TraceState::NONE,
        ));
        let result = sample(
            ComposableSampler::parent_threshold(ComposableSampler::AlwaysOn),
            Some(&cx),
            1,
        );
        assert_eq!(result.decision, SamplingDecision::RecordAndSample);
        assert_eq!(ot(&result), Some("th:0"));
    }

    #[test]
    fn rule_based_uses_first_matching_rule_and_drops_otherwise() {
        use crate::trace::{
            AlwaysMatchPredicate, ParentKind, ParentPredicate, SamplingRule, SpanNamePredicate,
        };
        let rule = |name: &'static str, value: &'static str| {
            SamplingRule::new(
                SpanNamePredicate::new(name),
                ComposableSampler::annotating(
                    [KeyValue::new("rule", value)],
                    ComposableSampler::AlwaysOn,
                ),
            )
        };
        let sampler = ComposableSampler::rule_based([
            rule("span", "first"),
            rule("span", "second"),
            SamplingRule::new(
                ParentPredicate::new([ParentKind::Remote]),
                ComposableSampler::AlwaysOn,
            ),
        ]);

        let result = sample(sampler.clone(), None, R_HALF);
        assert_eq!(result.decision, SamplingDecision::RecordAndSample);
        assert_eq!(result.attributes, vec![KeyValue::new("rule", "first")]);
        assert_eq!(ot(&result), Some("th:0"));

        let unmatched = CompositeSampler::new(sampler.clone()).should_sample(
            None,
            TraceId::from(R_HALF),
            "other",
            &SpanKind::Internal,
            &[],
            &[],
        );
        assert_eq!(unmatched.decision, SamplingDecision::Drop);

        let cx = parent(R_HALF, TraceFlags::default(), None);
        let remote = CompositeSampler::new(sampler).should_sample(
            Some(&cx),
            TraceId::from(R_HALF),
            "other",
            &SpanKind::Internal,
            &[],
            &[],
        );
        assert_eq!(remote.decision, SamplingDecision::RecordAndSample);

        let empty = sample(ComposableSampler::rule_based([]), None, R_HALF);
        assert_eq!(empty.decision, SamplingDecision::Drop);

        let fallback = ComposableSampler::rule_based([
            rule("never", "x"),
            SamplingRule::new(AlwaysMatchPredicate, ComposableSampler::probability(0.5)),
        ]);
        assert_eq!(ot(&sample(fallback, None, R_HALF)), Some("th:8"));
    }

    #[test]
    fn annotating_adds_attributes_to_sampled_spans_and_wins_conflicts() {
        let inner = ComposableSampler::annotating(
            [KeyValue::new("a", "inner"), KeyValue::new("b", "inner")],
            ComposableSampler::probability(0.5),
        );
        let outer = ComposableSampler::annotating(
            [KeyValue::new("b", "outer"), KeyValue::new("c", "outer")],
            inner,
        );

        let sampled = sample(outer.clone(), None, R_HALF);
        assert_eq!(sampled.decision, SamplingDecision::RecordAndSample);
        assert_eq!(
            sampled.attributes,
            vec![
                KeyValue::new("a", "inner"),
                KeyValue::new("b", "outer"),
                KeyValue::new("c", "outer"),
            ]
        );
        assert_eq!(
            ot(&sampled),
            Some("th:8"),
            "threshold comes from the delegate"
        );

        let dropped = sample(outer, None, R_BELOW_HALF);
        assert_eq!(dropped.decision, SamplingDecision::Drop);
        assert!(dropped.attributes.is_empty());

        let off = sample(
            ComposableSampler::annotating([KeyValue::new("a", "b")], ComposableSampler::AlwaysOff),
            None,
            R_HALF,
        );
        assert!(off.attributes.is_empty());
    }
}
