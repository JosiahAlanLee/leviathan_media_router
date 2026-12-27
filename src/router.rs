// SPDX-License-Identifier: BSD-3-Clause
#![forbid(unsafe_code)]
//! Split-plane dual-NIC ByteBus LAN v1 media-router control and data plane:
//! - **Control Fabric (`Port 0`, e.g. `192.168.77.2/24`)**: `UDP :9489` control/relay
//!   ingress, `UDP :7` echo, solicited `BBQ1` -> `BBC1` management health telemetry,
//!   and `TCP :9480` ASCII status/heap inspector (`ArenaStats` + HDA `AudioTiming`).
//! - **Synth Fabric (`Port 1`, e.g. `192.168.78.2/24`, optional dedicated NIC)**:
//!   hardened `stealth = true` `rnet_core::Stack` with **zero TCP listeners**,
//!   exposing only `UDP :9489` low-jitter `BBL1` state transport + ICMP ping,
//!   falling back seamlessly to `Port 0` on single-NIC hardware.
//! - **8-Route Cross-Fabric Studio Matrix**: validates 750 ms receive leases on
//!   ingress and forwards bitwise-transformed (`Identity`, `Invert`, `And`, `Xor`)
//!   `BBL1` datagrams across `Port 0 <-> Port 1` (or intra-fabric peers).

use core::fmt::Write as FmtWrite;
use core::net::{Ipv4Addr, SocketAddrV4};

use leviathan_core::bytebus_lan::{
    is_private_lan_ipv4, normalize_session, AudioTiming, ClientKind, Endpoint, Frame, Ingest,
    Receiver, MAX_VALUE,
};
use rnet_core::{Config, ConnId, Instant, Stack, UdpError};
use rnet_efi::alloc_arena::ArenaStats;

pub const DEFAULT_BYTEBUS_PORT: u16 = 9_489;
pub const DEFAULT_RELAY_PORT: u16 = 9_488;
pub const DEFAULT_ECHO_PORT: u16 = 7;
pub const DEFAULT_CONTROL_TCP_PORT: u16 = 9_480;
pub const MAX_STUDIO_ROUTES: usize = 8;

/// Physical or logical network fabric selector for split-plane routing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FabricId {
    /// Port 0: Control plane, `ByteBus Studio` management (`BBQ1`/`BBC1`, `TCP :9480`), and relay.
    ControlPort0 = 0,
    /// Port 1: Dedicated low-jitter real-time instrument/synth fabric (`stealth`, no TCP listeners).
    SynthPort1 = 1,
}

/// Bitwise word transform applied by a bare-metal ByteBus Studio route.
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

/// Cross-fabric or intra-fabric ByteBus LAN hardware forwarding entry with
/// independent 750 ms ingress lease and monotonic egress session/sequence state.
#[derive(Clone, Copy, Debug)]
pub struct StudioRoute {
    pub source_fabric: FabricId,
    pub source_peer: SocketAddrV4,
    pub source_stream: u16,
    pub dest_fabric: FabricId,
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
        source_fabric: FabricId,
        source_peer: SocketAddrV4,
        source_stream: u16,
        dest_fabric: FabricId,
        dest_peer: SocketAddrV4,
        dest_stream: u16,
        op: RouteOp,
        session_entropy: u64,
    ) -> Option<Self> {
        if (source_fabric == dest_fabric && source_peer == dest_peer)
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
            source_fabric,
            source_peer,
            source_stream,
            dest_fabric,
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
        fabric: FabricId,
        from: SocketAddrV4,
        frame: Frame,
        now_us: u64,
    ) -> Option<(
        FabricId,
        SocketAddrV4,
        [u8; leviathan_core::bytebus_lan::FRAME_LEN],
    )> {
        if fabric != self.source_fabric
            || from != self.source_peer
            || frame.stream != self.source_stream
        {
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
        out.try_encode()
            .map(|wire| (self.dest_fabric, self.dest_peer, wire))
    }
}

/// Optional second physical NIC configuration for the dedicated Synth Fabric (`Port 1`).
#[derive(Clone, Copy, Debug)]
pub struct SynthFabricConfig {
    pub local_ip: Ipv4Addr,
    pub synth_peer: SocketAddrV4,
    pub prf_secret: [u8; 16],
}

/// Configuration for [`DualFabricRouter`].
#[derive(Clone, Copy, Debug)]
pub struct RouterConfig {
    pub control_ip: Ipv4Addr,
    pub bytebus_port: u16,
    /// Control-plane / Studio relay peer on `Port 0` (may send `BBQ1` health probes
    /// and/or `BBL1` state frames when `synth_fabric` is absent).
    pub control_peer: SocketAddrV4,
    /// Optional dedicated real-time instrument NIC (`Port 1`). When `Some`, local
    /// `SynthRack` `BBL1` state heartbeats and subscribed `rx_stream` synthesis
    /// input bind to `Port 1`, while `Port 0` handles `BBQ1`/`BBC1`, `TCP :9480`,
    /// and cross-fabric `StudioRoute` forwarding!
    pub synth_fabric: Option<SynthFabricConfig>,
    pub tx_stream: u16,
    pub rx_stream: u16,
    pub receive_selected: bool,
    pub session_entropy: u64,
    pub control_prf_secret: [u8; 16],
}

/// Live counters across both fabrics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RouterMetrics {
    pub bbl1_tx: u64,
    pub bbl1_rx_accepted: u64,
    pub bbq1_rx: u64,
    pub bbc1_tx: u64,
    pub relayed_frames: u64,
    pub cross_fabric_relayed: u64,
    pub echo_replies: u64,
    pub tcp_inspections: u64,
}

/// Dual-NIC split-plane L3/L4 + ByteBus LAN media router.
pub struct DualFabricRouter {
    ctrl_stack: Stack,
    synth_stack: Option<Stack>,
    bytebus_port: u16,
    control_peer: SocketAddrV4,
    synth_peer: SocketAddrV4,
    synth_on_port1: bool,
    receive_selected: bool,
    endpoint: Endpoint,
    routes: [Option<StudioRoute>; MAX_STUDIO_ROUTES],
    route_count: usize,
    active_tcp: Option<ConnId>,
    metrics: RouterMetrics,
}

impl core::fmt::Debug for DualFabricRouter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DualFabricRouter")
            .field("bytebus_port", &self.bytebus_port)
            .field("control_peer", &self.control_peer)
            .field("synth_peer", &self.synth_peer)
            .field("synth_on_port1", &self.synth_on_port1)
            .field("route_count", &self.route_count)
            .field("metrics", &self.metrics)
            .finish()
    }
}

impl DualFabricRouter {
    pub fn new(cfg: RouterConfig) -> Option<Self> {
        if cfg.bytebus_port == 0
            || cfg.control_peer.port() == 0
            || !is_private_lan_ipv4(cfg.control_ip.octets())
            || !is_private_lan_ipv4(cfg.control_peer.ip().octets())
            || SocketAddrV4::new(cfg.control_ip, cfg.bytebus_port) == cfg.control_peer
        {
            return None;
        }
        let session = normalize_session(cfg.session_entropy);
        let endpoint = Endpoint::new(ClientKind::Leviathan, cfg.tx_stream, cfg.rx_stream, session)?;

        let mut ctrl_cfg = Config::new(cfg.control_ip);
        ctrl_cfg.max_connections = 8;
        ctrl_cfg.max_half_open = 8;
        ctrl_cfg.send_buffer = 16 * 1024;
        ctrl_cfg.recv_buffer = 16 * 1024;
        ctrl_cfg.udp_buffer = 32 * 1024;

        let mut ctrl_stack = Stack::new(ctrl_cfg, cfg.control_prf_secret);
        ctrl_stack.udp_bind(cfg.bytebus_port).ok()?;
        if cfg.bytebus_port != DEFAULT_ECHO_PORT {
            ctrl_stack.udp_bind(DEFAULT_ECHO_PORT).ok()?;
        }
        if !ctrl_stack.tcp_listen(DEFAULT_CONTROL_TCP_PORT) {
            return None;
        }

        let (synth_stack, synth_peer, synth_on_port1) = match cfg.synth_fabric {
            Some(sf) => {
                if sf.synth_peer.port() == 0
                    || sf.local_ip == cfg.control_ip
                    || !is_private_lan_ipv4(sf.local_ip.octets())
                    || !is_private_lan_ipv4(sf.synth_peer.ip().octets())
                    || SocketAddrV4::new(sf.local_ip, cfg.bytebus_port) == sf.synth_peer
                {
                    return None;
                }
                let mut s_cfg = Config::new(sf.local_ip);
                s_cfg.max_connections = 1;
                s_cfg.max_half_open = 1;
                s_cfg.send_buffer = 4096;
                s_cfg.recv_buffer = 4096;
                s_cfg.udp_buffer = 32 * 1024;
                // Hardened real-time synth fabric: silent drop on closed TCP/UDP ports!
                s_cfg.stealth = true;
                let mut s_stack = Stack::new(s_cfg, sf.prf_secret);
                s_stack.udp_bind(cfg.bytebus_port).ok()?;
                (Some(s_stack), sf.synth_peer, true)
            }
            None => (None, cfg.control_peer, false),
        };

        Some(Self {
            ctrl_stack,
            synth_stack,
            bytebus_port: cfg.bytebus_port,
            control_peer: cfg.control_peer,
            synth_peer,
            synth_on_port1,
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
    pub const fn has_dedicated_synth_port(&self) -> bool {
        self.synth_on_port1
    }

    #[inline]
    pub const fn active_port_count(&self) -> usize {
        if self.synth_on_port1 {
            2
        } else {
            1
        }
    }

    #[inline]
    pub const fn metrics(&self) -> RouterMetrics {
        self.metrics
    }

    #[inline]
    pub fn synthesis_remote_word(&self, now_us: u64) -> Option<u8> {
        if self.receive_selected {
            self.endpoint.remote_word(now_us)
        } else {
            None
        }
    }

    /// Installs or replaces a ByteBus Studio forwarding route (enforcing one writer
    /// per `(dest_fabric, dest_peer, dest_stream)`).
    pub fn upsert_route(&mut self, route: StudioRoute) -> bool {
        if (route.source_fabric == FabricId::SynthPort1
            || route.dest_fabric == FabricId::SynthPort1)
            && !self.synth_on_port1
        {
            return false;
        }
        for slot in self.routes.iter_mut().flatten() {
            if slot.dest_fabric == route.dest_fabric
                && slot.dest_peer == route.dest_peer
                && slot.dest_stream == route.dest_stream
            {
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

    /// Feeds a sanitized inbound L3 IPv4 packet arriving on `fabric`.
    #[inline]
    pub fn receive_ipv4(&mut self, fabric: FabricId, now_us: u64, ipv4_packet: &[u8]) {
        match fabric {
            FabricId::ControlPort0 => self.ctrl_stack.receive(Instant(now_us), ipv4_packet),
            FabricId::SynthPort1 => {
                if let Some(s) = &mut self.synth_stack {
                    s.receive(Instant(now_us), ipv4_packet);
                }
            }
        }
    }

    /// Advances both `Port 0` (Control Plane) and `Port 1` (Synth Fabric),
    /// forwarding cross-fabric Studio routes, emitting 25 Hz `BBL1` state frames
    /// on the active synth port, answering 1 Hz `BBQ1` -> `BBC1` health probes
    /// on the control port, servicing `TCP :9480` heap/audio inspection on `Port 0`,
    /// and flushing outbound IPv4 packets via `emit_ctrl_ipv4` and `emit_synth_ipv4`.
    pub fn step(
        &mut self,
        local_word: Option<u8>,
        publications: u64,
        audio_timing: AudioTiming,
        heap_stats: ArenaStats,
        now_us: u64,
        mut emit_ctrl_ipv4: impl FnMut(&[u8]),
        mut emit_synth_ipv4: impl FnMut(&[u8]),
    ) {
        // 1. Drain diagnostic UDP :7 echo on Control Port 0 only.
        if self.bytebus_port != DEFAULT_ECHO_PORT {
            for _ in 0..16 {
                match self.ctrl_stack.udp_recv(DEFAULT_ECHO_PORT) {
                    Ok((peer, payload)) => {
                        if self
                            .ctrl_stack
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

        // 2. Drain UDP :9489 on Control Port 0 (BBQ1 health probes + Studio routes + single-NIC BBL1).
        let mut pending_forwards: [Option<(
            FabricId,
            SocketAddrV4,
            [u8; leviathan_core::bytebus_lan::FRAME_LEN],
            bool,
        )>; 32] = [None; 32];
        let mut fwd_len = 0usize;

        for _ in 0..32 {
            let (src, payload) = match self.ctrl_stack.udp_recv(self.bytebus_port) {
                Ok(pair) => pair,
                Err(UdpError::WouldBlock) | Err(_) => break,
            };
            if !is_private_lan_ipv4(src.ip().octets()) {
                continue;
            }
            if src == self.control_peer {
                // On dual-NIC setups, Control Port 0 accepts BBQ1 health probes while Synth Port 1 owns BBL1 synthesis input;
                // on single-NIC setups, Control Port 0 handles both!
                if !self.synth_on_port1 || payload.get(..4) == Some(b"BBQ1") {
                    let outcome = self.endpoint.ingest(&payload, now_us);
                    record_endpoint_ingest(&mut self.metrics, outcome);
                }
            }
            if let Some(frame) = Frame::decode(&payload) {
                for slot in self.routes.iter_mut().flatten() {
                    if let Some((dst_fab, dst_addr, wire)) =
                        slot.try_forward(FabricId::ControlPort0, src, frame, now_us)
                    {
                        if fwd_len < pending_forwards.len() {
                            pending_forwards[fwd_len] =
                                Some((dst_fab, dst_addr, wire, dst_fab != FabricId::ControlPort0));
                            fwd_len += 1;
                        }
                    }
                }
            }
        }

        // 3. Drain UDP :9489 on Synth Port 1 (dedicated low-jitter BBL1 synthesis input + Studio routes).
        if let Some(s_stack) = &mut self.synth_stack {
            for _ in 0..32 {
                let (src, payload) = match s_stack.udp_recv(self.bytebus_port) {
                    Ok(pair) => pair,
                    Err(UdpError::WouldBlock) | Err(_) => break,
                };
                if !is_private_lan_ipv4(src.ip().octets()) {
                    continue;
                }
                if src == self.synth_peer && payload.starts_with(b"BBL1") {
                    let outcome = self.endpoint.ingest(&payload, now_us);
                    record_endpoint_ingest(&mut self.metrics, outcome);
                }
                if let Some(frame) = Frame::decode(&payload) {
                    for slot in self.routes.iter_mut().flatten() {
                        if let Some((dst_fab, dst_addr, wire)) =
                            slot.try_forward(FabricId::SynthPort1, src, frame, now_us)
                        {
                            if fwd_len < pending_forwards.len() {
                                pending_forwards[fwd_len] = Some((
                                    dst_fab,
                                    dst_addr,
                                    wire,
                                    dst_fab != FabricId::SynthPort1,
                                ));
                                fwd_len += 1;
                            }
                        }
                    }
                }
            }
        }

        // 4. Dispatch queued Studio relay forwards to their target fabric stack.
        for item in pending_forwards.iter().take(fwd_len).flatten() {
            let (dst_fab, dst_addr, wire, is_cross) = *item;
            let sent_ok = match dst_fab {
                FabricId::ControlPort0 => self
                    .ctrl_stack
                    .udp_send(self.bytebus_port, dst_addr, &wire)
                    .is_ok(),
                FabricId::SynthPort1 => match &mut self.synth_stack {
                    Some(s) => s.udp_send(self.bytebus_port, dst_addr, &wire).is_ok(),
                    None => false,
                },
            };
            if sent_ok {
                self.metrics.relayed_frames = self.metrics.relayed_frames.saturating_add(1);
                if is_cross {
                    self.metrics.cross_fabric_relayed =
                        self.metrics.cross_fabric_relayed.saturating_add(1);
                }
            }
        }

        // 5. Periodic 25 Hz (40 ms) BBL1 state heartbeat on Synth Port 1 (if present) else Control Port 0.
        if let Some(wire) = self
            .endpoint
            .poll_state_tx(local_word, publications, now_us)
        {
            let ok = if let Some(s) = &mut self.synth_stack {
                s.udp_send(self.bytebus_port, self.synth_peer, &wire)
                    .is_ok()
            } else {
                self.ctrl_stack
                    .udp_send(self.bytebus_port, self.control_peer, &wire)
                    .is_ok()
            };
            if ok {
                self.metrics.bbl1_tx = self.metrics.bbl1_tx.saturating_add(1);
            }
        }

        // 6. Solicited 1 Hz BBC1 management health reply only on the control port.
        if let Some(health_wire) =
            self.endpoint
                .poll_health_tx(self.receive_selected, audio_timing, now_us)
        {
            let sent = self
                .ctrl_stack
                .udp_send(self.bytebus_port, self.control_peer, &health_wire)
                .is_ok();
            if sent {
                self.metrics.bbc1_tx = self.metrics.bbc1_tx.saturating_add(1);
            }
        }

        // 7. Service TCP :9480 live ASCII telemetry + ReclaimingArenaAllocator soak stats on Control Port 0.
        self.service_control_tcp(local_word, audio_timing, heap_stats, now_us);

        // 8. Flush outbound IPv4 packets onto each physical NIC's Ethernet II interface.
        self.ctrl_stack.poll(Instant(now_us), &mut emit_ctrl_ipv4);
        if let Some(s) = &mut self.synth_stack {
            s.poll(Instant(now_us), &mut emit_synth_ipv4);
        }
    }

    fn service_control_tcp(
        &mut self,
        local_word: Option<u8>,
        audio_timing: AudioTiming,
        heap_stats: ArenaStats,
        now_us: u64,
    ) {
        if self.active_tcp.is_none() {
            if let Some((id, peer)) = self.ctrl_stack.tcp_accept(DEFAULT_CONTROL_TCP_PORT) {
                if is_private_lan_ipv4(peer.ip().octets()) {
                    self.active_tcp = Some(id);
                } else {
                    self.ctrl_stack.tcp_abort(id);
                }
            }
        }
        let id = match self.active_tcp {
            Some(c) => c,
            None => return,
        };
        if self.ctrl_stack.tcp_state(id).is_none() {
            self.active_tcp = None;
            return;
        }
        if self.ctrl_stack.tcp_can_recv(id) {
            let mut cmd_buf = [0u8; 128];
            match self.ctrl_stack.tcp_recv(id, &mut cmd_buf) {
                Ok(0) => {
                    self.ctrl_stack.tcp_close(Instant(now_us), id);
                    self.active_tcp = None;
                }
                Ok(_) => {
                    let mut reply = AsciiBuf::new();
                    let remote = self.endpoint.remote_word(now_us);
                    let _ = writeln!(
                        reply,
                        "LEVIATHAN-EFI v0.2 ports={} session={} up_ms={} tx_word={:?} rx_word={:?} bbl1_tx={} bbl1_rx={} bbc1_tx={} relayed={} xfab={} cb={:?} xruns={:?} p99={:?} heap_live={} heap_slab={} heap_free={} heap_oom={}",
                        self.active_port_count(),
                        self.endpoint.session(),
                        now_us / 1_000,
                        local_word,
                        remote,
                        self.metrics.bbl1_tx,
                        self.metrics.bbl1_rx_accepted,
                        self.metrics.bbc1_tx,
                        self.metrics.relayed_frames,
                        self.metrics.cross_fabric_relayed,
                        audio_timing.callbacks,
                        audio_timing.xruns,
                        audio_timing.load_p99_permille,
                        heap_stats.live_bytes,
                        heap_stats.slab_cached_bytes,
                        heap_stats.large_free_bytes + heap_stats.unallocated_tail_bytes,
                        heap_stats.oom_failures,
                    );
                    let _ = self.ctrl_stack.tcp_send(id, reply.as_bytes());
                    self.metrics.tcp_inspections = self.metrics.tcp_inspections.saturating_add(1);
                }
                Err(_) => {}
            }
        }
    }
}

#[inline]
fn record_endpoint_ingest(metrics: &mut RouterMetrics, outcome: Ingest) {
    match outcome {
        Ingest::StateAccepted(_) => {
            metrics.bbl1_rx_accepted = metrics.bbl1_rx_accepted.saturating_add(1);
        }
        Ingest::HealthRequested => {
            metrics.bbq1_rx = metrics.bbq1_rx.saturating_add(1);
        }
        Ingest::Ignored => {}
    }
}

struct AsciiBuf {
    buf: [u8; 512],
    len: usize,
}

impl AsciiBuf {
    const fn new() -> Self {
        Self {
            buf: [0u8; 512],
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
    use leviathan_core::bytebus_lan::{HealthQuery, HealthReport};

    #[test]
    fn cross_fabric_studio_route_transforms_words_between_control_and_synth_ports() {
        let ctrl_peer: SocketAddrV4 = "192.168.77.10:9489".parse().unwrap();
        let synth_peer: SocketAddrV4 = "192.168.78.20:9489".parse().unwrap();

        // Same peer IP/port on DIFFERENT physical fabrics is valid; identical fabric+peer is rejected!
        assert!(StudioRoute::new(
            FabricId::ControlPort0,
            ctrl_peer,
            1,
            FabricId::ControlPort0,
            ctrl_peer,
            101,
            RouteOp::Identity,
            9
        )
        .is_none());

        let mut route = StudioRoute::new(
            FabricId::ControlPort0,
            ctrl_peer,
            2,
            FabricId::SynthPort1,
            synth_peer,
            102,
            RouteOp::Invert,
            42,
        )
        .unwrap();

        let in_frame = Frame {
            word: Some(0xa5),
            stream: 2,
            session: 9,
            seq: 1,
            publications: 3,
            micros: 500,
        };
        // Wrong ingress fabric must be ignored.
        assert!(route
            .try_forward(FabricId::SynthPort1, ctrl_peer, in_frame, 1_000)
            .is_none());

        let (dst_fab, to, wire) = route
            .try_forward(FabricId::ControlPort0, ctrl_peer, in_frame, 1_000)
            .unwrap();
        assert_eq!(dst_fab, FabricId::SynthPort1);
        assert_eq!(to, synth_peer);
        let out_frame = Frame::decode(&wire).unwrap();
        assert_eq!(out_frame.stream, 102);
        assert_eq!(out_frame.word, Some(0x5a));
        assert_eq!(route.forwarded(), 1);
    }

    #[test]
    fn dual_fabric_router_isolates_synth_tcp_and_routes_cross_fabric_studio_and_telemetry() {
        let ctrl_router_ip = Ipv4Addr::new(192, 168, 77, 2);
        let ctrl_peer_ip = Ipv4Addr::new(192, 168, 77, 1);
        let synth_router_ip = Ipv4Addr::new(192, 168, 78, 2);
        let synth_peer_ip = Ipv4Addr::new(192, 168, 78, 1);

        let ctrl_peer = SocketAddrV4::new(ctrl_peer_ip, DEFAULT_RELAY_PORT);
        let synth_peer = SocketAddrV4::new(synth_peer_ip, DEFAULT_BYTEBUS_PORT);

        let mut router = DualFabricRouter::new(RouterConfig {
            control_ip: ctrl_router_ip,
            bytebus_port: DEFAULT_BYTEBUS_PORT,
            control_peer: ctrl_peer,
            synth_fabric: Some(SynthFabricConfig {
                local_ip: synth_router_ip,
                synth_peer,
                prf_secret: [0x78; 16],
            }),
            tx_stream: 1,
            rx_stream: 3,
            receive_selected: true,
            session_entropy: 0x1234_5678_9abc,
            control_prf_secret: [0x77; 16],
        })
        .unwrap();

        assert!(router.has_dedicated_synth_port());
        assert_eq!(router.active_port_count(), 2);

        let xfab = StudioRoute::new(
            FabricId::ControlPort0,
            ctrl_peer,
            2,
            FabricId::SynthPort1,
            synth_peer,
            102,
            RouteOp::Invert,
            0xfeed_face,
        )
        .unwrap();
        assert!(router.upsert_route(xfab));

        // Peer stacks representing Studio host on Port 0 and instrument host on Port 1.
        let mut ctrl_host = Stack::new(Config::new(ctrl_peer_ip), [0x11; 16]);
        ctrl_host.udp_bind(DEFAULT_RELAY_PORT).unwrap();
        let mut synth_host = Stack::new(Config::new(synth_peer_ip), [0x22; 16]);
        synth_host.udp_bind(DEFAULT_BYTEBUS_PORT).unwrap();

        let timing = AudioTiming {
            callbacks: Some(250),
            deadline_misses: Some(0),
            xruns: Some(0),
            load_p99_permille: Some(85),
        };
        let heap_stats = ArenaStats {
            capacity_bytes: 32 * 1024 * 1024,
            live_bytes: 262_144,
            peak_live_bytes: 294_912,
            slab_cached_bytes: 8_192,
            large_free_bytes: 0,
            unallocated_tail_bytes: 33_284_096,
            free_segments: 0,
            alloc_count: 64,
            dealloc_count: 18,
            oom_failures: 0,
        };

        let pump = |now_us: u64,
                    router: &mut DualFabricRouter,
                    ctrl_host: &mut Stack,
                    synth_host: &mut Stack|
         -> (usize, usize) {
            let mut c2r = Vec::new();
            let mut s2r = Vec::new();
            ctrl_host.poll(Instant(now_us), |pkt| c2r.push(pkt.to_vec()));
            synth_host.poll(Instant(now_us), |pkt| s2r.push(pkt.to_vec()));
            for p in &c2r {
                router.receive_ipv4(FabricId::ControlPort0, now_us, p);
            }
            for p in &s2r {
                router.receive_ipv4(FabricId::SynthPort1, now_us, p);
            }
            let mut r2c = Vec::new();
            let mut r2s = Vec::new();
            router.step(
                Some(0x3c),
                12,
                timing,
                heap_stats,
                now_us,
                |pkt| r2c.push(pkt.to_vec()),
                |pkt| r2s.push(pkt.to_vec()),
            );
            for p in &r2c {
                ctrl_host.receive(Instant(now_us), p);
            }
            for p in &r2s {
                synth_host.receive(Instant(now_us), p);
            }
            (r2c.len(), r2s.len())
        };

        // 1. Stealth check: TCP SYN to SynthPort1 :9480 must produce ZERO TCP replies (only periodic UDP :9489 BBL1 at t=50_000).
        let _stealth_conn = synth_host
            .tcp_connect(
                Instant(1_000),
                SocketAddrV4::new(synth_router_ip, DEFAULT_CONTROL_TCP_PORT),
            )
            .unwrap();
        // Advance router past initial 40ms BBL1 tick first at t=50_000, then test pure TCP SYN on SynthPort1 at t=51_000.
        let _ = pump(50_000, &mut router, &mut ctrl_host, &mut synth_host);
        let _stealth_conn2 = synth_host
            .tcp_connect(
                Instant(51_000),
                SocketAddrV4::new(synth_router_ip, DEFAULT_CONTROL_TCP_PORT),
            )
            .unwrap();
        let (_c_pkts, s_pkts) = pump(51_000, &mut router, &mut ctrl_host, &mut synth_host);
        assert_eq!(s_pkts, 0, "stealth SynthPort1 must silently drop TCP SYN");

        // Valid management traffic on the wrong NIC must not consume the
        // query allowance or send any response to either peer.
        let probe = HealthQuery {
            stream: 1,
            session: router.endpoint().session(),
        }
        .try_encode()
        .unwrap();
        synth_host
            .udp_send(
                DEFAULT_BYTEBUS_PORT,
                SocketAddrV4::new(synth_router_ip, DEFAULT_BYTEBUS_PORT),
                &probe,
            )
            .unwrap();
        let replies = pump(52_000, &mut router, &mut ctrl_host, &mut synth_host);
        assert_eq!(replies, (0, 0));
        assert_eq!(router.metrics().bbq1_rx, 0);

        // 2. BBL1 state frame on SynthPort1 updates synthesis_remote_word; cross-fabric Studio frame on ControlPort0 exits SynthPort1!
        let bbl1_in = Frame {
            word: Some(0x6b),
            stream: 3,
            session: 77,
            seq: 1,
            publications: 5,
            micros: 60_000,
        }
        .try_encode()
        .unwrap();
        synth_host
            .udp_send(
                DEFAULT_BYTEBUS_PORT,
                SocketAddrV4::new(synth_router_ip, DEFAULT_BYTEBUS_PORT),
                &bbl1_in,
            )
            .unwrap();

        let xfab_in = Frame {
            word: Some(0x0f),
            stream: 2,
            session: 88,
            seq: 1,
            publications: 9,
            micros: 60_000,
        }
        .try_encode()
        .unwrap();
        ctrl_host
            .udp_send(
                DEFAULT_RELAY_PORT,
                SocketAddrV4::new(ctrl_router_ip, DEFAULT_BYTEBUS_PORT),
                &xfab_in,
            )
            .unwrap();

        let bbq1 = HealthQuery {
            stream: 1,
            session: router.endpoint().session(),
        }
        .try_encode()
        .unwrap();
        ctrl_host
            .udp_send(
                DEFAULT_RELAY_PORT,
                SocketAddrV4::new(ctrl_router_ip, DEFAULT_BYTEBUS_PORT),
                &bbq1,
            )
            .unwrap();

        let _ = pump(1_060_000, &mut router, &mut ctrl_host, &mut synth_host);
        assert_eq!(router.synthesis_remote_word(1_060_000), Some(0x6b));

        let mut got_router_bbl1 = false;
        let mut got_xfab_invert = false;
        while let Ok((_src, pay)) = synth_host.udp_recv(DEFAULT_BYTEBUS_PORT) {
            if let Some(f) = Frame::decode(&pay) {
                if f.stream == 1 && f.word == Some(0x3c) {
                    got_router_bbl1 = true;
                }
                if f.stream == 102 && f.word == Some(0xf0) {
                    got_xfab_invert = true;
                }
            }
        }
        assert!(got_router_bbl1, "router must emit 25 Hz BBL1 on SynthPort1");
        assert!(
            got_xfab_invert,
            "ControlPort0 stream 2 (0x0F) must arrive on SynthPort1 as stream 102 (0xF0)"
        );

        let mut got_bbc1 = false;
        while let Ok((_src, pay)) = ctrl_host.udp_recv(DEFAULT_RELAY_PORT) {
            if let Some(h) = HealthReport::decode(&pay) {
                assert_eq!(h.timing.callbacks, Some(250));
                assert!(h.remote_valid);
                assert_eq!(h.received, 1);
                got_bbc1 = true;
            }
        }
        assert!(got_bbc1, "ControlPort0 must answer BBQ1 with BBC1");

        // 3. ControlPort0 TCP :9480 ASCII telemetry inspection.
        let tcp_id = ctrl_host
            .tcp_connect(
                Instant(1_070_000),
                SocketAddrV4::new(ctrl_router_ip, DEFAULT_CONTROL_TCP_PORT),
            )
            .unwrap();
        let _ = pump(1_070_000, &mut router, &mut ctrl_host, &mut synth_host);
        let _ = pump(1_071_000, &mut router, &mut ctrl_host, &mut synth_host);
        let sent = ctrl_host.tcp_send(tcp_id, b"STAT\n").unwrap();
        assert_eq!(sent, 5);
        let _ = pump(1_072_000, &mut router, &mut ctrl_host, &mut synth_host);
        let mut resp = [0u8; 512];
        let n = ctrl_host.tcp_recv(tcp_id, &mut resp).unwrap();
        let text = core::str::from_utf8(&resp[..n]).unwrap();
        assert!(
            text.starts_with("LEVIATHAN-EFI v0.2 ports=2"),
            "got: {}",
            text
        );
        assert!(text.contains("xfab=1"), "got: {}", text);
        assert!(text.contains("heap_live=262144"), "got: {}", text);
        assert!(text.contains("heap_oom=0"), "got: {}", text);
    }
}
