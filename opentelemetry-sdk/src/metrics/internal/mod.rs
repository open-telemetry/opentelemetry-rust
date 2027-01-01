mod aggregate;
mod exponential_histogram;
mod histogram;
mod last_value;
mod precomputed_sum;
mod sum;

use core::fmt;
#[cfg(not(target_has_atomic = "64"))]
use portable_atomic::{AtomicI64, AtomicU64};
use std::collections::{hash_map::RandomState, HashMap, HashSet};
use std::hash::BuildHasher;
use std::ops::{Add, AddAssign, Sub};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(target_has_atomic = "64")]
use std::sync::atomic::{AtomicI64, AtomicU64};
use std::sync::{Arc, OnceLock, RwLock};

pub(crate) use aggregate::{AggregateBuilder, AggregateFns, ComputeAggregation, Filter, Measure};
#[cfg(feature = "experimental_metrics_bound_instruments")]
pub(crate) use aggregate::{BoundMeasure, NoopBoundMeasure};
pub(crate) use exponential_histogram::{EXPO_MAX_SCALE, EXPO_MIN_SCALE};
#[cfg(feature = "experimental_metrics_bound_instruments")]
use opentelemetry::otel_debug;
use opentelemetry::{otel_warn, KeyValue};

use super::data::{AggregatedMetrics, MetricData};
use super::error::MetricResult;
use super::pipeline::{AggregateFactory, AggregateParams};

// TODO Replace it with LazyLock once it is stable
pub(crate) static STREAM_OVERFLOW_ATTRIBUTES: OnceLock<Box<[KeyValue]>> = OnceLock::new();

#[inline]
fn stream_overflow_attributes() -> &'static [KeyValue] {
    STREAM_OVERFLOW_ATTRIBUTES
        .get_or_init(|| Box::new([KeyValue::new("otel.metric.overflow", true)]))
}

pub(crate) trait Aggregator {
    /// A static configuration that is needed in order to initialize aggregator.
    /// E.g. bucket_size at creation time .
    type InitConfig;

    /// Some aggregators can do some computations before updating aggregator.
    /// This helps to reduce contention for aggregators because it makes
    /// [`Aggregator::update`] as short as possible.
    type PreComputedValue;

    /// Called everytime a new attribute-set is stored.
    fn create(init: &Self::InitConfig) -> Self;

    /// Called for each measurement.
    fn update(&self, value: Self::PreComputedValue);

    /// Return current value and reset this instance
    fn clone_and_reset(&self, init: &Self::InitConfig) -> Self;
}

/// Wraps an aggregator with status tracking for delta collection and bound instruments.
///
/// `has_been_updated` tracks whether the aggregator received measurements since the last
/// collection cycle. This enables in-place delta collection: only updated entries are exported,
/// and stale unbound entries are evicted to prevent unbounded memory growth.
///
/// `bound_count` tracks how many bound instrument handles reference this entry. Entries with
/// bound_count > 0 are never evicted from the map, even if they had no updates in a cycle
/// (they simply produce no export). This ensures bound handles always point to a live tracker.
pub(crate) struct TrackerEntry<A: Aggregator> {
    pub(crate) aggregator: A,
    pub(crate) has_been_updated: AtomicBool,
    pub(crate) bound_count: AtomicUsize,
}

impl<A: Aggregator> TrackerEntry<A> {
    fn new(config: &A::InitConfig) -> Self {
        TrackerEntry {
            aggregator: A::create(config),
            has_been_updated: AtomicBool::new(false),
            bound_count: AtomicUsize::new(0),
        }
    }
}

/// A [`BuildHasher`] usable for hashing attribute sets in [`ValueMap`].
pub(crate) trait AttributeBuildHasher: BuildHasher + Send + Sync + 'static {}

impl<S> AttributeBuildHasher for S where S: BuildHasher + Send + Sync + 'static {}

/// A shared, thread-safe factory producing values of `T`.
///
/// [`ValueMap`] uses one to create a new [`BuildHasher`] for each attribute
/// map, so that randomly seeded hashers get a distinct seed per map.
pub(crate) type SharedFactory<T> = Arc<dyn Fn() -> T + Send + Sync>;

/// Map from attribute sets to their aggregator tracker entries.
type TrackerMap<A, S> = HashMap<Box<[KeyValue]>, Arc<TrackerEntry<A>>, S>;

/// The storage for sums.
///
/// This structure is parametrized by an `Operation` that indicates how
/// updates to the underlying value trackers should be performed, and by the
/// [`BuildHasher`] used to hash attribute sets when looking up trackers.
pub(crate) struct ValueMap<A, S = RandomState>
where
    A: Aggregator,
{
    /// Trackers store the values associated with different attribute sets.
    trackers: RwLock<TrackerMap<A, S>>,

    /// Number of different attribute set stored in the `trackers` map.
    count: AtomicUsize,
    /// Tracker for values with no attributes attached.
    no_attribute_tracker: Arc<TrackerEntry<A>>,
    /// Configuration for an Aggregator
    config: A::InitConfig,
    cardinality_limit: usize,
    /// Creates the hasher for each new `trackers` map.
    make_hasher: SharedFactory<S>,
}

impl<A, S> ValueMap<A, S>
where
    A: Aggregator,
    S: BuildHasher,
{
    pub(crate) fn config(&self) -> &A::InitConfig {
        &self.config
    }

    fn new(config: A::InitConfig, cardinality_limit: usize, make_hasher: SharedFactory<S>) -> Self {
        ValueMap {
            trackers: RwLock::new(HashMap::with_capacity_and_hasher(
                1 + cardinality_limit,
                make_hasher(),
            )),
            no_attribute_tracker: Arc::new(TrackerEntry::new(&config)),
            count: AtomicUsize::new(0),
            config,
            cardinality_limit,
            make_hasher,
        }
    }

    /// Checks whether aggregator has hit cardinality limit for metric streams
    fn is_under_cardinality_limit(&self) -> bool {
        self.count.load(Ordering::SeqCst) < self.cardinality_limit
    }

    fn measure(&self, value: A::PreComputedValue, attributes: &[KeyValue]) {
        if attributes.is_empty() {
            self.no_attribute_tracker.aggregator.update(value);
            self.no_attribute_tracker
                .has_been_updated
                .store(true, Ordering::Release);
            return;
        }

        let Ok(trackers) = self.trackers.read() else {
            return;
        };

        // Try to retrieve and update the tracker with the attributes in the provided order first
        if let Some(tracker) = trackers.get(attributes) {
            tracker.aggregator.update(value);
            tracker.has_been_updated.store(true, Ordering::Release);
            return;
        }

        // Try to retrieve and update the tracker with the attributes sorted.
        let sorted_attrs = sort_and_dedup(attributes);
        if let Some(tracker) = trackers.get(sorted_attrs.as_slice()) {
            tracker.aggregator.update(value);
            tracker.has_been_updated.store(true, Ordering::Release);
            return;
        }

        // Once the cardinality limit and overflow bucket exist, update the
        // overflow bucket while retaining the read lock. The bucket cannot be
        // removed while this guard is held, so no write lock is needed.
        if !self.is_under_cardinality_limit() {
            if let Some(overflow) = trackers.get(stream_overflow_attributes()) {
                overflow.aggregator.update(value);
                overflow.has_been_updated.store(true, Ordering::Release);
                return;
            }
        }

        // Give up the read lock before acquiring the write lock.
        drop(trackers);

        let Ok(mut trackers) = self.trackers.write() else {
            return;
        };

        // Recheck both the provided and sorted orders after acquiring the write lock
        // in case another thread has pushed an update in the meantime.
        if let Some(tracker) = trackers.get(attributes) {
            tracker.aggregator.update(value);
            tracker.has_been_updated.store(true, Ordering::Release);
        } else if let Some(tracker) = trackers.get(sorted_attrs.as_slice()) {
            tracker.aggregator.update(value);
            tracker.has_been_updated.store(true, Ordering::Release);
        } else if self.is_under_cardinality_limit() {
            let new_tracker = Arc::new(TrackerEntry::<A>::new(&self.config));
            new_tracker.aggregator.update(value);
            new_tracker.has_been_updated.store(true, Ordering::Release);

            // Insert tracker with the attributes in the sorted order, and in the provided
            // order when that differs
            if !is_sorted_and_deduped(attributes) {
                trackers.insert(Box::from(attributes), new_tracker.clone());
            }
            trackers.insert(sorted_attrs.into_boxed_slice(), new_tracker);

            self.count.fetch_add(1, Ordering::SeqCst);
        } else if let Some(overflow_value) = trackers.get(stream_overflow_attributes()) {
            overflow_value.aggregator.update(value);
            overflow_value
                .has_been_updated
                .store(true, Ordering::Release);
        } else {
            let new_tracker = TrackerEntry::<A>::new(&self.config);
            new_tracker.aggregator.update(value);
            new_tracker.has_been_updated.store(true, Ordering::Release);
            trackers.insert(
                Box::from(stream_overflow_attributes()),
                Arc::new(new_tracker),
            );
        }
    }

    /// Resolves attributes and returns a cached Arc<TrackerEntry> for bound instruments.
    /// The caller can then call `tracker.aggregator.update()` directly, bypassing the
    /// full lookup path on subsequent measurements.
    ///
    /// When the cardinality limit has been reached, the returned tracker is the
    /// overflow tracker (the same one unbound `measure()` calls write to at
    /// overflow), preserving the bind() perf contract — every subsequent
    /// `bound.add()` call is a direct write, regardless of cardinality state.
    /// The handle remains permanently bound to overflow for its lifetime;
    /// to recover after space frees up, drop and re-bind.
    ///
    /// Returns `None` only if the trackers RwLock is poisoned, in which case
    /// the caller should produce a noop bound handle so measurements are
    /// silently dropped rather than panicking on the user's hot path.
    #[cfg(feature = "experimental_metrics_bound_instruments")]
    fn bind(&self, attributes: &[KeyValue]) -> Option<Arc<TrackerEntry<A>>> {
        if attributes.is_empty() {
            self.no_attribute_tracker
                .bound_count
                .fetch_add(1, Ordering::Relaxed);
            return Some(Arc::clone(&self.no_attribute_tracker));
        }

        let sorted_attrs = sort_and_dedup(attributes);
        self.bind_attrs(attributes, sorted_attrs)
    }

    #[cfg(feature = "experimental_metrics_bound_instruments")]
    fn bind_attrs(
        &self,
        original: &[KeyValue],
        sorted_attrs: Vec<KeyValue>,
    ) -> Option<Arc<TrackerEntry<A>>> {
        // Fast path: read lock lookup using the canonical (sorted) key.
        if let Ok(trackers) = self.trackers.read() {
            if let Some(tracker) = trackers.get(sorted_attrs.as_slice()) {
                tracker.bound_count.fetch_add(1, Ordering::Relaxed);
                return Some(Arc::clone(tracker));
            }
        }

        // Slow path: write lock, insert if missing.
        let Ok(mut trackers) = self.trackers.write() else {
            // Lock poisoned — caller will produce a noop bound handle.
            return None;
        };

        // Recheck after acquiring write lock.
        if let Some(tracker) = trackers.get(sorted_attrs.as_slice()) {
            tracker.bound_count.fetch_add(1, Ordering::Relaxed);
            return Some(Arc::clone(tracker));
        }

        if self.is_under_cardinality_limit() {
            let new_tracker = Arc::new(TrackerEntry::<A>::new(&self.config));
            new_tracker.bound_count.fetch_add(1, Ordering::Relaxed);
            // Insert with both the original and sorted orderings so subsequent
            // unbound measure() calls hit the fast path regardless of attr order.
            // Mirrors `measure()`'s insert pattern.
            if !is_sorted_and_deduped(original) {
                trackers.insert(Box::from(original), new_tracker.clone());
            }
            trackers.insert(sorted_attrs.into_boxed_slice(), new_tracker.clone());
            self.count.fetch_add(1, Ordering::SeqCst);
            Some(new_tracker)
        } else {
            // Over cardinality limit — bind directly to the overflow tracker so
            // the bound handle keeps its perf contract (no per-call lookup) and
            // its writes land predictably in the overflow bucket. This matches
            // the spec SHOULD that the SDK pre-resolve aggregator state at bind
            // time, and the spec MUST that bound recordings behave identically
            // to unbound recordings (which themselves route to overflow once
            // cardinality is exhausted). See open-telemetry/opentelemetry-specification#5050.
            //
            // The overflow tracker is created lazily here if it doesn't exist
            // yet — mirrors the lazy creation in `measure()` (line above where
            // overflow is inserted on first overflowing measurement).
            let overflow_tracker = trackers
                .entry(Box::from(stream_overflow_attributes()))
                .or_insert_with(|| Arc::new(TrackerEntry::<A>::new(&self.config)))
                .clone();
            overflow_tracker.bound_count.fetch_add(1, Ordering::Relaxed);
            otel_debug!(
                name: "BoundInstrument.CardinalityOverflow",
                message = "bind() called at cardinality limit, attributing to overflow bucket"
            );
            Some(overflow_tracker)
        }
    }

    /// Iterate through all attribute sets and populate `DataPoints` in readonly mode.
    /// This is used for synchronous instruments (Counter, Histogram, etc.) in Cumulative temporality mode,
    /// where attribute sets persist across collection cycles and [`ValueMap`] is not cleared.
    pub(crate) fn collect_readonly<Res, MapFn>(&self, dest: &mut Vec<Res>, mut map_fn: MapFn)
    where
        MapFn: FnMut(Vec<KeyValue>, &A) -> Res,
    {
        prepare_data(dest, self.count.load(Ordering::SeqCst));
        if self
            .no_attribute_tracker
            .has_been_updated
            .load(Ordering::Acquire)
        {
            dest.push(map_fn(vec![], &self.no_attribute_tracker.aggregator));
        }

        let Ok(trackers) = self.trackers.read() else {
            return;
        };

        for (attrs, tracker) in trackers
            .iter()
            .filter(|(attrs, _)| is_sorted_and_deduped(attrs))
        {
            dest.push(map_fn(attrs.to_vec(), &tracker.aggregator));
        }
    }

    /// Iterate through all attribute sets in-place, populate `DataPoints` and reset.
    /// Only entries updated since the last collection (tracked via `has_been_updated`)
    /// are exported. Stale unbound entries are evicted to prevent unbounded memory growth.
    /// Bound entries (bound_count > 0) are never evicted — they persist until explicitly
    /// unbound, but produce no export when they have no updates.
    ///
    /// Used for synchronous instruments (Counter, Histogram, etc.) in Delta temporality mode.
    pub(crate) fn collect_and_reset<Res, MapFn>(&self, dest: &mut Vec<Res>, mut map_fn: MapFn)
    where
        MapFn: FnMut(Vec<KeyValue>, &A) -> Res,
    {
        prepare_data(dest, self.count.load(Ordering::SeqCst));
        if self
            .no_attribute_tracker
            .has_been_updated
            .swap(false, Ordering::AcqRel)
        {
            dest.push(map_fn(vec![], &self.no_attribute_tracker.aggregator));
        }

        let overflow_attrs = stream_overflow_attributes();
        let mut stale_entries: Vec<Arc<TrackerEntry<A>>> = Vec::new();

        {
            let Ok(trackers) = self.trackers.read() else {
                return;
            };

            for (attrs, tracker) in trackers
                .iter()
                .filter(|(attrs, _)| is_sorted_and_deduped(attrs))
            {
                if tracker.has_been_updated.swap(false, Ordering::Acquire) {
                    dest.push(map_fn(attrs.to_vec(), &tracker.aggregator));
                } else if &**attrs != overflow_attrs
                    && tracker.bound_count.load(Ordering::Relaxed) == 0
                {
                    // Stale and not bound — candidate for eviction
                    stale_entries.push(Arc::clone(tracker));
                }
            }
            // Read lock released here
        }

        if !stale_entries.is_empty() {
            if let Ok(mut trackers) = self.trackers.write() {
                // Re-check under write lock to avoid TOCTOU race: a measure() or bind() call
                // between dropping the read lock and acquiring the write lock could have
                // updated an entry or bound a handle to one we marked as stale.
                stale_entries.retain(|entry| {
                    !entry.has_been_updated.load(Ordering::Acquire)
                        && entry.bound_count.load(Ordering::Acquire) == 0
                });

                if !stale_entries.is_empty() {
                    let stale_pointers: HashSet<*const TrackerEntry<A>> =
                        stale_entries.iter().map(Arc::as_ptr).collect();
                    trackers.retain(|_, tracker| !stale_pointers.contains(&Arc::as_ptr(tracker)));
                    self.count.fetch_sub(stale_entries.len(), Ordering::SeqCst);
                }
            }
        }
    }

    /// Iterate through all attribute sets, populate `DataPoints` and reset by draining the map.
    /// This is used for asynchronous instruments (Observable/PrecomputedSum) in both Delta and
    /// Cumulative temporality modes, where map clearing is needed for staleness detection.
    pub(crate) fn drain_and_reset<Res, MapFn>(&self, dest: &mut Vec<Res>, mut map_fn: MapFn)
    where
        MapFn: FnMut(Vec<KeyValue>, A) -> Res,
    {
        prepare_data(dest, self.count.load(Ordering::SeqCst));
        if self
            .no_attribute_tracker
            .has_been_updated
            .swap(false, Ordering::AcqRel)
        {
            dest.push(map_fn(
                vec![],
                self.no_attribute_tracker
                    .aggregator
                    .clone_and_reset(&self.config),
            ));
        }

        let empty = HashMap::with_hasher((self.make_hasher)());
        let old_trackers = {
            let Ok(mut trackers) = self.trackers.write() else {
                otel_warn!(name: "MeterProvider.InternalError", message = "Metric collection failed. Report this issue in OpenTelemetry repo.", details ="ValueMap trackers lock poisoned");
                return;
            };
            self.count.store(0, Ordering::SeqCst);
            std::mem::replace(&mut *trackers, empty)
            // Write lock released here
        };

        for (attrs, tracker) in old_trackers
            .into_iter()
            .filter(|(attrs, _)| is_sorted_and_deduped(attrs))
        {
            dest.push(map_fn(
                attrs.into_vec(),
                tracker.aggregator.clone_and_reset(&self.config),
            ));
        }
    }
}

/// Clear and allocate exactly required amount of space for all attribute-sets
fn prepare_data<T>(data: &mut Vec<T>, list_len: usize) {
    data.clear();
    let total_len = list_len + 2; // to account for no_attributes case + overflow state
    if total_len > data.capacity() {
        data.reserve_exact(total_len - data.capacity());
    }
}

/// True for exactly one key of each tracker: its sorted, deduplicated attributes.
/// Use this, not `==`, to decide whether to also store the caller's order: `NaN != NaN`.
fn is_sorted_and_deduped(attributes: &[KeyValue]) -> bool {
    attributes.windows(2).all(|pair| pair[0].key < pair[1].key)
}

fn sort_and_dedup(attributes: &[KeyValue]) -> Vec<KeyValue> {
    // Use newly allocated vec here as incoming attributes are immutable so
    // cannot sort/de-dup in-place. TODO: This allocation can be avoided by
    // leveraging a ThreadLocal vec.
    let mut sorted = attributes.to_vec();
    sorted.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    sorted.dedup_by(|a, b| a.key == b.key);
    sorted
}

/// Marks a type that can have a value added and retrieved atomically. Required since
/// different types have different backing atomic mechanisms
pub(crate) trait AtomicTracker<T>: Sync + Send + 'static {
    fn store(&self, _value: T);
    fn add(&self, _value: T);
    fn get_value(&self) -> T;
    fn get_and_reset_value(&self) -> T;
}

/// Marks a type that can have an atomic tracker generated for it
pub(crate) trait AtomicallyUpdate<T> {
    type AtomicTracker: AtomicTracker<T>;
    fn new_atomic_tracker(init: T) -> Self::AtomicTracker;
}

pub(crate) trait AggregatedMetricsAccess: Sized {
    /// This function is used in tests.
    #[allow(unused)]
    fn extract_metrics_data_ref(data: &AggregatedMetrics) -> Option<&MetricData<Self>>;
    fn extract_metrics_data_mut(data: &mut AggregatedMetrics) -> Option<&mut MetricData<Self>>;
    fn make_aggregated_metrics(data: MetricData<Self>) -> AggregatedMetrics;
}

pub(crate) trait Number:
    Add<Output = Self>
    + AddAssign
    + Sub<Output = Self>
    + PartialOrd
    + fmt::Debug
    + Clone
    + Copy
    + PartialEq
    + Default
    + Send
    + Sync
    + 'static
    + AtomicallyUpdate<Self>
    + AggregatedMetricsAccess
{
    fn min() -> Self;
    fn max() -> Self;

    fn into_float(self) -> f64;

    /// Builds aggregate functions for `Self` using the type-erased `factory`.
    fn build_aggregate(
        factory: &dyn AggregateFactory,
        params: AggregateParams<'_>,
    ) -> MetricResult<Option<AggregateFns<Self>>>;
}

impl Number for i64 {
    fn build_aggregate(
        factory: &dyn AggregateFactory,
        params: AggregateParams<'_>,
    ) -> MetricResult<Option<AggregateFns<Self>>> {
        factory.build_i64(params)
    }

    fn min() -> Self {
        i64::MIN
    }

    fn max() -> Self {
        i64::MAX
    }

    fn into_float(self) -> f64 {
        // May have precision loss at high values
        self as f64
    }
}
impl Number for u64 {
    fn build_aggregate(
        factory: &dyn AggregateFactory,
        params: AggregateParams<'_>,
    ) -> MetricResult<Option<AggregateFns<Self>>> {
        factory.build_u64(params)
    }

    fn min() -> Self {
        u64::MIN
    }

    fn max() -> Self {
        u64::MAX
    }

    fn into_float(self) -> f64 {
        // May have precision loss at high values
        self as f64
    }
}
impl Number for f64 {
    fn build_aggregate(
        factory: &dyn AggregateFactory,
        params: AggregateParams<'_>,
    ) -> MetricResult<Option<AggregateFns<Self>>> {
        factory.build_f64(params)
    }

    fn min() -> Self {
        f64::MIN
    }

    fn max() -> Self {
        f64::MAX
    }

    fn into_float(self) -> f64 {
        self
    }
}

impl AggregatedMetricsAccess for i64 {
    fn make_aggregated_metrics(data: MetricData<i64>) -> AggregatedMetrics {
        AggregatedMetrics::I64(data)
    }

    fn extract_metrics_data_ref(data: &AggregatedMetrics) -> Option<&MetricData<i64>> {
        if let AggregatedMetrics::I64(data) = data {
            Some(data)
        } else {
            None
        }
    }

    fn extract_metrics_data_mut(data: &mut AggregatedMetrics) -> Option<&mut MetricData<i64>> {
        if let AggregatedMetrics::I64(data) = data {
            Some(data)
        } else {
            None
        }
    }
}

impl AggregatedMetricsAccess for u64 {
    fn make_aggregated_metrics(data: MetricData<u64>) -> AggregatedMetrics {
        AggregatedMetrics::U64(data)
    }

    fn extract_metrics_data_ref(data: &AggregatedMetrics) -> Option<&MetricData<u64>> {
        if let AggregatedMetrics::U64(data) = data {
            Some(data)
        } else {
            None
        }
    }

    fn extract_metrics_data_mut(data: &mut AggregatedMetrics) -> Option<&mut MetricData<u64>> {
        if let AggregatedMetrics::U64(data) = data {
            Some(data)
        } else {
            None
        }
    }
}

impl AggregatedMetricsAccess for f64 {
    fn make_aggregated_metrics(data: MetricData<f64>) -> AggregatedMetrics {
        AggregatedMetrics::F64(data)
    }

    fn extract_metrics_data_ref(data: &AggregatedMetrics) -> Option<&MetricData<f64>> {
        if let AggregatedMetrics::F64(data) = data {
            Some(data)
        } else {
            None
        }
    }

    fn extract_metrics_data_mut(data: &mut AggregatedMetrics) -> Option<&mut MetricData<f64>> {
        if let AggregatedMetrics::F64(data) = data {
            Some(data)
        } else {
            None
        }
    }
}

impl AtomicTracker<u64> for AtomicU64 {
    fn store(&self, value: u64) {
        self.store(value, Ordering::Relaxed);
    }

    fn add(&self, value: u64) {
        self.fetch_add(value, Ordering::Relaxed);
    }

    fn get_value(&self) -> u64 {
        self.load(Ordering::Relaxed)
    }

    fn get_and_reset_value(&self) -> u64 {
        self.swap(0, Ordering::Relaxed)
    }
}

impl AtomicallyUpdate<u64> for u64 {
    type AtomicTracker = AtomicU64;

    fn new_atomic_tracker(init: u64) -> Self::AtomicTracker {
        AtomicU64::new(init)
    }
}

impl AtomicTracker<i64> for AtomicI64 {
    fn store(&self, value: i64) {
        self.store(value, Ordering::Relaxed);
    }

    fn add(&self, value: i64) {
        self.fetch_add(value, Ordering::Relaxed);
    }

    fn get_value(&self) -> i64 {
        self.load(Ordering::Relaxed)
    }

    fn get_and_reset_value(&self) -> i64 {
        self.swap(0, Ordering::Relaxed)
    }
}

impl AtomicallyUpdate<i64> for i64 {
    type AtomicTracker = AtomicI64;

    fn new_atomic_tracker(init: i64) -> Self::AtomicTracker {
        AtomicI64::new(init)
    }
}

pub(crate) struct F64AtomicTracker {
    inner: AtomicU64, // Floating points don't have true atomics, so we need to use the their binary representation to perform atomic operations
}

impl F64AtomicTracker {
    fn new(init: f64) -> Self {
        let value_as_u64 = init.to_bits();
        F64AtomicTracker {
            inner: AtomicU64::new(value_as_u64),
        }
    }
}

impl AtomicTracker<f64> for F64AtomicTracker {
    fn store(&self, value: f64) {
        let value_as_u64 = value.to_bits();
        self.inner.store(value_as_u64, Ordering::Relaxed);
    }

    fn add(&self, value: f64) {
        let mut current_value_as_u64 = self.inner.load(Ordering::Relaxed);

        loop {
            let current_value = f64::from_bits(current_value_as_u64);
            let new_value = current_value + value;
            let new_value_as_u64 = new_value.to_bits();
            match self.inner.compare_exchange(
                current_value_as_u64,
                new_value_as_u64,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                // Succeeded in updating the value
                Ok(_) => return,

                // Some other thread changed the value before this thread could update it.
                // Read the latest value again and try to swap it with the recomputed `new_value_as_u64`.
                Err(v) => current_value_as_u64 = v,
            }
        }
    }

    fn get_value(&self) -> f64 {
        let value_as_u64 = self.inner.load(Ordering::Relaxed);
        f64::from_bits(value_as_u64)
    }

    fn get_and_reset_value(&self) -> f64 {
        let zero_as_u64 = 0.0_f64.to_bits();
        let value = self.inner.swap(zero_as_u64, Ordering::Relaxed);
        f64::from_bits(value)
    }
}

impl AtomicallyUpdate<f64> for f64 {
    type AtomicTracker = F64AtomicTracker;

    fn new_atomic_tracker(init: f64) -> Self::AtomicTracker {
        F64AtomicTracker::new(init)
    }
}

#[cfg(test)]
mod tests {
    use crate::metrics::internal::last_value::Assign;

    use super::*;

    // Test helpers that return boxed trait objects to avoid method shadowing
    // from portable-atomic's inherent methods
    fn new_u64_tracker(init: u64) -> Box<dyn AtomicTracker<u64>> {
        Box::new(u64::new_atomic_tracker(init))
    }

    fn new_i64_tracker(init: i64) -> Box<dyn AtomicTracker<i64>> {
        Box::new(i64::new_atomic_tracker(init))
    }

    #[test]
    fn can_store_u64_atomic_value() {
        let atomic = new_u64_tracker(0);

        let value = atomic.get_value();
        assert_eq!(value, 0);

        atomic.store(25);
        let value = atomic.get_value();
        assert_eq!(value, 25);
    }

    #[test]
    fn can_add_and_get_u64_atomic_value() {
        let atomic = new_u64_tracker(0);
        atomic.add(15);
        atomic.add(10);

        let value = atomic.get_value();
        assert_eq!(value, 25);
    }

    #[test]
    fn can_reset_u64_atomic_value() {
        let atomic = new_u64_tracker(0);
        atomic.add(15);

        let value = atomic.get_and_reset_value();
        let value2 = atomic.get_value();

        assert_eq!(value, 15, "Incorrect first value");
        assert_eq!(value2, 0, "Incorrect second value");
    }

    #[test]
    fn can_store_i64_atomic_value() {
        let atomic = new_i64_tracker(0);

        let value = atomic.get_value();
        assert_eq!(value, 0);

        atomic.store(-25);
        let value = atomic.get_value();
        assert_eq!(value, -25);

        atomic.store(25);
        let value = atomic.get_value();
        assert_eq!(value, 25);
    }

    #[test]
    fn can_add_and_get_i64_atomic_value() {
        let atomic = new_i64_tracker(0);
        atomic.add(15);
        atomic.add(-10);

        let value = atomic.get_value();
        assert_eq!(value, 5);
    }

    #[test]
    fn can_reset_i64_atomic_value() {
        let atomic = new_i64_tracker(0);
        atomic.add(15);

        let value = atomic.get_and_reset_value();
        let value2 = atomic.get_value();

        assert_eq!(value, 15, "Incorrect first value");
        assert_eq!(value2, 0, "Incorrect second value");
    }

    #[test]
    fn can_store_f64_atomic_value() {
        let atomic = f64::new_atomic_tracker(0.0);
        let atomic_tracker = &atomic as &dyn AtomicTracker<f64>;

        let value = atomic.get_value();
        assert_eq!(value, 0.0);

        atomic_tracker.store(-15.5);
        let value = atomic.get_value();
        assert!(f64::abs(-15.5 - value) < 0.0001);

        atomic_tracker.store(25.7);
        let value = atomic.get_value();
        assert!(f64::abs(25.7 - value) < 0.0001);
    }

    #[test]
    fn can_add_and_get_f64_atomic_value() {
        let atomic = f64::new_atomic_tracker(0.0);
        atomic.add(15.3);
        atomic.add(10.4);

        let value = atomic.get_value();

        assert!(f64::abs(25.7 - value) < 0.0001);
    }

    #[test]
    fn can_reset_f64_atomic_value() {
        let atomic = f64::new_atomic_tracker(0.0);
        atomic.add(15.5);

        let value = atomic.get_and_reset_value();
        let value2 = atomic.get_value();

        assert!(f64::abs(15.5 - value) < 0.0001, "Incorrect first value");
        assert!(f64::abs(0.0 - value2) < 0.0001, "Incorrect second value");
    }

    #[test]
    fn stale_entry_evicts_both_unsorted_and_sorted_keys() {
        // ValueMap stores two HashMap keys per attribute set: one for the insertion
        // order and one for the sorted (canonical) order, both pointing to the same
        // Arc<TrackerEntry>. This test verifies that stale eviction removes *both*
        // keys so no zombie entries remain in the map.
        let value_map = ValueMap::<Assign<i64>>::new((), 10, Arc::new(RandomState::new));

        // Insert with attributes deliberately in non-sorted order.
        // measure() inserts two keys:
        //   - unsorted: [("b", ...), ("a", ...)]
        //   - sorted:   [("a", ...), ("b", ...)]
        // both pointing to the same Arc<TrackerEntry>.
        let attrs = vec![KeyValue::new("b", 1_i64), KeyValue::new("a", 2_i64)];
        value_map.measure(1_i64, attrs.as_slice());

        {
            let trackers = value_map.trackers.read().unwrap();
            assert_eq!(
                trackers.len(),
                2,
                "should have 2 HashMap keys (unsorted + sorted) for one logical attr-set"
            );
        }
        assert_eq!(value_map.count.load(Ordering::SeqCst), 1);

        // First collect: entry was updated, so it is exported and has_been_updated is reset.
        let mut dest: Vec<Vec<KeyValue>> = Vec::new();
        value_map.collect_and_reset(&mut dest, |attrs, _| attrs);
        assert_eq!(dest.len(), 1, "first collect should export the entry");

        // Second collect: entry was not updated since last collect, so it is stale.
        // Both HashMap keys (unsorted + sorted) must be evicted.
        dest.clear();
        value_map.collect_and_reset(&mut dest, |attrs, _| attrs);
        assert_eq!(dest.len(), 0, "stale entry should not be exported");

        {
            let trackers = value_map.trackers.read().unwrap();
            assert_eq!(
                trackers.len(),
                0,
                "both HashMap keys (unsorted + sorted) must be evicted for the stale entry"
            );
        }
        assert_eq!(
            value_map.count.load(Ordering::SeqCst),
            0,
            "count should reach 0 after eviction"
        );
    }

    #[test]
    fn collection_exports_only_sorted_and_deduplicated_attributes() {
        let expected: Vec<Vec<KeyValue>> = (0..20)
            .map(|i| vec![KeyValue::new("a", i), KeyValue::new("b", i)])
            .collect();
        // Many sets, so picking an arbitrary key per tracker cannot pass by luck.
        let new_measured_map = || {
            let value_map = ValueMap::<Assign<i64>>::new((), 100, Arc::new(RandomState::new));
            for i in 0..20 {
                let unsorted_with_duplicates = [
                    KeyValue::new("b", i),
                    KeyValue::new("a", i),
                    KeyValue::new("a", i),
                ];
                value_map.measure(i, &unsorted_with_duplicates);
            }
            value_map
        };

        let mut readonly = Vec::new();
        new_measured_map().collect_readonly(&mut readonly, |attrs, _| attrs);
        let mut reset = Vec::new();
        new_measured_map().collect_and_reset(&mut reset, |attrs, _| attrs);
        let mut drained = Vec::new();
        new_measured_map().drain_and_reset(&mut drained, |attrs, _| attrs);

        for exported in [readonly, reset, drained] {
            assert_eq!(exported.len(), expected.len());
            assert!(
                exported.iter().all(|attrs| expected.contains(attrs)),
                "exported non-canonical attributes: {exported:?}"
            );
        }
    }

    #[test]
    fn nan_attribute_is_exported_once() {
        let new_measured_map = || {
            let value_map = ValueMap::<Assign<i64>>::new((), 100, Arc::new(RandomState::new));
            value_map.measure(1, &[KeyValue::new("k", f64::NAN)]);
            value_map
        };

        let mut readonly = Vec::new();
        new_measured_map().collect_readonly(&mut readonly, |attrs, _| attrs);
        let mut reset = Vec::new();
        new_measured_map().collect_and_reset(&mut reset, |attrs, _| attrs);
        let mut drained = Vec::new();
        new_measured_map().drain_and_reset(&mut drained, |attrs, _| attrs);

        assert_eq!(readonly.len(), 1);
        assert_eq!(reset.len(), 1);
        assert_eq!(drained.len(), 1);
    }

    #[cfg(feature = "experimental_metrics_bound_instruments")]
    #[test]
    fn evicting_unbound_nan_attribute_decrements_count_once() {
        let value_map = ValueMap::<Assign<i64>>::new((), 100, Arc::new(RandomState::new));
        let tracker = value_map
            .bind(&[KeyValue::new("k", f64::NAN)])
            .expect("trackers lock is not poisoned");
        tracker.bound_count.fetch_sub(1, Ordering::Relaxed);

        value_map.collect_and_reset(&mut Vec::new(), |attrs, _| attrs);

        assert_eq!(value_map.count.load(Ordering::SeqCst), 0);
    }

    /// When the trackers `RwLock` is poisoned, `bind()` cannot safely insert or
    /// look up entries, so it returns `None` and the caller (Sum/Histogram/etc.)
    /// hands back a `NoopBoundMeasure`. This is a defensive branch that fires
    /// on degenerate states (a thread panicked while holding the write lock)
    /// and is unreachable through normal traffic. The test induces poisoning
    /// explicitly so the branch keeps coverage.
    #[cfg(feature = "experimental_metrics_bound_instruments")]
    #[test]
    fn bind_returns_none_when_trackers_lock_is_poisoned() {
        let value_map = ValueMap::<Assign<i64>>::new((), 100, Arc::new(RandomState::new));

        // Poison the trackers RwLock by panicking inside a write guard.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = value_map.trackers.write().unwrap();
            panic!("intentional poison");
        }));

        assert!(
            value_map.trackers.is_poisoned(),
            "trackers lock must be poisoned for this test to be meaningful"
        );

        // Empty attrs use the no_attribute_tracker fast path and never touch
        // the poisoned lock — they should still succeed.
        assert!(
            value_map.bind(&[]).is_some(),
            "bind(&[]) must succeed even with poisoned lock; uses no_attribute_tracker"
        );

        // Non-empty attrs go through bind_attrs which needs the trackers lock.
        // The read-lock try succeeds (only writes poison, but read on poisoned
        // can also fail) — fall through to write lock which fails poisoned.
        let result = value_map.bind(&[KeyValue::new("k", 1_i64)]);
        assert!(
            result.is_none(),
            "bind() with non-empty attrs must return None on poisoned lock"
        );
    }

    struct TestSum {
        value: AtomicU64,
    }

    impl Aggregator for TestSum {
        type InitConfig = ();
        type PreComputedValue = u64;

        fn create(_init: &Self::InitConfig) -> Self {
            Self {
                value: AtomicU64::new(0),
            }
        }

        fn update(&self, value: Self::PreComputedValue) {
            self.value.fetch_add(value, Ordering::Relaxed);
        }

        fn clone_and_reset(&self, _init: &Self::InitConfig) -> Self {
            Self {
                value: AtomicU64::new(self.value.swap(0, Ordering::Relaxed)),
            }
        }
    }

    #[test]
    fn concurrent_overflow_measurements_are_accumulated() {
        const NUM_THREADS: u64 = 8;
        const OPS_PER_THREAD: u64 = 200;

        let value_map = Arc::new(ValueMap::<TestSum>::new((), 1, Arc::new(RandomState::new)));
        value_map.measure(1, &[KeyValue::new("series", "first")]);
        value_map.measure(1, &[KeyValue::new("series", "overflow")]);

        let handles: Vec<_> = (0..NUM_THREADS)
            .map(|thread_id| {
                let value_map = Arc::clone(&value_map);
                std::thread::spawn(move || {
                    let attributes = [KeyValue::new("overflow-thread", thread_id as i64)];
                    for _ in 0..OPS_PER_THREAD {
                        value_map.measure(1, &attributes);
                    }
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("overflow thread panicked");
        }

        let trackers = value_map.trackers.read().unwrap();
        let overflow = trackers
            .get(stream_overflow_attributes())
            .expect("overflow tracker should exist");
        assert_eq!(
            overflow.aggregator.value.load(Ordering::Relaxed),
            1 + NUM_THREADS * OPS_PER_THREAD
        );
    }
}
