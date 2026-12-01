//! Portable enrollment and WSS client. Platform code supplies the discovered
//! socket address, stores the opaque credential and presents user consent.

use anyhow::{ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use polar_identity::signed_identity::NodeIdSignatureVerifier;
use polar_identity::{IdentityKeypair, NodeId, SignatureBytes, SignatureVerifier};
use polar_pki::RealmCertificateSigningRequest;
use polar_station_protocol::{
    is_mobile_catalog_frame,
    mobile_pairing::{MobileEnrollmentChannel, MobilePairingExchange, MobileQrInvitation},
    mobile_terminal_wire as terminal_wire, mobile_wire::*,
    MobileCatalogResultV1, MobileSessionLocatorV1,
};
use rand_core::{OsRng, RngCore};
use rustls_pki_types::{pem::PemObject, CertificateDer, PrivatePkcs8KeyDer, ServerName};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::VecDeque, net::SocketAddr, sync::Arc, time::{Duration, Instant}};
use tokio::{net::TcpStream, time::timeout};
use tokio_rustls::{client::TlsStream, rustls, TlsConnector};
use tokio_tungstenite::{
    client_async_with_config,
    tungstenite::{client::IntoClientRequest, protocol::WebSocketConfig, Message},
    WebSocketStream,
};
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

pub mod cache;
pub mod pairing_frames;
pub mod routes;
pub mod terminal_cache;

use pairing_frames::{read_json, read_protected, write_json, write_protected};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Serialize, Deserialize)]
pub struct MobileProfile {
    pub offer_id: Uuid,
    pub host: MobilePairHostOfferV1,
    pub address: SocketAddr,
    #[serde(default)]
    pub addresses: Vec<MobileAddressV1>,
    pub client_certificate_pem: String,
    client_key: Vec<u8>,
    identity_seed: [u8; 32],
}

impl Drop for MobileProfile {
    fn drop(&mut self) {
        self.client_key.zeroize();
        self.identity_seed.zeroize();
    }
}

pub struct PendingPairing {
    stream: TcpStream,
    channel: MobileEnrollmentChannel,
    offer_id: Uuid,
    pub host: MobilePairHostOfferV1,
    request: MobileDeviceApplicationV1,
    seed: Zeroizing<[u8; 32]>,
    key: Zeroizing<Vec<u8>>,
    address: SocketAddr,
}

pub fn pairing_code() -> String {
    let mut random = OsRng;
    const DOMAIN: u32 = 1_000_000;
    const TOP: u32 = u32::MAX - (u32::MAX % DOMAIN);
    let value = loop {
        let value = random.next_u32();
        if value < TOP {
            break value % DOMAIN;
        }
    };
    format!("{value:06}")
}

impl PendingPairing {
    pub async fn connect(
        address: SocketAddr,
        offer_id: Uuid,
        code: &str,
        device_name: String,
    ) -> Result<Self> {
        let (share, exchange) = MobilePairingExchange::phone(code, offer_id)?;
        Self::connect_exchange(address, offer_id, share, exchange, device_name).await
    }

    pub async fn connect_qr(
        address: SocketAddr,
        invite: &MobileQrInvitation,
        device_name: String,
    ) -> Result<Self> {
        let (share, exchange) = MobilePairingExchange::phone_qr(invite)?;
        Self::connect_exchange(address, invite.offer_id(), share, exchange, device_name).await
    }

    async fn connect_exchange(
        address: SocketAddr,
        offer_id: Uuid,
        share: Vec<u8>,
        exchange: MobilePairingExchange,
        device_name: String,
    ) -> Result<Self> {
        timeout(CONNECT_TIMEOUT, async {
            let mut stream = TcpStream::connect(address).await?;
            write_json(
                &mut stream,
                &MobilePairHelloV1 {
                    version: MOBILE_VERSION,
                    offer_id,
                    public_share: share,
                },
            )
            .await?;
            let challenge: MobilePairChallengeV1 = read_json(&mut stream).await?;
            let confirmation = exchange.finish(&challenge.public_share)?;
            let mac = confirmation.mac().to_vec();
            let mut channel = confirmation.confirm(&challenge.mac)?;
            write_json(&mut stream, &mac).await?;

            let mut seed = Zeroizing::new([0u8; 32]);
            OsRng.fill_bytes(seed.as_mut());
            let signer = IdentityKeypair::from_seed_bytes(&seed);
            let device_node_id = signer.node_id().to_hex();
            let (key, csr) =
                RealmCertificateSigningRequest::generate_for_applicant(&device_node_id)?;
            let request = MobileDeviceApplicationV1 {
                device_node_id,
                device_name,
                csr_der: csr.csr_der().to_vec(),
            };
            write_protected(&mut stream, &mut channel, &request).await?;
            let host: MobilePairHostOfferV1 = read_protected(&mut stream, &mut channel).await?;
            let node = NodeId::from_hex(&host.host_node_id)?;
            ensure!(
                node.to_hex() == host.host_node_id && host.authorization.validate(),
                "Invalid Station Host offer"
            );
            ensure!(
                host.server_name == format!("polar-{}.local", &host.host_node_id[..16])
                    && host.service_port != 0,
                "Invalid Station Host service"
            );
            NodeIdSignatureVerifier.verify_signature(
                &node,
                &host.consent_bytes(offer_id, &channel.binding, &request, "host")?,
                &SignatureBytes::from_hex(&host.host_signature)?,
            )?;
            Ok(Self {
                stream,
                channel,
                offer_id,
                host,
                request,
                seed,
                key: Zeroizing::new(key.serialize_der()),
                address,
            })
        })
        .await?
    }

    pub async fn approve(mut self) -> Result<MobileProfile> {
        let signer = IdentityKeypair::from_seed_bytes(&self.seed);
        let signature = signer
            .sign(&self.host.consent_bytes(
                self.offer_id,
                &self.channel.binding,
                &self.request,
                "phone",
            )?)
            .to_hex();
        write_protected(&mut self.stream, &mut self.channel, &signature).await?;
        let installed: MobilePairInstallV1 = timeout(
            Duration::from_secs(180),
            read_protected(&mut self.stream, &mut self.channel),
        )
        .await??;
        let address = SocketAddr::new(self.address.ip(), self.host.service_port);
        Ok(MobileProfile {
            offer_id: self.offer_id,
            host: self.host,
            address,
            addresses: vec![MobileAddressV1::from_socket(address)],
            client_certificate_pem: installed.client_certificate_pem,
            client_key: self.key.to_vec(),
            identity_seed: *self.seed,
        })
    }
}

pub struct MobileConnection {
    wire: WebSocketStream<TlsStream<TcpStream>>,
    terminal: Option<TerminalReadState>,
    detail: Option<MobileSessionLocatorV1>,
    history_token: Option<Uuid>,
    history_scope: Option<String>,
    conversation_dirty: bool,
    unusable: bool,
    host_node_id: String,
}

struct TerminalReadState {
    id: u64,
    generation: u64,
    offset: u64,
    ready: VecDeque<Vec<u8>>,
    pending_bytes: usize,
}

impl MobileConnection {
    pub async fn connect(profile: &MobileProfile, address: Option<SocketAddr>) -> Result<Self> {
        Ok(Self::connect_timed(profile, address.unwrap_or(profile.address)).await?.0)
    }

    async fn connect_timed(profile: &MobileProfile, address: SocketAddr) -> Result<(Self, routes::DialTimings)> {
        timeout(CONNECT_TIMEOUT, async {
            let mut timings = routes::DialTimings::default();
            let mut roots = rustls::RootCertStore::empty();
            roots.add(CertificateDer::from_pem_slice(
                profile.host.authority_pem.as_bytes(),
            )?)?;
            let leaf = CertificateDer::from_pem_slice(profile.client_certificate_pem.as_bytes())?;
            let key = PrivatePkcs8KeyDer::from(profile.client_key.clone());
            let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_client_auth_cert(vec![leaf], key.into())?;
            let started = Instant::now();
            let stream = TcpStream::connect(address).await?;
            timings.tcp_ms = started.elapsed().as_millis();
            let server = ServerName::try_from(profile.host.server_name.clone())?;
            let started = Instant::now();
            let tls = TlsConnector::from(Arc::new(tls))
                .connect(server, stream)
                .await?;
            timings.tls_ms = started.elapsed().as_millis();
            let mut request = format!(
                "wss://{}:{}{}",
                profile.host.server_name,
                address.port(),
                MOBILE_WSS_PATH
            )
            .into_client_request()?;
            request
                .headers_mut()
                .insert("sec-websocket-protocol", MOBILE_WSS_SUBPROTOCOL.parse()?);
            let config = WebSocketConfig {
                max_message_size: Some(MOBILE_MAX_MESSAGE_BYTES),
                max_frame_size: Some(MOBILE_MAX_MESSAGE_BYTES),
                ..Default::default()
            };
            let started = Instant::now();
            let (wire, _) = client_async_with_config(request, tls, Some(config)).await
                .map_err(|error| match &error {
                    tokio_tungstenite::tungstenite::Error::Http(response)
                        if matches!(response.status().as_u16(), 404 | 426) =>
                        anyhow::anyhow!("mobile_version_mismatch: Update Polar Station on this Host and iPhone."),
                    _ => error.into(),
                })?;
            timings.websocket_ms = started.elapsed().as_millis();
            Ok((Self {
                wire,
                terminal: None,
                detail: None,
                history_token: None,
                history_scope: None,
                conversation_dirty: false,
                unusable: false,
                host_node_id: profile.host.host_node_id.clone(),
            }, timings))
        })
        .await?
    }

    pub fn detail_locator(&self) -> Option<&MobileSessionLocatorV1> { self.detail.as_ref() }

    pub async fn activate(&mut self, offer_id: Uuid) -> Result<Value> {
        self.call(
            MOBILE_ACTIVATE_METHOD,
            json!(MobileActivationV1 { offer_id }),
        )
        .await
    }

    pub async fn open_terminal(&mut self, params: Value) -> Result<Value> {
        self.terminal = None;
        let locator: MobileSessionLocatorV1 = serde_json::from_value(params["locator"].clone())?;
        if self.detail.as_ref() != Some(&locator) {
            let details = self.open_detail(MobileSessionOpenV1 {
                locator, screen: Some(MobileScreenReadV1 { if_revision: None, conversation_first: false }),
                resume: serde_json::from_value(params["resume"].clone())?,
            }).await?;
            ensure!(details["capabilities"]["terminal"] == true, "The original Pane is unavailable");
        }
        let result = self.call(MOBILE_TERMINAL_OPEN_METHOD, json!({"size":params["size"]})).await?;
        self.terminal = Some(TerminalReadState {
            id: result["subscription_id"]
                .as_u64()
                .context("Station terminal subscription missing")?,
            generation: result["generation"]
                .as_u64()
                .context("Station terminal generation missing")?,
            offset: 0,
            ready: VecDeque::new(),
            pending_bytes: 0,
        });
        Ok(result)
    }

    pub async fn close_terminal(&mut self) -> Result<()> {
        self.terminal = None;
        self.call(MOBILE_TERMINAL_CLOSE_METHOD, json!({})).await?;
        Ok(())
    }

    pub async fn close_terminal_if_current(&mut self, subscription_id: u64) -> Result<()> {
        if self.terminal.as_ref().is_some_and(|terminal| terminal.id == subscription_id) {
            self.close_terminal().await?;
        }
        Ok(())
    }

    // Only a receive. The short local wait leaves the same connection available
    // to user actions without emitting a network poll or keeping a second socket.
    pub async fn terminal_next(&mut self) -> Result<Value> {
        let Some(terminal) = &mut self.terminal else {
            return Ok(json!({"closed":true}));
        };
        if let Some(bytes) = terminal.ready.pop_front() {
            terminal.pending_bytes -= bytes.len();
            return Ok(json!({"bytes":bytes}));
        }
        let received = timeout(Duration::from_millis(250), self.wire.next()).await;
        let frame = match received {
            Err(_) => return Ok(Value::Null),
            Ok(frame) => frame.context("Station disconnected")??,
        };
        match frame {
            Message::Binary(packet) => {
                self.accept_terminal_output(&packet)?;
                let Some(terminal) = &mut self.terminal else {
                    return Ok(json!({"closed":true}));
                };
                let Some(bytes) = terminal.ready.pop_front() else {
                    return Ok(Value::Null);
                };
                terminal.pending_bytes -= bytes.len();
                Ok(json!({"bytes":bytes}))
            }
            Message::Text(text) if Self::conversation_changed(&text) => Ok(Value::Null),
            Message::Text(text) if Self::retired(&text) => {
                self.terminal = None;
                Ok(json!({"closed":true}))
            }
            Message::Ping(bytes) => {
                self.wire.send(Message::Pong(bytes)).await?;
                Ok(Value::Null)
            }
            Message::Pong(_) => Ok(Value::Null),
            _ => anyhow::bail!("Station terminal transport closed"),
        }
    }

    fn conversation_changed(text: &str) -> bool {
        serde_json::from_str::<Value>(text).is_ok_and(|v| v["version"] == MOBILE_VERSION && v["kind"] == "conversation.changed")
    }

    /// Wait locally on the detail socket. The timeout releases it for other detail operations.
    pub async fn conversation_next(&mut self) -> Result<Value> {
        if std::mem::take(&mut self.conversation_dirty) { return Ok(Value::Bool(true)); }
        let Ok(frame) = timeout(Duration::from_millis(350), self.wire.next()).await else {
            return Ok(Value::Bool(false));
        };
        match frame.context("Station disconnected")?? {
            Message::Text(text) if Self::conversation_changed(&text) => return Ok(Value::Bool(true)),
            Message::Text(text) if Self::retired(&text) => self.terminal = None,
            Message::Binary(packet) => self.accept_terminal_output(&packet)?,
            Message::Ping(bytes) => self.wire.send(Message::Pong(bytes)).await?,
            Message::Pong(_) => {}
            _ => anyhow::bail!("Station disconnected"),
        }
        Ok(Value::Bool(false))
    }

    fn retired(text: &str) -> bool {
        serde_json::from_str::<Value>(text).is_ok_and(|event| {
            event["version"] == MOBILE_VERSION && event["kind"] == "terminal.retired"
        })
    }

    fn accept_terminal_output(&mut self, packet: &[u8]) -> Result<()> {
        let Some(terminal) = &mut self.terminal else {
            return Ok(());
        };
        let frame = match packet.split_first() {
            Some((&terminal_wire::TERMINAL_OUTPUT, data)) => terminal_wire::decode_output(data)?,
            _ => anyhow::bail!("Invalid Station terminal frame"),
        };
        if frame.subscription_id != terminal.id {
            return Ok(());
        }
        if frame.generation != terminal.generation
            || frame.byte_offset != terminal.offset
            || terminal.pending_bytes + frame.bytes.len() > 256 * 1024
        {
            self.terminal = None;
            anyhow::bail!("Station terminal stream changed");
        }
        terminal.offset += frame.bytes.len() as u64;
        terminal.pending_bytes += frame.bytes.len();
        terminal.ready.push_back(frame.bytes);
        Ok(())
    }

    async fn open_detail(&mut self, request: MobileSessionOpenV1) -> Result<Value> {
        ensure!(request.locator.host_node_id == self.host_node_id, "Snapshot Host mismatch");
        let input = terminal_wire::DetailRequest {
            locator: request.locator,
            conversation_first: request.screen.as_ref().is_some_and(|screen| screen.conversation_first),
            if_revision: request.screen.and_then(|screen| screen.if_revision),
            resume: request.resume,
        };
        let frame = self.compact_call(input.encode()?).await?;
        match frame.split_first() {
            Some((&terminal_wire::DETAIL_REPLY, body)) => {
                let detail = terminal_wire::decode_detail_reply(body, &input.locator)?;
                self.history_token = serde_json::from_value(detail["history_resume"].clone())?;
                self.history_scope = detail["history_scope"].as_str().map(str::to_owned);
                self.detail = Some(input.locator);
                Ok(detail)
            }
            _ => anyhow::bail!("Invalid Station detail reply"),
        }
    }

    async fn compact_call(&mut self, request: Vec<u8>) -> Result<Vec<u8>> {
        ensure!(!self.unusable, "Station connection must reconnect");
        // While this operation is in flight a later reply would have no request ID.
        self.unusable = true;
        let reply = timeout(CONNECT_TIMEOUT, async {
            self.wire.send(Message::Binary(request)).await?;
            loop {
                match self.wire.next().await.context("Station disconnected")?? {
                    Message::Binary(packet) if packet.first() == Some(&terminal_wire::TERMINAL_OUTPUT) => {
                        self.accept_terminal_output(&packet)?;
                    }
                    Message::Binary(packet) => return Ok::<_, anyhow::Error>(packet),
                    Message::Text(text) if Self::conversation_changed(&text) => self.conversation_dirty = true,
                    Message::Text(text) if Self::retired(&text) => self.terminal = None,
                    Message::Ping(bytes) => self.wire.send(Message::Pong(bytes)).await?,
                    Message::Pong(_) => {}
                    _ => anyhow::bail!("Unexpected Station terminal reply"),
                }
            }
        }).await??;
        self.unusable = false;
        if let Some((&terminal_wire::ERROR, body)) = reply.split_first() {
            let error = terminal_wire::decode_error(body)?;
            if error.code == "grant_revoked" {
                self.detail = None;
                self.terminal = None;
                self.unusable = true;
            }
            anyhow::bail!("{}: {}", error.code, error.message);
        }
        Ok(reply)
    }

    fn history_result(&self, body: &[u8], page: u32) -> Result<Value> {
        let reply = terminal_wire::HistoryReply::decode(body)?;
        ensure!(reply.page == page, "Unexpected Station history page");
        let next = if reply.more {
            Some(json!({"page":page.checked_add(1).context("Station history sequence exhausted")?}))
        } else { None };
        let mut wire = vec![terminal_wire::HISTORY_REPLY];
        wire.extend(body);
        Ok(json!({"text":reply.text, "before":next, "resume":self.history_token,
                  "scope":self.history_scope, "digest":terminal_wire::history_digest(&wire)}))
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        ensure!(!self.unusable, "Station connection must reconnect");
        if method == MOBILE_DETAIL_CLOSE_METHOD {
            let token: Option<Uuid> = serde_json::from_value(params["resume"].clone())?;
            if token.is_some() && token == self.history_token {
                let reply = self.compact_call(vec![terminal_wire::DETAIL_CLOSE]).await?;
                ensure!(reply == [terminal_wire::DETAIL_CLOSED], "Invalid Station close reply");
                self.detail = None;
                self.history_token = None;
                self.terminal = None;
            }
            return Ok(Value::Null);
        }
        if method == MOBILE_OPEN_METHOD && params.get("screen").is_some() {
            return self.open_detail(serde_json::from_value(params)?).await;
        }
        if method == MOBILE_TERMINAL_HISTORY_METHOD {
            let locator: MobileSessionLocatorV1 = serde_json::from_value(params["locator"].clone())?;
            let page: u32 = serde_json::from_value(params["before"]["page"].clone()).or_else(|error|
                if params["before"].is_null() { Ok(0) } else { Err(error) },
            )?;
            if self.detail.is_none() {
                let resume: Option<Uuid> = serde_json::from_value(params["resume"].clone())?;
                ensure!(page == 0 || resume.is_some(), "cursor_expired: Reload terminal history");
                let detail = self.open_detail(MobileSessionOpenV1 {
                    locator: locator.clone(), screen: Some(MobileScreenReadV1 { if_revision: None, conversation_first: false }), resume,
                }).await?;
                ensure!(detail["history_expired"] != true || page == 0, "cursor_expired: Reload terminal history");
            }
            ensure!(self.detail.as_ref() == Some(&locator), "cursor_expired: Reload terminal history");
            let digest = if params["cache_scope"].as_str() == self.history_scope.as_deref() {
                serde_json::from_value(params["if_digest"].clone())?
            } else { None };
            let reply = self.compact_call(terminal_wire::history_request(page, digest)).await?;
            return match reply.split_first() {
                Some((&terminal_wire::HISTORY_REPLY, body)) => self.history_result(body, page),
                Some((&terminal_wire::HISTORY_UNCHANGED, [])) if digest.is_some() =>
                    Ok(json!({"unchanged":true,"resume":self.history_token})),
                _ => anyhow::bail!("Invalid Station history reply"),
            };
        }
        if method == MOBILE_TERMINAL_INPUT_METHOD {
            if let Some(scroll) = params["event"].get("scroll") {
                let lease = params["subscription_id"].as_u64();
                ensure!(self.terminal.as_ref().map(|active| active.id) == lease && lease.is_some(),
                    "target_changed: The original terminal changed");
                let input: terminal_wire::ScrollRequest = serde_json::from_value(scroll.clone())
                    .map_err(|error| anyhow::anyhow!("invalid_input: {error}"))?;
                let request = input.encode().map_err(|error| anyhow::anyhow!("invalid_input: {error}"))?;
                let reply = self.compact_call(request).await?;
                return match reply.split_first() {
                    Some((&terminal_wire::SCROLL_APPLIED, [])) => Ok(json!("application")),
                    Some((&terminal_wire::SCROLL_HISTORY, [])) => Ok(json!("history")),
                    Some((&terminal_wire::SCROLL_MODE, [mode])) =>
                        Ok(json!({"mode":MobileScrollMode::from_byte(*mode).context("Unknown Station scroll mode")?})),
                    Some((&terminal_wire::HISTORY_REPLY, body)) => {
                        let page = input.page.context("Unexpected Station history reply")?;
                        Ok(json!({"history":self.history_result(body, page)?}))
                    }
                    _ => anyhow::bail!("Invalid Station scrolling reply"),
                };
            }
        }
        timeout(CONNECT_TIMEOUT, async {
            let request_id = polar_identity::generation::new_uuid_v7().to_string();
            let request = serde_json::to_string(&MobileRpcRequestV1 {
                version: MOBILE_VERSION,
                request_id: request_id.clone(),
                method: method.into(),
                params,
            })?;
            ensure!(
                request.len() <= MOBILE_MAX_MESSAGE_BYTES,
                "Station request too large"
            );
            self.wire.send(Message::Text(request)).await?;
            loop {
                match self.wire.next().await.context("Station disconnected")?? {
                    Message::Binary(packet) if is_mobile_catalog_frame(&packet) => {
                        ensure!(method == MOBILE_LIST_METHOD, "Unexpected Station binary catalog");
                        let result = MobileCatalogResultV1::decode_binary(
                            &packet,
                            &request_id,
                            &self.host_node_id,
                        )
                        .context("Invalid Station binary catalog")?;
                        return Ok(serde_json::to_value(result)?);
                    }
                    Message::Binary(packet) => self.accept_terminal_output(&packet)?,
                    Message::Text(text) if Self::conversation_changed(&text) => self.conversation_dirty = true,
                    Message::Text(text) if Self::retired(&text) => {
                        self.terminal = None;
                    }
                    Message::Text(text) => {
                        let response: MobileRpcResponseV1 = serde_json::from_str(&text)?;
                        ensure!(
                            response.request_id == request_id && response.version == MOBILE_VERSION,
                            "Invalid Station response"
                        );
                        return match response.payload {
                            MobileRpcResultV1::Result(value) => {
                                ensure!(
                                    method != MOBILE_LIST_METHOD,
                                    "Expected a binary Station catalog"
                                );
                                Ok(value)
                            }
                            MobileRpcResultV1::Error(error) => {
                                Err(anyhow::anyhow!("{}: {}", error.code, error.message))
                            }
                        };
                    }
                    Message::Ping(bytes) => self.wire.send(Message::Pong(bytes)).await?,
                    Message::Pong(_) => {}
                    _ => anyhow::bail!("Station connection closed or sent an unexpected frame"),
                }
            }
        })
        .await?
    }
}
