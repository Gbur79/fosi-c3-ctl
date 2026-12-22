use std::process::Command;

/// Creates a locale-stable (`LC_ALL=C`) command builder.
/// All subprocess invocations in this workspace must route through this helper
/// (enforced by `clippy.toml` `disallowed-methods`).
#[allow(clippy::disallowed_methods)]
pub fn new_std_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env("LC_ALL", "C");
    cmd
}

/// Runs a fixed binary with arguments and returns trimmed UTF-8 stdout on exit 0.
pub fn run_capture(program: &str, args: &[&str]) -> std::io::Result<String> {
    let out = new_std_command(program).args(args).output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(std::io::Error::other(format!(
            "{program} exited with {}: {stderr}",
            out.status
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_sets_c_locale() {
        let cmd = new_std_command("/bin/true");
        let has_c_locale = cmd
            .get_envs()
            .any(|(k, v)| k == "LC_ALL" && v.is_some_and(|val| val == "C"));
        assert!(has_c_locale);
    }

    #[test]
    fn run_capture_reports_failure_and_success() {
        let ok = run_capture("/bin/echo", &["fosi-ok"]).unwrap();
        assert_eq!(ok.trim(), "fosi-ok");
        assert!(run_capture("/bin/false", &[]).is_err());
    }
}
