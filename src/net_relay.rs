use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const IP_PROTO_TCP: u8 = 6;
const IP_PROTO_UDP: u8 = 17;

const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;
const TCP_PSH: u8 = 0x08;
const TCP_ACK: u8 = 0x10;

const TCP_MSS: usize = 1380;
const CLIENT_ID_START: u32 = 1;

static CLIENT_ID_GEN: AtomicU32 = AtomicU32::new(CLIENT_ID_START);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ProxyConfig {
    #[default]
    Direct,
    Socks5 {
        host: String,
        port: u16,
        auth: Option<(String, String)>,
    },
}

impl ProxyConfig {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Self::Direct);
        }

        let body = trimmed
            .strip_prefix("socks5://")
            .or_else(|| trimmed.strip_prefix("socks5h://"))
            .unwrap_or(trimmed);

        let (auth, host_port) = if let Some((creds, rest)) = body.rsplit_once('@') {
            let Some((user, pass)) = creds.split_once(':') else {
                return Err("Proxy auth must be user:pass@host:port".to_string());
            };
            (Some((user.to_string(), pass.to_string())), rest)
        } else {
            (None, body)
        };

        let Some((host, port_str)) = host_port.rsplit_once(':') else {
            return Err("Proxy must include port (host:port)".to_string());
        };
        let port: u16 = port_str
            .parse()
            .map_err(|_| format!("Invalid proxy port: {port_str}"))?;
        if host.trim().is_empty() {
            return Err("Proxy host is empty".to_string());
        }

        Ok(Self::Socks5 {
            host: host.trim().to_string(),
            port,
            auth,
        })
    }

    pub fn is_proxy(&self) -> bool {
        matches!(self, Self::Socks5 { .. })
    }
}

#[derive(Debug, Clone, Default)]
pub struct NetRelayStats {
    pub tunnel_connected: bool,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub active_tcp: usize,
    pub active_udp: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FlowKey {
    src_ip: Ipv4Addr,
    src_port: u16,
    dst_ip: Ipv4Addr,
    dst_port: u16,
}

enum TcpEvent {
    Data {
        seq: u32,
        flags: u8,
        payload: Vec<u8>,
    },
    Shutdown,
}

pub struct NetRelayHandle {
    pub port: u16,
    pub stats: Arc<Mutex<NetRelayStats>>,
    proxy: Arc<Mutex<ProxyConfig>>,
    stop: Arc<AtomicBool>,
}

impl NetRelayHandle {
    pub fn start(initial_proxy: ProxyConfig) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("Failed binding net relay listener: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("Failed reading relay port: {e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Failed setting listener nonblocking: {e}"))?;

        let stats = Arc::new(Mutex::new(NetRelayStats::default()));
        let proxy = Arc::new(Mutex::new(initial_proxy));
        let stop = Arc::new(AtomicBool::new(false));

        let t_stats = Arc::clone(&stats);
        let t_proxy = Arc::clone(&proxy);
        let t_stop = Arc::clone(&stop);

        thread::spawn(move || {
            accept_loop(listener, t_stats, t_proxy, t_stop);
        });

        Ok(Self {
            port,
            stats,
            proxy,
            stop,
        })
    }

    pub fn set_proxy(&self, cfg: ProxyConfig) {
        if let Ok(mut guard) = self.proxy.lock() {
            *guard = cfg;
        }
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for NetRelayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn accept_loop(
    listener: TcpListener,
    stats: Arc<Mutex<NetRelayStats>>,
    proxy: Arc<Mutex<ProxyConfig>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let s = Arc::clone(&stats);
                let p = Arc::clone(&proxy);
                let st = Arc::clone(&stop);
                handle_tunnel(stream, s, p, st);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(80));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(150));
            }
        }
    }
}

fn handle_tunnel(
    mut reader: TcpStream,
    stats: Arc<Mutex<NetRelayStats>>,
    proxy: Arc<Mutex<ProxyConfig>>,
    stop: Arc<AtomicBool>,
) {
    let _ = reader.set_nodelay(true);
    let _ = reader.set_nonblocking(false);
    let _ = reader.set_read_timeout(Some(Duration::from_millis(500)));

    let Ok(mut writer) = reader.try_clone() else {
        return;
    };
    let client_id = CLIENT_ID_GEN.fetch_add(1, Ordering::Relaxed);
    if writer.write_all(&client_id.to_be_bytes()).is_err() {
        return;
    }
    let _ = writer.flush();

    if let Ok(mut st) = stats.lock() {
        st.tunnel_connected = true;
    }

    let (tx_to_phone, rx_to_phone): (Sender<Vec<u8>>, Receiver<Vec<u8>>) = mpsc::channel();
    let writer_stop = Arc::new(AtomicBool::new(false));
    let w_stop_clone = Arc::clone(&writer_stop);
    let w_stats = Arc::clone(&stats);

    let writer_handle = thread::spawn(move || {
        while !w_stop_clone.load(Ordering::Relaxed) {
            match rx_to_phone.recv_timeout(Duration::from_millis(150)) {
                Ok(pkt) => {
                    let len = pkt.len() as u64;
                    if writer.write_all(&pkt).is_err() {
                        break;
                    }
                    if let Ok(mut st) = w_stats.lock() {
                        st.rx_bytes = st.rx_bytes.saturating_add(len);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    let mut tcp_flows: HashMap<FlowKey, Sender<TcpEvent>> = HashMap::new();
    let mut udp_flows: HashMap<FlowKey, (Arc<UdpSocket>, Instant)> = HashMap::new();
    let mut last_gc = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let packet = match read_ipv4_packet(&mut reader, &stop) {
            Ok(Some(pkt)) => pkt,
            Ok(None) => {
                if last_gc.elapsed() >= Duration::from_secs(10) {
                    gc_flows(&mut tcp_flows, &mut udp_flows, &stats);
                    last_gc = Instant::now();
                }
                continue;
            }
            Err(()) => break,
        };

        if let Ok(mut st) = stats.lock() {
            st.tx_bytes = st.tx_bytes.saturating_add(packet.len() as u64);
        }

        let ihl = ((packet[0] & 0x0F) as usize) * 4;
        if ihl < 20 || packet.len() < ihl {
            continue;
        }
        let proto = packet[9];
        let src_ip = Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]);
        let dst_ip = Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]);
        let payload = &packet[ihl..];

        match proto {
            IP_PROTO_UDP => {
                handle_udp_packet(
                    src_ip,
                    dst_ip,
                    payload,
                    &mut udp_flows,
                    &tx_to_phone,
                    &proxy,
                    &stop,
                );
            }
            IP_PROTO_TCP => {
                handle_tcp_packet(
                    src_ip,
                    dst_ip,
                    payload,
                    &mut tcp_flows,
                    &tx_to_phone,
                    &proxy,
                    &stop,
                );
            }
            _ => {}
        }

        if last_gc.elapsed() >= Duration::from_secs(5) {
            gc_flows(&mut tcp_flows, &mut udp_flows, &stats);
            last_gc = Instant::now();
        }
    }

    for (_, tx) in tcp_flows.drain() {
        let _ = tx.send(TcpEvent::Shutdown);
    }
    udp_flows.clear();
    writer_stop.store(true, Ordering::Relaxed);
    let _ = writer_handle.join();

    if let Ok(mut st) = stats.lock() {
        st.tunnel_connected = false;
        st.active_tcp = 0;
        st.active_udp = 0;
    }
}

fn gc_flows(
    tcp_flows: &mut HashMap<FlowKey, Sender<TcpEvent>>,
    udp_flows: &mut HashMap<FlowKey, (Arc<UdpSocket>, Instant)>,
    stats: &Arc<Mutex<NetRelayStats>>,
) {
    udp_flows.retain(|_, (_, last_seen)| last_seen.elapsed() < Duration::from_secs(50));
    if let Ok(mut st) = stats.lock() {
        st.active_tcp = tcp_flows.len();
        st.active_udp = udp_flows.len();
    }
}

fn read_ipv4_packet(stream: &mut TcpStream, stop: &AtomicBool) -> Result<Option<Vec<u8>>, ()> {
    let mut hdr = [0u8; 20];
    let mut read = 0usize;
    while read < 20 {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        match stream.read(&mut hdr[read..]) {
            Ok(0) => return Err(()),
            Ok(n) => read += n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if read == 0 {
                    return Ok(None);
                }
            }
            Err(_) => return Err(()),
        }
    }

    let version = hdr[0] >> 4;
    let total_len = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
    if version != 4 || total_len < 20 {
        return Err(());
    }

    let mut pkt = vec![0u8; total_len];
    pkt[..20].copy_from_slice(&hdr);
    let mut pos = 20usize;
    while pos < total_len {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        match stream.read(&mut pkt[pos..]) {
            Ok(0) => return Err(()),
            Ok(n) => pos += n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(_) => return Err(()),
        }
    }

    Ok(Some(pkt))
}

fn handle_udp_packet(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    udp_bytes: &[u8],
    udp_flows: &mut HashMap<FlowKey, (Arc<UdpSocket>, Instant)>,
    tx_to_phone: &Sender<Vec<u8>>,
    proxy: &Arc<Mutex<ProxyConfig>>,
    stop: &Arc<AtomicBool>,
) {
    if udp_bytes.len() < 8 {
        return;
    }
    let src_port = u16::from_be_bytes([udp_bytes[0], udp_bytes[1]]);
    let dst_port = u16::from_be_bytes([udp_bytes[2], udp_bytes[3]]);
    let udp_len = u16::from_be_bytes([udp_bytes[4], udp_bytes[5]]) as usize;
    if udp_len < 8 || udp_len > udp_bytes.len() {
        return;
    }
    let payload = &udp_bytes[8..udp_len];

    // Drop QUIC (UDP:443) when SOCKS5 proxy is active so browsers fall back to TCP:443 through the proxy.
    if dst_port == 443 && proxy.lock().map(|p| p.is_proxy()).unwrap_or(false) {
        return;
    }

    let key = FlowKey {
        src_ip,
        src_port,
        dst_ip,
        dst_port,
    };

    let sock = if let Some((existing, ts)) = udp_flows.get_mut(&key) {
        *ts = Instant::now();
        Arc::clone(existing)
    } else {
        let Ok(raw_sock) = UdpSocket::bind("0.0.0.0:0") else {
            return;
        };
        let _ = raw_sock.set_read_timeout(Some(Duration::from_secs(45)));
        let sock = Arc::new(raw_sock);
        let reader_sock = Arc::clone(&sock);
        let tx = tx_to_phone.clone();
        let st = Arc::clone(stop);
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while !st.load(Ordering::Relaxed) {
                match reader_sock.recv_from(&mut buf) {
                    Ok((n, _)) => {
                        let reply = build_ipv4_udp_packet(
                            dst_ip,
                            dst_port,
                            src_ip,
                            src_port,
                            &buf[..n],
                        );
                        if tx.send(reply).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        udp_flows.insert(key, (Arc::clone(&sock), Instant::now()));
        sock
    };

    let target = SocketAddrV4::new(dst_ip, dst_port);
    let _ = sock.send_to(payload, target);
}

fn handle_tcp_packet(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    tcp_bytes: &[u8],
    tcp_flows: &mut HashMap<FlowKey, Sender<TcpEvent>>,
    tx_to_phone: &Sender<Vec<u8>>,
    proxy: &Arc<Mutex<ProxyConfig>>,
    stop: &Arc<AtomicBool>,
) {
    if tcp_bytes.len() < 20 {
        return;
    }
    let src_port = u16::from_be_bytes([tcp_bytes[0], tcp_bytes[1]]);
    let dst_port = u16::from_be_bytes([tcp_bytes[2], tcp_bytes[3]]);
    let seq = u32::from_be_bytes([tcp_bytes[4], tcp_bytes[5], tcp_bytes[6], tcp_bytes[7]]);
    let ack = u32::from_be_bytes([tcp_bytes[8], tcp_bytes[9], tcp_bytes[10], tcp_bytes[11]]);
    let data_offset = ((tcp_bytes[12] >> 4) as usize) * 4;
    let flags = tcp_bytes[13];
    if data_offset < 20 || data_offset > tcp_bytes.len() {
        return;
    }
    let payload = tcp_bytes[data_offset..].to_vec();

    let key = FlowKey {
        src_ip,
        src_port,
        dst_ip,
        dst_port,
    };

    if (flags & TCP_SYN) != 0 && (flags & TCP_ACK) == 0 {
        if let Some(old) = tcp_flows.remove(&key) {
            let _ = old.send(TcpEvent::Shutdown);
        }
        let (ev_tx, ev_rx) = mpsc::channel();
        tcp_flows.insert(key, ev_tx);

        let tx_phone = tx_to_phone.clone();
        let proxy_cfg = proxy.lock().map(|p| p.clone()).unwrap_or_default();
        let st = Arc::clone(stop);
        thread::spawn(move || {
            run_tcp_connection(key, seq, ev_rx, tx_phone, proxy_cfg, st);
        });
        return;
    }

    if let Some(tx) = tcp_flows.get(&key) {
        let send_res = tx.send(TcpEvent::Data {
            seq,
            flags,
            payload,
        });
        if send_res.is_err() || (flags & TCP_RST) != 0 {
            tcp_flows.remove(&key);
        }
    } else if (flags & TCP_RST) == 0 {
        let rst = build_ipv4_tcp_packet(
            dst_ip,
            dst_port,
            src_ip,
            src_port,
            ack,
            seq.wrapping_add(1),
            TCP_RST | TCP_ACK,
            &[],
        );
        let _ = tx_to_phone.send(rst);
    }
}

fn run_tcp_connection(
    key: FlowKey,
    client_isn: u32,
    ev_rx: Receiver<TcpEvent>,
    tx_to_phone: Sender<Vec<u8>>,
    proxy: ProxyConfig,
    stop: Arc<AtomicBool>,
) {
    let upstream = match connect_upstream(key.dst_ip, key.dst_port, &proxy) {
        Ok(s) => s,
        Err(_) => {
            let rst = build_ipv4_tcp_packet(
                key.dst_ip,
                key.dst_port,
                key.src_ip,
                key.src_port,
                0,
                client_isn.wrapping_add(1),
                TCP_RST | TCP_ACK,
                &[],
            );
            let _ = tx_to_phone.send(rst);
            return;
        }
    };

    let _ = upstream.set_nodelay(true);
    let _ = upstream.set_nonblocking(true);

    let mut our_seq: u32 = 0x1000_0001u32.wrapping_add((key.src_port as u32) << 12);
    let mut ack_to_client: u32 = client_isn.wrapping_add(1);

    let syn_ack = build_ipv4_tcp_packet(
        key.dst_ip,
        key.dst_port,
        key.src_ip,
        key.src_port,
        our_seq,
        ack_to_client,
        TCP_SYN | TCP_ACK,
        &[],
    );
    if tx_to_phone.send(syn_ack).is_err() {
        return;
    }
    our_seq = our_seq.wrapping_add(1);

    let mut upstream_stream = upstream;
    let mut read_buf = [0u8; TCP_MSS];
    let mut last_activity = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let mut did_work = false;

        while let Ok(ev) = ev_rx.try_recv() {
            did_work = true;
            last_activity = Instant::now();
            match ev {
                TcpEvent::Shutdown => return,
                TcpEvent::Data {
                    seq,
                    flags,
                    payload,
                } => {
                    if (flags & TCP_RST) != 0 {
                        return;
                    }

                    if !payload.is_empty() && seq == ack_to_client {
                        if write_all_nonblocking(&mut upstream_stream, &payload, &stop).is_err() {
                            send_tcp_rst(&key, our_seq, ack_to_client, &tx_to_phone);
                            return;
                        }
                        ack_to_client = ack_to_client.wrapping_add(payload.len() as u32);
                        let ack_pkt = build_ipv4_tcp_packet(
                            key.dst_ip,
                            key.dst_port,
                            key.src_ip,
                            key.src_port,
                            our_seq,
                            ack_to_client,
                            TCP_ACK,
                            &[],
                        );
                        if tx_to_phone.send(ack_pkt).is_err() {
                            return;
                        }
                    } else if !payload.is_empty() {
                        // Duplicate or out-of-order segment: re-ACK expected seq so client retransmits cleanly.
                        let dup_ack = build_ipv4_tcp_packet(
                            key.dst_ip,
                            key.dst_port,
                            key.src_ip,
                            key.src_port,
                            our_seq,
                            ack_to_client,
                            TCP_ACK,
                            &[],
                        );
                        let _ = tx_to_phone.send(dup_ack);
                    }

                    if (flags & TCP_FIN) != 0 {
                        ack_to_client = ack_to_client.wrapping_add(1);
                        let fin_ack = build_ipv4_tcp_packet(
                            key.dst_ip,
                            key.dst_port,
                            key.src_ip,
                            key.src_port,
                            our_seq,
                            ack_to_client,
                            TCP_FIN | TCP_ACK,
                            &[],
                        );
                        let _ = tx_to_phone.send(fin_ack);
                        return;
                    }
                }
            }
        }

        match upstream_stream.read(&mut read_buf) {
            Ok(0) => {
                let fin = build_ipv4_tcp_packet(
                    key.dst_ip,
                    key.dst_port,
                    key.src_ip,
                    key.src_port,
                    our_seq,
                    ack_to_client,
                    TCP_FIN | TCP_ACK,
                    &[],
                );
                let _ = tx_to_phone.send(fin);
                return;
            }
            Ok(n) => {
                did_work = true;
                last_activity = Instant::now();
                let pkt = build_ipv4_tcp_packet(
                    key.dst_ip,
                    key.dst_port,
                    key.src_ip,
                    key.src_port,
                    our_seq,
                    ack_to_client,
                    TCP_PSH | TCP_ACK,
                    &read_buf[..n],
                );
                if tx_to_phone.send(pkt).is_err() {
                    return;
                }
                our_seq = our_seq.wrapping_add(n as u32);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => {
                send_tcp_rst(&key, our_seq, ack_to_client, &tx_to_phone);
                return;
            }
        }

        if last_activity.elapsed() > Duration::from_secs(90) {
            return;
        }
        if !did_work {
            thread::sleep(Duration::from_millis(4));
        }
    }
}

fn write_all_nonblocking(
    stream: &mut TcpStream,
    mut data: &[u8],
    stop: &AtomicBool,
) -> Result<(), ()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !data.is_empty() {
        if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return Err(());
        }
        match stream.write(data) {
            Ok(0) => return Err(()),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(_) => return Err(()),
        }
    }
    Ok(())
}

fn send_tcp_rst(key: &FlowKey, seq: u32, ack: u32, tx_to_phone: &Sender<Vec<u8>>) {
    let rst = build_ipv4_tcp_packet(
        key.dst_ip,
        key.dst_port,
        key.src_ip,
        key.src_port,
        seq,
        ack,
        TCP_RST | TCP_ACK,
        &[],
    );
    let _ = tx_to_phone.send(rst);
}

fn connect_upstream(dst_ip: Ipv4Addr, dst_port: u16, proxy: &ProxyConfig) -> Result<TcpStream, String> {
    match proxy {
        ProxyConfig::Direct => {
            let addr = SocketAddr::V4(SocketAddrV4::new(dst_ip, dst_port));
            TcpStream::connect_timeout(&addr, Duration::from_secs(8))
                .map_err(|e| format!("Direct connect failed: {e}"))
        }
        ProxyConfig::Socks5 { host, port, auth } => {
            connect_via_socks5(host, *port, auth.as_ref(), dst_ip, dst_port)
        }
    }
}

fn connect_via_socks5(
    proxy_host: &str,
    proxy_port: u16,
    auth: Option<&(String, String)>,
    dst_ip: Ipv4Addr,
    dst_port: u16,
) -> Result<TcpStream, String> {
    let addr = (proxy_host, proxy_port)
        .to_socket_addrs()
        .map_err(|e| format!("Proxy DNS failed: {e}"))?
        .next()
        .ok_or_else(|| "Proxy resolved to no addresses".to_string())?;

    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(8))
        .map_err(|e| format!("Proxy connect failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(6)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(6)));

    if auth.is_some() {
        stream.write_all(&[0x05, 0x02, 0x00, 0x02]).map_err(|e| e.to_string())?;
    } else {
        stream.write_all(&[0x05, 0x01, 0x00]).map_err(|e| e.to_string())?;
    }

    let mut method_resp = [0u8; 2];
    stream.read_exact(&mut method_resp).map_err(|e| e.to_string())?;
    if method_resp[0] != 0x05 {
        return Err("Invalid SOCKS5 version".to_string());
    }

    match method_resp[1] {
        0x00 => {}
        0x02 => {
            let (user, pass) = auth.ok_or_else(|| "Proxy requires auth".to_string())?;
            let ub = user.as_bytes();
            let pb = pass.as_bytes();
            if ub.len() > 255 || pb.len() > 255 {
                return Err("Proxy credentials too long".to_string());
            }
            let mut req = Vec::with_capacity(3 + ub.len() + pb.len());
            req.push(0x01);
            req.push(ub.len() as u8);
            req.extend_from_slice(ub);
            req.push(pb.len() as u8);
            req.extend_from_slice(pb);
            stream.write_all(&req).map_err(|e| e.to_string())?;

            let mut auth_resp = [0u8; 2];
            stream.read_exact(&mut auth_resp).map_err(|e| e.to_string())?;
            if auth_resp[1] != 0x00 {
                return Err("SOCKS5 authentication failed".to_string());
            }
        }
        _ => return Err("SOCKS5 no acceptable auth method".to_string()),
    }

    let oct = dst_ip.octets();
    let p_bytes = dst_port.to_be_bytes();
    let connect_req = [
        0x05, 0x01, 0x00, 0x01, oct[0], oct[1], oct[2], oct[3], p_bytes[0], p_bytes[1],
    ];
    stream.write_all(&connect_req).map_err(|e| e.to_string())?;

    let mut rep_hdr = [0u8; 4];
    stream.read_exact(&mut rep_hdr).map_err(|e| e.to_string())?;
    if rep_hdr[0] != 0x05 || rep_hdr[1] != 0x00 {
        return Err(format!("SOCKS5 connect rejected: code {}", rep_hdr[1]));
    }

    let skip_len = match rep_hdr[3] {
        0x01 => 6,
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).map_err(|e| e.to_string())?;
            len[0] as usize + 2
        }
        0x04 => 18,
        _ => return Err("Invalid SOCKS5 address type".to_string()),
    };
    let mut discard = vec![0u8; skip_len];
    stream.read_exact(&mut discard).map_err(|e| e.to_string())?;

    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(None);
    Ok(stream)
}

fn build_ipv4_udp_packet(
    src_ip: Ipv4Addr,
    src_port: u16,
    dst_ip: Ipv4Addr,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = 8 + payload.len();
    let total_len = 20 + udp_len;
    let mut pkt = vec![0u8; total_len];

    write_ipv4_header(&mut pkt[..20], total_len as u16, IP_PROTO_UDP, src_ip, dst_ip);

    pkt[20..22].copy_from_slice(&src_port.to_be_bytes());
    pkt[22..24].copy_from_slice(&dst_port.to_be_bytes());
    pkt[24..26].copy_from_slice(&(udp_len as u16).to_be_bytes());
    pkt[28..].copy_from_slice(payload);

    let mut csum = transport_checksum(src_ip, dst_ip, IP_PROTO_UDP, &pkt[20..]);
    if csum == 0 {
        csum = 0xFFFF;
    }
    pkt[26..28].copy_from_slice(&csum.to_be_bytes());
    pkt
}

#[allow(clippy::too_many_arguments)]
fn build_ipv4_tcp_packet(
    src_ip: Ipv4Addr,
    src_port: u16,
    dst_ip: Ipv4Addr,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    payload: &[u8],
) -> Vec<u8> {
    let tcp_len = 20 + payload.len();
    let total_len = 20 + tcp_len;
    let mut pkt = vec![0u8; total_len];

    write_ipv4_header(&mut pkt[..20], total_len as u16, IP_PROTO_TCP, src_ip, dst_ip);

    pkt[20..22].copy_from_slice(&src_port.to_be_bytes());
    pkt[22..24].copy_from_slice(&dst_port.to_be_bytes());
    pkt[24..28].copy_from_slice(&seq.to_be_bytes());
    pkt[28..32].copy_from_slice(&ack.to_be_bytes());
    pkt[32] = 5 << 4;
    pkt[33] = flags;
    pkt[34..36].copy_from_slice(&65535u16.to_be_bytes());
    pkt[40..].copy_from_slice(payload);

    let csum = transport_checksum(src_ip, dst_ip, IP_PROTO_TCP, &pkt[20..]);
    pkt[36..38].copy_from_slice(&csum.to_be_bytes());
    pkt
}

fn write_ipv4_header(
    hdr: &mut [u8],
    total_len: u16,
    protocol: u8,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
) {
    hdr[0] = 0x45;
    hdr[1] = 0;
    hdr[2..4].copy_from_slice(&total_len.to_be_bytes());
    hdr[4..6].copy_from_slice(&0u16.to_be_bytes());
    hdr[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
    hdr[8] = 64;
    hdr[9] = protocol;
    hdr[10..12].copy_from_slice(&0u16.to_be_bytes());
    hdr[12..16].copy_from_slice(&src_ip.octets());
    hdr[16..20].copy_from_slice(&dst_ip.octets());

    let csum = ones_complement_checksum(hdr);
    hdr[10..12].copy_from_slice(&csum.to_be_bytes());
}

fn transport_checksum(src_ip: Ipv4Addr, dst_ip: Ipv4Addr, protocol: u8, segment: &[u8]) -> u16 {
    let mut sum = 0u32;
    for chunk in src_ip.octets().chunks_exact(2) {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    for chunk in dst_ip.octets().chunks_exact(2) {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    sum += protocol as u32;
    sum += segment.len() as u32;
    sum = add_bytes_to_sum(sum, segment);
    fold_checksum(sum)
}

fn ones_complement_checksum(data: &[u8]) -> u16 {
    fold_checksum(add_bytes_to_sum(0, data))
}

fn add_bytes_to_sum(mut sum: u32, data: &[u8]) -> u32 {
    let mut chunks = data.chunks_exact(2);
    for c in &mut chunks {
        sum += u16::from_be_bytes([c[0], c[1]]) as u32;
    }
    if let Some(&rem) = chunks.remainder().first() {
        sum += (rem as u32) << 8;
    }
    sum
}

fn fold_checksum(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_config_parsing() {
        assert_eq!(ProxyConfig::parse("").unwrap(), ProxyConfig::Direct);
        assert_eq!(
            ProxyConfig::parse("socks5://127.0.0.1:1080").unwrap(),
            ProxyConfig::Socks5 {
                host: "127.0.0.1".to_string(),
                port: 1080,
                auth: None,
            }
        );
        assert_eq!(
            ProxyConfig::parse("socks5://alice:secret@10.0.0.5:9050").unwrap(),
            ProxyConfig::Socks5 {
                host: "10.0.0.5".to_string(),
                port: 9050,
                auth: Some(("alice".to_string(), "secret".to_string())),
            }
        );
        assert!(ProxyConfig::parse("invalid-no-port").is_err());
    }

    #[test]
    fn ipv4_udp_and_tcp_checksums_verify() {
        let udp = build_ipv4_udp_packet(
            Ipv4Addr::new(8, 8, 8, 8),
            53,
            Ipv4Addr::new(10, 0, 0, 2),
            51234,
            b"dns-reply",
        );
        assert_eq!(ones_complement_checksum(&udp[..20]), 0);
        assert_eq!(
            transport_checksum(
                Ipv4Addr::new(8, 8, 8, 8),
                Ipv4Addr::new(10, 0, 0, 2),
                IP_PROTO_UDP,
                &udp[20..]
            ),
            0
        );

        let tcp = build_ipv4_tcp_packet(
            Ipv4Addr::new(1, 1, 1, 1),
            443,
            Ipv4Addr::new(10, 0, 0, 2),
            40000,
            100,
            200,
            TCP_SYN | TCP_ACK,
            b"hi",
        );
        assert_eq!(ones_complement_checksum(&tcp[..20]), 0);
        assert_eq!(
            transport_checksum(
                Ipv4Addr::new(1, 1, 1, 1),
                Ipv4Addr::new(10, 0, 0, 2),
                IP_PROTO_TCP,
                &tcp[20..]
            ),
            0
        );
    }
}
