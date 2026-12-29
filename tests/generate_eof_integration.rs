//! `feluda generate` must exit cleanly with an error message on stderr when stdin ends (#338).

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

fn setup_offline_project() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();

    fs::write(
        root.join("package.json"),
        "{\n  \"name\": \"app\",\n  \"version\": \"1.0.0\",\n  \"dependencies\": {\n    \"left-pad\": \"1.3.0\"\n  }\n}\n",
    )
    .unwrap();
    let dep_dir = root.join("node_modules/left-pad");
    fs::create_dir_all(&dep_dir).unwrap();
    fs::write(
        dep_dir.join("package.json"),
        "{\n  \"name\": \"left-pad\",\n  \"version\": \"1.3.0\",\n  \"license\": \"MIT\"\n}\n",
    )
    .unwrap();

    temp
}

fn generate_cmd(root: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_feluda"));
    cmd.env("FELUDA_CLEARLYDEFINED_ENABLED", "false")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .current_dir(root)
        .arg("generate")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

#[test]
fn generate_exits_with_error_on_eof_stdin() {
    let temp = setup_offline_project();
    let output = generate_cmd(temp.path())
        .stdin(Stdio::null())
        .output()
        .expect("failed to run feluda generate");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(stderr.contains('❌'), "stderr missing ❌: {stderr}");
    assert!(
        stderr.contains("echo \"1\" | feluda generate"),
        "stderr missing usage hint: {stderr}"
    );
    assert!(!temp.path().join("NOTICE").exists());
    assert!(!temp.path().join("THIRD_PARTY_LICENSES").exists());
}

#[test]
fn generate_exits_with_error_on_invalid_stdin_followed_by_eof() {
    let temp = setup_offline_project();
    let mut child = generate_cmd(temp.path())
        .stdin(Stdio::piped())
        .spawn()
        .expect("failed to spawn feluda generate");
    child.stdin.as_mut().unwrap().write_all(b"x\n").unwrap();
    let output = child
        .wait_with_output()
        .expect("failed to wait for feluda generate");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(stderr.contains('❌'), "stderr missing ❌: {stderr}");
    assert!(
        stderr.contains("echo \"1\" | feluda generate"),
        "stderr missing usage hint: {stderr}"
    );
    assert!(!temp.path().join("NOTICE").exists());
    assert!(!temp.path().join("THIRD_PARTY_LICENSES").exists());
}
