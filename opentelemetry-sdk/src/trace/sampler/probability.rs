use crate::trace::{ComposableSampler, CompositeSampler, SamplingResult, ShouldSample};
use opentelemetry::{
    trace::{Link, SpanKind, TraceId},
    Context, KeyValue,
};

/// Standalone consistent probability sampler according to the OpenTelemetry specification.
///
/// `ProbabilitySampler` implements 56-bit consistent probability sampling. It is equivalent to a
/// [`CompositeSampler`] wrapping [`ComposableSampler::probability`], as the specification defines:
///
/// 1. A 56-bit rejection threshold $T$ is calculated from the configured sampling probability $p$
///    using adaptive precision encoding: $T = 2^{56} \times (1 - p)$.
/// 2. For each span, a 56-bit randomness value $R$ is determined:
///    - If a valid explicit randomness value `rv` is present in the input OpenTelemetry
///      [`TraceState`] (`ot` key), it is parsed and used.
///    - Otherwise, randomness is extracted from the least significant 56 bits (7 bytes) of the [`TraceId`].
/// 3. The decision rule evaluates $R \ge T$:
///    - If $R \ge T$, the span is sampled ([`SamplingDecision::RecordAndSample`]), and the outgoing
///      [`TraceState`] is updated to include the sampling threshold `th` under the `ot` key.
///      If that would exceed the value length limit, any old threshold is erased.
///    - If $R < T$, the span is dropped ([`SamplingDecision::Drop`]), and any threshold `th` in
///      the input [`TraceState`] is erased, since it does not describe this decision.
///
/// Other `ot` sub-keys and other TraceState entries are preserved; malformed `ot` sub-keys are
/// discarded.
///
/// ### Standalone vs. Parent-Based Sampling
///
/// A standalone `ProbabilitySampler` does not respect the parent span's sampling decision.
/// To preserve parent sampling decisions while using probability sampling for root spans,
/// use [`ComposableSampler::parent_threshold`] in a [`CompositeSampler`], which also propagates
/// the parent's threshold, or [`ParentBasedSampler`](crate::trace::ParentBasedSampler) with
/// `ProbabilitySampler` as its root delegate.
/// The legacy [`Sampler::ParentBased`](crate::trace::Sampler::ParentBased) variant
/// forwards only the delegate's decision, discarding its attributes and modified TraceState.
///
/// ### Difference from `TraceIdRatioBased`
///
/// The legacy [`Sampler::TraceIdRatioBased`](crate::trace::Sampler::TraceIdRatioBased) uses a 63-bit ratio
/// threshold and does not propagate or interpret consistent sampling metadata (`th`, `rv`) in [`TraceState`].
/// In contrast, `ProbabilitySampler` adheres to the OpenTelemetry consistent probability sampling specification,
/// supporting interoperable threshold propagation, explicit randomness, and downstream sampling.
///
/// ### Status
///
/// This sampler implements the OpenTelemetry Consistent Probability Sampling specification,
/// currently in [Development](https://opentelemetry.io/docs/specs/otel/trace/tracestate-probability-sampling/).
/// Enable the `experimental_trace_consistent_sampling` feature to use it.
///
/// # Examples
///
/// Standalone configuration:
///
/// ```
/// use opentelemetry_sdk::trace::{ProbabilitySampler, SdkTracerProvider};
///
/// let provider = SdkTracerProvider::builder()
///     .with_sampler(ProbabilitySampler::new(0.5))
///     .build();
/// ```
///
/// Configuring with [`ParentBasedSampler`](crate::trace::ParentBasedSampler):
///
/// ```
/// use opentelemetry_sdk::trace::{ParentBasedSampler, ProbabilitySampler, SdkTracerProvider};
///
/// let root_sampler = ProbabilitySampler::new(0.05);
/// let provider = SdkTracerProvider::builder()
///     .with_sampler(ParentBasedSampler::new(root_sampler))
///     .build();
/// ```
///
/// [`TraceState`]: opentelemetry::trace::TraceState
/// [`SamplingDecision::RecordAndSample`]: crate::trace::SamplingDecision::RecordAndSample
/// [`SamplingDecision::Drop`]: crate::trace::SamplingDecision::Drop
#[derive(Clone, Debug)]
pub struct ProbabilitySampler(CompositeSampler);

impl ProbabilitySampler {
    /// Creates a new [`ProbabilitySampler`] with the given sampling probability.
    ///
    /// - Probabilities $\ge 1.0$ (including positive infinity) always sample with threshold 0 (`th:0`).
    /// - Probabilities $\le 0.0$, negative numbers, values below $2^{-56}$, and [`f64::NAN`] never sample.
    /// - Probabilities between $2^{-56}$ and $1.0$ are converted to 56-bit integer rejection thresholds
    ///   using adaptive hexadecimal precision encoding.
    pub fn new(probability: f64) -> Self {
        ProbabilitySampler(CompositeSampler::new(ComposableSampler::probability(
            probability,
        )))
    }
}

impl ShouldSample for ProbabilitySampler {
    fn should_sample(
        &self,
        parent_context: Option<&Context>,
        trace_id: TraceId,
        name: &str,
        span_kind: &SpanKind,
        attributes: &[KeyValue],
        links: &[Link],
    ) -> SamplingResult {
        self.0
            .should_sample(parent_context, trace_id, name, span_kind, attributes, links)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::SamplingDecision;
    use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceState};

    fn sample(
        sampler: &ProbabilitySampler,
        cx: Option<&Context>,
        trace_id: TraceId,
    ) -> SamplingResult {
        sampler.should_sample(cx, trace_id, "test", &SpanKind::Internal, &[], &[])
    }

    fn remote_parent(trace_id: TraceId, flags: TraceFlags, ts: TraceState) -> Context {
        Context::new().with_remote_span_context(SpanContext::new(
            trace_id,
            SpanId::from(1),
            flags,
            false,
            ts,
        ))
    }

    #[test]
    fn boundary_conditions() {
        let sampler = ProbabilitySampler::new(0.5);
        for (randomness, decision) in [
            (0x007fffffffffffff_u128, SamplingDecision::Drop), // R = T - 1
            (0x0080000000000000, SamplingDecision::RecordAndSample), // R = T
            (0x0080000000000001, SamplingDecision::RecordAndSample), // R = T + 1
            (0, SamplingDecision::Drop),
            (0x00ffffffffffffff, SamplingDecision::RecordAndSample),
        ] {
            let result = sample(&sampler, None, TraceId::from(randomness));
            assert_eq!(result.decision, decision, "R = {randomness:#x}");
            let want_ot = (decision == SamplingDecision::RecordAndSample).then_some("th:8");
            assert_eq!(result.trace_state.get("ot"), want_ot, "R = {randomness:#x}");
        }
    }

    #[test]
    fn high_bits_ignored_for_trace_id_randomness() {
        let sampler = ProbabilitySampler::new(0.5);
        let res1 = sample(
            &sampler,
            None,
            TraceId::from(0x1234567890abcdef_1280000000000000),
        );
        let res2 = sample(
            &sampler,
            None,
            TraceId::from(0xfedcba0987654321_ff80000000000000),
        );
        assert_eq!(res1.decision, SamplingDecision::RecordAndSample);
        assert_eq!(res2.decision, SamplingDecision::RecordAndSample);
        assert_eq!(res1.trace_state, res2.trace_state);
    }

    #[test]
    fn explicit_rv_overrides_trace_id() {
        let sampler = ProbabilitySampler::new(0.5);

        // Trace ID would drop (R = 0), but explicit rv is at the threshold.
        let trace_id = TraceId::from(1u128 << 64);
        let ts =
            TraceState::from_key_value([("ot", "rv:80000000000000"), ("vendor", "val")]).unwrap();
        let cx = remote_parent(trace_id, TraceFlags::default(), ts);
        let res = sample(&sampler, Some(&cx), trace_id);
        assert_eq!(res.decision, SamplingDecision::RecordAndSample);
        assert_eq!(res.trace_state.get("ot"), Some("th:8;rv:80000000000000"));
        assert_eq!(res.trace_state.get("vendor"), Some("val"));

        // Trace ID would sample (R = max), but explicit rv is below the threshold.
        let trace_id = TraceId::from(0x00ffffffffffffff);
        let ts =
            TraceState::from_key_value([("ot", "rv:00000000000000"), ("vendor", "val")]).unwrap();
        let cx = remote_parent(trace_id, TraceFlags::default(), ts);
        let res = sample(&sampler, Some(&cx), trace_id);
        assert_eq!(res.decision, SamplingDecision::Drop);
        assert_eq!(res.trace_state.get("ot"), Some("rv:00000000000000"));
        assert_eq!(res.trace_state.get("vendor"), Some("val"));
    }

    #[test]
    fn malformed_rv_falls_back_to_trace_id() {
        let sampler = ProbabilitySampler::new(0.5);
        let trace_id = TraceId::from(0x0080000000000000);
        for malformed in [
            "rv:0123456789abc",
            "rv:0123456789abcdef",
            "rv:0123456789abcg",
            "rv:80000000000000X",
            "rv:8000000000000A",
            "rv:",
            "rv:bad;rv:0123456789abcd",
        ] {
            let ts =
                TraceState::from_key_value([("ot", format!("{malformed};vendor:keep"))]).unwrap();
            let cx = remote_parent(trace_id, TraceFlags::default(), ts);
            let res = sample(&sampler, Some(&cx), trace_id);
            assert_eq!(
                res.decision,
                SamplingDecision::RecordAndSample,
                "{malformed}"
            );
            assert_eq!(
                res.trace_state.get("ot"),
                Some("th:8;vendor:keep"),
                "malformed rv '{malformed}' is discarded, unrelated sub-keys kept"
            );
        }
    }

    #[test]
    fn preserves_unrelated_vendors_and_subkeys() {
        let sampler = ProbabilitySampler::new(0.5);
        let trace_id = TraceId::from(0x0080000000000000);
        let ts = TraceState::from_key_value([
            ("ot", "foo:bar;rv:8123456789abcd;baz:123"),
            ("concurring_vendor", "important_data"),
            ("another_vendor", "v1"),
        ])
        .unwrap();
        let cx = remote_parent(trace_id, TraceFlags::default(), ts);
        let res = sample(&sampler, Some(&cx), trace_id);
        assert_eq!(res.decision, SamplingDecision::RecordAndSample);
        assert_eq!(
            res.trace_state.get("ot"),
            Some("th:8;rv:8123456789abcd;foo:bar;baz:123")
        );
        assert_eq!(
            res.trace_state.get("concurring_vendor"),
            Some("important_data")
        );
        assert_eq!(res.trace_state.get("another_vendor"), Some("v1"));
    }

    #[test]
    fn updates_existing_threshold() {
        let sampler = ProbabilitySampler::new(0.5);
        let trace_id = TraceId::from(0x0080000000000000);
        let ts = TraceState::from_key_value([
            ("ot", "rv:8123456789abcd;th:0ad;foo:bar"),
            ("vendor", "value"),
        ])
        .unwrap();
        let cx = remote_parent(trace_id, TraceFlags::default(), ts);
        let res = sample(&sampler, Some(&cx), trace_id);
        assert_eq!(res.decision, SamplingDecision::RecordAndSample);
        assert_eq!(
            res.trace_state.get("ot"),
            Some("th:8;rv:8123456789abcd;foo:bar")
        );
        assert_eq!(res.trace_state.get("vendor"), Some("value"));

        // An unchanged threshold returns the parent trace state untouched.
        let unchanged = TraceState::from_key_value([("vendor", "value"), ("ot", "th:8")]).unwrap();
        let cx = remote_parent(trace_id, TraceFlags::default(), unchanged.clone());
        assert_eq!(sample(&sampler, Some(&cx), trace_id).trace_state, unchanged);
    }

    #[test]
    fn decision_ignores_parent_sampled_flag() {
        let sampler = ProbabilitySampler::new(0.5);

        let trace_id = TraceId::from(0x007fffffffffffff);
        let cx = remote_parent(trace_id, TraceFlags::SAMPLED, TraceState::NONE);
        assert_eq!(
            sample(&sampler, Some(&cx), trace_id).decision,
            SamplingDecision::Drop
        );

        let trace_id = TraceId::from(0x0080000000000000);
        let cx = remote_parent(trace_id, TraceFlags::default(), TraceState::NONE);
        assert_eq!(
            sample(&sampler, Some(&cx), trace_id).decision,
            SamplingDecision::RecordAndSample
        );
    }

    #[test]
    fn probability_one_always_samples() {
        for prob in [1.0, 1.5, f64::INFINITY] {
            let sampler = ProbabilitySampler::new(prob);
            let res = sample(&sampler, None, TraceId::from(0));
            assert_eq!(res.decision, SamplingDecision::RecordAndSample);
            assert_eq!(res.trace_state.get("ot"), Some("th:0"));

            let trace_id = TraceId::from(1);
            let ts = TraceState::from_key_value([("ot", "foo:bar"), ("vendor", "val")]).unwrap();
            let cx = remote_parent(trace_id, TraceFlags::default(), ts);
            let res = sample(&sampler, Some(&cx), trace_id);
            assert_eq!(res.decision, SamplingDecision::RecordAndSample);
            assert_eq!(res.trace_state.get("ot"), Some("th:0;foo:bar"));
            assert_eq!(res.trace_state.get("vendor"), Some("val"));
        }
    }

    #[test]
    fn probability_zero_never_samples() {
        for prob in [0.0, -1.0, f64::NAN, f64::NEG_INFINITY, 1e-18] {
            let sampler = ProbabilitySampler::new(prob);
            let res = sample(&sampler, None, TraceId::from(0x00ffffffffffffff));
            assert_eq!(res.decision, SamplingDecision::Drop);

            let trace_id = TraceId::from(1);
            let ts =
                TraceState::from_key_value([("ot", "th:0;rv:ffffffffffffff"), ("vendor", "val")])
                    .unwrap();
            let cx = remote_parent(trace_id, TraceFlags::default(), ts);
            let res = sample(&sampler, Some(&cx), trace_id);
            assert_eq!(res.decision, SamplingDecision::Drop);
            assert_eq!(res.trace_state.get("ot"), Some("rv:ffffffffffffff"));
            assert_eq!(res.trace_state.get("vendor"), Some("val"));
        }
    }

    #[test]
    fn root_context_preserves_tracestate_and_explicit_randomness() {
        for (parent_trace_id, parent_span_id) in [
            (TraceId::INVALID, SpanId::from(1)),
            (TraceId::from(1), SpanId::INVALID),
        ] {
            for (probability, trace_id, rv, decision, expected_ot) in [
                (
                    0.5,
                    1u128 << 64,
                    "80000000000000",
                    SamplingDecision::RecordAndSample,
                    "th:8;rv:80000000000000;foo:bar",
                ),
                (
                    0.5,
                    0x80000000000000,
                    "00000000000000",
                    SamplingDecision::Drop,
                    "rv:00000000000000;foo:bar",
                ),
                (
                    0.0,
                    1u128 << 64,
                    "80000000000000",
                    SamplingDecision::Drop,
                    "rv:80000000000000;foo:bar",
                ),
                (
                    1.0,
                    1u128 << 64,
                    "00000000000000",
                    SamplingDecision::RecordAndSample,
                    "th:0;rv:00000000000000;foo:bar",
                ),
            ] {
                let sampler = ProbabilitySampler::new(probability);
                let ot = format!("th:0;rv:{rv};foo:bar");
                let state =
                    TraceState::from_key_value([("ot", ot.as_str()), ("vendor", "value")]).unwrap();
                let cx = Context::new().with_remote_span_context(SpanContext::new(
                    parent_trace_id,
                    parent_span_id,
                    TraceFlags::default(),
                    false,
                    state,
                ));
                let result = sample(&sampler, Some(&cx), TraceId::from(trace_id));
                assert_eq!(result.decision, decision);
                assert_eq!(result.trace_state.get("ot"), Some(expected_ot));
                assert_eq!(result.trace_state.get("vendor"), Some("value"));
            }
        }
    }

    #[test]
    fn parent_from_another_trace_does_not_affect_sampling_or_tracestate() {
        let sampler = ProbabilitySampler::new(0.5);
        let ts =
            TraceState::from_key_value([("ot", "rv:ffffffffffffff"), ("vendor", "other")]).unwrap();
        let cx = remote_parent(TraceId::from(2u128 << 64), TraceFlags::default(), ts);
        let res = sample(&sampler, Some(&cx), TraceId::from(1u128 << 64));
        assert_eq!(res.decision, SamplingDecision::Drop);
        assert_eq!(res.trace_state, TraceState::default());
    }

    #[test]
    fn malformed_subfields_do_not_discard_explicit_randomness() {
        let prefix = "rv:ffffffffffffff;custom:";
        let suffix = ";bad:ends ;th:0";
        let padding = "a".repeat(256 - prefix.len() - suffix.len());
        for (probability, incoming_ot, sampled_ot, dropped_ot) in [
            (
                0.5,
                "rv:80000000000000;keep:value;foo:bar ;th:0".to_string(),
                "th:8;rv:80000000000000;keep:value".to_string(),
                "rv:80000000000000;keep:value".to_string(),
            ),
            (
                // Adding the 14-digit threshold overflows the value length limit.
                1.0 / (1u64 << 56) as f64,
                format!("{prefix}{padding}{suffix}"),
                format!("{prefix}{padding}"),
                format!("{prefix}{padding}"),
            ),
        ] {
            let trace_id = TraceId::from(1_u128 << 64);
            let state =
                TraceState::from_key_value([("ot", incoming_ot.as_str()), ("vendor", "keep")])
                    .unwrap();
            let cx = remote_parent(trace_id, TraceFlags::default(), state);

            let result = sample(&ProbabilitySampler::new(probability), Some(&cx), trace_id);
            assert_eq!(result.decision, SamplingDecision::RecordAndSample);
            assert_eq!(result.trace_state.get("ot"), Some(sampled_ot.as_str()));
            assert_eq!(result.trace_state.get("vendor"), Some("keep"));

            let dropped = sample(&ProbabilitySampler::new(0.0), Some(&cx), trace_id);
            assert_eq!(dropped.decision, SamplingDecision::Drop);
            assert_eq!(dropped.trace_state.get("ot"), Some(dropped_ot.as_str()));
            assert_eq!(dropped.trace_state.get("vendor"), Some("keep"));
        }
    }

    #[test]
    fn duplicate_keys_are_not_propagated() {
        let trace_id = TraceId::from(1);
        let ts = TraceState::from_key_value([(
            "ot",
            "th:0;rv:80000000000000;th:f;rv:00000000000000;foo:bar;foo:baz",
        )])
        .unwrap();
        let cx = remote_parent(trace_id, TraceFlags::RANDOM, ts);
        let result = sample(&ProbabilitySampler::new(0.5), Some(&cx), trace_id);
        assert_eq!(
            result.trace_state.get("ot"),
            Some("th:8;rv:80000000000000;foo:bar")
        );

        let dropped = sample(&ProbabilitySampler::new(0.0), Some(&cx), trace_id);
        assert_eq!(
            dropped.trace_state.get("ot"),
            Some("rv:80000000000000;foo:bar")
        );
    }
}
