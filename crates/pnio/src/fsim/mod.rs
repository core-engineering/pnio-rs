//! SIMULATOR - NOT A SAFETY DEVICE.
//!
//! Experimental simulated F-device, a bench test tool only: outside the
//! semantic-versioning promise of the crate.

pub mod crc;
pub mod desc;
pub mod driver;
pub mod params;
#[cfg(test)]
pub(crate) mod testhost;
