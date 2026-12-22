use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Exact bare basenames allowed for subprocess execution via [`new_std_command`].
pub const ALLOWED_BINS: &[&str] = &[
    "amixer",
    "curl",
    "fosi-c3-gui",
    "git",
    "ldd",
    "pactl",
    "pw-metadata",
    "pw-play",
    "pw-record",
    "sha256sum",
    "timeout",
    "wpctl",
    "xdg-open",
];

/// Exact sibling binary names permitted for [`new_self_command`].
pub const ALLOWED_SELF_BINS: &[&str] = &["fosi-c3", "fosi-c3-gui", "fosi-c3-tray"];

const FALLBACK_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

fn sanitize_path_dirs(raw_path: Option<&OsStr>) -> Vec<PathBuf> {
    let filtered: Vec<PathBuf> = raw_path
        .map(std::env::split_paths)
        .into_iter()
        .flatten()
        .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
        .collect();
    if filtered.is_empty() {
        std::env::split_paths(OsStr::new(FALLBACK_PATH)).collect()
    } else {
        filtered
    }
}

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

fn is_valid_bare_program(program: &str) -> bool {
    !program.is_empty()
        && !program.contains('/')
        && !program.contains("..")
        && !program.contains('\0')
}

fn resolve_program_in(program: &str, raw_path: Option<&OsStr>) -> io::Result<(PathBuf, OsString)> {
    if !is_valid_bare_program(program) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid bare executable name: {program}"),
        ));
    }
    if !ALLOWED_BINS.contains(&program) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("executable not in allowlist: {program}"),
        ));
    }
    let dirs = sanitize_path_dirs(raw_path);
    let safe_path =
        std::env::join_paths(&dirs).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    for dir in &dirs {
        let cand = dir.join(program);
        if is_executable_file(&cand) {
            return Ok((cand, safe_path));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("executable not found in sanitized PATH: {program}"),
    ))
}

#[allow(clippy::disallowed_methods)]
fn new_std_command_with_path(program: &str, raw_path: Option<&OsStr>) -> io::Result<Command> {
    let (resolved, safe_path) = resolve_program_in(program, raw_path)?;
    let mut cmd = Command::new(resolved);
    cmd.env("LC_ALL", "C");
    cmd.env("PATH", safe_path);
    Ok(cmd)
}

/// Creates a locale-stable (`LC_ALL=C`) command builder for an allowlisted bare basename.
/// Rejects path separators, `..`, and non-allowlisted names; resolves via sanitized `PATH`
/// (empty/relative segments dropped; falls back to `/usr/local/bin:/usr/bin:/bin`).
pub fn new_std_command(program: &str) -> io::Result<Command> {
    new_std_command_with_path(program, std::env::var_os("PATH").as_deref())
}

fn verify_self_or_sibling(target: &Path, self_exe: &Path) -> io::Result<PathBuf> {
    let canon_target = target.canonicalize()?;
    let self_dir = match self_exe.canonicalize() {
        Ok(canon_self) => {
            if canon_target == canon_self && is_executable_file(&canon_target) {
                return Ok(canon_target);
            }
            canon_self.parent().map(Path::to_path_buf)
        }
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && self_exe
                    .file_name()
                    .is_some_and(|n| n.as_encoded_bytes().ends_with(b" (deleted)")) =>
        {
            self_exe.parent().and_then(|dir| dir.canonicalize().ok())
        }
        Err(e) => return Err(e),
    };
    let same_parent = self_dir
        .as_deref()
        .is_some_and(|dir| canon_target.parent() == Some(dir));
    let allowed_name = canon_target
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|n| ALLOWED_SELF_BINS.contains(&n));
    if same_parent && allowed_name && is_executable_file(&canon_target) {
        return Ok(canon_target);
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "refusing non-self/non-sibling executable: {}",
            target.display()
        ),
    ))
}

/// Creates a locale-stable (`LC_ALL=C`) command builder strictly for the running binary
/// (`current_exe()` canonicalized) or an allowlisted sibling binary in the same directory.
#[allow(clippy::disallowed_methods)]
pub fn new_self_command(path: &Path) -> io::Result<Command> {
    let self_exe = std::env::current_exe()?;
    let verified = verify_self_or_sibling(path, &self_exe)?;
    let mut cmd = Command::new(verified);
    cmd.env("LC_ALL", "C");
    Ok(cmd)
}

fn run_capture_with_path(
    program: &str,
    args: &[&str],
    raw_path: Option<&OsStr>,
) -> io::Result<String> {
    let out = new_std_command_with_path(program, raw_path)?
        .args(args)
        .output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(io::Error::other(format!(
            "{program} exited with {}: {stderr}",
            out.status
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Runs an allowlisted bare binary with arguments and returns UTF-8 stdout on exit 0.
pub fn run_capture(program: &str, args: &[&str]) -> io::Result<String> {
    run_capture_with_path(program, args, std::env::var_os("PATH").as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_exec(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn sanitize_path_filters_relative_and_falls_back() {
        assert_eq!(
            sanitize_path_dirs(None),
            vec![
                PathBuf::from("/usr/local/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ]
        );
        assert_eq!(
            sanitize_path_dirs(Some(OsStr::new(":.:relative/bin"))),
            vec![
                PathBuf::from("/usr/local/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ]
        );
        assert_eq!(
            sanitize_path_dirs(Some(OsStr::new("/opt/bin::.:rel:/usr/bin"))),
            vec![PathBuf::from("/opt/bin"), PathBuf::from("/usr/bin")]
        );
    }

    #[test]
    fn resolve_rejects_paths_traversal_and_non_allowlisted_names() {
        let tmp = tempfile::tempdir().unwrap();
        let decoy = tmp.path().join("wpctl");
        make_exec(&decoy, "#!/bin/sh\necho ok\n");
        let path_val = tmp.path().as_os_str();

        for bad in ["", "sub/wpctl", "/usr/bin/wpctl", "..wpctl", "wpctl\0"] {
            let err = resolve_program_in(bad, Some(path_val)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "bad={bad:?}");
        }
        let err = resolve_program_in("sh", Some(path_val)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let empty_dir = tempfile::tempdir().unwrap();
        let err = resolve_program_in("wpctl", Some(empty_dir.path().as_os_str())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        let non_exec_dir = tempfile::tempdir().unwrap();
        fs::write(non_exec_dir.path().join("wpctl"), "nope").unwrap();
        let err = resolve_program_in("wpctl", Some(non_exec_dir.path().as_os_str())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn command_and_run_capture_use_sanitized_path_and_c_locale() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("wpctl");
        make_exec(
            &bin,
            "#!/bin/sh\nif [ \"$1\" = \"fail\" ]; then echo boom >&2; exit 3; fi\necho \"$LC_ALL:$1\"\n",
        );
        let raw_path = OsString::from(format!(":.:relative:{}", tmp.path().display()));
        let cmd = new_std_command_with_path("wpctl", Some(&raw_path)).unwrap();
        let has_c = cmd
            .get_envs()
            .any(|(k, v)| k == "LC_ALL" && v == Some(OsStr::new("C")));
        let sanitized = cmd
            .get_envs()
            .find_map(|(k, v)| (k == "PATH").then_some(v))
            .flatten()
            .unwrap();
        assert!(has_c);
        assert_eq!(sanitized, tmp.path().as_os_str());
        assert_eq!(cmd.get_program(), bin.as_os_str());

        let out = run_capture_with_path("wpctl", &["ok"], Some(&raw_path)).unwrap();
        assert_eq!(out.trim(), "C:ok");
        let err = run_capture_with_path("wpctl", &["fail"], Some(&raw_path)).unwrap_err();
        assert!(err.to_string().contains("boom"));
        assert!(new_std_command("/bin/true").is_err());
        assert!(run_capture("sh", &[]).is_err());
    }

    #[test]
    fn verify_self_or_sibling_enforces_same_dir_and_name() {
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let self_exe = tmp.path().join("fosi-c3-gui");
        let sibling_ok = tmp.path().join("fosi-c3-tray");
        let sibling_bad_name = tmp.path().join("rogue");
        let sibling_no_exec = tmp.path().join("fosi-c3");
        let outside = other.path().join("fosi-c3-tray");
        make_exec(&self_exe, "#!/bin/sh\n");
        make_exec(&sibling_ok, "#!/bin/sh\n");
        make_exec(&sibling_bad_name, "#!/bin/sh\n");
        fs::write(&sibling_no_exec, "not exec").unwrap();
        make_exec(&outside, "#!/bin/sh\n");

        assert_eq!(
            verify_self_or_sibling(&self_exe, &self_exe).unwrap(),
            self_exe.canonicalize().unwrap()
        );
        assert_eq!(
            verify_self_or_sibling(&sibling_ok, &self_exe).unwrap(),
            sibling_ok.canonicalize().unwrap()
        );
        assert_eq!(
            verify_self_or_sibling(&sibling_bad_name, &self_exe)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            verify_self_or_sibling(&sibling_no_exec, &self_exe)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            verify_self_or_sibling(&outside, &self_exe)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );

        let deleted_self = tmp.path().join("fosi-c3-gui (deleted)");
        assert_eq!(
            verify_self_or_sibling(&self_exe, &deleted_self).unwrap(),
            self_exe.canonicalize().unwrap()
        );
        assert_eq!(
            verify_self_or_sibling(&sibling_ok, &deleted_self).unwrap(),
            sibling_ok.canonicalize().unwrap()
        );
        assert_eq!(
            verify_self_or_sibling(&sibling_bad_name, &deleted_self)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            verify_self_or_sibling(&outside, &deleted_self)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            verify_self_or_sibling(&self_exe, &tmp.path().join("missing-bin"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );

        let cur = std::env::current_exe().unwrap();
        let cmd = new_self_command(&cur).unwrap();
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == "LC_ALL" && v == Some(OsStr::new("C")))
        );
        assert!(new_self_command(&outside).is_err());
    }
}
