//! The mail server's certificate. With it, a sending server can say `STARTTLS` and go on
//! over TLS, as HTTPS does: what it sends is encrypted, and the certificate proves that
//! this server is the mail server's hostname.
//!
//! oxploy gets it from Let's Encrypt over ACME, the protocol Caddy gets the apps'
//! certificates with. Caddy keeps their keys where only it may read them, so oxploy asks
//! for this one itself. Before it certifies the name, Let's Encrypt fetches a token from
//! it on port 80, which Caddy answers for oxploy: see [`Challenge`].
//!
//! The certificate and its key are kept in `mail-tls` in oxploy's data folder, beside the
//! Let's Encrypt account that asked for them, all readable by oxploy alone. A new one is
//! asked for once a third of its life is left, 30 days of 90. Should that fail, oxploy
//! tries again every hour, and the old one goes on working meanwhile.

use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, LetsEncrypt,
    NewAccount, NewOrder, Order, OrderStatus, RetryPolicy,
};
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use x509_parser::prelude::{FromDer, GeneralName, X509Certificate};

use crate::features::app_files::data_dir;
use crate::features::caddy::{Caddy, Challenge};
use crate::features::project::now;

/// The certificate's chain and its key, in PEM.
const CERTIFICATE: &str = "certificate.pem";

/// The Let's Encrypt account: its ID and its key.
const ACCOUNT: &str = "account.json";

/// How often oxploy checks whether the certificate is getting old.
const CHECK_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);

/// How long after a failed request oxploy asks again. Let's Encrypt allows five failed
/// checks of a name an hour.
const RETRY: Duration = Duration::from_secs(60 * 60);

/// How long Let's Encrypt may take to check the name, and then to sign.
const ORDER_TIMEOUT: Duration = Duration::from_secs(90);

/// What the page shows of the certificate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CertificateStatus {
    /// Until when the certificate is valid, in seconds since the Unix epoch, once there is
    /// one.
    pub valid_until: Option<i64>,
    /// Whether one is being asked for now.
    pub asking: bool,
    /// Why the last request failed, if it did.
    pub error: Option<String>,
}

/// The mail server's certificate, kept current on a task of its own.
#[derive(Clone)]
pub struct Certificates {
    shared: Arc<Shared>,
}

struct Shared {
    caddy: Caddy,
    /// The hostname to hold a certificate for, while the mail server is on.
    host: watch::Sender<Option<String>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    current: Option<Certificate>,
    asking: bool,
    /// The hostname the last request failed for, and why.
    error: Option<(String, String)>,
}

/// A certificate with its key, ready for TLS.
#[derive(Clone)]
struct Certificate {
    /// The names it is valid for.
    names: Vec<String>,
    /// When it starts and stops being valid, in seconds since the Unix epoch.
    valid_from: i64,
    valid_until: i64,
    config: Arc<ServerConfig>,
}

impl Certificate {
    fn covers(&self, host: &str) -> bool {
        self.names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(host))
    }

    /// When to ask for the next one: once a third of its life is left.
    fn renew_at(&self) -> i64 {
        self.valid_until - (self.valid_until - self.valid_from) / 3
    }
}

impl Certificates {
    /// Starts keeping a certificate for the hostname it is told to, asking Caddy to answer
    /// the checks of Let's Encrypt.
    pub fn start(caddy: Caddy) -> Certificates {
        let (host, wanted) = watch::channel(None);
        let shared = Arc::new(Shared {
            caddy,
            host,
            state: Mutex::new(State::default()),
        });
        tokio::spawn(keep(shared.clone(), wanted));
        Certificates { shared }
    }

    /// Holds a certificate for `host` from now on, or for nothing.
    pub fn hold_for(&self, host: Option<&str>) {
        self.shared.host.send_replace(host.map(str::to_owned));
    }

    /// What TLS needs for `host`, while there is a valid certificate for it.
    pub fn acceptor(&self, host: &str) -> Option<TlsAcceptor> {
        lock(&self.shared.state)
            .current
            .as_ref()
            .filter(|certificate| certificate.covers(host) && now() < certificate.valid_until)
            .map(|certificate| TlsAcceptor::from(certificate.config.clone()))
    }

    /// What the page shows of the certificate for `host`.
    pub fn status(&self, host: &str) -> CertificateStatus {
        let state = lock(&self.shared.state);
        CertificateStatus {
            valid_until: state
                .current
                .as_ref()
                .filter(|certificate| certificate.covers(host))
                .map(|certificate| certificate.valid_until),
            asking: state.asking,
            error: state
                .error
                .as_ref()
                .filter(|(failed_for, _)| failed_for == host)
                .map(|(_, error)| error.clone()),
        }
    }
}

/// Keeps a certificate for the hostname wanted, until there is none, then waits for one.
async fn keep(shared: Arc<Shared>, mut wanted: watch::Receiver<Option<String>>) {
    loop {
        let host = wanted.borrow_and_update().clone();
        match host {
            None => {
                let _ = wanted.changed().await;
            }
            Some(host) => {
                let wait = renew(&shared, &host).await;
                tokio::select! {
                    _ = wanted.changed() => {}
                    () = tokio::time::sleep(wait) => {}
                }
            }
        }
    }
}

/// Makes sure there is a certificate for `host` that is not getting old, and returns how
/// long until it should be checked again.
async fn renew(shared: &Shared, host: &str) -> Duration {
    let held = lock(&shared.state)
        .current
        .clone()
        .filter(|certificate| certificate.covers(host));
    // After a restart, the one kept on disk.
    let held = held.or_else(|| {
        let pem = std::fs::read(folder().join(CERTIFICATE)).ok()?;
        let kept = parse(&pem)
            .ok()
            .filter(|certificate| certificate.covers(host))?;
        lock(&shared.state).current = Some(kept.clone());
        Some(kept)
    });
    if held.is_some_and(|certificate| now() < certificate.renew_at()) {
        return CHECK_INTERVAL;
    }

    lock(&shared.state).asking = true;
    let asked = ask(shared, host).await;
    let mut state = lock(&shared.state);
    state.asking = false;
    match asked {
        Ok(certificate) => {
            state.current = Some(certificate);
            state.error = None;
            CHECK_INTERVAL
        }
        Err(error) => {
            eprintln!("oxploy: could not get a certificate for {host}: {error}");
            state.error = Some((host.to_owned(), error));
            RETRY
        }
    }
}

/// Asks Let's Encrypt for a certificate for `host`, and keeps it with its key.
async fn ask(shared: &Shared, host: &str) -> Result<Certificate, String> {
    let account = account().await?;
    let identifiers = [Identifier::Dns(host.to_owned())];
    let mut order = account
        .new_order(&NewOrder::new(&identifiers))
        .await
        .map_err(|error| error.to_string())?;

    let mut answered = Vec::new();
    let proved = prove(&shared.caddy, &mut order, host, &mut answered).await;
    for token in &answered {
        shared.caddy.forget(token).await;
    }
    proved?;

    // A key of the certificate's own, made here, which never leaves this server: Let's
    // Encrypt only signs its public half.
    let key = order.finalize().await.map_err(|error| error.to_string())?;
    let chain = order
        .poll_certificate(&RetryPolicy::new().timeout(ORDER_TIMEOUT))
        .await
        .map_err(|error| error.to_string())?;
    let pem = format!("{}\n{key}", chain.trim_end());
    let certificate = parse(pem.as_bytes())?;
    write_private(&folder().join(CERTIFICATE), pem.as_bytes())?;
    Ok(certificate)
}

/// Answers the checks of the order through Caddy, naming each in `answered`, and waits
/// until Let's Encrypt made them.
async fn prove(
    caddy: &Caddy,
    order: &mut Order,
    host: &str,
    answered: &mut Vec<String>,
) -> Result<(), String> {
    let mut authorizations = order.authorizations();
    while let Some(authorization) = authorizations.next().await {
        let mut authorization = authorization.map_err(|error| error.to_string())?;
        match authorization.status {
            AuthorizationStatus::Pending => {}
            // Let's Encrypt checked the name for this account in the last days.
            AuthorizationStatus::Valid => continue,
            status => return Err(format!("Let's Encrypt holds the name as {status:?}")),
        }
        let mut challenge = authorization
            .challenge(ChallengeType::Http01)
            .ok_or("Let's Encrypt offered no check over HTTP")?;
        let token = challenge.token.clone();
        caddy
            .answer(Challenge {
                host: host.to_owned(),
                token: token.clone(),
                key_authorization: challenge.key_authorization().as_str().to_owned(),
            })
            .await?;
        answered.push(token);
        challenge
            .set_ready()
            .await
            .map_err(|error| error.to_string())?;
    }

    match order
        .poll_ready(&RetryPolicy::new().timeout(ORDER_TIMEOUT))
        .await
    {
        Ok(OrderStatus::Ready) => Ok(()),
        Ok(_) => Err(why_refused(order).await),
        Err(error) => Err(error.to_string()),
    }
}

/// What Let's Encrypt found wrong when it checked the name, such as an A record that
/// points elsewhere.
async fn why_refused(order: &mut Order) -> String {
    let mut authorizations = order.authorizations();
    while let Some(Ok(mut authorization)) = authorizations.next().await {
        if let Ok(state) = authorization.refresh().await
            && let Some(problem) = state
                .challenges
                .iter()
                .find_map(|challenge| challenge.error.as_ref())
        {
            return problem
                .detail
                .clone()
                .unwrap_or_else(|| problem.to_string());
        }
    }
    "Let's Encrypt did not certify the name".to_owned()
}

/// The Let's Encrypt account kept in the folder, or a new one. It names no email address:
/// Let's Encrypt no longer writes about expiring certificates.
async fn account() -> Result<Account, String> {
    let path = folder().join(ACCOUNT);
    let builder = Account::builder().map_err(|error| error.to_string())?;
    if let Ok(saved) = std::fs::read(&path) {
        let credentials: AccountCredentials = serde_json::from_slice(&saved)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        return builder
            .from_credentials(credentials)
            .await
            .map_err(|error| error.to_string());
    }
    let (account, credentials) = builder
        .create(
            &NewAccount {
                contact: &[],
                // Let's Encrypt's subscriber agreement, which Caddy agrees to as well.
                terms_of_service_agreed: true,
                only_return_existing: false,
            },
            LetsEncrypt::Production.url().to_owned(),
            None,
        )
        .await
        .map_err(|error| error.to_string())?;
    let saved = serde_json::to_vec(&credentials).map_err(|error| error.to_string())?;
    write_private(&path, &saved)?;
    Ok(account)
}

/// Where the certificate and the account are kept.
fn folder() -> std::path::PathBuf {
    data_dir().join("mail-tls")
}

/// Reads a certificate chain and its key, in PEM, into what TLS needs.
fn parse(pem: &[u8]) -> Result<Certificate, String> {
    let chain = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    let (names, valid_from, valid_until) = {
        let leaf = chain.first().ok_or("There is no certificate")?;
        let (_, leaf) = X509Certificate::from_der(leaf).map_err(|error| error.to_string())?;
        let names = leaf
            .subject_alternative_name()
            .map_err(|error| error.to_string())?
            .map(|names| {
                names
                    .value
                    .general_names
                    .iter()
                    .filter_map(|name| match name {
                        GeneralName::DNSName(name) => Some((*name).to_owned()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let validity = leaf.validity();
        (
            names,
            validity.not_before.timestamp(),
            validity.not_after.timestamp(),
        )
    };
    let key = PrivateKeyDer::from_pem_slice(pem).map_err(|error| error.to_string())?;
    let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|error| error.to_string())?;
    Ok(Certificate {
        names,
        valid_from,
        valid_until,
        config: Arc::new(config),
    })
}

/// Writes `contents` to `path` so that only oxploy's user may read it, all at once: a
/// crash leaves the old file or the new one, never half of it.
fn write_private(path: &Path, contents: &[u8]) -> Result<(), String> {
    let fail = |error: std::io::Error| format!("{}: {error}", path.display());
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(fail)?;
    }
    let temporary = path.with_extension("tmp");
    let _ = std::fs::remove_file(&temporary);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temporary).map_err(fail)?;
    file.write_all(contents).map_err(fail)?;
    file.sync_all().map_err(fail)?;
    std::fs::rename(&temporary, path).map_err(fail)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A certificate for `host` that signs itself, for tests: what TLS needs to present it,
/// and the certificate for a client to trust.
#[cfg(test)]
pub(super) fn self_signed(host: &str) -> (TlsAcceptor, CertificateDer<'static>) {
    let made = rcgen::generate_simple_self_signed(vec![host.to_owned()]).unwrap();
    let pem = format!("{}{}", made.cert.pem(), made.signing_key.serialize_pem());
    let certificate = parse(pem.as_bytes()).unwrap();
    (
        TlsAcceptor::from(certificate.config),
        made.cert.der().clone(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_certificate_is_read_with_its_names_and_life() {
        let mut params =
            rcgen::CertificateParams::new(vec!["mail.example.com".to_owned()]).unwrap();
        params.not_before = rcgen::date_time_ymd(2026, 12, 1);
        params.not_after = rcgen::date_time_ymd(2027, 3, 1);
        let key = rcgen::KeyPair::generate().unwrap();
        let made = params.self_signed(&key).unwrap();
        let pem = format!("{}{}", made.pem(), key.serialize_pem());

        let certificate = parse(pem.as_bytes()).unwrap();
        assert!(certificate.covers("mail.example.com"));
        assert!(certificate.covers("Mail.Example.com"));
        assert!(!certificate.covers("example.com"));
        // 1 December 2026 to 1 March 2027 is 90 days: a new one comes after 60.
        assert_eq!(
            certificate.valid_until - certificate.valid_from,
            90 * 86_400
        );
        assert_eq!(certificate.renew_at(), certificate.valid_from + 60 * 86_400);

        assert!(
            parse(made.pem().as_bytes()).is_err(),
            "a certificate without its key is no use"
        );
    }

    #[test]
    fn keys_are_written_for_oxploy_alone() {
        let path = std::env::temp_dir().join(format!("oxploy-test-key-{}.pem", std::process::id()));
        write_private(&path, b"first").unwrap();
        write_private(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_file(&path).unwrap();
    }
}
