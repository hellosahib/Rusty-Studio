//! Emulator gRPC for Running Devices: `streamScreenshot` frames in, `sendMouse` and `sendKey` out.
//!
//! The one place Kiln runs tokio (docs/decisions.md, D2 exception): each [`Stream`] owns a
//! current-thread runtime on its own thread, and the rest of Kiln sees only std types. Dropping
//! the stream ends the thread, which drops the runtime and closes the connection.
//!
//! gRPC here is HTTP/2 (h2) with the 5-byte length prefix; the few messages Kiln uses are
//! declared below with the field numbers of `$SDK/emulator/lib/emulator_controller.proto`.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use http::{HeaderMap, HeaderValue};
use prost::Message;

const SERVICE: &str = "android.emulation.control.EmulatorController";
const RGBA8888: i32 = 1;
const KEYPRESS: i32 = 2;

#[derive(Clone, PartialEq, prost::Message)]
struct ImageFormat {
    /// 0 PNG, 1 RGBA8888, 2 RGB888.
    #[prost(int32, tag = "1")]
    format: i32,
    #[prost(uint32, tag = "3")]
    width: u32,
    #[prost(uint32, tag = "4")]
    height: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Image {
    #[prost(message, optional, tag = "1")]
    format: Option<ImageFormat>,
    #[prost(bytes = "vec", tag = "4")]
    image: Vec<u8>,
    #[prost(uint32, tag = "5")]
    seq: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct MouseEvent {
    #[prost(int32, tag = "1")]
    x: i32,
    #[prost(int32, tag = "2")]
    y: i32,
    /// Bit 0: the left button (a finger on the screen).
    #[prost(int32, tag = "3")]
    buttons: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct KeyboardEvent {
    /// 0 keydown, 1 keyup, 2 keypress (down then up).
    #[prost(int32, tag = "2")]
    event_type: i32,
    /// A W3C key value; "GoBack", "GoHome" and "AppSwitch" are Android's buttons.
    #[prost(string, tag = "4")]
    key: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct EmulatorStatus {
    #[prost(bool, tag = "3")]
    booted: bool,
    #[prost(message, optional, tag = "5")]
    hardware_config: Option<EntryList>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct EntryList {
    #[prost(message, repeated, tag = "1")]
    entry: Vec<Entry>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Entry {
    #[prost(string, tag = "1")]
    key: String,
    #[prost(string, tag = "2")]
    value: String,
}

/// One screen frame, already scaled by the emulator to the width asked for.
pub struct Frame {
    /// width × height × 4 bytes, RGBA.
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The emulator's frame counter: gaps are frames it sent that were replaced before being read.
    pub seq: u32,
}

/// Input for the device, in device pixels.
#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    /// A finger at (x, y): `down` while pressed, so a drag is down, moves while down, then up.
    Mouse { x: i32, y: i32, down: bool },
    /// A W3C key value: "GoBack", "GoHome", "AppSwitch", "Enter", "AudioVolumeUp", …
    Key(String),
}

/// The newest frame, or the error that ended the stream.
#[derive(Default)]
struct Slot {
    latest: Mutex<Option<anyhow::Result<Frame>>>,
    ready: Condvar,
}

impl Slot {
    fn put(&self, f: anyhow::Result<Frame>) {
        let mut l = self.latest.lock().unwrap();
        if !matches!(*l, Some(Err(_))) {
            *l = Some(f);
        }
        self.ready.notify_one();
    }
}

/// A live screen stream and input channel to one emulator. Drop it to stop streaming.
pub struct Stream {
    input: tokio::sync::mpsc::UnboundedSender<Input>,
    slot: Arc<Slot>,
    /// The display's size in portrait (hw.lcd.width × hw.lcd.height).
    lcd: (u32, u32),
}

impl Stream {
    /// The newest frame since the last call (older ones are dropped, so a slow reader never
    /// queues frames), waiting up to `timeout`. An error ends the stream.
    pub fn next(&self, timeout: Duration) -> Option<anyhow::Result<Frame>> {
        let l = self.slot.latest.lock().unwrap();
        let (mut l, _) = self.slot.ready.wait_timeout_while(l, timeout, |l| l.is_none()).unwrap();
        l.take()
    }

    /// Queue input; events reach the emulator in order. A dead stream reports through [`next`].
    ///
    /// [`next`]: Stream::next
    pub fn send(&self, input: Input) {
        let _ = self.input.send(input);
    }

    /// The device's size in pixels for a frame of this shape (landscape swaps the sides).
    pub fn device_size(&self, frame: &Frame) -> (u32, u32) {
        oriented(self.lcd, frame.width, frame.height)
    }
}

fn oriented((w, h): (u32, u32), fw: u32, fh: u32) -> (u32, u32) {
    if (fw > fh) == (w > h) { (w, h) } else { (h, w) }
}

/// Connect to the emulator's gRPC on 127.0.0.1:`port` with its discovery-file token, check the
/// token with `getStatus`, and start `streamScreenshot` as RGBA `width` pixels wide (in portrait).
pub fn open(port: u16, token: &str, width: u32) -> anyhow::Result<Stream> {
    let mut auth = HeaderValue::from_str(&format!("Bearer {token}")).context("grpc.token")?;
    auth.set_sensitive(true);
    let (input, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let slot = Arc::new(Slot::default());
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let s = slot.clone();
    std::thread::Builder::new().name("kiln-emu-grpc".into()).spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build();
        let rt = match rt {
            Ok(rt) => rt,
            Err(e) => return drop(ready_tx.send(Err(e.into()))),
        };
        rt.block_on(async move {
            let started = async {
                let mut c = tokio::time::timeout(Duration::from_secs(5), Client::connect(port, auth))
                    .await
                    .context("emulator gRPC: no answer in 5 s")??;
                let lcd = c.lcd().await?;
                // Both sides, or the emulator sends full size; it keeps the aspect ratio inside the box.
                let height = (width as u64 * lcd.1 as u64 / lcd.0.max(1) as u64) as u32;
                let fmt = ImageFormat { format: RGBA8888, width, height };
                // The stream sends a frame only when the screen changes, so a still screen would
                // show nothing for seconds: take one picture first.
                let first: Image = c.unary("getScreenshot", &fmt).await?;
                if let Some(f) = image_frame(first)? {
                    s.put(Ok(f));
                }
                let body = c.call("streamScreenshot", &fmt).await?;
                anyhow::Ok((c, lcd, body))
            };
            let mut c = match started.await {
                Ok((c, lcd, body)) => {
                    tokio::spawn(frames(body, s.clone()));
                    let _ = ready_tx.send(Ok(lcd));
                    c
                }
                Err(e) => return drop(ready_tx.send(Err(e))),
            };
            // Runs until the Stream is dropped; then the runtime goes, and the frame task with it.
            while let Some(ev) = rx.recv().await {
                if let Err(e) = c.input(ev).await {
                    s.put(Err(e));
                    return;
                }
            }
        });
    })?;
    let lcd = ready_rx.recv().context("emulator gRPC thread died")??;
    Ok(Stream { input, slot, lcd })
}

async fn frames(mut body: h2::RecvStream, slot: Arc<Slot>) {
    let r: anyhow::Result<()> = async {
        let mut buf = BytesMut::new();
        while let Some(d) = body.data().await {
            let d = d?;
            let _ = body.flow_control().release_capacity(d.len());
            buf.extend_from_slice(&d);
            while let Some(m) = next_message(&mut buf)? {
                if let Some(f) = decode_frame(m)? {
                    slot.put(Ok(f));
                }
            }
        }
        status(&body.trailers().await?.unwrap_or_default())?;
        bail!("the emulator ended the screen stream")
    }
    .await;
    if let Err(e) = r {
        slot.put(Err(e));
    }
}

/// An `Image` as a frame; None for the empty image the emulator sends while the display is off.
fn decode_frame(m: Bytes) -> anyhow::Result<Option<Frame>> {
    image_frame(Image::decode(m)?)
}

fn image_frame(img: Image) -> anyhow::Result<Option<Frame>> {
    if img.image.is_empty() {
        return Ok(None);
    }
    let f = img.format.unwrap_or_default();
    ensure!(
        img.image.len() == f.width as usize * f.height as usize * 4,
        "RGBA frame of {} bytes for {}×{}",
        img.image.len(),
        f.width,
        f.height
    );
    Ok(Some(Frame { rgba: img.image, width: f.width, height: f.height, seq: img.seq }))
}

fn mouse(x: i32, y: i32, down: bool) -> MouseEvent {
    MouseEvent { x, y, buttons: down as i32 }
}

fn key(value: String) -> KeyboardEvent {
    KeyboardEvent { event_type: KEYPRESS, key: value }
}

/// A gRPC message on the wire: uncompressed flag, big-endian length, protobuf.
fn encode(msg: &impl Message) -> Bytes {
    let mut b = BytesMut::with_capacity(5 + msg.encoded_len());
    b.put_u8(0);
    b.put_u32(msg.encoded_len() as u32);
    msg.encode(&mut b).expect("BytesMut grows");
    b.freeze()
}

/// The next whole message at the front of `buf`, or None until more bytes arrive.
fn next_message(buf: &mut BytesMut) -> anyhow::Result<Option<Bytes>> {
    if buf.len() < 5 {
        return Ok(None);
    }
    ensure!(buf[0] == 0, "compressed gRPC message (Rusty Studio asks for none)");
    let n = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if buf.len() < 5 + n {
        buf.reserve(5 + n - buf.len());
        return Ok(None);
    }
    buf.advance(5);
    Ok(Some(buf.split_to(n).freeze()))
}

/// `grpc-status` from headers or trailers: absent or 0 is OK.
fn status(h: &HeaderMap) -> anyhow::Result<()> {
    let code = h.get("grpc-status").and_then(|v| v.to_str().ok()).unwrap_or("0");
    if code == "0" {
        return Ok(());
    }
    let msg = h.get("grpc-message").and_then(|v| v.to_str().ok()).unwrap_or("");
    let name = match code {
        "7" => "PERMISSION_DENIED",
        "12" => "UNIMPLEMENTED",
        "14" => "UNAVAILABLE",
        "16" => "UNAUTHENTICATED",
        _ => "error",
    };
    bail!("emulator gRPC {name} ({code}) {msg}")
}

struct Client {
    send: h2::client::SendRequest<Bytes>,
    port: u16,
    auth: HeaderValue,
}

impl Client {
    async fn connect(port: u16, auth: HeaderValue) -> anyhow::Result<Self> {
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        tcp.set_nodelay(true)?;
        // Windows big enough for a whole frame, so the emulator never waits on WINDOW_UPDATEs.
        let (send, conn) = h2::client::Builder::new()
            .initial_window_size(8 << 20)
            .initial_connection_window_size(16 << 20)
            .handshake::<_, Bytes>(tcp)
            .await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(Client { send, port, auth })
    }

    /// Start `method`; the reply's body streams from the returned receiver.
    async fn call(&mut self, method: &str, msg: &impl Message) -> anyhow::Result<h2::RecvStream> {
        let req = http::Request::post(format!("http://127.0.0.1:{}/{SERVICE}/{method}", self.port))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .header("authorization", self.auth.clone())
            .body(())?;
        let mut send = self.send.clone().ready().await?;
        let (resp, mut body) = send.send_request(req, false)?;
        body.send_data(encode(msg), true)?;
        let resp = resp.await?;
        status(resp.headers())?; // an error with no body comes in the headers
        ensure!(resp.status() == 200, "emulator gRPC {method}: HTTP {}", resp.status());
        Ok(resp.into_body())
    }

    async fn unary<R: Message + Default>(&mut self, method: &str, msg: &impl Message) -> anyhow::Result<R> {
        let mut body = self.call(method, msg).await?;
        let mut buf = BytesMut::new();
        while let Some(d) = body.data().await {
            let d = d?;
            let _ = body.flow_control().release_capacity(d.len());
            buf.extend_from_slice(&d);
        }
        status(&body.trailers().await?.unwrap_or_default())?;
        let m = next_message(&mut buf)?.with_context(|| format!("emulator gRPC {method}: empty reply"))?;
        Ok(R::decode(m)?)
    }

    /// `getStatus`: proves the token, and gives the display size from the hardware config.
    async fn lcd(&mut self) -> anyhow::Result<(u32, u32)> {
        let st: EmulatorStatus = self.unary("getStatus", &()).await?;
        ensure!(st.booted, "the emulator has not finished booting");
        let hw = st.hardware_config.unwrap_or_default().entry;
        let get = |k: &str| hw.iter().find(|e| e.key == k).and_then(|e| e.value.parse().ok());
        Ok((get("hw.lcd.width").context("no hw.lcd.width")?, get("hw.lcd.height").context("no hw.lcd.height")?))
    }

    async fn input(&mut self, ev: Input) -> anyhow::Result<()> {
        match ev {
            Input::Mouse { x, y, down } => self.unary::<()>("sendMouse", &mouse(x, y, down)).await,
            Input::Key(k) => self.unary::<()>("sendKey", &key(k)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_split_across_chunks() {
        let a = encode(&mouse(1, 2, true));
        let b = encode(&key("GoBack".into()));
        let wire: Vec<u8> = [a.as_ref(), b.as_ref()].concat();
        let mut buf = BytesMut::new();
        let mut got = Vec::new();
        for chunk in wire.chunks(3) {
            buf.extend_from_slice(chunk);
            while let Some(m) = next_message(&mut buf).unwrap() {
                got.push(m);
            }
        }
        assert_eq!(got.len(), 2);
        assert_eq!(MouseEvent::decode(got[0].clone()).unwrap(), MouseEvent { x: 1, y: 2, buttons: 1 });
        assert_eq!(KeyboardEvent::decode(got[1].clone()).unwrap().key, "GoBack");
        assert!(buf.is_empty());
        let mut compressed = BytesMut::from(&[1u8, 0, 0, 0, 0][..]);
        assert!(next_message(&mut compressed).is_err());
    }

    #[test]
    fn frames_decode() {
        let img = |w, h, n| Image { format: Some(ImageFormat { format: RGBA8888, width: w, height: h }), image: vec![7; n], seq: 9 };
        let f = decode_frame(img(2, 3, 24).encode_to_vec().into()).unwrap().unwrap();
        assert_eq!((f.width, f.height, f.seq, f.rgba.len()), (2, 3, 9, 24));
        // Display off: an empty image is no frame. A short buffer is an error, not a bad picture.
        assert!(decode_frame(img(2, 3, 0).encode_to_vec().into()).unwrap().is_none());
        assert!(decode_frame(img(2, 3, 23).encode_to_vec().into()).is_err());
    }

    #[test]
    fn input_maps_to_wire_fields() {
        // Field numbers from emulator_controller.proto: MouseEvent x=1 y=2 buttons=3;
        // KeyboardEvent eventType=2 key=4.
        assert_eq!(mouse(10, 20, true).encode_to_vec(), [0x08, 10, 0x10, 20, 0x18, 1]);
        assert_eq!(mouse(10, 20, false).encode_to_vec(), [0x08, 10, 0x10, 20]);
        assert_eq!(key("GoHome".into()).encode_to_vec(), [&[0x10, 2, 0x22, 6][..], b"GoHome"].concat());
        let f = ImageFormat { format: RGBA8888, width: 480, height: 0 };
        assert_eq!(f.encode_to_vec(), [0x08, 1, 0x18, 0xE0, 0x03]);
    }

    #[test]
    fn landscape_swaps_the_device_size() {
        assert_eq!(oriented((1440, 3120), 480, 1040), (1440, 3120));
        assert_eq!(oriented((1440, 3120), 1040, 480), (3120, 1440));
    }

    #[test]
    fn grpc_status() {
        let mut h = HeaderMap::new();
        assert!(status(&h).is_ok());
        h.insert("grpc-status", HeaderValue::from_static("16"));
        h.insert("grpc-message", HeaderValue::from_static("bad token"));
        let e = status(&h).unwrap_err().to_string();
        assert!(e.contains("UNAUTHENTICATED") && e.contains("bad token"), "{e}");
    }

    /// Against a running, Kiln-started emulator: `cargo test -p kiln-emu -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a Rusty Studio-started emulator with -grpc-use-token"]
    fn live_stream() {
        let env = kiln_android::env::detect(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
        let sup = kiln_proc::Supervisor::open(kiln_proc::Supervisor::default_ledger_path()).unwrap();
        let serial = kiln_android::adb::devices(&env).unwrap().into_iter().map(|d| d.serial).find(|s| s.starts_with("emulator-")).unwrap_or_default();
        let Some((port, token)) = kiln_android::emulator::grpc_endpoint(&env, &sup, &serial) else {
            eprintln!("skipped: no Rusty Studio-started emulator with a gRPC token");
            return;
        };
        assert!(open(port, "wrong", 480).err().unwrap().to_string().contains("UNAUTHENTICATED"));
        let s = open(port, &token, 480).unwrap();
        let f = s.next(Duration::from_secs(5)).expect("a frame in 5 s").unwrap();
        println!("frame {}×{} seq {}, device {:?}", f.width, f.height, f.seq, s.device_size(&f));
        assert_eq!(f.width, 480);
        assert_eq!(f.rgba.len(), (f.width * f.height * 4) as usize);

        // Input, checked by what the device does. Home first, then a drag up opens the drawer.
        let adb = |args: &[&str]| {
            let mut c = env.command(env.adb());
            c.args(["-s", &serial]).args(args);
            String::from_utf8_lossy(&c.output().unwrap().stdout).into_owned()
        };
        let focus = || adb(&["shell", "dumpsys", "window"]).lines().find(|l| l.contains("mCurrentFocus")).unwrap_or_default().to_string();
        let settle = |ms| std::thread::sleep(Duration::from_millis(ms));
        let newest = || {
            let mut last = None;
            while let Some(f) = s.next(Duration::from_millis(300)) {
                last = Some(f.unwrap().rgba);
            }
            last
        };
        s.send(Input::Key("GoHome".into()));
        settle(1500);
        assert!(focus().contains("launcher"), "{}", focus());
        let home = newest();
        s.send(Input::Mouse { x: 720, y: 2600, down: true });
        for y in (800..2600).rev().step_by(180) {
            s.send(Input::Mouse { x: 720, y, down: true });
            settle(16);
        }
        s.send(Input::Mouse { x: 720, y: 800, down: false });
        settle(1500);
        let drawer = newest();
        assert!(drawer.is_some() && drawer != home, "the drag changed nothing on screen");
        s.send(Input::Key("GoHome".into()));
        settle(1500);
        // A tap at an icon's centre, in device pixels, opens its app; Back and Home return.
        let nodes = kiln_android::device::ui_tree(&env, &serial).unwrap();
        let icon = nodes.iter().find(|n| n.clickable && n.package.contains("launcher") && !n.text.is_empty()).expect("a launcher icon");
        let (x, y) = icon.center();
        s.send(Input::Mouse { x, y, down: true });
        s.send(Input::Mouse { x, y, down: false });
        settle(2500);
        let opened = focus();
        println!("tapped {:?} at {x},{y}: {opened}", icon.text);
        assert!(!opened.contains("launcher"), "the tap on {:?} did not open it: {opened}", icon.text);
        s.send(Input::Key("GoBack".into()));
        s.send(Input::Key("GoHome".into()));
        settle(1500);
        assert!(focus().contains("launcher"), "Back and Home did not return: {}", focus());
    }
}
