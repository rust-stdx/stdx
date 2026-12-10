//! Interoperability test against a real OpenSSH agent.
//!
//! The test starts an isolated temporary agent, so it never touches the
//! developer's real `SSH_AUTH_SOCK`. It skips automatically when
//! `ssh-agent`, `ssh-keygen`, or `ssh-add` is unavailable, and fails normally
//! when the tools are present but the agent misbehaves.
//!
//! Run with:
//!
//! ```sh
//! cargo test -p ssh_agent --test real_agent -- --nocapture
//! ```

#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use ssh_agent::{AgentBuilder, RsaHash, SignOptions};

fn unique_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    // Unix socket paths are short on some platforms (notably macOS). Prefer
    // /tmp, which is short and exists on essentially every Unix system.
    let base = if Path::new("/tmp").is_dir() {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    base.join(format!("stdx-ssh-agent-{}-{nanos}", std::process::id()))
}

/// Cleans up the temporary agent and directory even if the test panics.
struct AgentGuard {
    pid: Option<u32>,
    socket: PathBuf,
    dir: PathBuf,
}

impl Drop for AgentGuard {
    fn drop(&mut self) {
        if self.pid.is_some() {
            let _ = Command::new("ssh-add")
                .arg("-D")
                .env("SSH_AUTH_SOCK", &self.socket)
                .output();
        }
        if let Some(pid) = self.pid {
            let _ = Command::new("kill").arg(pid.to_string()).output();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn command_exists(command: &str) -> bool {
    Command::new(command).arg("-h").output().is_ok()
}

fn run(command: &mut Command) -> String {
    let output = command.output().expect("failed to run command");
    assert!(
        output.status.success(),
        "command failed: {}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn agent_pid(output: &str) -> u32 {
    output
        .lines()
        .find_map(|line| line.strip_prefix("SSH_AGENT_PID="))
        .and_then(|value| value.split(';').next())
        .and_then(|value| value.trim().parse().ok())
        .expect("SSH_AGENT_PID in ssh-agent output")
}

#[tokio::test]
async fn lists_and_signs_with_real_openssh_agent() {
    for command in ["ssh-agent", "ssh-keygen", "ssh-add"] {
        if !command_exists(command) {
            eprintln!("skipping: {command} is not available");
            return;
        }
    }

    let dir = unique_dir();
    fs::create_dir_all(&dir).expect("create temporary directory");
    let socket = dir.join("agent.sock");
    let key = dir.join("id_ed25519");
    let rsa_key = dir.join("id_rsa");
    let ca_key = dir.join("ca");
    let cert_key = dir.join("cert_user");

    let mut guard = AgentGuard {
        pid: None,
        socket: socket.clone(),
        dir,
    };

    let output = run(Command::new("ssh-agent").arg("-a").arg(&socket));
    guard.pid = Some(agent_pid(&output));

    let result = run_test(&socket, &key, &rsa_key, &ca_key, &cert_key).await;
    result.expect("real agent test failed");
}

async fn run_test(
    socket: &Path,
    key: &Path,
    rsa_key: &Path,
    ca_key: &Path,
    cert_key: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    run(Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(key));
    run(Command::new("ssh-keygen")
        .args(["-q", "-t", "rsa", "-b", "2048", "-N", "", "-f"])
        .arg(rsa_key));
    run(Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(ca_key));
    run(Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(cert_key));

    let cert_public = cert_key.with_extension("pub");
    run(Command::new("ssh-keygen")
        .args(["-q", "-s"])
        .arg(ca_key)
        .args(["-I", "stdx-test", "-n", "tester"])
        .arg(&cert_public));

    let rsa_public = rsa_key.with_extension("pub");
    run(Command::new("ssh-keygen")
        .args(["-q", "-s"])
        .arg(ca_key)
        .args(["-I", "stdx-rsa-test", "-n", "tester"])
        .arg(&rsa_public));

    run(Command::new("ssh-add")
        .arg(key)
        .arg(rsa_key)
        .arg(cert_key)
        .env("SSH_AUTH_SOCK", socket));

    let mut agent = AgentBuilder::new(socket).connect().await?;
    let identities = agent.list_keys().await?;

    for algorithm in [
        "ssh-ed25519",
        "ssh-rsa",
        "ssh-ed25519-cert-v01@openssh.com",
        "ssh-rsa-cert-v01@openssh.com",
    ] {
        let identity = identities
            .iter()
            .find(|identity| identity.algorithm().as_str() == algorithm)
            .unwrap_or_else(|| panic!("{algorithm} identity in agent"));
        let data = b"real ssh-agent interop";
        let signature = agent.sign(identity, data).await?;
        signature.verify(identity, data)?;

        if algorithm == "ssh-rsa" {
            let signature = agent
                .sign_with_options(
                    identity,
                    data,
                    SignOptions {
                        rsa_hash: RsaHash::Sha1,
                        allow_algorithm_mismatch: false,
                    },
                )
                .await?;
            assert_eq!(signature.algorithm().as_str(), "ssh-rsa");
            signature.verify(identity, data)?;

            let signature = agent
                .sign_with_options(
                    identity,
                    data,
                    SignOptions {
                        rsa_hash: RsaHash::Sha256,
                        allow_algorithm_mismatch: false,
                    },
                )
                .await?;
            assert_eq!(signature.algorithm().as_str(), "rsa-sha2-256");
            signature.verify(identity, data)?;
        }
    }
    Ok(())
}
