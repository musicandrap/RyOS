//! NETLINK_ROUTE and NETLINK_SOCK_DIAG read-only query support.
//!
//! Route replies are built from the active backend configuration.  Internet
//! socket diagnostic replies reuse the same transport snapshots as procfs;
//! AF_UNIX sockets are snapshotted from live process descriptor tables.  No
//! query manufactures sockets that do not exist.

use alloc::{collections::BTreeSet, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::{
    net::{
        backend::ProcNetEntry,
        get_backend,
        socket::PollState,
        socket::{Sock, Socket},
        unix_socket::{UnixAddress, UnixDiagSnapshot},
        wire_util::{IpAddress, IpEndpoint},
    },
    sync::mutex::SpinNoIrqLock,
    syscall::sys_error::SysError,
    task::manager::TASK_MANAGER,
};

static NEXT_PORT_ID: AtomicU32 = AtomicU32::new(1);
pub type NlResult<T> = Result<T, SysError>;

#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct SockAddrNl {
    pub family: u16,
    pub pad: u16,
    pub port_id: u32,
    pub groups: u32,
}

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_MULTI: u16 = 0x02;
const NLM_F_ACK: u16 = 0x04;
const NLM_F_DUMP: u16 = 0x300;

const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_GETADDR: u16 = 22;
const RTM_NEWROUTE: u16 = 24;
const RTM_GETROUTE: u16 = 26;
const SOCK_DIAG_BY_FAMILY: u16 = 20;

const AF_UNIX: u8 = 1;
const AF_INET: u8 = 2;
const AF_UNSPEC: u8 = 0;
const IPPROTO_TCP: u8 = 6;
const IPPROTO_UDP: u8 = 17;

const IFLA_ADDRESS: u16 = 1;
const IFLA_BROADCAST: u16 = 2;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_OPERSTATE: u16 = 16;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_LABEL: u16 = 3;
const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PREFSRC: u16 = 7;
const UNIX_DIAG_NAME: u16 = 0;

const IFF_UP: u32 = 0x1;
const IFF_BROADCAST: u32 = 0x2;
const IFF_LOOPBACK: u32 = 0x8;
const IFF_RUNNING: u32 = 0x40;
const ARPHRD_ETHER: u16 = 1;
const ARPHRD_LOOPBACK: u16 = 772;
const RT_SCOPE_UNIVERSE: u8 = 0;
const RT_SCOPE_LINK: u8 = 253;
const RT_SCOPE_HOST: u8 = 254;

#[inline]
fn align4(length: usize) -> usize {
    (length + 3) & !3
}

fn push_header(buffer: &mut Vec<u8>, length: usize, kind: u16, flags: u16, seq: u32, pid: u32) {
    buffer.extend_from_slice(&(length as u32).to_ne_bytes());
    buffer.extend_from_slice(&kind.to_ne_bytes());
    buffer.extend_from_slice(&flags.to_ne_bytes());
    buffer.extend_from_slice(&seq.to_ne_bytes());
    buffer.extend_from_slice(&pid.to_ne_bytes());
}

fn push_attribute(buffer: &mut Vec<u8>, kind: u16, value: &[u8]) {
    let length = 4 + value.len();
    buffer.extend_from_slice(&(length as u16).to_ne_bytes());
    buffer.extend_from_slice(&kind.to_ne_bytes());
    buffer.extend_from_slice(value);
    buffer.resize(buffer.len() + align4(length) - length, 0);
}

fn ipv4_bytes(endpoint: IpEndpoint) -> Option<[u8; 4]> {
    match endpoint.addr {
        IpAddress::Ipv4(address) => Some(address.octets()),
        IpAddress::Ipv6(_) => None,
    }
}

fn unix_socket_snapshots() -> Vec<UnixDiagSnapshot> {
    let mut files = Vec::new();
    for task in TASK_MANAGER.tasks_group() {
        task.with_fd_table(|table| {
            files.extend(
                table
                    .fd_table
                    .iter()
                    .filter_map(|entry| entry.as_ref().map(|entry| entry.file.clone())),
            );
        });
    }
    let mut seen = BTreeSet::new();
    let mut output = Vec::new();
    for file in files {
        let Ok(socket) = file.downcast_arc::<Socket>() else {
            continue;
        };
        let cookie = Arc::as_ptr(&socket) as usize as u64;
        if !seen.insert(cookie) {
            continue;
        }
        match &socket.sk {
            Sock::Unix(unix) => output.push(unix.diag_snapshot(cookie)),
            Sock::SocketPair(_) => output.push(UnixDiagSnapshot {
                address: None,
                socket_type: socket.sk_type as u8,
                state: 0x01,
                cookie,
            }),
            _ => {}
        }
    }
    output
}

pub struct NetlinkSock {
    protocol: u8,
    local_addr: SpinNoIrqLock<Option<SockAddrNl>>,
    response_buf: SpinNoIrqLock<Vec<u8>>,
    read_offset: SpinNoIrqLock<usize>,
    nonblock_flag: AtomicBool,
}

impl NetlinkSock {
    pub fn new(protocol: u8) -> Self {
        Self {
            protocol,
            local_addr: SpinNoIrqLock::new(None),
            response_buf: SpinNoIrqLock::new(Vec::new()),
            read_offset: SpinNoIrqLock::new(0),
            nonblock_flag: AtomicBool::new(false),
        }
    }

    pub fn set_nonblocking(&self) {
        self.nonblock_flag.store(true, Ordering::Release);
    }

    pub fn bind(&self, mut address: SockAddrNl) -> NlResult<()> {
        if address.family != crate::net::SaFamily::Netlink as u16 {
            return Err(SysError::EINVAL);
        }
        if address.port_id == 0 {
            address.port_id = NEXT_PORT_ID.fetch_add(1, Ordering::Relaxed);
        }
        *self.local_addr.lock() = Some(address);
        Ok(())
    }

    pub fn get_local_addr(&self) -> NlResult<SockAddrNl> {
        Ok(self.local_addr.lock().unwrap_or(SockAddrNl {
            family: crate::net::SaFamily::Netlink as u16,
            pad: 0,
            port_id: 0,
            groups: 0,
        }))
    }

    fn ensure_bound(&self) {
        let mut local = self.local_addr.lock();
        if local.is_none() {
            *local = Some(SockAddrNl {
                family: crate::net::SaFamily::Netlink as u16,
                pad: 0,
                port_id: NEXT_PORT_ID.fetch_add(1, Ordering::Relaxed),
                groups: 0,
            });
        }
    }

    fn response_pid(&self) -> u32 {
        self.local_addr.lock().map_or(0, |address| address.port_id)
    }

    pub fn handle_query(&self, data: &[u8]) -> NlResult<()> {
        self.ensure_bound();
        #[cfg(feature = "field_trace")]
        crate::println!(
            "[NETLINK_PROBE] phase=query protocol={} total={} first={:02x?}",
            self.protocol,
            data.len(),
            &data[..data.len().min(32)],
        );
        let mut response = Vec::new();
        let mut offset = 0usize;
        while offset < data.len() {
            // iproute2 intentionally sends a zero-initialized request struct
            // whose backing buffer can be larger than nlmsg_len (notably
            // RTM_GETROUTE). Linux ignores the unused zero tail; treating it
            // as a second nlmsghdr with length zero rejects `ip route show`.
            if data[offset..].iter().all(|byte| *byte == 0) {
                #[cfg(feature = "field_trace")]
                crate::println!(
                    "[NETLINK_PROBE] phase=zero-tail offset={} bytes={}",
                    offset,
                    data.len() - offset,
                );
                break;
            }
            if data.len() - offset < 16 {
                return Err(SysError::EINVAL);
            }
            let length = u32::from_ne_bytes(data[offset..offset + 4].try_into().unwrap()) as usize;
            if length < 16 || length > data.len() - offset {
                return Err(SysError::EINVAL);
            }
            let kind = u16::from_ne_bytes(data[offset + 4..offset + 6].try_into().unwrap());
            let flags = u16::from_ne_bytes(data[offset + 6..offset + 8].try_into().unwrap());
            let seq = u32::from_ne_bytes(data[offset + 8..offset + 12].try_into().unwrap());
            let message = &data[offset + 16..offset + length];
            #[cfg(feature = "field_trace")]
            crate::println!(
                "[NETLINK_PROBE] phase=message offset={} len={} kind={} flags={:#x} seq={} payload_len={} family={}",
                offset,
                length,
                kind,
                flags,
                seq,
                message.len(),
                message.first().copied().unwrap_or(0xff),
            );
            let result = match self.protocol {
                0 => self.route_query(&mut response, kind, flags, seq, message),
                4 => self.diag_query(&mut response, kind, flags, seq, message),
                _ => Err(SysError::EOPNOTSUPP),
            };
            if let Err(error) = result {
                #[cfg(feature = "field_trace")]
                crate::println!(
                    "[NETLINK_PROBE] phase=query-error kind={} seq={} error={:?}",
                    kind,
                    seq,
                    error,
                );
                self.push_error(&mut response, seq, error, &data[offset..offset + length]);
            } else if flags & NLM_F_ACK != 0 && flags & NLM_F_DUMP == 0 {
                self.push_ack(&mut response, seq, &data[offset..offset + length]);
            }
            offset = offset.checked_add(align4(length)).ok_or(SysError::EINVAL)?;
        }
        *self.response_buf.lock() = response;
        *self.read_offset.lock() = 0;
        #[cfg(feature = "field_trace")]
        crate::println!(
            "[NETLINK_PROBE] phase=query-published bytes={}",
            self.response_buf.lock().len()
        );
        Ok(())
    }

    fn route_query(
        &self,
        output: &mut Vec<u8>,
        kind: u16,
        _flags: u16,
        seq: u32,
        request: &[u8],
    ) -> NlResult<()> {
        let family = request.first().copied().unwrap_or(AF_UNSPEC);
        match kind {
            RTM_GETLINK => self.link_dump(output, seq),
            RTM_GETADDR if matches!(family, AF_UNSPEC | AF_INET) => {
                self.address_dump(output, seq, family)
            }
            RTM_GETROUTE if matches!(family, AF_UNSPEC | AF_INET) => {
                self.route_dump(output, seq, family)
            }
            RTM_GETADDR | RTM_GETROUTE => return Err(SysError::EAFNOSUPPORT),
            _ => return Err(SysError::EOPNOTSUPP),
        }
        self.push_done(output, seq);
        Ok(())
    }

    fn diag_query(
        &self,
        output: &mut Vec<u8>,
        kind: u16,
        _flags: u16,
        seq: u32,
        request: &[u8],
    ) -> NlResult<()> {
        if kind != SOCK_DIAG_BY_FAMILY || request.len() < 4 {
            return Err(SysError::EOPNOTSUPP);
        }
        let family = request[0];
        match family {
            AF_INET => {
                if request.len() < 8 {
                    return Err(SysError::EINVAL);
                }
                let protocol = request[1];
                let states = u32::from_ne_bytes(request[4..8].try_into().unwrap());
                let entries = match protocol {
                    IPPROTO_TCP => get_backend().proc_tcp_entries(),
                    IPPROTO_UDP => get_backend().proc_udp_entries(),
                    _ => return Err(SysError::EPROTONOSUPPORT),
                };
                for entry in entries {
                    if states != 0 && states & (1u32 << entry.state) == 0 {
                        continue;
                    }
                    if !inet_diag_matches(request, &entry) {
                        continue;
                    }
                    self.push_inet_diag(output, seq, entry)?;
                }
            }
            AF_UNIX => {
                if request.len() < 16 {
                    return Err(SysError::EINVAL);
                }
                let states = u32::from_ne_bytes(request[4..8].try_into().unwrap());
                let show = u32::from_ne_bytes(request[12..16].try_into().unwrap());
                for entry in unix_socket_snapshots() {
                    if states != 0 && states & (1u32 << entry.state) == 0 {
                        continue;
                    }
                    if !unix_diag_matches(request, &entry) {
                        continue;
                    }
                    self.push_unix_diag(output, seq, entry, show);
                }
            }
            _ => return Err(SysError::EAFNOSUPPORT),
        }
        self.push_done(output, seq);
        Ok(())
    }

    fn link_dump(&self, output: &mut Vec<u8>, seq: u32) {
        self.push_link(
            output,
            seq,
            ARPHRD_LOOPBACK,
            1,
            IFF_UP | IFF_RUNNING | IFF_LOOPBACK,
            65536,
            b"lo\0",
            &[0; 6],
            &[0; 6],
        );
        if let Some(config) = get_backend().net_config_snapshot() {
            self.push_link(
                output,
                seq,
                ARPHRD_ETHER,
                2,
                IFF_UP | IFF_RUNNING | IFF_BROADCAST,
                config.mtu,
                b"eth0\0",
                config.local_mac.octets(),
                &[0xff; 6],
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_link(
        &self,
        output: &mut Vec<u8>,
        seq: u32,
        device_type: u16,
        index: i32,
        flags: u32,
        mtu: u32,
        name: &[u8],
        mac: &[u8],
        broadcast: &[u8],
    ) {
        let mut body = Vec::new();
        body.push(AF_UNSPEC);
        body.push(0);
        body.extend_from_slice(&device_type.to_ne_bytes());
        body.extend_from_slice(&index.to_ne_bytes());
        body.extend_from_slice(&flags.to_ne_bytes());
        body.extend_from_slice(&u32::MAX.to_ne_bytes());
        push_attribute(&mut body, IFLA_IFNAME, name);
        push_attribute(&mut body, IFLA_MTU, &mtu.to_ne_bytes());
        push_attribute(&mut body, IFLA_ADDRESS, mac);
        push_attribute(&mut body, IFLA_BROADCAST, broadcast);
        push_attribute(&mut body, IFLA_OPERSTATE, &[6]);
        push_header(
            output,
            16 + body.len(),
            RTM_NEWLINK,
            NLM_F_MULTI,
            seq,
            self.response_pid(),
        );
        output.extend_from_slice(&body);
    }

    fn address_dump(&self, output: &mut Vec<u8>, seq: u32, _family: u8) {
        self.push_address(output, seq, 8, RT_SCOPE_HOST, 1, [127, 0, 0, 1], b"lo\0");
        if let Some(config) = get_backend().net_config_snapshot() {
            self.push_address(
                output,
                seq,
                24,
                RT_SCOPE_UNIVERSE,
                2,
                config.local_ip.octets(),
                b"eth0\0",
            );
        }
    }

    fn push_address(
        &self,
        output: &mut Vec<u8>,
        seq: u32,
        prefix: u8,
        scope: u8,
        index: u32,
        address: [u8; 4],
        name: &[u8],
    ) {
        let mut body = Vec::new();
        body.extend_from_slice(&[AF_INET, prefix, 0, scope]);
        body.extend_from_slice(&index.to_ne_bytes());
        push_attribute(&mut body, IFA_ADDRESS, &address);
        push_attribute(&mut body, IFA_LOCAL, &address);
        push_attribute(&mut body, IFA_LABEL, name);
        push_header(
            output,
            16 + body.len(),
            RTM_NEWADDR,
            NLM_F_MULTI,
            seq,
            self.response_pid(),
        );
        output.extend_from_slice(&body);
    }

    fn route_dump(&self, output: &mut Vec<u8>, seq: u32, _family: u8) {
        self.push_route(
            output,
            seq,
            8,
            RT_SCOPE_LINK,
            1,
            Some([127, 0, 0, 0]),
            None,
            Some([127, 0, 0, 1]),
        );
        if let Some(config) = get_backend().net_config_snapshot() {
            self.push_route(
                output,
                seq,
                0,
                RT_SCOPE_UNIVERSE,
                2,
                None,
                Some(config.gateway_ip.octets()),
                Some(config.local_ip.octets()),
            );
            let ip = config.local_ip.octets();
            self.push_route(
                output,
                seq,
                24,
                RT_SCOPE_LINK,
                2,
                Some([ip[0], ip[1], ip[2], 0]),
                None,
                Some(ip),
            );
        }
    }

    fn push_route(
        &self,
        output: &mut Vec<u8>,
        seq: u32,
        prefix: u8,
        scope: u8,
        index: u32,
        destination: Option<[u8; 4]>,
        gateway: Option<[u8; 4]>,
        preferred: Option<[u8; 4]>,
    ) {
        let mut body = Vec::new();
        body.extend_from_slice(&[AF_INET, prefix, 0, 0, 254, 3, scope, 1]);
        body.extend_from_slice(&0u32.to_ne_bytes());
        if let Some(value) = destination {
            push_attribute(&mut body, RTA_DST, &value);
        }
        push_attribute(&mut body, RTA_OIF, &index.to_ne_bytes());
        if let Some(value) = gateway {
            push_attribute(&mut body, RTA_GATEWAY, &value);
        }
        if let Some(value) = preferred {
            push_attribute(&mut body, RTA_PREFSRC, &value);
        }
        push_header(
            output,
            16 + body.len(),
            RTM_NEWROUTE,
            NLM_F_MULTI,
            seq,
            self.response_pid(),
        );
        output.extend_from_slice(&body);
    }

    fn push_inet_diag(&self, output: &mut Vec<u8>, seq: u32, entry: ProcNetEntry) -> NlResult<()> {
        let local = ipv4_bytes(entry.local).ok_or(SysError::EAFNOSUPPORT)?;
        let remote = ipv4_bytes(entry.remote).ok_or(SysError::EAFNOSUPPORT)?;
        let mut body = Vec::new();
        body.extend_from_slice(&[AF_INET, entry.state, 0, 0]);
        body.extend_from_slice(&entry.local.port.to_be_bytes());
        body.extend_from_slice(&entry.remote.port.to_be_bytes());
        body.extend_from_slice(&local);
        body.extend_from_slice(&[0; 12]);
        body.extend_from_slice(&remote);
        body.extend_from_slice(&[0; 12]);
        body.extend_from_slice(&0u32.to_ne_bytes()); // interface
        body.extend_from_slice(&u32::MAX.to_ne_bytes());
        body.extend_from_slice(&u32::MAX.to_ne_bytes());
        body.extend_from_slice(&[0; 20]); // expires/rqueue/wqueue/uid/inode
        push_header(
            output,
            16 + body.len(),
            SOCK_DIAG_BY_FAMILY,
            NLM_F_MULTI,
            seq,
            self.response_pid(),
        );
        output.extend_from_slice(&body);
        Ok(())
    }

    fn push_unix_diag(
        &self,
        output: &mut Vec<u8>,
        seq: u32,
        entry: crate::net::unix_socket::UnixDiagSnapshot,
        show: u32,
    ) {
        let mut body = Vec::new();
        body.extend_from_slice(&[AF_UNIX, entry.socket_type, entry.state, 0]);
        body.extend_from_slice(&0u32.to_ne_bytes()); // inode unavailable for anonymous VFS sockets
        body.extend_from_slice(&(entry.cookie as u32).to_ne_bytes());
        body.extend_from_slice(&((entry.cookie >> 32) as u32).to_ne_bytes());
        if show & 1 != 0 {
            if let Some(address) = entry.address {
                let mut name = Vec::new();
                match address {
                    UnixAddress::Path(path) => {
                        name.extend_from_slice(path.as_bytes());
                        name.push(0);
                    }
                    UnixAddress::Abstract(bytes) => {
                        name.push(0);
                        name.extend_from_slice(&bytes);
                    }
                }
                push_attribute(&mut body, UNIX_DIAG_NAME, &name);
            }
        }
        push_header(
            output,
            16 + body.len(),
            SOCK_DIAG_BY_FAMILY,
            NLM_F_MULTI,
            seq,
            self.response_pid(),
        );
        output.extend_from_slice(&body);
    }

    fn push_done(&self, output: &mut Vec<u8>, seq: u32) {
        push_header(
            output,
            20,
            NLMSG_DONE,
            NLM_F_MULTI,
            seq,
            self.response_pid(),
        );
        output.extend_from_slice(&0i32.to_ne_bytes());
    }

    fn push_error(&self, output: &mut Vec<u8>, seq: u32, error: SysError, request: &[u8]) {
        let request_len = request.len().min(16);
        let length = 20 + request_len;
        push_header(output, length, NLMSG_ERROR, 0, seq, self.response_pid());
        output.extend_from_slice(&(-(error.code() as i32)).to_ne_bytes());
        output.extend_from_slice(&request[..request_len]);
        output.resize(output.len() + align4(length) - length, 0);
    }

    fn push_ack(&self, output: &mut Vec<u8>, seq: u32, request: &[u8]) {
        let request_len = request.len().min(16);
        let length = 20 + request_len;
        push_header(output, length, NLMSG_ERROR, 0, seq, self.response_pid());
        output.extend_from_slice(&0i32.to_ne_bytes());
        output.extend_from_slice(&request[..request_len]);
        output.resize(output.len() + align4(length) - length, 0);
    }

    pub fn read_response(&self, destination: &mut [u8]) -> NlResult<usize> {
        let response = self.response_buf.lock();
        let mut offset = self.read_offset.lock();
        if *offset >= response.len() {
            return Err(SysError::EAGAIN);
        }
        if response.len() - *offset < 16 {
            return Err(SysError::EIO);
        }
        let message_len =
            u32::from_ne_bytes(response[*offset..*offset + 4].try_into().unwrap()) as usize;
        if message_len < 16 || message_len > response.len() - *offset {
            return Err(SysError::EIO);
        }
        let copied = destination.len().min(message_len);
        #[cfg(feature = "field_trace")]
        crate::println!(
            "[NETLINK_PROBE] phase=read offset={} total={} msg_len={} copy={} kind={} dst_cap={}",
            *offset,
            response.len(),
            message_len,
            copied,
            u16::from_ne_bytes(response[*offset + 4..*offset + 6].try_into().unwrap()),
            destination.len(),
        );
        destination[..copied].copy_from_slice(&response[*offset..*offset + copied]);
        *offset += align4(message_len);
        Ok(copied)
    }

    /// Return the size of the next queued netlink datagram without consuming
    /// it. iproute2 uses recvmsg(MSG_PEEK|MSG_TRUNC) with a zero-length iovec
    /// to size its receive buffer; returning zero there is interpreted as EOF.
    pub fn peek_response_len(&self) -> NlResult<usize> {
        let response = self.response_buf.lock();
        let offset = *self.read_offset.lock();
        if offset >= response.len() {
            return Err(SysError::EAGAIN);
        }
        if response.len() - offset < 16 {
            return Err(SysError::EIO);
        }
        let message_len =
            u32::from_ne_bytes(response[offset..offset + 4].try_into().unwrap()) as usize;
        if message_len < 16 || message_len > response.len() - offset {
            return Err(SysError::EIO);
        }
        #[cfg(feature = "field_trace")]
        crate::println!(
            "[NETLINK_PROBE] phase=peek-len offset={} total={} msg_len={}",
            offset,
            response.len(),
            message_len,
        );
        Ok(message_len)
    }

    pub async fn poll(&self) -> PollState {
        let response = self.response_buf.lock();
        let offset = *self.read_offset.lock();
        PollState {
            readable: offset < response.len(),
            writable: true,
            hangup: false,
        }
    }
}

fn inet_diag_matches(request: &[u8], entry: &ProcNetEntry) -> bool {
    // A short request has no inet_diag_sockid filter.  Normal `ss` requests
    // carry the full 56-byte inet_diag_req_v2 and use zero fields for a dump.
    if request.len() < 56 {
        return true;
    }
    let source_port = u16::from_be_bytes(request[8..10].try_into().unwrap());
    let destination_port = u16::from_be_bytes(request[10..12].try_into().unwrap());
    if source_port != 0 && source_port != entry.local.port {
        return false;
    }
    if destination_port != 0 && destination_port != entry.remote.port {
        return false;
    }
    let source: [u8; 4] = request[12..16].try_into().unwrap();
    let destination: [u8; 4] = request[28..32].try_into().unwrap();
    if source != [0; 4] && ipv4_bytes(entry.local) != Some(source) {
        return false;
    }
    if destination != [0; 4] && ipv4_bytes(entry.remote) != Some(destination) {
        return false;
    }
    true
}

fn unix_diag_matches(request: &[u8], entry: &UnixDiagSnapshot) -> bool {
    if request.len() < 24 {
        return true;
    }
    let inode = u32::from_ne_bytes(request[8..12].try_into().unwrap());
    // These anonymous VFS socket files do not publish a stable inode.  A
    // specific inode query therefore has no real matching object.
    if inode != 0 {
        return false;
    }
    let low = u32::from_ne_bytes(request[16..20].try_into().unwrap());
    let high = u32::from_ne_bytes(request[20..24].try_into().unwrap());
    if (low, high) == (0, 0) || (low, high) == (u32::MAX, u32::MAX) {
        return true;
    }
    low == entry.cookie as u32 && high == (entry.cookie >> 32) as u32
}
