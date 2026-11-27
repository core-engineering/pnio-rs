//! Test-only helpers: golden frame loading from `testdata/cm/*.hex`.

/// Offset of the DCE-RPC PDU inside an untagged IPv4/UDP Ethernet frame (14 + 20 + 8).
///
/// Unused until later tasks' codec tests consume it; `dead_code` is allowed here rather
/// than deferring the constant's addition.
#[allow(dead_code)]
pub const RPC_OFF: usize = 42;
/// Offset of the PROFINET FrameID inside a VLAN-tagged Ethernet frame (14 + 4).
#[allow(dead_code)]
pub const VLAN_PAYLOAD_OFF: usize = 18;

/// Parse a hex dump: `#` starts a comment to end of line, whitespace separates bytes.
pub fn parse_hex(text: &str) -> Vec<u8> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or(""))
        .flat_map(|l| {
            l.split_whitespace()
                .map(|b| u8::from_str_radix(b, 16).expect("hex byte"))
        })
        .collect::<Vec<u8>>()
}

/// Load `testdata/cm/<name>.hex` relative to the crate root.
pub fn golden(name: &str) -> Vec<u8> {
    let path = format!("{}/testdata/cm/{name}.hex", env!("CARGO_MANIFEST_DIR"));
    parse_hex(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}")))
}

/// Offsets inside a VLAN-tagged RTC1 golden frame.
///
/// Unused until later tasks' codec tests consume them; `dead_code` is allowed here
/// rather than deferring the constants' addition.
#[allow(dead_code)]
pub const RT_FRAMEID_OFF: usize = 18;
#[allow(dead_code)]
pub const RT_CSDU_OFF: usize = 20;
#[allow(dead_code)]
pub const RT_APDU_OFF: usize = 60;

/// Load `testdata/rt/<name>.hex` relative to the crate root.
pub fn golden_rt(name: &str) -> Vec<u8> {
    let path = format!("{}/testdata/rt/{name}.hex", env!("CARGO_MANIFEST_DIR"));
    parse_hex(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}")))
}

/// Load `testdata/alarm/<name>.hex` (2026-08-30 p-net alarm/I&M capture) relative to the crate root.
pub fn golden_alarm(name: &str) -> Vec<u8> {
    let path = format!("{}/testdata/alarm/{name}.hex", env!("CARGO_MANIFEST_DIR"));
    parse_hex(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}")))
}

/// A Plan 8 golden from `testdata/<dir>/<name>.hex` (2026-10-30 campaign on the 1518HF
/// R/H with TIA V21, see `docs/pdev-golden-frames.md` §4-5).
pub fn golden_in(dir: &str, name: &str) -> Vec<u8> {
    let path = format!("{}/testdata/{dir}/{name}.hex", env!("CARGO_MANIFEST_DIR"));
    parse_hex(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}")))
}

/// An untagged DCP Set request frame: `EthHeader` (PROFINET EtherType) + FrameID
/// `0xFEFD` + `DcpHeader { Set, Request, xid, response_delay 0, data_length }` + the
/// blocks, whose `block_info` carries the request's `BlockQualifier`.
pub fn dcp_set_frame(
    dst: crate::eth::MacAddr,
    src: crate::eth::MacAddr,
    xid: u32,
    blocks: &[crate::dcp::DcpBlock],
) -> Vec<u8> {
    use crate::dcp::block::blocks_encoded_len;
    use crate::dcp::{write_blocks, DcpHeader, FrameId, ServiceId, ServiceType};
    use crate::eth::{EthHeader, ETHERTYPE_PROFINET};
    let mut f = Vec::with_capacity(64);
    EthHeader {
        dst,
        src,
        vlan: None,
        ethertype: ETHERTYPE_PROFINET,
    }
    .write(&mut f);
    f.extend_from_slice(&FrameId::GetSet.to_u16().to_be_bytes());
    DcpHeader {
        service_id: ServiceId::Set,
        service_type: ServiceType::Request,
        xid,
        response_delay: 0,
        data_length: blocks_encoded_len(blocks),
    }
    .write(&mut f);
    write_blocks(blocks, &mut f);
    f
}

/// Offset of the first PNIO block inside a Connect request PDU (RPC header 80 + NDR 20).
pub const SYNTH_BLOCKS_OFF: usize = crate::rpc::RpcHeader::LEN + crate::rpc::NdrRequest::LEN;

/// Build a complete DCE-RPC Connect request PDU (header + NDR + blocks) for `model`,
/// the way the S7-1500 does it on the bench: ARBlockReq (advanced startup, activity
/// timeout 200, station "plcxbbench.profinetxainterfacexb25fbd"), Input CR
/// (FrameID 0x8000) and Output CR (FrameID 0x8001) with the §6b object order (DAP IOxS
/// first, then per slot data + IOxS, IOCS of the opposite direction last), one
/// ExpectedSubmoduleBlockReq per slot, AlarmCRBlockReq. The RPC header is the golden
/// `connect_req` one with `frag_len` recomputed; `cm` checks only the interface UUID.
pub fn synthetic_connect_req(model: &crate::cm::DeviceModel) -> Vec<u8> {
    use crate::cm::block::{ty, BlockHeader};
    use crate::rpc::{Drep, NdrRequest, RpcHeader};

    fn block(out: &mut Vec<u8>, block_type: u16, body: &[u8]) {
        BlockHeader::write(out, block_type, body.len() as u16);
        out.extend_from_slice(body);
    }
    fn u16(b: &mut Vec<u8>, v: u16) {
        b.extend_from_slice(&v.to_be_bytes());
    }
    fn u32(b: &mut Vec<u8>, v: u32) {
        b.extend_from_slice(&v.to_be_bytes());
    }

    let golden = golden("connect_req");
    let mut hdr = RpcHeader::parse(&golden[RPC_OFF..]).unwrap();
    let (_, ar_body) = BlockHeader::parse(&golden[RPC_OFF + SYNTH_BLOCKS_OFF..]).unwrap();
    let ar = crate::cm::ArBlockReq::parse(ar_body).unwrap();

    // --- ARBlockReq: same values as the bench CPU, station name included ---
    let mut body = Vec::new();
    u16(&mut body, 1);
    ar.ar_uuid.write(&mut body, Drep::BIG);
    u16(&mut body, ar.session_key);
    body.extend_from_slice(&ar.initiator_mac.0);
    ar.initiator_object_uuid.write(&mut body, Drep::BIG);
    u32(&mut body, ar.ar_properties);
    u16(&mut body, ar.activity_timeout_factor);
    u16(&mut body, 0x8892);
    u16(&mut body, ar.station_name.len() as u16);
    body.extend_from_slice(ar.station_name.as_bytes());
    let mut blocks = Vec::new();
    block(&mut blocks, ty::AR_BLOCK_REQ, &body);

    // --- IOCR objects in §6b order ---
    struct Obj {
        slot: u16,
        subslot: u16,
        off: u16,
    }
    let mut in_data = Vec::new(); // objects we produce (Input CR): DAP IOPS, then inputs
    let mut in_iocs = Vec::new(); // our IOCS for the outputs we consume
    let mut out_data = Vec::new(); // Output CR: outputs the CPU produces
    let mut out_iocs = Vec::new(); // CPU's IOCS for our inputs
    let mut in_off: u16 = 0;
    let mut out_off: u16 = 0;
    for s in &model.slots {
        for sm in &s.submodules {
            let is_dap = s.slot == 0;
            let has_in = sm.input_len > 0 || is_dap;
            let has_out = sm.output_len > 0;
            if has_in {
                in_data.push(Obj {
                    slot: s.slot,
                    subslot: sm.subslot,
                    off: in_off,
                });
                in_off += sm.input_len + 1;
                out_iocs.push(Obj {
                    slot: s.slot,
                    subslot: sm.subslot,
                    off: out_off,
                });
                out_off += 1;
            }
            if has_out {
                out_data.push(Obj {
                    slot: s.slot,
                    subslot: sm.subslot,
                    off: out_off,
                });
                out_off += sm.output_len + 1;
                in_iocs.push(Obj {
                    slot: s.slot,
                    subslot: sm.subslot,
                    off: in_off,
                });
                in_off += 1;
            }
        }
    }
    let iocr =
        |iocr_type: u16, reference: u16, frame_id: u16, len: u16, data: &[Obj], iocs: &[Obj]| {
            let mut b = Vec::new();
            u16(&mut b, iocr_type);
            u16(&mut b, reference);
            u16(&mut b, 0x8892); // LT
            u32(&mut b, 0x0000_0002); // IOCRProperties: RTClass 2 (what the CPU sends)
            u16(&mut b, len.max(40));
            u16(&mut b, frame_id);
            u16(&mut b, 32); // send clock factor
            u16(&mut b, 1); // reduction ratio (1 ms)
            u16(&mut b, 1); // phase
            u16(&mut b, 0); // sequence
            u32(&mut b, 0xffff_ffff); // frame send offset
            u16(&mut b, 3); // watchdog factor
                            // Data hold factor: the bench CPU sends 3 (3 ms here). 300 keeps this
                            // device's consumer watchdog out of the tests that feed frames from a
                            // thread: on a loaded host that thread can sleep past 3 ms, and the AR
                            // would drop in the middle of the assertions.
            u16(&mut b, 300);
            u16(&mut b, 0xc000); // tag header
            b.extend_from_slice(&[0, 0, 0, 0, 0, 0]); // multicast MAC
            u16(&mut b, 1); // number of APIs
            u32(&mut b, 0);
            u16(&mut b, data.len() as u16);
            for o in data {
                u16(&mut b, o.slot);
                u16(&mut b, o.subslot);
                u16(&mut b, o.off);
            }
            u16(&mut b, iocs.len() as u16);
            for o in iocs {
                u16(&mut b, o.slot);
                u16(&mut b, o.subslot);
                u16(&mut b, o.off);
            }
            b
        };
    block(
        &mut blocks,
        ty::IOCR_BLOCK_REQ,
        &iocr(1, 1, 0x8000, in_off, &in_data, &in_iocs),
    );
    block(
        &mut blocks,
        ty::IOCR_BLOCK_REQ,
        &iocr(2, 2, 0x8001, out_off, &out_data, &out_iocs),
    );

    // --- one ExpectedSubmoduleBlockReq per slot ---
    for s in &model.slots {
        let mut b = Vec::new();
        u16(&mut b, 1); // number of APIs
        u32(&mut b, 0);
        u16(&mut b, s.slot);
        u32(&mut b, s.module_ident);
        u16(&mut b, 0); // module properties
        u16(&mut b, s.submodules.len() as u16);
        for sm in &s.submodules {
            u16(&mut b, sm.subslot);
            u32(&mut b, sm.submodule_ident);
            let props: u16 = match (sm.input_len > 0, sm.output_len > 0) {
                (false, false) => 0,
                (true, false) => 1,
                (false, true) => 2,
                (true, true) => 3,
            };
            u16(&mut b, props);
            let desc = |b: &mut Vec<u8>, tag: u16, len: u16| {
                u16(b, tag);
                u16(b, len);
                b.push(1);
                b.push(1);
            };
            match props {
                0 | 1 => desc(&mut b, 1, sm.input_len),
                2 => desc(&mut b, 2, sm.output_len),
                _ => {
                    desc(&mut b, 1, sm.input_len);
                    desc(&mut b, 2, sm.output_len);
                }
            }
        }
        block(&mut blocks, ty::EXPECTED_SUBMODULE_BLOCK_REQ, &b);
    }

    // --- AlarmCRBlockReq (bench values) ---
    let mut b = Vec::new();
    u16(&mut b, 1);
    u16(&mut b, 0x8892);
    u32(&mut b, 0);
    u16(&mut b, 1);
    u16(&mut b, 3);
    u16(&mut b, 1);
    u16(&mut b, 200);
    u16(&mut b, 0xc000);
    u16(&mut b, 0xa000);
    block(&mut blocks, ty::ALARM_CR_BLOCK_REQ, &b);

    // --- PDU: header (frag_len = NDR + blocks) + NDR + blocks ---
    let ndr = NdrRequest::for_blocks(blocks.len() as u32 + 16, blocks.len() as u32);
    hdr.frag_len = (NdrRequest::LEN + blocks.len()) as u16;
    let mut pdu = Vec::new();
    hdr.write(&mut pdu);
    ndr.write(&mut pdu, hdr.drep);
    pdu.extend_from_slice(&blocks);
    pdu
}

/// Splits the DCE-RPC request `pdu`'s body into fragments of the given sizes (one more
/// fragment takes the rest), as a controller does for a request longer than one
/// datagram: each gets the original header plus FRAG (and LAST_FRAG on the last),
/// `frag_num` and serial = its index, its `frag_len`, and NO_FACK if `no_fack`.
pub fn fragment_request(pdu: &[u8], sizes: &[usize], no_fack: bool) -> Vec<Vec<u8>> {
    use crate::rpc::{RpcHeader, FLAG1_FRAG, FLAG1_LAST_FRAG, FLAG1_NO_FACK};
    let h = RpcHeader::parse(pdu).unwrap();
    let body = &pdu[RpcHeader::LEN..];
    let mut out = Vec::new();
    let mut pos = 0;
    for i in 0..=sizes.len() {
        let last = i == sizes.len();
        let end = if last { body.len() } else { pos + sizes[i] };
        let mut f = h.clone();
        f.flags1 |= FLAG1_FRAG;
        if last {
            f.flags1 |= FLAG1_LAST_FRAG;
        }
        if no_fack {
            f.flags1 |= FLAG1_NO_FACK;
        }
        f.frag_num = i as u16;
        f.serial_hi = (i >> 8) as u8;
        f.serial_lo = i as u8;
        f.frag_len = (end - pos) as u16;
        let mut b = Vec::new();
        f.write(&mut b);
        b.extend_from_slice(&body[pos..end]);
        out.push(b);
        pos = end;
    }
    out
}

/// A well-formed I&M1 record: `BlockHeader` type `0x0021`, version 1.0, body 54 bytes
/// (TagFunction 32 + TagLocation 22, space-padded).
pub fn im1_record(function: &str, location: &str) -> Vec<u8> {
    let mut rec = Vec::with_capacity(60);
    crate::cm::BlockHeader::write(&mut rec, 0x0021, 54);
    rec.extend_from_slice(format!("{function:<32}{location:<22}").as_bytes());
    rec
}

// synthetic — replace by the Task 2 golden. PDEV record and request builders from
// docs/pdev-golden-frames.md §2 and the IODWriteReqHeader / IODReadReqHeader layouts
// that `cm::WriteReq::parse` / `cm::ReadReq::parse` read.

/// A `PDPortDataCheck` record (index `0x802B`, slot 0, subslot `0x8001`) with one expected
/// peer (§2.5): header, padding 2, SlotNumber, SubslotNumber, a `CheckPeers` sub-block
/// (NumberOfPeers, LengthPeerPortID + PeerPortID, LengthPeerChassisID + PeerChassisID, no
/// padding) and a `Checking MAUType` sub-block (`0x0010`).
pub fn synthetic_check_record(port_id: &str, chassis_id: &str) -> Vec<u8> {
    use crate::cm::BlockHeader;
    use crate::pdev::records::ty;
    let mut peers = vec![1u8, port_id.len() as u8];
    peers.extend_from_slice(port_id.as_bytes());
    peers.push(chassis_id.len() as u8);
    peers.extend_from_slice(chassis_id.as_bytes());
    let mut body = vec![0, 0]; // padding
    body.extend_from_slice(&0u16.to_be_bytes()); // SlotNumber
    body.extend_from_slice(&0x8001u16.to_be_bytes()); // SubslotNumber
    BlockHeader::write(&mut body, ty::CHECK_PEERS, peers.len() as u16);
    body.extend_from_slice(&peers);
    BlockHeader::write(&mut body, ty::CHECK_MAU_TYPE, 2);
    body.extend_from_slice(&0x0010u16.to_be_bytes());
    let mut out = Vec::new();
    BlockHeader::write(&mut out, ty::PD_PORT_DATA_CHECK, body.len() as u16);
    out.extend_from_slice(&body);
    out
}

/// One `IODWriteReqHeader` carrying `data` (a single-record Write, no MultipleWrite
/// container): seq, ARUUID, API 0, slot, subslot, padding, index, RecordDataLength,
/// 24 bytes padding, then the data.
pub fn synthetic_write_record(
    ar_uuid: crate::rpc::Uuid,
    slot: u16,
    subslot: u16,
    index: u16,
    data: &[u8],
) -> Vec<u8> {
    use crate::cm::{ty, BlockHeader};
    let mut b = Vec::with_capacity(64 + data.len());
    BlockHeader::write(&mut b, ty::IOD_WRITE_REQ_HEADER, 58);
    b.extend_from_slice(&1u16.to_be_bytes());
    ar_uuid.write(&mut b, crate::rpc::Drep::BIG);
    b.extend_from_slice(&0u32.to_be_bytes());
    b.extend_from_slice(&slot.to_be_bytes());
    b.extend_from_slice(&subslot.to_be_bytes());
    b.extend_from_slice(&[0, 0]);
    b.extend_from_slice(&index.to_be_bytes());
    b.extend_from_slice(&(data.len() as u32).to_be_bytes());
    b.extend_from_slice(&[0u8; 24]);
    b.extend_from_slice(data);
    b
}

/// One `IODReadReqHeader`: seq, ARUUID, API 0, slot, subslot, padding, index,
/// RecordDataLength `0x8000`, TargetARUUID (= `ar_uuid`), 8 bytes padding.
pub fn synthetic_read_req(
    ar_uuid: crate::rpc::Uuid,
    slot: u16,
    subslot: u16,
    index: u16,
) -> Vec<u8> {
    use crate::cm::{ty, BlockHeader};
    let mut b = Vec::with_capacity(64);
    BlockHeader::write(&mut b, ty::IOD_READ_REQ_HEADER, 58);
    b.extend_from_slice(&2u16.to_be_bytes());
    ar_uuid.write(&mut b, crate::rpc::Drep::BIG);
    b.extend_from_slice(&0u32.to_be_bytes());
    b.extend_from_slice(&slot.to_be_bytes());
    b.extend_from_slice(&subslot.to_be_bytes());
    b.extend_from_slice(&[0, 0]);
    b.extend_from_slice(&index.to_be_bytes());
    b.extend_from_slice(&0x8000u32.to_be_bytes());
    ar_uuid.write(&mut b, crate::rpc::Drep::BIG);
    b.extend_from_slice(&[0u8; 8]);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_skips_comments_and_whitespace() {
        assert_eq!(parse_hex("# c\n01 02\n  0a # tail\n"), vec![1, 2, 10]);
    }

    #[test]
    fn golden_files_have_expected_lengths() {
        for (name, len) in [
            ("ident_ok_pnet", 144),
            ("dcp_set_req", 64),
            ("dcp_set_res", 34),
            ("connect_req", 699),
            ("connect_res", 232),
            ("write_req", 486),
            ("write_res", 462),
            ("prmend_req", 174),
            ("prmend_res", 174),
            ("appready_req", 174),
            ("appready_res", 174),
        ] {
            assert_eq!(golden(name).len(), len, "{name}");
        }
    }

    #[test]
    fn rt_goldens_are_64_byte_tagged_rtc1_frames() {
        for name in [
            "rtc_dev_8000",
            "rtc_cpu_8001",
            "echo_cpu_8001",
            "echo_dev_8000",
        ] {
            let f = golden_rt(name);
            assert_eq!(f.len(), 64, "{name}");
            assert_eq!(&f[12..16], &[0x81, 0x00, 0xc0, 0x00], "{name} VLAN tag");
            assert_eq!(&f[16..18], &[0x88, 0x92], "{name} ethertype");
        }
    }

    #[test]
    fn every_alarm_golden_is_a_tagged_profinet_frame_or_rpc() {
        for name in [
            "alarm_process_notif",
            "alarm_ack_rta_high_cpu",
            "alarm_ack_high_cpu",
            "alarm_ack_rta_high_dev",
            "alarm_diag_notif",
            "alarm_ack_rta_low_cpu",
            "alarm_diag_ack_cpu",
            "alarm_ack_rta_low_dev",
            "alarm_diag_update_appears",
            "alarm_diag_update_others_remain",
            "alarm_diag_usi_disappears",
            "alarm_diag_std_remove",
            "alarm_err_rta_dev",
            "alarm_err_rta_cpu",
            "alarm_err_rta_cpu_removed",
            "alarm_err_rta_dev_removed_reply",
        ] {
            let f = golden_alarm(name);
            assert_eq!(&f[12..14], &[0x81, 0x00], "{name}: VLAN tag");
            assert_eq!(&f[16..18], &[0x88, 0x92], "{name}: EtherType");
            assert!(
                matches!(f[18..20], [0xfc, 0x01] | [0xfe, 0x01]),
                "{name}: FrameID"
            );
        }
        for name in [
            "im0_read_req",
            "im0_read_res",
            "im0_read_req_if",
            "im0_read_res_if",
        ] {
            let f = golden_alarm(name);
            assert_eq!(&f[12..14], &[0x08, 0x00], "{name}: IPv4");
        }
    }

    #[test]
    fn synthetic_connect_req_validates_against_pnet_sample() {
        use crate::cm::{validate, ConnectReq, DeviceModel};
        use crate::eth::MacAddr;
        let mac = MacAddr([0x8c, 0xf3, 0x19, 0xcd, 0x19, 0xf8]);
        let model = DeviceModel::pnet_sample(mac);
        let pdu = synthetic_connect_req(&model);
        let req = ConnectReq::parse(&pdu[SYNTH_BLOCKS_OFF..]).unwrap();
        let params = validate(&req, &model).unwrap();
        // §6b: 40 data bytes (padded) both directions.
        assert_eq!(params.input_cr.data_length, 40);
        assert_eq!(params.output_cr.data_length, 40);
        // §6b: bytes 0-2 = IOPS of the 3 DAP submodules, bytes 3,4 = slot 1 data + IOPS.
        let dap_offs: Vec<u16> = params.input_cr.io_data[..3]
            .iter()
            .map(|o| o.frame_offset)
            .collect();
        assert_eq!(dap_offs, vec![0, 1, 2]);
        let slot1 = params
            .input_cr
            .io_data
            .iter()
            .find(|o| o.slot == 1)
            .unwrap();
        assert_eq!(slot1.frame_offset, 3);
    }
}
