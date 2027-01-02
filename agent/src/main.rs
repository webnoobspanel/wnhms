//! webnoobs-agent: runs as root on a Linux hosting server and turns provisioning requests from
//! the billing core into web space: a system user, a web root, an nginx vhost and a PHP-FPM pool.
//!
//! The agent keeps no state. Everything is derived from the request, so every action can be
//! repeated safely. See agent/README.md for server setup.

mod hosting;
mod mail;
mod system;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::Router;
use hosting::Config;
use std::sync::Arc;
use system::{Real, System};
use tokio::sync::Mutex;
use webnoobs_module::{signature_ok, unix_now, Request, Response, SIGNATURE_HEADER};

struct Agent<S> {
    secret: String,
    config: Config,
    /// One action at a time: they edit shared nginx state.
    system: Mutex<S>,
}

/// How long a request may wait for its turn; a little under billing's own two minutes.
const GIVE_UP: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 1 } else { 110 });

fn router<S: System + Send + 'static>(agent: Arc<Agent<S>>) -> Router {
    Router::new().route("/", post(handle::<S>)).with_state(agent)
}

async fn handle<S: System + Send + 'static>(
    State(agent): State<Arc<Agent<S>>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, String) {
    let sig = headers.get(SIGNATURE_HEADER).and_then(|v| v.to_str().ok()).unwrap_or("");
    if !signature_ok(&agent.secret, sig, &body, unix_now()) {
        return (StatusCode::UNAUTHORIZED, "bad signature".into());
    }
    let req: Request = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(e) => return (StatusCode::UNPROCESSABLE_ENTITY, format!("bad request: {e}")),
    };
    eprintln!("{:?} service {} ({})", req.action, req.service.service_id, req.service.label);
    // Shelling out blocks, so keep it off the async workers.
    let arrived = std::time::Instant::now();
    // Failures are logged in there: when billing has hung up by the time a long action fails,
    // nothing after the await below runs any more.
    let result = tokio::task::spawn_blocking(move || {
        (|| {
        let mut system = agent.system.blocking_lock();
        // Billing waits two minutes for an answer and then decides without us: the client pays
        // and is not to be suspended ten minutes later by a request from before, a withdrawn
        // order is not to be deleted after all. What waited that long behind others is dropped.
        if arrived.elapsed() > GIVE_UP {
            anyhow::bail!("the server was busy for too long; billing has stopped waiting, so nothing was done");
        }
        hosting::apply(&mut *system, &agent.config, req.action, &req.service)
        })()
        .inspect_err(|e| eprintln!("failed: {e:#}"))
    })
    .await;
    match result {
        Ok(Ok(data)) => (StatusCode::OK, serde_json::to_string(&Response { data }).unwrap_or_default()),
        Ok(Err(e)) => {
            // 400: worded for the client. Everything else (a program's command line and what it
            // printed) is for the team only.
            match e.downcast_ref::<webnoobs_module::ForClient>() {
                Some(message) => (StatusCode::BAD_REQUEST, message.0.clone()),
                None => (StatusCode::UNPROCESSABLE_ENTITY, format!("{e:#}")),
            }
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("agent crashed: {e}")),
    }
}

fn var(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.into())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let secret = var("AGENT_SECRET", "");
    if secret.len() < 32 {
        anyhow::bail!("set AGENT_SECRET to a random string of at least 32 characters (e.g. `openssl rand -hex 32`)");
    }
    let config = Config {
        web_root: var("WEB_ROOT", "/var/www"),
        nginx_dir: var("NGINX_DIR", "/etc/nginx/sites-enabled"),
        nginx_user: var("NGINX_USER", "www-data"),
        nginx_reload: var("NGINX_RELOAD", "systemctl reload nginx"),
        php_pool_dir: var("PHP_POOL_DIR", ""),
        php_socket_dir: var("PHP_SOCKET_DIR", "/run/php"),
        php_reload: var("PHP_RELOAD", ""),
        public_host: var("PUBLIC_HOST", "localhost"),
        mysql: var("MYSQL", ""),
        quota_filesystem: var("QUOTA_FILESYSTEM", ""),
        cron_dir: var("CRON_DIR", "/etc/cron.d"),
        mysqldump: var("MYSQLDUMP", "mysqldump --single-transaction --routines --events"),
        certbot_email: var("CERTBOT_EMAIL", ""),
        http2: var("HTTP2", ""),
        cert_dir: var("CERT_DIR", "/etc/letsencrypt/live"),
        mail_dir: var("MAIL_DIR", ""),
        mail_update: var("MAIL_UPDATE", ""),
        // Three seconds, one try: the agent does one thing at a time, and a silent name server
        // must not hold up every other account for dig's default of fifteen.
        txt_lookup: var("TXT_LOOKUP", "dig +short +time=3 +tries=1 TXT"),
    };
    if !["", "on", "listen"].contains(&config.http2.as_str()) {
        anyhow::bail!("HTTP2 must be empty, `on` (nginx from 1.25.1) or `listen` (older nginx), not `{}`", config.http2);
    }
    // Plain HTTP: bind to localhost or a private network and put TLS (reverse proxy) or a VPN in front.
    let bind = var("AGENT_BIND", "127.0.0.1:8090");
    let agent = Arc::new(Agent { secret, config, system: Mutex::new(Real) });
    // The port first: while the sites are rewritten (minutes on a full server) nobody else on
    // this machine can take it and receive billing's signed requests. They wait in the queue.
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    if let Err(e) = hosting::refresh_sites(&mut Real, &agent.config) {
        eprintln!("refreshing the sites failed: {e:#}");
    }
    if !agent.config.certbot_email.is_empty() {
        // Sites whose domain did not point here at creation get their certificate once it does.
        let agent = agent.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                let agent = agent.clone();
                // The lock is taken per site: certbot can take a minute for each, and clients'
                // actions must get their turn in between. One site's failure stops only that site.
                let _ = tokio::task::spawn_blocking(move || {
                    let names = agent.system.blocking_lock().list(&agent.config.nginx_dir);
                    for name in names {
                        if let Err(e) = hosting::retry_certificate(&mut *agent.system.blocking_lock(), &agent.config, &name) {
                            eprintln!("certificate retry for {name} failed: {e:#}");
                        }
                    }
                })
                .await;
            }
        });
    }
    println!("webnoobs-agent listening on {bind}");
    axum::serve(listener, router(agent)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    async fn call(body: &str, secret: &str) -> (StatusCode, String) {
        let agent = Arc::new(Agent {
            secret: "the-real-secret-the-real-secret-!".into(),
            config: hosting::tests::config(),
            system: Mutex::new(system::Fake::default()),
        });
        let req = HttpRequest::post("/")
            .header(SIGNATURE_HEADER, webnoobs_module::sign(secret, unix_now(), body.as_bytes()))
            .body(Body::from(body.to_owned()))
            .unwrap();
        let res = router(agent).oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    fn request(label: &str) -> String {
        serde_json::json!({"action": "create", "service": {
            "service_id": 7, "module": "http:panel", "client_id": 1, "client_email": "a@b.c",
            "client_name": "A", "product": "Web", "label": label, "config": {}, "data": {}}})
        .to_string()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_that_waited_too_long_is_dropped() {
        let agent = Arc::new(Agent {
            secret: "the-real-secret-the-real-secret-!".into(),
            config: hosting::tests::config(),
            system: Mutex::new(system::Fake::default()),
        });
        let body = request("example.org");
        let req = HttpRequest::post("/")
            .header(SIGNATURE_HEADER, webnoobs_module::sign(&agent.secret, unix_now(), body.as_bytes()))
            .body(Body::from(body))
            .unwrap();
        // Another action holds the server for longer than anyone waits.
        let busy = agent.system.lock().await;
        let waiting = tokio::spawn(router(agent.clone()).oneshot(req));
        tokio::time::sleep(GIVE_UP + std::time::Duration::from_millis(300)).await;
        drop(busy);
        assert_eq!(waiting.await.unwrap().unwrap().status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(agent.system.lock().await.log.is_empty(), "nothing was run");
    }

    #[tokio::test]
    async fn only_signed_requests_are_executed() {
        let (status, _) = call(&request("example.org"), "guessed-secret").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, body) = call(&request("example.org"), "the-real-secret-the-real-secret-!").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let res: Response = serde_json::from_str(&body).unwrap();
        assert_eq!(res.data.unwrap()["User"], "wn7");

        let (status, body) = call(&request("not a domain;"), "the-real-secret-the-real-secret-!").await;
        // Worded for the client: 400 and nothing but the sentence.
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("not a valid domain") && !body.contains("service"), "{body}");
    }
}
