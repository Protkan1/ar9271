//! User-space driver core for the Atheros AR9271 USB Wi-Fi chip.

pub mod chip;
pub mod eeprom;
pub mod firmware;
pub mod htc;
pub mod radio;
mod regs;
pub mod rx;
mod tables;
pub mod usb;
