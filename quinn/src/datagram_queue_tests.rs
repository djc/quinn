//! Regression tests for bounded preauthentication datagram queues.
//! Drivers are parked to make admission and permit ownership observable. Real sockets
//! still carry handshakes and application traffic; injected RecvMeta batches exercise GRO.

use std::collections::VecDeque;

use super::*;

#[tokio::test]
async fn admission_releases_permits_on_handling_and_cancellation() {
    let _guard = subscribe();
    let (fixture, client, server) = Fixture::new(1, 0).await;
    let (_, endpoint_capacity, capacity) = fixture.server.datagram_backlog();
    fixture.flood(capacity * 4).await;
    let stats = fixture.server.stats();
    assert_eq!(fixture.server.datagram_backlog().0, capacity);
    assert!(stats.dropped_conn_datagrams > 0);
    assert_eq!(stats.dropped_endpoint_datagrams, 0);
    assert_eq!(stats.peak_conn_datagram_backlog as usize, capacity);
    assert!(stats.peak_datagram_backlog as usize <= endpoint_capacity);

    drain(&fixture.parking, &fixture.server).await;
    with_drivers(
        &fixture.parking,
        None,
        transfer(&client, &server, b"after flood"),
    )
    .await;

    fixture.flood(64).await;
    assert!(fixture.server.datagram_backlog().0 > 0);
    fixture.parking.cancel();
    // Application handles remain alive while cancellation releases queued permits.
    assert_eq!(fixture.server.datagram_backlog().0, 0);
    drop((client, server));
}

#[tokio::test]
async fn failed_channel_sends_release_permits() {
    let _guard = subscribe();
    let (fixture, _client, _server) = Fixture::new(1, 0).await;
    fixture.parking.cancel();
    assert_eq!(fixture.server.datagram_backlog().0, 0);
    let failed = fixture.server.failed_datagram_sends();
    let processed = fixture.server.processed_datagrams();
    let before = fixture.server.stats();
    let (_, _, capacity) = fixture.server.datagram_backlog();
    fixture.flood(capacity * 2).await;
    let after = fixture.server.stats();
    assert!(fixture.server.failed_datagram_sends() - failed >= capacity * 2);
    assert_eq!(
        fixture.server.failed_datagram_sends() - failed,
        fixture.server.processed_datagrams() - processed,
        "every routed packet must fail at the channel, not at admission"
    );
    assert_eq!(after.dropped_conn_datagrams, before.dropped_conn_datagrams);
    assert_eq!(
        after.dropped_endpoint_datagrams,
        before.dropped_endpoint_datagrams
    );
    assert_eq!(fixture.server.datagram_backlog().0, 0);
}

#[tokio::test]
async fn two_full_gro_envelopes_are_admitted() {
    let _guard = subscribe();
    const SEGMENTS: usize = 64;
    let (fixture, _client, _server) = Fixture::new(SEGMENTS, 0).await;
    // Exclude late handshake ACKs/MTU probes from the exact-capacity assertion.
    fixture.inject_queue.lock().unwrap().injected_only = true;
    drain(&fixture.parking, &fixture.server).await;
    let processed = fixture.server.processed_datagrams();
    let packets = 2 * udp::BATCH_SIZE * SEGMENTS;
    inject(
        &fixture.inject_queue,
        fixture.client.local_addr().unwrap(),
        &short_packet(&[]),
        packets,
        SEGMENTS,
    );
    queue_settled(&fixture.inject_queue).await;
    let stats = fixture.server.stats();
    assert_eq!(fixture.server.processed_datagrams() - processed, packets);
    assert_eq!(fixture.server.datagram_backlog().0, packets);
    assert_eq!(stats.dropped_conn_datagrams, 0);
    assert_eq!(stats.dropped_endpoint_datagrams, 0);
    assert_eq!(stats.peak_conn_datagram_backlog as usize, packets);
}

#[tokio::test]
async fn endpoint_budget_is_shared_across_connections() {
    let _guard = subscribe();
    let (fixture, client, server) = Fixture::new(1, 0).await;
    let mut connections = vec![(client, server)];
    let mut clients = vec![fixture.client.clone()];
    let (_, endpoint_capacity, capacity) = fixture.server.datagram_backlog();
    for _ in 0..endpoint_capacity / capacity {
        let client = fixture.new_client();
        connections.push(connect(&fixture.parking, &fixture.server, &client).await);
        clients.push(client);
    }
    assert!(clients.len() * capacity > endpoint_capacity);
    // Freeze real traffic and clear handshake residue so endpoint admission is exact.
    fixture.inject_queue.lock().unwrap().injected_only = true;
    drain(&fixture.parking, &fixture.server).await;
    for client in &clients {
        inject(
            &fixture.inject_queue,
            client.local_addr().unwrap(),
            &short_packet(&[]),
            capacity,
            1,
        );
    }
    queue_settled(&fixture.inject_queue).await;
    let stats = fixture.server.stats();
    assert_eq!(fixture.server.datagram_backlog().0, endpoint_capacity);
    assert!(stats.dropped_endpoint_datagrams > 0);
    assert_eq!(stats.dropped_conn_datagrams, 0);
    assert_eq!(stats.peak_datagram_backlog as usize, endpoint_capacity);
    assert!(stats.peak_conn_datagram_backlog as usize <= capacity);
    drain(&fixture.parking, &fixture.server).await;
    drop((connections, clients));
}

#[tokio::test]
async fn endpoint_close_reaches_a_full_queue_and_completes_driver() {
    let _guard = subscribe();
    let (fixture, client, server) = Fixture::new(1, 0).await;
    let (_, _, capacity) = fixture.server.datagram_backlog();
    fixture.flood(capacity + 64).await;
    assert_eq!(fixture.server.datagram_backlog().0, capacity);
    fixture.server.close(42u32.into(), b"queue full");
    let reason = with_drivers(&fixture.parking, None, server.closed()).await;
    assert!(matches!(reason, crate::ConnectionError::LocallyClosed));
    client.close(0u32.into(), b"done");
    fixture.finish_driver().await;
}

#[tokio::test]
async fn rebind_reaches_a_full_queue_and_replaces_sender() {
    let _guard = subscribe();
    let (fixture, client, server) = Fixture::new(1, 0).await;
    let (_, _, capacity) = fixture.server.datagram_backlog();
    fixture.flood(capacity + 64).await;
    assert_eq!(fixture.server.datagram_backlog().0, capacity);
    let socket = test_socket(1, 0);
    let send = socket.send.clone();
    fixture.server.rebind_abstract(socket.socket).unwrap();
    drain(&fixture.parking, &fixture.server).await;
    let before = send.attempts.load(Ordering::SeqCst);
    server.close(0u32.into(), b"after rebind");
    with_drivers(
        &fixture.parking,
        None,
        wait_until(|| send.attempts.load(Ordering::SeqCst) > before),
    )
    .await;
    client.close(0u32.into(), b"done");
}

#[tokio::test]
async fn rebind_grows_limits_while_preserving_held_permits() {
    let _guard = subscribe();
    let (fixture, _client, _server) = Fixture::new(1, 0).await;
    fixture.inject_queue.lock().unwrap().injected_only = true;
    drain(&fixture.parking, &fixture.server).await;
    fixture.flood(64).await;
    let (held, old_endpoint, old_connection) = fixture.server.datagram_backlog();
    assert_eq!(held, 64);

    // Each 16-segment meta fits even in the original socket's receive buffer.
    // On Linux the full envelope exceeds the old 256-datagram connection limit.
    const SEGMENTS: usize = 16;
    let socket = test_socket(SEGMENTS, 0);
    socket.queue.lock().unwrap().injected_only = true;
    fixture.server.rebind_abstract(socket.socket).unwrap();
    let (backlog, endpoint_capacity, connection_capacity) = fixture.server.datagram_backlog();
    assert_eq!(backlog, held, "growing budgets must preserve held permits");
    let envelope = udp::BATCH_SIZE * SEGMENTS;
    assert!(connection_capacity >= old_connection.max(2 * envelope));
    assert!(endpoint_capacity >= old_endpoint.max(8 * envelope));
    inject(
        &socket.queue,
        fixture.client.local_addr().unwrap(),
        &short_packet(&[]),
        envelope,
        SEGMENTS,
    );
    queue_settled(&socket.queue).await;
    assert_eq!(fixture.server.datagram_backlog().0, held + envelope);
    assert_eq!(fixture.server.stats().dropped_conn_datagrams, 0);
    assert_eq!(fixture.server.stats().dropped_endpoint_datagrams, 0);

    // Shrinking socket capabilities must not revoke queued permits or wrap counters.
    let smaller = test_socket(1, 0);
    smaller.queue.lock().unwrap().injected_only = true;
    fixture.server.rebind_abstract(smaller.socket).unwrap();
    assert_eq!(
        fixture.server.datagram_backlog(),
        (held + envelope, endpoint_capacity, connection_capacity)
    );
    drain(&fixture.parking, &fixture.server).await;
}

#[tokio::test]
async fn transmit_failure_ends_driver_and_releases_permits() {
    let _guard = subscribe();
    let (fixture, client, server) = Fixture::new(1, 0).await;
    let (_, _, capacity) = fixture.server.datagram_backlog();
    fixture.flood(capacity + 32).await;
    assert_eq!(fixture.server.datagram_backlog().0, capacity);
    fixture.send.fail.store(true, Ordering::SeqCst);
    server.close(0u32.into(), b"transmit failure");
    fixture.finish_driver().await;
    assert!(fixture.send.failures.load(Ordering::SeqCst) > 0);
    drop((client, server));
}

#[tokio::test]
async fn transmit_panic_releases_permits_without_aborting() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let (fixture, _client, server) = Fixture::new(1, 0).await;
    let server_clone = server.clone();
    fixture.inject_queue.lock().unwrap().injected_only = true;
    let (_, _, capacity) = fixture.server.datagram_backlog();
    fixture.flood(capacity).await;
    assert_eq!(fixture.server.datagram_backlog().0, capacity);
    fixture.send.panic_on_send.store(true, Ordering::SeqCst);
    server.close(0u32.into(), b"transmit panic");

    // Poll outside the parking mutex so only the connection state becomes poisoned.
    // The full queue exceeds the cooperative receive budget, leaving permits queued
    // when the sender panics and the async task drops its driver during unwinding.
    let mut driver = fixture.parking.parked.lock().unwrap().pop().unwrap();
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut cx = Context::from_waker(Waker::noop());
        driver.as_mut().poll(&mut cx)
    }));
    drop(driver);
    let backlog = fixture.server.datagram_backlog().0;

    // Normal application access still rejects poisoned state. Catch any panics from
    // handle teardown separately so they do not mask the driver's behavior.
    let _ = catch_unwind(AssertUnwindSafe(|| drop(server)));
    let _ = catch_unwind(AssertUnwindSafe(|| drop(server_clone)));
    let panic = result.expect_err("the sender panic must reach the runtime boundary");
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"injected transmit panic")
    );
    assert_eq!(backlog, 0, "unwinding must release all queued permits");
}

#[tokio::test]
async fn endpoint_loss_ends_driver_and_releases_permits() {
    let _guard = subscribe();
    let (fixture, client, server) = Fixture::new(1, 0).await;
    fixture.flood(64).await;
    assert!(fixture.server.datagram_backlog().0 > 0);
    fixture.recv_failure.trigger();
    fixture.finish_driver().await;
    assert!(server.close_reason().is_some());
    drop((client, server));
}

#[tokio::test]
async fn cid_updates_and_traffic_recover_after_queue_pressure() {
    let _guard = subscribe();
    let (fixture, client, server) = Fixture::new(1, 8).await;
    with_drivers(
        &fixture.parking,
        None,
        transfer(&client, &server, b"reveal CID"),
    )
    .await;
    let (_, _, capacity) = fixture.server.datagram_backlog();
    fixture.flood(capacity + 256).await;
    assert_eq!(fixture.server.datagram_backlog().0, capacity);
    assert!(fixture.server.stats().dropped_conn_datagrams > 0);
    drain(&fixture.parking, &fixture.server).await;
    let identifiers = server.stats().frame_tx.new_connection_id;
    fixture
        .client
        .rebind(UdpSocket::bind("127.0.0.1:0").unwrap())
        .unwrap();
    with_drivers(&fixture.parking, None, async {
        transfer(&client, &server, b"after migration").await;
        wait_until(|| server.stats().frame_tx.new_connection_id > identifiers).await;
        transfer(&client, &server, b"after CID retirement").await;
    })
    .await;
}

#[tokio::test]
async fn forged_packets_from_another_address_hit_live_cid_admission() {
    let _guard = subscribe();
    let (fixture, client, server) = Fixture::new(1, 8).await;
    with_drivers(
        &fixture.parking,
        None,
        transfer(&client, &server, b"reveal CID"),
    )
    .await;
    drain(&fixture.parking, &fixture.server).await;
    let packet = fixture.packet();
    let attacker = UdpSocket::bind("127.0.0.1:0").unwrap();
    assert_ne!(
        attacker.local_addr().unwrap(),
        fixture.client.local_addr().unwrap()
    );
    let processed = fixture.server.processed_datagrams();
    let drops = fixture.server.stats().dropped_conn_datagrams;
    let (_, _, capacity) = fixture.server.datagram_backlog();
    // Send in bounded bursts and yield so kernel buffer loss cannot make the test vacuous.
    timeout(Duration::from_secs(5), async {
        while fixture.server.stats().dropped_conn_datagrams == drops {
            for _ in 0..32 {
                attacker
                    .send_to(&packet, fixture.server.local_addr().unwrap())
                    .unwrap();
            }
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    assert!(fixture.server.processed_datagrams() > processed);
    assert_eq!(fixture.server.datagram_backlog().0, capacity);
    assert_eq!(
        fixture.server.stats().peak_conn_datagram_backlog as usize,
        capacity
    );
    with_drivers(
        &fixture.parking,
        None,
        transfer(&client, &server, b"after forged packets"),
    )
    .await;
}

#[tokio::test]
async fn healthy_connection_progresses_during_flood() {
    let _guard = subscribe();
    progress_during_flood(1).await;
}

#[tokio::test]
async fn healthy_connection_progresses_during_gro_flood() {
    let _guard = subscribe();
    progress_during_flood(64).await;
}

async fn progress_during_flood(segments: usize) {
    let (fixture, victim_client, victim_server) = Fixture::new(segments, 0).await;
    let bystander = fixture.new_client();
    let (client, server) = connect(&fixture.parking, &fixture.server, &bystander).await;
    assert_eq!(fixture.parking.parked_count(), 2);
    let (_, _, capacity) = fixture.server.datagram_backlog();
    let addr = fixture.client.local_addr().unwrap();
    let packet = short_packet(&[]);
    inject(
        &fixture.inject_queue,
        addr,
        &packet,
        capacity + 64,
        segments,
    );
    queue_settled(&fixture.inject_queue).await;
    assert!(fixture.server.datagram_backlog().0 >= capacity);
    assert!(fixture.server.stats().dropped_conn_datagrams > 0);

    // select! keeps the flood running for the transfer and drops it on any exit.
    let flood = async {
        loop {
            inject(
                &fixture.inject_queue,
                addr,
                &packet,
                capacity / 4 + 16,
                segments,
            );
            sleep(Duration::from_millis(5)).await;
        }
    };
    let progress = with_drivers(&fixture.parking, Some(1), async {
        let mut send = client.open_uni().await.unwrap();
        send.write_all(&[0x3c; 32 * 1024]).await.unwrap();
        send.finish().unwrap();
        let mut recv = server.accept_uni().await.unwrap();
        for _ in 0..4 {
            let drops = fixture.server.stats().dropped_conn_datagrams;
            let processed = fixture.server.processed_datagrams();
            let injected = fixture.inject_queue.lock().unwrap().delivered_datagrams;
            let mut data = [0; 8 * 1024];
            recv.read_exact(&mut data).await.unwrap();
            assert!(data.iter().all(|&byte| byte == 0x3c));
            wait_until(|| {
                fixture.server.stats().dropped_conn_datagrams > drops
                    && fixture.server.processed_datagrams() > processed
                    && fixture.inject_queue.lock().unwrap().delivered_datagrams > injected
            })
            .await;
        }
    });
    tokio::select! {
        _ = flood => unreachable!(),
        _ = progress => {}
    }
    assert!(fixture.server.datagram_backlog().0 >= capacity);
    assert_eq!(
        fixture.server.stats().peak_conn_datagram_backlog as usize,
        capacity
    );
    drop((victim_client, victim_server, bystander));
}

struct Fixture {
    parking: Arc<ParkingRuntime>,
    server: Endpoint,
    client: Endpoint,
    client_config: ClientConfig,
    inject_queue: Arc<Mutex<InjectQueue>>,
    send: Arc<SendState>,
    recv_failure: Arc<SocketFailure>,
    sniffed_cids: Arc<Mutex<Vec<Vec<u8>>>>,
    cid_len: usize,
}

impl Fixture {
    async fn new(segments: usize, cid_len: usize) -> (Self, crate::Connection, crate::Connection) {
        let parking = Arc::new(ParkingRuntime::default());
        let server_socket = test_socket(segments, cid_len);
        let client_socket = test_socket(1, cid_len);
        let factory = EndpointFactory::new();
        let key = PrivateKeyDer::Pkcs8(factory.cert.signing_key.serialize_der().into());
        let server_config =
            crate::ServerConfig::with_single_cert(vec![factory.cert.cert.der().clone()], key)
                .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(factory.cert.cert.der().clone()).unwrap();
        let client_config = ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();
        let mut config = EndpointConfig::default();
        config.cid_generator(Arc::new(move || {
            Box::new(RandomConnectionIdGenerator::new(cid_len))
        }));
        let recv_failure = Arc::new(SocketFailure::default());
        let server = Endpoint::new_with_abstract_socket(
            config.clone(),
            Some(server_config),
            Box::new(FailingSocket {
                inner: server_socket.socket,
                failure: recv_failure.clone(),
            }),
            parking.clone(),
        )
        .unwrap();
        let client = Endpoint::new_with_abstract_socket(
            config,
            None,
            client_socket.socket,
            Arc::new(TokioRuntime),
        )
        .unwrap();
        client.set_default_client_config(client_config.clone());
        let (client_conn, server_conn) = connect(&parking, &server, &client).await;
        assert_eq!(parking.parked_count(), 1);
        (
            Self {
                parking,
                server,
                client,
                client_config,
                inject_queue: server_socket.queue,
                send: server_socket.send,
                recv_failure,
                sniffed_cids: client_socket.sniffed_cids,
                cid_len,
            },
            client_conn,
            server_conn,
        )
    }

    fn new_client(&self) -> Endpoint {
        let client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client.set_default_client_config(self.client_config.clone());
        client
    }

    fn packet(&self) -> Vec<u8> {
        if self.cid_len == 0 {
            return short_packet(&[]);
        }
        let cids = self.sniffed_cids.lock().unwrap();
        short_packet(
            cids.first()
                .expect("exchange traffic before reading the live CID"),
        )
    }

    async fn flood(&self, count: usize) {
        inject(
            &self.inject_queue,
            self.client.local_addr().unwrap(),
            &self.packet(),
            count,
            1,
        );
        queue_settled(&self.inject_queue).await;
    }

    async fn finish_driver(&self) {
        wait_until(|| {
            self.parking.poll(None);
            self.parking.parked_count() == 0
        })
        .await;
        assert_eq!(
            self.parking.completed.load(Ordering::SeqCst),
            1,
            "driver must return Poll::Ready"
        );
        assert_eq!(self.server.datagram_backlog().0, 0);
    }
}

async fn connect(
    parking: &ParkingRuntime,
    server: &Endpoint,
    client: &Endpoint,
) -> (crate::Connection, crate::Connection) {
    with_drivers(parking, None, async {
        let (client, server) = tokio::join!(
            client
                .connect(server.local_addr().unwrap(), "localhost")
                .unwrap(),
            async { server.accept().await.unwrap().await }
        );
        (client.unwrap(), server.unwrap())
    })
    .await
}

async fn transfer(client: &crate::Connection, server: &crate::Connection, data: &[u8]) {
    let mut send = client.open_uni().await.unwrap();
    send.write_all(data).await.unwrap();
    send.finish().unwrap();
    let mut recv = server.accept_uni().await.unwrap();
    assert_eq!(recv.read_to_end(data.len()).await.unwrap(), data);
}

/// Poll all drivers, or only the healthy connection while the victim stays parked.
async fn with_drivers<T>(
    parking: &ParkingRuntime,
    index: Option<usize>,
    future: impl Future<Output = T>,
) -> T {
    timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = future => result,
            _ = async {
                loop {
                    parking.poll(index);
                    sleep(Duration::from_millis(1)).await;
                }
            } => unreachable!()
        }
    })
    .await
    .expect("operation must complete while its connection driver is polled")
}

async fn wait_until(mut predicate: impl FnMut() -> bool) {
    timeout(Duration::from_secs(5), async {
        while !predicate() {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("condition must become true");
}

async fn queue_settled(queue: &Mutex<InjectQueue>) {
    wait_until(|| queue.lock().unwrap().metas.is_empty()).await;
}

async fn drain(parking: &ParkingRuntime, endpoint: &Endpoint) {
    wait_until(|| {
        parking.poll(None);
        endpoint.datagram_backlog().0 == 0
    })
    .await;
}

/// Park connection tasks after spawning the endpoint task. Tests explicitly poll or drop them.
#[derive(Default)]
struct ParkingRuntime {
    spawned: AtomicUsize,
    completed: AtomicUsize,
    parked: Mutex<Vec<Pin<Box<dyn Future<Output = ()> + Send>>>>,
}

impl std::fmt::Debug for ParkingRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParkingRuntime")
            .field("parked", &self.parked_count())
            .finish()
    }
}

impl ParkingRuntime {
    fn poll(&self, index: Option<usize>) -> usize {
        let mut parked = self.parked.lock().unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        if let Some(index) = index {
            assert!(parked[index].as_mut().poll(&mut cx).is_pending());
            return 0;
        }
        let before = parked.len();
        parked.retain_mut(|future| future.as_mut().poll(&mut cx).is_pending());
        let completed = before - parked.len();
        self.completed.fetch_add(completed, Ordering::SeqCst);
        completed
    }

    fn parked_count(&self) -> usize {
        self.parked.lock().unwrap().len()
    }

    fn cancel(&self) {
        self.parked.lock().unwrap().clear();
    }
}

impl crate::runtime::Runtime for ParkingRuntime {
    fn new_timer(&self, deadline: Instant) -> Pin<Box<dyn AsyncTimer>> {
        TokioRuntime.new_timer(deadline)
    }

    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        if self.spawned.fetch_add(1, Ordering::SeqCst) == 0 {
            TokioRuntime.spawn(future);
        } else {
            self.parked.lock().unwrap().push(future);
        }
    }

    fn wrap_udp_socket(&self, socket: UdpSocket) -> io::Result<Box<dyn AsyncUdpSocket>> {
        TokioRuntime.wrap_udp_socket(socket)
    }

    fn now(&self) -> Instant {
        TokioRuntime.now()
    }
}

fn short_packet(cid: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x40];
    packet.extend_from_slice(cid);
    packet.extend_from_slice(&[0xaa; 48]);
    packet
}

#[derive(Debug)]
struct InjectedMeta {
    data: Vec<u8>,
    remote: SocketAddr,
    stride: usize,
}

#[derive(Debug, Default)]
struct InjectQueue {
    metas: VecDeque<InjectedMeta>,
    waker: Option<Waker>,
    injected_only: bool,
    // Excludes real handshake/ACK traffic when proving that the flood is still active.
    delivered_datagrams: usize,
}

fn inject(
    queue: &Mutex<InjectQueue>,
    remote: SocketAddr,
    packet: &[u8],
    count: usize,
    segments: usize,
) {
    let mut queue = queue.lock().unwrap();
    for start in (0..count).step_by(segments) {
        queue.metas.push_back(InjectedMeta {
            data: packet.repeat(segments.min(count - start)),
            remote,
            stride: packet.len(),
        });
    }
    if let Some(waker) = queue.waker.take() {
        waker.wake();
    }
}

#[derive(Debug, Default)]
struct SendState {
    attempts: AtomicUsize,
    fail: AtomicBool,
    failures: AtomicUsize,
    panic_on_send: AtomicBool,
}

struct TestSocketSetup {
    socket: Box<dyn AsyncUdpSocket>,
    queue: Arc<Mutex<InjectQueue>>,
    send: Arc<SendState>,
    sniffed_cids: Arc<Mutex<Vec<Vec<u8>>>>,
}

fn test_socket(segments: usize, cid_len: usize) -> TestSocketSetup {
    let queue = Arc::new(Mutex::new(InjectQueue::default()));
    let send = Arc::new(SendState::default());
    let sniffed_cids = Arc::new(Mutex::new(Vec::new()));
    TestSocketSetup {
        socket: Box::new(TestSocket {
            inner: localhost_socket(),
            queue: queue.clone(),
            send: send.clone(),
            sniffed_cids: sniffed_cids.clone(),
            segments,
            cid_len,
        }),
        queue,
        send,
        sniffed_cids,
    }
}

#[derive(Debug)]
struct TestSocket {
    inner: Box<dyn AsyncUdpSocket>,
    queue: Arc<Mutex<InjectQueue>>,
    send: Arc<SendState>,
    sniffed_cids: Arc<Mutex<Vec<Vec<u8>>>>,
    segments: usize,
    cid_len: usize,
}

impl AsyncUdpSocket for TestSocket {
    fn create_sender(&self) -> Pin<Box<dyn UdpSender>> {
        Box::pin(TestSender {
            inner: self.inner.create_sender(),
            send: self.send.clone(),
            sniffed_cids: self.sniffed_cids.clone(),
            cid_len: self.cid_len,
        })
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut queue = self.queue.lock().unwrap();
        if !queue.metas.is_empty() {
            let count = bufs.len().min(queue.metas.len());
            for n in 0..count {
                let batch = queue.metas.pop_front().unwrap();
                queue.delivered_datagrams += batch.data.len() / batch.stride;
                assert!(
                    batch.data.len() <= bufs[n].len(),
                    "injected GRO data must fit the receive buffer"
                );
                bufs[n][..batch.data.len()].copy_from_slice(&batch.data);
                meta[n] = RecvMeta::default();
                meta[n].len = batch.data.len();
                meta[n].stride = batch.stride;
                meta[n].addr = batch.remote;
                meta[n].dst_ip = Some(batch.remote.ip());
            }
            return Poll::Ready(Ok(count));
        }
        queue.waker = Some(cx.waker().clone());
        if queue.injected_only {
            return Poll::Pending;
        }
        drop(queue);
        self.inner.poll_recv(cx, bufs, meta)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_receive_segments(&self) -> usize {
        self.segments
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

#[derive(Debug)]
struct TestSender {
    inner: Pin<Box<dyn UdpSender>>,
    send: Arc<SendState>,
    sniffed_cids: Arc<Mutex<Vec<Vec<u8>>>>,
    cid_len: usize,
}

impl UdpSender for TestSender {
    fn poll_send(
        mut self: Pin<&mut Self>,
        transmit: &udp::Transmit<'_>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        self.send.attempts.fetch_add(1, Ordering::SeqCst);
        assert!(
            !self.send.panic_on_send.load(Ordering::SeqCst),
            "injected transmit panic"
        );
        if self.send.fail.load(Ordering::SeqCst) {
            self.send.failures.fetch_add(1, Ordering::SeqCst);
            return Poll::Ready(Err(io::Error::other("injected transmit failure")));
        }
        if self.cid_len > 0
            && transmit.contents.len() > 1 + self.cid_len
            && transmit.contents[0] & 0x80 == 0
        {
            let cid = transmit.contents[1..1 + self.cid_len].to_vec();
            let mut seen = self.sniffed_cids.lock().unwrap();
            if !seen.contains(&cid) {
                seen.push(cid);
            }
        }
        self.inner.as_mut().poll_send(transmit, cx)
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }
}
