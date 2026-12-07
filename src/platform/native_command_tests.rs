#![cfg(target_os = "linux")]

use super::*;
use std::{
    fs,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

fn run_shell(pool: &CommandPool, script: &str, timeout: Duration) -> Result<String, PlatformError> {
    run_in_pool(pool, Path::new("/bin/sh"), &["-c", script], timeout)
}

fn assert_reusable(pool: &CommandPool) {
    assert_eq!(pool.in_flight_count(), 0);
    assert_eq!(
        run_shell(pool, "printf reusable", Duration::from_secs(1)).unwrap(),
        "reusable",
    );
    assert_eq!(pool.in_flight_count(), 0);
}

#[test]
fn actual_native_entry_accepts_a_successful_empty_reply() {
    let _registry = exclusive_registry_fixture();
    assert_eq!(run_command(Path::new("/bin/true"), &[]).unwrap(), "");
    quiesce_commands(Duration::ZERO).unwrap();
}

#[test]
fn complete_replies_accept_empty_output_and_utf8_split_across_reads() {
    let pool = CommandPool::new(MAX_COMMAND_SLOTS);
    assert_eq!(
        run_shell(&pool, "exit 0", Duration::from_secs(1)).unwrap(),
        "",
    );
    let output = run_shell(
        &pool,
        r"printf '\344'; sleep 0.02; printf '\275\240'; sleep 0.02; printf '\345\245\275'",
        Duration::from_secs(1),
    )
    .unwrap();
    assert_eq!(output, "\u{4f60}\u{597d}");
    assert_reusable(&pool);
}

#[test]
fn output_budget_accepts_the_exact_limit_and_rejects_one_more_byte() {
    let pool = CommandPool::new(MAX_COMMAND_SLOTS);
    let output = run_shell(
        &pool,
        &format!("exec head -c {MAX_OUTPUT_BYTES} /dev/zero"),
        Duration::from_secs(1),
    )
    .unwrap();
    assert_eq!(output.as_bytes(), vec![0_u8; MAX_OUTPUT_BYTES]);
    let error = run_shell(
        &pool,
        &format!("exec head -c {} /dev/zero", MAX_OUTPUT_BYTES + 1),
        Duration::from_secs(1),
    )
    .unwrap_err();
    assert!(matches!(error, PlatformError::Operation(_)));
    assert!(error.to_string().contains("budget"));
    assert_reusable(&pool);
}

#[test]
fn flooding_output_is_rejected_before_the_operation_deadline() {
    let pool = CommandPool::new(MAX_COMMAND_SLOTS);
    let started = Instant::now();
    let error = run_shell(
        &pool,
        &format!("exec head -c {} /dev/zero", MAX_OUTPUT_BYTES * 256),
        Duration::from_secs(2),
    )
    .unwrap_err();
    assert!(error.to_string().contains("budget"));
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_reusable(&pool);
}

#[test]
fn unsuccessful_status_and_invalid_utf8_do_not_return_partial_success() {
    let pool = CommandPool::new(MAX_COMMAND_SLOTS);
    for (script, reason) in [
        ("printf partial; exit 7", "rejected"),
        (r"printf '\377'", "UTF-8"),
    ] {
        let error = run_shell(&pool, script, Duration::from_secs(1)).unwrap_err();
        assert!(matches!(error, PlatformError::Operation(_)));
        assert!(error.to_string().contains(reason));
        assert_reusable(&pool);
    }
}

#[test]
fn a_timed_out_child_and_its_process_group_are_killed_and_release_slot() {
    let pool = CommandPool::new(MAX_COMMAND_SLOTS);
    let directory = tempfile::tempdir().unwrap();
    let descendant_pid = directory.path().join("descendant.pid");
    let script = format!(
        "sleep 30 & echo $! > '{}' ; wait",
        descendant_pid.display()
    );
    let started = Instant::now();
    let error = run_shell(&pool, &script, Duration::from_millis(150)).unwrap_err();
    assert!(error.to_string().contains("timed out"));
    assert!(started.elapsed() < Duration::from_secs(2));
    if let Ok(raw) = fs::read_to_string(&descendant_pid)
        && let Ok(pid) = raw.trim().parse::<libc::pid_t>()
    {
        thread::sleep(Duration::from_millis(30));
        // SAFETY: kill(pid, 0) checks liveness without delivering a signal.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "grandchild pid {pid} should have been killed");
    }
    assert_reusable(&pool);
}

#[test]
fn repeated_spawn_and_early_deadline_failures_do_not_consume_command_slots() {
    let pool = CommandPool::new(MAX_COMMAND_SLOTS);
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing-native-helper");
    for _ in 0..MAX_COMMAND_SLOTS * 4 {
        let error = run_in_pool(&pool, &missing, &[], Duration::from_secs(1)).unwrap_err();
        assert!(matches!(error, PlatformError::Io(_)));
        assert_eq!(pool.in_flight_count(), 0);
    }
    let marker = directory.path().join("must-not-start");
    let script = format!(": > '{}'", marker.display());
    assert!(run_shell(&pool, &script, Duration::ZERO).is_err());
    assert!(!marker.exists());
    assert_reusable(&pool);
}

#[test]
fn a_full_command_budget_rejects_new_work_without_spawning_or_queueing() {
    let pool = CommandPool::new(MAX_COMMAND_SLOTS);
    let directory = tempfile::tempdir().unwrap();
    let release = directory.path().join("release");
    let markers = (0..MAX_COMMAND_SLOTS)
        .map(|index| directory.path().join(format!("active-{index}")))
        .collect::<Vec<PathBuf>>();
    thread::scope(|scope| {
        let mut workers = Vec::new();
        for marker in &markers {
            let script = format!(
                ": > '{}'; while [ ! -e '{}' ]; do sleep 0.01; done; printf released",
                marker.display(),
                release.display(),
            );
            let pool = &pool;
            workers.push(scope.spawn(move || run_shell(pool, &script, Duration::from_secs(4))));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !markers.iter().all(|path| path.exists()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            markers.iter().all(|path| path.exists()),
            "All admitted helpers must be live"
        );
        assert_eq!(pool.in_flight_count(), MAX_COMMAND_SLOTS);
        let rejected_marker = directory.path().join("rejected-started");
        let rejected_script = format!(": > '{}'; printf unexpected", rejected_marker.display());
        let started = Instant::now();
        let error = run_shell(&pool, &rejected_script, Duration::from_secs(1)).unwrap_err();
        assert!(error.to_string().contains("capacity"));
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(!rejected_marker.exists());
        fs::write(&release, b"release").unwrap();
        for worker in workers {
            assert_eq!(worker.join().unwrap().unwrap(), "released");
        }
    });
    quiesce_pool(&pool, Duration::ZERO).unwrap();
    assert_reusable(&pool);
}
