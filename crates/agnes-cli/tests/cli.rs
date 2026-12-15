use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

fn temp_dir() -> PathBuf {
    let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("agnes-cli-test-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("the temporary directory is created");
    std::fs::write(dir.join(".env"), "").expect("the temporary .env is written");
    dir
}

fn agnes(args: &[&str], cwd: &PathBuf) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_agnes"))
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("the CLI binary runs")
}

#[test]
fn runs_a_mock_turn_against_the_host_owned_session() {
    let dir = temp_dir();
    let output = agnes(&["--provider", "mock", "--print", "hi"], &dir);
    std::fs::remove_dir_all(&dir).expect("the temporary directory is removed");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hi");
}

#[test]
fn stream_json_emits_events_and_a_finished_line() {
    let dir = temp_dir();
    let output = agnes(
        &[
            "--provider",
            "mock",
            "--print",
            "--output-format",
            "stream-json",
            "hi",
        ],
        &dir,
    );
    std::fs::remove_dir_all(&dir).expect("the temporary directory is removed");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    let lines: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is a JSON object"))
        .collect();
    assert!(lines.iter().any(|line| line["type"] == "session_started"));
    let last = lines.last().expect("the stream ends with a terminal line");
    assert_eq!(last["type"], "finished");
    assert_eq!(last["final_text"], "hi");
}
