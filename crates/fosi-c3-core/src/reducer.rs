use crate::proto::{GainMode, GameMode, VolumeAtten};
use serde::{Deserialize, Serialize};

/// Pure in-memory hardware state model used by the Option C reducer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceModel {
    pub connected: bool,
    pub vendor_id: u16,
    pub product_id: u16,
    pub volume: VolumeAtten,
    pub muted: bool,
    pub gain: GainMode,
    pub game_mode: GameMode,
    pub eq_enabled: bool,
}

impl Default for DeviceModel {
    fn default() -> Self {
        Self {
            connected: false,
            vendor_id: 0,
            product_id: 0,
            volume: VolumeAtten::panic_safe(),
            muted: false,
            gain: GainMode::Low,
            game_mode: GameMode::Off,
            eq_enabled: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEvent {
    UsbConnected { vid: u16, pid: u16 },
    UsbDisconnected,
    VolumeUpdated(VolumeAtten),
    MuteUpdated(bool),
    GainUpdated(GainMode),
    GameModeRequested(GameMode),
    EqEnableRequested(bool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEffect {
    SetEqEnable(bool),
    SetGameMode(GameMode),
    AwaitReenumeration { expected_mode: GameMode },
    RefreshTray,
    LogWarning(String),
}

/// Pure, zero-I/O state transition function (`fn reduce(state, event) -> Vec<Effect>`).
pub fn reduce(state: &mut DeviceModel, event: AppEvent) -> Vec<AppEffect> {
    match event {
        AppEvent::UsbConnected { vid, pid } => {
            state.connected = true;
            state.vendor_id = vid;
            state.product_id = pid;
            vec![AppEffect::RefreshTray]
        }
        AppEvent::UsbDisconnected => {
            state.connected = false;
            vec![AppEffect::RefreshTray]
        }
        AppEvent::VolumeUpdated(vol) => {
            state.volume = vol;
            vec![AppEffect::RefreshTray]
        }
        AppEvent::MuteUpdated(muted) => {
            state.muted = muted;
            vec![AppEffect::RefreshTray]
        }
        AppEvent::GainUpdated(gain) => {
            state.gain = gain;
            vec![AppEffect::RefreshTray]
        }
        AppEvent::GameModeRequested(mode) => {
            let mut effects = Vec::new();
            if mode != GameMode::Off && state.eq_enabled {
                state.eq_enabled = false;
                effects.push(AppEffect::SetEqEnable(false));
            }
            state.game_mode = mode;
            effects.push(AppEffect::SetGameMode(mode));
            if mode.reenumerates_usb() {
                effects.push(AppEffect::AwaitReenumeration {
                    expected_mode: mode,
                });
                effects.push(AppEffect::LogWarning(
                    "7.1 Spatial triggers USB re-enumeration (~2 s)".into(),
                ));
            }
            effects.push(AppEffect::RefreshTray);
            effects
        }
        AppEvent::EqEnableRequested(on) => {
            let mut effects = Vec::new();
            if on && state.game_mode != GameMode::Off {
                let was_spatial = state.game_mode.reenumerates_usb();
                state.game_mode = GameMode::Off;
                effects.push(AppEffect::SetGameMode(GameMode::Off));
                if was_spatial {
                    effects.push(AppEffect::AwaitReenumeration {
                        expected_mode: GameMode::Off,
                    });
                }
            }
            state.eq_enabled = on;
            effects.push(AppEffect::SetEqEnable(on));
            effects.push(AppEffect::RefreshTray);
            effects
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reducer_enforces_eq_and_game_mode_mutual_exclusion() {
        let mut st = DeviceModel {
            connected: true,
            eq_enabled: true,
            ..Default::default()
        };
        let eff = reduce(&mut st, AppEvent::GameModeRequested(GameMode::Spatial71));
        assert!(!st.eq_enabled);
        assert_eq!(st.game_mode, GameMode::Spatial71);
        assert!(eff.contains(&AppEffect::SetEqEnable(false)));
        assert!(eff.contains(&AppEffect::SetGameMode(GameMode::Spatial71)));
        assert!(eff.contains(&AppEffect::AwaitReenumeration {
            expected_mode: GameMode::Spatial71
        }));

        let eff2 = reduce(&mut st, AppEvent::EqEnableRequested(true));
        assert!(st.eq_enabled);
        assert_eq!(st.game_mode, GameMode::Off);
        assert!(eff2.contains(&AppEffect::SetGameMode(GameMode::Off)));
        assert!(eff2.contains(&AppEffect::SetEqEnable(true)));
    }
}
