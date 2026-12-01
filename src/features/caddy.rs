//! Caddy, the web server in front of the apps. It takes the requests for their domains
//! on ports 80 and 443, over HTTPS with certificates it gets and renews, and passes
//! them to each app on 127.0.0.1.
//!
//! Caddy runs on its own, as a service of the machine, and belongs to oxploy: oxploy
//! builds its whole configuration from the database and loads it through Caddy's admin
//! API. It checks every few seconds that Caddy still runs that configuration, and
//! loads it again when Caddy lost it, as after a restart, or when something changed.
//!
//! The panel also answers at the server's public address, with a short-lived
//! certificate for the address, so a fresh install can be set up over HTTPS before it
//! has a domain.
//!
//! Caddy sends oxploy the requests an app answered with a server error, which
//! [`access_log`](super::access_log) writes in the app's log.
//!
//! It also answers the checks of Let's Encrypt for a certificate oxploy asks for itself,
//! such as the mail server's: see [`Challenge`].

use std::net::IpAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Notify;
use toasty::Db;
use topcoat::context::{Cx, app_context};

use super::access_log;
use super::domain::{self, Domain, PanelDomain};
use super::service::Service;

/// How often oxploy checks that Caddy runs its configuration.
const CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// Where Caddy's admin API listens when `OXPLOY_CADDY_ADMIN` does not say.
const DEFAULT_ADMIN: &str = "127.0.0.1:2019";

/// Where oxploy takes Caddy's log of the apps' server errors when `OXPLOY_CADDY_LOGS`
/// does not say.
const DEFAULT_LOGS: &str = "127.0.0.1:2020";

/// The name of the logs Caddy sends oxploy, and of the loggers of the apps' requests
/// under `http.log.access` and `http.log.error`, such as
/// `http.log.access.oxploy.shop-api`.
pub const ACCESS_LOGGER: &str = "oxploy";

/// Talks to Caddy's admin API, which answers right away when it runs.
static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into()
});

/// Where Caddy listens, and where the panel does, from oxploy's environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ports {
    /// The admin API's address, such as `127.0.0.1:2019`.
    pub admin: String,
    /// Where oxploy listens for Caddy's log of the apps' server errors, such as
    /// `127.0.0.1:2020`.
    pub logs: String,
    pub http: u16,
    pub https: u16,
    /// Where Caddy reaches the panel, such as `127.0.0.1:3000`.
    pub panel: String,
    /// The server's public addresses, where the panel answers over HTTPS with or
    /// without a domain.
    pub public_ips: Vec<IpAddr>,
}

impl Ports {
    /// `OXPLOY_CADDY_ADMIN`, `OXPLOY_CADDY_LOGS`, `OXPLOY_HTTP_PORT` and
    /// `OXPLOY_HTTPS_PORT`, or 127.0.0.1:2019, 127.0.0.1:2020, 80 and 443. The panel listens at `HOST` and `PORT`, as Topcoat reads them. The
    /// public addresses are `OXPLOY_PUBLIC_IP`, separated by commas, for a server
    /// behind NAT, or else the machine's own public IPv4 addresses.
    fn from_env() -> Ports {
        let port = |name: &str, default: u16| {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(default)
        };
        Ports {
            admin: std::env::var("OXPLOY_CADDY_ADMIN").unwrap_or_else(|_| DEFAULT_ADMIN.to_owned()),
            logs: std::env::var("OXPLOY_CADDY_LOGS").unwrap_or_else(|_| DEFAULT_LOGS.to_owned()),
            http: port("OXPLOY_HTTP_PORT", 80),
            https: port("OXPLOY_HTTPS_PORT", 443),
            panel: panel_address(
                std::env::var("HOST").ok().as_deref(),
                port("PORT", 3000),
            ),
            public_ips: match std::env::var("OXPLOY_PUBLIC_IP") {
                Ok(listed) => listed
                    .split(',')
                    .filter_map(|address| address.trim().parse().ok())
                    .collect(),
                Err(_) => domain::public_ipv4_addresses(),
            },
        }
    }

    /// The addresses the panel opens at by the server's public addresses, such as
    /// `https://203.0.114.7`.
    pub fn panel_urls(&self) -> Vec<String> {
        let port = if self.https == 443 {
            String::new()
        } else {
            format!(":{}", self.https)
        };
        self.public_ips
            .iter()
            .map(|address| match address {
                IpAddr::V4(_) => format!("https://{address}{port}"),
                IpAddr::V6(_) => format!("https://[{address}]{port}"),
            })
            .collect()
    }
}

/// Where the panel listens, as `HOST` and `PORT` say, reached from this machine, such as
/// `127.0.0.1:3000`.
pub fn local_panel_address() -> String {
    let port = std::env::var("PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3000);
    panel_address(std::env::var("HOST").ok().as_deref(), port)
}

/// Where Caddy reaches a panel that listens at `host` and `port`: on 127.0.0.1 when it
/// listens on every address.
fn panel_address(host: Option<&str>, port: u16) -> String {
    match host.map(|host| host.trim_start_matches('[').trim_end_matches(']')) {
        None | Some("" | "0.0.0.0" | "::") => format!("127.0.0.1:{port}"),
        Some(host) if host.contains(':') => format!("[{host}]:{port}"),
        Some(host) => format!("{host}:{port}"),
    }
}

/// Whether Caddy runs oxploy's configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaddyStatus {
    /// Not checked yet.
    Unknown,
    /// Caddy runs it.
    Running,
    /// Nothing answers at the admin API's address, with what went wrong.
    Unreachable(String),
    /// Caddy answered but would not load the configuration, with what it said.
    Refused(String),
}

/// Caddy, as oxploy sees it, shared by every request.
#[derive(Clone)]
pub struct Caddy {
    shared: Arc<Shared>,
}

struct Shared {
    db: Db,
    ports: Ports,
    status: Mutex<CaddyStatus>,
    changed: Notify,
    /// The checks of Let's Encrypt that Caddy answers now.
    challenges: Mutex<Vec<Challenge>>,
    /// Held while a configuration is loaded, so that an older one never replaces a newer.
    loading: tokio::sync::Mutex<()>,
}

/// A check of Let's Encrypt, which asks for `key_authorization` at
/// `http://<host>/.well-known/acme-challenge/<token>` before it certifies `host`: only
/// whoever runs the server the name points to can put it there. Port 80 is Caddy's, so
/// Caddy answers it while the order runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Challenge {
    pub host: String,
    pub token: String,
    pub key_authorization: String,
}

impl Caddy {
    /// Starts keeping Caddy's configuration in step with the database, on a task of its
    /// own.
    pub fn start(db: Db) -> Caddy {
        let caddy = Caddy {
            shared: Arc::new(Shared {
                db,
                ports: Ports::from_env(),
                status: Mutex::new(CaddyStatus::Unknown),
                changed: Notify::new(),
                challenges: Mutex::new(Vec::new()),
                loading: tokio::sync::Mutex::new(()),
            }),
        };
        access_log::listen(caddy.shared.ports.logs.clone());
        let shared = caddy.shared.clone();
        tokio::spawn(async move {
            loop {
                sync(&shared).await;
                tokio::select! {
                    () = shared.changed.notified() => {}
                    () = tokio::time::sleep(CHECK_INTERVAL) => {}
                }
            }
        });
        caddy
    }

    /// Returns Caddy as registered on the router.
    pub fn get(cx: &Cx) -> &Caddy {
        app_context::<Caddy>(cx)
    }

    pub fn ports(&self) -> &Ports {
        &self.shared.ports
    }

    pub fn status(&self) -> CaddyStatus {
        self.shared
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Loads the configuration again soon, after the domains changed.
    pub fn changed(&self) {
        self.shared.changed.notify_one();
    }

    /// Answers `challenge` until it is forgotten. Returns once Caddy answers it, or why
    /// it cannot.
    pub async fn answer(&self, challenge: Challenge) -> Result<(), String> {
        lock(&self.shared.challenges).push(challenge);
        match sync(&self.shared).await {
            CaddyStatus::Running => Ok(()),
            CaddyStatus::Unreachable(error) => Err(format!("Caddy does not answer: {error}")),
            CaddyStatus::Refused(error) => Err(format!("Caddy refused its configuration: {error}")),
            CaddyStatus::Unknown => Err("Caddy was not reached".to_owned()),
        }
    }

    /// Stops answering the challenge of `token`.
    pub async fn forget(&self, token: &str) {
        lock(&self.shared.challenges).retain(|challenge| challenge.token != token);
        sync(&self.shared).await;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Builds the configuration from the database and loads it into Caddy, unless Caddy
/// already runs it, and keeps how that went.
async fn sync(shared: &Shared) -> CaddyStatus {
    let _loading = shared.loading.lock().await;
    let status = load(shared).await;
    *lock(&shared.status) = status.clone();
    status
}

async fn load(shared: &Shared) -> CaddyStatus {
    let sites = match sites(&shared.db).await {
        Ok(sites) => sites,
        // The database is oxploy's own; Caddy keeps what it runs meanwhile.
        Err(error) => return CaddyStatus::Refused(format!("the domains could not be read: {error}")),
    };
    let challenges = lock(&shared.challenges).clone();
    let wanted = config(&shared.ports, &sites, &challenges);
    let admin = shared.ports.admin.clone();
    // `ureq` blocks, so the requests run off the async threads.
    let call = move || {
        let mut current = AGENT
            .get(format!("http://{admin}/config/"))
            .call()
            .map_err(|error| CaddyStatus::Unreachable(error.to_string()))?;
        if current.status().is_success()
            && current.body_mut().read_json::<Value>().is_ok_and(|current| current == wanted)
        {
            return Ok(());
        }
        let mut loaded = AGENT
            .post(format!("http://{admin}/load"))
            .send_json(&wanted)
            .map_err(|error| CaddyStatus::Unreachable(error.to_string()))?;
        if loaded.status().is_success() {
            return Ok(());
        }
        let body = loaded.body_mut().read_to_string().unwrap_or_default();
        let message = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|answer| answer["error"].as_str().map(str::to_owned))
            .unwrap_or(body);
        Err(CaddyStatus::Refused(message.trim().to_owned()))
    };
    match tokio::task::spawn_blocking(call).await {
        Ok(Ok(())) => CaddyStatus::Running,
        Ok(Err(status)) => status,
        Err(error) => CaddyStatus::Unreachable(error.to_string()),
    }
}

/// Where a domain's requests go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Upstream {
    /// To the app, at this port on 127.0.0.1.
    App(u64),
    /// Nowhere yet: the service has never been deployed.
    NotDeployed,
    /// Nowhere: the user stopped the service.
    Stopped,
    /// To the panel itself.
    Panel,
}

/// A domain with where its requests go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Site {
    pub host: String,
    pub path: Option<String>,
    pub strip_path: bool,
    pub https: bool,
    pub redirect_www: bool,
    pub upstream: Upstream,
    /// The app name of the service the domain belongs to, whose log gets the requests
    /// it answers with a server error. `None` for the panel.
    pub app: Option<String>,
    /// A path of the app that this domain answers with 404 instead, as it would reach
    /// it, such as the app's MCP server, which only oxploy may call.
    pub hidden_path: Option<String>,
}

/// Every domain on the server, the panel's included, with where its requests go.
async fn sites(db: &Db) -> toasty::Result<Vec<Site>> {
    let domains = Domain::all_in(db).await?;
    let services = Service::all().exec(&mut db.clone()).await?;
    let panel = PanelDomain::get_in(db).await?.map(|panel| Site {
        host: panel.host,
        path: None,
        strip_path: false,
        https: true,
        redirect_www: false,
        upstream: Upstream::Panel,
        app: None,
        hidden_path: None,
    });
    Ok(domains
        .into_iter()
        .filter_map(|domain| {
            let service = services.iter().find(|service| service.id == domain.service_id)?;
            let upstream = match (service.port, service.release_id, service.stopped_at) {
                (_, _, Some(_)) => Upstream::Stopped,
                (Some(port), Some(_), None) => Upstream::App(port),
                _ => Upstream::NotDeployed,
            };
            let hidden_path = service
                .mcp_path
                .as_deref()
                .and_then(|mcp| public_path(domain.path.as_deref(), domain.strip_path, mcp));
            Some(Site {
                host: domain.host,
                path: domain.path,
                strip_path: domain.strip_path,
                https: domain.https,
                redirect_www: domain.redirect_www,
                upstream,
                app: Some(service.app_name.clone()),
                hidden_path,
            })
        })
        .chain(panel)
        .collect())
}

/// Where a domain reaches the app's `path`: under the domain's own path when it is
/// taken off before the request reaches the app, or as it is when the domain's path
/// leaves it in. `None` when the domain never reaches it.
fn public_path(domain_path: Option<&str>, strip: bool, path: &str) -> Option<String> {
    match domain_path {
        None => Some(path.to_owned()),
        Some(prefix) if strip => Some(format!("{prefix}{path}")),
        Some(prefix) => (path == prefix || path.starts_with(&format!("{prefix}/"))).then(|| path.to_owned()),
    }
}

/// The configuration Caddy runs for `sites`: a server on the HTTPS port for the domains
/// with HTTPS, whose certificates and redirects from HTTP Caddy manages on its own, and
/// one on the HTTP port for the others. On each host, longer paths come first, and a
/// host with only paths answers the others with 404, which Caddy would otherwise
/// answer with an empty page or a redirect to HTTPS. The panel answers at the server's
/// public addresses too.
///
/// Both servers log the requests they answer. The log of an app's requests answered
/// with a server error goes to oxploy, and the rest of the log nowhere.
///
/// The `challenges` of Let's Encrypt come first on the HTTP port, where it asks.
pub fn config(ports: &Ports, sites: &[Site], challenges: &[Challenge]) -> Value {
    let by_address: Vec<Site> = ports
        .public_ips
        .iter()
        .map(|address| Site {
            host: address.to_string(),
            path: None,
            strip_path: false,
            https: true,
            redirect_www: false,
            upstream: Upstream::Panel,
            app: None,
            hidden_path: None,
        })
        .collect();
    let mut sites: Vec<&Site> = sites.iter().chain(&by_address).collect();
    sites.sort_by(|a, b| {
        let depth = |site: &Site| site.path.as_deref().map_or(0, str::len);
        a.host.cmp(&b.host).then(depth(b).cmp(&depth(a)))
    });
    let mut servers = serde_json::Map::new();
    for (name, https, port) in [("https", true, ports.https), ("http", false, ports.http)] {
        let mut routes: Vec<Value> = if https {
            Vec::new()
        } else {
            challenges.iter().map(challenge_route).collect()
        };
        let on_server: Vec<&Site> = sites.iter().copied().filter(|site| site.https == https).collect();
        for (index, site) in on_server.iter().enumerate() {
            routes.extend(self::routes(site, ports));
            let last_of_host = on_server
                .get(index + 1)
                .is_none_or(|next| next.host != site.host);
            if last_of_host && site.path.is_some() {
                routes.push(json!({
                    "match": [{ "host": [site.host] }],
                    "handle": [{ "handler": "static_response", "status_code": 404 }],
                    "terminal": true,
                }));
            }
        }
        if !routes.is_empty() {
            servers.insert(
                name.to_owned(),
                json!({ "listen": [format!(":{port}")], "routes": routes, "logs": {} }),
            );
        }
    }
    let mut config = json!({
        "admin": { "listen": ports.admin },
        "apps": {
            "http": {
                "http_port": ports.http,
                "https_port": ports.https,
                "servers": servers,
            },
            // Names such as shop.localhost get certificates from Caddy's own authority,
            // which Caddy would otherwise add to the system's trusted ones, asking for
            // a password. `caddy trust` does it by hand.
            "pki": { "certificate_authorities": { "local": { "install_trust": false } } },
        },
        "logging": {
            "logs": {
                // Caddy would otherwise print every request it answers.
                "default": { "exclude": ["http.log.access"] },
            },
        },
    });
    // Caddy logs a request answered with a status of 500 or more as an error, and what
    // went wrong when it could not pass a request on, such as to an app that is down.
    // Over UDP, which needs no connection, so the log reaches oxploy again as soon as it
    // runs again, as after an update.
    config["logging"]["logs"][ACCESS_LOGGER] = json!({
        "writer": { "output": "net", "address": format!("udp/{}", ports.logs), "soft_start": true },
        "encoder": { "format": "json" },
        "level": "ERROR",
        "include": [
            format!("http.log.access.{ACCESS_LOGGER}"),
            format!("http.log.error.{ACCESS_LOGGER}"),
        ],
    });
    let policies = address_policies(&ports.public_ips);
    if !policies.is_empty() {
        config["apps"]["tls"] = json!({ "automation": { "policies": policies } });
    }
    config
}

/// How the server's addresses get their certificates. Let's Encrypt certifies a public
/// address only with its short-lived profile, of six days, which Caddy renews; should
/// that fail, Caddy's own authority signs one, which browsers warn about. Other
/// addresses, which no public authority certifies, get Caddy's own.
fn address_policies(addresses: &[IpAddr]) -> Vec<Value> {
    let (reachable, other): (Vec<&IpAddr>, Vec<&IpAddr>) = addresses
        .iter()
        .partition(|address| domain::is_reachable(address));
    let subjects = |addresses: &[&IpAddr]| -> Vec<String> {
        addresses.iter().map(ToString::to_string).collect()
    };
    let mut policies = Vec::new();
    if !reachable.is_empty() {
        policies.push(json!({
            "subjects": subjects(&reachable),
            "issuers": [{ "module": "acme", "profile": "shortlived" }, { "module": "internal" }],
        }));
    }
    if !other.is_empty() {
        policies.push(json!({
            "subjects": subjects(&other),
            "issuers": [{ "module": "internal" }],
        }));
    }
    policies
}

/// The routes of one domain: to its app, and from `www.` when it redirects.
fn routes(site: &Site, ports: &Ports) -> Vec<Value> {
    let mut matcher = json!({ "host": [site.host] });
    if let Some(path) = &site.path {
        matcher["path"] = json!([path, format!("{path}/*")]);
    }
    let mut handle = Vec::new();
    match site.upstream {
        Upstream::App(port) => {
            // The request's log goes to the app's own logger, which names the app.
            if let Some(app) = &site.app {
                handle.push(json!({
                    "handler": "vars",
                    "access_logger_names": [format!("{ACCESS_LOGGER}.{app}")],
                }));
            }
            if let (Some(path), true) = (&site.path, site.strip_path) {
                handle.push(json!({ "handler": "rewrite", "strip_path_prefix": path }));
            }
            handle.push(json!({
                "handler": "reverse_proxy",
                "upstreams": [{ "dial": format!("127.0.0.1:{port}") }],
            }));
        }
        Upstream::Panel => handle.push(json!({
            "handler": "reverse_proxy",
            "upstreams": [{ "dial": ports.panel }],
        })),
        Upstream::NotDeployed => handle.push(unavailable("This app has not been deployed yet.")),
        Upstream::Stopped => handle.push(unavailable("This app is stopped.")),
    }
    let mut routes = Vec::new();
    if let (Upstream::App(_), Some(hidden)) = (&site.upstream, &site.hidden_path) {
        routes.push(json!({
            "match": [{ "host": [site.host], "path": [hidden, format!("{hidden}/*")] }],
            "handle": [{ "handler": "static_response", "status_code": 404 }],
            "terminal": true,
        }));
    }
    routes.push(json!({ "match": [matcher], "handle": handle, "terminal": true }));
    if site.redirect_www && site.path.is_none() {
        let (scheme, port, usual) = if site.https {
            ("https", ports.https, 443)
        } else {
            ("http", ports.http, 80)
        };
        let port = if port == usual { String::new() } else { format!(":{port}") };
        routes.push(json!({
            "match": [{ "host": [format!("www.{}", site.host)] }],
            "handle": [{
                "handler": "static_response",
                "status_code": 308,
                "headers": { "Location": [format!("{scheme}://{}{port}{{http.request.uri}}", site.host)] },
            }],
            "terminal": true,
        }));
    }
    routes
}

/// The route that answers a challenge of Let's Encrypt.
fn challenge_route(challenge: &Challenge) -> Value {
    json!({
        "match": [{
            "host": [challenge.host],
            "path": [format!("/.well-known/acme-challenge/{}", challenge.token)],
        }],
        "handle": [{
            "handler": "static_response",
            "status_code": 200,
            "headers": { "Content-Type": ["application/octet-stream"] },
            "body": challenge.key_authorization,
        }],
        "terminal": true,
    })
}

/// A plain 503 answer with `text`, for a domain whose app does not run.
fn unavailable(text: &str) -> Value {
    json!({
        "handler": "static_response",
        "status_code": 503,
        "headers": { "Content-Type": ["text/plain; charset=utf-8"] },
        "body": format!("{text}\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ports() -> Ports {
        Ports {
            admin: "127.0.0.1:2019".to_owned(),
            logs: "127.0.0.1:2020".to_owned(),
            http: 80,
            https: 443,
            panel: "127.0.0.1:3000".to_owned(),
            public_ips: Vec::new(),
        }
    }

    fn site(host: &str, path: Option<&str>, https: bool, upstream: Upstream) -> Site {
        Site {
            host: host.to_owned(),
            path: path.map(str::to_owned),
            strip_path: false,
            https,
            redirect_www: false,
            upstream,
            app: None,
            hidden_path: None,
        }
    }

    #[test]
    fn hides_an_apps_mcp_server_from_its_domain() {
        let app = Site {
            hidden_path: Some("/mcp".to_owned()),
            ..site("shop.com", None, true, Upstream::App(10_001))
        };
        let stopped = Site {
            hidden_path: Some("/mcp".to_owned()),
            ..site("blog.com", None, true, Upstream::Stopped)
        };
        let config = config(&ports(), &[app, stopped], &[]);
        let routes = config["apps"]["http"]["servers"]["https"]["routes"].as_array().unwrap();
        // blog.com sorts first, and its 503 needs no 404 in front.
        assert_eq!(routes[0]["match"][0]["host"], json!(["blog.com"]));
        assert_eq!(routes[1]["match"][0], json!({ "host": ["shop.com"], "path": ["/mcp", "/mcp/*"] }));
        assert_eq!(routes[1]["handle"][0], json!({ "handler": "static_response", "status_code": 404 }));
        assert_eq!(routes[1]["terminal"], true);
        assert_eq!(routes[2]["handle"].as_array().unwrap().last().unwrap()["handler"], "reverse_proxy");
    }

    #[test]
    fn finds_where_a_domain_reaches_an_app_path() {
        assert_eq!(public_path(None, false, "/mcp").as_deref(), Some("/mcp"));
        assert_eq!(public_path(Some("/api"), true, "/mcp").as_deref(), Some("/api/mcp"));
        assert_eq!(public_path(Some("/api"), false, "/api/mcp").as_deref(), Some("/api/mcp"));
        assert_eq!(public_path(Some("/api"), false, "/mcp"), None);
        assert_eq!(public_path(Some("/api"), false, "/apimcp"), None);
    }

    #[test]
    fn apps_server_errors_go_to_oxploy() {
        let app = Site {
            app: Some("shop-api".to_owned()),
            ..site("shop.com", None, true, Upstream::App(10_001))
        };
        let config = config(&ports(), &[app, site("blog.com", None, true, Upstream::Stopped)], &[]);
        let server = &config["apps"]["http"]["servers"]["https"];
        assert_eq!(server["logs"], json!({}));
        assert_eq!(
            server["routes"][1]["handle"][0],
            json!({ "handler": "vars", "access_logger_names": ["oxploy.shop-api"] })
        );
        // A stopped app's 503 is oxploy's own, and goes to no app's log.
        assert_eq!(server["routes"][0]["handle"][0]["handler"], "static_response");
        let logs = &config["logging"]["logs"];
        assert_eq!(logs["default"]["exclude"], json!(["http.log.access"]));
        assert_eq!(logs["oxploy"]["writer"]["address"], "udp/127.0.0.1:2020");
        assert_eq!(logs["oxploy"]["level"], "ERROR");
        assert_eq!(
            logs["oxploy"]["include"],
            json!(["http.log.access.oxploy", "http.log.error.oxploy"])
        );
    }

    #[test]
    fn https_and_plain_http_get_a_server_each() {
        let config = config(
            &ports(),
            &[
                site("shop.com", None, true, Upstream::App(10_001)),
                site("blog.test", None, false, Upstream::NotDeployed),
            ],
            &[],
        );
        let servers = &config["apps"]["http"]["servers"];
        assert_eq!(servers["https"]["listen"], json!([":443"]));
        assert_eq!(servers["https"]["routes"][0]["match"][0]["host"], json!(["shop.com"]));
        assert_eq!(
            servers["https"]["routes"][0]["handle"][0]["upstreams"][0]["dial"],
            "127.0.0.1:10001"
        );
        assert_eq!(servers["http"]["listen"], json!([":80"]));
        assert_eq!(servers["http"]["routes"][0]["handle"][0]["status_code"], 503);
        assert_eq!(config["admin"]["listen"], "127.0.0.1:2019");
    }

    #[test]
    fn longer_paths_come_first_and_can_be_stripped() {
        let api = Site {
            strip_path: true,
            ..site("shop.com", Some("/api"), true, Upstream::App(10_002))
        };
        let config = config(&ports(), &[site("shop.com", None, true, Upstream::App(10_001)), api], &[]);
        let routes = &config["apps"]["http"]["servers"]["https"]["routes"];
        assert_eq!(routes[0]["match"][0]["path"], json!(["/api", "/api/*"]));
        assert_eq!(routes[0]["handle"][0]["strip_path_prefix"], "/api");
        assert_eq!(routes[1]["match"][0].get("path"), None);
        assert_eq!(routes.as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn the_panel_is_reached_where_it_listens() {
        assert_eq!(panel_address(None, 3000), "127.0.0.1:3000");
        assert_eq!(panel_address(Some("0.0.0.0"), 8000), "127.0.0.1:8000");
        assert_eq!(panel_address(Some("10.0.0.5"), 3000), "10.0.0.5:3000");
        assert_eq!(panel_address(Some("::1"), 3000), "[::1]:3000");
        let config = config(&ports(), &[site("panel.com", None, true, Upstream::Panel)], &[]);
        let route = &config["apps"]["http"]["servers"]["https"]["routes"][0];
        assert_eq!(route["handle"][0]["upstreams"][0]["dial"], "127.0.0.1:3000");
    }

    #[test]
    fn the_panel_answers_at_the_public_addresses() {
        let with_addresses = Ports {
            public_ips: vec!["203.0.114.7".parse().unwrap(), "10.0.0.5".parse().unwrap()],
            ..ports()
        };
        assert_eq!(with_addresses.panel_urls(), ["https://203.0.114.7", "https://10.0.0.5"]);
        let built = config(&with_addresses, &[], &[]);
        // Hosts sort as text, so 10.0.0.5 comes first.
        let route = &built["apps"]["http"]["servers"]["https"]["routes"][1];
        assert_eq!(route["match"][0]["host"], json!(["203.0.114.7"]));
        assert_eq!(route["handle"][0]["upstreams"][0]["dial"], "127.0.0.1:3000");
        let policies = &built["apps"]["tls"]["automation"]["policies"];
        assert_eq!(policies[0]["subjects"], json!(["203.0.114.7"]));
        assert_eq!(policies[0]["issuers"][0]["profile"], "shortlived");
        assert_eq!(policies[1]["subjects"], json!(["10.0.0.5"]));
        assert_eq!(policies[1]["issuers"], json!([{ "module": "internal" }]));
        // Without public addresses, the configuration stays as it was.
        assert_eq!(config(&ports(), &[], &[])["apps"].get("tls"), None);
    }

    #[test]
    fn challenges_of_lets_encrypt_are_answered_first_on_the_http_port() {
        let challenge = Challenge {
            host: "mail.example.com".to_owned(),
            token: "abc".to_owned(),
            key_authorization: "abc.thumbprint".to_owned(),
        };
        let built = config(
            &ports(),
            &[
                site("shop.com", None, true, Upstream::App(10_001)),
                site("blog.test", None, false, Upstream::NotDeployed),
            ],
            std::slice::from_ref(&challenge),
        );
        let servers = &built["apps"]["http"]["servers"];
        assert_eq!(
            servers["http"]["routes"][0]["match"][0],
            json!({ "host": ["mail.example.com"], "path": ["/.well-known/acme-challenge/abc"] })
        );
        assert_eq!(servers["http"]["routes"][0]["handle"][0]["body"], "abc.thumbprint");
        assert_eq!(servers["http"]["routes"][1]["match"][0]["host"], json!(["blog.test"]));
        assert_eq!(servers["https"]["routes"].as_array().map(Vec::len), Some(1));

        // With only HTTPS domains, the HTTP port gets a server of its own for it.
        let built = config(&ports(), &[site("shop.com", None, true, Upstream::App(10_001))], &[challenge]);
        assert_eq!(built["apps"]["http"]["servers"]["http"]["listen"], json!([":80"]));
    }

    #[test]
    fn hosts_with_only_paths_answer_404_elsewhere() {
        let config = config(&ports(), &[site("api.com", Some("/v1"), false, Upstream::App(10_001))], &[]);
        let routes = &config["apps"]["http"]["servers"]["http"]["routes"];
        assert_eq!(routes[1]["match"][0], json!({ "host": ["api.com"] }));
        assert_eq!(routes[1]["handle"][0]["status_code"], 404);
    }

    #[test]
    fn www_redirects_to_the_host() {
        let config = config(
            &ports(),
            &[Site { redirect_www: true, ..site("shop.com", None, true, Upstream::Stopped) }],
            &[],
        );
        let routes = &config["apps"]["http"]["servers"]["https"]["routes"];
        assert_eq!(routes[1]["match"][0]["host"], json!(["www.shop.com"]));
        assert_eq!(
            routes[1]["handle"][0]["headers"]["Location"],
            json!(["https://shop.com{http.request.uri}"])
        );
    }
}
