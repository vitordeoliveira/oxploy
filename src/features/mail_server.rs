//! The mail server: once the super admin turns it on, this server receives and sends
//! email for the domains that projects add. This part is the server's own: the hostname
//! other mail servers know it by, and the DNS records that name needs.
//!
//! Every domain's MX record points to that one hostname, because an address has a single
//! PTR record: the name its reverse DNS gives, which receiving servers compare with the
//! name the sending server greets them with.
//!
//! Once it is on, it receives email: see [`receiver`]. Senders may encrypt it with the
//! certificate oxploy gets for the hostname: see [`certificate`]. Each message is checked
//! for who sent it: see [`authentication`].
//!
//! It sends email too: see [`sender`]. Each domain signs what it sends with a key of its
//! own, see [`dkim`], and publishes the records of [`records`]. A message that does not
//! reach someone gets a notice in the inbox it came from: see [`bounce`].
//!
//! The members of a mailbox get a copy of what it receives at their own address, and may
//! reply from there as the mailbox: see [`forward`].
//!
//! The DMARC reports that providers send about a domain are read as they arrive: see
//! [`dmarc`].
//!
//! Whoever runs the server may have it ask a blocklist about each sending server as it
//! connects: see [`blocklist`].
//!
//! The records are checked at the DNS servers in charge of each name, not through this
//! server's resolver. A resolver keeps an answer for as long as its TTL says, a day for
//! many PTR records, and keeps "no such name" too, for half an hour at Cloudflare: asked
//! before a record was made, it would go on saying it is missing.
//!
//! Every lookup asks one DNS server at a time: see [`resolver`].

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use hickory_resolver::TokioResolver;
use hickory_resolver::config::{NameServerConfig, ResolverConfig, ResolverOpts};
use mail_auth::MessageAuthenticator;
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::proto::rr::{Name, RData, RecordType};
use tokio::net::TcpStream;
use toasty::Db;
use topcoat::{Result, context::Cx};

use self::dkim::DkimKey;
use super::domain::{self, Resolution};
use super::project::now;
use crate::db::db;

pub mod authentication;
pub mod blocklist;
pub mod bounce;
pub mod certificate;
mod client;
pub mod compose;
pub mod content;
pub mod dkim;
pub mod dmarc;
pub mod forward;
pub mod receiver;
pub mod records;
pub mod sender;
mod smtp;
mod store;

/// How long a DNS lookup, or a connection to another mail server, may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// A mail server that answers on port 25 to anyone whose provider lets email out:
/// Gmail's.
const PROBE: (&str, u16) = ("gmail-smtp-in.l.google.com", 25);

/// The mail server, once the super admin turned it on. There is at most one.
#[derive(Debug, toasty::Model)]
pub struct MailServer {
    #[key]
    #[auto]
    pub id: u64,

    /// The hostname other mail servers know this one by, in lowercase, such as
    /// `mail.example.com`. Its A record points to this server, the PTR record of the
    /// server's address points back to it, and every domain's MX record points to it.
    pub host: String,

    /// When it was turned on, in seconds since the Unix epoch.
    pub created_at: i64,

    /// The zone of the blocklist each sending server's address is looked up in as it
    /// connects, such as `zen.spamhaus.org`, or `None` while none is: see [`blocklist`].
    pub blocklist: Option<String>,

    /// Whether a sending server the blocklist lists is refused as it connects, rather
    /// than its messages kept as spam. `None` counts as not.
    pub blocklist_refuses: Option<bool>,

    /// Whether an address on the suppression list holds only for the organization whose
    /// message bounced, rather than for the whole server: see
    /// [`suppression`](crate::features::suppression). `None` counts as not.
    pub suppression_per_organization: Option<bool>,
}

impl MailServer {
    /// Returns the mail server, if it is turned on.
    pub async fn get_in(db: &Db) -> toasty::Result<Option<MailServer>> {
        MailServer::all().first().exec(&mut db.clone()).await
    }

    /// Turns the mail server on with `host`. Returns what is wrong instead, if it is not
    /// a hostname.
    pub async fn turn_on(cx: &Cx, host: &str) -> Result<Result<MailServer, String>> {
        let Some(host) = domain::normalize_host(host) else {
            return Ok(Err(format!("{} is not a hostname, such as mail.example.com", host.trim())));
        };
        // A new hostname keeps the blocklist and the suppression list's scope it had.
        let before = Self::get_in(&db(cx)).await?;
        Self::turn_off(cx).await?;
        let mut server = toasty::create!(MailServer {
            host,
            created_at: now(),
        })
        .exec(&mut db(cx))
        .await?;
        if let Some(before) = before {
            server
                .update()
                .blocklist(before.blocklist)
                .blocklist_refuses(before.blocklist_refuses)
                .suppression_per_organization(before.suppression_per_organization)
                .exec(&mut db(cx))
                .await?;
        }
        Ok(Ok(server))
    }

    /// Has the server ask the blocklist of `zone` about each sending server, or none
    /// when it is empty, and refuse those it lists when `refuses`, rather than keep their
    /// messages as spam. Returns what is wrong instead, changing nothing, when `zone` is
    /// not one.
    pub async fn set_blocklist(
        &mut self,
        db: &Db,
        zone: &str,
        refuses: bool,
    ) -> toasty::Result<std::result::Result<(), String>> {
        let zone = match blocklist::zone(zone) {
            Ok(zone) => zone,
            Err(problem) => return Ok(Err(problem)),
        };
        let refuses = zone.is_some() && refuses;
        self.update()
            .blocklist(zone)
            .blocklist_refuses(Some(refuses))
            .exec(&mut db.clone())
            .await?;
        Ok(Ok(()))
    }

    /// Whether a sending server the blocklist lists is refused as it connects.
    pub fn refuses_listed(&self) -> bool {
        self.blocklist_refuses == Some(true)
    }

    /// Whether an address on the suppression list holds only for the organization whose
    /// message bounced.
    pub fn suppresses_per_organization(&self) -> bool {
        self.suppression_per_organization == Some(true)
    }

    /// Has an address on the suppression list hold only for the organization whose
    /// message bounced when `per_organization`, or for the whole server.
    pub async fn set_suppression_scope(&mut self, db: &Db, per_organization: bool) -> toasty::Result<()> {
        self.update()
            .suppression_per_organization(Some(per_organization))
            .exec(&mut db.clone())
            .await
    }

    /// Turns the mail server off, which forgets its hostname and the DKIM key of it.
    pub async fn turn_off(cx: &Cx) -> Result<()> {
        for server in MailServer::all().exec(&mut db(cx)).await? {
            DkimKey::forget(&db(cx), &server.host).await?;
        }
        MailServer::all().delete().exec(&mut db(cx)).await?;
        Ok(())
    }
}

/// The address this server receives and sends email at: the first of its public IPv4
/// addresses. Email over IPv6 needs a PTR record of its own, which providers rarely let
/// one set, so the mail server keeps to IPv4. `None` when the server has none, as on a
/// laptop or behind NAT without `OXPLOY_PUBLIC_IP`.
pub fn address(public_ips: &[IpAddr]) -> Option<Ipv4Addr> {
    domain::generated_address(public_ips)
}

/// Looks up the A records of `host` and compares them with this server's `address`.
pub async fn a_record(host: &str, address: Ipv4Addr) -> Resolution {
    let Ok(name) = Name::from_ascii(format!("{host}.")) else {
        return Resolution::Nowhere;
    };
    let found = lookup(name, RecordType::A)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|data| match data {
            RData::A(a) => Some(IpAddr::V4(a.0)),
            _ => None,
        })
        .collect();
    domain::resolution_of(found, &[IpAddr::V4(address)])
}

/// Where the PTR record of the server's address points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reverse {
    /// To the mail server's hostname.
    Host,
    /// To another name, often one the provider gave the server.
    Other(String),
    /// Nowhere: the address has no PTR record, or the lookup failed.
    Missing,
}

/// Looks up the PTR record of `address` and compares it with `host`.
pub async fn reverse(address: Ipv4Addr, host: &str) -> Reverse {
    reverse_of(reverse_name(IpAddr::V4(address)).await.as_deref(), host)
}

/// Compares the name the reverse DNS gave, if any, with `host`.
fn reverse_of(found: Option<&str>, host: &str) -> Reverse {
    match found.map(bare_name) {
        None => Reverse::Missing,
        Some(name) if name == host => Reverse::Host,
        Some(name) => Reverse::Other(name),
    }
}

/// The name the reverse DNS of `address` gives. `None` when it gives none, or the
/// lookup fails or takes too long.
pub(crate) async fn reverse_name(address: IpAddr) -> Option<String> {
    lookup(Name::from(address), RecordType::PTR)
        .await
        .unwrap_or_default()
        .into_iter()
        .find_map(|data| match data {
            RData::PTR(ptr) => Some(ptr.0.to_ascii()),
            _ => None,
        })
}

/// Where a domain's email goes, by its MX records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mx {
    /// One of them points to the mail server's hostname.
    Here,
    /// They point elsewhere, the one tried first first.
    Elsewhere(Vec<String>),
    /// The domain has none.
    Missing,
    /// The DNS did not answer in time.
    Unknown,
}

/// Looks up the MX records of `domain` and compares them with `host`, the mail server's
/// hostname.
pub async fn mx(domain: &str, host: &str) -> Mx {
    // An address literal, as in `oi@[192.0.2.1]`, names no domain.
    let Some(Ok(name)) = domain::normalize_host(&bare_name(domain)).map(|domain| Name::from_ascii(format!("{domain}."))) else {
        return Mx::Missing;
    };
    let Some(found) = lookup(name, RecordType::MX).await else {
        return Mx::Unknown;
    };
    let mut exchanges: Vec<(u16, String)> = found
        .iter()
        .filter_map(|data| match data {
            RData::MX(mx) => Some((mx.preference, bare_name(&mx.exchange.to_ascii()))),
            _ => None,
        })
        .collect();
    if exchanges.is_empty() {
        return Mx::Missing;
    }
    if exchanges.iter().any(|(_, exchange)| exchange == host) {
        return Mx::Here;
    }
    exchanges.sort();
    Mx::Elsewhere(exchanges.into_iter().map(|(_, exchange)| exchange).collect())
}

/// This server's resolver, asking one DNS server at a time, or why it cannot be made.
///
/// hickory asks two at once by default. An answer too big for UDP, such as the TXT records
/// of apple.com, comes back cut short from both, and the second one makes it give up
/// rather than ask again over TCP, so the lookup fails. The SPF check of such a domain
/// then ends in `temperror`, and its DMARC policy is never applied.
pub(crate) fn resolver() -> std::result::Result<TokioResolver, String> {
    let mut builder = TokioResolver::builder_tokio().map_err(|error| error.to_string())?;
    one_at_a_time(builder.options_mut());
    builder.build().map_err(|error| error.to_string())
}

/// What checks who sent a message, through this server's resolver as [`resolver`] sets
/// it, or why it cannot be made.
pub(crate) fn authenticator() -> std::result::Result<MessageAuthenticator, String> {
    let (config, mut options) =
        hickory_resolver::system_conf::read_system_conf().map_err(|error| error.to_string())?;
    one_at_a_time(&mut options);
    MessageAuthenticator::new(config, options).map_err(|error| error.to_string())
}

/// Has a resolver ask one DNS server at a time: see [`resolver`].
fn one_at_a_time(options: &mut ResolverOpts) {
    options.num_concurrent_reqs = 1;
}

/// The records of type `kind` at `name`, asked of the DNS servers in charge of it, so
/// the answer is what they hold now. When those cannot be found or reached, this
/// server's own resolver answers instead. Empty when the name has none, and `None` when
/// neither answers in time.
async fn lookup(name: Name, kind: RecordType) -> Option<Vec<RData>> {
    let system = resolver().ok()?;
    let servers = servers_in_charge(&system, &name).await;
    if let Some(authoritative) = resolver_asking(&servers) {
        match tokio::time::timeout(CHECK_TIMEOUT, authoritative.lookup(name.clone(), kind)).await {
            Ok(Ok(found)) => return Some(records(found.answers())),
            Ok(Err(error)) if error.is_no_records_found() => return Some(Vec::new()),
            _ => {}
        }
    }
    match tokio::time::timeout(CHECK_TIMEOUT, system.lookup(name, kind)).await {
        Ok(Ok(found)) => Some(records(found.answers())),
        Ok(Err(error)) if error.is_no_records_found() => Some(Vec::new()),
        _ => None,
    }
}

/// The IPv4 addresses of the DNS servers in charge of the zone `name` is in: those of
/// the closest name with NS records, from `name` itself up to the domain under the top
/// level. They are looked up through `system`, since a zone's servers rarely change.
/// The server reaches the internet over IPv4 only, so their IPv6 addresses are left out.
async fn servers_in_charge(system: &TokioResolver, name: &Name) -> Vec<IpAddr> {
    let mut zone = name.clone();
    while zone.num_labels() >= 2 {
        if let Ok(Ok(found)) = tokio::time::timeout(CHECK_TIMEOUT, system.ns_lookup(zone.clone())).await {
            let mut addresses = Vec::new();
            for data in records(found.answers()) {
                let RData::NS(server) = data else { continue };
                if let Ok(Ok(found)) = tokio::time::timeout(CHECK_TIMEOUT, system.ipv4_lookup(server.0)).await {
                    addresses.extend(records(found.answers()).into_iter().filter_map(|data| match data {
                        RData::A(a) => Some(IpAddr::V4(a.0)),
                        _ => None,
                    }));
                }
            }
            if !addresses.is_empty() {
                return addresses;
            }
        }
        zone = zone.base_name();
    }
    Vec::new()
}

/// A resolver that asks only `servers`, and only for what they hold themselves.
/// `None` when there are none.
fn resolver_asking(servers: &[IpAddr]) -> Option<TokioResolver> {
    if servers.is_empty() {
        return None;
    }
    let config = ResolverConfig::from_name_servers(
        servers.iter().map(|server| NameServerConfig::udp_and_tcp(*server)).collect(),
    );
    let mut builder = TokioResolver::builder_with_config(config, TokioRuntimeProvider::default());
    builder.options_mut().recursion_desired = false;
    one_at_a_time(builder.options_mut());
    builder.build().ok()
}

/// The data of DNS records.
fn records(answers: &[hickory_resolver::proto::rr::Record]) -> Vec<RData> {
    answers.iter().map(|record| record.data.clone()).collect()
}

/// A DNS name in lowercase and without the dot that ends a fully qualified one.
fn bare_name(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

/// Whether this server reaches other mail servers on port 25. Many providers block it
/// on new servers, to keep spam in, and open it when asked.
pub async fn port_25_open() -> bool {
    matches!(
        tokio::time::timeout(CHECK_TIMEOUT, TcpStream::connect(PROBE)).await,
        Ok(Ok(_))
    )
}

#[cfg(test)]
mod tests {
    use topcoat::context::CxTestBuilder;

    use super::*;
    use crate::db::TestDb;

    #[tokio::test]
    async fn the_blocklist_is_off_until_picked_and_kept_with_a_new_hostname() {
        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let mut server = MailServer::turn_on(&cx, "mail.example.com").await.unwrap().unwrap();
        assert_eq!((server.blocklist.clone(), server.refuses_listed()), (None, false));

        server.set_blocklist(&test.db, " Zen.Spamhaus.org. ", true).await.unwrap().unwrap();
        let found = MailServer::get_in(&test.db).await.unwrap().unwrap();
        assert_eq!((found.blocklist.as_deref(), found.refuses_listed()), (Some("zen.spamhaus.org"), true));
        assert!(server.set_blocklist(&test.db, "not a zone", false).await.unwrap().is_err());

        // A new hostname keeps it, and an empty zone turns it off, refusing nothing.
        let mut server = MailServer::turn_on(&cx, "mx.example.com").await.unwrap().unwrap();
        assert_eq!(server.blocklist.as_deref(), Some("zen.spamhaus.org"));
        server.set_blocklist(&test.db, "", true).await.unwrap().unwrap();
        let found = MailServer::get_in(&test.db).await.unwrap().unwrap();
        assert_eq!((found.blocklist.clone(), found.refuses_listed()), (None, false));
    }

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn an_answer_too_big_for_udp_is_asked_again_over_tcp() {
        // apple.com has TXT records of some 2 KB, more than a UDP answer holds.
        let found = authenticator().unwrap().txt_raw_lookup("apple.com").await;
        assert!(found.is_ok_and(|text| text.len() > 1232));
        let found = resolver().unwrap().txt_lookup("apple.com.").await.unwrap();
        assert!(found.answers().len() > 10);
    }

    #[test]
    fn the_reverse_name_is_compared_without_its_dot_or_case() {
        let host = "mail.example.com";
        assert_eq!(reverse_of(Some("mail.example.com."), host), Reverse::Host);
        assert_eq!(reverse_of(Some("Mail.Example.com"), host), Reverse::Host);
        assert_eq!(
            reverse_of(Some("srv639442.hstgr.cloud."), host),
            Reverse::Other("srv639442.hstgr.cloud".to_owned())
        );
        assert_eq!(reverse_of(None, host), Reverse::Missing);
    }

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn the_ptr_record_of_an_address_is_looked_up() {
        assert_eq!(reverse(Ipv4Addr::new(8, 8, 8, 8), "dns.google").await, Reverse::Host);
    }

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn the_a_record_of_a_host_is_looked_up() {
        assert_eq!(a_record("dns.google", Ipv4Addr::new(8, 8, 8, 8)).await, Resolution::Here);
        assert!(matches!(
            a_record("dns.google", Ipv4Addr::new(203, 0, 113, 7)).await,
            Resolution::Elsewhere(_)
        ));
        assert_eq!(
            a_record("no-such-name.oxploy.invalid", Ipv4Addr::new(8, 8, 8, 8)).await,
            Resolution::Nowhere
        );
    }

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn the_mx_records_of_a_domain_are_looked_up() {
        assert_eq!(mx("gmail.com", "gmail-smtp-in.l.google.com").await, Mx::Here);
        assert_eq!(mx("Gmail.com.", "gmail-smtp-in.l.google.com").await, Mx::Here);
        let Mx::Elsewhere(exchanges) = mx("gmail.com", "mail.example.com").await else {
            panic!("gmail.com's email goes to Gmail");
        };
        assert_eq!(exchanges[0], "gmail-smtp-in.l.google.com", "the one tried first, first");
        assert_eq!(mx("no-such-name.oxploy.invalid", "mail.example.com").await, Mx::Missing);
        assert_eq!(mx("[192.0.2.1]", "mail.example.com").await, Mx::Missing);
    }

    #[test]
    fn email_keeps_to_ipv4() {
        let public: Vec<IpAddr> = vec!["2a02:4780::1".parse().unwrap(), "203.0.114.7".parse().unwrap()];
        assert_eq!(address(&public), Some("203.0.114.7".parse().unwrap()));
        assert_eq!(address(&["2a02:4780::1".parse().unwrap()]), None);
    }
}
