//! The mining pool's public status page: a listener of its own with a page for miners and two
//! read-only routes, so an operator can publish the pool without exposing the operator or wallet
//! API. It shows what a miner may know. IP addresses, worker names, devices, a list of miners and
//! the node's own errors stay on the operator API.

use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use serde::Serialize;
use tokio::{net::TcpListener, sync::oneshot};

use crate::{
    adapters::{
        consensus_http::decode_hex_32,
        http_listener::{AdmittedListener, MAX_POOL_STATS_CONNECTIONS, MAX_POOL_STATS_PER_IP},
        stratum_pool::{BIND_RETRY, FoundBlockView, PoolHandle, PoolView},
    },
    app::pool_policy::{PayoutStatus, PoolMode},
    consensus::{Amount, chain_params},
};

const STATUS_PAGE: &str = include_str!("../../www/pool.html");
/// Requests within this time share one snapshot of the pool, however many come in.
const SNAPSHOT_AGE: Duration = Duration::from_secs(2);
/// How long a closing listener waits for requests it is still answering.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Serialize)]
pub struct PublicPoolView {
    pub network: &'static str,
    pub mode: PoolMode,
    pub fee_basis_points: u16,
    /// In units; FPPS pays a miner once it is owed this much.
    pub payout_threshold: Amount,
    pub stratum_port: u16,
    /// Whether miners can connect.
    pub open: bool,
    /// Whether the pool has work for them, or would once one connects.
    pub has_work: bool,
    pub activation_height: u64,
    pub network_difficulty: Option<f64>,
    /// Estimated hashes per second of all miners together.
    pub hashrate: f64,
    /// Different addresses mining now.
    pub miners: usize,
    pub connections: usize,
    pub max_connections: usize,
    /// The latest blocks found since the node started, newest first.
    pub blocks: Vec<PublicPoolBlock>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PublicPoolBlock {
    pub height: u64,
    pub block_hash: String,
    pub found_at: u64,
    /// `accepted`, `orphaned` or `refused`.
    pub result: &'static str,
}

/// One address, all its connections together. Shares count from when each connected.
#[derive(Clone, Debug, Serialize)]
pub struct PublicMinerView {
    pub address: String,
    pub connections: usize,
    pub hashrate: f64,
    pub accepted: u64,
    pub rejected: u64,
    pub stale: u64,
    pub best_share: f64,
    pub last_share_at: Option<u64>,
    /// The blocks this address found among the pool's latest, newest first.
    pub blocks: Vec<PublicPoolBlock>,
    /// Owed by FPPS, in units. Solo blocks pay the address directly, so solo alone owes nothing.
    pub unpaid: Amount,
    /// Paid by FPPS so far, in units, pending payouts included.
    pub paid: Amount,
    /// Its payouts wait for the operator.
    pub held: bool,
    /// This address's payouts among the pool's latest, newest first.
    pub payouts: Vec<PublicPayout>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PublicPayout {
    pub amount: Amount,
    pub transaction: String,
    pub paid_at: u64,
    pub status: PayoutStatus,
}

impl PublicPoolBlock {
    fn new(block: &FoundBlockView) -> Self {
        Self {
            height: block.height,
            block_hash: block.block_hash.clone(),
            found_at: block.found_at,
            // Otherwise it holds the node's own error.
            result: match block.result.as_str() {
                "accepted" => "accepted",
                "orphaned" => "orphaned",
                _ => "refused",
            },
        }
    }
}

fn public_pool(view: &PoolView) -> PublicPoolView {
    let addresses = view
        .miners
        .iter()
        .filter_map(|miner| miner.address.as_deref())
        .collect::<HashSet<_>>();
    PublicPoolView {
        network: chain_params().name,
        mode: view.mode,
        fee_basis_points: view.fee_basis_points,
        payout_threshold: view.payout_threshold,
        stratum_port: view.port,
        open: view.listening.is_some(),
        has_work: view.listening.is_some() && view.work_error.is_none(),
        activation_height: view.activation_height,
        network_difficulty: view.network_difficulty,
        hashrate: view.hashrate,
        miners: addresses.len(),
        connections: view.miners.len(),
        max_connections: view.max_connections,
        blocks: view.blocks.iter().map(PublicPoolBlock::new).collect(),
    }
}

/// What the pool knows about an address, or `None` when it is not connected, found no recent block
/// and never earned FPPS credit.
fn public_miner(handle: &PoolHandle, view: &PoolView, address: &str) -> Option<PublicMinerView> {
    let account = handle.account(address);
    let mut miner = PublicMinerView {
        address: address.to_owned(),
        connections: 0,
        hashrate: 0.0,
        accepted: 0,
        rejected: 0,
        stale: 0,
        best_share: 0.0,
        last_share_at: None,
        blocks: view
            .blocks
            .iter()
            .filter(|block| block.address == address)
            .map(PublicPoolBlock::new)
            .collect(),
        unpaid: account.as_ref().map_or(0, |account| account.unpaid()),
        paid: account.as_ref().map_or(0, |account| account.paid),
        held: view.payouts_held || account.as_ref().is_some_and(|account| account.held()),
        payouts: view
            .payouts
            .iter()
            .filter(|payout| payout.address == address)
            .map(|payout| PublicPayout {
                amount: payout.amount,
                transaction: payout.transaction.clone(),
                paid_at: payout.paid_at,
                status: payout.status,
            })
            .collect(),
    };
    for connection in view
        .miners
        .iter()
        .filter(|connection| connection.address.as_deref() == Some(address))
    {
        miner.connections += 1;
        miner.hashrate += connection.hashrate;
        miner.accepted += connection.accepted;
        miner.rejected += connection.rejected;
        miner.stale += connection.stale;
        miner.best_share = miner.best_share.max(connection.best_share);
        miner.last_share_at = miner.last_share_at.max(connection.last_share_at);
    }
    (account.is_some() || miner.connections > 0 || !miner.blocks.is_empty()).then_some(miner)
}

/// The pool's view and when it was taken.
type Snapshot = Option<(Instant, Arc<PoolView>)>;

#[derive(Clone)]
struct StatsState {
    handle: PoolHandle,
    snapshot: Arc<StdMutex<Snapshot>>,
}

impl StatsState {
    /// The pool's view, at most [`SNAPSHOT_AGE`] old: building one walks every miner and account.
    fn view(&self) -> Arc<PoolView> {
        let mut snapshot = self.snapshot.lock().expect("pool snapshot lock poisoned");
        if let Some((taken, view)) = &*snapshot
            && taken.elapsed() < SNAPSHOT_AGE
        {
            return Arc::clone(view);
        }
        let view = Arc::new(self.handle.view());
        *snapshot = Some((Instant::now(), Arc::clone(&view)));
        view
    }
}

pub fn pool_stats_router(handle: PoolHandle) -> Router {
    Router::new()
        .route("/", get(status_page))
        .route("/api/public/pool", get(pool))
        .route("/api/public/pool/miners/{address}", get(miner))
        .layer(middleware::from_fn(public_headers))
        .with_state(StatsState {
            handle,
            snapshot: Arc::default(),
        })
}

async fn status_page() -> Response {
    let mut response = Html(STATUS_PAGE).into_response();
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; connect-src 'self'; img-src data:; style-src 'unsafe-inline'; \
             script-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; \
             frame-ancestors 'none'",
        ),
    );
    response
}

async fn pool(State(state): State<StatsState>) -> Json<PublicPoolView> {
    Json(public_pool(&state.view()))
}

async fn miner(State(state): State<StatsState>, Path(address): Path<String>) -> Response {
    let refuse = |status: StatusCode, error: String| {
        (status, Json(serde_json::json!({ "error": error }))).into_response()
    };
    let address = match decode_hex_32(&address, "address") {
        Ok(address) => address
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>(),
        Err(error) => return refuse(StatusCode::BAD_REQUEST, format!("{error:#}")),
    };
    match public_miner(&state.handle, &state.view(), &address) {
        Some(miner) => Json(miner).into_response(),
        None => refuse(
            StatusCode::NOT_FOUND,
            "the pool does not know this address".to_owned(),
        ),
    }
}

/// The routes take no credentials and hold only what anyone may see, so any site may read them.
async fn public_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        // An open page asks again every few seconds; kept alive, it would hold a slot all along.
        (header::CONNECTION, "close"),
        (header::CACHE_CONTROL, "no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// Serves the status page until the node stops: while the pool is open and has a port for it, and
/// on another port once that changes. Miners stay connected through such a change.
pub async fn run_pool_stats(handle: PoolHandle) {
    let mut changes = handle.changes();
    let mut failed = None;
    loop {
        let port = handle.preference().open_stats_port();
        let mut closing = None;
        match port {
            None => handle.set_stats_status(None, None),
            Some(port) => {
                let address = SocketAddr::from(([0, 0, 0, 0], port));
                match TcpListener::bind(address).await {
                    Ok(listener) => {
                        let listening = listener.local_addr().unwrap_or(address);
                        println!("mining pool: status page on http://{listening}/");
                        handle.set_stats_status(Some(listening), None);
                        failed = None;
                        let (close, closed) = oneshot::channel::<()>();
                        let server = axum::serve(
                            AdmittedListener::new(listener, MAX_POOL_STATS_CONNECTIONS)
                                .with_per_ip_limit(MAX_POOL_STATS_PER_IP),
                            pool_stats_router(handle.clone()),
                        )
                        // A dropped sender ends the wait too, so the page closes with this task.
                        .with_graceful_shutdown(async move {
                            let _ = closed.await;
                        });
                        closing = Some((close, tokio::spawn(server.into_future())));
                    }
                    Err(error) => {
                        let error = format!("cannot open status page port {port}: {error}");
                        // Retried every second, so logged once per port.
                        if failed.replace(port) != Some(port) {
                            eprintln!("mining pool: {error}");
                        }
                        handle.set_stats_status(None, Some(error));
                    }
                }
            }
        }
        loop {
            tokio::select! {
                changed = changes.changed() => if changed.is_err() {
                    return;
                },
                () = tokio::time::sleep(BIND_RETRY), if port.is_some() && closing.is_none() => break,
            }
            if handle.preference().open_stats_port() != port {
                break;
            }
        }
        if let Some((close, server)) = closing {
            let _ = close.send(());
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, server).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use serde_json::Value;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
    };
    use tower::ServiceExt;

    use super::*;
    use crate::{
        adapters::{consensus_local_state::PoolPreference, stratum_pool::test_pool},
        app::pool_policy::CREDIT_PER_UNIT,
    };

    async fn get_path(router: &Router, path: &str) -> (StatusCode, axum::http::HeaderMap, String) {
        let response = router
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        (
            parts.status,
            parts.headers,
            String::from_utf8(bytes.to_vec()).unwrap(),
        )
    }

    #[tokio::test]
    async fn the_public_view_leaves_out_what_only_the_operator_may_see() {
        let address = [0x5a; 32];
        let name = "5a".repeat(32);
        let handle = test_pool(address, 7 * CREDIT_PER_UNIT);
        let router = pool_stats_router(handle);

        let (status, headers, body) = get_path(&router, "/api/public/pool").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let pool: Value = serde_json::from_str(&body).unwrap();
        // Two connections of one address, and a third that has not authorized.
        assert_eq!(
            (&pool["miners"], &pool["connections"]),
            (&1.into(), &3.into())
        );
        assert_eq!(pool["blocks"][0]["result"], "refused");

        let (status, _, miner_body) = get_path(
            &router,
            &format!("/api/public/pool/miners/{}", name.to_uppercase()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let miner: Value = serde_json::from_str(&miner_body).unwrap();
        assert_eq!(miner["address"], name);
        assert_eq!(miner["connections"], 2);
        assert_eq!(miner["accepted"], 5);
        assert_eq!(miner["last_share_at"], 20);
        assert_eq!(miner["unpaid"], 7);
        assert_eq!(miner["blocks"][0]["height"], 9);

        assert!(!body.contains(&name), "the overview names no miner: {body}");
        for secret in ["203.0.113.9", "garage", "secret-device", "database path"] {
            assert!(!body.contains(secret), "{secret} in {body}");
            assert!(!miner_body.contains(secret), "{secret} in {miner_body}");
        }
    }

    #[tokio::test]
    async fn only_the_page_and_two_read_only_routes_exist() {
        let router = pool_stats_router(PoolHandle::default());
        let (status, headers, body) = get_path(&router, "/").await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers.contains_key(header::CONTENT_SECURITY_POLICY));
        assert!(body.contains("/api/public/pool"));
        for (path, expected) in [
            (
                "/api/public/pool/miners/xyz".to_owned(),
                StatusCode::BAD_REQUEST,
            ),
            (
                format!("/api/public/pool/miners/{}", "ab".repeat(32)),
                StatusCode::NOT_FOUND,
            ),
            ("/api/pool".to_owned(), StatusCode::NOT_FOUND),
            ("/api/status".to_owned(), StatusCode::NOT_FOUND),
            ("/api/public/stats".to_owned(), StatusCode::NOT_FOUND),
        ] {
            assert_eq!(get_path(&router, &path).await.0, expected, "{path}");
        }
        let response = router
            .oneshot(
                Request::post("/api/public/pool")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn the_listener_follows_the_settings_and_keeps_no_connection_open() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let handle = PoolHandle::default();
        let task = tokio::spawn(run_pool_stats(handle.clone()));
        let closed = PoolPreference {
            stats_port: Some(port),
            ..handle.preference()
        };
        let wait_for = async |open: bool| {
            for _ in 0..200 {
                if handle.view().stats_listening.is_some() == open {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("the status page did not change to open = {open}");
        };

        handle
            .set_preference(PoolPreference {
                enabled: true,
                ..closed
            })
            .unwrap();
        wait_for(true).await;
        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client
            .write_all(b"GET /api/public/pool HTTP/1.1\r\nHost: pool\r\n\r\n")
            .await
            .unwrap();
        // The connection ends with the answer, so an open page holds no slot between refreshes.
        let mut reply = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert!(reply.starts_with(b"HTTP/1.1 200"));

        // Closing the pool closes the page, also for a client that is still connected.
        let mut idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        handle.set_preference(closed).unwrap();
        wait_for(false).await;
        let ended = async { while idle.read(&mut [0; 4096]).await.unwrap_or(0) > 0 {} };
        tokio::time::timeout(Duration::from_secs(5), ended)
            .await
            .unwrap();
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
        task.abort();
    }
}
