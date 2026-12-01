use bytes::{Buf, BytesMut};
use dashmap::DashMap;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpListener as TokioTcpListener;
#[cfg(test)]
use tokio::net::TcpStream as TokioTcpStream;
use tokio::sync::{Mutex, RwLock};

use crate::sip::core::parser::Parser;
use crate::sip::core::SipMessage;

/// RFC 3261 §18.2.2：对经 TCP 到达的请求，响应必须经同一 TCP 连接返回。
///
/// `process_tcp_message` 处理请求前登记 (TCP 对端地址 → 连接管理器)，
/// `SipServer::send_response` 发送响应时优先查此表走 TCP，查不到再走 UDP。
/// 连接关闭时移除对应表项。
static TCP_RESPONSE_ROUTES: OnceLock<DashMap<SocketAddr, TcpConnectionManager>> = OnceLock::new();

pub fn tcp_response_routes() -> &'static DashMap<SocketAddr, TcpConnectionManager> {
    TCP_RESPONSE_ROUTES.get_or_init(DashMap::new)
}

pub struct TcpListener {
    listener: TokioTcpListener,
    addr: SocketAddr,
}

impl TcpListener {
    pub async fn bind(addr: &str) -> anyhow::Result<Self> {
        let listener = TokioTcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;
        Ok(Self {
            listener,
            addr: local_addr,
        })
    }

    /// 接受连接并**拆成读写两半**。
    ///
    /// 必须拆开：读循环会长时间阻塞在读上，如果和响应发送共用同一把锁，
    /// 「读循环持锁等数据」与「响应处理持锁写数据」会互相阻塞甚至死锁
    /// （实测：TCP 设备 REGISTER 后平台一个字节都回不出来）。
    pub async fn accept(&mut self) -> anyhow::Result<(TcpReader, OwnedWriteHalf, SocketAddr)> {
        let (stream, addr) = self.listener.accept().await?;
        let (read_half, write_half) = stream.into_split();
        Ok((TcpReader::new(read_half), write_half, addr))
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }
}

/// SIP 单条消息（头部 + 正文）的字节上限。
///
/// 用于两处兜底：① 对端谎报一个巨大的 `Content-Length`；② 对端连头结束标记
/// 都不发，只灌字节 —— 两种情况都不能让服务端缓冲无限增长。
pub const MAX_SIP_MESSAGE_BYTES: usize = 1024 * 1024;

/// 接收缓冲的硬上限：一���大消息 + 下一条消息的一部分。
pub const MAX_SIP_BUFFER_BYTES: usize = MAX_SIP_MESSAGE_BYTES * 2;

/// 从字节缓冲里切出一条**完整**的 SIP 消息（按 `Content-Length` 分帧）。
///
/// ## 为什么只在头部做文本化
///
/// SIP 头部恒为 ASCII，但**正文不一定是 UTF-8** —— 真实国标设备的报文正文
/// 常见 `<?xml version="1.0" encoding="GB2312"?>`，其中的中文按 GB2312 编码，
/// 对 UTF-8 来说是非法字节。
///
/// 此前这里是 `String::from_utf8(整个缓冲)`：正文里出现**一个**非法字节，整块
/// 缓冲就变成 `Err`，被当成「消息还没收全」而永远不解析 —— 于是该设备此后
/// **所有**报文（ACK / BYE / 目录 / 心跳）都堵在缓冲里不再被处理，表现为
/// 「设备在线但平台毫无反应」；同时缓冲没有任何上限，持续增长。
/// （UDP 路径走 `Parser::parse` 的 `from_utf8_lossy`，所以同一个设备走 UDP
/// 一切正常 —— 只有 TCP 会被这一个字节废掉。）
///
/// 现在改成：头结束标记在**字节层**找，只有头部做文本化，正文原样切出，
/// 解析交给 `Parser::parse`（内部已是 `from_utf8_lossy`）。
///
/// ## 返回值
/// - `Ok(None)`：消息还没收全，等更多字节；
/// - `Err`：缓冲已不可信（超上限），调用方**必须断开**这条连接。
pub fn take_sip_message(buf: &mut BytesMut) -> anyhow::Result<Option<(SipMessage, Vec<u8>)>> {
    // RFC 3261 §7.5: stream transports ignore CRLF before the start line.
    while buf.starts_with(b"\r\n") {
        buf.advance(2);
    }
    if buf.is_empty() {
        return Ok(None);
    }

    // 头结束标记在**字节层**找（`\r\n\r\n`）
    let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        // 连头都没结束：缓冲已经大到不可能是合法头部 → 报错，让调用方断开
        if buf.len() > MAX_SIP_MESSAGE_BYTES {
            anyhow::bail!(
                "SIP 头部未在 {} 字节内结束，判定为无效流",
                MAX_SIP_MESSAGE_BYTES
            );
        }
        return Ok(None);
    };

    if header_end + 4 > MAX_SIP_MESSAGE_BYTES {
        anyhow::bail!("SIP 头部超过消息大小上限");
    }
    // 只有头部需要文本化（正文可能是任意字节）。先展开折行，再对长度头
    // 做唯一性及数值校验，避免无效长度被当作零导致后续报文错帧。
    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let mut content_length: Option<String> = None;
    let mut previous_header = false;
    let mut previous_is_length = false;
    for line in header_text.split("\r\n").skip(1) {
        if line.starts_with(' ') || line.starts_with('\t') {
            if !previous_header {
                anyhow::bail!("SIP 头部折行没有前置字段");
            }
            if previous_is_length {
                if let Some(value) = content_length.as_mut() {
                    value.push(' ');
                    value.push_str(line.trim());
                }
            }
            continue;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("无效 SIP 头部"))?;
        let name = name.trim();
        if name.is_empty() {
            anyhow::bail!("空 SIP 头部名称");
        }
        previous_header = true;
        previous_is_length =
            name.eq_ignore_ascii_case("content-length") || name.eq_ignore_ascii_case("l");
        if previous_is_length {
            if content_length.is_some() {
                anyhow::bail!("重复的 SIP Content-Length");
            }
            content_length = Some(value.trim().to_owned());
        }
    }

    let body_start = header_end + 4;
    let length = content_length.ok_or_else(|| anyhow::anyhow!("缺少 SIP Content-Length"))?;
    let length = length.trim();
    if length.is_empty() || !length.bytes().all(|b| b.is_ascii_digit()) {
        anyhow::bail!("无效 SIP Content-Length");
    }
    let body_len: usize = length
        .parse()
        .map_err(|_| anyhow::anyhow!("SIP Content-Length 超出范围"))?;
    if body_len > MAX_SIP_MESSAGE_BYTES - body_start {
        anyhow::bail!(
            "SIP Content-Length {} 与头部合计超过上限 {}",
            body_len,
            MAX_SIP_MESSAGE_BYTES
        );
    }
    let total_len = body_start + body_len;
    if buf.len() < total_len {
        return Ok(None);
    }

    let message_bytes = buf.split_to(total_len).freeze();
    let message = Parser::parse(&message_bytes)?;
    Ok(Some((message, message_bytes.to_vec())))
}

/// TCP 连接的**读半**：把字节流按 Content-Length 切成一条条 SIP 消息。
///
/// 与写半分开持有，读循环阻塞等待数据时不会占住发送路径。
pub struct TcpReader {
    stream: OwnedReadHalf,
    read_buffer: BytesMut,
}

impl TcpReader {
    pub fn new(stream: OwnedReadHalf) -> Self {
        Self {
            stream,
            read_buffer: BytesMut::with_capacity(65535),
        }
    }

    /// 读取一条完整消息，同时返回**原始字节**。
    ///
    /// 返回原始字节是刻意的：此前的做法是「读到消息 → `format!("{}", msg)`
    /// 重新序列化 → 再交给 `handle_packet` 解析」，而 `Display` 当时只写
    /// `\n`，导致重解析后**头字段全部丢失**。直接下发原始字节，
    /// 既省一次往返，也不再把正确性押在序列化实现上。
    pub async fn read_message(&mut self) -> anyhow::Result<Option<(SipMessage, Vec<u8>)>> {
        loop {
            if let Some(msg) = self.try_parse_message()? {
                return Ok(Some(msg));
            }

            let mut buf = vec![0u8; 8192];
            let n = self.stream.read(&mut buf).await?;
            if n == 0 {
                return Ok(None);
            }
            self.read_buffer.extend_from_slice(&buf[..n]);
            // 缓冲封顶：切不出完整消息且缓冲已超上限 → 报错，调用方会断开连接。
            // （此前这里没有任何上限，一个不发头结束标记的对端就能把内存撑爆。）
            if self.read_buffer.len() > MAX_SIP_BUFFER_BYTES {
                anyhow::bail!(
                    "SIP TCP 接收缓冲超过 {} 字节仍未切出完整消息，判定为无效流并断开",
                    MAX_SIP_BUFFER_BYTES
                );
            }
        }
    }

    pub fn peer_addr(&self) -> std::io::Result<SocketAddr> {
        self.stream.peer_addr()
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.stream.local_addr()
    }

    fn try_parse_message(&mut self) -> anyhow::Result<Option<(SipMessage, Vec<u8>)>> {
        take_sip_message(&mut self.read_buffer)
    }
}

#[derive(Clone)]
pub struct TcpConnectionManager {
    /// 对端地址 → **写半**。写半单独加锁：读循环不持有它，
    /// 因此"平台主动发请求"与"回响应"不会再与读阻塞互相顶住。
    connections: Arc<RwLock<HashMap<SocketAddr, (uuid::Uuid, Arc<Mutex<OwnedWriteHalf>>)>>>,
    max_connections: usize,
}

impl TcpConnectionManager {
    pub fn new() -> Self {
        Self {
            connections: Arc::new(RwLock::new(HashMap::new())),
            max_connections: 1000,
        }
    }

    pub fn with_max_connections(max: usize) -> Self {
        Self {
            connections: Arc::new(RwLock::new(HashMap::new())),
            max_connections: max,
        }
    }

    pub async fn add_connection(
        &self,
        addr: SocketAddr,
        stream: OwnedWriteHalf,
    ) -> Arc<Mutex<OwnedWriteHalf>> {
        self.add_connection_with_generation(addr, stream, uuid::Uuid::new_v4())
            .await
    }

    pub async fn add_connection_with_generation(
        &self,
        addr: SocketAddr,
        stream: OwnedWriteHalf,
        generation: uuid::Uuid,
    ) -> Arc<Mutex<OwnedWriteHalf>> {
        let mut guard = self.connections.write().await;
        // 同址重连：旧写半已被新连接取代
        guard.remove(&addr);
        if guard.len() >= self.max_connections {
            tracing::warn!(
                "TCP 连接数已达上限 {}，仍接受新连接 {}（避免设备静默失联）",
                self.max_connections,
                addr
            );
        }
        let connection = Arc::new(Mutex::new(stream));
        guard.insert(addr, (generation, connection.clone()));
        connection
    }

    pub async fn remove_connection_if_current(
        &self,
        addr: &SocketAddr,
        connection: &Arc<Mutex<OwnedWriteHalf>>,
    ) -> bool {
        let mut guard = self.connections.write().await;
        if !guard
            .get(addr)
            .is_some_and(|(_, current)| Arc::ptr_eq(current, connection))
        {
            return false;
        }
        guard.remove(addr);
        tcp_response_routes().remove_if(addr, |_, manager| {
            Arc::ptr_eq(&manager.connections, &self.connections)
        });
        true
    }

    pub async fn remove_connection(&self, addr: &SocketAddr) {
        self.connections.write().await.remove(addr);
    }

    pub async fn get_connection(&self, addr: &SocketAddr) -> Option<Arc<Mutex<OwnedWriteHalf>>> {
        self.connections
            .read()
            .await
            .get(addr)
            .map(|(_, connection)| connection.clone())
    }

    pub async fn send_to_generation(
        &self,
        addr: &SocketAddr,
        generation: uuid::Uuid,
        data: &str,
    ) -> anyhow::Result<bool> {
        let connection = self
            .connections
            .read()
            .await
            .get(addr)
            .and_then(|(id, connection)| (*id == generation).then(|| connection.clone()));
        let Some(connection) = connection else {
            return Ok(false);
        };
        let result = async {
            let mut stream = connection.lock().await;
            stream.write_all(data.as_bytes()).await?;
            stream.flush().await
        }
        .await;
        if result.is_err() {
            self.remove_connection_if_current(addr, &connection).await;
        }
        result?;
        Ok(true)
    }

    /// 经 TCP 发送一条 SIP 消息。
    ///
    /// 返回 `false` 表示**没有该对端的 TCP 连接**（调用方应回落到 UDP），
    /// 而不是"发送成功但什么都没做"。
    ///
    /// 此前这里是 `if let Some(conn) = … { … } Ok(())`：连接不存在时静默
    /// 返回成功，调用方无从判断消息到底有没有出去。`send_response` 正是靠
    /// "正好有连接"才没暴露该问题，而所有**出站请求**都只走 UDP。
    pub async fn send_to(&self, addr: &SocketAddr, data: &str) -> anyhow::Result<bool> {
        match self.get_connection(addr).await {
            Some(conn) => {
                let result = async {
                    let mut stream = conn.lock().await;
                    stream.write_all(data.as_bytes()).await?;
                    stream.flush().await?;
                    Ok::<(), std::io::Error>(())
                }
                .await;
                if result.is_err() {
                    self.remove_connection_if_current(addr, &conn).await;
                }
                result?;
                Ok(true)
            }
            None => {
                let guard = self.connections.read().await;
                if !guard.contains_key(addr) {
                    tcp_response_routes().remove_if(addr, |_, manager| {
                        Arc::ptr_eq(&manager.connections, &self.connections)
                    });
                }
                Ok(false)
            }
        }
    }

    /// 按 IP 找连接（端口可能因 NAT/重连而变化）
    pub async fn find_by_ip(&self, ip: std::net::IpAddr) -> Option<SocketAddr> {
        let guard = self.connections.read().await;
        guard.keys().find(|a| a.ip() == ip).copied()
    }

    pub async fn connection_count(&self) -> usize {
        self.connections.read().await.len()
    }

    pub async fn cleanup_stale_connections(&self) {
        let mut guard = self.connections.write().await;
        let addrs: Vec<SocketAddr> = guard.keys().cloned().collect();
        for addr in addrs {
            if let Some((_, conn)) = guard.get(&addr) {
                let is_stale = {
                    let stream = conn.lock().await;
                    stream.local_addr().is_err()
                };
                if is_stale {
                    guard.remove(&addr);
                }
            }
        }
    }
}

impl Default for TcpConnectionManager {
    fn default() -> Self {
        Self::new()
    }
}

/// 出站 SIP 请求的统一发送口。
///
/// # 为什么必须统一
///
/// RFC 3261 §18.1.1：请求必须发往目标 URI 的传输方式所对应的通道。
/// 以 **TCP 注册**的国标设备只在 TCP 连接上监听，平台若用 UDP 发请求，
/// 设备侧什么都不会收到（也不会有 ICMP 提示）——现象是"平台发了 BYE /
/// 目录查询 / PTZ / 云台控制，设备毫无反应"，而平台日志显示"已发送"。
///
/// 此前只有**响应**走了 TCP（`send_response` 按 `tcp_response_routes` 回同一
/// 连接），所有**出站请求**（INVITE/ACK/BYE/MESSAGE/INFO/SUBSCRIBE）都硬编码
/// 发 UDP：TCP 信令设备的可控性为零。
///
/// 匹配顺序：精确 `addr` → 同 IP（TCP 重连/NAT 后端口变化）→ UDP。
pub async fn send_sip_out(
    udp: &tokio::net::UdpSocket,
    addr: std::net::SocketAddr,
    message: &str,
    local: LocalSipAddress<'_>,
) -> anyhow::Result<bool> {
    Ok(send_sip_out_with_route(udp, addr, message, local)
        .await?
        .over_tcp)
}

/// 本级 SIP 地址：同一个 IP 上的 UDP 与 TCP 端口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalSipAddress<'a> {
    pub ip: &'a str,
    pub udp_port: u16,
    pub tcp_port: u16,
}

/// 平台发往设备的请求走 TCP 时的线缆形态。
///
/// 设备以 TCP 注册时出站请求改走它的 TCP 连接（见 [`send_sip_out_with_route_hook`]）。
/// 此前两种传输发的是同一条报文：Via 里写着 `SIP/2.0/UDP`，Contact 没有传输参数。
/// RFC 3261 §18.1.1 要求 Via 指明这条事务实际使用的传输；Contact 决定设备把对话内
/// 由它发起的请求发回哪个端口。这里把请求头里的 Via 改成 TCP 的传输与端口、Contact
/// 补上 `;transport=tcp`，正文不动。与本级 UDP 地址对不上的 Via / Contact（不是本级
/// 按本级地址写的）原样保留。
pub(crate) fn tcp_wire_form(message: &str, local: LocalSipAddress<'_>) -> String {
    let (headers, rest) = match message.find("\r\n\r\n") {
        Some(at) => (&message[..at], &message[at..]),
        None => (message, ""),
    };
    let udp_sent_by = format!("{}:{}", local.ip, local.udp_port);
    let tcp_sent_by = format!("{}:{}", local.ip, local.tcp_port);
    let mut out = String::with_capacity(message.len() + 32);
    for (index, line) in headers.split("\r\n").enumerate() {
        if index > 0 {
            out.push_str("\r\n");
        }
        let (name, value) = line.split_once(':').unwrap_or((line, ""));
        // 紧凑头名（RFC 3261 §7.3.3）：`v` 就是 Via，`m` 就是 Contact。
        let name = name.trim();
        let is_via = name.eq_ignore_ascii_case("via") || name.eq_ignore_ascii_case("v");
        let is_contact = name.eq_ignore_ascii_case("contact") || name.eq_ignore_ascii_case("m");
        if is_via {
            out.push_str(name);
            out.push(':');
            out.push_str(&tcp_via_value(value, &udp_sent_by, &tcp_sent_by));
        } else if is_contact {
            out.push_str(name);
            out.push(':');
            out.push_str(&tcp_contact_value(value, &udp_sent_by, &tcp_sent_by));
        } else {
            out.push_str(line);
        }
    }
    out.push_str(rest);
    out
}

/// Via 头的值：传输层改成 TCP；sent-by 是本级 UDP 地址时换成 TCP 端口。
fn tcp_via_value(value: &str, udp_sent_by: &str, tcp_sent_by: &str) -> String {
    let mut value = value.to_string();
    if let Some(at) = value.find("SIP/2.0/") {
        let transport = at + "SIP/2.0/".len();
        if value[transport..].starts_with("UDP") {
            value.replace_range(transport..transport + 3, "TCP");
        }
    }
    if value.contains(udp_sent_by) {
        value = value.replacen(udp_sent_by, tcp_sent_by, 1);
    }
    value
}

/// Contact 头的值：本级 UDP 地址上的 URI 换成 TCP 端口并带上 `transport=tcp`。
/// 已经写了传输参数的 URI 不动。
fn tcp_contact_value(value: &str, udp_sent_by: &str, tcp_sent_by: &str) -> String {
    if value.contains("transport=") {
        return value.to_string();
    }
    let udp_host = format!("@{udp_sent_by}");
    let tcp_host = format!("@{tcp_sent_by}");
    let plain = format!("{udp_host}>");
    let parameterised = format!("{udp_host};");
    if value.contains(&plain) {
        value.replacen(&plain, &format!("{tcp_host};transport=tcp>"), 1)
    } else if value.contains(&parameterised) {
        value.replacen(&parameterised, &format!("{tcp_host};transport=tcp;"), 1)
    } else {
        value.to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SentSipRoute {
    pub over_tcp: bool,
    pub peer: SocketAddr,
}

/// Send one request, choosing the wire form only once the transport route is
/// known: the message as written over UDP, its [`tcp_wire_form`] over TCP.
pub async fn send_sip_out_with_route(
    udp: &tokio::net::UdpSocket,
    addr: std::net::SocketAddr,
    message: &str,
    local: LocalSipAddress<'_>,
) -> anyhow::Result<SentSipRoute> {
    send_sip_out_with_variants(udp, addr, message, &tcp_wire_form(message, local)).await
}

/// Only a single registered connection for this IP is safe to use.
fn unique_tcp_route(
    ip: std::net::IpAddr,
    routes: impl IntoIterator<Item = (SocketAddr, TcpConnectionManager)>,
) -> Option<(TcpConnectionManager, SocketAddr)> {
    let mut matches = routes.into_iter().filter(|(peer, _)| peer.ip() == ip);
    let (peer, manager) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some((manager, peer))
}

/// Choose the wire form only after the transport route is known.
pub async fn send_sip_out_with_variants(
    udp: &tokio::net::UdpSocket,
    addr: std::net::SocketAddr,
    udp_message: &str,
    tcp_message: &str,
) -> anyhow::Result<SentSipRoute> {
    send_sip_out_with_route_hook(udp, addr, udp_message, tcp_message, |_| Ok(())).await
}

/// Bind transaction state before writing, including on transport fallback.
pub(crate) async fn send_sip_out_with_route_hook(
    udp: &tokio::net::UdpSocket,
    addr: std::net::SocketAddr,
    udp_message: &str,
    tcp_message: &str,
    mut before_send: impl FnMut(SentSipRoute) -> anyhow::Result<()>,
) -> anyhow::Result<SentSipRoute> {
    // 精确地址命中优先
    let exact = {
        let routes = tcp_response_routes();
        routes.get(&addr).map(|r| r.value().clone())
    };
    if let Some(mgr) = exact {
        before_send(SentSipRoute {
            over_tcp: true,
            peer: addr,
        })?;
        match mgr.send_to(&addr, tcp_message).await {
            Ok(true) => {
                tracing::debug!("SIP request sent over TCP to {}", addr);
                return Ok(SentSipRoute {
                    over_tcp: true,
                    peer: addr,
                });
            }
            Ok(false) => {
                tracing::debug!("TCP 连接 {} 已不存在，回落发送（目标 {}）", addr, addr);
            }
            Err(e) => {
                tracing::warn!("TCP 发送到 {} 失败，回落 UDP: {}", addr, e);
            }
        }
    }

    // 精确地址没命中：按 IP 兜底（同一设备重连后源端口会变）。
    //
    // **必须唯一**：同一 NAT 出口后面通常挂着多台设备，各自一条 TCP 连接。
    // 如果同 IP 有多条连接还硬挑第一条，就会把给 A 设备的 BYE 发到 B 设备
    // 的连接上 —— 比回落到 UDP 更糟（错误地"成功"了）。因此只在
    // 该 IP 恰好只有一条连接时才兜底。
    let by_ip = unique_tcp_route(
        addr.ip(),
        tcp_response_routes()
            .iter()
            .map(|entry| (*entry.key(), entry.value().clone())),
    );
    if let Some((mgr, tcp_addr)) = by_ip {
        before_send(SentSipRoute {
            over_tcp: true,
            peer: tcp_addr,
        })?;
        match mgr.send_to(&tcp_addr, tcp_message).await {
            Ok(true) => {
                tracing::debug!("SIP request sent over TCP to {} (按 IP 匹配)", tcp_addr);
                return Ok(SentSipRoute {
                    over_tcp: true,
                    peer: tcp_addr,
                });
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!("TCP 发送到 {} 失败，回落 UDP: {}", tcp_addr, e);
            }
        }
    }

    before_send(SentSipRoute {
        over_tcp: false,
        peer: addr,
    })?;
    udp.send_to(udp_message.as_bytes(), addr).await?;
    Ok(SentSipRoute {
        over_tcp: false,
        peer: addr,
    })
}

#[cfg(test)]
mod outbound_transport_tests {
    use super::*;

    fn test_local() -> LocalSipAddress<'static> {
        LocalSipAddress {
            ip: "192.0.2.1",
            udp_port: 5060,
            tcp_port: 5061,
        }
    }

    fn invite(udp_via: &str, contact: &str) -> String {
        format!(
            "INVITE sip:channel@192.0.2.9:5060 SIP/2.0\r\n\
             Via: {udp_via}\r\n\
             From: <sip:34020000002000000001@192.0.2.1:5060>;tag=local\r\n\
             To: <sip:channel@192.0.2.9:5060>\r\n\
             Call-ID: call\r\n\
             CSeq: 1 INVITE\r\n\
             Contact: {contact}\r\n\
             Content-Type: application/sdp\r\n\
             Content-Length: 7\r\n\
             \r\n\
             v=0\r\n\
             o=- 1 0 IN IP4 192.0.2.1:5060\r\n\
             s=Play\r\n\
             "
        )
    }

    /// 走 TCP 时 Via 的传输与端口换成 TCP 的，Contact 带上 `transport=tcp`，正文不动
    /// （正文里恰好出现本级 UDP 地址、甚至有一行长得像请求头，也不动）。
    #[test]
    fn tcp_wire_form_rewrites_via_and_contact_and_leaves_the_body() {
        let message = invite(
            "SIP/2.0/UDP 192.0.2.1:5060;branch=z9hG4bK1;rport",
            "<sip:34020000002000000001@192.0.2.1:5060>",
        ) + "Via: SIP/2.0/UDP 192.0.2.1:5060;branch=in-the-body\r\n";
        let tcp = tcp_wire_form(&message, test_local());
        assert!(
            tcp.contains("Via: SIP/2.0/TCP 192.0.2.1:5061;branch=z9hG4bK1;rport\r\n"),
            "{tcp}"
        );
        assert!(
            tcp.ends_with("Via: SIP/2.0/UDP 192.0.2.1:5060;branch=in-the-body\r\n"),
            "a header-looking line in the body was rewritten: {tcp}"
        );
        assert!(
            tcp.contains("Contact: <sip:34020000002000000001@192.0.2.1:5061;transport=tcp>\r\n"),
            "{tcp}"
        );
        assert!(
            tcp.contains("\r\n\r\nv=0\r\no=- 1 0 IN IP4 192.0.2.1:5060\r\ns=Play\r\n"),
            "{tcp}"
        );
        assert!(
            !tcp.contains("Via: SIP/2.0/UDP 192.0.2.1:5060;branch=z9hG4bK1"),
            "the request Via was left on UDP: {tcp}"
        );
    }

    /// 已经带参数的 Contact URI、别的传输（TLS）、紧凑头名都按同样规则处理。
    #[test]
    fn tcp_wire_form_handles_parameters_and_compact_names() {
        let message = invite(
            "SIP/2.0/TLS 192.0.2.1:5061;branch=z9hG4bK2",
            "<sip:34020000002000000001@192.0.2.1:5060;line=1>",
        );
        let tcp = tcp_wire_form(&message, test_local());
        assert!(
            tcp.contains("Via: SIP/2.0/TLS 192.0.2.1:5061;branch=z9hG4bK2\r\n"),
            "{tcp}"
        );
        assert!(
            tcp.contains(
                "Contact: <sip:34020000002000000001@192.0.2.1:5061;transport=tcp;line=1>\r\n"
            ),
            "{tcp}"
        );

        let compact = "MESSAGE sip:channel@192.0.2.9:5060 SIP/2.0\r\nv: SIP/2.0/UDP 192.0.2.1:5060;branch=b\r\nm: <sip:34020000002000000001@192.0.2.1:5060>\r\n\r\nbody";
        let tcp = tcp_wire_form(compact, test_local());
        assert!(
            tcp.contains("v: SIP/2.0/TCP 192.0.2.1:5061;branch=b\r\n"),
            "{tcp}"
        );
        assert!(
            tcp.contains("m: <sip:34020000002000000001@192.0.2.1:5061;transport=tcp>\r\n"),
            "{tcp}"
        );
        assert!(tcp.ends_with("\r\n\r\nbody"), "{tcp}");
    }

    /// 不是按本级地址写的 Via / Contact、已经写明传输的 Contact、没有头部的报文，原样保留。
    #[test]
    fn tcp_wire_form_leaves_what_it_does_not_own() {
        let message = invite(
            "SIP/2.0/UDP 198.51.100.7:5060;branch=z9hG4bK3",
            "<sip:34020000002000000001@198.51.100.7:5060;transport=udp>",
        );
        let tcp = tcp_wire_form(&message, test_local());
        assert!(
            tcp.contains("Via: SIP/2.0/TCP 198.51.100.7:5060;branch=z9hG4bK3\r\n"),
            "{tcp}"
        );
        assert!(
            tcp.contains("Contact: <sip:34020000002000000001@198.51.100.7:5060;transport=udp>\r\n"),
            "{tcp}"
        );

        let headerless = "OPTIONS sip:channel@192.0.2.9:5060 SIP/2.0\r\nVia: SIP/2.0/UDP 192.0.2.1:5060;branch=b";
        assert_eq!(
            tcp_wire_form(headerless, test_local()),
            "OPTIONS sip:channel@192.0.2.9:5060 SIP/2.0\r\nVia: SIP/2.0/TCP 192.0.2.1:5061;branch=b"
        );
    }

    /// 经 UDP 发出时报文一个字节都不变。
    #[tokio::test]
    async fn the_udp_wire_form_is_the_message_itself() {
        let _guard = route_lock().lock().await;
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let message = invite(
            "SIP/2.0/UDP 192.0.2.1:5060;branch=z9hG4bK4;rport",
            "<sip:34020000002000000001@192.0.2.1:5060>",
        );
        let route = send_sip_out_with_route(&udp, peer_addr, &message, test_local())
            .await
            .unwrap();
        assert!(!route.over_tcp);
        let mut buf = [0u8; 2048];
        let (n, _) = peer.recv_from(&mut buf).await.unwrap();
        assert_eq!(std::str::from_utf8(&buf[..n]).unwrap(), message);
    }

    /// 设备有 TCP 连接时，经单一报文入口发出的请求带着 TCP 的 Via 与 Contact 到达设备。
    #[tokio::test]
    async fn a_request_routed_over_tcp_arrives_in_its_tcp_wire_form() {
        let _guard = route_lock().lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen_addr = listener.local_addr().unwrap();
        let client = TokioTcpStream::connect(listen_addr).await.unwrap();
        let (_r, w) = client.into_split();
        let mgr = TcpConnectionManager::new();
        mgr.add_connection(listen_addr, w).await;
        tcp_response_routes().insert(listen_addr, mgr);
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

        let message = invite(
            "SIP/2.0/UDP 192.0.2.1:5060;branch=z9hG4bK5;rport",
            "<sip:34020000002000000001@192.0.2.1:5060>",
        );
        let route = send_sip_out_with_route(&udp, listen_addr, &message, test_local())
            .await
            .unwrap();
        assert!(route.over_tcp);
        let (mut accepted, _) = listener.accept().await.unwrap();
        let expected = tcp_wire_form(&message, test_local());
        let mut buf = vec![0u8; expected.len()];
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            accepted.read_exact(&mut buf),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&buf), expected);
        assert!(String::from_utf8_lossy(&buf).contains("Via: SIP/2.0/TCP 192.0.2.1:5061;"));
        tcp_response_routes().remove(&listen_addr);
    }

    #[test]
    fn unique_route_counts_connections_instead_of_managers() {
        let manager = TcpConnectionManager::new();
        let device: SocketAddr = "192.0.2.1:5000".parse().unwrap();
        let other: SocketAddr = "192.0.2.2:5001".parse().unwrap();
        let same_ip: SocketAddr = "192.0.2.1:5002".parse().unwrap();
        let selected = unique_tcp_route(
            device.ip(),
            vec![(device, manager.clone()), (other, manager.clone())],
        );
        assert_eq!(selected.map(|(_, peer)| peer), Some(device));
        let ambiguous = unique_tcp_route(
            device.ip(),
            vec![(device, manager.clone()), (same_ip, manager)],
        );
        assert!(
            ambiguous.is_none(),
            "same IP with multiple connections must not be guessed"
        );
    }

    #[tokio::test]
    async fn failed_old_send_preserves_replacement_route() {
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let first = TokioTcpStream::connect(addr).await.unwrap();
        let (_peer, _) = listener.accept().await.unwrap();
        let manager = TcpConnectionManager::new();
        let old = manager.add_connection(addr, first.into_split().1).await;
        tcp_response_routes().insert(addr, manager.clone());
        let mut old_write = old.lock().await;
        old_write.shutdown().await.unwrap();
        let udp = Arc::new(tokio::net::UdpSocket::bind("[::1]:0").await.unwrap());
        let udp_for_task = udp.clone();
        let sender = tokio::spawn(async move {
            send_sip_out_with_route(&udp_for_task, addr, "old", test_local()).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while Arc::strong_count(&old) < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let second = TokioTcpStream::connect(addr).await.unwrap();
        let (_new_peer, _) = listener.accept().await.unwrap();
        manager.add_connection(addr, second.into_split().1).await;
        drop(old_write);
        sender.await.unwrap().unwrap();
        assert!(
            tcp_response_routes().contains_key(&addr),
            "old send must not delete the new route"
        );
        tcp_response_routes().remove(&addr);
    }

    #[tokio::test]
    async fn old_connection_cleanup_preserves_replacement() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let first = TokioTcpStream::connect(addr).await.unwrap();
        let (_first_peer, _) = listener.accept().await.unwrap();
        let second = TokioTcpStream::connect(addr).await.unwrap();
        let (mut second_peer, _) = listener.accept().await.unwrap();
        let manager = TcpConnectionManager::new();
        manager.add_connection(addr, first.into_split().1).await;
        let old = manager.get_connection(&addr).await.unwrap();
        manager.add_connection(addr, second.into_split().1).await;
        // Simulate the old connection's reader finishing after replacement.
        assert!(!manager.remove_connection_if_current(&addr, &old).await);
        assert!(manager.send_to(&addr, "new connection").await.unwrap());
        let mut bytes = [0; 14];
        second_peer.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"new connection");
    }

    /// `tcp_response_routes()` 是进程级全局表，而这些用例都在 127.0.0.1 上
    /// 建连接 —— 并行执行会互相看到对方的连接（IP 兜底尤其明显）。
    /// 用一把异步锁把它们串行化，保证用例之间互不干扰。
    fn route_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    /// 以 TCP 注册的设备，出站请求必须走 TCP。
    ///
    /// 背景：本项目此前只有**响应**会按 RFC 3261 §18.2.2 回到同一 TCP 连接，
    /// 所有**出站请求**（INVITE/ACK/BYE/MESSAGE/INFO/SUBSCRIBE）都硬编码走
    /// UDP —— TCP 信令设备完全不可控（发了没反应，日志却显示"已发送"）。
    #[tokio::test]
    async fn outbound_request_prefers_tcp_connection() {
        let _guard = route_lock().lock().await;
        // 模拟设备侧：监听一个 TCP 端口，等平台连上来
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen_addr = listener.local_addr().unwrap();

        // 平台侧作为 TCP 客户端接入，并把连接登记进路由表（真实流程里
        // 是设备连平台，这里用「平台连模拟设备」同样能验证发送通道选择）
        let client = TokioTcpStream::connect(listen_addr).await.unwrap();
        let (_r, w) = client.into_split();
        let mgr = TcpConnectionManager::new();
        mgr.add_connection(listen_addr, w).await;
        tcp_response_routes().insert(listen_addr, mgr.clone());

        // 一个只会被 UDP 命中的假目标（不会被调用）
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_peer_addr = udp_peer.local_addr().unwrap();

        let msg = "BYE sip:dev@127.0.0.1 SIP/2.0\r\nCall-ID: tcp-test\r\n\r\n";
        let route = send_sip_out_with_variants(&udp, listen_addr, "udp variant", msg)
            .await
            .unwrap();
        assert!(route.over_tcp, "存在 TCP 连接时必须走 TCP");

        // 设备侧应收到完整消息
        let (mut accepted, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; msg.len()];
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            accepted.read_exact(&mut buf),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&buf), msg);

        // UDP 侧不应有任何数据
        let mut probe = [0u8; 8];
        match tokio::time::timeout(
            std::time::Duration::from_millis(200),
            udp_peer.recv_from(&mut probe),
        )
        .await
        {
            Err(_) => {}
            Ok(Ok((n, from))) => panic!("不应走 UDP，但收到 {} 字节来自 {}", n, from),
            Ok(Err(e)) => panic!("UDP 探测失败: {}", e),
        }

        // 同一管理器还有另一 IP 的设备时，不能重复计数目标连接。
        let other_addr: SocketAddr = "192.0.2.123:5060".parse().unwrap();
        let other_client = TokioTcpStream::connect(listen_addr).await.unwrap();
        mgr.add_connection(other_addr, other_client.into_split().1)
            .await;
        tcp_response_routes().insert(other_addr, mgr.clone());

        // 精确地址未命中时按 IP 兜底：换一个端口仍应命中同 IP 的连接
        let alt_addr: SocketAddr = format!("127.0.0.1:1").parse().unwrap();
        let route = send_sip_out_with_route(&udp, alt_addr, msg, test_local())
            .await
            .unwrap();
        assert!(route.over_tcp);
        assert_eq!(route.peer, listen_addr);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            accepted.read_exact(&mut buf),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&buf), msg);

        tcp_response_routes().remove(&listen_addr);
        tcp_response_routes().remove(&other_addr);
        let _ = udp_peer_addr;
    }

    /// 没有任何 TCP 连接时必须回落 UDP，并如实返回 `false`。
    #[tokio::test]
    async fn outbound_request_falls_back_to_udp() {
        let _guard = route_lock().lock().await;
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();

        let msg = "MESSAGE sip:dev@127.0.0.1 SIP/2.0\r\nCall-ID: udp-test\r\n\r\n";
        let route = send_sip_out_with_variants(&udp, peer_addr, msg, "tcp variant")
            .await
            .unwrap();
        assert!(!route.over_tcp, "无 TCP 连接时必须如实报告走了 UDP");
        assert_eq!(route.peer, peer_addr);

        let mut buf = vec![0u8; msg.len()];
        let (n, _) = peer.recv_from(&mut buf).await.unwrap();
        assert_eq!(n, msg.len());
        assert_eq!(String::from_utf8_lossy(&buf), msg);
    }

    /// `send_to` 在连接不存在时必须返回 `Ok(false)` ——
    /// 此前固定返回 `Ok(())`，"发送成功"里混着"什么都没发"。
    #[tokio::test]
    async fn send_to_reports_missing_connection() {
        let mgr = TcpConnectionManager::new();
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert!(!mgr.send_to(&addr, "x").await.unwrap());
    }

    /// 连接建立后写入的是一整条 SIP 消息（含 `Content-Length`），
    /// 而不是裸字节 —— 否则设备侧无法按 SIP 分帧。
    #[tokio::test]
    async fn tcp_write_frames_message_with_content_length() {
        let _guard = route_lock().lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen_addr = listener.local_addr().unwrap();
        let client = TokioTcpStream::connect(listen_addr).await.unwrap();
        let (_r, w) = client.into_split();
        let mgr = TcpConnectionManager::new();
        mgr.add_connection(listen_addr, w).await;

        let msg = "MESSAGE sip:dev@127.0.0.1 SIP/2.0\r\nCall-ID: frame-test\r\n\r\n";
        assert!(mgr.send_to(&listen_addr, msg).await.unwrap());

        let (mut accepted, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 512];
        let n = accepted.read(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(
            text.starts_with("MESSAGE sip:dev@127.0.0.1 SIP/2.0\r\n"),
            "{}",
            text
        );
        assert!(text.contains("Call-ID: frame-test"), "{}", text);
    }
}

#[cfg(test)]
mod sip_framing_tests {
    use super::*;

    #[test]
    fn ignores_leading_crlf_even_when_fragmented() {
        let mut buf = BytesMut::from(&b"\r"[..]);
        assert!(take_sip_message(&mut buf).unwrap().is_none());
        buf.extend_from_slice(b"\n\r\nSIP/2.0 200 OK\r\nContent-Length: 0\r\n\r\n");
        let (_, wire) = take_sip_message(&mut buf).unwrap().unwrap();
        assert_eq!(wire, b"SIP/2.0 200 OK\r\nContent-Length: 0\r\n\r\n");
        assert!(buf.is_empty());
    }

    #[test]
    fn rejects_ambiguous_or_invalid_tcp_content_length() {
        for headers in [
            "Via: SIP/2.0/TCP host",
            "Content-Length: abc",
            "Content-Length: -1",
            "Content-Length: +1",
            "Content-Length: 0\r\nl: 3",
            "Content-Length: 0\r\nContent-Length: 0",
            "Content-Length: 1\r\n 2",
        ] {
            let mut buf = BytesMut::from(
                format!("MESSAGE sip:s@example SIP/2.0\r\n{}\r\n\r\nbody", headers).as_bytes(),
            );
            assert!(take_sip_message(&mut buf).is_err(), "accepted {headers:?}");
        }
    }

    #[test]
    fn message_limit_includes_headers_and_body() {
        let prefix = format!(
            "MESSAGE sip:s@example SIP/2.0\r\nContent-Length: 250\r\nX-Fill: {}\r\n\r\n",
            "x".repeat(MAX_SIP_MESSAGE_BYTES - 200)
        );
        assert!(prefix.len() < MAX_SIP_MESSAGE_BYTES);
        let mut buf = BytesMut::from(prefix.as_bytes());
        assert!(take_sip_message(&mut buf).is_err());
    }

    #[test]
    fn folded_and_compact_lengths_preserve_pipelined_frames() {
        for header in ["Content-Length:\r\n 4", "l : 4"] {
            let wire = format!("MESSAGE sip:s@example SIP/2.0\r\n{}\r\n\r\nbodySIP/2.0 200 OK\r\nContent-Length: 0\r\n\r\n", header);
            let mut buf = BytesMut::from(wire.as_bytes());
            let (message, first) = take_sip_message(&mut buf).unwrap().unwrap();
            assert!(first.ends_with(b"\r\n\r\nbody"));
            let SipMessage::Request(request) = message else {
                panic!("expected request");
            };
            assert_eq!(request.body.as_deref(), Some("body"));
            let (_, second) = take_sip_message(&mut buf).unwrap().unwrap();
            assert!(second.starts_with(b"SIP/2.0 200 OK"));
            assert!(buf.is_empty());
        }
    }

    #[tokio::test]
    async fn tcp_socket_rejects_ambiguous_length_before_following_message() {
        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TokioTcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let (read, _) = server.into_split();
        let mut reader = TcpReader::new(read);
        client.write_all(b"MESSAGE sip:s@example SIP/2.0\r\nContent-Length: 0\r\nl: 4\r\n\r\nbodySIP/2.0 200 OK\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        assert!(reader.read_message().await.is_err());
    }

    #[test]
    fn fragmented_gb2312_xml_decodes_and_preserves_raw_wire_bytes() {
        let mut body = b"<?xml version=\"1.0\" encoding=\"GB2312\"?><Response><Name>".to_vec();
        body.extend_from_slice(&[0xd6, 0xd0, 0xce, 0xc4]);
        body.extend_from_slice(b"</Name></Response>");
        let mut wire = format!("MESSAGE sip:server@example SIP/2.0\r\nContent-Type: Application/MANSCDP+xml\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        wire.extend_from_slice(&body);
        let mut buffer = BytesMut::new();
        let cut = wire.len() - 3;
        buffer.extend_from_slice(&wire[..cut]);
        assert!(take_sip_message(&mut buffer).unwrap().is_none());
        buffer.extend_from_slice(&wire[cut..]);
        let (message, raw) = take_sip_message(&mut buffer).unwrap().unwrap();
        let SipMessage::Request(request) = message else {
            panic!("expected request")
        };
        assert!(request.body.unwrap().contains("<Name>中文</Name>"));
        assert_eq!(raw, wire);
        assert!(buffer.is_empty());
    }

    #[tokio::test]
    async fn tcp_socket_decodes_fragmented_gb2312_body() {
        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut client = TokioTcpStream::connect(address).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let (read, _write) = server.into_split();
        let mut reader = TcpReader::new(read);
        let mut body = b"<?xml version=\"1.0\" encoding=\"GB2312\"?><Response><Name>".to_vec();
        body.extend_from_slice(&[0xd6, 0xd0, 0xce, 0xc4]);
        body.extend_from_slice(b"</Name></Response>");
        let mut wire = format!(
            "MESSAGE sip:server@example SIP/2.0\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        wire.extend_from_slice(&body);
        let cut = wire.len() - 4;
        client.write_all(&wire[..cut]).await.unwrap();
        let pending =
            tokio::time::timeout(std::time::Duration::from_millis(50), reader.read_message()).await;
        assert!(pending.is_err(), "incomplete body must wait for the rest");
        client.write_all(&wire[cut..]).await.unwrap();
        let (message, raw) =
            tokio::time::timeout(std::time::Duration::from_secs(2), reader.read_message())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        let SipMessage::Request(request) = message else {
            panic!("expected request")
        };
        assert!(request.body.unwrap().contains("<Name>中文</Name>"));
        assert_eq!(raw, wire);
    }

    /// **回归**：正文含**非 UTF-8** 字节（GB2312 中文）时，消息必须仍能被切出来。
    ///
    /// 旧实现对**整个缓冲**做严格 `String::from_utf8`：正文里一个非法字节就让
    /// 分帧永远返回 `None` —— 该设备此后所有报文（ACK / BYE / 目录 / 心跳）
    /// 都堵在缓冲里不再被处理，表现为「设备在线但平台毫无反应」，
    /// 同时缓冲没有任何上限地增长。
    /// （UDP 路径走 `Parser::parse` 的 `from_utf8_lossy`，所以同一台设备走 UDP
    /// 一切正常 —— 只有 TCP 会被这一个字节废掉。）
    #[test]
    fn takes_message_with_non_utf8_body() {
        // GB2312 编码的「中文」两个字节对
        let body: &[u8] = &[0xD6, 0xD0, 0xCE, 0xC4, 0xB9, 0xAB];

        let mut raw: Vec<u8> = Vec::new();
        raw.extend_from_slice(b"SIP/2.0 200 OK\r\nContent-Length: ");
        raw.extend_from_slice(body.len().to_string().as_bytes());
        raw.extend_from_slice(b"\r\n\r\n");
        raw.extend_from_slice(body);

        let mut buf = BytesMut::new();
        buf.extend_from_slice(&raw);

        let got = take_sip_message(&mut buf).expect("分帧不得报错");
        let (_msg, bytes) = got.expect("必须切出一条消息");
        assert_eq!(bytes, raw, "切出的字节必须与原始报文一致");
        assert!(buf.is_empty(), "缓冲应被清空");
    }

    /// **回归**：一条报文被切走后，缓冲里剩下的**下一条**必须仍能切出来
    /// （粘包场景）。
    #[test]
    fn takes_two_pipelined_messages() {
        let mut raw: Vec<u8> = Vec::new();
        for i in 0..2u8 {
            raw.extend_from_slice(b"SIP/2.0 200 OK\r\nContent-Length: 2\r\nX-Seq: ");
            raw.push(i);
            raw.extend_from_slice(b"\r\n\r\nhi");
        }
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&raw);

        let (_, first) = take_sip_message(&mut buf).unwrap().unwrap();
        let (_, second) = take_sip_message(&mut buf).unwrap().unwrap();
        assert_eq!(first.len() + second.len(), raw.len());
        assert!(buf.is_empty());
    }

    /// 对端谎报一个巨大的 `Content-Length` → 必须报错（调用方据此断开），
    /// 不能照单全收地去等那么多字节。
    #[test]
    fn errors_when_content_length_exceeds_limit() {
        let mut buf = BytesMut::new();
        buf.extend_from_slice(b"SIP/2.0 200 OK\r\nContent-Length: 99999999\r\n\r\n");
        assert!(
            take_sip_message(&mut buf).is_err(),
            "超大的 Content-Length 必须报错而不是无限等待"
        );
    }

    /// 对端连头结束标记都不发 → 缓冲超过上限后必须报错断开，不能无限攒字节。
    #[test]
    fn errors_when_buffer_exceeds_limit_without_header_end() {
        let mut buf = BytesMut::new();
        buf.extend(std::iter::repeat(b'A').take(MAX_SIP_MESSAGE_BYTES + 1));
        assert!(
            take_sip_message(&mut buf).is_err(),
            "缓冲超上限且头未结束必须报错"
        );
    }
}
