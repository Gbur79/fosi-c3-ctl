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
    SetInputSource = 176,
    /// Live-verified on FW 1.6.2 (2026-12-23): hardware MIC mute switch (NOT output mute;
    /// actual headphone/output mute is `VolumeAtten::Mute` `0xFF` on `SetVolume` 147).
    SetMuteSwitch = 177,
    GetMuteSwitch = 178,
    SetListenSwitch = 179,
    GetListenSwitch = 180,
    SetFpsModuleEnable = 181,
    GetFpsModuleEnable = 182,
    SetFpsEqMode = 183,
    GetFpsEqMode = 184,
    SetFpsEqBand = 185,
    GetFpsEqBand = 186,
    SetFpsEqModeName = 187,
    GetFpsEqModeName = 188,
    SetFpsDrcMode = 189,
    GetFpsDrcMode = 190,
    SetNsProcess = 193,
    GetNsProcess = 194,
    SetNsVoiceMode = 195,
    GetNsVoiceMode = 196,
    SetFpsPreGain = 198,
    GetFpsPreGain = 199,
    SetGameConfig = 200,
    GetGameConfig = 201,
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

    /// Returns `Err(SafetyError)` if switching from `self` to `target` violates the ear-safety jump guard.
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
        let cur_raw = match self {
            Self::HalfDb(r) => r,
            Self::Mute => MAX_ATTEN_RAW,
        };
        let delta = cur_raw.saturating_sub(target_raw);
        if delta > MAX_SAFE_STEP_UP_HALF_DB {
            return Err(SafetyError::StepTooLarge {
                delta_db: f64::from(delta) * 0.5,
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
                let next = i16::from(raw).saturating_sub(delta_half_db);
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
pub const FPS_EQ_NAME_BYTES: usize = 16;
pub const FPS_PRE_GAIN_MIN_DB: f32 = -24.0;
pub const FPS_PRE_GAIN_MAX_DB: f32 = 24.0;
pub const FPS_FREQ_MIN_HZ: f32 = 10.0;
pub const FPS_FREQ_MAX_HZ: f32 = 24_000.0;
pub const FPS_Q_MIN: f32 = 0.1;
pub const FPS_Q_MAX: f32 = 20.0;
pub const FPS_GAIN_MIN_DB: f32 = -24.0;
pub const FPS_GAIN_MAX_DB: f32 = 24.0;
pub const GAME_CONFIG_COUNT: u8 = 20;
pub const GAME_CONFIG_TAG_BYTES: usize = 20;
pub const GAME_CONFIG_DESC_BYTES: usize = 30;
pub const GAME_CONFIG_WIRE_LEN: usize = 57;

/// Custom Game Config entry (`SET_GAME_CONFIG` 200 / `GET_GAME_CONFIG` 201, FW `>= 1.6.0`).
/// Live-verified on FW 1.6.2 (`152b:21c1`):
/// `d[0]=slot`, `d[1]=game_mode_raw` (0/1 observed), `d[2]=reserved` (preserved verbatim),
/// `d[3]=fps_en`, `d[4]=drc_en`, `d[5]=drc_level` (`0..=4`), `d[6]=eq_en`,
/// `d[7..27]=tag[20]`, `d[27..57]=desc[30]`.
/// Read-only probe 2026-12-23 (`hid-probe.py get 201`): slots 0x00/0x10 had `d[1..=3]=01 00 01`,
/// slots 0x0f/0x13 had `00 00 00`; `d[2]` semantics remain unverified without a live write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameConfig {
    pub slot: u8,
    pub game_mode_raw: u8,
    pub reserved: u8,
    pub fps_en: bool,
    pub drc_en: bool,
    pub drc_level: u8,
    pub eq_en: bool,
    pub tag: String,
    pub desc: String,
}

impl GameConfig {
    pub fn from_wire(d: &[u8], expected_slot: u8) -> Result<Self, ProtoError> {
        if d.len() < GAME_CONFIG_WIRE_LEN {
            return Err(ProtoError::ShortReply {
                cmd: Cmd::GetGameConfig as u8,
                got: d.len(),
                need: GAME_CONFIG_WIRE_LEN,
            });
        }
        if d[0] != expected_slot {
            return Err(ProtoError::EchoMismatch {
                cmd: Cmd::GetGameConfig as u8,
                expected: expected_slot,
                got: d[0],
            });
        }
        Ok(Self {
            slot: d[0],
            game_mode_raw: d[1],
            reserved: d[2],
            fps_en: d[3] != 0,
            drc_en: d[4] != 0,
            drc_level: d[5],
            eq_en: d[6] != 0,
            tag: decode_cstr(&d[7..7 + GAME_CONFIG_TAG_BYTES]),
            desc: decode_cstr(&d[27..27 + GAME_CONFIG_DESC_BYTES]),
        })
    }

    pub fn to_wire(&self) -> Result<[u8; GAME_CONFIG_WIRE_LEN], ProtoError> {
        if self.slot >= GAME_CONFIG_COUNT {
            return Err(ProtoError::InvalidGameConfigSlot {
                slot: self.slot,
                max: GAME_CONFIG_COUNT,
            });
        }
        let mut out = [0u8; GAME_CONFIG_WIRE_LEN];
        out[0] = self.slot;
        out[1] = self.game_mode_raw;
        out[2] = self.reserved;
        out[3] = u8::from(self.fps_en);
        out[4] = u8::from(self.drc_en);
        out[5] = self.drc_level;
        out[6] = u8::from(self.eq_en);
        let tag_b = truncate_utf8_bytes(&self.tag, GAME_CONFIG_TAG_BYTES);
        out[7..7 + tag_b.len()].copy_from_slice(tag_b);
        let desc_b = truncate_utf8_bytes(&self.desc, GAME_CONFIG_DESC_BYTES);
        out[27..27 + desc_b.len()].copy_from_slice(desc_b);
        Ok(out)
    }

    pub fn is_empty(&self) -> bool {
        self.game_mode_raw == 0
            && self.reserved == 0
            && !self.fps_en
            && !self.drc_en
            && self.drc_level == 0
            && !self.eq_en
            && self.tag.is_empty()
            && self.desc.is_empty()
    }
}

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

    pub const fn next(self) -> Self {
        match self {
            Self::Original => Self::Cartoon,
            Self::Cartoon => Self::Female,
            Self::Female => Self::Male,
            Self::Male => Self::Monster,
            Self::Monster => Self::Original,
        }
    }
}

/// Human-readable label for Blast Suppression DRC (`FW 181` enable + `FW 189` level `0..=4`).
pub fn format_drc_label(enabled: bool, level: u8) -> &'static str {
    if !enabled {
        return "OFF";
    }
    match level {
        0 => "20% (0)",
        1 => "40% (1)",
        2 => "60% (2)",
        3 => "80% (3)",
        _ => "100% (4)",
    }
}

/// Advances Blast Suppression DRC one step (`OFF -> 0 -> ... -> max -> OFF`).
pub fn next_drc_step(enabled: bool, level: u8, max_level: u8) -> (bool, u8) {
    if !enabled {
        (true, 0)
    } else if level < max_level {
        (true, level + 1)
    } else {
        (false, 0)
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

    pub fn to_wire(self) -> u8 {
        match self {
            Self::Peaking => 0,
            Self::LowShelf => 1,
            Self::HighShelf => 2,
            Self::Other(b) => b,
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

pub fn validate_fps_pre_gain(db: f32) -> Result<(), ProtoError> {
    if !db.is_finite() || !(FPS_PRE_GAIN_MIN_DB..=FPS_PRE_GAIN_MAX_DB).contains(&db) {
        return Err(ProtoError::InvalidFpsEqBand(format!(
            "pre-gain {db} out of range ({FPS_PRE_GAIN_MIN_DB}..={FPS_PRE_GAIN_MAX_DB} dB)"
        )));
    }
    Ok(())
}

pub fn validate_fps_eq_band(band: &FpsEqBand) -> Result<(), ProtoError> {
    if usize::from(band.band) >= FPS_EQ_BANDS {
        return Err(ProtoError::InvalidFpsEqBand(format!(
            "band {} out of range (max {})",
            band.band,
            FPS_EQ_BANDS - 1
        )));
    }
    if let FpsEqFilterType::Other(b) = band.filter_type
        && !(3..=6).contains(&b)
    {
        return Err(ProtoError::InvalidFpsFilterType(b));
    }
    if !band.freq_hz.is_finite() || !(FPS_FREQ_MIN_HZ..=FPS_FREQ_MAX_HZ).contains(&band.freq_hz) {
        return Err(ProtoError::InvalidFpsEqBand(format!(
            "freq_hz {} out of range ({FPS_FREQ_MIN_HZ}..={FPS_FREQ_MAX_HZ})",
            band.freq_hz
        )));
    }
    if !band.q.is_finite() || !(FPS_Q_MIN..=FPS_Q_MAX).contains(&band.q) {
        return Err(ProtoError::InvalidFpsEqBand(format!(
            "q {} out of range ({FPS_Q_MIN}..={FPS_Q_MAX})",
            band.q
        )));
    }
    if !band.gain_db.is_finite() || !(FPS_GAIN_MIN_DB..=FPS_GAIN_MAX_DB).contains(&band.gain_db) {
        return Err(ProtoError::InvalidFpsEqBand(format!(
            "gain_db {} out of range ({FPS_GAIN_MIN_DB}..={FPS_GAIN_MAX_DB})",
            band.gain_db
        )));
    }
    Ok(())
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
    InvalidGameConfigSlot { slot: u8, max: u8 },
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
            Self::InvalidGameConfigSlot { slot, max } => {
                write!(f, "invalid game config slot {slot} (valid 0..{max})")
            }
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
    if !freq.is_finite() || !q.is_finite() || !bw.is_finite() || !gain.is_finite() {
        return Err(ProtoError::InvalidEqBand(format!(
            "non-finite band {band_idx} params: fc={freq}, q={q}, bw={bw}, gain={gain}"
        )));
    }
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
    if usize::from(band.index) >= EQ_BANDS {
        return Err(ProtoError::InvalidEqBand(format!(
            "band index {} out of range (max {})",
            band.index,
            EQ_BANDS - 1
        )));
    }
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
        assert_eq!(
            VolumeAtten::from_half_db_raw(0xAB),
            Err(ProtoError::InvalidVolumeRaw(0xAB))
        );
        assert_eq!(
            VolumeAtten::from_half_db_raw(0xFE),
            Err(ProtoError::InvalidVolumeRaw(0xFE))
        );
        assert_eq!(VolumeAtten::from_db(-25.0).unwrap().to_wire_byte(), 50);
        assert!(matches!(
            VolumeAtten::from_db(0.5),
            Err(ProtoError::InvalidVolumeDb(v)) if v.to_bits() == 0.5_f64.to_bits()
        ));
        assert!(matches!(
            VolumeAtten::from_db(-85.5),
            Err(ProtoError::InvalidVolumeDb(v)) if v.to_bits() == (-85.5_f64).to_bits()
        ));
        assert!(matches!(
            VolumeAtten::from_db(f64::NAN),
            Err(ProtoError::InvalidVolumeDb(v)) if v.is_nan()
        ));
        assert!(matches!(
            VolumeAtten::from_db(f64::INFINITY),
            Err(ProtoError::InvalidVolumeDb(v)) if v.is_infinite()
        ));
        assert!(matches!(
            VolumeAtten::from_db(f64::NEG_INFINITY),
            Err(ProtoError::InvalidVolumeDb(v)) if v.is_infinite()
        ));
    }

    #[test]
    fn volume_jump_guard_blocks_dangerous_increases() {
        let low_start = VolumeAtten::HalfDb(40);
        assert!(
            low_start
                .check_jump_guard(VolumeAtten::HalfDb(30), GainMode::Low, false)
                .is_ok()
        );
        assert_eq!(
            low_start.check_jump_guard(VolumeAtten::HalfDb(29), GainMode::Low, false),
            Err(SafetyError::StepTooLarge {
                delta_db: 5.5,
                max_db: 5.0,
            })
        );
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
        assert!(
            VolumeAtten::Mute
                .check_jump_guard(VolumeAtten::Mute, GainMode::Low, false)
                .is_ok()
        );
        assert!(
            VolumeAtten::Mute
                .check_jump_guard(VolumeAtten::HalfDb(0xAA), GainMode::Low, false)
                .is_ok()
        );
        assert!(
            VolumeAtten::Mute
                .check_jump_guard(VolumeAtten::HalfDb(0xA0), GainMode::Low, false)
                .is_ok()
        );
        assert_eq!(
            VolumeAtten::Mute.check_jump_guard(VolumeAtten::HalfDb(0x9F), GainMode::Low, false),
            Err(SafetyError::StepTooLarge {
                delta_db: 5.5,
                max_db: 5.0,
            })
        );
        assert_eq!(
            VolumeAtten::Mute.check_jump_guard(VolumeAtten::HalfDb(0x00), GainMode::Low, false),
            Err(SafetyError::StepTooLarge {
                delta_db: 85.0,
                max_db: 5.0,
            })
        );
        assert!(
            VolumeAtten::Mute
                .check_jump_guard(VolumeAtten::HalfDb(0x00), GainMode::Low, true)
                .is_ok()
        );
    }

    #[test]
    fn volume_step_louder_and_quieter_transitions() {
        assert_eq!(VolumeAtten::Mute.step_louder(1), VolumeAtten::HalfDb(0xAA));
        assert_eq!(VolumeAtten::Mute.step_louder(0), VolumeAtten::Mute);
        assert_eq!(VolumeAtten::Mute.step_louder(-2), VolumeAtten::Mute);
        assert_eq!(VolumeAtten::Mute.step_louder(i16::MIN), VolumeAtten::Mute);
        assert_eq!(
            VolumeAtten::Mute.step_louder(i16::MAX),
            VolumeAtten::HalfDb(0)
        );
        assert_eq!(VolumeAtten::HalfDb(0xAA).step_louder(-1), VolumeAtten::Mute);
        assert_eq!(
            VolumeAtten::HalfDb(50).step_louder(i16::MIN),
            VolumeAtten::Mute
        );
        assert_eq!(
            VolumeAtten::HalfDb(50).step_louder(i16::MAX),
            VolumeAtten::HalfDb(0)
        );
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
        assert_eq!(
            FirmwareVersion::from_wire(&[0x01, 0x03]),
            Err(ProtoError::ShortReply {
                cmd: Cmd::GetFirmwareVersion as u8,
                got: 2,
                need: 3,
            })
        );
        assert_eq!(preset_display_name("暗区突围"), "Arena Breakout");
        assert_eq!(preset_display_name("战地6"), "Battlefield 6");
        assert_eq!(preset_display_name("user 1"), "Custom 1");
        assert_eq!(
            validate_fps_game_select_guard(0x152A, 0x8977, fw16, 2, 5),
            Ok([2, 5])
        );
        assert_eq!(
            validate_fps_game_select_guard(0x152A, 0x8977, fw16, 6, 1),
            Err(SafetyError::OtaCollisionGuard {
                game_id: 6,
                level: 1,
            })
        );
        assert_eq!(
            validate_fps_game_select_guard(0x152A, 0x8977, fw16, 1, 6),
            Err(SafetyError::OtaCollisionGuard {
                game_id: 1,
                level: 6,
            })
        );
        assert_eq!(
            validate_fps_game_select_guard(0x1532, 0x0292, fw16, 1, 1),
            Err(SafetyError::UntestedFirmware(fw16))
        );
        assert_eq!(
            validate_fps_game_select_guard(0x152A, 0x8977, fw, 1, 1),
            Err(SafetyError::UntestedFirmware(fw))
        );
    }

    #[test]
    fn packet_framing_and_reply_validation() {
        let pkt = build_packet(Cmd::SetVolume, &[0x32]).unwrap();
        assert_eq!(pkt.len(), WIRE_LEN);
        assert_eq!(&pkt[0..4], &[0x01, 0x77, 147, 0x32]);
        assert!(parse_reply(Cmd::SetVolume, &pkt).is_ok());
        assert_eq!(
            parse_reply(Cmd::GetVolume, &pkt),
            Err(ProtoError::InvalidHeader {
                cmd: Cmd::GetVolume as u8,
                got: [0x01, 0x77, 147],
            })
        );
        assert!(build_packet(Cmd::GetVolume, &[0u8; PAYLOAD_LEN - 2]).is_ok());
        assert_eq!(
            build_packet(Cmd::GetVolume, &[0u8; PAYLOAD_LEN - 1]),
            Err(ProtoError::PayloadTooLong(PAYLOAD_LEN - 1))
        );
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

        assert_eq!(
            decode_eq_band(3, &enc[..18]),
            Err(ProtoError::ShortReply {
                cmd: Cmd::GetEqParams as u8,
                got: 18,
                need: 19,
            })
        );
        let mut bad_ft = enc;
        bad_ft[2] = 1;
        assert_eq!(
            decode_eq_band(3, &bad_ft),
            Err(ProtoError::InvalidFilterType(1))
        );
        for (offset, bad_val) in [
            (3usize, f32::NAN),
            (7, f32::INFINITY),
            (11, f32::NEG_INFINITY),
            (15, f32::NAN),
        ] {
            let mut raw = enc;
            raw[offset..offset + 4].copy_from_slice(&bad_val.to_le_bytes());
            assert!(
                matches!(decode_eq_band(3, &raw), Err(ProtoError::InvalidEqBand(_))),
                "offset={offset} bad_val={bad_val}"
            );
        }

        let uac_raw = b"\x02UAC2.0\x00\x00UAC1.0\x00\x00";
        let modes = parse_uac_mode_list(uac_raw).unwrap();
        assert_eq!(modes.len(), 2);
        assert_eq!(modes[0].name, "UAC2.0");
        assert_eq!(modes[0].display_name(), "UAC 2.0");
        assert!(modes[1].is_uac1());
        assert_eq!(modes[1].display_name(), "UAC 1.0");
        assert_eq!(
            parse_uac_mode_list(&[]),
            Err(ProtoError::ShortReply {
                cmd: Cmd::GetUacModeInfo as u8,
                got: 0,
                need: 1,
            })
        );
        let mut capped_raw = vec![6u8];
        for i in 0..6 {
            let mut entry = [0u8; 8];
            let label = format!("M{i}");
            entry[..label.len()].copy_from_slice(label.as_bytes());
            capped_raw.extend_from_slice(&entry);
        }
        let capped = parse_uac_mode_list(&capped_raw).unwrap();
        assert_eq!(capped.len(), 4);
        assert_eq!(capped[3].index, 3);
        let trunc_and_empty = b"\x03\x00\x00\x00\x00\x00\x00\x00\x00UAC1.0\x00\x00short";
        let parsed = parse_uac_mode_list(trunc_and_empty).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].index, 1);
        assert_eq!(parsed[0].name, "UAC1.0");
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
    fn decode_cstr_handles_nul_whitespace_and_invalid_utf8() {
        assert_eq!(decode_cstr(&[]), "");
        assert_eq!(decode_cstr(b"\x00\x00\x00"), "");
        assert_eq!(decode_cstr(b"abc\x00def"), "abc");
        assert_eq!(decode_cstr(b"abcdef"), "abcdef");
        assert_eq!(decode_cstr(b"  hi  \x00ignored"), "hi");
        assert_eq!(decode_cstr(b"ab\xffcd\x00"), "ab\u{FFFD}cd");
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
        assert!(encode_preset_header(7, -50, "min").is_ok());
        assert!(encode_preset_header(7, 0, "max").is_ok());
        assert_eq!(
            encode_preset_header(7, -51, "low"),
            Err(ProtoError::InvalidPreamp(-51))
        );
        assert_eq!(
            encode_preset_header(7, 1, "high"),
            Err(ProtoError::InvalidPreamp(1))
        );
        assert_eq!(truncate_utf8_bytes("abcd", 16), b"abcd");
        assert_eq!(truncate_utf8_bytes("abcd", 4), b"abcd");
        assert_eq!(truncate_utf8_bytes("ąęćżźńółś", 5), "ąę".as_bytes());
        assert_eq!(truncate_utf8_bytes("😀a", 3), b"");
        assert_eq!(truncate_utf8_bytes("😀a", 4), "😀".as_bytes());
        assert_eq!(truncate_utf8_bytes("abcd", 0), b"");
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
                index: (EQ_BANDS - 1) as u8,
                ..good.clone()
            })
            .is_ok()
        );
        assert!(matches!(
            validate_eq_band_finite(&EqBand {
                index: EQ_BANDS as u8,
                ..good.clone()
            }),
            Err(ProtoError::InvalidEqBand(_))
        ));
        assert!(matches!(
            validate_eq_band_finite(&EqBand {
                index: 99,
                ..good.clone()
            }),
            Err(ProtoError::InvalidEqBand(_))
        ));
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
        assert_eq!(VoiceMode::Original.next(), VoiceMode::Cartoon);
        assert_eq!(VoiceMode::Monster.next(), VoiceMode::Original);
        assert_eq!(format_drc_label(false, 3), "OFF");
        assert_eq!(format_drc_label(true, 0), "20% (0)");
        assert_eq!(format_drc_label(true, 1), "40% (1)");
        assert_eq!(format_drc_label(true, 2), "60% (2)");
        assert_eq!(format_drc_label(true, 3), "80% (3)");
        assert_eq!(format_drc_label(true, 4), "100% (4)");
        assert_eq!(next_drc_step(false, 0, 4), (true, 0));
        assert_eq!(next_drc_step(true, 0, 4), (true, 1));
        assert_eq!(next_drc_step(true, 4, 4), (false, 0));
        assert_eq!(next_drc_step(true, 1, 1), (false, 0));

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
            ProtoError::InvalidGameConfigSlot { slot: 20, max: 20 },
            ProtoError::EchoMismatch {
                cmd: 186,
                expected: 1,
                got: 2,
            },
        ] {
            assert!(!e.to_string().is_empty());
        }
    }

    #[test]
    fn game_config_wire_roundtrip_and_fps_validators() {
        let cfg = GameConfig {
            slot: 15,
            game_mode_raw: 1,
            reserved: 7,
            fps_en: true,
            drc_en: true,
            drc_level: 3,
            eq_en: true,
            tag: "Test 1 TAG".into(),
            desc: "Test 1 Description".into(),
        };
        assert!(!cfg.is_empty());
        let wire = cfg.to_wire().unwrap();
        assert_eq!(wire.len(), GAME_CONFIG_WIRE_LEN);
        assert_eq!(&wire[..7], &[15, 1, 7, 1, 1, 3, 1]);
        assert_eq!(GameConfig::from_wire(&wire, 15).unwrap(), cfg);
        assert!(matches!(
            GameConfig::from_wire(&wire[..GAME_CONFIG_WIRE_LEN - 1], 15),
            Err(ProtoError::ShortReply {
                got: 56,
                need: 57,
                ..
            })
        ));
        assert!(matches!(
            GameConfig::from_wire(&wire, 14),
            Err(ProtoError::EchoMismatch {
                expected: 14,
                got: 15,
                ..
            })
        ));
        let empty = GameConfig::from_wire(&[0u8; GAME_CONFIG_WIRE_LEN], 0).unwrap();
        assert!(empty.is_empty());
        for non_empty in [
            GameConfig {
                game_mode_raw: 1,
                ..empty.clone()
            },
            GameConfig {
                reserved: 1,
                ..empty.clone()
            },
            GameConfig {
                fps_en: true,
                ..empty.clone()
            },
            GameConfig {
                drc_en: true,
                ..empty.clone()
            },
            GameConfig {
                drc_level: 1,
                ..empty.clone()
            },
            GameConfig {
                eq_en: true,
                ..empty.clone()
            },
            GameConfig {
                tag: "t".into(),
                ..empty.clone()
            },
            GameConfig {
                desc: "d".into(),
                ..empty
            },
        ] {
            assert!(!non_empty.is_empty());
        }
        assert!(matches!(
            (GameConfig { slot: 20, ..cfg }).to_wire(),
            Err(ProtoError::InvalidGameConfigSlot { slot: 20, max: 20 })
        ));

        assert_eq!(FpsEqFilterType::Peaking.to_wire(), 0);
        assert_eq!(FpsEqFilterType::LowShelf.to_wire(), 1);
        assert_eq!(FpsEqFilterType::HighShelf.to_wire(), 2);
        assert_eq!(FpsEqFilterType::Other(5).to_wire(), 5);

        assert!(validate_fps_pre_gain(-24.0).is_ok());
        assert!(validate_fps_pre_gain(24.0).is_ok());
        assert!(validate_fps_pre_gain(-24.1).is_err());
        assert!(validate_fps_pre_gain(24.1).is_err());
        assert!(validate_fps_pre_gain(f32::NAN).is_err());

        let good_band = FpsEqBand {
            band: 9,
            mode: 0,
            enabled: true,
            filter_type: FpsEqFilterType::Peaking,
            freq_hz: 1000.0,
            q: 1.0,
            gain_db: 0.0,
        };
        assert!(validate_fps_eq_band(&good_band).is_ok());
        assert!(
            validate_fps_eq_band(&FpsEqBand {
                band: 10,
                ..good_band.clone()
            })
            .is_err()
        );
        assert!(
            validate_fps_eq_band(&FpsEqBand {
                filter_type: FpsEqFilterType::Other(7),
                ..good_band.clone()
            })
            .is_err()
        );
        assert!(
            validate_fps_eq_band(&FpsEqBand {
                freq_hz: 9.9,
                ..good_band.clone()
            })
            .is_err()
        );
        assert!(
            validate_fps_eq_band(&FpsEqBand {
                freq_hz: 24_000.1,
                ..good_band.clone()
            })
            .is_err()
        );
        assert!(
            validate_fps_eq_band(&FpsEqBand {
                q: 0.09,
                ..good_band.clone()
            })
            .is_err()
        );
        assert!(
            validate_fps_eq_band(&FpsEqBand {
                q: 20.1,
                ..good_band.clone()
            })
            .is_err()
        );
        assert!(
            validate_fps_eq_band(&FpsEqBand {
                gain_db: -24.1,
                ..good_band.clone()
            })
            .is_err()
        );
        assert!(
            validate_fps_eq_band(&FpsEqBand {
                gain_db: f32::INFINITY,
                ..good_band
            })
            .is_err()
        );
    }
}
