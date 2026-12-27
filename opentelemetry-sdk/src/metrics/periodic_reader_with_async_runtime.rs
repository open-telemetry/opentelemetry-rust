use std::{
    env, fmt,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use futures_channel::{mpsc, oneshot};
use futures_util::{
    future::{self, Either},
    pin_mut,
    stream::{self, FusedStream},
    StreamExt,
};
use opentelemetry::{otel_debug, otel_error};

use crate::runtime::{to_interval_stream, Runtime};
use crate::{
    error::{OTelSdkError, OTelSdkResult},
    metrics::{exporter::PushMetricExporter, reader::SdkProducer},
    Resource,
};

use super::{
    data::ResourceMetrics, instrument::InstrumentKind, pipeline::Pipeline, reader::MetricReader,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_INTERVAL: Duration = Duration::from_secs(60);

const METRIC_EXPORT_INTERVAL_NAME: &str = "OTEL_METRIC_EXPORT_INTERVAL";
const METRIC_EXPORT_TIMEOUT_NAME: &str = "OTEL_METRIC_EXPORT_TIMEOUT";

/// Configuration options for [PeriodicReader].
///
/// A periodic reader is a [MetricReader] that collects and exports metric data
/// to the exporter at a defined interval.
///
/// By default, the returned [MetricReader] will collect and export data every
/// 60 seconds, and will cancel export attempts that exceed 30 seconds. The
/// export time is not counted towards the interval between attempts.
///
/// The [collect] method of the returned [MetricReader] continues to gather and
/// return metric data to the user. It will not automatically send that data to
/// the exporter outside of the predefined interval.
///
/// [collect]: MetricReader::collect
#[derive(Debug)]
pub struct PeriodicReaderBuilder<E, RT> {
    interval: Duration,
    /// `None` means no timeout.
    timeout: Option<Duration>,
    exporter: E,
    runtime: RT,
}

impl<E, RT> PeriodicReaderBuilder<E, RT>
where
    E: PushMetricExporter,
    RT: Runtime,
{
    fn new(exporter: E, runtime: RT) -> Self {
        let interval = env::var(METRIC_EXPORT_INTERVAL_NAME)
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|millis: &u64| *millis > 0)
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_INTERVAL);
        // Per the spec, a timeout of 0 means no timeout, so no timer is created.
        let timeout = env::var(METRIC_EXPORT_TIMEOUT_NAME)
            .ok()
            .and_then(|v| v.parse().ok())
            .map(|millis: u64| (millis > 0).then(|| Duration::from_millis(millis)))
            .unwrap_or(Some(DEFAULT_TIMEOUT));

        PeriodicReaderBuilder {
            interval,
            timeout,
            exporter,
            runtime,
        }
    }

    /// Configures the intervening time between exports for a [PeriodicReader].
    ///
    /// This option overrides any value set for the `OTEL_METRIC_EXPORT_INTERVAL`
    /// environment variable.
    ///
    /// If this option is not used or `interval` is equal to zero, 60 seconds is
    /// used as the default.
    pub fn with_interval(mut self, interval: Duration) -> Self {
        if !interval.is_zero() {
            self.interval = interval;
        }
        self
    }

    /// Configures the time a [PeriodicReader] waits for an export to complete
    /// before canceling it.
    ///
    /// This option overrides any value set for the `OTEL_METRIC_EXPORT_TIMEOUT`
    /// environment variable.
    ///
    /// If this option is not used or `timeout` is equal to zero, 30 seconds is used
    /// as the default.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        if !timeout.is_zero() {
            self.timeout = Some(timeout);
        }
        self
    }

    /// Create a [PeriodicReader] with the given config.
    pub fn build(self) -> PeriodicReader<E> {
        let PeriodicReaderBuilder {
            interval,
            timeout,
            exporter,
            runtime,
        } = self;
        let (message_sender, message_receiver) = mpsc::channel(256);

        let reader = PeriodicReader {
            exporter: Arc::new(exporter),
            inner: Arc::new(Mutex::new(PeriodicReaderInner {
                message_sender,
                is_shutdown: false,
                sdk_producer: None,
            })),
        };

        // Spawn eagerly so the worker runs on the runtime that is ambient
        // when the reader is built, not whichever one later builds the
        // provider (issue #3601).
        let worker_reader = reader.clone();
        let worker_runtime = runtime.clone();
        runtime.spawn(async move {
            let ticker =
                to_interval_stream(worker_runtime.clone(), interval).map(|_| Message::Export);
            let messages = Box::pin(stream::select(message_receiver, ticker));
            PeriodicReaderWorker {
                reader: worker_reader,
                timeout,
                runtime: worker_runtime,
                rm: ResourceMetrics {
                    resource: Resource::empty(),
                    scope_metrics: Vec::new(),
                },
            }
            .run(messages)
            .await
        });

        otel_debug!(
            name: "PeriodicReader.BuildCompleted",
            message = "Periodic reader built.",
            interval_in_secs = interval.as_secs(),
            temporality = format!("{:?}", reader.exporter.temporality()),
        );

        reader
    }
}

/// A [MetricReader] that continuously collects and exports metric data at a set
/// interval.
///
/// By default it will collect and export data every 60 seconds, and will cancel
/// export attempts that exceed 30 seconds. The export time is not counted
/// towards the interval between attempts.
///
/// The [collect] method of the returned continues to gather and
/// return metric data to the user. It will not automatically send that data to
/// the exporter outside of the predefined interval.
///
/// The [runtime] can be selected based on feature flags set for this crate.
///
/// The exporter can be any exporter that implements [PushMetricExporter] such
/// as [opentelemetry-otlp]. Exporters that require a runtime should be used
/// with a compatible [runtime].
///
/// [collect]: MetricReader::collect
/// [runtime]: crate::runtime
/// [opentelemetry-otlp]: https://docs.rs/opentelemetry-otlp/latest/opentelemetry_otlp/
///
/// # Example
///
/// ```no_run
/// use opentelemetry_sdk::metrics::periodic_reader_with_async_runtime::PeriodicReader;
/// # fn example<E, R>(get_exporter: impl Fn() -> E, get_runtime: impl Fn() -> R)
/// # where
/// #     E: opentelemetry_sdk::metrics::exporter::PushMetricExporter,
/// #     R: opentelemetry_sdk::runtime::Runtime,
/// # {
///
/// let exporter = get_exporter(); // set up a push exporter like OTLP
/// let runtime = get_runtime(); // select runtime: e.g. opentelemetry_sdk:runtime::Tokio
///
/// let reader = PeriodicReader::builder(exporter, runtime).build();
/// # drop(reader);
/// # }
/// ```
pub struct PeriodicReader<E: PushMetricExporter> {
    exporter: Arc<E>,
    inner: Arc<Mutex<PeriodicReaderInner>>,
}

impl<E: PushMetricExporter> Clone for PeriodicReader<E> {
    fn clone(&self) -> Self {
        Self {
            exporter: Arc::clone(&self.exporter),
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<E: PushMetricExporter> PeriodicReader<E> {
    /// Configuration options for a periodic reader
    pub fn builder<RT>(exporter: E, runtime: RT) -> PeriodicReaderBuilder<E, RT>
    where
        RT: Runtime,
    {
        PeriodicReaderBuilder::new(exporter, runtime)
    }
}

impl<E: PushMetricExporter> fmt::Debug for PeriodicReader<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeriodicReader").finish()
    }
}

struct PeriodicReaderInner {
    message_sender: mpsc::Sender<Message>,
    is_shutdown: bool,
    sdk_producer: Option<Weak<dyn SdkProducer>>,
}

#[derive(Debug)]
enum Message {
    Export,
    Flush(oneshot::Sender<OTelSdkResult>),
    Shutdown(oneshot::Sender<OTelSdkResult>),
}

struct PeriodicReaderWorker<E: PushMetricExporter, RT: Runtime> {
    reader: PeriodicReader<E>,
    timeout: Option<Duration>,
    runtime: RT,
    rm: ResourceMetrics,
}

impl<E: PushMetricExporter, RT: Runtime> PeriodicReaderWorker<E, RT> {
    async fn collect_and_export(&mut self) -> OTelSdkResult {
        self.reader
            .collect(&mut self.rm)
            .map_err(|e| OTelSdkError::InternalFailure(e.to_string()))?;
        if self.rm.scope_metrics.is_empty() {
            otel_debug!(
                name: "PeriodicReaderWorker.NoMetricsToExport",
            );
            // No metrics to export.
            return Ok(());
        }

        otel_debug!(
            name: "PeriodicReaderWorker.InvokeExporter",
            message = "Calling exporter's export method with collected metrics.",
            count = self.rm.scope_metrics.len(),
        );
        let export = self.reader.exporter.export(&self.rm);
        pin_mut!(export);

        // No timeout configured: await the export directly without a timer.
        let Some(timeout_duration) = self.timeout else {
            return export.await;
        };
        let timeout = self.runtime.delay(timeout_duration);
        pin_mut!(timeout);

        match future::select(export, timeout).await {
            Either::Left((res, _)) => {
                res // return the status of export.
            }
            Either::Right(_) => Err(OTelSdkError::Timeout(timeout_duration)),
        }
    }

    async fn process_message(&mut self, message: Message) -> bool {
        match message {
            Message::Export => {
                otel_debug!(
                    name: "PeriodicReader.ExportTriggered",
                    message = "Export message received.",
                );
                if let Err(err) = self.collect_and_export().await {
                    otel_error!(
                        name: "PeriodicReader.ExportFailed",
                        message = "Failed to export metrics",
                        reason = format!("{}", err));
                }
            }
            Message::Flush(ch) => {
                otel_debug!(
                    name: "PeriodicReader.ForceFlushCalled",
                    message = "Flush message received.",
                );
                let res = self.collect_and_export().await;
                if let Err(send_error) = ch.send(res) {
                    otel_debug!(
                        name: "PeriodicReader.Flush.SendResultError",
                        message = "Failed to send flush result.",
                        reason = format!("{:?}", send_error),
                    );
                }
            }
            Message::Shutdown(ch) => {
                otel_debug!(
                    name: "PeriodicReader.ShutdownCalled",
                    message = "Shutdown message received",
                );
                let res = self.collect_and_export().await;
                let _ = self.reader.exporter.shutdown();
                if let Err(send_error) =
                    ch.send(res.map_err(|e| OTelSdkError::InternalFailure(e.to_string())))
                {
                    otel_debug!(
                        name: "PeriodicReader.Shutdown.SendResultError",
                        message = "Failed to send shutdown result",
                        reason = format!("{:?}", send_error),
                    );
                }
                return false;
            }
        }

        true
    }

    async fn run(mut self, mut messages: impl FusedStream<Item = Message> + Unpin) {
        while let Some(message) = messages.next().await {
            if !self.process_message(message).await {
                break;
            }
        }
    }
}

impl<E: PushMetricExporter> MetricReader for PeriodicReader<E> {
    fn register_pipeline(&self, pipeline: Weak<Pipeline>) {
        let mut inner = match self.inner.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };

        if inner.sdk_producer.is_some() {
            // Only register once. If producer is already set, do nothing.
            otel_debug!(name: "PeriodicReader.DuplicateRegistration",
                message = "duplicate registration found, did not register periodic reader.");
            return;
        }

        inner.sdk_producer = Some(pipeline);
    }

    fn collect(&self, rm: &mut ResourceMetrics) -> OTelSdkResult {
        let inner = self
            .inner
            .lock()
            .map_err(|_| OTelSdkError::InternalFailure("Failed to lock pipeline".into()))?;

        if inner.is_shutdown {
            return Err(OTelSdkError::AlreadyShutdown);
        }

        if let Some(producer) = inner.sdk_producer.as_ref().and_then(|p| p.upgrade()) {
            producer.produce(rm)?;
        } else {
            return Err(OTelSdkError::InternalFailure(
                "reader is not registered".into(),
            ));
        }

        Ok(())
    }

    fn force_flush(&self) -> OTelSdkResult {
        let mut inner = self
            .inner
            .lock()
            .map_err(|e| OTelSdkError::InternalFailure(e.to_string()))?;
        if inner.is_shutdown {
            return Err(OTelSdkError::AlreadyShutdown);
        }
        let (sender, receiver) = oneshot::channel();
        inner
            .message_sender
            .try_send(Message::Flush(sender))
            .map_err(|e| OTelSdkError::InternalFailure(e.to_string()))?;

        drop(inner); // don't hold lock when blocking on future

        futures_executor::block_on(receiver)
            .map_err(|err| OTelSdkError::InternalFailure(err.to_string()))
            .and_then(|res| res)
    }

    fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
        let mut inner = self
            .inner
            .lock()
            .map_err(|e| OTelSdkError::InternalFailure(e.to_string()))?;
        if inner.is_shutdown {
            return Err(OTelSdkError::AlreadyShutdown);
        }

        let (sender, receiver) = oneshot::channel();
        inner
            .message_sender
            .try_send(Message::Shutdown(sender))
            .map_err(|e| OTelSdkError::InternalFailure(e.to_string()))?;
        drop(inner); // don't hold lock when blocking on future

        let shutdown_result = futures_executor::block_on(receiver)
            .map_err(|err| OTelSdkError::InternalFailure(err.to_string()))?;

        // Acquire the lock again to set the shutdown flag
        let mut inner = self
            .inner
            .lock()
            .map_err(|e| OTelSdkError::InternalFailure(e.to_string()))?;
        inner.is_shutdown = true;

        shutdown_result
    }

    /// To construct a [MetricReader][metric-reader] when setting up an SDK,
    /// The output temporality (optional), a function of instrument kind.
    /// This function SHOULD be obtained from the exporter.
    ///
    /// If not configured, the Cumulative temporality SHOULD be used.
    ///  
    /// [metric-reader]: https://github.com/open-telemetry/opentelemetry-specification/blob/0a78571045ca1dca48621c9648ec3c832c3c541c/specification/metrics/sdk.md#metricreader
    fn temporality(&self, kind: InstrumentKind) -> super::Temporality {
        kind.temporality_preference(self.exporter.temporality())
    }
}

#[cfg(all(
    test,
    feature = "testing",
    any(feature = "rt-tokio", feature = "rt-tokio-current-thread")
))]
mod tests {
    use super::PeriodicReader;
    use crate::error::{OTelSdkError, OTelSdkResult};
    use crate::metrics::data::{AggregatedMetrics, MetricData};
    use crate::metrics::exporter::PushMetricExporter;
    #[cfg(feature = "rt-tokio")]
    use crate::metrics::reader::MetricReader;
    use crate::metrics::Temporality;
    #[cfg(feature = "rt-tokio")]
    use crate::Resource;
    use crate::{
        metrics::data::ResourceMetrics, metrics::InMemoryMetricExporter, metrics::SdkMeterProvider,
        runtime,
    };
    use opentelemetry::metrics::MeterProvider;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    #[cfg(feature = "rt-tokio")]
    fn zero_interval_uses_default_and_zero_timeout_means_no_timeout() {
        temp_env::with_vars(
            [
                (super::METRIC_EXPORT_INTERVAL_NAME, Some("0")),
                (super::METRIC_EXPORT_TIMEOUT_NAME, Some("0")),
            ],
            || {
                let builder =
                    PeriodicReader::builder(InMemoryMetricExporter::default(), runtime::Tokio);
                assert_eq!(builder.interval, super::DEFAULT_INTERVAL);
                assert_eq!(builder.timeout, None);
            },
        );
    }

    #[test]
    #[cfg(feature = "rt-tokio-current-thread")]
    fn collection_triggered_by_interval_tokio_current() {
        collection_triggered_by_interval_helper(runtime::TokioCurrentThread);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[cfg(feature = "rt-tokio")]
    async fn collection_triggered_by_interval_from_tokio_multi_one_thread_on_runtime_tokio() {
        collection_triggered_by_interval_helper(runtime::Tokio);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg(feature = "rt-tokio")]
    async fn collection_triggered_by_interval_from_tokio_multi_two_thread_on_runtime_tokio() {
        collection_triggered_by_interval_helper(runtime::Tokio);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[cfg(feature = "rt-tokio-current-thread")]
    async fn collection_triggered_by_interval_from_tokio_multi_one_thread_on_runtime_tokio_current()
    {
        collection_triggered_by_interval_helper(runtime::TokioCurrentThread);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg(feature = "rt-tokio-current-thread")]
    async fn collection_triggered_by_interval_from_tokio_multi_two_thread_on_runtime_tokio_current()
    {
        collection_triggered_by_interval_helper(runtime::TokioCurrentThread);
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "See issue https://github.com/open-telemetry/opentelemetry-rust/issues/2056"]
    #[cfg(feature = "rt-tokio")]
    async fn collection_triggered_by_interval_from_tokio_current_on_runtime_tokio() {
        collection_triggered_by_interval_helper(runtime::Tokio);
    }

    #[tokio::test(flavor = "current_thread")]
    #[cfg(feature = "rt-tokio-current-thread")]
    async fn collection_triggered_by_interval_from_tokio_current_on_runtime_tokio_current() {
        collection_triggered_by_interval_helper(runtime::TokioCurrentThread);
    }

    #[test]
    #[cfg(feature = "rt-tokio")]
    fn worker_runs_on_runtime_ambient_at_reader_build() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("reader-rt")
            .enable_all()
            .build()
            .unwrap();
        let exporter = InMemoryMetricExporter::default();
        let reader = {
            let _guard = rt.enter();
            PeriodicReader::builder(exporter.clone(), runtime::Tokio)
                .with_interval(Duration::from_millis(1))
                .build()
        };

        // No tokio runtime is ambient while the provider is built; before the
        // fix for issue #3601 the worker was spawned here and panicked.
        let (sender, receiver) = mpsc::channel();
        let meter_provider = SdkMeterProvider::builder().with_reader(reader).build();
        let meter = meter_provider.meter("test");
        let _counter = meter
            .u64_observable_counter("testcounter")
            .with_callback(move |_| {
                let _ = sender.send(std::thread::current().name().map(str::to_owned));
            })
            .build();

        let thread_name = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("collection should occur on the runtime captured at build");
        assert_eq!(thread_name.as_deref(), Some("reader-rt"));
        meter_provider.shutdown().expect("shutdown should succeed");
    }

    // multi_thread flavor: force_flush blocks the calling thread until the
    // worker replies, deadlocking a current-thread runtime (issue #2056).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg(feature = "rt-tokio")]
    async fn duplicate_registration_is_ignored() {
        let exporter = InMemoryMetricExporter::default();
        let reader = PeriodicReader::builder(exporter.clone(), runtime::Tokio).build();

        let first = SdkMeterProvider::builder()
            .with_reader(reader.clone())
            .build();
        // The reader keeps its first registration and ignores this one.
        let second = SdkMeterProvider::builder().with_reader(reader).build();

        let counter = first.meter("test").u64_counter("c").build();
        counter.add(1, &[]);
        first.force_flush().unwrap();
        assert!(!exporter.get_finished_metrics().unwrap().is_empty());
        drop(second);
    }

    #[tokio::test]
    #[cfg(feature = "rt-tokio")]
    async fn unregistered_collect() {
        // Arrange
        let exporter = InMemoryMetricExporter::default();
        let reader = PeriodicReader::builder(exporter.clone(), runtime::Tokio).build();
        let mut rm = ResourceMetrics {
            resource: Resource::empty(),
            scope_metrics: Vec::new(),
        };

        // Act
        let result = reader.collect(&mut rm);

        // Assert
        assert!(
            matches!(result.unwrap_err(), OTelSdkError::InternalFailure(err) if err == "reader is not registered")
        );
    }

    #[test]
    #[cfg(feature = "rt-tokio")]
    fn first_collection_happens_after_one_interval() {
        use std::future::Future;
        use std::sync::{Arc, Mutex};
        use tokio::sync::oneshot;

        type PendingDelay = (Duration, oneshot::Sender<()>);

        // A runtime whose delays are released by the test, one at a time, so
        // the number of intervals waited before the first collection can be
        // asserted without sleeping.
        #[derive(Clone)]
        struct GatedRuntime {
            pending: Arc<Mutex<mpsc::Sender<PendingDelay>>>,
        }

        impl crate::runtime::Runtime for GatedRuntime {
            fn spawn<F>(&self, future: F)
            where
                F: Future<Output = ()> + Send + 'static,
            {
                std::thread::spawn(move || futures_executor::block_on(future));
            }

            fn delay(&self, duration: Duration) -> impl Future<Output = ()> + Send + 'static {
                let pending = Arc::clone(&self.pending);
                async move {
                    let (release, released) = oneshot::channel();
                    let sent = pending.lock().unwrap().send((duration, release));
                    if sent.is_ok() {
                        let _ = released.await;
                    }
                }
            }
        }

        let interval = Duration::from_secs(60);
        let (pending, waits) = mpsc::channel();
        let runtime = GatedRuntime {
            pending: Arc::new(Mutex::new(pending)),
        };
        let exporter = InMemoryMetricExporter::default();
        let reader = PeriodicReader::builder(exporter, runtime)
            .with_interval(interval)
            .build();
        let (sender, collections) = mpsc::channel();
        let meter_provider = SdkMeterProvider::builder().with_reader(reader).build();
        let meter = meter_provider.meter("test");
        let _counter = meter
            .u64_observable_counter("testcounter")
            .with_callback(move |_| {
                let _ = sender.send(());
            })
            .build();

        // The worker waits one interval before it can collect.
        let (waited, release) = waits
            .recv_timeout(Duration::from_secs(5))
            .expect("the worker should wait before the first collection");
        assert_eq!(waited, interval);
        assert!(
            collections.try_recv().is_err(),
            "nothing should be collected before the interval elapses"
        );

        // Releasing the first interval is enough: the first tick must not be
        // skipped, or the first collection would move to two intervals.
        release
            .send(())
            .expect("the worker should still be running");
        collections
            .recv_timeout(Duration::from_secs(5))
            .expect("the first interval should trigger a collection");
    }

    fn collection_triggered_by_interval_helper<RT>(runtime: RT)
    where
        RT: crate::runtime::Runtime,
    {
        let interval = std::time::Duration::from_millis(1);
        let exporter = InMemoryMetricExporter::default();
        let reader = PeriodicReader::builder(exporter.clone(), runtime)
            .with_interval(interval)
            .build();
        let (sender, receiver) = mpsc::channel();

        // Act
        let meter_provider = SdkMeterProvider::builder().with_reader(reader).build();
        let meter = meter_provider.meter("test");
        let _counter = meter
            .u64_observable_counter("testcounter")
            .with_callback(move |_| {
                sender.send(()).expect("channel should still be open");
            })
            .build();

        // Assert
        receiver
            .recv()
            .expect("message should be available in channel, indicating a collection occurred");
    }

    #[derive(Debug, Default)]
    struct TokioMetricExporter {
        inner: InMemoryMetricExporter,
    }

    impl PushMetricExporter for TokioMetricExporter {
        async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(1)).await;
            })
            .await
            .map_err(|err| OTelSdkError::InternalFailure(err.to_string()))?;
            self.inner.export(metrics).await
        }

        fn force_flush(&self) -> OTelSdkResult {
            self.inner.force_flush()
        }

        fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
            self.inner.shutdown_with_timeout(timeout)
        }

        fn temporality(&self) -> Temporality {
            self.inner.temporality()
        }
    }

    fn assert_exported_counter_values(exporter: &InMemoryMetricExporter, expected: &[u64]) {
        let exported = exporter.get_finished_metrics().unwrap();
        assert_eq!(exported.len(), expected.len());
        for (metrics, expected_value) in exported.iter().zip(expected) {
            let [scope] = metrics.scope_metrics.as_slice() else {
                panic!("expected one metric scope");
            };
            let [metric] = scope.metrics.as_slice() else {
                panic!("expected one counter metric");
            };
            assert_eq!(metric.name(), "test_counter");
            let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                panic!("expected a u64 sum");
            };
            assert_eq!(sum.temporality(), Temporality::Cumulative);
            let values: Vec<_> = sum.data_points().map(|point| point.value()).collect();
            assert_eq!(values, [*expected_value]);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg(feature = "rt-tokio")]
    async fn test_periodic_reader_tokio_multithread_explicit_flush_and_shutdown() {
        if crate::testing::run_in_subprocess() {
            return;
        }

        let exporter = TokioMetricExporter::default();
        let exported_metrics = exporter.inner.clone();
        let reader = PeriodicReader::builder(exporter, runtime::Tokio)
            .with_interval(Duration::from_secs(3600))
            .build();
        let meter_provider = SdkMeterProvider::builder().with_reader(reader).build();
        let meter = meter_provider.meter("test");
        let counter = meter.u64_counter("test_counter").build();

        counter.add(1, &[]);
        meter_provider
            .force_flush()
            .expect("force_flush should succeed");
        assert_exported_counter_values(&exported_metrics, &[1]);

        counter.add(2, &[]);
        meter_provider.shutdown().expect("shutdown should succeed");
        assert_exported_counter_values(&exported_metrics, &[1, 3]);
    }

    #[tokio::test(flavor = "current_thread")]
    #[cfg(feature = "rt-tokio-current-thread")]
    async fn test_periodic_reader_tokio_current_thread_runtime() {
        if crate::testing::run_in_subprocess() {
            return;
        }

        let exporter = TokioMetricExporter::default();
        let exported_metrics = exporter.inner.clone();
        let reader = PeriodicReader::builder(exporter, runtime::TokioCurrentThread)
            .with_interval(Duration::from_secs(3600))
            .build();
        let meter_provider = SdkMeterProvider::builder().with_reader(reader).build();
        let meter = meter_provider.meter("test");
        let counter = meter.u64_counter("test_counter").build();

        counter.add(1, &[]);
        meter_provider
            .force_flush()
            .expect("force_flush should succeed");
        assert_exported_counter_values(&exported_metrics, &[1]);

        counter.add(2, &[]);
        meter_provider.shutdown().expect("shutdown should succeed");
        assert_exported_counter_values(&exported_metrics, &[1, 3]);
    }
}
