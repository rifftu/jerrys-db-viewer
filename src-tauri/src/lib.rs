use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    path::PathBuf,
    sync::Arc,
};

use postgres_native_tls::MakeTlsConnector;
use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager};
use tokio::sync::Mutex;
use tokio_postgres::{Client, SimpleQueryMessage};

/// Shape of `connections.toml`.
#[derive(Deserialize)]
struct ConfigFile {
    #[serde(default)]
    connection: Vec<ConnectionConfig>,
}

/// Same fields and defaults as a libpq service (`pg_service.conf`) entry.
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct ConnectionConfig {
    name: String,
    #[serde(default = "default_host")]
    host: String,
    #[serde(default = "default_port")]
    port: u16,
    user: String,
    /// Defaults to `user`, like libpq.
    dbname: Option<String>,
    /// Empty means none.
    #[serde(default)]
    password: String,
    /// Shell command printing the password, for secrets that rotate (see `connect`).
    /// Mutually exclusive with `password`.
    password_command: Option<String>,
    #[serde(default)]
    sslmode: SslMode,
    /// PEM file of extra trusted root certificates (e.g. the RDS CA bundle); `~/` is expanded.
    sslrootcert: Option<String>,
    /// Address to connect to instead of resolving `host`, like libpq. `host` is still the name the
    /// certificate is checked against (e.g. a tunnel on 127.0.0.1 to a TLS server).
    hostaddr: Option<IpAddr>,
    /// Defaults to "jerrys-db-viewer".
    application_name: Option<String>,
    /// Long-running shell command that opens a tunnel (SSH, SSM, kubectl port-forward…) listening
    /// on `hostaddr`:`port`. Started on first connect, shared by the connection's databases, and
    /// stopped (SIGTERM to its process group) by Reconnect or when the app quits.
    tunnel_command: Option<String>,
    /// Shown before connecting; nothing (no tunnel, no password_command, no connection) starts
    /// until the user presses Connect. Asked again after Reconnect or when the tunnel closes.
    confirm: Option<String>,
}

impl ConnectionConfig {
    fn default_dbname(&self) -> &str {
        self.dbname.as_deref().unwrap_or(&self.user)
    }
}

fn default_host() -> String {
    "localhost".into()
}

fn default_port() -> u16 {
    5432
}

/// libpq semantics: `prefer`/`require` encrypt without verifying the server
/// certificate; `verify-ca` checks the chain, `verify-full` also the hostname.
#[derive(Deserialize, Clone, Copy, Default, PartialEq)]
#[serde(rename_all = "kebab-case")]
enum SslMode {
    Disable,
    #[default]
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

/// Single-column foreign keys of one database: (table oid, column number) -> referenced column.
type FkMap = HashMap<(u32, i16), FkTarget>;

#[derive(Default)]
struct AppState {
    /// Keyed by (connection name, database).
    /// Each client comes with its connection task, so a reset can abort it.
    clients: Mutex<Clients>,
    /// Keyed by (connection name, database). Refreshed whenever the sidebar lists that
    /// database's tables; kept across reconnects, dropped when the app exits.
    fks: std::sync::Mutex<HashMap<(String, String), Arc<FkMap>>>,
    /// Connections with `confirm` that the user pressed Connect on.
    confirmed: std::sync::Mutex<HashSet<String>>,
    /// Running `tunnel_command`s by connection name. Held while one starts, so concurrent connects
    /// share it.
    tunnels: Mutex<HashMap<String, Tunnel>>,
    /// Set at startup; used to stream command output to the UI. Unset in tests.
    app: std::sync::OnceLock<tauri::AppHandle>,
    /// `password_command` output, keyed by the command. In memory only. Held while the command
    /// runs, so concurrent connects share one run (and at most one browser login).
    passwords: Mutex<HashMap<String, String>>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
struct FkTarget {
    schema: String,
    table: String,
    column: String,
}

#[derive(Serialize, Debug, PartialEq)]
struct Connection {
    name: String,
    /// The configured `dbname` (or `user`), used until another database is picked.
    dbname: String,
    /// Shown in the edit panel's review header; the password is never sent to the UI.
    host: String,
    port: u16,
    user: String,
    /// Set for connections that need the user to press Connect first.
    confirm: Option<String>,
}

#[derive(Serialize)]
struct Table {
    schema: String,
    name: String,
}

#[derive(Serialize, Default, Debug)]
struct ResultSet {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    affected: u64,
}

fn config_path() -> PathBuf {
    if let Ok(p) = std::env::var("DB_VIEWER_CONFIG") {
        return PathBuf::from(p);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config/jerrys-db-viewer/connections.toml")
}

/// Re-read on every call so edits to the config file apply without restarting.
fn load_config() -> Result<Vec<ConnectionConfig>, String> {
    let path = config_path();
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("Could not read {}: {e}\nSee connections.example.toml.", path.display()))?;
    let cfg: ConfigFile = toml::from_str(&text).map_err(|e| format!("Invalid {}: {e}", path.display()))?;
    Ok(cfg.connection)
}

type Clients = HashMap<(String, String), (Arc<Client>, tauri::async_runtime::JoinHandle<()>)>;

fn open_client(clients: &Clients, key: &(String, String)) -> Option<Arc<Client>> {
    clients.get(key).map(|(c, _)| c.clone()).filter(|c| !c.is_closed())
}

/// The clients lock is held only to look up / store a client, never while connecting, so a slow
/// connect (e.g. a password_command waiting on a browser login) doesn't block other tabs.
async fn client(state: &AppState, name: &str, database: &str) -> Result<Arc<Client>, String> {
    let key = (name.to_string(), database.to_string());
    if let Some(c) = open_client(&*state.clients.lock().await, &key) {
        return Ok(c);
    }

    let cfg = load_config()?
        .into_iter()
        .find(|c| c.name == name)
        .ok_or_else(|| format!("Unknown connection: {name}"))?;
    if cfg.confirm.is_some() && !state.confirmed.lock().unwrap().contains(name) {
        return Err(NEEDS_CONFIRM.into());
    }
    ensure_tunnel(state, &cfg).await?;
    let mut pg = tokio_postgres::Config::new();
    pg.host(&cfg.host)
        .port(cfg.port)
        .user(&cfg.user)
        .dbname(database)
        .application_name(cfg.application_name.as_deref().unwrap_or("jerrys-db-viewer"))
        // An unreachable host fails within seconds rather than leaving the tab waiting.
        .connect_timeout(std::time::Duration::from_secs(10))
        .ssl_mode(match cfg.sslmode {
            SslMode::Disable => tokio_postgres::config::SslMode::Disable,
            SslMode::Prefer => tokio_postgres::config::SslMode::Prefer,
            _ => tokio_postgres::config::SslMode::Require,
        });
    if let Some(ip) = cfg.hostaddr {
        pg.hostaddr(ip);
    }
    let (client, task) = match tls_for(&cfg)? {
        Tls::Native(tls) => spawn_connection(connect(state, &cfg, pg, tls).await?),
        Tls::Rustls(tls) => spawn_connection(connect(state, &cfg, pg, tls).await?),
    };
    let mut clients = state.clients.lock().await;
    // A concurrent call may have connected first; keep that one and close ours.
    if let Some(c) = open_client(&clients, &key) {
        task.abort();
        return Ok(c);
    }

    let client = Arc::new(client);
    clients.insert(key, (client.clone(), task));
    Ok(client)
}

type Connected<S> = (Client, tokio_postgres::Connection<tokio_postgres::Socket, S>);

fn spawn_connection<S>((client, connection): Connected<S>) -> (Client, tauri::async_runtime::JoinHandle<()>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let task = tauri::async_runtime::spawn(async move {
        if let Err(e) = connection.await {
            eprintln!("connection error: {e}");
        }
    });
    (client, task)
}

/// Connects with `password`, or with `password_command`'s output. That output is cached (shared by
/// every database of the connection); if the server rejects it (it was rotated), the command runs
/// again and the connect is retried once.
async fn connect<T>(state: &AppState, cfg: &ConnectionConfig, mut pg: tokio_postgres::Config, tls: T) -> Result<Connected<T::Stream>, String>
where
    T: tokio_postgres::tls::MakeTlsConnect<tokio_postgres::Socket> + Clone + Send + Sync,
    T::Stream: Send,
    T::TlsConnect: Send,
    <T::TlsConnect as tokio_postgres::tls::TlsConnect<tokio_postgres::Socket>>::Future: Send,
{
    let Some(cmd) = &cfg.password_command else {
        if !cfg.password.is_empty() {
            pg.password(&cfg.password);
        }
        return pg.connect(tls).await.map_err(|e| error_chain(&e));
    };
    if !cfg.password.is_empty() {
        return Err(format!("Connection {}: set password or password_command, not both.", cfg.name));
    }
    let sink = output_sink(state, &cfg.name);
    let pw = command_password(state, cmd, None, &sink).await?;
    pg.password(&pw);
    match pg.connect(tls.clone()).await {
        // Class 28 = invalid authorization (28P01 wrong password; proxies may use 28000).
        Err(e) if e.code().is_some_and(|c| c.code().starts_with("28")) => {
            let fresh = command_password(state, cmd, Some(&pw), &sink).await?;
            if fresh == pw {
                return Err(error_chain(&e));
            }
            pg.password(&fresh);
            pg.connect(tls).await.map_err(|e| error_chain(&e))
        }
        r => r.map_err(|e| error_chain(&e)),
    }
}

/// Long enough to approve a browser login (e.g. `aws sso login`) started by the command.
const PASSWORD_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// The cached output of `cmd`; runs it when nothing is cached or the cache still holds `rejected`.
async fn command_password(state: &AppState, cmd: &str, rejected: Option<&str>, sink: &OutputSink) -> Result<String, String> {
    let mut passwords = state.passwords.lock().await;
    if let Some(p) = passwords.get(cmd) {
        if Some(p.as_str()) != rejected {
            return Ok(p.clone());
        }
    }
    passwords.remove(cmd);
    let pw = run_password_command(cmd, PASSWORD_COMMAND_TIMEOUT, sink).await?;
    passwords.insert(cmd.to_string(), pw.clone());
    Ok(pw)
}

/// `sh -c cmd` in its own process group (so everything it starts can be stopped together), stdin
/// closed, output piped. Apps opened from Finder get a minimal PATH, so the usual Homebrew,
/// mise-shim and ~/.local/bin locations are appended.
fn shell(cmd: &str) -> tokio::process::Command {
    let path = std::env::var("PATH").unwrap_or_default();
    let home = std::env::var("HOME").unwrap_or_default();
    let mut c = tokio::process::Command::new("/bin/sh");
    c.arg("-c")
        .arg(cmd)
        .env("PATH", format!("{path}:/opt/homebrew/bin:/usr/local/bin:{home}/.local/share/mise/shims:{home}/.local/bin"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0);
    c
}

/// SIGTERM to a process group, so shells can run their cleanup traps.
fn terminate_group(pgid: u32) {
    let _ = std::process::Command::new("/bin/kill").arg("-TERM").arg(format!("-{pgid}")).status();
}

/// Receives each line a connection's commands print while connecting (tunnel stdout+stderr,
/// password_command stderr only: its stdout is the password).
type OutputSink = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Serialize, Clone)]
struct ConnectOutput {
    connection: String,
    line: String,
}

/// Sends a connection's command output to the UI as `connect-output` events.
fn output_sink(state: &AppState, connection: &str) -> OutputSink {
    let app = state.app.get().cloned();
    let connection = connection.to_string();
    Arc::new(move |line: &str| {
        if let Some(app) = &app {
            let _ = app.emit("connect-output", ConnectOutput { connection: connection.clone(), line: line.to_string() });
        }
    })
}

/// Error text for a connection with `confirm` that the user hasn't pressed Connect on. The UI
/// matches on it to show the Connect button again.
const NEEDS_CONFIRM: &str = "Not connected: this connection starts only when you press Connect.";

const TUNNEL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

struct Tunnel {
    child: tokio::process::Child,
    /// Tail of its stdout+stderr, for errors.
    output: Arc<std::sync::Mutex<String>>,
}

impl Tunnel {
    fn output(&self) -> String {
        self.output.lock().unwrap().trim().to_string()
    }
}

/// Starts the connection's `tunnel_command` unless it's running, and waits until
/// `hostaddr`:`port` accepts TCP connections.
async fn ensure_tunnel(state: &AppState, cfg: &ConnectionConfig) -> Result<(), String> {
    let Some(cmd) = &cfg.tunnel_command else {
        return Ok(());
    };
    let ip = cfg.hostaddr.ok_or_else(|| format!("Connection {}: tunnel_command needs hostaddr (where the tunnel listens).", cfg.name))?;
    let addr = std::net::SocketAddr::new(ip, cfg.port);
    let mut tunnels = state.tunnels.lock().await;
    if let Some(t) = tunnels.get_mut(&cfg.name) {
        if matches!(t.child.try_wait(), Ok(None)) {
            return Ok(());
        }
        let out = t.output();
        tunnels.remove(&cfg.name);
        if cfg.confirm.is_some() {
            state.confirmed.lock().unwrap().remove(&cfg.name);
            return Err(format!("{NEEDS_CONFIRM}\nThe tunnel closed:\n{out}"));
        }
    }
    if port_open(addr).await {
        return Err(format!("Something is already listening on {addr}; stop it or change the connection's port."));
    }
    let mut child = shell(cmd).spawn().map_err(|e| format!("tunnel_command could not start: {e}"))?;
    let output = Arc::new(std::sync::Mutex::new(String::new()));
    let sink = output_sink(state, &cfg.name);
    for pipe in [child.stdout.take().map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Send + Unpin>), child.stderr.take().map(|p| Box::new(p) as _)].into_iter().flatten() {
        let (output, sink) = (output.clone(), sink.clone());
        tauri::async_runtime::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(pipe).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                sink(&line);
                let mut o = output.lock().unwrap();
                o.push_str(&line);
                o.push('\n');
                if o.len() > 4000 {
                    let cut = o.len() - 3000;
                    let cut = (cut..o.len()).find(|&i| o.is_char_boundary(i)).unwrap_or(0);
                    o.drain(..cut);
                }
            }
        });
    }
    let mut tunnel = Tunnel { child, output };
    let deadline = tokio::time::Instant::now() + TUNNEL_TIMEOUT;
    loop {
        if let Ok(Some(status)) = tunnel.child.try_wait() {
            // Let the output readers catch up.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            return Err(format!("tunnel_command exited ({status}) before {addr} opened:\n{}", tunnel.output()));
        }
        if port_open(addr).await {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            stop_tunnel(&tunnel);
            return Err(format!("tunnel_command didn't open {addr} within {}s:\n{}", TUNNEL_TIMEOUT.as_secs(), tunnel.output()));
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    tunnels.insert(cfg.name.clone(), tunnel);
    Ok(())
}

async fn port_open(addr: std::net::SocketAddr) -> bool {
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(1), tokio::net::TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

fn stop_tunnel(t: &Tunnel) {
    if let Some(pid) = t.child.id() {
        terminate_group(pid);
    }
}

#[tauri::command]
fn confirm_connection(state: tauri::State<'_, AppState>, connection: String) {
    state.confirmed.lock().unwrap().insert(connection);
}

/// Runs `cmd` with `sh -c` (see `shell`) and returns stdout minus the trailing newline. A timeout
/// kills everything it started (e.g. a login still waiting on the browser).
async fn run_password_command(cmd: &str, timeout: std::time::Duration, sink: &OutputSink) -> Result<String, String> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let mut child = shell(cmd)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("password_command could not start: {e}"))?;
    let pid = child.id();
    let (mut stdout, stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let run = async {
        let read_stdout = async {
            let mut b = Vec::new();
            let _ = stdout.read_to_end(&mut b).await;
            b
        };
        // stderr goes to the UI line by line (logins, progress); stdout is the password and never does.
        let read_stderr = async {
            let mut all = String::new();
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                sink(&line);
                all.push_str(&line);
                all.push('\n');
            }
            all
        };
        let (out, err) = tokio::join!(read_stdout, read_stderr);
        (out, err, child.wait().await)
    };
    let (stdout, stderr, status) = match tokio::time::timeout(timeout, run).await {
        Ok(r) => r,
        Err(_) => {
            if let Some(pid) = pid {
                terminate_group(pid);
            }
            return Err(format!("password_command timed out after {}s.", timeout.as_secs()));
        }
    };
    let status = status.map_err(|e| format!("password_command failed: {e}"))?;
    if !status.success() {
        return Err(format!("password_command failed ({status}):\n{}", stderr.trim()));
    }
    let pw = String::from_utf8_lossy(&stdout).trim_end_matches(['\r', '\n']).to_string();
    if pw.is_empty() {
        return Err(format!("password_command printed nothing.\n{}", stderr.trim()));
    }
    Ok(pw)
}

/// The TLS backend for a connection. macOS's verifier (native-tls) requires the serverAuth EKU on
/// every server certificate, even under a custom root, and RDS cluster/instance certificates have
/// no EKU. So connections that verify against `sslrootcert` use rustls/webpki (missing EKU = any
/// usage, like OpenSSL/libpq), trusting only that file's roots, as libpq does.
enum Tls {
    Native(MakeTlsConnector),
    Rustls(tokio_postgres_rustls::MakeRustlsConnect),
}

fn tls_for(cfg: &ConnectionConfig) -> Result<Tls, String> {
    match (&cfg.sslrootcert, cfg.sslmode) {
        (Some(path), SslMode::VerifyCa | SslMode::VerifyFull) => {
            let verifier = rustls_verifier(read_roots(path)?, cfg.sslmode == SslMode::VerifyFull)?;
            let config = rustls::ClientConfig::builder_with_provider(ring_provider())
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_no_client_auth();
            Ok(Tls::Rustls(tokio_postgres_rustls::MakeRustlsConnect::new(config)))
        }
        _ => Ok(Tls::Native(native_tls_connector(cfg)?)),
    }
}

/// libpq `sslmode` semantics with the system roots.
fn native_tls_connector(cfg: &ConnectionConfig) -> Result<MakeTlsConnector, String> {
    let tls = native_tls::TlsConnector::builder()
        .danger_accept_invalid_certs(matches!(cfg.sslmode, SslMode::Prefer | SslMode::Require))
        .danger_accept_invalid_hostnames(cfg.sslmode != SslMode::VerifyFull)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(MakeTlsConnector::new(tls))
}

/// ring rather than aws-lc-rs (rustls' default): pure Rust plus a little C, no cmake. Deprecated
/// only for lacking post-quantum key exchange, which Postgres connections don't need.
#[allow(deprecated)]
fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Every certificate in a PEM bundle; `~/` is expanded.
fn read_roots(p: &str) -> Result<Vec<rustls::pki_types::CertificateDer<'static>>, String> {
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    let path = match p.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(p),
    };
    let pem = std::fs::read(&path).map_err(|e| format!("Could not read sslrootcert {}: {e}", path.display()))?;
    let certs = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Bad certificate in sslrootcert {}: {e}", path.display()))?;
    if certs.is_empty() {
        return Err(format!("No certificates in sslrootcert {}", path.display()));
    }
    Ok(certs)
}

/// verify-full: chain to `roots` and hostname. verify-ca: chain only.
fn rustls_verifier(
    roots: Vec<rustls::pki_types::CertificateDer<'static>>,
    check_hostname: bool,
) -> Result<Arc<dyn rustls::client::danger::ServerCertVerifier>, String> {
    let mut store = rustls::RootCertStore::empty();
    for c in roots {
        store.add(c).map_err(|e| format!("Bad certificate in sslrootcert: {e}"))?;
    }
    let webpki = rustls::client::WebPkiServerVerifier::builder_with_provider(
        Arc::new(store),
        ring_provider(),
    )
    .build()
    .map_err(|e| e.to_string())?;
    Ok(if check_hostname { webpki } else { Arc::new(IgnoreHostname(webpki)) })
}

/// webpki verification that accepts a certificate for another name (libpq's verify-ca). The
/// name is checked after the chain, so a name error means the chain was fine.
#[derive(Debug)]
struct IgnoreHostname(Arc<rustls::client::WebPkiServerVerifier>);

impl rustls::client::danger::ServerCertVerifier for IgnoreHostname {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        use rustls::CertificateError::{NotValidForName, NotValidForNameContext};
        match self.0.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now) {
            Err(rustls::Error::InvalidCertificate(NotValidForName | NotValidForNameContext { .. })) => {
                Ok(rustls::client::danger::ServerCertVerified::assertion())
            }
            r => r,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

/// tokio-postgres errors keep the cause (e.g. why a TLS handshake failed) in `source()`.
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        s.push_str(": ");
        s.push_str(&c.to_string());
        cause = c.source();
    }
    s
}

/// Drops every open connection; the next query on each reconnects. Aborting the connection
/// task closes the socket, so queries stuck on a dead connection (e.g. after a network change,
/// where the client doesn't notice it's closed) fail right away instead of hanging.
/// Also stops every tunnel and forgets Connect confirmations.
async fn reset(state: &AppState) {
    for (_, (_, task)) in state.clients.lock().await.drain() {
        task.abort();
    }
    for (_, t) in state.tunnels.lock().await.drain() {
        stop_tunnel(&t);
    }
    state.confirmed.lock().unwrap().clear();
}

#[tauri::command]
async fn reset_connections(state: tauri::State<'_, AppState>) -> Result<(), String> {
    reset(&state).await;
    Ok(())
}

/// Runs SQL via the simple query protocol, so every value comes back as text
/// and no per-type decoding is needed. Returns one result set per statement.
async fn simple_query(client: &Client, sql: &str) -> Result<Vec<ResultSet>, String> {
    let mut sets = Vec::new();
    let mut current: Option<ResultSet> = None;
    for msg in client.simple_query(sql).await.map_err(format_db_error)? {
        match msg {
            SimpleQueryMessage::RowDescription(cols) => {
                current = Some(ResultSet {
                    columns: cols.iter().map(|c| c.name().to_string()).collect(),
                    ..Default::default()
                });
            }
            SimpleQueryMessage::Row(row) => {
                let set = current.get_or_insert_with(Default::default);
                set.rows.push((0..row.len()).map(|i| row.get(i).map(str::to_string)).collect());
            }
            SimpleQueryMessage::CommandComplete(n) => {
                let mut set = current.take().unwrap_or_default();
                set.affected = n;
                sets.push(set);
            }
            _ => {}
        }
    }
    Ok(sets)
}

fn format_db_error(e: tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => {
            let mut s = format!("{}: {}", db.severity(), db.message());
            if let Some(d) = db.detail() {
                s.push_str(&format!("\nDETAIL: {d}"));
            }
            if let Some(h) = db.hint() {
                s.push_str(&format!("\nHINT: {h}"));
            }
            s
        }
        None => e.to_string(),
    }
}

#[tauri::command]
fn list_connections() -> Result<Vec<Connection>, String> {
    Ok(load_config()?
        .iter()
        .map(|c| Connection {
            name: c.name.clone(),
            dbname: c.default_dbname().to_string(),
            host: c.host.clone(),
            port: c.port,
            user: c.user.clone(),
            confirm: c.confirm.clone(),
        })
        .collect())
}

/// Lists databases on the server, queried through the currently selected one.
#[tauri::command]
async fn list_databases(
    state: tauri::State<'_, AppState>,
    connection: String,
    database: String,
) -> Result<Vec<String>, String> {
    let client = client(&state, &connection, &database).await?;
    let sets = simple_query(
        &client,
        "SELECT datname FROM pg_database WHERE datallowconn AND NOT datistemplate ORDER BY datname",
    )
    .await?;
    Ok(sets.into_iter().flat_map(|s| s.rows).filter_map(|mut r| r.remove(0)).collect())
}

const FK_SQL: &str = "SELECT c.conrelid, c.conkey[1], n.nspname, t.relname, a.attname \
     FROM pg_constraint c \
     JOIN pg_class t ON t.oid = c.confrelid \
     JOIN pg_namespace n ON n.oid = t.relnamespace \
     JOIN pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = c.confkey[1] \
     WHERE c.contype = 'f' AND cardinality(c.conkey) = 1";

fn parse_fks(sets: Vec<ResultSet>) -> FkMap {
    let mut map = FkMap::new();
    for r in sets.into_iter().flat_map(|s| s.rows) {
        let (Some(Some(rel)), Some(Some(att))) = (r[0].as_ref().map(|v| v.parse().ok()), r[1].as_ref().map(|v| v.parse().ok())) else {
            continue;
        };
        let text = |i: usize| r[i].clone().unwrap_or_default();
        // A column with several FKs keeps the first.
        map.entry((rel, att)).or_insert(FkTarget { schema: text(2), table: text(3), column: text(4) });
    }
    map
}

/// Lists tables and, pipelined on the same connection, refreshes the database's FK cache.
async fn tables(state: &AppState, connection: &str, database: &str) -> Result<Vec<Table>, String> {
    let client = client(state, connection, database).await?;
    let (tables, fks) = tokio::join!(
        simple_query(
            &client,
            "SELECT table_schema, table_name FROM information_schema.tables \
             WHERE table_schema NOT IN ('pg_catalog', 'information_schema') \
             ORDER BY table_schema <> 'public', table_schema, table_name",
        ),
        simple_query(&client, FK_SQL),
    );
    // An FK lookup failure just means no links; keep any previous cache.
    if let Ok(fks) = fks {
        state
            .fks
            .lock()
            .unwrap()
            .insert((connection.to_string(), database.to_string()), Arc::new(parse_fks(fks)));
    }
    Ok(tables?
        .into_iter()
        .flat_map(|s| s.rows)
        .map(|r| Table {
            schema: r[0].clone().unwrap_or_default(),
            name: r[1].clone().unwrap_or_default(),
        })
        .collect())
}

#[tauri::command]
async fn list_tables(
    state: tauri::State<'_, AppState>,
    connection: String,
    database: String,
) -> Result<Vec<Table>, String> {
    tables(&state, &connection, &database).await
}

/// For each output column of `sql`, the FK it reads from (if any). Uses a server-side
/// describe (parse only, nothing is executed) plus the cached FK map. `None` when the SQL
/// can't be described (e.g. several statements) or the database's FKs aren't cached.
async fn describe(state: &AppState, connection: &str, database: &str, sql: &str) -> Option<Vec<Option<FkTarget>>> {
    let fks = state.fks.lock().unwrap().get(&(connection.to_string(), database.to_string())).cloned()?;
    let client = client(state, connection, database).await.ok()?;
    let stmt = client.prepare(sql).await.ok()?;
    Some(
        stmt.columns()
            .iter()
            .map(|c| fks.get(&(c.table_oid()?, c.column_id()?)).cloned())
            .collect(),
    )
}

#[tauri::command]
async fn describe_columns(
    state: tauri::State<'_, AppState>,
    connection: String,
    database: String,
    sql: String,
) -> Result<Option<Vec<Option<FkTarget>>>, String> {
    Ok(describe(&state, &connection, &database, &sql).await)
}

fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// (schema, table) of every relation scan in an EXPLAIN (VERBOSE, FORMAT JSON) plan, in plan
/// order; a table scanned twice (self-join) appears twice.
fn plan_relations(v: &serde_json::Value, out: &mut Vec<(String, String)>) {
    match v {
        serde_json::Value::Object(m) => {
            if let (Some(schema), Some(rel)) =
                (m.get("Schema").and_then(|x| x.as_str()), m.get("Relation Name").and_then(|x| x.as_str()))
            {
                out.push((schema.to_string(), rel.to_string()));
            }
            m.values().for_each(|x| plan_relations(x, out));
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| plan_relations(x, out)),
        _ => {}
    }
}

/// Plain-text metadata for every table `sql` touches. Tables come from EXPLAIN (planned,
/// not executed), so joins, subqueries and UPDATE/DELETE targets count; views show as
/// their underlying tables. Two round trips: the EXPLAIN, then one batched catalog query.
async fn tables_info_text(state: &AppState, connection: &str, database: &str, sql: &str) -> Result<String, String> {
    let client = client(state, connection, database).await?;
    let plan = simple_query(&client, &format!("EXPLAIN (VERBOSE, COSTS OFF, FORMAT JSON) {sql}")).await?;
    let json: String = plan.into_iter().flat_map(|s| s.rows).filter_map(|mut r| r.remove(0)).collect();
    let plan: serde_json::Value = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    let mut rels = Vec::new();
    plan_relations(&plan, &mut rels);
    let mut seen = Vec::new();
    rels.retain(|r| if seen.contains(r) { false } else { seen.push(r.clone()); true });
    if rels.is_empty() {
        return Ok("No tables referenced.".into());
    }
    let arr = format!(
        "ARRAY[{}]::regclass[]",
        rels.iter()
            .map(|(s, t)| quote_literal(&format!("{}.{}", quote_ident(s), quote_ident(t))))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let sets = simple_query(
        &client,
        &format!(
            "SELECT c.oid, n.nspname, c.relname, c.reltuples::bigint, pg_size_pretty(pg_total_relation_size(c.oid)), \
                    obj_description(c.oid, 'pg_class') \
               FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = ANY ({arr}); \
             SELECT a.attrelid, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, pg_get_expr(d.adbin, d.adrelid) \
               FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
              WHERE a.attrelid = ANY ({arr}) AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attrelid, a.attnum; \
             SELECT conrelid, conname, pg_get_constraintdef(oid) FROM pg_constraint \
              WHERE conrelid = ANY ({arr}) ORDER BY conrelid, contype, conname; \
             SELECT indrelid, pg_get_indexdef(indexrelid) FROM pg_index WHERE indrelid = ANY ({arr}) ORDER BY indrelid, indexrelid"
        ),
    )
    .await?;
    let [tables, cols, cons, idx]: [Vec<Vec<Option<String>>>; 4] =
        sets.into_iter().map(|s| s.rows).collect::<Vec<_>>().try_into().map_err(|_| "unexpected catalog result")?;
    let v = |r: &Vec<Option<String>>, i: usize| r[i].clone().unwrap_or_default();

    let mut out = String::new();
    // Plan order, which follows the query.
    for (schema, table) in &rels {
        let Some(t) = tables.iter().find(|t| v(t, 1) == *schema && v(t, 2) == *table) else { continue };
        let oid = v(t, 0);
        let rows = match v(t, 3).as_str() {
            "-1" => "?".to_string(),
            n => n.to_string(),
        };
        out.push_str(&format!("{schema}.{table}  (~{rows} rows, {})\n", v(t, 4)));
        if let Some(c) = &t[5] {
            out.push_str(&format!("  -- {c}\n"));
        }
        out.push_str("columns:\n");
        for c in cols.iter().filter(|c| v(c, 0) == oid) {
            let not_null = if v(c, 3) == "t" { "  not null" } else { "" };
            let default = c[4].as_ref().map(|d| format!("  default {d}")).unwrap_or_default();
            out.push_str(&format!("  {}  {}{not_null}{default}\n", v(c, 1), v(c, 2)));
        }
        let cs: Vec<_> = cons.iter().filter(|c| v(c, 0) == oid).collect();
        if !cs.is_empty() {
            out.push_str("constraints:\n");
            cs.iter().for_each(|c| out.push_str(&format!("  {}  {}\n", v(c, 1), v(c, 2))));
        }
        let is: Vec<_> = idx.iter().filter(|i| v(i, 0) == oid).collect();
        if !is.is_empty() {
            out.push_str("indexes:\n");
            is.iter().for_each(|i| out.push_str(&format!("  {}\n", v(i, 1))));
        }
        out.push('\n');
    }
    Ok(out)
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct ColumnMeta {
    name: String,
    /// pg_type.typcategory (S string, B bool, N numeric, A array, D date/time, ...).
    category: String,
    typname: String,
    /// format_type(), e.g. "character varying(255)", for annotating generated SQL.
    display_type: String,
    not_null: bool,
    has_default: bool,
    generated: bool,
    identity: bool,
    #[serde(skip)]
    attnum: i16,
}

#[derive(Serialize, Debug)]
struct TableMeta {
    columns: Vec<ColumnMeta>,
    /// Column names of the primary key (first) and plain unique indexes (no predicate/expressions).
    keys: Vec<Vec<String>>,
    #[serde(skip)]
    oid: u32,
}

/// Columns and unique keys of one table, for generating row-level SQL. One round trip.
async fn table_meta_of(state: &AppState, connection: &str, database: &str, schema: &str, table: &str) -> Result<TableMeta, String> {
    let client = client(state, connection, database).await?;
    let reg = format!("{}::regclass", quote_literal(&format!("{}.{}", quote_ident(schema), quote_ident(table))));
    let sets = simple_query(
        &client,
        &format!(
            "SELECT a.attname, t.typcategory, t.typname, a.attnotnull, a.atthasdef, a.attgenerated <> '', a.attidentity <> '', \
                    a.attrelid, a.attnum, format_type(a.atttypid, a.atttypmod) \
               FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid \
              WHERE a.attrelid = {reg} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum; \
             SELECT (SELECT json_agg(a.attname ORDER BY k.o) FROM unnest(i.indkey) WITH ORDINALITY k(n, o) \
                       JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.n) \
               FROM pg_index i \
              WHERE i.indrelid = {reg} AND i.indisunique AND i.indisvalid AND i.indpred IS NULL AND i.indexprs IS NULL \
              ORDER BY i.indisprimary DESC, i.indexrelid"
        ),
    )
    .await?;
    let [cols, keys]: [Vec<Vec<Option<String>>>; 2] =
        sets.into_iter().map(|s| s.rows).collect::<Vec<_>>().try_into().map_err(|_| "unexpected catalog result")?;
    let text = |r: &Vec<Option<String>>, i: usize| r[i].clone().unwrap_or_default();
    let flag = |r: &Vec<Option<String>>, i: usize| r[i].as_deref() == Some("t");
    Ok(TableMeta {
        columns: cols
            .iter()
            .map(|r| ColumnMeta {
                name: text(r, 0),
                category: text(r, 1),
                typname: text(r, 2),
                display_type: text(r, 9),
                not_null: flag(r, 3),
                has_default: flag(r, 4),
                generated: flag(r, 5),
                identity: flag(r, 6),
                attnum: text(r, 8).parse().unwrap_or(0),
            })
            .collect(),
        oid: cols.first().and_then(|r| text(r, 7).parse().ok()).unwrap_or(0),
        keys: keys.iter().filter_map(|r| serde_json::from_str(r[0].as_deref()?).ok()).collect(),
    })
}

/// What the edit panel's row shortcuts need for a tab's last query.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct EditContext {
    schema: String,
    table: String,
    #[serde(flatten)]
    meta: TableMeta,
    /// Per result column: the table column it reads directly (so aliases still map), or null
    /// for anything else (expressions, aggregates).
    result_columns: Vec<Option<String>>,
}

/// Decides whether row shortcuts can target `sql`'s results, and returns what generating the
/// SQL needs. Allowed: one SELECT over exactly one table scan (WHERE / ORDER BY / LIMIT /
/// column lists are fine); joins, self-joins, subqueries on other tables and views are not.
/// Two round trips: describe + EXPLAIN pipelined (neither executes the query), then the catalog.
async fn edit_context_of(state: &AppState, connection: &str, database: &str, sql: &str) -> Result<EditContext, String> {
    let client = client(state, connection, database).await?;
    let explain = format!("EXPLAIN (VERBOSE, COSTS OFF, FORMAT JSON) {sql}");
    let (stmt, plan) = tokio::join!(client.prepare(sql), simple_query(&client, &explain));
    let stmt = stmt.map_err(|_| "Only a single SELECT statement is supported".to_string())?;
    let plan = plan.map_err(|_| "Only a single SELECT statement is supported".to_string())?;
    let json: String = plan.into_iter().flat_map(|s| s.rows).filter_map(|mut r| r.remove(0)).collect();
    let mut rels = Vec::new();
    plan_relations(&serde_json::from_str(&json).map_err(|e| e.to_string())?, &mut rels);
    let [(schema, table)]: [(String, String); 1] = rels
        .try_into()
        .map_err(|_| "Only queries reading exactly one table (no joins or subqueries) are supported".to_string())?;
    let meta = table_meta_of(state, connection, database, &schema, &table).await?;
    let result_columns = stmt
        .columns()
        .iter()
        .map(|c| {
            let (oid, attnum) = (c.table_oid()?, c.column_id()?);
            (oid == meta.oid).then(|| meta.columns.iter().find(|m| m.attnum == attnum).map(|m| m.name.clone()))?
        })
        .collect::<Vec<_>>();
    // e.g. a view (its columns aren't the base table's) or only aggregates: not a view of rows.
    if result_columns.iter().all(Option::is_none) {
        return Err(format!("No result column comes directly from {schema}.{table}"));
    }
    Ok(EditContext { schema, table, meta, result_columns })
}

#[tauri::command]
async fn edit_context(
    state: tauri::State<'_, AppState>,
    connection: String,
    database: String,
    sql: String,
) -> Result<EditContext, String> {
    edit_context_of(&state, &connection, &database, &sql).await
}

/// One FK between the queried table and another table. `cols` are always the queried table's
/// columns and `other_cols` the other table's (same order), so following it from a row is
/// `SELECT * FROM other WHERE other_cols[i] = row[cols[i]]` in either direction.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct Relation {
    constraint: String,
    schema: String,
    table: String,
    cols: Vec<String>,
    other_cols: Vec<String>,
    /// "cascade" / "restrict" / "set null" / "set default"; None for the default (no action).
    on_delete: Option<String>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct Relations {
    schema: String,
    table: String,
    /// Tables the queried table references.
    parents: Vec<Relation>,
    /// Tables referencing the queried table.
    children: Vec<Relation>,
    /// Per result column, the queried table's column it reads directly, or null (computed,
    /// or the query couldn't be described). Lets the UI read FK values from a selected row.
    result_columns: Vec<Option<String>>,
    /// Per result column, its name in the results (the alias, if any); for joining onto them.
    result_names: Vec<String>,
}

/// FK relations of the single table `sql` reads (a self-join counts as one table). Two round
/// trips: describe + EXPLAIN pipelined (neither executes), then one batched catalog query.
/// Per-partition clones of FKs (conparentid <> 0) are skipped so each FK shows once.
async fn relations_of(state: &AppState, connection: &str, database: &str, sql: &str) -> Result<Relations, String> {
    let client = client(state, connection, database).await?;
    let explain = format!("EXPLAIN (VERBOSE, COSTS OFF, FORMAT JSON) {sql}");
    let (stmt, plan) = tokio::join!(client.prepare(sql), simple_query(&client, &explain));
    let json: String = plan?.into_iter().flat_map(|s| s.rows).filter_map(|mut r| r.remove(0)).collect();
    let mut rels = Vec::new();
    plan_relations(&serde_json::from_str(&json).map_err(|e| e.to_string())?, &mut rels);
    rels.sort();
    rels.dedup();
    let (schema, table) = match rels.as_slice() {
        [] => return Err("No tables referenced.".into()),
        [one] => one.clone(),
        _ => return Err("Relations are only shown for queries reading a single table.".into()),
    };
    let reg = format!("{}::regclass", quote_literal(&format!("{}.{}", quote_ident(&schema), quote_ident(&table))));
    // Column names of a constraint side, in key order, as JSON (safe for odd names).
    let cols = |rel: &str, key: &str| {
        format!(
            "(SELECT json_agg(a.attname ORDER BY k.o) FROM unnest(c.{key}) WITH ORDINALITY k(n, o) \
               JOIN pg_attribute a ON a.attrelid = c.{rel} AND a.attnum = k.n)"
        )
    };
    let fks = |this_rel: &str, other_rel: &str| {
        let (this_key, other_key) = if this_rel == "conrelid" { ("conkey", "confkey") } else { ("confkey", "conkey") };
        format!(
            "SELECT c.conname, n.nspname, t.relname, {}, {}, c.confdeltype \
               FROM pg_constraint c JOIN pg_class t ON t.oid = c.{other_rel} JOIN pg_namespace n ON n.oid = t.relnamespace \
              WHERE c.contype = 'f' AND c.conparentid = 0 AND c.{this_rel} = {reg} ORDER BY 2, 3, 1",
            cols(this_rel, this_key),
            cols(other_rel, other_key),
        )
    };
    let sets = simple_query(
        &client,
        &format!(
            "{}; {}; SELECT attrelid, attnum, attname FROM pg_attribute WHERE attrelid = {reg} AND attnum > 0 AND NOT attisdropped",
            fks("conrelid", "confrelid"),
            fks("confrelid", "conrelid"),
        ),
    )
    .await?;
    let [parents, children, attrs]: [Vec<Vec<Option<String>>>; 3] =
        sets.into_iter().map(|s| s.rows).collect::<Vec<_>>().try_into().map_err(|_| "unexpected catalog result")?;
    let v = |r: &Vec<Option<String>>, i: usize| r[i].clone().unwrap_or_default();
    let list = |r: &Vec<Option<String>>, i: usize| -> Vec<String> {
        serde_json::from_str(r[i].as_deref().unwrap_or("[]")).unwrap_or_default()
    };
    let relation = |r: &Vec<Option<String>>| Relation {
        constraint: v(r, 0),
        schema: v(r, 1),
        table: v(r, 2),
        cols: list(r, 3),
        other_cols: list(r, 4),
        // confdeltype: a = no action (default), r = restrict, c = cascade, n = set null, d = set default.
        on_delete: match v(r, 5).as_str() {
            "r" => Some("restrict"),
            "c" => Some("cascade"),
            "n" => Some("set null"),
            "d" => Some("set default"),
            _ => None,
        }
        .map(str::to_string),
    };
    // Map result columns onto the table via describe (table oid + attnum); empty if describe failed.
    let oid: Option<u32> = attrs.first().and_then(|r| v(r, 0).parse().ok());
    let (result_columns, result_names) = match stmt {
        Ok(stmt) => (
            stmt.columns()
                .iter()
                .map(|c| {
                    (c.table_oid()? == oid?)
                        .then(|| attrs.iter().find(|a| v(a, 1).parse::<i16>().ok() == c.column_id()).map(|a| v(a, 2)))?
                })
                .collect(),
            stmt.columns().iter().map(|c| c.name().to_string()).collect(),
        ),
        Err(_) => (Vec::new(), Vec::new()),
    };
    Ok(Relations {
        schema,
        table,
        parents: parents.iter().map(relation).collect(),
        children: children.iter().map(relation).collect(),
        result_columns,
        result_names,
    })
}

#[tauri::command]
async fn table_relations(
    state: tauri::State<'_, AppState>,
    connection: String,
    database: String,
    sql: String,
) -> Result<Relations, String> {
    relations_of(&state, &connection, &database, &sql).await
}

#[tauri::command]
async fn tables_info(
    state: tauri::State<'_, AppState>,
    connection: String,
    database: String,
    sql: String,
) -> Result<String, String> {
    tables_info_text(&state, &connection, &database, &sql).await
}

#[tauri::command]
async fn run_query(
    state: tauri::State<'_, AppState>,
    connection: String,
    database: String,
    sql: String,
) -> Result<Vec<ResultSet>, String> {
    let client = client(&state, &connection, &database).await?;
    simple_query(&client, &sql).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Amazon Root CA 1 (public, from https://www.amazontrust.com/repository/).
    const AMAZON_ROOT_CA_1: &str = "-----BEGIN CERTIFICATE-----\nMIIDQTCCAimgAwIBAgITBmyfz5m/jAo54vB4ikPmljZbyjANBgkqhkiG9w0BAQsF\nADA5MQswCQYDVQQGEwJVUzEPMA0GA1UEChMGQW1hem9uMRkwFwYDVQQDExBBbWF6\nb24gUm9vdCBDQSAxMB4XDTE1MDUyNjAwMDAwMFoXDTM4MDExNzAwMDAwMFowOTEL\nMAkGA1UEBhMCVVMxDzANBgNVBAoTBkFtYXpvbjEZMBcGA1UEAxMQQW1hem9uIFJv\nb3QgQ0EgMTCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoCggEBALJ4gHHKeNXj\nca9HgFB0fW7Y14h29Jlo91ghYPl0hAEvrAIthtOgQ3pOsqTQNroBvo3bSMgHFzZM\n9O6II8c+6zf1tRn4SWiw3te5djgdYZ6k/oI2peVKVuRF4fn9tBb6dNqcmzU5L/qw\nIFAGbHrQgLKm+a/sRxmPUDgH3KKHOVj4utWp+UhnMJbulHheb4mjUcAwhmahRWa6\nVOujw5H5SNz/0egwLX0tdHA114gk957EWW67c4cX8jJGKLhD+rcdqsq08p8kDi1L\n93FcXmn/6pUCyziKrlA4b9v7LWIbxcceVOF34GfID5yHI9Y/QCB/IIDEgEw+OyQm\njgSubJrIqg0CAwEAAaNCMEAwDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMC\nAYYwHQYDVR0OBBYEFIQYzIU07LwMlJQuCFmcx7IQTgoIMA0GCSqGSIb3DQEBCwUA\nA4IBAQCY8jdaQZChGsV2USggNiMOruYou6r4lK5IpDB/G/wkjUu0yKGX9rbxenDI\nU5PMCCjjmCXPI6T53iHTfIUJrU6adTrCC2qJeHZERxhlbI1Bjjt/msv0tadQ1wUs\nN+gDS63pYaACbvXy8MWy7Vu33PqUXHeeE6V/Uq2V8viTO96LXFvKWlJbYK8U90vv\no/ufQJVtMVT8QtPHRh8jrdkPSHCa2XV4cdFyQzR1bldZwgJcJmApzyMZFo6IQ6XU\n5MsI+yMRQ+hDKXJioaldXgjUkK642M4UwtBV8ob2xJNDd2ZhwLnoQdeXeGADbkpy\nrqXRfboQnoZsG4q5WTP468SQvvG5\n-----END CERTIFICATE-----";

    fn cfg(extra: &str) -> ConnectionConfig {
        toml::from_str(&format!("name = \"x\"\nuser = \"u\"\n{extra}")).unwrap()
    }

    #[test]
    fn example_config_parses() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../connections.example.toml")).unwrap();
        let cfg: ConfigFile = toml::from_str(&text).unwrap();
        assert!(cfg.connection.iter().any(|c| c.password_command.as_deref().is_some_and(|p| p.contains("aws sso login"))));
    }

    #[test]
    fn sslrootcert_loads_every_certificate() {
        let bundle = format!("junk\n{AMAZON_ROOT_CA_1}\n\n{AMAZON_ROOT_CA_1}\n");
        let path = std::env::temp_dir().join("db-viewer-test-bundle.pem");
        std::fs::write(&path, &bundle).unwrap();
        assert_eq!(read_roots(path.to_str().unwrap()).unwrap().len(), 2);
        let with = |mode: &str| cfg(&format!("sslmode = \"{mode}\"\nsslrootcert = {:?}", path));
        assert!(matches!(tls_for(&with("verify-full")), Ok(Tls::Rustls(_))));
        assert!(matches!(tls_for(&with("verify-ca")), Ok(Tls::Rustls(_))));
        assert!(matches!(tls_for(&with("require")), Ok(Tls::Native(_))), "nothing to verify");
        assert!(matches!(tls_for(&cfg("sslmode = \"verify-full\"")), Ok(Tls::Native(_))), "system roots");
        std::fs::write(&path, "nothing here").unwrap();
        let err = read_roots(path.to_str().unwrap()).err().unwrap();
        assert!(err.starts_with("No certificates"), "{err}");
        let err = read_roots("~/definitely/missing.pem").err().unwrap();
        assert!(err.contains("Could not read sslrootcert") && !err.contains('~'), "{err}");
    }

    /// RDS cluster certificates have no extended key usage, which macOS's verifier rejects.
    #[test]
    fn rustls_verifier_accepts_certificates_without_eku() {
        use rustls::pki_types::{ServerName, UnixTime};
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::new(ca_params, ca_key);
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf_params = rcgen::CertificateParams::new(vec!["db.example.com".to_string()]).unwrap();
        assert!(leaf_params.extended_key_usages.is_empty());
        let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
        let other_ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap().self_signed(&rcgen::KeyPair::generate().unwrap()).unwrap();

        let verify = |roots: &rcgen::Certificate, full: bool, name: &'static str| {
            rustls_verifier(vec![roots.der().clone()], full)
                .unwrap()
                .verify_server_cert(leaf.der(), &[], &ServerName::try_from(name).unwrap(), &[], UnixTime::now())
                .map(|_| ())
        };
        assert!(verify(&ca, true, "db.example.com").is_ok(), "verify-full, no EKU");
        assert!(verify(&ca, true, "other.example.com").is_err(), "verify-full checks the name");
        assert!(verify(&ca, false, "other.example.com").is_ok(), "verify-ca ignores the name");
        assert!(verify(&other_ca, false, "db.example.com").is_err(), "verify-ca still checks the chain");
    }

    #[tokio::test]
    async fn password_command_output() {
        let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink: OutputSink = {
            let lines = lines.clone();
            Arc::new(move |l: &str| lines.lock().unwrap().push(l.to_string()))
        };
        let run = |cmd: &'static str| run_password_command(cmd, std::time::Duration::from_secs(5), &sink);
        // stderr is streamed to the UI; stdout (the password) never is.
        assert_eq!(run("echo 'Opening browser…' >&2; echo secret; echo done >&2").await.unwrap(), "secret");
        assert_eq!(*lines.lock().unwrap(), ["Opening browser…", "done"]);
        assert_eq!(run("printf 'p w\\n'").await.unwrap(), "p w", "only the newline is trimmed");
        let err = run("echo nope >&2; exit 3").await.unwrap_err();
        assert!(err.contains("failed") && err.contains("nope"), "{err}");
        // A failing first stage of a pipe still exits 0; its stderr explains the empty output.
        let err = run("(echo expired >&2; false) | cat").await.unwrap_err();
        assert!(err.contains("printed nothing") && err.contains("expired"), "{err}");

        // A timeout kills the whole process group, not just the shell.
        let marker = std::env::temp_dir().join("db-viewer-test-pwcmd-orphan");
        let _ = std::fs::remove_file(&marker);
        let cmd = format!("(sleep 1; touch {:?}) & wait", marker);
        let err = run_password_command(&cmd, std::time::Duration::from_millis(300), &sink).await.unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        assert!(!marker.exists(), "background child outlived the timeout");
    }

    /// Needs a scratch database on localhost with user `postgres`, password `test`,
    /// listening on `DB_VIEWER_TEST_PORT` (see LESSONS.md).
    #[tokio::test]
    async fn query_roundtrip() {
        let Ok(port) = std::env::var("DB_VIEWER_TEST_PORT") else {
            eprintln!("DB_VIEWER_TEST_PORT not set, skipping");
            return;
        };
        let path = std::env::temp_dir().join("db-viewer-test-connections.toml");
        std::fs::write(
            &path,
            format!("[[connection]]\nname = \"t\"\nport = {port}\nuser = \"postgres\"\npassword = \"test\"\nsslmode = \"disable\"\n"),
        )
        .unwrap();
        std::env::set_var("DB_VIEWER_CONFIG", &path);

        // dbname defaults to user.
        assert_eq!(
            list_connections().unwrap(),
            vec![Connection {
                name: "t".into(),
                dbname: "postgres".into(),
                host: "localhost".into(),
                port: port.parse().unwrap(),
                user: "postgres".into(),
                confirm: None,
            }]
        );
        let state = AppState::default();
        let c = client(&state, "t", "postgres").await.unwrap();
        let sets = simple_query(
            &c,
            "DROP TABLE IF EXISTS dbv_t; CREATE TABLE dbv_t (id int, name text); \
             INSERT INTO dbv_t VALUES (1, 'a'), (2, NULL); SELECT * FROM dbv_t ORDER BY id; \
             SELECT 1 WHERE false",
        )
        .await
        .unwrap();
        assert_eq!(sets[2].affected, 2);
        assert_eq!(sets[3].columns, vec!["id", "name"]);
        assert_eq!(sets[3].rows, vec![vec![Some("1".into()), Some("a".into())], vec![Some("2".into()), None]]);
        // Empty result still reports its columns.
        assert_eq!(sets[4].columns, vec!["?column?"]);
        assert!(sets[4].rows.is_empty());

        let err = simple_query(&c, "SELECT * FROM nope").await.unwrap_err();
        assert!(err.contains("does not exist"), "{err}");
        // Same client is reused after an error.
        assert!(Arc::ptr_eq(&c, &client(&state, "t", "postgres").await.unwrap()));

        // FK links: cache is filled by listing tables, then describe maps result columns to it.
        simple_query(
            &c,
            "DROP TABLE IF EXISTS dbv_child, dbv_parent CASCADE; DROP TYPE IF EXISTS dbv_mood; \
             CREATE TYPE dbv_mood AS ENUM ('ok'); \
             CREATE TABLE dbv_parent (pid int PRIMARY KEY, label text); \
             CREATE TABLE dbv_child (id int, parent_id int REFERENCES dbv_parent (pid), mood dbv_mood)",
        )
        .await
        .unwrap();
        assert_eq!(describe(&state, "t", "postgres", "SELECT * FROM dbv_child").await, None, "no cache yet");
        tables(&state, "t", "postgres").await.unwrap();
        let parent = Some(FkTarget { schema: "public".into(), table: "dbv_parent".into(), column: "pid".into() });
        assert_eq!(
            describe(&state, "t", "postgres", "SELECT * FROM dbv_child").await,
            Some(vec![None, parent.clone(), None]),
            "custom enum column still describes"
        );
        assert_eq!(
            describe(&state, "t", "postgres", "SELECT ch.parent_id AS p, 1 AS one FROM dbv_child ch").await,
            Some(vec![parent, None])
        );
        assert_eq!(describe(&state, "t", "postgres", "SELECT 1; SELECT 2").await, None);

        // Table metadata for every table a query touches (joins and UPDATE targets included).
        let info = tables_info_text(&state, "t", "postgres", "SELECT ch.id FROM dbv_child ch JOIN dbv_parent p ON p.pid = ch.parent_id")
            .await
            .unwrap();
        assert!(info.contains("public.dbv_child") && info.contains("public.dbv_parent"), "{info}");
        assert!(info.contains("parent_id  integer"), "{info}");
        assert!(info.contains("FOREIGN KEY (parent_id) REFERENCES dbv_parent(pid)"), "{info}");
        assert!(info.contains("CREATE UNIQUE INDEX dbv_parent_pkey"), "{info}");
        let info = tables_info_text(&state, "t", "postgres", "UPDATE dbv_parent SET label = 'x' WHERE pid = 1").await.unwrap();

        // Relations: single-table queries only (a self-join is one table); both directions.
        let r = relations_of(&state, "t", "postgres", "SELECT * FROM dbv_parent WHERE pid > 0 ORDER BY pid LIMIT 5").await.unwrap();
        assert_eq!((r.schema.as_str(), r.table.as_str()), ("public", "dbv_parent"));
        assert!(r.parents.is_empty());
        let kid = r.children.iter().find(|k| k.table == "dbv_child").unwrap();
        assert_eq!((kid.cols.clone(), kid.other_cols.clone()), (vec!["pid".to_string()], vec!["parent_id".to_string()]));
        assert_eq!(r.result_columns, vec![Some("pid".to_string()), Some("label".to_string())]);
        let r = relations_of(&state, "t", "postgres", "SELECT a.parent_id AS p, a.id + 1 FROM dbv_child a JOIN dbv_child b ON a.id = b.id").await.unwrap();
        let up = &r.parents[0];
        assert_eq!((up.table.as_str(), up.cols.clone(), up.other_cols.clone()), ("dbv_parent", vec!["parent_id".to_string()], vec!["pid".to_string()]));
        assert_eq!(r.result_columns, vec![Some("parent_id".to_string()), None], "aliases map back; computed is null");
        assert_eq!(r.result_names, ["p", "?column?"]);
        assert!(relations_of(&state, "t", "postgres", "SELECT * FROM dbv_child c JOIN dbv_parent p ON p.pid = c.parent_id").await.is_err());
        assert_eq!(relations_of(&state, "t", "postgres", "SELECT 1").await.unwrap_err(), "No tables referenced.");
        // ON DELETE actions; a partitioned child's FK appears once (not per partition); other schemas.
        simple_query(
            &c,
            "DROP TABLE IF EXISTS dbv_grand, dbv_part; \
             CREATE TABLE dbv_grand (id int, p int REFERENCES dbv_parent (pid) ON DELETE CASCADE); \
             CREATE TABLE dbv_part (id int, p int REFERENCES dbv_parent (pid)) PARTITION BY RANGE (id); \
             CREATE TABLE dbv_part_1 PARTITION OF dbv_part FOR VALUES FROM (0) TO (10); \
             CREATE TABLE dbv_part_2 PARTITION OF dbv_part FOR VALUES FROM (10) TO (20); \
             CREATE SCHEMA IF NOT EXISTS dbv_s; DROP TABLE IF EXISTS dbv_s.kid; \
             CREATE TABLE dbv_s.kid (id int, p int REFERENCES dbv_parent (pid))",
        )
        .await
        .unwrap();
        let r = relations_of(&state, "t", "postgres", "SELECT * FROM dbv_parent").await.unwrap();
        let names: Vec<_> = r.children.iter().map(|k| format!("{}.{}", k.schema, k.table)).collect();
        assert_eq!(names, ["dbv_s.kid", "public.dbv_child", "public.dbv_grand", "public.dbv_part"]);
        assert_eq!(r.children[2].on_delete.as_deref(), Some("cascade"));
        assert_eq!(r.children[1].on_delete, None);
        assert!(info.starts_with("public.dbv_parent"), "{info}");
        assert_eq!(tables_info_text(&state, "t", "postgres", "SELECT 1").await.unwrap(), "No tables referenced.");
        assert!(tables_info_text(&state, "t", "postgres", "SELECT 1; SELECT 2").await.is_err());

        // Row-SQL metadata: columns with flags, primary key first, plain unique indexes only.
        simple_query(
            &c,
            "DROP TABLE IF EXISTS dbv_meta CASCADE; \
             CREATE TABLE dbv_meta (id serial PRIMARY KEY, \"we ird\" text NOT NULL, a int, b int, \
               up text GENERATED ALWAYS AS (upper(\"we ird\")) STORED, ok boolean NOT NULL, \
               UNIQUE (a, b)); \
             CREATE UNIQUE INDEX dbv_meta_partial ON dbv_meta (a) WHERE a > 0",
        )
        .await
        .unwrap();
        let m = table_meta_of(&state, "t", "postgres", "public", "dbv_meta").await.unwrap();
        assert_eq!(m.keys, vec![vec!["id".to_string()], vec!["a".to_string(), "b".to_string()]]);
        let names: Vec<_> = m.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "we ird", "a", "b", "up", "ok"]);
        assert!(m.columns[0].has_default && m.columns[0].not_null && m.columns[0].category == "N");
        assert!(m.columns[4].generated && !m.columns[2].not_null);
        assert_eq!((m.columns[5].category.as_str(), m.columns[5].typname.as_str()), ("B", "bool"));
        assert_eq!((m.columns[0].display_type.as_str(), m.columns[5].display_type.as_str()), ("integer", "boolean"));

        // Edit context: hand-written single-table queries are fine; aliases map back to columns.
        let ctx = edit_context_of(&state, "t", "postgres", "SELECT * FROM dbv_meta WHERE a > 0 ORDER BY id DESC LIMIT 5").await.unwrap();
        assert_eq!((ctx.schema.as_str(), ctx.table.as_str()), ("public", "dbv_meta"));
        assert_eq!(ctx.result_columns.len(), 6);
        assert_eq!(ctx.meta.keys[0], vec!["id".to_string()]);
        let ctx = edit_context_of(&state, "t", "postgres", "SELECT \"we ird\" AS w, id, a + 1 AS a1 FROM dbv_meta m WHERE m.ok").await.unwrap();
        assert_eq!(ctx.result_columns, vec![Some("we ird".to_string()), Some("id".to_string()), None]);
        // Not allowed: joins, self-joins, subqueries on other tables, no table, several statements.
        for bad in [
            "SELECT m.* FROM dbv_meta m JOIN dbv_parent p ON p.pid = m.a",
            "SELECT x.* FROM dbv_meta x JOIN dbv_meta y ON x.id = y.a",
            "SELECT * FROM dbv_meta WHERE a IN (SELECT pid FROM dbv_parent)",
            "SELECT 1",
            "SELECT 1; SELECT 2",
        ] {
            assert!(edit_context_of(&state, "t", "postgres", bad).await.is_err(), "{bad}");
        }
        // A view reads its base table, but its columns don't come from that table directly; same for
        // aggregates. Those aren't row views, so no shortcuts at all.
        simple_query(&c, "CREATE OR REPLACE VIEW dbv_meta_v AS SELECT * FROM dbv_meta").await.unwrap();
        assert!(edit_context_of(&state, "t", "postgres", "SELECT * FROM dbv_meta_v").await.is_err());
        assert!(edit_context_of(&state, "t", "postgres", "SELECT count(*) FROM dbv_meta").await.is_err());

        // Picking another database opens a separate client connected to it.
        simple_query(&c, "DROP DATABASE IF EXISTS dbv_other").await.unwrap();
        simple_query(&c, "CREATE DATABASE dbv_other").await.unwrap();
        let other = client(&state, "t", "dbv_other").await.unwrap();
        assert!(!Arc::ptr_eq(&c, &other));
        let sets = simple_query(&other, "SELECT current_database()").await.unwrap();
        assert_eq!(sets[0].rows, vec![vec![Some("dbv_other".into())]]);

        // Reset closes every connection (in-flight queries fail rather than hang); the next use reconnects.
        let slow = tokio::spawn({
            let c = c.clone();
            async move { simple_query(&c, "SELECT pg_sleep(30)").await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        reset(&state).await;
        assert!(tokio::time::timeout(std::time::Duration::from_secs(5), slow).await.unwrap().unwrap().is_err());
        let fresh = client(&state, "t", "postgres").await.unwrap();
        assert!(!Arc::ptr_eq(&c, &fresh));
        assert_eq!(simple_query(&fresh, "SELECT 1").await.unwrap()[0].rows, vec![vec![Some("1".into())]]);

        // password_command: output is used and cached; a stale (rotated) cached password is refetched.
        let marker = std::env::temp_dir().join("db-viewer-test-pwcmd-runs");
        let _ = std::fs::remove_file(&marker);
        let cmd = format!("echo run >> {:?}; echo test", marker);
        std::fs::write(
            &path,
            format!(
                "[[connection]]\nname = \"pc\"\nport = {port}\nuser = \"postgres\"\nsslmode = \"disable\"\npassword_command = {cmd:?}\n\
                 [[connection]]\nname = \"both\"\nport = {port}\nuser = \"postgres\"\npassword = \"test\"\npassword_command = \"echo test\"\n"
            ),
        )
        .unwrap();
        let runs = || std::fs::read_to_string(&marker).map(|s| s.lines().count()).unwrap_or(0);
        client(&state, "pc", "postgres").await.unwrap();
        client(&state, "pc", "dbv_other").await.unwrap();
        assert_eq!(runs(), 1, "cached across databases");
        reset(&state).await;
        state.passwords.lock().await.insert(cmd.clone(), "rotated-away".into());
        client(&state, "pc", "postgres").await.unwrap();
        assert_eq!(runs(), 2, "refetched once after the cached password was rejected");
        assert_eq!(state.passwords.lock().await[&cmd], "test");
        // Concurrent first connects share one command run and end up with one client.
        reset(&state).await;
        state.passwords.lock().await.clear();
        let (a, b) = tokio::join!(client(&state, "pc", "postgres"), client(&state, "pc", "postgres"));
        assert!(Arc::ptr_eq(&a.unwrap(), &b.unwrap()));
        assert_eq!(runs(), 3);
        let err = client(&state, "both", "postgres").await.err().unwrap();
        assert!(err.contains("not both"), "{err}");

        // tunnel_command + hostaddr + confirm: a TCP forwarder stands in for an SSH/SSM tunnel.
        let fwd = std::env::temp_dir().join("db-viewer-test-forwarder.py");
        std::fs::write(
            &fwd,
            "import socket, sys, threading\n\
             lp, tp = int(sys.argv[1]), int(sys.argv[2])\n\
             s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
             s.bind(('127.0.0.1', lp)); s.listen(); print('listening', flush=True)\n\
             def pipe(a, b):\n\
             \x20   try:\n\
             \x20       while True:\n\
             \x20           d = a.recv(65536)\n\
             \x20           if not d: break\n\
             \x20           b.sendall(d)\n\
             \x20   except OSError: pass\n\
             \x20   for x in (a, b):\n\
             \x20       try: x.shutdown(socket.SHUT_RDWR)\n\
             \x20       except OSError: pass\n\
             while True:\n\
             \x20   c, _ = s.accept(); u = socket.create_connection(('127.0.0.1', tp))\n\
             \x20   for a, b in ((c, u), (u, c)): threading.Thread(target=pipe, args=(a, b), daemon=True).start()\n",
        )
        .unwrap();
        let tport = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let tunnel = format!("exec python3 {:?} {tport} {port}", fwd);
        let addr: std::net::SocketAddr = format!("127.0.0.1:{tport}").parse().unwrap();
        std::fs::write(
            &path,
            format!(
                "[[connection]]\nname = \"tun\"\nhost = \"db.internal\"\nhostaddr = \"127.0.0.1\"\nport = {tport}\nuser = \"postgres\"\n\
                 password = \"test\"\nsslmode = \"disable\"\napplication_name = \"custom-app\"\ntunnel_command = {tunnel:?}\nconfirm = \"Sure?\"\n\
                 [[connection]]\nname = \"dies\"\nhostaddr = \"127.0.0.1\"\nport = {tport}\nuser = \"postgres\"\ntunnel_command = \"echo boom; exit 1\"\n"
            ),
        )
        .unwrap();
        assert_eq!(list_connections().unwrap()[0].confirm.as_deref(), Some("Sure?"));
        assert_eq!(client(&state, "tun", "postgres").await.err().unwrap(), NEEDS_CONFIRM);
        assert!(!port_open(addr).await, "nothing starts before Connect");
        state.confirmed.lock().unwrap().insert("tun".into());
        let t = client(&state, "tun", "postgres").await.unwrap();
        // host is only a name (not resolved) when hostaddr is set.
        let sets = simple_query(&t, "SELECT current_setting('application_name')").await.unwrap();
        assert_eq!(sets[0].rows, vec![vec![Some("custom-app".into())]]);
        client(&state, "tun", "dbv_other").await.unwrap();
        assert_eq!(state.tunnels.lock().await.len(), 1, "one tunnel per connection");
        // The tunnel dies: the next connect asks for Connect again, with the tunnel's output.
        let pid = state.tunnels.lock().await["tun"].child.id().unwrap();
        std::process::Command::new("/bin/kill").arg("-9").arg(pid.to_string()).status().unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(t.is_closed());
        let err = client(&state, "tun", "postgres").await.err().unwrap();
        assert!(err.starts_with(NEEDS_CONFIRM) && err.contains("tunnel closed") && err.contains("listening"), "{err}");
        assert!(!state.confirmed.lock().unwrap().contains("tun"));
        state.confirmed.lock().unwrap().insert("tun".into());
        client(&state, "tun", "postgres").await.unwrap();
        // Reconnect stops the tunnel (whole process group) and forgets the confirmation.
        reset(&state).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!port_open(addr).await && state.confirmed.lock().unwrap().is_empty());
        // Port already taken, and a tunnel command that exits early.
        let _taken = std::net::TcpListener::bind(addr).unwrap();
        state.confirmed.lock().unwrap().insert("tun".into());
        let err = client(&state, "tun", "postgres").await.err().unwrap();
        assert!(err.contains("already listening"), "{err}");
        drop(_taken);
        let err = client(&state, "dies", "postgres").await.err().unwrap();
        assert!(err.contains("exited") && err.contains("boom"), "{err}");
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut context = tauri::generate_context!();
    // Dev builds get their own app identifier, so `tauri dev` and an installed release build
    // aren't the same app to the single-instance check (or anything else keyed on it).
    if cfg!(debug_assertions) {
        context.config_mut().identifier.push_str(".dev");
    }
    tauri::Builder::default()
        // Must be the first plugin: a second launch exits and the running instance comes forward.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_clipboard_manager::init())
        .manage(AppState::default())
        .setup(|app| {
            let _ = app.state::<AppState>().app.set(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![list_connections, list_databases, list_tables, describe_columns, tables_info, table_relations, edit_context, run_query, reset_connections, confirm_connection])
        .build(context)
        .expect("error while running tauri application")
        .run(|app, event| {
            // Tunnels run in their own process groups, so they'd outlive the app otherwise.
            if let tauri::RunEvent::Exit = event {
                tauri::async_runtime::block_on(reset(&app.state::<AppState>()));
            }
        });
}
