// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
//! Submission tests for [`qubit_thread_pool::ThreadPool`].

use std::io;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;

use qubit_atomic::Atomic;
use qubit_executor::TaskExecutionError;
use qubit_executor::service::ExecutorService;
use qubit_executor::service::ExecutorServiceBuilderError;
use qubit_executor::service::RecoverableExecutorService;
use qubit_executor::service::SubmissionError;
use qubit_thread_pool::PoolJob;
use qubit_thread_pool::ThreadPool;

use super::mod_tests::create_single_worker_pool;
use super::mod_tests::wait_started;
use super::mod_tests::wait_until;

fn ok_unit_task() -> Result<(), io::Error> {
    Ok(())
}

fn ok_usize_task() -> Result<usize, io::Error> {
    Ok(42)
}

#[test]
fn test_thread_pool_submit_acceptance_is_not_task_success() {
    let pool = ThreadPool::new(2).expect("thread pool should be created");

    pool.submit_tracked(ok_unit_task as fn() -> Result<(), io::Error>)
        .expect("thread pool should accept shared runnable")
        .get()
        .expect("shared runnable should complete successfully");

    let handle = pool
        .submit_tracked(|| Err::<(), _>(io::Error::other("task failed")))
        .expect("thread pool should accept runnable");

    let err = handle
        .get()
        .expect_err("accepted runnable should report task failure through handle");
    assert!(matches!(err, TaskExecutionError::Failed(_)));
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_thread_pool_recoverable_callable_returns_original_after_saturation() {
    struct Capture(Arc<Atomic<usize>>);
    impl Drop for Capture {
        fn drop(&mut self) {
            self.0.seq_cst().fetch_inc();
        }
    }

    let pool = ThreadPool::builder()
        .pool_size(1)
        .queue_capacity(1)
        .build()
        .expect("pool should build");
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    pool.submit_callable(move || {
        started_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        Ok::<(), io::Error>(())
    })
    .unwrap();
    wait_started(started_rx);
    let queued = pool.submit_callable(|| Ok::<(), io::Error>(())).unwrap();

    let drops = Arc::new(Atomic::<usize>::new(0));
    let capture = Capture(Arc::clone(&drops));
    let rejected = match pool.try_submit_callable(move || {
        let _capture = &capture;
        Ok::<(), io::Error>(())
    }) {
        Ok(_) => panic!("bounded pool should reject the third task"),
        Err(rejected) => rejected,
    };
    assert_eq!(SubmissionError::Saturated, *rejected.reason());
    assert_eq!(0, drops.load_seq_cst());
    let (_, retry) = rejected.into_parts();
    release_tx.send(()).unwrap();
    queued.get().expect("queued task should drain before retry");
    let handle = pool
        .try_submit_callable(retry)
        .expect("returned callable should be retryable");
    handle.get().expect("retried callable should complete");
    assert_eq!(1, drops.load_seq_cst());
    pool.shutdown();
    pool.wait_termination();
}

fn submit_recoverable_generic<S, C>(
    service: &S,
    callable: C,
) -> Result<S::ResultHandle<(), io::Error>, qubit_executor::service::RejectedTask<C>>
where
    S: RecoverableExecutorService,
    C: qubit_function::Callable<(), io::Error> + Send + 'static,
{
    service.try_submit_callable(callable)
}

#[test]
fn test_thread_pool_recoverable_callable_returns_original_after_shutdown() {
    struct Capture(Arc<Atomic<usize>>);
    impl Drop for Capture {
        fn drop(&mut self) {
            self.0.seq_cst().fetch_inc();
        }
    }

    let pool = ThreadPool::new(1).expect("pool should build");
    pool.shutdown();
    let drops = Arc::new(Atomic::<usize>::new(0));
    let capture = Capture(Arc::clone(&drops));
    let rejected = match submit_recoverable_generic(&pool, move || {
        let _capture = &capture;
        Ok::<(), io::Error>(())
    }) {
        Ok(_) => panic!("shutdown pool should reject callable"),
        Err(rejected) => rejected,
    };
    assert_eq!(SubmissionError::Shutdown, *rejected.reason());
    let (_, callable) = rejected.into_parts();
    drop(callable);
    assert_eq!(1, drops.load_seq_cst());
    pool.wait_termination();
}

#[test]
fn test_thread_pool_recoverable_submit_races_shutdown() {
    struct Capture(Arc<Atomic<usize>>);
    impl Drop for Capture {
        fn drop(&mut self) {
            self.0.seq_cst().fetch_inc();
        }
    }

    for _ in 0..32 {
        let pool = Arc::new(ThreadPool::new(1).expect("pool should build"));
        let barrier = Arc::new(Barrier::new(3));
        let executions = Arc::new(Atomic::<usize>::new(0));
        let drops = Arc::new(Atomic::<usize>::new(0));
        let (result_tx, result_rx) = mpsc::channel();

        let submit_pool = Arc::clone(&pool);
        let submit_barrier = Arc::clone(&barrier);
        let task_executions = Arc::clone(&executions);
        let task_drops = Arc::clone(&drops);
        let submitter = std::thread::spawn(move || {
            let capture = Capture(task_drops);
            let task = move || {
                let _capture = &capture;
                task_executions.seq_cst().fetch_inc();
                Ok::<(), io::Error>(())
            };
            submit_barrier.wait();
            result_tx
                .send(submit_pool.try_submit_callable(task))
                .expect("main thread should receive submission result");
        });

        let shutdown_pool = Arc::clone(&pool);
        let shutdown_barrier = Arc::clone(&barrier);
        let shutdown = std::thread::spawn(move || {
            shutdown_barrier.wait();
            shutdown_pool.shutdown();
        });

        barrier.wait();
        let result = result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("recoverable submit should finish");
        submitter.join().expect("submitter should exit");
        shutdown.join().expect("shutdown caller should exit");

        match result {
            Err(rejected) => {
                assert_eq!(SubmissionError::Shutdown, *rejected.reason());
                assert_eq!(0, executions.load_seq_cst());
                assert_eq!(0, drops.load_seq_cst());
                let (_, task) = rejected.into_parts();
                drop(task);
                assert_eq!(1, drops.load_seq_cst());
            }
            Ok(handle) => {
                handle
                    .get()
                    .expect("accepted task should finish during shutdown");
                assert_eq!(1, executions.load_seq_cst());
                assert_eq!(1, drops.load_seq_cst());
            }
        }
        assert!(pool.wait_termination_timeout(Duration::from_secs(5)));
    }
}

#[test]
fn test_thread_pool_stop_cancels_accepted_recoverable_callable() {
    let pool = ThreadPool::new(1).expect("pool should build");
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let running = pool
        .submit_callable(move || {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Ok::<(), io::Error>(())
        })
        .unwrap();
    wait_started(started_rx);
    let queued = pool
        .try_submit_callable(|| Ok::<usize, io::Error>(17))
        .expect("recoverable submission should be accepted");
    assert_eq!(1, pool.stop().cancelled);
    assert!(matches!(queued.get(), Err(TaskExecutionError::Cancelled)));
    release_tx.send(()).unwrap();
    running.get().expect("running task should finish");
    pool.wait_termination();
}

#[test]
fn test_thread_pool_submit_callable_returns_value() {
    let pool = ThreadPool::new(2).expect("thread pool should be created");

    let handle = pool
        .submit_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
        .expect("thread pool should accept callable");

    assert_eq!(
        handle.get().expect("callable should complete successfully"),
        42,
    );
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_thread_pool_submit_custom_job_runs_job() {
    let pool = ThreadPool::new(1).expect("thread pool should be created");
    let (done_tx, done_rx) = mpsc::channel();

    pool.submit_job(PoolJob::new(
        Box::new(move || {
            done_tx
                .send("run")
                .expect("test should receive custom job completion");
        }),
        Box::new(|| panic!("custom job should not be cancelled")),
    ))
    .expect("thread pool should accept custom job");

    assert_eq!(
        done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("custom job should run"),
        "run",
    );
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_thread_pool_submit_custom_job_accepts_and_cancels_queued_job() {
    let pool = create_single_worker_pool();
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let running = pool
        .submit_tracked(move || {
            started_tx
                .send(())
                .expect("test should receive task start signal");
            release_rx
                .recv()
                .map_err(|err| io::Error::other(err.to_string()))?;
            Ok::<(), io::Error>(())
        })
        .expect("running task should be accepted");
    wait_started(started_rx);
    let (accepted_tx, accepted_rx) = mpsc::channel();
    let (cancelled_tx, cancelled_rx) = mpsc::channel();

    pool.submit_job(PoolJob::with_accept(
        Box::new(move || {
            accepted_tx
                .send(())
                .expect("test should receive custom job acceptance");
        }),
        Box::new(|| panic!("queued custom job should not run")),
        Box::new(move || {
            cancelled_tx
                .send(())
                .expect("test should receive custom job cancellation");
        }),
    ))
    .expect("thread pool should accept queued custom job");

    accepted_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("custom job should be accepted");
    let report = pool.stop();
    assert_eq!(report.queued, 1);
    cancelled_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("queued custom job should be cancelled");
    release_tx
        .send(())
        .expect("blocking task should receive release signal");
    running.get().expect("running task should complete");
    pool.wait_termination();
}

#[test]
fn test_thread_pool_submit_wakes_prestarted_idle_worker() {
    let pool = ThreadPool::builder()
        .core_pool_size(1)
        .maximum_pool_size(1)
        .build()
        .expect("thread pool should be created");

    assert!(
        pool.prestart_core_thread()
            .expect("core worker should prestart")
    );
    super::mod_tests::wait_until(|| pool.stats().idle_workers == 1);
    let handle = pool
        .submit_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
        .expect("thread pool should accept callable");

    assert_eq!(handle.get().expect("callable should complete"), 42);
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_thread_pool_bounded_submit_queues_when_worker_busy() {
    let pool = ThreadPool::builder()
        .core_pool_size(1)
        .maximum_pool_size(1)
        .queue_capacity(4)
        .build()
        .expect("thread pool should be created");
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let running = pool
        .submit_tracked(move || {
            started_tx
                .send(())
                .expect("test should receive task start signal");
            release_rx
                .recv()
                .map_err(|err| io::Error::other(err.to_string()))?;
            Ok::<(), io::Error>(())
        })
        .expect("running task should be accepted");
    wait_started(started_rx);
    let queued = pool
        .submit_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
        .expect("queued task should be accepted");

    assert_eq!(pool.queued_count(), 1);
    release_tx
        .send(())
        .expect("blocking task should receive release signal");
    running.get().expect("running task should complete");
    assert_eq!(queued.get().expect("queued task should complete"), 42);
    pool.shutdown();
    pool.wait_termination();
}

#[cfg(not(loom))]
#[tokio::test]
async fn test_thread_pool_handle_can_be_awaited() {
    let pool = ThreadPool::new(2).expect("thread pool should be created");

    let handle = pool
        .submit_callable(ok_usize_task as fn() -> Result<usize, io::Error>)
        .expect("thread pool should accept callable");

    assert_eq!(handle.await.expect("handle should await result"), 42);
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_thread_pool_accessors_and_dynamic_settings() {
    let pool = ThreadPool::builder()
        .core_pool_size(0)
        .maximum_pool_size(2)
        .queue_capacity(1)
        .build()
        .expect("thread pool should be created");

    assert_eq!(pool.queued_count(), 0);
    assert_eq!(pool.running_count(), 0);
    assert_eq!(pool.live_worker_count(), 0);
    assert_eq!(pool.core_pool_size(), 0);
    assert_eq!(pool.maximum_pool_size(), 2);
    assert!(pool.set_core_pool_size(1).is_ok());
    assert!(pool.set_maximum_pool_size(3).is_ok());
    assert!(pool.set_keep_alive(Duration::from_millis(25)).is_ok());
    pool.allow_core_thread_timeout(true);
    assert_eq!(pool.core_pool_size(), 1);
    assert_eq!(pool.maximum_pool_size(), 3);
    assert!(matches!(
        pool.set_core_pool_size(4),
        Err(ExecutorServiceBuilderError::CorePoolSizeExceedsMaximum { .. }),
    ));
    assert!(matches!(
        pool.set_maximum_pool_size(0),
        Err(ExecutorServiceBuilderError::ZeroMaximumPoolSize),
    ));
    assert!(pool.set_core_pool_size(2).is_ok());
    assert!(matches!(
        pool.set_maximum_pool_size(1),
        Err(ExecutorServiceBuilderError::CorePoolSizeExceedsMaximum { .. }),
    ));
    assert!(matches!(
        pool.set_keep_alive(Duration::ZERO),
        Err(ExecutorServiceBuilderError::ZeroKeepAlive),
    ));
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_thread_pool_core_size_update_grows_next_submission() {
    let pool = ThreadPool::builder()
        .core_pool_size(1)
        .maximum_pool_size(2)
        .queue_capacity(1)
        .build()
        .expect("pool should build");
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let first = pool
        .submit_callable(move || {
            started_tx.send(()).expect("start signal should send");
            release_rx
                .recv()
                .map_err(|error| io::Error::other(error.to_string()))?;
            Ok::<(), io::Error>(())
        })
        .expect("first job should be accepted");
    wait_started(started_rx);
    pool.set_core_pool_size(2)
        .expect("core increase should succeed");
    let second = pool
        .submit_callable(|| Ok::<(), io::Error>(()))
        .expect("second job should be accepted");
    wait_until(|| pool.live_worker_count() == 2);
    release_tx.send(()).expect("first job should be released");
    first.get().expect("first job should complete");
    second.get().expect("second job should complete");
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_concurrent_core_size_updates_keep_values_within_bounds() {
    let pool = Arc::new(
        ThreadPool::builder()
            .core_pool_size(1)
            .maximum_pool_size(2)
            .build()
            .expect("thread pool should be created"),
    );
    let start = Barrier::new(3);
    let done = Barrier::new(3);
    std::thread::scope(|scope| {
        for core_pool_size in [1, 2] {
            let pool = Arc::clone(&pool);
            let start = &start;
            let done = &done;
            scope.spawn(move || {
                for _ in 0..5_000 {
                    start.wait();
                    pool.set_core_pool_size(core_pool_size)
                        .expect("valid core size");
                    done.wait();
                }
            });
        }
        for _ in 0..5_000 {
            start.wait();
            done.wait();
            assert!(matches!(pool.core_pool_size(), 1 | 2));
            assert!(pool.core_pool_size() <= pool.maximum_pool_size());
        }
    });
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_thread_pool_blocked_accept_does_not_hold_state_lock() {
    let pool = Arc::new(
        ThreadPool::builder()
            .pool_size(1)
            .prestart_core_threads()
            .build()
            .expect("thread pool should be created"),
    );
    super::mod_tests::wait_until(|| pool.stats().idle_workers == 1);
    let (accept_started_tx, accept_started_rx) = mpsc::channel();
    let (release_accept_tx, release_accept_rx) = mpsc::channel();
    let submit_pool = Arc::clone(&pool);
    let submit_thread = std::thread::spawn(move || {
        submit_pool.submit_job(PoolJob::with_accept(
            Box::new(move || {
                accept_started_tx
                    .send(())
                    .expect("test should receive accept start signal");
                release_accept_rx
                    .recv()
                    .expect("test should release accept callback");
            }),
            Box::new(|| {}),
            Box::new(|| panic!("accepted job should run after accept is released")),
        ))
    });
    accept_started_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("accept callback should start");
    let (stats_tx, stats_rx) = mpsc::channel();
    let stats_pool = Arc::clone(&pool);
    std::thread::spawn(move || {
        let stats = stats_pool.stats();
        stats_tx
            .send(stats.live_workers)
            .expect("test should receive stats snapshot");
    });

    assert_eq!(
        stats_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("stats should not block on custom accept"),
        1,
    );
    release_accept_tx
        .send(())
        .expect("accept callback should receive release signal");
    submit_thread
        .join()
        .expect("submit caller should not panic")
        .expect("job should be accepted");
    pool.join();
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_thread_pool_direct_accept_can_reenter_pool_without_deadlock() {
    let pool = Arc::new(ThreadPool::new(1).expect("thread pool should be created"));
    let callback_pool = Arc::clone(&pool);
    let (result_tx, result_rx) = mpsc::channel();
    let submit_pool = Arc::clone(&pool);
    std::thread::spawn(move || {
        let result = submit_pool.submit_job(PoolJob::with_accept(
            Box::new(move || {
                let _ = callback_pool.stats();
            }),
            Box::new(|| {}),
            Box::new(|| {}),
        ));
        result_tx
            .send(result)
            .expect("test should receive submit result");
    });

    result_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("direct acceptance callback must not deadlock on the pool monitor")
        .expect("job should be accepted");
    pool.shutdown();
    pool.wait_termination();
}

#[test]
fn test_lazy_pool_keeps_worker_alive_during_acceptance() {
    let pool = Arc::new(
        ThreadPool::builder()
            .pool_size(1)
            .keep_alive(Duration::from_millis(10))
            .allow_core_thread_timeout(true)
            .build()
            .expect("pool should be created"),
    );
    let callback_pool = Arc::clone(&pool);
    let (ran_tx, ran_rx) = mpsc::channel();
    pool.submit_job(PoolJob::with_accept(
        Box::new(move || {
            wait_until(|| callback_pool.stats().idle_workers == 1);
            std::thread::sleep(Duration::from_millis(50));
        }),
        Box::new(move || ran_tx.send(()).expect("run signal")),
        Box::new(|| {}),
    ))
    .expect("job should be accepted");
    let run_result = ran_rx.recv_timeout(Duration::from_secs(1));
    let _report = pool.stop();
    pool.wait_termination();
    run_result.expect("accepted job must retain a worker while acceptance is in flight");
}

#[test]
fn test_lazy_pool_acceptance_runs_on_submitter_thread() {
    let pool = ThreadPool::new(1).expect("pool should be created");
    let acceptance_thread = Arc::new(Mutex::new(None));
    let callback_thread = Arc::clone(&acceptance_thread);
    let submitter_thread = std::thread::current().id();
    pool.submit_job(PoolJob::with_accept(
        Box::new(move || {
            *callback_thread.lock().expect("acceptance thread lock") =
                Some(std::thread::current().id());
        }),
        Box::new(|| {}),
        Box::new(|| panic!("accepted job should not be cancelled")),
    ))
    .expect("job should be accepted");
    let observed_thread = *acceptance_thread.lock().expect("acceptance thread lock");
    pool.shutdown();
    pool.wait_termination();
    assert_eq!(observed_thread, Some(submitter_thread));
}

/// Signals when a queued callback's captured value is released.
struct TicketDropProbe(mpsc::Sender<()>);

impl Drop for TicketDropProbe {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// Releases a blocked test callback when the test exits, including on panic.
struct ReleaseOnDrop(Option<mpsc::Sender<()>>);

impl ReleaseOnDrop {
    fn release(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.release();
    }
}

struct TicketDropGate {
    started: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}

impl Drop for TicketDropGate {
    fn drop(&mut self) {
        let _ = self.started.send(());
        let _ = self.release.recv_timeout(Duration::from_secs(10));
    }
}

/// Occupies the only worker until the returned sender releases it.
fn block_ticket_worker(pool: &ThreadPool) -> mpsc::Sender<()> {
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    pool.submit_job(PoolJob::new(
        Box::new(move || {
            started_tx.send(()).expect("worker starts");
            release_rx.recv().expect("worker released");
        }),
        Box::new(|| {}),
    ))
    .expect("blocker accepted");
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker starts");
    release_tx
}

#[test]
fn test_ticket_cancel_releases_capture_capacity_and_preserves_fifo() {
    let pool = ThreadPool::builder()
        .pool_size(1)
        .queue_capacity(1)
        .build()
        .expect("pool builds");
    let release = block_ticket_worker(&pool);
    let (drop_tx, drop_rx) = mpsc::channel();
    let probe = TicketDropProbe(drop_tx);
    let (cancel_tx, cancel_rx) = mpsc::channel();
    let (job, ticket) = pool.prepare_cancellable_job(
        Box::new(|| {}),
        Box::new(move || drop(probe)),
        Box::new(move || cancel_tx.send(()).expect("cancellation observed")),
    );
    assert!(
        !ticket.cancel_queued(),
        "unaccepted jobs cannot be cancelled"
    );
    pool.submit_job(job).expect("ticket job accepted");
    assert!(matches!(
        pool.submit_job(PoolJob::new(Box::new(|| {}), Box::new(|| {}))),
        Err(qubit_thread_pool::PoolJobSubmissionError::Rejected(
            qubit_executor::service::SubmissionError::Saturated
        ))
    ));
    assert!(ticket.cancel_queued());
    drop_rx
        .try_recv()
        .expect("capture dropped before cancellation returns");
    cancel_rx
        .try_recv()
        .expect("callback ran before cancellation returns");
    assert!(!ticket.cancel_queued());
    assert_eq!(pool.stats().queued_tasks, 0);
    assert_eq!(pool.stats().cancelled_tasks, 1);
    pool.submit_job(PoolJob::new(Box::new(|| {}), Box::new(|| {})))
        .expect("capacity immediately reusable");
    release.send(()).expect("release blocker");
    pool.shutdown();
    assert!(pool.wait_termination_timeout(Duration::from_secs(2)));
    assert_eq!(pool.stats().completed_tasks, 2);
}

#[test]
fn test_ticket_cancel_reservation_and_capture_drop_hold_capacity_and_termination() {
    let pool = Arc::new(
        ThreadPool::builder()
            .pool_size(1)
            .queue_capacity(1)
            .build()
            .expect("pool builds"),
    );
    let (worker_started_tx, worker_started_rx) = mpsc::channel();
    let (release_worker_tx, release_worker_rx) = mpsc::channel();
    let mut release_worker = ReleaseOnDrop(Some(release_worker_tx));
    let (worker_done_tx, worker_done_rx) = mpsc::channel();
    pool.submit_job(PoolJob::new(
        Box::new(move || {
            worker_started_tx.send(()).expect("blocker starts");
            let _ = release_worker_rx.recv_timeout(Duration::from_secs(10));
            worker_done_tx.send(()).expect("blocker finishes");
        }),
        Box::new(|| {}),
    ))
    .expect("worker blocker accepted");
    worker_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker blocker starts");

    let (cancel_started_tx, cancel_started_rx) = mpsc::channel();
    let (release_cancel_tx, release_cancel_rx) = mpsc::channel();
    let mut release_cancel = ReleaseOnDrop(Some(release_cancel_tx));
    let (drop_started_tx, drop_started_rx) = mpsc::channel();
    let (release_drop_tx, release_drop_rx) = mpsc::channel();
    let mut release_drop = ReleaseOnDrop(Some(release_drop_tx));
    let drop_gate = TicketDropGate {
        started: drop_started_tx,
        release: release_drop_rx,
    };
    let (job, ticket) = pool.prepare_cancellable_job(
        Box::new(|| {}),
        Box::new(move || drop(drop_gate)),
        Box::new(move || {
            cancel_started_tx.send(()).expect("cancel callback starts");
            let _ = release_cancel_rx.recv_timeout(Duration::from_secs(10));
        }),
    );
    pool.submit_job(job).expect("ticket job accepted");

    let cancel_pool = Arc::clone(&pool);
    let (cancel_result_tx, cancel_result_rx) = mpsc::channel();
    let cancel = std::thread::spawn(move || {
        cancel_result_tx
            .send(ticket.cancel_queued())
            .expect("cancellation result sent");
    });
    cancel_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("cancel callback enters its gate");
    release_worker.release();
    worker_done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("worker blocker finishes");

    let result = cancel_pool.submit_job(PoolJob::new(Box::new(|| {}), Box::new(|| {})));
    assert!(
        matches!(
            &result,
            Err(qubit_thread_pool::PoolJobSubmissionError::Rejected(
                qubit_executor::service::SubmissionError::Saturated
            ))
        ),
        "capacity stays held during the cancel callback: {result:?}"
    );

    let (join_started_tx, join_started_rx) = mpsc::channel();
    let (join_done_tx, join_done_rx) = mpsc::channel();
    let join_pool = Arc::clone(&pool);
    let join = std::thread::spawn(move || {
        join_started_tx.send(()).expect("join waiter starts");
        join_pool.join();
        join_done_tx.send(()).expect("join waiter completes");
    });
    join_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("join waiter starts");
    assert!(
        matches!(
            join_done_rx.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "join waits for the cancel callback"
    );

    release_cancel.release();
    drop_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("captured run value enters its Drop gate");
    let result = cancel_pool.submit_job(PoolJob::new(Box::new(|| {}), Box::new(|| {})));
    assert!(
        matches!(
            &result,
            Err(qubit_thread_pool::PoolJobSubmissionError::Rejected(
                qubit_executor::service::SubmissionError::Saturated
            ))
        ),
        "capacity stays held while the run capture is dropped: {result:?}"
    );
    pool.shutdown();
    assert!(
        matches!(
            join_done_rx.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "join waits for captured-value Drop"
    );
    assert!(
        matches!(cancel_result_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "ticket cancellation is not published before captured-value Drop ends"
    );
    assert!(
        !pool.wait_termination_timeout(Duration::from_millis(50)),
        "termination waits while captured-value Drop is gated"
    );

    release_drop.release();
    assert!(
        cancel_result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cancellation completes")
    );
    cancel.join().expect("cancellation thread joins");
    join_done_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("join completes after both gates release");
    join.join().expect("join waiter thread joins");
    assert!(pool.wait_termination_timeout(Duration::from_secs(2)));
    let stats = pool.stats();
    assert_eq!(stats.submitted_tasks, 2);
    assert_eq!(stats.completed_tasks, 1);
    assert_eq!(stats.cancelled_tasks, 1);
    assert_eq!(stats.queued_tasks, 0);
    assert_eq!(stats.running_tasks, 0);
}

#[test]
fn test_ticket_removal_preserves_remaining_fifo_order() {
    let pool = ThreadPool::new(1).expect("pool builds");
    let release = block_ticket_worker(&pool);
    let (order_tx, order_rx) = mpsc::channel();
    let mut tickets = Vec::new();
    for index in 0..5 {
        let order_tx = order_tx.clone();
        let (job, ticket) = pool.prepare_cancellable_job(
            Box::new(|| {}),
            Box::new(move || {
                order_tx.send(index).expect("record run order");
            }),
            Box::new(|| {}),
        );
        pool.submit_job(job).expect("job accepted");
        tickets.push(ticket);
    }
    assert!(tickets[2].cancel_queued());
    release.send(()).expect("release blocker");
    pool.shutdown();
    assert!(pool.wait_termination_timeout(Duration::from_secs(2)));
    assert_eq!(order_rx.try_iter().collect::<Vec<_>>(), vec![0, 1, 3, 4]);
}

#[test]
fn test_ticket_cancel_races_worker_claim_and_stop_once() {
    for stop in [false, true] {
        for _ in 0..32 {
            let pool = Arc::new(ThreadPool::new(1).expect("pool builds"));
            let release = block_ticket_worker(&pool);
            let (outcome_tx, outcome_rx) = mpsc::channel();
            let run_tx = outcome_tx.clone();
            let (job, ticket) = pool.prepare_cancellable_job(
                Box::new(|| {}),
                Box::new(move || run_tx.send("run").expect("run observed")),
                Box::new(move || outcome_tx.send("cancel").expect("cancel observed")),
            );
            pool.submit_job(job).expect("job accepted");
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let cancel_barrier = Arc::clone(&barrier);
            let (cancel_result_tx, cancel_result_rx) = mpsc::channel();
            std::thread::spawn(move || {
                cancel_barrier.wait();
                cancel_result_tx
                    .send(ticket.cancel_queued())
                    .expect("cancel result");
            });
            let action_barrier = Arc::clone(&barrier);
            let action_pool = Arc::clone(&pool);
            let action_release = release.clone();
            let (action_tx, action_rx) = mpsc::channel();
            std::thread::spawn(move || {
                action_barrier.wait();
                if stop {
                    let _report = action_pool.stop();
                } else {
                    action_release.send(()).expect("release worker");
                }
                action_tx.send(()).expect("competing action result");
            });
            barrier.wait();
            action_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("competing action finishes");
            let cancelled = cancel_result_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("canceller finishes");
            if stop {
                release.send(()).expect("release worker");
            }
            pool.shutdown();
            assert!(pool.wait_termination_timeout(Duration::from_secs(2)));
            let outcomes = outcome_rx.try_iter().collect::<Vec<_>>();
            assert_eq!(outcomes.len(), 1);
            if cancelled {
                assert_eq!(outcomes, vec!["cancel"]);
            }
            let stats = pool.stats();
            assert_eq!(stats.queued_tasks, 0);
            assert_eq!(stats.running_tasks, 0);
            assert_eq!(
                stats.completed_tasks + stats.cancelled_tasks,
                stats.submitted_tasks
            );
        }
    }
}

#[test]
fn test_ticket_worker_claim_wins_before_cancellation() {
    let pool = Arc::new(ThreadPool::new(1).expect("pool builds"));
    let (run_tx, run_rx) = mpsc::channel();
    let (release_run_tx, release_run_rx) = mpsc::channel();
    let (job, ticket) = pool.prepare_cancellable_job(
        Box::new(|| {}),
        Box::new(move || {
            run_tx.send(()).expect("run started");
            release_run_rx.recv().expect("run released");
        }),
        Box::new(|| panic!("claimed job must not be cancelled")),
    );
    pool.submit_job(job).expect("job accepted");
    run_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("run starts before cancellation");
    assert!(!ticket.cancel_queued());
    release_run_tx.send(()).expect("release run");
    pool.shutdown();
    assert!(pool.wait_termination_timeout(Duration::from_secs(2)));
    assert_eq!(pool.stats().completed_tasks, 1);
    assert_eq!(pool.stats().cancelled_tasks, 0);
}

#[test]
fn test_ticket_stop_claim_wins_before_ticket_cancellation() {
    let pool = Arc::new(ThreadPool::new(1).expect("pool builds"));
    let release_worker = block_ticket_worker(&pool);
    let (cancel_started_tx, cancel_started_rx) = mpsc::channel();
    let (release_cancel_tx, release_cancel_rx) = mpsc::channel();
    let (job, ticket) = pool.prepare_cancellable_job(
        Box::new(|| {}),
        Box::new(|| panic!("stopped job must not run")),
        Box::new(move || {
            cancel_started_tx
                .send(())
                .expect("stop cancellation starts");
            release_cancel_rx
                .recv()
                .expect("stop cancellation released");
        }),
    );
    pool.submit_job(job).expect("job accepted");
    let stop_pool = Arc::clone(&pool);
    let stop = std::thread::spawn(move || stop_pool.stop());
    cancel_started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("stop owns cancellation");
    assert!(
        !ticket.cancel_queued(),
        "ticket must lose after stop claims the entry"
    );
    release_cancel_tx
        .send(())
        .expect("release stop cancellation");
    let report = stop.join().expect("stop joins");
    assert_eq!(report.cancelled, 1);
    release_worker.send(()).expect("release worker");
    assert!(pool.wait_termination_timeout(Duration::from_secs(2)));
    assert_eq!(
        pool.stats().completed_tasks + pool.stats().cancelled_tasks,
        pool.stats().submitted_tasks
    );
}

#[test]
fn test_ticket_cancel_during_accept_waits_and_releases_captures() {
    let pool = Arc::new(ThreadPool::new(1).expect("pool builds"));
    let release_worker = block_ticket_worker(&pool);
    let (accepted_tx, accepted_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (drop_tx, drop_rx) = mpsc::channel();
    let probe = TicketDropProbe(drop_tx);
    let (cancel_tx, cancel_rx) = mpsc::channel();
    let (job, ticket) = pool.prepare_cancellable_job(
        Box::new(move || {
            accepted_tx.send(()).expect("acceptance starts");
            release_rx.recv().expect("acceptance released");
        }),
        Box::new(move || drop(probe)),
        Box::new(move || cancel_tx.send(()).expect("cancel observed")),
    );
    let submit_pool = Arc::clone(&pool);
    let (submitted_tx, submitted_rx) = mpsc::channel();
    std::thread::spawn(move || {
        submitted_tx
            .send(submit_pool.submit_job(job))
            .expect("submit result");
    });
    accepted_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("acceptance starts");
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let cancel_barrier = Arc::clone(&barrier);
    let (cancel_result_tx, cancel_result_rx) = mpsc::channel();
    std::thread::spawn(move || {
        cancel_barrier.wait();
        cancel_result_tx
            .send(ticket.cancel_queued())
            .expect("cancel result");
    });
    barrier.wait();
    release_tx.send(()).expect("release acceptance");
    assert!(
        cancel_result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("canceller finishes")
    );
    submitted_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("submitter finishes")
        .expect("job accepted");
    drop_rx.try_recv().expect("capture released");
    cancel_rx.try_recv().expect("cancel callback completed");
    assert_eq!(pool.stats().queued_tasks, 0);
    release_worker.send(()).expect("release worker");
    pool.shutdown();
    assert!(pool.wait_termination_timeout(Duration::from_secs(2)));
}

#[test]
fn test_ticket_acceptance_panic_and_rejection_never_cancel() {
    let pool = ThreadPool::new(1).expect("pool builds");
    let (job, ticket) = pool.prepare_cancellable_job(
        Box::new(|| panic!("acceptance fails")),
        Box::new(|| panic!("must not run")),
        Box::new(|| panic!("must not cancel")),
    );
    assert_eq!(
        pool.submit_job(job),
        Err(qubit_thread_pool::PoolJobSubmissionError::AcceptancePanicked)
    );
    assert!(!ticket.cancel_queued());
    assert_eq!(pool.stats().submitted_tasks, 0);
    let (job, ticket) = pool.prepare_cancellable_job(
        Box::new(|| panic!("must not accept")),
        Box::new(|| {}),
        Box::new(|| {}),
    );
    pool.shutdown();
    assert!(pool.submit_job(job).is_err());
    assert!(!ticket.cancel_queued());
    assert!(pool.wait_termination_timeout(Duration::from_secs(2)));
}

#[test]
fn test_ticket_cancel_callback_can_submit_to_same_queue() {
    let pool = Arc::new(ThreadPool::new(1).expect("pool builds"));
    let release = block_ticket_worker(&pool);
    let cancel_pool = Arc::clone(&pool);
    let (job, ticket) = pool.prepare_cancellable_job(
        Box::new(|| {}),
        Box::new(|| {}),
        Box::new(move || {
            cancel_pool
                .submit_job(PoolJob::new(Box::new(|| {}), Box::new(|| {})))
                .expect("reentrant submit");
        }),
    );
    pool.submit_job(job).expect("accepted");
    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || done_tx.send(ticket.cancel_queued()).expect("cancel result"));
    assert!(
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("queue lock released before callback")
    );
    release.send(()).expect("release worker");
    pool.shutdown();
    assert!(pool.wait_termination_timeout(Duration::from_secs(2)));
}

/// A run capture whose destructor exercises the cancellation unwind boundary.
struct TicketPanickingDrop;

impl Drop for TicketPanickingDrop {
    fn drop(&mut self) {
        panic!("cancelled run capture destructor panicked");
    }
}

#[test]
fn test_ticket_cancel_contains_run_capture_drop_panic_and_finishes_accounting() {
    let pool = ThreadPool::builder()
        .pool_size(1)
        .queue_capacity(1)
        .build()
        .expect("pool builds");
    let release = block_ticket_worker(&pool);
    let (cancel_tx, cancel_rx) = mpsc::channel();
    let capture = TicketPanickingDrop;
    let (job, ticket) = pool.prepare_cancellable_job(
        Box::new(|| {}),
        Box::new(move || drop(capture)),
        Box::new(move || cancel_tx.send(()).expect("cancellation observed")),
    );
    pool.submit_job(job).expect("ticket job accepted");
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ticket.cancel_queued()));
    release.send(()).expect("release blocker");
    pool.shutdown();
    assert!(
        result.is_ok(),
        "capture Drop panic must remain inside the job boundary"
    );
    assert!(result.expect("cancellation does not unwind"));
    assert!(!ticket.cancel_queued(), "cancellation remains one-shot");
    cancel_rx
        .try_recv()
        .expect("cancellation callback ran once");
    assert!(cancel_rx.try_recv().is_err());
    assert!(pool.wait_termination_timeout(Duration::from_secs(2)));
    let stats = pool.stats();
    assert_eq!(stats.submitted_tasks, 2);
    assert_eq!(stats.completed_tasks, 1);
    assert_eq!(stats.cancelled_tasks, 1);
    assert_eq!(stats.queued_tasks, 0);
    assert_eq!(stats.running_tasks, 0);
}
