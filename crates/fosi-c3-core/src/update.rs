use crate::exec::new_std_command;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const GITHUB_REPO: &str = "Gbur79/fosi-c3-ctl";
pub const RELEASE_API_URL: &str = "https://api.github.com/repos/Gbur79/fosi-c3-ctl/releases/latest";
pub const RELEASE_PAGE_URL: &str = "https://github.com/Gbur79/fosi-c3-ctl/releases/latest";
pub const MAX_RELEASE_BYTES: usize = 65_536;
pub const RELEASE_FETCH_TIMEOUT_SECS: u64 = 8;
pub const RELEASE_CACHE_TTL_SECS: u64 = 21_600;
pub const GIT_UPDATE_TIMEOUT_SECS: u64 = 120;
pub const CARGO_BUILD_TIMEOUT_SECS: u64 = 600;
const SHA256_HEX_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreReleaseId {
    Numeric(u64),
    Alpha(String),
}

impl Ord for PreReleaseId {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::Alpha(_)) => Ordering::Less,
            (Self::Alpha(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::Alpha(a), Self::Alpha(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreReleaseId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreReleaseId>,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        let core =
            (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch));
        if core != Ordering::Equal {
            return core;
        }
        match (self.pre.is_empty(), other.pre.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => self.pre.cmp(&other.pre),
        }
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Parses a strict SemVer 2.0.0 version (optional leading `v`/`V`, optional `-pre`, optional `+build`).
pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if !stripped.is_ascii() {
        return None;
    }
    let without_build = match stripped.split_once('+') {
        Some((before, build)) => {
            if build.is_empty()
                || !build
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
            {
                return None;
            }
            before
        }
        None => stripped,
    };
    let (core, pre_str) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parse_numeric_part(parts.next()?)?;
    let minor = parse_numeric_part(parts.next()?)?;
    let patch = parse_numeric_part(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    let pre = match pre_str {
        None => Vec::new(),
        Some("") => return None,
        Some(p) => {
            let mut ids = Vec::new();
            for item in p.split('.') {
                if item.is_empty() || !item.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return None;
                }
                if item.bytes().all(|b| b.is_ascii_digit()) {
                    ids.push(PreReleaseId::Numeric(parse_numeric_part(item)?));
                } else {
                    ids.push(PreReleaseId::Alpha(item.to_string()));
                }
            }
            ids
        }
    };
    Some(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

fn parse_numeric_part(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse::<u64>().ok()
}

/// Returns `true` only when both strings parse as valid SemVer and `upstream > current`.
pub fn is_newer_version(current: &str, upstream: &str) -> bool {
    match (parse_semver(current), parse_semver(upstream)) {
        (Some(cur), Some(ups)) => ups > cur,
        _ => false,
    }
}

pub fn is_allowed_api_url(url: &str) -> bool {
    url == RELEASE_API_URL
}

pub fn is_allowed_release_url(url: &str) -> bool {
    let prefix = format!("https://github.com/{GITHUB_REPO}/releases/");
    url.starts_with(&prefix)
        && !url.contains("..")
        && !url.contains('@')
        && !url.contains('\\')
        && !url.contains('?')
        && !url.contains('#')
        && !url
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
}

pub fn is_allowed_git_origin(origin_url: &str) -> bool {
    let u = origin_url.trim();
    let https_base = format!("https://github.com/{GITHUB_REPO}");
    let ssh_scp = format!("git@github.com:{GITHUB_REPO}");
    let ssh_url = format!("ssh://git@github.com/{GITHUB_REPO}");
    [https_base, ssh_scp, ssh_url]
        .iter()
        .any(|base| u == base.as_str() || u == format!("{base}.git"))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InstallOrigin {
    #[default]
    Local,
    GitHubClone,
    Standalone,
}

pub fn detect_install_origin_from_parts(
    has_git_workspace: bool,
    origin_url: Option<&str>,
) -> InstallOrigin {
    if !has_git_workspace {
        return InstallOrigin::Standalone;
    }
    match origin_url {
        Some(url) if is_allowed_git_origin(url) => InstallOrigin::GitHubClone,
        _ => InstallOrigin::Local,
    }
}

pub fn find_workspace_repo_root(start: &Path) -> Option<PathBuf> {
    let mut cur = if start.is_file() {
        start.parent()?.to_path_buf()
    } else {
        start.to_path_buf()
    };
    loop {
        if cur.join(".git").exists() && cur.join("Cargo.toml").is_file() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn read_git_origin_url(repo_root: &Path) -> Option<String> {
    let out = new_std_command("git")
        .ok()?
        .args([
            "-C",
            repo_root.to_str()?,
            "config",
            "--get",
            "remote.origin.url",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if url.is_empty() { None } else { Some(url) }
}

pub fn detect_install_origin_at(
    exe_override: Option<&Path>,
    cwd_override: Option<&Path>,
) -> (InstallOrigin, Option<PathBuf>) {
    let root = exe_override
        .and_then(find_workspace_repo_root)
        .or_else(|| cwd_override.and_then(find_workspace_repo_root));
    match root {
        Some(repo_root) => {
            let origin_url = read_git_origin_url(&repo_root);
            let origin = detect_install_origin_from_parts(true, origin_url.as_deref());
            (origin, Some(repo_root))
        }
        None => (InstallOrigin::Standalone, None),
    }
}

pub fn detect_install_origin() -> (InstallOrigin, Option<PathBuf>) {
    let exe = std::env::current_exe().ok();
    let cwd = std::env::current_dir().ok();
    detect_install_origin_at(exe.as_deref(), cwd.as_deref())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppUpdateView {
    pub chip_label: String,
    pub clickable: bool,
    pub available: bool,
    pub latest_version: Option<String>,
    pub tooltip: String,
    pub release_url: String,
}

pub fn format_app_update_view(
    running_version: &str,
    latest_tag: Option<&str>,
    release_url: Option<&str>,
    origin: InstallOrigin,
) -> AppUpdateView {
    let clean_running = running_version.trim().trim_start_matches(['v', 'V']);
    let valid_latest = latest_tag
        .map(|t| t.trim().trim_start_matches(['v', 'V']))
        .filter(|t| parse_semver(t).is_some());
    let safe_url = release_url
        .filter(|u| is_allowed_release_url(u))
        .unwrap_or(RELEASE_PAGE_URL)
        .to_string();

    if let Some(latest) = valid_latest
        && is_newer_version(clean_running, latest)
    {
        let tooltip = match origin {
            InstallOrigin::GitHubClone => format!(
                "App v{clean_running} -> v{latest} ({GITHUB_REPO}). Click for safe git fast-forward + release rebuild + restart. DAC firmware is never modified."
            ),
            InstallOrigin::Standalone => format!(
                "App v{clean_running} -> v{latest} ({GITHUB_REPO}). Click to open GitHub Releases (verify SHA256SUMS manually). DAC firmware is never modified."
            ),
            InstallOrigin::Local => format!(
                "App v{clean_running} -> v{latest} ({GITHUB_REPO}). Local repo without allowlisted origin — inspect GitHub Releases manually."
            ),
        };
        return AppUpdateView {
            chip_label: format!("Update: v{latest}"),
            clickable: origin != InstallOrigin::Local,
            available: true,
            latest_version: Some(latest.to_string()),
            tooltip,
            release_url: safe_url,
        };
    }

    if let Some(latest) = valid_latest {
        return AppUpdateView {
            chip_label: format!("v{clean_running} · LATEST"),
            clickable: false,
            available: false,
            latest_version: Some(latest.to_string()),
            tooltip: format!(
                "fosi-c3-ctl app v{clean_running} is up to date (latest: v{latest} on {GITHUB_REPO}). Separate from DAC firmware."
            ),
            release_url: safe_url,
        };
    }

    let tooltip = match origin {
        InstallOrigin::Local => format!(
            "fosi-c3-ctl app v{clean_running} (local build without allowlisted origin). Separate from DAC firmware."
        ),
        InstallOrigin::GitHubClone | InstallOrigin::Standalone => format!(
            "fosi-c3-ctl app v{clean_running} (offline — could not reach {GITHUB_REPO}). Separate from DAC firmware."
        ),
    };
    AppUpdateView {
        chip_label: format!("v{clean_running} · LOCAL"),
        clickable: false,
        available: false,
        latest_version: None,
        tooltip,
        release_url: safe_url,
    }
}

pub fn resolve_tray_app_versions_with<'a>(
    running_version: &'a str,
    latest_tag: Option<&'a str>,
) -> (&'a str, Option<&'a str>) {
    let clean_running = running_version.trim().trim_start_matches(['v', 'V']);
    let clean_latest = latest_tag
        .map(|t| t.trim().trim_start_matches(['v', 'V']))
        .filter(|t| !t.is_empty() && is_newer_version(clean_running, t));
    (clean_running, clean_latest)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubRelease {
    pub tag_name: String,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedReleaseInfo {
    pub timestamp: u64,
    pub release: GitHubRelease,
}

pub fn get_release_cache_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local/state"))
        })
        .or_else(|| {
            std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })?;
    Some(base.join("fosi-c3-ctl/github_release.json"))
}

pub fn read_cached_release(cache_path: &Path) -> Option<CachedReleaseInfo> {
    let meta = fs::symlink_metadata(cache_path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_RELEASE_BYTES as u64 {
        return None;
    }
    let bytes = fs::read(cache_path).ok()?;
    if bytes.len() > MAX_RELEASE_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

pub fn write_cached_release(cache_path: &Path, info: &CachedReleaseInfo) -> std::io::Result<()> {
    if let Some(parent) = cache_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(info)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if bytes.len() > MAX_RELEASE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "release cache payload exceeds MAX_RELEASE_BYTES",
        ));
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let tmp_path = cache_path.with_extension(format!("tmp.{}.{nanos}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp_path)?;
    if let Err(err) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);
    if let Err(err) = fs::rename(&tmp_path, cache_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub fn fetch_release_json_bounded(url: &str, timeout_secs: u64) -> Result<GitHubRelease, String> {
    if !is_allowed_api_url(url) {
        return Err(format!("refusing non-allowlisted release API URL: {url}"));
    }
    let user_agent = format!("User-Agent: fosi-c3-ctl/{}", crate::VERSION);
    let max_time = timeout_secs.max(1).to_string();
    let max_bytes = MAX_RELEASE_BYTES.to_string();
    let out = new_std_command("curl")
        .map_err(|e| format!("failed to run curl: {e}"))?
        .args([
            "-sS",
            "--fail",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            &max_time,
            "--max-filesize",
            &max_bytes,
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            &user_agent,
            url,
        ])
        .output()
        .map_err(|e| format!("failed to spawn curl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("curl failed ({}): {}", out.status, err.trim()));
    }
    if out.stdout.len() > MAX_RELEASE_BYTES {
        return Err(format!(
            "release payload exceeded {MAX_RELEASE_BYTES} bytes"
        ));
    }
    let rel: GitHubRelease =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("invalid release JSON: {e}"))?;
    if rel.draft || rel.prerelease {
        return Err("ignoring draft/prerelease entry".into());
    }
    if parse_semver(&rel.tag_name).is_none() {
        return Err(format!("invalid release tag_name: {}", rel.tag_name));
    }
    Ok(rel)
}

pub fn check_upstream_release(force_refresh: bool) -> Option<GitHubRelease> {
    let cache_path = get_release_cache_path();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if !force_refresh
        && let Some(ref path) = cache_path
        && let Some(cached) = read_cached_release(path)
        && cached.timestamp <= now
        && now - cached.timestamp < RELEASE_CACHE_TTL_SECS
        && !cached.release.draft
        && !cached.release.prerelease
        && parse_semver(&cached.release.tag_name).is_some()
    {
        return Some(cached.release);
    }
    let rel = fetch_release_json_bounded(RELEASE_API_URL, RELEASE_FETCH_TIMEOUT_SECS).ok()?;
    if let Some(ref path) = cache_path {
        let _ = write_cached_release(
            path,
            &CachedReleaseInfo {
                timestamp: now,
                release: rel.clone(),
            },
        );
    }
    Some(rel)
}

/// Parses GNU `SHA256SUMS` lines (`<64-hex>  <filename>` or `<64-hex> *<filename>`).
/// Rejects malformed digests, unsafe filenames, or duplicate entries (fail-closed).
pub fn parse_sha256sums(content: &str) -> Result<Vec<(String, String)>, String> {
    let mut entries: Vec<(String, String)> = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (hex_raw, rest) = trimmed
            .split_once(char::is_whitespace)
            .ok_or_else(|| format!("malformed SHA256SUMS line: {trimmed}"))?;
        let hex = hex_raw.to_ascii_lowercase();
        if hex.len() != SHA256_HEX_LEN || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("invalid SHA-256 digest: {hex_raw}"));
        }
        let name = rest
            .trim_start()
            .strip_prefix('*')
            .unwrap_or(rest.trim_start());
        if name.is_empty() || name.contains('/') || name.contains("..") {
            return Err(format!("unsafe filename in SHA256SUMS: {name}"));
        }
        if entries.iter().any(|(_, existing)| existing == name) {
            return Err(format!("duplicate entry in SHA256SUMS: {name}"));
        }
        entries.push((hex, name.to_string()));
    }
    if entries.is_empty() {
        return Err("SHA256SUMS contains no valid entries".into());
    }
    Ok(entries)
}

pub fn compute_file_sha256(path: &Path) -> Result<String, String> {
    let p_str = path
        .to_str()
        .ok_or_else(|| "non-UTF-8 path for sha256sum".to_string())?;
    let out = new_std_command("sha256sum")
        .map_err(|e| format!("failed to run sha256sum: {e}"))?
        .args(["--", p_str])
        .output()
        .map_err(|e| format!("failed to run sha256sum: {e}"))?;
    if !out.status.success() {
        return Err(format!("sha256sum exited with {}", out.status));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let hex = stdout
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if hex.len() != SHA256_HEX_LEN || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("sha256sum returned malformed digest".into());
    }
    Ok(hex)
}

pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<(), String> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    if expected.len() != SHA256_HEX_LEN || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid expected SHA-256 hex digest".into());
    }
    let actual = compute_file_sha256(path)?;
    if actual != expected {
        return Err(format!(
            "SHA-256 mismatch: expected {expected}, got {actual}"
        ));
    }
    Ok(())
}

/// Checks that `ldd` reports zero OpenGL/EGL/Vulkan/GBM runtime linkage (`ZERO-GL`).
pub fn check_zero_gl_binary(path: &Path) -> Result<(), String> {
    let p_str = path
        .to_str()
        .ok_or_else(|| "non-UTF-8 binary path for ldd".to_string())?;
    let out = new_std_command("ldd")
        .map_err(|e| format!("failed to run ldd: {e}"))?
        .args([p_str])
        .output()
        .map_err(|e| format!("failed to run ldd: {e}"))?;
    if !out.status.success() {
        return Err(format!("ldd failed for {p_str}: {}", out.status));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if has_gl_linkage(&text) {
        return Err(format!("ZERO-GL violation detected in {p_str}"));
    }
    Ok(())
}

pub fn has_gl_linkage(ldd_output: &str) -> bool {
    ldd_output.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("libgl.so")
            || lower.contains("libglx.so")
            || lower.contains("libegl.so")
            || lower.contains("libvulkan.so")
            || lower.contains("libgbm.so")
    })
}

/// Validates and runs a strict fast-forward git update + release build in a verified `GitHubClone`.
/// Never runs `curl | sh`, never force-resets, never touches a dirty working tree.
pub fn execute_git_update_at(repo_root: &Path, target_version: &str) -> Result<String, String> {
    if parse_semver(target_version).is_none() {
        return Err(format!("refusing invalid target version: {target_version}"));
    }
    let origin =
        read_git_origin_url(repo_root).ok_or_else(|| "missing git origin remote".to_string())?;
    if !is_allowed_git_origin(&origin) {
        return Err(format!("refusing non-allowlisted git origin: {origin}"));
    }
    let root_str = repo_root
        .to_str()
        .ok_or_else(|| "non-UTF-8 repository path".to_string())?;

    let status_out = new_std_command("git")
        .map_err(|e| format!("git status failed: {e}"))?
        .args(["-C", root_str, "status", "--porcelain"])
        .output()
        .map_err(|e| format!("git status failed: {e}"))?;
    if !status_out.status.success() {
        return Err("git status exited non-zero".into());
    }
    if !String::from_utf8_lossy(&status_out.stdout)
        .trim()
        .is_empty()
    {
        return Err("working tree is dirty — commit or stash changes first".into());
    }

    let timeout_arg = GIT_UPDATE_TIMEOUT_SECS.to_string();
    let fetch_out = new_std_command("timeout")
        .map_err(|e| format!("git fetch spawn failed: {e}"))?
        .args([
            "-k",
            "5",
            &timeout_arg,
            "git",
            "-C",
            root_str,
            "fetch",
            "--tags",
            "origin",
        ])
        .output()
        .map_err(|e| format!("git fetch spawn failed: {e}"))?;
    if !fetch_out.status.success() {
        let err = String::from_utf8_lossy(&fetch_out.stderr);
        return Err(format!("git fetch failed: {}", err.trim()));
    }

    let tag_ref = format!(
        "refs/tags/v{}",
        target_version.trim().trim_start_matches(['v', 'V'])
    );
    let ff_check = new_std_command("git")
        .map_err(|e| format!("git merge-base spawn failed: {e}"))?
        .args([
            "-C",
            root_str,
            "merge-base",
            "--is-ancestor",
            "HEAD",
            &tag_ref,
        ])
        .output()
        .map_err(|e| format!("git merge-base spawn failed: {e}"))?;
    if !ff_check.status.success() {
        return Err(format!("cannot fast-forward HEAD to {tag_ref}"));
    }

    let prev_head_out = new_std_command("git")
        .map_err(|e| format!("git rev-parse HEAD failed: {e}"))?
        .args(["-C", root_str, "rev-parse", "--verify", "HEAD"])
        .output()
        .map_err(|e| format!("git rev-parse HEAD failed: {e}"))?;
    if !prev_head_out.status.success() {
        return Err("git rev-parse HEAD exited non-zero".into());
    }
    let prev_head = String::from_utf8_lossy(&prev_head_out.stdout)
        .trim()
        .to_string();

    let merge_out = new_std_command("git")
        .map_err(|e| format!("git merge spawn failed: {e}"))?
        .args(["-C", root_str, "merge", "--ff-only", &tag_ref])
        .output()
        .map_err(|e| format!("git merge spawn failed: {e}"))?;
    if !merge_out.status.success() {
        let err = String::from_utf8_lossy(&merge_out.stderr);
        return Err(format!("git merge --ff-only failed: {}", err.trim()));
    }

    let rollback_head = || {
        if let Ok(mut cmd) = new_std_command("git") {
            let _ = cmd
                .args(["-C", root_str, "reset", "--hard", &prev_head])
                .output();
        }
    };

    let build_timeout = CARGO_BUILD_TIMEOUT_SECS.to_string();
    let manifest_path = repo_root.join("Cargo.toml");
    let manifest_str = manifest_path
        .to_str()
        .ok_or_else(|| "non-UTF-8 Cargo.toml path".to_string())?;
    let build_out = new_std_command("timeout")
        .map_err(|e| {
            rollback_head();
            format!("cargo build spawn failed: {e}")
        })?
        .args([
            "-k",
            "10",
            &build_timeout,
            "cargo",
            "build",
            "--release",
            "--locked",
            "--workspace",
            "--manifest-path",
            manifest_str,
        ])
        .env("ALLOW_LTO_RELEASE", "1")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .map_err(|e| {
            rollback_head();
            format!("cargo build spawn failed: {e}")
        })?;
    if !build_out.status.success() {
        rollback_head();
        let err = String::from_utf8_lossy(&build_out.stderr);
        return Err(format!(
            "release build failed (rolled back): {}",
            err.trim()
        ));
    }

    let gui_bin = repo_root.join("target/release/fosi-c3-gui");
    if let Err(err) = check_zero_gl_binary(&gui_bin) {
        rollback_head();
        return Err(format!("{err} (rolled back)"));
    }
    let tray_bin = repo_root.join("target/release/fosi-c3-tray");
    if tray_bin.is_file()
        && let Err(err) = check_zero_gl_binary(&tray_bin)
    {
        rollback_head();
        return Err(format!("{err} (rolled back)"));
    }
    Ok(format!(
        "Updated to v{} and verified ZERO-GL",
        target_version.trim().trim_start_matches(['v', 'V'])
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn semver_ordering_covers_equal_older_newer_prerelease_and_malformed() {
        assert!(!is_newer_version("0.1.0", "0.1.0"));
        assert!(!is_newer_version("0.1.0", "v0.1.0+build.1"));
        assert_eq!(parse_semver("0.1.0+exp.sha-5114f85"), parse_semver("0.1.0"));
        assert!(is_newer_version("0.1.0-alpha-1", "0.1.0-alpha-2"));
        assert!(is_newer_version("0.2.0", "0.1.9").eq(&false));
        assert!(is_newer_version("0.1.0", "0.1.1"));
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.1.0", "1.0.0"));
        assert!(is_newer_version("0.1.0-alpha.1", "0.1.0-alpha.2"));
        assert!(is_newer_version("0.1.0-alpha.1", "0.1.0"));
        assert!(is_newer_version("0.1.0-1", "0.1.0-alpha"));
        assert!(is_newer_version("0.1.0", "0.2.0-rc.1"));
        assert!(!is_newer_version("0.1.0", "0.1.0-rc.1"));
        for bad in [
            "",
            "abc",
            "1.2",
            "1.2.x",
            "0.1.0-",
            "01.2.3",
            "1.2.3+",
            "1.2.3+bad!",
            "1.2.3-bad!",
            "1.2.3-é",
            "1.2.3.4",
        ] {
            assert_eq!(parse_semver(bad), None, "expected None for {bad:?}");
            assert!(!is_newer_version("0.1.0", bad));
            assert!(!is_newer_version(bad, "1.0.0"));
        }
    }

    #[test]
    fn allowlists_accept_only_gbur79_fosi_c3_ctl() {
        assert!(is_allowed_api_url(RELEASE_API_URL));
        assert!(!is_allowed_api_url(
            "http://api.github.com/repos/Gbur79/fosi-c3-ctl/releases/latest"
        ));
        assert!(!is_allowed_api_url(
            "https://api.github.com/repos/evil/fosi-c3-ctl/releases/latest"
        ));

        assert!(is_allowed_release_url(RELEASE_PAGE_URL));
        assert!(!is_allowed_release_url(
            "https://github.com/Gbur79/fosi-c3-ctl/../evil"
        ));
        assert!(!is_allowed_release_url(
            "https://github.com/Gbur79/fosi-c3-ctl/releases@evil"
        ));
        assert!(!is_allowed_release_url(
            "https://github.com/Gbur79/fosi-c3-ctl/bad url"
        ));
        assert!(!is_allowed_release_url(
            "https://github.com/Gbur79/fosi-c3-ctl/releases/tag\x07bad"
        ));
        assert!(!is_allowed_release_url(
            "https://github.com/Gbur79/fosi-c3-ctl/blob/main/README.md"
        ));
        assert!(!is_allowed_release_url(
            "https://github.com/Gbur79/fosi-c3-ctl/releases/tag/v0.2.0?x=1"
        ));
        assert!(!is_allowed_release_url(
            "https://github.com/Gbur79/fosi-c3-ctl/releases/tag/v0.2.0#frag"
        ));
        assert!(!is_allowed_release_url(
            "https://github.com/Gbur79/fosi-c3-ctl/releases/tag\\v0.2.0"
        ));

        assert!(is_allowed_git_origin(
            "https://github.com/Gbur79/fosi-c3-ctl.git"
        ));
        assert!(is_allowed_git_origin(
            "https://github.com/Gbur79/fosi-c3-ctl"
        ));
        assert!(is_allowed_git_origin(
            "git@github.com:Gbur79/fosi-c3-ctl.git"
        ));
        assert!(is_allowed_git_origin(
            "ssh://git@github.com/Gbur79/fosi-c3-ctl.git"
        ));
        assert!(!is_allowed_git_origin(
            "https://github.com/other/fosi-c3-ctl.git"
        ));
        assert!(!is_allowed_git_origin(
            "http://github.com/Gbur79/fosi-c3-ctl.git"
        ));
    }

    #[test]
    fn format_app_update_view_covers_all_origins_and_states() {
        let local_no_net = format_app_update_view("0.1.0", None, None, InstallOrigin::Local);
        assert_eq!(local_no_net.chip_label, "v0.1.0 · LOCAL");
        assert!(!local_no_net.clickable);
        assert!(!local_no_net.available);

        let latest =
            format_app_update_view("0.1.0", Some("v0.1.0"), None, InstallOrigin::GitHubClone);
        assert_eq!(latest.chip_label, "v0.1.0 · LATEST");
        assert!(!latest.clickable);
        assert!(!latest.available);

        let offline = format_app_update_view("0.1.0", None, None, InstallOrigin::Standalone);
        assert_eq!(offline.chip_label, "v0.1.0 · LOCAL");
        assert!(!offline.clickable);
        assert!(offline.tooltip.contains("offline"));

        let gh_upd = format_app_update_view(
            "0.1.0",
            Some("v0.2.0"),
            Some("https://github.com/Gbur79/fosi-c3-ctl/releases/tag/v0.2.0"),
            InstallOrigin::GitHubClone,
        );
        assert_eq!(gh_upd.chip_label, "Update: v0.2.0");
        assert!(gh_upd.clickable);
        assert!(gh_upd.available);
        assert!(gh_upd.tooltip.contains("git fast-forward"));
        assert!(gh_upd.tooltip.contains("DAC firmware is never modified"));

        let local_upd = format_app_update_view("0.1.0", Some("v0.2.0"), None, InstallOrigin::Local);
        assert!(local_upd.available);
        assert!(!local_upd.clickable);

        let malformed =
            format_app_update_view("0.1.0", Some("not-a-ver"), None, InstallOrigin::GitHubClone);
        assert_eq!(malformed.chip_label, "v0.1.0 · LOCAL");
        assert!(!malformed.available);
    }

    #[test]
    fn resolve_tray_app_versions_filters_equal_older_and_invalid() {
        assert_eq!(
            resolve_tray_app_versions_with("0.1.0", None),
            ("0.1.0", None)
        );
        assert_eq!(
            resolve_tray_app_versions_with("0.1.0", Some("v0.1.0")),
            ("0.1.0", None)
        );
        assert_eq!(
            resolve_tray_app_versions_with("0.2.0", Some("v0.1.9")),
            ("0.2.0", None)
        );
        assert_eq!(
            resolve_tray_app_versions_with("0.1.0", Some("bad")),
            ("0.1.0", None)
        );
        assert_eq!(
            resolve_tray_app_versions_with("0.1.0", Some("v0.2.1")),
            ("0.1.0", Some("0.2.1"))
        );
    }

    #[test]
    fn install_origin_detection_respects_workspace_and_allowlist() {
        assert_eq!(
            detect_install_origin_from_parts(false, None),
            InstallOrigin::Standalone
        );
        assert_eq!(
            detect_install_origin_from_parts(true, None),
            InstallOrigin::Local
        );
        assert_eq!(
            detect_install_origin_from_parts(true, Some("https://github.com/other/repo.git")),
            InstallOrigin::Local
        );
        assert_eq!(
            detect_install_origin_from_parts(
                true,
                Some("https://github.com/Gbur79/fosi-c3-ctl.git")
            ),
            InstallOrigin::GitHubClone
        );
    }

    #[test]
    fn sha256sums_parser_and_file_verifier_fail_closed() {
        let valid_hex = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let entries = parse_sha256sums(&format!("\n# header\n{valid_hex}  fosi-c3-gui\n")).unwrap();
        assert_eq!(
            entries,
            vec![(valid_hex.to_string(), "fosi-c3-gui".to_string())]
        );
        assert!(parse_sha256sums("").is_err());
        assert!(parse_sha256sums("# only comment\n").is_err());
        assert!(parse_sha256sums("deadbeef  fosi-c3-gui\n").is_err());
        assert!(parse_sha256sums(&format!("{valid_hex}  ../evil\n")).is_err());
        assert!(parse_sha256sums(&format!("{valid_hex}  sub/file\n")).is_err());
        assert!(parse_sha256sums(&format!("{valid_hex}  \n")).is_err());
        assert!(parse_sha256sums(&format!("{valid_hex}  a\n{valid_hex}  a\n")).is_err());

        let dir = tempdir().unwrap();
        let file = dir.path().join("hello.bin");
        fs::write(&file, b"hello").unwrap();
        assert!(verify_file_sha256(&file, valid_hex).is_ok());
        assert!(verify_file_sha256(&file, "0".repeat(64).as_str()).is_err());
        assert!(verify_file_sha256(&file, "short").is_err());
    }

    #[test]
    fn cache_roundtrip_and_zero_gl_helper() {
        let dir = tempdir().unwrap();
        let cache = dir.path().join("github_release.json");
        assert!(read_cached_release(&cache).is_none());
        let info = CachedReleaseInfo {
            timestamp: 1_700_000_000,
            release: GitHubRelease {
                tag_name: "v0.2.0".into(),
                html_url: RELEASE_PAGE_URL.into(),
                draft: false,
                prerelease: false,
            },
        };
        write_cached_release(&cache, &info).unwrap();
        assert_eq!(read_cached_release(&cache), Some(info));
        assert!(has_gl_linkage("libGL.so.1 => /usr/lib/libGL.so.1"));
        assert!(has_gl_linkage("libGLX.so.0 => /usr/lib/libGLX.so.0"));
        assert!(has_gl_linkage("libEGL.so.1 => /usr/lib/libEGL.so.1"));
        assert!(has_gl_linkage("libvulkan.so.1 => /usr/lib/libvulkan.so.1"));
        assert!(has_gl_linkage("libgbm.so.1 => /usr/lib/libgbm.so.1"));
        assert!(!has_gl_linkage("libc.so.6 => /usr/lib/libc.so.6"));
        assert!(fetch_release_json_bounded("https://example.com/bad", 1).is_err());
    }
}
