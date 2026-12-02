//! End-to-end tests of the `crosswire` binary.
#![allow(missing_docs)]

use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use base64::Engine as _;
use crosswire_ca::{Ca, IssuerLimits, LeafIssuer};
use crosswire_model::MarkerKind;
use crosswire_store::{ExchangeFilter, Project, Store, StoreConfig};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls_pki_types::{CertificateDer, ServerName};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const BIN: &str = env!("CARGO_BIN_EXE_crosswire");

fn run(args: &[&str]) -> Output {
    Command::new(BIN).args(args).output().unwrap()
}

fn ok(args: &[&str]) -> Vec<u8> {
    let out = run(args);
    assert!(
        out.status.success(),
        "crosswire {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn pem_to_der(pem: &[u8]) -> Vec<u8> {
    let (_, pem) = x509_parser::pem::parse_x509_pem(pem).unwrap();
    assert_eq!(pem.label, "CERTIFICATE");
    pem.contents
}

#[test]
fn ca_export_der_matches_pem_and_spki() {
    let tmp = tempfile::tempdir().unwrap();
    let ca_dir = tmp.path().join("ca");
    let ca_dir = ca_dir.to_str().unwrap();
    let der_path = tmp.path().join("ca.der");
    let pem_path = tmp.path().join("ca.pem");

    ok(&[
        "ca",
        "export",
        "--format",
        "der",
        "--out",
        der_path.to_str().unwrap(),
        "--ca-dir",
        ca_dir,
    ]);
    ok(&[
        "ca",
        "export",
        "--format",
        "pem",
        "--out",
        pem_path.to_str().unwrap(),
        "--ca-dir",
        ca_dir,
    ]);
    let der = std::fs::read(&der_path).unwrap();
    let pem = std::fs::read(&pem_path).unwrap();
    assert_eq!(pem_to_der(&pem), der, "PEM and DER exports differ");

    // PEM to stdout is the same certificate.
    assert_eq!(
        pem_to_der(&ok(&[
            "ca", "export", "--format", "pem", "--ca-dir", ca_dir
        ])),
        der
    );

    let (_, cert) = x509_parser::parse_x509_certificate(&der).unwrap();
    let want = base64::engine::general_purpose::STANDARD
        .encode(Sha256::digest(cert.tbs_certificate.subject_pki.raw));
    let spki = String::from_utf8(ok(&["ca", "spki", "--ca-dir", ca_dir])).unwrap();
    assert_eq!(spki.trim(), want);
}

#[test]
fn serve_refuses_non_loopback_without_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run(&[
        "serve",
        "--project",
        tmp.path().join("proj").to_str().unwrap(),
        "--ca-dir",
        tmp.path().join("ca").to_str().unwrap(),
        "--proxy-bind",
        "0.0.0.0:0",
    ]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--allow-non-loopback"), "stderr: {stderr}");
    // Config errors are caught before anything is created.
    assert!(!tmp.path().join("proj").exists());
}

#[test]
fn serve_refuses_a_ca_dir_inside_the_project() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("proj")).unwrap();
    let proj = tmp.path().join("proj");
    // Spelled differently, and not yet existing: still inside the project.
    let sneaky = tmp.path().join("other").join("..").join("proj").join("ca");
    for ca in [proj.clone(), proj.join("keys").join("ca"), sneaky] {
        let out = run(&[
            "serve",
            "--project",
            proj.to_str().unwrap(),
            "--ca-dir",
            ca.to_str().unwrap(),
            "--proxy-bind",
            "127.0.0.1:0",
        ]);
        assert_eq!(out.status.code(), Some(2), "{ca:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("--ca-dir"), "stderr: {stderr}");
    }
    // Refused before anything was created.
    assert_eq!(std::fs::read_dir(&proj).unwrap().count(), 0);
}

/// Always serves a leaf for 127.0.0.1 (an IP SAN; no SNI is sent for IPs).
#[derive(Debug)]
struct LoopbackLeaf(Arc<CertifiedKey>);

impl ResolvesServerCert for LoopbackLeaf {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(&self.0))
    }
}

/// A one-shot-per-connection TLS server answering `200 ok`.
async fn spawn_tls_upstream() -> SocketAddr {
    let ca = Arc::new(Ca::generate("cli-upstream").unwrap());
    let issuer = LeafIssuer::new(ca, IssuerLimits::default());
    let leaf = issuer
        .issue(&ServerName::IpAddress(
            IpAddr::V4(Ipv4Addr::LOCALHOST).into(),
        ))
        .unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(LoopbackLeaf(leaf)));
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = tls
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });
    addr
}

/// Kills the child if the test fails before it exits.
struct Reap(Child);

impl Drop for Reap {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Reopens the project and asserts the last run closed it cleanly (a run that
/// died before `Store::close` leaves a gap marker on the next open).
fn assert_closed_cleanly(project: &Path) -> Store {
    let store = Store::open(Project::open(project).unwrap(), StoreConfig::default()).unwrap();
    let markers = store.markers(None, 100).unwrap().items;
    assert!(
        markers.iter().all(|m| m.kind() != MarkerKind::Gap),
        "unclean shutdown left a gap marker: {markers:?}"
    );
    store
}

/// Reads the child's stdout until the listening line, within 30 s.
fn wait_listening(child: &mut Child) -> SocketAddr {
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { return };
            let _ = tx.send(line);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = rx.recv_timeout(left).expect("no listening line in time");
        if let Some(addr) = line.strip_prefix("proxy listening on ") {
            let addr: SocketAddr = addr.trim().parse().unwrap();
            let next = rx.recv_timeout(left).expect("no ca page line");
            assert_eq!(
                next,
                format!("ca page at http://crosswire/ (via the proxy) or http://{addr}/")
            );
            return addr;
        }
    }
}

async fn fetch_via_proxy(proxy: SocketAddr, upstream: SocketAddr, ca_der: Vec<u8>) -> Vec<u8> {
    let mut tcp = TcpStream::connect(proxy).await.unwrap();
    let authority = format!("127.0.0.1:{}", upstream.port());
    tcp.write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(tcp.read(&mut byte).await.unwrap(), 1, "proxy closed");
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head);
    assert!(head.starts_with("HTTP/1.1 200"), "CONNECT answer: {head}");

    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(ca_der)).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(cfg));
    let name = ServerName::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST).into());
    let mut tls = connector.connect(name, tcp).await.unwrap();
    tls.write_all(
        format!("GET / HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await
    .unwrap();
    let mut resp = Vec::new();
    let _ = tls.read_to_end(&mut resp).await;
    resp
}

fn wait_exit(child: &mut Child, within: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + within;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "crosswire did not exit in time");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn audit_actions(project: &Path) -> String {
    std::fs::read_to_string(project.join("audit.jsonl")).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_records_a_tls_fetch_and_closes_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");
    let upstream = spawn_tls_upstream().await;

    let child = Command::new(BIN)
        .args([
            "serve",
            "--proxy-bind",
            "127.0.0.1:0",
            "--api-bind",
            "127.0.0.1:0",
            "--project",
            project.to_str().unwrap(),
            "--ca-dir",
            ca_dir.to_str().unwrap(),
            "--allow",
            &format!("127.0.0.1:{}", upstream.port()),
            "--accept-invalid-cert",
            "127.0.0.1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut child = Reap(child);
    let proxy = tokio::task::block_in_place(|| wait_listening(&mut child.0));

    // The CA the running server uses, exported from the same directory.
    let pem = ok(&[
        "ca",
        "export",
        "--format",
        "pem",
        "--ca-dir",
        ca_dir.to_str().unwrap(),
    ]);
    let resp = fetch_via_proxy(proxy, upstream, pem_to_der(&pem)).await;
    let resp = String::from_utf8_lossy(&resp);
    assert!(resp.starts_with("HTTP/1.1 200"), "response: {resp}");
    assert!(resp.ends_with("ok"), "response: {resp}");

    let pid = child.0.id().to_string();
    let kill = Command::new("kill").args(["-INT", &pid]).status().unwrap();
    assert!(kill.success());
    let status = tokio::task::block_in_place(|| wait_exit(&mut child.0, Duration::from_secs(10)));
    assert_eq!(status.code(), Some(0), "exit status {status:?}");

    let store = assert_closed_cleanly(&project);
    let filter = ExchangeFilter {
        host: Some(format!("127.0.0.1:{}", upstream.port())),
        ..ExchangeFilter::default()
    };
    let rows = store.list(&filter, None, 10).unwrap().items;
    assert_eq!(rows.len(), 1, "rows: {rows:?}");
    assert_eq!(rows[0].status, Some(200));
    store.close().unwrap();

    let audit = audit_actions(&project);
    for action in [
        "\"ca.generate\"",
        "\"allow.add\"",
        "\"cert.override.config\"",
        "\"listener.bind\"",
        "\"listener.stop\"",
    ] {
        assert!(audit.contains(action), "audit lacks {action}: {audit}");
    }
}

/// The startup lines `serve` prints, parsed.
struct Startup {
    #[allow(dead_code)]
    proxy: SocketAddr,
    api: SocketAddr,
    bootstrap_line: String,
    /// Every stdout line seen up to and including the bootstrap line.
    lines: Vec<String>,
}

/// Reads `serve`'s stdout until it has the proxy address, the API address and
/// the bootstrap line, within 30 s, keeping every line seen.
fn wait_serve_startup(child: &mut Child) -> Startup {
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { return };
            let _ = tx.send(line);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let (mut proxy, mut api, mut bootstrap) = (None, None, None);
    let mut lines = Vec::new();
    while proxy.is_none() || api.is_none() || bootstrap.is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = rx.recv_timeout(left).expect("a serve startup line in time");
        if let Some(a) = line.strip_prefix("proxy listening on ") {
            proxy = Some(a.trim().parse().unwrap());
        } else if let Some(a) = line.strip_prefix("api listening on ") {
            api = Some(a.trim().parse().unwrap());
        } else if line.starts_with("open http://localhost")
            || line.starts_with("bootstrap url written to")
        {
            bootstrap = Some(line.clone());
        }
        lines.push(line);
    }
    Startup {
        proxy: proxy.unwrap(),
        api: api.unwrap(),
        bootstrap_line: bootstrap.unwrap(),
        lines,
    }
}

/// The bootstrap token out of the printed `open ...#bootstrap=<token> ...` line.
fn token_from_bootstrap_line(line: &str) -> String {
    let after = line
        .split("#bootstrap=")
        .nth(1)
        .expect("a #bootstrap fragment");
    after
        .split_whitespace()
        .next()
        .expect("a token")
        .to_string()
}

/// A minimal raw HTTP/1 client (no reqwest): one request, whole response.
async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req.push_str(&format!("Host: localhost:{}\r\n", addr.port()));
    }
    req.push_str("Connection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");

    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    if let Some(b) = body {
        stream.write_all(b).await.unwrap();
    }
    stream.flush().await.unwrap();

    let mut raw = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        match tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => raw.extend_from_slice(&tmp[..n]),
        }
    }
    parse_resp(&raw)
}

fn parse_resp(raw: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a header terminator");
    let head = String::from_utf8_lossy(&raw[..split]);
    let body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    (status, headers, body)
}

/// Sends SIGINT and asserts a clean (0) exit within 10 s.
fn sigint_and_wait(child: &mut Child) {
    let pid = child.id().to_string();
    assert!(Command::new("kill")
        .args(["-INT", &pid])
        .status()
        .unwrap()
        .success());
    let status = wait_exit(child, Duration::from_secs(10));
    assert_eq!(status.code(), Some(0), "clean exit, got {status:?}");
}

/// The value after a `key:` line in command output (e.g. `secret:`).
fn field(out: &str, key: &str) -> String {
    out.lines()
        .find_map(|l| l.trim().strip_prefix(key))
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|| panic!("no {key} line in:\n{out}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_prints_api_line_and_bootstrap_once_and_session_works() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");
    let child = Command::new(BIN)
        .args([
            "serve",
            "--project",
            project.to_str().unwrap(),
            "--ca-dir",
            ca_dir.to_str().unwrap(),
            "--proxy-bind",
            "127.0.0.1:0",
            "--api-bind",
            "127.0.0.1:0",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut child = Reap(child);
    let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));

    // All four startup lines are present, in order.
    assert!(
        startup.lines[0].starts_with("proxy listening on "),
        "lines: {:?}",
        startup.lines
    );
    assert!(
        startup.lines.iter().any(|l| l.starts_with("ca page at ")),
        "lines: {:?}",
        startup.lines
    );
    assert!(
        startup
            .lines
            .iter()
            .any(|l| l.starts_with("api listening on ")),
        "lines: {:?}",
        startup.lines
    );
    assert!(
        startup
            .lines
            .iter()
            .any(|l| l.starts_with("open http://localhost")),
        "lines: {:?}",
        startup.lines
    );
    // The bootstrap token appears on stdout EXACTLY once.
    let occurrences: usize = startup
        .lines
        .iter()
        .map(|l| l.matches("#bootstrap=").count())
        .sum();
    assert_eq!(
        occurrences, 1,
        "token must appear once: {:?}",
        startup.lines
    );

    let token = token_from_bootstrap_line(&startup.bootstrap_line);
    let api = startup.api;

    let body = format!("{{\"bootstrap\":\"{token}\"}}");
    let (st, hdrs, _) = http(
        api,
        "POST",
        "/api/v1/session",
        &[("Content-Type", "application/json")],
        Some(body.as_bytes()),
    )
    .await;
    assert_eq!(st, 200, "the bootstrap token should create a session");
    let cookie = hdrs
        .iter()
        .find(|(k, _)| k == "set-cookie")
        .map(|(_, v)| v.split(';').next().unwrap().to_string())
        .expect("a Set-Cookie header");
    assert!(cookie.starts_with("cw_sid_"), "cookie: {cookie}");

    let (st2, _, _) = http(
        api,
        "POST",
        "/api/v1/session",
        &[("Content-Type", "application/json")],
        Some(body.as_bytes()),
    )
    .await;
    assert_eq!(st2, 401, "the bootstrap token is single-use");

    let (st3, _, _) = http(
        api,
        "GET",
        "/api/v1/counts",
        &[
            ("Cookie", cookie.as_str()),
            ("Sec-Fetch-Site", "same-origin"),
        ],
        None,
    )
    .await;
    assert_eq!(st3, 200, "the session cookie authenticates");

    sigint_and_wait(&mut child.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn bootstrap_file_is_0600_and_not_printed() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");
    let bfile = tmp.path().join("boot.url");
    let child = Command::new(BIN)
        .args([
            "serve",
            "--project",
            project.to_str().unwrap(),
            "--ca-dir",
            ca_dir.to_str().unwrap(),
            "--proxy-bind",
            "127.0.0.1:0",
            "--api-bind",
            "127.0.0.1:0",
            "--bootstrap-file",
            bfile.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut child = Reap(child);
    let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));

    assert!(
        !startup.bootstrap_line.contains("#bootstrap="),
        "the token leaked to stdout: {}",
        startup.bootstrap_line
    );
    assert!(
        startup.bootstrap_line.contains("written to"),
        "line: {}",
        startup.bootstrap_line
    );

    let meta = std::fs::metadata(&bfile).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600, "0600 file");
    let content = std::fs::read_to_string(&bfile).unwrap();
    assert!(
        content.contains("#bootstrap="),
        "the file should hold the bootstrap url: {content}"
    );

    sigint_and_wait(&mut child.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn token_create_list_revoke_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");
    let p = project.to_str().unwrap();

    let s1 = String::from_utf8(ok(&[
        "token",
        "create",
        "--project",
        p,
        "--name",
        "alpha",
        "--scopes",
        "read,send",
    ]))
    .unwrap();
    let secret1 = field(&s1, "secret:");
    let id1 = field(&s1, "id:");
    assert!(secret1.starts_with("cwt_"), "secret: {secret1}");

    let s2 = String::from_utf8(ok(&[
        "token",
        "create",
        "--project",
        p,
        "--name",
        "beta",
        "--scopes",
        "read",
    ]))
    .unwrap();
    let secret2 = field(&s2, "secret:");
    let id2 = field(&s2, "id:");

    let list = String::from_utf8(ok(&["token", "list", "--project", p])).unwrap();
    assert!(list.contains(&id1) && list.contains(&id2), "list: {list}");
    assert!(
        list.contains("alpha") && list.contains("beta"),
        "list: {list}"
    );
    assert!(
        !list.contains("cwt_"),
        "the listing leaked a secret: {list}"
    );

    ok(&["token", "revoke", "--project", p, &id2]);

    let rot = String::from_utf8(ok(&["token", "rotate", "--project", p, &id1])).unwrap();
    let secret3 = field(&rot, "secret:");
    assert!(secret3.starts_with("cwt_"), "rotate secret: {secret3}");
    assert!(
        rot.contains(&format!("invalidated: {id1}")),
        "rotate output: {rot}"
    );

    let child = Command::new(BIN)
        .args([
            "serve",
            "--project",
            p,
            "--ca-dir",
            ca_dir.to_str().unwrap(),
            "--proxy-bind",
            "127.0.0.1:0",
            "--api-bind",
            "127.0.0.1:0",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut child = Reap(child);
    let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
    let api = startup.api;

    let (b1, b2, b3) = (
        format!("Bearer {secret1}"),
        format!("Bearer {secret2}"),
        format!("Bearer {secret3}"),
    );
    let (c1, _, _) = http(
        api,
        "GET",
        "/api/v1/counts",
        &[("Authorization", b1.as_str())],
        None,
    )
    .await;
    assert_eq!(c1, 401, "the rotated-out secret is rejected");
    let (c2, _, _) = http(
        api,
        "GET",
        "/api/v1/counts",
        &[("Authorization", b2.as_str())],
        None,
    )
    .await;
    assert_eq!(c2, 401, "the revoked secret is rejected");
    let (c3, _, _) = http(
        api,
        "GET",
        "/api/v1/counts",
        &[("Authorization", b3.as_str())],
        None,
    )
    .await;
    assert_eq!(c3, 200, "the rotated-in secret works");

    sigint_and_wait(&mut child.0);
}

/// Spawns `serve` on a project with ephemeral proxy and API ports.
fn spawn_serve(project: &str, ca_dir: &str) -> Child {
    Command::new(BIN)
        .args([
            "serve",
            "--project",
            project,
            "--ca-dir",
            ca_dir,
            "--proxy-bind",
            "127.0.0.1:0",
            "--api-bind",
            "127.0.0.1:0",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap()
}

/// Exchanges a bootstrap token for a session cookie.
async fn api_session(api: SocketAddr, token: &str) -> String {
    let body = format!("{{\"bootstrap\":\"{token}\"}}");
    let (st, hdrs, _) = http(
        api,
        "POST",
        "/api/v1/session",
        &[("Content-Type", "application/json")],
        Some(body.as_bytes()),
    )
    .await;
    assert_eq!(st, 200, "the bootstrap token should create a session");
    hdrs.iter()
        .find(|(k, _)| k == "set-cookie")
        .map(|(_, v)| v.split(';').next().unwrap().to_string())
        .expect("a Set-Cookie header")
}

#[tokio::test(flavor = "multi_thread")]
async fn non_loopback_api_bind_warns_and_still_binds() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");
    let child = Command::new(BIN)
        .args([
            "serve",
            "--project",
            project.to_str().unwrap(),
            "--ca-dir",
            ca_dir.to_str().unwrap(),
            "--proxy-bind",
            "127.0.0.1:0",
            "--api-bind",
            "0.0.0.0:0",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = Reap(child);

    let stderr = child.0.stderr.take().unwrap();
    let errlines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let el = Arc::clone(&errlines);
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { return };
            el.lock().unwrap().push(line);
        }
    });

    let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
    // The API still bound, on a non-loopback (0.0.0.0) address.
    assert!(
        startup.api.ip().is_unspecified() || !startup.api.ip().is_loopback(),
        "api addr: {}",
        startup.api
    );

    // The warning is written to stderr before the bind, so it is already there.
    let deadline = Instant::now() + Duration::from_secs(5);
    let warned = loop {
        if errlines
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("warning: the API should stay on loopback"))
        {
            break true;
        }
        if Instant::now() > deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        warned,
        "expected the loopback warning on stderr; saw: {:?}",
        errlines.lock().unwrap()
    );

    sigint_and_wait(&mut child.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn scope_and_strict_persist_across_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");
    let p = project.to_str().unwrap();
    let cad = ca_dir.to_str().unwrap();

    // First run: set the scope and strict mode through the API, then stop.
    {
        let mut child = Reap(spawn_serve(p, cad));
        let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
        let api = startup.api;
        let cookie = api_session(api, &token_from_bootstrap_line(&startup.bootstrap_line)).await;
        let admin = [
            ("Cookie", cookie.as_str()),
            ("Sec-Fetch-Site", "same-origin"),
            ("Content-Type", "application/json"),
        ];
        let scope =
            br#"{"include":[{"host":{"type":"exact","value":"persist.test"}}],"exclude":[]}"#;
        let (s, _, b) = http(api, "PUT", "/api/v1/scope", &admin, Some(scope)).await;
        assert_eq!(s, 200, "put scope: {}", String::from_utf8_lossy(&b));
        let (s2, _, _) = http(
            api,
            "PUT",
            "/api/v1/settings/enforce_scope_strictly",
            &admin,
            Some(br#"{"enabled":true}"#),
        )
        .await;
        assert_eq!(s2, 200, "put strict");
        sigint_and_wait(&mut child.0);
    }

    // Second run over the same project: both survived.
    {
        let mut child = Reap(spawn_serve(p, cad));
        let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
        let api = startup.api;
        let cookie = api_session(api, &token_from_bootstrap_line(&startup.bootstrap_line)).await;
        let read = [
            ("Cookie", cookie.as_str()),
            ("Sec-Fetch-Site", "same-origin"),
        ];

        let (gs, _, gb) = http(api, "GET", "/api/v1/scope", &read, None).await;
        assert_eq!(gs, 200);
        let v: serde_json::Value = serde_json::from_slice(&gb).unwrap();
        assert_eq!(
            v["include"][0]["host"]["value"],
            "persist.test",
            "scope did not survive the restart: {}",
            String::from_utf8_lossy(&gb)
        );

        // Strict mode survived: an out-of-scope send is refused 403 even with
        // allow_out_of_scope, because strict overrides it.
        let raw = base64::engine::general_purpose::STANDARD
            .encode("GET / HTTP/1.1\r\nHost: blocked.test\r\n\r\n");
        let send_body = format!(
            "{{\"host\":\"blocked.test\",\"port\":443,\"tls\":true,\"raw\":\"{raw}\",\"allow_out_of_scope\":true}}"
        );
        let send_hdr = [
            ("Cookie", cookie.as_str()),
            ("Sec-Fetch-Site", "same-origin"),
            ("Content-Type", "application/json"),
        ];
        let (ss, _, sb) = http(
            api,
            "POST",
            "/api/v1/repeater/send",
            &send_hdr,
            Some(send_body.as_bytes()),
        )
        .await;
        assert_eq!(
            ss,
            403,
            "strict mode did not survive the restart (expected 403): {}",
            String::from_utf8_lossy(&sb)
        );
        sigint_and_wait(&mut child.0);
    }
}

/// Spawns `crosswire <args>` with ephemeral proxy and API ports, the given
/// environment, and stdout and stderr piped.
fn spawn_piped(args: &[&str], env: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .args(["--proxy-bind", "127.0.0.1:0", "--api-bind", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Never reach a real browser from a test, whatever the code path.
    cmd.env("CROSSWIRE_OPENER", "/nonexistent/opener")
        .env("BROWSER", "/nonexistent/browser");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.spawn().unwrap()
}

/// Streams the child's stderr lines.
fn stderr_lines(child: &mut Child) -> mpsc::Receiver<String> {
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { return };
            let _ = tx.send(line);
        }
    });
    rx
}

/// Collects stderr lines until every needle has appeared in some line,
/// within 15 s; returns every line seen.
fn wait_stderr(rx: &mpsc::Receiver<String>, needles: &[&str]) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut seen = Vec::new();
    while !needles
        .iter()
        .all(|n| seen.iter().any(|l: &String| l.contains(n)))
    {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) => seen.push(line),
            Err(_) => panic!("stderr lacks one of {needles:?}; saw:\n{}", seen.join("\n")),
        }
    }
    seen
}

/// The API still answers `/health`; returns its body.
async fn assert_healthy(api: SocketAddr) -> serde_json::Value {
    let (st, _, body) = http(api, "GET", "/api/v1/health", &[], None).await;
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

/// Review Focus 4: `serve --open` on a machine with no browser keeps serving,
/// prints the URL, warns once, and exits 0 on Ctrl-C.
#[tokio::test(flavor = "multi_thread")]
async fn serve_open_without_a_browser_warns_and_keeps_serving() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");
    let mut child = Reap(spawn_piped(
        &[
            "serve",
            "--project",
            project.to_str().unwrap(),
            "--ca-dir",
            ca_dir.to_str().unwrap(),
            "--open",
        ],
        &[],
    ));
    let errs = stderr_lines(&mut child.0);
    let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
    assert!(
        startup.bootstrap_line.contains("#bootstrap="),
        "the URL is still printed: {}",
        startup.bootstrap_line
    );
    let seen = tokio::task::block_in_place(|| {
        wait_stderr(
            &errs,
            &["warning: could not open the UI with /nonexistent/opener"],
        )
    });
    let warning = seen
        .iter()
        .find(|l| l.contains("could not open the UI"))
        .unwrap();
    assert!(
        !warning.contains("#bootstrap="),
        "the token leaked: {warning}"
    );
    // `serve` names its project on /health.
    let health = assert_healthy(startup.api).await;
    assert_eq!(health["project"]["name"], "proj");
    assert_eq!(
        health["project"]["path"],
        project.canonicalize().unwrap().display().to_string()
    );
    sigint_and_wait(&mut child.0);
}

/// `crosswire app` with no Chromium-based browser: the app window falls back
/// to the default opener (which fails here), the wired browser is skipped,
/// and serving continues.
#[tokio::test(flavor = "multi_thread")]
async fn app_without_a_browser_warns_and_keeps_serving() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");
    let mut child = Reap(spawn_piped(
        &[
            "app",
            "--project",
            project.to_str().unwrap(),
            "--ca-dir",
            ca_dir.to_str().unwrap(),
            "--browser-path",
            "/nonexistent/chrome",
        ],
        &[],
    ));
    let errs = stderr_lines(&mut child.0);
    let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
    tokio::task::block_in_place(|| {
        wait_stderr(
            &errs,
            &[
                "no Chromium-based browser found for --open=app",
                "could not open the UI with /nonexistent/opener",
                &format!("point a browser at the proxy {}", startup.proxy),
            ],
        )
    });
    assert_healthy(startup.api).await;
    sigint_and_wait(&mut child.0);
}

/// `crosswire app` launches the app window (`--app=<bootstrap url>`, its own
/// profile) and the wired browser (the proxy, the browser profile), each
/// with the URL as one argv entry, and stops both on Ctrl-C.
#[tokio::test(flavor = "multi_thread")]
async fn app_launches_both_browsers_and_stops_them_with_serve() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");
    let log = tmp.path().join("argv.log");
    // A fake browser: one line per launch, `<pid>` then each argument on its
    // own `|`-prefixed field, then it idles as the same pid.
    let fake = tmp.path().join("fake-chrome");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\nline=\"$$\"\nfor a in \"$@\"; do line=\"$line|$a\"; done\necho \"$line\" >> '{}'\nexec sleep 60\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut child = Reap(spawn_piped(
        &[
            "app",
            "--project",
            project.to_str().unwrap(),
            "--ca-dir",
            ca_dir.to_str().unwrap(),
            "--browser-path",
            fake.to_str().unwrap(),
        ],
        &[],
    ));
    let _errs = stderr_lines(&mut child.0);
    let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
    let token = token_from_bootstrap_line(&startup.bootstrap_line);

    let deadline = Instant::now() + Duration::from_secs(15);
    let launches: Vec<Vec<String>> = loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let lines: Vec<Vec<String>> = text
            .lines()
            .map(|l| l.split('|').map(str::to_string).collect())
            .collect();
        if lines.len() >= 2 {
            break lines;
        }
        assert!(Instant::now() < deadline, "two launches expected: {text:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(launches.len(), 2, "{launches:?}");
    let app = launches
        .iter()
        .find(|l| l.iter().any(|a| a.starts_with("--app=")))
        .expect("an app-mode launch");
    let wired = launches
        .iter()
        .find(|l| l.iter().any(|a| a.starts_with("--proxy-server=")))
        .expect("a wired launch");
    let url = format!("http://localhost:{}/#bootstrap={token}", startup.api.port());
    assert_eq!(
        app[1..],
        [
            format!("--app={url}"),
            format!("--user-data-dir={}", project.join("app-profile").display()),
            "--no-first-run".to_string(),
            "--no-default-browser-check".to_string(),
        ]
    );
    assert!(
        wired.contains(&format!("--proxy-server={}", startup.proxy)),
        "{wired:?}"
    );
    assert!(
        wired.contains(&format!(
            "--user-data-dir={}",
            project.join("browser-profile").display()
        )),
        "{wired:?}"
    );
    assert!(
        !wired.iter().any(|a| a.contains("#bootstrap=")),
        "{wired:?}"
    );

    assert_healthy(startup.api).await;
    sigint_and_wait(&mut child.0);

    // Both fake browsers were stopped with serve.
    for launch in &launches {
        let alive = Command::new("kill")
            .args(["-0", &launch[0]])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(!alive, "browser pid {} still running", launch[0]);
    }
    drop(assert_closed_cleanly(&project));
}

/// A launched browser that ignores SIGTERM cannot cost the project its clean
/// close: the browsers are only asked to stop once the store has closed, so a
/// supervisor that SIGKILLs `crosswire app` during the stop grace (here, as
/// soon as the browsers see SIGTERM) still finds the project closed cleanly.
#[tokio::test(flavor = "multi_thread")]
async fn app_closes_the_store_before_stopping_a_stubborn_browser() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");
    let pids = tmp.path().join("pids.log");
    let terms = tmp.path().join("term.log");
    // A fake browser that records its pid, then logs and ignores SIGTERM.
    let fake = tmp.path().join("fake-chrome");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho \"$$\" >> '{}'\ntrap 'echo term >> {}' TERM\nwhile :; do sleep 0.1; done\n",
            pids.display(),
            terms.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut child = Reap(spawn_piped(
        &[
            "app",
            "--project",
            project.to_str().unwrap(),
            "--ca-dir",
            ca_dir.to_str().unwrap(),
            "--browser-path",
            fake.to_str().unwrap(),
        ],
        &[],
    ));
    let _errs = stderr_lines(&mut child.0);
    let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
    let read_lines = |p: &Path| -> Vec<String> {
        std::fs::read_to_string(p)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    while read_lines(&pids).len() < 2 {
        assert!(Instant::now() < deadline, "two launches expected");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_healthy(startup.api).await;

    let pid = child.0.id().to_string();
    assert!(Command::new("kill")
        .args(["-INT", &pid])
        .status()
        .unwrap()
        .success());
    // The browsers see SIGTERM only after the store has closed; the supervisor
    // kills `serve` right then, inside the stop grace.
    let deadline = Instant::now() + Duration::from_secs(10);
    while read_lines(&terms).is_empty() {
        assert!(Instant::now() < deadline, "the browsers never got SIGTERM");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    child.0.kill().unwrap();
    let _ = child.0.wait();
    for browser in read_lines(&pids) {
        let _ = Command::new("kill").args(["-9", &browser]).status();
    }
    drop(assert_closed_cleanly(&project));
}

/// `GET /api/v1/intercept` on a running `serve`, as JSON.
async fn intercept_status(api: SocketAddr, cookie: &str) -> serde_json::Value {
    let read = [("Cookie", cookie), ("Sec-Fetch-Site", "same-origin")];
    let (s, _, b) = http(api, "GET", "/api/v1/intercept", &read, None).await;
    assert_eq!(s, 200, "get intercept: {}", String::from_utf8_lossy(&b));
    serde_json::from_slice(&b).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn intercept_rules_survive_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");
    let p = project.to_str().unwrap();
    let cad = ca_dir.to_str().unwrap();

    // First run: replace the rules and turn intercept on, then stop.
    let set = {
        let mut child = Reap(spawn_serve(p, cad));
        let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
        let api = startup.api;
        let cookie = api_session(api, &token_from_bootstrap_line(&startup.bootstrap_line)).await;
        let admin = [
            ("Cookie", cookie.as_str()),
            ("Sec-Fetch-Site", "same-origin"),
            ("Content-Type", "application/json"),
        ];
        let rules = br#"{"skip_extensions":["svg"],"skip_out_of_scope":false,"overflow":"forward-oldest","on_timeout":"respond-504","skip_mime_types":["font/"],"hold_responses":true,"response_on_timeout":"drop"}"#;
        let (s, _, b) = http(api, "PUT", "/api/v1/intercept/rules", &admin, Some(rules)).await;
        assert_eq!(s, 200, "put rules: {}", String::from_utf8_lossy(&b));
        let (s2, _, _) = http(
            api,
            "PUT",
            "/api/v1/intercept/enabled",
            &admin,
            Some(br#"{"enabled":true}"#),
        )
        .await;
        assert_eq!(s2, 200, "enable intercept");
        let set = intercept_status(api, &cookie).await["rules"].clone();
        sigint_and_wait(&mut child.0);
        set
    };
    assert_eq!(set["hold_responses"], true, "{set}");

    // Second run over the same project: the rules survived, the on/off
    // state did not (intercept always starts disabled).
    {
        let mut child = Reap(spawn_serve(p, cad));
        let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
        let api = startup.api;
        let cookie = api_session(api, &token_from_bootstrap_line(&startup.bootstrap_line)).await;
        let v = intercept_status(api, &cookie).await;
        assert_eq!(
            v["rules"], set,
            "the intercept rules did not survive the restart"
        );
        assert_eq!(v["enabled"], false, "intercept must start disabled");
        sigint_and_wait(&mut child.0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn corrupt_intercept_rules_start_default() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");

    // A fresh run gives the default rules to compare against.
    let defaults = {
        let mut child = Reap(spawn_serve(
            project.to_str().unwrap(),
            ca_dir.to_str().unwrap(),
        ));
        let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
        let api = startup.api;
        let cookie = api_session(api, &token_from_bootstrap_line(&startup.bootstrap_line)).await;
        let rules = intercept_status(api, &cookie).await["rules"].clone();
        sigint_and_wait(&mut child.0);
        rules
    };

    // Two kinds of bad stored value: not JSON, and JSON with an unknown
    // spelling. Either way serve starts, with the default rules.
    for bad in [
        "{not json",
        r#"{"skip_extensions":[],"skip_out_of_scope":true,"overflow":"sideways","on_timeout":"forward"}"#,
    ] {
        {
            let store = assert_closed_cleanly(&project);
            let control = store.control().unwrap();
            control.setting_put("intercept_rules", bad).unwrap();
            drop(control);
            store.close().unwrap();
        }
        let mut child = Reap(spawn_serve(
            project.to_str().unwrap(),
            ca_dir.to_str().unwrap(),
        ));
        let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
        let api = startup.api;
        let cookie = api_session(api, &token_from_bootstrap_line(&startup.bootstrap_line)).await;
        let v = intercept_status(api, &cookie).await;
        assert_eq!(
            v["rules"], defaults,
            "a bad stored value ({bad}) must start with defaults"
        );
        sigint_and_wait(&mut child.0);
    }
}

async fn rules_status(api: SocketAddr, cookie: &str) -> serde_json::Value {
    let read = [("Cookie", cookie), ("Sec-Fetch-Site", "same-origin")];
    let (s, _, b) = http(api, "GET", "/api/v1/rules", &read, None).await;
    assert_eq!(s, 200, "get rules: {}", String::from_utf8_lossy(&b));
    serde_json::from_slice(&b).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn rules_survive_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");
    let p = project.to_str().unwrap();
    let cad = ca_dir.to_str().unwrap();
    let doc = br#"{"format":"crosswire.match-replace","version":1,"enabled":true,"rules":[{"id":"01JD0000000000000000000001","name":"tag","enabled":true,"target":"request-header","match":{"type":"literal","pattern":"X-A: 1","case_insensitive":false},"replace":"X-A: 2","applies_to":"all","comment":"c"}]}"#;

    // First run: replace the rules, then stop.
    {
        let mut child = Reap(spawn_serve(p, cad));
        let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
        let api = startup.api;
        let cookie = api_session(api, &token_from_bootstrap_line(&startup.bootstrap_line)).await;
        let admin = [
            ("Cookie", cookie.as_str()),
            ("Sec-Fetch-Site", "same-origin"),
            ("Content-Type", "application/json"),
        ];
        let (s, _, b) = http(api, "PUT", "/api/v1/rules", &admin, Some(doc)).await;
        assert_eq!(s, 200, "put rules: {}", String::from_utf8_lossy(&b));
        sigint_and_wait(&mut child.0);
    }

    // Second run over the same project: the document and the master switch
    // came back.
    {
        let mut child = Reap(spawn_serve(p, cad));
        let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
        let api = startup.api;
        let cookie = api_session(api, &token_from_bootstrap_line(&startup.bootstrap_line)).await;
        let mut v = rules_status(api, &cookie).await;
        assert!(v.get("load_error").is_none(), "{v}");
        assert!(
            v["stats"]["01JD0000000000000000000001"].is_object(),
            "the stored rule is compiled and live: {v}"
        );
        let obj = v.as_object_mut().unwrap();
        obj.remove("stats");
        let want: serde_json::Value = serde_json::from_slice(doc).unwrap();
        assert_eq!(v, want, "the rules did not survive the restart");
        sigint_and_wait(&mut child.0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn corrupt_rules_start_empty_with_load_error() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("proj");
    let ca_dir = tmp.path().join("ca");

    // Create the project with one clean run.
    {
        let mut child = Reap(spawn_serve(
            project.to_str().unwrap(),
            ca_dir.to_str().unwrap(),
        ));
        let _ = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
        sigint_and_wait(&mut child.0);
    }

    // Three kinds of bad stored value: not JSON, a newer document version,
    // and a document that parses but does not compile. Each time serve
    // starts with no rules and a load error, and keeps the stored value.
    for bad in [
        "{not json",
        r#"{"format":"crosswire.match-replace","version":2,"enabled":true,"rules":[]}"#,
        r#"{"version":1,"enabled":true,"rules":[{"id":"01JD0000000000000000000001","enabled":true,"target":"request-body","match":{"type":"regex","pattern":"("},"replace":"x"}]}"#,
    ] {
        {
            let store = assert_closed_cleanly(&project);
            let control = store.control().unwrap();
            control.setting_put("match_replace", bad).unwrap();
            drop(control);
            store.close().unwrap();
        }
        let mut child = Reap(spawn_serve(
            project.to_str().unwrap(),
            ca_dir.to_str().unwrap(),
        ));
        let startup = tokio::task::block_in_place(|| wait_serve_startup(&mut child.0));
        let api = startup.api;
        let cookie = api_session(api, &token_from_bootstrap_line(&startup.bootstrap_line)).await;
        let v = rules_status(api, &cookie).await;
        assert_eq!(v["rules"], serde_json::json!([]), "{bad}: {v}");
        assert_eq!(v["enabled"], false, "{bad}: {v}");
        assert!(
            v["load_error"].as_str().is_some_and(|e| !e.is_empty()),
            "{bad}: {v}"
        );
        sigint_and_wait(&mut child.0);

        // The stored value was kept untouched.
        let store = assert_closed_cleanly(&project);
        let stored = store
            .control()
            .unwrap()
            .setting_get("match_replace")
            .unwrap();
        assert_eq!(stored.as_deref(), Some(bad), "the stored value was kept");
        store.close().unwrap();
    }
}
