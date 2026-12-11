use opentelemetry::KeyValue;

use crate::metrics::data::{self, AggregatedMetrics, MetricData, SumDataPoint};
use crate::metrics::Temporality;
#[cfg(feature = "experimental_metrics_bound_instruments")]
use std::sync::atomic::Ordering;

use super::aggregate::{AggregateTimeInitiator, AttributeSetFilter};
use super::{sort_and_dedup, Aggregator, AtomicTracker, AtomicallyUpdate, Number, ValueMap};
use super::{AttributeBuildHasher, SharedFactory};
#[cfg(feature = "experimental_metrics_bound_instruments")]
use super::{BoundMeasure, NoopBoundMeasure, TrackerEntry};
use super::{ComputeAggregation, Measure};
use std::collections::hash_map::{Entry, RandomState};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

/// An observed value, paired with the value its source reported in the
/// previous collection when this is the source's first observation in the
/// current one.
#[derive(Clone, Copy)]
struct Observation<T> {
    value: T,
    previous_value: T,
}

/// The observations that a collection gathered for one attribute set.
struct ObservedSum<T: AtomicallyUpdate<T>> {
    sum: T::AtomicTracker,
    previous_sum: T::AtomicTracker,
}

impl<T: Number> ObservedSum<T> {
    fn delta(&self) -> T {
        self.sum.get_value() - self.previous_sum.get_value()
    }
}

impl<T: Number> Aggregator for ObservedSum<T> {
    type InitConfig = ();
    type PreComputedValue = Observation<T>;

    fn create(_init: &()) -> Self {
        Self {
            sum: T::new_atomic_tracker(T::default()),
            previous_sum: T::new_atomic_tracker(T::default()),
        }
    }

    fn update(&self, observation: Observation<T>) {
        self.sum.add(observation.value);
        self.previous_sum.add(observation.previous_value);
    }

    fn clone_and_reset(&self, _: &()) -> Self {
        Self {
            sum: T::new_atomic_tracker(self.sum.get_and_reset_value()),
            previous_sum: T::new_atomic_tracker(self.previous_sum.get_and_reset_value()),
        }
    }
}

/// The values each source attribute set reported, keyed before a View or the
/// cardinality limit merges sources, so that deltas are taken per source.
#[derive(Default)]
struct SourceValues<T> {
    previous: HashMap<Vec<KeyValue>, T>,
    current: HashMap<Vec<KeyValue>, T>,
}

impl<T: Number> SourceValues<T> {
    fn observe(&mut self, source: &[KeyValue], value: T) -> Observation<T> {
        let previous_value = match self.current.entry(sort_and_dedup(source)) {
            Entry::Occupied(mut entry) => {
                *entry.get_mut() += value;
                T::default()
            }
            Entry::Vacant(entry) => {
                let previous_value = self.previous.get(entry.key()).copied();
                entry.insert(value);
                previous_value.unwrap_or_default()
            }
        };
        Observation {
            value,
            previous_value,
        }
    }

    fn start_next_collection(&mut self) {
        self.previous = std::mem::take(&mut self.current);
    }
}

/// Turns `value` into an observation, tracking its source when deltas are
/// computed per source.
fn to_observation<T: Number>(
    source_values: Option<&Mutex<SourceValues<T>>>,
    source: &[KeyValue],
    value: T,
) -> Option<Observation<T>> {
    match source_values {
        Some(source_values) => Some(source_values.lock().ok()?.observe(source, value)),
        None => Some(Observation {
            value,
            previous_value: T::default(),
        }),
    }
}

/// Pre-bound precomputed-sum handle. Writes go directly to a fixed
/// `TrackerEntry`. PrecomputedSum is used by asynchronous instruments
/// (ObservableCounter / ObservableUpDownCounter), which do not expose `bind()`
/// to user code, so this impl exists to satisfy the `Measure` trait and is
/// not reachable via the public API today.
#[cfg(feature = "experimental_metrics_bound_instruments")]
struct BoundPrecomputedSumHandle<T: Number> {
    tracker: Arc<TrackerEntry<ObservedSum<T>>>,
    source: Vec<KeyValue>,
    source_values: Option<Arc<Mutex<SourceValues<T>>>>,
}

#[cfg(feature = "experimental_metrics_bound_instruments")]
impl<T: Number> BoundMeasure<T> for BoundPrecomputedSumHandle<T> {
    fn call(&self, measurement: T) {
        // Mirror unbound PrecomputedSum::call: ignore NaN and infinity so a bad
        // value can't get cached as a source value and poison the next delta.
        if !measurement.into_float().is_finite() {
            return;
        }
        let source_values = self.source_values.as_deref();
        let Some(observation) = to_observation(source_values, &self.source, measurement) else {
            return;
        };
        self.tracker.aggregator.update(observation);
        self.tracker.has_been_updated.store(true, Ordering::Release);
    }
}

#[cfg(feature = "experimental_metrics_bound_instruments")]
impl<T: Number> Drop for BoundPrecomputedSumHandle<T> {
    fn drop(&mut self) {
        self.tracker.bound_count.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Summarizes a set of pre-computed sums as their arithmetic sum.
pub(crate) struct PrecomputedSum<T: Number, S = RandomState> {
    value_map: ValueMap<ObservedSum<T>, S>,
    init_time: AggregateTimeInitiator,
    temporality: Temporality,
    filter: AttributeSetFilter,
    monotonic: bool,
    /// Tracked only for delta temporality.
    source_values: Option<Arc<Mutex<SourceValues<T>>>>,
}

impl<T: Number, S: AttributeBuildHasher> PrecomputedSum<T, S> {
    pub(crate) fn new(
        temporality: Temporality,
        filter: AttributeSetFilter,
        monotonic: bool,
        cardinality_limit: usize,
        make_hasher: SharedFactory<S>,
    ) -> Self {
        PrecomputedSum {
            value_map: ValueMap::new((), cardinality_limit, make_hasher),
            init_time: AggregateTimeInitiator::default(),
            temporality,
            filter,
            monotonic,
            source_values: (temporality == Temporality::Delta).then(Default::default),
        }
    }

    pub(crate) fn delta(&self, dest: Option<&mut MetricData<T>>) -> (usize, Option<MetricData<T>>) {
        let time = self.init_time.delta();

        let s_data = dest.and_then(|d| {
            if let MetricData::Sum(sum) = d {
                Some(sum)
            } else {
                None
            }
        });
        let mut new_agg = if s_data.is_none() {
            Some(data::Sum {
                data_points: vec![],
                start_time: time.start,
                time: time.current,
                temporality: Temporality::Delta,
                is_monotonic: self.monotonic,
            })
        } else {
            None
        };
        let s_data = s_data.unwrap_or_else(|| new_agg.as_mut().expect("present if s_data is none"));
        s_data.start_time = time.start;
        s_data.time = time.current;
        s_data.temporality = Temporality::Delta;
        s_data.is_monotonic = self.monotonic;

        let Some(source_values) = &self.source_values else {
            return (0, None);
        };
        let Ok(mut source_values) = source_values.lock() else {
            return (0, None);
        };

        self.value_map
            .drain_and_reset(&mut s_data.data_points, |attributes, observed| {
                SumDataPoint {
                    attributes,
                    value: observed.delta(),
                    exemplars: vec![],
                }
            });

        source_values.start_next_collection();

        (s_data.data_points.len(), new_agg.map(Into::into))
    }

    pub(crate) fn cumulative(
        &self,
        dest: Option<&mut MetricData<T>>,
    ) -> (usize, Option<MetricData<T>>) {
        let time = self.init_time.cumulative();

        let s_data = dest.and_then(|d| {
            if let MetricData::Sum(sum) = d {
                Some(sum)
            } else {
                None
            }
        });
        let mut new_agg = if s_data.is_none() {
            Some(data::Sum {
                data_points: vec![],
                start_time: time.start,
                time: time.current,
                temporality: Temporality::Cumulative,
                is_monotonic: self.monotonic,
            })
        } else {
            None
        };
        let s_data = s_data.unwrap_or_else(|| new_agg.as_mut().expect("present if s_data is none"));
        s_data.start_time = time.start;
        s_data.time = time.current;
        s_data.temporality = Temporality::Cumulative;
        s_data.is_monotonic = self.monotonic;

        // Use drain_and_reset to remove stale attributes (not observed in current callback)
        // For cumulative, report absolute values (no delta calculation needed)
        self.value_map
            .drain_and_reset(&mut s_data.data_points, |attributes, aggr| SumDataPoint {
                attributes,
                value: aggr.sum.get_value(),
                exemplars: vec![],
            });

        (s_data.data_points.len(), new_agg.map(Into::into))
    }
}

impl<T, S> Measure<T> for PrecomputedSum<T, S>
where
    T: Number,
    S: AttributeBuildHasher,
{
    fn call(&self, measurement: T, attrs: &[KeyValue]) {
        // Ignore NaN and infinity: a cached NaN source value poisons the delta
        // computed against the *next* valid measurement too
        // (`valid_val - NaN == NaN`), so a single bad value corrupts two cycles.
        if !measurement.into_float().is_finite() {
            return;
        }
        let source_values = self.source_values.as_deref();
        let Some(observation) = to_observation(source_values, attrs, measurement) else {
            return;
        };
        self.filter.apply(attrs, |filtered| {
            self.value_map.measure(observation, filtered);
        })
    }

    #[cfg(feature = "experimental_metrics_bound_instruments")]
    fn bind(&self, attrs: &[KeyValue]) -> Box<dyn BoundMeasure<T>> {
        let mut bound_attrs = Vec::new();
        self.filter.apply(attrs, |filtered| {
            bound_attrs = filtered.to_vec();
        });
        match self.value_map.bind(&bound_attrs) {
            Some(tracker) => Box::new(BoundPrecomputedSumHandle {
                tracker,
                source: attrs.to_vec(),
                source_values: self.source_values.clone(),
            }),
            None => Box::new(NoopBoundMeasure::new()),
        }
    }
}

impl<T, S> ComputeAggregation for PrecomputedSum<T, S>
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
mod nan_guard_tests {
    use super::*;
    use crate::metrics::data::{AggregatedMetrics, MetricData};
    use std::sync::Arc;

    #[test]
    fn nan_and_infinity_are_ignored() {
        let pre_sum = PrecomputedSum::<f64>::new(
            Temporality::Cumulative,
            AttributeSetFilter::new(None),
            true,
            2000,
            Arc::new(RandomState::new),
        );
        Measure::call(&pre_sum, 1.0, &[]);
        Measure::call(&pre_sum, f64::NAN, &[]);
        Measure::call(&pre_sum, f64::INFINITY, &[]);
        Measure::call(&pre_sum, f64::NEG_INFINITY, &[]);

        let (count, dp) = ComputeAggregation::call(&pre_sum, None);
        let dp = dp.unwrap();
        let AggregatedMetrics::F64(MetricData::Sum(dp)) = dp else {
            unreachable!()
        };
        assert_eq!(count, 1);
        assert_eq!(dp.data_points[0].value, 1.0);
    }

    #[test]
    fn nan_in_delta_temporality_leaves_baseline_cleared() {
        // Under Delta temporality, dropping a NaN measurement leaves the source
        // unobserved for that collection cycle, so its value is not carried into
        // the next one. Consequently, a subsequent valid observation calculates
        // delta against 0 rather than the previous valid value (100),
        // re-counting the earlier observation.
        //
        // This mirrors the behavior of missing/skipped observations in async instruments
        // today. Baseline recovery across unobserved cycles without unbounded memory
        // growth (stale-attribute eviction) is tracked separately.
        let pre_sum = PrecomputedSum::<f64>::new(
            Temporality::Delta,
            AttributeSetFilter::new(None),
            true,
            2000,
            Arc::new(RandomState::new),
        );

        // 1. Initial valid measurement: 100.0
        Measure::call(&pre_sum, 100.0, &[]);
        let (count, dp) = ComputeAggregation::call(&pre_sum, None);
        let dp = dp.unwrap();
        let AggregatedMetrics::F64(MetricData::Sum(dp)) = dp else {
            unreachable!()
        };
        assert_eq!(count, 1);
        assert_eq!(dp.data_points[0].value, 100.0);

        // 2. Bad measurement: NaN (dropped by the guard)
        Measure::call(&pre_sum, f64::NAN, &[]);
        let (count, dp) = ComputeAggregation::call(&pre_sum, None);
        // Since NaN was ignored, no points were updated; collection returns count 0
        assert_eq!(count, 0);
        let dp = dp.unwrap();
        let AggregatedMetrics::F64(MetricData::Sum(dp)) = dp else {
            unreachable!()
        };
        assert!(dp.data_points.is_empty());

        // 3. Next valid measurement: 110.0
        Measure::call(&pre_sum, 110.0, &[]);
        let (count, dp) = ComputeAggregation::call(&pre_sum, None);
        let dp = dp.unwrap();
        let AggregatedMetrics::F64(MetricData::Sum(dp)) = dp else {
            unreachable!()
        };
        assert_eq!(count, 1);
        // Document current behavior: baseline was cleared when cycle 2 had no observation,
        // so delta is 110.0 - 0.0 = 110.0 rather than 110.0 - 100.0 = 10.0.
        assert_eq!(dp.data_points[0].value, 110.0);
    }
}

#[cfg(all(test, feature = "experimental_metrics_bound_instruments"))]
mod tests {
    use super::*;
    use crate::metrics::data::{AggregatedMetrics, MetricData, Sum};
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    fn extract_sum(agg: AggregatedMetrics) -> Sum<u64> {
        match agg {
            AggregatedMetrics::U64(MetricData::Sum(s)) => s,
            _ => panic!("expected u64 Sum"),
        }
    }

    /// PrecomputedSum is used by ObservableCounter / ObservableUpDownCounter, which
    /// do not expose `bind()` to user code. The `Measure::bind` impl exists so the
    /// trait is uniform across all aggregators (and future Observable bind()
    /// extensions are mechanical). This test exercises the impl directly so the
    /// otherwise-unreachable code path stays honest.
    #[test]
    fn bind_writes_through_bound_handle() {
        let pre_sum = PrecomputedSum::<u64>::new(
            Temporality::Cumulative,
            AttributeSetFilter::new(None),
            true,
            100,
            Arc::new(RandomState::new),
        );
        let attrs = [KeyValue::new("k", "v")];
        let bound = Measure::bind(&pre_sum, &attrs);

        bound.call(99);

        let (count, agg) = ComputeAggregation::call(&pre_sum, None);
        assert_eq!(count, 1);
        let sum = extract_sum(agg.expect("aggregation produced"));
        assert_eq!(sum.data_points.len(), 1);
        assert_eq!(sum.data_points[0].value, 99);
        assert_eq!(sum.data_points[0].attributes, attrs.to_vec());
    }

    #[test]
    fn bound_handle_drop_decrements_bound_count() {
        let pre_sum = PrecomputedSum::<u64>::new(
            Temporality::Delta,
            AttributeSetFilter::new(None),
            true,
            100,
            Arc::new(RandomState::new),
        );
        let attrs = [KeyValue::new("k", "v")];
        let bound = Measure::bind(&pre_sum, &attrs);
        bound.call(5);

        let trackers = pre_sum.value_map.trackers.read().unwrap();
        let entry = trackers
            .values()
            .next()
            .expect("entry should exist after bind+call");
        assert_eq!(entry.bound_count.load(Ordering::Relaxed), 1);
        drop(trackers);

        drop(bound);

        let trackers = pre_sum.value_map.trackers.read().unwrap();
        let entry = trackers
            .values()
            .next()
            .expect("entry should still exist post-drop");
        assert_eq!(entry.bound_count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn bound_nan_and_infinity_are_ignored() {
        let pre_sum = PrecomputedSum::<f64>::new(
            Temporality::Cumulative,
            AttributeSetFilter::new(None),
            true,
            2000,
            Arc::new(RandomState::new),
        );
        let attrs = [KeyValue::new("k", "v")];
        let bound = Measure::bind(&pre_sum, &attrs);

        bound.call(1.0);
        bound.call(f64::NAN);
        bound.call(f64::INFINITY);
        bound.call(f64::NEG_INFINITY);

        let (count, dp) = ComputeAggregation::call(&pre_sum, None);
        let dp = dp.unwrap();
        let AggregatedMetrics::F64(MetricData::Sum(dp)) = dp else {
            unreachable!()
        };
        assert_eq!(count, 1);
        assert_eq!(dp.data_points[0].value, 1.0);
        assert_eq!(dp.data_points[0].attributes, attrs.to_vec());
    }
}
