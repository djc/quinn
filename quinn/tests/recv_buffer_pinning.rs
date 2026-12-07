#![cfg(all(
    feature = "runtime-tokio",
    any(feature = "rustls-aws-lc-rs", feature = "rustls-ring")
))]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use quinn::{ClientConfig, Connection, Endpoint, SendStream, ServerConfig};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio::{runtime::Builder, sync::watch, task::JoinHandle, time::timeout};

struct CountingAlloc;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            if new_size >= layout.size() {
                LIVE_BYTES.fetch_add(new_size - layout.size(), Ordering::Relaxed);
            } else {
                LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

struct HeapMeter {
    baseline: usize,
}

impl HeapMeter {
    fn reset(&mut self) {
        self.baseline = LIVE_BYTES.load(Ordering::Relaxed);
    }

    fn growth(&self) -> usize {
        LIVE_BYTES
            .load(Ordering::Relaxed)
            .saturating_sub(self.baseline)
    }
}

/// Serializes tests in this binary and tracks the active run's live-heap baseline.
static HEAP_METER: Mutex<HeapMeter> = Mutex::new(HeapMeter { baseline: 0 });

const TEST_TIMEOUT: Duration = Duration::from_secs(15);
const ROUNDS: usize = 48;
const PAYLOAD_LEN: usize = 1100;
const BURST_BYTES: usize = 100 * 1024;
const MAX_ALLOWED_GROWTH: usize = 512 * 1024;

struct PinningHarness {
    server: Endpoint,
    client: Endpoint,
    server_conn: Connection,
    client_conn: Connection,
    tx_noise: SendStream,
    drain_task: JoinHandle<()>,
    drained_rx: watch::Receiver<usize>,
    noise: Vec<u8>,
    expected_drained: usize,
}

impl PinningHarness {
    async fn start(datagram_receive_buffer_size: Option<usize>, meter: &mut HeapMeter) -> Self {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_der: CertificateDer<'static> = cert.cert.into();
        let key_der = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());

        let mut server_cfg =
            ServerConfig::with_single_cert(vec![cert_der.clone()], key_der.into()).unwrap();
        Arc::get_mut(&mut server_cfg.transport)
            .unwrap()
            .datagram_receive_buffer_size(datagram_receive_buffer_size);

        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert_der).unwrap();
        let client_cfg = ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();

        let server = Endpoint::server(
            server_cfg,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        )
        .unwrap();
        let addr = server.local_addr().unwrap();

        let client = Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
        client.set_default_client_config(client_cfg);

        let (server_conn, client_conn) = tokio::join!(
            async { server.accept().await.unwrap().await.unwrap() },
            async { client.connect(addr, "localhost").unwrap().await.unwrap() }
        );

        let mut tx_noise = client_conn.open_uni().await.unwrap();
        tx_noise.write_all(b"0").await.unwrap();
        let mut rx_noise = server_conn.accept_uni().await.unwrap();

        let (drained_tx, drained_rx) = watch::channel(0usize);
        let drain_task = tokio::spawn(async move {
            while let Ok(Some(chunk)) = rx_noise.read_chunk(usize::MAX, true).await {
                drained_tx.send_modify(|n| *n += chunk.bytes.len());
            }
        });

        let mut harness = Self {
            server,
            client,
            server_conn,
            client_conn,
            tx_noise,
            drain_task,
            drained_rx,
            noise: vec![0x42u8; BURST_BYTES],
            expected_drained: 1,
        };

        // Warm up initial allocations and synchronize the first burst before taking baseline.
        harness.send_and_drain_burst().await;
        meter.reset();
        harness
    }

    async fn send_and_drain_burst(&mut self) {
        self.tx_noise.write_all(&self.noise).await.unwrap();
        self.expected_drained += self.noise.len();
        let target = self.expected_drained;
        self.drained_rx
            .wait_for(|&drained| drained >= target)
            .await
            .unwrap();
    }

    async fn finish(mut self) {
        self.tx_noise.finish().unwrap();
        let _ = self.drain_task.await;
        self.server_conn.close(0u32.into(), b"done");
        self.client_conn.close(0u32.into(), b"done");
        self.server.wait_idle().await;
        self.client.wait_idle().await;
    }
}

fn assert_bounded_growth(
    name: &'static str,
    datagram_limit: Option<usize>,
    run: impl AsyncFnOnce(&mut PinningHarness, &mut HeapMeter) -> usize,
) {
    let mut meter = HEAP_METER.lock().unwrap_or_else(|e| e.into_inner());

    let rt = Builder::new_current_thread().enable_all().build().unwrap();
    let growth = rt.block_on(async {
        timeout(TEST_TIMEOUT, async {
            let mut harness = PinningHarness::start(datagram_limit, &mut meter).await;
            let growth = run(&mut harness, &mut meter).await;
            harness.finish().await;
            growth
        })
        .await
        .unwrap()
    });

    assert!(
        growth <= MAX_ALLOWED_GROWTH,
        "{name} retained {growth} bytes (limit {MAX_ALLOWED_GROWTH})"
    );
}

#[test]
fn unread_datagrams_do_not_pin_recv_batches() {
    assert_bounded_growth(
        "unread 1,100-byte datagrams",
        Some(64 * 1024),
        async |h, meter| {
            let payload = Bytes::from(vec![0x55u8; PAYLOAD_LEN]);
            for _ in 0..ROUNDS {
                h.client_conn.send_datagram(payload.clone()).unwrap();
                h.send_and_drain_burst().await;
            }

            let received = h.server_conn.stats().frame_rx.datagram as usize;
            assert!(
                received >= ROUNDS / 2,
                "too few datagrams arrived: {received}"
            );
            let growth = meter.growth();

            for _ in 0..received {
                assert_eq!(h.server_conn.read_datagram().await.unwrap(), payload);
            }
            growth
        },
    );
}

#[test]
fn stream_chunks_do_not_pin_recv_batches() {
    assert_bounded_growth(
        "collected 1,100-byte stream chunks",
        None,
        async |h, meter| {
            let mut tx_body = h.client_conn.open_uni().await.unwrap();
            tx_body.write_all(b"0").await.unwrap();
            let mut rx_body = h.server_conn.accept_uni().await.unwrap();
            let _ = rx_body.read_chunk(1, true).await.unwrap().unwrap();
            meter.reset();

            let payload = vec![0x66u8; PAYLOAD_LEN];
            let mut collected = Vec::with_capacity(ROUNDS);
            for _ in 0..ROUNDS {
                tx_body.write_all(&payload).await.unwrap();
                let mut round_read = 0;
                while round_read < payload.len() {
                    let chunk = rx_body.read_chunk(usize::MAX, true).await.unwrap().unwrap();
                    round_read += chunk.bytes.len();
                    collected.push(chunk.bytes);
                }
                h.send_and_drain_burst().await;
            }

            let growth = meter.growth();
            let logical_bytes: usize = collected.iter().map(Bytes::len).sum();
            assert_eq!(logical_bytes, ROUNDS * payload.len());
            tx_body.finish().unwrap();
            growth
        },
    );
}
