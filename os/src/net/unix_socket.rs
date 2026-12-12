//! Named AF_UNIX stream, seqpacket and datagram sockets.
//!
//! The byte/control-data transport is shared with `socketpair`; this module
//! owns only the Unix address namespace and the bind/listen/connect/accept
//! lifecycle.  Keeping one transport implementation ensures SCM_RIGHTS,
//! credentials, shutdown, poll and close semantics remain identical between
//! anonymous and named local sockets.

use core::future::poll_fn;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::Poll;

use alloc::collections::{btree_map::BTreeMap, vec_deque::VecDeque};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use spin::Once;

use crate::fs::vfs::file::PollEvents;
use crate::net::addr::{SockAddr, SockAddrUnixRaw};
use crate::net::socketpair::{SocketAncillary, SocketCredentials, SocketPairConnection};
use crate::net::waker::WakerCell;
use crate::net::SaFamily;
use crate::sync::mutex::SpinNoIrqLock;
use crate::syscall::net::SocketType;
use crate::syscall::SysError;
use crate::task::namespace::NetworkNamespace;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnixAddress {
    Path(String),
    Abstract(Vec<u8>),
}

impl UnixAddress {
    pub fn abi_len(&self) -> usize {
        let path_len = match self {
            Self::Path(name) => name.as_bytes().len().min(107) + 1,
            Self::Abstract(name) => name.len().min(107) + 1,
        };
        core::mem::size_of::<u16>() + path_len
    }

    pub fn to_sockaddr(&self) -> SockAddr {
        let mut path = [0u8; 108];
        match self {
            Self::Path(name) => {
                let bytes = name.as_bytes();
                let count = bytes.len().min(path.len().saturating_sub(1));
                path[..count].copy_from_slice(&bytes[..count]);
            }
            Self::Abstract(name) => {
                let count = name.len().min(path.len().saturating_sub(1));
                path[1..1 + count].copy_from_slice(&name[..count]);
            }
        }
        SockAddr {
            unix: SockAddrUnixRaw {
                family: SaFamily::AfUnix as u16,
                path,
            },
        }
    }
}

struct PendingConnection {
    connection: Arc<SocketPairConnection>,
    peer: Option<UnixAddress>,
}

/// One AF_UNIX datagram.  Unlike the stream transport, data and control
/// records are kept in one queue entry so reads preserve message boundaries.
struct UnixDatagram {
    bytes: Vec<u8>,
    ancillary: Option<SocketAncillary>,
    source: Option<UnixAddress>,
}

pub struct UnixDatagramRecv {
    pub copied: usize,
    pub message_len: usize,
    pub ancillary: Vec<SocketAncillary>,
    pub source: Option<UnixAddress>,
}

struct UnixState {
    /// A pathname bind reserves the global name before publishing its VFS
    /// socket inode.  Keep that transaction separate from the committed local
    /// address so concurrent operations cannot observe a half-bound socket.
    binding: Option<UnixAddress>,
    local: Option<UnixAddress>,
    peer: Option<UnixAddress>,
    owner_credentials: SocketCredentials,
    listening: bool,
    backlog: usize,
    pending: VecDeque<PendingConnection>,
    connection: Option<Arc<SocketPairConnection>>,
    datagram_peer: Option<Weak<UnixSocketInner>>,
    datagrams: VecDeque<UnixDatagram>,
    datagram_bytes: usize,
    passcred: bool,
    read_shutdown: bool,
    write_shutdown: bool,
}

struct UnixSocketInner {
    /// An open socket pins its namespace even after every task has joined a
    /// different one; socket lifetime, not task lifetime, owns this reference.
    namespace: Arc<NetworkNamespace>,
    kind: SocketType,
    state: SpinNoIrqLock<UnixState>,
    accept_waker: WakerCell,
    connect_waker: WakerCell,
    datagram_read_waker: WakerCell,
    datagram_write_waker: WakerCell,
    connecting: AtomicBool,
    nonblocking: AtomicBool,
}

struct ConnectReservation(Arc<UnixSocketInner>);

impl Drop for ConnectReservation {
    fn drop(&mut self) {
        self.0.connecting.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BindingPhase {
    Reserved,
    Bound,
}

struct RegistryEntry {
    owner: Weak<UnixSocketInner>,
    phase: BindingPhase,
    /// A live pathname owner displaced after userspace observed the pathname
    /// as unlinked.  Keep it until the new VFS publication is revalidated so
    /// a stale negative-dentry observation cannot orphan the real owner.
    previous_owner: Option<Weak<UnixSocketInner>>,
}

type Registry = BTreeMap<(u64, UnixAddress), RegistryEntry>;

fn registry() -> &'static SpinNoIrqLock<Registry> {
    static REGISTRY: Once<SpinNoIrqLock<Registry>> = Once::new();
    REGISTRY.call_once(|| SpinNoIrqLock::new(BTreeMap::new()))
}

/// Remove an entry only when it is still owned by `owner`.  A failed pathname
/// replacement restores the displaced live owner; a committed binding and an
/// abstract binding have no predecessor and are removed outright.
fn release_owned_registry_entry(
    names: &mut Registry,
    namespace_id: u64,
    address: &UnixAddress,
    owner: &Arc<UnixSocketInner>,
) {
    let key = (namespace_id, address.clone());
    let Some(entry) = names.get(&key) else {
        return;
    };
    if !entry
        .owner
        .upgrade()
        .is_some_and(|current| Arc::ptr_eq(&current, owner))
    {
        return;
    }
    let previous = entry
        .previous_owner
        .clone()
        .filter(|previous| previous.upgrade().is_some());
    if let Some(previous) = previous {
        names.insert(
            key,
            RegistryEntry {
                owner: previous,
                phase: BindingPhase::Bound,
                previous_owner: None,
            },
        );
    } else {
        names.remove(&key);
    }
}

/// Read-only state used by NETLINK_SOCK_DIAG.
pub struct UnixDiagSnapshot {
    pub address: Option<UnixAddress>,
    pub socket_type: u8,
    pub state: u8,
    pub cookie: u64,
}

pub struct UnixSocket {
    inner: Arc<UnixSocketInner>,
}

impl UnixSocket {
    pub fn diag_snapshot(&self, cookie: u64) -> UnixDiagSnapshot {
        let state = self.inner.state.lock();
        UnixDiagSnapshot {
            address: state.local.clone(),
            socket_type: self.inner.kind as u8,
            state: if state.listening {
                0x0a
            } else if state.connection.is_some() || state.peer.is_some() {
                0x01
            } else {
                0x07
            },
            cookie,
        }
    }

    pub fn new(kind: SocketType, nonblocking: bool, namespace: Arc<NetworkNamespace>) -> Self {
        Self {
            inner: Arc::new(UnixSocketInner {
                namespace,
                kind,
                state: SpinNoIrqLock::new(UnixState {
                    binding: None,
                    local: None,
                    peer: None,
                    owner_credentials: SocketCredentials {
                        pid: 0,
                        uid: 0,
                        gid: 0,
                    },
                    listening: false,
                    backlog: 0,
                    pending: VecDeque::new(),
                    connection: None,
                    datagram_peer: None,
                    datagrams: VecDeque::new(),
                    datagram_bytes: 0,
                    passcred: false,
                    read_shutdown: false,
                    write_shutdown: false,
                }),
                accept_waker: WakerCell::new(),
                connect_waker: WakerCell::new(),
                datagram_read_waker: WakerCell::new(),
                datagram_write_waker: WakerCell::new(),
                connecting: AtomicBool::new(false),
                nonblocking: AtomicBool::new(nonblocking),
            }),
        }
    }

    fn connected(
        namespace: Arc<NetworkNamespace>,
        kind: SocketType,
        local: Option<UnixAddress>,
        peer: Option<UnixAddress>,
        owner_credentials: SocketCredentials,
        connection: Arc<SocketPairConnection>,
    ) -> Self {
        Self {
            inner: Arc::new(UnixSocketInner {
                namespace,
                kind,
                state: SpinNoIrqLock::new(UnixState {
                    binding: None,
                    local,
                    peer,
                    owner_credentials,
                    listening: false,
                    backlog: 0,
                    pending: VecDeque::new(),
                    connection: Some(connection),
                    datagram_peer: None,
                    datagrams: VecDeque::new(),
                    datagram_bytes: 0,
                    passcred: false,
                    read_shutdown: false,
                    write_shutdown: false,
                }),
                accept_waker: WakerCell::new(),
                connect_waker: WakerCell::new(),
                datagram_read_waker: WakerCell::new(),
                datagram_write_waker: WakerCell::new(),
                connecting: AtomicBool::new(false),
                nonblocking: AtomicBool::new(false),
            }),
        }
    }

    pub fn bind(
        &self,
        address: UnixAddress,
        credentials: SocketCredentials,
        replace_path_binding: bool,
    ) -> Result<(), SysError> {
        {
            let mut state = self.inner.state.lock();
            if state.local.is_some() || state.binding.is_some() {
                return Err(SysError::EINVAL);
            }
            if state.connection.is_some() {
                return Err(SysError::EISCONN);
            }
            state.binding = Some(address.clone());
        }

        let mut names = registry().lock();
        let mut previous_owner = None;
        let key = (self.inner.namespace.id(), address.clone());
        if let Some(existing) = names.get(&key) {
            let live = existing.owner.upgrade();
            let may_replace_unlinked_path = replace_path_binding
                && matches!(address, UnixAddress::Path(_))
                && existing.phase == BindingPhase::Bound
                && live
                    .as_ref()
                    .is_some_and(|owner| !Arc::ptr_eq(owner, &self.inner));
            if live.is_some() && !may_replace_unlinked_path {
                drop(names);
                self.inner.state.lock().binding = None;
                return Err(SysError::EADDRINUSE);
            }
            if may_replace_unlinked_path {
                previous_owner = Some(existing.owner.clone());
            }
        }
        let phase = if matches!(address, UnixAddress::Path(_)) {
            BindingPhase::Reserved
        } else {
            BindingPhase::Bound
        };
        names.insert(
            key,
            RegistryEntry {
                owner: Arc::downgrade(&self.inner),
                phase,
                previous_owner,
            },
        );

        // Abstract names have no VFS publication phase, so registry and local
        // state can commit together.  Pathnames remain Reserved until the
        // syscall layer has atomically published and verified the socket inode.
        if phase == BindingPhase::Bound {
            let mut state = self.inner.state.lock();
            assert_eq!(state.binding.as_ref(), Some(&address));
            state.binding = None;
            state.local = Some(address);
            state.owner_credentials = credentials;
        } else {
            // Store credentials now, while the bind transaction exclusively
            // owns this socket; commit_path_bind publishes them with local.
            self.inner.state.lock().owner_credentials = credentials;
        }
        Ok(())
    }

    /// Commit a pathname reservation after its socket inode is visible in the
    /// VFS.  Registry -> socket-state is the only nested lock order used by
    /// bind transactions.
    pub fn commit_path_bind(&self) {
        let address = self
            .inner
            .state
            .lock()
            .binding
            .clone()
            .expect("pathname bind commit without a reservation");
        assert!(matches!(address, UnixAddress::Path(_)));

        let mut names = registry().lock();
        let entry = names
            .get_mut(&(self.inner.namespace.id(), address.clone()))
            .expect("pathname bind reservation disappeared before commit");
        assert_eq!(entry.phase, BindingPhase::Reserved);
        assert!(entry
            .owner
            .upgrade()
            .is_some_and(|owner| Arc::ptr_eq(&owner, &self.inner)));
        let mut state = self.inner.state.lock();
        assert_eq!(state.binding.as_ref(), Some(&address));
        state.binding = None;
        state.local = Some(address);
        entry.phase = BindingPhase::Bound;
        entry.previous_owner = None;
    }

    /// Roll back a bind whose pathname inode could not be published.
    pub fn rollback_bind(&self) {
        let address = self.inner.state.lock().binding.clone();
        if let Some(address) = address {
            let mut names = registry().lock();
            release_owned_registry_entry(
                &mut names,
                self.inner.namespace.id(),
                &address,
                &self.inner,
            );
            let mut state = self.inner.state.lock();
            if state.binding.as_ref() == Some(&address) {
                state.binding = None;
            }
        }
    }

    pub fn listen(&self, backlog: usize) -> Result<(), SysError> {
        if !matches!(self.inner.kind, SocketType::STREAM | SocketType::SEQPACKET) {
            return Err(SysError::EOPNOTSUPP);
        }
        let mut state = self.inner.state.lock();
        if state.local.is_none() {
            return Err(SysError::EINVAL);
        }
        if state.connection.is_some() {
            return Err(SysError::EINVAL);
        }
        state.listening = true;
        state.backlog = backlog.clamp(1, 4096);
        Ok(())
    }

    fn lookup(&self, address: &UnixAddress) -> Result<Arc<UnixSocketInner>, SysError> {
        let mut names = registry().lock();
        let key = (self.inner.namespace.id(), address.clone());
        let Some(entry) = names.get(&key) else {
            return Err(SysError::ECONNREFUSED);
        };
        if entry.phase != BindingPhase::Bound {
            return Err(SysError::ECONNREFUSED);
        }
        let Some(target) = entry.owner.upgrade() else {
            names.remove(&key);
            return Err(SysError::ECONNREFUSED);
        };
        Ok(target)
    }

    pub async fn connect(
        &self,
        address: UnixAddress,
        credentials: SocketCredentials,
        nonblocking: bool,
    ) -> Result<(), SysError> {
        if self.inner.kind == SocketType::DGRAM {
            let target = self.lookup(&address)?;
            if target.kind != SocketType::DGRAM {
                return Err(SysError::EPROTOTYPE);
            }
            let target_state = target.state.lock();
            if target_state.read_shutdown {
                return Err(SysError::ECONNREFUSED);
            }
            drop(target_state);
            let mut state = self.inner.state.lock();
            state.owner_credentials = credentials;
            state.peer = Some(address);
            state.datagram_peer = Some(Arc::downgrade(&target));
            return Ok(());
        }
        if !matches!(self.inner.kind, SocketType::STREAM | SocketType::SEQPACKET) {
            return Err(SysError::EOPNOTSUPP);
        }
        {
            let state = self.inner.state.lock();
            if state.connection.is_some() {
                return Err(SysError::EISCONN);
            }
            if state.listening {
                return Err(SysError::EINVAL);
            }
        }
        if self
            .inner
            .connecting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(SysError::EALREADY);
        }
        let _reservation = ConnectReservation(self.inner.clone());
        let server = self.lookup(&address)?;
        if server.kind != self.inner.kind {
            return Err(SysError::EPROTONOSUPPORT);
        }

        // A full local listen queue behaves like an in-progress connect.  A
        // blocking caller sleeps on the listener; O_NONBLOCK receives EAGAIN,
        // which the syscall layer translates to EINPROGRESS.
        poll_fn(|cx| {
            let mut server_state = server.state.lock();
            if !server_state.listening {
                return Poll::Ready(Err(SysError::ECONNREFUSED));
            }
            if server_state.pending.len() >= server_state.backlog {
                if nonblocking {
                    return Poll::Ready(Err(SysError::EAGAIN));
                }
                server.connect_waker.register(cx.waker());
                return Poll::Pending;
            }

            let client_local = self.inner.state.lock().local.clone();
            let server_credentials = server_state.owner_credentials;
            let (client_connection, server_connection) =
                SocketPairConnection::paired(16 * 4096, server_credentials, credentials);
            server_state.pending.push_back(PendingConnection {
                connection: Arc::new(server_connection),
                peer: client_local.clone(),
            });
            drop(server_state);

            let mut client_state = self.inner.state.lock();
            if client_state.connection.is_some() {
                return Poll::Ready(Err(SysError::EISCONN));
            }
            client_state.owner_credentials = credentials;
            client_state.peer = Some(address.clone());
            client_state.connection = Some(Arc::new(client_connection));
            drop(client_state);
            server.accept_waker.wake();
            Poll::Ready(Ok(()))
        })
        .await
    }

    pub fn disconnect(&self) -> Result<(), SysError> {
        if self.inner.kind != SocketType::DGRAM {
            return Err(SysError::EAFNOSUPPORT);
        }
        let mut state = self.inner.state.lock();
        state.peer = None;
        state.datagram_peer = None;
        Ok(())
    }

    pub async fn accept(&self, nonblocking: bool) -> Result<Self, SysError> {
        poll_fn(|cx| {
            let mut state = self.inner.state.lock();
            if !state.listening {
                return Poll::Ready(Err(SysError::EINVAL));
            }
            if let Some(pending) = state.pending.pop_front() {
                let local = state.local.clone();
                let credentials = state.owner_credentials;
                drop(state);
                self.inner.connect_waker.wake();
                return Poll::Ready(Ok(Self::connected(
                    self.inner.namespace.clone(),
                    self.inner.kind,
                    local,
                    pending.peer,
                    credentials,
                    pending.connection,
                )));
            }
            if nonblocking {
                return Poll::Ready(Err(SysError::EAGAIN));
            }
            self.inner.accept_waker.register(cx.waker());
            Poll::Pending
        })
        .await
    }

    pub fn local_addr(&self) -> SockAddr {
        self.inner
            .state
            .lock()
            .local
            .as_ref()
            .map(UnixAddress::to_sockaddr)
            .unwrap_or_else(SockAddr::unnamed_unix)
    }

    pub fn local_address(&self) -> Option<UnixAddress> {
        self.inner.state.lock().local.clone()
    }

    pub fn peer_address(&self) -> Result<Option<UnixAddress>, SysError> {
        let state = self.inner.state.lock();
        if state.connection.is_none()
            && !(self.inner.kind == SocketType::DGRAM && state.peer.is_some())
        {
            return Err(SysError::ENOTCONN);
        }
        Ok(state.peer.clone())
    }

    pub fn peer_addr(&self) -> Result<SockAddr, SysError> {
        let state = self.inner.state.lock();
        if state.connection.is_none()
            && !(self.inner.kind == SocketType::DGRAM && state.peer.is_some())
        {
            return Err(SysError::ENOTCONN);
        }
        Ok(state
            .peer
            .as_ref()
            .map(UnixAddress::to_sockaddr)
            .unwrap_or_else(SockAddr::unnamed_unix))
    }

    pub async fn send_with_ancillary(
        &self,
        bytes: &[u8],
        ancillary: Option<SocketAncillary>,
    ) -> Result<usize, SysError> {
        if self.inner.kind == SocketType::DGRAM {
            let credentials = self.inner.state.lock().owner_credentials;
            return self
                .send_datagram(bytes, ancillary, None, credentials, false)
                .await;
        }
        let connection = self
            .inner
            .state
            .lock()
            .connection
            .clone()
            .ok_or(SysError::ENOTCONN)?;
        connection.send_with_ancillary(bytes, ancillary).await
    }

    pub async fn recv_with_ancillary(
        &self,
        bytes: &mut [u8],
    ) -> Result<(usize, Vec<SocketAncillary>), SysError> {
        if self.inner.kind == SocketType::DGRAM {
            let received = self.recv_datagram(bytes, false, false).await?;
            return Ok((received.copied, received.ancillary));
        }
        let connection = self
            .inner
            .state
            .lock()
            .connection
            .clone()
            .ok_or(SysError::ENOTCONN)?;
        connection.recv_with_ancillary(bytes).await
    }

    pub fn shutdown(&self, how: u8) -> Result<(), SysError> {
        if how > 2 {
            return Err(SysError::EINVAL);
        }
        if self.inner.kind == SocketType::DGRAM {
            let mut state = self.inner.state.lock();
            if state.peer.is_none() {
                return Err(SysError::ENOTCONN);
            }
            if how == 0 || how == 2 {
                state.read_shutdown = true;
                state.datagrams.clear();
                state.datagram_bytes = 0;
            }
            if how == 1 || how == 2 {
                state.write_shutdown = true;
            }
            drop(state);
            self.inner.datagram_read_waker.wake();
            self.inner.datagram_write_waker.wake();
            return Ok(());
        }
        self.inner
            .state
            .lock()
            .connection
            .as_ref()
            .ok_or(SysError::ENOTCONN)?
            .shutdown(how)
    }

    pub fn set_passcred(&self, enabled: bool) {
        let mut state = self.inner.state.lock();
        state.passcred = enabled;
        if let Some(connection) = state.connection.as_ref() {
            connection.set_passcred(enabled);
        }
    }

    pub fn peer_wants_credentials(&self) -> bool {
        let state = self.inner.state.lock();
        if self.inner.kind == SocketType::DGRAM {
            let peer = state.datagram_peer.as_ref().and_then(Weak::upgrade);
            drop(state);
            return peer.is_some_and(|target| target.state.lock().passcred);
        }
        state
            .connection
            .as_ref()
            .is_some_and(|connection| connection.peer_wants_credentials())
    }

    pub fn peer_credentials(&self) -> Result<SocketCredentials, SysError> {
        if self.inner.kind == SocketType::DGRAM {
            let peer = self
                .inner
                .state
                .lock()
                .datagram_peer
                .clone()
                .and_then(|peer| peer.upgrade())
                .ok_or(SysError::ENOTCONN)?;
            let credentials = peer.state.lock().owner_credentials;
            return Ok(credentials);
        }
        self.inner
            .state
            .lock()
            .connection
            .as_ref()
            .map(|connection| connection.peer_credentials())
            .ok_or(SysError::ENOTCONN)
    }

    pub async fn poll(&self, events: PollEvents) -> PollEvents {
        let poll_waker = crate::utils::get_waker().await;
        if self.inner.kind == SocketType::DGRAM {
            let state = self.inner.state.lock();
            let readable = !state.datagrams.is_empty() || state.read_shutdown;
            let read_shutdown = state.read_shutdown;
            let write_shutdown = state.write_shutdown;
            let has_peer = state.peer.is_some();
            let peer = state.datagram_peer.as_ref().and_then(Weak::upgrade);
            drop(state);
            let mut ready = PollEvents::empty();
            if events.contains(PollEvents::IN) && readable {
                ready |= PollEvents::IN;
            }
            if events.contains(PollEvents::OUT) && !write_shutdown {
                if let Some(peer) = peer {
                    let peer_state = peer.state.lock();
                    if !peer_state.read_shutdown
                        && peer_state.datagram_bytes < 256 * 1024
                        && peer_state.datagrams.len() < 4096
                    {
                        ready |= PollEvents::OUT;
                    } else {
                        peer.datagram_write_waker.register(&poll_waker);
                    }
                } else if !has_peer {
                    ready |= PollEvents::OUT;
                } else {
                    ready |= PollEvents::ERR;
                }
            }
            if read_shutdown && write_shutdown {
                ready |= PollEvents::HUP;
            }
            if events.contains(PollEvents::IN) && !ready.contains(PollEvents::IN) {
                self.inner.datagram_read_waker.register(&poll_waker);
            }
            return ready;
        }
        let connection = {
            let state = self.inner.state.lock();
            if state.listening {
                if !state.pending.is_empty() && events.contains(PollEvents::IN) {
                    return PollEvents::IN;
                }
                if events.contains(PollEvents::IN) {
                    self.inner.accept_waker.register(&poll_waker);
                }
                return PollEvents::empty();
            }
            state.connection.clone()
        };
        match connection {
            Some(connection) => connection.poll(events).await,
            None => PollEvents::ERR,
        }
    }

    pub fn set_nonblocking(&self, enabled: bool) {
        self.inner.nonblocking.store(enabled, Ordering::Release);
    }

    pub fn is_datagram(&self) -> bool {
        self.inner.kind == SocketType::DGRAM
    }

    /// Queue one complete datagram.  The destination is resolved for every
    /// send, so unlink/rebind immediately changes future routing while packets
    /// already queued on an old socket remain readable there.
    pub async fn send_datagram(
        &self,
        bytes: &[u8],
        mut ancillary: Option<SocketAncillary>,
        destination: Option<UnixAddress>,
        credentials: SocketCredentials,
        dontwait: bool,
    ) -> Result<usize, SysError> {
        const QUEUE_CAPACITY: usize = 256 * 1024;
        if self.inner.kind != SocketType::DGRAM {
            return Err(SysError::EOPNOTSUPP);
        }
        if bytes.len() > QUEUE_CAPACITY {
            return Err(SysError::EMSGSIZE);
        }
        let message_len = bytes.len();
        let mut packet_bytes = Vec::new();
        packet_bytes
            .try_reserve_exact(message_len)
            .map_err(|_| SysError::ENOMEM)?;
        packet_bytes.extend_from_slice(bytes);
        let mut packet_bytes = Some(packet_bytes);
        let explicit_destination = destination.is_some();
        let (target_name, connected_target, source) = {
            let state = self.inner.state.lock();
            if state.write_shutdown {
                return Err(SysError::EPIPE);
            }
            (
                destination
                    .or_else(|| state.peer.clone())
                    .ok_or(SysError::EDESTADDRREQ)?,
                state.datagram_peer.as_ref().and_then(Weak::upgrade),
                state.local.clone(),
            )
        };
        let target = if explicit_destination {
            self.lookup(&target_name).map_err(|error| match error {
                SysError::ENOENT => SysError::ECONNREFUSED,
                error => error,
            })?
        } else {
            connected_target.ok_or(SysError::ECONNREFUSED)?
        };
        if target.kind != SocketType::DGRAM {
            return Err(SysError::EPROTOTYPE);
        }
        let target = Arc::downgrade(&target);
        let nonblocking = dontwait || self.inner.nonblocking.load(Ordering::Acquire);
        poll_fn(|cx| {
            let Some(target) = target.upgrade() else {
                return Poll::Ready(Err(SysError::ECONNREFUSED));
            };
            let mut state = target.state.lock();
            if state.read_shutdown {
                return Poll::Ready(Err(SysError::ECONNREFUSED));
            }
            // A connected receiver accepts only the selected peer.  An
            // unnamed sender cannot satisfy a named peer filter.
            if state.peer.is_some() && state.peer != source {
                return Poll::Ready(Err(SysError::ECONNREFUSED));
            }
            if state.datagram_bytes.saturating_add(message_len) > QUEUE_CAPACITY
                || state.datagrams.len() >= 4096
            {
                if nonblocking {
                    return Poll::Ready(Err(SysError::EAGAIN));
                }
                target.datagram_write_waker.register(cx.waker());
                return Poll::Pending;
            }
            if state.passcred {
                let record = ancillary.get_or_insert_with(|| SocketAncillary {
                    rights: Vec::new(),
                    credentials: None,
                });
                if record.credentials.is_none() {
                    record.credentials = Some(credentials);
                }
            }
            state.datagram_bytes += message_len;
            state.datagrams.push_back(UnixDatagram {
                bytes: packet_bytes
                    .take()
                    .expect("AF_UNIX datagram payload queued exactly once"),
                ancillary: ancillary.take(),
                source: source.clone(),
            });
            drop(state);
            target.datagram_read_waker.wake();
            Poll::Ready(Ok(message_len))
        })
        .await
    }

    pub async fn recv_datagram(
        &self,
        bytes: &mut [u8],
        peek: bool,
        dontwait: bool,
    ) -> Result<UnixDatagramRecv, SysError> {
        if self.inner.kind != SocketType::DGRAM {
            return Err(SysError::EOPNOTSUPP);
        }
        let nonblocking = dontwait || self.inner.nonblocking.load(Ordering::Acquire);
        poll_fn(|cx| {
            let mut state = self.inner.state.lock();
            if let Some(packet) = state.datagrams.front() {
                let copied = bytes.len().min(packet.bytes.len());
                bytes[..copied].copy_from_slice(&packet.bytes[..copied]);
                let message_len = packet.bytes.len();
                let source = packet.source.clone();
                if peek {
                    return Poll::Ready(Ok(UnixDatagramRecv {
                        copied,
                        message_len,
                        ancillary: packet.ancillary.clone().into_iter().collect(),
                        source,
                    }));
                }
                let mut packet = state.datagrams.pop_front().unwrap();
                state.datagram_bytes = state.datagram_bytes.saturating_sub(message_len);
                let ancillary = packet.ancillary.take().into_iter().collect();
                drop(state);
                self.inner.datagram_write_waker.wake();
                return Poll::Ready(Ok(UnixDatagramRecv {
                    copied,
                    message_len,
                    ancillary,
                    source,
                }));
            }
            if state.read_shutdown {
                return Poll::Ready(Err(SysError::ENOTCONN));
            }
            if nonblocking {
                return Poll::Ready(Err(SysError::EAGAIN));
            }
            self.inner.datagram_read_waker.register(cx.waker());
            Poll::Pending
        })
        .await
    }
}

impl Drop for UnixSocket {
    fn drop(&mut self) {
        // `inner` may temporarily have strong references held by an in-flight
        // sender or poll snapshot.  Those are not open file descriptions and
        // must not postpone close semantics, so teardown is keyed to dropping
        // UnixSocket itself rather than Arc::strong_count(inner).
        let address = {
            let mut state = self.inner.state.lock();
            state.read_shutdown = true;
            state.write_shutdown = true;
            state.listening = false;
            state.pending.clear();
            state.datagrams.clear();
            state.datagram_bytes = 0;
            state.connection.take();
            state.binding.take().or_else(|| state.local.clone())
        };
        if let Some(address) = address {
            let mut names = registry().lock();
            release_owned_registry_entry(
                &mut names,
                self.inner.namespace.id(),
                &address,
                &self.inner,
            );
        }
        self.inner.accept_waker.wake();
        self.inner.connect_waker.wake();
        self.inner.datagram_read_waker.wake();
        self.inner.datagram_write_waker.wake();
    }
}
