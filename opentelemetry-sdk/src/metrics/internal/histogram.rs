use std::mem::replace;
use std::ops::DerefMut;
#[cfg(feature = "experimental_metrics_bound_instruments")]
use std::sync::atomic::Ordering;
#[cfg(feature = "experimental_metrics_bound_instruments")]
use std::sync::Arc;
use std::sync::Mutex;

use crate::metrics::data::{self, MetricData};
use crate::metrics::data::{AggregatedMetrics, HistogramDataPoint};
use crate::metrics::Temporality;
use opentelemetry::KeyValue;

use super::aggregate::{AggregateTimeInitiator, AttributeSetFilter};
use super::{
    Aggregator, AlignedHistogramBucketReservoir, ComputeAggregation, DroppedAttributes,
    ExemplarOffer, ExemplarSampler, Measure, Number, OfferRef, ValueMap,
};
use super::{AttributeBuildHasher, SharedFactory};
#[cfg(feature = "experimental_metrics_bound_instruments")]
use super::{BoundMeasure, NoopBoundMeasure, TrackerEntry};
use std::collections::hash_map::RandomState;

impl<T> Aggregator for Mutex<Buckets<T>>
where
    T: Number,
{
    type InitConfig = usize;
    /// Value, bucket index, and — when the measurement is exemplar-eligible —
    /// a borrowed offer for the reservoir.
    type PreComputedValue<'a> = (T, usize, OfferRef<'a>);

    fn update(&self, (value, index, exemplar): (T, usize, OfferRef<'_>)) {
        let mut buckets = self.lock().unwrap_or_else(|err| err.into_inner());

        // Free of extra synchronization: this aggregator already holds the
        // lock for the counter update, and the bucket index the aligned
        // reservoir keys on was resolved during precomputation. The reservoir
        // decides before anything is built, so a measurement it does not keep
        // allocates nothing.
        buckets.exemplars.offer(value, index, exemplar);

        buckets.total += value;
        buckets.count += 1;
        if !buckets.counts.is_empty() {
            buckets.counts[index] += 1;
        }

        if value < buckets.min {
            buckets.min = value;
        }
        if value > buckets.max {
            buckets.max = value
        }
    }

    #[cfg(feature = "metrics_exemplars")]
    fn update_overflow(&self, (value, index, offer): Self::PreComputedValue<'_>) {
        let overflow = offer.map(ExemplarOffer::for_overflow);
        self.update((value, index, overflow.as_ref()));
    }

    fn create(count: &usize) -> Self {
        Mutex::new(Buckets::<T>::new(*count))
    }

    fn clone_and_reset(&self, count: &usize) -> Self {
        let mut current = self.lock().unwrap_or_else(|err| err.into_inner());
        Mutex::new(replace(current.deref_mut(), Buckets::new(*count)))
    }
}

struct Buckets<T> {
    counts: Vec<u64>,
    count: u64,
    total: T,
    min: T,
    max: T,
    exemplars: AlignedHistogramBucketReservoir<T>,
}

impl<T: Number> Buckets<T> {
    /// returns buckets with `n` bins.
    fn new(n: usize) -> Buckets<T> {
        Buckets {
            counts: vec![0; n],
            count: 0,
            total: T::default(),
            min: T::max(),
            max: T::min(),
            // An empty-boundary histogram deliberately exports no bucket
            // counts, but every measurement still belongs to the single
            // conceptual bucket at index zero.
            exemplars: AlignedHistogramBucketReservoir::new(n.max(1)),
        }
    }
}

/// Pre-bound histogram handle: writes go directly to a fixed `TrackerEntry`
/// without per-call attribute lookup. The `tracker` is either a dedicated entry
/// for the bound attribute set, or — if bind() hit the cardinality limit — the
/// shared overflow tracker.
#[cfg(feature = "experimental_metrics_bound_instruments")]
struct BoundHistogramHandle<T: Number> {
    tracker: Arc<TrackerEntry<Mutex<Buckets<T>>>>,
    bounds: Vec<f64>,
    #[cfg(feature = "metrics_exemplars")]
    exemplars: ExemplarSampler,
    /// Binding resolves what the point discards, including all attributes
    /// when bound to overflow. Subsequent recordings have no attribute slice.
    #[cfg(feature = "metrics_exemplars")]
    dropped_attrs: Vec<KeyValue>,
}

#[cfg(feature = "experimental_metrics_bound_instruments")]
impl<T: Number> BoundMeasure<T> for BoundHistogramHandle<T> {
    fn call(&self, measurement: T) {
        let f = measurement.into_float();
        // Mirror unbound Histogram::call: ignore NaN and infinity so `sum` and
        // bucket counts can't be permanently corrupted.
        if !f.is_finite() {
            return;
        }
        let index = self.bounds.partition_point(|&x| x < f);
        #[cfg(not(feature = "metrics_exemplars"))]
        let offer = None;
        #[cfg(feature = "metrics_exemplars")]
        let offer = self
            .exemplars
            .offer(DroppedAttributes::Resolved(&self.dropped_attrs));
        self.tracker
            .aggregator
            .update((measurement, index, ExemplarOffer::by_ref(&offer)));
        self.tracker.has_been_updated.store(true, Ordering::Release);
    }
}

#[cfg(feature = "experimental_metrics_bound_instruments")]
impl<T: Number> Drop for BoundHistogramHandle<T> {
    fn drop(&mut self) {
        self.tracker.bound_count.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Summarizes a set of measurements as a histogram with explicitly defined
/// buckets.
pub(crate) struct Histogram<T: Number, S = RandomState> {
    value_map: ValueMap<Mutex<Buckets<T>>, S>,
    init_time: AggregateTimeInitiator,
    temporality: Temporality,
    filter: AttributeSetFilter,
    bounds: Vec<f64>,
    record_min_max: bool,
    record_sum: bool,
    exemplars: ExemplarSampler,
}

impl<T: Number, S: AttributeBuildHasher> Histogram<T, S> {
    // Mirrors the flat argument list of the other aggregator constructors,
    // which `AggregateBuilder` calls uniformly.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        temporality: Temporality,
        filter: AttributeSetFilter,
        bounds: Vec<f64>,
        record_min_max: bool,
        record_sum: bool,
        cardinality_limit: usize,
        exemplars: ExemplarSampler,
        make_hasher: SharedFactory<S>,
    ) -> Self {
        let buckets_count = if bounds.is_empty() {
            0
        } else {
            bounds.len() + 1
        };

        Histogram {
            value_map: ValueMap::new(buckets_count, cardinality_limit, make_hasher),
            init_time: AggregateTimeInitiator::default(),
            temporality,
            filter,
            bounds,
            record_min_max,
            record_sum,
            exemplars,
        }
    }

    fn delta(&self, dest: Option<&mut MetricData<T>>) -> (usize, Option<MetricData<T>>) {
        let time = self.init_time.delta();

        let h = dest.and_then(|d| {
            if let MetricData::Histogram(hist) = d {
                Some(hist)
            } else {
                None
            }
        });
        let mut new_agg = if h.is_none() {
            Some(data::Histogram {
                data_points: vec![],
                start_time: time.start,
                time: time.current,
                temporality: Temporality::Delta,
            })
        } else {
            None
        };
        let h = h.unwrap_or_else(|| new_agg.as_mut().expect("present if h is none"));
        h.temporality = Temporality::Delta;
        h.start_time = time.start;
        h.time = time.current;

        let buckets_count = *self.value_map.config();
        self.value_map
            .collect_and_reset(&mut h.data_points, |attributes, aggr| {
                let reset = aggr.clone_and_reset(&buckets_count);
                let mut b = reset.into_inner().unwrap_or_else(|err| err.into_inner());
                HistogramDataPoint {
                    attributes,
                    count: b.count,
                    bounds: self.bounds.clone(),
                    bucket_counts: b.counts,
                    sum: if self.record_sum {
                        b.total
                    } else {
                        T::default()
                    },
                    min: if self.record_min_max {
                        Some(b.min)
                    } else {
                        None
                    },
                    max: if self.record_min_max {
                        Some(b.max)
                    } else {
                        None
                    },
                    exemplars: b.exemplars.take(),
                }
            });

        (h.data_points.len(), new_agg.map(Into::into))
    }

    fn cumulative(&self, dest: Option<&mut MetricData<T>>) -> (usize, Option<MetricData<T>>) {
        let time = self.init_time.cumulative();
        let h = dest.and_then(|d| {
            if let MetricData::Histogram(hist) = d {
                Some(hist)
            } else {
                None
            }
        });
        let mut new_agg = if h.is_none() {
            Some(data::Histogram {
                data_points: vec![],
                start_time: time.start,
                time: time.current,
                temporality: Temporality::Cumulative,
            })
        } else {
            None
        };
        let h = h.unwrap_or_else(|| new_agg.as_mut().expect("present if h is none"));
        h.temporality = Temporality::Cumulative;
        h.start_time = time.start;
        h.time = time.current;

        self.value_map
            .collect_readonly(&mut h.data_points, |attributes, aggr| {
                let mut b = aggr.lock().unwrap_or_else(|err| err.into_inner());
                HistogramDataPoint {
                    attributes,
                    count: b.count,
                    bounds: self.bounds.clone(),
                    bucket_counts: b.counts.clone(),
                    sum: if self.record_sum {
                        b.total
                    } else {
                        T::default()
                    },
                    min: if self.record_min_max {
                        Some(b.min)
                    } else {
                        None
                    },
                    max: if self.record_min_max {
                        Some(b.max)
                    } else {
                        None
                    },
                    // Drained even in cumulative temporality: an exemplar
                    // describes the interval it was sampled in, so holding it
                    // across cycles would keep re-exporting a stale trace id.
                    exemplars: b.exemplars.take(),
                }
            });

        (h.data_points.len(), new_agg.map(Into::into))
    }
}

impl<T, S> Measure<T> for Histogram<T, S>
where
    T: Number,
    S: AttributeBuildHasher,
{
    fn call(&self, measurement: T, attrs: &[KeyValue]) {
        let f = measurement.into_float();
        // Ignore NaN and infinity: `x < NaN` is always false, so NaN would land
        // in bucket 0 and, via `Buckets::total += value`, permanently corrupt
        // `sum` since `x + NaN == NaN` for any `x`.
        if !f.is_finite() {
            return;
        }
        // This search will return an index in the range `[0, bounds.len()]`, where
        // it will return `bounds.len()` if value is greater than the last element
        // of `bounds`. This aligns with the buckets in that the length of buckets
        // is `bounds.len()+1`, with the last bucket representing:
        // `(bounds[bounds.len()-1], +∞)`.
        let index = self.bounds.partition_point(|&x| x < f);

        // Resolved before the attribute filter runs so that `AlwaysOff` (and
        // any build without the exemplar feature) returns `None` here and the
        // rest of this path is unchanged.
        let offer = self.exemplars.offer(DroppedAttributes::Unresolved {
            attrs,
            filter: &self.filter,
        });

        self.filter.apply(attrs, |filtered| {
            self.value_map.measure(
                (measurement, index, ExemplarOffer::by_ref(&offer)),
                filtered,
            );
        })
    }

    #[cfg(feature = "experimental_metrics_bound_instruments")]
    fn bind(&self, attrs: &[KeyValue]) -> Box<dyn BoundMeasure<T>> {
        let mut bound_attrs = Vec::new();
        self.filter.apply(attrs, |filtered| {
            bound_attrs = filtered.to_vec();
        });
        match self.value_map.bind_with_overflow(&bound_attrs) {
            Some((tracker, _overflow)) => Box::new(BoundHistogramHandle {
                tracker,
                bounds: self.bounds.clone(),
                #[cfg(feature = "metrics_exemplars")]
                exemplars: self.exemplars,
                #[cfg(feature = "metrics_exemplars")]
                dropped_attrs: if !self.exemplars.is_enabled() {
                    Vec::new()
                } else if _overflow {
                    attrs.to_vec()
                } else {
                    self.filter.dropped(attrs)
                },
            }),
            // Trackers RwLock is poisoned — return a noop handle so writes
            // silently drop, mirroring `measure()`'s own poison handling.
            None => Box::new(NoopBoundMeasure::new()),
        }
    }
}

impl<T, S> ComputeAggregation for Histogram<T, S>
where
    T: Number,
    S: AttributeBuildHasher,
{
    fn call(&self, dest: Option<&mut AggregatedMetrics>) -> (usize, Option<AggregatedMetrics>) {
        let data = dest.and_then(|d| T::extract_metrics_data_mut(d));
        let (len, new) = match self.temporality {
            Temporality::Delta => self.delta(data),
            _ => self.cumulative(data),
        };
        (len, new.map(T::make_aggregated_metrics))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn check_buckets_are_selected_correctly() {
        let hist = Histogram::<i64>::new(
            Temporality::Cumulative,
            AttributeSetFilter::new(None),
            vec![1.0, 3.0, 6.0],
            false,
            false,
            2000,
            ExemplarSampler::default(),
            Arc::new(RandomState::new),
        );
        for v in 1..11 {
            Measure::call(&hist, v, &[]);
        }
        let (count, dp) = ComputeAggregation::call(&hist, None);
        let dp = dp.unwrap();
        let AggregatedMetrics::I64(MetricData::Histogram(dp)) = dp else {
            unreachable!()
        };
        assert_eq!(count, 1);
        assert_eq!(dp.data_points[0].count, 10);
        assert_eq!(dp.data_points[0].bucket_counts.len(), 4);
        assert_eq!(dp.data_points[0].bucket_counts[0], 1); // 1
        assert_eq!(dp.data_points[0].bucket_counts[1], 2); // 2, 3
        assert_eq!(dp.data_points[0].bucket_counts[2], 3); // 4, 5, 6
        assert_eq!(dp.data_points[0].bucket_counts[3], 4); // 7, 8, 9, 10
    }

    #[test]
    fn nan_and_infinity_are_ignored() {
        let hist = Histogram::<f64>::new(
            Temporality::Cumulative,
            AttributeSetFilter::new(None),
            vec![1.0, 3.0, 6.0],
            true,
            true,
            2000,
            ExemplarSampler::default(),
            Arc::new(RandomState::new),
        );
        Measure::call(&hist, 1.0, &[]);
        Measure::call(&hist, f64::NAN, &[]);
        Measure::call(&hist, f64::INFINITY, &[]);
        Measure::call(&hist, f64::NEG_INFINITY, &[]);
        Measure::call(&hist, 2.0, &[]);

        let (count, dp) = ComputeAggregation::call(&hist, None);
        let dp = dp.unwrap();
        let AggregatedMetrics::F64(MetricData::Histogram(dp)) = dp else {
            unreachable!()
        };
        assert_eq!(count, 1);
        assert_eq!(dp.data_points[0].count, 2);
        assert_eq!(dp.data_points[0].sum, 3.0);
        assert!(!dp.data_points[0].sum.is_nan());
    }
}

#[cfg(all(test, feature = "experimental_metrics_bound_instruments"))]
mod bound_tests {
    use super::*;

    #[test]
    fn bound_nan_and_infinity_are_ignored() {
        let hist = Histogram::<f64>::new(
            Temporality::Cumulative,
            AttributeSetFilter::new(None),
            vec![1.0, 3.0, 6.0],
            true,
            true,
            2000,
            ExemplarSampler::default(),
            Arc::new(RandomState::new),
        );
        let attrs = [KeyValue::new("k", "v")];
        let bound = Measure::bind(&hist, &attrs);

        bound.call(1.0);
        bound.call(f64::NAN);
        bound.call(f64::INFINITY);
        bound.call(f64::NEG_INFINITY);
        bound.call(2.0);

        let (count, dp) = ComputeAggregation::call(&hist, None);
        let dp = dp.unwrap();
        let AggregatedMetrics::F64(MetricData::Histogram(dp)) = dp else {
            unreachable!()
        };
        assert_eq!(count, 1);
        assert_eq!(dp.data_points[0].count, 2);
        assert_eq!(dp.data_points[0].sum, 3.0);
        assert!(!dp.data_points[0].sum.is_nan());
        assert_eq!(dp.data_points[0].attributes, attrs.to_vec());
    }
}

#[cfg(all(test, feature = "metrics_exemplars"))]
mod exemplar_tests {
    use std::sync::Arc;

    use opentelemetry::trace::{SpanContext, TraceContextExt, TraceState};
    use opentelemetry::{Context, ContextGuard, SpanId, TraceFlags, TraceId};

    use super::*;
    use crate::metrics::data::Exemplar;
    use crate::metrics::internal::{stream_overflow_attributes, Filter};
    use crate::metrics::ExemplarFilter;

    const TRACE_ID: u128 = 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10;
    const SPAN_ID: u64 = 0x1112_1314_1516_1718;

    fn hist_with_bounds(filter: ExemplarFilter, bounds: Vec<f64>) -> Histogram<i64> {
        Histogram::<i64>::new(
            Temporality::Delta,
            AttributeSetFilter::new(None),
            bounds,
            false,
            false,
            2000,
            ExemplarSampler::new(filter),
            Arc::new(RandomState::new),
        )
    }

    fn hist(filter: ExemplarFilter) -> Histogram<i64> {
        hist_with_bounds(filter, vec![1.0, 3.0, 6.0])
    }

    /// Attaches a span context to the current thread for the guard's lifetime.
    fn active_span(flags: TraceFlags) -> ContextGuard {
        let span_cx = SpanContext::new(
            TraceId::from(TRACE_ID),
            SpanId::from(SPAN_ID),
            flags,
            false,
            TraceState::default(),
        );
        Context::current()
            .with_remote_span_context(span_cx)
            .attach()
    }

    fn collect_data_points(hist: &Histogram<i64>) -> Vec<HistogramDataPoint<i64>> {
        let (_, dp) = ComputeAggregation::call(hist, None);
        let Some(AggregatedMetrics::I64(MetricData::Histogram(h))) = dp else {
            unreachable!()
        };
        h.data_points
    }

    fn collect(hist: &Histogram<i64>) -> Vec<Exemplar<i64>> {
        collect_data_points(hist)
            .into_iter()
            .flat_map(|dp| dp.exemplars)
            .collect()
    }

    #[test]
    fn always_off_collects_nothing_even_inside_a_sampled_span() {
        let hist = hist(ExemplarFilter::AlwaysOff);
        let _guard = active_span(TraceFlags::SAMPLED);
        Measure::call(&hist, 2, &[]);

        assert!(collect(&hist).is_empty());
    }

    #[test]
    fn always_on_collects_outside_any_span() {
        let hist = hist(ExemplarFilter::AlwaysOn);
        Measure::call(&hist, 2, &[]);

        let exemplars = collect(&hist);
        assert_eq!(exemplars.len(), 1);
        assert_eq!(exemplars[0].value, 2);
        // No span was active, so the ids stay zeroed rather than the
        // measurement being dropped.
        assert_eq!(exemplars[0].trace_id, [0; 16]);
        assert_eq!(exemplars[0].span_id, [0; 8]);
    }

    fn check_overflow(record: impl Fn(&Histogram<i64>, i64, &[KeyValue])) {
        for filter in [
            None,
            Some(Arc::new(|kv: &KeyValue| kv.key.as_str() == "route") as Filter),
        ] {
            let hist = Histogram::new(
                Temporality::Delta,
                AttributeSetFilter::new(filter),
                vec![3.0],
                false,
                false,
                1,
                ExemplarSampler::new(ExemplarFilter::AlwaysOn),
                Arc::new(RandomState::new),
            );
            Measure::call(&hist, 1, &[KeyValue::new("route", "first")]);
            // Exercise both creation and reuse of the overflow tracker.
            let attrs = |v| [KeyValue::new("route", v), KeyValue::new("detail", "extra")];
            for v in [2, 4] {
                record(&hist, v, &attrs(v));
            }
            let overflow = collect_data_points(&hist)
                .into_iter()
                .find(|dp| dp.attributes().eq(stream_overflow_attributes()))
                .unwrap();
            assert_eq!(overflow.count, 2);
            assert_eq!(overflow.exemplars.len(), 2);
            for exemplar in overflow.exemplars {
                assert_eq!(exemplar.filtered_attributes, attrs(exemplar.value));
            }
        }
    }

    #[test]
    fn overflow_exemplars_retain_all_measurement_attributes() {
        check_overflow(Measure::call);
    }

    #[cfg(feature = "experimental_metrics_bound_instruments")]
    #[test]
    fn bound_overflow_exemplars_retain_all_measurement_attributes() {
        check_overflow(|hist, value, attrs| Measure::bind(hist, attrs).call(value));
    }

    #[test]
    fn exemplar_retains_attributes_filtered_out_of_the_metric_stream() {
        let hist = Histogram::<i64>::new(
            Temporality::Delta,
            AttributeSetFilter::new(Some(Arc::new(|kv: &KeyValue| {
                kv.key.as_str() == "retained"
            }))),
            vec![1.0, 3.0, 6.0],
            false,
            false,
            2000,
            ExemplarSampler::new(ExemplarFilter::AlwaysOn),
            Arc::new(RandomState::new),
        );
        let retained = KeyValue::new("retained", "metric");
        let filtered = KeyValue::new("filtered", "exemplar");

        Measure::call(&hist, 2, &[retained.clone(), filtered.clone()]);

        let data_points = collect_data_points(&hist);
        assert_eq!(data_points.len(), 1);
        assert_eq!(
            data_points[0].attributes().cloned().collect::<Vec<_>>(),
            vec![retained]
        );
        let exemplars = &data_points[0].exemplars;
        assert_eq!(exemplars.len(), 1);
        assert_eq!(
            exemplars[0]
                .filtered_attributes()
                .cloned()
                .collect::<Vec<_>>(),
            vec![filtered]
        );
    }

    #[cfg(feature = "experimental_metrics_bound_instruments")]
    #[test]
    fn bound_handle_exemplar_retains_attributes_filtered_at_bind_time() {
        let hist = Histogram::<i64>::new(
            Temporality::Delta,
            AttributeSetFilter::new(Some(Arc::new(|kv: &KeyValue| {
                kv.key.as_str() == "retained"
            }))),
            vec![1.0, 3.0, 6.0],
            false,
            false,
            2000,
            ExemplarSampler::new(ExemplarFilter::AlwaysOn),
            Arc::new(RandomState::new),
        );
        let retained = KeyValue::new("retained", "metric");
        let filtered = KeyValue::new("filtered", "exemplar");

        // Recording through a bound handle passes no attributes, so the ones
        // the view dropped have to have been resolved when binding.
        let bound = Measure::bind(&hist, &[retained.clone(), filtered.clone()]);
        bound.call(2);

        let data_points = collect_data_points(&hist);
        assert_eq!(data_points.len(), 1);
        assert_eq!(
            data_points[0].attributes().cloned().collect::<Vec<_>>(),
            vec![retained]
        );
        let exemplars = &data_points[0].exemplars;
        assert_eq!(exemplars.len(), 1);
        assert_eq!(
            exemplars[0]
                .filtered_attributes()
                .cloned()
                .collect::<Vec<_>>(),
            vec![filtered]
        );
    }

    #[cfg(feature = "experimental_metrics_bound_instruments")]
    #[test]
    fn bound_handle_captures_the_span_active_when_recording_not_when_binding() {
        let hist = hist(ExemplarFilter::TraceBased);
        let bound = Measure::bind(&hist, &[]);
        {
            let _guard = active_span(TraceFlags::SAMPLED);
            bound.call(2);
        }

        let exemplars = collect(&hist);
        assert_eq!(exemplars.len(), 1);
        assert_eq!(exemplars[0].trace_id, TraceId::from(TRACE_ID).to_bytes());
        assert_eq!(exemplars[0].span_id, SpanId::from(SPAN_ID).to_bytes());
    }

    #[test]
    fn exemplar_time_falls_inside_the_interval_it_is_exported_with() {
        let hist = hist(ExemplarFilter::AlwaysOn);
        Measure::call(&hist, 2, &[]);

        let (_, data) = ComputeAggregation::call(&hist, None);
        let Some(AggregatedMetrics::I64(MetricData::Histogram(h))) = data else {
            unreachable!()
        };
        let exemplar = &h.data_points[0].exemplars[0];
        assert!((h.start_time..=h.time).contains(&exemplar.time));
    }

    #[test]
    fn every_measurement_in_a_bucket_is_equally_likely_to_survive() {
        // Most offers are discarded, which is what keeps recording cheap, so
        // pin down that the discarding is uniform rather than, say, always
        // keeping the first or the last measurement.
        const MEASUREMENTS: usize = 4;
        const TRIALS: usize = 4000;
        let hist = hist_with_bounds(ExemplarFilter::AlwaysOn, vec![]);
        let mut survivors = [0usize; MEASUREMENTS];

        for _ in 0..TRIALS {
            for v in 0..MEASUREMENTS {
                Measure::call(&hist, v as i64, &[]);
            }
            let exemplars = collect(&hist);
            assert_eq!(exemplars.len(), 1);
            survivors[exemplars[0].value as usize] += 1;
        }

        // Expected 1000 each with a standard deviation of about 27, so these
        // bounds are more than seven deviations wide.
        for (value, count) in survivors.iter().enumerate() {
            assert!(
                (800..=1200).contains(count),
                "measurement {value} survived {count} of {TRIALS} trials: {survivors:?}"
            );
        }
    }

    #[test]
    fn concurrent_recordings_keep_each_value_paired_with_its_own_span() {
        // One thread per bucket, each inside its own sampled span and recording
        // a value only it records. Whatever survives must still carry the ids
        // of the span that value was recorded under.
        let hist = Arc::new(hist(ExemplarFilter::TraceBased));
        let values: [i64; 4] = [1, 2, 5, 9];

        std::thread::scope(|scope| {
            for value in values {
                let hist = Arc::clone(&hist);
                scope.spawn(move || {
                    let span_cx = SpanContext::new(
                        TraceId::from(value as u128),
                        SpanId::from(value as u64),
                        TraceFlags::SAMPLED,
                        false,
                        TraceState::default(),
                    );
                    let _guard = Context::current()
                        .with_remote_span_context(span_cx)
                        .attach();
                    for _ in 0..1000 {
                        Measure::call(&*hist, value, &[]);
                    }
                });
            }
        });

        let exemplars = collect(&hist);
        assert_eq!(exemplars.len(), values.len());
        for exemplar in exemplars {
            assert_eq!(
                exemplar.trace_id,
                TraceId::from(exemplar.value as u128).to_bytes()
            );
            assert_eq!(
                exemplar.span_id,
                SpanId::from(exemplar.value as u64).to_bytes()
            );
        }
    }

    #[test]
    fn always_on_captures_ids_of_an_active_unsampled_span() {
        let hist = hist(ExemplarFilter::AlwaysOn);
        {
            let _guard = active_span(TraceFlags::default());
            Measure::call(&hist, 2, &[]);
        }

        let exemplars = collect(&hist);
        assert_eq!(exemplars.len(), 1);
        assert_eq!(exemplars[0].trace_id, TraceId::from(TRACE_ID).to_bytes());
        assert_eq!(exemplars[0].span_id, SpanId::from(SPAN_ID).to_bytes());
    }

    #[test]
    fn empty_boundaries_still_retain_an_exemplar() {
        let hist = hist_with_bounds(ExemplarFilter::AlwaysOn, vec![]);
        Measure::call(&hist, 2, &[]);

        let exemplars = collect(&hist);
        assert_eq!(exemplars.len(), 1);
        assert_eq!(exemplars[0].value, 2);
    }

    #[test]
    fn trace_based_captures_ids_of_the_active_sampled_span() {
        let hist = hist(ExemplarFilter::TraceBased);
        {
            let _guard = active_span(TraceFlags::SAMPLED);
            Measure::call(&hist, 2, &[]);
        }

        let exemplars = collect(&hist);
        assert_eq!(exemplars.len(), 1);
        assert_eq!(exemplars[0].value, 2);
        assert_eq!(exemplars[0].trace_id, TraceId::from(TRACE_ID).to_bytes());
        assert_eq!(exemplars[0].span_id, SpanId::from(SPAN_ID).to_bytes());
    }

    #[test]
    fn trace_based_ignores_unsampled_spans_and_no_span_at_all() {
        let hist = hist(ExemplarFilter::TraceBased);
        {
            let _guard = active_span(TraceFlags::default());
            Measure::call(&hist, 2, &[]);
        }
        Measure::call(&hist, 4, &[]);

        assert!(collect(&hist).is_empty());
    }

    #[test]
    fn at_most_one_exemplar_is_kept_per_bucket() {
        let hist = hist(ExemplarFilter::AlwaysOn);
        // Bounds are [1, 3, 6], so four buckets; record ten values spread
        // across all of them.
        for v in 1..11 {
            Measure::call(&hist, v, &[]);
        }

        let exemplars = collect(&hist);
        assert_eq!(exemplars.len(), 4, "one exemplar per non-empty bucket");

        let bounds = [1.0, 3.0, 6.0];
        let mut buckets: Vec<usize> = exemplars
            .iter()
            .map(|e| bounds.partition_point(|&b| b < e.value as f64))
            .collect();
        buckets.sort_unstable();
        assert_eq!(buckets, vec![0, 1, 2, 3], "each bucket represented once");
    }

    #[test]
    fn exemplars_do_not_leak_across_collection_cycles() {
        let hist = hist(ExemplarFilter::AlwaysOn);
        Measure::call(&hist, 2, &[]);
        assert_eq!(collect(&hist).len(), 1);

        // Nothing recorded in this cycle, so the drained reservoir must not
        // re-export the previous cycle's exemplar.
        assert!(collect(&hist).is_empty());
    }

    #[test]
    fn cumulative_temporality_also_drains_each_cycle() {
        let hist = Histogram::<i64>::new(
            Temporality::Cumulative,
            AttributeSetFilter::new(None),
            vec![1.0, 3.0, 6.0],
            false,
            false,
            2000,
            ExemplarSampler::new(ExemplarFilter::AlwaysOn),
            Arc::new(RandomState::new),
        );
        Measure::call(&hist, 2, &[]);
        assert_eq!(collect(&hist).len(), 1);
        assert!(collect(&hist).is_empty());
    }
}
