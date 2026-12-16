use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, info, warn};
use url::Url;
use uuid::Uuid;

use crate::backends::{BackendError, BackendEvent, BoxFuture, VoiceBackend};
use crate::config::{AppConfig, resolve_optional_secret};
use crate::protocol::{NATIVE_MUSE_SAMPLE_RATE, SessionState, compute_pcm16_rms};

const DEFAULT_API_BASE: &str = "https://api.muse.ai";
const DEFAULT_NOISE_HOST: &str = "hatch.metaaivm.com";
const NOISE_PARAMS: &str = "Noise_XX_25519_AESGCM_SHA256";
const MAX_CHUNK_PAYLOAD: usize = 65_489;
const MAX_NOISE_MSG: usize = 65_535;
/// Uplink frames a live call queues before dropping; the bridge pre-roll must fit.
pub(crate) const MUSE_UPLINK_QUEUE_FRAMES: usize = 256;
const MUSE_SAMPLE_RATE: u32 = NATIVE_MUSE_SAMPLE_RATE;
const ECHO_SAMPLE_RATE: u32 = 16_000;
const UPLINK_16K_FRAME_SAMPLES: usize = 640; // 40ms @ 16 kHz -> 960 samples @ 24 kHz
const DOWNLINK_24K_CHUNK_BYTES: usize = 960; // 20ms @ 24 kHz

// ============================================================================
// Minimal Protobuf wire helpers matching facebookincubator/muse-gadget-sdk
// ============================================================================

const WIRE_VARINT: u64 = 0;
const WIRE_FIXED64: u64 = 1;
const WIRE_DELIMITED: u64 = 2;
const WIRE_FIXED32: u64 = 5;

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            out.push(byte | 0x80);
        } else {
            out.push(byte);
            break;
        }
    }
}

fn encode_key(field_num: u32, wire_type: u64, out: &mut Vec<u8>) {
    encode_varint(((field_num as u64) << 3) | wire_type, out);
}

fn encode_varint_field(field_num: u32, val: u64, out: &mut Vec<u8>) {
    encode_key(field_num, WIRE_VARINT, out);
    encode_varint(val, out);
}

fn encode_bytes_field(field_num: u32, data: &[u8], out: &mut Vec<u8>) {
    encode_key(field_num, WIRE_DELIMITED, out);
    encode_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

fn read_varint(data: &[u8], offset: &mut usize) -> Result<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for i in 0..10 {
        if *offset >= data.len() {
            bail!("truncated protobuf varint");
        }
        let b = data[*offset];
        *offset += 1;
        if i == 9 && (b & 0xfe) != 0 {
            bail!("malformed protobuf varint");
        }
        val |= ((b & 0x7f) as u64) << shift;
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        shift += 7;
    }
    bail!("malformed protobuf varint")
}

fn read_key(data: &[u8], offset: &mut usize) -> Result<(u32, u64)> {
    let key = read_varint(data, offset)?;
    let field_num = (key >> 3) as u32;
    let wire_type = key & 0x07;
    if field_num == 0 {
        bail!("invalid protobuf field number 0");
    }
    Ok((field_num, wire_type))
}

fn read_delimited<'a>(data: &'a [u8], offset: &mut usize) -> Result<&'a [u8]> {
    let len = read_varint(data, offset)? as usize;
    let end = offset
        .checked_add(len)
        .ok_or_else(|| anyhow::anyhow!("protobuf length overflow"))?;
    if end > data.len() {
        bail!("truncated protobuf delimited field");
    }
    let slice = &data[*offset..end];
    *offset = end;
    Ok(slice)
}

fn skip_field(data: &[u8], offset: &mut usize, wire_type: u64) -> Result<()> {
    match wire_type {
        WIRE_VARINT => {
            let _ = read_varint(data, offset)?;
        }
        WIRE_FIXED64 => {
            if *offset + 8 > data.len() {
                bail!("truncated fixed64");
            }
            *offset += 8;
        }
        WIRE_DELIMITED => {
            let _ = read_delimited(data, offset)?;
        }
        WIRE_FIXED32 => {
            if *offset + 4 > data.len() {
                bail!("truncated fixed32");
            }
            *offset += 4;
        }
        other => bail!("unsupported protobuf wire type {other}"),
    }
    Ok(())
}

// ============================================================================
// Muse Noise Transport Envelope (framing.py + envelope.py)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
struct Header {
    key: String,
    value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ApplicationRequest {
    verb: String,
    path: String,
    headers: Vec<Header>,
    body: Vec<u8>,
    end_body: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ApplicationResponse {
    status: i32,
    headers: Vec<Header>,
    body: Vec<u8>,
    end_body: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BodyChunk {
    data: Vec<u8>,
    end_body: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResetFrame {
    code: i32,
    reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ServiceFramePayload {
    Request(ApplicationRequest),
    Response(ApplicationResponse),
    BodyChunk(BodyChunk),
    Reset(ResetFrame),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ServiceFrame {
    stream_id: i64,
    payload: ServiceFramePayload,
}

fn encode_header(h: &Header) -> Vec<u8> {
    let mut out = Vec::new();
    if !h.key.is_empty() {
        encode_bytes_field(1, h.key.as_bytes(), &mut out);
    }
    if !h.value.is_empty() {
        encode_bytes_field(2, h.value.as_bytes(), &mut out);
    }
    out
}

fn decode_header(data: &[u8]) -> Result<Header> {
    let mut key = String::new();
    let mut value = String::new();
    let mut off = 0;
    while off < data.len() {
        let (f, wt) = read_key(data, &mut off)?;
        match (f, wt) {
            (1, WIRE_DELIMITED) => {
                key = std::str::from_utf8(read_delimited(data, &mut off)?)?.to_string()
            }
            (2, WIRE_DELIMITED) => {
                value = std::str::from_utf8(read_delimited(data, &mut off)?)?.to_string()
            }
            _ => skip_field(data, &mut off, wt)?,
        }
    }
    Ok(Header { key, value })
}

fn encode_application_request(req: &ApplicationRequest) -> Vec<u8> {
    let mut out = Vec::new();
    if !req.verb.is_empty() {
        encode_bytes_field(1, req.verb.as_bytes(), &mut out);
    }
    if !req.path.is_empty() {
        encode_bytes_field(2, req.path.as_bytes(), &mut out);
    }
    for h in &req.headers {
        encode_bytes_field(3, &encode_header(h), &mut out);
    }
    if !req.body.is_empty() {
        encode_bytes_field(4, &req.body, &mut out);
    }
    if req.end_body {
        encode_varint_field(5, 1, &mut out);
    }
    out
}

fn decode_application_response(data: &[u8]) -> Result<ApplicationResponse> {
    let mut status = 0i32;
    let mut headers = Vec::new();
    let mut body = Vec::new();
    let mut end_body = false;
    let mut off = 0;
    while off < data.len() {
        let (f, wt) = read_key(data, &mut off)?;
        match (f, wt) {
            (1, WIRE_VARINT) => status = read_varint(data, &mut off)? as i32,
            (2, WIRE_DELIMITED) => headers.push(decode_header(read_delimited(data, &mut off)?)?),
            (3, WIRE_DELIMITED) => body = read_delimited(data, &mut off)?.to_vec(),
            (4, WIRE_VARINT) => end_body = read_varint(data, &mut off)? != 0,
            _ => skip_field(data, &mut off, wt)?,
        }
    }
    Ok(ApplicationResponse {
        status,
        headers,
        body,
        end_body,
    })
}

fn encode_body_chunk(chunk: &BodyChunk) -> Vec<u8> {
    let mut out = Vec::new();
    if !chunk.data.is_empty() {
        encode_bytes_field(1, &chunk.data, &mut out);
    }
    if chunk.end_body {
        encode_varint_field(2, 1, &mut out);
    }
    out
}

fn decode_body_chunk(data: &[u8]) -> Result<BodyChunk> {
    let mut chunk_data = Vec::new();
    let mut end_body = false;
    let mut off = 0;
    while off < data.len() {
        let (f, wt) = read_key(data, &mut off)?;
        match (f, wt) {
            (1, WIRE_DELIMITED) => chunk_data = read_delimited(data, &mut off)?.to_vec(),
            (2, WIRE_VARINT) => end_body = read_varint(data, &mut off)? != 0,
            _ => skip_field(data, &mut off, wt)?,
        }
    }
    Ok(BodyChunk {
        data: chunk_data,
        end_body,
    })
}

fn decode_reset(data: &[u8]) -> Result<ResetFrame> {
    let mut code = 0i32;
    let mut reason = String::new();
    let mut off = 0;
    while off < data.len() {
        let (f, wt) = read_key(data, &mut off)?;
        match (f, wt) {
            (1, WIRE_VARINT) => code = read_varint(data, &mut off)? as i32,
            (2, WIRE_DELIMITED) => {
                reason = std::str::from_utf8(read_delimited(data, &mut off)?)?.to_string()
            }
            _ => skip_field(data, &mut off, wt)?,
        }
    }
    Ok(ResetFrame { code, reason })
}

fn encode_service_frame(frame: &ServiceFrame) -> Vec<u8> {
    let mut out = Vec::new();
    if frame.stream_id != 0 {
        encode_varint_field(1, frame.stream_id as u64, &mut out);
    }
    match &frame.payload {
        ServiceFramePayload::Request(req) => {
            encode_bytes_field(2, &encode_application_request(req), &mut out);
        }
        ServiceFramePayload::BodyChunk(chunk) => {
            encode_bytes_field(4, &encode_body_chunk(chunk), &mut out);
        }
        ServiceFramePayload::Response(_) | ServiceFramePayload::Reset(_) => {}
    }
    out
}

fn decode_service_frame(data: &[u8]) -> Result<ServiceFrame> {
    let mut stream_id = 0i64;
    let mut payload: Option<ServiceFramePayload> = None;
    let mut off = 0;
    while off < data.len() {
        let (f, wt) = read_key(data, &mut off)?;
        match (f, wt) {
            (1, WIRE_VARINT) => stream_id = read_varint(data, &mut off)? as i64,
            (3, WIRE_DELIMITED) => {
                payload = Some(ServiceFramePayload::Response(decode_application_response(
                    read_delimited(data, &mut off)?,
                )?));
            }
            (4, WIRE_DELIMITED) => {
                payload = Some(ServiceFramePayload::BodyChunk(decode_body_chunk(
                    read_delimited(data, &mut off)?,
                )?));
            }
            (5, WIRE_DELIMITED) => {
                payload = Some(ServiceFramePayload::Reset(decode_reset(read_delimited(
                    data, &mut off,
                )?)?));
            }
            _ => skip_field(data, &mut off, wt)?,
        }
    }
    let payload = payload.ok_or_else(|| anyhow::anyhow!("ServiceFrame missing payload"))?;
    Ok(ServiceFrame { stream_id, payload })
}

/// ServiceType::SERVICE_DAEMON = 0 (omitted on wire per proto3 defaults).
fn encode_service_request_daemon(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    if !payload.is_empty() {
        encode_bytes_field(2, payload, &mut out);
    }
    out
}

fn decode_service_response(data: &[u8]) -> Result<Vec<u8>> {
    let mut payload = Vec::new();
    let mut off = 0;
    while off < data.len() {
        let (f, wt) = read_key(data, &mut off)?;
        match (f, wt) {
            (1, WIRE_DELIMITED) => payload = read_delimited(data, &mut off)?.to_vec(),
            _ => skip_field(data, &mut off, wt)?,
        }
    }
    Ok(payload)
}

fn encode_noise_frames(payload: &[u8]) -> Vec<Vec<u8>> {
    let chunk_id: i64 = rand::random();
    let total_chunks = (payload.len().div_ceil(MAX_CHUNK_PAYLOAD)).max(1) as u32;
    let mut frames = Vec::with_capacity(total_chunks as usize);
    for idx in 0..total_chunks {
        let start = (idx as usize) * MAX_CHUNK_PAYLOAD;
        let end = (start + MAX_CHUNK_PAYLOAD).min(payload.len());
        let slice = if payload.is_empty() {
            &[][..]
        } else {
            &payload[start..end]
        };
        let mut out = Vec::with_capacity(slice.len() + 24);
        if chunk_id != 0 {
            encode_varint_field(1, chunk_id as u64, &mut out);
        }
        if idx != 0 {
            encode_varint_field(2, idx as u64, &mut out);
        }
        encode_varint_field(3, total_chunks as u64, &mut out);
        if !slice.is_empty() {
            encode_bytes_field(4, slice, &mut out);
        }
        frames.push(out);
    }
    frames
}

struct NoiseFrameDecoder {
    pending: HashMap<i64, (u32, HashMap<u32, Vec<u8>>)>,
}

impl NoiseFrameDecoder {
    fn new() -> Self {
        Self {
            pending: HashMap::new(),
        }
    }

    fn decode(&mut self, data: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut chunk_id = 0i64;
        let mut chunk_index = 0u32;
        let mut total_chunks = 1u32;
        let mut payload = Vec::new();
        let mut off = 0;
        while off < data.len() {
            let (f, wt) = read_key(data, &mut off)?;
            match (f, wt) {
                (1, WIRE_VARINT) => chunk_id = read_varint(data, &mut off)? as i64,
                (2, WIRE_VARINT) => chunk_index = read_varint(data, &mut off)? as u32,
                (3, WIRE_VARINT) => total_chunks = read_varint(data, &mut off)? as u32,
                (4, WIRE_DELIMITED) => payload = read_delimited(data, &mut off)?.to_vec(),
                _ => skip_field(data, &mut off, wt)?,
            }
        }
        if total_chunks == 0 || total_chunks > 256 || chunk_index >= total_chunks {
            bail!("invalid NoiseTransportFrame chunk header ({chunk_index}/{total_chunks})");
        }
        if total_chunks == 1 {
            return Ok(Some(payload));
        }
        let entry = self
            .pending
            .entry(chunk_id)
            .or_insert_with(|| (total_chunks, HashMap::new()));
        if entry.0 != total_chunks {
            self.pending.remove(&chunk_id);
            bail!("inconsistent total_chunks for chunk_id {chunk_id}");
        }
        entry.1.insert(chunk_index, payload);
        if entry.1.len() < total_chunks as usize {
            return Ok(None);
        }
        let (_, mut chunks) = self.pending.remove(&chunk_id).expect("entry present");
        let mut combined = Vec::new();
        for i in 0..total_chunks {
            if let Some(part) = chunks.remove(&i) {
                combined.extend_from_slice(&part);
            }
        }
        Ok(Some(combined))
    }
}

struct NoiseSession {
    transport: snow::TransportState,
    decoder: NoiseFrameDecoder,
    next_stream_id: i64,
}

impl NoiseSession {
    fn encrypt_service_frame(&mut self, frame: &ServiceFrame) -> Result<Vec<Vec<u8>>> {
        let frame_bytes = encode_service_frame(frame);
        let req_bytes = encode_service_request_daemon(&frame_bytes);
        let proto_frames = encode_noise_frames(&req_bytes);
        let mut out = Vec::with_capacity(proto_frames.len());
        let mut buf = vec![0u8; MAX_NOISE_MSG];
        for plain in proto_frames {
            let n = self
                .transport
                .write_message(&plain, &mut buf)
                .map_err(|e| anyhow::anyhow!("Noise encrypt failed: {e}"))?;
            out.push(buf[..n].to_vec());
        }
        Ok(out)
    }

    fn start_stream_request(
        &mut self,
        verb: &str,
        path: &str,
        headers: Vec<Header>,
    ) -> Result<(i64, Vec<Vec<u8>>)> {
        let stream_id = self.next_stream_id;
        self.next_stream_id += 1;
        let frame = ServiceFrame {
            stream_id,
            payload: ServiceFramePayload::Request(ApplicationRequest {
                verb: verb.to_string(),
                path: path.to_string(),
                headers,
                body: Vec::new(),
                end_body: false,
            }),
        };
        let ciphertexts = self.encrypt_service_frame(&frame)?;
        Ok((stream_id, ciphertexts))
    }

    fn encrypt_http_request(
        &mut self,
        verb: &str,
        path: &str,
        headers: Vec<Header>,
        body: Vec<u8>,
    ) -> Result<(i64, Vec<Vec<u8>>)> {
        let stream_id = self.next_stream_id;
        self.next_stream_id += 1;
        let frame = ServiceFrame {
            stream_id,
            payload: ServiceFramePayload::Request(ApplicationRequest {
                verb: verb.to_string(),
                path: path.to_string(),
                headers,
                body,
                end_body: true,
            }),
        };
        let ciphertexts = self.encrypt_service_frame(&frame)?;
        Ok((stream_id, ciphertexts))
    }

    fn encrypt_body_chunk(
        &mut self,
        stream_id: i64,
        data: Vec<u8>,
        end_body: bool,
    ) -> Result<Vec<Vec<u8>>> {
        let frame = ServiceFrame {
            stream_id,
            payload: ServiceFramePayload::BodyChunk(BodyChunk { data, end_body }),
        };
        self.encrypt_service_frame(&frame)
    }

    fn decrypt_frame(&mut self, ciphertext: &[u8]) -> Result<Option<ServiceFrame>> {
        let mut buf = vec![0u8; MAX_NOISE_MSG];
        let n = self
            .transport
            .read_message(ciphertext, &mut buf)
            .map_err(|e| anyhow::anyhow!("Noise decrypt failed: {e}"))?;
        let Some(reassembled) = self.decoder.decode(&buf[..n])? else {
            return Ok(None);
        };
        let svc_payload = decode_service_response(&reassembled)?;
        if svc_payload.is_empty() {
            bail!("empty ServiceResponse payload");
        }
        Ok(Some(decode_service_frame(&svc_payload)?))
    }
}

// ============================================================================
// Paired Credential Store + VM Discovery + Token Refresh
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MuseIdentity {
    pub mac: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MusePairing {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub node_id: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub api_url: String,
    #[serde(default)]
    pub api_url_v2: String,
    #[serde(default)]
    pub noise_host: String,
    #[serde(default)]
    pub preferred_vm_id: String,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

fn valid_paired_node_id(value: &str) -> bool {
    value.split_once('-').is_some_and(|(prefix, suffix)| {
        !prefix.is_empty()
            && prefix.bytes().all(|byte| byte.is_ascii_lowercase())
            && suffix.len() == 6
            && suffix
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

#[derive(Debug, Clone)]
pub struct MuseVmInfo {
    pub vm_id: String,
    pub vm_name: String,
    pub vm_auth_token: String,
    pub is_default: bool,
}

pub fn load_pairing_state(state_dir: &Path) -> Result<(MuseIdentity, MusePairing), BackendError> {
    let metadata = std::fs::metadata(state_dir).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            BackendError::Auth("Muse Gadget is not paired; pair with the Muse app first".into())
        } else {
            credential_store_error("inspect directory", &err)
        }
    })?;
    require_private(&metadata, true)
        .map_err(|err| credential_store_error("inspect directory", &err))?;
    let read = |name: &'static str| {
        read_private_file(&state_dir.join(name)).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                BackendError::Auth(format!(
                    "Muse Gadget is not paired ({name} missing); pair with the Muse app first"
                ))
            } else {
                credential_store_error("read credentials", &err)
            }
        })
    };
    let identity: MuseIdentity = serde_json::from_str(&read("identity.json")?)
        .map_err(|_| BackendError::Auth("invalid Muse identity file".into()))?;
    let pairing: MusePairing = serde_json::from_str(&read("pairing.json")?)
        .map_err(|_| BackendError::Auth("invalid Muse pairing file".into()))?;
    if pairing.access_token.trim().is_empty() || pairing.node_id.trim().is_empty() {
        return Err(BackendError::Auth(
            "Muse pairing.json is missing access_token or node_id; pair again".to_string(),
        ));
    }
    Ok((identity, pairing))
}

fn require_private(metadata: &std::fs::Metadata, directory: bool) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let expected_type = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    // SAFETY: geteuid has no preconditions and does not use pointers.
    let owner = unsafe { libc::geteuid() };
    if !expected_type || metadata.uid() != owner || metadata.permissions().mode() & 0o077 != 0 {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn read_private_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    require_private(&file.metadata()?, false)?;
    let mut value = String::new();
    file.read_to_string(&mut value)?;
    Ok(value)
}

fn load_sdk_token(
    config: &AppConfig,
    dotenv_path: Option<&Path>,
    state_dir: &Path,
) -> Result<Option<String>, BackendError> {
    if let Some(tok) =
        resolve_optional_secret(&config.backends.muse_gadget_call.sdk_token_env, dotenv_path)
    {
        return Ok(Some(tok));
    }
    match read_private_file(&state_dir.join("sdk_token")) {
        Ok(token) => Ok(Some(token.trim().to_string()).filter(|value| !value.is_empty())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(credential_store_error("read SDK token", &err)),
    }
}

fn api_root(pairing: &MusePairing) -> String {
    let candidate = pairing.api_url_v2.trim();
    if candidate == "https://api.muse.ai" || candidate == "https://hatch-api.meta.ai" {
        candidate.to_string()
    } else {
        DEFAULT_API_BASE.to_string()
    }
}

async fn fetch_vms_with_refresh(
    http: &reqwest::Client,
    state_dir: &Path,
    sdk_token: Option<&str>,
    root_for: impl Fn(&MusePairing) -> String,
    rejected: &mut Option<CredentialKey>,
) -> Result<(MuseIdentity, MusePairing, Vec<MuseVmInfo>), BackendError> {
    let state_dir = state_dir.canonicalize().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            BackendError::Auth("Muse Gadget is not paired; pair with the Muse app first".into())
        } else {
            credential_store_error("open directory", &err)
        }
    })?;
    let (mut identity, mut pairing) = load_pairing_state(&state_dir)?;
    let mut root = root_for(&pairing);
    let (vms, status) = fetch_vms_once(http, &root, &pairing.access_token).await?;
    match status {
        200 => return Ok((identity, pairing, vms)),
        401 => {}
        _ => return Err(discovery_error(status)),
    }

    // Use the Linux SDK owner lock on a stable inode, separate from the rotated file.
    let _lock = lock_pairing(&state_dir).await?;
    let (stored_identity, stored_pairing) = load_pairing_state(&state_dir)?;
    let changed = stored_identity.mac != identity.mac
        || stored_pairing.node_id != pairing.node_id
        || stored_pairing.access_token != pairing.access_token
        || stored_pairing.refresh_token != pairing.refresh_token
        || root_for(&stored_pairing) != root;
    identity = stored_identity;
    pairing = stored_pairing;
    root = root_for(&pairing);
    if changed {
        let (vms, status) = fetch_vms_once(http, &root, &pairing.access_token).await?;
        match status {
            200 => return Ok((identity, pairing, vms)),
            401 => {}
            _ => return Err(discovery_error(status)),
        }
    }
    if pairing.refresh_token.trim().is_empty() {
        return Err(BackendError::Auth(
            "Muse device token expired and no refresh token is available; pair again".into(),
        ));
    }

    // The Linux SDK sends the node ID stored with these tokens, not a MAC-derived device ID.
    if !valid_paired_node_id(&pairing.node_id) {
        return Err(BackendError::Auth(
            "Muse pairing has no valid SDK node ID; pair again".into(),
        ));
    }

    // Check the local destination before asking the provider to rotate a usable token.
    let mut pending = PairingWrite::prepare(&state_dir)
        .map_err(|err| credential_store_error("prepare rotation", &err))?;
    info!("Muse device token rejected (401); refreshing via /device_token/refresh");
    // Cancellation while the request is in flight is ambiguous too.
    pending.preserve_pending = true;
    let (access, refresh) = match refresh_device_token(
        http,
        &root,
        &pairing.refresh_token,
        &pairing.node_id,
        sdk_token,
    )
    .await
    {
        Ok(tokens) => tokens,
        Err(RefreshFailure::Unauthorized) => {
            pending.preserve_pending = false;
            // Remember the dead pair so later wakes do not present it again (S8).
            *rejected = Some(CredentialKey::new(&pairing, root, sdk_token));
            return Err(BackendError::Auth(
                "Muse refresh token rejected (401); device must be paired again".into(),
            ));
        }
        Err(RefreshFailure::Rejected(status)) => {
            pending.preserve_pending = false;
            return Err(BackendError::Unavailable(format!(
                "Muse token refresh HTTP {status}"
            )));
        }
        Err(RefreshFailure::Ambiguous(reason)) => {
            warn!(
                reason,
                "Muse token rotation outcome is unknown; private recovery required"
            );
            return Err(BackendError::Unavailable(
                "Muse token refresh could not be confirmed; see the private bridge log".into(),
            ));
        }
    };
    pairing.access_token = access;
    pairing.refresh_token = refresh;
    pending
        .persist(&pairing)
        .map_err(|err| credential_store_error("persist rotation", &err))?;
    let (vms, status) = fetch_vms_once(http, &root, &pairing.access_token).await?;
    if status != 200 {
        return Err(discovery_error(status));
    }
    Ok((identity, pairing, vms))
}

fn discovery_error(status: u16) -> BackendError {
    if status == 401 {
        BackendError::Auth("Muse device token rejected after refresh".into())
    } else {
        BackendError::Unavailable(format!("Muse /fetch_vms returned HTTP {status}"))
    }
}

/// A Muse connect or admission failure. `stale_vm` is set only when Muse
/// refused the discovered VM or its credentials (HTTP 401, 403, 404), the
/// one case rediscovery can fix; gateway (5xx) and transport failures keep
/// the cached discovery.
pub(super) struct MuseFailure {
    pub(super) error: BackendError,
    pub(super) stale_vm: bool,
}

impl From<BackendError> for MuseFailure {
    fn from(error: BackendError) -> Self {
        Self {
            error,
            stale_vm: false,
        }
    }
}

fn refuses_vm(status: u16) -> bool {
    matches!(status, 401 | 403 | 404)
}

fn credential_store_error(operation: &'static str, err: &std::io::Error) -> BackendError {
    // The service log is private. Do not send filesystem details to the satellite.
    warn!(operation, kind = ?err.kind(), "Muse pairing store failure");
    BackendError::Unavailable(
        "Muse credential store unavailable; see the private bridge log".into(),
    )
}

async fn lock_pairing(state_dir: &Path) -> Result<std::fs::File, BackendError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(state_dir.join(".owner.lock"))
        .map_err(|err| credential_store_error("open rotation lock", &err))?;
    let metadata = lock
        .metadata()
        .map_err(|err| credential_store_error("inspect rotation lock", &err))?;
    require_private(&metadata, false)
        .map_err(|err| credential_store_error("inspect rotation lock", &err))?;

    // Nonblocking flock keeps waiters cancellable and covers other bridge processes and path aliases.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        // SAFETY: lock owns this descriptor for the entirety of the lock lifetime.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(lock);
        }
        let err = std::io::Error::last_os_error();
        match err.kind() {
            std::io::ErrorKind::Interrupted => continue,
            std::io::ErrorKind::WouldBlock if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            _ => return Err(credential_store_error("acquire rotation lock", &err)),
        }
    }
}

fn muse_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .retry(reqwest::retry::never())
        .build()
        .expect("construct Muse HTTP client")
}

async fn fetch_vms_once(
    http: &reqwest::Client,
    root: &str,
    access_token: &str,
) -> Result<(Vec<MuseVmInfo>, u16), BackendError> {
    let url = format!("{root}/fetch_vms");
    let resp = http
        .get(&url)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("X-API-Version", "1.0.0")
        .header(
            "User-Agent",
            format!("dotdot/{}", env!("CARGO_PKG_VERSION")),
        )
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| {
            BackendError::Unavailable(format!(
                "Muse /fetch_vms request failed: {}",
                e.without_url()
            ))
        })?;

    let status = resp.status().as_u16();
    if status != 200 {
        return Ok((Vec::new(), status));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| BackendError::Runtime(format!("invalid /fetch_vms JSON: {e}")))?;
    if let Some(title) = body.get("error_title").and_then(|v| v.as_str())
        && !title.is_empty()
    {
        return Err(BackendError::Unavailable(format!(
            "Muse /fetch_vms error: {title}"
        )));
    }
    let mut vms = Vec::new();
    if let Some(list) = body.get("vm_list").and_then(|v| v.as_array()) {
        for entry in list {
            let vm_id = entry
                .get("vm_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let vm_auth_token = entry
                .get("vm_auth_token")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if !vm_id.is_empty() && !vm_auth_token.is_empty() {
                vms.push(MuseVmInfo {
                    vm_id,
                    vm_name: entry
                        .get("vm_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    vm_auth_token,
                    is_default: entry
                        .get("default")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                });
            }
        }
    }
    Ok((vms, status))
}

enum RefreshFailure {
    Unauthorized,
    Rejected(reqwest::StatusCode),
    Ambiguous(&'static str),
}

async fn refresh_device_token(
    http: &reqwest::Client,
    root: &str,
    refresh_token: &str,
    device_id: &str,
    sdk_token: Option<&str>,
) -> Result<(String, String), RefreshFailure> {
    let raw_refresh = refresh_token
        .rsplit_once(':')
        .map(|(_, tail)| tail)
        .unwrap_or(refresh_token);
    let mut body = json!({ "device_id": device_id });
    if let Some(tok) = sdk_token {
        body["sdk_token"] = json!(tok);
    }
    let resp = http
        .post(format!("{root}/device_token/refresh"))
        .header(
            "Authorization",
            format!("Bearer hatch_refresh:{raw_refresh}"),
        )
        .header(
            "User-Agent",
            format!("dotdot/{}", env!("CARGO_PKG_VERSION")),
        )
        .json(&body)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| RefreshFailure::Ambiguous("Muse token refresh transport failed"))?;

    match resp.status() {
        reqwest::StatusCode::UNAUTHORIZED => return Err(RefreshFailure::Unauthorized),
        status if status.is_server_error() => {
            return Err(RefreshFailure::Ambiguous(
                "Muse token refresh returned a server error",
            ));
        }
        status if !status.is_success() => return Err(RefreshFailure::Rejected(status)),
        _ => {}
    }
    let raw: serde_json::Value = resp
        .json()
        .await
        .map_err(|_| RefreshFailure::Ambiguous("invalid token refresh response"))?;
    let payload = raw.get("payload").filter(|v| v.is_object()).unwrap_or(&raw);
    let access = payload
        .get("access_token")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let refresh = payload
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if access.is_empty() || refresh.is_empty() {
        return Err(RefreshFailure::Ambiguous(
            "token refresh response missing tokens",
        ));
    }
    Ok((access, refresh))
}

struct PairingWrite {
    directory: std::fs::File,
    pending: PathBuf,
    destination: PathBuf,
    file: std::fs::File,
    preserve_pending: bool,
}

impl PairingWrite {
    fn prepare(state_dir: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let directory = std::fs::File::open(state_dir)?;
        let pending = state_dir.join("pairing.pending");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&pending)?;
        let prepared = Self {
            directory,
            pending,
            destination: state_dir.join("pairing.json"),
            file,
            preserve_pending: false,
        };
        prepared.file.sync_all()?;
        prepared.directory.sync_all()?;
        Ok(prepared)
    }

    fn persist(mut self, pairing: &MusePairing) -> std::io::Result<()> {
        // A successful remote rotation may have invalidated the prior pair. Keep
        // the private marker on failure to stop another rotation on stale data.
        self.preserve_pending = true;
        serde_json::to_writer_pretty(&mut self.file, pairing)?;
        self.file.sync_all()?;
        std::fs::rename(&self.pending, &self.destination)?;
        self.directory.sync_all()
    }
}

impl Drop for PairingWrite {
    fn drop(&mut self) {
        if !self.preserve_pending {
            let _ = std::fs::remove_file(&self.pending);
        }
    }
}

fn select_vm<'a>(
    vms: &'a [MuseVmInfo],
    explicit_vm_id: &str,
    preferred_vm_id: &str,
) -> Result<&'a MuseVmInfo, BackendError> {
    if !explicit_vm_id.trim().is_empty() {
        return vms
            .iter()
            .find(|v| v.vm_id == explicit_vm_id.trim())
            .ok_or_else(|| {
                BackendError::Unavailable(format!(
                    "configured Muse vm_id `{explicit_vm_id}` not found among {} leased VMs",
                    vms.len()
                ))
            });
    }
    if !preferred_vm_id.trim().is_empty()
        && let Some(vm) = vms.iter().find(|v| v.vm_id == preferred_vm_id.trim())
    {
        return Ok(vm);
    }
    vms.iter()
        .find(|v| v.is_default)
        .or_else(|| vms.first())
        .ok_or_else(|| {
            BackendError::Unavailable("no leased Muse VMs returned by /fetch_vms".into())
        })
}

// ============================================================================
// PCM16LE 16 kHz <-> 24 kHz linear resampler
// ============================================================================

pub fn resample_pcm16_linear(pcm: &[u8], src_rate: u32, dst_rate: u32) -> Vec<u8> {
    if src_rate == dst_rate || pcm.len() < 2 {
        return pcm.to_vec();
    }
    let in_samples: Vec<i16> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| i16::from_le_bytes(c))
        .collect();
    if in_samples.is_empty() {
        return Vec::new();
    }
    let out_len = ((in_samples.len() as u64 * dst_rate as u64) / src_rate as u64).max(1) as usize;
    let ratio = src_rate as f64 / dst_rate as f64;
    let mut out = Vec::with_capacity(out_len * 2);
    let last = in_samples.len() - 1;
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = (pos.floor() as usize).min(last);
        let next = (idx + 1).min(last);
        let frac = pos - idx as f64;
        let s0 = in_samples[idx] as f64;
        let s1 = in_samples[next] as f64;
        let val = (s0 + (s1 - s0) * frac)
            .round()
            .clamp(i16::MIN as f64, i16::MAX as f64) as i16;
        out.extend_from_slice(&val.to_le_bytes());
    }
    out
}

fn iso8601_utc_ms(t: SystemTime) -> String {
    let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let ms = dur.subsec_millis();
    // Civil date from days since 1970-01-01 (Howard Hinnant algorithm).
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}.{ms:03}Z")
}

// ============================================================================
// Active Realtime Voice Call Session
// ============================================================================

struct SpeechSilence {
    timeout: Duration,
    last_speech: tokio::time::Instant,
    threshold: f64,
}

impl SpeechSilence {
    fn new(timeout: Duration, threshold: f64, now: tokio::time::Instant) -> Self {
        Self {
            timeout,
            threshold,
            last_speech: now,
        }
    }

    fn observe_pcm(&mut self, pcm: &[u8], now: tokio::time::Instant) {
        if self.is_speech(pcm) {
            self.note_speech(now);
        }
    }

    fn note_speech(&mut self, now: tokio::time::Instant) {
        self.last_speech = now;
    }

    fn is_speech(&self, pcm: &[u8]) -> bool {
        let rms = compute_pcm16_rms(pcm);
        rms > 0.0 && rms >= self.threshold
    }

    fn deadline(&self, queued_speech: usize) -> Option<tokio::time::Instant> {
        if self.timeout.is_zero() || queued_speech != 0 {
            return None;
        }
        self.last_speech.checked_add(self.timeout)
    }
}

struct ActiveCall {
    uplink_tx: mpsc::Sender<Vec<u8>>,
    stop_tx: oneshot::Sender<String>,
    task: JoinHandle<()>,
}

mod reply_pause;
mod warm;
use warm::{CallEndedGuard, WarmHandle, WarmTuning};

struct Inner {
    warm: Option<WarmHandle>,
    events: Option<mpsc::Sender<BackendEvent>>,
    active: Option<ActiveCall>,
}

type MuseWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A long-lived connection still needs periodic validation of its access token.
const DISCOVERY_MAX_AGE: Duration = Duration::from_secs(30 * 60);

fn ms(since: Instant) -> u64 {
    since.elapsed().as_millis() as u64
}

/// Where the backend reaches Muse. Only tests point these elsewhere: the SDK
/// sends the VM bearer token to its own ingress only.
struct MuseEndpoints {
    api_root: Option<String>,
    noise_url: String,
}

impl Default for MuseEndpoints {
    fn default() -> Self {
        Self {
            api_root: None,
            noise_url: format!("wss://{DEFAULT_NOISE_HOST}/v1/noise"),
        }
    }
}

/// The private credentials a discovery was made with. Any change (re-pair,
/// rotation, new SDK token) invalidates what was derived from them.
#[derive(Clone, PartialEq, Eq)]
struct CredentialKey {
    access_token: String,
    refresh_token: String,
    node_id: String,
    api_root: String,
    preferred_vm_id: String,
    sdk_token: Option<String>,
}

impl CredentialKey {
    fn new(pairing: &MusePairing, api_root: String, sdk_token: Option<&str>) -> Self {
        Self {
            access_token: pairing.access_token.clone(),
            refresh_token: pairing.refresh_token.clone(),
            node_id: pairing.node_id.clone(),
            api_root,
            preferred_vm_id: pairing.preferred_vm_id.clone(),
            sdk_token: sdk_token.map(str::to_owned),
        }
    }
}

struct Discovered {
    key: CredentialKey,
    vms: Vec<MuseVmInfo>,
    generation: u64,
    fetched_at: Instant,
}

#[derive(Default)]
struct DiscoveryCache {
    current: Option<Arc<Discovered>>,
    /// Credentials whose refresh token the provider already rejected (S8).
    dead_refresh: Option<CredentialKey>,
    generations: u64,
}

fn dead_refresh_error() -> BackendError {
    BackendError::Auth(
        "Muse refresh token was already rejected; device must be paired again".into(),
    )
}

struct MuseCore {
    config: AppConfig,
    dotenv_path: Option<PathBuf>,
    http: reqwest::Client,
    endpoints: MuseEndpoints,
    tuning: WarmTuning,
    discovery: Mutex<DiscoveryCache>,
}

impl MuseCore {
    fn root_for(&self, pairing: &MusePairing) -> String {
        self.endpoints
            .api_root
            .clone()
            .unwrap_or_else(|| api_root(pairing))
    }

    /// Local reads only: the store's canonical path and its current credentials.
    fn credential_key(&self) -> Result<(PathBuf, CredentialKey), BackendError> {
        let state_dir = self
            .config
            .resolve_muse_gadget_state_dir()
            .canonicalize()
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    BackendError::Auth(
                        "Muse Gadget is not paired; pair with the Muse app first".into(),
                    )
                } else {
                    credential_store_error("open directory", &err)
                }
            })?;
        let (_, pairing) = load_pairing_state(&state_dir)?;
        let sdk_token = load_sdk_token(&self.config, self.dotenv_path.as_deref(), &state_dir)?;
        let key = CredentialKey::new(&pairing, self.root_for(&pairing), sdk_token.as_deref());
        Ok((state_dir, key))
    }

    /// The VM list for the current credentials: cached while they are unchanged
    /// and younger than `max_age`, otherwise fetched (refreshing the token on 401).
    /// Returns whether it came from the cache.
    async fn discover(&self, max_age: Duration) -> Result<(Arc<Discovered>, bool), BackendError> {
        let mut cache = self.discovery.lock().await;
        let (state_dir, key) = self.credential_key()?;
        if let Some(dead) = &cache.dead_refresh {
            if *dead == key {
                return Err(dead_refresh_error());
            }
            info!("Muse credentials changed; forgetting the rejected refresh token");
            cache.dead_refresh = None;
        }
        if let Some(current) = cache
            .current
            .as_ref()
            .filter(|current| current.key == key && current.fetched_at.elapsed() < max_age)
        {
            return Ok((current.clone(), true));
        }
        cache.current = None;
        let started = Instant::now();
        let mut rejected = None;
        let result = fetch_vms_with_refresh(
            &self.http,
            &state_dir,
            key.sdk_token.as_deref(),
            |pairing| self.root_for(pairing),
            &mut rejected,
        )
        .await;
        if rejected.is_some() {
            cache.dead_refresh = rejected;
        }
        let (_, pairing, vms) = result?;
        cache.generations += 1;
        let discovered = Arc::new(Discovered {
            key: CredentialKey::new(&pairing, self.root_for(&pairing), key.sdk_token.as_deref()),
            vms,
            generation: cache.generations,
            fetched_at: Instant::now(),
        });
        info!(
            discovery_ms = ms(started),
            vms = discovered.vms.len(),
            "Muse VM list discovered"
        );
        cache.current = Some(discovered.clone());
        Ok((discovered, false))
    }

    async fn invalidate(&self, generation: u64) {
        let mut cache = self.discovery.lock().await;
        if cache
            .current
            .as_ref()
            .is_some_and(|current| current.generation == generation)
        {
            cache.current = None;
        }
    }

    /// Whether a spare built from `generation` still matches the stored credentials.
    async fn spare_is_current(&self, generation: u64) -> Result<bool, BackendError> {
        let cache = self.discovery.lock().await;
        let (_, key) = self.credential_key()?;
        if cache.dead_refresh.as_ref() == Some(&key) {
            return Err(dead_refresh_error());
        }
        Ok(cache.current.as_ref().is_some_and(|current| {
            current.generation == generation
                && current.key == key
                && current.fetched_at.elapsed() < self.tuning.discovery_max_age
        }))
    }

    /// Secure WebSocket plus Noise XX handshake to the selected VM.
    async fn connect(
        &self,
        discovered: &Discovered,
    ) -> Result<(MuseWs, NoiseSession), MuseFailure> {
        let cfg = &self.config.backends.muse_gadget_call;
        let vm = select_vm(&discovered.vms, &cfg.vm_id, &discovered.key.preferred_vm_id)?;
        let app_id = if cfg.app_id.trim().is_empty() {
            "hatch-web"
        } else {
            cfg.app_id.as_str()
        };
        info!(
            vm_id = %vm.vm_id,
            vm_name = %vm.vm_name,
            noise_host = DEFAULT_NOISE_HOST,
            "Connecting to Muse Gadget realtime voice API over Noise XX"
        );
        tokio::time::timeout(
            Duration::from_secs(20),
            establish_noise_session(
                &self.endpoints.noise_url,
                &vm.vm_id,
                &vm.vm_auth_token,
                app_id,
            ),
        )
        .await
        .map_err(|_| BackendError::Unavailable("Muse handshake timed out".into()))?
        .map_err(|e| {
            use tokio_tungstenite::tungstenite::Error;
            MuseFailure {
                stale_vm: matches!(
                    e.downcast_ref::<Error>(),
                    Some(Error::Http(response)) if refuses_vm(response.status().as_u16())
                ),
                error: BackendError::Unavailable(e.to_string()),
            }
        })
    }
}

/// Per-segment latency of one call start, logged so a live run can attribute it.
struct ConnectTiming {
    path: &'static str,
    cached_discovery: bool,
    discovery_ms: u64,
    handshake_ms: u64,
    probe_ms: u64,
    admission_ms: u64,
    warm_age_ms: Option<u64>,
}

pub struct MuseGadgetBackend {
    core: Arc<MuseCore>,
    inner: Arc<Mutex<Inner>>,
    call_active_flag: Arc<AtomicBool>,
    muted_flag: Arc<AtomicBool>,
    standby: watch::Sender<bool>,
}

impl MuseGadgetBackend {
    pub fn new(config: AppConfig, dotenv_path: Option<PathBuf>) -> Self {
        Self::with_endpoints(
            config,
            dotenv_path,
            MuseEndpoints::default(),
            WarmTuning::default(),
        )
    }

    fn with_endpoints(
        config: AppConfig,
        dotenv_path: Option<PathBuf>,
        endpoints: MuseEndpoints,
        tuning: WarmTuning,
    ) -> Self {
        Self {
            core: Arc::new(MuseCore {
                config,
                dotenv_path,
                http: muse_http_client(),
                endpoints,
                tuning,
                discovery: Mutex::new(DiscoveryCache::default()),
            }),
            inner: Arc::new(Mutex::new(Inner {
                events: None,
                active: None,
                warm: None,
            })),
            call_active_flag: Arc::new(AtomicBool::new(false)),
            muted_flag: Arc::new(AtomicBool::new(false)),
            standby: watch::channel(false).0,
        }
    }
}

struct Admitted {
    generation: u64,
    ws: MuseWs,
    noise: NoiseSession,
    voice_stream_id: i64,
    call_id: String,
    started_at: SystemTime,
    ndjson_buf: Vec<u8>,
    thread_id: Option<String>,
    /// From the admission request to Muse's HTTP 200 on the voice stream.
    /// The rest of the admission is Muse preparing the voice session.
    http_ms: Option<u64>,
}

async fn establish_noise_session(
    noise_url: &str,
    vm_id: &str,
    vm_auth_token: &str,
    app_id: &str,
) -> Result<(MuseWs, NoiseSession)> {
    // The SDK allows only its own ingress to receive the VM bearer token;
    // `MuseEndpoints` changes it in tests only.
    let mut url = Url::parse(noise_url)?;
    url.query_pairs_mut()
        .append_pair("vm_id", vm_id)
        .append_pair("app_id", app_id);

    let mut req = url.as_str().into_client_request()?;
    req.headers_mut().insert(
        http::header::AUTHORIZATION,
        format!("Bearer {vm_auth_token}").parse()?,
    );
    req.headers_mut().insert(
        http::header::USER_AGENT,
        format!("dotdot/{}", env!("CARGO_PKG_VERSION")).parse()?,
    );

    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(20), connect_async(req))
        .await
        .map_err(|_| anyhow::anyhow!("timed out connecting to Muse Noise ingress"))??;

    let params: snow::params::NoiseParams = NOISE_PARAMS.parse()?;
    let builder = snow::Builder::new(params);
    let keypair = builder.generate_keypair()?;
    let mut hs = builder
        .local_private_key(&keypair.private)
        .build_initiator()?;

    let mut buf = vec![0u8; MAX_NOISE_MSG];
    let n1 = hs.write_message(&[], &mut buf)?;
    ws.send(Message::Binary(buf[..n1].to_vec().into())).await?;

    let msg2 = loop {
        match tokio::time::timeout(Duration::from_secs(20), ws.next()).await {
            Ok(Some(Ok(Message::Binary(b)))) => break b,
            Ok(Some(Ok(Message::Ping(p)))) => {
                let _ = ws.send(Message::Pong(p)).await;
            }
            Ok(Some(Ok(Message::Text(_)))) => {
                bail!("Noise handshake received unexpected text frame")
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
                bail!("WebSocket closed during Noise handshake")
            }
            Ok(Some(Err(e))) => return Err(e.into()),
            Ok(Some(Ok(_))) => {}
            Err(_) => bail!("timed out waiting for Noise message 2"),
        }
    };
    let mut payload_buf = vec![0u8; MAX_NOISE_MSG];
    let _ = hs.read_message(&msg2, &mut payload_buf)?;

    let n3 = hs.write_message(&[], &mut buf)?;
    ws.send(Message::Binary(buf[..n3].to_vec().into())).await?;

    let transport = hs.into_transport_mode()?;
    Ok((
        ws,
        NoiseSession {
            transport,
            decoder: NoiseFrameDecoder::new(),
            next_stream_id: 1,
        },
    ))
}

async fn send_live_message(
    ws: &mut (impl SinkExt<Message> + Unpin),
    message: Message,
) -> Result<()> {
    match tokio::time::timeout(Duration::from_secs(2), ws.send(message)).await {
        Ok(Ok(())) => Ok(()),
        _ => bail!("Muse transport write failed or timed out"),
    }
}

fn extract_audio_pcm24k(event: &serde_json::Value) -> Option<Vec<u8>> {
    let kind = event.get("type")?.as_str()?;
    let b64 = match kind {
        "continuous_audio_video.delta" => {
            let audio = event.get("audio_delta")?;
            if let Some(format) = audio.get("format").filter(|value| !value.is_null())
                && (!matches!(
                    format.get("type").and_then(|kind| kind.as_str()),
                    None | Some("" | "audio/pcm")
                ) || format.get("rate").and_then(|rate| rate.as_u64())
                    != Some(u64::from(MUSE_SAMPLE_RATE)))
            {
                return None;
            }
            if audio
                .get("num_channels")
                .is_some_and(|count| count.as_u64() != Some(1))
            {
                return None;
            }
            audio.get("audio_frames")?.as_str()?
        }
        "response.output_audio.delta" | "response.audio.delta" => event.get("delta")?.as_str()?,
        _ => return None,
    };
    base64::engine::general_purpose::STANDARD
        .decode(b64)
        .ok()
        .filter(|pcm| pcm.len().is_multiple_of(2))
}

/// Margin on top of the queued audio's own playing time when Muse hangs up.
const REMOTE_END_DRAIN_MARGIN: Duration = Duration::from_millis(250);
/// Longest a remote hang-up may hold the call open for reply audio.
const REMOTE_END_DRAIN_CEILING: Duration = Duration::from_secs(6);

/// Pace out reply audio still queued when Muse ends the call. Uplink is read
/// only to keep a Show's reply pause judging quiet; nothing new reaches Muse.
/// Returns the reason if a local stop arrives first, which cuts the drain short.
#[allow(clippy::too_many_arguments)]
async fn drain_reply(
    queue: &mut std::collections::VecDeque<(Vec<u8>, bool)>,
    events_tx: Option<&mpsc::Sender<BackendEvent>>,
    stop_rx: &mut oneshot::Receiver<String>,
    speaking: &mut bool,
    mut pause: Option<&mut reply_pause::ReplyPause>,
    queue_full: bool,
    uplink_rx: &mut mpsc::Receiver<Vec<u8>>,
    muted: &AtomicBool,
) -> Option<String> {
    // A held answer may wait up to the hold cap before it plays.
    let hold = if pause.is_some() {
        reply_pause::HOLD_CAP
    } else {
        Duration::ZERO
    };
    let budget = (Duration::from_millis(20) * queue.len() as u32 + REMOTE_END_DRAIN_MARGIN + hold)
        .min(REMOTE_END_DRAIN_CEILING);
    let mut ticker = tokio::time::interval(Duration::from_millis(20));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let play = async {
        while !queue.is_empty() {
            tokio::select! {
                _ = ticker.tick() => {}
                Some(pcm16) = uplink_rx.recv(), if pause.is_some() => {
                    let Some(p) = pause.as_mut() else { continue };
                    let now = Instant::now();
                    if !muted.load(Ordering::Acquire) && p.observe(&pcm16, now) {
                        // Same as a live call: loud uplink mid-answer holds it.
                        if p.user_resumed(now) {
                            info!(
                                reason = reply_pause::HoldReason::UserResumed.as_str(),
                                queued_frames = queue.len(),
                                "Reply held"
                            );
                        }
                        if *speaking {
                            *speaking = false;
                            if let Some(tx) = events_tx {
                                let _ = tx
                                    .send(BackendEvent::State {
                                        state: SessionState::Listening,
                                        reason: Some("user_resumed".into()),
                                    })
                                    .await;
                            }
                        }
                    }
                    continue;
                }
            }
            if let Some(p) = pause.as_mut()
                && queue.iter().any(|(_, speech)| *speech)
            {
                match p.gate(Instant::now(), queue_full) {
                    reply_pause::Gate::Play => {}
                    reply_pause::Gate::Wait | reply_pause::Gate::HoldStarted => {
                        p.waits += 1;
                        continue;
                    }
                    reply_pause::Gate::Released {
                        reason,
                        held,
                        after_resume,
                    } => {
                        info!(
                            reason,
                            held_ms = held.as_millis() as u64,
                            queued_frames = queue.len(),
                            after_resume,
                            "Held reply released"
                        );
                        if after_resume && let Some(tx) = events_tx {
                            let _ = tx.send(BackendEvent::ReplyResumed).await;
                        }
                    }
                }
            }
            let Some((frame, speech)) = queue.pop_front() else {
                break;
            };
            let Some(tx) = events_tx else { continue };
            if speech && !*speaking {
                *speaking = true;
                let _ = tx
                    .send(BackendEvent::State {
                        state: SessionState::Speaking,
                        reason: None,
                    })
                    .await;
            }
            let _ = tx.send(BackendEvent::DownlinkPcm24k(frame)).await;
        }
    };
    let stopped = tokio::select! {
        stop = &mut *stop_rx => Some(stop.unwrap_or_else(|_| "channel_closed".to_string())),
        done = tokio::time::timeout(budget, play) => {
            if done.is_err() {
                warn!(budget_ms = budget.as_millis() as u64, "Reply drain hit its limit; dropping the rest");
            }
            None
        }
    };
    queue.clear();
    if *speaking {
        *speaking = false;
        if let Some(tx) = events_tx {
            let _ = tx.try_send(BackendEvent::State {
                state: SessionState::Listening,
                reason: None,
            });
        }
    }
    stopped
}

fn is_remote_stop(event: &serde_json::Value) -> bool {
    if event.get("type").and_then(|v| v.as_str()) != Some("conversation.item.added") {
        return false;
    }
    let Some(item) = event.get("item").and_then(|v| v.as_object()) else {
        return false;
    };
    item.get("type").and_then(|v| v.as_str()) == Some("session_control")
        && item
            .get("name")
            .and_then(|v| v.as_str())
            .is_some_and(|n| n.trim().eq_ignore_ascii_case("stop"))
}

fn admitted_voice_thread(
    event: &serde_json::Value,
    call_id: &str,
    requested: &str,
) -> Result<Option<String>, BackendError> {
    let thread = event
        .get("thread_id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty());
    if !requested.is_empty() {
        match thread {
            None => {
                return Err(BackendError::Unavailable(
                    "Muse did not return a thread ID for the requested voice thread".into(),
                ));
            }
            Some(thread) if thread != requested => {
                return Err(BackendError::Unavailable(
                    "Muse returned a different voice thread ID".into(),
                ));
            }
            Some(_) => {}
        }
        let same_call = event.get("call_id").and_then(|value| value.as_str()) == Some(call_id);
        let has_session = event
            .get("session_id")
            .and_then(|value| value.as_str())
            .is_some_and(|value| !value.trim().is_empty());
        if !same_call || !has_session {
            return Err(BackendError::Unavailable(
                "Muse returned a voice thread without matching call and session identity".into(),
            ));
        }
    }
    Ok(thread.map(str::to_owned))
}

/// Opens `/voice/realtime` on a handshaken transport and waits for readiness.
/// A failed admission may already have reached Muse. Only the preceding
/// socket probe can safely trigger a cold retry.
async fn admit_voice_call(
    mut ws: MuseWs,
    mut noise: NoiseSession,
    node_id: &str,
    requested_thread: &str,
    generation: u64,
    ready: Duration,
) -> Result<Admitted, MuseFailure> {
    let call_id = Uuid::new_v4().to_string();
    let started_at = SystemTime::now();
    let requested = Instant::now();
    let mut http_ms = None;
    let mut http_status: Option<i32> = None;
    let result = tokio::time::timeout(ready, async {
        let unavailable = |e: &dyn std::fmt::Display| BackendError::Unavailable(e.to_string());
        let path = format!("/voice/realtime?call_id={call_id}");
        let (voice_stream_id, open_frames) = noise
            .start_stream_request(
                "POST",
                &path,
                vec![Header {
                    key: "Content-Type".to_string(),
                    value: "application/x-ndjson; charset=utf-8".to_string(),
                }],
            )
            .map_err(|e| BackendError::Runtime(e.to_string()))?;
        for f in open_frames {
            send_live_message(&mut ws, Message::Binary(f.into()))
                .await
                .map_err(|e| unavailable(&e))?;
        }

        // Send admission + end_call_stop capability offer.
        let mut start_evt = json!({
            "type": "hatch.voice.call.start",
            "call_id": call_id,
            "device_id": node_id,
            "call_media_type": "audio",
            "proactive_greeting_enabled": false,
            "screen": false,
        });
        if !requested_thread.is_empty() {
            start_evt["thread_id"] = json!(requested_thread);
        }
        let offer_evt = json!({
            "type": "hatch.voice.capability.offer",
            "end_call_stop": 1
        });
        let mut init_ndjson = serde_json::to_vec(&start_evt).unwrap_or_default();
        init_ndjson.push(b'\n');
        init_ndjson.extend_from_slice(&serde_json::to_vec(&offer_evt).unwrap_or_default());
        init_ndjson.push(b'\n');
        for f in noise
            .encrypt_body_chunk(voice_stream_id, init_ndjson, false)
            .map_err(|e| BackendError::Runtime(e.to_string()))?
        {
            send_live_message(&mut ws, Message::Binary(f.into()))
                .await
                .map_err(|e| unavailable(&e))?;
        }

        // Wait for HTTP 200 response + hatch.voice.session readiness.
        let mut ndjson_buf = Vec::<u8>::new();
        loop {
            let next_msg = ws.next().await;
            match next_msg {
                Some(Ok(Message::Binary(bytes))) => {
                    let frame = noise
                        .decrypt_frame(&bytes)
                        .map_err(|e| BackendError::Runtime(e.to_string()))?;
                    let Some(frame) = frame else { continue };
                    if frame.stream_id != voice_stream_id {
                        continue;
                    }
                    match frame.payload {
                        ServiceFramePayload::Response(resp) => {
                            http_status = Some(resp.status);
                            http_ms = Some(ms(requested));
                            if resp.status != 200 {
                                return Err(BackendError::Unavailable(format!(
                                    "Muse /voice/realtime rejected call with HTTP {}",
                                    resp.status
                                )));
                            }
                            ndjson_buf.extend_from_slice(&resp.body);
                        }
                        ServiceFramePayload::BodyChunk(chunk) => {
                            ndjson_buf.extend_from_slice(&chunk.data);
                            if chunk.end_body {
                                return Err(BackendError::Unavailable(
                                    "Muse /voice/realtime stream closed before readiness".into(),
                                ));
                            }
                        }
                        ServiceFramePayload::Reset(reset) => {
                            return Err(BackendError::Unavailable(format!(
                                "Muse /voice/realtime stream reset (code={}): {}",
                                reset.code, reset.reason
                            )));
                        }
                        ServiceFramePayload::Request(_) => {}
                    }

                    while let Some(nl) = ndjson_buf.iter().position(|&b| b == b'\n') {
                        let line: Vec<u8> = ndjson_buf.drain(..=nl).collect();
                        let trimmed = std::str::from_utf8(&line).unwrap_or_default().trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(evt) = serde_json::from_str::<serde_json::Value>(trimmed) {
                            let kind = evt.get("type").and_then(|v| v.as_str()).unwrap_or("");
                            if kind == "hatch.voice.session" {
                                if http_status != Some(200) {
                                    return Err(BackendError::Unavailable(
                                        "Muse voice readiness preceded HTTP admission".into(),
                                    ));
                                }
                                let thread_id =
                                    admitted_voice_thread(&evt, &call_id, requested_thread)?;
                                return Ok((voice_stream_id, ndjson_buf, thread_id));
                            } else if kind == "error" {
                                let msg = evt
                                    .pointer("/error/message")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("voice session error");
                                return Err(BackendError::Unavailable(format!(
                                    "Muse voice error before readiness: {msg}"
                                )));
                            }
                        }
                    }
                }
                Some(Ok(Message::Ping(p))) => {
                    let _ = send_live_message(&mut ws, Message::Pong(p)).await;
                }
                Some(Ok(Message::Close(_))) | None => {
                    return Err(BackendError::Unavailable(format!(
                        "Muse Noise connection closed before readiness (status={http_status:?})"
                    )));
                }
                Some(Err(e)) => {
                    return Err(BackendError::Unavailable(format!(
                        "Muse Noise transport error: {e}"
                    )));
                }
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| {
        BackendError::Unavailable("timed out waiting for Muse /voice/realtime readiness".into())
    })?;
    let (voice_stream_id, ndjson_buf, thread_id) = result.map_err(|error| MuseFailure {
        error,
        stale_vm: http_status.is_some_and(|status| u16::try_from(status).is_ok_and(refuses_vm)),
    })?;
    Ok(Admitted {
        ws,
        noise,
        voice_stream_id,
        call_id,
        started_at,
        ndjson_buf,
        thread_id,
        generation,
        http_ms,
    })
}

impl VoiceBackend for MuseGadgetBackend {
    fn name(&self) -> &'static str {
        "muse-gadget-call"
    }

    fn start(&self, events: mpsc::Sender<BackendEvent>) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            let state_dir = self.core.config.resolve_muse_gadget_state_dir();
            match load_pairing_state(&state_dir) {
                Ok(_) => info!("Muse Gadget API backend ready"),
                Err(err) => {
                    warn!(%err, "Muse Gadget credentials not paired yet; bridge will report auth_required on trigger");
                }
            }
            let mut inner = self.inner.lock().await;
            inner.events = Some(events);
            if self.core.config.backends.muse_gadget_call.warm_transport {
                inner.warm.get_or_insert_with(|| {
                    WarmHandle::start(self.core.clone(), self.standby.subscribe())
                });
            }
            Ok(())
        })
    }

    fn start_call(&self) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move { self.start_scoped_call(false).await.map(|_| ()) })
    }

    fn start_scoped_call(
        &self,
        reply_pause: bool,
    ) -> BoxFuture<'_, Result<Option<String>, BackendError>> {
        Box::pin(async move {
            if self.call_active_flag.load(Ordering::Acquire) {
                return Err(BackendError::Unavailable("Muse call already active".into()));
            }
            let previous = self.inner.lock().await.active.take();
            if let Some(previous) = previous {
                let _ = previous.task.await;
            }

            let cfg = &self.core.config.backends.muse_gadget_call;
            let requested_thread = cfg.thread_id.trim();
            let call_start = Instant::now();
            let guard = CallEndedGuard::new(self.inner.lock().await.warm.as_ref());
            let (call, timing) = self.core.open_call(&guard, requested_thread).await?;
            let Admitted {
                mut ws,
                mut noise,
                voice_stream_id,
                call_id,
                started_at,
                mut ndjson_buf,
                thread_id: admitted_thread_id,
                generation,
                http_ms,
            } = call;
            // A pinned thread requires the server to echo this exact call ID
            // and a nonempty session ID in admitted_voice_thread.
            let verified_id = (!requested_thread.is_empty()).then(|| call_id.clone());
            let core = self.core.clone();
            info!(
                reply_pause,
                backend_start_ms = ms(call_start),
                path = timing.path,
                cached_discovery = timing.cached_discovery,
                discovery_ms = timing.discovery_ms,
                handshake_ms = timing.handshake_ms,
                probe_ms = timing.probe_ms,
                admission_ms = timing.admission_ms,
                admission_http_ms = http_ms,
                warm_age_ms = timing.warm_age_ms,
                verified_requested_thread = !requested_thread.is_empty(),
                "Muse Gadget realtime voice call is live"
            );

            let events_tx = {
                let inner = self.inner.lock().await;
                inner.events.clone()
            };
            let (uplink_tx, mut uplink_rx) = mpsc::channel::<Vec<u8>>(MUSE_UPLINK_QUEUE_FRAMES);
            let (stop_tx, mut stop_rx) = oneshot::channel();
            let call_active_flag = Arc::clone(&self.call_active_flag);
            let muted_flag = Arc::clone(&self.muted_flag);

            let rms_thresh = cfg.speaking_rms_threshold;
            let hold = Duration::from_millis(cfg.speaking_hold_ms);
            let half_duplex = cfg.half_duplex;
            let silence_timeout = Duration::from_secs(cfg.silence_timeout_sec);

            call_active_flag.store(true, Ordering::Release);
            if let Some(tx) = &events_tx {
                let _ = tx
                    .send(BackendEvent::State {
                        state: SessionState::Listening,
                        reason: None,
                    })
                    .await;
            }

            let task = tokio::spawn(async move {
                let _guard = guard;
                let mut uplink_16k_buf = Vec::<u8>::with_capacity(UPLINK_16K_FRAME_SAMPLES * 4);
                let mut downlink_24k_buf = Vec::<u8>::with_capacity(DOWNLINK_24K_CHUNK_BYTES * 8);
                let mut downlink_queue =
                    std::collections::VecDeque::<(Vec<u8>, bool)>::with_capacity(256);
                let mut queued_speech = 0;
                let mut pause = reply_pause.then(|| reply_pause::ReplyPause::new(Instant::now()));
                let mut silence =
                    SpeechSilence::new(silence_timeout, rms_thresh, tokio::time::Instant::now());
                // 5 seconds @ 20 ms. A Show reply pause holds a whole answer that
                // streams faster than real time (at most `reply_pause::HOLD_CAP`),
                // so it gets 30 seconds rather than losing the answer's start.
                let max_downlink_queue_frames: usize = if pause.is_some() { 1500 } else { 250 };
                let mut speaking = false;
                let mut last_loud: Option<Instant> = None;
                let mut input_held = false;
                let mut hold_transitions = 0_u64;
                let mut hold_drops = 0_u64;
                let mut forwarded_frames = 0_u64;
                let mut forwarded_voice_frames = 0_u64;
                let mut speech_starts = 0_u64;
                let mut cleared_reply_frames = 0_usize;
                let mut end_reason = "remote_end".to_string();
                let mut remote_closed = false;

                let mut ping_ticker = tokio::time::interval(Duration::from_secs(20));
                ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                ping_ticker.tick().await;

                let mut playout_ticker = tokio::time::interval(Duration::from_millis(20));
                playout_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                playout_ticker.tick().await;

                loop {
                    let deadline = silence.deadline(queued_speech);
                    tokio::select! {
                        stop = &mut stop_rx => {
                            end_reason = stop.unwrap_or_else(|_| "channel_closed".to_string());
                            break;
                        }
                        _ = async {
                            match deadline {
                                Some(at) => tokio::time::sleep_until(at).await,
                                None => std::future::pending().await,
                            }
                        } => {
                            end_reason = "mutual_silence_timeout".to_string();
                            break;
                        }
                        _ = ping_ticker.tick() => {
                            if send_live_message(&mut ws, Message::Ping(Vec::new().into())).await.is_err() {
                                end_reason = "transport_closed".into();
                                break;
                            }
                        }
                        _ = playout_ticker.tick() => {
                            let now = Instant::now();
                            if let Some(p) = pause.as_mut()
                                && queued_speech == 0
                                && let Some((reason, held)) = p.expire_empty(now)
                            {
                                info!(
                                    reason = reason.as_str(),
                                    held_ms = held.as_millis() as u64,
                                    "Reply hold ended with nothing queued"
                                );
                            }
                            if let Some(p) = pause.as_mut()
                                && queued_speech > 0
                            {
                                let full = downlink_queue.len() >= max_downlink_queue_frames;
                                match p.gate(now, full) {
                                    reply_pause::Gate::Play => {}
                                    reply_pause::Gate::Wait => {
                                        p.waits += 1;
                                        continue;
                                    }
                                    reply_pause::Gate::HoldStarted => {
                                        p.waits += 1;
                                        info!(
                                            reason = reply_pause::HoldReason::AwaitingQuiet.as_str(),
                                            queued_frames = downlink_queue.len(),
                                            "Reply held"
                                        );
                                        continue;
                                    }
                                    reply_pause::Gate::Released { reason, held, after_resume } => {
                                        info!(
                                            reason,
                                            held_ms = held.as_millis() as u64,
                                            queued_frames = downlink_queue.len(),
                                            after_resume,
                                            "Held reply released"
                                        );
                                        // The Show may have fenced its own playback when its
                                        // uplink opened. A new reply number lets it accept the
                                        // rest of this answer.
                                        if after_resume && let Some(tx) = &events_tx {
                                            let _ = tx.send(BackendEvent::ReplyResumed).await;
                                        }
                                    }
                                }
                            }
                            if let Some((frame, speech)) = downlink_queue.pop_front() {
                                if speech {
                                    queued_speech -= 1;
                                    silence.note_speech(tokio::time::Instant::now());
                                    last_loud = Some(now);
                                    if !speaking {
                                        speaking = true;
                                        if let Some(tx) = &events_tx {
                                            let _ = tx.send(BackendEvent::State {
                                                state: SessionState::Speaking,
                                                reason: None,
                                            }).await;
                                        }
                                    }
                                } else if speaking
                                    && last_loud
                                        .map(|t| now.duration_since(t) >= hold)
                                        .unwrap_or(true)
                                {
                                    speaking = false;
                                    if let Some(p) = pause.as_mut() {
                                        p.reply_finished();
                                    }
                                    if let Some(tx) = &events_tx {
                                        let _ = tx.send(BackendEvent::State {
                                            state: SessionState::Listening,
                                            reason: None,
                                        }).await;
                                    }
                                }
                                if let Some(tx) = &events_tx {
                                    let _ = tx.send(BackendEvent::DownlinkPcm24k(frame)).await;
                                }
                            } else if speaking
                                && last_loud
                                    .map(|t| now.duration_since(t) >= hold)
                                    .unwrap_or(true)
                            {
                                speaking = false;
                                if let Some(p) = pause.as_mut() {
                                    p.reply_finished();
                                }
                                if let Some(tx) = &events_tx {
                                    let _ = tx.send(BackendEvent::State {
                                        state: SessionState::Listening,
                                        reason: None,
                                    }).await;
                                }
                            }
                        }
                        pcm = uplink_rx.recv() => {
                            match pcm {
                                Some(pcm16) => {
                                    if muted_flag.load(Ordering::Acquire) {
                                        continue;
                                    }
                                    if let Some(p) = pause.as_mut()
                                        && p.observe(&pcm16, Instant::now())
                                        && (speaking || queued_speech > 0) {
                                        // The uplink turned loud mid-answer with no interrupt.
                                        // Hold what is queued: Muse's own speech start discards
                                        // it, otherwise it plays on quiet or at the cap.
                                        if p.user_resumed(Instant::now()) {
                                            info!(
                                                reason = reply_pause::HoldReason::UserResumed.as_str(),
                                                queued_frames = downlink_queue.len(),
                                                "Reply held"
                                            );
                                        }
                                        if speaking {
                                            speaking = false;
                                            if let Some(tx) = &events_tx {
                                                let _ = tx.send(BackendEvent::State {
                                                    state: SessionState::Listening,
                                                    reason: Some("user_resumed".into()),
                                                }).await;
                                            }
                                        }
                                    }
                                    if input_held {
                                        hold_drops += 1;
                                        continue;
                                    }
                                    if half_duplex && speaking {
                                        continue;
                                    }
                                    silence.observe_pcm(&pcm16, tokio::time::Instant::now());
                                    uplink_16k_buf.extend_from_slice(&pcm16);
                                    let needed = UPLINK_16K_FRAME_SAMPLES * 2;
                                    while uplink_16k_buf.len() >= needed {
                                        let chunk16: Vec<u8> = uplink_16k_buf.drain(..needed).collect();
                                        let has_voice = silence.is_speech(&chunk16);
                                        let pcm24 = resample_pcm16_linear(&chunk16, ECHO_SAMPLE_RATE, MUSE_SAMPLE_RATE);
                                        let b64 = base64::engine::general_purpose::STANDARD.encode(&pcm24);
                                        let ts_ms = SystemTime::now()
                                            .duration_since(UNIX_EPOCH)
                                            .map(|d| d.as_millis() as u64)
                                            .unwrap_or(0);
                                        let evt = json!({
                                            "type": "input_audio_buffer.append",
                                            "audio": b64,
                                            "send_timestamp_ms": ts_ms,
                                        });
                                        let mut line = serde_json::to_vec(&evt).unwrap_or_default();
                                        line.push(b'\n');
                                        match noise.encrypt_body_chunk(voice_stream_id, line, false) {
                                            Ok(frames) => {
                                                let mut ok = true;
                                                for f in frames {
                                                    if send_live_message(&mut ws, Message::Binary(f.into())).await.is_err() {
                                                        ok = false;
                                                        break;
                                                    }
                                                }
                                                if !ok {
                                                    end_reason = "transport_send_failed".to_string();
                                                    break;
                                                }
                                                forwarded_frames += 1;
                                                forwarded_voice_frames += u64::from(has_voice);
                                            }
                                            Err(err) => {
                                                warn!(%err, "Noise encrypt uplink failed");
                                                end_reason = "encrypt_failed".to_string();
                                                break;
                                            }
                                        }
                                    }
                                }
                                None => {
                                    end_reason = "channel_closed".to_string();
                                    break;
                                }
                            }
                        }
                        incoming = ws.next() => {
                            match incoming {
                                Some(Ok(Message::Binary(bytes))) => {
                                    let frame = match noise.decrypt_frame(&bytes) {
                                        Ok(Some(f)) => f,
                                        Ok(None) => continue,
                                        Err(err) => {
                                            warn!(%err, "Noise decrypt failed");
                                            end_reason = "decrypt_failed".to_string();
                                            break;
                                        }
                                    };
                                    if frame.stream_id != voice_stream_id {
                                        continue;
                                    }
                                    match frame.payload {
                                        ServiceFramePayload::BodyChunk(chunk) => {
                                            ndjson_buf.extend_from_slice(&chunk.data);
                                            let mut stop_now = chunk.end_body;
                                            while let Some(nl) = ndjson_buf.iter().position(|&b| b == b'\n') {
                                                let line: Vec<u8> = ndjson_buf.drain(..=nl).collect();
                                                let trimmed = std::str::from_utf8(&line).unwrap_or_default().trim();
                                                if trimmed.is_empty() {
                                                    continue;
                                                }
                                                let Ok(evt) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                                                    continue;
                                                };
                                                let kind = evt.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                                if kind == "hatch.voice.switch_input_hold"
                                                    && let Some(h) = evt.get("held").and_then(|v| v.as_bool())
                                                {
                                                    if input_held != h {
                                                        input_held = h;
                                                        hold_transitions += 1;
                                                        if let Some(tx) = &events_tx {
                                                            let _ = tx.try_send(BackendEvent::InputHold(h));
                                                        }
                                                    }
                                                } else if kind == "input_audio_buffer.speech_started" {
                                                    speech_starts += 1;
                                                    let held = pause
                                                        .as_mut()
                                                        .and_then(|p| p.speech_started(Instant::now()));
                                                    if held.is_some() || !downlink_queue.is_empty() {
                                                        info!(
                                                            reason = "provider_speech_start",
                                                            held_ms = held.map(|d| d.as_millis() as u64),
                                                            discarded_frames = downlink_queue.len(),
                                                            "Reply discarded"
                                                        );
                                                    }
                                                    cleared_reply_frames += downlink_queue.len();
                                                    // Clear only the Muse backend's unsent reply audio.
                                                    downlink_queue.clear();
                                                    queued_speech = 0;
                                                    downlink_24k_buf.clear();
                                                    if pause.is_some() && let Some(tx) = &events_tx {
                                                        let _ = tx.send(BackendEvent::SpeechStarted).await;
                                                    }
                                                    if speaking {
                                                        speaking = false;
                                                        if let Some(tx) = &events_tx {
                                                            let _ = tx.send(BackendEvent::State {
                                                                state: SessionState::Listening,
                                                                reason: None,
                                                            }).await;
                                                        }
                                                    }
                                                } else if is_remote_stop(&evt) {
                                                    info!("Muse requested call hang-up via session_control stop");
                                                    end_reason = "remote_stop".to_string();
                                                    stop_now = true;
                                                    break;
                                                } else if kind == "error"
                                                    && evt.pointer("/error/code").and_then(|v| v.as_str()) == Some("session_dead")
                                                {
                                                    end_reason = "session_dead".to_string();
                                                    stop_now = true;
                                                    break;
                                                }

                                                if let Some(pcm24) = extract_audio_pcm24k(&evt)
                                                    && !pcm24.is_empty()
                                                {
                                                    downlink_24k_buf.extend_from_slice(&pcm24);
                                                    while downlink_24k_buf.len() >= DOWNLINK_24K_CHUNK_BYTES {
                                                        let chunk = downlink_24k_buf
                                                            .drain(..DOWNLINK_24K_CHUNK_BYTES)
                                                            .collect::<Vec<u8>>();
                                                        let speech = silence.is_speech(&chunk);
                                                        // Skip only the silence ahead of a held answer.
                                                        if let Some(p) = pause.as_ref()
                                                            && !p.playing()
                                                            && !p.ready(Instant::now())
                                                            && !speech
                                                            && queued_speech == 0
                                                        {
                                                            continue;
                                                        }
                                                        if downlink_queue.len() >= max_downlink_queue_frames
                                                            && let Some((_, dropped_speech)) = downlink_queue.pop_front()
                                                        {
                                                            queued_speech -= usize::from(dropped_speech);
                                                        }
                                                        queued_speech += usize::from(speech);
                                                        downlink_queue.push_back((chunk, speech));
                                                    }
                                                }
                                            }
                                            if stop_now {
                                                break;
                                            }
                                        }
                                        ServiceFramePayload::Reset(r) => {
                                            warn!(code = r.code, reason = %r.reason, "Muse voice stream reset");
                                            end_reason = "remote_reset".to_string();
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                                Some(Ok(Message::Ping(p))) => {
                                    if send_live_message(&mut ws, Message::Pong(p)).await.is_err() {
                                end_reason = "transport_closed".into();
                                        break;
                                    }
                                }
                                Some(Ok(Message::Close(_))) | None => {
                                end_reason = "transport_closed".into();
                                    // Muse hung up; its last reply may still be queued.
                                    remote_closed = true;
                                    break;
                                }
                                Some(Err(err)) => {
                                    debug!(%err, "Muse Noise WebSocket closed");
                                end_reason = "transport_closed".into();
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                }

                // Meta usually says goodbye just before it hangs up. Play out
                // what is already queued; every other end is immediate.
                let queue_full = downlink_queue.len() >= max_downlink_queue_frames;
                if (remote_closed || matches!(end_reason.as_str(), "remote_stop" | "remote_end"))
                    && !downlink_queue.is_empty()
                    && let Some(stop) = drain_reply(
                        &mut downlink_queue,
                        events_tx.as_ref(),
                        &mut stop_rx,
                        &mut speaking,
                        pause.as_mut(),
                        queue_full,
                        &mut uplink_rx,
                        &muted_flag,
                    )
                    .await
                {
                    end_reason = stop;
                }

                if matches!(
                    end_reason.as_str(),
                    "transport_send_failed"
                        | "encrypt_failed"
                        | "decrypt_failed"
                        | "remote_reset"
                        | "session_dead"
                        | "transport_closed"
                ) {
                    core.invalidate(generation).await;
                }
                info!(
                    forwarded_frames,
                    forwarded_voice_frames,
                    hold_transitions,
                    hold_drops,
                    speech_starts,
                    cleared_reply_frames,
                    reply_wait_ticks = pause.as_ref().map_or(0, |p| p.waits),
                    "Muse voice frame totals"
                );
                // Automatic and manual hang-up must both reach Idle even if
                // the socket cannot write the end-call request or close.
                let _ = tokio::time::timeout(Duration::from_secs(2), async {
                    let mut end_body = json!({
                        "call_id": call_id,
                        "call_started_at": iso8601_utc_ms(started_at),
                        "call_ended_at": iso8601_utc_ms(SystemTime::now()),
                    });
                    if let Some(tid) = admitted_thread_id {
                        end_body["thread_id"] = json!(tid);
                    }
                    if let Ok((_, frames)) = noise.encrypt_http_request(
                        "POST",
                        "/voice/end-call",
                        vec![Header {
                            key: "Content-Type".to_string(),
                            value: "application/json".to_string(),
                        }],
                        serde_json::to_vec(&end_body).unwrap_or_default(),
                    ) {
                        for f in frames {
                            let _ = ws.send(Message::Binary(f.into())).await;
                        }
                    }
                    if let Ok(frames) = noise.encrypt_body_chunk(voice_stream_id, Vec::new(), true)
                    {
                        for f in frames {
                            let _ = ws.send(Message::Binary(f.into())).await;
                        }
                    }
                    let _ = ws.close(None).await;
                })
                .await;

                call_active_flag.store(false, Ordering::Release);
                // Keep the handle available for stop_call to join, including
                // when a stop races this final event on remote hangup.
                if let Some(tx) = &events_tx {
                    let _ = tx
                        .send(BackendEvent::State {
                            state: SessionState::Idle,
                            reason: Some(end_reason),
                        })
                        .await;
                }
            });

            let mut inner = self.inner.lock().await;
            inner.active = Some(ActiveCall {
                uplink_tx,
                stop_tx,
                task,
            });
            Ok(verified_id)
        })
    }

    fn stop_call(&self, reason: String) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            self.call_active_flag.store(false, Ordering::Release);
            let (active, events_tx) = {
                let mut inner = self.inner.lock().await;
                (inner.active.take(), inner.events.clone())
            };
            if let Some(mut call) = active {
                // Stop has its own channel so queued microphone audio cannot delay it.
                let _ = call.stop_tx.send(reason.clone());
                if tokio::time::timeout(Duration::from_secs(4), &mut call.task)
                    .await
                    .is_err()
                {
                    warn!(%reason, "Muse call task did not finish within 4s; aborting");
                    call.task.abort();
                    let _ = call.task.await;
                    if let Some(tx) = &events_tx {
                        let _ = tx.try_send(BackendEvent::State {
                            state: SessionState::Idle,
                            reason: Some(reason),
                        });
                    }
                }
            }
            Ok(())
        })
    }

    fn send_uplink_pcm(&self, pcm: Vec<u8>) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            if !self.call_active_flag.load(Ordering::Acquire)
                || self.muted_flag.load(Ordering::Acquire)
            {
                return Ok(());
            }
            let tx = {
                let inner = self.inner.lock().await;
                inner.active.as_ref().map(|a| a.uplink_tx.clone())
            };
            if let Some(tx) = tx {
                let _ = tx.try_send(pcm);
            }
            Ok(())
        })
    }

    fn set_muted(&self, muted: bool) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            self.muted_flag.store(muted, Ordering::Release);
            Ok(())
        })
    }

    fn set_standby(&self, connected: bool) {
        self.standby.send_replace(connected);
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.set_standby(false);
            let warm = self.inner.lock().await.warm.take();
            let _ = self.stop_call("bridge_shutdown".to_string()).await;
            if let Some(handle) = warm {
                handle.shutdown().await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SILENCE_WINDOW: Duration = Duration::from_secs(20);

    #[test]
    fn requested_voice_thread_requires_matching_server_admission() {
        let mut event = json!({
            "type": "hatch.voice.session",
            "call_id": "call",
            "session_id": "session",
        });
        assert!(admitted_voice_thread(&event, "call", "side").is_err());
        assert_eq!(admitted_voice_thread(&event, "call", "").unwrap(), None);
        for invalid_thread in [json!(null), json!(""), json!("main"), json!(42)] {
            event["thread_id"] = invalid_thread;
            assert!(admitted_voice_thread(&event, "call", "side").is_err());
        }
        event["thread_id"] = json!("side");
        assert!(admitted_voice_thread(&event, "another-call", "side").is_err());
        assert_eq!(
            admitted_voice_thread(&event, "call", "side")
                .unwrap()
                .as_deref(),
            Some("side")
        );
        event["session_id"] = json!("");
        assert!(admitted_voice_thread(&event, "call", "side").is_err());
    }

    fn speech_frame(level: i16) -> Vec<u8> {
        level.to_le_bytes().repeat(320)
    }

    #[test]
    fn sustained_uplink_speech_and_downlink_speech_each_extend_the_deadline() {
        let start = tokio::time::Instant::now();
        let mut silence = SpeechSilence::new(SILENCE_WINDOW, 300.0, start);
        let voiced = speech_frame(1000);
        // A user speaking longer than the timeout keeps renewing it.
        for second in 1..=30 {
            let at = start + Duration::from_secs(second);
            assert!(at < silence.deadline(0).unwrap());
            silence.observe_pcm(&voiced, at);
        }
        // Queued Muse speech protects its turn, then the played audio renews it.
        let last_user_speech = start + Duration::from_secs(30);
        assert_eq!(silence.deadline(0), Some(last_user_speech + SILENCE_WINDOW));
        assert_eq!(silence.deadline(1), None);
        let last_muse_speech = start + Duration::from_secs(55);
        silence.observe_pcm(&voiced, last_muse_speech);
        assert_eq!(silence.deadline(0), Some(last_muse_speech + SILENCE_WINDOW));
    }

    #[test]
    fn silent_frames_do_not_extend_the_deadline_and_new_calls_rearm() {
        let start = tokio::time::Instant::now();
        let mut silence = SpeechSilence::new(SILENCE_WINDOW, 300.0, start);
        for second in 1..20 {
            silence.observe_pcm(&speech_frame(0), start + Duration::from_secs(second));
            silence.observe_pcm(&speech_frame(250), start + Duration::from_secs(second));
        }
        assert_eq!(silence.deadline(0), Some(start + SILENCE_WINDOW));
        let next_start = start + Duration::from_secs(30);
        let next = SpeechSilence::new(SILENCE_WINDOW, 300.0, next_start);
        assert_eq!(next.deadline(0), Some(next_start + SILENCE_WINDOW));
        assert_eq!(
            SpeechSilence::new(Duration::ZERO, 300.0, next_start).deadline(0),
            None
        );
    }

    #[tokio::test]
    async fn stop_reaches_the_call_even_when_its_uplink_queue_is_full() {
        let backend = MuseGadgetBackend::new(AppConfig::default(), None);
        let (uplink_tx, _uplink_rx) = mpsc::channel(1);
        uplink_tx.try_send(vec![0; 640]).unwrap();
        let (stop_tx, stop_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            assert_eq!(stop_rx.await.unwrap(), "manual_stop");
        });
        let handle = task.abort_handle();
        backend.inner.lock().await.active = Some(ActiveCall {
            uplink_tx,
            stop_tx,
            task,
        });
        backend.call_active_flag.store(true, Ordering::Release);
        tokio::time::timeout(
            Duration::from_secs(1),
            backend.stop_call("manual_stop".into()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(handle.is_finished());
        assert!(!backend.call_active_flag.load(Ordering::Acquire));
        assert!(backend.inner.lock().await.active.is_none());
    }

    #[tokio::test]
    async fn stop_aborts_stalled_call_even_with_a_full_audio_queue() {
        let backend = MuseGadgetBackend::new(AppConfig::default(), None);
        let (events, mut rx) = mpsc::channel(1);
        let (uplink_tx, uplink_rx) = mpsc::channel(1);
        let (stop_tx, _stop_rx) = oneshot::channel();
        uplink_tx.try_send(vec![0; 640]).unwrap();
        let task = tokio::spawn(async move {
            // Simulate a blocked socket write while still owning the command receiver.
            std::future::pending::<()>().await;
            drop(uplink_rx);
        });
        let handle = task.abort_handle();
        {
            let mut inner = backend.inner.lock().await;
            inner.events = Some(events);
            inner.active = Some(ActiveCall {
                uplink_tx,
                stop_tx,
                task,
            });
        }
        backend.call_active_flag.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(6), backend.stop_call("button".into()))
            .await
            .expect("stop must bound both enqueue and join")
            .unwrap();
        assert!(handle.is_finished());
        assert!(!backend.call_active_flag.load(Ordering::Acquire));
        assert!(backend.inner.lock().await.active.is_none());
        assert!(matches!(rx.try_recv(), Ok(BackendEvent::State {
            state: SessionState::Idle, reason: Some(reason)
        }) if reason == "button"));
    }

    #[test]
    fn snow_noise_xx_handshake_and_envelope_roundtrip() {
        let params: snow::params::NoiseParams = NOISE_PARAMS.parse().unwrap();
        let init_builder = snow::Builder::new(params.clone());
        let init_kp = init_builder.generate_keypair().unwrap();
        let mut init = init_builder
            .local_private_key(&init_kp.private)
            .build_initiator()
            .unwrap();

        let resp_builder = snow::Builder::new(params);
        let resp_kp = resp_builder.generate_keypair().unwrap();
        let mut resp = resp_builder
            .local_private_key(&resp_kp.private)
            .build_responder()
            .unwrap();

        let mut m1 = vec![0u8; 1024];
        let mut m2 = vec![0u8; 1024];
        let mut m3 = vec![0u8; 1024];
        let mut tmp = vec![0u8; 1024];

        let n1 = init.write_message(&[], &mut m1).unwrap();
        assert_eq!(n1, 32);
        resp.read_message(&m1[..n1], &mut tmp).unwrap();
        let n2 = resp.write_message(&[], &mut m2).unwrap();
        init.read_message(&m2[..n2], &mut tmp).unwrap();
        let n3 = init.write_message(&[], &mut m3).unwrap();
        resp.read_message(&m3[..n3], &mut tmp).unwrap();

        let mut client = NoiseSession {
            transport: init.into_transport_mode().unwrap(),
            decoder: NoiseFrameDecoder::new(),
            next_stream_id: 1,
        };
        let mut server_transport = resp.into_transport_mode().unwrap();
        let mut server_dec = NoiseFrameDecoder::new();

        // Client encrypts POST /voice/realtime
        let (sid, frames) = client
            .start_stream_request(
                "POST",
                "/voice/realtime?call_id=test",
                vec![Header {
                    key: "Content-Type".into(),
                    value: "application/x-ndjson".into(),
                }],
            )
            .unwrap();
        assert_eq!(sid, 1);
        assert_eq!(frames.len(), 1);

        let mut plain = vec![0u8; MAX_NOISE_MSG];
        let n = server_transport
            .read_message(&frames[0], &mut plain)
            .unwrap();
        let reassembled = server_dec.decode(&plain[..n]).unwrap().unwrap();
        // Verify ServiceRequest field 2 contains ServiceFrame
        let mut off = 0;
        let (f, wt) = read_key(&reassembled, &mut off).unwrap();
        assert_eq!(f, 2);
        assert_eq!(wt, WIRE_DELIMITED);
        let sf_bytes = read_delimited(&reassembled, &mut off).unwrap();
        assert!(!sf_bytes.is_empty());

        // Server sends ApplicationResponse(200) back to client
        let mut resp_proto = Vec::new();
        encode_varint_field(1, 200, &mut resp_proto);
        encode_bytes_field(3, b"{\"type\":\"hatch.voice.session\"}\n", &mut resp_proto);
        let mut sf_proto = Vec::new();
        encode_varint_field(1, 1, &mut sf_proto);
        encode_bytes_field(3, &resp_proto, &mut sf_proto);
        let mut svc_resp = Vec::new();
        encode_bytes_field(1, &sf_proto, &mut svc_resp);
        let nf = encode_noise_frames(&svc_resp);
        let cn = server_transport.write_message(&nf[0], &mut plain).unwrap();

        let decoded = client.decrypt_frame(&plain[..cn]).unwrap().unwrap();
        assert_eq!(decoded.stream_id, 1);
        match decoded.payload {
            ServiceFramePayload::Response(r) => {
                assert_eq!(r.status, 200);
                assert_eq!(r.body, b"{\"type\":\"hatch.voice.session\"}\n");
            }
            other => panic!("expected Response, got {other:?}"),
        }
    }

    #[test]
    fn resamples_16k_and_24k_proportionally() {
        let pcm16 = vec![0u8; 640 * 2]; // 40ms @ 16kHz
        let pcm24 = resample_pcm16_linear(&pcm16, 16_000, 24_000);
        assert_eq!(pcm24.len(), 960 * 2); // 40ms @ 24kHz
        let back16 = resample_pcm16_linear(&pcm24, 24_000, 16_000);
        assert_eq!(back16.len(), 640 * 2);
    }

    #[test]
    fn parses_realtime_voice_audio_and_stop_events() {
        let b64 = base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3, 4]);
        let continuous = json!({
            "type": "continuous_audio_video.delta",
            "audio_delta": {"audio_frames": b64, "format": {"type": "audio/pcm", "rate": 24000}}
        });
        assert_eq!(extract_audio_pcm24k(&continuous).unwrap(), vec![1, 2, 3, 4]);
        let mut wrong_rate = continuous.clone();
        wrong_rate["audio_delta"]["format"]["rate"] = json!(16000);
        assert!(extract_audio_pcm24k(&wrong_rate).is_none());
        let mut stereo = continuous;
        stereo["audio_delta"]["num_channels"] = json!(2);
        assert!(extract_audio_pcm24k(&stereo).is_none());

        let stop = json!({
            "type": "conversation.item.added",
            "item": {"type": "session_control", "call_id": "ctrl-1", "name": "stop"}
        });
        assert!(is_remote_stop(&stop));
    }

    #[tokio::test]
    #[ignore = "requires paired Muse Gadget credentials in ~/.config/dotdot/musegadget"]
    async fn live_muse_gadget_call_smoke() {
        let cfg = AppConfig::default();
        let backend = MuseGadgetBackend::new(cfg, None);
        let (tx, mut rx) = mpsc::channel(32);
        backend.start(tx).await.expect("start");
        backend.start_call().await.expect("start_call");
        let evt = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("listening state timeout")
            .expect("event");
        assert!(matches!(
            evt,
            BackendEvent::State {
                state: SessionState::Listening,
                ..
            }
        ));
        backend
            .send_uplink_pcm(vec![0u8; 640 * 2])
            .await
            .expect("send_uplink_pcm");
        tokio::time::sleep(Duration::from_millis(250)).await;
        backend
            .stop_call("smoke_test".into())
            .await
            .expect("stop_call");
    }
}

#[cfg(test)]
mod rotation_tests;
