//! A std-only client for the adb server on 127.0.0.1:5037.
//!
//! Each request is a 4-hex-digit length plus the service name; the server answers `OKAY`, or
//! `FAIL` plus a hex4-prefixed reason. `host:transport:<serial>` switches the connection to a
//! device, after which device services (`shell,v2,raw:`, `exec:`, `track-app`, `abb_exec:`) run
//! on it. One connection carries one service.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

pub const ADDR: ([u8; 4], u16) = ([127, 0, 0, 1], 5037);

pub struct Conn(TcpStream);

impl Conn {
    /// Connect to `addr`, with `timeout` on every read and write.
    pub fn connect(addr: SocketAddr, timeout: Duration) -> io::Result<Conn> {
        let s = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
        s.set_read_timeout(Some(timeout))?;
        s.set_write_timeout(Some(timeout))?;
        s.set_nodelay(true)?;
        Ok(Conn(s))
    }

    /// Send one request. `Ok` on OKAY; the server's reason on FAIL.
    pub fn request(&mut self, service: &str) -> io::Result<()> {
        self.0.write_all(&frame(service)?)?;
        status(&mut self.0)
    }

    /// `host:transport:<serial>`, so the next request goes to that device.
    pub fn transport(&mut self, serial: &str) -> io::Result<()> {
        self.request(&format!("host:transport:{serial}"))
    }
}

/// Connect; if that fails, call `start` (which runs `adb start-server`) once and retry.
pub fn connect_or_start(
    addr: SocketAddr,
    timeout: Duration,
    start: impl FnOnce(),
) -> io::Result<Conn> {
    Conn::connect(addr, timeout).or_else(|_| {
        start();
        Conn::connect(addr, timeout)
    })
}

fn frame(service: &str) -> io::Result<Vec<u8>> {
    if service.len() > 0xffff {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "adb request too long",
        ));
    }
    let mut b = format!("{:04x}", service.len()).into_bytes();
    b.extend_from_slice(service.as_bytes());
    Ok(b)
}

fn status(r: &mut impl Read) -> io::Result<()> {
    let mut s = [0; 4];
    r.read_exact(&mut s)?;
    match &s {
        b"OKAY" => Ok(()),
        b"FAIL" => {
            let why = read_hex4(r)?;
            Err(io::Error::other(format!(
                "adb: {}",
                String::from_utf8_lossy(&why)
            )))
        }
        _ => Err(bad(format!(
            "adb replied {:?}",
            String::from_utf8_lossy(&s)
        ))),
    }
}

fn bad(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn hex4(h: [u8; 4]) -> io::Result<usize> {
    std::str::from_utf8(&h)
        .ok()
        .and_then(|s| usize::from_str_radix(s, 16).ok())
        .ok_or_else(|| bad(format!("bad adb length {:?}", String::from_utf8_lossy(&h))))
}

fn read_hex4(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut h = [0; 4];
    r.read_exact(&mut h)?;
    let mut b = vec![0; hex4(h)?];
    r.read_exact(&mut b)?;
    Ok(b)
}

/// A host service with one hex4-prefixed reply: `host:version`, `host:devices-l`,
/// `host-serial:<s>:features`.
pub fn host_query(mut c: Conn, service: &str) -> io::Result<String> {
    c.request(service)?;
    Ok(String::from_utf8_lossy(&read_hex4(&mut c.0)?).into_owned())
}

/// Read `buf` full, riding out read timeouts until `stop()` says to give up (then `Ok(false)`).
/// A timeout mid-frame keeps the bytes already read.
fn read_full(r: &mut impl Read, buf: &mut [u8], stop: &dyn Fn() -> bool) -> io::Result<bool> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => got += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                if stop() {
                    return Ok(false);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// Read hex4-prefixed messages and hand each to `f` until it returns false, `stop()` is true
/// (checked at every read timeout) or the server closes the stream.
fn track(
    r: &mut impl Read,
    stop: &dyn Fn() -> bool,
    f: &mut dyn FnMut(&[u8]) -> bool,
) -> io::Result<()> {
    loop {
        let mut h = [0; 4];
        if !read_full(r, &mut h, stop)? {
            return Ok(());
        }
        let mut b = vec![0; hex4(h)?];
        if !read_full(r, &mut b, stop)? || !f(&b) {
            return Ok(());
        }
    }
}

/// How often the track services check `stop` while no message arrives.
const POLL: Duration = Duration::from_millis(250);

/// `host:track-devices-l`: the full `devices -l` text on connect and after every change.
pub fn track_devices(
    mut c: Conn,
    stop: &dyn Fn() -> bool,
    f: &mut dyn FnMut(&str) -> bool,
) -> io::Result<()> {
    c.request("host:track-devices-l")?;
    c.0.set_read_timeout(Some(POLL))?;
    track(&mut c.0, stop, &mut |b| f(&String::from_utf8_lossy(b)))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit: u8,
}

// Shell v2 packet ids (adb's shell_protocol.h).
const STDOUT: u8 = 1;
const STDERR: u8 = 2;
const EXIT: u8 = 3;
const CLOSE_STDIN: u8 = 4;

/// Shell v2 packets: id byte, u32 LE length, data. Collects stdout and stderr until the exit
/// packet, whose one data byte is the exit code.
pub fn read_shell_v2(r: &mut impl Read) -> io::Result<ShellOutput> {
    let mut out = ShellOutput::default();
    loop {
        let mut h = [0; 5];
        r.read_exact(&mut h)?;
        let len = u32::from_le_bytes([h[1], h[2], h[3], h[4]]) as usize;
        let mut d = vec![0; len];
        r.read_exact(&mut d)?;
        match h[0] {
            STDOUT => out.stdout.extend_from_slice(&d),
            STDERR => out.stderr.extend_from_slice(&d),
            EXIT => {
                out.exit = d.first().copied().unwrap_or(0);
                return Ok(out);
            }
            _ => {}
        }
    }
}

/// `shell,v2,raw:<cmd>` on `serial`: stdout, stderr and the exit code. Stdin is closed at once.
pub fn shell(c: Conn, serial: &str, cmd: &str) -> io::Result<ShellOutput> {
    open_shell(c, serial, cmd)?.shell_output()
}

/// The first half of [`shell`]: once this returns, the device has the command.
pub fn open_shell(mut c: Conn, serial: &str, cmd: &str) -> io::Result<Conn> {
    c.transport(serial)?;
    c.request(&format!("shell,v2,raw:{cmd}"))?;
    c.0.write_all(&[CLOSE_STDIN, 0, 0, 0, 0])?;
    Ok(c)
}

impl Conn {
    /// The second half of [`shell`].
    pub fn shell_output(mut self) -> io::Result<ShellOutput> {
        read_shell_v2(&mut self.0)
    }
}

/// `exec:<cmd>`: raw stdout, no exit code, until the device closes the stream.
pub fn exec(mut c: Conn, serial: &str, cmd: &str) -> io::Result<Vec<u8>> {
    c.transport(serial)?;
    c.request(&format!("exec:{cmd}"))?;
    let mut b = Vec::new();
    c.0.read_to_end(&mut b)?;
    Ok(b)
}

/// `abb_exec:<arg>\0<arg>…` (Android Binder Bridge): writes `input` (if any) after OKAY, then
/// returns the output up to EOF.
pub fn abb_exec(
    mut c: Conn,
    serial: &str,
    args: &[&str],
    input: Option<&mut dyn Read>,
) -> io::Result<String> {
    c.transport(serial)?;
    c.request(&format!("abb_exec:{}", args.join("\0")))?;
    if let Some(input) = input {
        io::copy(input, &mut c.0)?;
    }
    let mut b = Vec::new();
    c.0.read_to_end(&mut b)?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}

/// One entry of adb's `AppProcesses` (app_processes.proto). Field numbers, checked against
/// bytes from an API 35 emulator: pid 1, debuggable 2, profileable 3, architecture 4,
/// waiting_for_debugger 5, process_name 6, package_names 7, user_id 8, uid 9. The emulator
/// sent an empty process_name, so callers match on uid too.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppProcess {
    pub pid: u32,
    pub debuggable: bool,
    pub profileable: bool,
    pub architecture: String,
    pub waiting_for_debugger: bool,
    pub process_name: String,
    pub package_names: Vec<String>,
    pub uid: u32,
}

/// `track-app` on `serial`: the debuggable and profileable processes, on connect and after
/// every change, until `f` returns false or `stop()`.
pub fn track_app(
    mut c: Conn,
    serial: &str,
    stop: &dyn Fn() -> bool,
    f: &mut dyn FnMut(&[AppProcess]) -> bool,
) -> io::Result<()> {
    c.transport(serial)?;
    c.request("track-app")?;
    c.0.set_read_timeout(Some(POLL))?;
    let mut err = None;
    track(&mut c.0, stop, &mut |b| match decode_app_processes(b) {
        Some(p) => f(&p),
        None => {
            err = Some(bad("undecodable track-app message".into()));
            false
        }
    })?;
    err.map_or(Ok(()), Err)
}

enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *b.get(*i)?;
        *i += 1;
        v |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// Protobuf wire fields: varints and length-delimited values; fixed32/64 are skipped.
fn fields(b: &[u8]) -> Option<Vec<(u64, Value<'_>)>> {
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        let key = varint(b, &mut i)?;
        match key & 7 {
            0 => out.push((key >> 3, Value::Varint(varint(b, &mut i)?))),
            2 => {
                let n = usize::try_from(varint(b, &mut i)?).ok()?;
                let v = b.get(i..i.checked_add(n)?)?;
                i += n;
                out.push((key >> 3, Value::Bytes(v)));
            }
            1 => i += 8,
            5 => i += 4,
            _ => return None,
        }
    }
    (i == b.len()).then_some(out)
}

/// `AppProcesses { repeated ProcessEntry process = 1; }`.
pub fn decode_app_processes(b: &[u8]) -> Option<Vec<AppProcess>> {
    let text = |v: &[u8]| String::from_utf8_lossy(v).into_owned();
    let mut procs = Vec::new();
    for (n, v) in fields(b)? {
        let (1, Value::Bytes(entry)) = (n, v) else {
            continue;
        };
        let mut p = AppProcess::default();
        for (n, v) in fields(entry)? {
            match (n, v) {
                (1, Value::Varint(x)) => p.pid = x as u32,
                (2, Value::Varint(x)) => p.debuggable = x != 0,
                (3, Value::Varint(x)) => p.profileable = x != 0,
                (4, Value::Bytes(s)) => p.architecture = text(s),
                (5, Value::Varint(x)) => p.waiting_for_debugger = x != 0,
                (6, Value::Bytes(s)) => p.process_name = text(s),
                (7, Value::Bytes(s)) => p.package_names.push(text(s)),
                (9, Value::Varint(x)) => p.uid = x as u32,
                _ => {}
            }
        }
        procs.push(p);
    }
    Some(procs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::TcpListener;

    #[test]
    fn framing() {
        assert_eq!(frame("host:version").unwrap(), b"000chost:version");
        assert_eq!(
            &frame("host-serial:emulator-5554:features").unwrap()[..4],
            b"0022"
        );
        assert!(status(&mut Cursor::new(b"OKAY")).is_ok());
        let e = status(&mut Cursor::new(b"FAIL0017device 'nope' not found")).unwrap_err();
        assert_eq!(e.to_string(), "adb: device 'nope' not found");
        assert!(status(&mut Cursor::new(b"WHAT")).is_err());
        assert_eq!(read_hex4(&mut Cursor::new(b"00040029")).unwrap(), b"0029");
        assert!(read_hex4(&mut Cursor::new(b"zz")).is_err());
    }

    #[test]
    fn track_messages() {
        let mut r = Cursor::new(b"0006a\tdev\n0000".to_vec());
        let mut got = Vec::new();
        let e = track(&mut r, &|| false, &mut |b| {
            got.push(b.to_vec());
            true
        });
        assert_eq!(got, [b"a\tdev\n".to_vec(), vec![]]);
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    /// A read timeout mid-frame keeps the bytes already read.
    #[test]
    fn read_full_rides_out_timeouts() {
        struct Trickle(Vec<io::Result<Vec<u8>>>);
        impl Read for Trickle {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let b = self.0.remove(0)?;
                buf[..b.len()].copy_from_slice(&b);
                Ok(b.len())
            }
        }
        let timeout = || Err(io::ErrorKind::WouldBlock.into());
        let mut r = Trickle(vec![
            Ok(b"00".to_vec()),
            timeout(),
            Ok(b"03".to_vec()),
            Ok(b"abc".to_vec()),
        ]);
        let mut got = Vec::new();
        track(&mut r, &|| false, &mut |b| {
            got = b.to_vec();
            false
        })
        .unwrap();
        assert_eq!(got, b"abc");
        let mut r = Trickle(vec![timeout()]);
        assert!(!read_full(&mut r, &mut [0; 4], &|| true).unwrap());
    }

    #[test]
    fn shell_v2_decoder() {
        let mut b = Vec::new();
        for (id, d) in [
            (1u8, &b"hel"[..]),
            (2, b"oops\n"),
            (1, b"lo\n"),
            (9, b"?"),
            (3, &[1]),
        ] {
            b.push(id);
            b.extend_from_slice(&(d.len() as u32).to_le_bytes());
            b.extend_from_slice(d);
        }
        let out = read_shell_v2(&mut Cursor::new(&b)).unwrap();
        assert_eq!(
            out,
            ShellOutput {
                stdout: b"hello\n".to_vec(),
                stderr: b"oops\n".to_vec(),
                exit: 1
            }
        );
        // No exit packet: an error, not a silent exit 0.
        assert!(read_shell_v2(&mut Cursor::new(&b[..b.len() - 6])).is_err());
    }

    #[test]
    fn app_processes() {
        // Captured from an API 35 emulator: two debuggable processes, empty process names.
        let b = b"\n\x15\x08\x94\x0f\x10\x01\"\x05arm64(\x002\x00@\x00H\xa4O\
                  \n\x15\x08\xd2\x10\x10\x01\"\x05arm64(\x002\x00@\x00H\xa5O";
        let p = decode_app_processes(b).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(
            p[1],
            AppProcess {
                pid: 2130,
                debuggable: true,
                architecture: "arm64".into(),
                uid: 10149,
                ..Default::default()
            }
        );
        assert_eq!((p[0].pid, p[0].uid), (1940, 10148));
        // Named entry with package names, a profileable flag and an unknown fixed64 field.
        let mut e = vec![0x08, 0x2a, 0x18, 0x01, 0x32, 0x03];
        e.extend_from_slice(b"a.b");
        e.extend_from_slice(&[0x3a, 0x03]);
        e.extend_from_slice(b"a.b");
        e.extend_from_slice(&[0x51, 0, 0, 0, 0, 0, 0, 0, 0]);
        let mut b = vec![0x0a, e.len() as u8];
        b.extend_from_slice(&e);
        let p = &decode_app_processes(&b).unwrap()[0];
        assert_eq!(
            (
                p.pid,
                p.profileable,
                p.process_name.as_str(),
                p.package_names.clone()
            ),
            (42, true, "a.b", vec!["a.b".to_string()])
        );
        assert_eq!(decode_app_processes(b""), Some(vec![]));
        assert_eq!(decode_app_processes(b"\n\x15\x08"), None); // truncated
    }

    #[test]
    fn start_server_once_on_refusal() {
        // A port with nothing listening.
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut calls = 0;
        assert!(connect_or_start(addr, Duration::from_secs(1), || calls += 1).is_err());
        assert_eq!(calls, 1);
        // The "server" comes up when started.
        let mut server = None;
        let c = connect_or_start(addr, Duration::from_secs(1), || {
            server = Some(TcpListener::bind(addr).unwrap())
        });
        assert!(c.is_ok() && server.is_some());
    }

    /// Against the running adb server and its first online device; skips when there is none.
    #[test]
    fn live_server() {
        let connect = || Conn::connect(ADDR.into(), Duration::from_secs(10));
        let Ok(c) = connect() else { return };
        assert_eq!(host_query(c, "host:version").unwrap().len(), 4);
        let mut list = String::new();
        track_devices(connect().unwrap(), &|| false, &mut |l| {
            list = l.to_string();
            false
        })
        .unwrap();
        let Some(serial) = list
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>())
            .find(|w| w.get(1) == Some(&"device"))
            .map(|w| w[0].to_string())
        else {
            return;
        };
        let out = shell(connect().unwrap(), &serial, "echo hi; echo no >&2; false").unwrap();
        assert_eq!(
            out,
            ShellOutput {
                stdout: b"hi\n".to_vec(),
                stderr: b"no\n".to_vec(),
                exit: 1
            }
        );
        assert_eq!(
            exec(connect().unwrap(), &serial, "echo raw").unwrap(),
            b"raw\n"
        );
        let features = host_query(
            connect().unwrap(),
            &format!("host-serial:{serial}:features"),
        );
        assert!(features.unwrap().contains("shell_v2"));
        let devices = host_query(connect().unwrap(), "host:devices-l").unwrap();
        assert!(devices.starts_with(&serial), "{devices}");
        // The first track-app message decodes (it may list no process).
        let mut got = None;
        track_app(connect().unwrap(), &serial, &|| false, &mut |p| {
            got = Some(p.len());
            false
        })
        .unwrap();
        assert!(got.is_some());
    }
}
