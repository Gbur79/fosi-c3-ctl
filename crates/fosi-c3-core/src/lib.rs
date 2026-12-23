pub mod audio;
pub mod doctor;
pub mod exec;
pub mod flight;
pub mod hid;
pub mod icon;
pub mod mic;
pub mod peq;
pub mod pipewire_hygiene;
pub mod profiles;
pub mod proto;
pub mod reducer;
pub mod update;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
