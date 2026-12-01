//! Local-owner enrollment and mutually authenticated Station mobile access.

use super::{session_management::{agent_context_for_session, pane_fingerprint, Backend}, AppState};
use crate::discovery::{mobile_service_info, DiscoveryAdvertisement};
use crate::host_identity::{CredentialStore, PlatformCredentialStore};
use anyhow::{ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use polar_identity::signed_identity::NodeIdSignatureVerifier;
use polar_identity::{IdentityKeypair, NodeId, SignatureBytes, SignatureVerifier};
use polar_local_access_contract::{
    LocalExtensionRequestV1, LocalExtensionResponseV1, LocalExtensionResultV1,
};
use polar_pki::{NodeTransportCa, PlaneCertRole, RealmCertificateSigningRequest};
use polar_station_client::mobile::pairing_frames::{
    read_json, read_protected, write_json, write_protected,
};
use polar_station_protocol::{
    mobile_pairing::{MobilePairingExchange, MobileQrInvitation},
    mobile_terminal_wire as terminal_wire, mobile_wire::*,
    ExecutionTarget, HostDescriptor, MobileCatalogResultV1, MobileCatalogSnapshotV1,
    MobileObservedSessionV1, MobileSessionCatalogReadV1, MobileSessionLocatorV1,
    MobileSessionReadScope, MobileStationSessionV1, ProtocolError, SessionKeyV1, SessionLifecycleV1,
    TerminalBridgeFrameV1, TerminalSizeV1,
};
use polar_station_session::{PaneView, SessionBackend, SessionReference, SessionView};
use polar_tmux_core::TmuxSessionBinding;
use polar_station_runtime::services::session_lifecycle::PublishedSession;
use polar_station_store_sqlite::{
    ActiveMobileGrant, HostDatabase, MobileGrantRecord, SqliteMobileGrants,
};
use rand_core::{OsRng, RngCore};
use rustls_pki_types::{pem::PemObject, CertificateDer};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, VecDeque},
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, OnceLock, Weak,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{broadcast, mpsc, watch, Mutex, Semaphore},
    time::{timeout, Instant},
};
use tokio_rustls::{rustls, TlsAcceptor};
use tokio_tungstenite::{
    accept_hdr_async_with_config,
    tungstenite::{
        handshake::server::{ErrorResponse, Request, Response},
        protocol::WebSocketConfig,
        Message,
    },
};
use uuid::Uuid;
use zeroize::Zeroizing;

type MobileSocket = tokio_tungstenite::WebSocketStream<tokio_rustls::server::TlsStream<TcpStream>>;

const OFFER_DURATION: Duration = Duration::from_secs(180);
const HANDSHAKE_DURATION: Duration = Duration::from_secs(10);
const STORE_SERVICE: &str = "com.polarealm.PolarStation.Mobile";
const RETAINED_CATALOGS: usize = 8;

#[derive(Serialize, Deserialize)]
struct StoredIdentity {
    seed: [u8; 32],
    authority: NodeTransportCa,
}

impl Drop for StoredIdentity {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.seed.zeroize();
    }
}

fn load_identity(host_id: &str) -> Result<StoredIdentity> {
    let store = PlatformCredentialStore;
    if let Some(bytes) = store.load(STORE_SERVICE, host_id)? {
        let identity = serde_json::from_str(&Zeroizing::new(bytes))?;
        return Ok(identity);
    }
    let mut seed = Zeroizing::new([0u8; 32]);
    OsRng.fill_bytes(seed.as_mut());
    let signer = IdentityKeypair::from_seed_bytes(&seed);
    let identity = StoredIdentity {
        seed: *seed,
        authority: NodeTransportCa::generate(&signer.node_id().to_hex())?,
    };
    store.save(
        STORE_SERVICE,
        host_id,
        &Zeroizing::new(serde_json::to_string(&identity)?),
    )?;
    Ok(identity)
}

struct Invitation {
    id: Uuid,
    
    deadline: Instant,
    activate_by_ms: i64,
    authorization: MobileAuthorizationV1,
    attempts: AtomicU8,
    status: watch::Sender<MobileOwnerStatusV1>,
    decision: watch::Sender<Option<bool>>,
    canceled: watch::Sender<bool>,
}

enum EnrollmentSecret {
    Code(Zeroizing<String>),
    Qr(MobileQrInvitation),
}

struct RetainedCatalog {
    scope: String,
    rows: Vec<MobileStationSessionV1>,
    snapshot: MobileCatalogSnapshotV1,
}

struct PublishedMobileSession {
    row: MobileStationSessionV1,
    runtime_id: Option<String>,
    observed: Option<MobileObservedSessionV1>,
    original_agent_id: Option<String>,
}

impl PublishedMobileSession {
    fn matches(&self, target: &ExecutionTarget, reference: &str) -> bool {
        let key = &self.row.locator.session_key;
        &key.execution_target == target
            && (key.tmux_session_id == reference || self.runtime_id.as_deref() == Some(reference))
    }
}

#[derive(Default)]
struct CatalogHistory {
    revision: u64,
    retained: VecDeque<RetainedCatalog>,
}

struct ConversationWatch {
    changes: broadcast::Receiver<(String, String)>,
    endpoint: String,
    thread: String,
    grant_revision: u64,
    grant_id: String,
}

impl ConversationWatch {
    async fn changed(&mut self) {
        while let Ok((endpoint, thread)) = self.changes.recv().await {
            if self.endpoint == endpoint && self.thread == thread { break; }
        }
    }
}

enum MobileReply {
    #[cfg(feature = "codex-control")]
    Conversation(Value, ConversationWatch),
    Json(Value),
    Detail(Value, Box<DetailBinding>),
    Catalog(MobileCatalogResultV1),
}

#[derive(Clone)]
struct DetailBinding {
    session: TmuxSessionBinding,
    locator: MobileSessionLocatorV1,
    pane: Option<polar_station_session::SessionReference>,
    grant_id: String,
    grant_revision: u64,
}

#[derive(Clone)]
struct DetailHistory {
    token: Uuid,
    binding: DetailBinding,
    next: Option<MobileTerminalHistoryCursorV1>,
    last: Option<(u32, Vec<u8>)>,
}

struct ResumableHistory {
    expires: Option<Instant>,
    certificate: String,
    detail: DetailHistory,
}

impl ResumableHistory {
    fn budget_bytes(&self) -> usize {
        4096 + self.detail.last.as_ref().map_or(0, |(_, data)| data.len())
    }
}

struct LiveTerminal {
    id: u64,
    offset: u64,
    output: mpsc::Receiver<Vec<u8>>,
    reader: tokio::task::JoinHandle<()>,
    control: Arc<Mutex<(tokio::net::unix::OwnedWriteHalf, TerminalSizeV1)>>,
    reference: polar_station_session::SessionReference,
    writable: bool,
    scroll_mode: MobileScrollMode,
}

impl Drop for LiveTerminal {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

pub(super) struct MobileAccess {
    bind_ip: IpAddr,
    port: u16,
    host: HostDescriptor,
    signer: IdentityKeypair,
    node_id: String,
    server_name: String,
    ca: NodeTransportCa,
    tls: TlsAcceptor,
    grants: SqliteMobileGrants,
    state: OnceLock<Weak<AppState>>,
    invitation: Mutex<Option<Arc<Invitation>>>,
    history: Mutex<CatalogHistory>,
    resumable_history: Mutex<VecDeque<ResumableHistory>>,
    inbox_history: Mutex<VecDeque<(String, Vec<MobileInboxItemV1>)>>,
    cursor_key: Zeroizing<[u8; 32]>,
    slots: Arc<Semaphore>,
    _advertisement: Option<DiscoveryAdvertisement>,
    revocations: broadcast::Sender<()>,
}

impl MobileAccess {
    pub(super) async fn open(
        bind_ip: IpAddr,
        database: HostDatabase,
        host: &HostDescriptor,
    ) -> Result<(Arc<Self>, TcpListener)> {
        let host_id = host.host_id.clone();
        let identity = tokio::task::spawn_blocking(move || load_identity(&host_id)).await??;
        Self::open_with_identity(bind_ip, database, host, identity).await
    }

    async fn open_with_identity(
        bind_ip: IpAddr,
        database: HostDatabase,
        host: &HostDescriptor,
        identity: StoredIdentity,
    ) -> Result<(Arc<Self>, TcpListener)> {
        let signer = IdentityKeypair::from_seed_bytes(&identity.seed);
        let node_id = signer.node_id().to_hex();
        ensure!(
            identity.authority.node_id_hex() == node_id,
            "Station mobile CA identity mismatch"
        );
        let server_name = format!("polar-{}.local", &node_id[..16]);
        let (certificate, key) = identity
            .authority
            .issue_provider_server_cert(&server_name)?;
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(
            identity.authority.cert_der().to_owned(),
        ))?;
        let crypto = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            crypto.clone(),
        )
        .build()?;
        let tls = rustls::ServerConfig::builder_with_provider(crypto)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(verifier)
            .with_single_cert(vec![CertificateDer::from(certificate)], key.into())?;
        let listener = TcpListener::bind((bind_ip, if bind_ip.is_loopback() { 0 } else { MOBILE_SERVICE_PORT })).await?;
        let listener_address = listener.local_addr()?;
        let port = listener_address.port();
        let discovery = (!bind_ip.is_loopback())
            .then(|| {
                advertise(
                    MOBILE_WSS_SERVICE,
                    &node_id[..16],
                    &server_name,
                    listener_address,
                    &[("node_id", node_id.as_str())],
                )
            })
            .and_then(|result| result.map_err(|error| tracing::warn!(%error, "Station mobile discovery unavailable")).ok());
        let mut cursor_key = Zeroizing::new([0u8; 32]);
        OsRng.fill_bytes(cursor_key.as_mut());
        Ok((
            Arc::new(Self {
                bind_ip,
                port,
                host: host.clone(),
                signer,
                node_id,
                server_name,
                ca: identity.authority.clone(),
                tls: TlsAcceptor::from(Arc::new(tls)),
                grants: SqliteMobileGrants::new(database),
                state: OnceLock::new(),
                invitation: Mutex::new(None),
                history: Mutex::default(),
                resumable_history: Mutex::default(),
                inbox_history: Mutex::default(),
                cursor_key,
                slots: Arc::new(Semaphore::new(16)),
                _advertisement: discovery,
                revocations: broadcast::channel(32).0,
            }),
            listener,
        ))
    }

    pub(super) fn attach(&self, state: Weak<AppState>) {
        let _ = self.state.set(state);
    }

    pub(super) async fn serve(self: Arc<Self>, listener: TcpListener) -> Result<()> {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = connections.join_next() => {}
                connection = listener.accept() => {
                    let (stream, _) = connection?;
                    let Ok(slot) = self.slots.clone().try_acquire_owned() else { continue };
                    let access = self.clone();
                    connections.spawn(async move {
                        let _slot = slot;
                        let _ = access.connection(stream).await;
                    });
                }
            }
        }
    }

    async fn connection(&self, stream: TcpStream) -> Result<()> {
        let stream = timeout(HANDSHAKE_DURATION, self.tls.accept(stream)).await??;
        let peer = stream
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|chain| chain.first())
            .context("missing Station mobile client certificate")?;
        let certificate = fingerprint(peer.as_ref());
        let config = WebSocketConfig {
            max_message_size: Some(MOBILE_MAX_MESSAGE_BYTES),
            max_frame_size: Some(MOBILE_MAX_MESSAGE_BYTES),
            ..Default::default()
        };
        let ws = timeout(
            HANDSHAKE_DURATION,
            accept_hdr_async_with_config(stream, upgrade_mobile, Some(config)),
        )
        .await??;
        let mut detail = None;
        let result = self.mobile_messages(ws, &certificate, &mut detail).await;
        if let Some(detail) = detail {
            self.remember_history(&certificate, &detail, Some(Instant::now() + Duration::from_secs(120))).await;
        }
        result
    }

    async fn remember_history(&self, certificate: &str, detail: &DetailHistory, expires: Option<Instant>) {
        if detail.last.is_none() {
            return;
        }
        let now = Instant::now();
        let mut retained = self.resumable_history.lock().await;
        retained.retain(|entry| entry.expires.is_none_or(|expires| expires > now) && entry.detail.token != detail.token);
        retained.push_back(ResumableHistory {
            expires, certificate: certificate.to_owned(), detail: detail.clone(),
        });
        while retained.len() > 32 || retained.iter().map(ResumableHistory::budget_bytes).sum::<usize>() > 512 * 1024 {
            retained.pop_front();
        }
    }

    async fn forget_history(&self, detail: &mut Option<DetailHistory>) {
        if let Some(previous) = detail.take() {
            self.resumable_history.lock().await.retain(|entry| entry.detail.token != previous.token);
        }
    }

    // Wait for the target and the peer concurrently. Keep any pipelined RPCs in wire
    // order. Session sends run separately so an accepted intent still records its receipt.
    async fn while_connected<T>(
        ws: &mut MobileSocket,
        pending: &mut VecDeque<Message>,
        operation: impl std::future::Future<Output = T>,
    ) -> Result<Option<T>> {
        tokio::pin!(operation);
        loop {
            tokio::select! {
                result = &mut operation => return Ok(Some(result)),
                frame = ws.next() => match frame.transpose()? {
                    None | Some(Message::Close(_)) => return Ok(None),
                    Some(Message::Ping(payload)) => {
                        timeout(HANDSHAKE_DURATION, ws.send(Message::Pong(payload))).await??;
                    }
                    Some(Message::Pong(_)) => {}
                    Some(frame) => {
                        ensure!(pending.len() < 8, "too many pipelined Station mobile requests");
                        pending.push_back(frame);
                    }
                }
            }
        }
    }

    async fn mobile_messages(
        &self,
        mut ws: MobileSocket,
        certificate: &str,
        detail: &mut Option<DetailHistory>,
    ) -> Result<()> {
        let mut pending = VecDeque::new();
        let mut terminal: Option<LiveTerminal> = None;
        #[cfg(feature = "codex-control")]
        let mut previous_head = Value::Null;
        let mut conversation_watch: Option<ConversationWatch> = None;
        let mut terminal_revision = 0_u64;
        let mut revocations = self.revocations.subscribe();
        loop {
            let frame = tokio::select! {
                message=async {
                    if let Some(frame) = pending.pop_front() { Some(Ok(frame)) } else { ws.next().await }
                } => {
                    let Some(message) = message else { break };
                    message?
                }
                bytes=async {
                    match &mut terminal {
                        Some(terminal)=>terminal.output.recv().await,
                        None=>std::future::pending().await,
                    }
                } => {
                    if let Some(bytes) = bytes {
                        let live = terminal.as_mut().expect("active Terminal subscription");
                        let size = bytes.len() as u64;
                        let frame = terminal_wire::encode_output(live.id, 1, live.offset, &bytes)?;
                        live.offset += size;
                        timeout(Duration::from_secs(2),ws.send(Message::Binary(frame))).await??;
                        continue;
                    }
                    terminal = None;
                    timeout(HANDSHAKE_DURATION, ws.send(Message::Text(
                        json!({"version":MOBILE_VERSION,"kind":"terminal.retired"}).to_string()
                    ))).await??;
                    continue;
                }
                _=async {
                    match conversation_watch.as_mut() {
                        Some(watch) => watch.changed().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let watch = conversation_watch.take().expect("armed conversation watch");
                    let grant = self.mobile_grant(certificate).await.map_err(|_| anyhow::anyhow!("grant revoked"))?;
                    if grant.revision != watch.grant_revision || grant.grant_id != watch.grant_id { break; }
                    timeout(HANDSHAKE_DURATION, ws.send(Message::Text(
                        json!({"version":MOBILE_VERSION,"kind":"conversation.changed"}).to_string()
                    ))).await??;
                    continue;
                }
                _=revocations.recv() => {
                    let grants=self.grants.clone();
                    let peer=certificate.to_owned();
                    if tokio::task::spawn_blocking(move||grants.lookup(&peer,now_ms())).await??.is_none() {
                        *detail = None;
                        self.resumable_history.lock().await.retain(|entry| entry.certificate != certificate);
                        let _=timeout(HANDSHAKE_DURATION,ws.close(None)).await;
                        break;
                    }
                    continue;
                }
                _=tokio::time::sleep(Duration::from_secs(30)) => {
                    timeout(HANDSHAKE_DURATION,ws.send(Message::Ping(Vec::new()))).await??;
                    continue;
                }
            };
            let json = match frame {
                Message::Binary(frame) => {
                    if matches!(frame.first(), Some(&terminal_wire::DETAIL | &terminal_wire::DETAIL_AUTO | &terminal_wire::DETAIL_CLOSE)) {
                        conversation_watch = None;
                    }
                    let operation = self.compact_terminal(certificate, &mut terminal, detail, &frame);
                    let Some(response) = Self::while_connected(&mut ws, &mut pending, operation).await? else { break };
                    let bytes = match response {
                        Ok(reply) => reply,
                        Err(error) => {
                            let revoked = error.code == "grant_revoked";
                            let bytes = terminal_wire::encode_error(&error)?;
                            if revoked {
                                *detail = None;
                                self.resumable_history.lock().await.retain(|entry| entry.certificate != certificate);
                                timeout(HANDSHAKE_DURATION, ws.send(Message::Binary(bytes))).await??;
                                break;
                            }
                            bytes
                        }
                    };
                    timeout(HANDSHAKE_DURATION, ws.send(Message::Binary(bytes))).await??;
                    continue;
                }
                Message::Text(text) => text,
                Message::Ping(bytes) => {
                    ws.send(Message::Pong(bytes)).await?;
                    continue;
                }
                Message::Pong(_) => continue,
                Message::Close(_) => break,
                _ => anyhow::bail!("unsupported Station mobile frame"),
            };
            let request: MobileRpcRequestV1 = serde_json::from_str(&json)?;
            ensure!(
                request.version == MOBILE_VERSION
                    && request.request_id.len() <= 128
                    && !request.request_id.is_empty(),
                "invalid Station mobile request"
            );
            let response = match request.method.as_str() {
                MOBILE_TERMINAL_OPEN_METHOD => {
                    conversation_watch = None;
                    terminal = None;
                    terminal_revision = terminal_revision
                        .checked_add(1)
                        .context("Terminal subscriptions exhausted")?;
                    let opening = self.open_terminal(certificate, &request, terminal_revision, detail.as_ref().map(|detail| &detail.binding));
                    let Some(response) = Self::while_connected(&mut ws, &mut pending, opening).await? else { break };
                    match response {
                        Ok(live) => {
                            let size = live.control.lock().await.1;
                            let writable = live.writable;
                            let scroll_mode = live.scroll_mode;
                            terminal = Some(live);
                            Ok(MobileReply::Json(
                                json!({"subscription_id":terminal_revision,"generation":1,"columns":size.columns,"rows":size.rows,"writable":writable,"scroll_mode":scroll_mode}),
                            ))
                        }
                        Err(error) => Err(error),
                    }
                }
                MOBILE_TERMINAL_CLOSE_METHOD => {
                    terminal = None;
                    Ok(MobileReply::Json(Value::Null))
                }
                MOBILE_TERMINAL_INPUT_METHOD if request.params["event"].get("scroll").is_some() =>
                    Err(ProtocolError::new("invalid_request", "Station scrolling uses a binary input frame", false)),
                MOBILE_TERMINAL_RESIZE_METHOD | MOBILE_TERMINAL_INPUT_METHOD => {
                    let operation = self.live_control(certificate, terminal.as_ref(), &request);
                    let Some(response) = Self::while_connected(&mut ws, &mut pending, operation).await? else { break };
                    response.map(MobileReply::Json)
                }
                MOBILE_OPEN_METHOD | MOBILE_SNAPSHOT_METHOD | MOBILE_CONVERSATION_METHOD | MOBILE_RECEIPT_METHOD => {
                    let read = self.dispatch(certificate, &request);
                    let Some(response) = Self::while_connected(&mut ws, &mut pending, read).await? else { break };
                    response
                }
                _ => self.dispatch(certificate, &request).await,
            };
            let reply = match response {
                #[cfg(feature = "codex-control")]
                Ok(MobileReply::Conversation(mut value, watch)) => {
                    if value["unchanged"] != true {
                        let old = std::mem::replace(&mut previous_head, value.clone());
                        compact_conversation_head(&mut value, &old, request.params["if_fingerprint"].as_str());
                    }
                    conversation_watch = Some(watch);
                    MobileRpcResultV1::Result(value)
                }
                Ok(MobileReply::Json(result) | MobileReply::Detail(result, _)) => MobileRpcResultV1::Result(result),
                Ok(MobileReply::Catalog(catalog)) => {
                    let frame = catalog
                        .encode_binary(&request.request_id)
                        .context("Invalid Station catalog response")?;
                    timeout(HANDSHAKE_DURATION, ws.send(Message::Binary(frame))).await??;
                    continue;
                }
                Err(error) => MobileRpcResultV1::Error(error),
            };
            let revoked =
                matches!(&reply, MobileRpcResultV1::Error(error) if error.code == "grant_revoked");
            let wire = serde_json::to_string(&MobileRpcResponseV1 {
                version: MOBILE_VERSION,
                request_id: request.request_id,
                payload: reply,
            })?;
            ensure!(
                wire.len() <= MOBILE_MAX_MESSAGE_BYTES,
                "Station mobile response too large"
            );
            timeout(HANDSHAKE_DURATION, ws.send(Message::Text(wire))).await??;
            if revoked {
                *detail = None;
                self.resumable_history.lock().await.retain(|entry| entry.certificate != certificate);
                break;
            }
        }
        Ok(())
    }

    async fn compact_terminal(
        &self, certificate: &str, live: &mut Option<LiveTerminal>, detail: &mut Option<DetailHistory>,
        frame: &[u8],
    ) -> Result<Vec<u8>, ProtocolError> {
        let invalid = || ProtocolError::new("invalid_request", "Invalid Station terminal request", false);
        let (&tag, body) = frame.split_first().ok_or_else(invalid)?;
        if tag == terminal_wire::DETAIL_CLOSE && body.is_empty() {
            self.forget_history(detail).await;
            *live = None;
            return Ok(vec![terminal_wire::DETAIL_CLOSED]);
        }
        if matches!(tag, terminal_wire::DETAIL | terminal_wire::DETAIL_AUTO) {
            let input = terminal_wire::DetailRequest::decode(body, &self.node_id, tag == terminal_wire::DETAIL_AUTO).map_err(|_| invalid())?;
            let request = MobileRpcRequestV1 {
                version: MOBILE_VERSION, request_id: "detail".into(), method: MOBILE_OPEN_METHOD.into(),
                params: json!({"locator": input.locator, "screen": {"if_revision": input.if_revision, "conversation_first": input.conversation_first}}),
            };
            let MobileReply::Detail(mut reply, binding) = self.dispatch(certificate, &request).await? else {
                return Err(unavailable());
            };
            let resume = if let Some(token) = input.resume {
                let mut retained = self.resumable_history.lock().await;
                let now = Instant::now();
                retained.retain(|entry| entry.expires.is_none_or(|expires| expires > now));
                if detail.as_ref().is_some_and(|current| current.token == token && detail_binding_matches(&current.binding, &binding)) {
                    detail.take()
                } else {
                    let index = retained.iter().position(|entry| {
                        entry.certificate == certificate && entry.detail.token == token
                            && detail_binding_matches(&entry.detail.binding, &binding)
                    });
                    index.and_then(|index| retained.remove(index)).map(|entry| {
                        let mut restored = entry.detail;
                        // A concurrent connection can still be shutting down. Its
                        // old token must not overwrite the new connection's cursor.
                        restored.token = polar_identity::generation::new_uuid_v7();
                        restored
                    })
                }
            } else { None };
            let resumed = resume.is_some();
            let current = resume.unwrap_or(DetailHistory {
                token: polar_identity::generation::new_uuid_v7(), binding: *binding, next: None, last: None,
            });
            if live.as_ref().is_some_and(|live| Some(&live.reference) != current.binding.pane.as_ref()) {
                *live = None;
            }
            reply["history_resume"] = json!(current.token);
            if let Some(pane) = &current.binding.pane {
                let identity = serde_json::to_vec(&(&current.binding.grant_id, current.binding.grant_revision, pane))
                    .map_err(|_| unavailable())?;
                reply["history_scope"] = json!(fingerprint(&identity));
            }
            if input.resume.is_some() && !resumed {
                reply["history_expired"] = json!(true);
            }
            self.forget_history(detail).await;
            self.remember_history(certificate, &current, None).await;
            *detail = Some(current);
            return terminal_wire::encode_detail_reply(reply).map_err(|_| unavailable());
        }

        let current = detail.as_mut().ok_or_else(history_expired)?;
        let state = self.state.get().and_then(Weak::upgrade).ok_or_else(unavailable)?;
        let grant = self.mobile_grant(certificate).await?;
        if grant.grant_id != current.binding.grant_id || grant.revision != current.binding.grant_revision {
            return Err(revoked());
        }
        let permission: MobileAuthorizationV1 = serde_json::from_str(&grant.authorization).map_err(|_| revoked())?;
        if !permission.validate() || !permission.read.contains(&current.binding.locator.session_key.execution_target) {
            return Err(denied());
        }
        let backend = Backend { state: state.as_ref().clone() };
        if tag == terminal_wire::HISTORY {
            let (page, digest) = terminal_wire::decode_history_request(body).map_err(|_| invalid())?;
            let reply = serve_history(&backend, current, page).await?;
            self.remember_history(certificate, current, None).await;
            return Ok(if digest.is_some_and(|digest| terminal_wire::history_digest(&reply) == digest) {
                vec![terminal_wire::HISTORY_UNCHANGED]
            } else { reply });
        }

        let input = terminal_wire::ScrollRequest::decode(tag, body).map_err(|_| invalid())?;
        let live = live.as_ref().ok_or_else(history_expired)?;
        let pane = current.binding.pane.as_ref().ok_or_else(history_expired)?;
        if &live.reference != pane || !live.writable || !permission.write.contains(&current.binding.locator.session_key.execution_target) {
            return Err(denied());
        }
        let event = MobileTerminalEventV1::Scroll {
            steps: input.steps, column: input.column, row: input.row, mode: input.mode,
        };
        let size = live.control.lock().await.1;
        if !(1..=size.columns).contains(&input.column) || !(1..=size.rows).contains(&input.row) {
            return Err(ProtocolError::new("invalid_input", "Invalid terminal scroll point", false));
        }
        let applied = apply_live_input(&backend, live, event).await?;
        if let MobileTerminalInputResultV1::ModeChanged(mode) = applied {
            return Ok(vec![terminal_wire::SCROLL_MODE, mode as u8]);
        }
        if matches!(applied, MobileTerminalInputResultV1::History) {
            if let Some(page) = input.page {
                let reply = serve_history(&backend, current, page).await?;
            self.remember_history(certificate, current, None).await;
            return Ok(reply);
            }
            Ok(vec![terminal_wire::SCROLL_HISTORY])
        } else {
            Ok(vec![terminal_wire::SCROLL_APPLIED])
        }
    }

    async fn mobile_grant(&self, certificate: &str) -> Result<ActiveMobileGrant, ProtocolError> {
        let grants = self.grants.clone();
        let certificate = certificate.to_owned();
        tokio::task::spawn_blocking(move || grants.lookup(&certificate, now_ms()))
            .await.map_err(|_| unavailable())?.map_err(|_| unavailable())?.ok_or_else(revoked)
    }

    async fn live_control(&self, certificate: &str, terminal: Option<&LiveTerminal>, request: &MobileRpcRequestV1) -> Result<Value, ProtocolError> {
        let live = terminal.ok_or_else(unavailable)?;
        if !live.writable { return Err(denied()); }
        let grants = self.grants.clone();
        let certificate = certificate.to_owned();
        let grant = tokio::task::spawn_blocking(move || grants.lookup(&certificate, now_ms()))
            .await.map_err(|_| unavailable())?.map_err(|_| unavailable())?.ok_or_else(revoked)?;
        let authorization: MobileAuthorizationV1 = serde_json::from_str(&grant.authorization).map_err(|_| unavailable())?;
        if !authorization.validate() || !authorization.write.iter().any(|target| target.as_str() == live.reference.target_id) { return Err(denied()); }
        if request.method == MOBILE_TERMINAL_RESIZE_METHOD {
            let input: MobileTerminalResizeV1 = params(request)?;
            if live.id != input.subscription_id || input.size.validate().is_err() { return Err(denied()); }
            let mut control = live.control.lock().await;
            if control.1 != input.size {
                crate::local_ipc::write_terminal_bridge_frame(&mut control.0, &TerminalBridgeFrameV1::Resize(input.size))
                    .await.map_err(|_| unavailable())?;
                control.1 = input.size;
            }
        } else {
            let input: MobileTerminalInputV1 = params(request)?;
            if live.id != input.subscription_id { return Err(denied()); }
            let state = self.state.get().and_then(Weak::upgrade).ok_or_else(unavailable)?;
            let backend = Backend { state: state.as_ref().clone() };
            return Ok(json!(apply_live_input(&backend, live, input.event).await?));
        }
        Ok(Value::Null)
    }

    async fn open_terminal(
        &self,
        certificate: &str,
        request: &MobileRpcRequestV1,
        id: u64,
        detail: Option<&DetailBinding>,
    ) -> Result<LiveTerminal, ProtocolError> {
        use crate::host::terminal_runtime::{serve_mobile_bridge, TerminalServices};
        use polar_station_protocol::{PaneContentBindingV1, TerminalBridgeHelloV1};
        let certificate = certificate.to_owned();
        let grants = self.grants.clone();
        let grant = tokio::task::spawn_blocking(move || grants.lookup(&certificate, now_ms()))
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())?
            .ok_or_else(revoked)?;
        let allowed: MobileAuthorizationV1 =
            serde_json::from_str(&grant.authorization).map_err(|_| unavailable())?;
        let detail = detail.ok_or_else(history_expired)?;
        if detail.grant_id != grant.grant_id || detail.grant_revision != grant.revision {
            return Err(revoked());
        }
        let locator = &detail.locator;
        let MobileTerminalOpenV1 { size } = params(request)?;
        let target = &locator.session_key.execution_target;
        if !allowed.validate()
            || !allowed.read.contains(target)
            || locator.host_node_id != self.node_id || size.validate().is_err()
        {
            return Err(denied());
        }
        let state = self
            .state
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(unavailable)?;
        let (mut row, session, revision, epoch) = self.selected_session(&state, locator).await?;
        if detail.session != session { return Err(history_expired()); }
        let reference = self.bind_input_pane(&state, &mut row, &session, revision, &epoch).await?;
        if detail.pane.as_ref().is_some_and(|bound| bound != &reference) {
            return Err(history_expired());
        }
        let bound_reference = row.input_pane().ok_or_else(unavailable)?.reference.clone();
        let writable = allowed.write.contains(target);
        let (serving, mobile) = tokio::net::UnixStream::pair().map_err(|_| unavailable())?;
        let (mut reading, writing) = mobile.into_split();
        let control = Arc::new(Mutex::new((writing, size)));
        let hello = TerminalBridgeHelloV1 {
            portable_binding_version: None,
            protocol_version: polar_station_protocol::PROTOCOL_VERSION,
            session_runtime_api_version: polar_station_protocol::SESSION_RUNTIME_API_VERSION,
            recovery_feedback: false,
            initial_content_generation: 1,
            consumer_id: format!("mobile-{}", polar_identity::generation::new_uuid_v7()),
            consumer_generation: 1,
            terminal_size: size,
            terminal_type: "xterm-256color".into(),
            locale: None,
            initial_binding: Some(PaneContentBindingV1 {
                execution_target: target.clone(),
                tmux_session_id: row.session_id.clone(),
                source: None,
            }),
        };
        let services = TerminalServices {
            targets: state.targets.clone(),
            ssh_connections: state.ssh_connections.clone(),
            session_lifecycle: state.session_lifecycle.clone(),
            sessions: state.sessions.clone(),
            terminal_consumers: state.terminal_consumers.clone(),
        };
        tokio::spawn(async move {
            if let Err(error) = serve_mobile_bridge(serving, services, hello, bound_reference, writable).await {
                tracing::debug!(%error, "Station mobile terminal detached");
            }
        });
        let (send, output) = mpsc::channel(16);
        let initial_control = control.clone();
        let reader = tokio::spawn(async move {
            let mut focused = false;
            while let Ok(Some(frame)) =
                crate::local_ipc::read_terminal_bridge_frame(&mut reading).await
            {
                match frame {
                    TerminalBridgeFrameV1::Output(bytes) => {
                        for chunk in bytes.chunks(MOBILE_TERMINAL_CHUNK) {
                            if send.try_send(chunk.to_vec()).is_err() {
                                return;
                            }
                        }
                    }
                    TerminalBridgeFrameV1::Status(status) if writable && !focused && status.lifecycle == polar_station_protocol::TerminalConsumerLifecycleV1::Ready => {
                        let mut control = initial_control.lock().await;
                        let size = control.1;
                        if crate::local_ipc::write_terminal_bridge_frame(&mut control.0, &TerminalBridgeFrameV1::Focus { focused: true, binding_generation: 1, size }).await.is_err() {
                            break;
                        }
                        focused = true;
                    }
                    TerminalBridgeFrameV1::Status(status)
                        if !matches!(
                            status.lifecycle,
                            polar_station_protocol::TerminalConsumerLifecycleV1::Connecting
                                | polar_station_protocol::TerminalConsumerLifecycleV1::Ready
                        ) =>
                    {
                        break
                    }
                    _ => {}
                }
            }
        });
        let scroll_mode = Backend { state: state.as_ref().clone() }
            .mobile_terminal_scroll_mode(&reference).await.unwrap_or(MobileScrollMode::History);
        Ok(LiveTerminal {
            id,
            offset: 0,
            output,
            reader,
            control,
            reference,
            writable,
            scroll_mode,
        })
    }

    async fn dispatch(
        &self,
        certificate: &str,
        request: &MobileRpcRequestV1,
    ) -> Result<MobileReply, ProtocolError> {
        if request.method == MOBILE_ACTIVATE_METHOD {
            let grants = self.grants.clone();
            let certificate = certificate.to_owned();
            let input: MobileActivationV1 = params(request)?;
            let id = input.offer_id;
            let grant = tokio::task::spawn_blocking(move || {
                grants.activate(&id.to_string(), &certificate, now_ms())
            })
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())?
            .ok_or_else(revoked)?;
            if let Some(invite) = self
                .invitation
                .lock()
                .await
                .as_ref()
                .filter(|invite| invite.id == id)
            {
                invite
                    .status
                    .send_replace(MobileOwnerStatusV1::Activated { offer_id: id });
            }
            return Ok(MobileReply::Json(
                json!({
                    "grant_id": grant.grant_id,
                    "grant_revision": grant.revision,
                    "addresses": pairing_addresses(self.bind_ip, self.port),
                }),
            ));
        }
        let grant = self.mobile_grant(certificate).await?;
        let permission: MobileAuthorizationV1 =
            serde_json::from_str(&grant.authorization).map_err(|_| unavailable())?;
        if !permission.validate() {
            return Err(revoked());
        }
        if request.method == MOBILE_ADDRESSES_METHOD {
            return Ok(MobileReply::Json(json!(pairing_addresses(self.bind_ip, self.port))));
        }
        let state = self
            .state
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(unavailable)?;
        let backend = Backend {
            state: state.as_ref().clone(),
        };
        match request.method.as_str() {
            MOBILE_LIST_METHOD => {
                self.list(&state, &grant, &permission.read, params(request)?)
                    .await
                    .map(MobileReply::Catalog)
            }
            MOBILE_DESKTOP_TABS_METHOD => self
                .desktop_tabs(&state, &permission.read, params(request)?)
                .await
                .map(MobileReply::Json),
            MOBILE_INBOX_METHOD => self
                .inbox(&state, &grant, &permission, params(request)?)
                .await
                .and_then(|page| serde_json::to_value(page).map_err(|_| unavailable()))
                .map(MobileReply::Json),
            MOBILE_INBOX_DETAIL_METHOD => state
                .inbox
                .mobile_notice_detail(&self.node_id, &permission.read, params(request)?)
                .await
                .and_then(|detail| serde_json::to_value(detail).map_err(|_| unavailable()))
                .map(MobileReply::Json),
            MOBILE_RECEIPT_METHOD => {
                let receipt: MobileSubmissionReceiptV1 = params(request)?;
                let target = &receipt.locator.session_key.execution_target;
                if receipt.locator.validate().is_err()
                    || receipt.locator.host_node_id != self.node_id
                    || !permission.read.contains(target)
                {
                    return Err(denied());
                }
                let principal = submission_principal(&grant, &receipt.locator);
                if let Some(state) = backend
                    .mobile_delivery_state(&principal, target.as_str(), &receipt.intent_id)
                    .await
                {
                    return Ok(MobileReply::Json(
                        json!({"state":state,"intent_id":receipt.intent_id}),
                    ));
                }
                #[cfg(feature = "codex-control")]
                if let Ok(polar_station_protocol::CodexResultV1::Receipt {
                    receipt: Some(saved),
                }) = self
                    .codex(
                        &state,
                        &principal,
                        polar_station_protocol::CodexCommandV1::GetReceipt {
                            intent_id: receipt.intent_id.clone(),
                        },
                    )
                    .await
                {
                    let status = if saved.status == polar_station_protocol::CodexSubmissionStatusV1::Rejected {
                        "failed_before_write"
                    } else if saved.clear_input {
                        "accepted"
                    } else {
                        "delivery_unknown"
                    };
                    return Ok(MobileReply::Json(
                        json!({"state":status,"intent_id":receipt.intent_id,"turn_id":saved.turn_id}),
                    ));
                }
                Ok(MobileReply::Json(
                    json!({"state":"delivery_unknown","intent_id":receipt.intent_id}),
                ))
            }
            MOBILE_OPEN_METHOD | MOBILE_SNAPSHOT_METHOD | MOBILE_SEND_METHOD | MOBILE_CONVERSATION_METHOD => {
                let started = Instant::now();
                let (locator, submission, screen_request, conversation) = match request.method.as_str() {
                    MOBILE_SEND_METHOD => {
                        let input: MobileSubmitV1 = params(request)?;
                        (input.locator.clone(), Some(input), None, None)
                    }
                    MOBILE_CONVERSATION_METHOD => {
                        let input: MobileConversationReadV1 = params(request)?;
                        (input.locator, None, None, Some((input.before, input.if_fingerprint, input.watch)))
                    }
                    _ => {
                        let input: MobileSessionOpenV1 = params(request)?;
                        (input.locator, None, input.screen, None)
                    }
                };
                if locator.host_node_id != self.node_id
                    || !permission
                        .read
                        .contains(&locator.session_key.execution_target)
                {
                    return Err(denied());
                }
                let (mut entry, session, revision, epoch) = self.selected_session(&state, &locator).await?;
                if let Some((before, if_fingerprint, watch)) = conversation {
                    let first_page = before.is_none();
                    #[cfg(not(feature = "codex-control"))]
                    { let _ = (before, if_fingerprint, first_page, watch); return Err(unavailable()); }
                    #[cfg(feature = "codex-control")]
                    {
                        let binding = backend.original_codex_binding(&entry).await?;
                        let service = state.codex.as_ref().ok_or_else(unavailable)?;
                        let watch = (watch && first_page).then(|| ConversationWatch {
                            changes: service.subscribe_conversation_changes(), endpoint: binding.endpoint_id.clone(),
                            thread: binding.thread_id.clone(), grant_revision: grant.revision, grant_id: grant.grant_id.clone(),
                        });
                        let mut page = service.read_conversation(&binding, before).await
                            .map_err(|code| ProtocolError::new(code, "Could not read the original Codex conversation", true))?;
                        let (current_entry, current_session, current_revision, _) = self.selected_session(&state, &locator).await?;
                        if session != current_session || revision != current_revision || backend.original_codex_binding(&current_entry).await? != binding {
                            return Err(changed_session());
                        }
                        let current = self.mobile_grant(certificate).await?;
                        if current.grant_id != grant.grant_id || current.revision != grant.revision {
                            return Err(revoked());
                        }
                        if first_page {
                            let version = fingerprint(&serde_json::to_vec(&page).map_err(|_| unavailable())?);
                            if Some(version.as_str()) == if_fingerprint.as_deref() {
                                page.parts.clear();
                                page.next = None;
                                page.unchanged = true;
                            }
                            page.fingerprint = Some(version);
                        }
                        tracing::info!(target: "polar_station_operation", component="Mobile", event="conversation_page_ready",
                            elapsed_ms=started.elapsed().as_millis() as u64, first_page);
                        let mut value = serde_json::to_value(page).map_err(|_| unavailable())?;
                        if let Some(watch) = watch {
                            value["activity"] = json!(service.conversation_activity(&binding).await);
                            return Ok(MobileReply::Conversation(value, watch));
                        }
                        return Ok(MobileReply::Json(value));
                    }
                }
                let conversation_revision = backend.bound_conversation_revision(&entry).await;
                let conversation = conversation_revision.is_some();
                let conversation_only = conversation && request.method == MOBILE_OPEN_METHOD
                    && screen_request.as_ref().is_none_or(|screen| screen.conversation_first);
                let pane = if conversation_only {
                    None
                } else {
                    Some(self.bind_input_pane(&state, &mut entry, &session, revision, &epoch).await?)
                };
                if request.method == MOBILE_SNAPSHOT_METHOD {
                    let pane = entry.input_pane().ok_or_else(unavailable)?;
                    let raw = backend.mobile_screen(&pane.reference).await?;
                    return Ok(MobileReply::Json(screen_snapshot(&raw)));
                }
                if let Some(send) = submission {
                    if !permission
                        .write
                        .contains(&send.locator.session_key.execution_target)
                    {
                        return Err(denied());
                    }
                    return self
                        .submit(&state, &backend, &grant, &entry, send)
                        .await
                        .map(MobileReply::Json);
                }
                let lifecycle = state.sessions.session_lifecycle(&locator.session_key).await.unwrap_or(SessionLifecycleV1::Ready);
                let mut row = session_summary_with_lifecycle(locator.clone(), &entry, lifecycle);
                row.preview = entry
                    .agent
                    .as_ref()
                    .and_then(|agent| agent.preview.as_deref())
                    .map(|text| bounded(text, 192));
                let terminal = conversation_only || entry.input_pane().is_some();
                let reply = terminal
                    && permission
                        .write
                        .contains(&locator.session_key.execution_target);
                let mut result = json!({"session":row,"capabilities":{"terminal":terminal,"reply":reply,"conversation":conversation},
                    "conversation_revision":conversation_revision});
                if let (Some(screen_request), Some(pane)) = (screen_request.as_ref(), entry.input_pane()) {
                    if !conversation || !screen_request.conversation_first {
                        match backend.mobile_screen(&pane.reference).await {
                            Ok(raw) => {
                                let screen = screen_snapshot(&raw);
                                if screen["revision"].as_str() != screen_request.if_revision.as_deref() {
                                    result["screen"] = screen;
                                }
                            }
                            Err(error) => result["screen_error"] = json!(error.message),
                        }
                    }
                }
                tracing::info!(target: "polar_station_operation", component="Mobile", event="session_detail_ready",
                    elapsed_ms=started.elapsed().as_millis() as u64, conversation_only);
                Ok(MobileReply::Detail(result, Box::new(DetailBinding {
                    locator, pane, session,
                    grant_id: grant.grant_id, grant_revision: grant.revision,
                })))
            }
            _ => Err(ProtocolError::new(
                "method_not_allowed",
                "Unknown Station mobile method",
                false,
            )),
        }
    }

    async fn inbox(
        &self,
        state: &AppState,
        grant: &ActiveMobileGrant,
        permission: &MobileAuthorizationV1,
        input: MobileInboxReadV1,
    ) -> Result<MobileInboxPageV1, ProtocolError> {
        if input.since.as_ref().is_some_and(|cursor| cursor.len() != 64) {
            return Err(ProtocolError::new("invalid_request", "Invalid Inbox cursor", false));
        }
        use polar_station_protocol::{
            InboxApiV1, InboxCommandV1, InboxRequestEnvelopeV1, InboxResultV1, PROTOCOL_VERSION,
        };
        let page = state
            .inbox
            .dispatch(InboxRequestEnvelopeV1 {
                protocol_version: PROTOCOL_VERSION,
                api: InboxApiV1::InboxV1,
                request_id: polar_identity::generation::new_uuid_v7().to_string(),
                command: InboxCommandV1::GetPage {
                    before_created_at_ms: None,
                    limit: 200,
                },
            })
            .await;
        let InboxResultV1::Page { page } = page.result else {
            return Err(unavailable());
        };
        let feed = state.sessions.snapshot().await;
        let catalog = self.published_catalog(state, &permission.read, &feed).await;
        let mut records = Vec::new();
        for record in page
            .overview
            .records
            .into_iter()
            .filter(|record| {
                permission
                    .read
                    .iter()
                    .any(|target| target.as_str() == record.execution_target_id)
            })
        {
            let id = format!("{}/{}", self.node_id, record.id);
            if input.before.as_ref().is_some_and(|before|
                (record.created_at_ms, id.as_str()) >= (before.created_at_ms, before.id.as_str())
            ) {
                continue;
            }
            if let Some(key) = &record.session {
                if key.execution_target.as_str() != record.execution_target_id {
                    continue;
                }
                let mut candidates = catalog.iter().filter(|session| session.matches(&key.execution_target, &key.tmux_session_id));
                let Some(entry) = candidates.next().filter(|_| candidates.next().is_none()) else { continue };
                let Some(item) = mobile_inbox_item(entry, &record, id) else { continue };
                records.push(item);
            }
        }
        records.sort_by(|left, right|
            (right.created_at_ms, right.id.as_str()).cmp(&(left.created_at_ms, left.id.as_str())));
        let more = records.len() > 20;
        records.truncate(20);
        let next = records.last().filter(|_| more).map(|last| MobileInboxPositionV1 {
            id: last.id.clone(), created_at_ms: last.created_at_ms,
        });
        if input.before.is_some() {
            return Ok(MobileInboxPageV1 { items: records, removed: Vec::new(), next, cursor: None, replace: true });
        }
        let scope_key = format!("{}:{}:", grant.grant_id, grant.revision);
        let encoded = serde_json::to_vec(&records).map_err(|_| unavailable())?;
        let cursor = fingerprint(&[scope_key.as_bytes(), &encoded].concat());
        let scoped_cursor = format!("{scope_key}{cursor}");
        let mut retained = self.inbox_history.lock().await;
        let previous = input.since.as_ref().and_then(|since| {
            retained.iter().find(|(key, _)| key == &format!("{scope_key}{since}")).map(|(_, rows)| rows)
        });
        let replace = previous.is_none();
        let items = records.iter().filter(|row| previous.is_none_or(|old| !old.contains(row))).cloned().collect();
        let removed = previous.into_iter().flatten().filter(|row| {
            !records.iter().any(|new| new.id == row.id)
        }).map(|row| row.id.clone()).collect();
        if !retained.iter().any(|(key, _)| key == &scoped_cursor) {
            retained.push_back((scoped_cursor, records));
            if retained.len() > RETAINED_CATALOGS {
                retained.pop_front();
            }
        }
        Ok(MobileInboxPageV1 { items, removed, next, cursor: Some(cursor), replace })
    }

    async fn submit(
        &self,
        state: &AppState,
        backend: &Backend,
        grant: &ActiveMobileGrant,
        entry: &polar_station_session::SessionView,
        input: MobileSubmitV1,
    ) -> Result<Value, ProtocolError> {
        use polar_station_input::generic::{Destination, GenericDrafts, Submission};
        let principal = submission_principal(grant, &input.locator);
        let destination = if entry.kind == "codex_plane" {
            #[cfg(feature = "codex-control")]
            {
                Destination::Codex(backend.original_codex_binding(entry).await?)
            }
            #[cfg(not(feature = "codex-control"))]
            {
                return Err(unavailable());
            }
        } else {
            Destination::Terminal(
                entry
                    .input_pane()
                    .ok_or_else(unavailable)?
                    .reference
                    .clone(),
            )
        };
        let invalid = |reason: String| ProtocolError::new("input_unavailable", &reason, false);
        let mut draft = GenericDrafts::default();
        let view = draft
            .observe(
                "mobile".into(),
                "session".into(),
                "mobile-submission".into(),
                destination,
            )
            .map_err(invalid)?;
        let view = draft.edit(&view.lease, input.text).map_err(invalid)?;
        match draft
            .prepare(&view.lease, input.intent_id, true)
            .map_err(invalid)?
        {
            Submission::Terminal(request) => {
                let receipt = backend
                    .send(&principal, request)
                    .await
                    .map_err(|_| unavailable())?;
                Ok(json!({"state":receipt.state,"intent_id":receipt.intent_id}))
            }
            Submission::Codex { command, .. } => {
                #[cfg(feature = "codex-control")]
                {
                    use polar_station_protocol::CodexResultV1;
                    match self.codex(state, &principal, command).await? {
                        CodexResultV1::Receipt {
                            receipt: Some(receipt),
                        } => {
                            let status = if receipt.status == polar_station_protocol::CodexSubmissionStatusV1::Rejected {
                                "failed_before_write"
                            } else if receipt.clear_input {
                                "accepted"
                            } else {
                                "delivery_unknown"
                            };
                            Ok(json!({"state":status,"intent_id":receipt.intent_id,"turn_id":receipt.turn_id}))
                        }
                        _ => Err(unavailable()),
                    }
                }
                #[cfg(not(feature = "codex-control"))]
                {
                    let _ = (state, command);
                    Err(unavailable())
                }
            }
        }
    }

    #[cfg(feature = "codex-control")]
    async fn codex(
        &self,
        state: &AppState,
        principal: &str,
        command: polar_station_protocol::CodexCommandV1,
    ) -> Result<polar_station_protocol::CodexResultV1, ProtocolError> {
        let service = state.codex.as_ref().ok_or_else(unavailable)?;
        let request = polar_station_protocol::CodexRequestEnvelopeV1 {
            protocol_version: polar_station_protocol::PROTOCOL_VERSION,
            api: polar_station_protocol::CodexApiV1::CodexV1,
            request_id: polar_identity::generation::new_uuid_v7().to_string(),
            owner_host_id: self.host.host_id.clone(),
            command,
        };
        Ok(service.dispatch(principal, true, request).await.result)
    }

    async fn desktop_tabs(
        &self,
        state: &AppState,
        allowed: &BTreeSet<ExecutionTarget>,
        input: MobileDesktopTabsReadV1,
    ) -> Result<Value, ProtocolError> {
        use polar_station_protocol::{
            WorkspaceApiV1, WorkspaceCommandV1, WorkspaceRequestEnvelopeV1,
            WorkspaceResultV1, WorkspaceScopeV1, PROTOCOL_VERSION,
        };
        let offset = input.cursor.as_ref().map_or(0, |cursor| cursor.offset);
        let reply = state.frontends.relay_workspace(
            state.host.platform,
            WorkspaceRequestEnvelopeV1 {
                protocol_version: PROTOCOL_VERSION,
                api: WorkspaceApiV1::WorkspaceV1,
                request_id: polar_identity::generation::new_uuid_v7().to_string(),
                scope: WorkspaceScopeV1::Catalog,
                expected_catalog_revision: None,
                expected_workspace_revision: None,
                command: WorkspaceCommandV1::GetSessionTabs { offset },
            },
        ).await;
        let WorkspaceResultV1::SessionTabs { projection } = reply.result else {
            return Err(ProtocolError::new(
                "desktop_workspace_unavailable",
                "Open Polar Station on the desktop and try again",
                true,
            ));
        };
        if input.cursor.as_ref().is_some_and(|cursor| {
            cursor.revision != reply.revision || cursor.workspace_id != projection.workspace_id
        }) {
            return Err(ProtocolError::new("cursor_expired", "The desktop tabs changed. Reload the list", true));
        }
        if projection.tabs.len() > 12 || projection.next_offset.is_some_and(|next| next <= offset) {
            return Err(unavailable());
        }

        let feed = state.sessions.snapshot().await;
        let catalog = self.published_catalog(state, allowed, &feed).await;
        let mut rows = std::collections::BTreeMap::new();
        let mut tabs = Vec::new();
        for tab in projection.tabs {
            if tab.number == 0 || tab.bindings.len() > 9 { return Err(unavailable()); }
            let mut sessions = Vec::new();
            let mut redacted = false;
            for placement in &tab.bindings {
                let binding = &placement.binding;
                if !allowed.contains(&binding.execution_target) {
                    redacted = true;
                    continue;
                }
                if binding.validate().is_err()
                    || binding.source.as_ref().is_some_and(|source| {
                        state.targets.resolve_host_ref(&source.host).as_deref()
                            != Some(binding.execution_target.as_str())
                    })
                {
                    continue;
                }
                let attachment = if let Some(channel) = &placement.channel {
                    state.terminal_consumers.attached_session(&channel.id, channel.content_revision, binding).await
                } else { None };
                if let Some(entry) = mobile_tab_session(&catalog, binding, attachment.as_ref()) {
                    let key = entry.row.locator.session_key.clone();
                    if !sessions.contains(&key) { sessions.push(key.clone()); }
                    rows.entry(key).or_insert_with(|| entry.row.clone());
                }
            }
            tabs.push(MobileDesktopTabV1 {
                number: tab.number,
                title: if redacted { format!("Tab {}", tab.number) } else { bounded(&tab.title, 96) },
                current: tab.current,
                sessions,
            });
        }
        let page = MobileDesktopTabPageV1 {
            workspace_title: bounded(&projection.workspace_title, 96),
            tabs,
            rows: rows.into_values().collect(),
            next: projection.next_offset.map(|offset| MobileDesktopTabCursorV1 {
                offset, revision: reply.revision, workspace_id: projection.workspace_id,
            }),
        };
        serde_json::to_value(page).map_err(|_| unavailable())
    }

    async fn selected_session(
        &self, state: &AppState, locator: &MobileSessionLocatorV1,
    ) -> Result<(SessionView, TmuxSessionBinding, u64, String), ProtocolError> {
        locator.validate().map_err(|_| changed_session())?;
        let key = &locator.session_key;
        let id = key.execution_target.as_str();
        let target = state.targets.get(id).ok_or_else(changed_session)?;
        let revision = target.configuration_revision();
        let selected = state.session_lifecycle.published_session(id, revision, &key.tmux_session_id).await;
        let Some(published) = selected else {
            if locator.observed.is_none() {
                if let Some(record) = state.session_lifecycle.record_for(id, &key.tmux_session_id).await {
                    if record.status == polar_station_workspace::SessionRecoveryStatus::Ended {
                        return Err(ProtocolError::new("session_ended", "The original Session ended", false));
                    }
                    return Err(ProtocolError::new("target_offline", "Original target is unavailable", true));
                }
            }
            return Err(changed_session());
        };
        let binding = published.binding.as_ref().ok_or_else(changed_session)?;
        let epoch = state.sessions.epoch();
        if let Some(observed) = &locator.observed {
            if published.fact.recovery_status.is_some() || observed.host_epoch != epoch || observed.target_revision != revision
                || observed.server_generation != fingerprint(binding.server_generation.as_bytes())
                || observed.session_created != binding.created_unix_seconds { return Err(changed_session()); }
        } else if published.fact.recovery_status.is_none() {
            return Err(changed_session());
        }
        #[cfg(feature = "codex-control")]
        let agents = if let Some(codex) = &state.codex {
            codex.catalog_for_session(id, &binding.session_id, &key.tmux_session_id, published.fact.original_agent_id.as_deref()).await
        } else { Vec::new() };
        #[cfg(not(feature = "codex-control"))]
        let agents = Vec::new();
        let entry = published_entry(&published, &agents)?;
        Ok((entry, binding.clone(), revision, epoch.to_owned()))
    }

    async fn bind_input_pane(
        &self, state: &AppState, entry: &mut SessionView, expected: &TmuxSessionBinding, revision: u64, epoch: &str,
    ) -> Result<SessionReference, ProtocolError> {
        let target = state.targets.get(&entry.target_id).filter(|t| t.configuration_revision() == revision).ok_or_else(changed_session)?;
        let gate = target.operation_gate();
        let _guard = gate.read().await;
        let client = target.managed_client(&state.ssh_connections).await.map_err(super::ssh_protocol_error)?;
        let (actual, pane, generation) = client.observe_session_pane(&expected.session_id, None).await.map_err(super::protocol_error)?;
        if &actual != expected || !pane.active || pane.dead || pane.pid.is_none_or(|pid| pid == 0)
            || state.targets.get(&entry.target_id).is_none_or(|t| t.configuration_revision() != revision) {
            return Err(changed_session());
        }
        let reference = SessionReference {
            source_host_id: self.host.host_id.clone(), host_epoch: epoch.to_owned(), target_id: entry.target_id.clone(),
            target_revision: revision, server_generation: fingerprint(actual.server_generation.as_bytes()),
            session_id: actual.session_id, session_created: actual.created_unix_seconds, pane_id: pane.id.clone(),
            pane_incarnation: pane_fingerprint(&pane, &generation),
        };
        let terminal_identity = SessionReference { pane_incarnation: pane_fingerprint(&pane, ""), ..reference.clone() };
        entry.panes.push(PaneView { active: true, available: true, working_directory: pane.current_path, reference });
        Ok(terminal_identity)
    }

    async fn published_catalog(
        &self,
        state: &AppState,
        allowed: &BTreeSet<ExecutionTarget>,
        feed: &polar_station_protocol::SessionFeedSnapshotV1,
    ) -> Vec<PublishedMobileSession> {
        #[cfg(feature = "codex-control")]
        let agents = if let Some(codex) = &state.codex {
            codex.session_catalog(&mut []).await
        } else { Vec::new() };
        #[cfg(not(feature = "codex-control"))]
        let agents = Vec::new();
        let mut rows = Vec::new();
        for descriptor in state.targets.descriptors().into_iter().filter(|target| allowed.contains(&target.id)) {
            let Some(target) = state.targets.get(descriptor.id.as_str()) else { continue };
            let target_revision = target.configuration_revision();
            let published = state.session_lifecycle.published_sessions(descriptor.id.as_str(), target_revision).await;
            rows.extend(published.into_iter().filter_map(|published| {
                let entry = published_entry(&published, &agents).ok()?;
                let reference = published.fact.identity.tmux_session_id.to_string();
                let observed = published.binding.as_ref().map(|binding| MobileObservedSessionV1 {
                    host_epoch: feed.epoch.clone(),
                    target_revision,
                    server_generation: fingerprint(binding.server_generation.as_bytes()),
                    session_created: binding.created_unix_seconds,
                });
                let locator = MobileSessionLocatorV1 {
                    host_node_id: self.node_id.clone(),
                    session_key: SessionKeyV1 {
                        execution_target: descriptor.id.clone(),
                        tmux_session_id: reference.clone(),
                    },
                    observed: if entry.managed_reference.is_some() { None } else { observed.clone() },
                };
                locator.validate().ok()?;
                let runtime_id = published.binding.map(|binding| binding.session_id);
                let mut row = session_summary(locator, &entry, feed);
                if !published.available {
                    row.lifecycle = SessionLifecycleV1::Unavailable;
                    row.status = "unavailable".into();
                }
                Some(PublishedMobileSession { row, runtime_id, observed, original_agent_id: entry.original_agent_id })
            }));
        }
        rows
    }

    async fn list(
        &self,
        state: &AppState,
        grant: &ActiveMobileGrant,
        allowed: &BTreeSet<ExecutionTarget>,
        input: MobileSessionCatalogReadV1,
    ) -> Result<MobileCatalogResultV1, ProtocolError> {
        let feed = state.sessions.snapshot().await;
        let scope = MobileSessionReadScope {
            host_node_id: &self.node_id,
            grant_id: &grant.grant_id,
            grant_revision: grant.revision,
            host_epoch: &feed.epoch,
            status_filter: input.status_filter.as_deref(),
            view: input.view.as_ref(),
        };
        let history_key = format!("{}:{}:{}", grant.grant_id, grant.revision, feed.epoch);
        let mut history = self.history.lock().await;
        if input.page_cursor.is_none() {
            #[cfg(feature = "codex-control")]
            let completions = if let Some(codex) = &state.codex {
                codex.latest_success_by_thread().await.map_err(|_| unavailable())?
            } else {
                std::collections::BTreeMap::new()
            };
            #[cfg(not(feature = "codex-control"))]
            let completions = std::collections::BTreeMap::new();
            let mut rows: Vec<_> = self.published_catalog(state, allowed, &feed).await.into_iter()
                .map(|entry| {
                    let mut row = entry.row;
                    if row.kind == "codex_plane" {
                        row.completed_at_ms = entry.original_agent_id
                            .and_then(|thread| completions.get(&(row.locator.session_key.execution_target.to_string(), thread)).copied());
                    }
                    row
                }).collect();
            rows.sort_by(|a, b| a.locator.session_key.cmp(&b.locator.session_key));
            if history
                .retained
                .iter()
                .rev()
                .find(|item| item.scope == history_key)
                .is_none_or(|item| item.rows != rows)
            {
                history.revision = history.revision.checked_add(1).ok_or_else(unavailable)?;
                let snapshot = MobileCatalogSnapshotV1::new(history.revision, rows.clone())
                    .map_err(|_| unavailable())?;
                history.retained.push_back(RetainedCatalog {
                    scope: history_key.clone(),
                    rows,
                    snapshot,
                });
                while history.retained.len() > RETAINED_CATALOGS {
                    history.retained.pop_front();
                }
            }
        }
        let snapshots: Vec<_> = history
            .retained
            .iter()
            .filter(|item| item.scope == history_key)
            .map(|item| &item.snapshot)
            .collect();
        let page =
            MobileCatalogSnapshotV1::read(&snapshots, &input, &scope, allowed, &self.cursor_key)
                .map_err(|error| match error {
                    polar_station_protocol::MobileSessionCursorError::InvalidRequest => {
                        ProtocolError::new(
                            "invalid_request",
                            "Invalid Station catalog request",
                            false,
                        )
                    }
                    _ => ProtocolError::new(
                        "cursor_expired",
                        "Refresh the current Station catalog",
                        false,
                    ),
                })?;
        Ok(MobileCatalogResultV1 {
            host_node_id: self.node_id.clone(),
            host_label: self.host.host_name.clone(),
            page,
        })
    }

    async fn begin(
        self: &Arc<Self>,
        code: String,
        authorization: MobileAuthorizationV1,
    ) -> Result<MobileOwnerStatusV1> {
        let code = Zeroizing::new(code);
        ensure!(
            code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit()),
            "Invalid pairing code"
        );
        let id = polar_identity::generation::new_uuid_v7();
        self.register_invitation(id, EnrollmentSecret::Code(code), authorization)
            .await
    }

    async fn register_invitation(
        self: &Arc<Self>,
        id: Uuid,
        secret: EnrollmentSecret,
        authorization: MobileAuthorizationV1,
    ) -> Result<MobileOwnerStatusV1> {
        let mut slot = self.invitation.lock().await;
        ensure!(
            slot.as_ref().is_none_or(|current| current.id != id),
            "Station invitation has already been registered"
        );
        let listener = TcpListener::bind((self.bind_ip, 0)).await?;
        let listener_address = listener.local_addr()?;
        let port = listener_address.port();
        let id_text = id.to_string();
        let advertisement = (!self.bind_ip.is_loopback())
            .then(|| {
                advertise(
                    MOBILE_PAIR_SERVICE,
                    &id_text[..12],
                    &self.server_name,
                    listener_address,
                    &[("offer_id", id_text.as_str())],
                )
            })
            .and_then(|result| result.map_err(|error| tracing::warn!(%error, "Station pairing discovery unavailable")).ok());
        let waiting = MobileOwnerStatusV1::Waiting {
            offer_id: id,
            addresses: pairing_addresses(self.bind_ip, port),
            service_port: self.port,
        };
        let (decision, _) = watch::channel(None);
        let invitation = Arc::new(Invitation {
            id,
            
            deadline: Instant::now() + OFFER_DURATION,
            activate_by_ms: now_ms().saturating_add(OFFER_DURATION.as_millis() as i64),
            authorization,
            attempts: AtomicU8::new(0),
            status: watch::channel(waiting.clone()).0,
            decision,
            canceled: watch::channel(false).0,
        });
        if let Some(old) = slot.replace(invitation.clone()) {
            self.cancel_pending(&old).await?;
        }
        drop(slot);
        let access = Arc::downgrade(self);
        tokio::spawn(async move {
            let _advertisement = advertisement;
            let mut canceled = invitation.canceled.subscribe();
            while invitation.attempts.load(Ordering::Relaxed) < 5 {
                let connection = tokio::select! {
                    _ = canceled.wait_for(|value| *value) => break,
                    next = tokio::time::timeout_at(invitation.deadline, listener.accept()) => next,
                };
                let Ok(Ok((stream, _))) = connection else {
                    break;
                };
                let Some(access) = access.upgrade() else {
                    break;
                };
                let enrolled = tokio::select! {
                    _ = canceled.wait_for(|value| *value) => break,
                    result = tokio::time::timeout_at(invitation.deadline, access.enroll(stream, &invitation, &secret)) => result,
                };
                if enrolled.is_ok_and(|result| result.is_ok()) {
                    break;
                }
                invitation.attempts.fetch_add(1, Ordering::Relaxed);
                if !matches!(
                    *invitation.status.borrow(),
                    MobileOwnerStatusV1::Waiting { .. }
                ) {
                    break;
                }
            }
            invitation.status.send_if_modified(|status| {
                if matches!(
                    status,
                    MobileOwnerStatusV1::Approved { .. } | MobileOwnerStatusV1::Activated { .. }
                ) {
                    return false;
                }
                *status = MobileOwnerStatusV1::Denied { offer_id: id };
                true
            });
        });
        Ok(waiting)
    }

    async fn cancel_pending(&self, invitation: &Invitation) -> Result<()> {
        invitation.canceled.send_replace(true);
        invitation.status.send_if_modified(|status| {
            if matches!(status, MobileOwnerStatusV1::Activated { .. }) {
                return false;
            }
            *status = MobileOwnerStatusV1::Denied {
                offer_id: invitation.id,
            };
            true
        });
        let grants = self.grants.clone();
        let id = invitation.id.to_string();
        tokio::task::spawn_blocking(move || grants.cancel_pending(&id)).await??;
        Ok(())
    }

    async fn enroll(
        &self,
        mut stream: TcpStream,
        invitation: &Invitation,
        secret: &EnrollmentSecret,
    ) -> Result<()> {
        let mut channel = timeout(HANDSHAKE_DURATION, async {
            let hello: MobilePairHelloV1 = read_json(&mut stream).await?;
            ensure!(
                hello.version == MOBILE_VERSION && hello.offer_id == invitation.id,
                "invalid Station invitation"
            );
            let (share, exchange) = match secret {
                EnrollmentSecret::Code(code) => MobilePairingExchange::host(code, invitation.id)?,
                EnrollmentSecret::Qr(invite) => MobilePairingExchange::host_qr(invite)?,
            };
            let confirmation = exchange.finish(&hello.public_share)?;
            write_json(
                &mut stream,
                &MobilePairChallengeV1 {
                    public_share: share,
                    mac: confirmation.mac().to_vec(),
                },
            )
            .await?;
            let mac: Vec<u8> = read_json(&mut stream).await?;
            Ok::<_, anyhow::Error>(confirmation.confirm(&mac)?)
        })
        .await??;
        let application: MobileDeviceApplicationV1 =
            read_protected(&mut stream, &mut channel).await?;
        ensure!(
            !application.device_name.is_empty()
                && application.device_name.len() <= 96
                && !application.device_name.chars().any(char::is_control)
                && (12..=4096).contains(&application.csr_der.len()),
            "Invalid device claim"
        );
        let device = NodeId::from_hex(&application.device_node_id)?;
        ensure!(
            device.to_hex() == application.device_node_id,
            "Invalid mobile Node ID"
        );
        let mut offer = MobilePairHostOfferV1 {
            host_node_id: self.node_id.clone(),
            station_host_id: self.host.host_id.clone(),
            host_name: self.host.host_name.clone(),
            server_name: self.server_name.clone(),
            service_port: self.port,
            authority_pem: self.ca.cert_pem(),
            authorization: invitation.authorization.clone(),
            host_signature: String::new(),
        };
        offer.host_signature = self
            .signer
            .sign(&offer.consent_bytes(invitation.id, &channel.binding, &application, "host")?)
            .to_hex();
        write_protected(&mut stream, &mut channel, &offer).await?;
        let signature: String = read_protected(&mut stream, &mut channel).await?;
        NodeIdSignatureVerifier.verify_signature(
            &device,
            &offer.consent_bytes(invitation.id, &channel.binding, &application, "phone")?,
            &SignatureBytes::from_hex(&signature)?,
        )?;
        invitation
            .status
            .send_replace(MobileOwnerStatusV1::ApprovalRequired {
                offer_id: invitation.id,
                device_name: application.device_name.clone(),
                device_node_id: application.device_node_id.clone(),
            });
        let mut decision = invitation.decision.subscribe();
        ensure!(
            *decision.wait_for(Option::is_some).await? == Some(true),
            "Owner denied mobile pairing"
        );
        let csr = RealmCertificateSigningRequest::from_der(application.csr_der.clone());
        let certificate = self.ca.sign_csr(
            csr.csr_der(),
            &application.device_node_id,
            PlaneCertRole::Member,
        )?;
        let leaf = CertificateDer::from_pem_slice(certificate.cert_pem.as_bytes())?;
        let grants = self.grants.clone();
        let record = MobileGrantRecord {
            offer_id: invitation.id.to_string(),
            device_node_id: application.device_node_id,
            certificate_fingerprint: fingerprint(leaf.as_ref()),
            authorization: serde_json::to_string(&offer.authorization)?,
            consent: json!({"host_signature": offer.host_signature, "device_signature": signature})
                .to_string(),
            activate_by_ms: invitation.activate_by_ms,
            expires_at_ms: now_ms().saturating_add(90 * 24 * 60 * 60 * 1000),
        };
        // Serialize preparing a grant with owner cancellation. Once started,
        // the blocking write and any subsequent cancellation use one DB writer.
        let slot = self.invitation.lock().await;
        ensure!(
            slot.as_ref()
                .is_some_and(|current| current.id == invitation.id)
                && !*invitation.canceled.borrow(),
            "Station mobile invitation canceled"
        );
        ensure!(
            tokio::task::spawn_blocking(move || grants.prepare(record, now_ms())).await??,
            "Station mobile invitation expired"
        );
        invitation
            .status
            .send_replace(MobileOwnerStatusV1::Approved {
                offer_id: invitation.id,
            });
        drop(slot);
        write_protected(
            &mut stream,
            &mut channel,
            &MobilePairInstallV1 {
                client_certificate_pem: certificate.cert_pem,
            },
        )
        .await?;
        Ok(())
    }
}

pub(super) async fn owner_request(
    state: &AppState,
    req: LocalExtensionRequestV1,
) -> LocalExtensionResponseV1 {
    let result = async {
        let access = state
            .mobile_access
            .as_ref()
            .context("Enable network discovery on this Station Host")?;
        ensure!(
            req.version == MOBILE_VERSION,
            "Unsupported mobile owner command"
        );
        let command = serde_json::from_value::<MobileOwnerRequestV1>(req.payload.clone())?;
        match command {
            MobileOwnerRequestV1::Begin { code } => {
                access
                    .begin(code, mobile_default_authorization(state))
                    .await
            }
            MobileOwnerRequestV1::BeginQr { invitation } => {
                let invitation = MobileQrInvitation::parse(&Zeroizing::new(invitation))?;
                access
                    .register_invitation(
                        invitation.offer_id(),
                        EnrollmentSecret::Qr(invitation),
                        mobile_default_authorization(state),
                    )
                    .await
            }
            MobileOwnerRequestV1::Status { offer_id }
            | MobileOwnerRequestV1::Wait { offer_id, .. }
            | MobileOwnerRequestV1::Decide { offer_id, .. }
            | MobileOwnerRequestV1::Cancel { offer_id } => {
                let slot = access.invitation.lock().await;
                let current = slot
                    .as_ref()
                    .filter(|invite| invite.id == offer_id)
                    .context("Unknown Station offer")?;
                if matches!(
                    command,
                    MobileOwnerRequestV1::Cancel { .. }
                        | MobileOwnerRequestV1::Decide { allow: false, .. }
                ) {
                    access.cancel_pending(current).await?;
                    return Ok(current.status.borrow().clone());
                }
                if matches!(command, MobileOwnerRequestV1::Decide { allow: true, .. }) {
                    ensure!(
                        Instant::now() < current.deadline
                            && matches!(
                                *current.status.borrow(),
                                MobileOwnerStatusV1::ApprovalRequired { .. }
                            ),
                        "Device approval is not ready"
                    );
                    current.decision.send_if_modified(|value| {
                        if value.is_some() {
                            return false;
                        }
                        *value = Some(true);
                        true
                    });
                }
                let deadline = current.deadline;
                let mut status = current.status.subscribe();
                drop(slot);
                if let MobileOwnerRequestV1::Wait { after, .. } = command {
                    let wait_until = deadline.min(Instant::now() + Duration::from_secs(20));
                    let _ = tokio::time::timeout_at(
                        wait_until,
                        status.wait_for(|value| *value != after),
                    )
                    .await;
                }
                let latest = status.borrow().clone();
                if Instant::now() >= deadline
                    && !matches!(latest, MobileOwnerStatusV1::Activated { .. })
                {
                    return Ok(MobileOwnerStatusV1::Denied { offer_id });
                }
                Ok(latest)
            }
            MobileOwnerRequestV1::Revoke { grant_id } => {
                let grants = access.grants.clone();
                tokio::task::spawn_blocking(move || grants.revoke(&grant_id.to_string())).await??;
                let _ = access.revocations.send(());
                Ok(MobileOwnerStatusV1::Revoked)
            }
        }
    }
    .await;
    LocalExtensionResponseV1::for_request(
        &req,
        match result {
            Ok(status) => LocalExtensionResultV1::Success {
                payload: json!(status),
            },
            Err(error) => LocalExtensionResultV1::Rejected {
                error: ProtocolError::new("mobile_owner_command_failed", error.to_string(), false),
            },
        },
    )
}

fn mobile_default_authorization(state: &AppState) -> MobileAuthorizationV1 {
    let targets: BTreeSet<_> = state
        .targets
        .descriptors()
        .into_iter()
        .map(|target| target.id)
        .collect();
    MobileAuthorizationV1 {
        read: targets.clone(),
        write: targets,
    }
}

fn mobile_tab_session<'a>(
    catalog: &'a [PublishedMobileSession],
    binding: &polar_station_protocol::PaneContentBindingV1,
    attachment: Option<&polar_station_protocol::TerminalBindingIdentityV1>,
) -> Option<&'a PublishedMobileSession> {
    let mut candidates = catalog.iter().filter(|row| row.matches(&binding.execution_target, &binding.tmux_session_id));
    let row = candidates.next()?;
    if candidates.next().is_some() { return None; }
    let locator = &row.row.locator;
    if let Some(source) = &binding.source {
        let expected = source.session.as_ref()?;
        let observed = row.observed.as_ref()?;
        if Some(expected.session_id.as_str()) != row.runtime_id.as_deref()
            || source.original_agent_id.as_ref().is_some_and(|original| {
                row.original_agent_id.as_ref() != Some(original)
            })
            || observed.session_created != expected.created_unix_seconds
            || observed.server_generation != expected.server_generation
        {
            return None;
        }
    } else if locator.observed.is_some() || locator.session_key.tmux_session_id != binding.tmux_session_id {
        let attachment = attachment?;
        let expected = &attachment.session;
        let observed = row.observed.as_ref()?;
        if attachment.execution_target != binding.execution_target
            || Some(expected.session_id.as_str()) != row.runtime_id.as_deref()
            || observed.target_revision != attachment.target_revision
            || observed.session_created != expected.created_unix_seconds
            || observed.server_generation != expected.server_generation
        {
            return None;
        }
    }
    Some(row)
}

fn changed_session() -> ProtocolError {
    ProtocolError::new("target_changed", "The original Station Session changed", false)
}

fn published_entry(published: &PublishedSession, agents: &[polar_station_protocol::AgentSessionCatalogRowV1]) -> Result<SessionView, ProtocolError> {
    let fact = &published.fact;
    let target = fact.identity.execution_target_id.as_str();
    let reference = fact.identity.tmux_session_id.as_str();
    let runtime = published.binding.as_ref().map_or(reference, |b| b.session_id.as_str());
    let managed = fact.recovery_status.map(|_| reference.to_owned());
    Ok(SessionView {
        agent: agent_context_for_session(agents, target, runtime, managed.as_deref(), fact.original_agent_id.as_deref()),
        target_id: target.into(), session_id: runtime.into(), managed_reference: managed,
        name: fact.display_name.clone(), kind: serde_json::to_value(fact.session_kind).map_err(|_| unavailable())?.as_str().ok_or_else(unavailable)?.into(),
        original_agent_id: fact.original_agent_id.clone(), summary: Vec::new(), panes: Vec::new(),
    })
}

fn session_summary(
    locator: MobileSessionLocatorV1,
    entry: &polar_station_session::SessionView,
    feed: &polar_station_protocol::SessionFeedSnapshotV1,
) -> MobileStationSessionV1 {
    let lifecycle = feed
        .sessions
        .iter()
        .find(|session| session.key == locator.session_key)
        .map(|session| session.lifecycle)
        .unwrap_or(SessionLifecycleV1::Ready);
    session_summary_with_lifecycle(locator, entry, lifecycle)
}

fn session_summary_with_lifecycle(
    locator: MobileSessionLocatorV1, entry: &SessionView, lifecycle: SessionLifecycleV1,
) -> MobileStationSessionV1 {
    let default_status = if matches!(lifecycle, SessionLifecycleV1::Ready) {
        "ready"
    } else {
        "unavailable"
    };
    MobileStationSessionV1 {
        locator,
        lifecycle,
        kind: entry.kind.clone(),
        title: bounded(entry.display_title(), 96),
        preview: None,
        completed_at_ms: None,
        status: entry
            .agent
            .as_ref()
            .map(|agent| bounded(&agent.status, 64))
            .unwrap_or_else(|| default_status.into()),
        updated_at_ms: entry
            .agent
            .as_ref()
            .and_then(|agent| agent.updated_at)
            .and_then(|time| u64::try_from(time).ok())
            .and_then(|time| time.checked_mul(1000)),
        project: entry.agent.as_ref()
            .and_then(|agent| agent.project_directory.as_deref())
            .and_then(|directory| {
                let title = std::path::Path::new(directory).file_name()?.to_str()?;
                let digest = Sha256::digest(directory.as_bytes());
                let mut bytes = [0; 8];
                bytes.copy_from_slice(&digest[..8]);
                Some(polar_station_protocol::MobileSessionProjectV1 {
                    key: u64::from_be_bytes(bytes),
                    title: bounded(title, 64),
                })
            }),
    }
}

fn mobile_inbox_item(
    entry: &PublishedMobileSession, record: &polar_station_protocol::InboxOverviewRowV1,
    id: String,
) -> Option<MobileInboxItemV1> {
    let locator = &entry.row.locator;
    if locator.observed.as_ref().is_some_and(|observed| {
        observed.session_created < 0 || (observed.session_created as u64).saturating_mul(1000) > record.created_at_ms
    }) {
        return None;
    }
    let status = match record.task_status.as_str() {
        "review_ready" => Some("Ready for Review"),
        "needs_attention" => Some("Needs Attention"),
        "waiting_approval" => Some("Needs Approval"),
        "waiting_input" => Some("Needs Input"),
        "failed" => Some("Failed"),
        "interrupted" => Some("Interrupted"),
        _ => None,
    };
    Some(MobileInboxItemV1 {
        id, title: entry.row.title.clone(), summary: bounded(&record.summary, 192),
        created_at_ms: record.created_at_ms, locator: locator.clone(), status: status.map(str::to_owned),
    })
}

fn bounded(value: &str, max: usize) -> String {
    let mut size = value.len().min(max);
    while !value.is_char_boundary(size) {
        size -= 1;
    }
    value[..size].to_owned()
}

fn history_expired() -> ProtocolError {
    ProtocolError::new("cursor_expired", "Reload terminal history", true)
}

fn detail_binding_matches(left: &DetailBinding, right: &DetailBinding) -> bool {
    left.grant_id == right.grant_id && left.grant_revision == right.grant_revision
        && left.locator == right.locator && left.session == right.session && left.pane == right.pane
}

async fn apply_live_input(
    backend: &Backend, live: &LiveTerminal, event: MobileTerminalEventV1,
) -> Result<MobileTerminalInputResultV1, ProtocolError> {
    let disposition = backend.mobile_terminal_input(&live.reference, event).await?;
    if matches!(disposition, MobileTerminalInputResultV1::Accepted | MobileTerminalInputResultV1::Application) {
        let mut control = live.control.lock().await;
        let size = control.1;
        let focus = TerminalBridgeFrameV1::Focus { focused: true, binding_generation: 1, size };
        if let Err(error) = crate::local_ipc::write_terminal_bridge_frame(&mut control.0, &focus).await {
            tracing::debug!(%error, "Could not refresh mobile terminal focus");
        }
    }
    Ok(disposition)
}

async fn serve_history(
    backend: &Backend, current: &mut DetailHistory, page: u32,
) -> Result<Vec<u8>, ProtocolError> {
    let pane = current.binding.pane.as_ref().ok_or_else(history_expired)?;
    if let Some((last, wire)) = &current.last {
        if page == *last {
            backend.validate_mobile_terminal(pane).await?;
            return Ok(wire.clone());
        }
        if last.checked_add(1) != Some(page) || current.next.is_none() {
            return Err(history_expired());
        }
    } else if page != 0 {
        return Err(history_expired());
    }
    let offset = current.next.as_ref().map_or(0, |cursor| cursor.offset);
    let (size, text) = backend.mobile_history(pane, offset).await?;
    let scope = format!("{}:{}:{}:{}:{}:{}", pane.host_epoch, pane.target_id,
                        pane.server_generation, pane.session_id, pane.session_created, pane.pane_id);
    let (text, next) = history_page(size, &text, current.next.as_ref(), &scope)?;
    let reply = terminal_wire::HistoryReply { page, more: next.is_some(), text }
        .encode().map_err(|_| unavailable())?;
    current.next = next;
    current.last = Some((page, reply.clone()));
    Ok(reply)
}

fn history_page(
    size: u32, text: &str, before: Option<&MobileTerminalHistoryCursorV1>, scope: &str,
) -> Result<(String, Option<MobileTerminalHistoryCursorV1>), ProtocolError> {
    let line_anchor = |line: &str| fingerprint(format!("{scope}\0{line}").as_bytes());
    let mut lines = text.lines().rev();
    let offset = if let Some(cursor) = before {
        if lines.next().is_none_or(|line| line_anchor(line) != cursor.anchor) {
            return Err(ProtocolError::new("cursor_expired", "Terminal history changed. Reload from the latest output.", true));
        }
        cursor.offset
    } else { 0 };
    let mut page = Vec::new();
    let mut remaining = MOBILE_TERMINAL_CHUNK;
    let mut oldest = None;
    for line in lines.take(100) {
        let value = bounded(line, 2048);
        let Some(next) = remaining.checked_sub(value.len() + 1) else { break; };
        remaining = next;
        oldest = Some(line);
        page.push(value);
    }
    let offset = offset.saturating_add(page.len() as u32);
    let before = oldest.filter(|_| offset < size).map(|line| MobileTerminalHistoryCursorV1 {
        offset, anchor: line_anchor(line),
    });
    page.reverse();
    Ok((page.join("\n"), before))
}

fn screen_snapshot(raw: &str) -> Value {
    let mut rows = raw.lines().rev();
    let lines = rows.by_ref().take(60).collect::<Vec<_>>();
    let text = lines.into_iter().rev().collect::<Vec<_>>().join("\n");
    let mut budget = 7950usize;
    let mut start = text.len();
    for (offset, character) in text.char_indices().rev() {
        let encoded = match character {
            '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' | '"' | '\\' => 2,
            '\u{00}'..='\u{1f}' => 6,
            _ => character.len_utf8(),
        };
        let Some(remaining) = budget.checked_sub(encoded) else {
            break;
        };
        budget = remaining;
        start = offset;
    }
    let text = &text[start..];
    let truncated = start != 0 || rows.next().is_some();
    let revision = fingerprint(format!("{truncated}\0{text}").as_bytes());
    json!({"text": text, "captured_at_ms": now_ms(),
        "truncated": truncated, "revision": &revision[..32]})
}

fn pairing_addresses(bind_ip: IpAddr, port: u16) -> Vec<MobileAddressV1> {
    if !bind_ip.is_unspecified() {
        return vec![MobileAddressV1::from_socket(std::net::SocketAddr::new(bind_ip, port))];
    }
    let mut addresses: Vec<_> = if_addrs::get_if_addrs().unwrap_or_default().into_iter()
        .filter(|interface| !interface.is_loopback() && interface.ip().is_ipv4() == bind_ip.is_ipv4())
        .filter_map(|interface| {
            let address = MobileAddressV1::from_socket(std::net::SocketAddr::new(interface.ip(), port));
            (address.validate() && (address.network == MobileNetworkV1::Tailscale
                || matches!(interface.ip(), IpAddr::V4(ip) if ip.is_private())
                || matches!(interface.ip(), IpAddr::V6(ip) if ip.segments()[0] & 0xfe00 == 0xfc00))).then_some(address)
        })
        .collect();
    addresses.sort();
    addresses.dedup();
    [MobileNetworkV1::LocalNetwork, MobileNetworkV1::Tailscale].into_iter()
        .flat_map(|network| addresses.iter().filter(move |address| address.network == network).take(2).cloned())
        .collect()
}

fn advertise(
    ty: &str,
    instance: &str,
    hostname: &str,
    listener: SocketAddr,
    properties: &[(&str, &str)],
) -> Result<DiscoveryAdvertisement> {
    let service = mobile_service_info(ty, instance, &format!("{hostname}."), listener, properties)?;
    DiscoveryAdvertisement::register(service)
}

#[allow(
    clippy::result_large_err,
    reason = "Tungstenite fixes the upgrade callback signature"
)]
fn upgrade_mobile(req: &Request, mut response: Response) -> Result<Response, ErrorResponse> {
    let subprotocol = req.headers().get("sec-websocket-protocol");
    if req.uri().path() != MOBILE_WSS_PATH
        || req.uri().query().is_some()
    {
        return Err(Response::builder().status(404).body(None).unwrap());
    }
    if subprotocol.is_none_or(|value| value != MOBILE_WSS_SUBPROTOCOL) {
        return Err(Response::builder().status(426).body(None).unwrap());
    }
    response.headers_mut().insert(
        "sec-websocket-protocol",
        MOBILE_WSS_SUBPROTOCOL.parse().unwrap(),
    );
    Ok(response)
}

fn fingerprint(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn submission_principal(grant: &ActiveMobileGrant, locator: &MobileSessionLocatorV1) -> String {
    let identity = serde_json::to_vec(locator).expect("Station Session locator is serializable");
    format!(
        "station-mobile:{}:{}",
        grant.grant_id,
        fingerprint(&identity)
    )
}
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
fn unavailable() -> ProtocolError {
    ProtocolError::new(
        "host_unavailable",
        "Station mobile service unavailable",
        true,
    )
}
fn revoked() -> ProtocolError {
    ProtocolError::new(
        "grant_revoked",
        "Device authorization is unavailable",
        false,
    )
}
fn denied() -> ProtocolError {
    ProtocolError::new(
        "permission_denied",
        "Target is outside the device authorization",
        false,
    )
}
fn params<T: DeserializeOwned>(req: &MobileRpcRequestV1) -> Result<T, ProtocolError> {
    serde_json::from_value(req.params.clone()).map_err(|_| {
        ProtocolError::new(
            "invalid_request",
            "Invalid Station mobile parameters",
            false,
        )
    })
}


