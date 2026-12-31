//! A small IP stack on top of an Ethernet link: DHCP, ping, DNS, HTTP.

use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::{dhcpv4, dns, icmp, tcp};
use smoltcp::wire::{
    DnsQueryType, EthernetAddress, Icmpv4Packet, Icmpv4Repr, IpAddress, IpCidr, Ipv4Cidr,
};

/// What the stack runs on.
pub trait Link {
    type Error;
    fn send(&mut self, frame: &[u8]) -> Result<(), Self::Error>;
    /// Next frame, or `None` once the deadline has passed.
    fn receive(&mut self, deadline: Instant) -> Result<Option<Vec<u8>>, Self::Error>;
}

const FRAME_LEN: usize = 1514;
const DHCP_TIMEOUT: Duration = Duration::from_secs(20);
const DISCOVER_RETRY: smoltcp::time::Duration = smoltcp::time::Duration::from_secs(1);
const DNS_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const PING_TIMEOUT: Duration = Duration::from_secs(2);
const PING_DATA: [u8; 56] = [0x5a; 56];
const PING_ID: u16 = 0x9271;
const TCP_WINDOW: usize = 512 * 1024;
const MAX_HTTP_HEADER: usize = 16 * 1024;
/// Frames taken from the link before the stack looks at them.
const BATCH: usize = 32;

/// Queues between the link and smoltcp.
#[derive(Default)]
struct Queues {
    incoming: VecDeque<Vec<u8>>,
    outgoing: VecDeque<Vec<u8>>,
}

struct Incoming(Vec<u8>);
struct Outgoing<'a>(&'a mut VecDeque<Vec<u8>>);

impl phy::RxToken for Incoming {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl phy::TxToken for Outgoing<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = vec![0; len];
        let result = f(&mut frame);
        self.0.push_back(frame);
        result
    }
}

impl Device for Queues {
    type RxToken<'a> = Incoming;
    type TxToken<'a> = Outgoing<'a>;

    fn receive(&mut self, _: smoltcp::time::Instant) -> Option<(Incoming, Outgoing<'_>)> {
        let frame = self.incoming.pop_front()?;
        Some((Incoming(frame), Outgoing(&mut self.outgoing)))
    }

    fn transmit(&mut self, _: smoltcp::time::Instant) -> Option<Outgoing<'_>> {
        Some(Outgoing(&mut self.outgoing))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = FRAME_LEN;
        c
    }
}

#[derive(Debug, Clone)]
pub struct Lease {
    pub address: Ipv4Cidr,
    pub router: Option<Ipv4Addr>,
    pub dns: Vec<Ipv4Addr>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Ping {
    pub sent: u32,
    pub received: u32,
    pub average: Duration,
    pub worst: Duration,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Download {
    pub bytes: u64,
    /// From the first byte of the body on.
    pub elapsed: Duration,
}

impl Download {
    pub fn mbps(&self) -> f64 {
        self.bytes as f64 * 8.0 / 1e6 / self.elapsed.as_secs_f64().max(1e-3)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    NoConnection,
    NoAnswer,
    Status(String),
}

pub struct Net<L> {
    link: L,
    queues: Queues,
    iface: Interface,
    sockets: SocketSet<'static>,
}

fn now() -> smoltcp::time::Instant {
    smoltcp::time::Instant::now()
}

impl<L: Link> Net<L> {
    pub fn new(link: L, mac: [u8; 6], seed: u64) -> Self {
        let mut queues = Queues::default();
        let mut config = Config::new(EthernetAddress(mac).into());
        config.random_seed = seed;
        let iface = Interface::new(config, &mut queues, now());
        Net {
            link,
            queues,
            iface,
            sockets: SocketSet::new(vec![]),
        }
    }

    pub fn link(&self) -> &L {
        &self.link
    }

    pub fn link_mut(&mut self) -> &mut L {
        &mut self.link
    }

    pub fn into_link(self) -> L {
        self.link
    }

    fn poll(&mut self) -> Result<(), L::Error> {
        self.iface.poll(now(), &mut self.queues, &mut self.sockets);
        while let Some(frame) = self.queues.outgoing.pop_front() {
            self.link.send(&frame)?;
        }
        Ok(())
    }

    /// Runs the stack until something happened, at most until `deadline`.
    fn step(&mut self, deadline: Instant) -> Result<(), L::Error> {
        self.poll()?;
        let mut until = deadline;
        if let Some(delay) = self.iface.poll_delay(now(), &self.sockets) {
            until = until.min(Instant::now() + delay.into());
        }
        for _ in 0..BATCH {
            let Some(frame) = self.link.receive(until)? else {
                break;
            };
            self.queues.incoming.push_back(frame);
            // Take what else is there, without waiting for more.
            until = Instant::now();
        }
        self.poll()
    }

    /// Gets an address and sets the interface up with it.
    pub fn configure(&mut self) -> Result<Option<Lease>, L::Error> {
        let mut socket = dhcpv4::Socket::new();
        let mut retry = dhcpv4::RetryConfig::default();
        retry.discover_timeout = DISCOVER_RETRY;
        socket.set_retry_config(retry);
        let handle = self.sockets.add(socket);
        let deadline = Instant::now() + DHCP_TIMEOUT;
        let mut lease = None;
        while lease.is_none() && Instant::now() < deadline {
            self.step(deadline)?;
            if let Some(dhcpv4::Event::Configured(c)) =
                self.sockets.get_mut::<dhcpv4::Socket>(handle).poll()
            {
                lease = Some(Lease {
                    address: c.address,
                    router: c.router,
                    dns: c.dns_servers.to_vec(),
                });
            }
        }
        self.sockets.remove(handle);
        if let Some(lease) = &lease {
            self.use_lease(lease);
        }
        Ok(lease)
    }

    /// Sets the interface up with an address from before.
    pub fn use_lease(&mut self, lease: &Lease) {
        self.iface.update_ip_addrs(|a| {
            a.clear();
            let _ = a.push(IpCidr::Ipv4(lease.address));
        });
        if let Some(router) = lease.router {
            let _ = self.iface.routes_mut().add_default_ipv4_route(router);
        }
    }

    pub fn ping(
        &mut self,
        target: Ipv4Addr,
        count: u16,
        interval: Duration,
    ) -> Result<Ping, L::Error> {
        let buffer =
            || icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 16], vec![0; 16 * 128]);
        let mut socket = icmp::Socket::new(buffer(), buffer());
        socket.bind(icmp::Endpoint::Ident(PING_ID)).unwrap();
        let handle = self.sockets.add(socket);

        let mut result = Ping::default();
        let mut total = Duration::ZERO;
        // When each request was sent, until its answer comes.
        let mut waiting: Vec<Option<Instant>> = Vec::new();
        let mut next = Instant::now();
        loop {
            let time = Instant::now();
            let all_sent = waiting.len() == usize::from(count);
            if all_sent
                && !waiting
                    .iter()
                    .flatten()
                    .any(|sent| time < *sent + PING_TIMEOUT)
            {
                break;
            }
            let socket = self.sockets.get_mut::<icmp::Socket>(handle);
            if !all_sent && time >= next {
                let request = Icmpv4Repr::EchoRequest {
                    ident: PING_ID,
                    seq_no: waiting.len() as u16,
                    data: &PING_DATA,
                };
                if let Ok(out) = socket.send(request.buffer_len(), target.into()) {
                    let mut packet = Icmpv4Packet::new_unchecked(out);
                    request.emit(&mut packet, &Default::default());
                    waiting.push(Some(time));
                    result.sent += 1;
                }
                next = time + interval;
            }
            self.step(if all_sent {
                time + Duration::from_millis(50)
            } else {
                next
            })?;
            let arrived = Instant::now();
            let socket = self.sockets.get_mut::<icmp::Socket>(handle);
            while let Ok((data, from)) = socket.recv() {
                if from != IpAddress::Ipv4(target) {
                    continue;
                }
                let Ok(Icmpv4Repr::EchoReply { seq_no, data, .. }) =
                    Icmpv4Packet::new_checked(data)
                        .and_then(|p| Icmpv4Repr::parse(&p, &Default::default()))
                else {
                    continue;
                };
                if data == PING_DATA
                    && let Some(sent) = waiting.get_mut(usize::from(seq_no)).and_then(Option::take)
                {
                    let took = arrived - sent;
                    result.received += 1;
                    result.worst = result.worst.max(took);
                    total += took;
                }
            }
        }
        if result.received > 0 {
            result.average = total / result.received;
        }
        self.sockets.remove(handle);
        Ok(result)
    }

    pub fn resolve(&mut self, name: &str, server: Ipv4Addr) -> Result<Option<Ipv4Addr>, L::Error> {
        let mut socket = dns::Socket::new(&[server.into()], vec![None]);
        let Ok(query) = socket.start_query(self.iface.context(), name, DnsQueryType::A) else {
            return Ok(None);
        };
        let handle = self.sockets.add(socket);
        let deadline = Instant::now() + DNS_TIMEOUT;
        let mut found = None;
        while Instant::now() < deadline {
            self.step(deadline)?;
            match self
                .sockets
                .get_mut::<dns::Socket>(handle)
                .get_query_result(query)
            {
                Err(dns::GetQueryResultError::Pending) => {}
                Ok(addresses) => {
                    found = addresses.iter().find_map(|a| match a {
                        IpAddress::Ipv4(a) => Some(*a),
                        // Exists only in tests.
                        #[allow(unreachable_patterns)]
                        _ => None,
                    });
                    break;
                }
                Err(dns::GetQueryResultError::Failed) => break,
            }
        }
        self.sockets.remove(handle);
        Ok(found)
    }

    /// Downloads over plain HTTP for at most `limit`, and drops the data.
    pub fn download(
        &mut self,
        address: Ipv4Addr,
        host: &str,
        path: &str,
        limit: Duration,
    ) -> Result<Result<Download, HttpError>, L::Error> {
        let buffer = |len| tcp::SocketBuffer::new(vec![0; len]);
        let mut socket = tcp::Socket::new(buffer(TCP_WINDOW), buffer(4096));
        // Any free port; a fresh one avoids leftovers of an earlier run.
        let port = 49152 + (now().total_millis() % 16384) as u16;
        let connected = socket.connect(self.iface.context(), (address, 80), port);
        let handle = self.sockets.add(socket);
        let result = match connected {
            Ok(()) => self.transfer(handle, host, path, limit),
            Err(_) => Ok(Err(HttpError::NoConnection)),
        };
        self.sockets.get_mut::<tcp::Socket>(handle).abort();
        // Lets the server know.
        self.poll()?;
        self.sockets.remove(handle);
        result
    }

    fn transfer(
        &mut self,
        handle: SocketHandle,
        host: &str,
        path: &str,
        limit: Duration,
    ) -> Result<Result<Download, HttpError>, L::Error> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            self.step(deadline)?;
            let socket = self.sockets.get_mut::<tcp::Socket>(handle);
            if socket.may_send() {
                break;
            }
            if !socket.is_active() || Instant::now() >= deadline {
                return Ok(Err(HttpError::NoConnection));
            }
        }
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: ar9271\r\nConnection: close\r\n\r\n"
        );
        let socket = self.sockets.get_mut::<tcp::Socket>(handle);
        if socket.send_slice(request.as_bytes()) != Ok(request.len()) {
            return Ok(Err(HttpError::NoConnection));
        }

        let mut header = Vec::new();
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let early = loop {
            self.step(deadline)?;
            let socket = self.sockets.get_mut::<tcp::Socket>(handle);
            while let Ok(n) = socket.recv(|data| {
                (data.len(), {
                    header.extend_from_slice(data);
                    data.len()
                })
            }) && n > 0
            {}
            if let Some(end) = header.windows(4).position(|w| w == b"\r\n\r\n") {
                break header.len() - end - 4;
            }
            if !socket.may_recv() || Instant::now() >= deadline || header.len() > MAX_HTTP_HEADER {
                return Ok(Err(HttpError::NoAnswer));
            }
        };
        let status = header.split(|b| *b == b'\r').next().unwrap_or(&[]);
        if !status.starts_with(b"HTTP/1.") || status.get(8..12) != Some(b" 200") {
            // From the network, so nothing that could upset a terminal.
            let status = status.escape_ascii().to_string();
            return Ok(Err(HttpError::Status(status)));
        }

        let started = Instant::now();
        let deadline = started + limit;
        let mut last = started;
        let mut bytes = early as u64;
        loop {
            self.step(deadline)?;
            let socket = self.sockets.get_mut::<tcp::Socket>(handle);
            while let Ok(n) = socket.recv(|data| (data.len(), data.len()))
                && n > 0
            {
                bytes += n as u64;
                last = Instant::now();
            }
            let time = Instant::now();
            if !socket.may_recv() || time >= deadline {
                // A stall at the end counts, a finished file does not.
                let end = if time >= deadline { time } else { last };
                return Ok(Ok(Download {
                    bytes,
                    elapsed: end - started,
                }));
            }
        }
    }
}
