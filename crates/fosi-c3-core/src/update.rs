use crate::audio::resolve_state_home_from;
use crate::exec::{
    DEFAULT_KILL_AFTER_SECS, TimeoutExecOpts, run_capture_timeout, run_capture_timeout_ext,
};
use crate::hid::{open_regular_nofollow, read_bounded};
use crate::pipewire_hygiene::write_file_atomic_nofollow_mode;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const GITHUB_REPO: &str = "Gbur79/fosi-c3-ctl";
pub const RELEASE_API_URL: &str = "https://api.github.com/repos/Gbur79/fosi-c3-ctl/releases/latest";
pub const RELEASE_PAGE_URL: &str = "https://github.com/Gbur79/fosi-c3-ctl/releases/latest";
pub const MAX_RELEASE_BYTES: usize = 65_536;
const MAX_RELEASE_BYTES_READ: u64 = 65_537;
pub const RELEASE_FETCH_TIMEOUT_SECS: u64 = 8;
pub const RELEASE_CACHE_TTL_SECS: u64 = 21_600;
pub const GIT_LOCAL_TIMEOUT_SECS: u64 = 30;
pub const GIT_UPDATE_TIMEOUT_SECS: u64 = 120;
pub const CARGO_BUILD_TIMEOUT_SECS: u64 = 600;
pub const TOOL_TIMEOUT_SECS: u64 = 30;
const SHA256_HEX_LEN: usize = 64;
const GIT_SHA1_HEX_LEN: usize = 40;
const GIT_SHA256_HEX_LEN: usize = 64;
const MAX_ERR_DETAIL_CHARS: usize = 120;
const MAX_UI_NOTE_CHARS: usize = 80;

fn sanitize_inline(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    for ch in raw.chars() {
        let mapped = if ch.is_control() { ' ' } else { ch };
        if count < max_chars {
            out.push(mapped);
            count += 1;
        } else {
            truncated = true;
            break;
        }
    }
    let trimmed = out.trim();
    if truncated {
        format!("{trimmed}...")
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseError {
    InvalidUrl(String),
    Offline(String),
    Timeout(String),
    RateLimited(u16),
    HttpStatus(u16),
    PayloadTooLarge { max_bytes: usize },
    InvalidPayload(String),
    SkippedPrerelease,
    ToolFailed(String),
}

impl fmt::Display for ReleaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(msg) => write!(f, "invalid URL ({msg})"),
            Self::Offline(msg) => write!(f, "offline / unreachable ({msg})"),
            Self::Timeout(msg) => write!(f, "request timed out ({msg})"),
            Self::RateLimited(code) => write!(f, "GitHub API rate limit (HTTP {code})"),
            Self::HttpStatus(code) => write!(f, "GitHub API HTTP {code}"),
            Self::PayloadTooLarge { max_bytes } => {
                write!(f, "release payload exceeded {max_bytes} bytes")
            }
            Self::InvalidPayload(msg) => write!(f, "invalid release payload ({msg})"),
            Self::SkippedPrerelease => write!(f, "ignoring draft/prerelease entry"),
            Self::ToolFailed(msg) => write!(f, "release fetch tool failed ({msg})"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseCheckOutcome {
    pub release: Option<GitHubRelease>,
    pub error: Option<ReleaseError>,
    pub cache_warning: Option<String>,
}

impl ReleaseError {
    /// Concise single-line label safe for tooltips and tray DBusMenu items (full details stay in [`fmt::Display`]).
    pub fn short_label(&self) -> String {
        match self {
            Self::InvalidUrl(_) => "invalid release URL".into(),
            Self::Offline(_) => "offline / unreachable".into(),
            Self::Timeout(_) => "request timed out".into(),
            Self::RateLimited(code) => format!("GitHub API rate limit (HTTP {code})"),
            Self::HttpStatus(code) => format!("GitHub API HTTP {code}"),
            Self::PayloadTooLarge { max_bytes } => {
                format!("release payload exceeded {max_bytes} bytes")
            }
            Self::InvalidPayload(_) => "invalid release payload".into(),
            Self::SkippedPrerelease => "ignoring draft/prerelease entry".into(),
            Self::ToolFailed(_) => "release fetch tool failed".into(),
        }
    }
}

impl ReleaseCheckOutcome {
    /// Returns a concise, single-line human-readable note safe for tooltips and tray menu items.
    pub fn status_note(&self) -> Option<String> {
        let warn = self
            .cache_warning
            .as_deref()
            .map(|w| sanitize_inline(w, MAX_UI_NOTE_CHARS))
            .filter(|w| !w.is_empty());
        match (&self.error, warn) {
            (Some(err), Some(w)) => Some(format!("{}; cache: {w}", err.short_label())),
            (Some(err), None) => Some(err.short_label()),
            (None, Some(w)) => Some(format!("cache: {w}")),
            (None, None) => None,
        }
    }
}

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

/// Validates an HTTPS release page URL strictly under `Gbur79/fosi-c3-ctl/releases/`.
/// Rejects empty suffixes, `.`/`..` or empty segments, percent-encoding, query/fragment,
/// credentials, backslashes, non-ASCII, and control/whitespace bytes.
pub fn is_allowed_release_url(url: &str) -> bool {
    let prefix = format!("https://github.com/{GITHUB_REPO}/releases/");
    let Some(rest) = url.strip_prefix(&prefix) else {
        return false;
    };
    !rest.is_empty()
        && rest.split('/').all(|seg| {
            !seg.is_empty()
                && seg != "."
                && seg != ".."
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
        })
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

fn is_valid_git_oid(oid: &str) -> bool {
    matches!(oid.len(), GIT_SHA1_HEX_LEN | GIT_SHA256_HEX_LEN)
        && oid.bytes().all(|b| b.is_ascii_hexdigit())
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
    let root_str = repo_root.to_str()?;
    let out = run_capture_timeout(
        "git",
        &["-C", root_str, "config", "--get", "remote.origin.url"],
        GIT_LOCAL_TIMEOUT_SECS,
    )
    .ok()?;
    let url = out.trim().to_string();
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

pub fn format_app_update_view_with_status(
    running_version: &str,
    latest_tag: Option<&str>,
    release_url: Option<&str>,
    origin: InstallOrigin,
    status_note: Option<&str>,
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

    let note = status_note.map(str::trim).filter(|s| !s.is_empty());
    let tooltip = match (origin, note) {
        (InstallOrigin::Local, Some(n)) => format!(
            "fosi-c3-ctl app v{clean_running} (local build without allowlisted origin; {n}). Separate from DAC firmware."
        ),
        (InstallOrigin::Local, None) => format!(
            "fosi-c3-ctl app v{clean_running} (local build without allowlisted origin). Separate from DAC firmware."
        ),
        (InstallOrigin::GitHubClone | InstallOrigin::Standalone, Some(n)) => format!(
            "fosi-c3-ctl app v{clean_running} (update check unavailable: {n}). Separate from DAC firmware."
        ),
        (InstallOrigin::GitHubClone | InstallOrigin::Standalone, None) => format!(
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

pub fn format_app_update_view(
    running_version: &str,
    latest_tag: Option<&str>,
    release_url: Option<&str>,
    origin: InstallOrigin,
) -> AppUpdateView {
    format_app_update_view_with_status(running_version, latest_tag, release_url, origin, None)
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

fn validate_release_entry(rel: &GitHubRelease) -> Result<(), ReleaseError> {
    if rel.draft || rel.prerelease {
        return Err(ReleaseError::SkippedPrerelease);
    }
    if parse_semver(&rel.tag_name).is_none() {
        return Err(ReleaseError::InvalidPayload(format!(
            "invalid release tag_name: {}",
            sanitize_inline(&rel.tag_name, MAX_ERR_DETAIL_CHARS)
        )));
    }
    if !rel.html_url.is_empty() && !is_allowed_release_url(&rel.html_url) {
        return Err(ReleaseError::InvalidUrl(format!(
            "non-allowlisted release html_url: {}",
            sanitize_inline(&rel.html_url, MAX_ERR_DETAIL_CHARS)
        )));
    }
    Ok(())
}

fn get_release_cache_path_from(
    xdg_state: Option<&OsStr>,
    home: Option<&OsStr>,
    xdg_runtime: Option<&OsStr>,
) -> Option<PathBuf> {
    let base = resolve_state_home_from(xdg_state, home).or_else(|| {
        let raw = xdg_runtime?;
        let p = PathBuf::from(raw);
        (!raw.is_empty() && p.is_absolute()).then_some(p)
    })?;
    Some(base.join("fosi-c3-ctl/github_release.json"))
}

pub fn get_release_cache_path() -> Option<PathBuf> {
    get_release_cache_path_from(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
    )
}

/// Reads and validates the cached GitHub release safely (`O_NOFOLLOW | O_NONBLOCK`, bounded).
/// Returns `Ok(None)` strictly when the cache file does not exist; surfaces symlink/non-regular,
/// oversized, corrupt JSON, invalid tag, draft/prerelease, or disallowed URL as `Err`.
pub fn read_cached_release_checked(cache_path: &Path) -> Result<Option<CachedReleaseInfo>, String> {
    let raw = match read_bounded(cache_path, MAX_RELEASE_BYTES_READ) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "unreadable release cache ({}): {e}",
                cache_path.display()
            ));
        }
    };
    if raw.len() > MAX_RELEASE_BYTES {
        return Err(format!("release cache exceeded {MAX_RELEASE_BYTES} bytes"));
    }
    let info: CachedReleaseInfo =
        serde_json::from_str(&raw).map_err(|e| format!("corrupt release cache JSON: {e}"))?;
    validate_release_entry(&info.release).map_err(|e| format!("invalid cached release: {e}"))?;
    Ok(Some(info))
}

pub fn read_cached_release(cache_path: &Path) -> Option<CachedReleaseInfo> {
    read_cached_release_checked(cache_path).ok().flatten()
}

/// Validates and atomically writes the release cache (`O_NOFOLLOW | O_CLOEXEC`, `0o600`,
/// owner check, `sync_data`, `rename`, rejects existing symlinks/non-regular files).
pub fn write_cached_release(cache_path: &Path, info: &CachedReleaseInfo) -> io::Result<()> {
    validate_release_entry(&info.release)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let content = serde_json::to_string_pretty(info)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if content.len() > MAX_RELEASE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "release cache payload exceeds MAX_RELEASE_BYTES",
        ));
    }
    write_file_atomic_nofollow_mode(cache_path, &content, 0o600)
}

fn parse_curl_exit_code(msg: &str) -> Option<i32> {
    let idx = msg.find("exit status: ")?;
    let rest = &msg[idx + 13..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<i32>().ok()
}

fn classify_curl_io_error(err: &io::Error) -> ReleaseError {
    let raw_msg = err.to_string();
    let exit_code = parse_curl_exit_code(&raw_msg);
    let msg = sanitize_inline(&raw_msg, MAX_ERR_DETAIL_CHARS);
    if err.kind() == io::ErrorKind::TimedOut {
        return ReleaseError::Timeout(msg);
    }
    match exit_code {
        Some(28) => ReleaseError::Timeout(msg),
        Some(63) => ReleaseError::PayloadTooLarge {
            max_bytes: MAX_RELEASE_BYTES,
        },
        Some(6 | 7 | 35 | 52 | 56) => ReleaseError::Offline(msg),
        _ => ReleaseError::ToolFailed(msg),
    }
}

/// Parses raw `curl -w '\n%{http_code}'` output strictly, enforcing `MAX_RELEASE_BYTES` on the
/// response body and mapping HTTP 403/429 rate-limit and non-2xx status codes explicitly.
pub fn parse_curl_release_response(raw: &[u8]) -> Result<GitHubRelease, ReleaseError> {
    let Some(pos) = raw.iter().rposition(|&b| b == b'\n') else {
        return Err(ReleaseError::InvalidPayload(
            "missing HTTP status trailer".into(),
        ));
    };
    let body = &raw[..pos];
    let code_bytes = &raw[pos + 1..];
    let code_str = std::str::from_utf8(code_bytes)
        .map_err(|_| ReleaseError::InvalidPayload("non-UTF-8 HTTP status trailer".into()))?;
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ReleaseError::InvalidPayload(format!(
            "malformed HTTP status code: {}",
            sanitize_inline(code_str, MAX_ERR_DETAIL_CHARS)
        )));
    }
    let status: u16 = code_str
        .parse()
        .map_err(|_| ReleaseError::InvalidPayload(format!("bad HTTP status: {code_str}")))?;
    if body.len() > MAX_RELEASE_BYTES {
        return Err(ReleaseError::PayloadTooLarge {
            max_bytes: MAX_RELEASE_BYTES,
        });
    }
    if status == 429 {
        return Err(ReleaseError::RateLimited(429));
    }
    if status == 403 {
        let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
        if lower.contains("rate limit") {
            return Err(ReleaseError::RateLimited(403));
        }
        return Err(ReleaseError::HttpStatus(403));
    }
    if !(200..=299).contains(&status) {
        return Err(ReleaseError::HttpStatus(status));
    }
    let rel: GitHubRelease = serde_json::from_slice(body)
        .map_err(|e| ReleaseError::InvalidPayload(format!("invalid release JSON: {e}")))?;
    validate_release_entry(&rel)?;
    Ok(rel)
}

pub fn fetch_release_json_detailed(
    url: &str,
    timeout_secs: u64,
) -> Result<GitHubRelease, ReleaseError> {
    if !is_allowed_api_url(url) {
        return Err(ReleaseError::InvalidUrl(format!(
            "non-allowlisted release API URL: {url}"
        )));
    }
    let user_agent = format!("User-Agent: fosi-c3-ctl/{}", crate::VERSION);
    let max_secs = timeout_secs.max(1);
    let conn_time = max_secs.min(5).to_string();
    let max_time = max_secs.to_string();
    let max_bytes = MAX_RELEASE_BYTES.to_string();
    let stdout = run_capture_timeout_ext(
        "curl",
        &[
            "-sS",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-redirs",
            "0",
            "--connect-timeout",
            &conn_time,
            "--max-time",
            &max_time,
            "--max-filesize",
            &max_bytes,
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            &user_agent,
            "-w",
            "\n%{http_code}",
            "--",
            url,
        ],
        max_secs.saturating_add(2),
        DEFAULT_KILL_AFTER_SECS,
        TimeoutExecOpts::default(),
    )
    .map_err(|e| classify_curl_io_error(&e))?;
    parse_curl_release_response(stdout.as_bytes())
}

pub fn fetch_release_json_bounded(url: &str, timeout_secs: u64) -> Result<GitHubRelease, String> {
    fetch_release_json_detailed(url, timeout_secs).map_err(|e| e.to_string())
}

fn push_warning(slot: &mut Option<String>, msg: String) {
    match slot {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(&msg);
        }
        None => *slot = Some(msg),
    }
}

pub fn check_upstream_release_with<F>(
    force_refresh: bool,
    cache_path: Option<&Path>,
    now: u64,
    fetch: F,
) -> ReleaseCheckOutcome
where
    F: FnOnce() -> Result<GitHubRelease, ReleaseError>,
{
    let mut cache_warning: Option<String> = None;
    if !force_refresh && let Some(path) = cache_path {
        match read_cached_release_checked(path) {
            Ok(Some(cached)) => {
                if cached.timestamp > now {
                    push_warning(
                        &mut cache_warning,
                        "cached timestamp is in the future; refreshing".into(),
                    );
                } else if now - cached.timestamp < RELEASE_CACHE_TTL_SECS {
                    return ReleaseCheckOutcome {
                        release: Some(cached.release),
                        error: None,
                        cache_warning: None,
                    };
                }
            }
            Ok(None) => {}
            Err(err) => push_warning(&mut cache_warning, err),
        }
    }
    match fetch() {
        Ok(rel) => {
            if let Some(path) = cache_path
                && let Err(err) = write_cached_release(
                    path,
                    &CachedReleaseInfo {
                        timestamp: now,
                        release: rel.clone(),
                    },
                )
            {
                push_warning(
                    &mut cache_warning,
                    format!("failed to write release cache: {err}"),
                );
            }
            ReleaseCheckOutcome {
                release: Some(rel),
                error: None,
                cache_warning,
            }
        }
        Err(err) => ReleaseCheckOutcome {
            release: None,
            error: Some(err),
            cache_warning,
        },
    }
}

pub fn check_upstream_release_detailed(force_refresh: bool) -> ReleaseCheckOutcome {
    let cache_path = get_release_cache_path();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    check_upstream_release_with(force_refresh, cache_path.as_deref(), now, || {
        fetch_release_json_detailed(RELEASE_API_URL, RELEASE_FETCH_TIMEOUT_SECS)
    })
}

pub fn check_upstream_release(force_refresh: bool) -> Option<GitHubRelease> {
    check_upstream_release_detailed(force_refresh).release
}

fn is_safe_asset_filename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && !name.contains("..")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.starts_with('-')
        && !name.bytes().any(|b| b.is_ascii_control())
}

/// Parses GNU `SHA256SUMS` lines (`<64-hex>  <filename>` or `<64-hex> *<filename>`).
/// Rejects oversized manifests, malformed digests, unsafe filenames, or duplicate entries (fail-closed).
pub fn parse_sha256sums(content: &str) -> Result<Vec<(String, String)>, String> {
    if content.len() > MAX_RELEASE_BYTES {
        return Err(format!("SHA256SUMS exceeded {MAX_RELEASE_BYTES} bytes"));
    }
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
        if !is_safe_asset_filename(name) {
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

/// Computes SHA-256 of a regular non-symlink file via an `O_NOFOLLOW | O_NONBLOCK` fd piped to
/// allowlisted, timeout-bounded `sha256sum -` (eliminates symlink TOCTOU and FIFO hangs).
pub fn compute_file_sha256(path: &Path) -> Result<String, String> {
    let file = open_regular_nofollow(path)
        .map_err(|e| format!("refusing sha256sum target {}: {e}", path.display()))?;
    let stdout = run_capture_timeout_ext(
        "sha256sum",
        &["-"],
        TOOL_TIMEOUT_SECS,
        DEFAULT_KILL_AFTER_SECS,
        TimeoutExecOpts {
            stdin_file: Some(file),
            ..Default::default()
        },
    )
    .map_err(|e| format!("sha256sum failed: {e}"))?;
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

/// Verifies `target_path` against `asset_name` inside a bounded, non-symlink `SHA256SUMS` file.
/// Fails closed if `SHA256SUMS` is unreadable/symlink/oversized/malformed, `asset_name` is
/// missing, or the computed digest differs.
pub fn verify_file_against_sha256sums(
    sums_path: &Path,
    target_path: &Path,
    asset_name: &str,
) -> Result<(), String> {
    if !is_safe_asset_filename(asset_name) {
        return Err(format!("unsafe asset name: {asset_name}"));
    }
    let raw = read_bounded(sums_path, MAX_RELEASE_BYTES_READ)
        .map_err(|e| format!("failed to read SHA256SUMS ({}): {e}", sums_path.display()))?;
    let entries = parse_sha256sums(&raw)?;
    let expected = entries
        .into_iter()
        .find_map(|(hex, name)| (name == asset_name).then_some(hex))
        .ok_or_else(|| format!("SHA256SUMS missing entry for {asset_name}"))?;
    verify_file_sha256(target_path, &expected)
}

/// Checks that `ldd` reports zero OpenGL/EGL/Vulkan/GBM runtime linkage (`ZERO-GL`) on a regular
/// non-symlink binary with a bounded subprocess timeout.
pub fn check_zero_gl_binary(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot stat binary {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "refusing non-regular binary path for ldd: {}",
            path.display()
        ));
    }
    let p_str = path
        .to_str()
        .ok_or_else(|| "non-UTF-8 binary path for ldd".to_string())?;
    let text = run_capture_timeout("ldd", &["--", p_str], TOOL_TIMEOUT_SECS)
        .map_err(|e| format!("ldd failed for {p_str}: {e}"))?;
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

enum GitUpdateStep<'a> {
    ReadOrigin { root: &'a str },
    Status { root: &'a str },
    Fetch { root: &'a str },
    MergeBase { root: &'a str, tag_ref: &'a str },
    RevParseHead { root: &'a str },
    MergeFfOnly { root: &'a str, tag_ref: &'a str },
    CargoBuild { manifest: &'a str },
    RollbackReset { root: &'a str, prev_head: &'a str },
}

fn run_git_update_step(step: GitUpdateStep<'_>) -> Result<String, String> {
    match step {
        GitUpdateStep::ReadOrigin { root } => run_capture_timeout(
            "git",
            &["-C", root, "config", "--get", "remote.origin.url"],
            GIT_LOCAL_TIMEOUT_SECS,
        )
        .map_err(|e| format!("missing git origin remote: {e}")),
        GitUpdateStep::Status { root } => run_capture_timeout(
            "git",
            &["-C", root, "status", "--porcelain"],
            GIT_LOCAL_TIMEOUT_SECS,
        )
        .map_err(|e| format!("git status failed: {e}")),
        GitUpdateStep::Fetch { root } => run_capture_timeout_ext(
            "git",
            &["-C", root, "fetch", "--tags", "origin"],
            GIT_UPDATE_TIMEOUT_SECS,
            5,
            TimeoutExecOpts {
                env_set: &[("GIT_TERMINAL_PROMPT", "0")],
                ..Default::default()
            },
        )
        .map_err(|e| format!("git fetch failed: {e}")),
        GitUpdateStep::MergeBase { root, tag_ref } => run_capture_timeout(
            "git",
            &["-C", root, "merge-base", "--is-ancestor", "HEAD", tag_ref],
            GIT_LOCAL_TIMEOUT_SECS,
        )
        .map_err(|e| format!("cannot fast-forward HEAD to {tag_ref}: {e}")),
        GitUpdateStep::RevParseHead { root } => run_capture_timeout(
            "git",
            &["-C", root, "rev-parse", "--verify", "HEAD"],
            GIT_LOCAL_TIMEOUT_SECS,
        )
        .map_err(|e| format!("git rev-parse HEAD failed: {e}")),
        GitUpdateStep::MergeFfOnly { root, tag_ref } => run_capture_timeout(
            "git",
            &["-C", root, "merge", "--ff-only", tag_ref],
            GIT_LOCAL_TIMEOUT_SECS,
        )
        .map_err(|e| format!("git merge --ff-only failed: {e}")),
        GitUpdateStep::CargoBuild { manifest } => run_capture_timeout_ext(
            "cargo",
            &[
                "build",
                "--release",
                "--locked",
                "--workspace",
                "--manifest-path",
                manifest,
            ],
            CARGO_BUILD_TIMEOUT_SECS,
            10,
            TimeoutExecOpts {
                env_set: &[("ALLOW_LTO_RELEASE", "1")],
                env_remove: &["CARGO_TARGET_DIR"],
                ..Default::default()
            },
        )
        .map_err(|e| format!("release build failed: {e}")),
        GitUpdateStep::RollbackReset { root, prev_head } => run_capture_timeout(
            "git",
            &["-C", root, "reset", "--hard", prev_head],
            GIT_LOCAL_TIMEOUT_SECS,
        )
        .map_err(|e| format!("git reset --hard {prev_head} failed: {e}")),
    }
}

fn format_rollback_outcome<F>(
    reason: &str,
    root_str: &str,
    tag_ref: &str,
    prev_head: &str,
    run: &mut F,
) -> String
where
    F: FnMut(GitUpdateStep<'_>) -> Result<String, String>,
{
    match run(GitUpdateStep::RollbackReset {
        root: root_str,
        prev_head,
    }) {
        Ok(_) => format!("{reason} (rolled back HEAD to {prev_head})"),
        Err(rb_err) => format!(
            "{reason} (ROLLBACK FAILED — repo may remain at {tag_ref}, previous HEAD was {prev_head}: {rb_err})"
        ),
    }
}

fn execute_git_update_inner<F, Z>(
    repo_root: &Path,
    target_version: &str,
    mut run: F,
    mut check_zero_gl: Z,
) -> Result<String, String>
where
    F: FnMut(GitUpdateStep<'_>) -> Result<String, String>,
    Z: FnMut(&Path) -> Result<(), String>,
{
    if parse_semver(target_version).is_none() {
        return Err(format!("refusing invalid target version: {target_version}"));
    }
    let root_str = repo_root
        .to_str()
        .ok_or_else(|| "non-UTF-8 repository path".to_string())?;
    let manifest_path = repo_root.join("Cargo.toml");
    let manifest_str = manifest_path
        .to_str()
        .ok_or_else(|| "non-UTF-8 Cargo.toml path".to_string())?;

    let origin = run(GitUpdateStep::ReadOrigin { root: root_str })?;
    let origin_trimmed = origin.trim();
    if origin_trimmed.is_empty() {
        return Err("missing git origin remote".to_string());
    }
    if !is_allowed_git_origin(origin_trimmed) {
        return Err(format!(
            "refusing non-allowlisted git origin: {origin_trimmed}"
        ));
    }

    let status_out = run(GitUpdateStep::Status { root: root_str })?;
    if !status_out.trim().is_empty() {
        return Err("working tree is dirty — commit or stash changes first".into());
    }

    run(GitUpdateStep::Fetch { root: root_str })?;

    let clean_ver = target_version.trim().trim_start_matches(['v', 'V']);
    let tag_ref = format!("refs/tags/v{clean_ver}");
    run(GitUpdateStep::MergeBase {
        root: root_str,
        tag_ref: &tag_ref,
    })?;

    let prev_head_raw = run(GitUpdateStep::RevParseHead { root: root_str })?;
    let prev_head = prev_head_raw.trim();
    if !is_valid_git_oid(prev_head) {
        return Err(format!(
            "git rev-parse HEAD returned invalid object id: {prev_head}"
        ));
    }

    run(GitUpdateStep::MergeFfOnly {
        root: root_str,
        tag_ref: &tag_ref,
    })?;

    if let Err(err) = run(GitUpdateStep::CargoBuild {
        manifest: manifest_str,
    }) {
        return Err(format_rollback_outcome(
            &err, root_str, &tag_ref, prev_head, &mut run,
        ));
    }

    let gui_bin = repo_root.join("target/release/fosi-c3-gui");
    if let Err(err) = check_zero_gl(&gui_bin) {
        return Err(format_rollback_outcome(
            &err, root_str, &tag_ref, prev_head, &mut run,
        ));
    }
    let tray_bin = repo_root.join("target/release/fosi-c3-tray");
    if tray_bin.symlink_metadata().is_ok()
        && let Err(err) = check_zero_gl(&tray_bin)
    {
        return Err(format_rollback_outcome(
            &err, root_str, &tag_ref, prev_head, &mut run,
        ));
    }
    Ok(format!("Updated to v{clean_ver} and verified ZERO-GL"))
}

/// Validates and runs a strict fast-forward git update + release build in a verified `GitHubClone`.
/// Never runs `curl | sh`, never force-resets, never touches a dirty working tree.
pub fn execute_git_update_at(repo_root: &Path, target_version: &str) -> Result<String, String> {
    execute_git_update_inner(
        repo_root,
        target_version,
        run_git_update_step,
        check_zero_gl_binary,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::fs::symlink;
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
    fn allowlists_accept_only_gbur79_fosi_c3_ctl_and_reject_near_misses() {
        assert!(is_allowed_api_url(RELEASE_API_URL));
        for bad_api in [
            "http://api.github.com/repos/Gbur79/fosi-c3-ctl/releases/latest",
            "https://api.github.com/repos/evil/fosi-c3-ctl/releases/latest",
            "https://api.github.com/repos/Gbur79/fosi-c3-ctl-evil/releases/latest",
            "https://api.github.com/repos/Gbur79/fosi-c3-ctl/releases/latest?x=1",
        ] {
            assert!(!is_allowed_api_url(bad_api), "bad_api={bad_api}");
        }

        assert!(is_allowed_release_url(RELEASE_PAGE_URL));
        assert!(is_allowed_release_url(
            "https://github.com/Gbur79/fosi-c3-ctl/releases/tag/v0.3.2-rc.1+build.1"
        ));
        for bad_rel in [
            "http://github.com/Gbur79/fosi-c3-ctl/releases/latest",
            "https://github.com/Gbur79/fosi-c3-ctl/releases/",
            "https://github.com/Gbur79/fosi-c3-ctl/releases/./latest",
            "https://github.com/Gbur79/fosi-c3-ctl/releases/../evil",
            "https://github.com/Gbur79/fosi-c3-ctl/releases//latest",
            "https://github.com/Gbur79/fosi-c3-ctl/releases/%2e%2e/evil",
            "https://github.com/Gbur79/fosi-c3-ctl/releases@evil",
            "https://github.com/Gbur79/fosi-c3-ctl/bad url",
            "https://github.com/Gbur79/fosi-c3-ctl/releases/tag\x07bad",
            "https://github.com/Gbur79/fosi-c3-ctl/blob/main/README.md",
            "https://github.com/Gbur79/fosi-c3-ctl/releases/tag/v0.2.0?x=1",
            "https://github.com/Gbur79/fosi-c3-ctl/releases/tag/v0.2.0#frag",
            "https://github.com/Gbur79/fosi-c3-ctl/releases/tag\\v0.2.0",
            "https://github.com/Gbur79/fosi-c3-ctl-fork/releases/latest",
            "https://github.com/Gbur79/fosi-c3-ctl/releases/tag/v0.2.0é",
        ] {
            assert!(!is_allowed_release_url(bad_rel), "bad_rel={bad_rel}");
        }

        for good_origin in [
            "https://github.com/Gbur79/fosi-c3-ctl.git",
            "https://github.com/Gbur79/fosi-c3-ctl",
            "git@github.com:Gbur79/fosi-c3-ctl.git",
            "ssh://git@github.com/Gbur79/fosi-c3-ctl.git",
        ] {
            assert!(is_allowed_git_origin(good_origin), "good={good_origin}");
        }
        for bad_origin in [
            "https://github.com/other/fosi-c3-ctl.git",
            "http://github.com/Gbur79/fosi-c3-ctl.git",
            "https://github.com/Gbur79/fosi-c3-ctl-evil.git",
            "https://github.com/Gbur79-evil/fosi-c3-ctl.git",
            "https://github.com/Gbur79/fosi-c3-ctl/",
            "ssh://evil@github.com/Gbur79/fosi-c3-ctl.git",
            "git://github.com/Gbur79/fosi-c3-ctl.git",
        ] {
            assert!(!is_allowed_git_origin(bad_origin), "bad={bad_origin}");
        }
    }

    #[test]
    fn format_app_update_view_covers_all_origins_and_status_notes() {
        let local_no_net = format_app_update_view("0.1.0", None, None, InstallOrigin::Local);
        assert_eq!(local_no_net.chip_label, "v0.1.0 · LOCAL");
        assert!(!local_no_net.clickable);
        assert!(!local_no_net.available);

        let local_note = format_app_update_view_with_status(
            "0.1.0",
            None,
            None,
            InstallOrigin::Local,
            Some("cache: corrupt"),
        );
        assert!(local_note.tooltip.contains("cache: corrupt"));

        let latest =
            format_app_update_view("0.1.0", Some("v0.1.0"), None, InstallOrigin::GitHubClone);
        assert_eq!(latest.chip_label, "v0.1.0 · LATEST");
        assert!(!latest.clickable);
        assert!(!latest.available);

        let offline = format_app_update_view("0.1.0", None, None, InstallOrigin::Standalone);
        assert_eq!(offline.chip_label, "v0.1.0 · LOCAL");
        assert!(!offline.clickable);
        assert!(offline.tooltip.contains("offline"));

        let rate_limited = format_app_update_view_with_status(
            "0.1.0",
            None,
            None,
            InstallOrigin::GitHubClone,
            Some("GitHub API rate limit (HTTP 429)"),
        );
        assert!(rate_limited.tooltip.contains("rate limit"));
        assert!(rate_limited.tooltip.contains("429"));
        assert!(!rate_limited.tooltip.contains("offline"));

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
    fn resolve_tray_app_versions_and_install_origin_cover_edges() {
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
    fn release_cache_path_rejects_relative_env_vars() {
        assert_eq!(
            get_release_cache_path_from(
                Some(OsStr::new("relative/state")),
                Some(OsStr::new("relative/home")),
                Some(OsStr::new("relative/run")),
            ),
            None
        );
        assert_eq!(
            get_release_cache_path_from(
                Some(OsStr::new("relative/state")),
                None,
                Some(OsStr::new("/run/user/1000")),
            ),
            Some(PathBuf::from(
                "/run/user/1000/fosi-c3-ctl/github_release.json"
            ))
        );
        assert_eq!(
            get_release_cache_path_from(
                Some(OsStr::new("/var/state")),
                Some(OsStr::new("/tmp/home")),
                None,
            ),
            Some(PathBuf::from("/var/state/fosi-c3-ctl/github_release.json"))
        );
    }

    #[test]
    fn cache_read_write_enforces_nofollow_bounds_and_validation() {
        let dir = tempdir().unwrap();
        let cache = dir.path().join("github_release.json");
        assert_eq!(read_cached_release_checked(&cache).unwrap(), None);
        assert!(read_cached_release(&cache).is_none());

        let info = CachedReleaseInfo {
            timestamp: 1_700_000_000,
            release: GitHubRelease {
                tag_name: "v0.3.2".into(),
                html_url: RELEASE_PAGE_URL.into(),
                draft: false,
                prerelease: false,
            },
        };
        write_cached_release(&cache, &info).unwrap();
        assert_eq!(read_cached_release(&cache), Some(info.clone()));

        // Symlink refused on both read and write.
        let sym = dir.path().join("sym.json");
        symlink(&cache, &sym).unwrap();
        assert!(read_cached_release_checked(&sym).is_err());
        assert!(write_cached_release(&sym, &info).is_err());

        // Non-regular directory refused.
        let sub_dir = dir.path().join("dir.json");
        fs::create_dir(&sub_dir).unwrap();
        assert!(read_cached_release_checked(&sub_dir).is_err());

        // Corrupt JSON refused with descriptive error.
        let bad_json = dir.path().join("bad.json");
        fs::write(&bad_json, b"{not json").unwrap();
        assert!(
            read_cached_release_checked(&bad_json)
                .unwrap_err()
                .contains("corrupt")
        );

        // Exact cap vs cap + 1 (trailing spaces AFTER valid JSON).
        let base_json = serde_json::to_string(&info).unwrap();
        let cap_exact = format!(
            "{base_json}{}",
            " ".repeat(MAX_RELEASE_BYTES - base_json.len())
        );
        let cap_over = format!("{cap_exact} ");
        let cap_file = dir.path().join("cap.json");
        fs::write(&cap_file, &cap_exact).unwrap();
        assert_eq!(read_cached_release_checked(&cap_file).unwrap(), Some(info));
        fs::write(&cap_file, &cap_over).unwrap();
        assert!(
            read_cached_release_checked(&cap_file)
                .unwrap_err()
                .contains("exceeded")
        );

        // Disallowed html_url / draft rejected on write and read.
        let bad_url = CachedReleaseInfo {
            timestamp: 1_700_000_000,
            release: GitHubRelease {
                tag_name: "v0.3.2".into(),
                html_url: "https://evil.example/releases/latest".into(),
                draft: false,
                prerelease: false,
            },
        };
        assert!(write_cached_release(&dir.path().join("evil.json"), &bad_url).is_err());
        let evil_file = dir.path().join("evil_on_disk.json");
        fs::write(&evil_file, serde_json::to_vec(&bad_url).unwrap()).unwrap();
        assert!(read_cached_release_checked(&evil_file).is_err());

        // write_cached_release exact cap (Ok) vs cap + 1 (Err).
        let base_url = format!("https://github.com/{GITHUB_REPO}/releases/tag/v0.3.2-");
        let base_info = CachedReleaseInfo {
            timestamp: 1_700_000_000,
            release: GitHubRelease {
                tag_name: "v0.3.2".into(),
                html_url: base_url.clone(),
                draft: false,
                prerelease: false,
            },
        };
        let base_len = serde_json::to_string_pretty(&base_info).unwrap().len();
        let pad = MAX_RELEASE_BYTES - base_len;
        let mut exact_write = base_info.clone();
        exact_write.release.html_url = format!("{base_url}{}", "a".repeat(pad));
        assert_eq!(
            serde_json::to_string_pretty(&exact_write).unwrap().len(),
            MAX_RELEASE_BYTES
        );
        write_cached_release(&dir.path().join("exact_w.json"), &exact_write).unwrap();
        exact_write.release.html_url.push('a');
        assert!(write_cached_release(&dir.path().join("over_w.json"), &exact_write).is_err());
    }

    #[test]
    fn parse_curl_release_response_handles_http_status_bounds_and_validation() {
        let valid_body = r#"{"tag_name":"v0.3.2","html_url":"https://github.com/Gbur79/fosi-c3-ctl/releases/tag/v0.3.2","draft":false,"prerelease":false}"#;
        let ok_raw = format!("{valid_body}\n200");
        let rel = parse_curl_release_response(ok_raw.as_bytes()).unwrap();
        assert_eq!(rel.tag_name, "v0.3.2");

        // Exact cap vs cap + 1 (trailing spaces AFTER valid JSON, before \n200).
        let exact_body = format!(
            "{valid_body}{}",
            " ".repeat(MAX_RELEASE_BYTES - valid_body.len())
        );
        assert!(parse_curl_release_response(format!("{exact_body}\n200").as_bytes()).is_ok());
        let over_body = format!("{exact_body} ");
        assert!(matches!(
            parse_curl_release_response(format!("{over_body}\n200").as_bytes()),
            Err(ReleaseError::PayloadTooLarge { max_bytes: 65_536 })
        ));

        // Rate limit 429 & 403 (with vs without "rate limit").
        assert_eq!(
            parse_curl_release_response(b"{}\n429"),
            Err(ReleaseError::RateLimited(429))
        );
        assert_eq!(
            parse_curl_release_response(br#"{"message":"API rate limit exceeded"}"#.iter().chain(b"\n403").copied().collect::<Vec<_>>().as_slice()),
            Err(ReleaseError::RateLimited(403))
        );
        assert_eq!(
            parse_curl_release_response(br#"{"message":"Forbidden"}"#.iter().chain(b"\n403").copied().collect::<Vec<_>>().as_slice()),
            Err(ReleaseError::HttpStatus(403))
        );
        assert_eq!(
            parse_curl_release_response(b"{}\n404"),
            Err(ReleaseError::HttpStatus(404))
        );
        assert_eq!(
            parse_curl_release_response(b"{}\n502"),
            Err(ReleaseError::HttpStatus(502))
        );

        // Missing/malformed trailer, bad JSON, draft, bad html_url.
        assert!(matches!(
            parse_curl_release_response(b"no-newline"),
            Err(ReleaseError::InvalidPayload(_))
        ));
        assert!(matches!(
            parse_curl_release_response(b"{}\n20"),
            Err(ReleaseError::InvalidPayload(_))
        ));
        assert!(matches!(
            parse_curl_release_response(b"bad-json\n200"),
            Err(ReleaseError::InvalidPayload(_))
        ));
        assert_eq!(
            parse_curl_release_response(
                br#"{"tag_name":"v0.3.2","html_url":"","draft":true,"prerelease":false}
200"#
            ),
            Err(ReleaseError::SkippedPrerelease)
        );
        assert!(matches!(
            parse_curl_release_response(
                br#"{"tag_name":"v0.3.2","html_url":"https://evil.example/x","draft":false,"prerelease":false}
200"#
            ),
            Err(ReleaseError::InvalidUrl(_))
        ));

        // Curl exit code classification.
        assert!(matches!(
            classify_curl_io_error(&io::Error::new(io::ErrorKind::TimedOut, "timed out")),
            ReleaseError::Timeout(_)
        ));
        assert!(matches!(
            classify_curl_io_error(&io::Error::other("curl exited with exit status: 28: slow")),
            ReleaseError::Timeout(_)
        ));
        assert!(matches!(
            classify_curl_io_error(&io::Error::other("curl exited with exit status: 63: big")),
            ReleaseError::PayloadTooLarge { max_bytes: 65_536 }
        ));
        for code in [6, 7, 35, 52, 56] {
            assert!(matches!(
                classify_curl_io_error(&io::Error::other(format!(
                    "curl exited with exit status: {code}: net"
                ))),
                ReleaseError::Offline(_)
            ));
        }
        assert!(matches!(
            classify_curl_io_error(&io::Error::other("curl exited with exit status: 1: misc")),
            ReleaseError::ToolFailed(_)
        ));
        assert!(matches!(
            fetch_release_json_detailed("https://example.com/bad", 1),
            Err(ReleaseError::InvalidUrl(_))
        ));
        assert!(
            fetch_release_json_bounded("https://example.com/bad", 1)
                .unwrap_err()
                .contains("non-allowlisted")
        );
    }

    #[test]
    fn check_upstream_release_with_surfaces_corrupt_cache_and_errors() {
        let dir = tempdir().unwrap();
        let cache = dir.path().join("github_release.json");
        let good = GitHubRelease {
            tag_name: "v0.3.2".into(),
            html_url: RELEASE_PAGE_URL.into(),
            draft: false,
            prerelease: false,
        };

        // Corrupt cache -> warning surfaced, still fetches & heals cache.
        fs::write(&cache, b"{corrupt").unwrap();
        let outcome = check_upstream_release_with(false, Some(&cache), 1_000, || Ok(good.clone()));
        assert_eq!(outcome.release, Some(good.clone()));
        assert!(outcome.error.is_none());
        assert!(outcome.cache_warning.unwrap().contains("corrupt"));

        // Equal timestamp and TTL - 1 boundary -> cache hit with no future warning.
        for hit_now in [1_000, 1_000 + RELEASE_CACHE_TTL_SECS - 1] {
            let hit = check_upstream_release_with(false, Some(&cache), hit_now, || {
                Err(ReleaseError::Offline("must not run".into()))
            });
            assert_eq!(hit.release, Some(good.clone()), "hit_now={hit_now}");
            assert!(hit.error.is_none());
            assert!(hit.cache_warning.is_none());
        }

        // Exact TTL expiry -> refreshes instead of returning stale cache.
        let expired = check_upstream_release_with(
            false,
            Some(&cache),
            1_000 + RELEASE_CACHE_TTL_SECS,
            || Err(ReleaseError::HttpStatus(503)),
        );
        assert!(expired.release.is_none());
        assert_eq!(expired.error, Some(ReleaseError::HttpStatus(503)));
        assert!(expired.cache_warning.is_none());

        // Future timestamp -> warning + refresh.
        let fut = check_upstream_release_with(false, Some(&cache), 500, || {
            Err(ReleaseError::RateLimited(429))
        });
        assert!(fut.release.is_none());
        assert_eq!(fut.error, Some(ReleaseError::RateLimited(429)));
        let note = fut.status_note().unwrap();
        assert!(note.contains("429") && note.contains("future"));

        // Cache write failure (symlink target) surfaced as warning.
        let sym = dir.path().join("sym.json");
        symlink(&cache, &sym).unwrap();
        let sym_out = check_upstream_release_with(true, Some(&sym), 2_000, || Ok(good.clone()));
        assert_eq!(sym_out.release, Some(good));
        assert!(sym_out.cache_warning.unwrap().contains("failed to write"));
    }

    #[test]
    fn sha256sums_parser_and_file_verifier_fail_closed() {
        let valid_hex = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let entries = parse_sha256sums(&format!("\n# header\n{valid_hex}  fosi-c3-gui\n")).unwrap();
        assert_eq!(
            entries,
            vec![(valid_hex.to_string(), "fosi-c3-gui".to_string())]
        );
        let sums_prefix = format!("{valid_hex}  a\n");
        let exact_sums = format!(
            "{sums_prefix}{}",
            "#".repeat(MAX_RELEASE_BYTES - sums_prefix.len())
        );
        assert_eq!(exact_sums.len(), MAX_RELEASE_BYTES);
        assert!(parse_sha256sums(&exact_sums).is_ok());

        for bad in [
            String::new(),
            "# only comment\n".into(),
            "deadbeef  fosi-c3-gui\n".into(),
            format!("{valid_hex}  ../evil\n"),
            format!("{valid_hex}  sub/file\n"),
            format!("{valid_hex}  a\\b\n"),
            format!("{valid_hex}  .\n"),
            format!("{valid_hex}  -flag\n"),
            format!("{valid_hex}  bad\x07name\n"),
            format!("{valid_hex}  \n"),
            format!("{valid_hex}  a\n{valid_hex}  a\n"),
            format!("{valid_hex}  a\n{}", "#".repeat(MAX_RELEASE_BYTES)),
        ] {
            assert!(parse_sha256sums(&bad).is_err(), "expected err for {bad:?}");
        }

        let dir = tempdir().unwrap();
        let file = dir.path().join("hello.bin");
        fs::write(&file, b"hello").unwrap();
        let sym = dir.path().join("hello.sym");
        symlink(&file, &sym).unwrap();
        assert!(verify_file_sha256(&file, valid_hex).is_ok());
        assert!(verify_file_sha256(&sym, valid_hex).is_err());
        assert!(verify_file_sha256(&file, "0".repeat(64).as_str()).is_err());
        assert!(verify_file_sha256(&file, "short").is_err());

        let sums = dir.path().join("SHA256SUMS");
        fs::write(&sums, format!("{valid_hex}  hello.bin\n")).unwrap();
        assert!(verify_file_against_sha256sums(&sums, &file, "hello.bin").is_ok());
        assert!(verify_file_against_sha256sums(&sums, &file, "missing.bin").is_err());
        assert!(verify_file_against_sha256sums(&sums, &file, "../evil").is_err());
        let sums_sym = dir.path().join("SHA256SUMS.sym");
        symlink(&sums, &sums_sym).unwrap();
        assert!(verify_file_against_sha256sums(&sums_sym, &file, "hello.bin").is_err());
    }

    #[test]
    fn zero_gl_helper_and_symlink_rejection() {
        assert!(has_gl_linkage("libGL.so.1 => /usr/lib/libGL.so.1"));
        assert!(has_gl_linkage("libGLX.so.0 => /usr/lib/libGLX.so.0"));
        assert!(has_gl_linkage("libEGL.so.1 => /usr/lib/libEGL.so.1"));
        assert!(has_gl_linkage("libvulkan.so.1 => /usr/lib/libvulkan.so.1"));
        assert!(has_gl_linkage("libgbm.so.1 => /usr/lib/libgbm.so.1"));
        assert!(!has_gl_linkage("libc.so.6 => /usr/lib/libc.so.6"));

        let dir = tempdir().unwrap();
        let file = dir.path().join("bin");
        fs::write(&file, b"stub").unwrap();
        let sym = dir.path().join("bin.sym");
        symlink(&file, &sym).unwrap();
        assert!(
            check_zero_gl_binary(&sym)
                .unwrap_err()
                .contains("non-regular")
        );
    }

    #[test]
    fn git_update_state_machine_enforces_guards_and_honest_rollback() {
        let dir = tempdir().unwrap();
        let oid = "0123456789abcdef0123456789abcdef01234567";
        assert!(is_valid_git_oid(oid));
        assert!(is_valid_git_oid(&"a".repeat(64)));
        assert!(!is_valid_git_oid("short"));
        assert!(!is_valid_git_oid(&"g".repeat(40)));

        let calls = RefCell::new(Vec::<&'static str>::new());
        let make_runner = |fail_at: Option<&'static str>, fail_rollback: bool| {
            let calls = &calls;
            move |step: GitUpdateStep<'_>| -> Result<String, String> {
                let name = match step {
                    GitUpdateStep::ReadOrigin { .. } => "origin",
                    GitUpdateStep::Status { .. } => "status",
                    GitUpdateStep::Fetch { .. } => "fetch",
                    GitUpdateStep::MergeBase { .. } => "merge-base",
                    GitUpdateStep::RevParseHead { .. } => "rev-parse",
                    GitUpdateStep::MergeFfOnly { .. } => "merge",
                    GitUpdateStep::CargoBuild { .. } => "build",
                    GitUpdateStep::RollbackReset { .. } => "rollback",
                };
                calls.borrow_mut().push(name);
                if fail_at == Some(name) {
                    return Err(format!("{name} failed"));
                }
                if name == "rollback" && fail_rollback {
                    return Err("reset timed out".into());
                }
                Ok(match name {
                    "origin" => format!("https://github.com/{GITHUB_REPO}.git\n"),
                    "status" => String::new(),
                    "rev-parse" => format!("{oid}\n"),
                    _ => String::new(),
                })
            }
        };

        // Bad version rejected before any command runs.
        assert!(
            execute_git_update_at(dir.path(), "bad")
                .unwrap_err()
                .contains("invalid target version")
        );
        assert!(
            execute_git_update_inner(dir.path(), "bad", make_runner(None, false), |_| Ok(()))
                .is_err()
        );
        assert!(calls.borrow().is_empty());

        // Dirty tree / fetch / merge-base / invalid oid / build failure + rollback / failed rollback / ZERO-GL failure / success.
        let err = execute_git_update_inner(
            dir.path(),
            "v0.3.2",
            |s| match s {
                GitUpdateStep::ReadOrigin { .. } => Ok("https://github.com/other/repo.git".into()),
                _ => Ok(String::new()),
            },
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(err.contains("non-allowlisted"));

        let err = execute_git_update_inner(
            dir.path(),
            "v0.3.2",
            |s| match s {
                GitUpdateStep::ReadOrigin { .. } => {
                    Ok(format!("https://github.com/{GITHUB_REPO}.git"))
                }
                GitUpdateStep::Status { .. } => Ok(" M Cargo.toml\n".into()),
                _ => Ok(String::new()),
            },
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(err.contains("dirty"));

        calls.borrow_mut().clear();
        let err = execute_git_update_inner(
            dir.path(),
            "v0.3.2",
            |s| match s {
                GitUpdateStep::ReadOrigin { .. } => {
                    Ok(format!("https://github.com/{GITHUB_REPO}.git"))
                }
                GitUpdateStep::RevParseHead { .. } => Ok("not-an-oid\n".into()),
                GitUpdateStep::MergeFfOnly { .. } => panic!("must not merge with bad prev_head"),
                _ => Ok(String::new()),
            },
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(err.contains("invalid object id"));

        calls.borrow_mut().clear();
        let err = execute_git_update_inner(
            dir.path(),
            "v0.3.2",
            make_runner(Some("fetch"), false),
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(err.contains("fetch failed"));

        calls.borrow_mut().clear();
        let err = execute_git_update_inner(
            dir.path(),
            "v0.3.2",
            make_runner(Some("build"), false),
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(err.contains("rolled back HEAD to"));
        assert!(calls.borrow().contains(&"rollback"));

        calls.borrow_mut().clear();
        let err = execute_git_update_inner(
            dir.path(),
            "v0.3.2",
            make_runner(Some("build"), true),
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(err.contains("ROLLBACK FAILED"));

        calls.borrow_mut().clear();
        let err = execute_git_update_inner(dir.path(), "v0.3.2", make_runner(None, false), |_| {
            Err("ZERO-GL violation".into())
        })
        .unwrap_err();
        assert!(err.contains("ZERO-GL violation") && err.contains("rolled back HEAD to"));

        calls.borrow_mut().clear();
        let mut checked = Vec::new();
        let ok = execute_git_update_inner(dir.path(), "v0.3.2", make_runner(None, false), |p| {
            checked.push(p.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert_eq!(ok, "Updated to v0.3.2 and verified ZERO-GL");
        assert_eq!(checked, vec![dir.path().join("target/release/fosi-c3-gui")]);

        // Dangling symlink at target/release/fosi-c3-tray must fail closed and trigger rollback.
        let release_dir = dir.path().join("target/release");
        fs::create_dir_all(&release_dir).unwrap();
        let tray_link = release_dir.join("fosi-c3-tray");
        std::os::unix::fs::symlink(dir.path().join("nonexistent-tray-target"), &tray_link).unwrap();
        assert!(tray_link.symlink_metadata().is_ok());
        assert!(!tray_link.is_file());
        calls.borrow_mut().clear();
        let err = execute_git_update_inner(dir.path(), "v0.3.2", make_runner(None, false), |p| {
            if p == tray_link {
                check_zero_gl_binary(p)
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert!(
            err.contains("refusing non-regular binary path"),
            "unexpected err: {err}"
        );
        assert!(
            err.contains("rolled back HEAD to"),
            "missing rollback notice: {err}"
        );
        assert!(calls.borrow().contains(&"rollback"));
    }

    #[test]
    fn sanitize_inline_and_short_labels_bound_ui_and_log_output() {
        assert_eq!(sanitize_inline("abcd", 4), "abcd");
        assert_eq!(sanitize_inline("abcde", 4), "abcd...");
        assert_eq!(sanitize_inline("a\nb\x1bc", 10), "a b c");

        let cases = [
            (
                ReleaseError::InvalidUrl("https://evil/\x1b[31m".into()),
                "invalid release URL",
            ),
            (
                ReleaseError::Offline("curl: (6) huge stderr\nline2".into()),
                "offline / unreachable",
            ),
            (ReleaseError::Timeout("exit 28".into()), "request timed out"),
            (
                ReleaseError::RateLimited(429),
                "GitHub API rate limit (HTTP 429)",
            ),
            (ReleaseError::HttpStatus(503), "GitHub API HTTP 503"),
            (
                ReleaseError::PayloadTooLarge { max_bytes: 65_536 },
                "release payload exceeded 65536 bytes",
            ),
            (
                ReleaseError::InvalidPayload("bad\njson".into()),
                "invalid release payload",
            ),
            (
                ReleaseError::SkippedPrerelease,
                "ignoring draft/prerelease entry",
            ),
            (
                ReleaseError::ToolFailed("raw stderr".into()),
                "release fetch tool failed",
            ),
        ];
        for (err, expected) in cases {
            let outcome = ReleaseCheckOutcome {
                release: None,
                error: Some(err),
                cache_warning: None,
            };
            assert_eq!(outcome.status_note().as_deref(), Some(expected));
        }

        let long_warn = ReleaseCheckOutcome {
            release: None,
            error: None,
            cache_warning: Some(format!("err\n{}", "x".repeat(MAX_UI_NOTE_CHARS + 20))),
        };
        let note = long_warn.status_note().unwrap();
        assert!(note.starts_with("cache: err "));
        assert!(note.ends_with("..."));
        assert!(!note.contains('\n'));
        assert!(
            ReleaseError::RateLimited(429)
                .to_string()
                .contains("HTTP 429")
        );
        assert!(
            ReleaseError::Offline("dns".into())
                .to_string()
                .contains("dns")
        );
    }
}
