//! Simulated F-device bring-up. SIMULATOR - NOT A SAFETY DEVICE: a bench test tool for
//! the F exchange with an F-CPU, never a safety component.
//!
//! One device, slot 1 = the simulated F input module (8 channels, `pnio::fsim`). Write its
//! GSDML with `--write-gsdml <dir>`, import it in TIA, give the F slot an F-destination
//! address, then run the simulator with the same `--f-dest-add` on the interface facing the
//! F-CPU. The run logs every simulator event (states, changes of the status and control
//! octets, CRC2 faults in the F-CPU's PDUs) and ends (SIGINT/SIGTERM) with the counters,
//! the fail-safe time and the verdict line
//! `F exchange reached process values: yes|no`. `--inject` schedules faults, counted from
//! the run start. Needs cap_net_raw + cap_net_admin (AF_PACKET), like `typed_bringup`.
//!
//! Linux only (`AF_PACKET`): on other platforms this example only prints a note.

#[cfg(target_os = "linux")]
#[path = "linux/fsim_bringup.rs"]
mod app;

#[cfg(target_os = "linux")]
fn main() {
    app::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("the `fsim_bringup` example needs Linux (AF_PACKET raw sockets)");
    std::process::exit(2);
}
