use clap::Parser;
use pnio::api::{IoDevice, StartOptions};
use pnio::config::{DeviceConfig, Slot};
use pnio::device::RtOptions;
use pnio::fsim::driver::{control, status};
use pnio::fsim::fault::{Fault, Schedule};
use pnio::fsim::runtime::{DevicePort, Event, FSim};
use pnio::gsdml::{file_name, render, GsdmlMeta};
use pnio::im::Im0;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const WARNING: &str = "SIMULATOR - NOT A SAFETY DEVICE";
/// The F slot.
const F_SLOT: Slot = Slot(1);

#[derive(Parser, Debug)]
struct Args {
    /// Interface facing the F-CPU (e.g. eno2)
    #[arg(long)]
    interface: Option<String>,
    /// IPv4 address configured on the interface (must equal the one TIA assigns)
    #[arg(long)]
    ip: Option<std::net::Ipv4Addr>,
    /// PROFINET station name
    #[arg(long = "station-name", default_value = "pnio-fsim")]
    station_name: String,
    /// F-destination address of the simulator, as set for the F slot in TIA (1..65534)
    #[arg(long = "f-dest-add", value_parser = clap::value_parser!(u16).range(1..=65534))]
    f_dest_add: Option<u16>,
    /// Simulated channels: `fixed:<hex octet>` or `walk` (one bit set, moving every second)
    #[arg(long, default_value = "walk")]
    pattern: Pattern,
    /// Fault to inject, counted from the run start (repeatable): `crc@<s>`,
    /// `silent@<s>[:<s>]`, `device-fault@<s>[:<s>]` (device-fault at least 1 s)
    #[arg(long = "inject")]
    inject: Vec<Fault>,
    /// Write the GSDML into this directory, print its path and exit
    #[arg(long = "write-gsdml")]
    write_gsdml: Option<PathBuf>,
    /// SCHED_FIFO priority for the RT thread, if set
    #[arg(long)]
    rt_priority: Option<u8>,
    /// CPU to pin the RT thread to, if set
    #[arg(long)]
    cpu: Option<usize>,
}

/// What a run needs beyond the defaults.
struct Run {
    interface: String,
    ip: std::net::Ipv4Addr,
    f_dest_add: u16,
}

impl Args {
    /// The settings of a run: `--interface`, `--ip` and `--f-dest-add` are required.
    fn run(&self) -> Result<Run, String> {
        let missing = |flag: &str| format!("{flag} is required to run the simulator");
        Ok(Run {
            interface: self
                .interface
                .clone()
                .ok_or_else(|| missing("--interface"))?,
            ip: self.ip.ok_or_else(|| missing("--ip"))?,
            f_dest_add: self.f_dest_add.ok_or_else(|| missing("--f-dest-add"))?,
        })
    }
}

/// The simulated channel values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pattern {
    Fixed(u8),
    Walk,
}

impl FromStr for Pattern {
    type Err = String;

    fn from_str(s: &str) -> Result<Pattern, String> {
        if s == "walk" {
            return Ok(Pattern::Walk);
        }
        let hex = s
            .strip_prefix("fixed:")
            .ok_or_else(|| format!("'{s}': expected fixed:<hex octet> or walk"))?;
        let hex = hex.strip_prefix("0x").unwrap_or(hex);
        u8::from_str_radix(hex, 16)
            .map(Pattern::Fixed)
            .map_err(|_| format!("'{s}': bad hex octet"))
    }
}

impl Pattern {
    fn channels(self, elapsed: Duration) -> u8 {
        match self {
            Pattern::Fixed(v) => v,
            Pattern::Walk => 1 << (elapsed.as_secs() % 8),
        }
    }
}

/// One device, slot 1 = the simulated F input module.
fn f_config(station: &str) -> DeviceConfig {
    DeviceConfig::builder(station)
        .station_type("pnio F simulator")
        .im0(Im0 {
            order_id: "PNIO-FSIM".into(),
            ..Im0::default()
        })
        .identity(0xFFFF, 0x0003)
        .min_device_interval(32)
        .f_input_simulator(F_SLOT)
        .build()
        .expect("F simulator config is valid")
}

/// Writes the GSDML of [`f_config`] into `dir`; returns its path.
fn write_gsdml(dir: &Path, station: &str) -> std::io::Result<PathBuf> {
    let meta = GsdmlMeta {
        vendor_name: "Core Engineering".into(),
        product_family: "pnio F simulator".into(),
        info_text: format!("{WARNING}. pnio simulated F-device: 8 simulated F input channels"),
        date: (2026, 12, 13),
    };
    let path = dir.join(file_name(&meta));
    std::fs::write(&path, render(&f_config(station), &meta))?;
    Ok(path)
}

/// `octet` in hex with the names of its set bits, e.g. `0x24 [R_cons_nr Toggle_h]`.
fn bits(octet: u8, names: &[(u8, &str)]) -> String {
    let set: Vec<&str> = names
        .iter()
        .filter(|(bit, _)| octet & bit != 0)
        .map(|(_, name)| *name)
        .collect();
    format!("{octet:#04x} [{}]", set.join(" "))
}

/// One event on one line.
fn describe(e: &Event) -> String {
    match e {
        Event::Parameters(Ok(p)) => format!("F-parameters accepted: {p:?}"),
        Event::Parameters(Err(e)) => format!("F-parameters rejected, fail-safe values only: {e:?}"),
        Event::State(s) => format!("simulator state: {s:?}"),
        Event::FaultStart(k) => format!("fault {k:?} started"),
        Event::FaultEnd(k) => format!("fault {k:?} ended"),
        Event::Status(o) => format!("device status {}", bits(*o, &status::NAMES)),
        Event::Control(o) => format!("host control {}", bits(*o, &control::NAMES)),
        Event::CrcMismatch {
            host,
            expected,
            mnr,
        } => {
            let octets: Vec<String> = host.iter().map(|o| format!("{o:02x}")).collect();
            format!(
                "CRC2 mismatch in host PDU [{}]: expected CRC2 {expected:#08x}, \
                 monitoring number {mnr:#08x} (first per driver, then at most one per second)",
                octets.join(" ")
            )
        }
    }
}

/// Set by the SIGINT/SIGTERM handler below; the main loop polls it every 1ms.
static STOP: OnceLock<Arc<AtomicBool>> = OnceLock::new();

extern "C" fn on_signal(_: libc::c_int) {
    if let Some(stop) = STOP.get() {
        stop.store(true, Ordering::Relaxed);
    }
}

/// Minimal SIGINT/SIGTERM hook without a crate, as in `typed_bringup`.
fn install_signal_handlers(stop: Arc<AtomicBool>) {
    let _ = STOP.set(stop);
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
}

pub fn main() {
    eprintln!("{WARNING}");
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let a = Args::parse();

    if let Some(dir) = &a.write_gsdml {
        match write_gsdml(dir, &a.station_name) {
            Ok(path) => {
                println!("{}", path.display());
                return;
            }
            Err(e) => {
                eprintln!("--write-gsdml: {e}");
                std::process::exit(2);
            }
        }
    }
    let run = a.run().unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(2);
    });

    let dev = IoDevice::start(
        f_config(&a.station_name),
        StartOptions {
            iface: run.interface.clone(),
            ip: run.ip.octets(),
            rt: Some(RtOptions {
                iface: run.interface.clone(),
                cpu_pin: a.cpu,
                rt_priority: a.rt_priority,
                lock_memory: false,
                busy_wait: None,
            }),
            app_cpus: None,
            im_store: None,
            net_store: None,
            apply_ip: false,
            lldp: true,
            on_signal: Some(Arc::new(|| log::info!("DCP Signal: flash"))),
        },
    )
    .expect("start (need cap_net_raw/cap_net_admin)");

    let stop = Arc::new(AtomicBool::new(false));
    install_signal_handlers(stop.clone());
    log::info!(
        "{WARNING}: device up on {} as station {:?}, F-destination address {}, \
         waiting for the F-CPU",
        run.interface,
        dev.net_params().name,
        run.f_dest_add
    );

    let mut sim = FSim::new(
        DevicePort::new(&dev, F_SLOT),
        run.f_dest_add,
        Schedule::new(a.inject.clone()),
    );
    let started = Instant::now();
    let mut last_ar_state = dev.ar_state();
    log::info!("AR state: {last_ar_state:?}");
    let mut run_start_logged = false;
    while !stop.load(Ordering::Relaxed) {
        let st = dev.ar_state();
        if st != last_ar_state {
            log::info!("AR state: {st:?}");
            last_ar_state = st;
        }
        let now = started.elapsed();
        for e in sim.poll(now, a.pattern.channels(now)) {
            log::info!("{}", describe(&e));
        }
        if !run_start_logged {
            if let Some(t) = sim.run_start() {
                log::info!(
                    "device delivers process values (FV_activated clear) at {:.3} s: \
                     run start, faults count from here",
                    t.as_secs_f64()
                );
                run_start_logged = true;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }

    let c = sim.counters();
    let reached = sim.run_start().is_some();
    log::info!(
        "counters: acknowledgments {}, CRC errors {}, watchdog timeouts {}; last status {:#04x} \
         (FV_activated {})",
        c.acks,
        c.crc_errors,
        c.wd_timeouts,
        sim.status(),
        sim.status() & status::FV_ACTIVATED != 0
    );
    log::info!(
        "fail-safe time since the run start: {:.3} s",
        sim.fail_safe_time().as_secs_f64()
    );
    log::info!(
        "F exchange reached process values: {}",
        if reached { "yes" } else { "no" }
    );
    drop(sim);
    if let Err(e) = dev.stop() {
        log::error!("device loop ended: {e}");
        std::process::exit(1);
    }
    std::process::exit(if reached { 0 } else { 1 });
}

#[cfg(test)]
mod tests {
    use super::{describe, write_gsdml, Args};
    use clap::Parser;
    use pnio::fsim::runtime::Event;

    #[test]
    fn octets_are_logged_with_their_bit_names() {
        assert_eq!(
            describe(&Event::Control(0x24)),
            "host control 0x24 [R_cons_nr Toggle_h]"
        );
        assert_eq!(
            describe(&Event::Status(0x1A)),
            "device status 0x1a [Device_Fault WD_timeout FV_activated]"
        );
        assert_eq!(describe(&Event::Status(0)), "device status 0x00 []");
        let line = describe(&Event::CrcMismatch {
            host: vec![0x80, 0x01, 0x02, 0x03],
            expected: 0x0A0B0C,
            mnr: 5,
        });
        assert!(
            line.contains("[80 01 02 03]")
                && line.contains("0x0a0b0c")
                && line.contains("0x000005"),
            "{line}"
        );
    }

    #[test]
    fn write_gsdml_produces_a_file_with_the_f_description() {
        let dir = std::env::temp_dir().join(format!("pnio-fsim-gsdml-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = write_gsdml(&dir, "pnio-fsim").unwrap();
        let xml = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(path.starts_with(&dir));
        assert!(xml.contains("F_ParamDescCRC=\"49717\""));
        assert!(xml.contains("SIMULATOR - NOT A SAFETY DEVICE"));
    }

    #[test]
    fn cli_rejects_a_missing_or_out_of_range_f_dest_add() {
        let base = [
            "fsim_bringup",
            "--interface",
            "eth0",
            "--ip",
            "192.168.0.10",
        ];
        let parse = |extra: &[&str]| Args::try_parse_from(base.iter().chain(extra));
        let missing = parse(&[]).unwrap().run().err().unwrap();
        assert!(missing.contains("--f-dest-add"), "{missing}");
        assert!(parse(&["--f-dest-add", "0"]).is_err());
        assert!(parse(&["--f-dest-add", "65535"]).is_err());
        assert!(parse(&["--f-dest-add", "x"]).is_err());
        let run = parse(&["--f-dest-add", "65534"]).unwrap().run().unwrap();
        assert_eq!(run.f_dest_add, 65534);
        assert_eq!(
            parse(&["--f-dest-add", "1"])
                .unwrap()
                .run()
                .unwrap()
                .f_dest_add,
            1
        );
    }
}
