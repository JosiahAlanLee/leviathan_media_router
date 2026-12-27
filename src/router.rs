// SPDX-License-Identifier: BSD-3-Clause
#![forbid(unsafe_code)]
//! Split-plane dual-NIC ByteBus LAN v1 media-router control and data plane:
//! - **Control Fabric (`Port 0`, e.g. `192.168.77.2/24`)**: `UDP :9489` control/relay
//!   ingress, `UDP :7` echo, solicited `BBQ1` -> `BBC1` management health telemetry,
//!   and `TCP :9480` line-framed ASCII status/heap inspector + live runtime
//!   ByteBus Studio route, Score (`BPM`, `PATTERN`, `CHAIN`, `PLAY`/`STOP`/`FILL`),
//!   and per-lane `SynthRack` (`LANES`, `MACHINES`, `LANE <0..7> MACHINE|LEVEL|PAN|DELAY|FX|MIX|MUTE|PARAM`)
//!   reconfiguration plane.
//! - **Synth Fabric (`Port 1`, e.g. `192.168.78.2/24`, optional dedicated NIC)**:
//!   hardened `stealth = true` `rnet_core::Stack` with **zero TCP listeners**,
//!   exposing only `UDP :9489` low-jitter `BBL1` state transport + ICMP ping
//!   (ignoring `BBQ1` management queries so `Port 1` never emits `BBC1`),
//!   falling back seamlessly to `Port 0` on single-NIC hardware.
//! - **8-Route Cross-Fabric Studio Matrix**: validates 750 ms receive leases on
//!   ingress and forwards bitwise-transformed (`Identity`, `Invert`, `And`, `Xor`)
//!   `BBL1` datagrams across `Port 0 <-> Port 1` (or intra-fabric peers).

use core::fmt::{self, Write as FmtWrite};
use core::net::{Ipv4Addr, SocketAddrV4};

use leviathan_core::bytebus_lan::{
    is_private_lan_ipv4, normalize_session, AudioTiming, ClientKind, Endpoint, Frame, Ingest,
    Receiver, MAX_VALUE,
};
use leviathan_core::{MAX_CHAIN_ENTRIES, NUM_LANES};
use rnet_core::{Config, ConnId, Instant, Stack, TcpError, UdpError};
use rnet_efi::alloc_arena::ArenaStats;

pub const DEFAULT_BYTEBUS_PORT: u16 = 9_489;
pub const DEFAULT_RELAY_PORT: u16 = 9_488;
pub const DEFAULT_ECHO_PORT: u16 = 7;
pub const DEFAULT_CONTROL_TCP_PORT: u16 = 9_480;
pub const MAX_STUDIO_ROUTES: usize = 8;

/// Safe musical tempo bounds (`20.0 BPM ..= 300.0 BPM`) in tenths of a BPM.
pub const MIN_BPM_TENTHS: u32 = 200;
pub const MAX_BPM_TENTHS: u32 = 3_000;

/// Fixed-point milli-unit bounds matching `leviathan_dsp::LaneChannel::is_valid`.
pub const LEVEL_MAX_MILLIS: i32 = 1_250;
pub const PAN_MIN_MILLIS: i32 = -1_000;
pub const PAN_MAX_MILLIS: i32 = 1_000;
pub const SEND_MAX_MILLIS: i32 = 1_000;

/// Physical or logical network fabric selector for split-plane routing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FabricId {
    /// Port 0: Control plane, `ByteBus Studio` management (`BBQ1`/`BBC1`, `TCP :9480`), and relay.
    ControlPort0 = 0,
    /// Port 1: Dedicated low-jitter real-time instrument/synth fabric (`stealth`, no TCP listeners).
    SynthPort1 = 1,
}

impl FabricId {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ControlPort0 => "ctrl0",
            Self::SynthPort1 => "synth1",
        }
    }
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

impl fmt::Display for RouteOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Identity => f.write_str("id"),
            Self::Invert => f.write_str("inv"),
            Self::And(m) => write!(f, "and:{:#04x}", m),
            Self::Xor(m) => write!(f, "xor:{:#04x}", m),
        }
    }
}

/// Pattern launch quantization mode for live `TCP :9480` Score control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatternLaunchMode {
    /// Queue pattern transition cleanly on the next row-0 bar boundary.
    Queue,
    /// Jump immediately to row 0 of the target pattern and retrigger voice gates.
    Immediate,
}

/// Read-only transport/tempo snapshot exposed by [`ScoreControl`] to `TCP :9480`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScoreSnapshot {
    pub bpm_tenths: u32,
    pub playing: bool,
    pub fill_active: bool,
    pub active_pattern: usize,
    pub pattern_count: usize,
    pub queued_pattern: Option<usize>,
    pub chain_entry: Option<usize>,
    pub chain_len: usize,
}

/// Read-only per-lane `SynthRack` machine and mixer strip snapshot in milli-units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaneSnapshot {
    pub lane: usize,
    pub machine_id: usize,
    pub machine_slug: &'static str,
    pub audible: bool,
    pub level_millis: i32,
    pub pan_millis: i32,
    pub delay_send_millis: i32,
    pub fx_send_millis: i32,
}

/// Runtime control interface connecting `TCP :9480` management commands to the
/// bare-metal Score v3 player and `SynthRack`.
pub trait ScoreControl {
    fn score_snapshot(&self) -> ScoreSnapshot;
    fn set_bpm_tenths(&mut self, bpm_tenths: u32) -> bool;
    fn select_pattern(&mut self, index: usize, mode: PatternLaunchMode) -> bool;
    fn launch_chain(&mut self) -> bool;
    fn set_chain_entries(&mut self, entries: &[u8]) -> bool;
    fn set_playing(&mut self, playing: bool);
    fn reset_transport(&mut self);
    fn set_fill(&mut self, fill_active: bool);

    fn lane_count(&self) -> usize {
        NUM_LANES
    }
    fn audible_lane_mask(&self) -> u8 {
        0xff
    }
    fn machine_count(&self) -> usize {
        0
    }
    fn machine_slug(&self, _id: usize) -> Option<&'static str> {
        None
    }
    fn lane_snapshot(&self, _lane: usize) -> Option<LaneSnapshot> {
        None
    }
    fn set_lane_machine(&mut self, _lane: usize, _machine_token: &str) -> bool {
        false
    }
    fn set_lane_level_millis(&mut self, _lane: usize, _level_millis: i32) -> bool {
        false
    }
    fn set_lane_pan_millis(&mut self, _lane: usize, _pan_millis: i32) -> bool {
        false
    }
    fn set_lane_delay_send_millis(&mut self, _lane: usize, _delay_millis: i32) -> bool {
        false
    }
    fn set_lane_fx_send_millis(&mut self, _lane: usize, _fx_millis: i32) -> bool {
        false
    }
    fn set_lane_mix_millis(
        &mut self,
        _lane: usize,
        _level_millis: i32,
        _pan_millis: i32,
        _delay_millis: i32,
        _fx_millis: Option<i32>,
    ) -> bool {
        false
    }
    fn set_lane_audible(&mut self, _lane: usize, _audible: bool) -> bool {
        false
    }
    fn set_lane_param_millis(&mut self, _lane: usize, _param_idx: usize, _val_millis: i32) -> bool {
        false
    }
}

/// No-op [`ScoreControl`] implementation for standalone router tests without DSP.
impl ScoreControl for () {
    fn score_snapshot(&self) -> ScoreSnapshot {
        ScoreSnapshot {
            bpm_tenths: 1_240,
            playing: true,
            fill_active: false,
            active_pattern: 0,
            pattern_count: 1,
            queued_pattern: None,
            chain_entry: Some(0),
            chain_len: 1,
        }
    }
    fn set_bpm_tenths(&mut self, bpm_tenths: u32) -> bool {
        (MIN_BPM_TENTHS..=MAX_BPM_TENTHS).contains(&bpm_tenths)
    }
    fn select_pattern(&mut self, index: usize, _mode: PatternLaunchMode) -> bool {
        index == 0
    }
    fn launch_chain(&mut self) -> bool {
        true
    }
    fn set_chain_entries(&mut self, entries: &[u8]) -> bool {
        !entries.is_empty() && entries.iter().all(|&e| e == 0)
    }
    fn set_playing(&mut self, _playing: bool) {}
    fn reset_transport(&mut self) {}
    fn set_fill(&mut self, _fill_active: bool) {}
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
    pub tcp_commands: u64,
    pub local_commands: u64,
}

const TCP_LINE_CAP: usize = 256;

struct TcpLineAssembler {
    buf: [u8; TCP_LINE_CAP],
    len: usize,
    overflowed: bool,
}

impl TcpLineAssembler {
    const fn new() -> Self {
        Self {
            buf: [0u8; TCP_LINE_CAP],
            len: 0,
            overflowed: false,
        }
    }

    fn clear(&mut self) {
        self.len = 0;
        self.overflowed = false;
    }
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
    route_epoch: u64,
    active_tcp: Option<ConnId>,
    tcp_line: TcpLineAssembler,
    tcp_reply: AsciiBuf,
    metrics: RouterMetrics,
}

impl core::fmt::Debug for DualFabricRouter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DualFabricRouter")
            .field("bytebus_port", &self.bytebus_port)
            .field("control_peer", &self.control_peer)
            .field("synth_peer", &self.synth_peer)
            .field("synth_on_port1", &self.synth_on_port1)
            .field("receive_selected", &self.receive_selected)
            .field("route_count", &self.route_count)
            .field("has_active_tcp", &self.active_tcp.is_some())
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
            route_epoch: 1,
            active_tcp: None,
            tcp_line: TcpLineAssembler::new(),
            tcp_reply: AsciiBuf::new(),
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
    pub const fn route_count(&self) -> usize {
        self.route_count
    }

    #[inline]
    pub const fn routes(&self) -> &[Option<StudioRoute>; MAX_STUDIO_ROUTES] {
        &self.routes
    }

    #[inline]
    pub const fn has_active_tcp(&self) -> bool {
        self.active_tcp.is_some()
    }

    #[inline]
    pub const fn receive_selected(&self) -> bool {
        self.receive_selected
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

    /// Removes the Studio route targeting `(dest_fabric, dest_peer, dest_stream)`.
    pub fn remove_route(
        &mut self,
        dest_fabric: FabricId,
        dest_peer: SocketAddrV4,
        dest_stream: u16,
    ) -> bool {
        for slot in &mut self.routes {
            let matches = match slot {
                Some(r) => {
                    r.dest_fabric == dest_fabric
                        && r.dest_peer == dest_peer
                        && r.dest_stream == dest_stream
                }
                None => false,
            };
            if matches {
                *slot = None;
                self.route_count = self.route_count.saturating_sub(1);
                return true;
            }
        }
        false
    }

    /// Clears all installed Studio routes.
    pub fn clear_routes(&mut self) {
        self.routes = [None; MAX_STUDIO_ROUTES];
        self.route_count = 0;
    }

    fn next_route_entropy(&mut self, now_us: u64) -> u64 {
        self.route_epoch = self.route_epoch.wrapping_add(1);
        self.endpoint.session()
            ^ now_us.rotate_left(17)
            ^ self.route_epoch.wrapping_mul(0x9e37_79b9_7f4a_7c15)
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
    /// strictly on `ControlPort0`, servicing `TCP :9480` runtime Studio/Score/Rack
    /// commands & heap/audio inspection on `Port 0`, and flushing outbound IPv4
    /// packets via `emit_ctrl_ipv4` and `emit_synth_ipv4`.
    #[allow(clippy::too_many_arguments)]
    pub fn step<S: ScoreControl>(
        &mut self,
        score: &mut S,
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
            if src == self.control_peer
                && (!self.synth_on_port1 || payload.get(..4) == Some(b"BBQ1"))
            {
                let outcome = self.endpoint.ingest(&payload, now_us);
                record_endpoint_ingest(&mut self.metrics, outcome);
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

        // 3. Drain UDP :9489 on Synth Port 1 (dedicated low-jitter BBL1 synthesis input + Studio routes;
        //    BBQ1 management queries on Synth Port 1 are strictly ignored!).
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

        // 6. Solicited 1 Hz BBC1 management health reply strictly on the control port.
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

        // 7. Service TCP :9480 runtime Studio/Score/Rack commands + live ASCII telemetry on Control Port 0.
        self.service_control_tcp(score, local_word, audio_timing, heap_stats, now_us);

        // 8. Flush outbound IPv4 packets onto each physical NIC's Ethernet II interface.
        self.ctrl_stack.poll(Instant(now_us), &mut emit_ctrl_ipv4);
        if let Some(s) = &mut self.synth_stack {
            s.poll(Instant(now_us), &mut emit_synth_ipv4);
        }
    }

    fn service_control_tcp<S: ScoreControl>(
        &mut self,
        score: &mut S,
        local_word: Option<u8>,
        audio_timing: AudioTiming,
        heap_stats: ArenaStats,
        now_us: u64,
    ) {
        if self.active_tcp.is_none() {
            if let Some((id, peer)) = self.ctrl_stack.tcp_accept(DEFAULT_CONTROL_TCP_PORT) {
                if is_private_lan_ipv4(peer.ip().octets()) {
                    self.active_tcp = Some(id);
                    self.tcp_reply.clear();
                    self.tcp_line.clear();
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
            self.tcp_line.clear();
            return;
        }
        // Drain the previous command before consuming another. Leave unread
        // bytes in TCP's receive window when the controller isn't keeping up.
        if !self.flush_reply(id) {
            return;
        }
        let mut commands = 0;
        for _ in 0..256 {
            let mut byte = [0];
            match self.ctrl_stack.tcp_recv(id, &mut byte) {
                Err(TcpError::WouldBlock) => break,
                Ok(0) | Err(_) => {
                    self.ctrl_stack.tcp_close(Instant(now_us), id);
                    self.active_tcp = None;
                    self.tcp_line.clear();
                    break;
                }
                Ok(_) => {}
            }
            if byte[0] == b'\r' {
                continue;
            }
            if byte[0] != b'\n' {
                let line = &mut self.tcp_line;
                if line.len == TCP_LINE_CAP {
                    line.overflowed = true;
                } else {
                    line.buf[line.len] = byte[0];
                    line.len += 1;
                }
                continue;
            }

            let line = core::mem::replace(&mut self.tcp_line, TcpLineAssembler::new());
            let mut reply = AsciiBuf::new();
            if line.overflowed {
                let _ = writeln!(reply, "ERR line_too_long");
            } else if let Ok(raw) = core::str::from_utf8(&line.buf[..line.len]) {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                self.execute_control_line(
                    trimmed,
                    true,
                    score,
                    local_word,
                    audio_timing,
                    heap_stats,
                    now_us,
                    &mut reply,
                );
            } else {
                let _ = writeln!(reply, "ERR invalid_utf8");
            }
            if reply.overflowed {
                reply.clear();
                let _ = writeln!(reply, "ERR reply_too_long");
            }
            self.tcp_reply = reply;
            commands += 1;
            if !self.flush_reply(id) || commands == 12 {
                break;
            }
        }
    }

    fn flush_reply(&mut self, id: ConnId) -> bool {
        let reply = &mut self.tcp_reply;
        if reply.sent < reply.len {
            match self
                .ctrl_stack
                .tcp_send(id, &reply.buf[reply.sent..reply.len])
            {
                Ok(n) => reply.sent += n,
                Err(TcpError::WouldBlock) => return false,
                Err(_) => {
                    self.ctrl_stack.tcp_abort(id);
                    self.active_tcp = None;
                    return false;
                }
            }
        }
        reply.sent == reply.len
    }

    /// Executes one control command line locally (from the UEFI keyboard shell or
    /// a FAT32 `.CFG` script) using the exact `TCP :9480` command grammar without
    /// incrementing remote wire `tcp_inspections`.
    #[allow(clippy::too_many_arguments)]
    pub fn exec_command_line<S: ScoreControl>(
        &mut self,
        line: &str,
        score: &mut S,
        local_word: Option<u8>,
        audio_timing: AudioTiming,
        heap_stats: ArenaStats,
        now_us: u64,
        out: &mut dyn FmtWrite,
    ) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            return;
        }
        let mut reply = AsciiBuf::new();
        self.execute_control_line(
            trimmed,
            false,
            score,
            local_word,
            audio_timing,
            heap_stats,
            now_us,
            &mut reply,
        );
        if reply.overflowed {
            let _ = writeln!(out, "ERR reply_too_long");
        } else if let Ok(s) = core::str::from_utf8(&reply.buf[..reply.len]) {
            let _ = out.write_str(s);
        }
    }

    /// Serializes live Score tempo/pattern/transport, 8-lane `SynthRack` machines
    /// and mixer strips, and active ByteBus Studio routes as a deterministic,
    /// replayable `.CFG` script compatible with `LOAD` and `TCP :9480`.
    pub fn format_current_config<S: ScoreControl>(&self, score: &S, out: &mut dyn FmtWrite) {
        let snap = score.score_snapshot();
        let _ = writeln!(out, "# LEVIATHAN-EFI v0.2 live workstation config");
        let _ = writeln!(out, "BPM {}.{}", snap.bpm_tenths / 10, snap.bpm_tenths % 10);
        let _ = writeln!(out, "PATTERN NOW {}", snap.active_pattern);
        let _ = writeln!(out, "FILL {}", if snap.fill_active { "ON" } else { "OFF" });
        let _ = writeln!(
            out,
            "RX {}",
            if self.receive_selected { "ON" } else { "OFF" }
        );
        let _ = writeln!(out, "{}", if snap.playing { "PLAY" } else { "STOP" });
        let lane_total = score.lane_count();
        for lane in 0..lane_total {
            if let Some(ls) = score.lane_snapshot(lane) {
                let _ = writeln!(out, "LANE {} MACHINE {}", ls.lane, ls.machine_slug);
                let _ = writeln!(
                    out,
                    "LANE {} MIX {} {} {} {}",
                    ls.lane,
                    FmtMillis(ls.level_millis),
                    FmtMillis(ls.pan_millis),
                    FmtMillis(ls.delay_send_millis),
                    FmtMillis(ls.fx_send_millis),
                );
                let _ = writeln!(
                    out,
                    "LANE {} AUDIBLE {}",
                    ls.lane,
                    if ls.audible { "ON" } else { "OFF" }
                );
            }
        }
        let _ = writeln!(out, "ROUTE CLEAR");
        for rt in self.routes.iter().flatten() {
            let _ = writeln!(
                out,
                "ROUTE SET {} {} {} {} {} {} {}",
                rt.source_fabric.as_str(),
                rt.source_peer,
                rt.source_stream,
                rt.dest_fabric.as_str(),
                rt.dest_peer,
                rt.dest_stream,
                rt.op,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_control_line<S: ScoreControl>(
        &mut self,
        line: &str,
        is_remote_tcp: bool,
        score: &mut S,
        local_word: Option<u8>,
        audio_timing: AudioTiming,
        heap_stats: ArenaStats,
        now_us: u64,
        reply: &mut AsciiBuf,
    ) {
        if is_remote_tcp {
            self.metrics.tcp_commands = self.metrics.tcp_commands.saturating_add(1);
        } else {
            self.metrics.local_commands = self.metrics.local_commands.saturating_add(1);
        }
        let mut words = line.split_ascii_whitespace();
        let verb = match words.next() {
            Some(v) => v,
            None => return,
        };

        if verb.eq_ignore_ascii_case("STATUS") || verb.eq_ignore_ascii_case("STAT") {
            let snap = score.score_snapshot();
            let remote = self.endpoint.remote_word(now_us);
            let _ = writeln!(
                reply,
                "LEVIATHAN-EFI v0.2 ports={} session={} up_ms={} bpm={}.{} pat={} playing={} fill={} lanes_mask={:#04x} routes={} tx_word={:?} rx_word={:?} bbl1_tx={} bbl1_rx={} bbc1_tx={} relayed={} xfab={} cb={:?} xruns={:?} misses={:?} p99={:?} heap_live={} heap_slab={} heap_free={} heap_oom={}",
                self.active_port_count(),
                self.endpoint.session(),
                now_us / 1_000,
                snap.bpm_tenths / 10,
                snap.bpm_tenths % 10,
                snap.active_pattern,
                snap.playing,
                snap.fill_active,
                score.audible_lane_mask(),
                self.route_count,
                local_word,
                remote,
                self.metrics.bbl1_tx,
                self.metrics.bbl1_rx_accepted,
                self.metrics.bbc1_tx,
                self.metrics.relayed_frames,
                self.metrics.cross_fabric_relayed,
                audio_timing.callbacks,
                audio_timing.xruns,
                audio_timing.deadline_misses,
                audio_timing.load_p99_permille,
                heap_stats.live_bytes,
                heap_stats.slab_cached_bytes,
                heap_stats.large_free_bytes + heap_stats.unallocated_tail_bytes,
                heap_stats.oom_failures,
            );
            if is_remote_tcp {
                self.metrics.tcp_inspections = self.metrics.tcp_inspections.saturating_add(1);
            }
            return;
        }

        if verb.eq_ignore_ascii_case("HELP") {
            let _ = writeln!(
                reply,
                "OK HELP cmds=STATUS|ROUTES|ROUTE SET/DEL/CLEAR|BPM <20.0..300.0>|PATTERN [QUEUE|NOW] <idx>|PATTERN CHAIN|CHAIN <p0,...>|PLAY|STOP|RESET|FILL <ON|OFF>|RX <ON|OFF>|LANES|MACHINES|LANE <0..7> [GET|MACHINE <slug_or_id>|LEVEL <0..1.25>|PAN <-1..1>|DELAY <0..1>|FX <0..1>|MIX <lvl> <pan> <dly> [fx]|MUTE <ON|OFF>|AUDIBLE <ON|OFF>|PARAM <0..7> <0..1>]"
            );
            return;
        }

        if verb.eq_ignore_ascii_case("LANES") {
            if words.next().is_some() {
                let _ = writeln!(reply, "ERR LANES unexpected_args");
                return;
            }
            let count = score.lane_count();
            for lane in 0..count {
                if let Some(ls) = score.lane_snapshot(lane) {
                    write_lane_line("LANE", ls, reply);
                }
            }
            let _ = writeln!(
                reply,
                "OK LANES count={} mask={:#04x}",
                count,
                score.audible_lane_mask()
            );
            return;
        }

        if verb.eq_ignore_ascii_case("MACHINES") {
            if words.next().is_some() {
                let _ = writeln!(reply, "ERR MACHINES unexpected_args");
                return;
            }
            let total = score.machine_count();
            let _ = write!(reply, "OK MACHINES count={} list=", total);
            let mut first = true;
            for id in 0..total {
                if let Some(slug) = score.machine_slug(id) {
                    if !first {
                        let _ = reply.write_str(",");
                    }
                    let _ = write!(reply, "{}:{}", id, slug);
                    first = false;
                }
            }
            let _ = writeln!(reply);
            return;
        }

        if verb.eq_ignore_ascii_case("LANE") {
            let lane_s = match words.next() {
                Some(s) => s,
                None => {
                    let _ = writeln!(reply, "ERR LANE missing_index");
                    return;
                }
            };
            let lane = match lane_s.parse::<usize>() {
                Ok(idx) if idx < score.lane_count() => idx,
                _ => {
                    let _ = writeln!(reply, "ERR LANE out_of_range");
                    return;
                }
            };
            let sub = match words.next() {
                Some(s) => s,
                None => {
                    match score.lane_snapshot(lane) {
                        Some(ls) => write_lane_line("OK LANE", ls, reply),
                        None => {
                            let _ = writeln!(reply, "ERR LANE unavailable");
                        }
                    }
                    return;
                }
            };
            if sub.eq_ignore_ascii_case("GET") {
                if words.next().is_some() {
                    let _ = writeln!(reply, "ERR LANE unexpected_args");
                    return;
                }
                match score.lane_snapshot(lane) {
                    Some(ls) => write_lane_line("OK LANE", ls, reply),
                    None => {
                        let _ = writeln!(reply, "ERR LANE unavailable");
                    }
                }
                return;
            }
            if sub.eq_ignore_ascii_case("MACHINE") || sub.eq_ignore_ascii_case("MACH") {
                let tok = match (words.next(), words.next()) {
                    (Some(t), None) => t,
                    _ => {
                        let _ = writeln!(reply, "ERR LANE usage_lane_<idx>_machine_<slug_or_id>");
                        return;
                    }
                };
                if score.set_lane_machine(lane, tok) {
                    if let Some(ls) = score.lane_snapshot(lane) {
                        write_lane_line("OK LANE", ls, reply);
                    }
                } else {
                    let _ = writeln!(reply, "ERR LANE unknown_machine");
                }
                return;
            }
            if sub.eq_ignore_ascii_case("LEVEL") || sub.eq_ignore_ascii_case("LVL") {
                let val_s = match (words.next(), words.next()) {
                    (Some(v), None) => v,
                    _ => {
                        let _ = writeln!(reply, "ERR LANE usage_lane_<idx>_level_<0.0..1.25>");
                        return;
                    }
                };
                let millis = match parse_signed_millis(val_s, 0, LEVEL_MAX_MILLIS) {
                    Some(m) => m,
                    None => {
                        let _ = writeln!(reply, "ERR LANE range_level_0.0_to_1.25");
                        return;
                    }
                };
                if score.set_lane_level_millis(lane, millis) {
                    if let Some(ls) = score.lane_snapshot(lane) {
                        write_lane_line("OK LANE", ls, reply);
                    }
                } else {
                    let _ = writeln!(reply, "ERR LANE rejected");
                }
                return;
            }
            if sub.eq_ignore_ascii_case("PAN") {
                let val_s = match (words.next(), words.next()) {
                    (Some(v), None) => v,
                    _ => {
                        let _ = writeln!(reply, "ERR LANE usage_lane_<idx>_pan_<-1.0..1.0>");
                        return;
                    }
                };
                let millis = match parse_signed_millis(val_s, PAN_MIN_MILLIS, PAN_MAX_MILLIS) {
                    Some(m) => m,
                    None => {
                        let _ = writeln!(reply, "ERR LANE range_pan_-1.0_to_1.0");
                        return;
                    }
                };
                if score.set_lane_pan_millis(lane, millis) {
                    if let Some(ls) = score.lane_snapshot(lane) {
                        write_lane_line("OK LANE", ls, reply);
                    }
                } else {
                    let _ = writeln!(reply, "ERR LANE rejected");
                }
                return;
            }
            if sub.eq_ignore_ascii_case("DELAY")
                || sub.eq_ignore_ascii_case("DELAY_SEND")
                || sub.eq_ignore_ascii_case("SEND")
            {
                let val_s = match (words.next(), words.next()) {
                    (Some(v), None) => v,
                    _ => {
                        let _ = writeln!(reply, "ERR LANE usage_lane_<idx>_delay_<0.0..1.0>");
                        return;
                    }
                };
                let millis = match parse_signed_millis(val_s, 0, SEND_MAX_MILLIS) {
                    Some(m) => m,
                    None => {
                        let _ = writeln!(reply, "ERR LANE range_delay_0.0_to_1.0");
                        return;
                    }
                };
                if score.set_lane_delay_send_millis(lane, millis) {
                    if let Some(ls) = score.lane_snapshot(lane) {
                        write_lane_line("OK LANE", ls, reply);
                    }
                } else {
                    let _ = writeln!(reply, "ERR LANE rejected");
                }
                return;
            }
            if sub.eq_ignore_ascii_case("FX") || sub.eq_ignore_ascii_case("FX_SEND") {
                let val_s = match (words.next(), words.next()) {
                    (Some(v), None) => v,
                    _ => {
                        let _ = writeln!(reply, "ERR LANE usage_lane_<idx>_fx_<0.0..1.0>");
                        return;
                    }
                };
                let millis = match parse_signed_millis(val_s, 0, SEND_MAX_MILLIS) {
                    Some(m) => m,
                    None => {
                        let _ = writeln!(reply, "ERR LANE range_fx_0.0_to_1.0");
                        return;
                    }
                };
                if score.set_lane_fx_send_millis(lane, millis) {
                    if let Some(ls) = score.lane_snapshot(lane) {
                        write_lane_line("OK LANE", ls, reply);
                    }
                } else {
                    let _ = writeln!(reply, "ERR LANE rejected");
                }
                return;
            }
            if sub.eq_ignore_ascii_case("MIX") {
                let (lvl_s, pan_s, dly_s, fx_opt_s) = match (
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                ) {
                    (Some(a), Some(b), Some(c), None, None) => (a, b, c, None),
                    (Some(a), Some(b), Some(c), Some(d), None) => (a, b, c, Some(d)),
                    _ => {
                        let _ = writeln!(
                            reply,
                            "ERR LANE usage_lane_<idx>_mix_<level>_<pan>_<delay>_[fx]"
                        );
                        return;
                    }
                };
                let (lvl_m, pan_m, dly_m) = match (
                    parse_signed_millis(lvl_s, 0, LEVEL_MAX_MILLIS),
                    parse_signed_millis(pan_s, PAN_MIN_MILLIS, PAN_MAX_MILLIS),
                    parse_signed_millis(dly_s, 0, SEND_MAX_MILLIS),
                ) {
                    (Some(l), Some(p), Some(d)) => (l, p, d),
                    _ => {
                        let _ = writeln!(reply, "ERR LANE invalid_mix_ranges");
                        return;
                    }
                };
                let fx_m = match fx_opt_s {
                    Some(fs) => match parse_signed_millis(fs, 0, SEND_MAX_MILLIS) {
                        Some(f) => Some(f),
                        None => {
                            let _ = writeln!(reply, "ERR LANE invalid_mix_ranges");
                            return;
                        }
                    },
                    None => None,
                };
                if score.set_lane_mix_millis(lane, lvl_m, pan_m, dly_m, fx_m) {
                    if let Some(ls) = score.lane_snapshot(lane) {
                        write_lane_line("OK LANE", ls, reply);
                    }
                } else {
                    let _ = writeln!(reply, "ERR LANE rejected");
                }
                return;
            }
            if sub.eq_ignore_ascii_case("MUTE") || sub.eq_ignore_ascii_case("AUDIBLE") {
                let flag_s = match (words.next(), words.next()) {
                    (Some(f), None) => f,
                    _ => {
                        let _ = writeln!(reply, "ERR LANE usage_mute_or_audible_on_off");
                        return;
                    }
                };
                let flag = match parse_bool_toggle(flag_s) {
                    Some(b) => b,
                    None => {
                        let _ = writeln!(reply, "ERR LANE usage_mute_or_audible_on_off");
                        return;
                    }
                };
                let audible = if sub.eq_ignore_ascii_case("MUTE") {
                    !flag
                } else {
                    flag
                };
                if score.set_lane_audible(lane, audible) {
                    if let Some(ls) = score.lane_snapshot(lane) {
                        write_lane_line("OK LANE", ls, reply);
                    }
                } else {
                    let _ = writeln!(reply, "ERR LANE rejected");
                }
                return;
            }
            if sub.eq_ignore_ascii_case("PARAM") {
                let (slot_s, val_s) = match (words.next(), words.next(), words.next()) {
                    (Some(s), Some(v), None) => (s, v),
                    _ => {
                        let _ =
                            writeln!(reply, "ERR LANE usage_lane_<idx>_param_<0..7>_<0.0..1.0>");
                        return;
                    }
                };
                let slot = match slot_s.parse::<usize>() {
                    Ok(idx) => idx,
                    Err(_) => {
                        let _ = writeln!(reply, "ERR LANE invalid_param_slot");
                        return;
                    }
                };
                let val_m = match parse_signed_millis(val_s, 0, SEND_MAX_MILLIS) {
                    Some(m) => m,
                    None => {
                        let _ = writeln!(reply, "ERR LANE range_param_0.0_to_1.0");
                        return;
                    }
                };
                if score.set_lane_param_millis(lane, slot, val_m) {
                    let slug = score
                        .lane_snapshot(lane)
                        .map(|ls| ls.machine_slug)
                        .unwrap_or("?");
                    let _ = writeln!(
                        reply,
                        "OK LANE PARAM idx={} slot={} val={} machine={}",
                        lane,
                        slot,
                        FmtMillis(val_m),
                        slug
                    );
                } else {
                    let _ = writeln!(reply, "ERR LANE invalid_param_slot");
                }
                return;
            }
            let _ = writeln!(reply, "ERR LANE unknown_subcommand");
            return;
        }

        if verb.eq_ignore_ascii_case("ROUTES") {
            for (idx, slot) in self.routes.iter().enumerate() {
                if let Some(r) = slot {
                    let _ = writeln!(
                        reply,
                        "ROUTE slot={} src={}@{}#{} dst={}@{}#{} op={} fwd={} word={:?}",
                        idx,
                        r.source_fabric.as_str(),
                        r.source_peer,
                        r.source_stream,
                        r.dest_fabric.as_str(),
                        r.dest_peer,
                        r.dest_stream,
                        r.op,
                        r.forwarded(),
                        r.active_word(now_us),
                    );
                }
            }
            let _ = writeln!(
                reply,
                "OK ROUTES count={}/{}",
                self.route_count, MAX_STUDIO_ROUTES
            );
            return;
        }

        if verb.eq_ignore_ascii_case("ROUTE") {
            let sub = match words.next() {
                Some(s) => s,
                None => {
                    let _ = writeln!(reply, "ERR ROUTE missing_subcommand");
                    return;
                }
            };
            if sub.eq_ignore_ascii_case("CLEAR") {
                if words.next().is_some() {
                    let _ = writeln!(reply, "ERR ROUTE unexpected_trailing_args");
                    return;
                }
                self.clear_routes();
                let _ = writeln!(reply, "OK ROUTE CLEAR count=0/{}", MAX_STUDIO_ROUTES);
                return;
            }
            if sub.eq_ignore_ascii_case("DEL") || sub.eq_ignore_ascii_case("DELETE") {
                let (d_fab_s, d_addr_s, d_str_s) =
                    match (words.next(), words.next(), words.next(), words.next()) {
                        (Some(a), Some(b), Some(c), None) => (a, b, c),
                        _ => {
                            let _ =
                                writeln!(reply, "ERR ROUTE usage_del_<dst_fab>_<ip:port>_<stream>");
                            return;
                        }
                    };
                let (d_fab, d_addr, d_stream) = match (
                    parse_fabric(d_fab_s),
                    parse_sockaddr_v4(d_addr_s),
                    d_str_s.parse::<u16>(),
                ) {
                    (Some(f), Some(a), Ok(s)) => (f, a, s),
                    _ => {
                        let _ = writeln!(reply, "ERR ROUTE invalid_target");
                        return;
                    }
                };
                if self.remove_route(d_fab, d_addr, d_stream) {
                    let _ = writeln!(
                        reply,
                        "OK ROUTE DEL count={}/{}",
                        self.route_count, MAX_STUDIO_ROUTES
                    );
                } else {
                    let _ = writeln!(reply, "ERR ROUTE not_found");
                }
                return;
            }
            if sub.eq_ignore_ascii_case("SET") || sub.eq_ignore_ascii_case("ADD") {
                let (s_fab_s, s_addr_s, s_str_s, d_fab_s, d_addr_s, d_str_s, op_s) = match (
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                    words.next(),
                ) {
                    (Some(a), Some(b), Some(c), Some(d), Some(e), Some(f), Some(g), None) => {
                        (a, b, c, d, e, f, g)
                    }
                    _ => {
                        let _ = writeln!(
                            reply,
                            "ERR ROUTE usage_set_<src_fab>_<ip:port>_<s_id>_<dst_fab>_<ip:port>_<d_id>_<op>"
                        );
                        return;
                    }
                };
                let (s_fab, s_addr, s_stream, d_fab, d_addr, d_stream, op) = match (
                    parse_fabric(s_fab_s),
                    parse_sockaddr_v4(s_addr_s),
                    s_str_s.parse::<u16>(),
                    parse_fabric(d_fab_s),
                    parse_sockaddr_v4(d_addr_s),
                    d_str_s.parse::<u16>(),
                    parse_route_op(op_s),
                ) {
                    (Some(sf), Some(sa), Ok(ss), Some(df), Some(da), Ok(ds), Some(o)) => {
                        (sf, sa, ss, df, da, ds, o)
                    }
                    _ => {
                        let _ = writeln!(reply, "ERR ROUTE invalid_parameters");
                        return;
                    }
                };
                if (s_fab == FabricId::SynthPort1 || d_fab == FabricId::SynthPort1)
                    && !self.synth_on_port1
                {
                    let _ = writeln!(reply, "ERR ROUTE synth1_unavailable");
                    return;
                }
                let entropy = self.next_route_entropy(now_us);
                let route = match StudioRoute::new(
                    s_fab, s_addr, s_stream, d_fab, d_addr, d_stream, op, entropy,
                ) {
                    Some(r) => r,
                    None => {
                        let _ = writeln!(reply, "ERR ROUTE invalid_endpoint");
                        return;
                    }
                };
                if self.upsert_route(route) {
                    let _ = writeln!(
                        reply,
                        "OK ROUTE SET count={}/{} dst={}@{}#{} op={}",
                        self.route_count,
                        MAX_STUDIO_ROUTES,
                        d_fab.as_str(),
                        d_addr,
                        d_stream,
                        op
                    );
                } else {
                    let _ = writeln!(reply, "ERR ROUTE table_full");
                }
                return;
            }
            let _ = writeln!(reply, "ERR ROUTE unknown_subcommand");
            return;
        }

        if verb.eq_ignore_ascii_case("BPM") || verb.eq_ignore_ascii_case("TEMPO") {
            let val_s = match (words.next(), words.next()) {
                (Some(v), None) => v,
                _ => {
                    let _ = writeln!(reply, "ERR BPM usage_bpm_<20.0..300.0>");
                    return;
                }
            };
            let tenths = match parse_bpm_tenths(val_s) {
                Some(t) => t,
                None => {
                    let _ = writeln!(reply, "ERR BPM range_20.0_to_300.0");
                    return;
                }
            };
            if score.set_bpm_tenths(tenths) {
                let snap = score.score_snapshot();
                let _ = writeln!(
                    reply,
                    "OK BPM bpm={}.{} pat={}",
                    snap.bpm_tenths / 10,
                    snap.bpm_tenths % 10,
                    snap.active_pattern
                );
            } else {
                let _ = writeln!(reply, "ERR BPM rejected");
            }
            return;
        }

        if verb.eq_ignore_ascii_case("PATTERN") || verb.eq_ignore_ascii_case("PAT") {
            let arg1 = match words.next() {
                Some(a) => a,
                None => {
                    let _ = writeln!(reply, "ERR PATTERN missing_target");
                    return;
                }
            };
            if arg1.eq_ignore_ascii_case("CHAIN") && words.next().is_none() {
                if score.launch_chain() {
                    let snap = score.score_snapshot();
                    let _ = writeln!(
                        reply,
                        "OK PATTERN mode=chain active={} chain_len={}",
                        snap.active_pattern, snap.chain_len
                    );
                } else {
                    let _ = writeln!(reply, "ERR PATTERN empty_chain");
                }
                return;
            }
            let (mode, mode_label, idx_str) = if arg1.eq_ignore_ascii_case("NOW") {
                match (words.next(), words.next()) {
                    (Some(s), None) => (PatternLaunchMode::Immediate, "now", s),
                    _ => {
                        let _ = writeln!(reply, "ERR PATTERN usage_pattern_now_<idx>");
                        return;
                    }
                }
            } else if arg1.eq_ignore_ascii_case("QUEUE") {
                match (words.next(), words.next()) {
                    (Some(s), None) => (PatternLaunchMode::Queue, "queue", s),
                    _ => {
                        let _ = writeln!(reply, "ERR PATTERN usage_pattern_queue_<idx>");
                        return;
                    }
                }
            } else if words.next().is_none() {
                (PatternLaunchMode::Queue, "queue", arg1)
            } else {
                let _ = writeln!(reply, "ERR PATTERN bad_syntax");
                return;
            };
            let idx = match idx_str.parse::<usize>() {
                Ok(i) => i,
                Err(_) => {
                    let _ = writeln!(reply, "ERR PATTERN invalid_index");
                    return;
                }
            };
            if score.select_pattern(idx, mode) {
                let snap = score.score_snapshot();
                let _ = writeln!(
                    reply,
                    "OK PATTERN mode={} active={} target={}",
                    mode_label, snap.active_pattern, idx
                );
            } else {
                let _ = writeln!(reply, "ERR PATTERN out_of_range");
            }
            return;
        }

        if verb.eq_ignore_ascii_case("CHAIN") {
            let mut entries = [0u8; MAX_CHAIN_ENTRIES];
            let mut count = 0usize;
            for tok in words {
                for part in tok.split(',') {
                    if part.is_empty() {
                        continue;
                    }
                    let id = match part.parse::<u8>() {
                        Ok(i) => i,
                        Err(_) => {
                            let _ = writeln!(reply, "ERR CHAIN invalid_pattern_id");
                            return;
                        }
                    };
                    if count >= MAX_CHAIN_ENTRIES {
                        let _ = writeln!(reply, "ERR CHAIN too_many_entries");
                        return;
                    }
                    entries[count] = id;
                    count += 1;
                }
            }
            if count == 0 || !score.set_chain_entries(&entries[..count]) {
                let _ = writeln!(reply, "ERR CHAIN invalid_entries");
                return;
            }
            let snap = score.score_snapshot();
            let _ = writeln!(
                reply,
                "OK CHAIN len={} active={}",
                snap.chain_len, snap.active_pattern
            );
            return;
        }

        if verb.eq_ignore_ascii_case("PLAY")
            || verb.eq_ignore_ascii_case("STOP")
            || verb.eq_ignore_ascii_case("RESET")
            || verb.eq_ignore_ascii_case("TRANSPORT")
        {
            let action = if verb.eq_ignore_ascii_case("TRANSPORT") {
                match (words.next(), words.next()) {
                    (Some(a), None) => a,
                    _ => {
                        let _ = writeln!(reply, "ERR TRANSPORT usage_play_stop_reset");
                        return;
                    }
                }
            } else if words.next().is_none() {
                verb
            } else {
                let _ = writeln!(reply, "ERR TRANSPORT unexpected_args");
                return;
            };
            if action.eq_ignore_ascii_case("PLAY") {
                score.set_playing(true);
            } else if action.eq_ignore_ascii_case("STOP") {
                score.set_playing(false);
            } else if action.eq_ignore_ascii_case("RESET") {
                score.reset_transport();
            } else {
                let _ = writeln!(reply, "ERR TRANSPORT unknown_action");
                return;
            }
            let snap = score.score_snapshot();
            let _ = writeln!(
                reply,
                "OK TRANSPORT playing={} fill={} pat={}",
                snap.playing, snap.fill_active, snap.active_pattern
            );
            return;
        }

        if verb.eq_ignore_ascii_case("FILL") {
            let flag_s = match (words.next(), words.next()) {
                (Some(f), None) => f,
                _ => {
                    let _ = writeln!(reply, "ERR FILL usage_fill_on_off");
                    return;
                }
            };
            let on = match parse_bool_toggle(flag_s) {
                Some(b) => b,
                None => {
                    let _ = writeln!(reply, "ERR FILL usage_fill_on_off");
                    return;
                }
            };
            score.set_fill(on);
            let snap = score.score_snapshot();
            let _ = writeln!(
                reply,
                "OK FILL fill={} pat={}",
                snap.fill_active, snap.active_pattern
            );
            return;
        }

        if verb.eq_ignore_ascii_case("RX") {
            let flag_s = match (words.next(), words.next()) {
                (Some(f), None) => f,
                _ => {
                    let _ = writeln!(reply, "ERR RX usage_rx_on_off");
                    return;
                }
            };
            let on = match parse_bool_toggle(flag_s) {
                Some(b) => b,
                None => {
                    let _ = writeln!(reply, "ERR RX usage_rx_on_off");
                    return;
                }
            };
            self.receive_selected = on;
            let _ = writeln!(reply, "OK RX selected={}", self.receive_selected);
            return;
        }

        let _ = writeln!(reply, "ERR unknown_command");
    }
}

struct FmtMillis(i32);

impl fmt::Display for FmtMillis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 < 0 {
            f.write_str("-")?;
        }
        let abs = self.0.unsigned_abs();
        write!(f, "{}.{:03}", abs / 1_000, abs % 1_000)
    }
}

fn write_lane_line(prefix: &str, ls: LaneSnapshot, reply: &mut AsciiBuf) {
    let _ = writeln!(
        reply,
        "{} idx={} machine={} id={} audible={} level={} pan={} delay={} fx={}",
        prefix,
        ls.lane,
        ls.machine_slug,
        ls.machine_id,
        ls.audible,
        FmtMillis(ls.level_millis),
        FmtMillis(ls.pan_millis),
        FmtMillis(ls.delay_send_millis),
        FmtMillis(ls.fx_send_millis),
    );
}

fn parse_signed_millis(s: &str, min_millis: i32, max_millis: i32) -> Option<i32> {
    if s.is_empty() {
        return None;
    }
    let (neg, body) = if let Some(rest) = s.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = s.strip_prefix('+') {
        (false, rest)
    } else {
        (false, s)
    };
    if body.is_empty() {
        return None;
    }
    let (whole_s, frac_opt) = match body.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (body, None),
    };
    if whole_s.is_empty() || !whole_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole = whole_s.parse::<i32>().ok()?;
    let mut mag = whole.checked_mul(1_000)?;
    if let Some(frac_s) = frac_opt {
        if frac_s.is_empty() || frac_s.len() > 4 || !frac_s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let fb = frac_s.as_bytes();
        let d0 = i32::from(fb[0] - b'0') * 100;
        let d1 = i32::from(fb.get(1).copied().unwrap_or(b'0') - b'0') * 10;
        let d2 = i32::from(fb.get(2).copied().unwrap_or(b'0') - b'0');
        let round_up = i32::from(fb.get(3).copied().unwrap_or(b'0') >= b'5');
        mag = mag.checked_add(d0 + d1 + d2 + round_up)?;
    }
    let signed = if neg { mag.checked_neg()? } else { mag };
    (min_millis..=max_millis)
        .contains(&signed)
        .then_some(signed)
}

fn parse_fabric(s: &str) -> Option<FabricId> {
    if s == "0"
        || s.eq_ignore_ascii_case("ctrl")
        || s.eq_ignore_ascii_case("ctrl0")
        || s.eq_ignore_ascii_case("port0")
        || s.eq_ignore_ascii_case("control")
    {
        Some(FabricId::ControlPort0)
    } else if s == "1"
        || s.eq_ignore_ascii_case("synth")
        || s.eq_ignore_ascii_case("synth1")
        || s.eq_ignore_ascii_case("port1")
    {
        Some(FabricId::SynthPort1)
    } else {
        None
    }
}

fn parse_sockaddr_v4(s: &str) -> Option<SocketAddrV4> {
    let (ip_s, port_s) = s.split_once(':')?;
    let port = port_s.parse::<u16>().ok()?;
    if port == 0 {
        return None;
    }
    let mut octs = [0u8; 4];
    let mut idx = 0usize;
    for part in ip_s.split('.') {
        if idx >= 4 {
            return None;
        }
        octs[idx] = part.parse::<u8>().ok()?;
        idx += 1;
    }
    if idx != 4 {
        return None;
    }
    Some(SocketAddrV4::new(
        Ipv4Addr::new(octs[0], octs[1], octs[2], octs[3]),
        port,
    ))
}

fn parse_u8_dec_or_hex(s: &str) -> Option<u8> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u8::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u8>().ok()
    }
}

fn parse_route_op(s: &str) -> Option<RouteOp> {
    if s.eq_ignore_ascii_case("id") || s.eq_ignore_ascii_case("identity") {
        return Some(RouteOp::Identity);
    }
    if s.eq_ignore_ascii_case("inv") || s.eq_ignore_ascii_case("invert") {
        return Some(RouteOp::Invert);
    }
    if let Some((prefix, val_s)) = s.split_once(':') {
        let mask = parse_u8_dec_or_hex(val_s)?;
        if prefix.eq_ignore_ascii_case("and") {
            return Some(RouteOp::And(mask));
        }
        if prefix.eq_ignore_ascii_case("xor") {
            return Some(RouteOp::Xor(mask));
        }
    }
    None
}

fn parse_bpm_tenths(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let (whole_s, frac_opt) = match s.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (s, None),
    };
    if whole_s.is_empty() || !whole_s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let whole = whole_s.parse::<u32>().ok()?;
    let mut tenths = whole.checked_mul(10)?;
    if let Some(frac_s) = frac_opt {
        if frac_s.is_empty() || frac_s.len() > 3 || !frac_s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let fbytes = frac_s.as_bytes();
        let d0 = u32::from(fbytes[0] - b'0');
        let round_up = fbytes.get(1).copied().unwrap_or(b'0') >= b'5';
        tenths = tenths.checked_add(d0 + u32::from(round_up))?;
    }
    (MIN_BPM_TENTHS..=MAX_BPM_TENTHS)
        .contains(&tenths)
        .then_some(tenths)
}

fn parse_bool_toggle(s: &str) -> Option<bool> {
    if s == "1" || s.eq_ignore_ascii_case("on") || s.eq_ignore_ascii_case("true") {
        Some(true)
    } else if s == "0" || s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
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

// Sized for one complete reply, including all eight lanes or routes.
struct AsciiBuf {
    buf: [u8; 2048],
    len: usize,
    sent: usize,
    overflowed: bool,
}

impl AsciiBuf {
    const fn new() -> Self {
        Self {
            buf: [0u8; 2048],
            len: 0,
            sent: 0,
            overflowed: false,
        }
    }

    fn clear(&mut self) {
        self.len = 0;
        self.sent = 0;
        self.overflowed = false;
    }
}

impl FmtWrite for AsciiBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        if s.len() > self.buf.len() - self.len {
            self.overflowed = true;
            return Err(fmt::Error);
        }
        self.buf[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
        self.len += s.len();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp_engine::BareMetalDspEngine;
    use leviathan_core::bytebus_lan::{HealthQuery, HealthReport};
    use leviathan_dsp::MachineKind;

    #[test]
    fn cross_fabric_studio_route_transforms_words_between_control_and_synth_ports() {
        let ctrl_peer: SocketAddrV4 = "192.168.77.10:9489".parse().unwrap();
        let synth_peer: SocketAddrV4 = "192.168.78.20:9489".parse().unwrap();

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
            let mut noop_score = ();
            router.step(
                &mut noop_score,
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

        // 1. Stealth check: TCP SYN to SynthPort1 :9480 must produce ZERO TCP replies.
        let _stealth_conn = synth_host
            .tcp_connect(
                Instant(1_000),
                SocketAddrV4::new(synth_router_ip, DEFAULT_CONTROL_TCP_PORT),
            )
            .unwrap();
        let _ = pump(50_000, &mut router, &mut ctrl_host, &mut synth_host);
        let _stealth_conn2 = synth_host
            .tcp_connect(
                Instant(51_000),
                SocketAddrV4::new(synth_router_ip, DEFAULT_CONTROL_TCP_PORT),
            )
            .unwrap();
        let (_c_pkts, s_pkts) = pump(51_000, &mut router, &mut ctrl_host, &mut synth_host);
        assert_eq!(s_pkts, 0, "stealth SynthPort1 must silently drop TCP SYN");

        // Valid management traffic on the wrong NIC must not consume the query allowance or send any response.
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

        // 2. BBL1 state frame on SynthPort1 + cross-fabric Studio frame + BBQ1 on ControlPort0.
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
        assert!(got_router_bbl1);
        assert!(got_xfab_invert);

        let mut got_bbc1 = false;
        while let Ok((_src, pay)) = ctrl_host.udp_recv(DEFAULT_RELAY_PORT) {
            if let Some(h) = HealthReport::decode(&pay) {
                assert_eq!(h.timing.callbacks, Some(250));
                assert!(h.remote_valid);
                assert_eq!(h.received, 1);
                got_bbc1 = true;
            }
        }
        assert!(got_bbc1);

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

    #[test]
    fn tcp_9480_reconfigures_studio_routes_score_and_synthrack_lanes_at_runtime() {
        let ctrl_router_ip = Ipv4Addr::new(192, 168, 77, 2);
        let ctrl_peer_ip = Ipv4Addr::new(192, 168, 77, 1);
        let synth_router_ip = Ipv4Addr::new(192, 168, 78, 2);
        let synth_peer_ip = Ipv4Addr::new(192, 168, 78, 1);

        let ctrl_peer = SocketAddrV4::new(ctrl_peer_ip, DEFAULT_RELAY_PORT);
        let synth_peer = SocketAddrV4::new(synth_peer_ip, DEFAULT_BYTEBUS_PORT);

        let mut dsp = BareMetalDspEngine::new_boot_demo();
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

        let mut peer_cfg = Config::new(ctrl_peer_ip);
        peer_cfg.recv_buffer = 4096;
        let mut ctrl_host = Stack::new(peer_cfg, [0x11; 16]);
        ctrl_host.udp_bind(DEFAULT_RELAY_PORT).unwrap();
        let mut synth_host = Stack::new(Config::new(synth_peer_ip), [0x22; 16]);
        synth_host.udp_bind(DEFAULT_BYTEBUS_PORT).unwrap();

        let timing = AudioTiming::default();
        let heap_stats = ArenaStats::default();

        let pump = |now_us: u64,
                    dsp: &mut BareMetalDspEngine,
                    router: &mut DualFabricRouter,
                    ctrl_host: &mut Stack,
                    synth_host: &mut Stack| {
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
                dsp,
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
        };

        let tcp_id = ctrl_host
            .tcp_connect(
                Instant(10_000),
                SocketAddrV4::new(ctrl_router_ip, DEFAULT_CONTROL_TCP_PORT),
            )
            .unwrap();
        pump(
            10_000,
            &mut dsp,
            &mut router,
            &mut ctrl_host,
            &mut synth_host,
        );
        pump(
            11_000,
            &mut dsp,
            &mut router,
            &mut ctrl_host,
            &mut synth_host,
        );

        // Partial segment + pipelined Score & Studio route reconfiguration
        ctrl_host.tcp_send(tcp_id, b"BPM 138.").unwrap();
        pump(
            12_000,
            &mut dsp,
            &mut router,
            &mut ctrl_host,
            &mut synth_host,
        );

        let batch = b"5\r\nPATTERN NOW 2\nCHAIN 2,3,1\nROUTE SET ctrl0 192.168.77.1:9488 5 synth1 192.168.78.1:9489 105 xor:0x33\n";
        ctrl_host.tcp_send(tcp_id, batch).unwrap();
        pump(
            13_000,
            &mut dsp,
            &mut router,
            &mut ctrl_host,
            &mut synth_host,
        );

        let mut resp = [0u8; 2048];
        let n = ctrl_host.tcp_recv(tcp_id, &mut resp).unwrap();
        let text = core::str::from_utf8(&resp[..n]).unwrap();
        assert!(text.contains("OK BPM bpm=138.5 pat=0"), "got: {}", text);
        assert!(
            text.contains("OK PATTERN mode=now active=2 target=2"),
            "got: {}",
            text
        );
        assert!(text.contains("OK CHAIN len=3"), "got: {}", text);
        assert!(
            text.contains("OK ROUTE SET count=2/8 dst=synth1@192.168.78.1:9489#105 op=xor:0x33"),
            "got: {}",
            text
        );

        // Per-lane SynthRack machine swap + mixer strip + mute + param + LANES + MACHINES
        let lane_batch = concat!(
            "LANE 2 MACHINE acid\n",
            "LANE 2 LEVEL 1.15\n",
            "LANE 2 PAN -0.05\n",
            "LANE 2 DELAY 0.42\n",
            "LANE 2 FX 0.15\n",
            "LANE 1 MIX 0.90 -0.40 0.35 0.10\n",
            "LANE 3 MUTE ON\n",
            "LANE 2 PARAM 0 0.75\n",
            "LANES\n",
            "MACHINES\n",
        );
        ctrl_host.tcp_send(tcp_id, lane_batch.as_bytes()).unwrap();
        pump(
            14_000,
            &mut dsp,
            &mut router,
            &mut ctrl_host,
            &mut synth_host,
        );

        let n_lane = ctrl_host.tcp_recv(tcp_id, &mut resp).unwrap();
        let lane_text = core::str::from_utf8(&resp[..n_lane]).unwrap();
        assert!(
            lane_text.contains(
                "OK LANE idx=2 machine=acid id=5 audible=true level=1.150 pan=-0.050 delay=0.420 fx=0.150"
            ),
            "got: {}",
            lane_text
        );
        assert!(
            lane_text.contains(
                "OK LANE idx=1 machine=bbus id=13 audible=true level=0.900 pan=-0.400 delay=0.350 fx=0.100"
            ),
            "got: {}",
            lane_text
        );
        assert!(
            lane_text.contains("OK LANE idx=3 machine=otis2 id=14 audible=false"),
            "got: {}",
            lane_text
        );
        assert!(
            lane_text.contains("OK LANE PARAM idx=2 slot=0 val=0.750 machine=acid"),
            "got: {}",
            lane_text
        );
        assert!(
            lane_text.contains("OK LANES count=8 mask=0xf7"),
            "got: {}",
            lane_text
        );
        assert!(
            lane_text.contains("OK MACHINES count=38 list=0:kick,1:fm4"),
            "got: {}",
            lane_text
        );
        assert_eq!(dsp.lane_machine(2), Some(MachineKind::AcidLead));
        assert_eq!(dsp.audible_mask(), 0xf7);

        // Verify live forwarding across the runtime-configured XOR route (0x55 ^ 0x33 -> 0x66 on stream 105)
        let live_route_in = Frame {
            word: Some(0x55),
            stream: 5,
            session: 91,
            seq: 1,
            publications: 1,
            micros: 15_000,
        }
        .try_encode()
        .unwrap();
        ctrl_host
            .udp_send(
                DEFAULT_RELAY_PORT,
                SocketAddrV4::new(ctrl_router_ip, DEFAULT_BYTEBUS_PORT),
                &live_route_in,
            )
            .unwrap();
        pump(
            15_000,
            &mut dsp,
            &mut router,
            &mut ctrl_host,
            &mut synth_host,
        );

        let mut got_live_xor = false;
        while let Ok((_src, pay)) = synth_host.udp_recv(DEFAULT_BYTEBUS_PORT) {
            if let Some(f) = Frame::decode(&pay) {
                if f.stream == 105 && f.word == Some(0x66) {
                    got_live_xor = true;
                }
            }
        }
        assert!(got_live_xor);

        // Delete the dynamic route and inspect STATUS
        ctrl_host
            .tcp_send(tcp_id, b"ROUTE DEL synth1 192.168.78.1:9489 105\nSTATUS\n")
            .unwrap();
        pump(
            16_000,
            &mut dsp,
            &mut router,
            &mut ctrl_host,
            &mut synth_host,
        );
        let n_st = ctrl_host.tcp_recv(tcp_id, &mut resp).unwrap();
        let st_text = core::str::from_utf8(&resp[..n_st]).unwrap();
        assert!(
            st_text.contains("OK ROUTE DEL count=1/8"),
            "got: {}",
            st_text
        );
        assert!(
            st_text.contains("bpm=138.5")
                && st_text.contains("lanes_mask=0xf7")
                && st_text.contains("routes=1"),
            "got: {}",
            st_text
        );
        // Reproduce the original four-list truncation, then exceed even
        // the 16 KiB TCP send buffer with a controller that pauses reads.
        for (pass, lists) in [4, 36].into_iter().enumerate() {
            let burst = "LANES\n".repeat(lists) + "BPM 152\n";
            let before = router.metrics().tcp_commands;
            assert_eq!(
                ctrl_host.tcp_send(tcp_id, burst.as_bytes()).unwrap(),
                burst.len()
            );
            let mut replies = Vec::new();
            let mut blocked = false;
            for tick in 0..160 {
                let now = 17_000 + pass as u64 * 200_000 + tick * 1000;
                pump(now, &mut dsp, &mut router, &mut ctrl_host, &mut synth_host);
                blocked |= router.tcp_reply.sent < router.tcp_reply.len;
                if tick >= 10 {
                    while ctrl_host.tcp_can_recv(tcp_id) {
                        let n = ctrl_host.tcp_recv(tcp_id, &mut resp).unwrap();
                        assert_ne!(n, 0);
                        replies.extend_from_slice(&resp[..n]);
                    }
                }
            }
            let text = core::str::from_utf8(&replies).unwrap();
            assert_eq!(text.matches("OK LANES count=8").count(), lists);
            assert_eq!(text.lines().count(), lists * 9 + 1);
            assert!(text
                .lines()
                .last()
                .unwrap()
                .starts_with("OK BPM bpm=152.0 "));
            assert!(text.ends_with('\n'));
            assert_eq!(router.metrics().tcp_commands - before, lists as u64 + 1);
            assert_eq!(dsp.bpm_tenths(), 1520);
            if lists == 36 {
                assert!(blocked, "test did not exercise a blocked send");
            }
        }
    }
    fn make_workstation_test_cfg() -> RouterConfig {
        RouterConfig {
            control_ip: Ipv4Addr::new(192, 168, 77, 2),
            bytebus_port: DEFAULT_BYTEBUS_PORT,
            control_peer: SocketAddrV4::new(Ipv4Addr::new(192, 168, 77, 1), DEFAULT_RELAY_PORT),
            synth_fabric: Some(SynthFabricConfig {
                local_ip: Ipv4Addr::new(192, 168, 78, 2),
                synth_peer: SocketAddrV4::new(Ipv4Addr::new(192, 168, 78, 1), DEFAULT_BYTEBUS_PORT),
                prf_secret: [0x78; 16],
            }),
            tx_stream: 1,
            rx_stream: 3,
            receive_selected: true,
            session_entropy: 0x51e7_1a74_a402,
            control_prf_secret: [0x42; 16],
        }
    }

    #[test]
    fn local_exec_command_line_and_config_snapshot_round_trip_cleanly() {
        let mut src_router = DualFabricRouter::new(make_workstation_test_cfg()).unwrap();
        let mut src_dsp = crate::dsp_engine::BareMetalDspEngine::new_boot_demo();
        let timing = AudioTiming::default();
        let heap = ArenaStats::default();

        let mut out = alloc::string::String::new();
        src_router.exec_command_line(
            "BPM 142.5",
            &mut src_dsp,
            None,
            timing,
            heap,
            10_000,
            &mut out,
        );
        src_router.exec_command_line(
            "PATTERN NOW 2",
            &mut src_dsp,
            None,
            timing,
            heap,
            10_000,
            &mut out,
        );
        src_router.exec_command_line(
            "FILL ON",
            &mut src_dsp,
            None,
            timing,
            heap,
            10_000,
            &mut out,
        );
        src_router.exec_command_line("RX OFF", &mut src_dsp, None, timing, heap, 10_000, &mut out);
        src_router.exec_command_line(
            "LANE 1 MACHINE acid",
            &mut src_dsp,
            None,
            timing,
            heap,
            10_000,
            &mut out,
        );
        src_router.exec_command_line(
            "LANE 1 MIX 0.850 -0.250 0.400 0.150",
            &mut src_dsp,
            None,
            timing,
            heap,
            10_000,
            &mut out,
        );
        src_router.exec_command_line(
            "LANE 3 MUTE ON",
            &mut src_dsp,
            None,
            timing,
            heap,
            10_000,
            &mut out,
        );
        src_router.exec_command_line(
            "ROUTE SET ctrl0 192.168.77.1:9488 2 synth1 192.168.78.1:9489 102 inv",
            &mut src_dsp,
            None,
            timing,
            heap,
            10_000,
            &mut out,
        );
        src_router.exec_command_line("STATUS", &mut src_dsp, None, timing, heap, 10_000, &mut out);
        assert_eq!(src_router.metrics().tcp_inspections, 0);
        assert_eq!(src_router.metrics().tcp_commands, 0);
        assert_eq!(src_router.metrics().local_commands, 9);

        let mut cfg_script = alloc::string::String::new();
        src_router.format_current_config(&src_dsp, &mut cfg_script);

        let mut dst_router = DualFabricRouter::new(make_workstation_test_cfg()).unwrap();
        let mut dst_dsp = crate::dsp_engine::BareMetalDspEngine::new_boot_demo();
        let mut replay_out = alloc::string::String::new();
        for line in cfg_script.lines() {
            dst_router.exec_command_line(
                line,
                &mut dst_dsp,
                None,
                timing,
                heap,
                20_000,
                &mut replay_out,
            );
        }
        assert!(
            !replay_out.contains("ERR "),
            "unexpected replay error: {replay_out}"
        );
        assert_eq!(dst_dsp.bpm_tenths(), 1_425);
        assert_eq!(dst_dsp.active_pattern(), 2);
        assert!(!dst_router.receive_selected());
        assert_eq!(dst_router.route_count(), 1);
        let l1 = dst_dsp.lane_snapshot(1).unwrap();
        assert_eq!(l1.machine_slug, "acid");
        assert_eq!(l1.level_millis, 850);
        assert_eq!(l1.pan_millis, -250);
        assert_eq!(l1.delay_send_millis, 400);
        assert_eq!(l1.fx_send_millis, 150);
        assert!(!dst_dsp.lane_snapshot(3).unwrap().audible);
    }
}
