//! DCE-RPC connectionless fragmentation: reassembly of fragmented requests, the `fack`
//! PDU this device sends back, and the split of a long response body into fragments.
//!
//! Rules (DCE 1.1 RPC, Open Group C706, connectionless PDUs): the fragments of one call
//! share its `(activity, seq_num)`, carry [`FLAG1_FRAG`], are numbered by `frag_num`
//! from 0, and the last one also carries [`FLAG1_LAST_FRAG`]. The receiver of a
//! fragment without [`FLAG1_NO_FACK`] answers with a `fack` whose header `frag_num` is
//! the highest fragment received in order (`0xFFFF` if fragment 0 is missing), so
//! fragments received out of order are not acknowledged and the sender resends them.
//!
//! # Where this runs, and allocation
//!
//! Everything here is driven by [`Cm`](crate::cm::Cm) from the acyclic loop
//! ([`Device::step`](crate::device::Device::step)); nothing is used by the cyclic RT
//! thread. A reassembly buffer is a heap `Vec` allocated when fragment 0 of a call
//! arrives, grown as in-order fragments are appended (at most
//! [`MAX_REASSEMBLED_LEN`] bytes), and freed when the call completes, is superseded,
//! cancelled, evicted or times out. At most [`MAX_REASSEMBLIES`] calls are reassembled
//! at once, so the worst case is `MAX_REASSEMBLIES * MAX_REASSEMBLED_LEN` (288 KiB).

use std::net::IpAddr;
#[cfg(test)]
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use super::{Drep, PacketType, RpcHeader, Uuid, FLAG1_FRAG, FLAG1_LAST_FRAG, FLAG1_NO_FACK};

/// The size of a connectionless PDU (header + body) every DCE-RPC implementation must be
/// able to receive (`MustRecvFragSize`, 1464 for CL). Without a larger size negotiated,
/// a PDU must not be longer, so a response body longer than [`MAX_FRAG_BODY`] is sent
/// as several fragments.
pub(crate) const MUST_RECV_FRAG_SIZE: usize = 1464;

/// Largest PDU body sent in one datagram: [`MUST_RECV_FRAG_SIZE`] minus the 80-byte header.
pub(crate) const MAX_FRAG_BODY: usize = MUST_RECV_FRAG_SIZE - RpcHeader::LEN;

/// Cap on a reassembled request body (NDR header + PNIO blocks). Sized for the largest
/// request the Context Manager accepts: a (Multiple) Write of up to 64 KiB of record data
/// (`cm::ar`'s record cap) plus room for its NDR, IODWriteReqHeader and padding
/// (64 records x 68 bytes); 72 KiB.
pub(crate) const MAX_REASSEMBLED_LEN: usize = 72 * 1024;

/// Cap on the number of fragments of one call: [`MAX_REASSEMBLED_LEN`] / 64, i.e. a
/// sender is expected to fill at least 64 bytes per fragment (real ones send ~1.4 KB).
/// Keeps `frag_num` far from `u16::MAX` and from [`FACK_NONE`].
pub(crate) const MAX_FRAGMENTS: usize = MAX_REASSEMBLED_LEN / 64;

/// How many fragmented calls can be reassembled at the same time (fixed; when a new one
/// starts and all slots are taken, the oldest call of the same source is evicted, else
/// the oldest of all: see [`Reassembler::accept_from`]).
pub(crate) const MAX_REASSEMBLIES: usize = 4;

/// A partial request receiving no fragment for this long is dropped. A PROFINET sender
/// repeats an unacknowledged fragment up to three times, 2 s apart, before it gives the
/// call up, so after 4 x 2 s = 8 s of silence it has (same value as p-net's
/// `PF_CMRPC_CALL_TMO_IN_US`). The timer restarts on every fragment of the call.
pub(crate) const REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(8);

/// Receive window advertised in our `fack` bodies, in kilobytes (C706: "size in KB of
/// the receive window"). Advisory; non-zero so a sender that honours it never stalls.
pub(crate) const FACK_WINDOW_KB: u16 = 8;

/// `frag_num` of a `fack` sent when fragment 0 of the call has not been received.
pub(crate) const FACK_NONE: u16 = 0xffff;

/// The optional body of a connectionless `fack` PDU (C706, version 0 layout): `vers`,
/// one pad byte, `window_size`, `max_tsdu`, `max_frag_size`, `serial_num`,
/// `selack_len`, then `selack_len` 32-bit selective-acknowledgement masks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FackBody {
    /// Body version; this side sends `0`.
    pub vers: u8,
    /// Receive window of the fack's sender, in KB.
    pub window_size: u16,
    /// Largest transport data unit the fack's sender can receive.
    pub max_tsdu: u32,
    /// The fack sender's suggested maximum PDU size for this conversation.
    pub max_frag_size: u32,
    /// Serial number of the fragment transmission that induced this fack.
    pub serial_num: u16,
    /// Number of selective-acknowledgement masks that follow (`0` from this side).
    pub selack_len: u16,
}

impl FackBody {
    /// Length written by [`FackBody::write`]: the 16 fixed bytes plus the IDL's
    /// one-element `selack[1]` array (zero, since `selack_len = 0`), as the DCE
    /// reference implementation sends it.
    pub const LEN: usize = 20;
    /// Shortest body [`FackBody::parse`] accepts (no `selack` word).
    pub const MIN_LEN: usize = 16;

    /// The body this device sends: version 0, [`FACK_WINDOW_KB`], both sizes at
    /// [`MUST_RECV_FRAG_SIZE`] (this side receives into 1500-byte buffers and does not
    /// negotiate larger fragments), no selective acknowledgement.
    pub fn ours(serial_num: u16) -> FackBody {
        FackBody {
            vers: 0,
            window_size: FACK_WINDOW_KB,
            max_tsdu: MUST_RECV_FRAG_SIZE as u32,
            max_frag_size: MUST_RECV_FRAG_SIZE as u32,
            serial_num,
            selack_len: 0,
        }
    }

    /// Appends the [`FackBody::LEN`]-byte encoding in `drep`'s byte order.
    pub fn write(&self, out: &mut Vec<u8>, drep: Drep) {
        out.push(self.vers);
        out.push(0); // pad1
        drep.put_u16(out, self.window_size);
        drep.put_u32(out, self.max_tsdu);
        drep.put_u32(out, self.max_frag_size);
        drep.put_u16(out, self.serial_num);
        drep.put_u16(out, self.selack_len);
        drep.put_u32(out, 0); // selack[0]
    }

    /// Decodes a fack body; `None` if it is shorter than [`FackBody::MIN_LEN`] (a fack
    /// may legitimately have no body at all).
    pub fn parse(buf: &[u8], drep: Drep) -> Option<FackBody> {
        if buf.len() < Self::MIN_LEN {
            return None;
        }
        Some(FackBody {
            vers: buf[0],
            window_size: drep.u16(&buf[2..4]),
            max_tsdu: drep.u32(&buf[4..8]),
            max_frag_size: drep.u32(&buf[8..12]),
            serial_num: drep.u16(&buf[12..14]),
            selack_len: drep.u16(&buf[14..16]),
        })
    }
}

/// The `fack` PDU acknowledging fragments of the request `req` (the header of the
/// fragment that induced it): the call's object/interface/activity UUIDs, `seq_num` and
/// `opnum` echoed, `flags1 = 0`, the inducing fragment's serial number echoed in the
/// header and in the body, `frag_num` = `highest_in_order` (or [`FACK_NONE`]), and a
/// [`FackBody::ours`] body. Big-endian, like every PDU this device sends.
pub(crate) fn fack_pdu(req: &RpcHeader, highest_in_order: u16) -> Vec<u8> {
    let serial = req.serial();
    let header = RpcHeader {
        ptype: PacketType::Fack,
        flags1: 0,
        flags2: 0,
        drep: Drep::BIG,
        serial_hi: (serial >> 8) as u8,
        object: req.object,
        interface: req.interface,
        activity: req.activity,
        server_boot: 0,
        if_version: 1,
        seq_num: req.seq_num,
        opnum: req.opnum,
        ihint: 0xffff,
        ahint: 0xffff,
        frag_len: FackBody::LEN as u16,
        frag_num: highest_in_order,
        auth_proto: 0,
        serial_lo: serial as u8,
    };
    let mut pdu = Vec::with_capacity(RpcHeader::LEN + FackBody::LEN);
    header.write(&mut pdu);
    FackBody::ours(serial).write(&mut pdu, Drep::BIG);
    pdu
}

/// Splits `body` into PDUs of at most [`MAX_FRAG_BODY`] body bytes each, every one led
/// by `template` with `frag_len`/`frag_num`/serial/flags filled in.
///
/// A body that fits one datagram gives one PDU with `template`'s flags and serial
/// unchanged (frag_num 0), byte-identical to the unfragmented case. A longer one gives
/// fragments numbered from 0 with [`FLAG1_FRAG`] on all, [`FLAG1_LAST_FRAG`] on the
/// last, and [`FLAG1_NO_FACK`] on all but the last: the receiver facks only the end of
/// the blast, with the highest fragment it holds in order, and the sender resends from
/// there (see [`Cm`](crate::cm::Cm)'s handling of an incoming fack).
///
/// The serial number of each fragment is its fragment number, which numbers the
/// first transmission of the call's fragments 0..n. C706 gives every transmission of a
/// fragment its own serial number, so a resent fragment is relabelled with the call's
/// next one by [`set_serial`]; the fack handling relies on `frag_num`, never on the
/// serial being the fragment's index.
pub(crate) fn fragment_pdus(template: &RpcHeader, body: &[u8]) -> Vec<Vec<u8>> {
    if body.len() <= MAX_FRAG_BODY {
        let mut h = template.clone();
        h.frag_len = body.len() as u16;
        h.frag_num = 0;
        let mut pdu = Vec::with_capacity(RpcHeader::LEN + body.len());
        h.write(&mut pdu);
        pdu.extend_from_slice(body);
        return vec![pdu];
    }
    let n = body.len().div_ceil(MAX_FRAG_BODY);
    body.chunks(MAX_FRAG_BODY)
        .enumerate()
        .map(|(i, chunk)| {
            let last = i + 1 == n;
            let mut h = template.clone();
            h.flags1 = (template.flags1 & !(FLAG1_NO_FACK | FLAG1_LAST_FRAG)) | FLAG1_FRAG;
            h.flags1 |= if last { FLAG1_LAST_FRAG } else { FLAG1_NO_FACK };
            h.frag_len = chunk.len() as u16;
            h.frag_num = i as u16;
            h.serial_hi = (i >> 8) as u8;
            h.serial_lo = i as u8;
            let mut pdu = Vec::with_capacity(RpcHeader::LEN + chunk.len());
            h.write(&mut pdu);
            pdu.extend_from_slice(chunk);
            pdu
        })
        .collect()
}

/// Overwrites the serial number of the encoded PDU `pdu` (`serial_hi` at byte 7,
/// `serial_lo` at byte 79, single bytes whatever the data representation). A buffer
/// shorter than a header is left unchanged.
pub(crate) fn set_serial(pdu: &mut [u8], serial: u16) {
    if pdu.len() >= RpcHeader::LEN {
        let [hi, lo] = serial.to_be_bytes();
        pdu[7] = hi;
        pdu[RpcHeader::LEN - 1] = lo;
    }
}

/// What [`Reassembler::accept_from`] made of one fragment.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FragOutcome {
    /// The call is not complete yet. `fack` is the `frag_num` to acknowledge (the
    /// highest fragment held in order, [`FACK_NONE`] if none) when a fack must be sent:
    /// the fragment asked for one, or it revealed a gap.
    Pending {
        /// `frag_num` for the fack to send, if one is due.
        fack: Option<u16>,
    },
    /// The last fragment arrived in order: the whole request body (NDR header + PNIO
    /// blocks), and how many fragments it was made of. The response that follows
    /// acknowledges the last fragment, so no fack is due.
    Complete {
        /// The reassembled body.
        body: Vec<u8>,
        /// Number of fragments it was assembled from.
        fragments: u16,
    },
    /// The fragment cannot be used and any partial state of its call was dropped.
    Dropped {
        /// Why, for the log.
        reason: &'static str,
    },
}

/// One call being reassembled.
#[derive(Debug)]
struct Partial {
    /// IP address the call's fragments come from.
    src: IpAddr,
    activity: Uuid,
    seq: u32,
    opnum: u16,
    drep: Drep,
    /// The next `frag_num` expected; also the number of fragments held.
    next: u16,
    body: Vec<u8>,
    last_rx: Instant,
}

/// `a` is a later sequence number than `b` (serial-number arithmetic: wraps at 2^32).
fn seq_newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// Reassembles fragmented requests, per `(activity, seq_num)`, in fixed, small state
/// (see the module docs for limits and allocation).
#[derive(Debug)]
pub(crate) struct Reassembler {
    partials: Vec<Partial>,
}

impl Default for Reassembler {
    fn default() -> Self {
        Reassembler::new()
    }
}

impl Reassembler {
    /// No call in progress.
    pub fn new() -> Reassembler {
        Reassembler {
            partials: Vec::with_capacity(MAX_REASSEMBLIES),
        }
    }

    /// Number of calls currently being reassembled.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.partials.len()
    }

    /// [`Reassembler::accept_from`] with every fragment from one and the same source.
    #[cfg(test)]
    pub fn accept(&mut self, h: &RpcHeader, frag: &[u8], now: Instant) -> FragOutcome {
        self.accept_from(h, frag, IpAddr::V4(Ipv4Addr::UNSPECIFIED), now)
    }

    /// Feeds one request fragment: `h` its header (with [`FLAG1_FRAG`] set), `frag` its
    /// body (`frag_len` bytes) and `src` the IP address it came from. A call is
    /// identified by `(src, activity, seq_num)`: a fragment from another host does not
    /// join, or drop, a call in progress.
    ///
    /// When all [`MAX_REASSEMBLIES`] slots are taken, a new call evicts the oldest call
    /// of its own source, and the globally oldest only if its source holds none. So a
    /// host opening many calls (under new activity UUIDs) recycles its own slots and
    /// cannot push out another host's call in progress. This is not authentication:
    /// the protocol has none, and a host that sends from the controller's address
    /// (spoofed), or that knows the controller's activity UUID and sends a request
    /// with a newer `seq_num` or a `cancel` for it, can still drop that call.
    pub fn accept_from(
        &mut self,
        h: &RpcHeader,
        frag: &[u8],
        src: IpAddr,
        now: Instant,
    ) -> FragOutcome {
        self.expire(now);
        if self
            .partials
            .iter()
            .any(|p| p.activity == h.activity && seq_newer(p.seq, h.seq_num))
        {
            return FragOutcome::Dropped {
                reason: "fragment of a call older than the one in progress on its activity",
            };
        }
        self.note_request(h.activity, h.seq_num);

        let idx = match self
            .partials
            .iter()
            .position(|p| p.src == src && p.activity == h.activity && p.seq == h.seq_num)
        {
            Some(i) => i,
            None if h.frag_num != 0 => {
                // Fragment 0 never arrived (or its call was dropped): hold nothing, ask
                // for everything from the start.
                return FragOutcome::Pending {
                    fack: Some(FACK_NONE),
                };
            }
            None => {
                if self.partials.len() >= MAX_REASSEMBLIES {
                    self.evict_for(src);
                }
                self.partials.push(Partial {
                    src,
                    activity: h.activity,
                    seq: h.seq_num,
                    opnum: h.opnum,
                    drep: h.drep,
                    next: 0,
                    body: Vec::new(),
                    last_rx: now,
                });
                self.partials.len() - 1
            }
        };

        let p = &mut self.partials[idx];
        if p.drep != h.drep || p.opnum != h.opnum {
            self.partials.remove(idx);
            return FragOutcome::Dropped {
                reason: "fragment's data representation or opnum differs from fragment 0's",
            };
        }
        p.last_rx = now;
        if h.frag_num < p.next {
            // Duplicate / retransmission: acknowledge again, do not append.
            return FragOutcome::Pending {
                fack: h.wants_fack().then_some(p.next - 1),
            };
        }
        if h.frag_num > p.next {
            // Gap: not appended; the fack tells the sender where to resume.
            return FragOutcome::Pending {
                fack: Some(p.next.wrapping_sub(1)),
            };
        }
        if p.body.len() + frag.len() > MAX_REASSEMBLED_LEN {
            self.partials.remove(idx);
            return FragOutcome::Dropped {
                reason: "reassembled request would exceed the 72 KiB limit",
            };
        }
        if frag.is_empty() && !h.is_last_fragment() {
            self.partials.remove(idx);
            return FragOutcome::Dropped {
                reason: "empty fragment that is not the last one",
            };
        }
        let next = match p.next.checked_add(1) {
            Some(n) if usize::from(n) <= MAX_FRAGMENTS => n,
            _ => {
                self.partials.remove(idx);
                return FragOutcome::Dropped {
                    reason: "call made of too many fragments",
                };
            }
        };
        p.body.extend_from_slice(frag);
        p.next = next;
        if h.is_last_fragment() {
            let p = self.partials.remove(idx);
            return FragOutcome::Complete {
                body: p.body,
                fragments: p.next,
            };
        }
        FragOutcome::Pending {
            fack: h.wants_fack().then_some(h.frag_num),
        }
    }

    /// Makes room for a new call from `src`: drops the oldest call from `src`, or the
    /// oldest of all if `src` holds none.
    fn evict_for(&mut self, src: IpAddr) {
        let oldest = |same_src: bool| {
            (0..self.partials.len())
                .filter(|&i| !same_src || self.partials[i].src == src)
                .min_by_key(|&i| self.partials[i].last_rx)
        };
        let Some(victim) = oldest(true).or_else(|| oldest(false)) else {
            return;
        };
        let p = self.partials.remove(victim);
        log::warn!(
            "RPC reassembly: {MAX_REASSEMBLIES} calls in progress, a new call from {src} \
             evicts activity {} seq_num {} from {} ({} fragments, {} bytes)",
            p.activity,
            p.seq,
            p.src,
            p.next,
            p.body.len()
        );
    }

    /// A request `(activity, seq_num)` arrived: a partial call of the same activity with
    /// an older sequence number has been given up by its sender and is dropped.
    pub fn note_request(&mut self, activity: Uuid, seq_num: u32) {
        self.partials.retain(|p| {
            let stale = p.activity == activity && seq_newer(seq_num, p.seq);
            if stale {
                log::debug!(
                    "RPC reassembly: activity {} seq_num {} superseded by seq_num {seq_num}, \
                     dropping {} fragments",
                    p.activity,
                    p.seq,
                    p.next
                );
            }
            !stale
        });
    }

    /// Drops the partial call `(activity, seq_num)` (its sender cancelled it); `true` if
    /// there was one.
    pub fn cancel(&mut self, activity: Uuid, seq_num: u32) -> bool {
        let before = self.partials.len();
        self.partials
            .retain(|p| !(p.activity == activity && p.seq == seq_num));
        self.partials.len() != before
    }

    /// Drops every partial call that has received no fragment for [`REASSEMBLY_TIMEOUT`].
    pub fn expire(&mut self, now: Instant) {
        self.partials.retain(|p| {
            let alive = now.saturating_duration_since(p.last_rx) < REASSEMBLY_TIMEOUT;
            if !alive {
                log::info!(
                    "RPC reassembly: activity {} seq_num {} timed out after {} fragments \
                     ({} bytes), dropped",
                    p.activity,
                    p.seq,
                    p.next,
                    p.body.len()
                );
            }
            alive
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::{FLAG1_IDEMPOTENT, PNIO_DEVICE_INTERFACE};
    use std::net::IpAddr;

    fn act(n: u8) -> Uuid {
        Uuid([n; 16])
    }

    fn hdr(activity: Uuid, seq: u32, frag_num: u16, last: bool, no_fack: bool) -> RpcHeader {
        let mut flags1 = FLAG1_FRAG | FLAG1_IDEMPOTENT;
        if last {
            flags1 |= FLAG1_LAST_FRAG;
        }
        if no_fack {
            flags1 |= FLAG1_NO_FACK;
        }
        RpcHeader {
            ptype: PacketType::Request,
            flags1,
            flags2: 0,
            drep: Drep::LITTLE,
            serial_hi: 0,
            object: Uuid([0xde; 16]),
            interface: PNIO_DEVICE_INTERFACE,
            activity,
            server_boot: 0,
            if_version: 1,
            seq_num: seq,
            opnum: 0,
            ihint: 0xffff,
            ahint: 0xffff,
            frag_len: 0,
            frag_num,
            auth_proto: 0,
            serial_lo: frag_num as u8,
        }
    }

    fn pending(fack: Option<u16>) -> FragOutcome {
        FragOutcome::Pending { fack }
    }

    #[test]
    fn fack_body_layout_big_endian() {
        let mut out = Vec::new();
        FackBody::ours(0x0102).write(&mut out, Drep::BIG);
        assert_eq!(
            out,
            [
                0x00, 0x00, // vers 0, pad
                0x00, 0x08, // window_size 8 KB
                0x00, 0x00, 0x05, 0xb8, // max_tsdu 1464
                0x00, 0x00, 0x05, 0xb8, // max_frag_size 1464
                0x01, 0x02, // serial_num
                0x00, 0x00, // selack_len 0
                0x00, 0x00, 0x00, 0x00, // selack[0]
            ]
        );
        assert_eq!(out.len(), FackBody::LEN);
    }

    #[test]
    fn fack_body_parse_roundtrip_and_short_bodies() {
        for drep in [Drep::BIG, Drep::LITTLE] {
            let b = FackBody::ours(7);
            let mut out = Vec::new();
            b.write(&mut out, drep);
            assert_eq!(FackBody::parse(&out, drep), Some(b));
            assert_eq!(FackBody::parse(&out[..16], drep), Some(b));
        }
        assert_eq!(FackBody::parse(&[0; 15], Drep::BIG), None);
        assert_eq!(FackBody::parse(&[], Drep::BIG), None);
    }

    #[test]
    fn fack_pdu_echoes_the_call_and_acknowledges_the_given_fragment() {
        let mut req = hdr(act(1), 42, 1, false, false);
        req.serial_hi = 0;
        req.serial_lo = 1;
        req.opnum = 3;
        let pdu = fack_pdu(&req, 1);
        assert_eq!(pdu.len(), RpcHeader::LEN + FackBody::LEN);
        let h = RpcHeader::parse(&pdu).unwrap();
        assert_eq!(h.ptype, PacketType::Fack);
        assert_eq!(h.flags1, 0);
        assert_eq!(h.drep, Drep::BIG);
        assert_eq!(
            (h.object, h.interface, h.activity),
            (req.object, req.interface, req.activity)
        );
        assert_eq!((h.seq_num, h.opnum), (42, 3));
        assert_eq!((h.frag_num, h.frag_len, h.serial()), (1, 20, 1));
        let body = FackBody::parse(&pdu[RpcHeader::LEN..], Drep::BIG).unwrap();
        assert_eq!(body, FackBody::ours(1));
        // frag_num 0xFFFF: fragment 0 not received.
        let h = RpcHeader::parse(&fack_pdu(&req, FACK_NONE)).unwrap();
        assert_eq!(h.frag_num, 0xffff);
    }

    #[test]
    fn in_order_fragments_complete_with_a_fack_for_each_but_the_last() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        let a = act(1);
        assert_eq!(
            r.accept(&hdr(a, 0, 0, false, false), b"abc", t),
            pending(Some(0))
        );
        assert_eq!(
            r.accept(&hdr(a, 0, 1, false, false), b"def", t),
            pending(Some(1))
        );
        assert_eq!(
            r.accept(&hdr(a, 0, 2, true, false), b"gh", t),
            FragOutcome::Complete {
                body: b"abcdefgh".to_vec(),
                fragments: 3
            }
        );
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn no_fack_fragments_are_not_acknowledged() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        assert_eq!(
            r.accept(&hdr(act(1), 0, 0, false, true), b"a", t),
            pending(None)
        );
        assert_eq!(
            r.accept(&hdr(act(1), 0, 0, false, true), b"a", t),
            pending(None)
        );
    }

    #[test]
    fn a_single_fragment_marked_last_completes_at_once() {
        let mut r = Reassembler::new();
        assert_eq!(
            r.accept(&hdr(act(1), 0, 0, true, false), b"x", Instant::now()),
            FragOutcome::Complete {
                body: b"x".to_vec(),
                fragments: 1
            }
        );
    }

    #[test]
    fn duplicates_are_acknowledged_again_not_appended() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        let a = act(1);
        assert_eq!(
            r.accept(&hdr(a, 0, 0, false, false), b"ab", t),
            pending(Some(0))
        );
        assert_eq!(
            r.accept(&hdr(a, 0, 0, false, false), b"ab", t),
            pending(Some(0))
        );
        assert_eq!(
            r.accept(&hdr(a, 0, 1, false, false), b"cd", t),
            pending(Some(1))
        );
        // A retransmitted fragment 0 now acknowledges the highest in-order one (1).
        assert_eq!(
            r.accept(&hdr(a, 0, 0, false, false), b"ab", t),
            pending(Some(1))
        );
        assert_eq!(
            r.accept(&hdr(a, 0, 2, true, false), b"e", t),
            FragOutcome::Complete {
                body: b"abcde".to_vec(),
                fragments: 3
            }
        );
    }

    #[test]
    fn a_gap_is_not_appended_and_acknowledges_the_highest_in_order_fragment() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        let a = act(1);
        assert_eq!(
            r.accept(&hdr(a, 0, 0, false, false), b"ab", t),
            pending(Some(0))
        );
        // Fragment 2 before 1, even with NO_FACK: fack 0 so the sender resends 1.
        assert_eq!(
            r.accept(&hdr(a, 0, 2, true, true), b"e", t),
            pending(Some(0))
        );
        assert_eq!(
            r.accept(&hdr(a, 0, 1, false, false), b"cd", t),
            pending(Some(1))
        );
        assert_eq!(
            r.accept(&hdr(a, 0, 2, true, false), b"e", t),
            FragOutcome::Complete {
                body: b"abcde".to_vec(),
                fragments: 3
            }
        );
    }

    #[test]
    fn a_fragment_without_fragment_0_holds_nothing_and_facks_ffff() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        assert_eq!(
            r.accept(&hdr(act(1), 0, 1, false, false), b"cd", t),
            pending(Some(FACK_NONE))
        );
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn overflow_drops_the_call() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        let a = act(1);
        let chunk = vec![0u8; MAX_FRAG_BODY];
        let full = MAX_REASSEMBLED_LEN / MAX_FRAG_BODY; // fragments that still fit
        for i in 0..full {
            assert_eq!(
                r.accept(&hdr(a, 0, i as u16, false, false), &chunk, t),
                pending(Some(i as u16))
            );
        }
        assert!(matches!(
            r.accept(&hdr(a, 0, full as u16, false, false), &chunk, t),
            FragOutcome::Dropped { .. }
        ));
        assert_eq!(r.len(), 0);
        // What follows of that call no longer has fragment 0.
        assert_eq!(
            r.accept(&hdr(a, 0, full as u16 + 1, true, false), &chunk, t),
            pending(Some(FACK_NONE))
        );
    }

    #[test]
    fn an_empty_non_last_fragment_drops_the_call() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        let a = act(1);
        assert_eq!(
            r.accept(&hdr(a, 0, 0, false, false), &[1, 2, 3], t),
            pending(Some(0))
        );
        assert!(matches!(
            r.accept(&hdr(a, 0, 1, false, false), &[], t),
            FragOutcome::Dropped { .. }
        ));
        assert_eq!(r.len(), 0);
        // An empty non-last first fragment holds nothing either.
        assert!(matches!(
            r.accept(&hdr(act(2), 0, 0, false, false), &[], t),
            FragOutcome::Dropped { .. }
        ));
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn too_many_tiny_fragments_drop_the_call() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        let a = act(1);
        let mut dropped = false;
        // Far past the cap and past u16::MAX: must never panic or wrap.
        for i in 0..70_000u32 {
            let fn_ = (i % 0x1_0000) as u16;
            match r.accept(&hdr(a, 0, fn_, false, true), &[0], t) {
                FragOutcome::Dropped { .. } => {
                    dropped = true;
                    assert_eq!(i as usize, MAX_FRAGMENTS);
                    break;
                }
                other => assert_eq!(other, pending(None)),
            }
        }
        assert!(dropped);
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn a_silent_call_times_out_and_each_fragment_restarts_the_timer() {
        let mut r = Reassembler::new();
        let t0 = Instant::now();
        let a = act(1);
        r.accept(&hdr(a, 0, 0, false, false), b"a", t0);
        let t1 = t0 + Duration::from_secs(5);
        assert_eq!(
            r.accept(&hdr(a, 0, 1, false, false), b"b", t1),
            pending(Some(1))
        );
        let t2 = t1 + Duration::from_secs(5);
        assert_eq!(
            r.accept(&hdr(a, 0, 2, true, false), b"c", t2),
            FragOutcome::Complete {
                body: b"abc".to_vec(),
                fragments: 3
            }
        );

        r.accept(&hdr(a, 1, 0, false, false), b"a", t2);
        r.expire(t2 + REASSEMBLY_TIMEOUT - Duration::from_millis(1));
        assert_eq!(r.len(), 1);
        r.expire(t2 + REASSEMBLY_TIMEOUT);
        assert_eq!(r.len(), 0);
        // A late fragment of the expired call finds no fragment 0.
        assert_eq!(
            r.accept(&hdr(a, 1, 1, true, false), b"b", t2 + REASSEMBLY_TIMEOUT),
            pending(Some(FACK_NONE))
        );
    }

    #[test]
    fn two_activities_interleaved() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        let (a, b) = (act(1), act(2));
        assert_eq!(
            r.accept(&hdr(a, 5, 0, false, false), b"A0", t),
            pending(Some(0))
        );
        assert_eq!(
            r.accept(&hdr(b, 5, 0, false, false), b"B0", t),
            pending(Some(0))
        );
        assert_eq!(
            r.accept(&hdr(a, 5, 1, true, false), b"A1", t),
            FragOutcome::Complete {
                body: b"A0A1".to_vec(),
                fragments: 2
            }
        );
        assert_eq!(
            r.accept(&hdr(b, 5, 1, true, false), b"B1", t),
            FragOutcome::Complete {
                body: b"B0B1".to_vec(),
                fragments: 2
            }
        );
    }

    #[test]
    fn a_new_sequence_number_supersedes_and_an_older_one_is_dropped() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        let a = act(1);
        r.accept(&hdr(a, 1, 0, false, false), b"old", t);
        assert_eq!(
            r.accept(&hdr(a, 2, 0, false, false), b"new", t),
            pending(Some(0))
        );
        assert_eq!(r.len(), 1);
        // A late fragment of seq 1 neither restarts it nor disturbs seq 2.
        assert!(matches!(
            r.accept(&hdr(a, 1, 1, true, false), b"x", t),
            FragOutcome::Dropped { .. }
        ));
        assert_eq!(
            r.accept(&hdr(a, 2, 1, true, false), b"!", t),
            FragOutcome::Complete {
                body: b"new!".to_vec(),
                fragments: 2
            }
        );
        // An unfragmented request with a newer seq_num drops a partial call too.
        r.accept(&hdr(a, 3, 0, false, false), b"p", t);
        r.note_request(a, 4);
        assert_eq!(r.len(), 0);
        // Sequence numbers compare modulo 2^32.
        r.accept(&hdr(a, u32::MAX, 0, false, false), b"p", t);
        r.note_request(a, 0);
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn slots_are_bounded_and_the_oldest_is_evicted() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        for i in 0..MAX_REASSEMBLIES as u8 {
            r.accept(
                &hdr(act(i), 0, 0, false, false),
                b"x",
                t + Duration::from_millis(u64::from(i)),
            );
        }
        assert_eq!(r.len(), MAX_REASSEMBLIES);
        r.accept(
            &hdr(act(99), 0, 0, false, false),
            b"x",
            t + Duration::from_secs(1),
        );
        assert_eq!(r.len(), MAX_REASSEMBLIES);
        // act(0) was the oldest: its next fragment finds no fragment 0.
        assert_eq!(
            r.accept(
                &hdr(act(0), 0, 1, true, false),
                b"y",
                t + Duration::from_secs(1)
            ),
            pending(Some(FACK_NONE))
        );
        // act(1) survived.
        assert!(matches!(
            r.accept(
                &hdr(act(1), 0, 1, true, false),
                b"y",
                t + Duration::from_secs(1)
            ),
            FragOutcome::Complete { .. }
        ));
    }

    fn ip(n: u8) -> IpAddr {
        IpAddr::V4(std::net::Ipv4Addr::new(172, 16, 2, n))
    }

    #[test]
    fn a_second_source_cannot_evict_the_first_sources_partial_call() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        let (ctrl, other) = (ip(100), ip(77));
        r.accept_from(&hdr(act(1), 0, 0, false, false), b"a", ctrl, t);
        // Another host keeps opening calls under new activities, all later than the
        // first source's partial call: the table is full after 3 of them, and from then
        // on each new one evicts that host's own oldest call.
        for i in 0..4 * MAX_REASSEMBLIES as u8 {
            let at = t + Duration::from_millis(u64::from(i) + 1);
            assert_eq!(
                r.accept_from(&hdr(act(10 + i), 0, 0, false, false), b"x", other, at),
                pending(Some(0))
            );
            assert_eq!(r.len(), MAX_REASSEMBLIES.min(usize::from(i) + 2));
        }
        assert_eq!(
            r.accept_from(&hdr(act(1), 0, 1, true, false), b"b", ctrl, t),
            FragOutcome::Complete {
                body: b"ab".to_vec(),
                fragments: 2
            }
        );
        // The other host's newest calls are the ones kept.
        let newest = 10 + 4 * MAX_REASSEMBLIES as u8 - 1;
        assert!(matches!(
            r.accept_from(&hdr(act(newest), 0, 1, true, false), b"y", other, t),
            FragOutcome::Complete { .. }
        ));
    }

    #[test]
    fn a_newcomer_whose_source_holds_no_call_evicts_the_globally_oldest() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        for i in 0..MAX_REASSEMBLIES as u8 {
            let at = t + Duration::from_millis(u64::from(i));
            r.accept_from(&hdr(act(10 + i), 0, 0, false, false), b"x", ip(77), at);
        }
        let later = t + Duration::from_secs(1);
        r.accept_from(&hdr(act(1), 0, 0, false, false), b"a", ip(100), later);
        assert_eq!(r.len(), MAX_REASSEMBLIES);
        // act(10), the oldest, was evicted; act(11) survived.
        assert_eq!(
            r.accept_from(&hdr(act(10), 0, 1, true, false), b"y", ip(77), later),
            pending(Some(FACK_NONE))
        );
        assert!(matches!(
            r.accept_from(&hdr(act(11), 0, 1, true, false), b"y", ip(77), later),
            FragOutcome::Complete { .. }
        ));
    }

    #[test]
    fn a_fragment_from_another_source_does_not_join_a_partial_call() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        r.accept_from(&hdr(act(1), 0, 0, false, false), b"a", ip(100), t);
        // Same call, another host: it holds no fragment 0 of its own, and a different
        // drep from it does not drop the first host's call.
        let mut h = hdr(act(1), 0, 1, true, false);
        h.drep = Drep::BIG;
        assert_eq!(r.accept_from(&h, b"x", ip(77), t), pending(Some(FACK_NONE)));
        assert_eq!(
            r.accept_from(&hdr(act(1), 0, 1, true, false), b"b", ip(100), t),
            FragOutcome::Complete {
                body: b"ab".to_vec(),
                fragments: 2
            }
        );
    }

    #[test]
    fn a_fragment_with_another_drep_or_opnum_drops_the_call() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        r.accept(&hdr(act(1), 0, 0, false, false), b"a", t);
        let mut h = hdr(act(1), 0, 1, true, false);
        h.drep = Drep::BIG;
        assert!(matches!(r.accept(&h, b"b", t), FragOutcome::Dropped { .. }));
        assert_eq!(r.len(), 0);
        r.accept(&hdr(act(1), 0, 0, false, false), b"a", t);
        let mut h = hdr(act(1), 0, 1, true, false);
        h.opnum = 3;
        assert!(matches!(r.accept(&h, b"b", t), FragOutcome::Dropped { .. }));
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn cancel_drops_the_call() {
        let mut r = Reassembler::new();
        let t = Instant::now();
        r.accept(&hdr(act(1), 7, 0, false, false), b"a", t);
        assert!(!r.cancel(act(1), 8));
        assert!(r.cancel(act(1), 7));
        assert_eq!(r.len(), 0);
    }

    fn response_template() -> RpcHeader {
        let mut h = hdr(act(1), 3, 0, false, false);
        h.ptype = PacketType::Response;
        h.flags1 = FLAG1_IDEMPOTENT | FLAG1_NO_FACK;
        h.drep = Drep::BIG;
        h.serial_lo = 0;
        h
    }

    #[test]
    fn a_body_that_fits_gives_one_unfragmented_pdu() {
        let t = response_template();
        let body = vec![0x5a; MAX_FRAG_BODY];
        let pdus = fragment_pdus(&t, &body);
        assert_eq!(pdus.len(), 1);
        assert_eq!(pdus[0].len(), MUST_RECV_FRAG_SIZE);
        let h = RpcHeader::parse(&pdus[0]).unwrap();
        assert_eq!(h.flags1, FLAG1_IDEMPOTENT | FLAG1_NO_FACK);
        assert_eq!((h.frag_num, h.frag_len, h.serial()), (0, 1384, 0));
    }

    #[test]
    fn a_long_body_is_split_into_numbered_fragments() {
        let t = response_template();
        let body: Vec<u8> = (0..3000u32).map(|i| i as u8).collect();
        let pdus = fragment_pdus(&t, &body);
        assert_eq!(pdus.len(), 3);
        let mut joined = Vec::new();
        for (i, pdu) in pdus.iter().enumerate() {
            assert!(pdu.len() <= MUST_RECV_FRAG_SIZE);
            let h = RpcHeader::parse(pdu).unwrap();
            assert_eq!(h.ptype, PacketType::Response);
            assert_eq!((h.frag_num, h.serial()), (i as u16, i as u16));
            assert_eq!((h.activity, h.seq_num), (t.activity, t.seq_num));
            let expected = if i == 2 {
                FLAG1_IDEMPOTENT | FLAG1_FRAG | FLAG1_LAST_FRAG
            } else {
                FLAG1_IDEMPOTENT | FLAG1_FRAG | FLAG1_NO_FACK
            };
            assert_eq!(h.flags1, expected, "fragment {i}");
            joined.extend_from_slice(h.fragment_body(pdu).unwrap());
        }
        assert_eq!(joined, body);
        assert_eq!(
            RpcHeader::parse(&pdus[2]).unwrap().frag_len as usize,
            3000 - 2 * MAX_FRAG_BODY
        );
    }

    #[test]
    fn set_serial_relabels_only_the_serial_bytes() {
        let pdus = fragment_pdus(&response_template(), &[0x5a; 2000]);
        let mut p = pdus[1].clone();
        set_serial(&mut p, 0x0102);
        let h = RpcHeader::parse(&p).unwrap();
        assert_eq!((h.serial(), h.frag_num), (0x0102, 1));
        let mut back = p.clone();
        set_serial(&mut back, 1);
        assert_eq!(back, pdus[1]);
        let mut short = vec![0u8; 10];
        set_serial(&mut short, 7);
        assert_eq!(short, [0u8; 10]);
    }

    #[test]
    fn response_fragmentation_boundaries() {
        let t = response_template();
        for (len, sizes) in [
            (MAX_FRAG_BODY + 1, vec![MAX_FRAG_BODY, 1]),
            (2 * MAX_FRAG_BODY, vec![MAX_FRAG_BODY, MAX_FRAG_BODY]),
        ] {
            assert!(len == 1385 || len == 2768);
            let body = vec![0xa5; len];
            let pdus = fragment_pdus(&t, &body);
            assert_eq!(pdus.len(), 2, "body of {len} bytes");
            for (i, pdu) in pdus.iter().enumerate() {
                let h = RpcHeader::parse(pdu).unwrap();
                assert_eq!(h.frag_len as usize, sizes[i], "len {len} fragment {i}");
                assert_eq!(pdu.len(), RpcHeader::LEN + sizes[i]);
                assert_eq!(h.frag_num, i as u16);
                assert!(h.is_fragment());
                assert_eq!(h.is_last_fragment(), i == 1, "len {len} fragment {i}");
            }
        }
    }

    #[test]
    fn fragments_produced_here_reassemble() {
        let mut t = response_template();
        t.ptype = PacketType::Request;
        let body: Vec<u8> = (0..5000u32).map(|i| (i * 7) as u8).collect();
        let mut r = Reassembler::new();
        let now = Instant::now();
        let mut done = None;
        for pdu in fragment_pdus(&t, &body) {
            let h = RpcHeader::parse(&pdu).unwrap();
            if let FragOutcome::Complete { body, fragments } =
                r.accept(&h, h.fragment_body(&pdu).unwrap(), now)
            {
                done = Some((body, fragments));
            }
        }
        assert_eq!(done, Some((body, 4)));
    }
}
