//! Replay the Plan 8 bench goldens through `Device` with mock transports: the switch's
//! LLDPDU, the start-up Write of an S7-1515 with a topology configured, the PDEV reads
//! behind TIA's *Ports* page, and TIA's DCP requests (name, flash, reset). The device's
//! Write response and PDEV records are compared byte for byte with what it sent on the
//! bench (2026-12-05), where TIA displayed them.
mod common;

use common::{golden, golden_alarm, golden_in, RPC_OFF};
use pnio::alarm::{is_alarm_frame, parse_frame, AlarmType, RtaBody, RtaData};
use pnio::cm::model::DeviceModel;
use pnio::cm::ArState;
use pnio::dcp::{DcpConfig, DeviceProperties, MockIp};
use pnio::device::{Device, DeviceHooks, DeviceSetup};
use pnio::eth::{EthTransport, MacAddr, MockTransport, TransportError};
use pnio::im::Im0;
use pnio::pdev::{Mismatch, MockLink};
use pnio::rpc::{Drep, MockRpcTransport, NdrRequest, NdrResponse, RpcHeader, Uuid};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAC: MacAddr = MacAddr([0x8c, 0xf3, 0x19, 0xcd, 0x19, 0xf8]);
/// ARUUID of the Plan 3 Connect golden (`e5e1aecc-b133-4b4d-b187-cc68b0211ed2`).
const AR: [u8; 16] = [
    0xe5, 0xe1, 0xae, 0xcc, 0xb1, 0x33, 0x4b, 0x4d, 0xb1, 0x87, 0xcc, 0x68, 0xb0, 0x21, 0x1e, 0xd2,
];
/// ARUUID of the 2026-12-05 goldens (`ba6da6dc-97d8-5d4a-968e-1d630c8226c6`).
const BENCH_AR: [u8; 16] = [
    0xba, 0x6d, 0xa6, 0xdc, 0x97, 0xd8, 0x5d, 0x4a, 0x96, 0x8e, 0x1d, 0x63, 0x0c, 0x82, 0x26, 0xc6,
];

/// The bench device: the edge's MAC, and the identity the CPU gave it.
fn setup(name: &str) -> DeviceSetup {
    DeviceSetup {
        dcp: DcpConfig {
            mac: MAC,
            properties: DeviceProperties {
                name_of_station: name.into(),
                type_of_station: "pnio sample device".into(),
                vendor_id: 0xffff,
                device_id: 0x0001,
                device_role: 0x0100,
                device_instance: 1,
                device_options: vec![1, 2, 2, 2, 2, 3],
                ip: [172, 16, 2, 10],
                subnet: [255, 255, 255, 0],
                gateway: [172, 16, 2, 10],
                ip_block_info: 1,
            },
        },
        model: DeviceModel::pnet_sample(MAC),
        activity_seed: Uuid::parse_str("14af198a-1234-1056-8079-8cf319cd19f8").unwrap(),
        rt: None,
        im0: Im0::default(),
        im_store: None,
        net_store: None,
        iface: String::new(),
    }
}

/// A mock transport the test keeps a handle on after `Device` has taken it.
#[derive(Clone)]
struct Shared(Arc<MockTransport>);

impl Shared {
    fn new() -> Shared {
        Shared(Arc::new(MockTransport::new()))
    }
}

impl EthTransport for Shared {
    fn send(&self, frame: &[u8]) -> Result<(), TransportError> {
        self.0.send(frame)
    }
    fn recv_into(
        &self,
        buf: &mut [u8],
        timeout: Option<Duration>,
    ) -> Result<Option<usize>, TransportError> {
        self.0.recv_into(buf, timeout)
    }
}

type Dev = Device<Shared, MockRpcTransport>;

/// A device with LLDP on, its AR in `Data` (the four Plan 3 goldens): `(device, PROFINET
/// transport, LLDP transport, the instant of the last step)`.
fn device_in_data(name: &str) -> (Dev, Shared, Shared, Instant) {
    let (eth, lldp) = (Shared::new(), Shared::new());
    let hooks = DeviceHooks {
        ip: Box::new(MockIp::default()),
        link: Box::new(MockLink(true.into())),
        lldp: Some(Box::new(lldp.clone())),
        on_signal: None,
    };
    let t0 = Instant::now();
    let mut dev = Device::new_with(setup(name), eth.clone(), MockRpcTransport::new(), hooks, t0);
    let cpu = "172.16.2.100:54766".parse().unwrap();
    for n in ["connect_req", "write_req", "prmend_req"] {
        dev.rpc().push_rx(golden(n)[RPC_OFF..].to_vec(), cpu);
    }
    dev.rpc().push_rx(
        golden("appready_res")[RPC_OFF..].to_vec(),
        "172.16.2.100:34964".parse().unwrap(),
    );
    dev.step(t0, Some(Duration::ZERO)).unwrap();
    assert_eq!(dev.state(), ArState::Data);
    (dev, eth, lldp, t0)
}

/// ARUUID of the R/H pair goldens (`98525329-52e0-8040-afeb-a178c90a1d3b`).
const RH_AR: [u8; 16] = [
    0x98, 0x52, 0x53, 0x29, 0x52, 0xe0, 0x80, 0x40, 0xaf, 0xeb, 0xa1, 0x78, 0xc9, 0x0a, 0x1d, 0x3b,
];

/// `blocks` with every occurrence of the S7-1515 bench ARUUID replaced by this AR's.
fn retarget(blocks: &[u8]) -> Vec<u8> {
    retarget_from(blocks, &BENCH_AR)
}

/// `blocks` with every occurrence of the ARUUID `from` replaced by this AR's.
fn retarget_from(blocks: &[u8], from: &[u8; 16]) -> Vec<u8> {
    let mut out = blocks.to_vec();
    let mut i = 0;
    while i + 16 <= out.len() {
        if out[i..i + 16] == *from {
            out[i..i + 16].copy_from_slice(&AR);
            i += 16;
        } else {
            i += 1;
        }
    }
    out
}

/// A DCE-RPC request carrying `blocks`: the header of `template` (a request PDU of the
/// wanted opnum) with a new sequence number and length, a rebuilt NDR header, the blocks.
fn rpc_request(template: &[u8], blocks: &[u8], seq_num: u32) -> Vec<u8> {
    let mut hdr = RpcHeader::parse(template).unwrap();
    let (ndr, _) = NdrRequest::parse(&template[RpcHeader::LEN..], hdr.drep).unwrap();
    hdr.seq_num = seq_num;
    hdr.frag_len = (NdrRequest::LEN + blocks.len()) as u16;
    let mut pdu = Vec::new();
    hdr.write(&mut pdu);
    NdrRequest::for_blocks(ndr.args_max, blocks.len() as u32).write(&mut pdu, hdr.drep);
    pdu.extend_from_slice(blocks);
    pdu
}

/// Sends one request and returns the PNIO blocks of the one response it causes.
fn exchange(dev: &mut Dev, pdu: Vec<u8>, now: Instant) -> Vec<u8> {
    let before = dev.rpc().sent().len();
    dev.rpc()
        .push_rx(pdu, "172.16.2.100:54766".parse().unwrap());
    dev.step(now, Some(Duration::ZERO)).unwrap();
    let sent = dev.rpc().sent();
    assert_eq!(sent.len(), before + 1, "one response");
    let (n, blocks) =
        NdrResponse::parse(&sent.last().unwrap().0[RpcHeader::LEN..], Drep::BIG).unwrap();
    assert_eq!(n.status, 0, "PNIOStatus OK");
    blocks.to_vec()
}

/// Feeds the XC-208's LLDPDU, then the start-up Write of the S7-1515 (`0x8071` and the
/// `0x802B` check naming the CPU's port 2 as the expected neighbour). Returns the blocks
/// of the Write response and the instant reached.
fn feed_switch_and_check(dev: &mut Dev, lldp: &Shared, t0: Instant) -> (Vec<u8>, Instant) {
    lldp.0.push_rx(golden_in("lldp", "switch_p3"));
    let t1 = t0 + Duration::from_millis(1);
    dev.step(t1, Some(Duration::ZERO)).unwrap();
    let write = rpc_request(
        &golden("write_req")[RPC_OFF..],
        &retarget(&golden_in("pdev", "connect_write_check")),
        0x200,
    );
    let t2 = t1 + Duration::from_millis(1);
    (exchange(dev, write, t2), t2)
}

#[test]
fn the_switch_lldpdu_becomes_the_peer() {
    let (mut dev, _, lldp, t0) = device_in_data("pnio-dev");
    assert_eq!(dev.peer(), None);
    lldp.0.push_rx(golden_in("lldp", "switch_p3"));
    dev.step(t0 + Duration::from_millis(1), Some(Duration::ZERO))
        .unwrap();
    let peer = dev.peer().expect("a peer");
    assert_eq!(peer.port_id, "port-003");
    assert_eq!(peer.chassis_id, "20:87:56:e3:8b:c2");
    assert_eq!(dev.port_mismatch(), None, "no check written yet");
}

#[test]
fn the_start_up_write_with_a_check_is_answered_as_on_the_bench_and_raises_the_alarm() {
    let (mut dev, eth, lldp, t0) = device_in_data("pnio-dev");
    let eth_before = eth.0.sent().len();
    let (res, _) = feed_switch_and_check(&mut dev, &lldp, t0);
    assert_eq!(res, retarget(&golden_in("pdev", "connect_write_check_res")));

    // The configured neighbour is the CPU, the real one the switch.
    assert_eq!(dev.port_mismatch(), Some(Mismatch::Chassis));
    assert_eq!(dev.state(), ArState::Data, "a mismatch does not end the AR");
    let alarm = eth.0.sent()[eth_before..]
        .iter()
        .find(|f| is_alarm_frame(f))
        .cloned()
        .expect("a Diagnosis alarm was sent");
    let RtaBody::Data(RtaData::Notification(n)) = parse_frame(&alarm).unwrap().body else {
        panic!("expected an AlarmNotification")
    };
    let bench = parse_frame(&golden_alarm("alarm_remote_mismatch_notif")).unwrap();
    let RtaBody::Data(RtaData::Notification(g)) = bench.body else {
        panic!()
    };
    assert_eq!(n.alarm_type, AlarmType::Diagnosis);
    assert_eq!(n, g, "the notification the S7-1515 acknowledged");
}

#[test]
fn the_start_up_write_naming_the_real_neighbour_raises_nothing() {
    // The R/H pair with the real topology configured, the XC-208 carrying its project name.
    let (mut dev, eth, lldp, t0) = device_in_data("pnio-rh");
    let eth_before = eth.0.sent().len();
    lldp.0.push_rx(golden_in("lldp", "switch_p3_named"));
    let t1 = t0 + Duration::from_millis(1);
    dev.step(t1, Some(Duration::ZERO)).unwrap();
    assert_eq!(dev.peer().expect("a peer").chassis_id, "myswitch");

    let write = rpc_request(
        &golden("write_req")[RPC_OFF..],
        &retarget_from(&golden_in("pdev", "connect_write_check_match"), &RH_AR),
        0x200,
    );
    let t2 = t1 + Duration::from_millis(1);
    let res = exchange(&mut dev, write, t2);
    assert_eq!(
        res,
        retarget_from(&golden_in("pdev", "connect_write_check_match_res"), &RH_AR)
    );

    assert_eq!(dev.port_mismatch(), None);
    dev.step(t2 + Duration::from_secs(1), Some(Duration::ZERO))
        .unwrap();
    assert!(
        !eth.0.sent()[eth_before..].iter().any(|f| is_alarm_frame(f)),
        "no alarm: the neighbour is the configured one"
    );
    assert_eq!(dev.state(), ArState::Data);
}

#[test]
fn the_pdev_reads_return_what_tia_displayed() {
    let (mut dev, _, lldp, t0) = device_in_data("pnio-dev");
    let (_, mut now) = feed_switch_and_check(&mut dev, &lldp, t0);
    let template = golden_alarm("im0_read_req")[RPC_OFF..].to_vec();
    for (k, (req, res)) in [
        ("read_f841_req", "read_f841_res"),
        ("read_f842_req", "read_f842_res"),
    ]
    .into_iter()
    .enumerate()
    {
        // The read requests are from the R/H campaign: retarget them to this AR.
        let mut blocks = golden_in("pdev", req);
        blocks[8..24].copy_from_slice(&AR);
        now += Duration::from_millis(1);
        let got = exchange(
            &mut dev,
            rpc_request(&template, &blocks, 0x300 + k as u32),
            now,
        );
        let bench = golden_in("pdev", res);
        // After the 64-byte IODReadResHeader (sequence number and ARUUID of another AR):
        // the record itself.
        assert_eq!(got[64..], bench[64..], "{req}");
        assert_eq!(
            got[24..40],
            bench[24..40],
            "{req}: API, slot, subslot, index, length"
        );
    }
}

#[test]
fn tia_dcp_requests_rename_flash_and_reset_the_device() {
    let (mut dev, eth, _, t0) = device_in_data("other-name");
    let set_responses = |eth: &Shared| {
        eth.0
            .sent()
            .iter()
            // untagged DCP: FrameID 0xFEFD, ServiceID Set (4), ServiceType response success (1)
            .filter(|f| f.len() > 18 && f[14..18] == [0xfe, 0xfd, 0x04, 0x01])
            .count()
    };
    assert_eq!(set_responses(&eth), 0);

    // Assign PROFINET device name: stored, answered, and the AR is given up.
    eth.0.push_rx(golden_in("dcp", "set_name_req"));
    let mut now = t0 + Duration::from_millis(1);
    dev.step(now, Some(Duration::ZERO)).unwrap();
    assert_eq!(dev.net_params().name, "pnio-dev");
    assert_eq!(dev.state(), ArState::Idle);
    assert_eq!(set_responses(&eth), 1);

    // Flash LED.
    eth.0.push_rx(golden_in("dcp", "signal_req"));
    now += Duration::from_millis(1);
    dev.step(now, Some(Duration::ZERO)).unwrap();
    assert_eq!(dev.signal_count(), 1);
    assert_eq!(dev.net_params().name, "pnio-dev", "a flash changes nothing");
    assert_eq!(set_responses(&eth), 2);

    // Reset to factory settings, as TIA sends it (FactoryReset 5/5).
    eth.0.push_rx(golden_in("dcp", "factory_reset_req"));
    now += Duration::from_millis(1);
    dev.step(now, Some(Duration::ZERO)).unwrap();
    assert!(dev.net_params().is_blank());
    assert_eq!(set_responses(&eth), 3);
}
