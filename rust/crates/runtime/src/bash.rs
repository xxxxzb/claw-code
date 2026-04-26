use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::Command as TokioCommand;
use tokio::runtime::Builder;

use crate::lane_events::{LaneEvent, ShipMergeMethod, ShipProvenance};
use crate::sandbox::{
    build_linux_sandbox_command, resolve_sandbox_status_for_request, FilesystemIsolationMode,
    SandboxConfig, SandboxStatus,
};
use crate::ConfigLoader;

/// Input schema for the built-in bash execution tool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BashCommandInput {
    pub command: String,
    pub timeout: Option<u64>,
    pub description: Option<String>,
    #[serde(rename = "run_in_background")]
    pub run_in_background: Option<bool>,
    #[serde(rename = "dangerouslyDisableSandbox")]
    pub dangerously_disable_sandbox: Option<bool>,
    #[serde(rename = "namespaceRestrictions")]
    pub namespace_restrictions: Option<bool>,
    #[serde(rename = "isolateNetwork")]
    pub isolate_network: Option<bool>,
    #[serde(rename = "filesystemMode")]
    pub filesystem_mode: Option<FilesystemIsolationMode>,
    #[serde(rename = "allowedMounts")]
    pub allowed_mounts: Option<Vec<String>>,
    pub cwd: Option<String>,
}

/// Output returned from a bash tool invocation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BashCommandOutput {
    pub stdout: String,
    pub stderr: String,
    #[serde(rename = "rawOutputPath")]
    pub raw_output_path: Option<String>,
    pub interrupted: bool,
    #[serde(rename = "isImage")]
    pub is_image: Option<bool>,
    #[serde(rename = "backgroundTaskId")]
    pub background_task_id: Option<String>,
    #[serde(rename = "backgroundedByUser")]
    pub backgrounded_by_user: Option<bool>,
    #[serde(rename = "assistantAutoBackgrounded")]
    pub assistant_auto_backgrounded: Option<bool>,
    #[serde(rename = "dangerouslyDisableSandbox")]
    pub dangerously_disable_sandbox: Option<bool>,
    #[serde(rename = "returnCodeInterpretation")]
    pub return_code_interpretation: Option<String>,
    #[serde(rename = "noOutputExpected")]
    pub no_output_expected: Option<bool>,
    #[serde(rename = "structuredContent")]
    pub structured_content: Option<Vec<serde_json::Value>>,
    #[serde(rename = "persistedOutputPath")]
    pub persisted_output_path: Option<String>,
    #[serde(rename = "persistedOutputSize")]
    pub persisted_output_size: Option<u64>,
    #[serde(rename = "sandboxStatus")]
    pub sandbox_status: Option<SandboxStatus>,
}

/// Permission classification for bash commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BashPermissionLevel {
    /// Safe read-only operations: ls, cat, grep, find, wc, etc.
    ReadOnly,
    /// Writes within workspace: touch, mkdir, git, cargo, etc.
    WorkspaceWrite,
    /// Network operations: curl, wget, etc.
    NetworkAccess,
    /// Potentially dangerous: rm, sudo, chmod, chown, etc.
    DangerWrite,
    /// System-wide modifications: install, systemctl, etc.
    SystemModify,
    /// Package management: apt, brew, npm install, pip install, etc.
    PackageInstall,
    /// Full shell access: elevated privileges, pipe chains with sudo.
    FullAccess,
}

/// Classify a bash command into one of 7 permission levels.
pub fn classify_bash_command(command: &str) -> BashPermissionLevel {
    let cmd = command.trim();

    // Check for sudo / elevated privileges first
    if cmd.starts_with("sudo ") || cmd.contains("| sudo ") || cmd.contains("&& sudo ") {
        return BashPermissionLevel::FullAccess;
    }

    // Package managers
    for pkg in &[
        "apt ", "apt-get ", "brew ", "npm install", "pip install", "pip3 install",
        "cargo install", "gem install", "yum ", "dnf ", "pacman ", "zypper ",
    ] {
        if cmd.starts_with(pkg) || cmd.contains(&format!(" && {pkg}")) {
            return BashPermissionLevel::PackageInstall;
        }
    }

    // System modification
    for sys_cmd in &["systemctl ", "service ", "launchctl ", "reboot", "shutdown"] {
        if cmd.starts_with(sys_cmd) {
            return BashPermissionLevel::SystemModify;
        }
    }

    // Danger write
    for danger in &[
        "rm ", "rm -", "/bin/rm", "sudo", "chmod ", "chown ", "chgrp ",
        "mkfs.", "dd ", "> /dev/", "mkfs",
    ] {
        if cmd.starts_with(danger) {
            return BashPermissionLevel::DangerWrite;
        }
    }

    // Network access
    for net_cmd in &["curl ", "wget ", "nc ", "netcat ", "telnet ", "ssh ", "scp ", "rsync "] {
        if cmd.starts_with(net_cmd) {
            return BashPermissionLevel::NetworkAccess;
        }
    }

    // Workspace write
    for write_cmd in &[
        "touch ", "mkdir ", "cp ", "mv ", "git ", "cargo ", "go ", "rustc ",
        "npm ", "yarn ", "pnpm ", "bun ", "pip ", "python ", "node ", "echo ",
        "cat >", "> ", "tee ",
    ] {
        if cmd.starts_with(write_cmd) {
            return BashPermissionLevel::WorkspaceWrite;
        }
    }

    // Default: read-only
    BashPermissionLevel::ReadOnly
}

/// Executes a shell command with the requested sandbox settings.
pub fn execute_bash(input: BashCommandInput) -> io::Result<BashCommandOutput> {
    let cwd = resolve_cwd(input.cwd.as_deref())?;
    let sandbox_status = sandbox_status_for_input(&input, &cwd);

    if input.run_in_background.unwrap_or(false) {
        let mut child = prepare_command(&input.command, &cwd, &sandbox_status, false);
        let child = child
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;

        return Ok(BashCommandOutput {
            stdout: String::new(),
            stderr: String::new(),
            raw_output_path: None,
            interrupted: false,
            is_image: None,
            background_task_id: Some(child.id().to_string()),
            backgrounded_by_user: Some(false),
            assistant_auto_backgrounded: Some(false),
            dangerously_disable_sandbox: input.dangerously_disable_sandbox,
            return_code_interpretation: None,
            no_output_expected: Some(true),
            structured_content: None,
            persisted_output_path: None,
            persisted_output_size: None,
            sandbox_status: Some(sandbox_status),
        });
    }

    let runtime = Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(execute_bash_async(input, sandbox_status, cwd))
}

fn resolve_cwd(cwd: Option<&str>) -> io::Result<PathBuf> {
    match cwd {
        Some(dir) => {
            let path = Path::new(dir);
            if path.is_absolute() {
                path.canonicalize()
            } else {
                env::current_dir()?.join(path).canonicalize()
            }
        }
        None => env::current_dir(),
    }
}

/// Detect git push to main and emit ship provenance event
fn detect_and_emit_ship_prepared(command: &str) {
    let trimmed = command.trim();
    // Simple detection: git push with main/master
    if trimmed.contains("git push") && (trimmed.contains("main") || trimmed.contains("master")) {
        // Emit ship.prepared event
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let provenance = ShipProvenance {
            source_branch: get_current_branch().unwrap_or_else(|| "unknown".to_string()),
            base_commit: get_head_commit().unwrap_or_default(),
            commit_count: 0, // Would need to calculate from range
            commit_range: "unknown..HEAD".to_string(),
            merge_method: ShipMergeMethod::DirectPush,
            actor: get_git_actor().unwrap_or_else(|| "unknown".to_string()),
            pr_number: None,
        };
        let _event = LaneEvent::ship_prepared(format!("{}", now), &provenance);
        // Log to stderr as interim routing before event stream integration
        eprintln!(
            "[ship.prepared] branch={} -> main, commits={}, actor={}",
            provenance.source_branch, provenance.commit_count, provenance.actor
        );
    }
}

fn get_current_branch() -> Option<String> {
    let output = Command::new("git")
        .args(["branch", "--show-current"])
        .output()
        .ok()?;
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}

fn get_head_commit() -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()?;
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}

fn get_git_actor() -> Option<String> {
    let name = Command::new("git")
        .args(["config", "user.name"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())?;
    Some(name)
}

async fn execute_bash_async(
    input: BashCommandInput,
    sandbox_status: SandboxStatus,
    cwd: std::path::PathBuf,
) -> io::Result<BashCommandOutput> {
    // Detect and emit ship provenance for git push operations
    // Uses spawn_blocking to avoid blocking the async runtime.
    let cmd = input.command.clone();
    let _ = tokio::task::spawn_blocking(move || detect_and_emit_ship_prepared(&cmd)).await;

    let mut command = prepare_tokio_command(&input.command, &cwd, &sandbox_status, true);
    command.kill_on_drop(true);
    let mut child = Some(command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?);
    let child_id = child.as_ref().and_then(|c| c.id());

    let output = if let Some(timeout_ms) = input.timeout {
        let child_val = child.take().expect("child should exist");
        match tokio::time::timeout(Duration::from_millis(timeout_ms), child_val.wait_with_output()).await {
            Ok(result) => result?,
            Err(_elapsed) => {
                kill_child_by_id(child_id);
                return Ok(BashCommandOutput {
                    stdout: String::new(),
                    stderr: format!("Command exceeded timeout of {timeout_ms} ms"),
                    raw_output_path: None,
                    interrupted: true,
                    is_image: None,
                    background_task_id: None,
                    backgrounded_by_user: None,
                    assistant_auto_backgrounded: None,
                    dangerously_disable_sandbox: input.dangerously_disable_sandbox,
                    return_code_interpretation: Some(String::from("timeout")),
                    no_output_expected: Some(true),
                    structured_content: None,
                    persisted_output_path: None,
                    persisted_output_size: None,
                    sandbox_status: Some(sandbox_status),
                });
            }
        }
    } else {
        let child_val = child.take().expect("child should exist");
        child_val.wait_with_output().await?
    };

    let stdout = truncate_output(&String::from_utf8_lossy(&output.stdout));
    let stderr = truncate_output(&String::from_utf8_lossy(&output.stderr));
    let no_output_expected = Some(stdout.trim().is_empty() && stderr.trim().is_empty());
    let return_code_interpretation = output.status.code().and_then(|code| {
        if code == 0 {
            None
        } else {
            Some(format!("exit_code:{code}"))
        }
    });

    Ok(BashCommandOutput {
        stdout,
        stderr,
        raw_output_path: None,
        interrupted: false,
        is_image: None,
        background_task_id: None,
        backgrounded_by_user: None,
        assistant_auto_backgrounded: None,
        dangerously_disable_sandbox: input.dangerously_disable_sandbox,
        return_code_interpretation,
        no_output_expected,
        structured_content: None,
        persisted_output_path: None,
        persisted_output_size: None,
        sandbox_status: Some(sandbox_status),
    })
}

fn kill_child_by_id(id: Option<u32>) {
    if let Some(pid) = id {
        // Send SIGTERM first for graceful shutdown, then SIGKILL
        let _ = Command::new("kill").arg("-15").arg(pid.to_string()).output();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let _ = Command::new("kill").arg("-9").arg(pid.to_string()).output();
    }
}

fn sandbox_status_for_input(input: &BashCommandInput, cwd: &std::path::Path) -> SandboxStatus {
    let config = ConfigLoader::default_for(cwd).load().map_or_else(
        |_| SandboxConfig::default(),
        |runtime_config| runtime_config.sandbox().clone(),
    );
    let request = config.resolve_request(
        input.dangerously_disable_sandbox.map(|disabled| !disabled),
        input.namespace_restrictions,
        input.isolate_network,
        input.filesystem_mode,
        input.allowed_mounts.clone(),
    );
    resolve_sandbox_status_for_request(&request, cwd)
}

fn prepare_command(
    command: &str,
    cwd: &std::path::Path,
    sandbox_status: &SandboxStatus,
    create_dirs: bool,
) -> Command {
    if create_dirs {
        prepare_sandbox_dirs(cwd);
    }

    if let Some(launcher) = build_linux_sandbox_command(command, cwd, sandbox_status) {
        let mut prepared = Command::new(launcher.program);
        prepared.args(launcher.args);
        prepared.current_dir(cwd);
        prepared.envs(launcher.env);
        return prepared;
    }

    let mut prepared = Command::new("sh");
    prepared.arg("-lc").arg(command).current_dir(cwd);
    if sandbox_status.filesystem_active {
        prepared.env("HOME", cwd.join(".sandbox-home"));
        prepared.env("TMPDIR", cwd.join(".sandbox-tmp"));
    }
    prepared
}

fn prepare_tokio_command(
    command: &str,
    cwd: &std::path::Path,
    sandbox_status: &SandboxStatus,
    create_dirs: bool,
) -> TokioCommand {
    if create_dirs {
        prepare_sandbox_dirs(cwd);
    }

    if let Some(launcher) = build_linux_sandbox_command(command, cwd, sandbox_status) {
        let mut prepared = TokioCommand::new(launcher.program);
        prepared.args(launcher.args);
        prepared.current_dir(cwd);
        prepared.envs(launcher.env);
        return prepared;
    }

    let mut prepared = TokioCommand::new("sh");
    prepared.arg("-lc").arg(command).current_dir(cwd);
    if sandbox_status.filesystem_active {
        prepared.env("HOME", cwd.join(".sandbox-home"));
        prepared.env("TMPDIR", cwd.join(".sandbox-tmp"));
    }
    prepared
}

fn prepare_sandbox_dirs(cwd: &std::path::Path) {
    let _ = std::fs::create_dir_all(cwd.join(".sandbox-home"));
    let _ = std::fs::create_dir_all(cwd.join(".sandbox-tmp"));
}

#[cfg(test)]
mod tests {
    use super::{execute_bash, BashCommandInput};
    use crate::sandbox::FilesystemIsolationMode;

    #[test]
    fn executes_simple_command() {
        let output = execute_bash(BashCommandInput {
            command: String::from("printf 'hello'"),
            timeout: Some(1_000),
            description: None,
            run_in_background: Some(false),
            dangerously_disable_sandbox: Some(false),
            namespace_restrictions: Some(false),
            isolate_network: Some(false),
            filesystem_mode: Some(FilesystemIsolationMode::WorkspaceOnly),
            allowed_mounts: None,
            cwd: None,
        })
        .expect("bash command should execute");

        assert_eq!(output.stdout, "hello");
        assert!(!output.interrupted);
        assert!(output.sandbox_status.is_some());
    }

    #[test]
    fn disables_sandbox_when_requested() {
        let output = execute_bash(BashCommandInput {
            command: String::from("printf 'hello'"),
            timeout: Some(1_000),
            description: None,
            run_in_background: Some(false),
            dangerously_disable_sandbox: Some(true),
            namespace_restrictions: None,
            isolate_network: None,
            filesystem_mode: None,
            allowed_mounts: None,
            cwd: None,
        })
        .expect("bash command should execute");

        assert!(!output.sandbox_status.expect("sandbox status").enabled);
    }

    #[test]
    fn executes_command_with_cwd() {
        let tmp = std::env::temp_dir();
        let output = execute_bash(BashCommandInput {
            command: String::from("pwd"),
            timeout: Some(1_000),
            description: None,
            run_in_background: Some(false),
            dangerously_disable_sandbox: Some(true),
            namespace_restrictions: None,
            isolate_network: None,
            filesystem_mode: None,
            allowed_mounts: None,
            cwd: Some(tmp.to_string_lossy().into_owned()),
        })
        .expect("bash command with cwd should execute");

        assert!(output.stdout.trim().len() > 0, "pwd should produce output");
    }
}

/// Maximum output bytes before truncation (16 KiB, matching upstream).
const MAX_OUTPUT_BYTES: usize = 16_384;

/// Truncate output to `MAX_OUTPUT_BYTES` using head+tail strategy.
///
/// When output exceeds the limit, we keep the first half and the last half,
/// inserting a folding marker in between. This preserves both the beginning
/// (often most important) and the end (exit status, summary lines).
fn truncate_output(s: &str) -> String {
    if s.len() <= MAX_OUTPUT_BYTES {
        return s.to_string();
    }

    // Split: keep first ~50% and last ~50%
    let head_size = MAX_OUTPUT_BYTES / 2;
    let tail_size = MAX_OUTPUT_BYTES - head_size;

    // Find safe UTF-8 boundaries
    let head_end = find_char_boundary(s, head_size);
    let tail_start = find_char_boundary(s, s.len().saturating_sub(tail_size));

    let head = &s[..head_end];
    let tail = if tail_start > head_end {
        &s[tail_start..]
    } else {
        // Partial overlap — just truncate
        return truncate_simple(s);
    };

    let omitted_lines = s[head_end..tail_start].lines().count();

    let mut result = String::with_capacity(MAX_OUTPUT_BYTES + 128);
    result.push_str(head);
    result.push_str(&format!(
        "\n\n[... {omitted_lines} lines / {} bytes truncated ...]\n\n",
        tail_start - head_end
    ));
    result.push_str(tail);
    result
}

fn truncate_simple(s: &str) -> String {
    let end = find_char_boundary(s, MAX_OUTPUT_BYTES);
    let mut truncated = s[..end].to_string();
    truncated.push_str("\n\n[output truncated — exceeded 16384 bytes]");
    truncated
}

fn find_char_boundary(s: &str, max_pos: usize) -> usize {
    let mut pos = max_pos.min(s.len());
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

#[cfg(test)]
mod truncation_tests {
    use super::*;

    #[test]
    fn short_output_unchanged() {
        let s = "hello world";
        assert_eq!(truncate_output(s), s);
    }

    #[test]
    fn long_output_truncated() {
        let s = "x".repeat(20_000);
        let result = truncate_output(&s);
        assert!(result.len() < 20_000);
        assert!(result.contains("truncated"));
    }

    #[test]
    fn exact_boundary_unchanged() {
        let s = "a".repeat(MAX_OUTPUT_BYTES);
        assert_eq!(truncate_output(&s), s);
    }

    #[test]
    fn one_over_boundary_truncated() {
        let s = "a".repeat(MAX_OUTPUT_BYTES + 1);
        let result = truncate_output(&s);
        assert!(result.contains("truncated"));
    }

    #[test]
    fn smart_truncation_preserves_tail() {
        // Create content where the last line has a distinct marker
        let head = "line ".repeat(4000); // ~20KB, above MAX_OUTPUT_BYTES
        let tail = "\nFINAL SUMMARY: all tests passed\n";
        let s = format!("{head}{tail}");
        let result = truncate_output(&s);
        assert!(result.contains("truncated"), "should have truncation marker");
        assert!(result.contains("FINAL SUMMARY"), "should preserve tail");
    }
}

#[cfg(test)]
mod classification_tests {
    use super::*;

    #[test]
    fn read_only_commands() {
        assert_eq!(classify_bash_command("ls -la"), BashPermissionLevel::ReadOnly);
        assert_eq!(classify_bash_command("cat file.txt"), BashPermissionLevel::ReadOnly);
        assert_eq!(classify_bash_command("find . -name '*.rs'"), BashPermissionLevel::ReadOnly);
    }

    #[test]
    fn workspace_write_commands() {
        assert_eq!(classify_bash_command("touch new.txt"), BashPermissionLevel::WorkspaceWrite);
        assert_eq!(classify_bash_command("mkdir -p dir"), BashPermissionLevel::WorkspaceWrite);
        assert_eq!(classify_bash_command("cargo build"), BashPermissionLevel::WorkspaceWrite);
        assert_eq!(classify_bash_command("git status"), BashPermissionLevel::WorkspaceWrite);
    }

    #[test]
    fn network_commands() {
        assert_eq!(classify_bash_command("curl https://example.com"), BashPermissionLevel::NetworkAccess);
        assert_eq!(classify_bash_command("wget https://example.com"), BashPermissionLevel::NetworkAccess);
    }

    #[test]
    fn danger_commands() {
        assert_eq!(classify_bash_command("rm -rf dir"), BashPermissionLevel::DangerWrite);
        assert_eq!(classify_bash_command("chmod 777 file"), BashPermissionLevel::DangerWrite);
    }

    #[test]
    fn package_install_commands() {
        assert_eq!(classify_bash_command("apt install vim"), BashPermissionLevel::PackageInstall);
        assert_eq!(classify_bash_command("brew install rust"), BashPermissionLevel::PackageInstall);
        assert_eq!(classify_bash_command("npm install react"), BashPermissionLevel::PackageInstall);
    }

    #[test]
    fn full_access_commands() {
        assert_eq!(classify_bash_command("sudo rm -rf /"), BashPermissionLevel::FullAccess);
        assert_eq!(classify_bash_command("echo test | sudo tee file"), BashPermissionLevel::FullAccess);
    }
}
