// SAFETY: Each test binary registers this once. Cleanup uses the static container
// handle and the Docker CLI, not the test runtime, tracing, or captured stdout.
#[dtor::dtor(unsafe)]
fn shutdown() {
    integration_test_runner::test_utils::stop_collector_container();
}
