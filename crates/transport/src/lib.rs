//! Common QUIC setup, certificate pinning, and framed reliable control channel.
pub mod lab;
pub mod loss;
use anyhow::{Context, Result, ensure};
use protocol::*;
use quinn::{
    Connection, Endpoint, RecvStream, SendStream, TransportConfig,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use rustls::{
    RootCertStore,
    pki_types::{CertificateDer, PrivateKeyDer},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{fs, io::BufReader, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{sync::mpsc, time::timeout};
use tracing_subscriber::EnvFilter;

#[derive(Deserialize, Debug, Clone)]
pub struct Peer {
    pub name: String,
    pub role: Role,
    pub car: String,
    pub certificate: String,
}

#[derive(Deserialize, Debug, Clone)]
pub struct Config {
    pub address: SocketAddr,
    pub ca: String,
    pub certificate: String,
    pub key: String,
    #[serde(default)]
    pub server_name: String,
    #[serde(default)]
    pub car: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub peers: Vec<Peer>,
    pub metrics: Option<SocketAddr>,
    pub input: Option<String>,
    pub bandwidth_kbps: Option<u32>,
}
pub fn init(default: &str) -> Result<Config> {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    lab::start_events()?;
    let file = std::env::args()
        .nth(1)
        .unwrap_or_else(|| default.to_owned());
    let mut cfg: Config =
        toml::from_str(&fs::read_to_string(&file).context(file.clone())?).context(file)?;
    if let Ok(addr) = std::env::var("RD_ADDRESS") {
        cfg.address = addr.parse()?;
    }
    Ok(cfg)
}

fn certs(path: &str) -> Result<Vec<CertificateDer<'static>>> {
    let mut rd = BufReader::new(fs::File::open(path).context(path.to_owned())?);
    let c = rustls_pemfile::certs(&mut rd).collect::<std::io::Result<Vec<_>>>()?;
    ensure!(!c.is_empty(), "empty PEM file: {path}");
    Ok(c)
}
fn key(path: &str) -> Result<PrivateKeyDer<'static>> {
    let mut rd = BufReader::new(fs::File::open(path).context(path.to_owned())?);
    rustls_pemfile::private_key(&mut rd)?.context("missing private key")
}
fn roots(cfg: &Config) -> Result<RootCertStore> {
    let mut store = RootCertStore::empty();
    for c in certs(&cfg.ca)? {
        store.add(c)?;
    }
    Ok(store)
}
// Quinn is built with its rustls-ring backend on both desktop targets.
// This provider uses classical TLS 1.3 key exchange.
#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}
fn settings() -> Arc<TransportConfig> {
    let mut t = TransportConfig::default();
    t.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()))
        .keep_alive_interval(Some(Duration::from_millis(500)))
        .max_idle_timeout(Some(Duration::from_secs(4).try_into().unwrap()))
        .datagram_receive_buffer_size(Some(512 * 1024))
        .datagram_send_buffer_size(64 * 1024)
        .max_concurrent_uni_streams(0u8.into())
        .max_concurrent_bidi_streams(1u8.into());
    Arc::new(t)
}
pub fn server(cfg: &Config) -> Result<Endpoint> {
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots(cfg)?),
        provider(),
    )
    .build()?;
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs(&cfg.certificate)?, key(&cfg.key)?)?;
    tls.alpn_protocols = vec![b"drive/2".to_vec()];
    let mut sc = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    sc.transport_config(settings());
    Ok(Endpoint::server(sc, cfg.address)?)
}
pub fn authorize(cfg: &Config, c: &Connection, h: &Hello) -> Result<()> {
    ensure!(h.version == VERSION && h.link != 0, "wrong protocol");
    let peer = cfg
        .peers
        .iter()
        .find(|p| p.name == h.name && p.role == h.role && p.car == h.car)
        .context("identity not authorized for vehicle")?;
    let chain = c
        .peer_identity()
        .and_then(|id| id.downcast::<Vec<CertificateDer<'static>>>().ok())
        .context("no peer certificate")?;
    ensure!(
        chain.first() == certs(&peer.certificate)?.first(),
        "peer certificate mismatch"
    );
    ensure!(
        c.max_datagram_size().unwrap_or(0) >= CHUNK + VIDEO_HEADER,
        "datagrams unavailable"
    );
    Ok(())
}
pub fn client(cfg: &Config) -> Result<Endpoint> {
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots(cfg)?)
        .with_client_auth_cert(certs(&cfg.certificate)?, key(&cfg.key)?)?;
    tls.alpn_protocols = vec![b"drive/2".to_vec()];
    let mut cc = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    cc.transport_config(settings());
    let mut ep = Endpoint::client(
        if cfg.address.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        }
        .parse()?,
    )?;
    ep.set_default_client_config(cc);
    Ok(ep)
}
pub async fn write<T: Serialize>(s: &mut SendStream, v: &T) -> Result<()> {
    let data = encode(v)?;
    s.write_all(&(data.len() as u16).to_be_bytes()).await?;
    s.write_all(&data).await?;
    Ok(())
}
pub async fn read<T: DeserializeOwned>(s: &mut RecvStream) -> Result<T> {
    let mut head = [0u8; 2];
    s.read_exact(&mut head).await?;
    let size = u16::from_be_bytes(head) as usize;
    ensure!(size <= MAX_RECORD, "invalid size");
    let mut buf = vec![0; size];
    s.read_exact(&mut buf).await?;
    decode(&buf)
}
pub type Tx = mpsc::Sender<Event>;
pub type Rx = mpsc::Receiver<Event>;
/// A single reader owns framing across select! cancellation points.
pub fn events(c: Connection, mut tx: SendStream, mut rx: RecvStream) -> (Tx, Rx) {
    let (out, mut outgoing) = mpsc::channel::<Event>(32);
    let (incoming, input) = mpsc::channel(32);
    let conn = c.clone();
    tokio::spawn(async move {
        while let Some(ev) = outgoing.recv().await {
            if write(&mut tx, &ev).await.is_err() {
                break;
            }
        }
        conn.close(0u8.into(), b"control writer ended");
    });
    tokio::spawn(async move {
        while let Ok(e) = read::<Event>(&mut rx).await {
            if incoming.send(e).await.is_err() {
                break;
            }
        }
        c.close(0u8.into(), b"control reader ended");
    });
    (out, input)
}

pub struct Link {
    pub control: Connection,
    pub video: Connection,
    pub send: Tx,
    pub recv: Rx,
}
impl Drop for Link {
    fn drop(&mut self) {
        self.control.close(0u8.into(), b"end");
        self.video.close(0u8.into(), b"end");
    }
}
pub async fn connect(cfg: &Config, role: Role) -> Result<Link> {
    timeout(Duration::from_secs(6), async {
        let ep = client(cfg)?;
        let link = rand::random::<u64>().max(1);
        let dial = |lane| async move {
            let c = ep.connect(cfg.address, &cfg.server_name)?.await?;
            ensure!(
                c.max_datagram_size().unwrap_or(0) >= CHUNK + VIDEO_HEADER,
                "no QUIC datagrams"
            );
            let (mut tx, mut rx) = c.open_bi().await?;
            write(
                &mut tx,
                &Hello {
                    version: VERSION,
                    name: cfg.name.clone(),
                    car: cfg.car.clone(),
                    role,
                    lane,
                    link,
                },
            )
            .await?;
            let ok: bool = read(&mut rx).await?;
            ensure!(ok, "registration refused");
            Ok::<_, anyhow::Error>((c, tx, rx))
        };
        let (control, tx, rx) = dial.clone()(Lane::Control).await?;
        let (video, mut video_tx, _video_rx) = dial(Lane::Video).await?;
        video_tx.finish()?;
        let (send, recv) = events(control.clone(), tx, rx);
        Ok(Link {
            control,
            video,
            send,
            recv,
        })
    })
    .await?
}
pub fn send(c: &Connection, epoch: u64, data: Data) -> Result<()> {
    c.send_datagram(encode(&Packet { epoch, data })?)?;
    Ok(())
}

pub fn interval(ms: u64) -> tokio::time::Interval {
    let mut i = tokio::time::interval(Duration::from_millis(ms));
    i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    i
}
/// Small loopback Prometheus endpoint. Never expose session keys as labels.
pub async fn metrics(
    addr: Option<SocketAddr>,
    snapshot: impl Fn() -> String + Send + 'static,
) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let Some(addr) = addr else { return Ok(()) };
    ensure!(addr.ip().is_loopback(), "metrics must bind loopback");
    let server = tokio::net::TcpListener::bind(addr).await?;
    tokio::spawn(async move {
        while let Ok((mut s, _)) = server.accept().await {
            let mut buf = [0; 1024];
            if !matches!(timeout(Duration::from_millis(500),s.read(&mut buf)).await,Ok(Ok(n)) if n>0)
            {
                continue;
            }
            let body = snapshot();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(response.as_bytes()).await;
        }
    });
    Ok(())
}

/// A/B switches, read once when starting each service.
pub fn enabled(name: &str) -> bool {
    std::env::var(name).as_deref() != Ok("0")
}
