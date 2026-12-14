//! JDWP wire format and transport: packets, id-sized encoding, values, Composite events, and a
//! connection whose reader thread routes replies by id and events to a channel.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};

const HANDSHAKE: &[u8] = b"JDWP-Handshake";
const HEADER: usize = 11;
const FLAG_REPLY: u8 = 0x80;
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

pub const ABSENT_INFORMATION: u16 = 101;

/// A JDWP error code from a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JdwpError(pub u16);

impl fmt::Display for JdwpError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let name = match self.0 {
            10 => " INVALID_THREAD",
            13 => " THREAD_NOT_SUSPENDED",
            20 => " INVALID_OBJECT",
            21 => " INVALID_CLASS",
            35 => " INVALID_SLOT",
            99 => " NOT_IMPLEMENTED",
            101 => " ABSENT_INFORMATION",
            102 => " INVALID_EVENT_TYPE",
            103 => " ILLEGAL_ARGUMENT",
            112 => " VM_DEAD",
            511 => " NATIVE_METHOD",
            _ => "",
        };
        write!(f, "JDWP error {}{name}", self.0)
    }
}

impl std::error::Error for JdwpError {}

/// True when `e` is the JDWP error `code`.
pub fn is_error(e: &anyhow::Error, code: u16) -> bool {
    e.downcast_ref::<JdwpError>() == Some(&JdwpError(code))
}

/// The VM's id widths, from VirtualMachine.IDSizes. Every id on the wire uses these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdSizes {
    pub field: usize,
    pub method: usize,
    pub object: usize,
    pub reftype: usize,
    pub frame: usize,
}

impl Default for IdSizes {
    fn default() -> Self {
        IdSizes { field: 8, method: 8, object: 8, reftype: 8, frame: 8 }
    }
}

/// An executable position: type tag, class, method, code index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Location {
    pub tag: u8,
    pub class: u64,
    pub method: u64,
    pub index: u64,
}

/// A tagged JDWP value. Objects keep their tag (`L`, `s`, `[`, `t`, ...); id 0 is null.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value {
    Void,
    Boolean(bool),
    Byte(i8),
    Char(u16),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    Object { tag: u8, id: u64 },
}

/// Builds a command's data.
pub struct W {
    pub buf: Vec<u8>,
    sz: IdSizes,
}

impl W {
    pub fn new(sz: IdSizes) -> W {
        W { buf: Vec::new(), sz }
    }
    pub fn u8(mut self, v: u8) -> W {
        self.buf.push(v);
        self
    }
    pub fn i32(mut self, v: i32) -> W {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn u64(mut self, v: u64) -> W {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn str(self, s: &str) -> W {
        let mut w = self.i32(s.len() as i32);
        w.buf.extend_from_slice(s.as_bytes());
        w
    }
    fn id(mut self, size: usize, v: u64) -> W {
        self.buf.extend_from_slice(&v.to_be_bytes()[8 - size..]);
        self
    }
    pub fn object(self, v: u64) -> W {
        let n = self.sz.object;
        self.id(n, v)
    }
    pub fn reftype(self, v: u64) -> W {
        let n = self.sz.reftype;
        self.id(n, v)
    }
    pub fn method(self, v: u64) -> W {
        let n = self.sz.method;
        self.id(n, v)
    }
    pub fn frame(self, v: u64) -> W {
        let n = self.sz.frame;
        self.id(n, v)
    }
    pub fn location(self, l: &Location) -> W {
        self.u8(l.tag).reftype(l.class).method(l.method).u64(l.index)
    }
}

/// Reads a reply's or event's data.
pub struct R<'a> {
    b: &'a [u8],
    sz: IdSizes,
}

impl<'a> R<'a> {
    pub fn new(b: &'a [u8], sz: IdSizes) -> R<'a> {
        R { b, sz }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.b.len() < n {
            bail!("JDWP packet truncated: wanted {n} bytes, {} left", self.b.len());
        }
        let (h, t) = self.b.split_at(n);
        self.b = t;
        Ok(h)
    }
    fn uint(&mut self, n: usize) -> Result<u64> {
        Ok(self.take(n)?.iter().fold(0, |acc, &b| (acc << 8) | b as u64))
    }
    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn i32(&mut self) -> Result<i32> {
        Ok(self.uint(4)? as u32 as i32)
    }
    pub fn u64(&mut self) -> Result<u64> {
        self.uint(8)
    }
    pub fn str(&mut self) -> Result<String> {
        let n = self.i32()?;
        let n = usize::try_from(n).context("negative JDWP string length")?;
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
    pub fn object(&mut self) -> Result<u64> {
        self.uint(self.sz.object)
    }
    pub fn reftype(&mut self) -> Result<u64> {
        self.uint(self.sz.reftype)
    }
    pub fn method(&mut self) -> Result<u64> {
        self.uint(self.sz.method)
    }
    pub fn frame(&mut self) -> Result<u64> {
        self.uint(self.sz.frame)
    }
    pub fn location(&mut self) -> Result<Location> {
        Ok(Location { tag: self.u8()?, class: self.reftype()?, method: self.method()?, index: self.u64()? })
    }
    /// A value whose tag was already read (or is implied).
    pub fn value(&mut self, tag: u8) -> Result<Value> {
        Ok(match tag {
            b'V' => Value::Void,
            b'Z' => Value::Boolean(self.u8()? != 0),
            b'B' => Value::Byte(self.u8()? as i8),
            b'C' => Value::Char(self.uint(2)? as u16),
            b'S' => Value::Short(self.uint(2)? as u16 as i16),
            b'I' => Value::Int(self.i32()?),
            b'J' => Value::Long(self.u64()? as i64),
            b'F' => Value::Float(f32::from_bits(self.uint(4)? as u32)),
            b'D' => Value::Double(f64::from_bits(self.u64()?)),
            b'L' | b's' | b't' | b'g' | b'l' | b'c' | b'[' => Value::Object { tag, id: self.object()? },
            _ => bail!("unknown JDWP value tag {:?}", tag as char),
        })
    }
    pub fn tagged_value(&mut self) -> Result<Value> {
        let tag = self.u8()?;
        self.value(tag)
    }
}

pub fn encode_command(id: u32, set: u8, cmd: u8, data: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(HEADER + data.len());
    p.extend_from_slice(&((HEADER + data.len()) as u32).to_be_bytes());
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&[0, set, cmd]);
    p.extend_from_slice(data);
    p
}

#[derive(Debug, PartialEq)]
pub enum Packet {
    Reply { id: u32, error: u16, data: Vec<u8> },
    Command { id: u32, set: u8, cmd: u8, data: Vec<u8> },
}

pub fn read_packet(r: &mut impl Read) -> io::Result<Packet> {
    let mut h = [0u8; HEADER];
    r.read_exact(&mut h)?;
    let len = u32::from_be_bytes(h[0..4].try_into().unwrap()) as usize;
    if len < HEADER {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("JDWP packet length {len}")));
    }
    let id = u32::from_be_bytes(h[4..8].try_into().unwrap());
    let mut data = vec![0; len - HEADER];
    r.read_exact(&mut data)?;
    Ok(if h[8] & FLAG_REPLY != 0 {
        Packet::Reply { id, error: u16::from_be_bytes([h[9], h[10]]), data }
    } else {
        Packet::Command { id, set: h[9], cmd: h[10], data }
    })
}

/// One event from an Event.Composite command.
#[derive(Debug, PartialEq)]
pub enum RawEvent {
    Step { req: i32, thread: u64, loc: Location },
    Breakpoint { req: i32, thread: u64, loc: Location },
    ClassPrepare { req: i32, thread: u64, class: u64, signature: String },
    ThreadStart { thread: u64 },
    ThreadDeath { thread: u64 },
    VmStart { thread: u64 },
    VmDeath,
}

/// Parses Event.Composite (64/100) data into its suspend policy and events.
pub fn parse_composite(data: &[u8], sz: IdSizes) -> Result<(u8, Vec<RawEvent>)> {
    let mut r = R::new(data, sz);
    let policy = r.u8()?;
    let n = r.i32()?;
    let mut out = Vec::new();
    for _ in 0..n {
        let kind = r.u8()?;
        let req = r.i32()?;
        out.push(match kind {
            1 => RawEvent::Step { req, thread: r.object()?, loc: r.location()? },
            2 => RawEvent::Breakpoint { req, thread: r.object()?, loc: r.location()? },
            6 => RawEvent::ThreadStart { thread: r.object()? },
            7 => RawEvent::ThreadDeath { thread: r.object()? },
            8 => {
                let thread = r.object()?;
                let _tag = r.u8()?;
                let class = r.reftype()?;
                let signature = r.str()?;
                let _status = r.i32()?;
                RawEvent::ClassPrepare { req, thread, class, signature }
            }
            90 => RawEvent::VmStart { thread: r.object()? },
            99 => RawEvent::VmDeath,
            // Kiln requests no other kinds, and an unknown one can't be skipped.
            k => bail!("unexpected JDWP event kind {k}"),
        });
    }
    Ok((policy, out))
}

type Pending = Arc<Mutex<Option<HashMap<u32, Sender<(u16, Vec<u8>)>>>>>;

/// A JDWP connection. Commands may come from any thread; events arrive on the receiver that
/// `connect` returns, which disconnects when the VM goes away.
pub struct Conn {
    out: Mutex<TcpStream>,
    next: AtomicU32,
    pending: Pending,
    pub sz: IdSizes,
}

impl Conn {
    pub fn connect(port: u16) -> Result<(Conn, Receiver<Vec<u8>>)> {
        let mut s = TcpStream::connect(("127.0.0.1", port)).with_context(|| format!("connect 127.0.0.1:{port}"))?;
        s.set_nodelay(true)?;
        // ART answers a debugger that attaches right after another detached only 10-15 s later.
        s.set_read_timeout(Some(Duration::from_secs(30)))?;
        s.write_all(HANDSHAKE)?;
        let mut h = [0u8; HANDSHAKE.len()];
        s.read_exact(&mut h).context(
            "JDWP handshake got no answer: is the forward pointing at a debuggable pid, \
             and is no other debugger attached?",
        )?;
        if h != HANDSHAKE {
            bail!("JDWP handshake: got {:?}", String::from_utf8_lossy(&h));
        }
        s.set_read_timeout(None)?;
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let (etx, erx) = mpsc::channel();
        let mut rd = s.try_clone()?;
        let p = pending.clone();
        std::thread::Builder::new().name("jdwp-reader".into()).spawn(move || {
            while let Ok(pkt) = read_packet(&mut rd) {
                match pkt {
                    Packet::Reply { id, error, data } => {
                        if let Some(tx) = p.lock().unwrap().as_mut().and_then(|m| m.remove(&id)) {
                            let _ = tx.send((error, data));
                        }
                    }
                    Packet::Command { set: 64, cmd: 100, data, .. } => {
                        let _ = etx.send(data);
                    }
                    // ART also sends DDM chunks (set 199); a debugger may ignore them.
                    Packet::Command { .. } => {}
                }
            }
            // Dropping the senders fails every waiting command and ends the event stream.
            p.lock().unwrap().take();
        })?;
        Ok((Conn { out: Mutex::new(s), next: AtomicU32::new(1), pending, sz: IdSizes::default() }, erx))
    }

    pub fn w(&self) -> W {
        W::new(self.sz)
    }

    /// Sends a command and waits for its reply data.
    pub fn cmd(&self, set: u8, cmd: u8, data: W) -> Result<Vec<u8>> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        match self.pending.lock().unwrap().as_mut() {
            Some(m) => m.insert(id, tx),
            None => bail!("JDWP connection closed"),
        };
        self.out.lock().unwrap().write_all(&encode_command(id, set, cmd, &data.buf))?;
        match rx.recv_timeout(REPLY_TIMEOUT) {
            Ok((0, data)) => Ok(data),
            Ok((e, _)) => Err(JdwpError(e).into()),
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("JDWP connection closed"),
            Err(mpsc::RecvTimeoutError::Timeout) => bail!("JDWP command {set}/{cmd} timed out"),
        }
    }

    pub fn r<'a>(&self, b: &'a [u8]) -> R<'a> {
        R::new(b, self.sz)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_bytes_and_reply_decode() {
        let data = W::new(IdSizes::default()).object(0x1234).i32(-1).buf;
        let p = encode_command(7, 11, 6, &data);
        assert_eq!(
            p,
            [0, 0, 0, 23, 0, 0, 0, 7, 0, 11, 6, 0, 0, 0, 0, 0, 0, 0x12, 0x34, 0xff, 0xff, 0xff, 0xff]
        );
        let mut c = &p[..];
        assert_eq!(read_packet(&mut c).unwrap(), Packet::Command { id: 7, set: 11, cmd: 6, data });

        let reply = [0, 0, 0, 13, 0, 0, 0, 9, 0x80, 0, 101, 0xab, 0xcd];
        let mut c = &reply[..];
        assert_eq!(read_packet(&mut c).unwrap(), Packet::Reply { id: 9, error: 101, data: vec![0xab, 0xcd] });

        let short = [0, 0, 0, 5, 0, 0, 0, 1, 0x80, 0, 0];
        assert!(read_packet(&mut &short[..]).is_err());
    }

    #[test]
    fn ids_follow_idsizes() {
        let sz = IdSizes { field: 4, method: 4, object: 4, reftype: 4, frame: 4 };
        let loc = Location { tag: 1, class: 0x0a0b0c0d, method: 0x01020304, index: 0x10 };
        let b = W::new(sz).location(&loc).frame(5).buf;
        assert_eq!(b, [1, 0x0a, 0x0b, 0x0c, 0x0d, 1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0x10, 0, 0, 0, 5]);
        let mut r = R::new(&b, sz);
        assert_eq!(r.location().unwrap(), loc);
        assert_eq!(r.frame().unwrap(), 5);
        assert!(r.u8().is_err());
    }

    #[test]
    fn values() {
        let b = [
            b'I', 0xff, 0xff, 0xff, 0xfe, // -2
            b'Z', 1, //
            b'C', 0, b'A', //
            b'S', 0x80, 0, //
            b'J', 0, 0, 0, 1, 0, 0, 0, 0, //
            b'F', 0x3f, 0xc0, 0, 0, // 1.5
            b'D', 0xc0, 0, 0, 0, 0, 0, 0, 0, // -2.0
            b'B', 0x80, //
            b's', 0, 0, 0, 0, 0, 0, 0, 0x2a, //
            b'L', 0, 0, 0, 0, 0, 0, 0, 0, // null
            b'V',
        ];
        let mut r = R::new(&b, IdSizes::default());
        let got: Vec<Value> = (0..11).map(|_| r.tagged_value().unwrap()).collect();
        assert_eq!(
            got,
            [
                Value::Int(-2),
                Value::Boolean(true),
                Value::Char(65),
                Value::Short(-32768),
                Value::Long(1 << 32),
                Value::Float(1.5),
                Value::Double(-2.0),
                Value::Byte(-128),
                Value::Object { tag: b's', id: 42 },
                Value::Object { tag: b'L', id: 0 },
                Value::Void,
            ]
        );
        assert!(R::new(b"Q", IdSizes::default()).tagged_value().is_err());
    }

    #[test]
    fn composite_events() {
        let mut b = vec![2, 0, 0, 0, 3]; // SUSPEND_ALL, 3 events
        b.extend([2, 0, 0, 0, 5]); // Breakpoint, request 5
        b.extend(W::new(IdSizes::default()).object(0x77).location(&Location { tag: 1, class: 9, method: 8, index: 4 }).buf);
        b.extend([8, 0, 0, 0, 6]); // ClassPrepare, request 6
        b.extend(W::new(IdSizes::default()).object(0x77).u8(1).reftype(9).str("La/B;").i32(7).buf);
        b.extend([99, 0, 0, 0, 0]); // VMDeath
        let (policy, ev) = parse_composite(&b, IdSizes::default()).unwrap();
        assert_eq!(policy, 2);
        assert_eq!(
            ev,
            [
                RawEvent::Breakpoint { req: 5, thread: 0x77, loc: Location { tag: 1, class: 9, method: 8, index: 4 } },
                RawEvent::ClassPrepare { req: 6, thread: 0x77, class: 9, signature: "La/B;".into() },
                RawEvent::VmDeath,
            ]
        );
        assert!(parse_composite(&[0, 0, 0, 0, 1, 4, 0, 0, 0, 0], IdSizes::default()).is_err());
    }
}
