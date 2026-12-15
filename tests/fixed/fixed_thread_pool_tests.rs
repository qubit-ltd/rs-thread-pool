// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Tests for [`FixedThreadPool`](qubit_thread_pool::FixedThreadPool).

use std::io;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use qubit_atomic::{Atomic, RmwOrder};
use qubit_executor::CancelResult;
use qubit_executor::TaskExecutionError;
use qubit_executor::service::ExecutorService;
use qubit_executor::service::SubmissionError;
use qubit_thread_pool::FixedThreadPool;

struct PanickingPayload;

impl Drop for PanickingPayload {
    fn drop(&mut self) {
        panic!("payload destructor panic");
    }
}

use super::mod_tests::wait_started;
use super::mod_tests::wait_until;

fn ok_unit_task() -> Result<(), io::Error> {
    Ok(())
}

fn ok_usize_task() -> Result<usize, io::Error> {
    Ok(42)
}

fn create_single_worker_pool() -> FixedThreadPool {
    FixedThreadPool::new(1).expect("fixed thread pool should be created")
}

struct PanicOnDrop;

impl Drop for PanicOnDrop {
    fn drop(&mut self) {
        panic!("rejected task capture destructor panic");
    }
}

#[test]
fn test_fixed_thread_pool_runs_configured_hooks() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let pool = FixedThreadPool::builder()
        .pool_size(1)
        .before_worker_start({
            let events = Arc::clone(&events);
            move |_| events.lock().expect("events should lock").push("start")
        })
        .before_task({
            let events = Arc::clone(&events);
            move |_| events.lock().expect("events should lock").push("before")
        })
        .after_task({
            let events = Arc::clone(&events);
            move |_| events.lock().expect("events should lock").push("after")
        })
        .after_worker_stop({
            let events = Arc::clone(&events);
            move |_| events.lock().expect("events should lock").push("stop")
        })
        .build()
        .expect("fixed thread pool should be created");

    pool.submit_tracked(ok_unit_task as fn() -> Result<(), io::Error>)
        .expect("fixed thread pool should accept task")
        .get()
        .expect("fixed thread pool task should complete");
    pool.shutdown();
    pool.wait_termination();

    let events = events.lock().expect("events should lock");
    assert!(events.contains(&"start"));
    assert!(events.contains(&"before"));
    assert!(events.contains(&"after"));
    assert!(events.contains(&"stop"));
}

#[test]
fn test_fixed_thread_pool_hook_payload_destructor_panic_is_contained() {
    for hook_kind in 0..4 {
        let builder = FixedThreadPool::builder().pool_size(1);
        let builder = match hook_kind {
            0 => builder.before_worker_start(|_| std::panic::panic_any(PanickingPayload)),
            1 => builder.before_task(|_| std::panic::panic_any(PanickingPayload)),
            2 => builder.after_task(|_| std::panic::panic_any(PanickingPayload)),
            _ => builder.after_worker_stop(|_| std::panic::panic_any(PanickingPayload)),
        };
        let pool = builder.build().expect("pool builds");
        let (done_tx, done_rx) = mpsc::channel();
        pool.submit(move || {
            done_tx.send(()).expect("task progress observed");
            Ok::<(), io::Error>(())
        })
        .expect("task accepted");
        assert!(
            done_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "task progress failed for hook {hook_kind}"
        );
        pool.shutdown();
        assert!(
            pool.wait_termination_timeout(Duration::from_secs(2)),
            "termination failed for hook {hook_kind}"
        );
    }
}

#[test]
fn test_fixed_thread_pool_submit_acceptance_is_not_task_success() {
    let pool = FixedThreadPool::new(2).expect("fixed thread pool should be created");

    pool.submit_tracked(ok_unit_task as fn() -> Result<(), io::Error>)
        .expect("fixed thread pool should accept shared runnable")
        .get()
        .expect("shared runnable should complete successfully");

    let handle = pool
        .submit_tracked(|| Err::<(), _>(io::Error::other("task failed")))
        .expect("fixed thread pool should accept runnable");

    let err = handle
        .get()
        .expect_err("accepted runnable should report task failure through handle");
    assert!(matches!(err, TaskExecutionError::Failed(_)));
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_fixed_thread_pool_submit_callable_returns_value() {
    let pool = FixedThreadPool::new(2).expect("fixed thread pool should be created");

    let handle = pool
        .submit_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
        .expect("fixed thread pool should accept callable");

    assert_eq!(
        handle.get().expect("callable should complete successfully"),
        42,
    );
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_fixed_thread_pool_join_waits_for_detached_task_without_shutdown() {
    let pool = FixedThreadPool::new(1).expect("fixed thread pool should be created");
    let completed = Arc::new(Atomic::<bool>::new(false));
    let completed_for_task = Arc::clone(&completed);

    pool.submit(move || {
        completed_for_task.store(true);
        Ok::<(), io::Error>(())
    })
    .expect("fixed thread pool should accept detached task");
    pool.join();

    assert!(completed.load());
    assert!(!pool.is_not_running());
    assert_eq!(
        pool.submit_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
            .expect("fixed thread pool should keep accepting work after join")
            .get()
            .expect("callable should complete after join"),
        42,
    );
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_fixed_thread_pool_join_waits_for_running_and_queued_tasks() {
    let pool = Arc::new(create_single_worker_pool());
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();

    let first = pool
        .submit_tracked(move || {
            started_tx
                .send(())
                .expect("test should receive task start signal");
            release_rx
                .recv()
                .map_err(|err| io::Error::other(err.to_string()))?;
            Ok::<(), io::Error>(())
        })
        .expect("first task should be accepted");
    wait_started(started_rx);
    let second = pool
        .submit_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
        .expect("queued task should be accepted");
    let (join_done_tx, join_done_rx) = mpsc::channel();
    let join_pool = Arc::clone(&pool);
    let join_waiter = thread::spawn(move || {
        join_pool.join();
        join_done_tx
            .send(())
            .expect("test should receive join completion");
    });

    assert!(
        join_done_rx
            .recv_timeout(Duration::from_millis(30))
            .is_err()
    );
    release_tx
        .send(())
        .expect("blocking task should receive release signal");
    first.get().expect("running task should complete normally");
    assert_eq!(second.get().expect("queued task should run"), 42);
    join_done_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("join should complete after accepted work drains");
    join_waiter.join().expect("join waiter should not panic");
    assert!(!pool.is_not_running());
    pool.shutdown();
    pool.wait_termination();
}

#[cfg(not(loom))]
#[tokio::test]
async fn test_fixed_thread_pool_handle_can_be_awaited() {
    let pool = FixedThreadPool::new(2).expect("fixed thread pool should be created");

    let handle = pool
        .submit_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
        .expect("fixed thread pool should accept callable");

    assert_eq!(handle.await.expect("handle should await result"), 42);
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_fixed_thread_pool_shutdown_rejects_new_tasks() {
    let pool = FixedThreadPool::new(1).expect("fixed thread pool should be created");

    pool.shutdown();
    let result = pool.submit_tracked(ok_unit_task as fn() -> Result<(), io::Error>);

    assert!(matches!(result, Err(SubmissionError::Shutdown)));
    pool.wait_termination();
    assert!(pool.is_not_running());
    assert!(pool.is_terminated());
}

#[test]
fn test_fixed_thread_pool_shutdown_rejection_contains_task_capture_drop_panic() {
    let pool = create_single_worker_pool();
    pool.shutdown();

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pool.submit(move || {
            let _capture = PanicOnDrop;
            Ok::<(), io::Error>(())
        })
    }));

    assert!(
        result.is_ok(),
        "rejected task capture panic must not escape submit"
    );
    assert!(matches!(
        result.expect("submit result should exist"),
        Err(SubmissionError::Shutdown)
    ));
    assert!(pool.wait_termination_timeout(Duration::from_secs(1)));
}

#[test]
fn test_fixed_thread_pool_bounded_queue_rejects_when_saturated() {
    let pool = FixedThreadPool::builder()
        .pool_size(1)
        .queue_capacity(1)
        .build()
        .expect("fixed thread pool should be created");
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();

    let first = pool
        .submit_tracked(move || {
            started_tx
                .send(())
                .expect("test should receive task start signal");
            release_rx
                .recv()
                .map_err(|err| io::Error::other(err.to_string()))?;
            Ok::<(), io::Error>(())
        })
        .expect("first task should be accepted");
    wait_started(started_rx);
    let queued = pool
        .submit_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
        .expect("queued task should be accepted");

    let saturated = pool.submit_tracked(ok_unit_task as fn() -> Result<(), io::Error>);

    assert!(matches!(saturated, Err(SubmissionError::Saturated)));
    release_tx
        .send(())
        .expect("blocking task should receive release signal");
    first.get().expect("running task should complete normally");
    assert_eq!(queued.get().expect("queued task should run"), 42);
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_fixed_thread_pool_shutdown_drains_queued_tasks() {
    let pool = create_single_worker_pool();
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();

    let first = pool
        .submit_tracked(move || {
            started_tx
                .send(())
                .expect("test should receive task start signal");
            release_rx
                .recv()
                .map_err(|err| io::Error::other(err.to_string()))?;
            Ok::<(), io::Error>(())
        })
        .expect("first task should be accepted");
    wait_started(started_rx);
    let second = pool
        .submit_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
        .expect("queued task should be accepted");

    pool.shutdown();
    let rejected = pool.submit_tracked(ok_unit_task as fn() -> Result<(), io::Error>);
    release_tx
        .send(())
        .expect("blocking task should receive release signal");
    first
        .get()
        .expect("first task should complete successfully");

    assert!(matches!(rejected, Err(SubmissionError::Shutdown)));
    assert_eq!(second.get().expect("queued task should still run"), 42);
    pool.wait_termination();
    assert!(pool.is_terminated());
}

#[test]
fn test_fixed_thread_pool_stop_cancels_queued_tasks() {
    let pool = create_single_worker_pool();
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();

    let first = pool
        .submit_tracked(move || {
            started_tx
                .send(())
                .expect("test should receive task start signal");
            release_rx
                .recv()
                .map_err(|err| io::Error::other(err.to_string()))?;
            Ok::<(), io::Error>(())
        })
        .expect("first task should be accepted");
    wait_started(started_rx);
    let queued = pool
        .submit_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
        .expect("queued task should be accepted");

    let report = pool.stop();

    assert_eq!(report.queued, 1);
    assert_eq!(report.running, 1);
    assert_eq!(report.cancelled, 1);
    assert!(matches!(queued.get(), Err(TaskExecutionError::Cancelled),));
    release_tx
        .send(())
        .expect("blocking task should receive release signal");
    first.get().expect("running task should complete normally");
    pool.wait_termination();
    assert!(pool.is_terminated());
}

#[test]
fn test_fixed_thread_pool_cancel_before_start_reports_cancelled() {
    let pool = create_single_worker_pool();
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();

    let first = pool
        .submit_tracked(move || {
            started_tx
                .send(())
                .expect("test should receive task start signal");
            release_rx
                .recv()
                .map_err(|err| io::Error::other(err.to_string()))?;
            Ok::<(), io::Error>(())
        })
        .expect("first task should be accepted");
    wait_started(started_rx);
    let queued = pool
        .submit_tracked_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
        .expect("queued task should be accepted");

    assert_eq!(queued.cancel(), CancelResult::Cancelled);
    assert!(queued.is_done());
    assert!(matches!(queued.get(), Err(TaskExecutionError::Cancelled),));
    pool.shutdown();
    release_tx
        .send(())
        .expect("blocking task should receive release signal");
    first.get().expect("running task should complete normally");
    pool.wait_termination();
}

#[test]
fn test_fixed_thread_pool_wait_termination_waits_for_running_task() {
    let pool = create_single_worker_pool();
    let completed = Arc::new(Atomic::<bool>::new(false));
    let completed_for_task = Arc::clone(&completed);

    pool.submit_tracked(move || {
        std::thread::sleep(Duration::from_millis(80));
        completed_for_task.store(true);
        Ok::<(), io::Error>(())
    })
    .expect("fixed thread pool should accept task");

    pool.shutdown();
    pool.wait_termination();

    assert!(pool.is_terminated());
    assert!(completed.load());
}

#[test]
fn test_fixed_thread_pool_multiple_workers_drain_global_queue() {
    let pool = FixedThreadPool::new(2).expect("fixed thread pool should be created");
    let counter = Arc::new(Atomic::<usize>::new(0));
    let mut handles = Vec::new();

    for _ in 0..16 {
        let counter_for_task = Arc::clone(&counter);
        handles.push(
            pool.submit_tracked(move || {
                counter_for_task.rmw(RmwOrder::AcqRel).fetch_inc();
                Ok::<(), io::Error>(())
            })
            .expect("fixed thread pool should accept task"),
        );
    }

    for handle in handles {
        handle.get().expect("task should complete");
    }
    wait_until(|| counter.load() == 16);
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_fixed_thread_pool_large_pool_uses_global_queue_stop() {
    let pool = FixedThreadPool::new(5).expect("fixed thread pool should be created");
    let release = Arc::new(Atomic::<bool>::new(false));
    let (started_tx, started_rx) = mpsc::channel();
    let mut running = Vec::new();

    for _ in 0..5 {
        let release_for_task = Arc::clone(&release);
        let started_tx = started_tx.clone();
        running.push(
            pool.submit_tracked(move || {
                started_tx
                    .send(())
                    .expect("test should receive task start signal");
                while !release_for_task.load() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok::<(), io::Error>(())
            })
            .expect("fixed thread pool should accept blocking task"),
        );
    }
    drop(started_tx);
    for _ in 0..5 {
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("task should start within timeout");
    }

    let queued = pool
        .submit_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
        .expect("queued task should be accepted");
    wait_until(|| pool.queued_count() == 1);

    let report = pool.stop();

    assert_eq!(report.queued, 1);
    assert_eq!(report.cancelled, 1);
    assert!(matches!(queued.get(), Err(TaskExecutionError::Cancelled)));
    release.store(true);
    for handle in running {
        handle.get().expect("running task should complete");
    }
    pool.wait_termination();
}

#[test]
fn test_fixed_thread_pool_large_pool_runs_global_queue_tasks() {
    let pool = FixedThreadPool::new(5).expect("fixed thread pool should be created");
    let mut handles = Vec::new();

    for value in 0..10usize {
        handles.push(
            pool.submit_callable(move || Ok::<usize, io::Error>(value))
                .expect("fixed thread pool should accept callable"),
        );
    }

    let mut values = handles
        .into_iter()
        .map(|handle| handle.get().expect("callable should complete"))
        .collect::<Vec<_>>();
    values.sort_unstable();
    assert_eq!(values, (0..10usize).collect::<Vec<_>>());
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_fixed_thread_pool_default_uses_builder_defaults() {
    let pool = FixedThreadPool::default();

    let expected_pool_size = thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    assert_eq!(pool.pool_size(), expected_pool_size);
    let stats = pool.stats();
    assert_eq!(stats.core_pool_size, expected_pool_size);
    assert_eq!(stats.maximum_pool_size, expected_pool_size);

    pool.shutdown();
    pool.wait_termination();
    assert!(pool.is_terminated());
}

#[test]
fn test_fixed_thread_pool_default_executes_tasks() {
    let pool = FixedThreadPool::default();

    let value = pool
        .submit_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
        .expect("default fixed thread pool should accept callable")
        .get()
        .expect("callable should complete successfully");
    assert_eq!(value, 42);

    let name = pool
        .submit_callable(|| {
            Ok::<_, io::Error>(
                thread::current()
                    .name()
                    .expect("default fixed worker should be named")
                    .to_owned(),
            )
        })
        .expect("default fixed thread pool should accept callable")
        .get()
        .expect("callable should return worker name");
    assert!(
        name.starts_with("qubit-fixed-thread-pool-"),
        "default thread name should use the builder default prefix, got: {name}",
    );

    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_fixed_thread_pool_stop_cancels_queued_batch() {
    let pool = create_single_worker_pool();
    const TASK_COUNT: usize = 256;
    let release = Arc::new(Atomic::<bool>::new(false));
    let (started_tx, started_rx) = mpsc::channel();
    let mut handles = Vec::with_capacity(TASK_COUNT);

    for _ in 0..TASK_COUNT {
        let release_for_task = Arc::clone(&release);
        let started_tx = started_tx.clone();
        handles.push(
            pool.submit_tracked(move || {
                started_tx
                    .send(())
                    .expect("test should receive task start signal");
                while !release_for_task.load() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok::<(), io::Error>(())
            })
            .expect("fixed thread pool should accept task"),
        );
    }
    drop(started_tx);
    wait_started(started_rx);
    wait_until(|| pool.queued_count() == TASK_COUNT - 1);

    let report = pool.stop();

    assert_eq!(report.running, 1);
    assert_eq!(report.queued, TASK_COUNT - 1);
    assert_eq!(report.cancelled, TASK_COUNT - 1);
    release.store(true);
    pool.wait_termination();

    let mut cancelled = 0usize;
    let mut completed = 0usize;
    for handle in handles {
        if matches!(handle.get(), Err(TaskExecutionError::Cancelled)) {
            cancelled += 1;
        } else {
            completed += 1;
        }
    }
    assert_eq!(cancelled, TASK_COUNT - 1);
    assert_eq!(completed, 1);
}
