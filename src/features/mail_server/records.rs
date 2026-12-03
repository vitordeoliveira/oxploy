//! The DNS records a domain needs for its email to leave this server and be believed,
//! each a TXT record, and what its DNS holds now:
//!
//! - SPF, at the domain: the servers that may send its email. It names this one by its
//!   hostname, so a new address only needs the hostname's A record changed.
//! - DKIM, at `oxploy._domainkey.<domain>`: the public half of the domain's key, which
//!   checks the signature on each message. See [`dkim`](super::dkim).
//! - DMARC, at `_dmarc.<domain>`: what a receiving server does with a message that passes
//!   neither, and where it reports on them. It starts at `p=none`, which only reports.
//!
//! A domain sends only once its DKIM record holds its key: that proves the domain is
//! whoever adds it to an organization, since anyone could type it there. SPF and DMARC
//! are up to the domain, and the page says what they lack.
//!
//! Each is looked up at the DNS servers in charge of the name, as the mail server's
//! records are, so a change shows at once.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use hickory_resolver::proto::rr::{Name, RData, RecordType};
use mail_auth::dns::TxtRecordParser;
use mail_auth::spf::SpfRecord;
use mail_auth::spf::verify::SpfParameters;
use mail_auth::{
    DnsCache, MessageAuthenticator, NoCache, Parameters, ResolverCache, SpfResult, TxtRecord,
};

use super::dkim::DkimKey;
use super::lookup;

/// The SPF record of a domain sending from the mail server at `host`.
pub fn spf_value(host: &str) -> String {
    format!("v=spf1 a:{host} ~all")
}

/// Where a domain's DMARC record goes.
pub fn dmarc_name(domain: &str) -> String {
    format!("_dmarc.{domain}")
}

/// The DMARC record of `domain`: it asks for nothing to be refused yet, and for the
/// daily reports of receiving servers, such as Gmail's, to go to its postmaster.
pub fn dmarc_value(domain: &str) -> String {
    format!("v=DMARC1; p=none; rua=mailto:postmaster@{domain}")
}

/// What a domain's SPF record says of this server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Spf {
    /// It lets this server's address send for the domain.
    Passes,
    /// It does not, with the record as it is.
    Fails(String),
    /// The domain has none.
    Missing,
    /// It has more than one, which RFC 7208 makes an error for every receiving server.
    Several,
    /// The DNS did not answer in time.
    Unknown,
}

/// Whether the DKIM record of a domain holds its key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dkim {
    Matches,
    /// It holds another key, such as one from before the domain was added again.
    Other,
    Missing,
    Unknown,
}

/// The DMARC record of a domain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dmarc {
    /// It has one, asking for this: `none`, `quarantine` or `reject`.
    Policy(String),
    Missing,
    Unknown,
}

/// Looks up the SPF record of `domain`, and checks whether it lets `address`, the mail
/// server's, send for it, as a receiving server would.
pub async fn spf(domain: &str, address: Ipv4Addr, host: &str) -> Spf {
    let Some(found) = txt(domain).await else {
        return Spf::Unknown;
    };
    let records: Vec<String> = found.into_iter().filter(|record| is_spf(record)).collect();
    let record = match records.as_slice() {
        [] => return Spf::Missing,
        [record] => record.clone(),
        _ => return Spf::Several,
    };
    let Ok(parsed) = SpfRecord::parse(record.as_bytes()) else {
        return Spf::Fails(record);
    };
    let Ok(authenticator) = MessageAuthenticator::new_system_conf() else {
        return Spf::Unknown;
    };
    // The record just found, rather than what the resolver may have kept from before.
    // What it points to, such as the A record of the hostname, comes from the resolver.
    let fresh = Known::txt(format!("{domain}."), TxtRecord::Spf(Arc::new(parsed)));
    let sender = format!("postmaster@{domain}");
    let checked = authenticator
        .verify_spf(
            Parameters::new(SpfParameters::mail_from(
                IpAddr::V4(address),
                host,
                host,
                &sender,
            ))
            .with_cache(&fresh),
        )
        .await;
    match checked.result() {
        SpfResult::Pass => Spf::Passes,
        SpfResult::TempError => Spf::Unknown,
        _ => Spf::Fails(record),
    }
}

/// Looks up the DKIM record of `key`'s domain and compares it with the key.
pub async fn dkim(key: &DkimKey) -> Dkim {
    let Some(found) = txt(&key.name()).await else {
        return Dkim::Unknown;
    };
    let keys: Vec<String> = found
        .iter()
        .filter_map(|record| tag_value(record, "p"))
        .map(|published| published.split_whitespace().collect())
        .collect();
    if keys.contains(&key.public_key) {
        Dkim::Matches
    } else if keys.is_empty() {
        Dkim::Missing
    } else {
        Dkim::Other
    }
}

/// What the DKIM record of `key`'s domain held when it was last looked up, looking it up
/// again once that is older than a few minutes for one that held the key, and than a few
/// seconds for one that did not, so that a record just published shows soon. For the
/// pages that show whether a mailbox may send; sending itself looks it up each time.
pub async fn dkim_recent(key: &DkimKey) -> Dkim {
    static SEEN: LazyLock<Mutex<HashMap<String, (Instant, Dkim)>>> = LazyLock::new(Mutex::default);
    let id = format!("{} {}", key.name(), key.public_key);
    let fresh = |(at, dkim): &(Instant, Dkim)| {
        let lasts = if *dkim == Dkim::Matches { MATCHES_FOR } else { OTHERWISE_FOR };
        at.elapsed() < lasts
    };
    let seen = SEEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(&id).cloned();
    if let Some(seen) = seen.filter(fresh) {
        return seen.1;
    }
    let dkim = dkim(key).await;
    SEEN.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(id, (Instant::now(), dkim.clone()));
    dkim
}

/// How long [`dkim_recent`] trusts a record that held the key, and one that did not.
const MATCHES_FOR: Duration = Duration::from_secs(300);
const OTHERWISE_FOR: Duration = Duration::from_secs(15);

/// Looks up the DMARC record of `domain`.
pub async fn dmarc(domain: &str) -> Dmarc {
    let Some(found) = txt(&dmarc_name(domain)).await else {
        return Dmarc::Unknown;
    };
    found
        .iter()
        .find(|record| {
            tag_value(record, "v").is_some_and(|version| version.eq_ignore_ascii_case("DMARC1"))
        })
        .map(|record| {
            Dmarc::Policy(
                tag_value(record, "p")
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
            )
        })
        .unwrap_or(Dmarc::Missing)
}

/// The TXT records at `name`, each with its strings joined: a record longer than 255
/// characters, such as a DKIM key, is split into several. Empty when it has none, and
/// `None` when the DNS did not answer in time.
async fn txt(name: &str) -> Option<Vec<String>> {
    let Ok(name) = Name::from_ascii(format!("{}.", name.trim_end_matches('.'))) else {
        return Some(Vec::new());
    };
    let found = lookup(name, RecordType::TXT).await?;
    Some(
        found
            .into_iter()
            .filter_map(|data| match data {
                RData::TXT(txt) => Some(
                    txt.txt_data
                        .iter()
                        .map(|part| String::from_utf8_lossy(part))
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect(),
    )
}

/// Whether `record` is an SPF record, which starts with `v=spf1` followed by a space or
/// nothing, in any case.
fn is_spf(record: &str) -> bool {
    let record = record.trim_start();
    record.len() >= 6
        && record[..6].eq_ignore_ascii_case("v=spf1")
        && record[6..].chars().next().is_none_or(char::is_whitespace)
}

/// The value of `tag` in a record of `tag=value` pairs separated by semicolons, as DKIM
/// and DMARC records are written.
fn tag_value<'a>(record: &'a str, tag: &str) -> Option<&'a str> {
    record.split(';').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        name.trim().eq_ignore_ascii_case(tag).then(|| value.trim())
    })
}

/// DNS answers known already, for mail-auth to use before asking the resolver: TXT
/// records only.
pub(super) struct Known(HashMap<Box<str>, TxtRecord>);

impl Known {
    /// The TXT record of `name`, a fully qualified name ending with a dot.
    pub(super) fn txt(name: String, record: TxtRecord) -> Known {
        Known(HashMap::from([(name.into_boxed_str(), record)]))
    }
}

impl ResolverCache<Box<str>, TxtRecord> for Known {
    fn get<Q>(&self, name: &Q) -> Option<TxtRecord>
    where
        Box<str>: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.0.get(name).cloned()
    }

    fn remove<Q>(&self, _: &Q) -> Option<TxtRecord>
    where
        Box<str>: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        None
    }

    fn insert(&self, _: Box<str>, _: TxtRecord, _: Instant) {}
}

impl DnsCache for Known {
    type Txt = Known;
    type Mx = NoCache;
    type Ipv4 = NoCache;
    type Ipv6 = NoCache;
    type Ptr = NoCache;

    fn txt(&self) -> Option<&Self::Txt> {
        Some(self)
    }
    fn mx(&self) -> Option<&Self::Mx> {
        None
    }
    fn ipv4(&self) -> Option<&Self::Ipv4> {
        None
    }
    fn ipv6(&self) -> Option<&Self::Ipv6> {
        None
    }
    fn ptr(&self) -> Option<&Self::Ptr> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_records_are_read_as_receiving_servers_read_them() {
        assert!(is_spf("v=spf1 a:mail.example.com ~all"));
        assert!(is_spf("V=SPF1 -all"));
        assert!(is_spf("v=spf1"));
        assert!(!is_spf("v=spf10 -all"));
        assert!(!is_spf("google-site-verification=abc"));

        let key = "v=DKIM1; k=rsa;\tp=MIIB IjAN";
        assert_eq!(tag_value(key, "p"), Some("MIIB IjAN"));
        assert_eq!(tag_value(key, "K"), Some("rsa"));
        assert_eq!(tag_value("v=DMARC1;p=reject", "p"), Some("reject"));
        assert_eq!(tag_value("v=DMARC1", "p"), None);
    }

    #[test]
    fn the_records_to_publish_name_the_mail_server_and_the_postmaster() {
        assert_eq!(
            spf_value("mail.example.com"),
            "v=spf1 a:mail.example.com ~all"
        );
        assert_eq!(dmarc_name("example.com"), "_dmarc.example.com");
        assert_eq!(
            dmarc_value("example.com"),
            "v=DMARC1; p=none; rua=mailto:postmaster@example.com"
        );
    }

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn the_records_of_a_domain_are_looked_up() {
        // Gmail's own: an SPF record that names Google's servers, and DMARC.
        assert!(matches!(
            spf(
                "gmail.com",
                Ipv4Addr::new(203, 0, 113, 7),
                "mail.example.com"
            )
            .await,
            Spf::Fails(_)
        ));
        assert_eq!(
            spf(
                "gmail.com",
                Ipv4Addr::new(209, 85, 220, 41),
                "mail.example.com"
            )
            .await,
            Spf::Passes
        );
        assert!(matches!(dmarc("gmail.com").await, Dmarc::Policy(_)));
        assert_eq!(dmarc("no-such-name.oxploy.invalid").await, Dmarc::Missing);
    }
}
