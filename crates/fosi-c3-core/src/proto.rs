use serde::{Deserialize, Serialize};
use std::fmt;

pub const REPORT_ID: u8 = 0x01;
pub const SYNC_BYTE: u8 = 0x77;
pub const PAYLOAD_LEN: usize = 63;
pub const WIRE_LEN: usize = 64; // [REPORT_ID, SYNC_BYTE, CMD, payload...]
pub const EQ_BANDS: usize = 8;
pub const MAX_PRESET_NAME_BYTES: usize = 16;

/// All USB VIDs/PIDs associated with Fosi Audio C3 (UAC1 / UAC2 / 7.1 variants).
pub const KNOWN_VENDOR_IDS: &[u16] = &[0x152A, 0x152B];
pub const KNOWN_PRODUCT_IDS: &[u16] = &[0x8977, 0x889C, 0x26C3, 0x20C1, 0x21C1, 0x8D77, 0x27C3];

/// Live-verified on FW 1.3.10: CS43131 0.5 dB attenuation scale.
pub const MAX_ATTEN_RAW: u8 = 0xAA; // 170 => -85.0 dB
pub const MUTE_ATTEN_RAW: u8 = 0xFF; // 255 => hardware mute sentinel

/// Safe drop value for `fosi-c3 panic` (-50.0 dB).
pub const PANIC_ATTEN_RAW: u8 = 0x64; // 100 => -50.0 dB

/// Jump guard thresholds: require `--force` if loudness increases by > 10 half-dB steps (> 5.0 dB)
/// OR exceeds `-16.0 dB` (raw < 0x20) while in High Gain.
pub const MAX_SAFE_STEP_UP_HALF_DB: u8 = 10;
pub const HIGH_GAIN_LOUD_CEILING_ATTEN: u8 = 0x20; // -16.0 dB

/// Safe hardware attenuation ceiling before raising PipeWire softVolume to 100%.
pub const STAGE_UNITY_MAX_LOW_GAIN_ATTEN: u8 = 0x46; // -35.0 dB (must be >= 0x46)
pub const STAGE_UNITY_MAX_HIGH_GAIN_ATTEN: u8 = 0x5A; // -45.0 dB (must be >= 0x5A)

/// Known C3 vendor HID command IDs (Report ID 0x01, SYNC 0x77).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Cmd {
    SetEqMode = 138,
    GetEqMode = 139,
    SetModeGainAndName = 140,
    SetEqParams = 141,
    GetEqParams = 142,
    ResetEqParams = 144,
    GetEqModeCount = 145,
    SetAndSaveEqMode = 146,
    SetVolume = 147,
    GetVolume = 148,
    GetLedInfo = 149,
    SetLedSwitch = 150,
    GetLedSwitch = 151,
    GetLedStatus = 152,
    GetUacModeInfo = 154,
    SetUacMode = 155,
    GetCurrentUacMode = 156,
    SetEqEnable = 157,
    GetEqEnable = 158,
    GetSampleFormat = 159,
    SetGainMode = 160,
    GetGainMode = 161,
    SetGameMode = 164,
    GetGameMode = 165,
    GetFirmwareVersion = 166,
    // NOTE: 167/168 (FPS_XMOS_GAME_SELECT) collide with OTA START/DATA (`NO-OTA-COLLISION-001`)
    // and are permanently excluded from `Cmd`.
    // Phase 2 reserved opcodes (omitted until CRUD/write guards are implemented):
    //   183 SetFpsEqMode, 185 SetFpsEqBand, 187 SetFpsEqModeName,
    //   198 SetFpsPreGain, 200 SetGameConfig, 201 GetGameConfig.
    SetInputSource = 176,
    /// TODO(live-verify): WebHID groups `muteSwitch` (177/178) under Microphone alongside
    /// `nsProcess` (193/194) and `listenSwitch` (179/180), and polls 178 500ms after
    /// `setListenSwitch(0)`. Verify mic-vs-output mute live before renaming `muted`.
    SetMuteSwitch = 177,
    GetMuteSwitch = 178,
    SetListenSwitch = 179,
    GetListenSwitch = 180,
    SetFpsModuleEnable = 181,
    GetFpsModuleEnable = 182,
    GetFpsEqMode = 184,
    GetFpsEqBand = 186,
    GetFpsEqModeName = 188,
    SetFpsDrcMode = 189,
    GetFpsDrcMode = 190,
    SetNsProcess = 193,
    GetNsProcess = 194,
    SetNsVoiceMode = 195,
    GetNsVoiceMode = 196,
    GetFpsPreGain = 199,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeScale {
    /// Live-verified on FW 1.3.10: raw 0x00..=0xAA = 0.0..-85.0 dB (0.5 dB/step), 0xFF = mute.
    Cs43131HalfDb,
    /// Legacy dialect documented by `kkolk/fosi-c3` (0..=60 attenuation).
    Legacy60,
}

/// Type-safe hardware attenuation volume for Fosi Audio C3.
/// Prevents raw `0x00` zero-init frames from silently blasting 0.0 dB full-scale audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeAtten {
    /// Digital attenuation in 0.5 dB steps (`0` = 0.0 dB max, `170` = -85.0 dB quietest).
    HalfDb(u8),
    /// Hardware mute sentinel (`0xFF`).
    Mute,
}

impl VolumeAtten {
    pub const fn mute() -> Self {
        Self::Mute
    }

    pub const fn panic_safe() -> Self {
        Self::HalfDb(PANIC_ATTEN_RAW)
    }

    pub fn from_half_db_raw(raw: u8) -> Result<Self, ProtoError> {
        if raw == MUTE_ATTEN_RAW {
            Ok(Self::Mute)
        } else if raw <= MAX_ATTEN_RAW {
            Ok(Self::HalfDb(raw))
        } else {
            Err(ProtoError::InvalidVolumeRaw(raw))
        }
    }

    pub fn from_db(db: f64) -> Result<Self, ProtoError> {
        if !db.is_finite() || db > 0.0 || db < -85.0 {
            return Err(ProtoError::InvalidVolumeDb(db));
        }
        let atten = ((-db) * 2.0).round() as u8;
        Self::from_half_db_raw(atten)
    }

    pub fn to_wire_byte(self) -> u8 {
        match self {
            Self::HalfDb(raw) => {
                assert!(raw <= MAX_ATTEN_RAW, "VolumeAtten out of bounds: {raw}");
                raw
            }
            Self::Mute => MUTE_ATTEN_RAW,
        }
    }

    pub fn attenuation_db(self) -> Option<f64> {
        match self {
            Self::HalfDb(raw) => Some(-(f64::from(raw) * 0.5)),
            Self::Mute => None,
        }
    }

    /// Returns `true` if switching from `self` to `target` violates the ear-safety jump guard.
    pub fn check_jump_guard(
        self,
        target: Self,
        gain: GainMode,
        force: bool,
    ) -> Result<(), SafetyError> {
        if force {
            return Ok(());
        }
        let Self::HalfDb(target_raw) = target else {
            return Ok(()); // Muting is always safe
        };
        if gain == GainMode::High && target_raw < HIGH_GAIN_LOUD_CEILING_ATTEN {
            return Err(SafetyError::HighGainCeiling {
                target_db: -(f64::from(target_raw) * 0.5),
                ceiling_db: -(f64::from(HIGH_GAIN_LOUD_CEILING_ATTEN) * 0.5),
            });
        }
        if let Self::HalfDb(cur_raw) = self
            && target_raw < cur_raw
            && cur_raw.saturating_sub(target_raw) > MAX_SAFE_STEP_UP_HALF_DB
        {
            return Err(SafetyError::StepTooLarge {
                delta_db: f64::from(cur_raw - target_raw) * 0.5,
                max_db: f64::from(MAX_SAFE_STEP_UP_HALF_DB) * 0.5,
            });
        }
        Ok(())
    }

    /// Relative step in half-dB units: positive delta makes audio *louder* (lower attenuation).
    pub fn step_louder(self, delta_half_db: i16) -> Self {
        match self {
            Self::Mute if delta_half_db > 0 => {
                let start = i16::from(MAX_ATTEN_RAW);
                let next = (start - (delta_half_db - 1)).clamp(0, start) as u8;
                Self::HalfDb(next)
            }
            Self::Mute => Self::Mute,
            Self::HalfDb(raw) => {
                let next = i16::from(raw) - delta_half_db;
                if next > i16::from(MAX_ATTEN_RAW) {
                    Self::Mute
                } else {
                    Self::HalfDb(next.max(0) as u8)
                }
            }
        }
    }
}

impl fmt::Display for VolumeAtten {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mute => f.write_str("MUTE (0xFF)"),
            Self::HalfDb(raw) => write!(
                f,
                "{:.1} dB (raw 0x{raw:02x}/{raw})",
                -f64::from(*raw) * 0.5
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareVersion {
    pub major: u8,
    pub minor: u8,
    pub patch: u8,
}

impl FirmwareVersion {
    pub fn from_wire(bytes: &[u8]) -> Result<Self, ProtoError> {
        if bytes.len() < 3 {
            return Err(ProtoError::ShortReply {
                cmd: Cmd::GetFirmwareVersion as u8,
                got: bytes.len(),
                need: 3,
            });
        }
        Ok(Self {
            major: decode_bcd_or_raw(bytes[0]),
            minor: decode_bcd_or_raw(bytes[1]),
            patch: decode_bcd_or_raw(bytes[2]),
        })
    }

    /// `UNKNOWN-FW-READONLY-001`: allow RW only on live-verified firmware lineages (`1.3.x`, `1.6.x`).
    pub fn is_write_certified(self) -> bool {
        self.major == 1 && matches!(self.minor, 3 | 6)
    }

    /// True if firmware supports the FW 1.5+/1.6+ FPS & NS extended opcode bank.
    pub fn supports_fps_bank_v15(self) -> bool {
        (self.major, self.minor) >= (1, 5)
    }

    /// True if firmware supports the FW 1.6+ 5-level DRC and 35-slot (20 custom) FPS PEQ layout.
    pub fn supports_game_config_v16(self) -> bool {
        (self.major, self.minor) >= (1, 6)
    }

    /// True if firmware supports 24-bit/48 kHz in UAC 1.0 (introduced in FW 1.3.13).
    pub fn supports_uac1_24bit(self) -> bool {
        (self.major, self.minor, self.patch) >= (1, 3, 13)
    }
}

/// Official non-DFU C3 PIDs permitted for runtime HID commands (`NO-OTA-COLLISION-001`).
pub fn is_runtime_c3_pid(vid: u16, pid: u16) -> bool {
    is_known_c3_usb_id(vid, pid)
}

/// `NO-OTA-COLLISION-001`: validates `FPS_XMOS_GAME_SELECT` (`167`/`168`) which collide with
/// OTA `START`/`DATA` during firmware flashing.
pub fn validate_fps_game_select_guard(
    vid: u16,
    pid: u16,
    fw: FirmwareVersion,
    game_id: u8,
    level: u8,
) -> Result<[u8; 2], SafetyError> {
    if !is_runtime_c3_pid(vid, pid) || !fw.supports_fps_bank_v15() {
        return Err(SafetyError::UntestedFirmware(fw));
    }
    if game_id > 5 || level > 5 {
        return Err(SafetyError::OtaCollisionGuard { game_id, level });
    }
    Ok([game_id, level])
}

/// Maps Chinese/legacy firmware preset names (`FW 1.6.1`) to clean English labels for UI/CLI.
pub fn preset_display_name(raw: &str) -> &str {
    match raw.trim() {
        "CLASIC" => "Classic",
        "暗区突围" => "Arena Breakout",
        "战地6" => "Battlefield 6",
        "和平精英" => "Peacekeeper Elite",
        "逃离塔科夫" => "Escape from Tarkov",
        "穿越火线" => "CrossFire",
        "守望先锋" => "Overwatch",
        "永劫无间" => "NARAKA: BLADEPOINT",
        "彩虹6号" => "Rainbow Six",
        "猎杀对决" => "Hunt: Showdown",
        "三角洲行动" => "Delta Force",
        "无畏契约" => "VALORANT",
        "COD使命召唤" => "Call of Duty",
        "3A 游戏通用" => "3A Game General",
        "user 1" => "Custom 1",
        "user 2" => "Custom 2",
        "user3" => "Custom 3",
        other => other,
    }
}

pub const FPS_EQ_BANDS: usize = 10;

/// Maximum Blast Suppression (`FPS_DRC_MODE` 189/190) level for the given firmware.
/// Returns `None` on FW `< 1.5` so level `0` (20%) is never confused with "unsupported".
pub fn max_drc_level(fw: FirmwareVersion) -> Option<u8> {
    if !fw.supports_fps_bank_v15() {
        None
    } else if fw.supports_game_config_v16() {
        Some(4)
    } else {
        Some(1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FpsEqLayout {
    pub total_count: u8,
    pub custom_count: u8,
    pub predefined_start: u8,
}

/// Returns the 10-band FPS PEQ slot layout (`25` on FW 1.5.x, `35` on FW `>= 1.6.0`).
pub fn fps_eq_layout(fw: FirmwareVersion) -> Option<FpsEqLayout> {
    if !fw.supports_fps_bank_v15() {
        None
    } else if fw.supports_game_config_v16() {
        Some(FpsEqLayout {
            total_count: 35,
            custom_count: 20,
            predefined_start: 20,
        })
    } else {
        Some(FpsEqLayout {
            total_count: 25,
            custom_count: 10,
            predefined_start: 10,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputSource {
    Usb = 0,
    Opt = 1,
    Coax = 2,
}

impl InputSource {
    pub fn from_wire(b: u8) -> Result<Self, ProtoError> {
        match b {
            0 => Ok(Self::Usb),
            1 => Ok(Self::Opt),
            2 => Ok(Self::Coax),
            other => Err(ProtoError::InvalidInputSource(other)),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Usb => "usb",
            Self::Opt => "opt",
            Self::Coax => "coax",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoiceMode {
    Original = 0,
    Cartoon = 1,
    Female = 2,
    Male = 3,
    Monster = 4,
}

impl VoiceMode {
    pub fn from_wire(b: u8) -> Result<Self, ProtoError> {
        match b {
            0 => Ok(Self::Original),
            1 => Ok(Self::Cartoon),
            2 => Ok(Self::Female),
            3 => Ok(Self::Male),
            4 => Ok(Self::Monster),
            other => Err(ProtoError::InvalidVoiceMode(other)),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Cartoon => "cartoon",
            Self::Female => "female",
            Self::Male => "male",
            Self::Monster => "monster",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FpsModuleEnable {
    pub drc: bool,
    pub fps: bool,
    pub eq: bool,
}

impl FpsModuleEnable {
    pub const fn all_off() -> Self {
        Self {
            drc: false,
            fps: false,
            eq: false,
        }
    }

    pub fn from_wire(bytes: &[u8]) -> Result<Self, ProtoError> {
        if bytes.len() < 3 {
            return Err(ProtoError::ShortReply {
                cmd: Cmd::GetFpsModuleEnable as u8,
                got: bytes.len(),
                need: 3,
            });
        }
        Ok(Self {
            drc: bytes[0] != 0,
            fps: bytes[1] != 0,
            eq: bytes[2] != 0,
        })
    }

    pub const fn to_wire(self) -> [u8; 3] {
        [self.drc as u8, self.fps as u8, self.eq as u8]
    }
}

/// Filter type for the FW 1.5+/1.6+ 10-band FPS PEQ engine (`185`/`186`).
/// `0..=2` verified live on FW 1.6.2 slot 34 (`voice`); `3..=6` accepted by WebHID without
/// live-verified C3 labels, so preserved honestly as `Other(code)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FpsEqFilterType {
    Peaking,
    LowShelf,
    HighShelf,
    Other(u8),
}

impl FpsEqFilterType {
    pub fn from_wire(b: u8) -> Result<Self, ProtoError> {
        match b {
            0 => Ok(Self::Peaking),
            1 => Ok(Self::LowShelf),
            2 => Ok(Self::HighShelf),
            3..=6 => Ok(Self::Other(b)),
            other => Err(ProtoError::InvalidFpsFilterType(other)),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Peaking => "PK",
            Self::LowShelf => "LS",
            Self::HighShelf => "HS",
            Self::Other(3) => "T3",
            Self::Other(4) => "T4",
            Self::Other(5) => "T5",
            Self::Other(_) => "T6",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FpsEqBand {
    pub band: u8,
    pub mode: u8,
    pub enabled: bool,
    pub filter_type: FpsEqFilterType,
    pub freq_hz: f32,
    pub q: f32,
    pub gain_db: f32,
}

impl fmt::Display for FirmwareVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

pub fn decode_bcd_or_raw(b: u8) -> u8 {
    let hi = b >> 4;
    let lo = b & 0x0F;
    if hi <= 9 && lo <= 9 { hi * 10 + lo } else { b }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GainMode {
    Low = 0,
    High = 1,
}

impl GainMode {
    pub fn from_wire(b: u8) -> Self {
        if b == 0 { Self::Low } else { Self::High }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::High => "high",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GameMode {
    Off = 0,
    FpsStepSense = 1,
    Spatial71 = 2,
}

impl GameMode {
    pub fn from_wire(b: u8) -> Result<Self, ProtoError> {
        match b {
            0 => Ok(Self::Off),
            1 => Ok(Self::FpsStepSense),
            2 => Ok(Self::Spatial71),
            other => Err(ProtoError::InvalidGameMode(other)),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::FpsStepSense => "fps",
            Self::Spatial71 => "spatial",
        }
    }

    pub fn reenumerates_usb(self) -> bool {
        self == Self::Spatial71
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UacMode {
    pub index: u8,
    pub name: String,
}

/// Formats raw firmware UAC mode names (`"UAC1.0"`, `"UAC2.0"`) for display without
/// mutating the raw protocol field used in serialization/tests.
pub fn format_uac_label(raw: &str) -> &str {
    let trimmed = raw.trim();
    match trimmed {
        "UAC1.0" => "UAC 1.0",
        "UAC2.0" => "UAC 2.0",
        other => other,
    }
}

impl UacMode {
    pub fn is_uac1(&self) -> bool {
        self.index == 1 || self.name.contains('1')
    }

    /// Human-readable mode label (`"UAC 1.0"` / `"UAC 2.0"`) for CLI, tray, and GUI.
    pub fn display_name(&self) -> &str {
        if self.name.trim().is_empty() {
            if self.is_uac1() { "UAC 1.0" } else { "UAC 2.0" }
        } else {
            format_uac_label(&self.name)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampleFormat {
    pub rate_hz: u32,
    pub format_code: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedInfo {
    pub index: u8,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedStatus {
    pub index: u8,
    pub mode: u8,
    pub raw_rgb: [u8; 3],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterType {
    Off = 0,
    Peak = 2,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqBand {
    pub index: u8,
    pub filter_type: FilterType,
    pub freq_hz: f64,
    pub q: f64,
    pub bandwidth: f64,
    pub gain_db: f64,
}

impl EqBand {
    pub fn unused(index: u8) -> Self {
        Self {
            index,
            filter_type: FilterType::Off,
            freq_hz: 1000.0,
            q: 0.71,
            bandwidth: 1.0,
            gain_db: 0.0,
        }
    }

    pub fn is_active(&self) -> bool {
        self.filter_type == FilterType::Peak && self.gain_db != 0.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqPresetMeta {
    pub index: u8,
    pub preamp_db: i32,
    pub name: String,
    pub readonly: bool,
}

impl EqPresetMeta {
    pub fn display_name(&self) -> &str {
        preset_display_name(&self.name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EqPresetCount {
    pub total: u8,
    pub predefined: u8,
}

impl EqPresetCount {
    pub fn custom_count(self) -> u8 {
        self.total.saturating_sub(self.predefined)
    }
}

/// Device capabilities dialect descriptor (isolates firmware quirks cleanly).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub usage_page: u16,
    pub volume_scale: VolumeScale,
    pub eq_bands: usize,
    pub preamp_min_db: i32,
    pub preamp_max_db: i32,
}

impl Capabilities {
    pub fn for_c3_fw13() -> Self {
        Self {
            usage_page: 0xFF83,
            volume_scale: VolumeScale::Cs43131HalfDb,
            eq_bands: EQ_BANDS,
            preamp_min_db: -50,
            preamp_max_db: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProtoError {
    PayloadTooLong(usize),
    InvalidHeader { cmd: u8, got: [u8; 3] },
    ShortReply { cmd: u8, got: usize, need: usize },
    InvalidVolumeRaw(u8),
    InvalidVolumeDb(f64),
    InvalidGameMode(u8),
    InvalidPreamp(i32),
    InvalidFilterType(u8),
    InvalidBandCount { got: usize, max: usize },
    InvalidEqBand(String),
    InvalidInputSource(u8),
    InvalidVoiceMode(u8),
    InvalidDrcMode { level: u8, max: u8 },
    InvalidFpsFilterType(u8),
    InvalidFpsEqSlot { slot: u8, max: u8 },
    InvalidFpsEqBand(String),
    EchoMismatch { cmd: u8, expected: u8, got: u8 },
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PayloadTooLong(n) => write!(f, "HID payload too long: {n} > {}", PAYLOAD_LEN - 2),
            Self::InvalidHeader { cmd, got } => {
                write!(f, "invalid reply header for cmd 0x{cmd:02x}: {got:02x?}")
            }
            Self::ShortReply { cmd, got, need } => {
                write!(
                    f,
                    "short reply for cmd 0x{cmd:02x}: got {got}B, need {need}B"
                )
            }
            Self::InvalidVolumeRaw(v) => {
                write!(
                    f,
                    "invalid volume raw byte 0x{v:02x} (allowed 0x00..=0xAA or 0xFF)"
                )
            }
            Self::InvalidVolumeDb(db) => {
                write!(f, "invalid volume {db:.1} dB (allowed -85.0..=0.0 dB)")
            }
            Self::InvalidGameMode(m) => write!(f, "unknown game mode byte: {m}"),
            Self::InvalidPreamp(p) => write!(f, "invalid preamp {p} dB (allowed -50..=0 dB)"),
            Self::InvalidFilterType(t) => write!(f, "unsupported device filter type byte: {t}"),
            Self::InvalidBandCount { got, max } => {
                write!(f, "too many EQ bands: got {got}, max {max}")
            }
            Self::InvalidEqBand(detail) => write!(f, "invalid EQ band: {detail}"),
            Self::InvalidInputSource(v) => {
                write!(
                    f,
                    "unknown input source byte: {v} (allowed 0=usb, 1=opt, 2=coax)"
                )
            }
            Self::InvalidVoiceMode(v) => {
                write!(f, "unknown voice mode byte: {v} (allowed 0..=4)")
            }
            Self::InvalidDrcMode { level, max } => {
                write!(f, "invalid Blast Suppression DRC level {level} (max {max})")
            }
            Self::InvalidFpsFilterType(v) => {
                write!(f, "unknown FPS PEQ filter type byte: {v} (allowed 0..=6)")
            }
            Self::InvalidFpsEqSlot { slot, max } => {
                write!(f, "invalid FPS PEQ slot {slot} (valid 0..{max})")
            }
            Self::InvalidFpsEqBand(detail) => write!(f, "invalid FPS PEQ band: {detail}"),
            Self::EchoMismatch { cmd, expected, got } => {
                write!(
                    f,
                    "echo mismatch for cmd 0x{cmd:02x}: expected {expected}, got {got}"
                )
            }
        }
    }
}

impl std::error::Error for ProtoError {}

#[derive(Debug, Clone, PartialEq)]
pub enum SafetyError {
    StepTooLarge { delta_db: f64, max_db: f64 },
    HighGainCeiling { target_db: f64, ceiling_db: f64 },
    UntestedFirmware(FirmwareVersion),
    ReadonlyPreset(u8),
    OtaCollisionGuard { game_id: u8, level: u8 },
}

impl fmt::Display for SafetyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StepTooLarge { delta_db, max_db } => write!(
                f,
                "blocked +{delta_db:.1} dB volume jump (guard limit +{max_db:.1} dB; pass --force to override)"
            ),
            Self::HighGainCeiling {
                target_db,
                ceiling_db,
            } => write!(
                f,
                "blocked {target_db:.1} dB in High Gain (guard ceiling {ceiling_db:.1} dB; pass --force to override)"
            ),
            Self::UntestedFirmware(fw) => write!(
                f,
                "firmware {fw} is untested for writes (UNKNOWN-FW-READONLY-001; pass --allow-untested-fw)"
            ),
            Self::ReadonlyPreset(idx) => {
                write!(f, "preset slot {idx} is factory read-only")
            }
            Self::OtaCollisionGuard { game_id, level } => {
                write!(
                    f,
                    "blocked FPS game select (NO-OTA-COLLISION-001): game_id={game_id}, level={level} (max 5)"
                )
            }
        }
    }
}

impl std::error::Error for SafetyError {}

pub fn build_packet(cmd: Cmd, payload: &[u8]) -> Result<[u8; WIRE_LEN], ProtoError> {
    if payload.len() > PAYLOAD_LEN - 2 {
        return Err(ProtoError::PayloadTooLong(payload.len()));
    }
    let mut wire = [0u8; WIRE_LEN];
    wire[0] = REPORT_ID;
    wire[1] = SYNC_BYTE;
    wire[2] = cmd as u8;
    let end = 3 + payload.len();
    wire[3..end].copy_from_slice(payload);
    Ok(wire)
}

pub fn parse_reply(cmd: Cmd, wire: &[u8; WIRE_LEN]) -> Result<&[u8], ProtoError> {
    let expected = [REPORT_ID, SYNC_BYTE, cmd as u8];
    let got = [wire[0], wire[1], wire[2]];
    if got != expected {
        return Err(ProtoError::InvalidHeader {
            cmd: cmd as u8,
            got,
        });
    }
    Ok(&wire[3..])
}

pub fn encode_eq_band(preset: u8, band: &EqBand) -> [u8; 19] {
    let mut out = [0u8; 19];
    out[0] = preset;
    out[1] = band.index;
    out[2] = band.filter_type as u8;
    out[3..7].copy_from_slice(&(band.freq_hz as f32).to_le_bytes());
    out[7..11].copy_from_slice(&(band.q as f32).to_le_bytes());
    out[11..15].copy_from_slice(&(band.bandwidth as f32).to_le_bytes());
    out[15..19].copy_from_slice(&(band.gain_db as f32).to_le_bytes());
    out
}

pub fn decode_eq_band(band_idx: u8, data: &[u8]) -> Result<EqBand, ProtoError> {
    if data.len() < 19 {
        return Err(ProtoError::ShortReply {
            cmd: Cmd::GetEqParams as u8,
            got: data.len(),
            need: 19,
        });
    }
    let ftype = match data[2] {
        0 => FilterType::Off,
        2 => FilterType::Peak,
        other => return Err(ProtoError::InvalidFilterType(other)),
    };
    let freq = f64::from(f32::from_le_bytes([data[3], data[4], data[5], data[6]]));
    let q = f64::from(f32::from_le_bytes([data[7], data[8], data[9], data[10]]));
    let bw = f64::from(f32::from_le_bytes([data[11], data[12], data[13], data[14]]));
    let gain = f64::from(f32::from_le_bytes([data[15], data[16], data[17], data[18]]));
    Ok(EqBand {
        index: band_idx,
        filter_type: ftype,
        freq_hz: freq,
        q,
        bandwidth: bw,
        gain_db: gain,
    })
}

pub fn validate_eq_band_finite(band: &EqBand) -> Result<(), ProtoError> {
    if !band.freq_hz.is_finite() || !(0.0..=48_000.0).contains(&band.freq_hz) {
        return Err(ProtoError::InvalidEqBand(format!(
            "band {} freq {} Hz out of range",
            band.index, band.freq_hz
        )));
    }
    if !band.q.is_finite() || !(0.0..=100.0).contains(&band.q) {
        return Err(ProtoError::InvalidEqBand(format!(
            "band {} Q {} out of range",
            band.index, band.q
        )));
    }
    if !band.bandwidth.is_finite() || !(0.0..=100.0).contains(&band.bandwidth) {
        return Err(ProtoError::InvalidEqBand(format!(
            "band {} bandwidth {} out of range",
            band.index, band.bandwidth
        )));
    }
    if !band.gain_db.is_finite() || !(-24.0..=24.0).contains(&band.gain_db) {
        return Err(ProtoError::InvalidEqBand(format!(
            "band {} gain {} dB out of range",
            band.index, band.gain_db
        )));
    }
    Ok(())
}

pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &[u8] {
    let end = s
        .char_indices()
        .map(|(i, c)| i + c.len_utf8())
        .take_while(|&n| n <= max_bytes)
        .last()
        .unwrap_or(0);
    &s.as_bytes()[..end]
}

pub fn encode_preset_header(
    preset: u8,
    preamp_db: i32,
    name: &str,
) -> Result<[u8; 21], ProtoError> {
    if !(-50..=0).contains(&preamp_db) {
        return Err(ProtoError::InvalidPreamp(preamp_db));
    }
    let mut out = [0u8; 21];
    out[0] = preset;
    out[1..5].copy_from_slice(&preamp_db.to_le_bytes());
    let truncated = truncate_utf8_bytes(name.trim(), MAX_PRESET_NAME_BYTES);
    out[5..5 + truncated.len()].copy_from_slice(truncated);
    Ok(out)
}

pub fn decode_cstr(raw: &[u8]) -> String {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).trim().to_string()
}

pub fn parse_uac_mode_list(data: &[u8]) -> Result<Vec<UacMode>, ProtoError> {
    if data.is_empty() {
        return Err(ProtoError::ShortReply {
            cmd: Cmd::GetUacModeInfo as u8,
            got: 0,
            need: 1,
        });
    }
    let count = usize::from(data[0]).min(4);
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let start = 1 + idx * 8;
        let Some(slice) = data.get(start..start + 8) else {
            break;
        };
        let name = decode_cstr(slice);
        if !name.is_empty() {
            out.push(UacMode {
                index: idx as u8,
                name,
            });
        }
    }
    Ok(out)
}

pub fn is_known_c3_usb_id(vid: u16, pid: u16) -> bool {
    KNOWN_VENDOR_IDS.contains(&vid) && KNOWN_PRODUCT_IDS.contains(&pid)
}

/// Checks if a raw HID report descriptor declares Vendor Usage Page `0xFF83` (`06 83 FF`).
pub fn has_vendor_usage_page_ff83(report_descriptor: &[u8]) -> bool {
    report_descriptor
        .windows(3)
        .any(|w| w == [0x06, 0x83, 0xFF])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_atten_rejects_out_of_range_and_encodes_safely() {
        assert_eq!(
            VolumeAtten::from_half_db_raw(0x00).unwrap().to_wire_byte(),
            0x00
        );
        assert_eq!(
            VolumeAtten::from_half_db_raw(0xAA).unwrap().to_wire_byte(),
            0xAA
        );
        assert_eq!(
            VolumeAtten::from_half_db_raw(0xFF).unwrap(),
            VolumeAtten::Mute
        );
        assert!(VolumeAtten::from_half_db_raw(0xAB).is_err());
        assert!(VolumeAtten::from_half_db_raw(0xFE).is_err());
        assert_eq!(VolumeAtten::from_db(-25.0).unwrap().to_wire_byte(), 50);
        assert!(VolumeAtten::from_db(0.5).is_err());
        assert!(VolumeAtten::from_db(-85.5).is_err());
        assert!(VolumeAtten::from_db(f64::NAN).is_err());
    }

    #[test]
    fn volume_jump_guard_blocks_dangerous_increases() {
        let low_start = VolumeAtten::HalfDb(40);
        assert!(
            low_start
                .check_jump_guard(VolumeAtten::HalfDb(30), GainMode::Low, false)
                .is_ok()
        );
        assert!(matches!(
            low_start.check_jump_guard(VolumeAtten::HalfDb(29), GainMode::Low, false),
            Err(SafetyError::StepTooLarge { .. })
        ));
        assert!(
            low_start
                .check_jump_guard(VolumeAtten::HalfDb(29), GainMode::Low, true)
                .is_ok()
        );
        assert!(matches!(
            VolumeAtten::HalfDb(0x22).check_jump_guard(
                VolumeAtten::HalfDb(0x1F),
                GainMode::High,
                false
            ),
            Err(SafetyError::HighGainCeiling { .. })
        ));
        assert!(
            VolumeAtten::HalfDb(0x08)
                .check_jump_guard(VolumeAtten::Mute, GainMode::High, false)
                .is_ok()
        );
    }

    #[test]
    fn volume_step_louder_and_quieter_transitions() {
        assert_eq!(VolumeAtten::Mute.step_louder(1), VolumeAtten::HalfDb(0xAA));
        assert_eq!(VolumeAtten::Mute.step_louder(-2), VolumeAtten::Mute);
        assert_eq!(VolumeAtten::HalfDb(0xAA).step_louder(-1), VolumeAtten::Mute);
        assert_eq!(
            VolumeAtten::HalfDb(2).step_louder(5),
            VolumeAtten::HalfDb(0)
        );
    }

    #[test]
    fn firmware_bcd_and_certification() {
        let fw = FirmwareVersion::from_wire(&[0x01, 0x03, 0x0A]).unwrap();
        assert_eq!(fw.to_string(), "1.3.10");
        assert!(fw.is_write_certified());
        let fw16 = FirmwareVersion::from_wire(&[0x01, 0x06, 0x01]).unwrap();
        assert_eq!(fw16.to_string(), "1.6.1");
        assert!(fw16.is_write_certified());
        assert!(fw16.supports_fps_bank_v15());
        assert!(fw16.supports_uac1_24bit());
        assert!(!fw.supports_uac1_24bit()); // 1.3.10 < 1.3.13
        assert!(
            !(FirmwareVersion {
                major: 1,
                minor: 3,
                patch: 12,
            })
            .supports_uac1_24bit()
        );
        assert!(
            (FirmwareVersion {
                major: 1,
                minor: 3,
                patch: 13,
            })
            .supports_uac1_24bit()
        );
        assert!(
            !(FirmwareVersion {
                major: 1,
                minor: 2,
                patch: 99,
            })
            .supports_uac1_24bit()
        );
        let fw2 = FirmwareVersion::from_wire(&[0x02, 0x00, 0x00]).unwrap();
        assert!(!fw2.is_write_certified());
        assert!(fw2.supports_uac1_24bit());
        assert!(FirmwareVersion::from_wire(&[0x01, 0x03]).is_err());
        assert_eq!(preset_display_name("暗区突围"), "Arena Breakout");
        assert_eq!(preset_display_name("战地6"), "Battlefield 6");
        assert_eq!(preset_display_name("user 1"), "Custom 1");
        assert!(validate_fps_game_select_guard(0x152A, 0x8977, fw16, 2, 5).is_ok());
        assert!(validate_fps_game_select_guard(0x152A, 0x8977, fw16, 6, 1).is_err());
    }

    #[test]
    fn packet_framing_and_reply_validation() {
        let pkt = build_packet(Cmd::SetVolume, &[0x32]).unwrap();
        assert_eq!(pkt.len(), WIRE_LEN);
        assert_eq!(&pkt[0..4], &[0x01, 0x77, 147, 0x32]);
        assert!(parse_reply(Cmd::SetVolume, &pkt).is_ok());
        assert!(parse_reply(Cmd::GetVolume, &pkt).is_err());
        assert!(build_packet(Cmd::GetVolume, &[0u8; PAYLOAD_LEN - 1]).is_err());
        let nr = build_packet(Cmd::SetNsProcess, &[1]).unwrap();
        assert_eq!(&nr[0..4], &[0x01, 0x77, 193, 1]);
        assert!(parse_reply(Cmd::SetNsProcess, &nr).is_ok());
        assert_eq!(Cmd::GetNsProcess as u8, 194);
    }

    #[test]
    fn eq_band_and_uac_list_roundtrip() {
        let b = EqBand {
            index: 3,
            filter_type: FilterType::Peak,
            freq_hz: 1000.0,
            q: 1.5,
            bandwidth: 1.0,
            gain_db: -3.5,
        };
        let enc = encode_eq_band(7, &b);
        let dec = decode_eq_band(3, &enc).unwrap();
        assert_eq!(dec.index, 3);
        assert_eq!(dec.filter_type, FilterType::Peak);
        assert!((dec.freq_hz - 1000.0).abs() < 1e-3);
        assert!((dec.gain_db - (-3.5)).abs() < 1e-3);

        let uac_raw = b"\x02UAC2.0\x00\x00UAC1.0\x00\x00";
        let modes = parse_uac_mode_list(uac_raw).unwrap();
        assert_eq!(modes.len(), 2);
        assert_eq!(modes[0].name, "UAC2.0");
        assert_eq!(modes[0].display_name(), "UAC 2.0");
        assert!(modes[1].is_uac1());
        assert_eq!(modes[1].display_name(), "UAC 1.0");
        assert_eq!(format_uac_label("UAC 2.0"), "UAC 2.0");
        assert_eq!(format_uac_label("UAC 1.0"), "UAC 1.0");
        assert_eq!(format_uac_label("UAC3.0"), "UAC3.0");
        let empty_uac1 = UacMode {
            index: 1,
            name: String::new(),
        };
        assert_eq!(empty_uac1.display_name(), "UAC 1.0");
        let empty_uac2 = UacMode {
            index: 0,
            name: "   ".into(),
        };
        assert_eq!(empty_uac2.display_name(), "UAC 2.0");
    }

    #[test]
    fn report_descriptor_detects_ff83_and_rejects_near_miss() {
        let live_prefix = [0x06, 0x83, 0xFF, 0x09, 0x01, 0xA1, 0x01];
        assert!(has_vendor_usage_page_ff83(&live_prefix));
        assert!(!has_vendor_usage_page_ff83(&[0x06, 0x82, 0xFF, 0x09]));
        assert!(is_known_c3_usb_id(0x152A, 0x8977));
        assert!(!is_known_c3_usb_id(0x1532, 0x0292));
    }

    #[test]
    fn truncate_utf8_and_validate_eq_band_enforce_bounds() {
        // 15 ASCII bytes + 2-byte 'é' (17B) must truncate cleanly to 15B, not split UTF-8.
        let hdr = encode_preset_header(7, -3, "abcdefghijklmnoé").unwrap();
        assert_eq!(&hdr[5..20], b"abcdefghijklmno");
        assert_eq!(hdr[20], 0);
        assert_eq!(truncate_utf8_bytes("abcd", 16), b"abcd");
        assert_eq!(truncate_utf8_bytes("abcd", 4), b"abcd");
        assert_eq!(truncate_utf8_bytes("ąęćżźńółś", 5), "ąę".as_bytes());
        assert_eq!(truncate_utf8_bytes("", 4), b"");

        let good = EqBand {
            index: 0,
            filter_type: FilterType::Peak,
            freq_hz: 1000.0,
            q: 1.0,
            bandwidth: 1.0,
            gain_db: -2.0,
        };
        assert!(validate_eq_band_finite(&good).is_ok());
        assert!(
            validate_eq_band_finite(&EqBand {
                freq_hz: 0.0,
                ..good.clone()
            })
            .is_ok()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                freq_hz: 48_000.0,
                ..good.clone()
            })
            .is_ok()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                freq_hz: -0.1,
                ..good.clone()
            })
            .is_err()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                freq_hz: f64::NAN,
                ..good.clone()
            })
            .is_err()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                freq_hz: 48_001.0,
                ..good.clone()
            })
            .is_err()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                q: 0.0,
                ..good.clone()
            })
            .is_ok()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                q: 100.0,
                ..good.clone()
            })
            .is_ok()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                q: -0.1,
                ..good.clone()
            })
            .is_err()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                q: 100.1,
                ..good.clone()
            })
            .is_err()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                bandwidth: 0.0,
                ..good.clone()
            })
            .is_ok()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                bandwidth: 100.0,
                ..good.clone()
            })
            .is_ok()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                bandwidth: -0.1,
                ..good.clone()
            })
            .is_err()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                bandwidth: f64::INFINITY,
                ..good.clone()
            })
            .is_err()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                bandwidth: 100.1,
                ..good.clone()
            })
            .is_err()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                gain_db: -24.0,
                ..good.clone()
            })
            .is_ok()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                gain_db: 24.0,
                ..good.clone()
            })
            .is_ok()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                gain_db: -24.1,
                ..good.clone()
            })
            .is_err()
        );
        assert!(
            validate_eq_band_finite(&EqBand {
                gain_db: 24.5,
                ..good
            })
            .is_err()
        );

        assert!(
            ProtoError::InvalidBandCount { got: 9, max: 8 }
                .to_string()
                .contains("9")
        );
        assert!(
            ProtoError::InvalidEqBand("bad".into())
                .to_string()
                .contains("bad")
        );
    }

    #[test]
    fn fw162_enums_layouts_and_error_formatting() {
        let fw14 = FirmwareVersion {
            major: 1,
            minor: 4,
            patch: 7,
        };
        let fw15 = FirmwareVersion {
            major: 1,
            minor: 5,
            patch: 13,
        };
        let fw16 = FirmwareVersion {
            major: 1,
            minor: 6,
            patch: 2,
        };
        assert!(!fw14.supports_game_config_v16());
        assert!(!fw15.supports_game_config_v16());
        assert!(fw16.supports_game_config_v16());

        assert_eq!(max_drc_level(fw14), None);
        assert_eq!(max_drc_level(fw15), Some(1));
        assert_eq!(max_drc_level(fw16), Some(4));

        assert_eq!(fps_eq_layout(fw14), None);
        assert_eq!(
            fps_eq_layout(fw15),
            Some(FpsEqLayout {
                total_count: 25,
                custom_count: 10,
                predefined_start: 10,
            })
        );
        assert_eq!(
            fps_eq_layout(fw16),
            Some(FpsEqLayout {
                total_count: 35,
                custom_count: 20,
                predefined_start: 20,
            })
        );

        assert_eq!(InputSource::from_wire(0).unwrap().label(), "usb");
        assert_eq!(InputSource::from_wire(1).unwrap().label(), "opt");
        assert_eq!(InputSource::from_wire(2).unwrap().label(), "coax");
        assert!(matches!(
            InputSource::from_wire(3),
            Err(ProtoError::InvalidInputSource(3))
        ));

        for (b, lbl) in [
            (0, "original"),
            (1, "cartoon"),
            (2, "female"),
            (3, "male"),
            (4, "monster"),
        ] {
            assert_eq!(VoiceMode::from_wire(b).unwrap().label(), lbl);
        }
        assert!(matches!(
            VoiceMode::from_wire(5),
            Err(ProtoError::InvalidVoiceMode(5))
        ));

        let m = FpsModuleEnable::from_wire(&[1, 0, 1]).unwrap();
        assert_eq!(m.to_wire(), [1, 0, 1]);
        assert_eq!(FpsModuleEnable::all_off().to_wire(), [0, 0, 0]);
        assert!(matches!(
            FpsModuleEnable::from_wire(&[1, 0]),
            Err(ProtoError::ShortReply {
                got: 2,
                need: 3,
                ..
            })
        ));

        assert_eq!(FpsEqFilterType::from_wire(0).unwrap().label(), "PK");
        assert_eq!(FpsEqFilterType::from_wire(1).unwrap().label(), "LS");
        assert_eq!(FpsEqFilterType::from_wire(2).unwrap().label(), "HS");
        assert_eq!(FpsEqFilterType::from_wire(3).unwrap().label(), "T3");
        assert_eq!(FpsEqFilterType::from_wire(6).unwrap().label(), "T6");
        assert!(matches!(
            FpsEqFilterType::from_wire(7),
            Err(ProtoError::InvalidFpsFilterType(7))
        ));

        assert_eq!(preset_display_name("COD使命召唤"), "Call of Duty");
        assert_eq!(preset_display_name("3A 游戏通用"), "3A Game General");
        for e in [
            ProtoError::InvalidInputSource(3),
            ProtoError::InvalidVoiceMode(5),
            ProtoError::InvalidDrcMode { level: 5, max: 4 },
            ProtoError::InvalidFpsFilterType(7),
            ProtoError::InvalidFpsEqSlot { slot: 35, max: 35 },
            ProtoError::InvalidFpsEqBand("NaN".into()),
            ProtoError::EchoMismatch {
                cmd: 186,
                expected: 1,
                got: 2,
            },
        ] {
            assert!(!e.to_string().is_empty());
        }
    }
}
