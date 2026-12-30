// SPDX-License-Identifier: MPL-2.0
//! Private socket adapter. No callbacks into libzmq from runtime workers.
//! A context owns one runtime. Port handles are owned by the corresponding
//! libzmq listener or outbound session and never outlive their context.
mod dht;
mod network;
mod platform;
use iroh::{PublicKey, RelayUrl, SecretKey};
use network::{Node, Ready};
use parking_lot::Mutex;
use platform::{Signal, Socket};
use std::{
    collections::{BTreeSet, HashMap},
    ffi::{CStr, c_char, c_int},
    io,
    net::SocketAddr,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::runtime::{Handle, Runtime};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const DISCOVERY_DNS: i32 = 1;
const DISCOVERY_MDNS: i32 = 2;
const DISCOVERY_DHT: i32 = 4;
const DISCOVERY_DNS_PASSIVE: i32 = 8;
const DISCOVERY_MDNS_PASSIVE: i32 = 16;
const DISCOVERY_DHT_PASSIVE: i32 = 32;
const DISCOVERY_MASK: i32 = 63;

fn normalize_discovery(bits: i32) -> Result<i32, i32> {
    if !(0..=DISCOVERY_MASK).contains(&bits) {
        return Err(libc::EINVAL);
    }
    // Active bits include resolution, so drop redundant passive bits for pooling.
    Ok(bits & !((bits & 7) << 3))
}

type Key = [u8; 32];
type Directory = Arc<Mutex<HashMap<(Key, Vec<u8>), Weak<Service>>>>;
#[derive(Clone, Hash, Eq, PartialEq)]
struct Profile {
    id: Key,
    discovery: i32,
    mode: i32,
    relays: BTreeSet<RelayUrl>,
}
struct Registry {
    runtime: Runtime,
    nodes: Mutex<HashMap<Profile, Weak<Node>>>,
    directory: Directory,
    tasks: TaskTracker,
    bridges: TaskTracker,
    cancel: CancellationToken,
}
impl Drop for Registry {
    fn drop(&mut self) {
        self.cancel.cancel();
        // Stop setup immediately. Established streams own their own deadlines.
        self.bridges.close();
        self.runtime.block_on(self.bridges.wait());
        self.tasks.close();
        self.runtime.block_on(async {
            let _ = tokio::time::timeout(Duration::from_secs(4), self.tasks.wait()).await;
        });
    }
}

const MAX_PENDING: usize = 128;
struct Service {
    pending: Arc<tokio::sync::Semaphore>,
    queue: Arc<Queue>,
    timeout: Duration,
    cancel: CancellationToken,
    window: u64,
}
struct Queue {
    signal: Signal,
    closed: AtomicBool,
    items: Mutex<std::collections::VecDeque<Result<Ready, i32>>>,
}
impl Queue {
    // Leave one byte readable until the last item has been removed.
    // The same lock serializes signal transitions and queue mutations.
    fn signal(&self) -> bool {
        loop {
            match platform::notify(&self.signal) {
                Ok(_) => return true,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
    }

    fn send(&self, item: Result<Ready, i32>) -> bool {
        let mut items = self.items.lock();
        if self.closed.load(Ordering::Acquire)
            || items.len() >= MAX_PENDING
            || (items.is_empty() && !self.signal())
        {
            return false;
        }
        // EAGAIN and EINTR mean "no completion consumed" at the C boundary.
        // A queued failure has consumed the wakeup and must trigger reconnect.
        items.push_back(item.map_err(|e| match e {
            libc::EAGAIN | libc::EINTR => libc::ECONNABORTED,
            other => other,
        }));
        true
    }

    // A dialer has a single outstanding attempt. Publish the local half
    // under its queue lock and roll it back if listener admission fails.
    fn send_pair(&self, local: Ready, listener: &Self, remote: Ready) -> Result<(), i32> {
        let mut items = self.items.lock();
        if !items.is_empty() || !self.signal() {
            return Err(libc::ENOBUFS);
        }
        if listener.send(Ok(remote)) {
            items.push_back(Ok(local));
        } else {
            items.push_back(Err(libc::ECONNREFUSED));
        }
        Ok(())
    }

    fn take(&self, reader: &Signal) -> Result<Ready, i32> {
        let mut items = self.items.lock();
        if items.len() <= 1 {
            platform::consume(reader).map_err(errno)?;
        }
        items.pop_front().ok_or(libc::EAGAIN)?
    }
}
struct Port {
    reader: Signal,
    service: Arc<Service>,
    node: Arc<Node>,
    directory: Directory,
    alpn: Vec<u8>,
    remote: Option<Key>,
    direct: Option<SocketAddr>,
    relays: BTreeSet<RelayUrl>,
    active: AtomicBool,
}
impl Port {
    fn stop(&self) {
        let mut directory = self.directory.lock();
        if !self.active.swap(false, Ordering::AcqRel) {
            return;
        }
        self.service.cancel.cancel();
        if self.remote.is_none() {
            self.service.queue.closed.store(true, Ordering::Release);
            self.service.queue.items.lock().clear();
            directory.remove(&(self.node.profile.id, self.alpn.clone()));
            self.node.remove(&self.alpn);
        }
    }
}
impl Drop for Port {
    fn drop(&mut self) {
        self.stop()
    }
}

// All pointers are supplied by the private C++ bridge. Configuration strings
// are NUL terminated and borrowed only for the duration of a synchronous call.
#[repr(C)]
struct Config {
    secret: Key,
    discovery: c_int,
    mode: c_int,
    handover: c_int,
    timeout: c_int,
    window: c_int,
    url: *const c_char,
    addr: *const c_char,
    relay: *const c_char,
}
unsafe fn string<'a>(s: *const c_char) -> Result<&'a str, i32> {
    unsafe { CStr::from_ptr(s) }
        .to_str()
        .map_err(|_| libc::EINVAL)
}
fn single_url(s: &str) -> Result<RelayUrl, i32> {
    if s.is_empty() || !s.contains("://") || s.chars().any(char::is_whitespace) {
        return Err(libc::EINVAL);
    }
    let parsed: RelayUrl = s.parse().map_err(|_| libc::EINVAL)?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(libc::EINVAL);
    }
    let trimmed = parsed.as_str().trim_end_matches('/');
    trimmed.parse().map_err(|_| libc::EINVAL)
}
fn relay_urls(s: &str) -> Result<BTreeSet<RelayUrl>, i32> {
    if s.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut urls = BTreeSet::new();
    for entry in s.split(',') {
        urls.insert(single_url(entry.trim())?);
    }
    Ok(urls)
}
fn format_relay_urls(urls: &BTreeSet<RelayUrl>) -> String {
    urls.iter()
        .map(|u| u.as_str().trim_end_matches('/'))
        .collect::<Vec<_>>()
        .join(",")
}
fn address(s: &str) -> Result<Option<SocketAddr>, i32> {
    if s.is_empty() {
        return Ok(None);
    }
    let a: SocketAddr = s.parse().map_err(|_| libc::EINVAL)?;
    if a.port() == 0 {
        return Err(libc::EINVAL);
    }
    Ok(Some(a))
}
fn open(reg: &Registry, c: &Config, remote: Option<Key>, service: &str) -> Result<Box<Port>, i32> {
    let secret = SecretKey::from_bytes(&c.secret);
    let discovery = normalize_discovery(c.discovery)?;
    let custom_relays = if c.mode == 2 {
        let urls = relay_urls(unsafe { string(c.url) }?)?;
        if urls.is_empty() {
            return Err(libc::EINVAL);
        }
        urls
    } else {
        BTreeSet::new()
    };
    let profile = Profile {
        id: *secret.public().as_bytes(),
        discovery,
        mode: c.mode,
        relays: custom_relays,
    };
    let alpn = format!("zmtp/3/{service}").into_bytes();
    let direct = address(unsafe { string(c.addr) }?)?;
    let relays = relay_urls(unsafe { string(c.relay) }?)?;
    let (reader, signal) = platform::signals().map_err(errno)?;
    let service = Arc::new(Service {
        pending: Arc::new(tokio::sync::Semaphore::new(MAX_PENDING)),
        queue: Arc::new(Queue {
            signal,
            closed: AtomicBool::new(false),
            items: Mutex::default(),
        }),
        timeout: Duration::from_millis(if c.timeout > 0 {
            c.timeout as u64
        } else {
            30000
        }),
        cancel: reg.cancel.child_token(),
        window: if c.window > 0 {
            c.window as u64
        } else {
            1_250_000
        },
    });
    let node = {
        let mut nodes = reg.nodes.lock();
        nodes.retain(|_, v| v.strong_count() > 0);
        if let Some(node) = nodes.get(&profile).and_then(Weak::upgrade) {
            node
        } else {
            // The final owner may have dropped between retain and upgrade.
            // A stale entry for this exact profile is never a conflict.
            if c.handover == 0
                && nodes
                    .iter()
                    .any(|(p, n)| p != &profile && p.id == profile.id && n.strong_count() > 0)
            {
                return Err(libc::EADDRINUSE);
            }
            #[cfg(target_os = "android")]
            {
                *ANDROID_STARTED.lock() = true;
            }
            let n = Arc::new(Node::new(reg, profile.clone(), secret));
            nodes.insert(profile, Arc::downgrade(&n));
            n
        }
    };
    if remote.is_none() {
        reg.runtime.block_on(node.endpoint()).map_err(errno)?;
        let mut dir = reg.directory.lock();
        let key = (node.profile.id, alpn.clone());
        if dir.contains_key(&key) {
            return Err(libc::EADDRINUSE);
        }
        node.insert(alpn.clone(), &service);
        dir.insert(key, Arc::downgrade(&service));
    }
    Ok(Box::new(Port {
        reader,
        service,
        node,
        directory: reg.directory.clone(),
        alpn,
        remote,
        direct,
        relays,
        active: AtomicBool::new(true),
    }))
}
fn errno(e: io::Error) -> i32 {
    #[cfg(unix)]
    return e.raw_os_error().unwrap_or(libc::EIO);
    // Winsock uses WSA* codes, whereas libzmq compares CRT errno values.
    #[cfg(windows)]
    match e.kind() {
        io::ErrorKind::WouldBlock => libc::EAGAIN,
        io::ErrorKind::Interrupted => libc::EINTR,
        io::ErrorKind::TimedOut => libc::ETIMEDOUT,
        io::ErrorKind::AddrInUse => libc::EADDRINUSE,
        io::ErrorKind::AddrNotAvailable => libc::EADDRNOTAVAIL,
        io::ErrorKind::ConnectionRefused => libc::ECONNREFUSED,
        io::ErrorKind::ConnectionAborted => libc::ECONNABORTED,
        io::ErrorKind::ConnectionReset => libc::ECONNRESET,
        io::ErrorKind::PermissionDenied => libc::EACCES,
        io::ErrorKind::InvalidInput => libc::EINVAL,
        _ => libc::EIO,
    }
}
fn guard(f: impl FnOnce() -> Result<i32, i32>) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or(Err(libc::EIO))
        .unwrap_or_else(|e| -e)
}
#[unsafe(no_mangle)]
extern "C" fn zmi_new(out: &mut *mut Registry) -> i32 {
    guard(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("ZMQ/iroh")
            .build()
            .map_err(errno)?;
        *out = Box::into_raw(Box::new(Registry {
            runtime,
            nodes: Mutex::default(),
            directory: Directory::default(),
            tasks: TaskTracker::new(),
            bridges: TaskTracker::new(),
            cancel: CancellationToken::new(),
        }));
        Ok(0)
    })
}
#[unsafe(no_mangle)]
unsafe extern "C" fn zmi_free(p: *mut Registry) {
    if !p.is_null() {
        drop(unsafe { Box::from_raw(p) })
    }
}
// ndk-context permits one process-wide installation before the first reader.
// Serialize that operation against endpoint startup, including native shells.
#[cfg(target_os = "android")]
static ANDROID_STARTED: Mutex<bool> = Mutex::new(false);

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
unsafe extern "C" fn zmi_init_android(
    vm: *mut std::ffi::c_void,
    app: *mut std::ffi::c_void,
) -> i32 {
    guard(|| {
        if vm.is_null() || app.is_null() {
            return Err(libc::EINVAL);
        }
        let mut started = ANDROID_STARTED.lock();
        if *started {
            return Err(libc::EBUSY);
        }
        *started = true;
        // SAFETY: the VM and application global reference live until process
        // exit. The caller must not separately initialize ndk-context.
        unsafe { iroh::dns::install_android_jni_context(vm, app) };
        Ok(0)
    })
}

#[unsafe(no_mangle)]
unsafe extern "C" fn zmi_open(
    reg: &Registry,
    c: &Config,
    key: *const Key,
    s: *const c_char,
    out: &mut *mut Port,
    fd: &mut Socket,
) -> i32 {
    guard(|| {
        let port = open(reg, c, unsafe { key.as_ref() }.copied(), unsafe {
            string(s)
        }?)?;
        *fd = platform::borrow(&port.reader);
        *out = Box::into_raw(port);
        Ok(0)
    })
}
#[unsafe(no_mangle)]
extern "C" fn zmi_stop(port: &Port) {
    port.stop()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn zmi_drop(port: *mut Port) {
    drop(unsafe { Box::from_raw(port) })
}
#[unsafe(no_mangle)]
extern "C" fn zmi_dial(port: &Port) -> i32 {
    guard(|| {
        port.dial()?;
        Ok(0)
    })
}
#[unsafe(no_mangle)]
extern "C" fn zmi_take(
    port: &Port,
    peer: &mut Key,
    control: &mut *mut network::Control,
    fd: &mut Socket,
) -> i32 {
    guard(|| {
        let ready = port.service.queue.take(&port.reader)?;
        *peer = ready.peer;
        *control = Box::into_raw(Box::new(ready.control));
        *fd = platform::transfer(ready.stream);
        Ok(0)
    })
}
#[unsafe(no_mangle)]
extern "C" fn zmi_public(seed: &Key, key: &mut Key) {
    *key = *SecretKey::from_bytes(seed).public().as_bytes();
}
#[unsafe(no_mangle)]
extern "C" fn zmi_valid_key(key: &Key) -> bool {
    PublicKey::from_bytes(key).is_ok()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn zmi_valid_text(s: *const c_char, kind: i32) -> i32 {
    guard(|| {
        let v = unsafe { string(s) }?;
        if kind == 2 {
            address(v)?;
        }
        Ok(0)
    })
}
// Use the same canonical URL list for option readback and node pooling.
#[unsafe(no_mangle)]
unsafe extern "C" fn zmi_url(s: *const c_char, out: *mut u8, capacity: usize) -> i32 {
    guard(|| {
        let parsed = relay_urls(unsafe { string(s) }?)?;
        if parsed.is_empty() {
            return Err(libc::EINVAL);
        }
        let formatted = format_relay_urls(&parsed);
        let bytes = formatted.as_bytes();
        let len = i32::try_from(bytes.len()).map_err(|_| libc::EINVAL)?;
        if !out.is_null() && bytes.len() <= capacity {
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len()) };
        }
        Ok(len)
    })
}
static TRACING: OnceLock<()> = OnceLock::new();
#[unsafe(no_mangle)]
extern "C" fn zmi_tracing(enable: bool) -> bool {
    if enable {
        TRACING.get_or_init(|| {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(tracing_subscriber::EnvFilter::from_env("IROH_C_LOG"))
                .with_writer(std::io::stderr)
                .try_init();
        });
    }
    TRACING.get().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_failures_never_alias_an_empty_queue() {
        let (reader, signal) = platform::signals().unwrap();
        let queue = Queue {
            signal,
            closed: AtomicBool::new(false),
            items: Mutex::default(),
        };
        for e in [libc::EAGAIN, libc::EINTR, libc::ECONNREFUSED] {
            assert!(queue.send(Err(e)));
        }
        for e in [libc::ECONNABORTED, libc::ECONNABORTED, libc::ECONNREFUSED] {
            assert_eq!(queue.take(&reader).err(), Some(e));
        }
        assert_eq!(queue.take(&reader).err(), Some(libc::EAGAIN));
    }

    #[test]
    fn one_wakeup_covers_a_full_queue_and_rearms() {
        let (reader, signal) = platform::signals().unwrap();
        let queue = Queue {
            signal,
            closed: AtomicBool::new(false),
            items: Mutex::default(),
        };
        for _ in 0..4 {
            for i in 0..MAX_PENDING {
                assert!(queue.send(Err(i as i32 + 1000)));
            }
            assert!(!queue.send(Err(libc::ENOBUFS)));
            for i in 0..MAX_PENDING {
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                loop {
                    let err = queue.take(&reader).err();
                    if err != Some(libc::EAGAIN) {
                        assert_eq!(err, Some(i as i32 + 1000));
                        break;
                    }
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::yield_now();
                }
            }
            assert_eq!(
                platform::consume(&reader).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn stalled_streams_do_not_block_a_sibling_service() {
        let mut ptr = std::ptr::null_mut();
        assert_eq!(zmi_new(&mut ptr), 0);
        let registry = unsafe { Box::from_raw(ptr) };
        let config = Config {
            secret: [41; 32],
            discovery: 0,
            mode: 0,
            handover: 0,
            timeout: 60000,
            window: 0,
            url: c"".as_ptr(),
            addr: c"".as_ptr(),
            relay: c"".as_ptr(),
        };
        let a = open(&registry, &config, None, "stalled").unwrap();
        let b = open(&registry, &config, None, "healthy").unwrap();
        assert!(Arc::ptr_eq(&a.node, &b.node));
        registry.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(45), async {
                let client = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                    .relay_mode(iroh::RelayMode::Disabled)
                    .bind()
                    .await
                    .unwrap();
                let server = a.node.endpoint().await.unwrap();
                let port = server
                    .bound_sockets()
                    .into_iter()
                    .find(SocketAddr::is_ipv4)
                    .unwrap()
                    .port();
                let target = iroh::EndpointAddr::new(server.id())
                    .with_ip_addr(([127, 0, 0, 1], port).into());
                let mut held = Vec::new();
                for _ in 0..MAX_PENDING {
                    held.push(client.connect(target.clone(), &a.alpn).await.unwrap());
                }
                while a.service.pending.available_permits() != 0 {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                let peer = client.connect(target, &b.alpn).await.unwrap();
                let (mut tx, _rx) = peer.open_bi().await.unwrap();
                tx.write_all(b"healthy").await.unwrap();
                let ready = loop {
                    match b.service.queue.take(&b.reader) {
                        Ok(ready) => break ready,
                        Err(libc::EAGAIN) => tokio::time::sleep(Duration::from_millis(2)).await,
                        Err(e) => panic!("admission failed {e}"),
                    }
                };
                assert_eq!(ready.peer, *client.id().as_bytes());
                assert_eq!(a.service.pending.available_permits(), 0);
                assert_eq!(b.service.pending.available_permits(), MAX_PENDING - 1);
                drop(ready);
                assert_eq!(b.service.pending.available_permits(), MAX_PENDING);
                drop(held);
                client.close().await;
            })
            .await
            .unwrap();
        });
    }

    #[test]
    fn relay_url_lists_canonicalize_deduplicate_and_reject_invalid() {
        let empty = relay_urls("").unwrap();
        assert!(empty.is_empty());

        let parsed = relay_urls(
            "https://IROH02.matterfi.net///, https://iroh01.matterfi.net/, https://iroh01.matterfi.net",
        )
        .unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            format_relay_urls(&parsed),
            "https://iroh01.matterfi.net,https://iroh02.matterfi.net"
        );

        let mut buf = [0u8; 128];
        let len = unsafe {
            zmi_url(
                c"https://b.example.com/, https://a.example.com".as_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
            )
        };
        assert!(len > 0);
        assert_eq!(
            std::str::from_utf8(&buf[..len as usize]).unwrap(),
            "https://a.example.com,https://b.example.com"
        );

        for invalid in [
            ",",
            "   ",
            "https://a.example.com,",
            ",https://a.example.com",
            "https://a.example.com,,https://b.example.com",
            "https://a.example.com,file:///tmp",
            "https://bad host.example.com",
            "https://a.example.com,not-a-url",
        ] {
            assert_eq!(relay_urls(invalid), Err(libc::EINVAL), "input: {invalid}");
        }
        assert_eq!(
            unsafe { zmi_url(c"".as_ptr(), std::ptr::null_mut(), 0) },
            -libc::EINVAL
        );
    }

    #[test]
    fn discovery_normalizes_and_pools_active_passive_and_multi_relay() {
        assert_eq!(normalize_discovery(0), Ok(0));
        assert_eq!(normalize_discovery(7), Ok(7));
        assert_eq!(
            normalize_discovery(DISCOVERY_DNS_PASSIVE | DISCOVERY_MDNS_PASSIVE | DISCOVERY_DHT_PASSIVE),
            Ok(56)
        );
        assert_eq!(
            normalize_discovery(DISCOVERY_DNS | DISCOVERY_DNS_PASSIVE),
            Ok(DISCOVERY_DNS)
        );
        assert_eq!(normalize_discovery(63), Ok(7));
        assert_eq!(normalize_discovery(-1), Err(libc::EINVAL));
        assert_eq!(normalize_discovery(64), Err(libc::EINVAL));

        let mut ptr = std::ptr::null_mut();
        assert_eq!(zmi_new(&mut ptr), 0);
        let registry = unsafe { Box::from_raw(ptr) };

        let first = Config {
            secret: [55; 32],
            discovery: DISCOVERY_DNS | DISCOVERY_MDNS_PASSIVE,
            mode: 2,
            handover: 0,
            timeout: 5000,
            window: 0,
            url: c"https://iroh02.example.com/, https://iroh01.example.com".as_ptr(),
            addr: c"".as_ptr(),
            relay: c"https://peer02.example.com,https://peer01.example.com".as_ptr(),
        };
        let second = Config {
            secret: [55; 32],
            discovery: DISCOVERY_DNS | DISCOVERY_DNS_PASSIVE | DISCOVERY_MDNS_PASSIVE,
            mode: 2,
            handover: 0,
            timeout: 5000,
            window: 0,
            url: c"https://iroh01.example.com,https://iroh02.example.com".as_ptr(),
            addr: c"".as_ptr(),
            relay: c"".as_ptr(),
        };
        let a = open(&registry, &first, Some([56; 32]), "svc-a").unwrap();
        let b = open(&registry, &second, Some([56; 32]), "svc-b").unwrap();
        assert!(Arc::ptr_eq(&a.node, &b.node));
        assert_eq!(a.node.profile.relays.len(), 2);
        assert_eq!(a.relays.len(), 2);

        // Passive discovery-only endpoint binds cleanly without publishing.
        let passive = Config {
            secret: [57; 32],
            discovery: DISCOVERY_DNS_PASSIVE | DISCOVERY_MDNS_PASSIVE | DISCOVERY_DHT_PASSIVE,
            mode: 2,
            handover: 0,
            timeout: 5000,
            window: 0,
            url: c"https://iroh01.example.com,https://iroh02.example.com".as_ptr(),
            addr: c"".as_ptr(),
            relay: c"".as_ptr(),
        };
        let p = open(&registry, &passive, None, "passive").unwrap();
        assert_eq!(p.node.profile.relays.len(), 2);
        drop(p);
        drop(b);
        drop(a);
    }

    #[test]
    fn post_quantum_key_exchange_is_required_on_inbound_and_outbound() {
        let mut ptr = std::ptr::null_mut();
        assert_eq!(zmi_new(&mut ptr), 0);
        let registry = unsafe { Box::from_raw(ptr) };

        let server_cfg = Config {
            secret: [61; 32],
            discovery: 0,
            mode: 0,
            handover: 0,
            timeout: 5000,
            window: 0,
            url: c"".as_ptr(),
            addr: c"".as_ptr(),
            relay: c"".as_ptr(),
        };
        let server_port = open(&registry, &server_cfg, None, "pq-test").unwrap();

        registry.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(30), async {
                let server_ep = server_port.node.endpoint().await.unwrap();
                let server_udp = server_ep
                    .bound_sockets()
                    .into_iter()
                    .find(SocketAddr::is_ipv4)
                    .unwrap()
                    .port();
                let server_target = iroh::EndpointAddr::new(server_ep.id())
                    .with_ip_addr(([127, 0, 0, 1], server_udp).into());

                // 1. Default PQ peer negotiates X25519MLKEM768 and is admitted.
                let pq_peer = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                    .relay_mode(iroh::RelayMode::Disabled)
                    .bind()
                    .await
                    .unwrap();
                let conn = pq_peer
                    .connect(server_target.clone(), &server_port.alpn)
                    .await
                    .unwrap();
                let kx = conn
                    .handshake_data()
                    .and_then(|hs| hs.downcast::<noq::crypto::rustls::HandshakeData>().ok())
                    .and_then(|d| d.negotiated_key_exchange_group);
                assert_eq!(kx, Some(rustls::NamedGroup::X25519MLKEM768));
                let (mut tx, _rx) = conn.open_bi().await.unwrap();
                tx.write_all(b"pq-ok").await.unwrap();
                let admitted = loop {
                    match server_port.service.queue.take(&server_port.reader) {
                        Ok(ready) => break ready,
                        Err(libc::EAGAIN) => tokio::time::sleep(Duration::from_millis(2)).await,
                        Err(e) => panic!("PQ peer admission failed: {e}"),
                    }
                };
                assert_eq!(admitted.peer, *pq_peer.id().as_bytes());
                drop(admitted);
                drop(conn);
                pq_peer.close().await;

                // Build a classical-only (X25519) peer endpoint.
                let mut classical_provider = (*iroh::tls::default_provider()).clone();
                classical_provider
                    .kx_groups
                    .retain(|g| g.name() == rustls::NamedGroup::X25519);
                assert_eq!(classical_provider.kx_groups.len(), 1);
                let classical = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                    .crypto_provider(Arc::new(classical_provider))
                    .relay_mode(iroh::RelayMode::Disabled)
                    .alpns(vec![server_port.alpn.clone()])
                    .bind()
                    .await
                    .unwrap();

                // 2. Inbound: classical client dialing zmq-iroh server is rejected.
                match classical.connect(server_target, &server_port.alpn).await {
                    Ok(conn) => {
                        let reason = tokio::time::timeout(Duration::from_secs(5), conn.closed())
                            .await
                            .expect("server must close classical connection");
                        match reason {
                            iroh::endpoint::ConnectionError::ApplicationClosed(close) => {
                                assert_eq!(close.error_code, iroh::endpoint::VarInt::from_u32(1));
                                assert_eq!(
                                    close.reason.as_ref(),
                                    b"post-quantum key exchange required"
                                );
                            }
                            other => panic!("unexpected close reason for classical client: {other:?}"),
                        }
                    }
                    Err(_) => {
                        // Also acceptable if rejection arrives before client finishes connect().
                    }
                }
                assert_eq!(
                    server_port.service.queue.take(&server_port.reader).err(),
                    Some(libc::EAGAIN)
                );

                // 3. Outbound: zmq-iroh client dialing classical server rejects with EPROTO.
                let classical_udp = classical
                    .bound_sockets()
                    .into_iter()
                    .find(SocketAddr::is_ipv4)
                    .unwrap()
                    .port();
                let classical_addr =
                    std::ffi::CString::new(format!("127.0.0.1:{classical_udp}")).unwrap();
                let accept_task = tokio::spawn({
                    let ep = classical.clone();
                    async move {
                        if let Some(inc) = ep.accept().await {
                            let _ = inc.await;
                        }
                    }
                });
                let client_cfg = Config {
                    secret: [62; 32],
                    discovery: 0,
                    mode: 0,
                    handover: 0,
                    timeout: 5000,
                    window: 0,
                    url: c"".as_ptr(),
                    addr: classical_addr.as_ptr(),
                    relay: c"".as_ptr(),
                };
                let client_port =
                    open(&registry, &client_cfg, Some(*classical.id().as_bytes()), "pq-test")
                        .unwrap();
                client_port.dial().unwrap();
                let err = loop {
                    match client_port.service.queue.take(&client_port.reader) {
                        Ok(_) => panic!("zmq-iroh client must not accept classical server"),
                        Err(libc::EAGAIN) => tokio::time::sleep(Duration::from_millis(2)).await,
                        Err(e) => break e,
                    }
                };
                assert_eq!(err, libc::EPROTO);
                let _ = accept_task.await;
                drop(client_port);
                classical.close().await;
            })
            .await
            .unwrap();
        });
        drop(server_port);
    }
}
