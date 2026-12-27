//! Shared by the end-to-end tests.

// Each test binary uses only some of this.
#![allow(dead_code)]

use std::io;
use std::process::{Child, Command};
use std::thread::sleep;
use std::time::Duration;

/// Put the previous generation just outside the wrapper's two-second
/// timestamp slack, still well inside its running-program grace period.
/// Leave sources, fingerprints and the linked executable untouched.
pub fn age_objects(target: &std::path::Path, name: &str) {
    use std::fs::{self, File, FileTimes};
    let modified = std::time::SystemTime::now() - Duration::from_secs(5);
    let mut pending = vec![target.to_path_buf()];
    let mut aged = 0;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            let file = entry.file_name();
            let file = file.to_string_lossy();
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file()
                && file.starts_with(name)
                && (file.ends_with(".rcgu.o") || file.ends_with(".rcgu.dwo"))
            {
                File::open(entry.path())
                    .unwrap()
                    .set_times(FileTimes::new().set_modified(modified))
                    .unwrap();
                aged += 1;
            }
        }
    }
    assert!(aged > 0, "no {name} debug objects to age");
}

/// Variables with which git picks a repository other than the one its
/// working directory is in. Git sets them for the hooks and `rebase --exec`
/// commands it runs; a test started from one must not act on that
/// repository.
pub const GIT_REPO_VARS: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_PREFIX",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
];

/// Removes [`GIT_REPO_VARS`] from `command`'s environment.
pub fn isolate_from_git(command: &mut Command) -> &mut Command {
    for var in GIT_REPO_VARS {
        command.env_remove(var);
    }
    command
}

/// Spawns `command`, retrying while Linux reports its program busy. A
/// program file can't be run while any process has it open for writing, and
/// a test thread that forks just as another copies a program carries the
/// copy's open handle until its child execs.
pub fn spawn_retrying(command: &mut Command) -> Child {
    for _ in 0..100 {
        match command.spawn() {
            Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy => {
                sleep(Duration::from_millis(20));
            }
            spawned => return spawned.unwrap(),
        }
    }
    command.spawn().unwrap()
}
