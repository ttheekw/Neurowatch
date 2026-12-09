//! `nw-backend --version` and `--help` print and exit 0 at once, without
//! creating a settings file, data folder, database or log.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

/// Generous for a loaded CI machine; the backend itself takes milliseconds.
const QUICK: Duration = Duration::from_secs(5);

struct EmptyHome(PathBuf);

impl EmptyHome {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("nw-backend-cli-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }

    fn entries(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut stack = vec![self.0.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read temp dir") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    stack.push(path.clone());
                }
                found.push(path);
            }
        }
        found
    }
}

impl Drop for EmptyHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run the backend with `arg`, every folder it could use pointed into `home`.
fn run(home: &Path, arg: &str) -> (Output, Duration) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nw-backend"));
    command
        .arg(arg)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("APPDATA", home.join("AppData/Roaming"))
        .env("LOCALAPPDATA", home.join("AppData/Local"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_STATE_HOME", home.join(".local/state"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .env("NW_CONFIG", home.join("config.json"))
        .env("NW_IPC_ENDPOINT", home.join("nw.sock"))
        .env_remove("NW_SUPERVISED")
        .env_remove("NW_SERVICE_LOG_FILE");
    let started = Instant::now();
    let output = command.output().expect("run nw-backend");
    (output, started.elapsed())
}

fn assert_quick_success(home: &EmptyHome, arg: &str) -> String {
    let (output, elapsed) = run(&home.0, arg);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "nw-backend {arg}: {:?}\nstdout: {stdout}\nstderr: {stderr}",
        output.status
    );
    assert!(
        stderr.is_empty(),
        "nw-backend {arg} wrote to stderr: {stderr}"
    );
    assert!(elapsed < QUICK, "nw-backend {arg} took {elapsed:?}");
    assert_eq!(
        home.entries(),
        Vec::<PathBuf>::new(),
        "nw-backend {arg} created files"
    );
    stdout
}

#[test]
fn version_prints_one_line_and_touches_nothing() {
    let home = EmptyHome::new();
    let expected = format!("nw-backend {}\n", env!("CARGO_PKG_VERSION"));
    for arg in ["--version", "-V"] {
        assert_eq!(
            assert_quick_success(&home, arg),
            expected,
            "nw-backend {arg}"
        );
    }
}

#[test]
fn help_lists_the_options_and_touches_nothing() {
    let home = EmptyHome::new();
    for arg in ["--help", "-h"] {
        let stdout = assert_quick_success(&home, arg);
        assert!(stdout.starts_with("Usage: nw-backend"), "{stdout}");
        for option in ["--supervise", "--version", "--help"] {
            assert!(stdout.contains(option), "{option} missing: {stdout}");
        }
    }
}
