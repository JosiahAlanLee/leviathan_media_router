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

use crate::hda::{
    HdaDumpFilter, HdaPinOverride, HdaPinRoute, HdaTopologyReport, HDA_EAPD_BTL_ENABLE,
    HDA_EAPD_ENABLE, HDA_PIN_CTL_OUT_HP, MAX_HDA_DUMP_PINS,
};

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
/// Maximum configurable GOP screen-saver idle timeout (`86,400 s` = 24 hours; `0` = disabled).
pub const MAX_BLANK_TIMEOUT_SECS: u32 = 86_400;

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

/// Layer-2 / Layer-3 IPv4 subnet, optional gateway, and peer endpoint for one router fabric.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FabricNetConfig {
    pub local_ip: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub gateway: Option<Ipv4Addr>,
    pub peer: SocketAddrV4,
}

impl FabricNetConfig {
    #[inline]
    pub const fn prefix_len(&self) -> u8 {
        u32::from_be_bytes(self.netmask.octets()).leading_ones() as u8
    }
}

fn build_control_stack(
    local_ip: Ipv4Addr,
    bytebus_port: u16,
    prf_secret: [u8; 16],
) -> Option<Stack> {
    let mut ctrl_cfg = Config::new(local_ip);
    ctrl_cfg.max_connections = 8;
    ctrl_cfg.max_half_open = 8;
    ctrl_cfg.send_buffer = 16 * 1024;
    ctrl_cfg.recv_buffer = 16 * 1024;
    ctrl_cfg.udp_buffer = 32 * 1024;

    let mut ctrl_stack = Stack::new(ctrl_cfg, prf_secret);
    ctrl_stack.udp_bind(bytebus_port).ok()?;
    if bytebus_port != DEFAULT_ECHO_PORT {
        ctrl_stack.udp_bind(DEFAULT_ECHO_PORT).ok()?;
    }
    if !ctrl_stack.tcp_listen(DEFAULT_CONTROL_TCP_PORT) {
        return None;
    }
    Some(ctrl_stack)
}

fn build_synth_stack(local_ip: Ipv4Addr, bytebus_port: u16, prf_secret: [u8; 16]) -> Option<Stack> {
    let mut s_cfg = Config::new(local_ip);
    s_cfg.max_connections = 1;
    s_cfg.max_half_open = 1;
    s_cfg.send_buffer = 4096;
    s_cfg.recv_buffer = 4096;
    s_cfg.udp_buffer = 32 * 1024;
    // Hardened real-time synth fabric: silent drop on closed TCP/UDP ports!
    s_cfg.stealth = true;
    let mut s_stack = Stack::new(s_cfg, prf_secret);
    s_stack.udp_bind(bytebus_port).ok()?;
    Some(s_stack)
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
    control_prf_secret: [u8; 16],
    synth_prf_secret: [u8; 16],
    ctrl_net: FabricNetConfig,
    synth_net: Option<FabricNetConfig>,
    control_peer: SocketAddrV4,
    synth_peer: SocketAddrV4,
    synth_on_port1: bool,
    offline: bool,
    deferred_ctrl_stack_ip: Option<Ipv4Addr>,
    l2_reconfig_pending: bool,
    receive_selected: bool,
    endpoint: Endpoint,
    routes: [Option<StudioRoute>; MAX_STUDIO_ROUTES],
    route_count: usize,
    route_epoch: u64,
    active_tcp: Option<ConnId>,
    tcp_line: TcpLineAssembler,
    tcp_reply: AsciiBuf,
    hda_topology: Option<HdaTopologyReport>,
    pending_hda_overrides: [Option<HdaPinOverride>; MAX_HDA_DUMP_PINS],
    pending_hda_count: usize,
    screen_blanked: bool,
    blank_timeout_secs: u32,
    last_blank_activity_us: u64,
    pending_blank_target: Option<bool>,
    pending_blank_timeout: Option<(u32, u64)>,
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

        let default_mask = Ipv4Addr::new(255, 255, 255, 0);
        let ctrl_stack =
            build_control_stack(cfg.control_ip, cfg.bytebus_port, cfg.control_prf_secret)?;
        let ctrl_net = FabricNetConfig {
            local_ip: cfg.control_ip,
            netmask: default_mask,
            gateway: None,
            peer: cfg.control_peer,
        };

        let (synth_stack, synth_net, synth_prf_secret, synth_peer, synth_on_port1) =
            match cfg.synth_fabric {
                Some(sf) => {
                    if sf.synth_peer.port() == 0
                        || sf.local_ip == cfg.control_ip
                        || !is_private_lan_ipv4(sf.local_ip.octets())
                        || !is_private_lan_ipv4(sf.synth_peer.ip().octets())
                        || SocketAddrV4::new(sf.local_ip, cfg.bytebus_port) == sf.synth_peer
                    {
                        return None;
                    }
                    let s_stack = build_synth_stack(sf.local_ip, cfg.bytebus_port, sf.prf_secret)?;
                    let s_net = FabricNetConfig {
                        local_ip: sf.local_ip,
                        netmask: default_mask,
                        gateway: None,
                        peer: sf.synth_peer,
                    };
                    (
                        Some(s_stack),
                        Some(s_net),
                        sf.prf_secret,
                        sf.synth_peer,
                        true,
                    )
                }
                None => (None, None, cfg.control_prf_secret, cfg.control_peer, false),
            };

        Some(Self {
            ctrl_stack,
            synth_stack,
            bytebus_port: cfg.bytebus_port,
            control_prf_secret: cfg.control_prf_secret,
            synth_prf_secret,
            ctrl_net,
            synth_net,
            control_peer: cfg.control_peer,
            synth_peer,
            synth_on_port1,
            offline: false,
            deferred_ctrl_stack_ip: None,
            l2_reconfig_pending: false,
            receive_selected: cfg.receive_selected,
            endpoint,
            routes: [None; MAX_STUDIO_ROUTES],
            route_count: 0,
            route_epoch: 1,
            active_tcp: None,
            tcp_line: TcpLineAssembler::new(),
            tcp_reply: AsciiBuf::new(),
            hda_topology: None,
            pending_hda_overrides: [None; MAX_HDA_DUMP_PINS],
            pending_hda_count: 0,
            screen_blanked: false,
            blank_timeout_secs: 0,
            last_blank_activity_us: 0,
            pending_blank_target: None,
            pending_blank_timeout: None,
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

    /// Keep the editable default control profile even with no Ethernet adapter.
    pub fn set_offline(&mut self, offline: bool) {
        self.offline = offline;
    }

    pub const fn active_port_count(&self) -> usize {
        if self.offline {
            0
        } else if self.synth_on_port1 {
            2
        } else {
            1
        }
    }

    #[inline]
    pub const fn control_net(&self) -> FabricNetConfig {
        self.ctrl_net
    }

    #[inline]
    pub const fn synth_net(&self) -> Option<FabricNetConfig> {
        self.synth_net
    }

    #[inline]
    pub const fn control_peer(&self) -> SocketAddrV4 {
        self.control_peer
    }

    #[inline]
    pub const fn synth_peer(&self) -> SocketAddrV4 {
        self.synth_peer
    }

    /// Records boot-time default gateways when a profile initializes its L2
    /// `EthInterface` with a gateway (such as `hardware_boot`).
    pub fn set_boot_gateways(&mut self, ctrl_gw: Option<Ipv4Addr>, synth_gw: Option<Ipv4Addr>) {
        self.ctrl_net.gateway = ctrl_gw;
        if let Some(sn) = self.synth_net.as_mut() {
            sn.gateway = synth_gw;
        }
    }

    /// Pops any pending Layer-2 `EthInterface` reconfiguration triggered by `NET_CFG`
    /// (from `/AUTORUN.CFG`, the GOP keyboard shell, or `TCP :9480`) so the UEFI loop
    /// can re-bind ARP + subnet/gateway state on the active physical NICs.
    pub fn take_pending_l2_reconfig(
        &mut self,
    ) -> Option<(FabricNetConfig, Option<FabricNetConfig>)> {
        if !self.l2_reconfig_pending || self.deferred_ctrl_stack_ip.is_some() {
            return None;
        }
        self.l2_reconfig_pending = false;
        Some((self.ctrl_net, self.synth_net))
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

    /// Attaches the boot-captured [`HdaTopologyReport`] so `CODEC` / `HDA_DUMP`
    /// queries over `TCP :9480` and the UEFI GOP keyboard shell can inspect PCI
    /// audio BDFs, codec vendor IDs, and `0x701` pin mux selections without
    /// issuing live CORB/RIRB verbs during 48 kHz audio DMA.
    #[inline]
    pub fn set_hda_topology(&mut self, report: HdaTopologyReport) {
        self.hda_topology = Some(report);
    }

    #[inline]
    pub const fn hda_topology(&self) -> Option<&HdaTopologyReport> {
        self.hda_topology.as_ref()
    }

    #[inline]
    pub const fn pending_hda_override_count(&self) -> usize {
        self.pending_hda_count
    }

    #[inline]
    pub const fn has_pending_hda_overrides(&self) -> bool {
        self.pending_hda_count > 0
    }

    /// Pops the oldest queued [`HdaPinOverride`] in FIFO order so the main UEFI loop
    /// can program `CORB`/`RIRB` right after refilling the 48 kHz HDA DMA ring.
    pub fn pop_pending_hda_override(&mut self) -> Option<HdaPinOverride> {
        if self.pending_hda_count == 0 {
            return None;
        }
        let head = self.pending_hda_overrides[0];
        for i in 1..self.pending_hda_count {
            self.pending_hda_overrides[i - 1] = self.pending_hda_overrides[i];
        }
        self.pending_hda_count -= 1;
        self.pending_hda_overrides[self.pending_hda_count] = None;
        head
    }

    fn enqueue_hda_override(&mut self, ov: HdaPinOverride) -> bool {
        // Coalesce into an existing queued override for the same `nid` if present!
        for slot in &mut self.pending_hda_overrides[..self.pending_hda_count] {
            if let Some(existing) = slot {
                if existing.nid == ov.nid {
                    if ov.mux_idx.is_some() {
                        existing.mux_idx = ov.mux_idx;
                        existing.force_mux |= ov.force_mux;
                    }
                    if ov.pin_ctl.is_some() {
                        existing.pin_ctl = ov.pin_ctl;
                    }
                    if ov.eapd_byte.is_some() {
                        existing.eapd_byte = ov.eapd_byte;
                    }
                    if ov.out_amp_unmute.is_some() {
                        existing.out_amp_unmute = ov.out_amp_unmute;
                    }
                    return true;
                }
            }
        }
        if self.pending_hda_count >= MAX_HDA_DUMP_PINS {
            return false;
        }
        self.pending_hda_overrides[self.pending_hda_count] = Some(ov);
        self.pending_hda_count += 1;
        true
    }

    #[inline]
    pub const fn is_screen_blanked(&self) -> bool {
        self.screen_blanked
    }

    #[inline]
    pub const fn blank_timeout_secs(&self) -> u32 {
        self.blank_timeout_secs
    }

    #[inline]
    pub const fn last_blank_activity_us(&self) -> u64 {
        self.last_blank_activity_us
    }

    /// Synchronizes live [`WorkstationConsole`](crate::console::WorkstationConsole)
    /// blank state and last keyboard timestamp into the router so `BLANK STATUS`
    /// and `BLANK TOGGLE` over `TCP :9480` observe exact local console activity.
    #[inline]
    pub fn sync_console_blank_state(
        &mut self,
        blanked: bool,
        timeout_secs: u32,
        last_input_us: u64,
    ) {
        self.screen_blanked = blanked;
        self.blank_timeout_secs = timeout_secs;
        self.last_blank_activity_us = last_input_us;
    }

    /// Pops any pending `BLANK TIMEOUT <secs>` update configured via `TCP :9480`
    /// or `exec_command_line`, returning `(timeout_secs, armed_at_us)`.
    #[inline]
    pub fn take_pending_blank_timeout(&mut self) -> Option<(u32, u64)> {
        self.pending_blank_timeout.take()
    }

    /// Pops any pending `BLANK ON|OFF|TOGGLE` target configured via `TCP :9480`
    /// or `exec_command_line`.
    #[inline]
    pub fn take_pending_blank_target(&mut self) -> Option<bool> {
        self.pending_blank_target.take()
    }

    /// Evaluates idle auto-blanking for headless / post-`ExitBootServices` profiles
    /// without an interactive `WorkstationConsole` (`hardware` HUD mode), returning
    /// `true` whenever `screen_blanked` transitions to `true`.
    pub fn poll_headless_blank_timeout(&mut self, now_us: u64) -> bool {
        let _ = self.pending_blank_timeout.take();
        let _ = self.pending_blank_target.take();
        if !self.screen_blanked && self.blank_timeout_secs > 0 {
            let limit_us = u64::from(self.blank_timeout_secs).saturating_mul(1_000_000);
            if now_us.saturating_sub(self.last_blank_activity_us) >= limit_us {
                self.screen_blanked = true;
                return true;
            }
        }
        false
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
            let is_ctrl_bbq1 = src == self.control_peer && payload.get(..4) == Some(b"BBQ1");
            let is_single_nic_bbl1 =
                !self.synth_on_port1 && src == self.synth_peer && payload.starts_with(b"BBL1");
            if is_ctrl_bbq1 || is_single_nic_bbl1 {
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
                    .udp_send(self.bytebus_port, self.synth_peer, &wire)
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

        // 9. Apply any deferred ControlPort0 IPv4 stack re-bind AFTER flushing the `OK NET_CFG` TCP reply!
        // A send only queues bytes. Keep polling the old stack and ARP binding
        // until the reply drains and is acknowledged, or the client disconnects.
        if self.deferred_ctrl_stack_ip.is_some()
            && self.active_tcp.is_some_and(|id| {
                self.ctrl_stack.tcp_state(id).is_some()
                    && self.ctrl_stack.tcp_error(id).is_none()
                    && (self.tcp_reply.sent < self.tcp_reply.len
                        || self.ctrl_stack.tcp_pending(id) != 0)
            })
        {
            return;
        }
        if let Some(new_ctrl_ip) = self.deferred_ctrl_stack_ip.take() {
            if let Some(new_stack) =
                build_control_stack(new_ctrl_ip, self.bytebus_port, self.control_prf_secret)
            {
                self.ctrl_stack = new_stack;
                self.tcp_reply.clear();
                self.active_tcp = None;
                self.tcp_line.clear();
            }
            self.l2_reconfig_pending = true;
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
        if !self.flush_reply(id) || self.deferred_ctrl_stack_ip.is_some() {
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
            if !self.flush_reply(id) || self.deferred_ctrl_stack_ip.is_some() || commands == 12 {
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
        let _ = write!(
            out,
            "NET_CFG ctrl0 IP {}/{} GW ",
            self.ctrl_net.local_ip,
            self.ctrl_net.prefix_len(),
        );
        match self.ctrl_net.gateway {
            Some(gw) => {
                let _ = write!(out, "{}", gw);
            }
            None => {
                let _ = out.write_str("NONE");
            }
        }
        let _ = write!(out, " PEER {}", self.control_peer);
        if !self.synth_on_port1 {
            let _ = write!(out, " SYNTH_PEER {}", self.synth_peer);
        }
        let _ = writeln!(out);
        if let Some(sn) = self.synth_net {
            let _ = write!(
                out,
                "NET_CFG synth1 IP {}/{} GW ",
                sn.local_ip,
                sn.prefix_len()
            );
            match sn.gateway {
                Some(gw) => {
                    let _ = write!(out, "{}", gw);
                }
                None => {
                    let _ = out.write_str("NONE");
                }
            }
            let _ = writeln!(out, " PEER {}", self.synth_peer);
        }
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
        if let Some(topo) = self.hda_topology.as_ref() {
            let n_pins = topo.pin_len as usize;
            for pin in &topo.pins[..n_pins] {
                if pin.overridden {
                    let _ = write!(out, "HDA_PIN_MUX {:#04x}", pin.nid);
                    if let Some(idx) = pin.selected_idx {
                        let _ = write!(out, " MUX {}", idx);
                        if pin.conn_len > 0 && idx >= pin.conn_len {
                            let _ = out.write_str(" FORCE");
                        }
                    }
                    let _ = writeln!(
                        out,
                        " CTL {:#04x} EAPD {:#04x} AMP {}",
                        pin.pin_ctl,
                        pin.eapd_byte,
                        if pin.out_amp_muted { "MUTE" } else { "UNMUTE" }
                    );
                }
            }
        }
        let _ = writeln!(out, "BLANK TIMEOUT {}", self.blank_timeout_secs);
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
                "OK HELP cmds=STATUS|NET_CFG [ctrl0|synth1] [IP <ip/pfx>] [MASK <m>] [GW <ip|NONE>] [PEER <ip:port>]|CODEC [ALL|PCI|CODECS|NODES|PINS]|HDA_DUMP|HDA_PIN_MUX <nid> [MUX <idx>|CTL <byte>|EAPD <ON|OFF|BTL>|AMP <UNMUTE|MUTE>]|ROUTES|ROUTE SET/DEL/CLEAR|BPM <20.0..300.0>|PATTERN [QUEUE|NOW] <idx>|PATTERN CHAIN|CHAIN <p0,...>|PLAY|STOP|RESET|FILL <ON|OFF>|RX <ON|OFF>|BLANK [ON|OFF|TOGGLE|STATUS|TIMEOUT <0..86400|OFF>]|LANES|MACHINES|LANE <0..7> [GET|MACHINE <slug_or_id>|LEVEL <0..1.25>|PAN <-1..1>|DELAY <0..1>|FX <0..1>|MIX <lvl> <pan> <dly> [fx]|MUTE <ON|OFF>|AUDIBLE <ON|OFF>|PARAM <0..7> <0..1>]"
            );
            return;
        }

        if verb.eq_ignore_ascii_case("HDA_DUMP")
            || verb.eq_ignore_ascii_case("CODEC")
            || verb.eq_ignore_ascii_case("HDA")
        {
            let ok_tag = if verb.eq_ignore_ascii_case("HDA_DUMP") {
                "HDA_DUMP"
            } else {
                "CODEC"
            };
            let filter = match (words.next(), words.next()) {
                (None, None) => HdaDumpFilter::All,
                (Some(f), None) if f.eq_ignore_ascii_case("ALL") => HdaDumpFilter::All,
                (Some(f), None)
                    if f.eq_ignore_ascii_case("PCI") || f.eq_ignore_ascii_case("BDF") =>
                {
                    HdaDumpFilter::Pci
                }
                (Some(f), None)
                    if f.eq_ignore_ascii_case("CODECS") || f.eq_ignore_ascii_case("CODEC") =>
                {
                    HdaDumpFilter::Codecs
                }
                (Some(f), None)
                    if f.eq_ignore_ascii_case("NODES")
                        || f.eq_ignore_ascii_case("DAC")
                        || f.eq_ignore_ascii_case("DACS")
                        || f.eq_ignore_ascii_case("MIX") =>
                {
                    HdaDumpFilter::Nodes
                }
                (Some(f), None)
                    if f.eq_ignore_ascii_case("PINS")
                        || f.eq_ignore_ascii_case("PIN")
                        || f.eq_ignore_ascii_case("MUX") =>
                {
                    HdaDumpFilter::Pins
                }
                (Some(f), _) if f.eq_ignore_ascii_case("SAVE") => {
                    let _ = writeln!(reply, "ERR {} save_requires_local_gop_shell", ok_tag);
                    return;
                }
                _ => {
                    let _ = writeln!(
                        reply,
                        "ERR {} usage_codec_[all|pci|codecs|nodes|pins]",
                        ok_tag
                    );
                    return;
                }
            };
            match self.hda_topology.as_ref() {
                Some(topo) => topo.format_dump(filter, ok_tag, reply),
                None => {
                    let _ = writeln!(
                        reply,
                        "OK {} status=unattached pci=0/0 statests=0x0000 cad=0 id=0000:0000 vendor=other afg=0x00 dacs=0 nodes=0 pins=0",
                        ok_tag
                    );
                }
            }
            return;
        }

        if verb.eq_ignore_ascii_case("HDA_PIN_MUX") || verb.eq_ignore_ascii_case("PIN_MUX") {
            let tag = if verb.eq_ignore_ascii_case("PIN_MUX") {
                "PIN_MUX"
            } else {
                "HDA_PIN_MUX"
            };
            let nid_tok = match words.next() {
                Some(t) => t,
                None => {
                    let _ = writeln!(
                        reply,
                        "ERR {} usage_hda_pin_mux_<nid>_[mux_<0..15>]_[ctl_<0xc0|out_hp|out|hp|off>]_[eapd_<on|off|btl|0x..>]_[amp_<unmute|mute>]",
                        tag
                    );
                    return;
                }
            };
            let nid = match parse_u8_dec_or_hex(nid_tok) {
                Some(n) if (0x02..=0x7f).contains(&n) => n,
                _ => {
                    let _ = writeln!(reply, "ERR {} invalid_nid_range_0x02_to_0x7f", tag);
                    return;
                }
            };

            let mut tokens: [&str; 12] = [""; 12];
            let mut tok_n = 0usize;
            for w in words {
                if tok_n >= tokens.len() {
                    let _ = writeln!(reply, "ERR {} too_many_args", tag);
                    return;
                }
                tokens[tok_n] = w;
                tok_n += 1;
            }

            // Read-only single-pin query: `HDA_PIN_MUX 0x14` or `HDA_PIN_MUX 0x14 GET`
            if tok_n == 0 || (tok_n == 1 && tokens[0].eq_ignore_ascii_case("GET")) {
                match self.hda_topology.as_ref().and_then(|t| t.find_pin(nid)) {
                    Some(pin) => write_pin_mux_reply(tag, pin, self.pending_hda_count, reply),
                    None => {
                        let _ = writeln!(reply, "ERR {} pin_not_found", tag);
                    }
                }
                return;
            }

            let mut ov = HdaPinOverride::new(nid);
            if tok_n == 1 && !tokens[0].eq_ignore_ascii_case("FORCE") {
                // Shorthand `HDA_PIN_MUX 0x14 1` -> `MUX 1`
                match parse_u8_dec_or_hex(tokens[0]) {
                    Some(idx) if idx < 16 => {
                        ov.mux_idx = Some(idx);
                    }
                    _ => {
                        let _ = writeln!(reply, "ERR {} invalid_mux_shorthand_0_to_15", tag);
                        return;
                    }
                }
            } else {
                let mut i = 0usize;
                while i < tok_n {
                    let kw = tokens[i];
                    if kw.eq_ignore_ascii_case("FORCE") {
                        if is_remote_tcp {
                            let _ = writeln!(reply, "ERR HDA_PIN_MUX force_requires_local_console");
                            return;
                        }
                        ov.force_mux = true;
                        i += 1;
                        continue;
                    }
                    if kw.eq_ignore_ascii_case("MUX")
                        || kw.eq_ignore_ascii_case("SEL")
                        || kw.eq_ignore_ascii_case("IDX")
                    {
                        if i + 1 >= tok_n {
                            let _ = writeln!(reply, "ERR {} missing_mux_index", tag);
                            return;
                        }
                        let val_s = tokens[i + 1];
                        match parse_u8_dec_or_hex(val_s) {
                            Some(idx) if idx < 16 => ov.mux_idx = Some(idx),
                            _ => {
                                let _ =
                                    writeln!(reply, "ERR {} mux_index_out_of_range_0_to_15", tag);
                                return;
                            }
                        }
                        i += 2;
                        continue;
                    }
                    if kw.eq_ignore_ascii_case("CTL")
                        || kw.eq_ignore_ascii_case("PIN_CTL")
                        || kw.eq_ignore_ascii_case("PINCTL")
                        || kw.eq_ignore_ascii_case("BITS")
                    {
                        if i + 1 >= tok_n {
                            let _ = writeln!(reply, "ERR {} missing_ctl_value", tag);
                            return;
                        }
                        match parse_pin_ctl_token(tokens[i + 1]) {
                            Some(c) => ov.pin_ctl = Some(c),
                            None => {
                                let _ = writeln!(
                                    reply,
                                    "ERR {} invalid_ctl_use_0xc0_out_hp_out_hp_off",
                                    tag
                                );
                                return;
                            }
                        }
                        i += 2;
                        continue;
                    }
                    if kw.eq_ignore_ascii_case("EAPD") {
                        if i + 1 >= tok_n {
                            let _ = writeln!(reply, "ERR {} missing_eapd_value", tag);
                            return;
                        }
                        match parse_eapd_token(tokens[i + 1]) {
                            Some(e) => ov.eapd_byte = Some(e),
                            None => {
                                let _ = writeln!(
                                    reply,
                                    "ERR {} invalid_eapd_use_on_off_btl_or_0x00..0x07",
                                    tag
                                );
                                return;
                            }
                        }
                        i += 2;
                        continue;
                    }
                    if kw.eq_ignore_ascii_case("AMP") {
                        if i + 1 >= tok_n {
                            let _ = writeln!(reply, "ERR {} missing_amp_value", tag);
                            return;
                        }
                        let a_tok = tokens[i + 1];
                        if a_tok.eq_ignore_ascii_case("UNMUTE")
                            || a_tok.eq_ignore_ascii_case("ON")
                            || a_tok == "1"
                        {
                            ov.out_amp_unmute = Some(true);
                        } else if a_tok.eq_ignore_ascii_case("MUTE")
                            || a_tok.eq_ignore_ascii_case("OFF")
                            || a_tok == "0"
                        {
                            ov.out_amp_unmute = Some(false);
                        } else {
                            let _ = writeln!(reply, "ERR {} invalid_amp_use_unmute_or_mute", tag);
                            return;
                        }
                        i += 2;
                        continue;
                    }
                    let _ = writeln!(reply, "ERR {} unknown_option", tag);
                    return;
                }
            }

            if ov.is_noop() {
                let _ = writeln!(reply, "ERR {} no_override_fields_specified", tag);
                return;
            }

            // A profile may have been saved on a different laptop. Only drive
            // widgets enumerated as outputs by this controller.
            let Some(topo) = self.hda_topology.as_mut() else {
                let _ = writeln!(reply, "ERR {} no_codec", tag);
                return;
            };
            if topo.find_pin(nid).is_none() {
                let _ = writeln!(reply, "ERR {} pin_not_found", tag);
                return;
            }
            let updated_pin = match topo.validate_and_apply_pin_override(ov) {
                Ok(pin) => pin,
                Err(reason) => {
                    let _ = writeln!(reply, "ERR {} {}", tag, reason);
                    return;
                }
            };

            if !self.enqueue_hda_override(ov) {
                let _ = writeln!(reply, "ERR {} override_queue_full", tag);
                return;
            }
            write_pin_mux_reply(tag, updated_pin, self.pending_hda_count, reply);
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

        if verb.eq_ignore_ascii_case("NET_CFG")
            || verb.eq_ignore_ascii_case("IFCONFIG")
            || verb.eq_ignore_ascii_case("NET")
        {
            let mut toks: [&str; 14] = [""; 14];
            let mut tok_n = 0usize;
            for w in words {
                if tok_n >= toks.len() {
                    let _ = writeln!(reply, "ERR NET_CFG too_many_args");
                    return;
                }
                toks[tok_n] = w;
                tok_n += 1;
            }

            if tok_n == 0
                || (tok_n == 1
                    && (toks[0].eq_ignore_ascii_case("STATUS")
                        || toks[0].eq_ignore_ascii_case("GET")
                        || toks[0].eq_ignore_ascii_case("ALL")))
            {
                self.write_net_cfg_dump(None, reply);
                return;
            }

            if self.deferred_ctrl_stack_ip.is_some() {
                let _ = writeln!(reply, "ERR NET_CFG cutover_pending");
                return;
            }
            if !is_remote_tcp
                && self.active_tcp.is_some_and(|id| {
                    self.tcp_reply.sent < self.tcp_reply.len || self.ctrl_stack.tcp_pending(id) != 0
                })
            {
                let _ = writeln!(reply, "ERR NET_CFG reply_pending");
                return;
            }
            if tok_n == 1 && toks[0].eq_ignore_ascii_case("RESET") {
                let def_mask = Ipv4Addr::new(255, 255, 255, 0);
                let next_ctrl = FabricNetConfig {
                    local_ip: Ipv4Addr::new(192, 168, 77, 2),
                    netmask: def_mask,
                    gateway: None,
                    peer: SocketAddrV4::new(Ipv4Addr::new(192, 168, 77, 1), DEFAULT_RELAY_PORT),
                };
                let ctrl_ip_changed = next_ctrl.local_ip != self.ctrl_net.local_ip;
                self.ctrl_net = next_ctrl;
                self.control_peer = next_ctrl.peer;
                if self.synth_on_port1 {
                    let next_synth = FabricNetConfig {
                        local_ip: Ipv4Addr::new(192, 168, 78, 2),
                        netmask: def_mask,
                        gateway: None,
                        peer: SocketAddrV4::new(
                            Ipv4Addr::new(192, 168, 78, 1),
                            DEFAULT_BYTEBUS_PORT,
                        ),
                    };
                    if Some(next_synth.local_ip) != self.synth_net.map(|s| s.local_ip) {
                        if let Some(s_stack) = build_synth_stack(
                            next_synth.local_ip,
                            self.bytebus_port,
                            self.synth_prf_secret,
                        ) {
                            self.synth_stack = Some(s_stack);
                        }
                    }
                    self.synth_net = Some(next_synth);
                    self.synth_peer = next_synth.peer;
                } else {
                    self.synth_peer = next_ctrl.peer;
                }
                if ctrl_ip_changed {
                    if is_remote_tcp {
                        self.deferred_ctrl_stack_ip = Some(next_ctrl.local_ip);
                    } else if let Some(c_stack) = build_control_stack(
                        next_ctrl.local_ip,
                        self.bytebus_port,
                        self.control_prf_secret,
                    ) {
                        self.ctrl_stack = c_stack;
                        self.active_tcp = None;
                        self.tcp_line.clear();
                        self.l2_reconfig_pending = true;
                    }
                } else {
                    self.l2_reconfig_pending = true;
                }
                self.write_net_cfg_dump(None, reply);
                return;
            }

            let target_fab = match parse_fabric(toks[0]) {
                Some(f) => f,
                None => {
                    let _ = writeln!(
                        reply,
                        "ERR NET_CFG usage_net_cfg_<ctrl0|synth1>_[ip_<a.b.c.d/pfx>]_[mask_<m>]_[gw_<ip|none>]_[peer_<ip:port>]"
                    );
                    return;
                }
            };
            if target_fab == FabricId::SynthPort1 && !self.synth_on_port1 {
                let _ = writeln!(reply, "ERR NET_CFG synth1_unavailable");
                return;
            }

            if tok_n == 1 || (tok_n == 2 && toks[1].eq_ignore_ascii_case("GET")) {
                self.write_net_cfg_dump(Some(target_fab), reply);
                return;
            }

            let mut candidate = match target_fab {
                FabricId::ControlPort0 => self.ctrl_net,
                FabricId::SynthPort1 => match self.synth_net {
                    Some(sn) => sn,
                    None => {
                        let _ = writeln!(reply, "ERR NET_CFG synth1_unavailable");
                        return;
                    }
                },
            };
            let mut next_single_synth_peer = self.synth_peer;
            let mut explicit_synth_peer = false;
            let mut explicit_gw = false;
            let mut ip_or_mask_updated = false;
            let mut touched = false;

            let mut idx = 1usize;
            while idx < tok_n {
                let kw = toks[idx];
                if kw.eq_ignore_ascii_case("IP") || kw.eq_ignore_ascii_case("ADDR") {
                    if idx + 1 >= tok_n {
                        let _ = writeln!(reply, "ERR NET_CFG missing_ip_value");
                        return;
                    }
                    match parse_ipv4_or_cidr(toks[idx + 1]) {
                        Some((ip, mask_opt)) => {
                            candidate.local_ip = ip;
                            if let Some(m) = mask_opt {
                                candidate.netmask = m;
                            }
                            ip_or_mask_updated = true;
                            touched = true;
                        }
                        None => {
                            let _ = writeln!(reply, "ERR NET_CFG invalid_ip_or_cidr");
                            return;
                        }
                    }
                    idx += 2;
                    continue;
                }
                if kw.eq_ignore_ascii_case("MASK") || kw.eq_ignore_ascii_case("NETMASK") {
                    if idx + 1 >= tok_n {
                        let _ = writeln!(reply, "ERR NET_CFG missing_mask_value");
                        return;
                    }
                    match parse_netmask_token(toks[idx + 1]) {
                        Some(m) => {
                            candidate.netmask = m;
                            ip_or_mask_updated = true;
                            touched = true;
                        }
                        None => {
                            let _ = writeln!(reply, "ERR NET_CFG invalid_netmask_8_to_30");
                            return;
                        }
                    }
                    idx += 2;
                    continue;
                }
                if kw.eq_ignore_ascii_case("GW") || kw.eq_ignore_ascii_case("GATEWAY") {
                    if idx + 1 >= tok_n {
                        let _ = writeln!(reply, "ERR NET_CFG missing_gw_value");
                        return;
                    }
                    let gw_s = toks[idx + 1];
                    if gw_s.eq_ignore_ascii_case("NONE")
                        || gw_s.eq_ignore_ascii_case("OFF")
                        || gw_s == "0.0.0.0"
                    {
                        candidate.gateway = None;
                    } else {
                        match parse_ipv4_addr(gw_s) {
                            Some(gw) => candidate.gateway = Some(gw),
                            None => {
                                let _ = writeln!(reply, "ERR NET_CFG invalid_gateway_ip");
                                return;
                            }
                        }
                    }
                    explicit_gw = true;
                    touched = true;
                    idx += 2;
                    continue;
                }
                if kw.eq_ignore_ascii_case("PEER") {
                    if idx + 1 >= tok_n {
                        let _ = writeln!(reply, "ERR NET_CFG missing_peer_value");
                        return;
                    }
                    match parse_peer_endpoint(toks[idx + 1], candidate.peer.port()) {
                        Some(ep) => {
                            candidate.peer = ep;
                            touched = true;
                        }
                        None => {
                            let _ = writeln!(reply, "ERR NET_CFG invalid_peer_endpoint");
                            return;
                        }
                    }
                    idx += 2;
                    continue;
                }
                if kw.eq_ignore_ascii_case("SYNTH_PEER") {
                    if target_fab != FabricId::ControlPort0 || self.synth_on_port1 {
                        let _ = writeln!(
                            reply,
                            "ERR NET_CFG synth_peer_clause_is_for_single_nic_ctrl0"
                        );
                        return;
                    }
                    if idx + 1 >= tok_n {
                        let _ = writeln!(reply, "ERR NET_CFG missing_synth_peer_value");
                        return;
                    }
                    match parse_peer_endpoint(toks[idx + 1], self.synth_peer.port()) {
                        Some(ep) => {
                            next_single_synth_peer = ep;
                            explicit_synth_peer = true;
                            touched = true;
                        }
                        None => {
                            let _ = writeln!(reply, "ERR NET_CFG invalid_synth_peer_endpoint");
                            return;
                        }
                    }
                    idx += 2;
                    continue;
                }
                // Shorthand positional CIDR/IPv4 right after `<port>` (e.g. `NET_CFG ctrl0 10.10.0.2/24 PEER ...`)
                if idx == 1 {
                    if let Some((ip, mask_opt)) = parse_ipv4_or_cidr(kw) {
                        candidate.local_ip = ip;
                        if let Some(m) = mask_opt {
                            candidate.netmask = m;
                        }
                        ip_or_mask_updated = true;
                        touched = true;
                        idx += 1;
                        continue;
                    }
                }
                let _ = writeln!(reply, "ERR NET_CFG unknown_clause");
                return;
            }

            if !touched {
                let _ = writeln!(reply, "ERR NET_CFG no_fields_specified");
                return;
            }

            // If subnet moved without an explicit `GW` clause, drop any stale gateway from the old subnet.
            if ip_or_mask_updated && !explicit_gw {
                if let Some(old_gw) = candidate.gateway {
                    let mask_u = u32::from_be_bytes(candidate.netmask.octets());
                    let ip_u = u32::from_be_bytes(candidate.local_ip.octets());
                    let gw_u = u32::from_be_bytes(old_gw.octets());
                    if (gw_u & mask_u) != (ip_u & mask_u) || old_gw == candidate.local_ip {
                        candidate.gateway = None;
                    }
                }
            }

            if let Err(reason) = validate_fabric_net_config(candidate, self.bytebus_port) {
                let _ = writeln!(reply, "ERR NET_CFG {}", reason);
                return;
            }

            match target_fab {
                FabricId::ControlPort0 => {
                    if let Some(sn) = self.synth_net {
                        if candidate.local_ip == sn.local_ip {
                            let _ = writeln!(reply, "ERR NET_CFG duplicate_ctrl0_and_synth1_ip");
                            return;
                        }
                    }
                    if !self.synth_on_port1 {
                        let eff_sp = if explicit_synth_peer {
                            next_single_synth_peer
                        } else if self.synth_peer == self.control_peer {
                            candidate.peer
                        } else {
                            self.synth_peer
                        };
                        let sp_check = FabricNetConfig {
                            peer: eff_sp,
                            ..candidate
                        };
                        if let Err(reason) = validate_fabric_net_config(sp_check, self.bytebus_port)
                        {
                            let _ = writeln!(reply, "ERR NET_CFG {}", reason);
                            return;
                        }
                        self.synth_peer = eff_sp;
                    }

                    let ip_changed = candidate.local_ip != self.ctrl_net.local_ip;
                    let l2_changed = ip_changed
                        || candidate.netmask != self.ctrl_net.netmask
                        || candidate.gateway != self.ctrl_net.gateway;
                    self.ctrl_net = candidate;
                    self.control_peer = candidate.peer;

                    if ip_changed {
                        if is_remote_tcp {
                            self.deferred_ctrl_stack_ip = Some(candidate.local_ip);
                        } else {
                            match build_control_stack(
                                candidate.local_ip,
                                self.bytebus_port,
                                self.control_prf_secret,
                            ) {
                                Some(c_stack) => {
                                    self.ctrl_stack = c_stack;
                                    self.active_tcp = None;
                                    self.tcp_line.clear();
                                    self.l2_reconfig_pending = true;
                                }
                                None => {
                                    let _ = writeln!(reply, "ERR NET_CFG stack_rebind_failed");
                                    return;
                                }
                            }
                        }
                    } else if l2_changed {
                        self.l2_reconfig_pending = true;
                    }
                }
                FabricId::SynthPort1 => {
                    if candidate.local_ip == self.ctrl_net.local_ip {
                        let _ = writeln!(reply, "ERR NET_CFG duplicate_ctrl0_and_synth1_ip");
                        return;
                    }
                    let prev_sn = self.synth_net.unwrap_or(candidate);
                    let ip_changed = candidate.local_ip != prev_sn.local_ip;
                    let l2_changed = ip_changed
                        || candidate.netmask != prev_sn.netmask
                        || candidate.gateway != prev_sn.gateway;
                    if ip_changed {
                        match build_synth_stack(
                            candidate.local_ip,
                            self.bytebus_port,
                            self.synth_prf_secret,
                        ) {
                            Some(s_stack) => {
                                self.synth_stack = Some(s_stack);
                            }
                            None => {
                                let _ = writeln!(reply, "ERR NET_CFG synth_stack_rebind_failed");
                                return;
                            }
                        }
                    }
                    self.synth_net = Some(candidate);
                    self.synth_peer = candidate.peer;
                    if l2_changed {
                        self.l2_reconfig_pending = true;
                    }
                }
            }

            self.write_net_cfg_dump(Some(target_fab), reply);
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

        if verb.eq_ignore_ascii_case("BLANK_TIMEOUT") {
            match (words.next(), words.next()) {
                (None, None) => {
                    let idle_s = now_us.saturating_sub(self.last_blank_activity_us) / 1_000_000;
                    let _ = writeln!(
                        reply,
                        "OK BLANK TIMEOUT timeout_s={} blanked={} idle_s={}",
                        self.blank_timeout_secs, self.screen_blanked, idle_s
                    );
                }
                (Some(val_s), None) => match parse_blank_timeout_secs(val_s) {
                    Some(secs) => {
                        self.blank_timeout_secs = secs;
                        self.last_blank_activity_us = now_us;
                        self.pending_blank_timeout = Some((secs, now_us));
                        let _ = writeln!(
                            reply,
                            "OK BLANK TIMEOUT timeout_s={} blanked={}",
                            self.blank_timeout_secs, self.screen_blanked
                        );
                    }
                    None => {
                        let _ = writeln!(reply, "ERR BLANK range_timeout_0_to_86400_or_off");
                    }
                },
                _ => {
                    let _ = writeln!(reply, "ERR BLANK usage_blank_timeout_<0..86400|off>");
                }
            }
            return;
        }

        if verb.eq_ignore_ascii_case("BLANK") || verb.eq_ignore_ascii_case("SCREENSAVER") {
            match (words.next(), words.next(), words.next()) {
                (None, None, None) => {
                    let next = !self.screen_blanked;
                    self.screen_blanked = next;
                    if !next {
                        self.last_blank_activity_us = now_us;
                    }
                    self.pending_blank_target = Some(next);
                    let _ = writeln!(
                        reply,
                        "OK BLANK blanked={} timeout_s={}",
                        self.screen_blanked, self.blank_timeout_secs
                    );
                }
                (Some(sub), None, None) if sub.eq_ignore_ascii_case("TOGGLE") => {
                    let next = !self.screen_blanked;
                    self.screen_blanked = next;
                    if !next {
                        self.last_blank_activity_us = now_us;
                    }
                    self.pending_blank_target = Some(next);
                    let _ = writeln!(
                        reply,
                        "OK BLANK blanked={} timeout_s={}",
                        self.screen_blanked, self.blank_timeout_secs
                    );
                }
                (Some(sub), None, None)
                    if sub.eq_ignore_ascii_case("ON")
                        || sub.eq_ignore_ascii_case("TRUE")
                        || sub == "1" =>
                {
                    self.screen_blanked = true;
                    self.pending_blank_target = Some(true);
                    let _ = writeln!(
                        reply,
                        "OK BLANK blanked=true timeout_s={}",
                        self.blank_timeout_secs
                    );
                }
                (Some(sub), None, None)
                    if sub.eq_ignore_ascii_case("OFF")
                        || sub.eq_ignore_ascii_case("FALSE")
                        || sub.eq_ignore_ascii_case("WAKE")
                        || sub == "0" =>
                {
                    self.screen_blanked = false;
                    self.last_blank_activity_us = now_us;
                    self.pending_blank_target = Some(false);
                    let _ = writeln!(
                        reply,
                        "OK BLANK blanked=false timeout_s={}",
                        self.blank_timeout_secs
                    );
                }
                (Some(sub), None, None)
                    if sub.eq_ignore_ascii_case("STATUS") || sub.eq_ignore_ascii_case("GET") =>
                {
                    let idle_s = now_us.saturating_sub(self.last_blank_activity_us) / 1_000_000;
                    let _ = writeln!(
                        reply,
                        "OK BLANK blanked={} timeout_s={} idle_s={}",
                        self.screen_blanked, self.blank_timeout_secs, idle_s
                    );
                }
                (Some(sub), None, None) if sub.eq_ignore_ascii_case("TIMEOUT") => {
                    let idle_s = now_us.saturating_sub(self.last_blank_activity_us) / 1_000_000;
                    let _ = writeln!(
                        reply,
                        "OK BLANK TIMEOUT timeout_s={} blanked={} idle_s={}",
                        self.blank_timeout_secs, self.screen_blanked, idle_s
                    );
                }
                (Some(sub), Some(val_s), None)
                    if sub.eq_ignore_ascii_case("TIMEOUT") && val_s.eq_ignore_ascii_case("GET") =>
                {
                    let idle_s = now_us.saturating_sub(self.last_blank_activity_us) / 1_000_000;
                    let _ = writeln!(
                        reply,
                        "OK BLANK TIMEOUT timeout_s={} blanked={} idle_s={}",
                        self.blank_timeout_secs, self.screen_blanked, idle_s
                    );
                }
                (Some(sub), Some(val_s), None) if sub.eq_ignore_ascii_case("TIMEOUT") => {
                    match parse_blank_timeout_secs(val_s) {
                        Some(secs) => {
                            self.blank_timeout_secs = secs;
                            self.last_blank_activity_us = now_us;
                            self.pending_blank_timeout = Some((secs, now_us));
                            let _ = writeln!(
                                reply,
                                "OK BLANK TIMEOUT timeout_s={} blanked={}",
                                self.blank_timeout_secs, self.screen_blanked
                            );
                        }
                        None => {
                            let _ = writeln!(reply, "ERR BLANK range_timeout_0_to_86400_or_off");
                        }
                    }
                }
                _ => {
                    let _ = writeln!(
                        reply,
                        "ERR BLANK usage_blank_[on|off|toggle|status|timeout_<0..86400|off>]"
                    );
                }
            }
            return;
        }

        let _ = writeln!(reply, "ERR unknown_command");
    }

    fn write_net_cfg_dump(&self, only: Option<FabricId>, reply: &mut AsciiBuf) {
        if only.is_none() || only == Some(FabricId::ControlPort0) {
            let _ = write!(
                reply,
                "NET port=ctrl0 ip={}/{} mask={} gw=",
                self.ctrl_net.local_ip,
                self.ctrl_net.prefix_len(),
                self.ctrl_net.netmask,
            );
            match self.ctrl_net.gateway {
                Some(gw) => {
                    let _ = write!(reply, "{}", gw);
                }
                None => {
                    let _ = reply.write_str("none");
                }
            }
            if !self.synth_on_port1 {
                let _ = writeln!(
                    reply,
                    " peer={} synth_peer={}",
                    self.control_peer, self.synth_peer
                );
            } else {
                let _ = writeln!(
                    reply,
                    " peer={} bbus={}",
                    self.control_peer, self.bytebus_port
                );
            }
        }
        if only.is_none() || only == Some(FabricId::SynthPort1) {
            if let Some(sn) = self.synth_net {
                let _ = write!(
                    reply,
                    "NET port=synth1 ip={}/{} mask={} gw=",
                    sn.local_ip,
                    sn.prefix_len(),
                    sn.netmask,
                );
                match sn.gateway {
                    Some(gw) => {
                        let _ = write!(reply, "{}", gw);
                    }
                    None => {
                        let _ = reply.write_str("none");
                    }
                }
                let _ = writeln!(reply, " peer={} stealth=true", self.synth_peer);
            }
        }
        let _ = write!(
            reply,
            "OK NET_CFG ports={} ctrl0={}/{}->{}",
            self.active_port_count(),
            self.ctrl_net.local_ip,
            self.ctrl_net.prefix_len(),
            self.control_peer,
        );
        if let Some(sn) = self.synth_net {
            let _ = write!(
                reply,
                " synth1={}/{}->{}",
                sn.local_ip,
                sn.prefix_len(),
                self.synth_peer
            );
        }
        let _ = writeln!(reply);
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

fn parse_ipv4_addr(s: &str) -> Option<Ipv4Addr> {
    let mut octs = [0u8; 4];
    let mut idx = 0usize;
    for part in s.split('.') {
        if idx >= 4 || part.is_empty() {
            return None;
        }
        octs[idx] = part.parse::<u8>().ok()?;
        idx += 1;
    }
    if idx != 4 {
        return None;
    }
    Some(Ipv4Addr::new(octs[0], octs[1], octs[2], octs[3]))
}

fn prefix_to_netmask(prefix: u8) -> Option<Ipv4Addr> {
    if !(8..=30).contains(&prefix) {
        return None;
    }
    let mask_u32 = !0u32 << (32 - prefix);
    let b = mask_u32.to_be_bytes();
    Some(Ipv4Addr::new(b[0], b[1], b[2], b[3]))
}

fn parse_netmask_token(s: &str) -> Option<Ipv4Addr> {
    let trimmed = s.strip_prefix('/').unwrap_or(s);
    if !trimmed.contains('.') {
        let pfx = trimmed.parse::<u8>().ok()?;
        return prefix_to_netmask(pfx);
    }
    let mask_ip = parse_ipv4_addr(trimmed)?;
    let mask_u32 = u32::from_be_bytes(mask_ip.octets());
    let inv = !mask_u32;
    if mask_u32 == 0 || (inv & inv.wrapping_add(1)) != 0 {
        return None;
    }
    let pfx = mask_u32.leading_ones() as u8;
    (8..=30).contains(&pfx).then_some(mask_ip)
}

fn parse_ipv4_or_cidr(s: &str) -> Option<(Ipv4Addr, Option<Ipv4Addr>)> {
    match s.split_once('/') {
        Some((ip_s, pfx_s)) => {
            let ip = parse_ipv4_addr(ip_s)?;
            let pfx = pfx_s.parse::<u8>().ok()?;
            let mask = prefix_to_netmask(pfx)?;
            Some((ip, Some(mask)))
        }
        None => Some((parse_ipv4_addr(s)?, None)),
    }
}

fn parse_peer_endpoint(s: &str, default_port: u16) -> Option<SocketAddrV4> {
    if s.contains(':') {
        parse_sockaddr_v4(s)
    } else {
        if default_port == 0 {
            return None;
        }
        Some(SocketAddrV4::new(parse_ipv4_addr(s)?, default_port))
    }
}

fn is_valid_stage_ethernet_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    is_private_lan_ipv4(o) && o[0] != 0 && o[0] != 127 && o[0] < 224
}

fn validate_fabric_net_config(cfg: FabricNetConfig, bytebus_port: u16) -> Result<(), &'static str> {
    if !is_valid_stage_ethernet_ipv4(cfg.local_ip) {
        return Err("ip_must_be_private_lan_or_link_local_unicast");
    }
    let mask_u = u32::from_be_bytes(cfg.netmask.octets());
    let inv = !mask_u;
    if mask_u == 0 || (inv & inv.wrapping_add(1)) != 0 || !(8..=30).contains(&mask_u.leading_ones())
    {
        return Err("invalid_netmask_8_to_30");
    }
    let ip_u = u32::from_be_bytes(cfg.local_ip.octets());
    let host_bits = ip_u & inv;
    if host_bits == 0 || host_bits == inv {
        return Err("ip_is_subnet_network_or_broadcast_addr");
    }

    if let Some(gw) = cfg.gateway {
        if !is_valid_stage_ethernet_ipv4(gw) || gw == cfg.local_ip {
            return Err("invalid_gateway_host");
        }
        let gw_u = u32::from_be_bytes(gw.octets());
        if (gw_u & mask_u) != (ip_u & mask_u) {
            return Err("gateway_not_on_local_subnet");
        }
        let gw_host = gw_u & inv;
        if gw_host == 0 || gw_host == inv {
            return Err("gateway_is_subnet_network_or_broadcast_addr");
        }
    }

    if cfg.peer.port() == 0 || !is_valid_stage_ethernet_ipv4(*cfg.peer.ip()) {
        return Err("peer_must_be_private_lan_or_link_local_unicast");
    }
    if cfg.peer == SocketAddrV4::new(cfg.local_ip, bytebus_port) {
        return Err("peer_matches_local_bytebus_socket");
    }
    let peer_u = u32::from_be_bytes(cfg.peer.ip().octets());
    if (peer_u & mask_u) != (ip_u & mask_u) && cfg.gateway.is_none() {
        return Err("off_subnet_peer_requires_gw");
    }
    Ok(())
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

pub(crate) fn parse_bpm_tenths(s: &str) -> Option<u32> {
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

fn parse_pin_ctl_token(s: &str) -> Option<u8> {
    if s.eq_ignore_ascii_case("OUT_HP") || s.eq_ignore_ascii_case("HP_OUT") {
        Some(HDA_PIN_CTL_OUT_HP)
    } else if s.eq_ignore_ascii_case("OUT") || s.eq_ignore_ascii_case("LINE") {
        Some(0x40)
    } else if s.eq_ignore_ascii_case("HP") {
        Some(0x80)
    } else if s.eq_ignore_ascii_case("OFF")
        || s.eq_ignore_ascii_case("NONE")
        || s.eq_ignore_ascii_case("MUTE")
    {
        Some(0x00)
    } else if s.eq_ignore_ascii_case("IN") {
        Some(0x20)
    } else {
        parse_u8_dec_or_hex(s)
    }
}

fn parse_eapd_token(s: &str) -> Option<u8> {
    if s.eq_ignore_ascii_case("ON") || s.eq_ignore_ascii_case("TRUE") || s == "1" {
        Some(HDA_EAPD_ENABLE)
    } else if s.eq_ignore_ascii_case("OFF") || s.eq_ignore_ascii_case("FALSE") || s == "0" {
        Some(0x00)
    } else if s.eq_ignore_ascii_case("BTL") || s.eq_ignore_ascii_case("EAPD_BTL") {
        Some(HDA_EAPD_BTL_ENABLE)
    } else {
        match parse_u8_dec_or_hex(s) {
            Some(v) if v <= 0x07 => Some(v),
            _ => None,
        }
    }
}

fn write_pin_mux_reply(tag: &str, pin: HdaPinRoute, queued: usize, reply: &mut AsciiBuf) {
    let _ = write!(
        reply,
        "OK {} nid={:#04x} ctl={:#04x} eapd={:#04x} amp={} mux=",
        tag,
        pin.nid,
        pin.pin_ctl,
        pin.eapd_byte,
        if pin.out_amp_muted {
            "muted"
        } else {
            "unmuted"
        },
    );
    match (pin.selected_idx, pin.selected_nid) {
        (Some(idx), Some(target)) => {
            let _ = write!(
                reply,
                "{}->{:#04x}({})",
                idx,
                target,
                pin.path_kind.as_str()
            );
        }
        (Some(idx), None) => {
            let _ = write!(reply, "{}->?({})", idx, pin.path_kind.as_str());
        }
        _ => {
            let _ = write!(reply, "fixed({})", pin.path_kind.as_str());
        }
    }
    let _ = writeln!(reply, " queued={}", queued);
}

fn parse_blank_timeout_secs(s: &str) -> Option<u32> {
    if s.eq_ignore_ascii_case("OFF")
        || s.eq_ignore_ascii_case("NONE")
        || s.eq_ignore_ascii_case("DISABLE")
        || s.eq_ignore_ascii_case("DISABLED")
        || s.eq_ignore_ascii_case("FALSE")
    {
        return Some(0);
    }
    let body = s
        .strip_suffix('s')
        .or_else(|| s.strip_suffix('S'))
        .unwrap_or(s);
    if body.is_empty() || !body.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs = body.parse::<u32>().ok()?;
    (secs <= MAX_BLANK_TIMEOUT_SECS).then_some(secs)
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
    buf: [u8; 8192],
    len: usize,
    sent: usize,
    overflowed: bool,
}

impl AsciiBuf {
    const fn new() -> Self {
        Self {
            buf: [0u8; 8192],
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

    #[test]
    fn tcp_9480_and_local_exec_serve_codec_and_hda_dump_queries() {
        use crate::hda::{
            classify_hda_pci_role, HdaCodecEntry, HdaDacNode, HdaMuxPathKind, HdaPciCandidate,
            HdaPciScanReport, HdaPinRoute, HdaTopologyReport, HDA_FMT_48K_16BIT_STEREO,
            HDA_PIN_CTL_OUT_HP,
        };
        use rnet_efi::acpi::PciBdf;

        let mut router = DualFabricRouter::new(make_workstation_test_cfg()).unwrap();
        let mut dsp = crate::dsp_engine::BareMetalDspEngine::new_boot_demo();
        let timing = AudioTiming::default();
        let heap = ArenaStats::default();

        // Before attaching topology, `CODEC` still succeeds cleanly with `status=unattached`.
        let mut unattached = alloc::string::String::new();
        router.exec_command_line(
            "CODEC",
            &mut dsp,
            None,
            timing,
            heap,
            1_000,
            &mut unattached,
        );
        assert!(unattached.contains("OK CODEC status=unattached"));

        let mut pci = HdaPciScanReport::empty();
        let bdf_hdmi = PciBdf::new(0, 1, 0, 1);
        let bdf_pch = PciBdf::new(0, 0, 31, 3);
        let r_hdmi = classify_hda_pci_role(0x10de, 0x10f0, 0x04, 0x03).unwrap();
        let r_pch = classify_hda_pci_role(0x8086, 0x9d71, 0x04, 0x03).unwrap();
        pci.record_candidate(HdaPciCandidate {
            bdf: bdf_hdmi,
            vendor_id: 0x10de,
            device_id: 0x10f0,
            base_class: 0x04,
            sub_class: 0x03,
            bar0_phys: 0xf608_0000,
            role: r_hdmi,
            priority: r_hdmi.priority(),
            selected: false,
        });
        pci.record_candidate(HdaPciCandidate {
            bdf: bdf_pch,
            vendor_id: 0x8086,
            device_id: 0x9d71,
            base_class: 0x04,
            sub_class: 0x03,
            bar0_phys: 0xdf24_0000,
            role: r_pch,
            priority: r_pch.priority(),
            selected: true,
        });

        let mut topo = HdaTopologyReport::empty();
        topo.pci = pci;
        topo.statests_mask = 0x0001;
        topo.active_cad = 0;
        topo.active_afg_nid = 0x01;
        topo.active_vendor_device_id = 0x14f1_5115;
        topo.active_subsystem_id = 0x17aa_5053;
        topo.dac_total = 1;
        topo.pin_total = 1;
        topo.codecs[0] = HdaCodecEntry {
            cad: 0,
            vendor_device_id: 0x14f1_5115,
            revision_id: 0x0010_0100,
            subsystem_id: 0x17aa_5053,
            afg_nid: 0x01,
            is_hdmi: false,
            selected: true,
        };
        topo.codec_count = 1;
        topo.dacs[0] = HdaDacNode {
            nid: 0x10,
            digital: false,
            stream_tag: 1,
            format: HDA_FMT_48K_16BIT_STEREO,
            out_amp_0db_step: Some(0x4a),
        };
        topo.dac_len = 1;
        topo.pins[0] = HdaPinRoute {
            nid: 0x16,
            def_cfg: 0x0221_4020,
            pin_cap: 0x0001_001c,
            pin_ctl: HDA_PIN_CTL_OUT_HP,
            eapd_byte: HDA_EAPD_ENABLE,
            out_amp_muted: false,
            overridden: false,
            selected_idx: Some(0),
            selected_nid: Some(0x10),
            path_kind: HdaMuxPathKind::DirectAnalogDac,
            conn_len: 2,
            conn: [0x10, 0x11, 0, 0, 0, 0, 0, 0],
        };
        topo.pin_len = 1;
        router.set_hda_topology(topo);

        let mut full = alloc::string::String::new();
        router.exec_command_line("HDA_DUMP", &mut dsp, None, timing, heap, 2_000, &mut full);
        assert!(full.contains(
            "HDA_PCI idx=0 bdf=0000:01:00.1 id=10de:10f0 cls=0403 role=gpu_hdmi prio=10"
        ));
        assert!(full.contains(
            "HDA_PCI idx=1 bdf=0000:00:1f.3 id=8086:9d71 cls=0403 role=analog_pch prio=40"
        ));
        assert!(full.contains("HDA_CODEC cad=0 id=14f1:5115 vendor=conexant"));
        assert!(full.contains("HDA_PIN nid=0x16 dev=hp_out port=jack def=0x02214020 ctl=0xc0 eapd=0x02 mux=0->0x10(direct_dac) conn=[0x10,0x11]"));
        assert!(full.contains("OK HDA_DUMP pci=2/2 statests=0x0001 cad=0 id=14f1:5115 vendor=conexant afg=0x01 dacs=1 nodes=0 pins=1"));

        // Exercise `CODEC PINS` and `CODEC SAVE` error guard over simulated TCP :9480 wire stack!
        let mut ctrl_host = Stack::new(Config::new(Ipv4Addr::new(192, 168, 77, 1)), [0x11; 16]);
        let mut synth_host = Stack::new(Config::new(Ipv4Addr::new(192, 168, 78, 1)), [0x22; 16]);
        let tcp_id = ctrl_host
            .tcp_connect(
                Instant(3_000),
                SocketAddrV4::new(Ipv4Addr::new(192, 168, 77, 2), DEFAULT_CONTROL_TCP_PORT),
            )
            .unwrap();
        let pump_wire = |t: u64,
                         router: &mut DualFabricRouter,
                         dsp: &mut crate::dsp_engine::BareMetalDspEngine,
                         ctrl_host: &mut Stack,
                         synth_host: &mut Stack| {
            let mut c2r = alloc::vec::Vec::new();
            ctrl_host.poll(Instant(t), |pkt| c2r.push(pkt.to_vec()));
            for p in &c2r {
                router.receive_ipv4(FabricId::ControlPort0, t, p);
            }
            let mut r2c = alloc::vec::Vec::new();
            let mut r2s = alloc::vec::Vec::new();
            router.step(
                dsp,
                None,
                0,
                timing,
                heap,
                t,
                |pkt| r2c.push(pkt.to_vec()),
                |pkt| r2s.push(pkt.to_vec()),
            );
            for p in &r2c {
                ctrl_host.receive(Instant(t), p);
            }
            for p in &r2s {
                synth_host.receive(Instant(t), p);
            }
        };
        for step in 0..6u64 {
            pump_wire(
                3_100 + step * 100,
                &mut router,
                &mut dsp,
                &mut ctrl_host,
                &mut synth_host,
            );
        }
        ctrl_host
            .tcp_send(
                tcp_id,
                b"CODEC PINS
CODEC SAVE
",
            )
            .unwrap();
        for step in 0..6u64 {
            pump_wire(
                4_000 + step * 100,
                &mut router,
                &mut dsp,
                &mut ctrl_host,
                &mut synth_host,
            );
        }
        let mut rx = [0u8; 1024];
        let n = ctrl_host.tcp_recv(tcp_id, &mut rx).unwrap();
        let wire_reply = core::str::from_utf8(&rx[..n]).unwrap();
        assert!(wire_reply.contains("HDA_PIN nid=0x16 dev=hp_out"));
        assert!(!wire_reply.contains("HDA_PCI "));
        assert!(wire_reply.contains("OK CODEC pci=2/2"));
        assert!(wire_reply.contains("ERR CODEC save_requires_local_gop_shell"));

        // Exercise live `HDA_PIN_MUX` override over TCP :9480 + `.CFG` snapshot round-trip!
        ctrl_host
            .tcp_send(
                tcp_id,
                b"HDA_PIN_MUX 0x7e MUX 0\nHDA_PIN_MUX 0x16 MUX 9 FORCE\nHDA_PIN_MUX 0x16 MUX 9
HDA_PIN_MUX 0x16 MUX 1 CTL OUT EAPD BTL
CODEC PINS
",
            )
            .unwrap();
        for step in 0..6u64 {
            pump_wire(
                5_000 + step * 100,
                &mut router,
                &mut dsp,
                &mut ctrl_host,
                &mut synth_host,
            );
        }
        let n2 = ctrl_host.tcp_recv(tcp_id, &mut rx).unwrap();
        let mux_reply = core::str::from_utf8(&rx[..n2]).unwrap();
        assert!(mux_reply.contains("ERR HDA_PIN_MUX pin_not_found"));
        assert!(mux_reply.contains("ERR HDA_PIN_MUX force_requires_local_console"));
        assert!(mux_reply.contains("ERR HDA_PIN_MUX mux_index_exceeds_conn_len_use_force"));
        assert!(mux_reply.contains(
            "OK HDA_PIN_MUX nid=0x16 ctl=0x40 eapd=0x03 amp=unmuted mux=1->0x11(override) queued=1"
        ));
        assert!(mux_reply.contains("HDA_PIN nid=0x16 dev=hp_out port=jack def=0x02214020 ctl=0x40 eapd=0x03 mux=1->0x11(override) conn=[0x10,0x11]"));

        // Verify pending FIFO pops exact hardware override and `format_current_config` persists `HDA_PIN_MUX`!
        let popped = router.pop_pending_hda_override().unwrap();
        assert_eq!(popped.nid, 0x16);
        assert_eq!(popped.mux_idx, Some(1));
        assert_eq!(popped.pin_ctl, Some(0x40));
        assert_eq!(popped.eapd_byte, Some(0x03));
        assert!(router.pop_pending_hda_override().is_none());

        let mut saved_cfg = alloc::string::String::new();
        router.format_current_config(&dsp, &mut saved_cfg);
        assert!(
            saved_cfg.contains("HDA_PIN_MUX 0x16 MUX 1 CTL 0x40 EAPD 0x03 AMP UNMUTE"),
            "missing HDA_PIN_MUX in saved config: {saved_cfg}"
        );

        // Configure `BLANK TIMEOUT 45s` + `BLANK STATUS` over TCP :9480 and verify `.CFG` persistence!
        ctrl_host
            .tcp_send(
                tcp_id,
                b"BLANK TIMEOUT 90000
BLANK TIMEOUT 45s
BLANK STATUS
",
            )
            .unwrap();
        for step in 0..6u64 {
            pump_wire(
                6_000 + step * 100,
                &mut router,
                &mut dsp,
                &mut ctrl_host,
                &mut synth_host,
            );
        }
        let n3 = ctrl_host.tcp_recv(tcp_id, &mut rx).unwrap();
        let blk_reply = core::str::from_utf8(&rx[..n3]).unwrap();
        assert!(blk_reply.contains("ERR BLANK range_timeout_0_to_86400_or_off"));
        assert!(blk_reply.contains("OK BLANK TIMEOUT timeout_s=45 blanked=false"));
        assert!(blk_reply.contains("OK BLANK blanked=false timeout_s=45 idle_s=0"));
        assert_eq!(router.blank_timeout_secs(), 45);

        let mut saved_with_blank = alloc::string::String::new();
        router.format_current_config(&dsp, &mut saved_with_blank);
        assert!(saved_with_blank.contains("BLANK TIMEOUT 45"));
    }

    #[test]
    fn net_cfg_reconfigures_dual_and_single_nic_stage_subnets_and_peers_live() {
        let mut router = DualFabricRouter::new(make_workstation_test_cfg()).unwrap();
        let mut dsp = crate::dsp_engine::BareMetalDspEngine::new_boot_demo();
        let timing = AudioTiming::default();
        let heap = ArenaStats::default();

        // 1. Validation rejections: public IP, off-subnet peer without GW, bad gateway, duplicate NIC IPs.
        let mut err_out = alloc::string::String::new();
        router.exec_command_line(
            "NET_CFG ctrl0 IP 8.8.8.8/24",
            &mut dsp,
            None,
            timing,
            heap,
            1_000,
            &mut err_out,
        );
        assert!(
            err_out.contains("ERR NET_CFG ip_must_be_private_lan_or_link_local_unicast"),
            "{err_out}"
        );

        err_out.clear();
        router.exec_command_line(
            "NET_CFG ctrl0 IP 10.42.0.2/24 PEER 10.99.0.10:9488",
            &mut dsp,
            None,
            timing,
            heap,
            1_000,
            &mut err_out,
        );
        assert!(
            err_out.contains("ERR NET_CFG off_subnet_peer_requires_gw"),
            "{err_out}"
        );

        err_out.clear();
        router.exec_command_line(
            "NET_CFG ctrl0 IP 10.42.0.2/24 GW 10.99.0.1 PEER 10.42.0.10:9488",
            &mut dsp,
            None,
            timing,
            heap,
            1_000,
            &mut err_out,
        );
        assert!(
            err_out.contains("ERR NET_CFG gateway_not_on_local_subnet"),
            "{err_out}"
        );

        // 2. `/AUTORUN.CFG`-style stage reconfiguration onto `10.42.0.2/24` (with GW `10.42.0.1` + off-subnet FOH peer `10.99.0.10:9488`)
        //    and `synth1` onto `172.20.10.2/24` -> `172.20.10.50:9489`!
        let mut ok_out = alloc::string::String::new();
        router.exec_command_line(
            "NET_CFG ctrl0 IP 10.42.0.2/24 GW 10.42.0.1 PEER 10.99.0.10:9488",
            &mut dsp,
            None,
            timing,
            heap,
            2_000,
            &mut ok_out,
        );
        router.exec_command_line(
            "NET_CFG synth1 IP 172.20.10.2/24 PEER 172.20.10.50:9489",
            &mut dsp,
            None,
            timing,
            heap,
            2_000,
            &mut ok_out,
        );
        router.exec_command_line(
            "ROUTE SET ctrl0 10.99.0.10:9488 2 synth1 172.20.10.50:9489 102 id",
            &mut dsp,
            None,
            timing,
            heap,
            2_000,
            &mut ok_out,
        );
        assert!(!ok_out.contains("ERR "), "unexpected error: {ok_out}");

        let (c_l2, s_l2) = router.take_pending_l2_reconfig().unwrap();
        assert_eq!(c_l2.local_ip, Ipv4Addr::new(10, 42, 0, 2));
        assert_eq!(c_l2.gateway, Some(Ipv4Addr::new(10, 42, 0, 1)));
        assert_eq!(c_l2.peer, "10.99.0.10:9488".parse().unwrap());
        let s_l2 = s_l2.unwrap();
        assert_eq!(s_l2.local_ip, Ipv4Addr::new(172, 20, 10, 2));
        assert_eq!(s_l2.peer, "172.20.10.50:9489".parse().unwrap());
        assert!(router.take_pending_l2_reconfig().is_none());

        // 3. Exchange live UDP BBL1 + cross-fabric relay + TCP :9480 remote re-IP over the new stage addresses!
        let mut foh_host = Stack::new(Config::new(Ipv4Addr::new(10, 99, 0, 10)), [0x31; 16]);
        let mut stage_synth = Stack::new(Config::new(Ipv4Addr::new(172, 20, 10, 50)), [0x32; 16]);
        foh_host.udp_bind(DEFAULT_RELAY_PORT).unwrap();
        stage_synth.udp_bind(DEFAULT_BYTEBUS_PORT).unwrap();

        let bbl_in = Frame {
            word: Some(0x7e),
            stream: 3,
            session: 55,
            seq: 1,
            publications: 1,
            micros: 10_000,
        }
        .try_encode()
        .unwrap();
        stage_synth
            .udp_send(
                DEFAULT_BYTEBUS_PORT,
                SocketAddrV4::new(Ipv4Addr::new(172, 20, 10, 2), DEFAULT_BYTEBUS_PORT),
                &bbl_in,
            )
            .unwrap();

        let pump = |t: u64,
                    router: &mut DualFabricRouter,
                    dsp: &mut crate::dsp_engine::BareMetalDspEngine,
                    foh: &mut Stack,
                    syn: &mut Stack| {
            let mut c2r = alloc::vec::Vec::new();
            let mut s2r = alloc::vec::Vec::new();
            foh.poll(Instant(t), |p| c2r.push(p.to_vec()));
            syn.poll(Instant(t), |p| s2r.push(p.to_vec()));
            for p in &c2r {
                router.receive_ipv4(FabricId::ControlPort0, t, p);
            }
            for p in &s2r {
                router.receive_ipv4(FabricId::SynthPort1, t, p);
            }
            let mut r2c = alloc::vec::Vec::new();
            let mut r2s = alloc::vec::Vec::new();
            router.step(
                dsp,
                Some(0x42),
                7,
                timing,
                heap,
                t,
                |p| r2c.push(p.to_vec()),
                |p| r2s.push(p.to_vec()),
            );
            for p in &r2c {
                foh.receive(Instant(t), p);
            }
            for p in &r2s {
                syn.receive(Instant(t), p);
            }
        };

        pump(
            50_000,
            &mut router,
            &mut dsp,
            &mut foh_host,
            &mut stage_synth,
        );
        assert_eq!(router.synthesis_remote_word(50_000), Some(0x7e));
        let (hb_src, hb_pay) = stage_synth.udp_recv(DEFAULT_BYTEBUS_PORT).unwrap();
        assert_eq!(
            hb_src,
            SocketAddrV4::new(Ipv4Addr::new(172, 20, 10, 2), DEFAULT_BYTEBUS_PORT)
        );
        assert_eq!(Frame::decode(&hb_pay).unwrap().word, Some(0x42));

        // 4. Re-IP `ctrl0` remotely over TCP :9480 (`10.42.0.2` -> `10.88.0.2/24`) and verify client STILL receives `OK NET_CFG` before cutover!
        let tcp_id = foh_host
            .tcp_connect(
                Instant(60_000),
                SocketAddrV4::new(Ipv4Addr::new(10, 42, 0, 2), DEFAULT_CONTROL_TCP_PORT),
            )
            .unwrap();
        for step in 0..4u64 {
            pump(
                60_100 + step * 100,
                &mut router,
                &mut dsp,
                &mut foh_host,
                &mut stage_synth,
            );
        }
        foh_host
            .tcp_send(
                tcp_id,
                b"NET_CFG ctrl0 10.88.0.2/24 PEER 10.88.0.1:9488
",
            )
            .unwrap();
        for step in 0..4u64 {
            pump(
                61_000 + step * 100,
                &mut router,
                &mut dsp,
                &mut foh_host,
                &mut stage_synth,
            );
        }
        let mut rx = [0u8; 512];
        let n = foh_host.tcp_recv(tcp_id, &mut rx).unwrap();
        let ack_text = core::str::from_utf8(&rx[..n]).unwrap();
        assert!(
            ack_text.contains("OK NET_CFG ports=2 ctrl0=10.88.0.2/24->10.88.0.1:9488"),
            "{ack_text}"
        );
        // The first response is still waiting on the client's delayed ACK.
        assert!(router.has_active_tcp());
        assert!(router.take_pending_l2_reconfig().is_none());
        for step in 0..120u64 {
            pump(
                62_000 + step * 1_000,
                &mut router,
                &mut dsp,
                &mut foh_host,
                &mut stage_synth,
            );
            if !router.has_active_tcp() {
                break;
            }
        }
        assert!(!router.has_active_tcp());
        let (cutover_ctrl, _) = router.take_pending_l2_reconfig().unwrap();
        assert_eq!(cutover_ctrl.local_ip, Ipv4Addr::new(10, 88, 0, 2));
        assert_eq!(
            cutover_ctrl.gateway, None,
            "stale 10.42.0.1 gateway must auto-clear on subnet move"
        );

        // 5. Connect from a new host on `10.88.0.1` to `10.88.0.2:9480`!
        let mut new_foh = Stack::new(Config::new(Ipv4Addr::new(10, 88, 0, 1)), [0x33; 16]);
        let tcp2 = new_foh
            .tcp_connect(
                Instant(200_000),
                SocketAddrV4::new(Ipv4Addr::new(10, 88, 0, 2), DEFAULT_CONTROL_TCP_PORT),
            )
            .unwrap();
        for step in 0..4u64 {
            pump(
                200_100 + step * 100,
                &mut router,
                &mut dsp,
                &mut new_foh,
                &mut stage_synth,
            );
        }
        new_foh
            .tcp_send(
                tcp2,
                b"NET_CFG STATUS
",
            )
            .unwrap();
        for step in 0..4u64 {
            pump(
                201_000 + step * 100,
                &mut router,
                &mut dsp,
                &mut new_foh,
                &mut stage_synth,
            );
        }
        let n2 = new_foh.tcp_recv(tcp2, &mut rx).unwrap();
        let st2 = core::str::from_utf8(&rx[..n2]).unwrap();
        assert!(st2.contains("NET port=ctrl0 ip=10.88.0.2/24"));
    }
}
