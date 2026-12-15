// =============================================================================
//    Copyright (c) 2025 - 2026 Haixing Hu.
//
//    SPDX-License-Identifier: Apache-2.0
//
//    Licensed under the Apache License, Version 2.0.
// =============================================================================
use std::io;
use std::sync::Arc;

use qubit_atomic::Atomic;
use qubit_executor::service::ExecutorService;
use qubit_thread_pool::FixedThreadPool;

/// Tests fixed workers execute submitted public tasks.
#[test]
fn test_fixed_worker_runs_public_submitted_task() {
    let pool = FixedThreadPool::new(2).expect("fixed thread pool should build");
    let counter = Arc::new(Atomic::<usize>::new(0));
    let mut handles = Vec::new();

    for _ in 0..8 {
        let counter = Arc::clone(&counter);
        handles.push(
            pool.submit_tracked(move || {
                counter.fetch_inc();
                Ok::<_, io::Error>(())
            })
            .expect("task should be accepted"),
        );
    }

    for handle in handles {
        handle.get().expect("task should complete successfully");
    }
    assert_eq!(counter.load_relaxed(), 8);

    pool.shutdown();
    pool.wait_termination();
}
