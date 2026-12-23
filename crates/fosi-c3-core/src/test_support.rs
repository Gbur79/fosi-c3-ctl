//! Shared `#[cfg(test)]` protocol & device fixture helpers for `fosi-c3-core`.
//!
//! Set `FOSI_TEST_TRACE=1` when debugging a failing `ScriptedTransport` mock to print
//! outbound `cmd` vs queued reply `cmd` mismatches immediately.

use crate::hid::{DeviceStatus, HidDeviceInfo, HidError, Transport};
use crate::proto::{
    self, Cmd, EqPresetCount, EqPresetMeta, FirmwareVersion, FpsModuleEnable, GainMode, GameMode,
    LedInfo, LedStatus, SampleFormat, UacMode, VoiceMode, VolumeAtten, WIRE_LEN,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

pub(crate) fn mk_reply(cmd: Cmd, payload: &[u8]) -> [u8; WIRE_LEN] {
    let mut wire = [0u8; WIRE_LEN];
    wire[0] = proto::REPORT_ID;
    wire[1] = proto::SYNC_BYTE;
    wire[2] = cmd as u8;
    wire[3..3 + payload.len()].copy_from_slice(payload);
    wire
}

pub(crate) fn mk_uac_payload(uac1: bool) -> Vec<u8> {
    let mut p = vec![u8::from(uac1)];
    let name = if uac1 { b"UAC1.0\0\0" } else { b"UAC2.0\0\0" };
    p.extend_from_slice(name);
    p
}

pub(crate) fn mk_status_replies(
    uac1: bool,
    game_mode: GameMode,
    eq_predef: u8,
    eq_total: u8,
) -> Vec<[u8; WIRE_LEN]> {
    let mut preset = vec![0u8, 0, 0, 0, 0];
    preset.extend_from_slice(b"Flat");
    preset.resize(21, 0);
    vec![
        mk_reply(Cmd::GetFirmwareVersion, &[0x01, 0x06, 0x01]),
        mk_reply(Cmd::GetCurrentUacMode, &mk_uac_payload(uac1)),
        mk_reply(Cmd::GetUacModeInfo, &[2, 0, b'2', 0, 0, 1, b'1', 0, 0]),
        mk_reply(Cmd::GetSampleFormat, &[0x80, 0xBB, 0x00, 0x00, 0x03]),
        mk_reply(Cmd::GetVolume, &[40]),
        mk_reply(Cmd::GetMuteSwitch, &[0]),
        mk_reply(Cmd::GetGainMode, &[0]),
        mk_reply(Cmd::GetGameMode, &[game_mode as u8]),
        mk_reply(Cmd::GetEqEnable, &[0]),
        mk_reply(Cmd::GetEqModeCount, &[eq_total, eq_predef]),
        mk_reply(Cmd::GetEqMode, &preset),
        mk_reply(Cmd::GetLedInfo, &[0, 0, 0, b'L', 0]),
        mk_reply(Cmd::GetLedSwitch, &[0, 1]),
        mk_reply(Cmd::GetLedStatus, &[0, 0, 0, 0, 0]),
    ]
}

pub(crate) fn sample_device_status(
    uac1: bool,
    gain: GainMode,
    eq_on: bool,
    preset_idx: u8,
) -> DeviceStatus {
    DeviceStatus {
        device_path: PathBuf::from("/dev/hidraw9"),
        vendor_id: 0x152b,
        product_id: 0x21c1,
        firmware: FirmwareVersion {
            major: 1,
            minor: 6,
            patch: 2,
        },
        write_certified: true,
        uac_mode: UacMode {
            index: if uac1 { 1 } else { 2 },
            name: if uac1 {
                "UAC1.0".into()
            } else {
                "UAC2.0".into()
            },
        },
        uac_modes_available: vec![],
        sample_format: SampleFormat {
            rate_hz: 48_000,
            format_code: 0,
        },
        volume: VolumeAtten::HalfDb(40),
        muted: false,
        gain,
        game_mode: GameMode::Off,
        eq_enabled: eq_on,
        eq_count: EqPresetCount {
            predefined: 10,
            total: 20,
        },
        active_preset: EqPresetMeta {
            index: preset_idx,
            name: "My Custom Tune".into(),
            preamp_db: -3,
            readonly: false,
        },
        led_info: LedInfo {
            index: 0,
            name: "Main".into(),
        },
        led_enabled: true,
        led_status: LedStatus {
            index: 0,
            mode: 0,
            raw_rgb: [0, 0, 0],
        },
        ns_process: Some(false),
        listen_switch: Some(false),
        ns_voice_mode: Some(VoiceMode::Original),
        fps_module_enable: Some(FpsModuleEnable {
            drc: false,
            fps: false,
            eq: false,
        }),
        fps_drc_mode: Some(0),
    }
}

pub(crate) struct ScriptedTransport {
    pub(crate) info: HidDeviceInfo,
    pub(crate) replies: VecDeque<Result<[u8; WIRE_LEN], HidError>>,
    pub(crate) written: Rc<RefCell<Vec<[u8; WIRE_LEN]>>>,
    pub(crate) fail_write_cmd: Option<(u8, fn() -> HidError)>,
    last_write_cmd: Option<u8>,
}

impl ScriptedTransport {
    pub(crate) fn new(replies: Vec<[u8; WIRE_LEN]>) -> Self {
        Self::new_logged(replies, Rc::new(RefCell::new(Vec::new())))
    }

    pub(crate) fn new_logged(
        replies: Vec<[u8; WIRE_LEN]>,
        written: Rc<RefCell<Vec<[u8; WIRE_LEN]>>>,
    ) -> Self {
        Self {
            info: HidDeviceInfo {
                dev_path: PathBuf::from("/dev/hidraw9"),
                vendor_id: 0x35B2,
                product_id: 0x0026,
                hid_name: "Fosi Audio C3".into(),
                has_vendor_ff83: true,
                report_desc_len: 128,
            },
            replies: replies.into_iter().map(Ok).collect(),
            written,
            fail_write_cmd: None,
            last_write_cmd: None,
        }
    }
}

impl Transport for ScriptedTransport {
    fn info(&self) -> &HidDeviceInfo {
        &self.info
    }

    fn write_output(&mut self, wire: &[u8; WIRE_LEN]) -> Result<(), HidError> {
        self.last_write_cmd = Some(wire[2]);
        self.written.borrow_mut().push(*wire);
        if let Some((cmd, make_err)) = self.fail_write_cmd
            && wire[2] == cmd
        {
            return Err(make_err());
        }
        Ok(())
    }

    fn get_feature(&mut self) -> Result<[u8; WIRE_LEN], HidError> {
        let trace = std::env::var_os("FOSI_TEST_TRACE").is_some();
        match self.replies.pop_front() {
            Some(Ok(reply)) => {
                if trace
                    && let Some(sent) = self.last_write_cmd
                    && reply[2] != sent
                {
                    eprintln!(
                        "[ScriptedTransport] cmd mismatch: sent={sent} queued_reply={}",
                        reply[2]
                    );
                }
                Ok(reply)
            }
            Some(Err(e)) => Err(e),
            None => {
                if trace {
                    eprintln!(
                        "[ScriptedTransport] reply queue exhausted after sent_cmd={:?}",
                        self.last_write_cmd
                    );
                }
                Err(HidError::Disconnected)
            }
        }
    }

    fn sleep(&mut self, _d: Duration) {}
}
