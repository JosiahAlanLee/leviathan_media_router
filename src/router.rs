// SPDX-License-Identifier: BSD-3-Clause
#![forbid(unsafe_code)]
//! Sans-I/O ByteBus LAN v1 media-router control and data plane bridging
//! `rnet_core::Stack` (UDP `:9489`, UDP `:7`, TCP `:9480`) with
//! `leviathan_core::bytebus_lan::Endpoint` and a zero-allocation 8-route
//! ByteBus Studio hardware relay matrix.

use core::fmt::Write as FmtWrite;
use core::net::{Ipv4Addr, SocketAddrV4};

use leviathan_core::bytebus_lan::{
    is_private_lan_ipv4, normalize_session, AudioTiming, ClientKind, Endpoint, Frame, Ingest,
    Receiver, MAX_VALUE,
};
use rnet_core::{Config, ConnId, Instant, Stack, UdpError};

pub const DEFAULT_BYTEBUS_PORT: u16 = 9_489;
pub const DEFAULT_RELAY_PORT: u16 = 9_488;
pub const DEFAULT_ECHO_PORT: u16 = 7;
pub const DEFAULT_CONTROL_TCP_PORT: u16 = 9_480;
pub const MAX_STUDIO_ROUTES: usize = 8;

/// Bitwise word transform applied by a bare-metal ByteBus Studio route
/// (matching `bytebus_studio.rs` and `tools/bytebus_studio.py`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteOp {
    Identity,
    Invert,
    And(u8),
    Xor(u8),
}

impl RouteOp {
    #[inline]
    pub const fn apply(self, word: Option<u8>) -> Option<u8> {
        match (self, word) {
            (_, None) => None,
            (Self::Identity, Some(w)) => Some(w),
            (Self::Invert, Some(w)) => Some(!w),
            (Self::And(mask), Some(w)) => Some(w & mask),
            (Self::Xor(mask), Some(w)) => Some(w ^ mask),
        }
    }
}

/// Zero-allocation ByteBus LAN hardware forwarding entry with independent
/// 750 ms ingress lease tracking and monotonic egress session/sequence state.
#[derive(Clone, Copy, Debug)]
pub struct StudioRoute {
    pub source_peer: SocketAddrV4,
    pub source_stream: u16,
    pub dest_peer: SocketAddrV4,
    pub dest_stream: u16,
    pub op: RouteOp,
    ingress: Receiver,
    egress_session: u64,
    egress_seq: u64,
    forwarded: u64,
}

impl StudioRoute {
    pub fn new(
        source_peer: SocketAddrV4,
        source_stream: u16,
        dest_peer: SocketAddrV4,
        dest_stream: u16,
        op: RouteOp,
        session_entropy: u64,
    ) -> Option<Self> {
        if source_peer == dest_peer
            || source_peer.port() == 0
            || dest_peer.port() == 0
            || source_stream == 0
            || dest_stream == 0
            || !is_private_lan_ipv4(source_peer.ip().octets())
            || !is_private_lan_ipv4(dest_peer.ip().octets())
        {
            return None;
        }
        Some(Self {
            source_peer,
            source_stream,
            dest_peer,
            dest_stream,
            op,
            ingress: Receiver::new(),
            egress_session: normalize_session(session_entropy),
            egress_seq: 0,
            forwarded: 0,
        })
    }

    #[inline]
    pub const fn forwarded(&self) -> u64 {
        self.forwarded
    }

    #[inline]
    pub fn active_word(&self, now_us: u64) -> Option<u8> {
        self.op.apply(self.ingress.word(now_us))
    }

    fn try_forward(
        &mut self,
        from: SocketAddrV4,
        frame: Frame,
        now_us: u64,
    ) -> Option<(SocketAddrV4, [u8; leviathan_core::bytebus_lan::FRAME_LEN])> {
        if from != self.source_peer || frame.stream != self.source_stream {
            return None;
        }
        if !self.ingress.accept(frame, now_us) || self.egress_seq >= MAX_VALUE {
            return None;
        }
        self.egress_seq += 1;
        self.forwarded = self.forwarded.saturating_add(1);
        let out = Frame {
            word: self.op.apply(frame.word),
            stream: self.dest_stream,
            session: self.egress_session,
            seq: self.egress_seq,
            publications: frame.publications,
            micros: now_us.min(MAX_VALUE),
        };
        out.try_encode().map(|wire| (self.dest_peer, wire))
    }
}

/// Configuration for [`MediaRouter`].
#[derive(Clone, Copy, Debug)]
pub struct RouterConfig {
    pub local_ip: Ipv4Addr,
    pub bytebus_port: u16,
    pub primary_peer: SocketAddrV4,
    pub tx_stream: u16,
    pub rx_stream: u16,
    pub receive_selected: bool,
    pub session_entropy: u64,
    pub prf_secret: [u8; 16],
}

/// Live counters exposed to the GOP HUD, serial log, and TCP `:9480` inspector.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RouterMetrics {
    pub bbl1_tx: u64,
    pub bbl1_rx_accepted: u64,
    pub bbq1_rx: u64,
    pub bbc1_tx: u64,
    pub relayed_frames: u64,
    pub echo_replies: u64,
    pub tcp_inspections: u64,
}

/// Unified sans-I/O L3/L4 + ByteBus LAN media router.
pub struct MediaRouter {
    stack: Stack,
    bytebus_port: u16,
    primary_peer: SocketAddrV4,
    receive_selected: bool,
    endpoint: Endpoint,
    routes: [Option<StudioRoute>; MAX_STUDIO_ROUTES],
    route_count: usize,
    active_tcp: Option<ConnId>,
    metrics: RouterMetrics,
}

impl core::fmt::Debug for MediaRouter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MediaRouter")
            .field("bytebus_port", &self.bytebus_port)
            .field("primary_peer", &self.primary_peer)
            .field("receive_selected", &self.receive_selected)
            .field("route_count", &self.route_count)
            .field("metrics", &self.metrics)
            .finish()
    }
}

impl MediaRouter {
    pub fn new(cfg: RouterConfig) -> Option<Self> {
        if cfg.bytebus_port == 0
            || cfg.primary_peer.port() == 0
            || !is_private_lan_ipv4(cfg.local_ip.octets())
            || !is_private_lan_ipv4(cfg.primary_peer.ip().octets())
            || SocketAddrV4::new(cfg.local_ip, cfg.bytebus_port) == cfg.primary_peer
        {
            return None;
        }
        let session = normalize_session(cfg.session_entropy);
        let endpoint = Endpoint::new(ClientKind::Leviathan, cfg.tx_stream, cfg.rx_stream, session)?;

        let mut stack_cfg = Config::new(cfg.local_ip);
        stack_cfg.max_connections = 8;
        stack_cfg.max_half_open = 8;
        stack_cfg.send_buffer = 16 * 1024;
        stack_cfg.recv_buffer = 16 * 1024;
        stack_cfg.udp_buffer = 32 * 1024;

        let mut stack = Stack::new(stack_cfg, cfg.prf_secret);
        stack.udp_bind(cfg.bytebus_port).ok()?;
        if cfg.bytebus_port != DEFAULT_ECHO_PORT {
            stack.udp_bind(DEFAULT_ECHO_PORT).ok()?;
        }
        if !stack.tcp_listen(DEFAULT_CONTROL_TCP_PORT) {
            return None;
        }

        Some(Self {
            stack,
            bytebus_port: cfg.bytebus_port,
            primary_peer: cfg.primary_peer,
            receive_selected: cfg.receive_selected,
            endpoint,
            routes: [None; MAX_STUDIO_ROUTES],
            route_count: 0,
            active_tcp: None,
            metrics: RouterMetrics::default(),
        })
    }

    #[inline]
    pub const fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    #[inline]
    pub const fn metrics(&self) -> RouterMetrics {
        self.metrics
    }

    #[inline]
    pub fn stack_stats(&self) -> rnet_core::Stats {
        self.stack.stats()
    }

    #[inline]
    pub fn set_receive_selected(&mut self, enabled: bool) {
        self.receive_selected = enabled;
    }

    /// Returns the synthesis ByteBus override word when `receive_selected` is
    /// enabled and the 750 ms lease from `primary_peer` is valid.
    #[inline]
    pub fn synthesis_remote_word(&self, now_us: u64) -> Option<u8> {
        if self.receive_selected {
            self.endpoint.remote_word(now_us)
        } else {
            None
        }
    }

    /// Installs or replaces a hardware ByteBus Studio forwarding route for
    /// `(route.dest_peer, route.dest_stream)` (enforcing the normative single-writer
    /// rule per destination stream).
    pub fn upsert_route(&mut self, route: StudioRoute) -> bool {
        for slot in self.routes.iter_mut().flatten() {
            if slot.dest_peer == route.dest_peer && slot.dest_stream == route.dest_stream {
                *slot = route;
                return true;
            }
        }
        for slot in &mut self.routes {
            if slot.is_none() {
                *slot = Some(route);
                self.route_count += 1;
                return true;
            }
        }
        false
    }

    /// Feeds a sanitized inbound L3 IPv4 packet into `rnet_core::Stack`.
    #[inline]
    pub fn receive_ipv4(&mut self, now_us: u64, ipv4_packet: &[u8]) {
        self.stack.receive(Instant(now_us), ipv4_packet);
    }

    /// Services UDP `:7` echo, UDP `:9489` ByteBus LAN ingress + Studio relay
    /// forwarding, `40 ms` `BBL1` state heartbeats, `1 Hz` solicited `BBC1`
    /// health telemetry, and TCP `:9480` ASCII status queries, then flushes all
    /// outbound IPv4 packets through `emit_ipv4`.
    pub fn step(
        &mut self,
        local_word: Option<u8>,
        publications: u64,
        audio_timing: AudioTiming,
        now_us: u64,
        mut emit_ipv4: impl FnMut(&[u8]),
    ) {
        // 1. Drain diagnostic UDP :7 echo socket if distinct from bytebus_port.
        if self.bytebus_port != DEFAULT_ECHO_PORT {
            for _ in 0..16 {
                match self.stack.udp_recv(DEFAULT_ECHO_PORT) {
                    Ok((peer, payload)) => {
                        if self
                            .stack
                            .udp_send(DEFAULT_ECHO_PORT, peer, &payload)
                            .is_ok()
                        {
                            self.metrics.echo_replies = self.metrics.echo_replies.saturating_add(1);
                        }
                    }
                    Err(UdpError::WouldBlock) | Err(_) => break,
                }
            }
        }

        // 2. Drain ByteBus LAN UDP datagrams (primary peer + Studio relay table).
        for _ in 0..64 {
            let (src, payload) = match self.stack.udp_recv(self.bytebus_port) {
                Ok(pair) => pair,
                Err(UdpError::WouldBlock) | Err(_) => break,
            };
            if !is_private_lan_ipv4(src.ip().octets()) {
                continue;
            }
            if src == self.primary_peer {
                match self.endpoint.ingest(&payload, now_us) {
                    Ingest::StateAccepted(_) => {
                        self.metrics.bbl1_rx_accepted =
                            self.metrics.bbl1_rx_accepted.saturating_add(1);
                    }
                    Ingest::HealthRequested => {
                        self.metrics.bbq1_rx = self.metrics.bbq1_rx.saturating_add(1);
                    }
                    Ingest::Ignored => {}
                }
            }
            if let Some(frame) = Frame::decode(&payload) {
                for slot in self.routes.iter_mut().flatten() {
                    if let Some((dst, wire)) = slot.try_forward(src, frame, now_us) {
                        if self.stack.udp_send(self.bytebus_port, dst, &wire).is_ok() {
                            self.metrics.relayed_frames =
                                self.metrics.relayed_frames.saturating_add(1);
                        }
                    }
                }
            }
        }

        // 3. Periodic 25 Hz (40 ms) BBL1 state heartbeat to primary peer.
        if let Some(wire) = self
            .endpoint
            .poll_state_tx(local_word, publications, now_us)
        {
            if self
                .stack
                .udp_send(self.bytebus_port, self.primary_peer, &wire)
                .is_ok()
            {
                self.metrics.bbl1_tx = self.metrics.bbl1_tx.saturating_add(1);
            }
        }

        // 4. Solicited 1 Hz BBC1 management health telemetry carrying real HDA counters.
        if let Some(health_wire) =
            self.endpoint
                .poll_health_tx(self.receive_selected, audio_timing, now_us)
        {
            if self
                .stack
                .udp_send(self.bytebus_port, self.primary_peer, &health_wire)
                .is_ok()
            {
                self.metrics.bbc1_tx = self.metrics.bbc1_tx.saturating_add(1);
            }
        }

        // 5. Service TCP :9480 lightweight ASCII telemetry inspector (`STATUS\n`).
        self.service_control_tcp(local_word, audio_timing, now_us);

        // 6. Flush queued IPv4 segments (ICMP, UDP, TCP) out to L2 Ethernet.
        self.stack.poll(Instant(now_us), &mut emit_ipv4);
    }

    fn service_control_tcp(
        &mut self,
        local_word: Option<u8>,
        audio_timing: AudioTiming,
        now_us: u64,
    ) {
        if self.active_tcp.is_none() {
            if let Some((id, peer)) = self.stack.tcp_accept(DEFAULT_CONTROL_TCP_PORT) {
                if is_private_lan_ipv4(peer.ip().octets()) {
                    self.active_tcp = Some(id);
                } else {
                    self.stack.tcp_abort(id);
                }
            }
        }
        let id = match self.active_tcp {
            Some(c) => c,
            None => return,
        };
        if self.stack.tcp_state(id).is_none() {
            self.active_tcp = None;
            return;
        }
        if self.stack.tcp_can_recv(id) {
            let mut cmd_buf = [0u8; 128];
            match self.stack.tcp_recv(id, &mut cmd_buf) {
                Ok(0) => {
                    self.stack.tcp_close(Instant(now_us), id);
                    self.active_tcp = None;
                }
                Ok(_) => {
                    let mut reply = AsciiBuf::new();
                    let remote = self.endpoint.remote_word(now_us);
                    let _ = writeln!(
                        reply,
                        "LEVIATHAN-EFI session={} up_ms={} tx_word={:?} rx_word={:?} bbl1_tx={} bbl1_rx={} bbc1_tx={} relayed={} cb={:?} xruns={:?} p99={:?}",
                        self.endpoint.session(),
                        now_us / 1_000,
                        local_word,
                        remote,
                        self.metrics.bbl1_tx,
                        self.metrics.bbl1_rx_accepted,
                        self.metrics.bbc1_tx,
                        self.metrics.relayed_frames,
                        audio_timing.callbacks,
                        audio_timing.xruns,
                        audio_timing.load_p99_permille,
                    );
                    let _ = self.stack.tcp_send(id, reply.as_bytes());
                    self.metrics.tcp_inspections = self.metrics.tcp_inspections.saturating_add(1);
                }
                Err(_) => {}
            }
        }
    }
}

struct AsciiBuf {
    buf: [u8; 384],
    len: usize,
}

impl AsciiBuf {
    const fn new() -> Self {
        Self {
            buf: [0u8; 384],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl FmtWrite for AsciiBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let avail = self.buf.len().saturating_sub(self.len);
        let take = s.len().min(avail);
        if take > 0 {
            self.buf[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
            self.len += take;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn studio_route_enforces_private_lan_single_writer_and_bitwise_ops() {
        let src: SocketAddrV4 = "192.168.77.10:9489".parse().unwrap();
        let dst: SocketAddrV4 = "192.168.77.20:9489".parse().unwrap();
        let pub_ip: SocketAddrV4 = "8.8.8.8:9489".parse().unwrap();

        assert!(StudioRoute::new(src, 1, pub_ip, 101, RouteOp::Identity, 7).is_none());
        assert!(StudioRoute::new(src, 1, src, 101, RouteOp::Identity, 7).is_none());

        let mut route = StudioRoute::new(src, 1, dst, 102, RouteOp::Invert, 42).unwrap();
        let in_frame = Frame {
            word: Some(0xa5),
            stream: 1,
            session: 9,
            seq: 1,
            publications: 3,
            micros: 500,
        };
        let (to, wire) = route.try_forward(src, in_frame, 1_000).unwrap();
        assert_eq!(to, dst);
        let out_frame = Frame::decode(&wire).unwrap();
        assert_eq!(out_frame.stream, 102);
        assert_eq!(out_frame.word, Some(0x5a));
        assert_eq!(route.active_word(1_000), Some(0x5a));
        assert_eq!(route.forwarded(), 1);

        // Duplicate sequence from source must not forward again.
        assert!(route.try_forward(src, in_frame, 2_000).is_none());
        assert_eq!(RouteOp::Xor(0x0f).apply(Some(0xa5)), Some(0xaa));
        assert_eq!(RouteOp::And(0xf0).apply(Some(0xa5)), Some(0xa0));
    }
}
