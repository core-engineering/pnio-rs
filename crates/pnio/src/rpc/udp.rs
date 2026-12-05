//! UDP-backed `RpcTransport`, bound to `PNIO_UDP_PORT` in normal operation.
//!
//! On a host with several IPv4 addresses a socket bound to the wildcard address sends
//! from the address the kernel picks for the route, which need not be the one the
//! controller wrote to: a controller drops such a reply. On Linux the transport
//! therefore asks for the destination address of every datagram it receives
//! (`IP_PKTINFO`) and sends to that peer from the same address afterwards. Nothing has to
//! be known about the device's address when the socket is opened, and an address given
//! later by a DCP Set is followed with the first request that reaches it.

use std::net::{SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};
use std::time::Duration;

use crate::eth::poll::wait_readable;

use super::transport::RpcTransport;
use super::RpcError;

/// A `UdpSocket`-backed `RpcTransport`. The same socket carries both the
/// request/response exchange and the outgoing `ApplicationReady` call (spec §7).
pub struct UdpRpcTransport {
    socket: UdpSocket,
    #[cfg(target_os = "linux")]
    sources: Option<pktinfo::Sources>,
}

impl UdpRpcTransport {
    /// Binds a blocking UDP socket to `addr` (typically `0.0.0.0:34964`, or
    /// `127.0.0.1:0` / `:0` in tests to get an ephemeral port).
    ///
    /// Bound to the IPv4 wildcard address on Linux, the socket answers each peer from
    /// the local address that peer last wrote to (see the module documentation).
    pub fn bind(addr: SocketAddr) -> Result<Self, RpcError> {
        let socket = UdpSocket::bind(addr)?;
        socket.set_nonblocking(false)?;
        #[cfg(target_os = "linux")]
        let sources = pktinfo::Sources::enable(&socket, addr);
        Ok(Self {
            socket,
            #[cfg(target_os = "linux")]
            sources,
        })
    }

    /// The address this socket is actually bound to (useful after binding to
    /// port 0 in tests).
    pub fn local_addr(&self) -> Result<SocketAddr, RpcError> {
        Ok(self.socket.local_addr()?)
    }
}

impl RpcTransport for UdpRpcTransport {
    fn send(&self, buf: &[u8], to: SocketAddr) -> Result<(), RpcError> {
        #[cfg(target_os = "linux")]
        if let Some(sources) = &self.sources {
            if sources.send(&self.socket, buf, to) {
                return Ok(());
            }
        }
        self.socket.send_to(buf, to)?;
        Ok(())
    }

    fn recv(&self, timeout: Option<Duration>) -> Result<Option<(Vec<u8>, SocketAddr)>, RpcError> {
        if !wait_readable(self.socket.as_raw_fd(), timeout)? {
            return Ok(None);
        }
        let mut buf = vec![0u8; 1500];
        #[cfg(target_os = "linux")]
        if let Some(sources) = &self.sources {
            let (n, from) = sources.recv(&self.socket, &mut buf)?;
            buf.truncate(n);
            return Ok(Some((buf, from)));
        }
        let (n, from) = self.socket.recv_from(&mut buf)?;
        buf.truncate(n);
        Ok(Some((buf, from)))
    }

    fn raw_fd(&self) -> Option<RawFd> {
        Some(self.socket.as_raw_fd())
    }
}

/// Source address per peer, from `IP_PKTINFO`.
#[cfg(target_os = "linux")]
mod pktinfo {
    use std::io::{self, IoSlice, IoSliceMut};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
    use std::os::fd::AsRawFd;
    use std::sync::Mutex;

    use nix::sys::socket::{
        recvmsg, sendmsg, setsockopt, sockopt, ControlMessage, ControlMessageOwned, MsgFlags,
        SockaddrIn,
    };

    /// Peers remembered: a device talks to one controller, a redundant pair to two, an
    /// engineering station now and then.
    const CAPACITY: usize = 8;

    /// For each peer address, the local address its last datagram was sent to.
    pub(super) struct Sources(Mutex<Vec<(Ipv4Addr, Ipv4Addr)>>);

    impl Sources {
        /// Turns `IP_PKTINFO` on when the socket is bound to the IPv4 wildcard address.
        /// `None` (a socket bound to one address, IPv6, or a kernel that refuses the
        /// option) leaves the plain `send_to` / `recv_from` path.
        pub(super) fn enable(socket: &UdpSocket, bound: SocketAddr) -> Option<Sources> {
            if !matches!(bound.ip(), IpAddr::V4(ip) if ip.is_unspecified()) {
                return None;
            }
            match setsockopt(socket, sockopt::Ipv4PacketInfo, &true) {
                Ok(()) => Some(Sources(Mutex::new(Vec::new()))),
                Err(e) => {
                    log::warn!("IP_PKTINFO refused ({e}): replies leave from the kernel's choice of address");
                    None
                }
            }
        }

        /// Receives one datagram and records which local address it was sent to.
        pub(super) fn recv(
            &self,
            socket: &UdpSocket,
            buf: &mut [u8],
        ) -> io::Result<(usize, SocketAddr)> {
            let mut cmsg = nix::cmsg_space!(libc::in_pktinfo);
            let mut iov = [IoSliceMut::new(buf)];
            let msg = recvmsg::<SockaddrIn>(
                socket.as_raw_fd(),
                &mut iov,
                Some(&mut cmsg),
                MsgFlags::empty(),
            )?;
            let from = msg
                .address
                .map(SocketAddrV4::from)
                .ok_or_else(|| io::Error::other("datagram without a source address"))?;
            // `ipi_spec_dst` is the local address the datagram was routed to: a unicast
            // address of this host even when the datagram was a broadcast.
            let local = msg.cmsgs().ok().and_then(|mut all| {
                all.find_map(|c| match c {
                    ControlMessageOwned::Ipv4PacketInfo(info) => {
                        Some(Ipv4Addr::from(u32::from_be(info.ipi_spec_dst.s_addr)))
                    }
                    _ => None,
                })
            });
            if let Some(local) = local.filter(|l| !l.is_unspecified()) {
                self.remember(*from.ip(), local);
            }
            Ok((msg.bytes, SocketAddr::V4(from)))
        }

        /// Sends `buf` to `to` from the address `to`'s host last wrote to. `false` when
        /// no such address is known or the kernel refuses it (the address has left the
        /// host): the caller then lets the kernel choose, and the stale entry is gone.
        pub(super) fn send(&self, socket: &UdpSocket, buf: &[u8], to: SocketAddr) -> bool {
            let SocketAddr::V4(to) = to else { return false };
            let Some(local) = self.lookup(*to.ip()) else {
                return false;
            };
            let info = libc::in_pktinfo {
                ipi_ifindex: 0,
                ipi_spec_dst: libc::in_addr {
                    s_addr: u32::from(local).to_be(),
                },
                ipi_addr: libc::in_addr { s_addr: 0 },
            };
            let sent = sendmsg(
                socket.as_raw_fd(),
                &[IoSlice::new(buf)],
                &[ControlMessage::Ipv4PacketInfo(&info)],
                MsgFlags::empty(),
                Some(&SockaddrIn::from(to)),
            );
            match sent {
                Ok(_) => true,
                Err(e) => {
                    log::debug!(
                        "sending to {to} from {local} refused ({e}), source left to the kernel"
                    );
                    self.forget(*to.ip());
                    false
                }
            }
        }

        fn lookup(&self, peer: Ipv4Addr) -> Option<Ipv4Addr> {
            let known = self.0.lock().unwrap_or_else(|e| e.into_inner());
            known.iter().find(|(p, _)| *p == peer).map(|(_, l)| *l)
        }

        fn remember(&self, peer: Ipv4Addr, local: Ipv4Addr) {
            let mut known = self.0.lock().unwrap_or_else(|e| e.into_inner());
            known.retain(|(p, _)| *p != peer);
            if known.len() == CAPACITY {
                known.remove(0);
            }
            known.push((peer, local));
        }

        fn forget(&self, peer: Ipv4Addr) {
            let mut known = self.0.lock().unwrap_or_else(|e| e.into_inner());
            known.retain(|(p, _)| *p != peer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_loopback_roundtrip_and_timeout() {
        let a = UdpRpcTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let b = UdpRpcTransport::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let to = b.local_addr().unwrap();
        a.send(&[0xde, 0xad], to).unwrap();
        let (bytes, from) = b.recv(Some(Duration::from_millis(500))).unwrap().unwrap();
        assert_eq!(bytes, vec![0xde, 0xad]);
        assert_eq!(from, a.local_addr().unwrap());
        assert_eq!(b.recv(Some(Duration::from_millis(20))).unwrap(), None);
        assert!(b.raw_fd().is_some());
    }

    /// A host with several addresses: the reply must leave from the address the request
    /// was sent to, not from the one the kernel would pick (issue #10). Loopback accepts
    /// every 127.0.0.0/8 address, so `127.0.0.2` stands for the device address and
    /// `127.0.0.1` for the host's primary one.
    #[cfg(target_os = "linux")]
    #[test]
    fn reply_leaves_from_the_address_the_request_came_to() {
        let device = UdpRpcTransport::bind("0.0.0.0:0".parse().unwrap()).unwrap();
        let port = device.local_addr().unwrap().port();
        let controller = UdpSocket::bind("127.0.0.1:0").unwrap();
        controller
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        controller.send_to(&[1], ("127.0.0.2", port)).unwrap();
        let (bytes, from) = device
            .recv(Some(Duration::from_millis(500)))
            .unwrap()
            .unwrap();
        assert_eq!((bytes, from), (vec![1], controller.local_addr().unwrap()));

        device.send(&[2], from).unwrap();
        let mut buf = [0u8; 8];
        let (n, src) = controller.recv_from(&mut buf).unwrap();
        assert_eq!(
            (&buf[..n], src),
            (&[2u8][..], format!("127.0.0.2:{port}").parse().unwrap())
        );

        // The device's own call to the same controller (ApplicationReady goes to another
        // port of it) leaves from that address too.
        let other_port = UdpSocket::bind("127.0.0.1:0").unwrap();
        other_port
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        device.send(&[3], other_port.local_addr().unwrap()).unwrap();
        let (_, src) = other_port.recv_from(&mut buf).unwrap();
        assert_eq!(src, format!("127.0.0.2:{port}").parse().unwrap());
    }

    /// A request to another local address moves the source of the following sends.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_latest_request_address_wins_and_an_unknown_peer_is_sent_plainly() {
        let device = UdpRpcTransport::bind("0.0.0.0:0".parse().unwrap()).unwrap();
        let port = device.local_addr().unwrap().port();
        let controller = UdpSocket::bind("127.0.0.1:0").unwrap();
        controller
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut buf = [0u8; 8];
        for local in ["127.0.0.2", "127.0.0.3"] {
            controller.send_to(&[1], (local, port)).unwrap();
            let (_, from) = device
                .recv(Some(Duration::from_millis(500)))
                .unwrap()
                .unwrap();
            device.send(&[2], from).unwrap();
            let (_, src) = controller.recv_from(&mut buf).unwrap();
            assert_eq!(src, format!("{local}:{port}").parse().unwrap());
        }
        // No request ever came from this peer address: the kernel chooses the source.
        let stranger = UdpSocket::bind("127.0.0.9:0").unwrap();
        stranger
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        device.send(&[4], stranger.local_addr().unwrap()).unwrap();
        let (n, _) = stranger.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], &[4]);
    }
}
