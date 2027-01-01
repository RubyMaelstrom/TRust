//! Temporary, software-only Widevine sessions. No key bytes cross the CDM
//! boundary. Only the player can request decoding of an encrypted packet.
//! The browser holds the network and filesystem capabilities (EME
//! #messaging-requirements and #persistent-state-requirements).
//!
//! The private, same-machine stream uses native-endian u32 lengths, then
//! opcode and promise id (or event detail), then bounded payloads. Control
//! results run as page tasks. Sample replies never pass through script.

use super::{DecryptError, KeyRing, Packet};
use crate::media::codec::Codec;
use crate::media::decode::annexb::AnnexB;
use crate::media::frame::{self, Layout, Plane, VideoFrame};
use crate::media::track::{ColorInfo, EncryptionScheme, TrackInfo, VideoInfo};
use serde_json::json;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

const HOST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/cdm-host"));
const MAX_FRAME: usize = 32 * 1024 * 1024;
const MAX_MESSAGE: usize = 128 * 1024;
const TIMEOUT: Duration = Duration::from_secs(3);
const SYSTEM_DIR: &str = "/usr/lib/widevine-cdm/gmp-widevinecdm/system-installed";
const BWRAP: &str = "/usr/bin/bwrap";

struct Module {
    library: PathBuf,
    capabilities: String,
}

fn discover(dir: &Path) -> Option<Module> {
    if !dir.is_absolute() {
        return None;
    }
    let library = dir.join("libwidevinecdm.so");
    let library = if library.is_file() {
        library
    } else {
        let platform = if cfg!(target_arch = "aarch64") {
            "linux_arm64"
        } else {
            "linux_x64"
        };
        dir.join("_platform_specific")
            .join(platform)
            .join("libwidevinecdm.so")
    };
    let manifest = dir.join("manifest.json");
    if !library.is_file() || !manifest.is_file() {
        return None;
    }
    let json: serde_json::Value =
        serde_json::from_reader(File::open(manifest).ok()?.take(65536)).ok()?;
    if json["name"] != "WidevineCdm"
        || !json["x-cdm-module-versions"]
            .as_str()?
            .split(',')
            .any(|v| v.trim() == "4")
    {
        return None;
    }
    let codecs = json["x-cdm-codecs"]
        .as_str()?
        .split(',')
        .map(str::trim)
        .collect::<Vec<_>>();
    let schemes = json["x-cdm-supported-encryption-schemes"].as_array()?;
    let mut probe = Process::start(&library).ok()?;
    let interface = probe.ready().ok()?.to_string();
    for key in ["x-cdm-interface-versions", "x-cdm-host-versions"] {
        if !json[key]
            .as_str()?
            .split(',')
            .any(|v| v.trim() == interface)
        {
            return None;
        }
    }
    Some(Module {
        library,
        capabilities: json!({"codecs":codecs,"schemes":schemes}).to_string(),
    })
}

fn module() -> Option<&'static Module> {
    static MODULE: OnceLock<Option<Module>> = OnceLock::new();
    MODULE
        .get_or_init(|| {
            let dir = std::env::var_os("TRUST_WIDEVINE_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(SYSTEM_DIR));
            discover(&dir)
        })
        .as_ref()
}

pub(crate) fn capabilities() -> Option<&'static str> {
    module().map(|m| m.capabilities.as_str())
}

// Chromium OutputLinkTypes. Inspect only the connector types and state,
// never EDIDs, serial numbers or other display identifiers. A zero mask
// signals a failed query. We have no HDCP implementation.
fn output_links() -> io::Result<u32> {
    let mut mask = 0;
    for entry in std::fs::read_dir("/sys/class/drm")? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((card, port)) = name.to_str().and_then(|name| name.split_once('-')) else {
            continue;
        };
        if !card.starts_with("card")
            || std::fs::read_to_string(entry.path().join("status"))?.trim() != "connected"
        {
            continue;
        }
        mask |= match port.split('-').next().unwrap_or("") {
            "LVDS" | "eDP" | "DSI" => 2,
            "VGA" => 4,
            "HDMI" => 8,
            "DVI" | "DVII" | "DVID" => 16,
            "DP" => 32,
            _ => 1,
        };
    }
    Ok(mask)
}

// Limit the number of CDM processes across all documents and windows.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
struct Process {
    child: Child,
    socket: UnixStream,
}
impl Process {
    fn start(library: &Path) -> io::Result<Self> {
        let (socket, worker) = UnixStream::pair()?;
        socket.set_read_timeout(Some(TIMEOUT))?;
        socket.set_write_timeout(Some(TIMEOUT))?;
        // Pass the open-source adapter as anonymous, read-only executable
        // data inside the private mount namespace. No profile, home, display
        // socket, inherited environment, persistent storage or network.
        let mut host = File::from(rustix::fs::memfd_create(
            "trust-cdm",
            rustix::fs::MemfdFlags::CLOEXEC,
        )?);
        host.write_all(HOST)?;
        host.rewind()?;
        let mut cmd = Command::new(BWRAP);
        cmd.env_clear()
            .current_dir("/")
            .stdin(host)
            .stdout(Stdio::from(OwnedFd::from(worker)))
            .stderr(Stdio::null())
            .args([
                "--unshare-all",
                "--unshare-user",
                "--disable-userns",
                "--die-with-parent",
                "--clearenv",
                "--ro-bind",
                "/usr/lib",
                "/usr/lib",
            ]);
        for path in ["/lib", "/lib64", "/usr/lib64"] {
            if Path::new(path).is_dir() {
                cmd.args(["--ro-bind", path, path]);
            }
        }
        cmd.arg("--ro-bind").arg(library).args([
            "/cdm.so",
            "--dev",
            "/dev",
            "--perms",
            "0555",
            "--ro-bind-data",
            "0",
            "/host",
            "/host",
        ]);
        ACTIVE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < 8).then_some(count + 1)
            })
            .map_err(|_| io::Error::other("too many CDM instances"))?;
        match cmd.spawn() {
            Ok(child) => Ok(Self { child, socket }),
            Err(e) => {
                ACTIVE.fetch_sub(1, Ordering::Relaxed);
                Err(e)
            }
        }
    }
    fn ready(&mut self) -> io::Result<u32> {
        // Some CDMs query the connected outputs during Initialize().
        let mut first = receive(&mut self.socket)?;
        if first.0 == 9 {
            let mask = output_links().unwrap_or_default();
            for n in [8u32, 7, mask] {
                self.socket.write_all(&n.to_ne_bytes())?;
            }
            first = receive(&mut self.socket)?;
        }
        let (0, version @ 10..=12, data) = first else {
            return Err(io::Error::other("CDM did not initialize"));
        };
        if !data.is_empty() {
            return Err(io::Error::other("bad CDM handshake"));
        }
        self.socket.set_read_timeout(None)?;
        Ok(version)
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        // Reap only this private child, including after handshake failure.
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

fn receive(socket: &mut UnixStream) -> io::Result<(u32, u32, Vec<u8>)> {
    let mut header = [0; 12];
    socket.read_exact(&mut header)?;
    let [size, op, id] =
        [0, 4, 8].map(|i| u32::from_ne_bytes(header[i..i + 4].try_into().unwrap()));
    let limit = if op == 8 { MAX_FRAME } else { MAX_MESSAGE };
    if !(8..=limit).contains(&(size as usize)) {
        return Err(io::Error::other("invalid CDM reply size"));
    }
    let mut data = vec![0; size as usize - 8];
    socket.read_exact(&mut data)?;
    Ok((op, id, data))
}

fn word(data: &mut &[u8]) -> Option<u32> {
    Some(u32::from_ne_bytes(data.split_off(..4)?.try_into().ok()?))
}
fn blob<'a>(data: &mut &'a [u8], max: usize) -> Option<&'a [u8]> {
    let n = word(data)? as usize;
    if n == 0 || n > max {
        return None;
    }
    data.split_off(..n)
}
fn session(data: &[u8]) -> Option<&str> {
    if data.is_empty() || data.len() > 512 || !data.iter().all(u8::is_ascii_graphic) {
        return None;
    }
    std::str::from_utf8(data).ok()
}

const STATUSES: [&str; 8] = [
    "usable",
    "internal-error",
    "expired",
    "output-restricted",
    "output-downscaled",
    "status-pending",
    "released",
    "usable-in-future",
];
fn status(value: u32) -> &'static str {
    STATUSES
        .get(value as usize)
        .copied()
        .unwrap_or("internal-error")
}
fn event(op: u32, id: u32, mut data: &[u8]) -> Option<serde_json::Value> {
    Some(match op {
        1 => json!({"id":id,"session":if data.is_empty(){""}else{session(data)?}}),
        2 => {
            let error = [
                "TypeError",
                "NotSupportedError",
                "InvalidStateError",
                "QuotaExceededError",
            ]
            .get(word(&mut data)? as usize)?;
            json!({"id":id,"error":error})
        }
        3 => json!({"id":id,"status":status(word(&mut data)?)}),
        4 => {
            let kind = [
                "license-request",
                "license-renewal",
                "license-release",
                "individualization-request",
            ]
            .get(id as usize)?;
            let sid = session(blob(&mut data, 512)?)?;
            json!({"session":sid,"kind":kind,"message":data})
        }
        5 => {
            let sid = session(blob(&mut data, 512)?)?;
            let mut keys = Vec::new();
            while !data.is_empty() {
                if keys.len() >= 256 {
                    return None;
                }
                let value = status(word(&mut data)?);
                keys.push((blob(&mut data, 512)?, value));
            }
            json!({"session":sid,"keys":keys})
        }
        6 => {
            let sid = session(blob(&mut data, 512)?)?;
            let expiration = f64::from_ne_bytes(data.try_into().ok()?) * 1000.;
            json!({"session":sid,"expiration":(expiration>0.).then_some(expiration)})
        }
        7 => json!({"session":session(data)?,"closed":true}),
        _ => return None,
    })
}

/// Limit outstanding control callbacks even if the page has stalled.
pub(crate) struct Event {
    pub payload: String,
    _pending: Arc<()>,
}

type Sample = Result<Option<Vec<u8>>, DecryptError>;
struct Decoder {
    replies: mpsc::Receiver<Sample>,
    // EME #wait-for-key. A player clock tick is not a reason to submit
    // the same blocked packet again. A new key event revokes these misses.
    missing: Vec<[u8; 16]>,
    revision: usize,
}
pub(super) struct Client {
    process: Mutex<Process>,
    // Exactly one decrypt in flight. Control messages have distinct promise
    // IDs, so license renewal can continue alongside sample delivery.
    decoder: Mutex<Decoder>,
    revision: AtomicUsize,
}

impl KeyRing {
    pub(crate) fn widevine(deliver: impl Fn(Event) -> bool + Send + 'static) -> Option<Self> {
        let mut process = Process::start(&module()?.library).ok()?;
        process.ready().ok()?;
        let mut reader = process.socket.try_clone().ok()?;
        let (tx, rx) = mpsc::sync_channel(1);
        let ring = Self::default();
        let weak = Arc::downgrade(&ring.inner);
        ring.inner
            .native
            .set(Client {
                process: Mutex::new(process),
                decoder: Mutex::new(Decoder {
                    replies: rx,
                    missing: Vec::new(),
                    revision: 0,
                }),
                revision: AtomicUsize::new(0),
            })
            .ok()?;
        std::thread::Builder::new()
            .name("trust-cdm-events".into())
            .spawn(move || {
                let pending = Arc::new(());
                let post = |payload| {
                    deliver(Event {
                        payload,
                        _pending: pending.clone(),
                    })
                };
                while let Ok((op, id, data)) = receive(&mut reader) {
                    if op == 9 {
                        let Some(ring) = weak.upgrade() else { break };
                        let mask = output_links().unwrap_or_default();
                        crate::media_log!(
                            "CDM display query, link mask {mask}, protection unavailable"
                        );
                        if ring.native.get().unwrap().send(7, mask, &[], &[]).is_err() {
                            break;
                        }
                        continue;
                    }
                    if op == 8 {
                        let sample = match id {
                            0 => Ok(Some(data)),
                            1 if data.is_empty() => Ok(None),
                            2 => Err(DecryptError::NoKey),
                            _ => {
                                crate::media_log!("CDM sample rejected, status {id}");
                                Err(DecryptError::Malformed)
                            }
                        };
                        if tx.try_send(sample).is_err() {
                            break;
                        }
                        continue;
                    }
                    if Arc::strong_count(&pending) > 64 {
                        break;
                    }
                    let Some(value) = event(op, id, &data) else {
                        break;
                    };
                    if op == 5
                        && let Some(ring) = weak.upgrade()
                    {
                        ring.native
                            .get()
                            .unwrap()
                            .revision
                            .fetch_add(1, Ordering::Release);
                        Self { inner: ring }.wake();
                    }
                    if !post(value.to_string()) {
                        break;
                    }
                }
                let _ = reader.shutdown(Shutdown::Both);
                drop(tx);
                if let Some(ring) = weak.upgrade() {
                    ring.native
                        .get()
                        .unwrap()
                        .revision
                        .fetch_add(1, Ordering::Release);
                    Self { inner: ring }.wake();
                    post(String::from("{\"terminated\":true}"));
                }
            })
            .ok()?;
        Some(ring)
    }
    pub(crate) fn submit(&self, op: &str, id: u32, arg: &str, data: &[u8]) -> bool {
        let Some(native) = self.inner.native.get() else {
            return false;
        };
        if data.len() > MAX_MESSAGE || arg.len() > 512 || id == 0 {
            return false;
        }
        let mut body = Vec::new();
        let code = match op {
            "generate" => {
                let kind: u32 = match arg {
                    "cenc" => 0,
                    "webm" => 2,
                    _ => return false,
                };
                body.extend(kind.to_ne_bytes());
                1
            }
            "update" | "close" => {
                if session(arg.as_bytes()).is_none() {
                    return false;
                }
                put_blob(&mut body, arg.as_bytes());
                if op == "update" { 2 } else { 3 }
            }
            "certificate" => 4,
            "policy" => {
                let Some(version) = [
                    "", "1.0", "1.1", "1.2", "1.3", "1.4", "2.0", "2.1", "2.2", "2.3",
                ]
                .iter()
                .position(|&v| v == arg) else {
                    return false;
                };
                body.extend((version as u32).to_ne_bytes());
                5
            }
            _ => return false,
        };
        native.send(code, id, &body, data).is_ok()
    }
}

fn put_blob(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u32).to_ne_bytes());
    out.extend(bytes);
}
impl Client {
    fn send(&self, op: u32, id: u32, header: &[u8], data: &[u8]) -> io::Result<()> {
        let size = 8 + header.len() + data.len();
        if size > MAX_FRAME {
            return Err(io::Error::other("oversize CDM request"));
        }
        let mut process = self.process.lock().unwrap();
        let socket = &mut process.socket;
        let mut send = || -> io::Result<()> {
            for n in [size as u32, op, id] {
                socket.write_all(&n.to_ne_bytes())?;
            }
            socket.write_all(header)?;
            socket.write_all(data)
        };
        let result = send();
        if result.is_err() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        result
    }
    fn exchange(&self, decoder: &Decoder, op: u32, header: &[u8], data: &[u8]) -> Sample {
        self.send(op, 0, header, data)
            .map_err(|_| DecryptError::Malformed)?;
        let Ok(reply) = decoder.replies.recv_timeout(TIMEOUT) else {
            let _ = self.process.lock().unwrap().socket.shutdown(Shutdown::Both);
            return Err(DecryptError::Malformed);
        };
        reply
    }

    fn sample(&self, op: u32, packet: &Packet) -> Sample {
        let mut decoder = self.decoder.lock().unwrap();
        let Some(e) = &packet.encryption else {
            let mut header = 0u32.to_ne_bytes().to_vec();
            header.extend(packet.pts.to_ne_bytes());
            return self.exchange(&decoder, op, &header, &packet.data);
        };
        if e.subsamples.len() > 65536 || !matches!(e.iv.len(), 8 | 16) {
            return Err(DecryptError::Malformed);
        }
        let revision = self.revision.load(Ordering::Acquire);
        if revision != decoder.revision {
            decoder.missing.clear();
            decoder.revision = revision;
        } else if decoder.missing.contains(&e.kid) {
            return Err(DecryptError::NoKey);
        }
        let mut header = Vec::new();
        header.extend(scheme_id(e.scheme).to_ne_bytes());
        header.extend(packet.pts.to_ne_bytes());
        put_blob(&mut header, &e.kid);
        // Chromium media/base/decrypt_config.h expects a full 16-byte
        // counter. CENC and WebM can omit the trailing zero counter bytes.
        let mut iv = [0u8; 16];
        iv[..e.iv.len()].copy_from_slice(&e.iv);
        put_blob(&mut header, &iv);
        for n in [
            u32::from(e.crypt_byte_block),
            u32::from(e.skip_byte_block),
            e.subsamples.len() as u32,
        ] {
            header.extend(n.to_ne_bytes());
        }
        for entry in &e.subsamples {
            header.extend(entry.clear.to_ne_bytes());
            header.extend(entry.protected.to_ne_bytes());
        }
        let reply = self.exchange(&decoder, op, &header, &packet.data);
        if matches!(reply, Err(DecryptError::NoKey)) && decoder.missing.len() < 64 {
            crate::media_log!(
                "CDM waiting for a key at {}us, revision {revision}",
                packet.pts
            );
            decoder.missing.push(e.kid);
        }
        reply
    }

    pub(super) fn decrypt(&self, packet: &Packet) -> Result<Packet, DecryptError> {
        let data = self.sample(6, packet)?.ok_or(DecryptError::Malformed)?;
        if data.len() != packet.data.len() {
            return Err(DecryptError::Malformed);
        }
        let mut output = packet.clone();
        output.encryption = None;
        output.data = data.into();
        Ok(output)
    }
}

fn scheme_id(scheme: EncryptionScheme) -> u32 {
    match scheme {
        EncryptionScheme::Cenc => 1,
        EncryptionScheme::Cbcs => 2,
    }
}

/// One decoder per CDM. Video stays inside the CDM through decoding, while
/// audio continues through the player's ordinary compressed audio path.
pub(crate) struct Video {
    keys: KeyRing,
    info: VideoInfo,
    annex_b: Option<AnnexB>,
}
impl KeyRing {
    pub(crate) fn is_native(&self) -> bool {
        self.inner.native.get().is_some()
    }

    pub(crate) fn open_video(
        &self,
        track: &TrackInfo,
        scheme: EncryptionScheme,
    ) -> Result<Video, DecryptError> {
        use DecryptError::Malformed;
        let client = self.inner.native.get().ok_or(Malformed)?;
        let info = track.video.ok_or(Malformed)?;
        let profile = track.details.profile.unwrap_or(0);
        let (codec, profile) = match track.codec {
            Codec::H264 => (
                2,
                match profile {
                    66 => 2,
                    77 => 3,
                    88 => 4,
                    100 => 5,
                    110 => 6,
                    122 => 7,
                    244 => 8,
                    _ => 0,
                },
            ),
            Codec::Vp8 => (1, 1),
            Codec::Vp9 if profile <= 3 => (3, 9 + u32::from(profile)),
            Codec::Av1 if profile <= 2 => (4, 13 + u32::from(profile)),
            _ => return Err(Malformed),
        };
        if !(1..=8192).contains(&info.width)
            || !(1..=8192).contains(&info.height)
            || track.config.len() > MAX_MESSAGE
        {
            return Err(Malformed);
        }
        let annex_b = if track.codec == Codec::H264 {
            Some(AnnexB::from_avcc(&track.config).ok_or(Malformed)?)
        } else {
            None
        };
        let mut header = Vec::new();
        for n in [codec, profile, info.width, info.height, scheme_id(scheme)] {
            header.extend(n.to_ne_bytes());
        }
        let decoder = client.decoder.lock().unwrap();
        if !matches!(client.exchange(&decoder, 8, &header, &track.config)?, Some(v) if v.is_empty())
        {
            return Err(Malformed);
        }
        crate::media_log!(
            "CDM initialized video decoder {}x{}",
            info.width,
            info.height
        );
        Ok(Video {
            keys: self.clone(),
            info,
            annex_b,
        })
    }
}

impl Video {
    fn client(&self) -> &Client {
        self.keys.inner.native.get().unwrap()
    }
    pub(crate) fn reset(&self) {
        let _ = self.client().send(10, 0, &[], &[]);
    }
    // An empty input drains one picture. kNeedMoreData is not an error.
    pub(crate) fn decode(
        &self,
        packet: Option<&Packet>,
    ) -> Result<Option<VideoFrame>, DecryptError> {
        let client = self.client();
        let bytes = if let (Some(packet), Some(annex_b)) = (packet, &self.annex_b) {
            let mut sample = packet.clone();
            sample.data = match &mut sample.encryption {
                Some(e) => {
                    annex_b.convert_subsamples(&packet.data, packet.keyframe, &mut e.subsamples)
                }
                None => annex_b.convert(&packet.data, packet.keyframe),
            }
            .ok_or_else(|| {
                crate::media_log!(
                    "CDM invalid AVC framing at {}us, sync {}",
                    packet.pts,
                    packet.keyframe
                );
                DecryptError::Malformed
            })?
            .into();
            client.sample(9, &sample)?
        } else if let Some(packet) = packet {
            client.sample(9, packet)?
        } else {
            let decoder = client.decoder.lock().unwrap();
            client.exchange(&decoder, 9, &[], &[])?
        };
        bytes
            .map(|data| {
                picture(&data, self.info).ok_or_else(|| {
                    crate::media_log!("CDM invalid picture");
                    DecryptError::Malformed
                })
            })
            .transpose()
    }
}
impl Drop for Video {
    fn drop(&mut self) {
        let _ = self.client().send(11, 0, &[], &[]);
    }
}

fn picture(mut bytes: &[u8], info: VideoInfo) -> Option<VideoFrame> {
    let width = word(&mut bytes)?;
    let height = word(&mut bytes)?;
    if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) {
        return None;
    }
    let pts = i64::from_ne_bytes(bytes.split_off(..8)?.try_into().ok()?);
    let &[primaries, transfer, matrix, range] = bytes.split_off(..4)? else {
        return None;
    };
    let stream = ColorInfo {
        primaries,
        transfer,
        matrix,
        full_range: range == 2,
    };
    let color = frame::resolve_color(
        if matrix == 2 {
            info.color.or(Some(stream))
        } else {
            Some(stream)
        },
        width,
        height,
    );
    let aspect = (
        info.width,
        info.height,
        info.display_width,
        info.display_height,
    );
    let (display_width, display_height) = crate::media::decode::bundled::display_size(
        Some(aspect).filter(|&(w, h, dw, dh)| w > 0 && h > 0 && dw > 0 && dh > 0),
        width,
        height,
    );
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    if bytes.len() != w * h + 2 * cw * ch {
        return None;
    }
    let mut plane =
        |w: usize, h: usize| Some(Plane::u8(bytes.split_off(..w * h)?.to_vec(), w, w, h));
    let planes = vec![plane(w, h)?, plane(cw, ch)?, plane(cw, ch)?];
    Some(VideoFrame {
        pts,
        duration: 0,
        width,
        height,
        display_width,
        display_height,
        bit_depth: 8,
        layout: Layout::Planar {
            chroma_shift: (1, 1),
        },
        color,
        planes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_validate_all_three_planes_before_display() {
        let mut data = Vec::new();
        data.extend(3u32.to_ne_bytes());
        data.extend(3u32.to_ne_bytes());
        data.extend(12345i64.to_ne_bytes());
        data.extend([2, 2, 2, 0]);
        data.extend([40; 9]);
        data.extend([128; 8]);
        let info = VideoInfo::default();
        let frame = picture(&data, info).unwrap();
        assert!(frame.valid());
        assert_eq!((frame.width, frame.height, frame.pts), (3, 3, 12345));
        assert_eq!((frame.planes[1].width, frame.planes[2].height), (2, 2));
        for n in 0..data.len() {
            assert!(picture(&data[..n], info).is_none());
        }
        data[..4].copy_from_slice(&u32::MAX.to_ne_bytes());
        assert!(picture(&data, info).is_none());
    }

    #[test]
    fn missing_installation_and_relative_directories_stay_disabled() {
        assert!(discover(Path::new("relative")).is_none());
        assert!(discover(Path::new("/dev/null")).is_none());
    }

    #[test]
    fn native_events_preserve_session_and_report_restrictions() {
        let mut data = Vec::new();
        put_blob(&mut data, b"example");
        data.extend(3u32.to_ne_bytes());
        put_blob(&mut data, &[9, 8, 7]);
        let parsed = event(5, 0, &data).unwrap();
        assert_eq!(parsed["session"], "example");
        assert_eq!(parsed["keys"], json!([[[9, 8, 7], "output-restricted"]]));
        assert!(event(5, 0, &data[..data.len() - 1]).is_none());
        assert!(event(4, 4, &data).is_none());
        assert!(event(7, 0, b"invalid\0").is_none());
        assert!(
            event(8, 0, &data).is_none(),
            "media data is never a script event"
        );
    }

    #[test]
    fn reject_oversized_control_messages_before_allocating() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        for n in [7, MAX_MESSAGE as u32 + 1, u32::MAX] {
            for word in [n, 4, 0] {
                a.write_all(&word.to_ne_bytes()).unwrap();
            }
        }
        drop(a);
        for _ in 0..3 {
            assert!(receive(&mut b).is_err());
        }
    }
}
