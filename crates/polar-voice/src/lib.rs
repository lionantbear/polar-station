//! Provider-independent batch and streaming speech transcription.
//!
//! The domain accepts either one complete canonical PCM recording or an
//! ordered stream of canonical Opus packets and returns final text. It
//! deliberately has no thread, message, send, draft, or provider-credential
//! concepts.

pub mod activity;
pub mod buffered;
pub mod pcm;
pub mod realtime;
pub mod transcription;
mod reference;
pub mod inspection;


pub use reference::{TranscriptionReference, TranscriptionReferenceSupport, TranscriptionTerm};

use std::{
    collections::{BTreeMap, HashMap},
    error::Error,
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};



use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, OnceCell, OwnedSemaphorePermit, Semaphore, watch};
use zeroize::Zeroize;

pub const PCM_ENCODING: &str = "pcm_s16le";
pub const PCM_SAMPLE_RATE_HZ: u32 = 16_000;
pub const PCM_CHANNELS: u8 = 1;
pub const MINIMUM_AUDIO_BYTES: usize = 9_600;
pub const MAXIMUM_AUDIO_BYTES: usize = 960_000;
pub const OPUS_ENCODING: &str = "opus";
pub const OPUS_INPUT_SAMPLE_RATE_HZ: u32 = 16_000;
pub const OPUS_RTP_CLOCK_RATE_HZ: u32 = 48_000;
pub const OPUS_CHANNELS: u8 = 1;
pub const OPUS_FRAME_DURATION_MS: u16 = 20;
pub const OPUS_SAMPLES_PER_PACKET: u16 = 960;
pub const MINIMUM_SPEECH_PACKETS: u32 = 15;
pub const MAXIMUM_SPEECH_PACKETS: u32 = 1_500;
pub const MAXIMUM_OPUS_PACKET_BYTES: usize = 1_275;
/// Stable Polar Voice device transport identifier.
///
/// The version describes the wire contract only; it does not describe the
/// hosting platform.  A Worker, VPS, Polar Host, or another adapter may
/// implement the same transport.
pub const VOICE_TRANSPORT_PROTOCOL_V1: &str = "polar.voice.transport.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceServiceProfile {
    pub id: String,
    pub label_zh: String,
    pub label_en: String,
    pub endpoint: String,
    pub protocol: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub route: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceServiceProfileSet {
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_transcribe_profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_synthesis_profile_id: Option<String>,
    pub profiles: Vec<VoiceServiceProfile>,
}

impl VoiceServiceProfileSet {
    /// Validates the device-facing profile contract before it is staged into
    /// a connector binding. Provider names and credentials are intentionally
    /// absent from this shared domain type.
    pub fn is_valid(&self) -> bool {
        if self.revision == 0 || self.profiles.is_empty() {
            return false;
        }
        for (index, profile) in self.profiles.iter().enumerate() {
            if !valid_profile_id(&profile.id)
                || profile.protocol != VOICE_TRANSPORT_PROTOCOL_V1
                || profile.endpoint.len() <= 6
                || !profile.endpoint.starts_with("wss://")
                || profile.endpoint[6..].contains(char::is_whitespace)
                || profile.capabilities.is_empty()
                || profile
                    .capabilities
                    .iter()
                    .any(|capability| !matches!(capability.as_str(), "transcribe" | "synthesize"))
                || profile.capabilities.len()
                    != profile
                        .capabilities
                        .iter()
                        .collect::<std::collections::BTreeSet<_>>()
                        .len()
                || self.profiles[..index]
                    .iter()
                    .any(|previous| previous.id == profile.id)
            {
                return false;
            }
        }
        self.default_transcribe_profile_id
            .as_deref()
            .is_none_or(|id| {
                self.profiles.iter().any(|profile| {
                    profile.id == id
                        && profile
                            .capabilities
                            .iter()
                            .any(|capability| capability == "transcribe")
                })
            })
            && self
                .default_synthesis_profile_id
                .as_deref()
                .is_none_or(|id| {
                    self.profiles.iter().any(|profile| {
                        profile.id == id
                            && profile
                                .capabilities
                                .iter()
                                .any(|capability| capability == "synthesize")
                    })
                })
    }
}

fn valid_profile_id(id: &str) -> bool {
    let mut chars = id.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit())
        && id.len() <= 64
        && chars.all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '.' | '_' | '-')
        })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceTranscribeRequest {
    operation_id: String,
    audio: Vec<u8>,
    #[serde(default, skip_serializing_if = "TranscriptionReference::is_empty")]
    reference: TranscriptionReference,
}

impl VoiceTranscribeRequest {
    pub fn new(operation_id: impl Into<String>, audio: Vec<u8>) -> Self {
        Self {
            operation_id: operation_id.into(),
            audio,
            reference: TranscriptionReference::default(),
        }
    }

    pub fn with_reference(mut self, reference: TranscriptionReference) -> Self {
        self.reference = reference;
        self
    }

    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }

    pub fn audio(&self) -> &[u8] {
        &self.audio
    }
}

impl Drop for VoiceTranscribeRequest {
    fn drop(&mut self) {
        self.audio.zeroize();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceTranscribeResult {
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceStreamFormat {
    pub encoding: String,
    pub input_sample_rate_hz: u32,
    pub channels: u8,
    pub frame_duration_ms: u16,
    pub rtp_clock_rate_hz: u32,
    pub samples_per_packet: u16,
}

impl VoiceStreamFormat {
    pub fn opus_16khz_mono() -> Self {
        Self {
            encoding: OPUS_ENCODING.to_string(),
            input_sample_rate_hz: OPUS_INPUT_SAMPLE_RATE_HZ,
            channels: OPUS_CHANNELS,
            frame_duration_ms: OPUS_FRAME_DURATION_MS,
            rtp_clock_rate_hz: OPUS_RTP_CLOCK_RATE_HZ,
            samples_per_packet: OPUS_SAMPLES_PER_PACKET,
        }
    }

    fn is_canonical(&self) -> bool {
        self == &Self::opus_16khz_mono()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceStreamBeginRequest {
    operation_id: String,
    format: VoiceStreamFormat,
    #[serde(default, skip_serializing_if = "TranscriptionReference::is_empty")]
    reference: TranscriptionReference,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
}

impl fmt::Debug for VoiceStreamBeginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VoiceStreamBeginRequest")
            .field("operation_id", &self.operation_id).field("format", &self.format)
            .field("reference", &self.reference)
            .field("instruction_bytes", &self.instructions.as_ref().map(String::len)).finish()
    }
}

impl VoiceStreamBeginRequest {
    pub fn new(operation_id: impl Into<String>, format: VoiceStreamFormat) -> Self {
        Self {
            operation_id: operation_id.into(),
            format,
            reference: TranscriptionReference::default(),
            instructions: None,
        }
    }
    pub fn with_reference(mut self, reference: TranscriptionReference) -> Self {
        self.reference = reference;
        self
    }
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceStreamBeginResult {
    pub operation_id: String,
    pub next_sequence: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceStreamAppendRequest {
    operation_id: String,
    sequence: u32,
    packet: Vec<u8>,
}

impl VoiceStreamAppendRequest {
    pub fn new(operation_id: impl Into<String>, sequence: u32, packet: Vec<u8>) -> Self {
        Self {
            operation_id: operation_id.into(),
            sequence,
            packet,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceOpusPacket {
    pub sequence: u32,
    pub payload: Vec<u8>,
}

impl VoiceOpusPacket {
    pub fn new(sequence: u32, payload: Vec<u8>) -> Self {
        Self { sequence, payload }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceStreamAppendResult {
    pub next_sequence: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceStreamCommitRequest {
    operation_id: String,
    packet_count: u32,
    encoded_bytes: usize,
    packet_sha256: String,
}

impl VoiceStreamCommitRequest {
    pub fn new(
        operation_id: impl Into<String>,
        packet_count: u32,
        encoded_bytes: usize,
        packet_sha256: impl Into<String>,
    ) -> Self {
        Self {
            operation_id: operation_id.into(),
            packet_count,
            encoded_bytes,
            packet_sha256: packet_sha256.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceStreamCommitResult {
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceStreamAbortRequest {
    operation_id: String,
}

impl VoiceStreamAbortRequest {
    pub fn new(operation_id: impl Into<String>) -> Self {
        Self {
            operation_id: operation_id.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceStreamAbortResult {
    pub aborted: bool,
}

pub struct VoicePcm {
    bytes: Vec<u8>,
}

impl VoicePcm {
    fn new(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub const fn encoding(&self) -> &'static str {
        PCM_ENCODING
    }

    pub const fn sample_rate_hz(&self) -> u32 {
        PCM_SAMPLE_RATE_HZ
    }

    pub const fn channels(&self) -> u8 {
        PCM_CHANNELS
    }
}

impl Drop for VoicePcm {
    fn drop(&mut self) {
        self.bytes.zeroize();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceError {
    InputSignalStuck,
    InvalidAudio,
    InvalidOperation,
    ReferenceUnsupported,
    InstructionsUnsupported,
    OperationConflict,
    ProviderUnavailable,
    AuthRequired,
    Timeout,
    AudioConnectionTimeout,
    AudioConnectionLost,
    FinalTranscriptTimeout,
    
    TranscriptionFailed,
    InvalidStream,
    StreamNotFound,
    StreamIncomplete,
    MediaJitterExceeded,
    TranscriptionInvalid,
    TranscriptionEmpty,
    RateLimited { retry_after_ms: Option<u64> },
    ProviderBlocked,
}

impl VoiceError {
    /// Whether the same complete input may be retried without user repair.
    /// This says nothing about retaining or discarding the caller's recording.
    /// Per-request result defects do not imply that later saved audio is unusable.
    pub const fn blocks_following_requests(&self) -> bool {
        !matches!(
            self,
            Self::InputSignalStuck | Self::TranscriptionEmpty | Self::TranscriptionInvalid | Self::InvalidAudio
        )
    }
    pub const fn retryable(&self) -> bool {
        matches!(
            self,
            Self::ProviderUnavailable
                | Self::Timeout
                | Self::AudioConnectionTimeout
                | Self::AudioConnectionLost
                | Self::FinalTranscriptTimeout
                | Self::TranscriptionFailed
                | Self::MediaJitterExceeded
                | Self::RateLimited { .. }
        )
    }

    /// Persist an actionable explanation without serializing provider response bodies.
    pub fn recording_message(&self) -> String {
        let detail = match self {
            Self::TranscriptionEmpty => "The service returned no text for this audio segment; saved audio can be retried".to_owned(),
            Self::TranscriptionInvalid => "The service returned an invalid transcription response; saved audio can be retried".to_owned(),
            Self::RateLimited {retry_after_ms:Some(delay)} => format!("The service is rate limited; retry after {} seconds. Saved audio is retained", delay.div_ceil(1000)),
            Self::RateLimited {retry_after_ms:None} => "The service is rate limited; wait before retrying. Saved audio is retained".to_owned(),
            Self::ProviderBlocked => "The service blocked this request; check network access before retrying. Saved audio is retained".to_owned(),
            _ => return self.code().to_owned(),
        };
        format!("{}: {detail}", self.code())
    }
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InputSignalStuck => "voice.input_signal_stuck",
            Self::InvalidAudio => "voice.invalid_audio",
            Self::InvalidOperation => "voice.invalid_operation",
            Self::ReferenceUnsupported => "voice.reference_unsupported",
            Self::InstructionsUnsupported => "voice.instructions_unsupported",
            Self::OperationConflict => "voice.operation_conflict",
            Self::ProviderUnavailable => "voice.provider_unavailable",
            Self::AuthRequired => "voice.auth_required",
            Self::Timeout => "voice.timeout",
            Self::AudioConnectionTimeout => "voice.audio_connection_timeout",
            Self::AudioConnectionLost => "voice.audio_connection_lost",
            Self::FinalTranscriptTimeout => "voice.final_transcript_timeout",
            
            Self::TranscriptionFailed => "voice.transcription_failed",
            Self::InvalidStream => "voice.invalid_stream",
            Self::StreamNotFound => "voice.stream_not_found",
            Self::StreamIncomplete => "voice.stream_incomplete",
            Self::MediaJitterExceeded => "voice.media_jitter_exceeded",
            Self::TranscriptionInvalid => "voice.transcription_invalid",
            Self::TranscriptionEmpty => "voice.transcription_empty",
            Self::RateLimited { .. } => "voice.rate_limited",
            Self::ProviderBlocked => "voice.provider_blocked",
        }
    }
}

impl fmt::Display for VoiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl Error for VoiceError {}

#[async_trait::async_trait]
pub trait VoiceTranscriptionProvider: Send + Sync {
    async fn transcribe_observed(&self,audio:VoicePcm,encoded:Option<buffered::VoiceOpusRecording>,reference:TranscriptionReference,observation:Option<inspection::InputObservation>)->Result<String,VoiceError> {
        if let Some(o)=observation {o.emit("provider","unsupported",serde_json::json!({"reason":"This provider does not expose request inputs"})).await;}
        match encoded {Some(encoded)=>self.transcribe_opus_with_reference(encoded,reference).await,None=>self.transcribe_with_reference(audio,reference).await}
    }

    fn reference_support(&self) -> TranscriptionReferenceSupport {
        TranscriptionReferenceSupport::Unsupported
    }
    async fn transcribe_with_reference(
        &self,
        audio: VoicePcm,
        reference: TranscriptionReference,
    ) -> Result<String, VoiceError> {
        reference.require_support(TranscriptionReferenceSupport::Unsupported)?;
        self.transcribe(audio).await
    }
    async fn transcribe_opus_with_reference(
        &self,
        audio: buffered::VoiceOpusRecording,
        reference: TranscriptionReference,
    ) -> Result<String, VoiceError> {
        if reference.is_empty() {
            self.transcribe_opus(audio).await
        } else {
            self.transcribe_with_reference(audio.decode()?, reference)
                .await
        }
    }

    /// Provider-specific bounded batch capability; existing providers retain30s.
    fn maximum_audio_bytes(&self) -> usize {
        MAXIMUM_AUDIO_BYTES
    }
    async fn transcribe(&self, audio: VoicePcm) -> Result<String, VoiceError>;
    /// Packet-aware providers override this to avoid a decode/re-encode round trip.
    /// The default preserves existing PCM-only provider behavior.
    async fn transcribe_opus(
        &self,
        audio: buffered::VoiceOpusRecording,
    ) -> Result<String, VoiceError> {
        self.transcribe(audio.decode()?).await
    }
}

#[async_trait::async_trait]
pub trait VoiceStreamingTranscriptionProvider: Send + Sync {
    async fn begin_observed(&self,format:VoiceStreamFormat,reference:TranscriptionReference,instructions:Option<String>,observation:Option<inspection::InputObservation>)->Result<Arc<dyn VoiceStreamingSession>,VoiceError> {
        if let Some(o)=observation {o.emit("provider","unsupported",serde_json::json!({"reason":"This provider does not expose request inputs"})).await;}
        self.begin_with_instructions(format,reference,instructions).await
    }

    fn instructions_supported(&self) -> bool { false }
    async fn begin_with_instructions(
        &self, format: VoiceStreamFormat, reference: TranscriptionReference, instructions: Option<String>,
    ) -> Result<Arc<dyn VoiceStreamingSession>, VoiceError> {
        if instructions.is_some() { return Err(VoiceError::InstructionsUnsupported); }
        self.begin_with_reference(format, reference).await
    }

    fn reference_support(&self) -> TranscriptionReferenceSupport {
        TranscriptionReferenceSupport::Unsupported
    }
    async fn begin_with_reference(
        &self,
        format: VoiceStreamFormat,
        reference: TranscriptionReference,
    ) -> Result<Arc<dyn VoiceStreamingSession>, VoiceError> {
        reference.require_support(TranscriptionReferenceSupport::Unsupported)?;
        self.begin(format).await
    }

    /// Prepare a transport with the same base instructions used by begin.
    async fn prepare_with_instructions(&self, instructions: Option<String>) -> Result<(), VoiceError> {
        if instructions.is_some() { return Err(VoiceError::InstructionsUnsupported); }
        self.prepare().await
    }

    /// Optional transport-only preparation. It creates no recording or audio.
    async fn prepare(&self) -> Result<(), VoiceError> {
        Ok(())
    }
    async fn release_prepared(&self) {}
    /// Creates a recording-scoped provider session and returns only after its
    /// media path can accept packets.
    async fn begin(
        &self,
        format: VoiceStreamFormat,
    ) -> Result<Arc<dyn VoiceStreamingSession>, VoiceError>;
}

#[async_trait::async_trait]
pub trait VoiceStreamingSession: Send + Sync {
    async fn append(&self, packet: VoiceOpusPacket) -> Result<(), VoiceError>;
    async fn commit(&self, packet_count: u32) -> Result<String, VoiceError>;
    async fn abort(&self) -> Result<(), VoiceError>;
    /// A cumulative snapshot; observers may skip previews without losing confirmed text.
    fn transcript_updates(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<transcription::TranscriptSnapshot>> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct VoiceRuntimeConfig {
    pub maximum_host_concurrency: usize,
    /// Streaming-only bound; batch PCM limits remain unchanged.
    pub maximum_stream_packets: u32,
    pub provider_timeout: Duration,
    pub idempotent_result_retention: Duration,
    
}

impl Default for VoiceRuntimeConfig {
    fn default() -> Self {
        Self {
            maximum_host_concurrency: 8,
            maximum_stream_packets: MAXIMUM_SPEECH_PACKETS,
            provider_timeout: Duration::from_secs(45),
            idempotent_result_retention: Duration::from_secs(60),
            
        }
    }
}

struct OperationEntry {
    input_digest: blake3::Hash,
    created_at: Instant,
    result: OnceCell<Result<VoiceTranscribeResult, VoiceError>>,
}

struct StreamEntry {
    format: VoiceStreamFormat,
    reference: TranscriptionReference,
    instructions: Option<String>,
    active: OnceCell<Arc<ActiveStream>>,
    cancelled: watch::Sender<bool>,
}

struct StreamOpening<'a> {
    entries: &'a Mutex<HashMap<String, Arc<StreamEntry>>>,
    id: &'a str,
    entry: Arc<StreamEntry>,
}

impl Drop for StreamOpening<'_> {
    fn drop(&mut self) {
        let mut entries = self.entries.lock().expect("voice streams lock");
        if !self.entry.active.initialized()
            && Arc::strong_count(&self.entry) == 2
            && entries.get(self.id).is_some_and(|entry| Arc::ptr_eq(entry, &self.entry))
        {
            entries.remove(self.id);
        }
    }
}

struct ActiveStream {
    provider_session: Arc<dyn VoiceStreamingSession>,
    state: AsyncMutex<ActiveStreamState>,
    _permit: OwnedSemaphorePermit,
}

#[derive(Default)]
struct ActiveStreamState {
    next_sequence: u32,
    packets: BTreeMap<u32, Vec<u8>>,
    encoded_bytes: usize,
    accepting_packets: bool,
    terminal_error: Option<VoiceError>,
}

pub struct VoiceRuntime {
    provider: Arc<dyn VoiceTranscriptionProvider>,
    streaming_provider: Option<Arc<dyn VoiceStreamingTranscriptionProvider>>,
    config: VoiceRuntimeConfig,
    concurrency: Arc<Semaphore>,
    operations: Mutex<HashMap<String, Arc<OperationEntry>>>,
    streams: Mutex<HashMap<String, Arc<StreamEntry>>>,
}

impl VoiceRuntime {
    pub fn new<P>(provider: Arc<P>, config: VoiceRuntimeConfig) -> Self
    where
        P: VoiceTranscriptionProvider + 'static,
    {
        let maximum_host_concurrency = config.maximum_host_concurrency.max(1);
        Self {
            provider,
            streaming_provider: None,
            config,
            concurrency: Arc::new(Semaphore::new(maximum_host_concurrency)),
            operations: Mutex::new(HashMap::new()),
            streams: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_streaming_provider<P>(mut self, provider: Arc<P>) -> Self
    where
        P: VoiceStreamingTranscriptionProvider + 'static,
    {
        self.streaming_provider = Some(provider);
        self
    }

    pub fn stream_instructions_supported(&self) -> bool {
        self.streaming_provider.as_ref().is_some_and(|provider| provider.instructions_supported())
    }
    pub fn transcription_reference_support(&self, mode: pcm::PcmTranscriptionMode) -> TranscriptionReferenceSupport {
        match mode {
            pcm::PcmTranscriptionMode::Buffered => self.provider.reference_support(),
            pcm::PcmTranscriptionMode::Incremental => self.streaming_provider.as_ref().map_or(TranscriptionReferenceSupport::Unsupported, |p| p.reference_support()),
        }
    }

    pub async fn transcribe(
        &self,
        request: VoiceTranscribeRequest,
    ) -> Result<VoiceTranscribeResult, VoiceError> {
        self.transcribe_inner(request, None, None).await
    }

    async fn transcribe_inner(
        &self,
        mut request: VoiceTranscribeRequest,
        encoded: Option<buffered::VoiceOpusRecording>,
        observer: Option<inspection::InputObserver>,
    ) -> Result<VoiceTranscribeResult, VoiceError> {
        validate_operation_id(request.operation_id())?;
        validate_audio(request.audio(), self.provider.maximum_audio_bytes())?;

        let operation_id = request.operation_id().to_string();
        request.reference.require_support(self.provider.reference_support())?;
        let mut digest = blake3::Hasher::new();
        digest.update(&(request.audio().len() as u64).to_le_bytes());
        digest.update(request.audio());
        digest.update(&serde_json::to_vec(&request.reference).map_err(|_| VoiceError::InvalidOperation)?);
        let digest = blake3::Hasher::finalize(&digest);
        let entry = {
            let mut operations = self.operations.lock().expect("voice operations lock");
            let retention = self.config.idempotent_result_retention;
            operations.retain(|_, entry| entry.created_at.elapsed() <= retention);
            match operations.get(&operation_id) {
                Some(entry) if entry.input_digest != digest => {
                    return Err(VoiceError::OperationConflict)
                }
                Some(entry) => Arc::clone(entry),
                None => {
                    let entry = Arc::new(OperationEntry {
                        input_digest: digest,
                        created_at: Instant::now(),
                        result: OnceCell::new(),
                    });
                    operations.insert(operation_id.clone(), Arc::clone(&entry));
                    entry
                }
            }
        };

        // Wrap the bytes before any await so cancellation while waiting for a
        // concurrency permit still runs the zeroizing `VoicePcm` destructor.
        let audio = VoicePcm::new(std::mem::take(&mut request.audio));
        let reference = std::mem::take(&mut request.reference);
        entry
            .result
            .get_or_init(|| async move {
                
                let result = tokio::time::timeout(self.config.provider_timeout, async {
                    let _permit = self
                        .concurrency
                        .acquire()
                        .await
                        .map_err(|_| VoiceError::ProviderUnavailable)?;
                    let observation = observer.map(|observer| inspection::InputObservation {
                        request_id: operation_id.clone(),
                        observer,
                    });
                    let text = self.provider
                        .transcribe_observed(audio, encoded, reference, observation)
                        .await?;
                    let text = normalize_transcript(text)?;
                    Ok(VoiceTranscribeResult { text })
                })
                .await
                .unwrap_or(Err(VoiceError::Timeout));
                
                result
            })
            .await
            .clone()
    }

    /// Prepare/release only the optional transport; no operation or audio is admitted.
    pub async fn prepare_streaming(&self, enabled: bool) -> Result<(), VoiceError> {
        self.prepare_streaming_with_instructions(enabled, None).await
    }

    pub async fn prepare_streaming_with_instructions(&self, enabled: bool, instructions: Option<String>) -> Result<(), VoiceError> {
        if enabled {
            if let Some(text) = &instructions {
                if text.trim().is_empty() || text.len() > 8192 || text.contains('\0') {
                    return Err(VoiceError::InvalidOperation);
                }
            }
        }
        if let Some(provider) = &self.streaming_provider {
            if enabled {
                tokio::time::timeout(self.config.provider_timeout, provider.prepare_with_instructions(instructions))
                    .await
                    .map_err(|_| VoiceError::Timeout)??;
            } else {
                provider.release_prepared().await;
            }
        }
        Ok(())
    }

    pub async fn stream_begin(
        &self,
        request: VoiceStreamBeginRequest,
    ) -> Result<VoiceStreamBeginResult, VoiceError> {
        self.stream_begin_observed(request,None).await
    }
    async fn stream_begin_observed(&self,request:VoiceStreamBeginRequest,observer:Option<inspection::InputObserver>)->Result<VoiceStreamBeginResult,VoiceError> {
        validate_operation_id(&request.operation_id)?;
        if !request.format.is_canonical() {
            return Err(VoiceError::InvalidStream);
        }
        let provider = self
            .streaming_provider
            .as_ref()
            .ok_or(VoiceError::ProviderUnavailable)?;
        request.reference.require_support(provider.reference_support())?;
        if let Some(instructions) = &request.instructions {
            if instructions.trim().is_empty() || instructions.len() > 8192 || instructions.contains('\0') {
                return Err(VoiceError::InvalidOperation);
            }
            if !provider.instructions_supported() { return Err(VoiceError::InstructionsUnsupported); }
        }
        let entry = {
            let mut streams = self.streams.lock().expect("voice streams lock");
            let entry = streams.entry(request.operation_id.clone()).or_insert_with(|| {
                Arc::new(StreamEntry {
                    format: request.format.clone(),
                    reference: request.reference.clone(),
                    instructions: request.instructions.clone(),
                    active: OnceCell::new(),
                    cancelled: watch::channel(false).0,
                })
            });
            if entry.format != request.format || entry.reference != request.reference || entry.instructions != request.instructions {
                return Err(VoiceError::OperationConflict);
            }
            Arc::clone(entry)
        };
        let opening = StreamOpening { entries: &self.streams, id: &request.operation_id, entry };
        let mut cancelled = opening.entry.cancelled.subscribe();
        let stream = opening.entry.active.get_or_try_init(|| async {
            let permit = Arc::clone(&self.concurrency)
                .try_acquire_owned()
                .map_err(|_| VoiceError::ProviderUnavailable)?;
            let provider_session = tokio::select! {
                biased;
                _ = cancelled.wait_for(|value| *value) => return Err(VoiceError::StreamNotFound),
                result = tokio::time::timeout(self.config.provider_timeout,
                    provider.begin_observed(request.format, request.reference, request.instructions,
                        observer.map(|observer| inspection::InputObservation {
                            request_id: request.operation_id.clone(), observer,
                        })),
                ) => result.map_err(|_| VoiceError::Timeout)??,
            };
            Ok(Arc::new(ActiveStream {
                provider_session,
                state: AsyncMutex::new(ActiveStreamState {
                    accepting_packets: true,
                    ..ActiveStreamState::default()
                }),
                _permit: permit,
            }))
        }).await?;
        if *opening.entry.cancelled.borrow() {
            return Err(VoiceError::StreamNotFound);
        }
        let next_sequence = stream.state.lock().await.next_sequence;
        drop(opening);
        Ok(VoiceStreamBeginResult {
            operation_id: request.operation_id,
            next_sequence,
        })
    }

    fn active_stream(&self, id: &str) -> Result<Arc<ActiveStream>, VoiceError> {
        self.streams.lock().expect("voice streams lock").get(id)
            .and_then(|entry| entry.active.get())
            .cloned()
            .ok_or(VoiceError::StreamNotFound)
    }

    pub async fn stream_transcript_updates(
        &self,
        operation_id: &str,
    ) -> Result<Option<tokio::sync::watch::Receiver<transcription::TranscriptSnapshot>>, VoiceError>
    {
        Ok(self.active_stream(operation_id)?.provider_session.transcript_updates())
    }

    pub async fn stream_append(
        &self,
        request: VoiceStreamAppendRequest,
    ) -> Result<VoiceStreamAppendResult, VoiceError> {
        validate_operation_id(&request.operation_id)?;
        validate_opus_packet_with_limit(
            request.sequence,
            &request.packet,
            self.config.maximum_stream_packets,
        )?;
        let stream = self.active_stream(&request.operation_id)?;
        let mut state = stream.state.lock().await;
        if let Some(error) = state.terminal_error.as_ref() {
            return Err(error.clone());
        }
        if !state.accepting_packets {
            return Err(VoiceError::InvalidStream);
        }
        let is_new = match state.packets.get(&request.sequence) {
            Some(existing) if existing != &request.packet => {
                return Err(VoiceError::OperationConflict)
            }
            Some(_) => false,
            None => true,
        };
        if is_new && state.packets.len() >= self.config.maximum_stream_packets as usize {
            return Err(VoiceError::InvalidStream);
        }

        let provider_result = tokio::time::timeout(
            self.config.provider_timeout,
            stream.provider_session.append(VoiceOpusPacket::new(
                request.sequence,
                request.packet.clone(),
            )),
        )
        .await
        .map_err(|_| VoiceError::Timeout)
        .and_then(|result| result);
        if let Err(error) = provider_result {
            state.accepting_packets = false;
            state.terminal_error = Some(error.clone());
            return Err(error);
        }
        if is_new {
            state.encoded_bytes = state
                .encoded_bytes
                .checked_add(request.packet.len())
                .ok_or(VoiceError::InvalidStream)?;
            state.packets.insert(request.sequence, request.packet);
            while state.packets.contains_key(&state.next_sequence) {
                state.next_sequence += 1;
            }
        }
        Ok(VoiceStreamAppendResult {
            next_sequence: state.next_sequence,
        })
    }

    /// Finish the exact stream already admitted by this runtime.
    pub async fn stream_finish(
        &self,
        operation_id: &str,
    ) -> Result<VoiceStreamCommitResult, VoiceError> {
        let stream = self.active_stream(operation_id)?;
        let request = {
            let state = stream.state.lock().await;
            let packets = state.packets.values().cloned().collect::<Vec<_>>();
            VoiceStreamCommitRequest::new(
                operation_id,
                packets.len() as u32,
                state.encoded_bytes,
                packet_sha256(&packets),
            )
        };
        self.stream_commit(request).await
    }

    pub async fn stream_commit(
        &self,
        request: VoiceStreamCommitRequest,
    ) -> Result<VoiceStreamCommitResult, VoiceError> {
        validate_operation_id(&request.operation_id)?;
        let stream = self.active_stream(&request.operation_id)?;
        
        {
            let mut state = stream.state.lock().await;
            if let Some(error) = state.terminal_error.as_ref() {
                return Err(error.clone());
            }
            validate_stream_commit_with_limit(
                &request,
                &state,
                self.config.maximum_stream_packets,
            )?;
            state.accepting_packets = false;
            
        }
        
        let provider_result = tokio::time::timeout(
            self.config.provider_timeout,
            stream.provider_session.commit(request.packet_count),
        )
        .await;
        // Retire admission before cancellation: a stalled provider must not retain
        // the operation indefinitely after its deadline.
        {
            let mut entries = self.streams.lock().expect("voice streams lock");
            if entries.get(&request.operation_id).and_then(|entry| entry.active.get())
                .is_some_and(|active| Arc::ptr_eq(active, &stream))
            {
                entries.remove(&request.operation_id);
            }
        }
        let provider_result = match provider_result {
            Ok(result) => result,
            Err(_) => {
                let _ = tokio::time::timeout(
                    self.config.provider_timeout, stream.provider_session.abort(),
                ).await;
                Err(VoiceError::Timeout)
            }
        };
        let finalize = |text| {
            normalize_transcript(text).map(|text| VoiceStreamCommitResult {
                text: transcription::clean_transcript_spacing(&text),
            })
        };
        
        provider_result.and_then(finalize)
    }

    pub async fn stream_abort(
        &self,
        request: VoiceStreamAbortRequest,
    ) -> Result<VoiceStreamAbortResult, VoiceError> {
        validate_operation_id(&request.operation_id)?;
        let entry = self
            .streams
            .lock()
            .expect("voice streams lock")
            .remove(&request.operation_id)
            .ok_or(VoiceError::StreamNotFound)?;
        entry.cancelled.send_replace(true);
        let Some(stream) = entry.active.get() else {
            return Ok(VoiceStreamAbortResult { aborted: true });
        };
        let provider_is_terminal = {
            let mut state = stream.state.lock().await;
            state.accepting_packets = false;
            state.terminal_error.is_some()
        };
        if !provider_is_terminal {
            tokio::time::timeout(
                self.config.provider_timeout,
                stream.provider_session.abort(),
            )
            .await
            .map_err(|_| VoiceError::Timeout)??;
        }
        Ok(VoiceStreamAbortResult { aborted: true })
    }
}

fn validate_opus_packet(sequence: u32, packet: &[u8]) -> Result<(), VoiceError> {
    validate_opus_packet_with_limit(sequence, packet, MAXIMUM_SPEECH_PACKETS)
}

fn validate_opus_packet_with_limit(
    sequence: u32,
    packet: &[u8],
    maximum: u32,
) -> Result<(), VoiceError> {
    if sequence >= maximum || packet.is_empty() || packet.len() > MAXIMUM_OPUS_PACKET_BYTES {
        return Err(VoiceError::InvalidStream);
    }
    if ropus::opus::decoder::opus_packet_get_nb_samples(
        packet,
        i32::try_from(OPUS_RTP_CLOCK_RATE_HZ).expect("Opus RTP clock fits i32"),
    ) != Ok(i32::from(OPUS_SAMPLES_PER_PACKET))
    {
        return Err(VoiceError::InvalidStream);
    }
    Ok(())
}

fn next_contiguous_sequence(packets: &BTreeMap<u32, Vec<u8>>) -> u32 {
    let mut next = 0_u32;
    while packets.contains_key(&next) {
        next += 1;
    }
    next
}

fn validate_stream_commit_with_limit(
    request: &VoiceStreamCommitRequest,
    state: &ActiveStreamState,
    maximum: u32,
) -> Result<(), VoiceError> {
    if !state.accepting_packets
        || !(MINIMUM_SPEECH_PACKETS..=maximum).contains(&request.packet_count)
    {
        return Err(VoiceError::InvalidStream);
    }
    if usize::try_from(request.packet_count).ok() != Some(state.packets.len())
        || next_contiguous_sequence(&state.packets) != request.packet_count
    {
        return Err(VoiceError::StreamIncomplete);
    }
    let packets = state.packets.values().cloned().collect::<Vec<_>>();
    if request.encoded_bytes != state.encoded_bytes
        || request.packet_sha256 != packet_sha256(&packets)
    {
        return Err(VoiceError::InvalidStream);
    }
    Ok(())
}

fn packet_sha256(packets: &[Vec<u8>]) -> String {
    let mut digest = Sha256::new();
    for (sequence, packet) in packets.iter().enumerate() {
        digest.update(
            u32::try_from(sequence)
                .expect("validated stream sequence fits u32")
                .to_be_bytes(),
        );
        digest.update(
            u16::try_from(packet.len())
                .expect("validated Opus packet length fits u16")
                .to_be_bytes(),
        );
        digest.update(packet);
    }
    format!("{:x}", digest.finalize())
}

fn validate_operation_id(operation_id: &str) -> Result<(), VoiceError> {
    let operation_id = operation_id.trim();
    if operation_id.is_empty() || operation_id.len() > 128 {
        return Err(VoiceError::InvalidOperation);
    }
    Ok(())
}

fn validate_audio(audio: &[u8], maximum: usize) -> Result<(), VoiceError> {
    if audio.len() < MINIMUM_AUDIO_BYTES || audio.len() > maximum || !audio.len().is_multiple_of(2)
    {
        return Err(VoiceError::InvalidAudio);
    }
    Ok(())
}

fn normalize_transcript(text: String) -> Result<String, VoiceError> {
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err(VoiceError::TranscriptionFailed);
    }
    if text.chars().any(|character| {
        character == '\u{fffd}' || (character.is_control() && !character.is_whitespace())
    }) {
        return Err(VoiceError::TranscriptionInvalid);
    }
    Ok(text)
}

/// Credential readiness, independent of installed capabilities or remote reachability.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceReadiness {
    Ready,
    AuthRequired,
    Unavailable,
}

/// Nonblocking snapshot of the provider's existing authentication owner.
#[async_trait::async_trait]
pub trait VoiceReadinessProvider: Send + Sync {
    /// Refresh local credential metadata only; never perform provider network I/O.
    async fn refresh_readiness(&self) {}
    fn readiness(&self) -> VoiceReadiness;
    fn readiness_revision(&self) -> u64 {
        0
    }
}


