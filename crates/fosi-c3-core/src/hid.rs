use crate::flight::{FlightRecorder, TraceKind};
use crate::proto::{
    self, Capabilities, Cmd, EqBand, EqPresetCount, EqPresetMeta, FPS_EQ_BANDS, FPS_EQ_NAME_BYTES,
    FirmwareVersion, FpsEqBand, FpsEqFilterType, FpsModuleEnable, GAME_CONFIG_COUNT, GainMode,
    GameConfig, GameMode, InputSource, LedInfo, LedStatus, ProtoError, REPORT_ID, SafetyError,
    SampleFormat, UacMode, VoiceMode, VolumeAtten, WIRE_LEN,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Linux `_IOWR('H', 0x07, 64)` = `0xC040_4807`.
pub const HIDIOCGFEATURE_64: u64 = (3 << 30) | (64 << 16) | ((b'H' as u64) << 8) | 0x07;
const _: () = assert!(HIDIOCGFEATURE_64 == 0xC040_4807);

pub const DEFAULT_QUERY_WAIT: Duration = Duration::from_millis(5);
pub const DEFAULT_MAX_RETRIES: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HidDeviceInfo {
    pub dev_path: PathBuf,
    pub vendor_id: u16,
    pub product_id: u16,
    pub hid_name: String,
    pub has_vendor_ff83: bool,
    pub report_desc_len: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceStatus {
    pub device_path: PathBuf,
    pub vendor_id: u16,
    pub product_id: u16,
    pub firmware: FirmwareVersion,
    pub write_certified: bool,
    pub uac_mode: UacMode,
    pub uac_modes_available: Vec<UacMode>,
    pub sample_format: SampleFormat,
    pub volume: VolumeAtten,
    pub muted: bool,
    pub gain: GainMode,
    pub game_mode: GameMode,
    pub eq_enabled: bool,
    pub eq_count: EqPresetCount,
    pub active_preset: EqPresetMeta,
    pub led_info: LedInfo,
    pub led_enabled: bool,
    pub led_status: LedStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ns_process: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen_switch: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ns_voice_mode: Option<VoiceMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps_module_enable: Option<FpsModuleEnable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps_drc_mode: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UacSwitchAck {
    Replied,
    DisconnectedAfterWrite,
}

#[derive(Debug)]
pub enum HidError {
    Io(io::Error),
    Proto(ProtoError),
    Safety(SafetyError),
    NotFound,
    MultipleDevices(Vec<PathBuf>),
    NoPermission(PathBuf),
    LockBusy(PathBuf),
    NoValidReply {
        cmd: u8,
        attempts: usize,
    },
    UnsupportedInUac2(&'static str),
    Disconnected,
    VolumeVerifyMismatch {
        expected: VolumeAtten,
        actual: VolumeAtten,
    },
    NoCustomEqSlot,
    GuardedSwitchFailed {
        op: &'static str,
        fallbacks_left_muted: Vec<u32>,
        source: Box<HidError>,
    },
}

pub(crate) fn format_unmute_hint(ids: &[u32]) -> String {
    ids.iter()
        .map(|id| format!("wpctl set-mute {id} 0"))
        .collect::<Vec<_>>()
        .join(" ; ")
}

impl fmt::Display for HidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Proto(e) => write!(f, "protocol error: {e}"),
            Self::Safety(e) => write!(f, "safety guard: {e}"),
            Self::NotFound => f.write_str("Fosi Audio C3 not found (check USB cable)"),
            Self::MultipleDevices(paths) => write!(
                f,
                "multiple C3 devices found ({:?}); pass --device /dev/hidrawN",
                paths
            ),
            Self::NoPermission(p) => write!(
                f,
                "no permission to open {} (install packaging/65-fosi-c3-uaccess.rules)",
                p.display()
            ),
            Self::LockBusy(p) => write!(f, "device lock busy: {}", p.display()),
            Self::NoValidReply { cmd, attempts } => {
                write!(
                    f,
                    "no valid HID reply to cmd 0x{cmd:02x} after {attempts} attempts"
                )
            }
            Self::UnsupportedInUac2(op) => {
                write!(f, "{op} requires UAC 1.0 mode")
            }
            Self::Disconnected => f.write_str("Fosi Audio C3 disconnected during transaction"),
            Self::VolumeVerifyMismatch { expected, actual } => {
                write!(
                    f,
                    "volume readback mismatch (expected {expected}, got {actual})"
                )
            }
            Self::NoCustomEqSlot => {
                f.write_str("device exposes no writable custom EQ slot for Work / Call Mode")
            }
            Self::GuardedSwitchFailed {
                op,
                fallbacks_left_muted,
                source,
            } => {
                write!(f, "{op} failed: {source}")?;
                if !fallbacks_left_muted.is_empty() {
                    write!(
                        f,
                        " | fallback sink(s) {fallbacks_left_muted:?} left MUTED; restore: {}",
                        format_unmute_hint(fallbacks_left_muted)
                    )?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for HidError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Proto(e) => Some(e),
            Self::Safety(e) => Some(e),
            Self::GuardedSwitchFailed { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

impl From<io::Error> for HidError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<ProtoError> for HidError {
    fn from(e: ProtoError) -> Self {
        Self::Proto(e)
    }
}

impl From<SafetyError> for HidError {
    fn from(e: SafetyError) -> Self {
        Self::Safety(e)
    }
}

fn check_posix_rc(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(rc)
}

/// Discovers matching Fosi Audio C3 `hidraw` devices under `sysfs_root` (`/sys/class/hidraw`).
pub fn discover_devices_at(sysfs_root: &Path) -> Vec<HidDeviceInfo> {
    let Ok(entries) = fs::read_dir(sysfs_root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("hidraw") {
            continue;
        }
        let dev_dir = entry.path().join("device");
        let Ok(uevent) = fs::read_to_string(dev_dir.join("uevent")) else {
            continue;
        };
        let Some((vid, pid, hid_name)) = parse_hid_uevent(&uevent) else {
            continue;
        };
        if !proto::is_known_c3_usb_id(vid, pid) {
            continue;
        }
        let rdesc =
            read_bounded_bytes(&dev_dir.join("report_descriptor"), 65_536).unwrap_or_default();
        let has_ff83 = proto::has_vendor_usage_page_ff83(&rdesc);
        found.push(HidDeviceInfo {
            dev_path: PathBuf::from("/dev").join(&*name_str),
            vendor_id: vid,
            product_id: pid,
            hid_name,
            has_vendor_ff83: has_ff83,
            report_desc_len: rdesc.len(),
        });
    }
    found.sort_by(|a, b| a.dev_path.cmp(&b.dev_path));
    found
}

fn parse_hid_uevent(text: &str) -> Option<(u16, u16, String)> {
    let mut hid_id = None;
    let mut hid_name = String::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k {
            "HID_ID" => hid_id = Some(v),
            "HID_NAME" => hid_name = v.to_string(),
            _ => {}
        }
    }
    let parts: Vec<&str> = hid_id?.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let vid = u16::from_str_radix(parts[1], 16).ok()?;
    let pid = u16::from_str_radix(parts[2], 16).ok()?;
    Some((vid, pid, hid_name))
}

pub fn select_single_device(
    devices: &[HidDeviceInfo],
    override_path: Option<&Path>,
) -> Result<HidDeviceInfo, HidError> {
    let candidates: Vec<&HidDeviceInfo> = devices.iter().filter(|d| d.has_vendor_ff83).collect();
    if let Some(target) = override_path {
        return candidates
            .into_iter()
            .find(|d| d.dev_path == target)
            .cloned()
            .ok_or(HidError::NotFound);
    }
    match candidates.as_slice() {
        [] => Err(HidError::NotFound),
        [one] => Ok((*one).clone()),
        many => Err(HidError::MultipleDevices(
            many.iter().map(|d| d.dev_path.clone()).collect(),
        )),
    }
}

/// Lightweight sysfs presence signature for hotplug polling (zero `/dev/hidraw` opens or USB I/O).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevicePresence {
    pub dev_path: PathBuf,
    pub vendor_id: u16,
    pub product_id: u16,
}

/// Returns the single vendor-`0xFF83` C3 presence signature under `sysfs_root`, or `None` when
/// absent or ambiguous (`MultipleDevices`).
pub fn probe_device_presence_at(sysfs_root: &Path) -> Option<DevicePresence> {
    let devs = discover_devices_at(sysfs_root);
    let dev = select_single_device(&devs, None).ok()?;
    Some(DevicePresence {
        dev_path: dev.dev_path,
        vendor_id: dev.vendor_id,
        product_id: dev.product_id,
    })
}

/// Tracks sysfs device presence across idle polling ticks with bounded retries for udev ACL races.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotplugTracker {
    last_seen: Option<DevicePresence>,
    retries_left: u8,
}

impl HotplugTracker {
    pub const MAX_CONNECT_RETRIES: u8 = 3;

    pub fn from_initial(initial: Option<DevicePresence>, status_ok: bool) -> Self {
        let retries_left = if initial.is_some() && !status_ok {
            Self::MAX_CONNECT_RETRIES
        } else {
            0
        };
        Self {
            last_seen: initial,
            retries_left,
        }
    }

    /// Records the result of a completed state probe (startup, action, stamp, or hotplug refresh).
    pub fn record_probe(&mut self, current: Option<DevicePresence>, status_ok: bool) {
        if current.is_none() && status_ok {
            return;
        }
        if current != self.last_seen {
            self.retries_left = if current.is_some() && !status_ok {
                Self::MAX_CONNECT_RETRIES
            } else {
                0
            };
            self.last_seen = current;
        } else if status_ok {
            self.retries_left = 0;
        }
    }

    /// Returns `true` when an idle tick should trigger a full state refresh.
    pub fn poll_should_refresh(
        &mut self,
        current: Option<DevicePresence>,
        has_status: bool,
    ) -> bool {
        if current != self.last_seen {
            self.retries_left = if current.is_some() {
                Self::MAX_CONNECT_RETRIES
            } else {
                0
            };
            self.last_seen = current;
            return true;
        }
        if self.last_seen.is_some() && !has_status && self.retries_left > 0 {
            self.retries_left -= 1;
            return true;
        }
        false
    }
}

pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// Single-instance per-user `flock(LOCK_EX | LOCK_NB)` preventing duplicate tray/GUI daemons.
pub struct SingleInstanceLock {
    _file: File,
    pub path: PathBuf,
}

pub enum SingleInstanceOutcome {
    Acquired(SingleInstanceLock),
    Busy,
    Error(io::Error),
}

/// Returns the process effective UID.
pub fn current_euid() -> u32 {
    // SAFETY: geteuid takes no arguments, cannot fail, and has no memory-safety preconditions.
    unsafe { libc::geteuid() }
}

/// Validates that the process is not running as root (`euid == 0`).
pub fn check_not_root(euid: u32) -> Result<(), &'static str> {
    if euid == 0 {
        return Err(
            "refusing to run as root (euid=0); install packaging/65-fosi-c3-uaccess.rules for non-root access",
        );
    }
    Ok(())
}

fn open_lock_file_nofollow(path: &Path, uid: u32) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("unsafe lock file ownership/type at {}", path.display()),
        ));
    }
    Ok(file)
}

impl SingleInstanceLock {
    pub fn try_acquire(dir: &Path, name: &str) -> SingleInstanceOutcome {
        let uid = current_euid();
        let path = dir.join(format!("{name}-{uid}.lock"));
        let file = match open_lock_file_nofollow(&path, uid) {
            Ok(f) => f,
            Err(e) => return SingleInstanceOutcome::Error(e),
        };
        // SAFETY: `file` owns a valid open fd for the duration of this call; flock takes an integer fd and flags.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        match check_posix_rc(rc) {
            Ok(_) => SingleInstanceOutcome::Acquired(Self { _file: file, path }),
            Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => SingleInstanceOutcome::Busy,
            Err(e) => SingleInstanceOutcome::Error(e),
        }
    }
}

/// Userspace `flock(LOCK_EX)` spanning an entire logical RMW transaction.
pub struct RuntimeLock {
    _file: File,
    pub path: PathBuf,
}

impl RuntimeLock {
    pub fn acquire(dir: &Path, timeout: Duration) -> Result<Self, HidError> {
        let path = dir.join("fosi-c3.lock");
        let file = open_lock_file_nofollow(&path, current_euid())?;

        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: `file` owns a valid open fd for the duration of this call; flock takes an integer fd and flags.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            match check_posix_rc(rc) {
                Ok(_) => return Ok(Self { _file: file, path }),
                Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => {
                    if Instant::now() >= deadline {
                        return Err(HidError::LockBusy(path));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(HidError::Io(e)),
            }
        }
    }
}

/// Atomically updates `$XDG_RUNTIME_DIR/fosi-c3.stamp` to notify `inotify` watchers (`fosi-c3-tray`).
pub const STAMP_FILENAME: &str = "fosi-c3.stamp";
static STAMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn create_stamp_temp_file(path: &Path, uid: u32) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != uid {
        let _ = fs::remove_file(path);
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("unsafe stamp temp file at {}", path.display()),
        ));
    }
    Ok(file)
}

pub fn write_stamp_atomic(dir: &Path, op: &str) -> io::Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let ts_ms = now.as_millis();
    let ts_nanos = now.as_nanos();
    let pid = std::process::id();
    let uid = current_euid();
    let payload = format!("ts={ts_ms}\npid={pid}\nop={op}\n");
    let final_path = dir.join(STAMP_FILENAME);
    let mut last_err = None;
    for _ in 0..4 {
        let seq = STAMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{STAMP_FILENAME}.{pid}.{ts_nanos}.{seq}"));
        let mut f = match create_stamp_temp_file(&tmp, uid) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        };
        let res = (|| -> io::Result<()> {
            f.write_all(payload.as_bytes())?;
            f.sync_data()?;
            drop(f);
            fs::rename(&tmp, &final_path)?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        return Ok(());
    }
    Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "stamp collision")))
}

/// Checks whether a raw Linux `inotify` read buffer contains an event whose NUL-trimmed
/// filename exactly equals `stamp_name` (ignoring temp files like `.fosi-c3.stamp.<pid>`).
pub fn inotify_buf_mentions_stamp(buf: &[u8], stamp_name: &str) -> bool {
    const HDR_LEN: usize = std::mem::size_of::<libc::inotify_event>();
    let target = stamp_name.as_bytes();
    let mut off = 0;
    while off + HDR_LEN <= buf.len() {
        let name_len =
            u32::from_ne_bytes([buf[off + 12], buf[off + 13], buf[off + 14], buf[off + 15]])
                as usize;
        let name_start = off + HDR_LEN;
        let Some(next_off) = name_start.checked_add(name_len) else {
            break;
        };
        if next_off > buf.len() {
            break;
        }
        let raw_name = &buf[name_start..next_off];
        let trimmed = match raw_name.iter().position(|&b| b == 0) {
            Some(nul) => &raw_name[..nul],
            None => raw_name,
        };
        if trimmed == target {
            return true;
        }
        off = next_off;
    }
    false
}

/// Handle that wakes and joins the background `inotify` stamp watcher cleanly on `stop()`/`Drop`.
pub struct StampWatcherHandle {
    wake_wr: Option<OwnedFd>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl StampWatcherHandle {
    fn empty() -> Self {
        Self {
            wake_wr: None,
            thread: None,
        }
    }

    /// Signals the watcher thread to stop immediately and joins it.
    pub fn stop(&mut self) {
        if let Some(wr) = self.wake_wr.take() {
            let byte = [1u8];
            // SAFETY: `wr` is a valid open write end of our wakeup pipe; writing 1 byte wakes `poll()`.
            let _ = unsafe { libc::write(wr.as_raw_fd(), byte.as_ptr().cast(), byte.len()) };
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StampWatcherHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Spawns a lightweight background `inotify` watcher for `fosi-c3.stamp` updates in `dir`.
/// Invokes `on_stamp()` on every matching event; stops cleanly when it returns `false`
/// or when the returned [`StampWatcherHandle`] is stopped/dropped.
pub fn spawn_stamp_watcher<F>(dir: PathBuf, mut on_stamp: F) -> StampWatcherHandle
where
    F: FnMut() -> bool + Send + 'static,
{
    let _ = fs::create_dir_all(&dir);
    let mut pipe_fds = [0 as libc::c_int; 2];
    // SAFETY: `pipe_fds` points to 2 writable `c_int` slots; flags are valid POSIX pipe2 flags.
    if let Err(e) = check_posix_rc(unsafe {
        libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK)
    }) {
        eprintln!("fosi-c3: stamp watcher pipe2 failed: {e}");
        return StampWatcherHandle::empty();
    }
    // SAFETY: `pipe2` succeeded and returned two distinct owned fds.
    let (wake_rd, wake_wr) = unsafe {
        (
            OwnedFd::from_raw_fd(pipe_fds[0]),
            OwnedFd::from_raw_fd(pipe_fds[1]),
        )
    };
    let handle = match std::thread::Builder::new()
        .name("stamp-watcher".into())
        .spawn(move || {
            let Ok(c_dir) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
                return;
            };
            // SAFETY: inotify_init1 takes a bitmask flag and returns a new fd or -1.
            let Ok(raw_fd) = check_posix_rc(unsafe { libc::inotify_init1(libc::IN_CLOEXEC) })
            else {
                eprintln!(
                    "fosi-c3: stamp watcher inotify_init1 failed: {}",
                    io::Error::last_os_error()
                );
                return;
            };
            // SAFETY: `check_posix_rc` verified `raw_fd >= 0`; ownership transfers to `OwnedFd`.
            let inotify_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            // SAFETY: `inotify_fd` is valid and `c_dir` is a valid NUL-terminated CString alive during the call.
            if let Err(e) = check_posix_rc(unsafe {
                libc::inotify_add_watch(
                    inotify_fd.as_raw_fd(),
                    c_dir.as_ptr(),
                    libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE,
                )
            }) {
                eprintln!("fosi-c3: stamp watcher inotify_add_watch failed: {e}");
                return;
            }
            let mut poll_fds = [
                libc::pollfd {
                    fd: inotify_fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wake_rd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let mut buf = [0u8; 4096];
            loop {
                poll_fds[0].revents = 0;
                poll_fds[1].revents = 0;
                // SAFETY: `poll_fds` contains 2 valid open descriptors for the duration of this call.
                let prc = unsafe {
                    libc::poll(poll_fds.as_mut_ptr(), poll_fds.len() as libc::nfds_t, -1)
                };
                if prc < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if poll_fds[1].revents != 0 {
                    break;
                }
                if (poll_fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                    break;
                }
                if (poll_fds[0].revents & libc::POLLIN) == 0 {
                    continue;
                }
                // SAFETY: `inotify_fd` is valid and `buf` is a live writable buffer of length `buf.len()`.
                let n = unsafe {
                    libc::read(inotify_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
                };
                if n < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if n == 0 {
                    break;
                }
                if inotify_buf_mentions_stamp(&buf[..n as usize], STAMP_FILENAME) && !on_stamp() {
                    break;
                }
            }
        }) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("fosi-c3: stamp watcher spawn failed: {e}");
            return StampWatcherHandle::empty();
        }
    };
    StampWatcherHandle {
        wake_wr: Some(wake_wr),
        thread: Some(handle),
    }
}

/// Low-level transport abstraction enabling 100% hermetic unit tests.
pub trait Transport {
    fn info(&self) -> &HidDeviceInfo;
    fn write_output(&mut self, wire: &[u8; WIRE_LEN]) -> Result<(), HidError>;
    fn get_feature(&mut self) -> Result<[u8; WIRE_LEN], HidError>;
    fn sleep(&mut self, dur: Duration);
}

/// Real Linux `/dev/hidrawN` transport (ephemeral fd, never held open idle).
pub struct LinuxHidTransport {
    fd: OwnedFd,
    info: HidDeviceInfo,
}

impl LinuxHidTransport {
    pub fn open(info: HidDeviceInfo) -> Result<Self, HidError> {
        let c_path =
            std::ffi::CString::new(info.dev_path.as_os_str().as_encoded_bytes()).map_err(|_| {
                HidError::Io(io::Error::new(io::ErrorKind::InvalidInput, "nul in path"))
            })?;
        // SAFETY: `c_path` is a valid NUL-terminated CString alive during the call; flags do not include O_CREAT.
        let raw_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        let fd = match check_posix_rc(raw_fd) {
            // SAFETY: `check_posix_rc` verified `valid >= 0`, and ownership transfers exclusively to `OwnedFd`.
            Ok(valid) => unsafe { OwnedFd::from_raw_fd(valid) },
            Err(e)
                if e.raw_os_error() == Some(libc::EACCES)
                    || e.raw_os_error() == Some(libc::EPERM) =>
            {
                return Err(HidError::NoPermission(info.dev_path));
            }
            Err(e) => return Err(HidError::Io(e)),
        };
        let file = File::from(fd);
        let meta = file.metadata()?;
        if !meta.file_type().is_char_device() {
            return Err(HidError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "hidraw path is not a char device: {}",
                    info.dev_path.display()
                ),
            )));
        }
        Ok(Self {
            fd: file.into(),
            info,
        })
    }
}

fn is_disconnect_raw_os_error(code: i32) -> bool {
    matches!(
        code,
        libc::ENODEV | libc::EIO | libc::EPIPE | libc::ESHUTDOWN
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteStep {
    Done,
    RetryImmediate,
    RetryDelayed,
    Disconnect,
    ShortWrite(isize),
    IoErr,
}

fn classify_hid_write(
    n: isize,
    expected: usize,
    raw_errno: Option<i32>,
    before_deadline: bool,
) -> WriteStep {
    if n == expected as isize {
        return WriteStep::Done;
    }
    if n >= 0 {
        return WriteStep::ShortWrite(n);
    }
    match raw_errno {
        Some(libc::EINTR) if before_deadline => WriteStep::RetryImmediate,
        Some(libc::EAGAIN) if before_deadline => WriteStep::RetryDelayed,
        Some(code) if is_disconnect_raw_os_error(code) => WriteStep::Disconnect,
        _ => WriteStep::IoErr,
    }
}

impl Transport for LinuxHidTransport {
    fn info(&self) -> &HidDeviceInfo {
        &self.info
    }

    fn write_output(&mut self, wire: &[u8; WIRE_LEN]) -> Result<(), HidError> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: `self.fd` is a valid open `OwnedFd` and `wire` is a live readable 64-byte slice.
            let n = unsafe {
                libc::write(
                    self.fd.as_raw_fd(),
                    wire.as_ptr().cast::<libc::c_void>(),
                    wire.len(),
                )
            };
            let err = if n < 0 {
                Some(io::Error::last_os_error())
            } else {
                None
            };
            match classify_hid_write(
                n,
                wire.len(),
                err.as_ref().and_then(io::Error::raw_os_error),
                Instant::now() < deadline,
            ) {
                WriteStep::Done => return Ok(()),
                WriteStep::RetryImmediate => continue,
                WriteStep::RetryDelayed => std::thread::sleep(Duration::from_millis(2)),
                WriteStep::Disconnect => return Err(HidError::Disconnected),
                WriteStep::ShortWrite(got) => {
                    return Err(HidError::Io(io::Error::new(
                        io::ErrorKind::WriteZero,
                        format!("short HID write: {got}/{} bytes", wire.len()),
                    )));
                }
                WriteStep::IoErr => {
                    return Err(HidError::Io(
                        err.unwrap_or_else(|| io::Error::other("HID write failed")),
                    ));
                }
            }
        }
    }

    fn get_feature(&mut self) -> Result<[u8; WIRE_LEN], HidError> {
        let mut buf = [0u8; WIRE_LEN];
        for attempt in 0..4 {
            buf[0] = REPORT_ID;
            // SAFETY: `self.fd` is a valid open hidraw fd and `buf` is a live writable `WIRE_LEN`-byte array matching `HIDIOCGFEATURE_64`.
            let rc = unsafe {
                libc::ioctl(
                    self.fd.as_raw_fd(),
                    HIDIOCGFEATURE_64 as libc::c_ulong,
                    buf.as_mut_ptr(),
                )
            };
            match check_posix_rc(rc) {
                Ok(_) => return Ok(buf),
                Err(e) if e.raw_os_error() == Some(libc::EINTR) && attempt < 3 => continue,
                Err(e) if e.raw_os_error().is_some_and(is_disconnect_raw_os_error) => {
                    return Err(HidError::Disconnected);
                }
                Err(e) => return Err(HidError::Io(e)),
            }
        }
        Err(HidError::Io(io::Error::from_raw_os_error(libc::EINTR)))
    }

    fn sleep(&mut self, dur: Duration) {
        std::thread::sleep(dur);
    }
}

/// Deterministic in-memory mock transport for unit tests (zero hardware, zero sleep).
pub struct MockTransport {
    pub info: HidDeviceInfo,
    pub sent: Vec<[u8; WIRE_LEN]>,
    pub replies: VecDeque<Result<[u8; WIRE_LEN], HidError>>,
}

impl MockTransport {
    pub fn new(replies: Vec<[u8; WIRE_LEN]>) -> Self {
        Self {
            info: HidDeviceInfo {
                dev_path: PathBuf::from("/dev/hidraw99"),
                vendor_id: 0x152A,
                product_id: 0x8977,
                hid_name: "Mock Fosi Audio C3".to_string(),
                has_vendor_ff83: true,
                report_desc_len: 83,
            },
            sent: Vec::new(),
            replies: replies.into_iter().map(Ok).collect(),
        }
    }
}

impl Transport for MockTransport {
    fn info(&self) -> &HidDeviceInfo {
        &self.info
    }

    fn write_output(&mut self, wire: &[u8; WIRE_LEN]) -> Result<(), HidError> {
        self.sent.push(*wire);
        Ok(())
    }

    fn get_feature(&mut self) -> Result<[u8; WIRE_LEN], HidError> {
        self.replies
            .pop_front()
            .unwrap_or(Err(HidError::Disconnected))
    }

    fn sleep(&mut self, _dur: Duration) {}
}

pub struct C3Client<T: Transport> {
    transport: T,
    pub caps: Capabilities,
    query_wait: Duration,
    max_retries: usize,
    cached_fw: Option<FirmwareVersion>,
    pub recorder: FlightRecorder,
}

impl<T: Transport> C3Client<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            caps: Capabilities::for_c3_fw13(),
            query_wait: DEFAULT_QUERY_WAIT,
            max_retries: DEFAULT_MAX_RETRIES,
            cached_fw: None,
            recorder: FlightRecorder::default(),
        }
    }

    pub fn info(&self) -> &HidDeviceInfo {
        self.transport.info()
    }

    fn query_inner(
        &mut self,
        cmd: Cmd,
        payload: &[u8],
        resend_on_stale: bool,
    ) -> Result<Vec<u8>, HidError> {
        let pkt = proto::build_packet(cmd, payload)?;
        let mut last_proto_err: Option<ProtoError> = None;
        for attempt in 0..self.max_retries {
            if attempt == 0 || resend_on_stale {
                self.recorder.record(
                    TraceKind::HidTx,
                    Some(cmd as u8),
                    &pkt,
                    format!("try={}", attempt + 1),
                );
                self.transport.write_output(&pkt)?;
            }
            let mult = (attempt as u32) + 1;
            self.transport.sleep(self.query_wait * mult);
            let reply = self.transport.get_feature()?;
            self.recorder
                .record(TraceKind::HidRx, Some(cmd as u8), &reply, "feature");
            match proto::parse_reply(cmd, &reply) {
                Ok(data) => return Ok(data.to_vec()),
                Err(e) => last_proto_err = Some(e),
            }
        }
        let detail = match last_proto_err {
            Some(e) => format!("no valid reply after retries: {e}"),
            None => "no valid reply after retries".to_string(),
        };
        self.recorder
            .record(TraceKind::Error, Some(cmd as u8), &[], detail);
        Err(HidError::NoValidReply {
            cmd: cmd as u8,
            attempts: self.max_retries,
        })
    }

    pub fn query(&mut self, cmd: Cmd, payload: &[u8]) -> Result<Vec<u8>, HidError> {
        self.query_inner(cmd, payload, true)
    }

    /// Single-write query for non-idempotent `Set*` commands: writes once, then polls
    /// `get_feature` up to `max_retries` on stale/mismatched headers without re-sending.
    pub fn query_write(&mut self, cmd: Cmd, payload: &[u8]) -> Result<Vec<u8>, HidError> {
        self.query_inner(cmd, payload, false)
    }

    fn is_disconnect_io_error(err: &io::Error) -> bool {
        if err.kind() == io::ErrorKind::BrokenPipe || err.kind() == io::ErrorKind::NotConnected {
            return true;
        }
        err.raw_os_error().is_some_and(is_disconnect_raw_os_error)
    }

    pub fn ensure_write_allowed(
        &mut self,
        allow_untested_fw: bool,
    ) -> Result<FirmwareVersion, HidError> {
        let fw = match self.cached_fw {
            Some(v) => v,
            None => self.firmware_version()?,
        };
        if !allow_untested_fw && !fw.is_write_certified() {
            return Err(HidError::Safety(SafetyError::UntestedFirmware(fw)));
        }
        Ok(fw)
    }

    fn send_reenum_cmd_once(&mut self, cmd: Cmd, payload: &[u8]) -> Result<UacSwitchAck, HidError> {
        let pkt = proto::build_packet(cmd, payload)?;
        self.recorder
            .record(TraceKind::HidTx, Some(cmd as u8), &pkt, "single-shot");
        self.transport.write_output(&pkt)?;
        self.transport.sleep(self.query_wait);
        match self.transport.get_feature() {
            Ok(reply) => {
                self.recorder
                    .record(TraceKind::HidRx, Some(cmd as u8), &reply, "feature");
                proto::parse_reply(cmd, &reply)?;
                Ok(UacSwitchAck::Replied)
            }
            Err(HidError::Disconnected) => Ok(UacSwitchAck::DisconnectedAfterWrite),
            Err(HidError::Io(e)) if Self::is_disconnect_io_error(&e) => {
                Ok(UacSwitchAck::DisconnectedAfterWrite)
            }
            Err(e) => Err(e),
        }
    }

    /// Single-shot `Cmd::SetUacMode (155)` send (`0 = UAC 2.0`, `1 = UAC 1.0`).
    /// Never blindly retries after `write_output` succeeds; tolerates USB disconnect
    /// during `get_feature` so callers can verify via authoritative sysfs re-enumeration.
    pub fn send_uac_mode_once(
        &mut self,
        uac1: bool,
        allow_untested_fw: bool,
    ) -> Result<UacSwitchAck, HidError> {
        self.ensure_write_allowed(allow_untested_fw)?;
        self.send_reenum_cmd_once(Cmd::SetUacMode, &[u8::from(uac1)])
    }

    /// Single-shot `Cmd::SetGameMode (164)` send for re-enumerating `Spatial71` transitions.
    /// Never blindly retries after `write_output` succeeds; tolerates USB disconnect
    /// during `get_feature` so callers can verify via re-enumeration and `game_mode()` readback.
    pub fn send_game_mode_once(
        &mut self,
        mode: GameMode,
        allow_untested_fw: bool,
    ) -> Result<UacSwitchAck, HidError> {
        self.ensure_write_allowed(allow_untested_fw)?;
        if mode != GameMode::Off && self.eq_enabled()? {
            let _ = self.query_write(Cmd::SetEqEnable, &[0])?;
        }
        self.send_reenum_cmd_once(Cmd::SetGameMode, &[mode as u8])
    }

    pub fn ns_process(&mut self) -> Result<bool, HidError> {
        let d = self.query(Cmd::GetNsProcess, &[])?;
        let val = *d.first().ok_or(ProtoError::ShortReply {
            cmd: Cmd::GetNsProcess as u8,
            got: 0,
            need: 1,
        })?;
        Ok(val != 0)
    }

    pub fn set_ns_process(&mut self, on: bool, allow_untested_fw: bool) -> Result<bool, HidError> {
        let fw = self.ensure_write_allowed(allow_untested_fw)?;
        if !fw.supports_fps_bank_v15() {
            return Err(HidError::Safety(SafetyError::UntestedFirmware(fw)));
        }
        if !self.current_uac_mode()?.is_uac1() {
            return Err(HidError::UnsupportedInUac2("AI NR (FW 193)"));
        }
        let _ = self.query_write(Cmd::SetNsProcess, &[u8::from(on)])?;
        self.ns_process()
    }

    fn ensure_fw15_uac1_write(
        &mut self,
        allow_untested_fw: bool,
        feature: &'static str,
    ) -> Result<FirmwareVersion, HidError> {
        let fw = self.ensure_write_allowed(allow_untested_fw)?;
        if !fw.supports_fps_bank_v15() {
            return Err(HidError::Safety(SafetyError::UntestedFirmware(fw)));
        }
        if !self.current_uac_mode()?.is_uac1() {
            return Err(HidError::UnsupportedInUac2(feature));
        }
        Ok(fw)
    }

    /// Reads Mic Monitor / Sidetone (`GET_LISTEN_SWITCH` = 180).
    pub fn listen_switch(&mut self) -> Result<bool, HidError> {
        let d = self.query(Cmd::GetListenSwitch, &[])?;
        let val = *d.first().ok_or(ProtoError::ShortReply {
            cmd: Cmd::GetListenSwitch as u8,
            got: 0,
            need: 1,
        })?;
        Ok(val != 0)
    }

    /// Sets Mic Monitor / Sidetone (`SET_LISTEN_SWITCH` = 179) with readback verification.
    /// Note: WebHID polls `GET_MUTE_SWITCH` (178) 500ms after turning monitor off because the
    /// firmware may couple monitor/mute state internally.
    pub fn set_listen_switch(
        &mut self,
        on: bool,
        allow_untested_fw: bool,
    ) -> Result<bool, HidError> {
        let _fw = self.ensure_fw15_uac1_write(allow_untested_fw, "Mic Monitor (FW 179)")?;
        let _ = self.query_write(Cmd::SetListenSwitch, &[u8::from(on)])?;
        self.listen_switch()
    }

    /// Reads Voice Change mode (`GET_NS_VOICE_MODE` = 196).
    pub fn ns_voice_mode(&mut self) -> Result<VoiceMode, HidError> {
        let d = self.query(Cmd::GetNsVoiceMode, &[])?;
        let raw = *d.first().ok_or(ProtoError::ShortReply {
            cmd: Cmd::GetNsVoiceMode as u8,
            got: 0,
            need: 1,
        })?;
        Ok(VoiceMode::from_wire(raw)?)
    }

    /// Sets Voice Change mode (`SET_NS_VOICE_MODE` = 195) with readback verification.
    pub fn set_ns_voice_mode(
        &mut self,
        mode: VoiceMode,
        allow_untested_fw: bool,
    ) -> Result<VoiceMode, HidError> {
        let _fw = self.ensure_fw15_uac1_write(allow_untested_fw, "Voice Change (FW 195)")?;
        let _ = self.query_write(Cmd::SetNsVoiceMode, &[mode as u8])?;
        self.ns_voice_mode()
    }

    /// Reads independent FPS DSP module enables (`GET_FPS_MODULE_ENABLE` = 182): `[drc, fps, eq]`.
    pub fn fps_module_enable(&mut self) -> Result<FpsModuleEnable, HidError> {
        let d = self.query(Cmd::GetFpsModuleEnable, &[])?;
        Ok(FpsModuleEnable::from_wire(&d)?)
    }

    /// Sets independent FPS DSP module enables (`SET_FPS_MODULE_ENABLE` = 181).
    pub fn set_fps_module_enable(
        &mut self,
        flags: FpsModuleEnable,
        allow_untested_fw: bool,
    ) -> Result<FpsModuleEnable, HidError> {
        let _fw = self.ensure_fw15_uac1_write(allow_untested_fw, "FPS Module Enable (FW 181)")?;
        let _ = self.query_write(Cmd::SetFpsModuleEnable, &flags.to_wire())?;
        self.fps_module_enable()
    }

    /// Reads Blast Suppression DRC level (`GET_FPS_DRC_MODE` = 190).
    pub fn fps_drc_mode(&mut self) -> Result<u8, HidError> {
        let d = self.query(Cmd::GetFpsDrcMode, &[])?;
        let raw = *d.first().ok_or(ProtoError::ShortReply {
            cmd: Cmd::GetFpsDrcMode as u8,
            got: 0,
            need: 1,
        })?;
        Ok(raw)
    }

    /// Sets Blast Suppression DRC level (`SET_FPS_DRC_MODE` = 189), bounded by `max_drc_level(fw)`.
    pub fn set_fps_drc_mode(&mut self, level: u8, allow_untested_fw: bool) -> Result<u8, HidError> {
        let fw =
            self.ensure_fw15_uac1_write(allow_untested_fw, "Blast Suppression DRC (FW 189)")?;
        let max =
            proto::max_drc_level(fw).ok_or(HidError::Safety(SafetyError::UntestedFirmware(fw)))?;
        if level > max {
            return Err(ProtoError::InvalidDrcMode { level, max }.into());
        }
        let _ = self.query_write(Cmd::SetFpsDrcMode, &[level])?;
        self.fps_drc_mode()
    }

    /// Write-only input source switch (`SET_INPUT_SOURCE` = 176: `0=USB, 1=OPT, 2=COAX`).
    /// No `GET` opcode exists; switching away from `USB` cuts host audio.
    pub fn set_input_source(
        &mut self,
        src: InputSource,
        allow_untested_fw: bool,
    ) -> Result<(), HidError> {
        let fw = self.ensure_write_allowed(allow_untested_fw)?;
        if !fw.supports_fps_bank_v15() {
            return Err(HidError::Safety(SafetyError::UntestedFirmware(fw)));
        }
        let _ = self.query_write(Cmd::SetInputSource, &[src as u8])?;
        Ok(())
    }

    fn ensure_valid_fps_slot(&mut self, slot: u8) -> Result<FirmwareVersion, HidError> {
        let fw = match self.cached_fw {
            Some(f) => f,
            None => self.firmware_version()?,
        };
        let layout =
            proto::fps_eq_layout(fw).ok_or(HidError::Safety(SafetyError::UntestedFirmware(fw)))?;
        if slot >= layout.total_count {
            return Err(ProtoError::InvalidFpsEqSlot {
                slot,
                max: layout.total_count,
            }
            .into());
        }
        Ok(fw)
    }

    /// Read-only active 10-band FPS PEQ slot index (`GET_FPS_EQ_MODE` = 184).
    pub fn fps_eq_mode(&mut self) -> Result<u8, HidError> {
        let d = self.query(Cmd::GetFpsEqMode, &[])?;
        Ok(*d.first().ok_or(ProtoError::ShortReply {
            cmd: Cmd::GetFpsEqMode as u8,
            got: 0,
            need: 1,
        })?)
    }

    /// Read-only 10-band FPS PEQ preset name (`GET_FPS_EQ_MODE_NAME` = 188).
    /// Slices at the first NUL byte and uses lossy UTF-8 decoding for 16-byte CJK names.
    pub fn fps_eq_mode_name(&mut self, slot: u8) -> Result<String, HidError> {
        self.ensure_valid_fps_slot(slot)?;
        let d = self.query(Cmd::GetFpsEqModeName, &[slot])?;
        Ok(parse_fps_eq_mode_name(&d, slot)?)
    }

    /// Read-only 10-band FPS PEQ pre-gain in dB (`GET_FPS_PRE_GAIN` = 199).
    pub fn fps_eq_pre_gain(&mut self, slot: u8) -> Result<f32, HidError> {
        self.ensure_valid_fps_slot(slot)?;
        let d = self.query(Cmd::GetFpsPreGain, &[slot])?;
        Ok(parse_fps_eq_pre_gain(&d, slot)?)
    }

    /// Read-only 10-band FPS PEQ band (`GET_FPS_EQ_BAND` = 186).
    pub fn fps_eq_band(&mut self, band: u8, slot: u8) -> Result<FpsEqBand, HidError> {
        if usize::from(band) >= FPS_EQ_BANDS {
            return Err(ProtoError::InvalidFpsEqBand(format!(
                "band {band} out of range (max {})",
                FPS_EQ_BANDS - 1
            ))
            .into());
        }
        self.ensure_valid_fps_slot(slot)?;
        let d = self.query(Cmd::GetFpsEqBand, &[band, slot])?;
        Ok(parse_fps_eq_band(&d, band, slot)?)
    }

    fn ensure_writable_fps_slot(
        &mut self,
        slot: u8,
        allow_untested_fw: bool,
        feature: &'static str,
    ) -> Result<FirmwareVersion, HidError> {
        let fw = self.ensure_fw15_uac1_write(allow_untested_fw, feature)?;
        let layout =
            proto::fps_eq_layout(fw).ok_or(HidError::Safety(SafetyError::UntestedFirmware(fw)))?;
        if slot >= layout.total_count {
            return Err(ProtoError::InvalidFpsEqSlot {
                slot,
                max: layout.total_count,
            }
            .into());
        }
        if slot >= layout.custom_count {
            return Err(HidError::Safety(SafetyError::ReadonlyPreset(slot)));
        }
        Ok(fw)
    }

    /// Selects the active 10-band FPS PEQ slot (`SET_FPS_EQ_MODE` = 183; payload mirrors 184).
    pub fn set_fps_eq_mode(&mut self, slot: u8, allow_untested_fw: bool) -> Result<u8, HidError> {
        let _ = self.ensure_fw15_uac1_write(allow_untested_fw, "FPS EQ Mode Select (FW 183)")?;
        let _ = self.ensure_valid_fps_slot(slot)?;
        let _ = self.query_write(Cmd::SetFpsEqMode, &[slot])?;
        self.fps_eq_mode()
    }

    /// Renames a writable custom 10-band FPS PEQ slot (`SET_FPS_EQ_MODE_NAME` = 187; mirrors 188).
    pub fn set_fps_eq_mode_name(
        &mut self,
        slot: u8,
        name: &str,
        allow_untested_fw: bool,
    ) -> Result<String, HidError> {
        let _ = self.ensure_writable_fps_slot(slot, allow_untested_fw, "FPS EQ Name (FW 187)")?;
        let mut payload = [0u8; 17];
        payload[0] = slot;
        let nb = proto::truncate_utf8_bytes(name, FPS_EQ_NAME_BYTES);
        payload[1..1 + nb.len()].copy_from_slice(nb);
        let _ = self.query_write(Cmd::SetFpsEqModeName, &payload)?;
        self.fps_eq_mode_name(slot)
    }

    /// Sets pre-gain on a writable custom 10-band FPS PEQ slot (`SET_FPS_PRE_GAIN` = 198; mirrors 199).
    pub fn set_fps_eq_pre_gain(
        &mut self,
        slot: u8,
        db: f32,
        allow_untested_fw: bool,
    ) -> Result<f32, HidError> {
        proto::validate_fps_pre_gain(db)?;
        let _ =
            self.ensure_writable_fps_slot(slot, allow_untested_fw, "FPS EQ Pre-Gain (FW 198)")?;
        let mut payload = [0u8; 5];
        payload[0] = slot;
        payload[1..5].copy_from_slice(&db.to_le_bytes());
        let _ = self.query_write(Cmd::SetFpsPreGain, &payload)?;
        self.fps_eq_pre_gain(slot)
    }

    /// Writes one band on a writable custom 10-band FPS PEQ slot (`SET_FPS_EQ_BAND` = 185).
    ///
    /// Live-verified on `FW 1.6.2 (152b:21c1)`:
    /// - Wire payload is **15 bytes** (`[band, slot, filter_type, fc, q, gain]`, **no** `enabled`
    ///   byte; `GET_FPS_EQ_BAND` = 186 returns 16 bytes with `enabled` at offset 2).
    /// - Firmware only commits `185` when `band.mode` is the currently active FPS slot
    ///   (`set_fps_eq_mode(slot)` first); on inactive slots it ACKs without changing storage.
    pub fn set_fps_eq_band(
        &mut self,
        band: &FpsEqBand,
        allow_untested_fw: bool,
    ) -> Result<FpsEqBand, HidError> {
        proto::validate_fps_eq_band(band)?;
        let _ = self.ensure_writable_fps_slot(
            band.mode,
            allow_untested_fw,
            "FPS EQ Band Write (FW 185)",
        )?;
        let mut payload = [0u8; 15];
        payload[0] = band.band;
        payload[1] = band.mode;
        payload[2] = band.filter_type.to_wire();
        payload[3..7].copy_from_slice(&band.freq_hz.to_le_bytes());
        payload[7..11].copy_from_slice(&band.q.to_le_bytes());
        payload[11..15].copy_from_slice(&band.gain_db.to_le_bytes());
        let _ = self.query_write(Cmd::SetFpsEqBand, &payload)?;
        self.fps_eq_band(band.band, band.mode)
    }

    fn ensure_valid_game_cfg_slot(&mut self, slot: u8) -> Result<FirmwareVersion, HidError> {
        let fw = match self.cached_fw {
            Some(f) => f,
            None => self.firmware_version()?,
        };
        if !fw.supports_game_config_v16() {
            return Err(HidError::Safety(SafetyError::UntestedFirmware(fw)));
        }
        if slot >= GAME_CONFIG_COUNT {
            return Err(ProtoError::InvalidGameConfigSlot {
                slot,
                max: GAME_CONFIG_COUNT,
            }
            .into());
        }
        Ok(fw)
    }

    /// Reads a Custom Game Config slot (`GET_GAME_CONFIG` = 201, FW `>= 1.6.0`).
    pub fn game_config(&mut self, slot: u8) -> Result<GameConfig, HidError> {
        self.ensure_valid_game_cfg_slot(slot)?;
        let d = self.query(Cmd::GetGameConfig, &[slot])?;
        Ok(GameConfig::from_wire(&d, slot)?)
    }

    /// Writes a Custom Game Config slot (`SET_GAME_CONFIG` = 200; wire layout mirrors 201).
    pub fn set_game_config(
        &mut self,
        cfg: &GameConfig,
        allow_untested_fw: bool,
    ) -> Result<GameConfig, HidError> {
        let fw = self.ensure_fw15_uac1_write(allow_untested_fw, "Game Config Write (FW 200)")?;
        let max_drc =
            proto::max_drc_level(fw).ok_or(HidError::Safety(SafetyError::UntestedFirmware(fw)))?;
        if !fw.supports_game_config_v16() {
            return Err(HidError::Safety(SafetyError::UntestedFirmware(fw)));
        }
        if cfg.drc_level > max_drc {
            return Err(ProtoError::InvalidDrcMode {
                level: cfg.drc_level,
                max: max_drc,
            }
            .into());
        }
        let wire = cfg.to_wire()?;
        let _ = self.query_write(Cmd::SetGameConfig, &wire)?;
        self.game_config(cfg.slot)
    }

    /// Advances Blast Suppression DRC one step (`OFF -> 0 -> ... -> max -> OFF`) under UAC 1.0.
    pub fn cycle_drc(&mut self, allow_untested_fw: bool) -> Result<(bool, u8), HidError> {
        let fw = self.ensure_fw15_uac1_write(allow_untested_fw, "Blast DRC Cycle (FW 181/189)")?;
        let max =
            proto::max_drc_level(fw).ok_or(HidError::Safety(SafetyError::UntestedFirmware(fw)))?;
        let cur_en = self.fps_module_enable()?;
        let cur_lvl = self.fps_drc_mode()?;
        let (next_en, next_lvl) = proto::next_drc_step(cur_en.drc, cur_lvl, max);
        let applied_lvl = if next_en {
            self.set_fps_drc_mode(next_lvl, allow_untested_fw)?
        } else {
            cur_lvl
        };
        let applied = self.set_fps_module_enable(
            FpsModuleEnable {
                drc: next_en,
                ..cur_en
            },
            allow_untested_fw,
        )?;
        Ok((applied.drc, applied_lvl))
    }

    pub fn firmware_version(&mut self) -> Result<FirmwareVersion, HidError> {
        let d = self.query(Cmd::GetFirmwareVersion, &[])?;
        let fw = FirmwareVersion::from_wire(&d)?;
        self.cached_fw = Some(fw);
        Ok(fw)
    }

    pub fn current_uac_mode(&mut self) -> Result<UacMode, HidError> {
        let d = self.query(Cmd::GetCurrentUacMode, &[])?;
        if d.len() < 9 {
            return Err(ProtoError::ShortReply {
                cmd: Cmd::GetCurrentUacMode as u8,
                got: d.len(),
                need: 9,
            }
            .into());
        }
        Ok(UacMode {
            index: d[0],
            name: proto::decode_cstr(&d[1..9]),
        })
    }

    pub fn uac_mode_info(&mut self) -> Result<Vec<UacMode>, HidError> {
        let d = self.query(Cmd::GetUacModeInfo, &[])?;
        Ok(proto::parse_uac_mode_list(&d)?)
    }

    pub fn sample_format(&mut self) -> Result<SampleFormat, HidError> {
        let d = self.query(Cmd::GetSampleFormat, &[])?;
        if d.len() < 5 {
            return Err(ProtoError::ShortReply {
                cmd: Cmd::GetSampleFormat as u8,
                got: d.len(),
                need: 5,
            }
            .into());
        }
        let rate_hz = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
        Ok(SampleFormat {
            rate_hz,
            format_code: d[4],
        })
    }

    pub fn volume(&mut self) -> Result<VolumeAtten, HidError> {
        let d = self.query(Cmd::GetVolume, &[])?;
        let raw = *d.first().ok_or(ProtoError::ShortReply {
            cmd: Cmd::GetVolume as u8,
            got: 0,
            need: 1,
        })?;
        Ok(VolumeAtten::from_half_db_raw(raw)?)
    }

    pub fn set_volume_checked(
        &mut self,
        target: VolumeAtten,
        force: bool,
        allow_untested_fw: bool,
    ) -> Result<VolumeAtten, HidError> {
        self.ensure_write_allowed(allow_untested_fw)?;
        let cur = self.volume()?;
        let gain = self.gain()?;
        cur.check_jump_guard(target, gain, force)?;
        let raw = target.to_wire_byte();
        let d = self.query_write(Cmd::SetVolume, &[raw])?;
        let echoed = *d.first().ok_or(ProtoError::ShortReply {
            cmd: Cmd::SetVolume as u8,
            got: 0,
            need: 1,
        })?;
        Ok(VolumeAtten::from_half_db_raw(echoed)?)
    }

    pub fn panic_safe_drop(&mut self, allow_untested_fw: bool) -> Result<(), HidError> {
        self.ensure_write_allowed(allow_untested_fw)?;
        // Drop volume FIRST and always attempt gain drop even if volume command fails.
        let vol_res = self.query_write(Cmd::SetVolume, &[VolumeAtten::panic_safe().to_wire_byte()]);
        let gain_res = self.query_write(Cmd::SetGainMode, &[GainMode::Low as u8]);
        vol_res.and(gain_res).map(|_| ())
    }

    /// Live-verified on FW 1.6.2 (2026-12-23): `GET_MUTE_SWITCH` (178) reports hardware MIC mute,
    /// NOT headphone/output mute (use `volume() == VolumeAtten::Mute` for output mute).
    pub fn mute(&mut self) -> Result<bool, HidError> {
        let d = self.query(Cmd::GetMuteSwitch, &[])?;
        Ok(d.first().copied().unwrap_or(0) != 0)
    }

    /// Live-verified on FW 1.6.2 (2026-12-23): `SET_MUTE_SWITCH` (177) toggles hardware MIC mute
    /// (silences mic + sidetone, lights MUTE LED, leaves playback running).
    pub fn set_mute(&mut self, muted: bool, allow_untested_fw: bool) -> Result<(), HidError> {
        self.ensure_write_allowed(allow_untested_fw)?;
        let _ = self.query_write(Cmd::SetMuteSwitch, &[u8::from(muted)])?;
        Ok(())
    }

    pub fn gain(&mut self) -> Result<GainMode, HidError> {
        let d = self.query(Cmd::GetGainMode, &[])?;
        Ok(GainMode::from_wire(d.first().copied().unwrap_or(0)))
    }

    pub fn set_gain(&mut self, mode: GainMode, allow_untested_fw: bool) -> Result<(), HidError> {
        self.ensure_write_allowed(allow_untested_fw)?;
        if mode == GainMode::High {
            // SAFE-SWITCH-001: drop loud level and verify readback before stepping gain relay up.
            let cur = self.volume()?;
            if let VolumeAtten::HalfDb(raw) = cur
                && raw < proto::HIGH_GAIN_LOUD_CEILING_ATTEN
            {
                let _ = self.query_write(Cmd::SetVolume, &[proto::HIGH_GAIN_LOUD_CEILING_ATTEN])?;
                let verified = self.volume()?;
                if let VolumeAtten::HalfDb(after_raw) = verified
                    && after_raw < proto::HIGH_GAIN_LOUD_CEILING_ATTEN
                {
                    return Err(HidError::Safety(SafetyError::HighGainCeiling {
                        target_db: -(f64::from(after_raw) * 0.5),
                        ceiling_db: -(f64::from(proto::HIGH_GAIN_LOUD_CEILING_ATTEN) * 0.5),
                    }));
                }
            }
        }
        let _ = self.query_write(Cmd::SetGainMode, &[mode as u8])?;
        Ok(())
    }

    pub fn game_mode(&mut self) -> Result<GameMode, HidError> {
        let d = self.query(Cmd::GetGameMode, &[])?;
        Ok(GameMode::from_wire(d.first().copied().unwrap_or(0))?)
    }

    pub fn set_game_mode(
        &mut self,
        mode: GameMode,
        allow_untested_fw: bool,
    ) -> Result<(), HidError> {
        self.ensure_write_allowed(allow_untested_fw)?;
        if mode != GameMode::Off && self.eq_enabled()? {
            let _ = self.query_write(Cmd::SetEqEnable, &[0])?;
        }
        let _ = self.query_write(Cmd::SetGameMode, &[mode as u8])?;
        Ok(())
    }

    pub fn eq_enabled(&mut self) -> Result<bool, HidError> {
        let d = self.query(Cmd::GetEqEnable, &[])?;
        Ok(d.first().copied().unwrap_or(0) != 0)
    }

    pub fn set_eq_enabled(&mut self, on: bool, allow_untested_fw: bool) -> Result<(), HidError> {
        self.ensure_write_allowed(allow_untested_fw)?;
        if on && self.game_mode()? != GameMode::Off {
            let _ = self.query_write(Cmd::SetGameMode, &[0])?;
        }
        let _ = self.query_write(Cmd::SetEqEnable, &[u8::from(on)])?;
        Ok(())
    }

    pub fn eq_count(&mut self) -> Result<EqPresetCount, HidError> {
        let d = self.query(Cmd::GetEqModeCount, &[])?;
        if d.len() < 2 {
            return Err(ProtoError::ShortReply {
                cmd: Cmd::GetEqModeCount as u8,
                got: d.len(),
                need: 2,
            }
            .into());
        }
        Ok(EqPresetCount {
            total: d[0],
            predefined: d[1],
        })
    }

    pub fn eq_preset_meta(
        &mut self,
        index: Option<u8>,
        predefined: u8,
    ) -> Result<EqPresetMeta, HidError> {
        let d = self.query(Cmd::GetEqMode, &[index.unwrap_or(0xFF)])?;
        if d.len() < 21 {
            return Err(ProtoError::ShortReply {
                cmd: Cmd::GetEqMode as u8,
                got: d.len(),
                need: 21,
            }
            .into());
        }
        let slot = index.unwrap_or(d[0]);
        let preamp_db = i32::from_le_bytes([d[1], d[2], d[3], d[4]]);
        let name = proto::decode_cstr(&d[5..21]);
        Ok(EqPresetMeta {
            index: slot,
            preamp_db,
            name,
            readonly: slot < predefined,
        })
    }

    pub fn eq_bands(&mut self, slot: u8) -> Result<Vec<EqBand>, HidError> {
        let mut bands = Vec::with_capacity(self.caps.eq_bands);
        for b in 0..self.caps.eq_bands {
            let d = self.query(Cmd::GetEqParams, &[slot, b as u8])?;
            bands.push(proto::decode_eq_band(b as u8, &d)?);
        }
        Ok(bands)
    }

    pub fn set_eq_preset(
        &mut self,
        slot: u8,
        save: bool,
        allow_untested_fw: bool,
    ) -> Result<(), HidError> {
        self.ensure_write_allowed(allow_untested_fw)?;
        let count = self.eq_count()?;
        if slot >= count.total {
            return Err(HidError::Safety(SafetyError::ReadonlyPreset(slot)));
        }
        let _ = self.query_write(Cmd::SetEqMode, &[slot])?;
        if save {
            let _ = self.query_write(Cmd::SetAndSaveEqMode, &[slot])?;
        }
        Ok(())
    }

    pub fn write_custom_eq(
        &mut self,
        slot: u8,
        name: &str,
        preamp_db: i32,
        bands: &[EqBand],
        save: bool,
        allow_untested_fw: bool,
    ) -> Result<(), HidError> {
        self.ensure_write_allowed(allow_untested_fw)?;
        if bands.len() > self.caps.eq_bands {
            return Err(HidError::Proto(ProtoError::InvalidBandCount {
                got: bands.len(),
                max: self.caps.eq_bands,
            }));
        }
        for band in bands {
            proto::validate_eq_band_finite(band)?;
        }
        let count = self.eq_count()?;
        if slot < count.predefined || slot >= count.total {
            return Err(HidError::Safety(SafetyError::ReadonlyPreset(slot)));
        }
        let hdr = proto::encode_preset_header(slot, preamp_db, name)?;
        let _ = self.query_write(Cmd::SetModeGainAndName, &hdr)?;
        for band in bands {
            let payload = proto::encode_eq_band(slot, band);
            let _ = self.query_write(Cmd::SetEqParams, &payload)?;
        }
        for idx in bands.len()..self.caps.eq_bands {
            let unused = EqBand::unused(idx as u8);
            let payload = proto::encode_eq_band(slot, &unused);
            let _ = self.query_write(Cmd::SetEqParams, &payload)?;
        }
        if save {
            let _ = self.query_write(Cmd::SetEqMode, &[slot])?;
            let _ = self.query_write(Cmd::SetAndSaveEqMode, &[slot])?;
        }
        Ok(())
    }

    pub fn led_info_primary(&mut self) -> Result<LedInfo, HidError> {
        // Firmware does not bounds-check LED index, so query index 0 only.
        let d = self.query(Cmd::GetLedInfo, &[0])?;
        Ok(LedInfo {
            index: d.first().copied().unwrap_or(0),
            name: if d.len() > 1 {
                proto::decode_cstr(&d[1..d.len().min(17)])
            } else {
                "Main LED".to_string()
            },
        })
    }

    pub fn led_enabled(&mut self) -> Result<bool, HidError> {
        let d = self.query(Cmd::GetLedSwitch, &[0])?;
        Ok(d.get(1).copied().unwrap_or(0) != 0)
    }

    pub fn set_led_enabled(&mut self, on: bool, allow_untested_fw: bool) -> Result<(), HidError> {
        self.ensure_write_allowed(allow_untested_fw)?;
        let _ = self.query_write(Cmd::SetLedSwitch, &[0, u8::from(on)])?;
        Ok(())
    }

    pub fn led_status_primary(&mut self) -> Result<LedStatus, HidError> {
        let d = self.query(Cmd::GetLedStatus, &[0])?;
        Ok(LedStatus {
            index: d.first().copied().unwrap_or(0),
            mode: d.get(1).copied().unwrap_or(0),
            raw_rgb: [
                d.get(2).copied().unwrap_or(0),
                d.get(3).copied().unwrap_or(0),
                d.get(4).copied().unwrap_or(0),
            ],
        })
    }

    pub fn status(&mut self) -> Result<DeviceStatus, HidError> {
        let fw = self.firmware_version()?;
        let uac_mode = self.current_uac_mode()?;
        let uac_modes_available = self.uac_mode_info().unwrap_or_default();
        let sample_format = self.sample_format()?;
        let volume = self.volume()?;
        let muted = self.mute()?;
        let gain = self.gain()?;
        let game_mode = self.game_mode()?;
        let eq_enabled = self.eq_enabled()?;
        let eq_count = self.eq_count()?;
        let active_preset = self.eq_preset_meta(None, eq_count.predefined)?;
        let led_info = self.led_info_primary()?;
        let led_enabled = self.led_enabled()?;
        let led_status = self.led_status_primary()?;
        // Live UAC 2.0 probe on FW 1.6.2 returned zeros for the FPS/NS bank, so gate
        // reads on FW >= 1.5 && UAC 1.0 (D4).
        let (ns_process, listen_switch, ns_voice_mode, fps_module_enable, fps_drc_mode) =
            if fw.supports_fps_bank_v15() && uac_mode.is_uac1() {
                (
                    self.ns_process().ok(),
                    self.listen_switch().ok(),
                    self.ns_voice_mode().ok(),
                    self.fps_module_enable().ok(),
                    self.fps_drc_mode().ok(),
                )
            } else {
                (None, None, None, None, None)
            };
        let info = self.info().clone();

        Ok(DeviceStatus {
            device_path: info.dev_path,
            vendor_id: info.vendor_id,
            product_id: info.product_id,
            firmware: fw,
            write_certified: fw.is_write_certified(),
            uac_mode,
            uac_modes_available,
            sample_format,
            volume,
            muted,
            gain,
            game_mode,
            eq_enabled,
            eq_count,
            active_preset,
            led_info,
            led_enabled,
            led_status,
            ns_process,
            listen_switch,
            ns_voice_mode,
            fps_module_enable,
            fps_drc_mode,
        })
    }
}

fn parse_fps_eq_mode_name(d: &[u8], slot: u8) -> Result<String, ProtoError> {
    if d.len() < 17 {
        return Err(ProtoError::ShortReply {
            cmd: Cmd::GetFpsEqModeName as u8,
            got: d.len(),
            need: 17,
        });
    }
    if d[0] != slot {
        return Err(ProtoError::EchoMismatch {
            cmd: Cmd::GetFpsEqModeName as u8,
            expected: slot,
            got: d[0],
        });
    }
    let end = d[1..17].iter().position(|&b| b == 0).unwrap_or(16);
    Ok(String::from_utf8_lossy(&d[1..1 + end]).trim().to_string())
}

fn parse_fps_eq_pre_gain(d: &[u8], slot: u8) -> Result<f32, ProtoError> {
    if d.len() < 5 {
        return Err(ProtoError::ShortReply {
            cmd: Cmd::GetFpsPreGain as u8,
            got: d.len(),
            need: 5,
        });
    }
    if d[0] != slot {
        return Err(ProtoError::EchoMismatch {
            cmd: Cmd::GetFpsPreGain as u8,
            expected: slot,
            got: d[0],
        });
    }
    let val = f32::from_le_bytes([d[1], d[2], d[3], d[4]]);
    if !val.is_finite() {
        return Err(ProtoError::InvalidFpsEqBand(format!(
            "non-finite pre-gain: {val}"
        )));
    }
    Ok(val)
}

fn parse_fps_eq_band(d: &[u8], band: u8, slot: u8) -> Result<FpsEqBand, ProtoError> {
    if d.len() < 16 {
        return Err(ProtoError::ShortReply {
            cmd: Cmd::GetFpsEqBand as u8,
            got: d.len(),
            need: 16,
        });
    }
    if d[0] != band {
        return Err(ProtoError::EchoMismatch {
            cmd: Cmd::GetFpsEqBand as u8,
            expected: band,
            got: d[0],
        });
    }
    if d[1] != slot {
        return Err(ProtoError::EchoMismatch {
            cmd: Cmd::GetFpsEqBand as u8,
            expected: slot,
            got: d[1],
        });
    }
    let filter_type = FpsEqFilterType::from_wire(d[3])?;
    let freq_hz = f32::from_le_bytes([d[4], d[5], d[6], d[7]]);
    let q = f32::from_le_bytes([d[8], d[9], d[10], d[11]]);
    let gain_db = f32::from_le_bytes([d[12], d[13], d[14], d[15]]);
    if !freq_hz.is_finite() || !q.is_finite() || !gain_db.is_finite() {
        return Err(ProtoError::InvalidFpsEqBand(format!(
            "non-finite band {band} params: fc={freq_hz}, q={q}, gain={gain_db}"
        )));
    }
    Ok(FpsEqBand {
        band,
        mode: slot,
        enabled: d[2] != 0,
        filter_type,
        freq_hz,
        q,
        gain_db,
    })
}

fn fd_link_matches_target(link: &Path, target: &Path) -> bool {
    if link == target {
        return true;
    }
    let Some(link_bytes) = link
        .as_os_str()
        .as_encoded_bytes()
        .strip_suffix(b" (deleted)")
    else {
        return false;
    };
    link_bytes == target.as_os_str().as_encoded_bytes()
}

/// Scans own-UID `/proc/[0-9]*/fd` symlinks to detect competing processes holding `target`.
pub fn scan_fd_holders(proc_root: &Path, target: &Path) -> Vec<(u32, String)> {
    let my_pid = std::process::id();
    let Ok(entries) = fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut holders = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Ok(pid) = fname.to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == my_pid {
            continue;
        }
        let Ok(fds) = fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        let holds = fds
            .flatten()
            .any(|fd| fs::read_link(fd.path()).is_ok_and(|p| fd_link_matches_target(&p, target)));
        if holds {
            let comm = fs::read_to_string(entry.path().join("comm"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "unknown".to_string());
            holders.push((pid, comm));
        }
    }
    holders
}

/// Scans competing `/proc/*/fd` holders for `target` while caller holds `RuntimeLock`.
pub fn scan_fd_holders_locked(
    _lock: &RuntimeLock,
    proc_root: &Path,
    target: &Path,
) -> Vec<(u32, String)> {
    scan_fd_holders(proc_root, target)
}

/// Explicit outcome for [`probe_holders_and_status_checked`] so callers can distinguish
/// a transient `RuntimeLock` contention (`LockBusy`) from an actually unplugged device.
#[derive(Debug, Clone, PartialEq)]
pub enum ProbeOutcome {
    Ok {
        status: Option<Box<DeviceStatus>>,
        bands: Vec<EqBand>,
        holders: Vec<(u32, String)>,
    },
    LockBusy,
    Error(String),
}

/// Probes C3 status, active EQ bands, and competing `/proc/*/fd` holders under a single
/// `RuntimeLock`, distinguishing `LockBusy` and lock/device errors from `Disconnected`.
pub fn probe_holders_and_status_checked(
    lock_dir: &Path,
    lock_timeout: Duration,
    sysfs_root: &Path,
    proc_root: &Path,
    device_override: Option<&Path>,
) -> ProbeOutcome {
    let lock = match RuntimeLock::acquire(lock_dir, lock_timeout) {
        Ok(l) => l,
        Err(HidError::LockBusy(_)) => return ProbeOutcome::LockBusy,
        Err(e) => return ProbeOutcome::Error(e.to_string()),
    };
    let devs = discover_devices_at(sysfs_root);
    let chosen = match select_single_device(&devs, device_override) {
        Ok(c) => c,
        Err(HidError::NotFound) => {
            return ProbeOutcome::Ok {
                status: None,
                bands: Vec::new(),
                holders: Vec::new(),
            };
        }
        Err(e) => return ProbeOutcome::Error(e.to_string()),
    };
    let holders = scan_fd_holders_locked(&lock, proc_root, &chosen.dev_path);
    let (status, bands) = match LinuxHidTransport::open(chosen) {
        Ok(transport) => {
            let mut client = C3Client::new(transport);
            let st = client.status().ok();
            let b = st
                .as_ref()
                .and_then(|s| client.eq_bands(s.active_preset.index).ok())
                .unwrap_or_default();
            (st.map(Box::new), b)
        }
        Err(e @ HidError::NoPermission(_)) => return ProbeOutcome::Error(e.to_string()),
        Err(_) => (None, Vec::new()),
    };
    drop(lock);
    ProbeOutcome::Ok {
        status,
        bands,
        holders,
    }
}

/// Probes C3 status, active EQ bands, and competing `/proc/*/fd` holders under a single
/// `RuntimeLock` so sibling `fosi-c3` / `fosi-c3-tray` / `fosi-c3-gui` processes never race
/// each other and trigger false competing-holder warnings.
pub fn probe_holders_and_status(
    lock_dir: &Path,
    lock_timeout: Duration,
    sysfs_root: &Path,
    proc_root: &Path,
    device_override: Option<&Path>,
) -> (Option<DeviceStatus>, Vec<EqBand>, Vec<(u32, String)>) {
    match probe_holders_and_status_checked(
        lock_dir,
        lock_timeout,
        sysfs_root,
        proc_root,
        device_override,
    ) {
        ProbeOutcome::Ok {
            status,
            bands,
            holders,
        } => (status.map(|b| *b), bands, holders),
        ProbeOutcome::LockBusy | ProbeOutcome::Error(_) => (None, Vec::new(), Vec::new()),
    }
}

pub(crate) fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("not a regular file: {}", path.display()),
        ));
    }
    Ok(file)
}

fn read_bounded_bytes(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let file = open_regular_nofollow(path)?;
    let mut out = Vec::new();
    file.take(max_bytes).read_to_end(&mut out)?;
    Ok(out)
}

/// Reads bounded regular file safely without following symlinks.
pub fn read_bounded(path: &Path, max_bytes: u64) -> io::Result<String> {
    let file = open_regular_nofollow(path)?;
    let mut out = String::new();
    file.take(max_bytes).read_to_string(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::mk_reply;
    use std::sync::OnceLock;

    #[test]
    fn mock_client_enforces_unknown_fw_readonly() {
        let mock = MockTransport::new(vec![mk_reply(Cmd::GetFirmwareVersion, &[0x02, 0x00, 0x00])]);
        let mut client = C3Client::new(mock);
        let err = client
            .set_volume_checked(VolumeAtten::HalfDb(50), false, false)
            .unwrap_err();
        assert!(matches!(
            err,
            HidError::Safety(SafetyError::UntestedFirmware(_))
        ));
    }

    #[test]
    fn mock_client_enforces_ro_preset_protection_and_dynamic_slot_count() {
        let mock = MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x03, 0x0A]),
            mk_reply(Cmd::GetEqModeCount, &[10, 7]),
        ]);
        let mut client = C3Client::new(mock);
        let err = client
            .write_custom_eq(6, "hack", -4, &[], false, false)
            .unwrap_err();
        assert!(matches!(
            err,
            HidError::Safety(SafetyError::ReadonlyPreset(6))
        ));
    }

    #[test]
    fn mock_client_volume_jump_guard_and_panic_drop() {
        let mock = MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x03, 0x0A]),
            mk_reply(Cmd::GetVolume, &[0x40]), // -32.0 dB
            mk_reply(Cmd::GetGainMode, &[0]),  // low gain
            mk_reply(Cmd::SetVolume, &[0x64]),
            mk_reply(Cmd::SetGainMode, &[0]),
        ]);
        let mut client = C3Client::new(mock);
        let err = client
            .set_volume_checked(VolumeAtten::HalfDb(0x20), false, false)
            .unwrap_err();
        assert!(matches!(
            err,
            HidError::Safety(SafetyError::StepTooLarge { .. })
        ));
        client.panic_safe_drop(false).unwrap();
        assert_eq!(
            client.transport.sent[client.transport.sent.len() - 2][2..4],
            [147, 0x64]
        );
        assert_eq!(client.transport.sent.last().unwrap()[2..4], [160, 0]);
    }

    #[test]
    fn mock_client_retries_on_stale_header() {
        let stale = [0x01, 0x77, 0x01, 0x00];
        let mut bad = [0u8; WIRE_LEN];
        bad[..4].copy_from_slice(&stale);
        let good = mk_reply(Cmd::GetVolume, &[0x32]);
        let mut client = C3Client::new(MockTransport::new(vec![bad, good]));
        assert_eq!(client.volume().unwrap(), VolumeAtten::HalfDb(0x32));
    }

    #[test]
    fn discover_devices_filters_ff83_and_handles_multi_device() {
        let tmp = tempfile::tempdir().unwrap();
        let make = |name: &str, vid: &str, pid: &str, rdesc: &[u8]| {
            let d = tmp.path().join(name).join("device");
            fs::create_dir_all(&d).unwrap();
            fs::write(
                d.join("uevent"),
                format!("HID_ID=0003:0000{vid}:0000{pid}\nHID_NAME=Fosi Test\n"),
            )
            .unwrap();
            fs::write(d.join("report_descriptor"), rdesc).unwrap();
        };
        make("hidraw10", "152A", "8977", &[0x06, 0x83, 0xFF, 0x09, 0x01]);
        make("hidraw11", "1532", "0292", &[0x06, 0x83, 0xFF]);
        let list = discover_devices_at(tmp.path());
        assert_eq!(list.len(), 1);
        assert!(select_single_device(&list, None).is_ok());

        make("hidraw12", "152A", "8977", &[0x06, 0x83, 0xFF, 0x09, 0x01]);
        let list2 = discover_devices_at(tmp.path());
        assert!(matches!(
            select_single_device(&list2, None),
            Err(HidError::MultipleDevices(_))
        ));
        assert!(select_single_device(&list2, Some(Path::new("/dev/hidraw12"))).is_ok());
    }

    #[test]
    fn stamp_and_lock_and_posix_rc() {
        let _ = OnceLock::<()>::new();
        let tmp = tempfile::tempdir().unwrap();
        let lock = RuntimeLock::acquire(tmp.path(), Duration::from_millis(100)).unwrap();
        assert!(lock.path.exists());
        let first = SingleInstanceLock::try_acquire(tmp.path(), "fosi-test");
        assert!(matches!(first, SingleInstanceOutcome::Acquired(_)));
        let second = SingleInstanceLock::try_acquire(tmp.path(), "fosi-test");
        assert!(matches!(second, SingleInstanceOutcome::Busy));
        drop(first);
        let third = SingleInstanceLock::try_acquire(tmp.path(), "fosi-test");
        assert!(matches!(third, SingleInstanceOutcome::Acquired(_)));
        write_stamp_atomic(tmp.path(), "test").unwrap();
        let stamp = fs::read_to_string(tmp.path().join("fosi-c3.stamp")).unwrap();
        assert!(stamp.contains("op=test"));
        assert!(check_posix_rc(-1).is_err());
        assert_eq!(check_posix_rc(0).unwrap(), 0);
        assert_eq!(check_posix_rc(3).unwrap(), 3);
    }

    #[test]
    fn mock_transport_keeps_mutex_send() {
        let _m = std::sync::Mutex::new(MockTransport::new(vec![]));
        assert_eq!(HIDIOCGFEATURE_64, 0xC040_4807);
    }

    struct DisconnectOnFeatureTransport {
        info: HidDeviceInfo,
        writes: usize,
        err_kind: Option<i32>,
        reply: Option<[u8; WIRE_LEN]>,
    }

    impl Transport for DisconnectOnFeatureTransport {
        fn info(&self) -> &HidDeviceInfo {
            &self.info
        }
        fn write_output(&mut self, _wire: &[u8; WIRE_LEN]) -> Result<(), HidError> {
            self.writes += 1;
            Ok(())
        }
        fn get_feature(&mut self) -> Result<[u8; WIRE_LEN], HidError> {
            if let Some(code) = self.err_kind {
                return Err(HidError::Io(io::Error::from_raw_os_error(code)));
            }
            Ok(self.reply.unwrap())
        }
        fn sleep(&mut self, _dur: Duration) {}
    }

    #[test]
    fn send_uac_mode_once_handles_reply_disconnect_and_reject() {
        let info = HidDeviceInfo {
            dev_path: PathBuf::from("/dev/hidraw0"),
            vendor_id: 0x152B,
            product_id: 0x21C1,
            hid_name: "Fosi C3".into(),
            has_vendor_ff83: true,
            report_desc_len: 32,
        };
        // Disconnect during get_feature after write succeeds -> Ok(DisconnectedAfterWrite), single write!
        let t_disc = DisconnectOnFeatureTransport {
            info: info.clone(),
            writes: 0,
            err_kind: Some(libc::ENODEV),
            reply: None,
        };
        let mut c = C3Client::new(t_disc);
        c.cached_fw = Some(FirmwareVersion {
            major: 1,
            minor: 6,
            patch: 1,
        });
        assert_eq!(
            c.send_uac_mode_once(false, false).unwrap(),
            UacSwitchAck::DisconnectedAfterWrite
        );
        assert_eq!(c.transport.writes, 1);

        // Wrong reply header -> Err(Proto), single write!
        let t_bad = DisconnectOnFeatureTransport {
            info: info.clone(),
            writes: 0,
            err_kind: None,
            reply: Some(mk_reply(Cmd::GetVolume, &[0])),
        };
        let mut c2 = C3Client::new(t_bad);
        c2.cached_fw = Some(FirmwareVersion {
            major: 1,
            minor: 6,
            patch: 1,
        });
        assert!(matches!(
            c2.send_uac_mode_once(false, false),
            Err(HidError::Proto(ProtoError::InvalidHeader { .. }))
        ));
        assert_eq!(c2.transport.writes, 1);

        // Valid reply -> Ok(Replied)
        let t_ok = DisconnectOnFeatureTransport {
            info,
            writes: 0,
            err_kind: None,
            reply: Some(mk_reply(Cmd::SetUacMode, &[0])),
        };
        let mut c3 = C3Client::new(t_ok);
        c3.cached_fw = Some(FirmwareVersion {
            major: 1,
            minor: 6,
            patch: 1,
        });
        assert_eq!(
            c3.send_uac_mode_once(false, false).unwrap(),
            UacSwitchAck::Replied
        );
        assert_eq!(c3.transport.writes, 1);
    }

    #[test]
    fn send_game_mode_once_disables_eq_and_tolerates_disconnect() {
        let mut mock = MockTransport::new(vec![
            mk_reply(Cmd::GetEqEnable, &[1]),
            mk_reply(Cmd::SetEqEnable, &[0]),
            mk_reply(Cmd::SetGameMode, &[2]),
        ]);
        mock.replies.pop_back(); // simulate immediate USB disconnect on get_feature
        let mut c = C3Client::new(mock);
        c.cached_fw = Some(FirmwareVersion {
            major: 1,
            minor: 6,
            patch: 1,
        });
        assert_eq!(
            c.send_game_mode_once(GameMode::Spatial71, false).unwrap(),
            UacSwitchAck::DisconnectedAfterWrite
        );
        assert_eq!(c.transport.sent.len(), 3);
        assert_eq!(c.transport.sent[1][2], Cmd::SetEqEnable as u8);
        assert_eq!(c.transport.sent[2][2], Cmd::SetGameMode as u8);
        assert_eq!(c.transport.sent[2][3], GameMode::Spatial71 as u8);

        // Switching to GameMode::Off does NOT query or disable HW EQ first.
        let mut c_off = C3Client::new(MockTransport::new(vec![mk_reply(Cmd::SetGameMode, &[0])]));
        c_off.cached_fw = Some(FirmwareVersion {
            major: 1,
            minor: 6,
            patch: 1,
        });
        assert_eq!(
            c_off.send_game_mode_once(GameMode::Off, false).unwrap(),
            UacSwitchAck::Replied
        );
        assert_eq!(c_off.transport.sent.len(), 1);
        assert_eq!(c_off.transport.sent[0][2], Cmd::SetGameMode as u8);

        let err = HidError::GuardedSwitchFailed {
            op: "SetGameMode(164)",
            fallbacks_left_muted: vec![51, 52],
            source: Box::new(HidError::UnsupportedInUac2("Spatial 7.1")),
        };
        let msg = err.to_string();
        assert!(msg.contains("SetGameMode(164)"));
        assert!(msg.contains("requires UAC 1.0 mode"));
        assert!(msg.contains("wpctl set-mute 51 0 ; wpctl set-mute 52 0"));
        assert!(std::error::Error::source(&err).is_some());
        assert!(
            HidError::VolumeVerifyMismatch {
                expected: VolumeAtten::HalfDb(24),
                actual: VolumeAtten::HalfDb(10),
            }
            .to_string()
            .contains("readback mismatch")
        );
        assert!(
            HidError::NoCustomEqSlot
                .to_string()
                .contains("no writable custom EQ slot")
        );
    }

    #[test]
    fn set_ns_process_blocked_in_uac2_and_roundtrips_in_uac1() {
        let mut uac2_reply = vec![0u8];
        uac2_reply.extend_from_slice(b"UAC2.0\0\0");
        let mock_uac2 = MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetCurrentUacMode, &uac2_reply),
        ]);
        let mut c = C3Client::new(mock_uac2);
        assert!(matches!(
            c.set_ns_process(true, false),
            Err(HidError::UnsupportedInUac2(_))
        ));

        let mut uac1_reply = vec![1u8];
        uac1_reply.extend_from_slice(b"UAC1.0\0\0");
        let mock_uac1 = MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetCurrentUacMode, &uac1_reply),
            mk_reply(Cmd::SetNsProcess, &[1]),
            mk_reply(Cmd::GetNsProcess, &[1]),
        ]);
        let mut c2 = C3Client::new(mock_uac1);
        assert!(c2.set_ns_process(true, false).unwrap());
    }

    #[test]
    fn scan_fd_holders_locked_and_probe_detect_external_holder_and_respect_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_dir = tmp.path().join("run");
        let sysfs_root = tmp.path().join("sys");
        let proc_root = tmp.path().join("proc");
        fs::create_dir_all(&lock_dir).unwrap();
        fs::create_dir_all(&proc_root).unwrap();

        let dev_dir = sysfs_root.join("hidraw99").join("device");
        fs::create_dir_all(&dev_dir).unwrap();
        fs::write(
            dev_dir.join("uevent"),
            "HID_ID=0003:0000152A:00008977\nHID_NAME=Fosi Test\n",
        )
        .unwrap();
        fs::write(
            dev_dir.join("report_descriptor"),
            [0x06, 0x83, 0xFF, 0x09, 0x01],
        )
        .unwrap();

        let target = Path::new("/dev/hidraw99");
        // No external holder -> empty list and Doctor ContentionRule reports Ok.
        let lock = RuntimeLock::acquire(&lock_dir, Duration::from_millis(100)).unwrap();
        let clean = scan_fd_holders_locked(&lock, &proc_root, target);
        assert!(clean.is_empty());
        drop(lock);

        let (st, bands, holders_clean) = probe_holders_and_status(
            &lock_dir,
            Duration::from_millis(100),
            &sysfs_root,
            &proc_root,
            None,
        );
        assert!(st.is_none());
        assert!(bands.is_empty());
        assert!(holders_clean.is_empty());

        // Add synthetic external browser holder + self PID + unrelated hidraw fd.
        let ext_pid: u32 = 999_991;
        let ext_fd_dir = proc_root.join(ext_pid.to_string()).join("fd");
        fs::create_dir_all(&ext_fd_dir).unwrap();
        std::os::unix::fs::symlink(target, ext_fd_dir.join("3")).unwrap();
        fs::write(proc_root.join(ext_pid.to_string()).join("comm"), "chrome\n").unwrap();

        let self_fd_dir = proc_root.join(std::process::id().to_string()).join("fd");
        fs::create_dir_all(&self_fd_dir).unwrap();
        std::os::unix::fs::symlink(target, self_fd_dir.join("4")).unwrap();

        let other_pid: u32 = 999_992;
        let other_fd_dir = proc_root.join(other_pid.to_string()).join("fd");
        fs::create_dir_all(&other_fd_dir).unwrap();
        std::os::unix::fs::symlink(Path::new("/dev/hidraw10"), other_fd_dir.join("3")).unwrap();
        fs::write(
            proc_root.join(other_pid.to_string()).join("comm"),
            "other\n",
        )
        .unwrap();

        // While another process holds RuntimeLock, checked probe reports LockBusy explicitly.
        let held_lock = RuntimeLock::acquire(&lock_dir, Duration::from_millis(100)).unwrap();
        let busy_outcome = probe_holders_and_status_checked(
            &lock_dir,
            Duration::from_millis(50),
            &sysfs_root,
            &proc_root,
            None,
        );
        assert_eq!(busy_outcome, ProbeOutcome::LockBusy);
        let (_, _, busy_holders) = probe_holders_and_status(
            &lock_dir,
            Duration::from_millis(50),
            &sysfs_root,
            &proc_root,
            None,
        );
        assert!(busy_holders.is_empty());
        drop(held_lock);

        // With lock available, probe detects external chrome holder (ignoring self and other fd).
        let (_, _, ext_holders) = probe_holders_and_status(
            &lock_dir,
            Duration::from_millis(100),
            &sysfs_root,
            &proc_root,
            None,
        );
        assert_eq!(ext_holders, vec![(ext_pid, "chrome".to_string())]);
        let mk_ev = |name: &[u8]| -> Vec<u8> {
            let mut v = vec![0u8; std::mem::size_of::<libc::inotify_event>()];
            v[12..16].copy_from_slice(&(name.len() as u32).to_ne_bytes());
            v.extend_from_slice(name);
            v
        };
        assert!(inotify_buf_mentions_stamp(
            &mk_ev(b"fosi-c3.stamp\x00\x00\x00"),
            STAMP_FILENAME
        ));
        assert!(!inotify_buf_mentions_stamp(
            &mk_ev(b".fosi-c3.stamp.1234\x00"),
            STAMP_FILENAME
        ));
        assert!(!inotify_buf_mentions_stamp(
            &mk_ev(b"other.stamp\x00"),
            STAMP_FILENAME
        ));
        assert!(!inotify_buf_mentions_stamp(&[0u8; 8], STAMP_FILENAME));
        let mut two_ev = mk_ev(b"other.stamp\x00");
        two_ev.extend_from_slice(&mk_ev(b"fosi-c3.stamp\x00\x00\x00"));
        assert!(inotify_buf_mentions_stamp(&two_ev, STAMP_FILENAME));
        let mut trunc_ev = vec![0u8; std::mem::size_of::<libc::inotify_event>() + 4];
        trunc_ev[12..16].copy_from_slice(&64_u32.to_ne_bytes());
        assert!(!inotify_buf_mentions_stamp(&trunc_ev, STAMP_FILENAME));
    }

    #[test]
    fn check_not_root_rejects_zero_and_allows_non_root() {
        let err = check_not_root(0).unwrap_err();
        assert!(err.contains("65-fosi-c3-uaccess.rules"));
        assert!(check_not_root(1).is_ok());
        assert!(check_not_root(1000).is_ok());
        assert!(check_not_root(65534).is_ok());
        assert_eq!(current_euid(), unsafe { libc::geteuid() });
    }

    #[test]
    fn lock_and_stamp_reject_symlinks_and_watcher_stops_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target.file");
        fs::write(&target, b"keep").unwrap();

        // RuntimeLock and SingleInstanceLock must refuse symlinks (O_NOFOLLOW).
        let runtime_link = tmp.path().join("fosi-c3.lock");
        std::os::unix::fs::symlink(&target, &runtime_link).unwrap();
        assert!(RuntimeLock::acquire(tmp.path(), Duration::from_millis(50)).is_err());

        let uid = current_euid();
        let single_link = tmp.path().join(format!("fosi-sym-{uid}.lock"));
        std::os::unix::fs::symlink(&target, &single_link).unwrap();
        assert!(matches!(
            SingleInstanceLock::try_acquire(tmp.path(), "fosi-sym"),
            SingleInstanceOutcome::Error(_)
        ));

        // Stamp temp creator must refuse pre-existing symlink or file (create_new + O_NOFOLLOW).
        let tmp_link = tmp.path().join("stamp.tmp.link");
        std::os::unix::fs::symlink(&target, &tmp_link).unwrap();
        assert!(create_stamp_temp_file(&tmp_link, uid).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");

        // Stamp watcher observes a stamp event and exits promptly when dropped (no extra event needed).
        let watch_dir = tmp.path().join("watch");
        fs::create_dir_all(&watch_dir).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = spawn_stamp_watcher(watch_dir.clone(), move || {
            let _ = tx.send(());
            true
        });
        std::thread::sleep(Duration::from_millis(50));
        write_stamp_atomic(&watch_dir, "ping").unwrap();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("expected stamp watcher event");
        let start = Instant::now();
        watcher.stop();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "stamp watcher stop() must wake immediately"
        );
        // Second stop() is a safe no-op.
        watcher.stop();
    }

    #[test]
    fn stamp_watcher_handle_empty_and_drop_joins_thread() {
        let mut empty = StampWatcherHandle::empty();
        assert!(empty.wake_wr.is_none());
        assert!(empty.thread.is_none());
        empty.stop();
        drop(empty);

        struct DropFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let watch_dir = tmp.path().join("watch-drop");
        fs::create_dir_all(&watch_dir).unwrap();
        let exited = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = DropFlag(std::sync::Arc::clone(&exited));
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = spawn_stamp_watcher(watch_dir.clone(), move || {
            let _keep = &flag;
            let _ = tx.send(());
            true
        });
        std::thread::sleep(Duration::from_millis(50));
        write_stamp_atomic(&watch_dir, "drop-ping").unwrap();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("expected stamp watcher event before drop");
        assert!(!exited.load(Ordering::Acquire));

        let start = Instant::now();
        drop(watcher);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "stamp watcher Drop must wake and join immediately"
        );
        assert!(
            exited.load(Ordering::Acquire),
            "stamp watcher thread must have exited before Drop returned"
        );
    }

    #[test]
    fn open_lock_file_nofollow_rejects_fifo_and_foreign_uid() {
        let tmp = tempfile::tempdir().unwrap();
        let uid = current_euid();

        let reg = tmp.path().join("own.lock");
        assert!(open_lock_file_nofollow(&reg, uid).is_ok());

        let err_uid = open_lock_file_nofollow(&reg, uid.wrapping_add(1)).unwrap_err();
        assert_eq!(err_uid.kind(), io::ErrorKind::PermissionDenied);

        let fifo = tmp.path().join("bad.lock");
        let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path in a private tempdir.
        check_posix_rc(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }).unwrap();
        let err_fifo = open_lock_file_nofollow(&fifo, uid).unwrap_err();
        assert_eq!(err_fifo.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn write_classifier_disconnect_and_fd_deleted_match() {
        assert_eq!(classify_hid_write(64, 64, None, true), WriteStep::Done);
        assert_eq!(
            classify_hid_write(12, 64, Some(libc::EAGAIN), true),
            WriteStep::ShortWrite(12)
        );
        assert_eq!(
            classify_hid_write(0, 64, None, true),
            WriteStep::ShortWrite(0)
        );
        assert_eq!(
            classify_hid_write(-1, 64, Some(libc::EINTR), true),
            WriteStep::RetryImmediate
        );
        assert_eq!(
            classify_hid_write(-1, 64, Some(libc::EINTR), false),
            WriteStep::IoErr
        );
        assert_eq!(
            classify_hid_write(-1, 64, Some(libc::EAGAIN), true),
            WriteStep::RetryDelayed
        );
        assert_eq!(
            classify_hid_write(-1, 64, Some(libc::EAGAIN), false),
            WriteStep::IoErr
        );
        for code in [libc::ENODEV, libc::EIO, libc::EPIPE, libc::ESHUTDOWN] {
            assert!(is_disconnect_raw_os_error(code));
            assert_eq!(
                classify_hid_write(-1, 64, Some(code), true),
                WriteStep::Disconnect
            );
        }
        assert!(!is_disconnect_raw_os_error(libc::EINVAL));
        assert!(!C3Client::<MockTransport>::is_disconnect_io_error(
            &io::Error::new(io::ErrorKind::InvalidInput, "bad")
        ));
        assert!(C3Client::<MockTransport>::is_disconnect_io_error(
            &io::Error::new(io::ErrorKind::BrokenPipe, "pipe")
        ));
        assert_eq!(
            classify_hid_write(-1, 64, Some(libc::EINVAL), true),
            WriteStep::IoErr
        );

        let target = Path::new("/dev/hidraw3");
        assert!(fd_link_matches_target(Path::new("/dev/hidraw3"), target));
        assert!(fd_link_matches_target(
            Path::new("/dev/hidraw3 (deleted)"),
            target
        ));
        assert!(!fd_link_matches_target(
            Path::new("/dev/hidraw30 (deleted)"),
            target
        ));
        assert!(!fd_link_matches_target(Path::new("/dev/hidraw4"), target));
    }

    #[test]
    fn query_write_sends_once_and_panic_drop_attempts_both() {
        let stale = mk_reply(Cmd::GetVolume, &[0x20]);
        let ok = mk_reply(Cmd::SetMuteSwitch, &[1]);
        let mut c = C3Client::new(MockTransport::new(vec![stale, ok]));
        assert!(c.query_write(Cmd::SetMuteSwitch, &[1]).is_ok());
        assert_eq!(c.transport.sent.len(), 1);

        // panic_safe_drop must still send SetGainMode(Low) even if SetVolume errors.
        let mut mock_vol_fail =
            MockTransport::new(vec![mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x03, 0x0A])]);
        mock_vol_fail.replies.push_back(Err(HidError::Disconnected));
        mock_vol_fail
            .replies
            .push_back(Ok(mk_reply(Cmd::SetGainMode, &[0])));
        let mut c_fail = C3Client::new(mock_vol_fail);
        assert!(c_fail.panic_safe_drop(false).is_err());
        assert_eq!(c_fail.transport.sent.len(), 3);
        assert_eq!(c_fail.transport.sent[1][2], Cmd::SetVolume as u8);
        assert_eq!(c_fail.transport.sent[2][2], Cmd::SetGainMode as u8);
    }

    #[test]
    fn set_ns_process_rejects_fw13_and_set_gain_verifies_readback() {
        let mut c_old = C3Client::new(MockTransport::new(vec![mk_reply(
            Cmd::GetFirmwareVersion,
            &[0x01, 0x03, 0x0A],
        )]));
        assert!(matches!(
            c_old.set_ns_process(true, false),
            Err(HidError::Safety(SafetyError::UntestedFirmware(_)))
        ));

        // High gain must refuse if volume readback stays louder than ceiling.
        let mut c_gain = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetVolume, &[0x10]), // -8 dB (louder than -16 dB ceiling)
            mk_reply(Cmd::SetVolume, &[0x20]),
            mk_reply(Cmd::GetVolume, &[0x10]), // firmware ignored attenuation!
        ]));
        match c_gain.set_gain(GainMode::High, false) {
            Err(HidError::Safety(SafetyError::HighGainCeiling {
                target_db,
                ceiling_db,
            })) => {
                assert_eq!(target_db, -8.0);
                assert_eq!(ceiling_db, -16.0);
            }
            other => panic!("expected HighGainCeiling, got {other:?}"),
        }
        assert!(
            !c_gain
                .transport
                .sent
                .iter()
                .any(|p| p[2] == Cmd::SetGainMode as u8)
        );

        // Exactly at ceiling (0x20 = -16.0 dB) must proceed directly to SetGainMode(High).
        let mut c_at_ceil = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetVolume, &[0x20]),
            mk_reply(Cmd::SetGainMode, &[1]),
        ]));
        c_at_ceil.set_gain(GainMode::High, false).unwrap();
        assert_eq!(c_at_ceil.transport.sent.len(), 3);
        assert_eq!(
            c_at_ceil.transport.sent[2][2..4],
            [Cmd::SetGainMode as u8, 1]
        );

        // Loud start lowered to exact ceiling (0x20) readback must proceed to SetGainMode(High).
        let mut c_lowered = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetVolume, &[0x10]),
            mk_reply(Cmd::SetVolume, &[0x20]),
            mk_reply(Cmd::GetVolume, &[0x20]),
            mk_reply(Cmd::SetGainMode, &[1]),
        ]));
        c_lowered.set_gain(GainMode::High, false).unwrap();
        assert_eq!(
            c_lowered.transport.sent.last().unwrap()[2..4],
            [Cmd::SetGainMode as u8, 1]
        );

        // Direct setters: mute, game_mode (disabling active EQ & Off no-op), eq_enabled (disabling active game & false no-op), eq_preset, led.
        let mut c_setters = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::SetMuteSwitch, &[1]),
            mk_reply(Cmd::GetEqEnable, &[1]),
            mk_reply(Cmd::SetEqEnable, &[0]),
            mk_reply(Cmd::SetGameMode, &[1]),
            mk_reply(Cmd::SetGameMode, &[0]),
            mk_reply(Cmd::GetGameMode, &[1]),
            mk_reply(Cmd::SetGameMode, &[0]),
            mk_reply(Cmd::SetEqEnable, &[1]),
            mk_reply(Cmd::SetEqEnable, &[0]),
            mk_reply(Cmd::GetEqModeCount, &[10, 7]),
            mk_reply(Cmd::SetEqMode, &[8]),
            mk_reply(Cmd::SetAndSaveEqMode, &[8]),
            mk_reply(Cmd::SetLedSwitch, &[0, 0]),
        ]));
        c_setters.set_mute(true, false).unwrap();
        c_setters
            .set_game_mode(GameMode::FpsStepSense, false)
            .unwrap();
        c_setters.set_game_mode(GameMode::Off, false).unwrap();
        c_setters.set_eq_enabled(true, false).unwrap();
        c_setters.set_eq_enabled(false, false).unwrap();
        c_setters.set_eq_preset(8, true, false).unwrap();
        c_setters.set_led_enabled(false, false).unwrap();
        assert!(
            c_setters
                .transport
                .sent
                .iter()
                .any(|p| p[2] == Cmd::SetMuteSwitch as u8 && p[3] == 1)
        );
        assert!(
            c_setters
                .transport
                .sent
                .iter()
                .any(|p| p[2] == Cmd::SetEqEnable as u8 && p[3] == 0)
        );
        assert_eq!(
            c_setters
                .transport
                .sent
                .iter()
                .filter(|p| p[2] == Cmd::SetGameMode as u8 && p[3] == 0)
                .count(),
            2
        );
        assert!(
            c_setters
                .transport
                .sent
                .iter()
                .any(|p| p[2] == Cmd::SetAndSaveEqMode as u8 && p[3] == 8)
        );
        assert!(
            c_setters
                .transport
                .sent
                .iter()
                .any(|p| p[2] == Cmd::SetLedSwitch as u8 && p[4] == 0)
        );
    }

    #[test]
    fn write_custom_eq_validates_bounds_and_zero_fills_remaining() {
        let mut c_too_many = C3Client::new(MockTransport::new(vec![mk_reply(
            Cmd::GetFirmwareVersion,
            &[0x01, 0x06, 0x01],
        )]));
        let nine: Vec<EqBand> = (0..9).map(EqBand::unused).collect();
        assert!(matches!(
            c_too_many.write_custom_eq(7, "many", -2, &nine, false, false),
            Err(HidError::Proto(ProtoError::InvalidBandCount {
                got: 9,
                max: 8
            }))
        ));

        let mut c_nan = C3Client::new(MockTransport::new(vec![mk_reply(
            Cmd::GetFirmwareVersion,
            &[0x01, 0x06, 0x01],
        )]));
        let mut bad = EqBand::unused(0);
        bad.gain_db = f64::NAN;
        assert!(matches!(
            c_nan.write_custom_eq(7, "nan", -2, &[bad], false, false),
            Err(HidError::Proto(ProtoError::InvalidEqBand(_)))
        ));

        // 1 supplied band must zero-fill slots 1..8 (8 total SetEqParams writes).
        let mut replies = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetEqModeCount, &[10, 7]),
            mk_reply(Cmd::SetModeGainAndName, &[0]),
        ];
        for _ in 0..8 {
            replies.push(mk_reply(Cmd::SetEqParams, &[0]));
        }
        let mut c_fill = C3Client::new(MockTransport::new(replies));
        let b0 = EqBand {
            index: 0,
            filter_type: proto::FilterType::Peak,
            freq_hz: 1000.0,
            q: 1.0,
            bandwidth: 1.0,
            gain_db: -2.0,
        };
        c_fill
            .write_custom_eq(7, "one", -3, &[b0], false, false)
            .unwrap();
        let eq_writes: Vec<_> = c_fill
            .transport
            .sent
            .iter()
            .filter(|p| p[2] == Cmd::SetEqParams as u8)
            .collect();
        assert_eq!(eq_writes.len(), 8);
        assert_eq!(eq_writes[0][5], proto::FilterType::Peak as u8);
        assert_eq!(eq_writes[7][4], 7);
        assert_eq!(eq_writes[7][5], proto::FilterType::Off as u8);

        // Exactly 8 bands must be accepted (catches > vs >= mutant).
        let mut eight_replies = vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
            mk_reply(Cmd::GetEqModeCount, &[10, 7]),
            mk_reply(Cmd::SetModeGainAndName, &[0]),
        ];
        for _ in 0..8 {
            eight_replies.push(mk_reply(Cmd::SetEqParams, &[0]));
        }
        let eight: Vec<EqBand> = (0..8).map(EqBand::unused).collect();
        let mut c_eight = C3Client::new(MockTransport::new(eight_replies));
        assert!(
            c_eight
                .write_custom_eq(7, "eight", 0, &eight, false, false)
                .is_ok()
        );
    }

    #[test]
    fn probe_reports_lock_and_multidevice_errors_and_read_bounded_hardened() {
        let tmp = tempfile::tempdir().unwrap();
        let lock_dir = tmp.path().join("run");
        let sysfs_root = tmp.path().join("sys");
        let proc_root = tmp.path().join("proc");
        fs::create_dir_all(&lock_dir).unwrap();
        fs::create_dir_all(&sysfs_root).unwrap();
        fs::create_dir_all(&proc_root).unwrap();

        // Symlinked lock file must produce ProbeOutcome::Error, NOT LockBusy.
        let target = tmp.path().join("real.txt");
        fs::write(&target, b"hello world").unwrap();
        std::os::unix::fs::symlink(&target, lock_dir.join("fosi-c3.lock")).unwrap();
        let sym_out = probe_holders_and_status_checked(
            &lock_dir,
            Duration::from_millis(50),
            &sysfs_root,
            &proc_root,
            None,
        );
        assert!(matches!(sym_out, ProbeOutcome::Error(_)));

        // read_bounded rejects symlink and FIFO, reads regular file bounded.
        let sym = tmp.path().join("sym.txt");
        std::os::unix::fs::symlink(&target, &sym).unwrap();
        assert!(read_bounded(&sym, 16).is_err());

        let fifo = tmp.path().join("p.fifo");
        let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path in a private tempdir.
        check_posix_rc(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }).unwrap();
        assert!(read_bounded(&fifo, 16).is_err());

        assert_eq!(read_bounded(&target, 5).unwrap(), "hello");
        assert_eq!(read_bounded_bytes(&target, 5).unwrap(), b"hello");

        // MultipleDevices surfaces ProbeOutcome::Error rather than Ok(None).
        let clean_lock = tmp.path().join("run2");
        fs::create_dir_all(&clean_lock).unwrap();
        for name in ["hidraw1", "hidraw2"] {
            let d = sysfs_root.join(name).join("device");
            fs::create_dir_all(&d).unwrap();
            fs::write(
                d.join("uevent"),
                "HID_ID=0003:0000152A:00008977\nHID_NAME=Fosi Test\n",
            )
            .unwrap();
            fs::write(d.join("report_descriptor"), [0x06, 0x83, 0xFF]).unwrap();
        }
        let multi_out = probe_holders_and_status_checked(
            &clean_lock,
            Duration::from_millis(50),
            &sysfs_root,
            &proc_root,
            None,
        );
        assert!(matches!(multi_out, ProbeOutcome::Error(_)));
    }

    #[test]
    fn fw162_listen_voice_drc_module_input_and_uac2_guards() {
        let mut uac2 = vec![0u8];
        uac2.extend_from_slice(b"UAC2.0\0\0");
        let mut uac1 = vec![1u8];
        uac1.extend_from_slice(b"UAC1.0\0\0");

        // FW 1.3 rejects listen / voice / drc / module / input writes.
        let mut c13 = C3Client::new(MockTransport::new(vec![mk_reply(
            Cmd::GetFirmwareVersion,
            &[0x01, 0x03, 0x10],
        )]));
        assert!(matches!(
            c13.set_listen_switch(true, false),
            Err(HidError::Safety(SafetyError::UntestedFirmware(_)))
        ));
        assert!(matches!(
            c13.set_input_source(InputSource::Opt, false),
            Err(HidError::Safety(SafetyError::UntestedFirmware(_)))
        ));

        // UAC 2.0 rejects listen / voice / drc / module writes (D4).
        for op in ["listen", "voice", "drc", "mod"] {
            let mut c = C3Client::new(MockTransport::new(vec![
                mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
                mk_reply(Cmd::GetCurrentUacMode, &uac2),
            ]));
            let res = match op {
                "listen" => c.set_listen_switch(true, false).map(|_| ()),
                "voice" => c.set_ns_voice_mode(VoiceMode::Cartoon, false).map(|_| ()),
                "drc" => c.set_fps_drc_mode(1, false).map(|_| ()),
                _ => c
                    .set_fps_module_enable(
                        FpsModuleEnable {
                            drc: true,
                            fps: false,
                            eq: false,
                        },
                        false,
                    )
                    .map(|_| ()),
            };
            assert!(
                matches!(res, Err(HidError::UnsupportedInUac2(_))),
                "expected UAC2 block for {op}"
            );
        }

        // FW 1.5 caps DRC at 1; FW 1.6 allows 4 and rejects 5.
        let mut c15 = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x05, 0x13]),
            mk_reply(Cmd::GetCurrentUacMode, &uac1),
        ]));
        assert!(matches!(
            c15.set_fps_drc_mode(2, true),
            Err(HidError::Proto(ProtoError::InvalidDrcMode {
                level: 2,
                max: 1
            }))
        ));

        let mut c16 = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetCurrentUacMode, &uac1),
            mk_reply(Cmd::SetListenSwitch, &[1]),
            mk_reply(Cmd::GetListenSwitch, &[1]),
            mk_reply(Cmd::GetCurrentUacMode, &uac1),
            mk_reply(Cmd::SetNsVoiceMode, &[3]),
            mk_reply(Cmd::GetNsVoiceMode, &[3]),
            mk_reply(Cmd::GetCurrentUacMode, &uac1),
            mk_reply(Cmd::SetFpsModuleEnable, &[1, 0, 0]),
            mk_reply(Cmd::GetFpsModuleEnable, &[1, 0, 0]),
            mk_reply(Cmd::GetCurrentUacMode, &uac1),
            mk_reply(Cmd::SetFpsDrcMode, &[4]),
            mk_reply(Cmd::GetFpsDrcMode, &[4]),
            mk_reply(Cmd::GetCurrentUacMode, &uac1),
            mk_reply(Cmd::SetInputSource, &[2]),
        ]));
        assert!(c16.set_listen_switch(true, false).unwrap());
        assert_eq!(
            c16.set_ns_voice_mode(VoiceMode::Male, false).unwrap(),
            VoiceMode::Male
        );
        assert_eq!(
            c16.set_fps_module_enable(
                FpsModuleEnable {
                    drc: true,
                    fps: false,
                    eq: false,
                },
                false,
            )
            .unwrap(),
            FpsModuleEnable {
                drc: true,
                fps: false,
                eq: false,
            }
        );
        assert_eq!(c16.set_fps_drc_mode(4, false).unwrap(), 4);
        assert!(matches!(
            c16.set_fps_drc_mode(5, false),
            Err(HidError::Proto(ProtoError::InvalidDrcMode {
                level: 5,
                max: 4
            }))
        ));
        c16.set_input_source(InputSource::Coax, false).unwrap();
    }

    #[test]
    fn fw162_fps_eq_readonly_validation_and_finite_guards() {
        let mut name_payload = vec![34u8];
        name_payload.extend_from_slice(b"voice\0ignored");
        let mut pg_ok = vec![34u8];
        pg_ok.extend_from_slice(&(-3.0_f32).to_le_bytes());
        let mut pg_nan = vec![34u8];
        pg_nan.extend_from_slice(&f32::NAN.to_le_bytes());
        let mut band_ok = vec![0u8, 34u8, 1u8, 1u8];
        band_ok.extend_from_slice(&50.0_f32.to_le_bytes());
        band_ok.extend_from_slice(&0.7_f32.to_le_bytes());
        band_ok.extend_from_slice(&(-2.5_f32).to_le_bytes());
        let mut band_inf = vec![0u8, 34u8, 1u8, 0u8];
        band_inf.extend_from_slice(&f32::INFINITY.to_le_bytes());
        band_inf.extend_from_slice(&0.7_f32.to_le_bytes());
        band_inf.extend_from_slice(&0.0_f32.to_le_bytes());
        let mut band_bad_mode = band_ok.clone();
        band_bad_mode[1] = 12;

        let mut c = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFpsEqMode, &[34]),
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetFpsEqModeName, &name_payload),
            mk_reply(Cmd::GetFpsPreGain, &pg_ok),
            mk_reply(Cmd::GetFpsEqBand, &band_ok),
            mk_reply(Cmd::GetFpsPreGain, &pg_nan),
            mk_reply(Cmd::GetFpsEqBand, &band_inf),
            mk_reply(Cmd::GetFpsEqBand, &band_bad_mode),
        ]));
        assert_eq!(c.fps_eq_mode().unwrap(), 34);
        assert_eq!(c.fps_eq_mode_name(34).unwrap(), "voice");
        assert!((c.fps_eq_pre_gain(34).unwrap() - (-3.0)).abs() < 1e-6);
        let b = c.fps_eq_band(0, 34).unwrap();
        assert_eq!(b.filter_type, FpsEqFilterType::LowShelf);
        assert!(b.enabled);
        assert!(matches!(
            c.fps_eq_pre_gain(34),
            Err(HidError::Proto(ProtoError::InvalidFpsEqBand(_)))
        ));
        assert!(matches!(
            c.fps_eq_band(0, 34),
            Err(HidError::Proto(ProtoError::InvalidFpsEqBand(_)))
        ));
        assert!(matches!(
            c.fps_eq_band(0, 34),
            Err(HidError::Proto(ProtoError::EchoMismatch {
                expected: 34,
                got: 12,
                ..
            }))
        ));
        assert!(matches!(
            c.fps_eq_band(10, 34),
            Err(HidError::Proto(ProtoError::InvalidFpsEqBand(_)))
        ));
        assert!(matches!(
            c.fps_eq_mode_name(35),
            Err(HidError::Proto(ProtoError::InvalidFpsEqSlot {
                slot: 35,
                max: 35
            }))
        ));

        // Exact length boundaries (cap-1 err, cap ok) & per-field non-finite checks.
        assert!(matches!(
            parse_fps_eq_mode_name(&[34u8; 16], 34),
            Err(ProtoError::ShortReply {
                got: 16,
                need: 17,
                ..
            })
        ));
        assert!(
            parse_fps_eq_mode_name(
                &[34u8, b'a', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                34
            )
            .is_ok()
        );
        assert!(matches!(
            parse_fps_eq_pre_gain(&[34u8; 4], 34),
            Err(ProtoError::ShortReply {
                got: 4,
                need: 5,
                ..
            })
        ));
        assert!(parse_fps_eq_pre_gain(&[34u8, 0, 0, 0, 0], 34).is_ok());
        assert!(matches!(
            parse_fps_eq_band(&[0u8; 15], 0, 34),
            Err(ProtoError::ShortReply {
                got: 15,
                need: 16,
                ..
            })
        ));
        let mut q_nan = band_ok.clone();
        q_nan[8..12].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(matches!(
            parse_fps_eq_band(&q_nan, 0, 34),
            Err(ProtoError::InvalidFpsEqBand(_))
        ));
        let mut g_nan = band_ok.clone();
        g_nan[12..16].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(matches!(
            parse_fps_eq_band(&g_nan, 0, 34),
            Err(ProtoError::InvalidFpsEqBand(_))
        ));
        assert!(parse_fps_eq_band(&band_ok, 0, 34).is_ok());

        // listen_switch(false) kills Ok(true) mutant.
        let mut c_ls = C3Client::new(MockTransport::new(vec![mk_reply(
            Cmd::GetListenSwitch,
            &[0],
        )]));
        assert!(!c_ls.listen_switch().unwrap());

        // status() in FW 1.6.2 + UAC 2.0 leaves all 5 extended fields None (kills && -> ||).
        let mut uac2 = vec![0u8];
        uac2.extend_from_slice(b"UAC2.0\0\0");
        let mut eq_meta = vec![0u8];
        eq_meta.extend_from_slice(&(-4i32).to_le_bytes());
        eq_meta.extend_from_slice(b"JAZZ\0\0\0\0\0\0\0\0\0\0\0\0");
        let mut c_uac2_st = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            mk_reply(Cmd::GetCurrentUacMode, &uac2),
            mk_reply(Cmd::GetUacModeInfo, &[0]),
            mk_reply(Cmd::GetSampleFormat, &[0x80, 0xbb, 0x00, 0x00, 0]),
            mk_reply(Cmd::GetVolume, &[20]),
            mk_reply(Cmd::GetMuteSwitch, &[0]),
            mk_reply(Cmd::GetGainMode, &[0]),
            mk_reply(Cmd::GetGameMode, &[0]),
            mk_reply(Cmd::GetEqEnable, &[0]),
            mk_reply(Cmd::GetEqModeCount, &[15, 13]),
            mk_reply(Cmd::GetEqMode, &eq_meta),
            mk_reply(Cmd::GetLedInfo, &[0, b'L', 0]),
            mk_reply(Cmd::GetLedSwitch, &[0, 1]),
            mk_reply(Cmd::GetLedStatus, &[0, 0, 1, 2, 3]),
            // If `&&` mutates to `||`, status() would read this reply instead of skipping.
            mk_reply(Cmd::GetNsProcess, &[1]),
        ]));
        let st = c_uac2_st.status().unwrap();
        assert_eq!(st.ns_process, None);
        assert_eq!(st.listen_switch, None);
        assert_eq!(st.ns_voice_mode, None);
        assert_eq!(st.fps_module_enable, None);
        assert_eq!(st.fps_drc_mode, None);
    }

    #[test]
    fn fps_eq_and_game_config_crud_guards_and_roundtrips() {
        let uac_msg = |idx: u8, name: &str| {
            let mut p = vec![idx];
            p.extend_from_slice(name.as_bytes());
            p.resize(9, 0);
            mk_reply(Cmd::GetCurrentUacMode, &p)
        };
        let uac1 = uac_msg(1, "UAC1.0");
        let uac2 = uac_msg(0, "UAC2.0");

        // RO slot rejected for FPS PEQ writes on FW 1.6.2 (slot >= 20).
        let mut c_ro = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            uac1,
        ]));
        assert!(matches!(
            c_ro.set_fps_eq_mode_name(20, "ro", false),
            Err(HidError::Safety(SafetyError::ReadonlyPreset(20)))
        ));

        // UAC 2.0 rejected for GameConfig write.
        let sample_cfg = GameConfig {
            slot: 15,
            game_mode_raw: 1,
            reserved: 0,
            fps_en: true,
            drc_en: true,
            drc_level: 3,
            eq_en: true,
            tag: "Test TAG".into(),
            desc: "Test Desc".into(),
        };
        let mut c_u2 = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            uac2,
        ]));
        assert!(matches!(
            c_u2.set_game_config(&sample_cfg, false),
            Err(HidError::UnsupportedInUac2(_))
        ));

        // FW 1.5 rejected for GameConfig read.
        let mut c_15 = C3Client::new(MockTransport::new(vec![mk_reply(
            Cmd::GetFirmwareVersion,
            &[0x01, 0x05, 0x13],
        )]));
        assert!(matches!(
            c_15.game_config(0),
            Err(HidError::Safety(SafetyError::UntestedFirmware(_)))
        ));

        // Full happy-path roundtrip on FW 1.6.2 UAC 1.0.
        let mut name_r = vec![0u8];
        name_r.extend_from_slice(b"MYFPS\0");
        let mut pg_r = vec![0u8];
        pg_r.extend_from_slice(&(-3.5_f32).to_le_bytes());
        let mut band_r = vec![0u8, 0u8, 1u8, 1u8];
        band_r.extend_from_slice(&120.0_f32.to_le_bytes());
        band_r.extend_from_slice(&1.5_f32.to_le_bytes());
        band_r.extend_from_slice(&2.0_f32.to_le_bytes());
        let cfg_wire = sample_cfg.to_wire().unwrap();
        let mut c_ok = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            uac1,
            mk_reply(Cmd::SetFpsEqMode, &[0]),
            mk_reply(Cmd::GetFpsEqMode, &[0]),
            uac1,
            mk_reply(Cmd::SetFpsEqModeName, &[0]),
            mk_reply(Cmd::GetFpsEqModeName, &name_r),
            uac1,
            mk_reply(Cmd::SetFpsPreGain, &[0]),
            mk_reply(Cmd::GetFpsPreGain, &pg_r),
            uac1,
            mk_reply(Cmd::SetFpsEqBand, &[0]),
            mk_reply(Cmd::GetFpsEqBand, &band_r),
            uac1,
            mk_reply(Cmd::SetGameConfig, &[15]),
            mk_reply(Cmd::GetGameConfig, &cfg_wire),
            uac1,
        ]));
        assert_eq!(c_ok.set_fps_eq_mode(0, false).unwrap(), 0);
        assert_eq!(
            c_ok.set_fps_eq_mode_name(0, "MYFPS", false).unwrap(),
            "MYFPS"
        );
        assert!((c_ok.set_fps_eq_pre_gain(0, -3.5, false).unwrap() + 3.5).abs() < 1e-5);
        let b = FpsEqBand {
            band: 0,
            mode: 0,
            enabled: true,
            filter_type: FpsEqFilterType::LowShelf,
            freq_hz: 120.0,
            q: 1.5,
            gain_db: 2.0,
        };
        assert_eq!(c_ok.set_fps_eq_band(&b, false).unwrap(), b);
        assert_eq!(
            c_ok.set_game_config(&sample_cfg, false).unwrap(),
            sample_cfg
        );
        let find_tx = |cmd: Cmd| {
            c_ok.transport
                .sent
                .iter()
                .find(|f| f[2] == cmd as u8)
                .copied()
                .unwrap_or_else(|| panic!("missing TX frame for {cmd:?}"))
        };
        assert_eq!(find_tx(Cmd::SetFpsEqMode)[3], 0);
        let nm_tx = find_tx(Cmd::SetFpsEqModeName);
        assert_eq!(nm_tx[3], 0);
        assert_eq!(&nm_tx[4..9], b"MYFPS");
        assert_eq!(nm_tx[9..20], [0u8; 11]);
        let pg_tx = find_tx(Cmd::SetFpsPreGain);
        assert_eq!(pg_tx[3], 0);
        assert_eq!(&pg_tx[4..8], &(-3.5_f32).to_le_bytes());
        let bd_tx = find_tx(Cmd::SetFpsEqBand);
        assert_eq!(&bd_tx[3..6], &[0, 0, 1]);
        assert_eq!(&bd_tx[6..10], &120.0_f32.to_le_bytes());
        assert_eq!(&bd_tx[10..14], &1.5_f32.to_le_bytes());
        assert_eq!(&bd_tx[14..18], &2.0_f32.to_le_bytes());
        assert_eq!(bd_tx[18], 0);
        let cfg_tx = find_tx(Cmd::SetGameConfig);
        assert_eq!(&cfg_tx[3..3 + cfg_wire.len()], &cfg_wire[..]);
        assert!(matches!(
            c_ok.set_game_config(
                &GameConfig {
                    drc_level: 5,
                    ..sample_cfg.clone()
                },
                false
            ),
            Err(HidError::Proto(ProtoError::InvalidDrcMode {
                level: 5,
                max: 4
            }))
        ));
        // Exact boundary drc_level == max_drc (4) must succeed.
        let cfg_max = GameConfig {
            drc_level: 4,
            ..sample_cfg
        };
        let cfg_max_wire = cfg_max.to_wire().unwrap();
        let mut c_max = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            uac1,
            mk_reply(Cmd::SetGameConfig, &[15]),
            mk_reply(Cmd::GetGameConfig, &cfg_max_wire),
        ]));
        assert_eq!(c_max.set_game_config(&cfg_max, false).unwrap(), cfg_max);

        // OOB (>= 35) returns InvalidFpsEqSlot before RO (>= 20) check.
        let mut c_oob = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            uac1,
            uac1,
        ]));
        assert!(matches!(
            c_oob.set_fps_eq_mode_name(21, "ro", false),
            Err(HidError::Safety(SafetyError::ReadonlyPreset(21)))
        ));
        assert!(matches!(
            c_oob.set_fps_eq_mode_name(35, "oob", false),
            Err(HidError::Proto(ProtoError::InvalidFpsEqSlot {
                slot: 35,
                max: 35
            }))
        ));

        // cycle_drc: OFF -> (true, 0), (true, 4) -> (false, 4), FW 1.4 fails closed before 182/190.
        let mut c_cyc = C3Client::new(MockTransport::new(vec![
            mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x02]),
            uac1,
            mk_reply(Cmd::GetFpsModuleEnable, &[0, 0, 0]),
            mk_reply(Cmd::GetFpsDrcMode, &[0]),
            uac1,
            mk_reply(Cmd::SetFpsDrcMode, &[0]),
            mk_reply(Cmd::GetFpsDrcMode, &[0]),
            uac1,
            mk_reply(Cmd::SetFpsModuleEnable, &[1, 0, 0]),
            mk_reply(Cmd::GetFpsModuleEnable, &[1, 0, 0]),
            uac1,
            mk_reply(Cmd::GetFpsModuleEnable, &[1, 0, 0]),
            mk_reply(Cmd::GetFpsDrcMode, &[4]),
            uac1,
            mk_reply(Cmd::SetFpsModuleEnable, &[0, 0, 0]),
            mk_reply(Cmd::GetFpsModuleEnable, &[0, 0, 0]),
        ]));
        assert_eq!(c_cyc.cycle_drc(false).unwrap(), (true, 0));
        assert_eq!(c_cyc.cycle_drc(false).unwrap(), (false, 4));
        let mod_writes: Vec<u8> = c_cyc
            .transport
            .sent
            .iter()
            .filter(|f| f[2] == Cmd::SetFpsModuleEnable as u8)
            .map(|f| f[3])
            .collect();
        assert_eq!(mod_writes, vec![1, 0]);

        let mut c_fw14 = C3Client::new(MockTransport::new(vec![mk_reply(
            Cmd::GetFirmwareVersion,
            &[0x01, 0x04, 0x00],
        )]));
        assert!(matches!(
            c_fw14.cycle_drc(false),
            Err(HidError::Safety(SafetyError::UntestedFirmware(_)))
        ));
        assert_eq!(c_fw14.transport.sent.len(), 1);
    }

    #[test]
    fn probe_device_presence_at_detects_single_c3_and_ignores_others_or_multi() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(probe_device_presence_at(tmp.path()), None);

        // Non-C3 device is ignored.
        let other = tmp.path().join("hidraw0").join("device");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("uevent"), "HID_ID=0003:00001234:00005678\n").unwrap();
        fs::write(other.join("report_descriptor"), [0x06, 0x83, 0xFF]).unwrap();
        assert_eq!(probe_device_presence_at(tmp.path()), None);

        // Single C3 without ff83 usage page is ignored.
        let c3_non_vendor = tmp.path().join("hidraw1").join("device");
        fs::create_dir_all(&c3_non_vendor).unwrap();
        fs::write(
            c3_non_vendor.join("uevent"),
            "HID_ID=0003:0000152B:000021C1\n",
        )
        .unwrap();
        fs::write(c3_non_vendor.join("report_descriptor"), [0x05, 0x01]).unwrap();
        assert_eq!(probe_device_presence_at(tmp.path()), None);

        // Single C3 with ff83 usage page matches.
        let c3_vendor = tmp.path().join("hidraw2").join("device");
        fs::create_dir_all(&c3_vendor).unwrap();
        fs::write(c3_vendor.join("uevent"), "HID_ID=0003:0000152B:000021C1\n").unwrap();
        fs::write(c3_vendor.join("report_descriptor"), [0x06, 0x83, 0xFF]).unwrap();
        assert_eq!(
            probe_device_presence_at(tmp.path()),
            Some(DevicePresence {
                dev_path: PathBuf::from("/dev/hidraw2"),
                vendor_id: 0x152B,
                product_id: 0x21C1,
            })
        );

        // Second C3 vendor node becomes ambiguous -> None.
        let c3_dup = tmp.path().join("hidraw3").join("device");
        fs::create_dir_all(&c3_dup).unwrap();
        fs::write(c3_dup.join("uevent"), "HID_ID=0003:0000152A:00008977\n").unwrap();
        fs::write(c3_dup.join("report_descriptor"), [0x06, 0x83, 0xFF]).unwrap();
        assert_eq!(probe_device_presence_at(tmp.path()), None);
    }

    #[test]
    fn hotplug_tracker_handles_boot_connect_acl_retries_uac_switch_and_unplug() {
        let uac1 = DevicePresence {
            dev_path: PathBuf::from("/dev/hidraw5"),
            vendor_id: 0x152B,
            product_id: 0x21C1,
        };
        let uac2 = DevicePresence {
            dev_path: PathBuf::from("/dev/hidraw6"),
            vendor_id: 0x152A,
            product_id: 0x8977,
        };

        // Boot with amp OFF: idle ticks stay quiet.
        let mut t = HotplugTracker::from_initial(None, false);
        assert!(!t.poll_should_refresh(None, false));

        // Amp powered ON -> first poll triggers refresh; simulates udev ACL race (status_ok=false).
        assert!(t.poll_should_refresh(Some(uac1.clone()), false));
        t.record_probe(Some(uac1.clone()), false);

        // Exactly MAX_CONNECT_RETRIES bounded retries while status remains None, then stops.
        for _ in 0..HotplugTracker::MAX_CONNECT_RETRIES {
            assert!(t.poll_should_refresh(Some(uac1.clone()), false));
            t.record_probe(Some(uac1.clone()), false);
        }
        assert!(!t.poll_should_refresh(Some(uac1.clone()), false));

        // Manual refresh succeeds -> stays quiet until device changes.
        t.record_probe(Some(uac1.clone()), true);
        assert!(!t.poll_should_refresh(Some(uac1.clone()), true));
        assert!(!t.poll_should_refresh(Some(uac1.clone()), false));

        // External UAC mode switch (PID/hidraw change) triggers refresh once.
        assert!(t.poll_should_refresh(Some(uac2.clone()), true));
        t.record_probe(Some(uac2.clone()), true);
        assert!(!t.poll_should_refresh(Some(uac2.clone()), true));

        // Unplug triggers refresh once and clears retries.
        assert!(t.poll_should_refresh(None, true));
        t.record_probe(None, false);
        assert!(!t.poll_should_refresh(None, false));

        // Boot with amp ON but probe failed -> retries bounded times.
        let mut t_boot = HotplugTracker::from_initial(Some(uac1.clone()), false);
        for _ in 0..HotplugTracker::MAX_CONNECT_RETRIES {
            assert!(t_boot.poll_should_refresh(Some(uac1.clone()), false));
        }
        assert!(!t_boot.poll_should_refresh(Some(uac1.clone()), false));

        // Boot with amp ON and probe succeeded -> no spurious retry.
        let mut t_ok = HotplugTracker::from_initial(Some(uac1.clone()), true);
        assert!(!t_ok.poll_should_refresh(Some(uac1.clone()), false));
    }

    #[test]
    fn hotplug_tracker_record_probe_handles_unplug_and_new_connect_mid_flight() {
        let uac1 = DevicePresence {
            dev_path: PathBuf::from("/dev/hidraw5"),
            vendor_id: 0x152B,
            product_id: 0x21C1,
        };
        let mut t = HotplugTracker::from_initial(Some(uac1.clone()), true);
        // Unplug observed during unrelated Refresh clears state so next tick stays quiet.
        t.record_probe(None, false);
        assert!(!t.poll_should_refresh(None, false));
        // Connect observed with failed status arms retries.
        t.record_probe(Some(uac1.clone()), false);
        assert!(t.poll_should_refresh(Some(uac1.clone()), false));
        // Connect observed with ok status does not arm retries.
        t.record_probe(None, false);
        t.record_probe(Some(uac1.clone()), true);
        assert!(!t.poll_should_refresh(Some(uac1.clone()), false));
        // Successful probe while retries are armed clears retries immediately.
        let mut t_clear = HotplugTracker::from_initial(None, false);
        assert!(t_clear.poll_should_refresh(Some(uac1.clone()), false));
        t_clear.record_probe(Some(uac1.clone()), true);
        assert!(!t_clear.poll_should_refresh(Some(uac1.clone()), false));
        // Unplug/ambiguity observed right after a connected probe must not swallow disconnect refresh.
        let mut t_race = HotplugTracker::from_initial(Some(uac1.clone()), true);
        t_race.record_probe(None, true);
        assert!(t_race.poll_should_refresh(None, true));
    }
}
