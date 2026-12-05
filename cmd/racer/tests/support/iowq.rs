//! Process-isolated io-wq observations shared by the two kernel tests.

use std::{io, path::PathBuf};

/// Run only this test in a fresh process, so all its io-wq helpers belong to
/// the tested submitter, not concurrently running tests' thread-local pools.
pub fn isolated() -> bool {
    const CHILD: &str = "RACER_TEST_IOWQ_CHILD";
    let current = std::thread::current();
    let name = current.name().expect("named test harness thread");
    if std::env::var(CHILD).is_ok_and(|child| child == name) {
        return true;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, name)
        .status()
        .unwrap();
    assert!(status.success(), "isolated io-wq test failed: {status}");
    false
}

fn is_worker(comm: &str) -> bool {
    // Linux names helpers with the owner's initial-namespace task ID. Neither
    // gettid nor the first NSpid entry necessarily exposes that ID: procfs may
    // itself be mounted in a nested PID namespace. Match any helper in this
    // isolated process instead, without interpreting the owner ID.
    comm.trim_end_matches('\n')
        .strip_prefix("iou-wrk-")
        .is_some_and(|tid| {
            !tid.is_empty()
                && tid.bytes().all(|byte| byte.is_ascii_digit())
                && tid.parse::<i32>().is_ok_and(|tid| tid > 0)
        })
}

fn allowed_cpus(status: &str) -> io::Result<&str> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .map(str::trim)
        .filter(|mask| !mask.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing helper CPU mask"))
}

fn read_live_task_file(path: PathBuf) -> io::Result<Option<String>> {
    read_live_task_file_with(|| std::fs::read_to_string(path))
}

fn read_live_task_file_with(
    read: impl FnOnce() -> io::Result<String>,
) -> io::Result<Option<String>> {
    match read() {
        // Idle helpers may exit while their proc entries are being read.
        // ESRCH can occur when the task exits after its file was opened.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            Ok(None)
        }
        result => result.map(Some),
    }
}

pub fn worker_masks() -> io::Result<Vec<String>> {
    let mut masks = Vec::new();
    for task in std::fs::read_dir("/proc/self/task")? {
        let path = task?.path();
        let Some(comm) = read_live_task_file(path.join("comm"))? else {
            continue;
        };
        if !is_worker(&comm) {
            continue;
        }
        let Some(status) = read_live_task_file(path.join("status"))? else {
            continue;
        };
        masks.push(allowed_cpus(&status)?.to_owned());
    }
    Ok(masks)
}

#[test]
fn disappeared_task_files_are_skipped() {
    for errno in [libc::ENOENT, libc::ESRCH] {
        assert_eq!(
            read_live_task_file_with(|| Err(io::Error::from_raw_os_error(errno))).unwrap(),
            None,
            "errno {errno}"
        );
    }
}

#[test]
fn other_task_file_read_errors_are_propagated() {
    for errno in [libc::EACCES, libc::EPERM, libc::EIO, libc::EINVAL] {
        assert_eq!(
            read_live_task_file_with(|| Err(io::Error::from_raw_os_error(errno)))
                .unwrap_err()
                .raw_os_error(),
            Some(errno)
        );
    }
    let error =
        read_live_task_file_with(|| Err(io::Error::other("unexpected read failure"))).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Other);
    assert_eq!(error.to_string(), "unexpected read failure");
}

#[test]
fn successful_task_file_reads_preserve_contents() {
    for contents in ["iou-wrk-123\n", "Cpus_allowed_list:\t3,8-10\n", ""] {
        assert_eq!(
            read_live_task_file_with(|| Ok(contents.to_owned())).unwrap(),
            Some(contents.to_owned())
        );
    }
}

#[test]
fn worker_names_do_not_depend_on_namespace_local_task_ids() {
    // These names still match when procfs exposes only a local owner ID of 2,
    // whether mounted in the initial namespace or a nested namespace.
    for comm in ["iou-wrk-900123\n", "iou-wrk-1", "iou-wrk-4194304\n"] {
        assert!(is_worker(comm), "{comm:?}");
    }
    assert_eq!(
        allowed_cpus("Name:\tiou-wrk-900123\nNSpid:\t7\nCpus_allowed_list:\t3,8-10\n").unwrap(),
        "3,8-10"
    );
}

#[test]
fn unrelated_and_malformed_worker_names_do_not_match() {
    for comm in [
        "",
        "test-thread\n",
        "iou-sqp-900123\n",
        "not-iou-wrk-12\n",
        "iou-wrk-",
        "iou-wrk-0\n",
        "iou-wrk--1\n",
        "iou-wrk-+1\n",
        "iou-wrk-12junk\n",
        "iou-wrk-2147483648\n",
    ] {
        assert!(!is_worker(comm), "{comm:?}");
    }
}

#[test]
fn missing_or_empty_helper_cpu_masks_are_errors() {
    for status in ["", "Cpus_allowed:\tff\n", "Cpus_allowed_list:\t\n"] {
        assert_eq!(
            allowed_cpus(status).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
    assert_eq!(allowed_cpus("Cpus_allowed_list:\t0\n").unwrap(), "0");
}
