//! Alone in its binary: after `remove_temporaries` this process can never lock again.

use xgit_core::interrupt::remove_temporaries;
use xgit_core::lockfile::{Lock, LockOptions};

#[test]
fn a_signal_removes_held_locks_but_not_committed_files() {
    let directory = std::env::temp_dir().join(format!("xgit-interrupt-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let options = LockOptions { record_pid: true, ..Default::default() };
    Lock::acquire(&directory.join("done"), options).unwrap().commit().unwrap();
    let held = Lock::acquire(&directory.join("held"), options).unwrap();
    remove_temporaries();
    let left: Vec<_> = std::fs::read_dir(&directory).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["done"]);
    std::mem::forget(held);
    std::fs::remove_dir_all(directory).unwrap();
}
