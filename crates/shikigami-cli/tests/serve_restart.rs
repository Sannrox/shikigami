//! A killed `shikigami serve` and its restart on the same state directory.

use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::cargo::cargo_bin_cmd;
use serde_json::Value;
use tempfile::tempdir;

/// Kills the daemon when an assertion fails before the test does.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn files(directory: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(directory)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Both jobs are inside a model turn when the daemon dies. The restarted one
/// runs the plain job again and archives the one that names a logical
/// operation, because its first run may already have applied it.
#[test]
fn restart_settles_jobs_claimed_by_a_killed_daemon() {
    let dir = tempdir().unwrap();
    let queue = dir.path().join("state/queue");
    fs::create_dir_all(queue.join("inbox")).unwrap();
    fs::write(queue.join("inbox/plain.json"), r#"{"task":"plain"}"#).unwrap();
    fs::write(
        queue.join("inbox/operation.json"),
        r#"{"task":"operation","logical_operation_id":"op-1"}"#,
    )
    .unwrap();

    // Never accepts, so each turn waits for a response until the kill.
    let model = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = dir.path().join("shikigami.toml");
    fs::write(
        &config,
        format!(
            r#"version = 1
[governance]
adapter = "local"
[workspace]
adapter = "directory"
root = "{}"
[events]
adapter = "none"
[model]
adapter = "http"
base_url = "http://{}/v1"
model = "test-model"
api_key_env = "SERVE_RESTART_TEST_KEY"
"#,
            dir.path().join("work").display(),
            model.local_addr().unwrap()
        ),
    )
    .unwrap();
    let state = dir.path().join("state");
    let args = [
        "--config",
        config.to_str().unwrap(),
        "--state",
        state.to_str().unwrap(),
        "serve",
        "--poll-ms",
        "10",
    ];

    let mut first = Daemon(
        Command::new(assert_cmd::cargo::cargo_bin!("shikigami"))
            .current_dir(dir.path())
            .args(args)
            .args(["--concurrency", "2"])
            .env("SERVE_RESTART_TEST_KEY", "unused")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while files(&queue.join("processing")).len() < 2 {
        assert!(Instant::now() < deadline, "daemon claimed no jobs");
        assert!(first.0.try_wait().unwrap().is_none(), "daemon exited");
        std::thread::sleep(Duration::from_millis(10));
    }
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    assert_eq!(files(&queue.join("processing")).len(), 2);

    cargo_bin_cmd!("shikigami")
        .current_dir(dir.path())
        .env("SHIKIGAMI_MODEL_ADAPTER", "scripted")
        .args(args)
        .args(["--retry-limit", "1", "--max-jobs", "1"])
        .timeout(Duration::from_secs(30))
        .assert()
        .success();

    assert!(files(&queue.join("processing")).is_empty());
    assert!(files(&queue.join("inbox")).is_empty());
    let done = files(&queue.join("done"));
    let result = done
        .iter()
        .find(|name| name.ends_with(".result.json"))
        .expect("the plain job ran again");
    let result: Value =
        serde_json::from_slice(&fs::read(queue.join("done").join(result)).unwrap()).unwrap();
    assert_eq!(result["attempt"], 1);
    assert_eq!(
        files(&queue.join("failed")),
        ["operation.error.txt", "operation.json"]
    );
    let reason = fs::read_to_string(queue.join("failed/operation.error.txt")).unwrap();
    assert!(reason.contains("logical_operation_id"), "{reason}");
}

/// The first daemon runs a job whose shell child outlives it. While it lives a
/// second daemon is refused and changes nothing; right after `kill -9` a
/// restart is accepted although the child still runs.
#[cfg(unix)]
#[test]
fn a_daemon_owns_its_queue_until_it_dies() {
    /// The job's shell child, killed even when an assertion fails.
    struct Shell(libc::pid_t);
    impl Shell {
        fn is_alive(&self) -> bool {
            unsafe { libc::kill(self.0, 0) == 0 }
        }
    }
    impl Drop for Shell {
        fn drop(&mut self) {
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }

    let dir = tempdir().unwrap();
    let state = dir.path().join("state");
    let queue = state.join("queue");
    let pid_file = dir.path().join("shell.pid");
    fs::create_dir_all(queue.join("inbox")).unwrap();
    fs::write(queue.join("inbox/job.json"), r#"{"task":"sleep"}"#).unwrap();
    let command = format!(
        "echo $$ > '{0}.tmp' && mv '{0}.tmp' '{0}' && exec sleep 60",
        pid_file.display()
    );
    let bash = serde_json::json!({ "command": command }).to_string();
    let script = serde_json::json!([{"tool_calls": [{"name": "bash", "args_json": bash}]}]);
    let config = dir.path().join("shikigami.toml");
    fs::write(
        &config,
        format!(
            r#"version = 1
[governance]
adapter = "local"
[workspace]
adapter = "directory"
root = "{}"
[tools]
enabled = ["bash", "report"]
[events]
adapter = "none"
[model]
adapter = "scripted"
script_json = '''{script}'''
"#,
            dir.path().join("work").display(),
        ),
    )
    .unwrap();
    let args = [
        "--config",
        config.to_str().unwrap(),
        "--state",
        state.to_str().unwrap(),
        "serve",
    ];

    let mut first = Daemon(
        Command::new(assert_cmd::cargo::cargo_bin!("shikigami"))
            .current_dir(dir.path())
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while !pid_file.exists() {
        assert!(Instant::now() < deadline, "the job started no shell");
        assert!(first.0.try_wait().unwrap().is_none(), "daemon exited");
        std::thread::sleep(Duration::from_millis(10));
    }
    let pid = fs::read_to_string(&pid_file).unwrap();
    let shell = Shell(pid.trim().parse().unwrap());
    let claimed = files(&queue.join("processing"));
    assert_eq!(claimed.len(), 1);

    // `--max-jobs 0` settles orphans and exits.
    let start = || {
        cargo_bin_cmd!("shikigami")
            .current_dir(dir.path())
            .args(args)
            .args(["--max-jobs", "0"])
            .timeout(Duration::from_secs(30))
            .assert()
    };
    let refused = start().failure().code(1);
    let stderr = String::from_utf8_lossy(&refused.get_output().stderr).into_owned();
    assert!(stderr.contains("another serve daemon"), "{stderr}");
    assert!(stderr.contains(queue.to_str().unwrap()), "{stderr}");
    assert_eq!(files(&queue.join("processing")), claimed);
    assert!(first.0.try_wait().unwrap().is_none(), "first daemon died");
    assert!(shell.is_alive(), "the running job was disturbed");

    first.0.kill().unwrap();
    first.0.wait().unwrap();
    start().success();
    assert!(shell.is_alive(), "the child must outlive the daemon");
    assert!(files(&queue.join("processing")).is_empty());
    assert_eq!(files(&queue.join("failed")), ["job.error.txt", "job.json"]);
}
