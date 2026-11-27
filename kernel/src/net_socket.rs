use alloc::vec::Vec;
use spin::Mutex;
use crate::net::{
    send_udp_packet, send_tcp_syn_seq, send_tcp_ack, send_tcp_data,
    Ipv4Addr, parse_ipv4_payload, parse_tcp_header, tcp_flags,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketType {
    Udp,
    Tcp,
    Raw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketState {
    Closed,
    Listening,
    SynSent,
    SynReceived,
    Connected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketAddr {
    pub ip: Ipv4Addr,
    pub port: u16,
}

/// A user-facing socket bound to a file descriptor. Carries enough state to run
/// a minimal Linux-1.0-style TCP client: a fixed ISN, the peer's sequence
/// number we acknowledge, and an RX queue of raw datagrams/payloads.
pub struct Socket {
    pub fd: usize,
    pub sock_type: SocketType,
    pub state: SocketState,
    pub local_port: u16,
    pub remote_addr: Option<SocketAddr>,
    pub rx_buffer: Vec<Vec<u8>>,
    /// Our next send sequence number.
    pub tcp_seq: u32,
    /// The sequence number we send as ACK (next expected byte from peer).
    pub tcp_ack: u32,
}

pub const SOCKET_FD_BASE: usize = 1024;

pub struct SocketTable {
    sockets: [Option<Socket>; 64],
    next_fd: usize,
    next_port: u16,
}

impl SocketTable {
    pub const fn new() -> Self {
        const INIT: Option<Socket> = None;
        SocketTable {
            sockets: [INIT; 64],
            next_fd: SOCKET_FD_BASE,
            next_port: 49152,
        }
    }

    pub fn allocate_port(&mut self) -> u16 {
        let port = self.next_port;
        self.next_port = if self.next_port == 65535 { 49152 } else { self.next_port + 1 };
        port
    }
}

pub static SOCKET_TABLE: Mutex<SocketTable> = Mutex::new(SocketTable::new());

/// Locate a socket slot by fd in an already-locked `SocketTable`.
fn find_slot_locked(table: &SocketTable, fd: usize) -> Option<usize> {
    for i in 0..64 {
        if let Some(sock) = &table.sockets[i] {
            if sock.fd == fd {
                return Some(i);
            }
        }
    }
    None
}

/// Locate a socket slot by fd. Returns its index, if any.
#[allow(dead_code)]
fn find_slot(fd: usize) -> Option<usize> {
    let table = SOCKET_TABLE.lock();
    find_slot_locked(&table, fd)
}

/// Create a new socket and return its fd (or 0 on failure / MAX on table full).
pub fn socket(sock_type: SocketType) -> Option<usize> {
    let mut table = SOCKET_TABLE.lock();
    for i in 0..64 {
        if table.sockets[i].is_none() {
            let fd = table.next_fd;
            table.next_fd += 1;
            table.sockets[i] = Some(Socket {
                fd,
                sock_type,
                state: SocketState::Closed,
                local_port: 0,
                remote_addr: None,
                rx_buffer: Vec::new(),
                tcp_seq: 0,
                tcp_ack: 0,
            });
            return Some(fd);
        }
    }
    None
}

pub fn bind(fd: usize, port: u16) -> bool {
    let mut table = SOCKET_TABLE.lock();

    for i in 0..64 {
        if let Some(sock) = &table.sockets[i] {
            if sock.local_port == port && port != 0 {
                return false;
            }
        }
    }

    let mut target_idx = None;
    for i in 0..64 {
        if let Some(sock) = &table.sockets[i] {
            if sock.fd == fd {
                target_idx = Some(i);
                break;
            }
        }
    }

    if let Some(i) = target_idx {
        let port_to_use = if port == 0 { table.allocate_port() } else { port };
        if let Some(sock) = &mut table.sockets[i] {
            sock.local_port = port_to_use;
            return true;
        }
    }
    false
}

pub fn listen(fd: usize) -> bool {
    let mut table = SOCKET_TABLE.lock();
    for i in 0..64 {
        if let Some(sock) = &mut table.sockets[i] {
            if sock.fd == fd {
                if sock.sock_type == SocketType::Tcp {
                    sock.state = SocketState::Listening;
                    return true;
                }
                return false;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// TCP 3-way handshake
// ---------------------------------------------------------------------------

/// An arbitrary but per-connection unique initial sequence number.
fn initial_seq(last_fd: usize) -> u32 {
    0x1000_0000u32.wrapping_add((last_fd as u32) * 1000) + 1234
}

/// Drain a bounded number of frames, routing each to ARP or the IP/TCP path.
/// Used by the blocking handshake to collect the peer's SYN-ACK.
fn pump_rx(max_frames: usize) {
    for _ in 0..max_frames {
        let Some(packet) = crate::rtl8139::poll_rx() else {
            break;
        };
        crate::net::handle_incoming_frame(&packet);
    }
}

/// Open a TCP connection by performing a full 3-way handshake:
///   CLOSED --SYN--> SYN_SENT --SYN-ACK--> ESTABLISHED (send ACK)
/// Returns true on success, false on failure/timeout. Blocking but bounded.
fn tcp_handshake(fd: usize) -> bool {
    let (local_port, remote, iscn) = {
        let table = SOCKET_TABLE.lock();
        match find_slot_locked(&table, fd).and_then(|i| table.sockets[i].as_ref()) {
            Some(s) => (s.local_port, s.remote_addr.unwrap_or(SocketAddr { ip: [0; 4], port: 0 }), s.tcp_seq),
            None => return false,
        }
    };
    if remote.port == 0 {
        return false;
    }

    // Kick off the handshake: mark SYN_SENT and send our SYN.
    {
        let mut table = SOCKET_TABLE.lock();
        if let Some(i) = find_slot_locked(&table, fd) {
            if let Some(sock) = &mut table.sockets[i] {
                sock.state = SocketState::SynSent;
                sock.tcp_seq = iscn;
            }
        }
    }
    send_tcp_syn_seq(local_port, remote, iscn);

    // Wait for SYN-ACK (bounded polling).
    let deadline = 4_000_000usize;
    let mut waited = 0usize;
    loop {
        pump_rx(32);
        let established = {
            let table = SOCKET_TABLE.lock();
            match find_slot_locked(&table, fd).and_then(|i| table.sockets[i].as_ref()) {
                Some(s) => s.state == SocketState::Connected,
                None => return false,
            }
        };
        if established {
            return true;
        }
        waited += 32;
        if waited > deadline {
            return false;
        }
    }
}

// ---------------------------------------------------------------------------
// Syscall-facing API (fd based)
// ---------------------------------------------------------------------------

/// SYS_SOCKET(10): socket(domain) -> fd. `domain` is AF_INET==2. The socket
/// kind is chosen by an extended arg (arg2): 1=TCP, 2=UDP, 3=Raw.
pub fn sys_socket(domain: u64, kind: u64) -> u64 {
    crate::serial_println!("[SOCKET] sys_socket(domain={}, kind={})", domain, kind);
    if domain != 2 && domain != 0 {
        // AF_INET only (allow 0 as "don't care" for simplicity).
        crate::serial_println!("[SOCKET] Unsupported address family: {}", domain);
        return spark_abi::errno::EINVAL_RET;
    }
    let st = match kind {
        1 => SocketType::Tcp,
        2 => SocketType::Udp,
        _ => SocketType::Raw,
    };
    match socket(st) {
        Some(fd) => {
            // Asama 2 (B2 provision): başarılı socket fd için capability kaydı;
            // yoksa SYS_SEND/RECV/CONNECT gating (IO=8) EACCES döner.
            let cap = match crate::cap::create_object(crate::cap::ObjectKind::Fd) {
                Ok(c) => c,
                Err(e) => {
                    let _ = close_socket_fd(fd);
                    return e.to_errno_ret();
                }
            };
            if let Err(e) = crate::syscall_cap::add_fd_to_current(
                fd as u32,
                cap,
                crate::cap::Rights(11), // READ|WRITE|IO
            ) {
                let _ = crate::cap::close(cap);
                let _ = close_socket_fd(fd);
                return e.to_errno_ret();
            }
            // add_fd_to_current grants a child handle into the process cap_table;
            // close the intermediate root handle so its slot is not leaked.
            let _ = crate::cap::close(cap);
            fd as u64
        }
        None => spark_abi::errno::ENOMEM_RET,
    }
}

/// SYS_CONNECT(11): connect(fd, ip_packed, port). `ip_packed` packs the 4
/// IPv4 octets big-endian into a u32: a.b.c.d -> 0xAAAA.bbbb.cccc.dddd.
pub fn sys_connect(fd: u64, ip_packed: u64, port: u64) -> u64 {
    let addr = SocketAddr {
        ip: [
            ((ip_packed >> 24) & 0xFF) as u8,
            ((ip_packed >> 16) & 0xFF) as u8,
            ((ip_packed >> 8) & 0xFF) as u8,
            (ip_packed & 0xFF) as u8,
        ],
        port: port as u16,
    };
    crate::serial_println!(
        "[SOCKET] sys_connect(fd={}, {}.{}.{}.{}:{})",
        fd,
        addr.ip[0],
        addr.ip[1],
        addr.ip[2],
        addr.ip[3],
        addr.port
    );

    let is_tcp = {
        let table = SOCKET_TABLE.lock();
        match find_slot_locked(&table, fd as usize).and_then(|i| table.sockets[i].as_ref()) {
            Some(s) => s.sock_type == SocketType::Tcp,
            None => return spark_abi::errno::EBADF_RET,
        }
    };

    // Set local port + remote address + handshake seq before sending.
    let local_port = {
        let mut table = SOCKET_TABLE.lock();
        let need_port = match find_slot_locked(&table, fd as usize).and_then(|i| table.sockets[i].as_ref()) {
            Some(s) => s.local_port == 0,
            None => return spark_abi::errno::EBADF_RET,
        };
        // Allocate a port before taking a mutable borrow of the slot.
        let lp = if need_port {
            table.allocate_port()
        } else {
            match find_slot_locked(&table, fd as usize).and_then(|i| table.sockets[i].as_ref()) {
                Some(s) => s.local_port,
                None => return spark_abi::errno::EBADF_RET,
            }
        };
        if let Some(i) = find_slot_locked(&table, fd as usize) {
            let sock = table.sockets[i].as_mut().unwrap();
            sock.local_port = lp;
            sock.remote_addr = Some(addr);
            sock.tcp_seq = initial_seq(lp as usize);
            sock.tcp_ack = 0;
            if !is_tcp {
                sock.state = SocketState::Connected;
            }
        }
        lp
    };

    if is_tcp {
        if !tcp_handshake(fd as usize) {
            crate::serial_println!("[SOCKET] TCP handshake failed (fd {})", fd);
            return spark_abi::errno::EIO_RET;
        }
    } else {
        send_udp_packet(local_port, addr, &[]);
    }
    0
}

/// Maximum payload size accepted per `sys_send` syscall (64 KiB).
const MAX_SOCKET_SEND_LEN: usize = 64 * 1024;

/// SYS_SEND(12): send(fd, buf, len) -> bytes sent (UDP: len, TCP: sent count).
pub fn sys_send(fd: u64, buf_ptr: u64, len: u64) -> u64 {
    let data = match crate::sec_mem::copy_from_user_vec(buf_ptr, len as usize, MAX_SOCKET_SEND_LEN) {
        Ok(d) => d,
        Err(_) => {
            crate::serial_println!("[SOCKET] send EFAULT");
            return spark_abi::errno::EFAULT_RET;
        }
    };

    let (sock_type, local_port, remote, tcp_seq, tcp_ack, established) = {
        let table = SOCKET_TABLE.lock();
        match find_slot_locked(&table, fd as usize).and_then(|i| table.sockets[i].as_ref()) {
            Some(s) => (
                s.sock_type,
                s.local_port,
                s.remote_addr,
                s.tcp_seq,
                s.tcp_ack,
                s.state == SocketState::Connected,
            ),
            None => return spark_abi::errno::EBADF_RET,
        }
    };

    let Some(addr) = remote else {
        crate::serial_println!("[SOCKET] send: not connected (fd {})", fd);
        return spark_abi::errno::EINVAL_RET;
    };

    match sock_type {
        SocketType::Udp => {
            send_udp_packet(local_port, addr, &data);
            crate::serial_println!("[SOCKET] UDP sent {} bytes (fd {})", data.len(), fd);
            data.len() as u64
        }
        SocketType::Tcp => {
            if !established {
                crate::serial_println!("[SOCKET] send: TCP not established (fd {})", fd);
                return spark_abi::errno::EINVAL_RET;
            }
            send_tcp_data(local_port, addr, tcp_seq, tcp_ack, &data);
            // Advance our send sequence by the number of payload bytes.
            let n = data.len() as u32;
            let mut table = SOCKET_TABLE.lock();
            if let Some(i) = find_slot_locked(&table, fd as usize) {
                if let Some(sock) = &mut table.sockets[i] {
                    sock.tcp_seq = sock.tcp_seq.wrapping_add(n);
                }
            }
            crate::serial_println!("[SOCKET] TCP sent {} bytes (fd {})", data.len(), fd);
            data.len() as u64
        }
        SocketType::Raw => data.len() as u64,
    }
}

/// SYS_RECV(13): recv(fd, buf, len) -> bytes copied into buf, 0 if EAGAIN.
pub fn sys_recv(fd: u64, buf_ptr: u64, len: u64) -> u64 {
    let popped = {
        let mut table = SOCKET_TABLE.lock();
        let Some(i) = find_slot_locked(&table, fd as usize) else {
            return spark_abi::errno::EBADF_RET;
        };
        if let Some(sock) = &mut table.sockets[i] {
            if !sock.rx_buffer.is_empty() {
                let n = core::cmp::min(sock.rx_buffer[0].len(), len as usize);
                if crate::sec_mem::check_user_write_range(buf_ptr, n).is_err() {
                    return spark_abi::errno::EFAULT_RET;
                }
                Some((sock.rx_buffer.remove(0), n))
            } else {
                None
            }
        } else {
            return spark_abi::errno::EBADF_RET;
        }
    };
    if let Some((data, n)) = popped {
        if crate::sec_mem::copy_to_user(buf_ptr, &data[..n]).is_err() {
            return spark_abi::errno::EFAULT_RET;
        }
        crate::serial_println!("[SOCKET] recv {} bytes (fd {})", n, fd);
        return n as u64;
    }
    0 // EAGAIN semantics: no data available
}

// ---------------------------------------------------------------------------
// Existing non-syscall API (kept for shell / internal callers)
// ---------------------------------------------------------------------------

pub fn connect(fd: usize, addr: SocketAddr) -> bool {
    // Mirror sys_connect but return a bool for legacy callers. Pack the IP
    // octets big-endian into a u32 for the fd-based ABI.
    let ip_packed = ((addr.ip[0] as u64) << 24)
        | ((addr.ip[1] as u64) << 16)
        | ((addr.ip[2] as u64) << 8)
        | (addr.ip[3] as u64);
    let ret = sys_connect(fd as u64, ip_packed, addr.port as u64);
    ret == 0
}

pub fn send(fd: usize, data: &[u8]) -> bool {
    let table = SOCKET_TABLE.lock();
    let mut sock_info = None;

    for i in 0..64 {
        if let Some(sock) = &table.sockets[i] {
            if sock.fd == fd {
                sock_info = Some((sock.sock_type, sock.local_port, sock.remote_addr));
                break;
            }
        }
    }
    drop(table);

    if let Some((sock_type, local_port, remote_addr)) = sock_info {
        if let Some(addr) = remote_addr {
            match sock_type {
                SocketType::Udp => {
                    send_udp_packet(local_port, addr, data);
                    return true;
                }
                SocketType::Tcp => {
                    // Send on an established connection using current seq/ack.
                    let (seq, ack) = {
                        let t = SOCKET_TABLE.lock();
                        match find_slot_locked(&t, fd).and_then(|i| t.sockets[i].as_ref()) {
                            Some(s) => (s.tcp_seq, s.tcp_ack),
                            None => return false,
                        }
                    };
                    send_tcp_data(local_port, addr, seq, ack, data);
                    return true;
                }
                SocketType::Raw => {
                    return true;
                }
            }
        }
    }
    false
}

pub fn recv(fd: usize) -> Option<Vec<u8>> {
    let mut table = SOCKET_TABLE.lock();
    for i in 0..64 {
        if let Some(sock) = &mut table.sockets[i] {
            if sock.fd == fd {
                if !sock.rx_buffer.is_empty() {
                    return Some(sock.rx_buffer.remove(0));
                }
            }
        }
    }
    None
}

/// Remove a socket from `SOCKET_TABLE` by fd, freeing its state and RX buffers.
/// Returns `true` if a socket with `fd` was present and removed, `false` otherwise.
pub fn close_socket_fd(fd: usize) -> bool {
    let mut table = SOCKET_TABLE.lock();
    for i in 0..64 {
        if let Some(sock) = &table.sockets[i] {
            if sock.fd == fd {
                table.sockets[i] = None;
                return true;
            }
        }
    }
    false
}

pub fn close(fd: usize) {
    let _ = close_socket_fd(fd);
}

pub fn deliver_packet_to_socket(sock_type: SocketType, dest_port: u16, data: &[u8]) {
    let mut table = SOCKET_TABLE.lock();
    for i in 0..64 {
        if let Some(sock) = &mut table.sockets[i] {
            if sock.sock_type == sock_type && sock.local_port == dest_port {
                if sock.rx_buffer.len() < 16 { // Max 16 packets per socket
                    sock.rx_buffer.push(data.to_vec());
                }
                return;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Inbound packet routing (Ethernet frame -> IP -> UDP/TCP)
// ---------------------------------------------------------------------------

/// Route a full incoming Ethernet frame carrying IPv4 across to the matching
/// socket. Handles UDP datagrams and TCP data/control segments (including
/// completing the handshake by sending the final ACK).
pub fn handle_incoming_packet(packet: &[u8]) {
    let Some((src_ip, _dst_ip, proto, payload_start)) = parse_ipv4_payload(packet) else {
        return;
    };

    match proto {
        6 => handle_incoming_tcp(packet, src_ip, payload_start),
        17 => handle_incoming_udp(packet, payload_start),
        _ => {}
    }
}

pub fn handle_incoming_udp(packet: &[u8], udp_start: usize) {
    let Some(payload_start) = udp_start.checked_add(8) else {
        return;
    };
    if packet.len() < payload_start {
        return;
    }
    let src_port = ((packet[udp_start] as u16) << 8) | packet[udp_start + 1] as u16;
    let dest_port = ((packet[udp_start + 2] as u16) << 8) | packet[udp_start + 3] as u16;
    let length = ((packet[udp_start + 4] as u16) << 8) | packet[udp_start + 5] as u16;
    if length < 8 {
        return;
    }
    let Some(udp_end) = udp_start.checked_add(length as usize) else {
        return;
    };
    if packet.len() < udp_end {
        return;
    }
    let payload = &packet[payload_start..udp_end];
    let _ = src_port;
    deliver_packet_to_socket(SocketType::Udp, dest_port, payload);
}

fn handle_incoming_tcp(packet: &[u8], src_ip: Ipv4Addr, ip_payload_start: usize) {
    let Some(hdr) = parse_tcp_header(packet, ip_payload_start) else {
        return;
    };
    let payload_start = ip_payload_start + hdr.data_offset;
    let payload: &[u8] = if payload_start <= packet.len() {
        &packet[payload_start..]
    } else {
        &[]
    };

    // Find the destination socket by local port.
    let mut target: Option<usize> = None;
    let mut sock_state = SocketState::Closed;
    let mut sock_seq = 0u32;
    let mut sock_local_port = 0u16;
    {
        let table = SOCKET_TABLE.lock();
        for i in 0..64 {
            if let Some(sock) = &table.sockets[i] {
                if sock.sock_type == SocketType::Tcp && sock.local_port == hdr.dst_port {
                    target = Some(i);
                    sock_state = sock.state;
                    sock_seq = sock.tcp_seq;
                    sock_local_port = sock.local_port;
                    break;
                }
            }
        }
    }

    let Some(idx) = target else { return };

    let has_syn = hdr.flags & tcp_flags::SYN != 0;

    match (sock_state, has_syn, hdr.flags & tcp_flags::ACK != 0) {
        // We sent SYN; peer answered SYN-ACK. Send final ACK -> ESTABLISHED.
        (SocketState::SynSent, true, true) => {
            let remote = SocketAddr { ip: src_ip, port: hdr.src_port };
            // Our ack to send = peer_seq + 1. Track it on the socket.
            let ack_val = hdr.seq.wrapping_add(1);
            let our_seq = sock_seq; // we already advanced past SYN in the send path semantics
            send_tcp_ack(sock_local_port, remote, our_seq, ack_val);
            let mut table = SOCKET_TABLE.lock();
            if let Some(sock) = &mut table.sockets[idx] {
                sock.state = SocketState::Connected;
                // On SYN, peer consumed one of our sequence numbers; our next
                // send seq is ISN+1. tcp_ack tracks peer's next expected byte.
                sock.tcp_seq = sock.tcp_seq.wrapping_add(1);
                sock.tcp_ack = ack_val;
            }
            crate::serial_println!("[SOCKET] TCP established (local port {})", sock_local_port);
        }
        // Established receiving ACK data: deliver payload and advance ack.
        (SocketState::Connected, _, _) => {
            if !payload.is_empty() {
                deliver_packet_to_socket(SocketType::Tcp, hdr.dst_port, payload);
            }
            // Advance the ack we send: peer_seq + payload_len + (1 if SYN).
            let consumed = hdr.seq.wrapping_add(payload.len() as u32).wrapping_add(if has_syn { 1 } else { 0 });
            let mut table = SOCKET_TABLE.lock();
            if let Some(sock) = &mut table.sockets[idx] {
                sock.tcp_ack = consumed;
            }
        }
        _ => {
            // Unknown inbound segment; ignore for this minimal stack.
        }
    }
}

pub use spark_abi::net::{
    NetRequest, NetResponse,
    NET_OP_SOCKET, NET_OP_BIND, NET_OP_LISTEN, NET_OP_CONNECT, NET_OP_SEND, NET_OP_RECV, NET_OP_CLOSE,
    IPPROTO_TCP, IPPROTO_UDP,
};

/// Ring-3 Ağ Servisi IPC Dağıtıcısı (Faz 5.3)
pub fn dispatch_net_request(req: &NetRequest, data_payload: Option<&[u8]>) -> (NetResponse, Vec<u8>) {
    match req.opcode {
        NET_OP_SOCKET => {
            let sock_type = match req.proto {
                IPPROTO_TCP => SocketType::Tcp,
                IPPROTO_UDP => SocketType::Udp,
                _ => return (NetResponse::err(spark_abi::errno::EINVAL as u32), Vec::new()),
            };
            if let Some(fd) = socket(sock_type) {
                (NetResponse::ok(fd as u32, 0), Vec::new())
            } else {
                (NetResponse::err(spark_abi::errno::ENOMEM as u32), Vec::new())
            }
        }
        NET_OP_BIND => {
            if bind(req.socket_id as usize, req.port) {
                (NetResponse::ok(req.socket_id, 0), Vec::new())
            } else {
                (NetResponse::err(spark_abi::errno::EINVAL as u32), Vec::new())
            }
        }
        NET_OP_LISTEN => {
            if listen(req.socket_id as usize) {
                (NetResponse::ok(req.socket_id, 0), Vec::new())
            } else {
                (NetResponse::err(spark_abi::errno::EINVAL as u32), Vec::new())
            }
        }
        NET_OP_CONNECT => {
            let remote = SocketAddr {
                ip: req.ip,
                port: req.port,
            };
            if connect(req.socket_id as usize, remote) {
                (NetResponse::ok(req.socket_id, 0), Vec::new())
            } else {
                (NetResponse::err(spark_abi::errno::EACCES as u32), Vec::new())
            }
        }
        NET_OP_SEND => {
            let payload = data_payload.unwrap_or(&[]);
            let send_len = (req.payload_len as usize).min(payload.len());
            let bounded = &payload[..send_len];
            if send(req.socket_id as usize, bounded) {
                (
                    NetResponse::ok(req.socket_id, u32::try_from(bounded.len()).unwrap_or(u32::MAX)),
                    Vec::new(),
                )
            } else {
                (NetResponse::err(spark_abi::errno::EIO as u32), Vec::new())
            }
        }
        NET_OP_RECV => {
            if let Some(data) = recv(req.socket_id as usize) {
                let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
                (NetResponse::ok(req.socket_id, len), data)
            } else {
                (NetResponse::err(spark_abi::errno::EAGAIN as u32), Vec::new())
            }
        }
        NET_OP_CLOSE => {
            let fd = req.socket_id as usize;
            let exists = {
                let table = SOCKET_TABLE.lock();
                table.sockets.iter().any(|s| s.as_ref().map_or(false, |sock| sock.fd == fd))
            };
            if !exists {
                return (NetResponse::err(spark_abi::errno::EBADF as u32), Vec::new());
            }
            close(fd);
            (NetResponse::ok(req.socket_id, 0), Vec::new())
        }
        _ => (NetResponse::err(spark_abi::errno::ENOSYS as u32), Vec::new()),
    }
}

