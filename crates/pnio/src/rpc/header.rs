//! DCE-RPC v4 connectionless (CL) header codec (80 bytes, byte order given by DREP).

use super::{Drep, RpcError, Uuid};
#[cfg(test)]
use super::{PNIO_CONTROLLER_INTERFACE, PNIO_DEVICE_INTERFACE};

/// DCE-RPC version this codec speaks; anything else is rejected as [`RpcError::BadVersion`].
const VERSION: u8 = 4;

/// `flags1` bit: this is the last (or only) fragment.
pub const FLAG1_LAST_FRAG: u8 = 0x02;
/// `flags1` bit: this PDU is a fragment of a multi-PDU transmission. Fragmented requests
/// are reassembled by [`Cm`](crate::cm::Cm); responses longer than one datagram are sent
/// fragmented.
pub const FLAG1_FRAG: u8 = 0x04;
/// `flags1` bit: no `fack` (fragment acknowledgement) requested.
pub const FLAG1_NO_FACK: u8 = 0x08;
/// `flags1` bit: the call is idempotent (safe to execute more than once).
pub const FLAG1_IDEMPOTENT: u8 = 0x20;

/// DCE-RPC `ptype` field: the PDU's role in the connectionless protocol. This crate
/// produces/consumes [`PacketType::Request`] and [`PacketType::Response`], sends and
/// accepts [`PacketType::Fack`] around fragmented calls, and tolerates the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketType {
    /// A call request.
    Request = 0,
    /// Liveness probe.
    Ping = 1,
    /// A call response.
    Response = 2,
    /// The call failed at the RPC runtime level.
    Fault = 3,
    /// The server is still working on the call (keep-alive).
    Working = 4,
    /// No call with this activity/sequence is known.
    Nocall = 5,
    /// The call was rejected.
    Reject = 6,
    /// Acknowledgement.
    Ack = 7,
    /// Cancel a connectionless call.
    ClCancel = 8,
    /// Fragment acknowledgement.
    Fack = 9,
    /// Acknowledgement of a cancel.
    CancelAck = 10,
}

impl PacketType {
    /// Decodes the `ptype` byte; unrecognized values are [`RpcError::UnsupportedPtype`].
    pub fn from_u8(b: u8) -> Result<PacketType, RpcError> {
        match b {
            0 => Ok(PacketType::Request),
            1 => Ok(PacketType::Ping),
            2 => Ok(PacketType::Response),
            3 => Ok(PacketType::Fault),
            4 => Ok(PacketType::Working),
            5 => Ok(PacketType::Nocall),
            6 => Ok(PacketType::Reject),
            7 => Ok(PacketType::Ack),
            8 => Ok(PacketType::ClCancel),
            9 => Ok(PacketType::Fack),
            10 => Ok(PacketType::CancelAck),
            other => Err(RpcError::UnsupportedPtype(other)),
        }
    }

    /// Encodes back to the wire `ptype` byte.
    pub fn to_u8(self) -> u8 {
        self as u8
    }
}

/// PNIO device interface opnum: which operation a Request PDU calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opnum {
    /// Establish an AR (Connect request).
    Connect = 0,
    /// Tear an AR down (Release request).
    Release = 1,
    /// Read a record (explicit Read request).
    Read = 2,
    /// Write one or more parameter records.
    Write = 3,
    /// PrmEnd / ApplicationReady / Release control exchange.
    Control = 4,
    /// Read a record implicitly (e.g. the CPU's periodic connection-monitoring probe).
    ReadImplicit = 5,
}

impl Opnum {
    /// Decodes the `opnum` field; `None` for a value this crate does not implement.
    pub fn from_u16(v: u16) -> Option<Opnum> {
        match v {
            0 => Some(Opnum::Connect),
            1 => Some(Opnum::Release),
            2 => Some(Opnum::Read),
            3 => Some(Opnum::Write),
            4 => Some(Opnum::Control),
            5 => Some(Opnum::ReadImplicit),
            _ => None,
        }
    }

    /// Encodes back to the wire `opnum` field.
    pub fn to_u16(self) -> u16 {
        self as u16
    }
}

/// The 80-byte DCE-RPC v4 connectionless header, PROFINET IO's PDU envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcHeader {
    /// This PDU's role (Request/Response/...); see [`PacketType`].
    pub ptype: PacketType,
    /// Flags byte 1: fragmentation and idempotency bits (see the `FLAG1_*` constants).
    pub flags1: u8,
    /// Flags byte 2, reserved by this crate (parsed and echoed back verbatim, not decoded).
    pub flags2: u8,
    /// Data representation (byte order) the rest of this PDU is encoded in.
    pub drep: Drep,
    /// High byte of the call's serial number.
    pub serial_hi: u8,
    /// Object UUID the call targets (the PNIO device's object UUID on a Connect request).
    pub object: Uuid,
    /// Interface UUID identifying which service is called (device or controller interface).
    pub interface: Uuid,
    /// Activity UUID grouping the calls of one client session.
    pub activity: Uuid,
    /// Server boot time, used for reboot detection (parsed, not enforced by this crate).
    pub server_boot: u32,
    /// Interface version (parsed, not enforced by this crate).
    pub if_version: u32,
    /// Per-activity monotonically increasing sequence number, used for duplicate detection.
    pub seq_num: u32,
    /// Which operation this call invokes; see [`Opnum`].
    pub opnum: u16,
    /// Interface hint (parsed, not used by this crate).
    pub ihint: u16,
    /// Activity hint (parsed, not used by this crate).
    pub ahint: u16,
    /// Length of this fragment's body in bytes.
    pub frag_len: u16,
    /// Fragment number: the PDU's index within a fragmented Request/Response (`0` when
    /// not fragmented); on a `fack`, the highest in-order fragment received (`0xFFFF` =
    /// none).
    pub frag_num: u16,
    /// Authentication protocol identifier; `0` = none.
    pub auth_proto: u8,
    /// Low byte of the call's serial number.
    pub serial_lo: u8,
}

impl RpcHeader {
    /// Fixed on-wire length of the DCE-RPC connectionless header, in bytes.
    pub const LEN: usize = 80;

    /// Parses the 80-byte header. Errors: [`RpcError::TooShort`] if `buf` is shorter
    /// than [`Self::LEN`]; [`RpcError::BadVersion`] if the version byte is not 4;
    /// [`RpcError::UnsupportedPtype`] via [`PacketType::from_u8`]; [`RpcError::Fragmented`]
    /// if a Request or Response has `frag_num != 0` without [`FLAG1_FRAG`] (inconsistent
    /// fragment fields). Fragments themselves (`FLAG1_FRAG` set) parse successfully; see
    /// [`RpcHeader::is_fragment`].
    pub fn parse(buf: &[u8]) -> Result<RpcHeader, RpcError> {
        if buf.len() < Self::LEN {
            return Err(RpcError::TooShort {
                need: Self::LEN,
                have: buf.len(),
            });
        }
        if buf[0] != VERSION {
            return Err(RpcError::BadVersion(buf[0]));
        }
        let ptype = PacketType::from_u8(buf[1])?;
        let flags1 = buf[2];
        let flags2 = buf[3];
        let drep = Drep::from_byte(buf[4]);
        let serial_hi = buf[7];
        let object = Uuid::read(&buf[8..24], drep).unwrap();
        let interface = Uuid::read(&buf[24..40], drep).unwrap();
        let activity = Uuid::read(&buf[40..56], drep).unwrap();
        let server_boot = drep.u32(&buf[56..60]);
        let if_version = drep.u32(&buf[60..64]);
        let seq_num = drep.u32(&buf[64..68]);
        let opnum = drep.u16(&buf[68..70]);
        let ihint = drep.u16(&buf[70..72]);
        let ahint = drep.u16(&buf[72..74]);
        let frag_len = drep.u16(&buf[74..76]);
        let frag_num = drep.u16(&buf[76..78]);
        let auth_proto = buf[78];
        let serial_lo = buf[79];

        // `frag_num` only means "fragment index" on Request/Response PDUs; a fack or a
        // nocall carries the highest in-order fragment received there, FRAG clear.
        if matches!(ptype, PacketType::Request | PacketType::Response)
            && frag_num != 0
            && flags1 & FLAG1_FRAG == 0
        {
            return Err(RpcError::Fragmented { frag_num, flags1 });
        }

        Ok(RpcHeader {
            ptype,
            flags1,
            flags2,
            drep,
            serial_hi,
            object,
            interface,
            activity,
            server_boot,
            if_version,
            seq_num,
            opnum,
            ihint,
            ahint,
            frag_len,
            frag_num,
            auth_proto,
            serial_lo,
        })
    }

    /// `true` if [`FLAG1_FRAG`] is set: this PDU is one fragment of a multi-PDU
    /// transmission (possibly the last, see [`RpcHeader::is_last_fragment`]).
    pub fn is_fragment(&self) -> bool {
        self.flags1 & FLAG1_FRAG != 0
    }

    /// `true` if [`FLAG1_LAST_FRAG`] is set: the last fragment of a multi-PDU transmission.
    pub fn is_last_fragment(&self) -> bool {
        self.flags1 & FLAG1_LAST_FRAG != 0
    }

    /// `true` unless [`FLAG1_NO_FACK`] is set: the sender of this fragment asks for a `fack`.
    pub fn wants_fack(&self) -> bool {
        self.flags1 & FLAG1_NO_FACK == 0
    }

    /// The 16-bit serial number (`serial_hi << 8 | serial_lo`) of this PDU transmission.
    pub fn serial(&self) -> u16 {
        u16::from(self.serial_hi) << 8 | u16::from(self.serial_lo)
    }

    /// This PDU's body: the `frag_len` bytes that follow the header in `buf` (the
    /// datagram the header was parsed from). Bytes past `frag_len` are not part of it.
    /// [`RpcError::TooShort`] if `buf` holds fewer than `LEN + frag_len` bytes.
    pub fn fragment_body<'a>(&self, buf: &'a [u8]) -> Result<&'a [u8], RpcError> {
        let end = Self::LEN + usize::from(self.frag_len);
        if buf.len() < end {
            return Err(RpcError::TooShort {
                need: end,
                have: buf.len(),
            });
        }
        Ok(&buf[Self::LEN..end])
    }

    /// Serializes the 80-byte header in its own `drep`'s byte order. Inverse of
    /// [`RpcHeader::parse`].
    pub fn write(&self, out: &mut Vec<u8>) {
        out.push(VERSION);
        out.push(self.ptype.to_u8());
        out.push(self.flags1);
        out.push(self.flags2);
        out.extend_from_slice(&self.drep.to_bytes());
        out.push(self.serial_hi);
        self.object.write(out, self.drep);
        self.interface.write(out, self.drep);
        self.activity.write(out, self.drep);
        self.drep.put_u32(out, self.server_boot);
        self.drep.put_u32(out, self.if_version);
        self.drep.put_u32(out, self.seq_num);
        self.drep.put_u16(out, self.opnum);
        self.drep.put_u16(out, self.ihint);
        self.drep.put_u16(out, self.ahint);
        self.drep.put_u16(out, self.frag_len);
        self.drep.put_u16(out, self.frag_num);
        out.push(self.auth_proto);
        out.push(self.serial_lo);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{golden, RPC_OFF};

    #[test]
    fn parse_connect_request_header_little_endian() {
        let f = golden("connect_req");
        let h = RpcHeader::parse(&f[RPC_OFF..]).unwrap();
        assert_eq!(h.ptype, PacketType::Request);
        assert_eq!(h.flags1, FLAG1_IDEMPOTENT);
        assert!(h.drep.little_endian);
        assert_eq!(h.object.to_string(), "dea00000-6c97-11d1-8271-000100020493");
        assert_eq!(h.interface, PNIO_DEVICE_INTERFACE);
        assert_eq!(
            h.activity.to_string(),
            "d2aca1ae-0032-1010-b058-ec1c5d61e73f"
        );
        assert_eq!(h.if_version, 1);
        assert_eq!(h.seq_num, 0);
        assert_eq!(h.opnum, Opnum::Connect.to_u16());
        assert_eq!((h.ihint, h.ahint), (0xffff, 0xffff));
        assert_eq!(h.frag_len, 577);
        assert_eq!(h.frag_num, 0);
    }

    #[test]
    fn parse_appready_request_header_big_endian() {
        let f = golden("appready_req");
        let h = RpcHeader::parse(&f[RPC_OFF..]).unwrap();
        assert!(!h.drep.little_endian);
        assert_eq!(h.interface, PNIO_CONTROLLER_INTERFACE);
        assert_eq!(h.object.to_string(), "dea00000-6c97-11d1-8271-1064010e002a");
        assert_eq!(h.opnum, 4);
        assert_eq!(h.frag_len, 52);
    }

    #[test]
    fn header_roundtrip_byte_exact_both_dreps() {
        for name in ["connect_req", "connect_res", "appready_req", "appready_res"] {
            let f = golden(name);
            let h = RpcHeader::parse(&f[RPC_OFF..]).unwrap();
            let mut out = Vec::new();
            h.write(&mut out);
            assert_eq!(out, &f[RPC_OFF..RPC_OFF + RpcHeader::LEN], "{name}");
        }
    }

    #[test]
    fn rejects_short_bad_version_and_fragments() {
        assert!(matches!(
            RpcHeader::parse(&[4u8; 10]),
            Err(RpcError::TooShort { need: 80, have: 10 })
        ));
        let mut f = golden("connect_req")[RPC_OFF..].to_vec();
        f[0] = 5;
        assert!(matches!(RpcHeader::parse(&f), Err(RpcError::BadVersion(5))));
        // A non-zero `frag_num` on a Request without the FRAG flag is inconsistent
        // (still rejected). A PDU *with* the FRAG flag is now accepted: see
        // `accepts_request_fragments` below.
        let mut f = golden("connect_req")[RPC_OFF..].to_vec();
        f[76] = 1; // frag_num (LE low byte)
        assert_eq!(
            RpcHeader::parse(&f),
            Err(RpcError::Fragmented {
                frag_num: 1,
                flags1: FLAG1_IDEMPOTENT
            })
        );
    }

    #[test]
    fn accepts_request_fragments() {
        let mut f = golden("connect_req")[RPC_OFF..].to_vec();
        f[2] |= FLAG1_FRAG;
        let h = RpcHeader::parse(&f).unwrap();
        assert!(h.is_fragment());
        assert!(!h.is_last_fragment());
        assert!(h.wants_fack());
        assert_eq!(h.frag_num, 0);

        // The flags of the controller that triggered fragment support: FRAG |
        // IDEMPOTENT (0x24), fragment 1, no NO_FACK -> a fack is requested.
        f[76] = 1;
        let h = RpcHeader::parse(&f).unwrap();
        assert_eq!((h.flags1, h.frag_num), (0x24, 1));
        assert!(h.is_fragment() && h.wants_fack());

        f[2] |= FLAG1_LAST_FRAG | FLAG1_NO_FACK;
        let h = RpcHeader::parse(&f).unwrap();
        assert!(h.is_last_fragment());
        assert!(!h.wants_fack());
    }

    #[test]
    fn fragment_header_roundtrips_byte_exact() {
        let mut f = golden("connect_req")[RPC_OFF..].to_vec();
        f[2] |= FLAG1_FRAG | FLAG1_LAST_FRAG;
        f[7] = 0x01; // serial_hi
        f[76..78].copy_from_slice(&0x0102u16.to_le_bytes()); // frag_num
        f[79] = 0x02; // serial_lo
        let h = RpcHeader::parse(&f).unwrap();
        assert_eq!(h.frag_num, 0x0102);
        assert_eq!(h.serial(), 0x0102);
        let mut out = Vec::new();
        h.write(&mut out);
        assert_eq!(out, &f[..RpcHeader::LEN]);
    }

    #[test]
    fn fack_with_frag_num_ffff_and_no_frag_flag_parses() {
        // A fack carries the highest in-order fragment received in `frag_num`
        // (0xFFFF = none) without the FRAG flag: not an inconsistent fragment.
        let mut f = golden("connect_req")[RPC_OFF..].to_vec();
        f[1] = PacketType::Fack.to_u8();
        f[2] = 0;
        f[76..78].copy_from_slice(&0xffffu16.to_le_bytes());
        let h = RpcHeader::parse(&f).unwrap();
        assert_eq!(h.ptype, PacketType::Fack);
        assert_eq!(h.frag_num, 0xffff);
        assert!(!h.is_fragment());
    }

    #[test]
    fn fragment_body_honours_frag_len() {
        let f = golden("connect_req")[RPC_OFF..].to_vec();
        let h = RpcHeader::parse(&f).unwrap();
        assert_eq!(h.fragment_body(&f).unwrap().len(), 577);
        let mut short = f.clone();
        short.truncate(RpcHeader::LEN + 100);
        assert_eq!(
            h.fragment_body(&short),
            Err(RpcError::TooShort {
                need: RpcHeader::LEN + 577,
                have: RpcHeader::LEN + 100
            })
        );
        // Trailing bytes past `frag_len` are not part of the fragment.
        let mut long = f.clone();
        long.extend_from_slice(&[0xaa; 4]);
        assert_eq!(h.fragment_body(&long).unwrap(), &f[RpcHeader::LEN..]);
    }

    #[test]
    fn packet_type_roundtrip_and_unknown() {
        assert_eq!(PacketType::from_u8(2), Ok(PacketType::Response));
        assert_eq!(PacketType::from_u8(42), Err(RpcError::UnsupportedPtype(42)));
        assert_eq!(PacketType::Fault.to_u8(), 3);
    }
}
