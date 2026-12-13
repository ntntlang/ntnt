//! Per-lookup first-contact guard using Hickory's public runtime extension point.
//! Deadlines authorize userspace UDP send / TCP connect, not NIC wire time.
//! Once contact is possible, normal replies, retries and fallback may finish.
use super::*;
use crate::stdlib::send_deadline::SendDeadline;
use hickory_resolver::{
    config::{ConnectionConfig, ProtocolConfig},
    net::runtime::{
        iocompat::AsyncIoTokioAsStd, DnsUdpSocket, RuntimeProvider, TokioHandle, TokioTime,
    },
    net::udp::UdpClientStream,
    ConnectionProvider, PoolContext, Resolver,
};
use std::{
    future::Future,
    pin::Pin,
    sync::Mutex,
    task::{ready, Context, Poll},
};

#[derive(Default)]
struct ContactState {
    started: bool,
    denied: bool,
    #[cfg(test)]
    udp_sends: usize,
    #[cfg(test)]
    udp_binds: usize,
    #[cfg(test)]
    tcp_connects: usize,
}

#[derive(Clone)]
struct Guard {
    deadline: SendDeadline,
    state: Arc<Mutex<ContactState>>,
    #[cfg(test)]
    expire_at: Option<Boundary>,
}

impl Guard {
    fn new(deadline: SendDeadline) -> Self {
        Self {
            deadline,
            state: Arc::default(),
            #[cfg(test)]
            expire_at: None,
        }
    }

    fn authorize(&self, state: &mut ContactState) -> io::Result<()> {
        if !state.started && (state.denied || self.deadline.check().is_err()) {
            state.denied = true;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "start_deadline_expired",
            ));
        }
        Ok(())
    }

    fn send_udp(&self, send: impl FnOnce() -> io::Result<usize>) -> io::Result<usize> {
        let mut state = self.state.lock().unwrap();
        self.authorize(&mut state)?;
        // No await/setup between authorization and the nonblocking syscall.
        let result = send();
        // WouldBlock proves nothing was sent. All other errors are conservatively
        // ambiguous: never relabel possible contact as a later no-send expiry.
        if !matches!(&result, Err(e) if e.kind() == io::ErrorKind::WouldBlock) {
            state.started = true;
            #[cfg(test)]
            if result.is_ok() {
                state.udp_sends += 1;
            }
        }
        result
    }

    fn connect_tcp(&self, socket: &socket2::Socket, addr: &socket2::SockAddr) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        self.authorize(&mut state)?;
        #[cfg(test)]
        {
            state.tcp_connects += 1;
        }
        let result = socket.connect(addr);
        // Connect initiation (including EINPROGRESS or an ambiguous error) can
        // emit SYN traffic. DNS framing writes are NOT the first-contact boundary.
        state.started = true;
        result
    }

    fn denied_without_contact(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.denied && !state.started
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Boundary {
    Setup,
    Bind,
    Ready,
    Connect,
}

struct GuardedUdp {
    socket: tokio::net::UdpSocket,
    guard: Guard,
}

impl DnsUdpSocket for GuardedUdp {
    type Time = TokioTime;

    fn poll_recv_from(
        &self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<(usize, SocketAddr)>> {
        <tokio::net::UdpSocket as DnsUdpSocket>::poll_recv_from(&self.socket, cx, buf)
    }

    fn poll_send_to(
        &self,
        cx: &mut Context<'_>,
        buf: &[u8],
        target: SocketAddr,
    ) -> Poll<io::Result<usize>> {
        loop {
            // Pending does not commit the window. A wake or WouldBlock retry
            // always passes through a fresh check next to try_send_to.
            ready!(self.socket.poll_send_ready(cx))?;
            #[cfg(test)]
            self.guard.reach(Boundary::Ready);
            match self.guard.send_udp(|| self.socket.try_send_to(buf, target)) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                result => return Poll::Ready(result),
            }
        }
    }
}

/// Bind the resolver's UDP socket. Hickory picks a random port in 49152-65535
/// and retries only `AddrInUse`. Windows reserves port blocks in that range
/// (Hyper-V/WinNAT exclusions) and refuses them with WSAEACCES
/// (`PermissionDenied`), which Hickory treats as fatal for the whole lookup.
/// Fall back to an OS-assigned port, which never lands in an excluded range.
/// ntnt never configures an explicit resolver bind port, so any nonzero port
/// here is Hickory's random choice.
fn bind_udp_socket(
    local: SocketAddr,
    bind: impl Fn(SocketAddr) -> io::Result<std::net::UdpSocket>,
) -> io::Result<std::net::UdpSocket> {
    match bind(local) {
        Err(error) if local.port() != 0 && error.kind() == io::ErrorKind::PermissionDenied => {
            bind(SocketAddr::new(local.ip(), 0))
        }
        result => result,
    }
}

#[derive(Clone)]
struct Provider {
    handle: TokioHandle,
    guard: Guard,
}

impl RuntimeProvider for Provider {
    type Handle = TokioHandle;
    type Timer = TokioTime;
    type Udp = GuardedUdp;
    type Tcp = AsyncIoTokioAsStd<tokio::net::TcpStream>;

    fn create_handle(&self) -> Self::Handle {
        self.handle.clone()
    }

    fn bind_udp(
        &self,
        local: SocketAddr,
        _server: SocketAddr,
    ) -> Pin<Box<dyn Send + Future<Output = io::Result<Self::Udp>>>> {
        let provider = self.clone();
        Box::pin(async move {
            // Preserve Hickory's randomized local address/port and unconnected
            // socket; its normal source/ID validation remains untouched.
            let socket = bind_udp_socket(local, std::net::UdpSocket::bind)?;
            socket.set_nonblocking(true)?;
            let socket = tokio::net::UdpSocket::from_std(socket)?;
            #[cfg(test)]
            {
                provider.guard.state.lock().unwrap().udp_binds += 1;
                provider.guard.reach(Boundary::Bind);
            }
            Ok(GuardedUdp {
                socket,
                guard: provider.guard,
            })
        })
    }

    fn connect_tcp(
        &self,
        server: SocketAddr,
        bind_addr: Option<SocketAddr>,
        timeout: Option<Duration>,
    ) -> Pin<Box<dyn Send + Future<Output = io::Result<Self::Tcp>>>> {
        let provider = self.clone();
        let connect = async move {
            let socket = socket2::Socket::new(
                socket2::Domain::for_address(server),
                socket2::Type::STREAM,
                Some(socket2::Protocol::TCP),
            )?;
            socket.set_nonblocking(true)?;
            if let Some(bind_addr) = bind_addr {
                socket.bind(&bind_addr.into())?;
            }
            socket.set_tcp_nodelay(true)?;
            let addr = server.into();
            #[cfg(test)]
            provider.guard.reach(Boundary::Connect);
            if let Err(error) = provider.guard.connect_tcp(&socket, &addr) {
                let in_progress = error.kind() == io::ErrorKind::WouldBlock;
                #[cfg(unix)]
                let in_progress = in_progress || error.raw_os_error() == Some(libc::EINPROGRESS);
                if !in_progress {
                    return Err(error);
                }
            }
            let stream = tokio::net::TcpStream::from_std(socket.into())?;
            stream.writable().await?;
            if let Some(error) = stream.take_error()? {
                return Err(error);
            }
            Ok(AsyncIoTokioAsStd(stream))
        };
        Box::pin(async move {
            // Match Hickory's default connect timeout when none was supplied.
            tokio::time::timeout(timeout.unwrap_or(Duration::from_secs(5)), connect)
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP connect timed out"))?
        })
    }
}

// Hickory 0.26 adds a second UDP retry layer. Keep one send per outer
// attempt so NTNT's retries option remains the sole retry budget.
#[derive(Clone)]
struct Connector(Provider);

impl ConnectionProvider for Connector {
    type Conn = <Provider as ConnectionProvider>::Conn;
    type FutureConn = <Provider as ConnectionProvider>::FutureConn;
    type RuntimeProvider = Provider;

    fn new_connection(
        &self,
        ip: IpAddr,
        config: &ConnectionConfig,
        cx: &PoolContext,
    ) -> Result<Self::FutureConn, NetError> {
        if !matches!(&config.protocol, ProtocolConfig::Udp) {
            return self.0.new_connection(ip, config, cx);
        }
        let server = SocketAddr::new(ip, config.port);
        let timeout = cx.options.timeout;
        let os_port_selection = cx.options.os_port_selection;
        let avoid_local_ports = cx.options.avoid_local_udp_ports.clone();
        let bind_addr = config.bind_addr;
        let provider = self.0.clone();
        Ok(Box::pin(async move {
            Ok(UdpClientStream::builder(server, provider)
                .with_timeout(Some(timeout))
                .with_os_port_selection(os_port_selection)
                .avoid_local_ports(avoid_local_ports)
                .with_bind_addr(bind_addr)
                .with_max_retries(1)
                .exchange())
        }))
    }

    fn runtime_provider(&self) -> &Provider {
        &self.0
    }
}

pub(super) fn lookup(
    name: &str,
    kind: DnsRecordType,
    opts: Option<&HashMap<String, Value>>,
    deadline: SendDeadline,
) -> Result<Vec<DnsAnswer>, String> {
    let (config, resolver_opts) = super::dns_resolver_options(opts)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to initialize DNS resolver: {}", e))?;
    runtime.block_on(lookup_with_config(
        config,
        resolver_opts,
        Guard::new(deadline),
        name,
        kind,
    ))
}

async fn lookup_with_config(
    config: ResolverConfig,
    opts: ResolverOpts,
    guard: Guard,
    name: &str,
    kind: DnsRecordType,
) -> Result<Vec<DnsAnswer>, String> {
    let provider = Provider {
        handle: TokioHandle::default(),
        guard: guard.clone(),
    };
    let resolver = Resolver::builder_with_config(config, Connector(provider))
        .with_options(opts)
        .build()
        .map_err(|e| format!("failed to initialize DNS resolver: {}", e))?;
    #[cfg(test)]
    guard.reach(Boundary::Setup);
    let result = resolver.lookup(name, kind.hickory_type()).await;
    // Hickory can aggregate/drop I/O error text. Consult per-operation state
    // before its normal no-record translation, without rejecting local answers.
    if result.is_err() && guard.denied_without_contact() {
        return Err("start_deadline_expired".into());
    }
    super::dns_lookup_result(result, name, kind)
}

/// Reverse lookup through the same runtime provider as forward lookups, so it
/// gets the same socket handling (including the Windows excluded-port fallback).
pub(super) fn reverse(
    ip: IpAddr,
    opts: Option<&HashMap<String, Value>>,
) -> Result<Vec<String>, String> {
    let (config, resolver_opts) = super::dns_resolver_options(opts)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to initialize DNS resolver: {}", e))?;
    let provider = Provider {
        handle: TokioHandle::default(),
        guard: Guard::new(SendDeadline::parse(None)?),
    };
    let resolver = Resolver::builder_with_config(config, Connector(provider))
        .with_options(resolver_opts)
        .build()
        .map_err(|e| format!("failed to initialize DNS resolver: {}", e))?;
    super::dns_reverse_result(runtime.block_on(resolver.reverse_lookup(ip)), ip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_resolver::{
        config::{ConnectionConfig, NameServerConfig, ResolveHosts},
        proto::{
            op::Message,
            rr::{
                rdata::{A, AAAA, NS, SRV},
                Name, RData, Record,
            },
        },
    };
    use std::sync::atomic::{AtomicI64, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UdpSocket};

    const HANG_GUARD: Duration = Duration::from_secs(60);

    // Hickory uses Tokio timers for transport timeouts. Keep paused time from
    // auto-advancing while the OS is delivering real loopback I/O. Only the
    // dropped-query fixture advances the resolver clock.
    fn run(test: impl Future<Output = ()>) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (done, wait) = std::sync::mpsc::channel::<()>();
            let watchdog = tokio::task::spawn_blocking(move || wait.recv_timeout(HANG_GUARD));
            tokio::select! {
                _ = watchdog => panic!("DNS fixture stalled"),
                () = test => drop(done),
            }
        });
    }

    impl Guard {
        fn controlled() -> Self {
            let mut deadline = SendDeadline::parse(Some(&HashMap::from([
                ("start_deadline_ms".into(), Value::Int(1)),
                ("start_monotonic_deadline_ms".into(), Value::Int(1)),
            ])))
            .unwrap();
            deadline.test_now_ms = Some(Arc::new(AtomicI64::new(0)));
            Self::new(deadline)
        }

        fn expire(&self) {
            self.deadline
                .test_now_ms
                .as_ref()
                .unwrap()
                .store(2, Ordering::SeqCst);
        }

        pub(super) fn reach(&self, stage: Boundary) {
            if self.expire_at == Some(stage) {
                self.expire();
            }
        }

        // At the syscall boundary, not a snapshot of a slower receiver thread.
        fn contacts(&self) -> (usize, usize) {
            let state = self.state.lock().unwrap();
            (state.udp_sends, state.tcp_connects)
        }
    }

    fn answer(query: &[u8], truncated: bool) -> Vec<u8> {
        let q = Message::from_vec(query).unwrap();
        let mut r = Message::response(q.metadata.id, q.metadata.op_code);
        r.metadata.recursion_desired = true;
        r.metadata.recursion_available = true;
        r.metadata.truncation = truncated;
        for query in &q.queries {
            r.add_query(query.clone());
            if !truncated {
                let target = Name::from_ascii("target.fixture.example.").unwrap();
                let data = match query.query_type() {
                    RecordType::NS => RData::NS(NS(target.clone())),
                    RecordType::SRV => RData::SRV(SRV::new(0, 0, 443, target.clone())),
                    _ => RData::A(A::new(192, 0, 2, 7)),
                };
                r.add_answer(Record::from_rdata(query.name().clone(), 60, data));
                if matches!(query.query_type(), RecordType::NS | RecordType::SRV) {
                    r.add_additional(Record::from_rdata(
                        target.clone(),
                        60,
                        RData::A(A::new(192, 0, 2, 7)),
                    ));
                    r.add_authority(Record::from_rdata(
                        target,
                        60,
                        RData::AAAA(AAAA("2001:db8::7".parse().unwrap())),
                    ));
                    r.add_additional(Record::from_rdata(
                        Name::from_ascii("unrelated.example.").unwrap(),
                        60,
                        RData::A(A::new(203, 0, 113, 99)),
                    ));
                }
            }
        }
        r.to_vec().unwrap()
    }
    // UDP and TCP listen on independent OS-assigned ports. Windows keeps
    // separate per-protocol exclusion ranges, so a port assigned for TCP may
    // be forbidden for UDP; the resolver config names each address anyway.
    struct Fixture {
        udp: UdpSocket,
        tcp: TcpListener,
    }

    impl Fixture {
        async fn new() -> Self {
            Self {
                udp: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
                tcp: TcpListener::bind("127.0.0.1:0").await.unwrap(),
            }
        }

        fn options(&self, tcp_only: bool) -> (ResolverConfig, ResolverOpts) {
            let mut config = ResolverConfig::default();
            let mut connections = Vec::new();
            if !tcp_only {
                let mut udp = ConnectionConfig::udp();
                udp.port = self.udp.local_addr().unwrap().port();
                connections.push(udp);
            }
            let mut tcp = ConnectionConfig::tcp();
            tcp.port = self.tcp.local_addr().unwrap().port();
            connections.push(tcp);
            // UDP and TCP are transports of the same server, including fallback.
            config.add_name_server(NameServerConfig::new(
                self.udp.local_addr().unwrap().ip(),
                true,
                connections,
            ));
            let mut opts = ResolverOpts::default();
            opts.timeout = HANG_GUARD;
            opts.attempts = 1;
            opts.num_concurrent_reqs = 1;
            opts.use_hosts_file = ResolveHosts::Never;
            (config, opts)
        }

        async fn datagram(&self) -> (Vec<u8>, SocketAddr) {
            let mut query = vec![0; 4096];
            let (n, peer) = self.udp.recv_from(&mut query).await.unwrap();
            assert!(peer.ip().is_loopback());
            query.truncate(n);
            (query, peer)
        }

        async fn reply_udp(&self, guard: &Guard, truncated: bool) {
            let (query, peer) = self.datagram().await;
            guard.expire();
            self.udp
                .send_to(&answer(&query, truncated), peer)
                .await
                .unwrap();
        }

        async fn reply_tcp(&self, guard: &Guard) {
            let (mut stream, peer) = self.tcp.accept().await.unwrap();
            assert!(peer.ip().is_loopback());
            let mut query = vec![0; stream.read_u16().await.unwrap() as usize];
            stream.read_exact(&mut query).await.unwrap();
            guard.expire();
            let reply = answer(&query, false);
            stream.write_u16(reply.len() as u16).await.unwrap();
            stream.write_all(&reply).await.unwrap();
        }

        async fn drop_first(&self, guard: &Guard, timeout: Duration) {
            let (query, _) = self.datagram().await;
            Message::from_vec(&query).unwrap();
            guard.expire();
            // Drive Hickory's inner retransmission timer separately. Jumping
            // straight to the outer timeout can cancel a second socket before
            // it ever becomes writable, hiding an unintended retry.
            let checkpoint = tokio::time::sleep(timeout / 3);
            tokio::join!(biased; checkpoint, tokio::time::advance(timeout / 2));
            tokio::time::advance(timeout).await;
        }
    }

    #[test]
    fn dns_deadline_expires_before_first_contact() {
        run(async {
            for (tcp_only, boundary) in [
                (false, Boundary::Setup),
                (true, Boundary::Setup),
                (false, Boundary::Bind),
                (false, Boundary::Ready),
                (true, Boundary::Connect),
            ] {
                let fixture = Fixture::new().await;
                let (config, opts) = fixture.options(tcp_only);
                let mut guard = Guard::controlled();
                guard.expire_at = Some(boundary);
                let result = lookup_with_config(
                    config,
                    opts,
                    guard.clone(),
                    "fixture.example.",
                    DnsRecordType::parse("A").unwrap(),
                )
                .await;
                assert_eq!(
                    result.unwrap_err(),
                    "start_deadline_expired",
                    "{boundary:?}"
                );
                assert!(guard.denied_without_contact());
                assert_eq!(guard.contacts(), (0, 0), "{boundary:?}");
            }
        });
    }

    #[test]
    fn dns_deadline_allows_late_reply_tcp_fallback_and_retry() {
        run(async {
            for (tcp_only, truncated, drop_first, expected) in [
                (false, false, false, (1, 0)),
                (false, true, false, (1, 1)),
                (true, false, false, (0, 1)),
                (false, false, true, (2, 0)),
            ] {
                let fixture = Fixture::new().await;
                let (config, opts) = fixture.options(tcp_only);
                let guard = Guard::controlled();
                let timeout = opts.timeout;
                let lookup = lookup_with_config(
                    config,
                    opts,
                    guard.clone(),
                    "fixture.example.",
                    DnsRecordType::parse("A").unwrap(),
                );
                let serve = async {
                    if drop_first {
                        fixture.drop_first(&guard, timeout).await;
                    }
                    if !tcp_only {
                        fixture.reply_udp(&guard, truncated).await;
                    }
                    if truncated || tcp_only {
                        fixture.reply_tcp(&guard).await;
                    }
                };
                tokio::pin!(lookup);
                tokio::select! {
                    biased;
                    () = serve => {},
                    result = &mut lookup => panic!("lookup finished before expected {expected:?} exchange: {result:?}"),
                }
                let answers = lookup.await.unwrap();
                assert!(guard.deadline.check().is_err());
                assert_eq!(guard.contacts(), expected);
                assert_eq!(answers.len(), 1);
                assert_eq!(answers[0].value, "192.0.2.7");
                assert_eq!(answers[0].record_type, "A");
                assert_eq!(answers[0].ttl, 60);
            }
        });
    }

    #[test]
    fn udp_bind_falls_back_from_windows_excluded_port() {
        // Simulate a Windows excluded port range: every explicit port is
        // refused with WSAEACCES; only an OS-assigned port binds.
        let attempts = std::cell::RefCell::new(Vec::new());
        let socket = bind_udp_socket("127.0.0.1:50123".parse().unwrap(), |addr| {
            attempts.borrow_mut().push(addr.port());
            if addr.port() != 0 {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            std::net::UdpSocket::bind(addr)
        })
        .expect("falls back to an OS-assigned port");
        assert_eq!(*attempts.borrow(), vec![50123, 0]);
        assert_ne!(socket.local_addr().unwrap().port(), 0);
        // Other failures are not masked.
        let error = bind_udp_socket("127.0.0.1:50124".parse().unwrap(), |_| {
            Err(io::Error::from(io::ErrorKind::AddrNotAvailable))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrNotAvailable);
    }

    #[test]
    fn denied_udp_fallback_does_not_mask_os_assignment_failure() {
        let attempts = std::cell::Cell::new(0);
        let error = bind_udp_socket("127.0.0.1:55000".parse().unwrap(), |_| {
            attempts.set(attempts.get() + 1);
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(attempts.get(), 2);
    }

    #[test]
    fn udp_bind_errors_other_than_reserved_port_denial_are_not_hidden() {
        for kind in [io::ErrorKind::AddrInUse, io::ErrorKind::AddrNotAvailable] {
            let attempts = std::cell::Cell::new(0);
            let error = bind_udp_socket("127.0.0.1:55000".parse().unwrap(), |_| {
                attempts.set(attempts.get() + 1);
                Err(io::Error::from(kind))
            })
            .unwrap_err();
            assert_eq!(error.kind(), kind);
            assert_eq!(attempts.get(), 1);
        }
    }

    #[test]
    fn dns_deadline_pending_readiness_does_not_latch() {
        use std::task::Waker;
        // Register the socket without driving the current-thread I/O driver.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let guard = Guard::controlled();
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let target = peer.local_addr().unwrap();
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_nonblocking(true).unwrap();
        let socket = GuardedUdp {
            socket: UdpSocket::from_std(socket).unwrap(),
            guard: guard.clone(),
        };
        let mut cx = Context::from_waker(Waker::noop());
        assert!(socket.poll_send_to(&mut cx, b"query", target).is_pending());
        assert!(!guard.state.lock().unwrap().started);
        guard.expire();
        let result = runtime.block_on(async {
            tokio::time::timeout(
                HANG_GUARD,
                std::future::poll_fn(|cx| socket.poll_send_to(cx, b"query", target)),
            )
            .await
            .unwrap()
        });
        assert_eq!(result.unwrap_err().to_string(), "start_deadline_expired");
        assert_eq!(guard.contacts(), (0, 0));
    }

    #[test]
    fn dns_deadline_would_block_rechecks_but_ambiguous_error_commits() {
        let guard = Guard::controlled();
        assert_eq!(
            guard
                .send_udp(|| Err(io::ErrorKind::WouldBlock.into()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(!guard.state.lock().unwrap().started);
        guard.expire();
        assert_eq!(
            guard
                .send_udp(|| panic!("expired retry sent"))
                .unwrap_err()
                .to_string(),
            "start_deadline_expired"
        );
        assert!(guard.denied_without_contact());

        let guard = Guard::controlled();
        assert!(guard
            .send_udp(|| Err(io::ErrorKind::ConnectionRefused.into()))
            .is_err());
        guard.expire();
        assert_eq!(guard.send_udp(|| Ok(1)).unwrap(), 1);
        assert!(!guard.denied_without_contact());
    }

    #[test]
    fn dns_deadline_tcp_bind_failure_has_no_contact() {
        run(async {
            let fixture = Fixture::new().await;
            let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let guard = Guard::controlled();
            let provider = Provider {
                handle: TokioHandle::default(),
                guard: guard.clone(),
            };
            let result = provider
                .connect_tcp(
                    fixture.tcp.local_addr().unwrap(),
                    Some(occupied.local_addr().unwrap()),
                    Some(HANG_GUARD),
                )
                .await;
            assert!(result.is_err(), "the requested local bind must be honored");
            assert!(!guard.state.lock().unwrap().started);
            assert!(!guard.denied_without_contact());
            assert_eq!(guard.contacts(), (0, 0));
        });
    }

    #[test]
    fn dns_deadline_tcp_initiation_commits_before_dns_write() {
        run(async {
            let fixture = Fixture::new().await;
            let guard = Guard::controlled();
            let provider = Provider {
                handle: TokioHandle::default(),
                guard: guard.clone(),
            };
            let stream = provider
                .connect_tcp(fixture.tcp.local_addr().unwrap(), None, None)
                .await
                .unwrap();
            let (mut peer, _) = fixture.tcp.accept().await.unwrap();
            guard.expire();
            assert!(guard.state.lock().unwrap().started);
            assert!(!guard.denied_without_contact());
            assert_eq!(guard.contacts(), (0, 1));
            assert_eq!(guard.send_udp(|| Ok(1)).unwrap(), 1);
            drop(stream);
            assert_eq!(
                peer.read(&mut [0]).await.unwrap(),
                0,
                "unexpected DNS bytes"
            );
        });
    }

    #[test]
    fn dns_deadline_either_clock_denies_but_local_and_cached_answers_work() {
        run(async {
            let fixture = Fixture::new().await;
            let (config, opts) = fixture.options(false);
            for key in ["start_deadline_ms", "start_monotonic_deadline_ms"] {
                let mut values = HashMap::from([
                    ("start_deadline_ms".into(), Value::Int(i64::MAX)),
                    ("start_monotonic_deadline_ms".into(), Value::Int(i64::MAX)),
                ]);
                values.insert(key.into(), Value::Int(0));
                let deadline = SendDeadline::parse(Some(&values)).unwrap();
                for name in ["uncached.example.", "localhost."] {
                    let guard = Guard::new(deadline.clone());
                    let result = lookup_with_config(
                        config.clone(),
                        opts.clone(),
                        guard.clone(),
                        name,
                        DnsRecordType::parse("A").unwrap(),
                    )
                    .await;
                    if name == "localhost." {
                        assert_eq!(result.unwrap()[0].value, "127.0.0.1");
                    } else {
                        assert_eq!(result.unwrap_err(), "start_deadline_expired");
                    }
                    assert_eq!(guard.contacts(), (0, 0));
                }
            }
            let guard = Guard::controlled();
            let provider = Provider {
                handle: TokioHandle::default(),
                guard: guard.clone(),
            };
            let resolver = Resolver::builder_with_config(config, Connector(provider))
                .with_options(opts)
                .build()
                .unwrap();
            let (first, ()) = tokio::join!(
                resolver.lookup("cached.example.", RecordType::A),
                fixture.reply_udp(&guard, false)
            );
            let first = first.unwrap();
            assert_eq!(guard.contacts(), (1, 0));
            assert!(guard.deadline.check().is_err());
            // Keep the populated resolver cache but start a new operation.
            *guard.state.lock().unwrap() = ContactState::default();
            let cached = resolver
                .lookup("cached.example.", RecordType::A)
                .await
                .unwrap();
            assert_eq!(first.answers(), cached.answers());
            assert_eq!(guard.contacts(), (0, 0));
            assert!(!guard.denied_without_contact());
        });
    }

    #[test]
    fn dns_deadline_retries_and_none_options_are_compatible() {
        assert!(!SendDeadline::parse(None).unwrap().is_configured());
        assert!(!SendDeadline::parse(Some(&HashMap::from([
            ("start_deadline_ms".into(), Value::none()),
            ("start_monotonic_deadline_ms".into(), Value::none()),
        ])))
        .unwrap()
        .is_configured());
        assert_eq!(dns_resolver_options(None).unwrap().1.attempts, 1);
        for retries in [0, 1, 2] {
            assert_eq!(
                dns_resolver_options(Some(&HashMap::from([(
                    "retries".into(),
                    Value::Int(retries)
                )])))
                .unwrap()
                .1
                .attempts,
                retries as usize
            );
        }
        for value in [
            Value::Int(-1),
            Value::Int(3),
            Value::Bool(true),
            Value::Float(1.0),
            Value::String("0".into()),
        ] {
            for guarded in [false, true] {
                let mut opts = HashMap::from([("retries".into(), value.clone())]);
                if guarded {
                    opts.insert("start_deadline_ms".into(), Value::Int(i64::MAX));
                }
                let result = dns_lookup_fn(&[
                    Value::String("localhost.".into()),
                    Value::String("A".into()),
                    Value::Map(opts),
                ])
                .unwrap();
                assert!(matches!(result, Value::EnumValue {variant, ..} if variant == "Err"));
            }
        }
    }

    #[test]
    fn dns_compat_preserves_referenced_ns_and_srv_addresses() {
        run(async {
            for kind in ["NS", "SRV"] {
                let fixture = Fixture::new().await;
                let (config, opts) = fixture.options(false);
                let guard = Guard::controlled();
                let (answers, ()) = tokio::join!(
                    lookup_with_config(
                        config,
                        opts,
                        guard.clone(),
                        "fixture.example.",
                        DnsRecordType::parse(kind).unwrap()
                    ),
                    fixture.reply_udp(&guard, false)
                );
                let answers = answers.unwrap();
                assert_eq!(
                    answers.len(),
                    3,
                    "missing {kind} related records: {answers:?}"
                );
                assert_eq!(answers[0].record_type, kind);
                for (record_type, value) in [("A", "192.0.2.7"), ("AAAA", "2001:db8::7")] {
                    assert!(
                        answers
                            .iter()
                            .any(|answer| answer.record_type == record_type
                                && answer.value == value
                                && answer.name == "target.fixture.example."
                                && answer.ttl == 60),
                        "missing {record_type} glue for {kind}: {answers:?}"
                    );
                }
                assert!(answers
                    .iter()
                    .all(|answer| answer.name != "unrelated.example."));
            }
        });
    }

    #[test]
    fn dns_deadline_retries_zero_sends_once_on_loss() {
        run(async {
            let fixture = Fixture::new().await;
            let (config, mut opts) = fixture.options(false);
            opts.attempts =
                dns_resolver_options(Some(&HashMap::from([("retries".into(), Value::Int(0))])))
                    .unwrap()
                    .1
                    .attempts;
            let guard = Guard::controlled();
            let timeout = opts.timeout;
            let (result, ()) = tokio::join!(
                biased;
                lookup_with_config(
                    config,
                    opts,
                    guard.clone(),
                    "fixture.example.",
                    DnsRecordType::parse("A").unwrap()
                ),
                fixture.drop_first(&guard, timeout)
            );
            assert_eq!(guard.state.lock().unwrap().udp_binds, 1);
            assert_eq!(guard.contacts(), (1, 0));
            assert_ne!(result.unwrap_err(), "start_deadline_expired");
        });
    }

    #[test]
    fn dns_deadline_public_local_answers_preserve_record_maps() {
        for value in [None, Some(Value::none()), Some(Value::Int(0))] {
            let mut opts = HashMap::new();
            if let Some(value) = value {
                opts.insert("start_deadline_ms".into(), value);
            }
            let result = dns_lookup_fn(&[
                Value::String("localhost.".into()),
                Value::String("A".into()),
                Value::Map(opts),
            ])
            .unwrap();
            let Value::EnumValue {
                variant, values, ..
            } = result
            else {
                panic!("not Result")
            };
            assert_eq!(variant, "Ok");
            let Value::Array(answers) = &values[0] else {
                panic!("not Array")
            };
            let Value::Map(answer) = &answers[0] else {
                panic!("not Map")
            };
            assert_eq!(answer.len(), 4);
            assert!(matches!(&answer["type"], Value::String(s) if s == "A"));
            assert!(matches!(&answer["value"], Value::String(s) if s == "127.0.0.1"));
            assert!(matches!(&answer["name"], Value::String(s) if s == "localhost."));
            assert!(matches!(&answer["ttl"], Value::Int(n) if *n > 0));
        }
    }

    #[test]
    fn dns_deadline_rejects_malformed_both_clocks() {
        for key in ["start_deadline_ms", "start_monotonic_deadline_ms"] {
            for value in [
                Value::Int(-1),
                Value::String("1000".into()),
                Value::Float(1000.0),
                Value::Bool(true),
                Value::Unit,
            ] {
                let result = dns_lookup_fn(&[
                    Value::String("localhost.".into()),
                    Value::String("A".into()),
                    Value::Map(HashMap::from([(key.into(), value)])),
                ])
                .unwrap();
                assert!(
                    matches!(&result, Value::EnumValue { variant, values, .. }
                    if variant == "Err" && matches!(&values[0], Value::String(s) if s == &format!("{key} must be a nonnegative Int or None"))),
                    "malformed {key} accepted: {result:?}"
                );
            }
        }
    }
}
