//! smoltcp queue device and ring buffers split from the netstack bridge.

use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant as StackInstant;
use smoltcp::wire::{IpProtocol, Ipv4Packet, Ipv6Packet, TcpPacket};
use std::collections::VecDeque;

pub(crate) fn sniff_tcp(packet: &[u8]) -> Option<(u16, bool)> {
    let version = packet.first()? >> 4;
    let (protocol, payload) = match version {
        4 => {
            let parsed = Ipv4Packet::new_checked(packet).ok()?;
            (parsed.next_header(), parsed.payload())
        }
        6 => {
            let parsed = Ipv6Packet::new_checked(packet).ok()?;
            (parsed.next_header(), parsed.payload())
        }
        _ => return None,
    };
    if protocol != IpProtocol::Tcp {
        return None;
    }
    let tcp = TcpPacket::new_checked(payload).ok()?;
    Some((tcp.dst_port(), tcp.syn() && !tcp.ack()))
}

/// Bounded byte ring; one instance per direction of one connection.
pub(crate) struct Ring {
    buf: Vec<u8>,
    pub(crate) head: usize,
    pub(crate) len: usize,
}

impl Ring {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            buf: vec![0; capacity.max(1)],
            head: 0,
            len: 0,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    pub(crate) fn space(&self) -> usize {
        self.buf.len() - self.len
    }

    pub(crate) fn push(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(self.space());
        let mut written = 0;
        while written < n {
            let tail = (self.head + self.len) % self.buf.len();
            let chunk = (self.buf.len() - tail).min(n - written);
            self.buf[tail..tail + chunk].copy_from_slice(&data[written..written + chunk]);
            self.len += chunk;
            written += chunk;
        }
        n
    }

    /// Returns the contiguous run that starts at the read cursor.
    pub(crate) fn peek(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        let first = (self.buf.len() - self.head).min(self.len);
        &self.buf[self.head..self.head + first]
    }

    pub(crate) fn consume(&mut self, n: usize) {
        let n = n.min(self.len);
        self.head = (self.head + n) % self.buf.len();
        self.len -= n;
    }

    pub(crate) fn pop_into(&mut self, out: &mut [u8]) -> usize {
        let total = self.len.min(out.len());
        let first = (self.buf.len() - self.head).min(total);
        out[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
        let rest = total - first;
        if rest > 0 {
            out[first..total].copy_from_slice(&self.buf[..rest]);
        }
        self.consume(total);
        total
    }
}

pub(crate) struct QueueDevice {
    pub(crate) rx: VecDeque<Vec<u8>>,
    pub(crate) tx: VecDeque<Vec<u8>>,
    /// Recycled datagram buffers. A flow moves MTU-sized segments at line rate, so the
    /// allocator would otherwise serve one block per packet in each direction.
    free: Vec<Vec<u8>>,
    mtu: usize,
}

impl QueueDevice {
    pub(crate) fn new(mtu: usize) -> Self {
        Self {
            rx: VecDeque::new(),
            tx: VecDeque::new(),
            free: Vec::new(),
            mtu,
        }
    }

    /// Takes a recycled buffer sized to `len`.
    pub(crate) fn take(&mut self, len: usize) -> Vec<u8> {
        let mut buffer = self.free.pop().unwrap_or_default();
        buffer.clear();
        buffer.resize(len, 0);
        buffer
    }

    /// Returns a buffer to the pool. The cap bounds idle memory when a burst is followed
    /// by silence; anything beyond it is simply dropped.
    pub(crate) fn give_back(&mut self, buffer: Vec<u8>) {
        const FREE_BUFFERS: usize = 32;
        if self.free.len() < FREE_BUFFERS {
            self.free.push(buffer);
        }
    }
}

impl Device for QueueDevice {
    type RxToken<'a> = QueueRxToken;
    type TxToken<'a> = QueueTxToken<'a>;

    fn receive(
        &mut self,
        _timestamp: StackInstant,
    ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let packet = self.rx.pop_front()?;
        Some((
            QueueRxToken(packet),
            QueueTxToken {
                tx: &mut self.tx,
                free: &mut self.free,
            },
        ))
    }

    fn transmit(&mut self, _timestamp: StackInstant) -> Option<Self::TxToken<'_>> {
        Some(QueueTxToken {
            tx: &mut self.tx,
            free: &mut self.free,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = self.mtu;
        // One poll may emit every segment the stack has ready: the bridge polls once
        // per inbound packet or timer tick, so a single-packet burst caps a download
        // at one segment per acknowledgement.
        caps.max_burst_size = None;
        caps.checksum = ChecksumCapabilities::default();
        caps
    }
}

pub(crate) struct QueueRxToken(Vec<u8>);

impl RxToken for QueueRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

pub(crate) struct QueueTxToken<'a> {
    tx: &'a mut VecDeque<Vec<u8>>,
    free: &'a mut Vec<Vec<u8>>,
}

impl TxToken for QueueTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buffer = self.free.pop().unwrap_or_default();
        buffer.clear();
        buffer.resize(len, 0);
        let result = f(&mut buffer);
        self.tx.push_back(buffer);
        result
    }
}
