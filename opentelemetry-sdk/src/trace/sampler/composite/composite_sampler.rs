use super::threshold::Randomness;
use super::trace_state::{OtelTraceState, MAX_VALUE_LEN, OTEL_TRACE_STATE_KEY};
use super::{
    ComposableSampler, SamplingIntent, SamplingParameters, ShouldSampleComposable, Threshold,
};
use crate::trace::{SamplingDecision, SamplingResult, ShouldSample};
use opentelemetry::{
    otel_warn,
    trace::{Link, SpanKind, TraceContextExt, TraceId, TraceState},
    Context, KeyValue,
};
use std::borrow::Cow;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// A [`ShouldSample`] sampler that makes its decision from the [`SamplingIntent`] of a
/// [`ShouldSampleComposable`] delegate, as defined by the specification's
/// [CompositeSampler](https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/trace/sdk.md#compositesampler).
///
/// For each span, the composite sampler:
///
/// 1. Parses the parent's `ot` TraceState entry and works out the trace's 56-bit randomness `R`
///    (the `rv` value if present, otherwise the least significant 56 bits of the trace ID) and
///    the parent's threshold, if it is consistent with the parent's sampled flag.
/// 2. Asks the delegate for a [`SamplingIntent`].
/// 3. Drops the span if the intent has no threshold. Otherwise, it samples the span when `R` is at
///    or above the threshold. If the threshold is not reliable for adjusted-count estimation, a
///    fresh random value is used in place of `R`.
/// 4. Builds the outgoing TraceState from the intent's TraceState provider, then writes the
///    threshold to the `th` sub-key of the `ot` entry when the span is sampled with a reliable
///    threshold, and removes `th` otherwise. Explicit randomness (`rv`) is never modified.
///
/// A parent span context from a different trace is treated as absent.
///
/// # Status
///
/// The CompositeSampler is in
/// [Development](https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/document-status.md)
/// in the specification. Enable the `experimental_trace_consistent_sampling` feature to use it.
#[derive(Clone)]
pub struct CompositeSampler {
    delegate: Box<dyn ShouldSampleComposable>,
    warn_non_random: Arc<AtomicBool>,
    warn_overflow: Arc<AtomicBool>,
}

impl CompositeSampler {
    /// Creates a composite sampler deciding from the intents of `delegate`.
    pub fn new(delegate: impl Into<Box<dyn ShouldSampleComposable>>) -> Self {
        CompositeSampler {
            delegate: delegate.into(),
            warn_non_random: Arc::new(AtomicBool::new(false)),
            warn_overflow: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Serializes the outgoing `ot` value. If adding `th` would exceed the TraceState value length
    /// limit, `th` is left out (the parent's threshold no longer describes this decision).
    fn encode_ot(&self, ot: &OtelTraceState<'_>, threshold: Option<Threshold>) -> String {
        let value = ot.serialize(threshold);
        if value.len() <= MAX_VALUE_LEN {
            return value;
        }
        if should_warn(&self.warn_overflow) {
            otel_warn!(
                name: "CompositeSampler.TraceStateOverflow",
                message = "The sampling threshold could not be propagated because the updated 'ot' TraceState value exceeds the value length limit. Any previous threshold has been removed. Shorten the 'ot' value to allow the sampling threshold to be propagated."
            );
        }
        ot.serialize(None)
    }
}

impl CompositeSampler {
    /// Returns `base` with its `ot` entry replaced by the serialized `ot` state.
    ///
    /// When `base` already holds that exact `ot` value, it is returned unchanged: reinserting
    /// would move `ot` to the front and reorder members that were not modified.
    fn with_ot(
        &self,
        base: Cow<'_, TraceState>,
        ot: &OtelTraceState<'_>,
        threshold: Option<Threshold>,
    ) -> TraceState {
        let current = base.get(OTEL_TRACE_STATE_KEY);
        // Fast path: compare without allocating the new value.
        if ot.serializes_to(current, threshold) {
            return base.into_owned();
        }
        let value = self.encode_ot(ot, threshold);
        if value.is_empty() {
            if current.is_none() {
                return base.into_owned();
            }
            base.delete(OTEL_TRACE_STATE_KEY)
        } else if current == Some(value.as_str()) {
            // `th` was left out because it would overflow the value, and the result is what
            // `base` already has.
            base.into_owned()
        } else {
            // The value only contains validated sub-fields within the length limit, so this
            // cannot fail, fall back to removing the entry rather than propagating a stale one.
            base.insert(OTEL_TRACE_STATE_KEY, value)
                .unwrap_or_else(|_| base.delete(OTEL_TRACE_STATE_KEY))
        }
    }
}

impl From<ComposableSampler> for CompositeSampler {
    fn from(sampler: ComposableSampler) -> Self {
        CompositeSampler::new(sampler)
    }
}

impl fmt::Debug for CompositeSampler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompositeSampler")
            .field("delegate", &self.delegate)
            .finish_non_exhaustive()
    }
}

impl ShouldSample for CompositeSampler {
    fn should_sample(
        &self,
        parent_context: Option<&Context>,
        trace_id: TraceId,
        name: &str,
        span_kind: &SpanKind,
        attributes: &[KeyValue],
        links: &[Link],
    ) -> SamplingResult {
        let parent_span = parent_context.map(|cx| cx.span());
        // Root contexts can carry a TraceState without a valid span context, keep it. A valid
        // parent from another trace says nothing about this one.
        let span_context = parent_span
            .as_ref()
            .map(|span| span.span_context())
            .filter(|sc| !sc.is_valid() || sc.trace_id() == trace_id);
        let empty = TraceState::NONE;
        let parent_trace_state = span_context.map_or(&empty, |sc| sc.trace_state());
        let ot = OtelTraceState::parse(parent_trace_state.get(OTEL_TRACE_STATE_KEY));

        let randomness = ot
            .randomness()
            .unwrap_or_else(|| Randomness::from_trace_id(trace_id));
        let parent_span_context = span_context.filter(|sc| sc.is_valid());
        let parent_threshold = parent_span_context.and_then(|sc| {
            ot.threshold()
                .filter(|th| th.should_sample(randomness) == sc.is_sampled())
        });

        let params = SamplingParameters {
            parent_context,
            parent_span_context,
            trace_state: parent_trace_state,
            name,
            span_kind,
            attributes,
            links,
            parent_threshold,
            randomness,
        };
        let SamplingIntent {
            threshold,
            adjusted_count_reliable,
            attributes,
            trace_state_provider,
        } = self.delegate.sampling_intent(&params);

        let (sampled, reliable_threshold) = match threshold {
            None => (false, None),
            Some(th) if adjusted_count_reliable => {
                if th != Threshold::ALWAYS_SAMPLE
                    && ot.randomness().is_none()
                    && parent_span_context.is_some_and(|sc| !sc.is_random())
                    && should_warn(&self.warn_non_random)
                {
                    otel_warn!(
                        name: "CompositeSampler.PresumingRandomTraceId",
                        message = "The CompositeSampler is presuming TraceIDs are random and expects the Trace random flag to be set in confirmation. Please upgrade your caller(s) to use W3C Trace Context Level 2."
                    );
                }
                let sampled = th.should_sample(randomness);
                (sampled, sampled.then_some(th))
            }
            Some(th) => (
                th == Threshold::ALWAYS_SAMPLE || th.should_sample(Randomness::random()),
                None,
            ),
        };
        let decision = if sampled {
            SamplingDecision::RecordAndSample
        } else {
            SamplingDecision::Drop
        };

        let base = match trace_state_provider {
            None => Cow::Borrowed(parent_trace_state),
            Some(provider) => Cow::Owned(provider(parent_trace_state, &decision)),
        };
        let trace_state = self.with_ot(base, &ot, reliable_threshold);

        SamplingResult {
            decision,
            // The specification forbids evaluating the attributes of a dropped span.
            attributes: if sampled {
                attributes.into_vec()
            } else {
                Vec::new()
            },
            trace_state,
        }
    }
}

// Avoid cacheline contention on hot paths by checking before swapping.
#[inline]
fn should_warn(flag: &AtomicBool) -> bool {
    !flag.load(Ordering::Relaxed) && !flag.swap(true, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::{SpanContext, SpanId, TraceFlags};

    fn parent(trace_id: TraceId, flags: TraceFlags, ot: Option<&str>) -> Context {
        let ts = match ot {
            Some(ot) => TraceState::from_key_value([("ot", ot), ("vendor", "value")]).unwrap(),
            None => TraceState::from_key_value([("vendor", "value")]).unwrap(),
        };
        Context::new().with_remote_span_context(SpanContext::new(
            trace_id,
            SpanId::from(1),
            flags,
            true,
            ts,
        ))
    }

    fn sample(
        sampler: &CompositeSampler,
        cx: Option<&Context>,
        trace_id: TraceId,
    ) -> SamplingResult {
        sampler.should_sample(cx, trace_id, "span", &SpanKind::Internal, &[], &[])
    }

    /// A composable sampler returning a fixed intent, with attributes and a TraceState provider
    /// that records the decision it was given.
    #[derive(Clone, Debug)]
    struct FixedIntent {
        threshold: Option<Threshold>,
        reliable: bool,
    }

    impl ShouldSampleComposable for FixedIntent {
        fn sampling_intent(&self, _params: &SamplingParameters<'_>) -> SamplingIntent<'_> {
            SamplingIntent::new(self.threshold, self.reliable)
                .with_attributes([KeyValue::new("sampler", "fixed")])
                .with_trace_state_provider(|ts, decision| {
                    // Attempts to clobber `ot` must be overridden by the composite sampler.
                    ts.insert("decision", format!("{decision:?}").to_lowercase())
                        .unwrap()
                        .insert("ot", "th:1;evil:yes")
                        .unwrap()
                })
        }
    }

    const R_HALF: u128 = 0x80000000000000;
    const R_BELOW_HALF: u128 = 0x7fffffffffffff;

    #[test]
    fn reliable_intent_writes_threshold_and_attributes_only_when_sampled() {
        let sampler = CompositeSampler::new(FixedIntent {
            threshold: Threshold::from_probability(0.5),
            reliable: true,
        });
        let result = sample(&sampler, None, TraceId::from(R_HALF));
        assert_eq!(result.decision, SamplingDecision::RecordAndSample);
        assert_eq!(result.attributes, vec![KeyValue::new("sampler", "fixed")]);
        assert_eq!(result.trace_state.get("ot"), Some("th:8"));
        assert_eq!(result.trace_state.get("decision"), Some("recordandsample"));

        let result = sample(&sampler, None, TraceId::from(R_BELOW_HALF));
        assert_eq!(result.decision, SamplingDecision::Drop);
        assert!(result.attributes.is_empty());
        assert_eq!(
            result.trace_state.get("ot"),
            None,
            "provider's ot is removed"
        );
        assert_eq!(result.trace_state.get("decision"), Some("drop"));
    }

    #[test]
    fn unreliable_intent_erases_threshold() {
        let sampler = CompositeSampler::new(FixedIntent {
            threshold: Some(Threshold::ALWAYS_SAMPLE),
            reliable: false,
        });
        let trace_id = TraceId::from(R_HALF);
        let cx = parent(
            trace_id,
            TraceFlags::SAMPLED | TraceFlags::RANDOM,
            Some("th:8;rv:80000000000000;foo:bar"),
        );
        let result = sample(&sampler, Some(&cx), trace_id);
        assert_eq!(result.decision, SamplingDecision::RecordAndSample);
        assert_eq!(
            result.trace_state.get("ot"),
            Some("rv:80000000000000;foo:bar")
        );
        assert_eq!(result.trace_state.get("vendor"), Some("value"));
    }

    #[test]
    fn unreliable_intent_uses_fresh_randomness() {
        // With trace randomness at the maximum, a reliable 50% threshold always samples. An
        // unreliable one must sample roughly half of the time.
        let sampler = CompositeSampler::new(FixedIntent {
            threshold: Threshold::from_probability(0.5),
            reliable: false,
        });
        let trace_id = TraceId::from(0x00ffffffffffffff);
        let sampled = (0..1000)
            .filter(|_| {
                sample(&sampler, None, trace_id).decision == SamplingDecision::RecordAndSample
            })
            .count();
        assert!((100..900).contains(&sampled), "sampled {sampled} of 1000");
    }

    #[test]
    fn no_threshold_drops_and_keeps_explicit_randomness() {
        let sampler = CompositeSampler::new(ComposableSampler::AlwaysOff);
        let trace_id = TraceId::from(R_HALF);
        let cx = parent(
            trace_id,
            TraceFlags::SAMPLED,
            Some("th:0;rv:ffffffffffffff"),
        );
        let result = sample(&sampler, Some(&cx), trace_id);
        assert_eq!(result.decision, SamplingDecision::Drop);
        assert_eq!(result.trace_state.get("ot"), Some("rv:ffffffffffffff"));
        assert_eq!(result.trace_state.get("vendor"), Some("value"));
    }

    #[test]
    fn unchanged_ot_returns_parent_trace_state() {
        let sampler = CompositeSampler::new(ComposableSampler::probability(0.5));
        let trace_id = TraceId::from(R_HALF);
        let cx = parent(trace_id, TraceFlags::RANDOM, Some("th:8;foo:bar"));
        let result = sample(&sampler, Some(&cx), trace_id);
        assert_eq!(&result.trace_state, cx.span().span_context().trace_state());

        let trace_id = TraceId::from(R_BELOW_HALF);
        let cx = parent(trace_id, TraceFlags::RANDOM, None);
        let result = sample(&sampler, Some(&cx), trace_id);
        assert_eq!(result.decision, SamplingDecision::Drop);
        assert_eq!(&result.trace_state, cx.span().span_context().trace_state());
    }

    /// Exposes the parameters the composite sampler computed as span attributes.
    #[derive(Clone, Debug)]
    struct ParamsProbe;

    impl ShouldSampleComposable for ParamsProbe {
        fn sampling_intent(&self, params: &SamplingParameters<'_>) -> SamplingIntent<'_> {
            SamplingIntent::new(Some(Threshold::ALWAYS_SAMPLE), true).with_attributes([
                KeyValue::new(
                    "parent_threshold",
                    format!("{:?}", params.parent_threshold().map(|t| t.to_string())),
                ),
                KeyValue::new("randomness", params.randomness().to_string()),
                KeyValue::new("has_parent", params.parent_span_context().is_some()),
                KeyValue::new("ts_vendor", params.trace_state().get("vendor").is_some()),
            ])
        }
    }

    fn probe(cx: &Context, trace_id: TraceId) -> Vec<String> {
        let sampler = CompositeSampler::new(ParamsProbe);
        sample(&sampler, Some(cx), trace_id)
            .attributes
            .iter()
            .map(|kv| kv.value.as_str().into_owned())
            .collect()
    }

    #[test]
    fn parent_threshold_is_validated_against_sampled_flag() {
        let tid = TraceId::from(R_HALF);
        let low = TraceId::from(R_BELOW_HALF);
        let cases = [
            // (trace id, flags, ot, expected parent threshold)
            (tid, TraceFlags::SAMPLED, "th:8", "Some(\"8\")"),
            (low, TraceFlags::SAMPLED, "th:8", "None"),
            (low, TraceFlags::default(), "th:8", "Some(\"8\")"),
            (tid, TraceFlags::default(), "th:8", "None"),
            (tid, TraceFlags::SAMPLED, "th:bad", "None"),
            (
                low,
                TraceFlags::SAMPLED,
                "th:8;rv:80000000000000",
                "Some(\"8\")",
            ),
        ];
        for (trace_id, flags, ot, want) in cases {
            let got = probe(&parent(trace_id, flags, Some(ot)), trace_id);
            assert_eq!(
                got[0], want,
                "trace_id={trace_id}, flags={flags:?}, ot={ot}"
            );
        }
    }

    #[test]
    fn parent_from_another_trace_is_ignored() {
        let cx = parent(
            TraceId::from(2u128 << 64),
            TraceFlags::SAMPLED,
            Some("th:0;rv:ffffffffffffff"),
        );
        let got = probe(&cx, TraceId::from(1u128 << 64));
        assert_eq!(got, ["None", "00000000000000", "false", "false"]);
    }

    #[test]
    fn root_context_trace_state_is_used() {
        let cx = Context::new().with_remote_span_context(SpanContext::new(
            TraceId::INVALID,
            SpanId::from(1),
            TraceFlags::SAMPLED,
            false,
            TraceState::from_key_value([("ot", "th:0;rv:ffffffffffffff"), ("vendor", "v")])
                .unwrap(),
        ));
        let got = probe(&cx, TraceId::from(1));
        assert_eq!(
            got,
            ["None", "ffffffffffffff", "false", "true"],
            "rv is honored but an invalid parent has no threshold"
        );
    }

    #[test]
    fn non_random_warning_only_for_non_trivial_reliable_thresholds_on_child_spans() {
        for (flags, ot, probability, root, warn) in [
            (TraceFlags::default(), None, 0.5, false, true),
            (TraceFlags::RANDOM, None, 0.5, false, false),
            (
                TraceFlags::default(),
                Some("rv:80000000000000"),
                0.5,
                false,
                false,
            ),
            (TraceFlags::default(), Some("rv:bad"), 0.5, false, true),
            (TraceFlags::default(), None, 1.0, false, false),
            (TraceFlags::default(), None, 0.0, false, false),
            (TraceFlags::default(), None, 0.5, true, false),
        ] {
            let sampler = CompositeSampler::new(ComposableSampler::probability(probability));
            let cloned = sampler.clone();
            let trace_id = TraceId::from(1);
            let cx = parent(if root { TraceId::INVALID } else { trace_id }, flags, ot);
            let _ = sample(&sampler, Some(&cx), trace_id);
            assert_eq!(
                cloned.warn_non_random.load(Ordering::Relaxed),
                warn,
                "flags={flags:?}, ot={ot:?}, p={probability}, root={root}"
            );
        }
    }

    #[test]
    fn overflowing_threshold_is_dropped_and_other_subkeys_kept() {
        let sampler = CompositeSampler::new(ComposableSampler::probability(1.0 / 3.0));
        let trace_id = TraceId::from(0x00ffffffffffffff);
        for old in ["th:0;", "th:f;", ""] {
            let prefix = format!("{old}rv:ffffffffffffff;custom:");
            let ot = format!("{prefix}{}", "a".repeat(256 - prefix.len()));
            let cx = parent(trace_id, TraceFlags::RANDOM, Some(&ot));
            let result = sample(&sampler, Some(&cx), trace_id);
            assert_eq!(result.decision, SamplingDecision::RecordAndSample);
            assert_eq!(result.trace_state.get("ot"), Some(&ot[old.len()..]));
            assert_eq!(result.trace_state.get("vendor"), Some("value"));
            assert!(sampler.warn_overflow.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn threshold_insertion_accepts_exactly_256_characters() {
        let sampler = CompositeSampler::new(ComposableSampler::probability(0.5));
        let trace_id = TraceId::from(R_HALF);
        let ot = format!("custom:{}", "a".repeat(244));
        let cx = parent(trace_id, TraceFlags::RANDOM, Some(&ot));
        let result = sample(&sampler, Some(&cx), trace_id);
        let expected = format!("th:8;{ot}");
        assert_eq!(expected.len(), 256);
        assert_eq!(result.trace_state.get("ot"), Some(expected.as_str()));
        assert!(!sampler.warn_overflow.load(Ordering::Relaxed));
    }

    #[test]
    fn trace_state_at_capacity_keeps_32_members() {
        let sampler = CompositeSampler::new(ComposableSampler::probability(0.5));
        let trace_id = TraceId::from(R_HALF);
        let ts = TraceState::from_key_value((0..32).map(|i| (format!("k{i}"), format!("v{i}"))))
            .unwrap();
        let cx = Context::new().with_remote_span_context(SpanContext::new(
            trace_id,
            SpanId::from(1),
            TraceFlags::RANDOM,
            true,
            ts,
        ));
        let result = sample(&sampler, Some(&cx), trace_id);
        assert_eq!(result.trace_state.get("ot"), Some("th:8"));
        assert_eq!(result.trace_state.into_iter().count(), 32);
    }

    #[test]
    fn boxed_composable_sampler_clones() {
        let boxed: Box<dyn ShouldSampleComposable> = ComposableSampler::probability(0.25).into();
        let sampler = CompositeSampler::new(boxed.clone());
        let from: CompositeSampler = ComposableSampler::probability(0.25).into();
        let trace_id = TraceId::from(0x00c0000000000000);
        assert_eq!(
            sample(&sampler, None, trace_id),
            sample(&from, None, trace_id)
        );
        assert_eq!(
            format!("{sampler:?}"),
            r#"CompositeSampler { delegate: Probability(Threshold { th: "c", probability: 0.25 }), .. }"#
        );
    }
}
