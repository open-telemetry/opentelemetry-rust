//! Internal utilities

/// Use a condition variable because the current thread handle may already be
/// unavailable during TLS teardown on Rust 1.75.
#[cfg(any(feature = "logs", feature = "trace"))]
pub(crate) fn block_on<F: std::future::Future>(future: F) -> F::Output {
    use std::cell::RefCell;
    use std::sync::{Arc, Condvar, Mutex};
    use std::task::{Context, Poll, Wake, Waker};

    struct Signal {
        notified: Mutex<bool>,
        condvar: Condvar,
    }

    impl Signal {
        fn wait(&self) {
            let mut notified = self.notified.lock().unwrap_or_else(|e| e.into_inner());
            while !*notified {
                notified = self
                    .condvar
                    .wait(notified)
                    .unwrap_or_else(|e| e.into_inner());
            }
            *notified = false;
        }

        fn notify(&self) {
            let mut notified = self.notified.lock().unwrap_or_else(|e| e.into_inner());
            if !*notified {
                *notified = true;
                self.condvar.notify_one();
            }
        }
    }

    impl Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.notify();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.notify();
        }
    }

    thread_local! {
        static SIGNAL_CACHE: RefCell<Option<(Arc<Signal>, Waker)>> = const { RefCell::new(None) };
    }

    struct SignalLease(Option<(Arc<Signal>, Waker)>);

    impl Drop for SignalLease {
        fn drop(&mut self) {
            let entry = self.0.take();
            let _ = SIGNAL_CACHE.try_with(|cache| {
                if let Ok(mut slot) = cache.try_borrow_mut() {
                    if slot.is_none() {
                        *slot = entry;
                    }
                }
            });
        }
    }

    // Take the entry out while polling so nested calls get independent wake state.
    let entry = SIGNAL_CACHE
        .try_with(|cache| cache.try_borrow_mut().ok().and_then(|mut slot| slot.take()))
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            let signal = Arc::new(Signal {
                notified: Mutex::new(false),
                condvar: Condvar::new(),
            });
            let waker = Waker::from(signal.clone());
            (signal, waker)
        });
    let lease = SignalLease(Some(entry));
    let (signal, waker) = lease.0.as_ref().unwrap();
    let mut cx = Context::from_waker(waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => signal.wait(),
        }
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
        use std::task::Poll;

        let mut polls = 0;
        block_on(std::future::poll_fn(|cx| {
            polls += 1;
            match polls {
                1 => cx.waker().wake_by_ref(),
                2 => {
                    let waker = cx.waker().clone();
                    thread::spawn(move || waker.wake());
                }
                _ => return Poll::Ready(()),
            }
            Poll::Pending
        }));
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

        // Register the probe on either side of the TLS keys for FIFO and LIFO teardown.
        for warm_cache in [true, false] {
            let initialize = move || {
                if warm_cache {
                    block_on(async {});
                    futures_executor::block_on(async {});
                } else {
                    let _ = thread::current();
                }
            };
            let (tx, rx) = std::sync::mpsc::channel();
            let first = tx.clone();
            thread::spawn(move || {
                BEFORE.with(|slot| assert!(slot.set(Probe(first)).is_ok()));
                initialize();
            })
            .join()
            .unwrap();
            thread::spawn(move || {
                initialize();
                AFTER.with(|slot| assert!(slot.set(Probe(tx)).is_ok()));
            })
            .join()
            .unwrap();
            assert_eq!(rx.iter().count(), 2);
        }
    }
}
