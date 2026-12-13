//! Fault schedule of the simulated F-device (SIMULATOR - NOT A SAFETY DEVICE).
//!
//! A fault is written `<kind>@<at>[:<duration>]`, times in seconds with up to
//! nine decimals, `at` counted from the run start (the first moment the
//! simulator is Running with `FV_activated` clear in its status):
//!
//! - `crc@<at>`: corrupts the CRC2 of the next acknowledgment, the first one
//!   that answers a new host message after `at`, and of its repeats, until
//!   the following host message or twice `F_WD_Time` after the corruption
//!   began (no duration);
//! - `silent@<at>[:<duration>]`: the simulator stops answering for
//!   `duration` (default twice `F_WD_Time`);
//! - `device-fault@<at>[:<duration>]`: the simulated module reports a device
//!   fault for `duration` (default 5 s, at least 1 s so that the status bit
//!   spans several monitoring numbers).

use std::str::FromStr;
use std::time::Duration;

/// Shortest `device-fault` duration accepted.
const MIN_DEVICE_FAULT: Duration = Duration::from_secs(1);

/// What a scheduled fault does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultKind {
    /// Corrupted CRC2 in the acknowledgments sent (`crc`).
    CorruptCrc,
    /// The acknowledgment is frozen (`silent`).
    Silent,
    /// `Device_Fault` set (`device-fault`).
    DeviceFault,
}

/// One scheduled fault.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fault {
    /// What the fault does.
    pub kind: FaultKind,
    /// Start, counted from the run start.
    pub at: Duration,
    /// How long it lasts; `None` for the default.
    pub duration: Option<Duration>,
}

impl FromStr for Fault {
    type Err = String;

    /// Parses `<kind>@<at>[:<duration>]` (see the module documentation).
    fn from_str(s: &str) -> Result<Fault, String> {
        let (kind, times) = s
            .split_once('@')
            .ok_or_else(|| format!("'{s}': expected <kind>@<seconds>[:<seconds>]"))?;
        let kind = match kind {
            "crc" => FaultKind::CorruptCrc,
            "silent" => FaultKind::Silent,
            "device-fault" => FaultKind::DeviceFault,
            _ => {
                return Err(format!(
                    "'{s}': unknown fault '{kind}' (crc, silent, device-fault)"
                ))
            }
        };
        let (at, duration) = match times.split_once(':') {
            Some((at, d)) => (at, Some(d)),
            None => (times, None),
        };
        let at = seconds(at).ok_or_else(|| format!("'{s}': bad start time '{at}'"))?;
        let duration = match duration {
            None => None,
            Some(d) => {
                let v = seconds(d).ok_or_else(|| format!("'{s}': bad duration '{d}'"))?;
                match kind {
                    FaultKind::CorruptCrc => {
                        return Err(format!("'{s}': crc takes no duration"));
                    }
                    _ if v.is_zero() => return Err(format!("'{s}': duration is 0")),
                    FaultKind::DeviceFault if v < MIN_DEVICE_FAULT => {
                        return Err(format!(
                            "'{s}': a device-fault shorter than 1 s is not meaningful"
                        ));
                    }
                    _ => Some(v),
                }
            }
        };
        Ok(Fault { kind, at, duration })
    }
}

/// `<digits>[.<1 to 9 digits>]` seconds, exactly.
fn seconds(s: &str) -> Option<Duration> {
    let (int, frac) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    let digits = |d: &str| d.bytes().all(|b| b.is_ascii_digit());
    if int.is_empty() || !digits(int) || !digits(frac) || frac.len() > 9 {
        return None;
    }
    if s.contains('.') && frac.is_empty() {
        return None;
    }
    let secs: u64 = int.parse().ok()?;
    let nanos = if frac.is_empty() {
        0
    } else {
        frac.parse::<u32>().ok()? * 10u32.pow(9 - frac.len() as u32)
    };
    Some(Duration::new(secs, nanos))
}

/// The faults to inject during a run, in the order given.
#[derive(Debug, Clone, Default)]
pub struct Schedule(Vec<Fault>);

impl Schedule {
    /// A schedule of `faults`.
    pub fn new(faults: Vec<Fault>) -> Schedule {
        Schedule(faults)
    }

    /// The scheduled faults.
    pub(crate) fn into_faults(self) -> Vec<Fault> {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_three_fault_forms() {
        let f = |s: &str| s.parse::<Fault>().unwrap();
        assert_eq!(
            f("crc@30"),
            Fault {
                kind: FaultKind::CorruptCrc,
                at: Duration::from_secs(30),
                duration: None
            }
        );
        assert_eq!(
            f("silent@60"),
            Fault {
                kind: FaultKind::Silent,
                at: Duration::from_secs(60),
                duration: None
            }
        );
        assert_eq!(
            f("silent@60:0.4"),
            Fault {
                kind: FaultKind::Silent,
                at: Duration::from_secs(60),
                duration: Some(Duration::from_millis(400))
            }
        );
        assert_eq!(
            f("device-fault@90:5"),
            Fault {
                kind: FaultKind::DeviceFault,
                at: Duration::from_secs(90),
                duration: Some(Duration::from_secs(5))
            }
        );
    }

    #[test]
    fn accepts_a_one_second_device_fault() {
        assert_eq!(
            "device-fault@3:1".parse::<Fault>(),
            Ok(Fault {
                kind: FaultKind::DeviceFault,
                at: Duration::from_secs(3),
                duration: Some(Duration::from_secs(1))
            })
        );
    }

    #[test]
    fn rejects_malformed_faults() {
        for s in [
            "crc",
            "crc@",
            "boom@3",
            "silent@-1",
            "silent@1:x",
            "crc@1:2",
            "silent@1:0",
            "device-fault@1:0",
            "device-fault@1:0.999",
            "silent@1.",
            "silent@1.0000000001",
        ] {
            assert!(s.parse::<Fault>().is_err(), "{s} accepted");
        }
    }
}
