//! Failure semantics for the native capacity harness's simulated editors.

use std::io;
use std::path::Path;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

#[path = "../examples/worktree_stress/support.rs"]
mod support;

use support::{
    classify_startup, daemon_exit_report, finalize_pass_flag, graph_proves_equivalence,
    index_history, latency_summary, require_ipc_probe, retry_file_operation, too_slow,
    ProbeAdmission, ProbesStalled, StartBarrier, StartupDecision, DAEMON_EXIT_LOG_TAIL_BYTES,
    MEDIAN_EXCHANGE_LIMIT_MS, PROBE_STALL_SECONDS,
};

fn windows_error(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

#[test]
fn transient_sharing_retries_without_dropping_the_edit() {
    let pending = Mutex::new(vec![
        Err(windows_error(32)),
        Err(windows_error(5)),
        Ok("saved"),
    ]);
    let retries = AtomicUsize::new(0);
    let result = retry_file_operation(
        || {
            let mut pending = pending.lock().expect("pending");
            pending.remove(0)
        },
        true,
        5.0,
        || {
            retries.fetch_add(1, Ordering::Relaxed);
        },
    )
    .expect("edit lands");
    assert_eq!(result, "saved");
    assert_eq!(retries.load(Ordering::Relaxed), 2);
    assert!(pending.lock().expect("pending").is_empty());
}

#[test]
fn permanent_denial_is_bounded_and_propagated() {
    let error = windows_error(5);
    let calls = AtomicUsize::new(0);
    let start = Instant::now();
    let caught = retry_file_operation(
        || {
            calls.fetch_add(1, Ordering::Relaxed);
            Err::<(), _>(io::Error::from_raw_os_error(5))
        },
        true,
        0.02,
        || {},
    )
    .expect_err("permanent denial must surface");
    assert_eq!(caught.raw_os_error(), error.raw_os_error());
    assert!(calls.load(Ordering::Relaxed) > 1);
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn zero_budget_and_other_errors_are_never_retried() {
    let cases: &[(bool, io::Error, f64)] = &[
        (false, windows_error(5), 5.0),
        (true, windows_error(2), 5.0),
        (true, io::Error::other("I/O failure, not WinError 5"), 5.0),
        (true, windows_error(33), 0.0),
    ];
    for (windows, error, budget) in cases {
        let calls = AtomicUsize::new(0);
        let raw = error.raw_os_error();
        let kind = error.kind();
        let caught = retry_file_operation(
            || {
                calls.fetch_add(1, Ordering::Relaxed);
                if let Some(code) = raw {
                    Err::<(), _>(io::Error::from_raw_os_error(code))
                } else {
                    Err(io::Error::new(kind, "I/O failure, not WinError 5"))
                }
            },
            *windows,
            *budget,
            || {},
        )
        .expect_err("must not retry");
        if let Some(code) = raw {
            assert_eq!(caught.raw_os_error(), Some(code));
        } else {
            assert_eq!(caught.kind(), kind);
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn the_budget_cannot_be_disabled_or_made_unbounded() {
    for budget in [-1.0, 6.0, f64::INFINITY, f64::NAN] {
        let err = retry_file_operation(|| Ok(()), true, budget, || {}).expect_err("refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

#[test]
fn parallel_editors_cannot_create_unbounded_probe_processes() {
    let admission = Arc::new(ProbeAdmission::new(4, 30.0).expect("admission"));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let lock = Arc::new(Mutex::new(()));
    thread::scope(|scope| {
        let mut joins = Vec::new();
        for _ in 0..256 {
            let admission = Arc::clone(&admission);
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            let lock = Arc::clone(&lock);
            joins.push(scope.spawn(move || {
                admission
                    .run(|_| {
                        {
                            let _g = lock.lock().expect("peak");
                            let now = active.fetch_add(1, Ordering::Relaxed) + 1;
                            peak.fetch_max(now, Ordering::Relaxed);
                        }
                        thread::sleep(Duration::from_millis(2));
                        active.fetch_sub(1, Ordering::Relaxed);
                        Ok::<_, io::Error>(1)
                    })
                    .expect("probe")
            }));
        }
        let sum: usize = joins.into_iter().map(|j| j.join().expect("join")).sum();
        assert_eq!(sum, 256);
        assert!(peak.load(Ordering::Relaxed) <= 4);
        assert_eq!(admission.peak(), peak.load(Ordering::Relaxed));
        assert_eq!(active.load(Ordering::Relaxed), 0);
    });
}

#[test]
fn timeout_and_failure_do_not_leak_or_create_slots() {
    let admission = ProbeAdmission::new(1, 0.0).expect("admission");
    let inner = admission.run(|_| {
        match admission.run(|_| -> Result<(), io::Error> {
            panic!("over-admitted");
        }) {
            Err(err) if err.kind() == io::ErrorKind::TimedOut => {}
            other => panic!("expected admission timeout, got {other:?}"),
        }
        Err::<i32, io::Error>(io::Error::other("probe creation refused"))
    });
    let err = inner.expect_err("outer failure");
    assert_eq!(err.kind(), io::ErrorKind::Other);
    assert_eq!(admission.run(|_| Ok::<_, io::Error>(7)).expect("slot"), 7);
    assert_eq!(admission.peak(), 1);
}

/// CI's Windows runs failed with every daemon answering: 256 editors shared 8
/// slots at about 2 s a probe, so the last of them had to wait over a minute.
#[test]
fn a_long_queue_is_not_a_stall_while_probes_are_answered() {
    let admission = ProbeAdmission::new(1, 2.0).expect("admission");
    let waited = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..30 {
            scope.spawn(|| {
                admission
                    .run(|wait| {
                        thread::sleep(Duration::from_millis(100));
                        waited.lock().expect("waited").push(wait);
                        Ok::<_, io::Error>(())
                    })
                    .expect("an answered queue is served to its end")
            });
        }
    });
    let longest = waited.into_inner().expect("waited").into_iter().max();
    assert!(longest > Some(Duration::from_secs(2)), "{longest:?}");
}

/// Daemons that stop answering fail each probe at its own timeout. Those
/// failures must not keep the rest of the queue waiting for its turn to fail.
#[test]
fn probes_that_only_fail_stall_the_queue() {
    let admission = ProbeAdmission::new(1, 0.2).expect("admission");
    let ran = AtomicUsize::new(0);
    let stalled = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..40 {
            scope.spawn(|| {
                let error = admission
                    .run(|_| {
                        ran.fetch_add(1, Ordering::Relaxed);
                        thread::sleep(Duration::from_millis(150));
                        Err::<(), _>(io::Error::other("IPC exchange exceeded 30 seconds"))
                    })
                    .expect_err("nothing was answered");
                if error.kind() == io::ErrorKind::TimedOut {
                    stalled.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });
    let (ran, stalled) = (ran.into_inner(), stalled.into_inner());
    assert_eq!(ran + stalled, 40);
    assert!(
        stalled > 0,
        "all {ran} probes ran, one timeout after another"
    );
}

#[test]
fn slow_answers_fail_a_round_and_a_few_slow_ones_do_not() {
    let limit = MEDIAN_EXCHANGE_LIMIT_MS;
    assert_eq!(too_slow(&[]), None);
    assert_eq!(too_slow(&[10.0, limit, limit * 2.0]), None);
    let reason = too_slow(&[limit + 1.0, 10.0, limit + 2.0]).expect("slow");
    assert!(reason.contains("5001 ms"), "{reason}");
    // The stall limit cannot see these: each one is an answer in time.
    assert!(limit < PROBE_STALL_SECONDS * 1000.0);
}

#[test]
fn a_latency_summary_names_its_samples() {
    assert_eq!(latency_summary(Vec::new()), None);
    let summary = latency_summary((1..=100).rev().map(f64::from).collect()).expect("samples");
    assert_eq!(
        summary,
        serde_json::json!({"samples": 100, "p50": 51.0, "p95": 96.0, "max": 100.0})
    );
}

#[test]
fn unbounded_or_invalid_admission_is_refused() {
    for workers in [0, 33] {
        assert!(ProbeAdmission::new(workers, 1.0).is_err());
    }
    for timeout in [-1.0, 31.0, f64::INFINITY, f64::NAN] {
        assert!(ProbeAdmission::new(1, timeout).is_err());
    }
    let _ok: Result<(), ProbesStalled> = Ok(());
}

#[test]
fn windows_requires_ipc_probe_and_unix_does_not() {
    let probe = Path::new("/tmp/ipc_probe");
    require_ipc_probe(true, None).expect_err("Windows without a probe");
    require_ipc_probe(true, Some(probe)).expect("Windows with a probe");
    require_ipc_probe(false, None).expect("Unix without a probe");
    require_ipc_probe(false, Some(probe)).expect("Unix with a probe");
}

#[test]
fn an_empty_graph_cannot_prove_incremental_equals_cold() {
    assert!(!graph_proves_equivalence(0, 0));
    assert!(!graph_proves_equivalence(3, 0));
    assert!(!graph_proves_equivalence(0, 1));
    assert!(graph_proves_equivalence(1, 1));
}

#[test]
fn a_dead_child_is_not_ready_even_if_the_endpoint_still_exists() {
    assert_eq!(
        classify_startup(true, true, Some(true)),
        StartupDecision::Exited
    );
    assert_eq!(
        classify_startup(false, true, Some(true)),
        StartupDecision::Ready
    );
    assert_eq!(
        classify_startup(false, true, Some(false)),
        StartupDecision::Retry
    );
    assert_eq!(classify_startup(false, false, None), StartupDecision::Retry);
}

#[test]
fn a_failed_run_cannot_keep_a_passing_receipt() {
    assert!(finalize_pass_flag(true, false, false));
    assert!(!finalize_pass_flag(true, true, false));
    assert!(!finalize_pass_flag(true, false, true));
    assert!(!finalize_pass_flag(false, false, false));
}

#[test]
fn a_missing_editor_cannot_deadlock_the_start_barrier() {
    let barrier = StartBarrier::new(2, 0.05).expect("barrier");
    let start = Instant::now();
    let err = barrier.wait().expect_err("must time out");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(start.elapsed() < Duration::from_secs(2));
    let err = barrier.wait().expect_err("broken for the late party too");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
}

#[test]
fn timeout_zero_admission_refuses_a_second_slot_immediately() {
    let admission = ProbeAdmission::new(1, 0.0).expect("admission");
    let start = Instant::now();
    admission
        .run(|_| {
            let inner = admission.run(|_| -> Result<(), io::Error> { Ok(()) });
            assert_eq!(
                inner.expect_err("no spare slot").kind(),
                io::ErrorKind::TimedOut
            );
            Ok::<_, io::Error>(())
        })
        .expect("outer slot");
    assert!(start.elapsed() < Duration::from_millis(200));
}

#[test]
fn a_dead_daemon_is_reported_with_its_own_exit_and_log() {
    // CI's 128-daemon run failed three times as only "daemon 121 exited during
    // startup": no exit status, and log samples from daemons 0-3 instead.
    let mut log = Vec::new();
    for line in 0..400 {
        log.extend_from_slice(format!("early line {line}\n").as_bytes());
    }
    log.extend_from_slice(b"Error: Too many open files (os error 24)\n");
    let report = daemon_exit_report(121, "startup", "exit status: 1", &log);
    assert!(
        report.starts_with("daemon 121 exited during startup (exit status: 1)"),
        "{report}"
    );
    assert!(
        report.ends_with("Error: Too many open files (os error 24)"),
        "{report}"
    );
    assert!(
        !report.contains("early line 0\n"),
        "the tail is bounded: {report}"
    );
    let tail = report
        .split_once("its log ends:\n")
        .expect("a log section")
        .1;
    assert!(
        tail.len() <= DAEMON_EXIT_LOG_TAIL_BYTES,
        "{} bytes",
        tail.len()
    );
    assert!(
        tail.starts_with("early line "),
        "the tail starts on a whole line: {tail:.40}"
    );

    assert_eq!(
        daemon_exit_report(7, "resync", "signal: 9 (SIGKILL)", b"\n  \n"),
        "daemon 7 exited during resync (signal: 9 (SIGKILL)); its log is empty"
    );
    let unbroken = vec![b'x'; DAEMON_EXIT_LOG_TAIL_BYTES * 2];
    let report = daemon_exit_report(1, "startup", "exit status: 2", &unbroken);
    assert!(
        report.ends_with(&"x".repeat(DAEMON_EXIT_LOG_TAIL_BYTES)),
        "one long line keeps its window"
    );
}

/// The history a failure prints is read from a real store: a column read as the
/// wrong type would replace it with an error just when it is needed.
#[test]
fn the_index_history_reads_a_real_store() {
    let dir = std::env::temp_dir().join(format!("dm-history-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    let db = dir.join("devmap.sqlite");
    for name in ["first_name", "second_name"] {
        std::fs::write(
            tree.join("agent0.py"),
            format!("def {name}():\n    return 1\n"),
        )
        .unwrap();
        let built = std::process::Command::new(env!("CARGO_BIN_EXE_devmap"))
            .env("DEVMAP_AUTOSPAWN", "0")
            .args(["--json", "build", "--db"])
            .arg(&db)
            .arg(&tree)
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
    }
    let rows = index_history(&rusqlite::Connection::open(&db).unwrap()).unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows[0].contains("second_name") && rows[0].contains("to=None"),
        "{rows:?}"
    );
    assert!(
        rows[1].contains("first_name") && !rows[1].contains("to=None"),
        "{rows:?}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
