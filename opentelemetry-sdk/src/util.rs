//! Internal utilities

/// Each invocation owns its wake state so nested exports need no executor TLS.
#[cfg(any(feature = "logs", feature = "trace"))]
pub(crate) fn block_on<F: std::future::Future>(future: F) -> F::Output {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread;

    struct ThreadSignal {
        thread: thread::Thread,
        notified: AtomicBool,
    }

    impl ThreadSignal {
        fn wait(&self) {
            while !self.notified.swap(false, Ordering::Acquire) {
                thread::park();
            }
        }

        fn notify(&self) {
            if !self.notified.swap(true, Ordering::Release) {
                self.thread.unpark();
            }
        }
    }

    impl Wake for ThreadSignal {
        fn wake(self: Arc<Self>) {
            self.notify();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.notify();
        }
    }

    let signal = Arc::new(ThreadSignal {
        thread: thread::current(),
        notified: AtomicBool::new(false),
    });
    let waker = Waker::from(signal.clone());
    let mut cx = Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => signal.wait(),
        }
    }
}

// A const Cell has no destructor and remains accessible during TLS teardown.
#[cfg(any(feature = "logs", feature = "trace"))]
thread_local! {
    static IN_SIMPLE_EXPORT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(feature = "logs")]
#[inline]
pub(crate) fn in_simple_export() -> bool {
    IN_SIMPLE_EXPORT.with(std::cell::Cell::get)
}

#[cfg(any(feature = "logs", feature = "trace"))]
pub(crate) struct SimpleExportGuard;

#[cfg(any(feature = "logs", feature = "trace"))]
pub(crate) fn enter_simple_export() -> Option<SimpleExportGuard> {
    IN_SIMPLE_EXPORT.with(|active| {
        if active.replace(true) {
            None
        } else {
            Some(SimpleExportGuard)
        }
    })
}

#[cfg(any(feature = "logs", feature = "trace"))]
impl Drop for SimpleExportGuard {
    fn drop(&mut self) {
        IN_SIMPLE_EXPORT.with(|active| active.set(false));
    }
}

/// Helper which wraps `tokio::time::interval` and makes it return a stream
#[cfg(any(feature = "rt-tokio", feature = "rt-tokio-current-thread"))]
pub fn tokio_interval_stream(
    period: std::time::Duration,
) -> tokio_stream::wrappers::IntervalStream {
    tokio_stream::wrappers::IntervalStream::new(tokio::time::interval(period))
}

#[cfg(all(test, any(feature = "logs", feature = "trace")))]
mod tests {
    use super::block_on;
    use std::thread;

    #[test]
    fn block_on_wakes_from_another_thread() {
        let (tx, rx) = futures_channel::oneshot::channel();
        let mut sender = Some(tx);
        let mut receiver = std::pin::pin!(rx);
        let result = block_on(std::future::poll_fn(|cx| {
            use std::future::Future;
            let poll = receiver.as_mut().poll(cx);
            if let Some(tx) = sender.take() {
                thread::spawn(move || tx.send(42).unwrap());
            }
            poll
        }));
        assert_eq!(result.unwrap(), 42);
    }

    #[test]
    fn block_on_during_tls_teardown_does_not_panic() {
        struct Probe(std::sync::mpsc::Sender<()>);

        impl Drop for Probe {
            fn drop(&mut self) {
                block_on(async { self.0.send(()).unwrap() });
            }
        }

        thread_local! {
            static BEFORE: std::cell::OnceCell<Probe> = const { std::cell::OnceCell::new() };
            static AFTER: std::cell::OnceCell<Probe> = const { std::cell::OnceCell::new() };
        }

        // Exercise both FIFO and LIFO destructor order.
        let (tx, rx) = std::sync::mpsc::channel();
        let first = tx.clone();
        thread::spawn(move || {
            BEFORE.with(|slot| assert!(slot.set(Probe(first)).is_ok()));
            futures_executor::block_on(async {});
        })
        .join()
        .unwrap();
        thread::spawn(move || {
            futures_executor::block_on(async {});
            AFTER.with(|slot| assert!(slot.set(Probe(tx)).is_ok()));
        })
        .join()
        .unwrap();
        assert_eq!(rx.iter().count(), 2);
    }
}
