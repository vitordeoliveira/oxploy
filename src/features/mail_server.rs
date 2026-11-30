//! The mail server: once the super admin turns it on, this server receives and sends
//! email for the domains that projects add. This part is the server's own: the hostname
//! other mail servers know it by, and the DNS records that name needs.
//!
//! Every domain's MX record points to that one hostname, because an address has a single
//! PTR record: the name its reverse DNS gives, which receiving servers compare with the
//! name the sending server greets them with.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use hickory_resolver::TokioResolver;
use hickory_resolver::proto::rr::RData;
use tokio::net::TcpStream;
use toasty::Db;
use topcoat::{Result, context::Cx};

use super::domain;
use super::project::now;
use crate::db::db;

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
        Self::turn_off(cx).await?;
        let server = toasty::create!(MailServer {
            host,
            created_at: now(),
        })
        .exec(&mut db(cx))
        .await?;
        Ok(Ok(server))
    }

    /// Turns the mail server off, which forgets its hostname.
    pub async fn turn_off(cx: &Cx) -> Result<()> {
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
    reverse_of(reverse_name(address).await.as_deref(), host)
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
async fn reverse_name(address: Ipv4Addr) -> Option<String> {
    let resolver = TokioResolver::builder_tokio().ok()?.build().ok()?;
    let lookup = tokio::time::timeout(CHECK_TIMEOUT, resolver.reverse_lookup(IpAddr::V4(address)))
        .await
        .ok()?
        .ok()?;
    lookup.answers().iter().find_map(|record| match &record.data {
        RData::PTR(ptr) => Some(ptr.0.to_ascii()),
        _ => None,
    })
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
    use super::*;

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

    #[test]
    fn email_keeps_to_ipv4() {
        let public: Vec<IpAddr> = vec!["2a02:4780::1".parse().unwrap(), "203.0.114.7".parse().unwrap()];
        assert_eq!(address(&public), Some("203.0.114.7".parse().unwrap()));
        assert_eq!(address(&["2a02:4780::1".parse().unwrap()]), None);
    }
}
