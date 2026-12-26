//! Tier 2: live loopback Hub RPC boundary tests (`127.0.0.1:0`), snapshot caching, `doctor`, and exit-0 guard.

mod common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use agy_statusline::agy::hub::{
    call_loopback_rpc, discover_hub_endpoints, fetch_or_load_quota_snapshot_with, AgyUsageFallback,
    HUB_RPC_FRESH_TTL_SECS,
};
use agy_statusline::agy::quota::{load_quota_snapshot, QuotaSource};

use common::{run_agy, run_statusline_stdin};

#[derive(Clone)]
struct RouteReply {
    status: u16,
    chunked: bool,
    body: String,
}

impl RouteReply {
    fn json(status: u16, chunked: bool, body: impl Into<String>) -> Self {
        Self {
            status,
            chunked,
            body: body.into(),
        }
    }
}

struct LoopbackHubServer {
    port: u16,
    shutdown: Arc<AtomicBool>,
    requests: Arc<AtomicUsize>,
    methods_seen: Arc<Mutex<Vec<String>>>,
    handle: Option<JoinHandle<()>>,
}

impl LoopbackHubServer {
    fn start(expected_csrf: &str, routes: BTreeMap<String, RouteReply>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(AtomicUsize::new(0));
        let methods_seen = Arc::new(Mutex::new(Vec::new()));
        let csrf = expected_csrf.to_owned();
        let (shutdown_bg, requests_bg, methods_bg) = (
            Arc::clone(&shutdown),
            Arc::clone(&requests),
            Arc::clone(&methods_seen),
        );
        let handle = thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                if shutdown_bg.load(Ordering::Acquire) {
                    break;
                }
                handle_single_connection(&mut stream, &csrf, &routes, &requests_bg, &methods_bg);
            }
        });
        Self {
            port,
            shutdown,
            requests,
            methods_seen,
            handle: Some(handle),
        }
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn request_count(&self) -> usize {
        self.requests.load(Ordering::Acquire)
    }

    fn methods_seen(&self) -> Vec<String> {
        self.methods_seen.lock().unwrap().clone()
    }

    fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LoopbackHubServer {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String)> {
    let (mut buf, mut chunk) = (Vec::with_capacity(1024), [0u8; 1024]);
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut chunk).ok().filter(|&n| n > 0)?;
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 16 * 1024 {
            return None;
        }
    };
    let mut lines = std::str::from_utf8(&buf[..header_end]).ok()?.split("\r\n");
    let path = lines.next()?.split_whitespace().nth(1)?.to_owned();
    let (mut csrf, mut content_length) = (String::new(), 0usize);
    for (k, v) in lines.filter_map(|l| l.split_once(':')) {
        if k.trim().eq_ignore_ascii_case("x-codeium-csrf-token") {
            csrf = v.trim().to_owned();
        } else if k.trim().eq_ignore_ascii_case("content-length") {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut already = buf.len() - header_end;
    while already < content_length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        already += n;
    }
    Some((path, csrf))
}

fn write_http_reply(stream: &mut TcpStream, reply: &RouteReply) {
    let reason = match reply.status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Error",
    };
    let resp = if reply.chunked {
        let (p1, p2) = reply.body.split_at(reply.body.len() / 2);
        let mut out = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            reply.status
        );
        for part in [p1, p2].into_iter().filter(|p| !p.is_empty()) {
            let _ = write!(out, "{:x}\r\n{part}\r\n", part.len());
        }
        out.push_str("0\r\n\r\n");
        out
    } else {
        format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            reply.status,
            reply.body.len(),
            reply.body
        )
    };
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn handle_single_connection(
    stream: &mut TcpStream,
    expected_csrf: &str,
    routes: &BTreeMap<String, RouteReply>,
    requests: &AtomicUsize,
    methods_seen: &Mutex<Vec<String>>,
) {
    let Some((path, csrf)) = read_http_request(stream) else {
        return;
    };
    requests.fetch_add(1, Ordering::AcqRel);
    let method = path.rsplit('/').next().unwrap_or("").to_owned();
    methods_seen.lock().unwrap().push(method.clone());

    let reply = if csrf == expected_csrf {
        routes
            .get(&method)
            .cloned()
            .unwrap_or_else(|| RouteReply::json(404, false, r#"{"error":"unknown method"}"#))
    } else {
        RouteReply::json(403, false, r#"{"error":"invalid csrf"}"#)
    };
    write_http_reply(stream, &reply);
}

fn write_hub_file(daemon_dir: &Path, filename: &str, port: u16, csrf: &str) {
    fs::create_dir_all(daemon_dir).unwrap();
    let pid = std::process::id();
    let payload = format!(r#"{{"pid":{pid},"httpPort":{port},"csrfToken":"{csrf}"}}"#);
    fs::write(daemon_dir.join(filename), payload).unwrap();
}

fn sample_quota_routes(chunked_summary: bool) -> BTreeMap<String, RouteReply> {
    let summary = serde_json::json!({
        "response": {
            "groups": [
                {
                    "displayName": "Gemini Models",
                    "description": "Shared Gemini quota",
                    "buckets": [
                        { "bucketId": "gemini-5h", "remainingFraction": 0.72, "resetTime": "2099-11-26T16:00:00Z" },
                        { "bucketId": "gemini-weekly", "remainingFraction": 0, "resetTime": "2099-12-01T00:00:00Z" }
                    ]
                },
                {
                    "displayName": "Gemini 4 Argon",
                    "buckets": [
                        { "bucketId": "argon-weekly", "remainingFraction": 0.55, "resetTime": "2099-12-01T00:00:00Z" }
                    ]
                },
                {
                    "displayName": "Claude & GPT",
                    "description": "Separate from Gemini",
                    "buckets": [
                        { "bucketId": "3p-5h", "remainingFraction": 0.35, "resetTime": "2099-11-26T14:00:00Z" }
                    ]
                }
            ]
        }
    });
    let user_status = serde_json::json!({
        "userStatus": {
            "email": "alice@example.com",
            "userTier": {
                "id": "g1-ultra-tier",
                "name": "Google AI Ultra",
                "description": "20x plan",
                "availableCredits": [{ "creditType": "GOOGLE_ONE_AI", "creditAmount": "480" }]
            },
            "planStatus": { "planInfo": { "planName": "Pro" } }
        }
    });
    BTreeMap::from([
        (
            "RetrieveUserQuotaSummary".to_owned(),
            RouteReply::json(200, chunked_summary, summary.to_string()),
        ),
        (
            "GetUserStatus".to_owned(),
            RouteReply::json(200, !chunked_summary, user_status.to_string()),
        ),
    ])
}

#[test]
fn tier2_loopback_hub_rpc_fetches_chunked_and_content_length_caches_and_falls_back() {
    let dir = tempfile::tempdir().unwrap();
    let daemon_dir = dir.path().join("daemon");
    let cache_dir = dir.path().join("cache");
    let now = 1_795_690_000u64;

    let server = LoopbackHubServer::start("secret-csrf-token", sample_quota_routes(true));
    write_hub_file(
        &daemon_dir,
        "hub_test.json",
        server.port(),
        "secret-csrf-token",
    );

    let discovered = discover_hub_endpoints(std::slice::from_ref(&daemon_dir));
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].http_port, server.port());

    // First call hits live loopback server (chunked RetrieveUserQuotaSummary + Content-Length GetUserStatus).
    let first = fetch_or_load_quota_snapshot_with(
        std::slice::from_ref(&daemon_dir),
        Some(&cache_dir),
        now,
        false,
        AgyUsageFallback::Disabled,
    )
    .unwrap();
    assert!(!first.from_cache);
    assert!(first.live_probe_attempted);
    assert_eq!(first.probe_error, None);
    assert_eq!(server.request_count(), 2);
    assert_eq!(
        server.methods_seen(),
        vec!["RetrieveUserQuotaSummary", "GetUserStatus"]
    );
    assert_eq!(first.snapshot.source, QuotaSource::HubRpc);
    assert_eq!(first.snapshot.plan_tier.as_deref(), Some("Ultra"));
    assert_eq!(first.snapshot.ultra_tier_label.as_deref(), Some("20x"));
    assert_eq!(first.snapshot.email.as_deref(), Some("alice@example.com"));
    assert_eq!(first.snapshot.ai_credits, Some(480));
    assert_eq!(
        first.snapshot.quota["gemini-5h"].remaining_fraction,
        Some(0.72)
    );
    assert_eq!(
        first.snapshot.quota["gemini-weekly"].remaining_fraction,
        Some(0.0)
    );
    assert_eq!(
        first.snapshot.quota["gemini-argon-weekly"].remaining_fraction,
        Some(0.55)
    );
    assert_eq!(first.snapshot.quota["3p-5h"].remaining_fraction, Some(0.35));

    // Verify persisted quota_snapshot.json on disk.
    let persisted = load_quota_snapshot(&cache_dir).unwrap().unwrap();
    assert_eq!(persisted.updated_at, now);
    assert_eq!(persisted.ai_credits, Some(480));
    assert_eq!(persisted.history["gemini-5h"].samples.len(), 1);

    // Second call within 10s fresh TTL returns cached snapshot without hitting the network.
    let cached_hit = fetch_or_load_quota_snapshot_with(
        std::slice::from_ref(&daemon_dir),
        Some(&cache_dir),
        now + HUB_RPC_FRESH_TTL_SECS - 1,
        false,
        AgyUsageFallback::Disabled,
    )
    .unwrap();
    assert!(cached_hit.from_cache);
    assert!(!cached_hit.live_probe_attempted);
    assert_eq!(server.request_count(), 2);

    // Shut down server and advance past TTL -> falls back to cached snapshot cleanly.
    server.stop();
    let fallback = fetch_or_load_quota_snapshot_with(
        &[daemon_dir],
        Some(&cache_dir),
        now + HUB_RPC_FRESH_TTL_SECS + 5,
        false,
        AgyUsageFallback::Disabled,
    )
    .unwrap();
    assert!(fallback.from_cache);
    assert!(fallback.live_probe_attempted);
    assert!(fallback.probe_error.is_some());
    assert_eq!(fallback.snapshot.ai_credits, Some(480));
}

#[test]
fn tier2_loopback_hub_rpc_rejects_bad_csrf_and_accepts_valid_token() {
    let server = LoopbackHubServer::start("expected-token", sample_quota_routes(false));

    let bad_err =
        call_loopback_rpc(server.port(), "wrong-token", "GetUserStatus", "{}").unwrap_err();
    assert!(bad_err.to_string().contains("HTTP 403"));

    let ok_val = call_loopback_rpc(server.port(), "expected-token", "GetUserStatus", "{}").unwrap();
    assert_eq!(
        ok_val["userStatus"]["email"].as_str(),
        Some("alice@example.com")
    );
    assert_eq!(server.request_count(), 2);
    server.stop();
}

#[test]
fn tier2_doctor_cli_displays_live_hub_rpc_quota_and_multi_root_stores() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cli_daemon = root.join(".gemini/antigravity-cli/daemon");
    let desk_conv = root.join(".gemini/antigravity/conversations");
    fs::create_dir_all(&desk_conv).unwrap();
    fs::write(
        desk_conv.join("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa.db"),
        b"desktop-db",
    )
    .unwrap();

    let server = LoopbackHubServer::start("doctor-csrf", sample_quota_routes(false));
    let (pid, port) = (std::process::id(), server.port());
    fs::create_dir_all(&cli_daemon).unwrap();
    fs::write(
        cli_daemon.join("cli-server.json"),
        format!(r#"{{"pid":{pid},"port":{port},"csrfToken":"doctor-csrf","version":"1.6.0","mode":"local"}}"#),
    )
    .unwrap();

    let text = run_agy(root, &["doctor"]);
    assert!(
        text.contains(&format!(
            "Server:   running · pid {pid} · port {port} · local · v1.6.0"
        )),
        "{text}"
    );
    assert!(text.contains("Tools:    git="), "{text}");
    assert!(text.contains("Conversations (desktop):"), "{text}");
    assert!(text.contains("found, 1 conversation .db file"), "{text}");
    assert!(
        text.contains("Quota:    live Hub RPC (fresh) · tier=Ultra 20x · credits=480"),
        "{text}"
    );
    assert!(text.contains("Pools:"), "{text}");
    assert!(
        text.contains("Gemini 5h 72%")
            && text.contains("Argon 7d 55%")
            && text.contains("Claude/3P 5h 35%"),
        "{text}"
    );
    assert!(
        text.find("Gemini 5h 72%").unwrap() < text.find("Argon 7d 55%").unwrap(),
        "base Gemini pool must sort before qualified Argon: {text}"
    );
    server.stop();
}

#[test]
fn tier2_status_only_hub_does_not_short_circuit_secondary_quota_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let daemon_dir = dir.path().join("daemon");
    let cache_dir = dir.path().join("cache");
    let now = 1_795_690_000u64;

    // Seed stale cached snapshot with lower 7d (20%) and old ai_credits (480).
    let seeded = agy_statusline::agy::quota::QuotaSnapshot {
        updated_at: now - 600,
        source: QuotaSource::Stdin,
        ai_credits: Some(480),
        quota: BTreeMap::from([(
            "gemini-weekly".into(),
            agy_statusline::agy::quota::QuotaBucket {
                remaining_fraction: Some(0.20),
                reset_time: Some("2099-12-01T00:00:00Z".into()),
                ..Default::default()
            },
        )]),
        ..Default::default()
    };
    agy_statusline::agy::quota::save_quota_snapshot(&cache_dir, &seeded).unwrap();

    // Primary endpoint: GetUserStatus succeeds (Ultra 20x, omitted creditAmount), RetrieveUserQuotaSummary fails.
    let status_only_routes = BTreeMap::from([
        (
            "RetrieveUserQuotaSummary".to_owned(),
            RouteReply::json(500, false, r#"{"error":"upstream failed"}"#),
        ),
        (
            "GetUserStatus".to_owned(),
            RouteReply::json(
                200,
                false,
                serde_json::json!({
                    "userStatus": {
                        "email": "alice@example.com",
                        "userTier": {
                            "id": "g1-ultra-tier",
                            "name": "Google AI Ultra",
                            "availableCredits": [{"creditType": "GOOGLE_ONE_AI", "minimumCreditAmountForUsage": "50"}]
                        }
                    }
                })
                .to_string(),
            ),
        ),
    ]);
    // Secondary endpoint: RetrieveUserQuotaSummary succeeds with replenished 7d (46%), GetUserStatus fails.
    let summary_only_routes = BTreeMap::from([
        (
            "RetrieveUserQuotaSummary".to_owned(),
            RouteReply::json(
                200,
                false,
                serde_json::json!({
                    "response": {
                        "groups": [{
                            "displayName": "Gemini Models",
                            "buckets": [{
                                "bucketId": "gemini-weekly",
                                "remainingFraction": 0.46,
                                "resetTime": "2099-12-01T00:00:00Z"
                            }]
                        }]
                    }
                })
                .to_string(),
            ),
        ),
        (
            "GetUserStatus".to_owned(),
            RouteReply::json(500, false, r#"{"error":"unavailable"}"#),
        ),
    ]);

    let secondary = LoopbackHubServer::start("sec-csrf", summary_only_routes);
    let primary = LoopbackHubServer::start("pri-csrf", status_only_routes);
    write_hub_file(
        &daemon_dir,
        "hub_secondary.json",
        secondary.port(),
        "sec-csrf",
    );
    write_hub_file(&daemon_dir, "cli-server.json", primary.port(), "pri-csrf");
    // Ensure primary sorts strictly newer than secondary via mtime.
    let pri_path = daemon_dir.join("cli-server.json");
    let mtime = fs::metadata(&pri_path).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&pri_path)
        .unwrap()
        .set_modified(mtime + std::time::Duration::from_secs(10))
        .unwrap();

    let res = fetch_or_load_quota_snapshot_with(
        &[daemon_dir],
        Some(&cache_dir),
        now,
        true,
        AgyUsageFallback::Disabled,
    )
    .unwrap();
    assert!(!res.from_cache);
    assert_eq!(res.probe_error, None);
    assert_eq!(
        res.snapshot.display_plan_tier().as_deref(),
        Some("Ultra 20x")
    );
    assert_eq!(res.snapshot.ai_credits, None);
    assert_eq!(
        res.snapshot.quota["gemini-weekly"].remaining_fraction,
        Some(0.46)
    );
    primary.stop();
    secondary.stop();
}

#[test]
fn tier2_status_only_fallback_syncs_credit_buckets_and_expired_summary_falls_through() {
    let dir = tempfile::tempdir().unwrap();
    let daemon_dir = dir.path().join("daemon");
    let cache_dir = dir.path().join("cache");
    let now = 1_795_690_000u64;

    // 1) Status-only fallback updates both ai_credits and quota["google_one_ai"] so reload never reverts.
    let seeded = agy_statusline::agy::quota::QuotaSnapshot {
        updated_at: now - 600,
        source: QuotaSource::HubRpc,
        ai_credits: Some(480),
        quota: BTreeMap::from([
            (
                "gemini-weekly".into(),
                agy_statusline::agy::quota::QuotaBucket {
                    remaining_fraction: Some(0.50),
                    reset_time: Some("2099-12-01T00:00:00Z".into()),
                    ..Default::default()
                },
            ),
            (
                "google_one_ai".into(),
                agy_statusline::agy::quota::QuotaBucket {
                    remaining_amount: Some(480),
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    };
    agy_statusline::agy::quota::save_quota_snapshot(&cache_dir, &seeded).unwrap();

    let status_update_routes = BTreeMap::from([
        (
            "RetrieveUserQuotaSummary".to_owned(),
            RouteReply::json(500, false, r#"{"error":"upstream failed"}"#),
        ),
        (
            "GetUserStatus".to_owned(),
            RouteReply::json(
                200,
                false,
                serde_json::json!({
                    "userStatus": {
                        "userTier": {
                            "id": "g1-ultra-tier",
                            "name": "Google AI Ultra",
                            "availableCredits": [
                                {"creditType": "GOOGLE_ONE_AI", "creditAmount": "300"},
                                {"creditType": "ORG_PREPAID_CREDITS", "creditAmount": "25"}
                            ]
                        }
                    }
                })
                .to_string(),
            ),
        ),
    ]);
    let status_srv = LoopbackHubServer::start("st-csrf", status_update_routes);
    write_hub_file(&daemon_dir, "cli-server.json", status_srv.port(), "st-csrf");

    let res = fetch_or_load_quota_snapshot_with(
        std::slice::from_ref(&daemon_dir),
        Some(&cache_dir),
        now,
        true,
        AgyUsageFallback::Disabled,
    )
    .unwrap();
    assert!(res.from_cache);
    assert_eq!(res.snapshot.ai_credits, Some(300));
    assert_eq!(
        res.snapshot.quota["google_one_ai"].remaining_amount,
        Some(300)
    );
    assert_eq!(
        res.snapshot.quota["org_prepaid_credits"].remaining_amount,
        Some(25)
    );
    status_srv.stop();

    // Reloading after server stops must retain 300 (never revert to stale 480).
    let reloaded = fetch_or_load_quota_snapshot_with(
        std::slice::from_ref(&daemon_dir),
        Some(&cache_dir),
        now + 30,
        false,
        AgyUsageFallback::Disabled,
    )
    .unwrap();
    assert_eq!(reloaded.snapshot.ai_credits, Some(300));
    assert_eq!(
        reloaded.snapshot.quota["google_one_ai"].remaining_amount,
        Some(300)
    );

    // 2) All-expired RetrieveUserQuotaSummary falls through to secondary Hub endpoint.
    let expired_primary_routes = BTreeMap::from([(
        "RetrieveUserQuotaSummary".to_owned(),
        RouteReply::json(
            200,
            false,
            serde_json::json!({
                "response": {
                    "groups": [{
                        "displayName": "Gemini Models",
                        "buckets": [{
                            "bucketId": "gemini-weekly",
                            "disabled": true,
                            "resetTime": "2020-01-01T00:00:00Z"
                        }]
                    }]
                }
            })
            .to_string(),
        ),
    )]);
    let fresh_secondary_routes = BTreeMap::from([(
        "RetrieveUserQuotaSummary".to_owned(),
        RouteReply::json(
            200,
            false,
            serde_json::json!({
                "response": {
                    "groups": [{
                        "displayName": "Gemini Models",
                        "buckets": [{
                            "bucketId": "gemini-weekly",
                            "remainingFraction": 0.62,
                            "resetTime": "2099-12-01T00:00:00Z"
                        }]
                    }]
                }
            })
            .to_string(),
        ),
    )]);

    let secondary = LoopbackHubServer::start("sec2-csrf", fresh_secondary_routes);
    let primary = LoopbackHubServer::start("pri2-csrf", expired_primary_routes);
    write_hub_file(
        &daemon_dir,
        "hub_secondary.json",
        secondary.port(),
        "sec2-csrf",
    );
    write_hub_file(&daemon_dir, "cli-server.json", primary.port(), "pri2-csrf");
    let pri_path = daemon_dir.join("cli-server.json");
    let mtime = fs::metadata(&pri_path).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&pri_path)
        .unwrap()
        .set_modified(mtime + std::time::Duration::from_secs(10))
        .unwrap();

    let live = fetch_or_load_quota_snapshot_with(
        &[daemon_dir],
        Some(&cache_dir),
        now + 60,
        true,
        AgyUsageFallback::Disabled,
    )
    .unwrap();
    assert!(!live.from_cache);
    assert_eq!(
        live.snapshot.quota["gemini-weekly"].remaining_fraction,
        Some(0.62)
    );
    primary.stop();
    secondary.stop();
}

#[test]
fn tier2_statusline_stdin_exits_zero_on_malformed_and_empty_inputs() {
    let dir = tempfile::tempdir().unwrap();
    assert!(run_statusline_stdin(dir.path(), &["--preset=minimal"], "").contains("READY"));
    assert!(
        run_statusline_stdin(dir.path(), &["--preset=minimal"], "{not-valid-json")
            .contains("READY")
    );
}
