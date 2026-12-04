//! A blocklist of the addresses that send spam, a DNSBL such as Spamhaus ZEN, which the
//! mail server may ask about each sending server as it connects, before it sends
//! anything.
//!
//! The question is a DNS lookup: the address with its numbers reversed, under the list's
//! zone, so `203.0.113.9` is asked as `9.113.0.203.zen.spamhaus.org`. No such name means
//! it is not listed. An address in `127.0.0.0/8` means it is, and the address says why:
//! Spamhaus answers `127.0.0.4` for an infected machine. Every list also answers for
//! `127.0.0.2`, its test entry, and for no `127.0.0.1`, as RFC 5782 asks, which tells
//! whether it answers this server at all.
//!
//! It is off until whoever runs the server picks a list, since each has terms of use of
//! its own, which they accept by turning it on. Spamhaus's free public mirrors are for
//! non-commercial use only, and refuse lookups that come through public resolvers such
//! as 1.1.1.1 and 8.8.8.8; a company uses its Data Query Service, whose zone names the
//! key it gives, such as `<key>.zen.dq.spamhaus.net`.
//!
//! A listed sender's messages go to spam, or the sender is refused as it connects, as
//! the server is set. An answer that is not a listing, such as the error codes Spamhaus
//! gives a lookup it refuses, or a lookup that fails, counts as not listed, so that a
//! list gone wrong loses no email.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use hickory_resolver::TokioResolver;
use hickory_resolver::proto::rr::RData;

/// Spamhaus's free public mirror, which combines its lists of spam sources, infected
/// machines and addresses that should not send email directly.
pub const SPAMHAUS: &str = "zen.spamhaus.org";

/// The end of a zone of Spamhaus's Data Query Service, after the key it gives.
const SPAMHAUS_DQS: &str = ".zen.dq.spamhaus.net";

/// The address every list keeps listed, to test it, as RFC 5782 asks.
const TEST_ENTRY: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

/// The address no list lists, as RFC 5782 asks.
const NEVER_LISTED: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);

/// How long a lookup may take. The sending server waits for its greeting meanwhile.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// What a list said of an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    NotListed,
    /// Listed, with the codes it answered, each saying why.
    Listed(Vec<Ipv4Addr>),
    /// The list did not say, for the reason given: an error code, an answer that is not
    /// a listing, or a lookup that failed.
    Unknown(String),
}

/// `typed` as the zone of a list, in lowercase and without a dot at its end, or `None`
/// when it is empty, which turns the list off. Returns what is wrong instead when it is
/// not a DNS name.
pub fn zone(typed: &str) -> Result<Option<String>, String> {
    let typed = typed.trim().trim_end_matches('.');
    if typed.is_empty() {
        return Ok(None);
    }
    crate::features::domain::normalize_host(typed)
        .filter(|zone| !zone.contains('/'))
        .map(Some)
        .ok_or_else(|| format!("{typed} is not a zone, such as {SPAMHAUS}"))
}

/// The list of `zone` as people know it, without the key a Data Query Service zone
/// holds, which is not shown.
pub fn name(zone: &str) -> String {
    if zone == SPAMHAUS {
        "Spamhaus ZEN".to_owned()
    } else if zone.ends_with(SPAMHAUS_DQS) {
        "Spamhaus ZEN (Data Query Service)".to_owned()
    } else {
        zone.to_owned()
    }
}

/// Whether `zone` is one of Spamhaus's, whose codes [`why`] names.
fn is_spamhaus(zone: &str) -> bool {
    zone == SPAMHAUS || zone.ends_with(SPAMHAUS_DQS)
}

/// Why an address is listed in `zone`, from the codes it answered.
pub fn why(zone: &str, codes: &[Ipv4Addr]) -> String {
    let list = name(zone);
    if is_spamhaus(zone) {
        let mut reasons: Vec<&str> = codes
            .iter()
            .filter_map(|code| match code.octets()[3] {
                2 | 9 => Some("a known spam source (SBL)"),
                3 => Some("a source of low-reputation email (CSS)"),
                4..=7 => Some("an infected machine (XBL)"),
                10 | 11 => Some("an address that should not send email directly (PBL)"),
                _ => None,
            })
            .collect();
        reasons.dedup();
        if !reasons.is_empty() {
            return format!("Listed in {list} as {}", reasons.join(" and "));
        }
    }
    let codes: Vec<String> = codes.iter().map(ToString::to_string).collect();
    format!("Listed in {list} ({})", codes.join(", "))
}

/// What the greeting says to a sender at `peer` that `zone` lists with `codes`, refused
/// as it connects.
pub fn refusal(zone: &str, peer: IpAddr, codes: &[Ipv4Addr]) -> String {
    let listed = why(zone, codes).replacen("Listed", "is listed", 1);
    let look_up = if is_spamhaus(zone) { " See https://check.spamhaus.org" } else { "" };
    format!("{peer} {listed}, so email from it is not accepted here.{look_up}")
}

/// What the answer to a lookup means: `found` holds the addresses it answered, or `None`
/// for no such name.
pub fn read(found: Option<&[Ipv4Addr]>) -> Answer {
    let Some(found) = found else {
        return Answer::NotListed;
    };
    let listed: Vec<Ipv4Addr> = found
        .iter()
        .copied()
        .filter(|code| matches!(code.octets(), [127, 0, 0, last] if last >= 2))
        .collect();
    if !listed.is_empty() {
        return Answer::Listed(listed);
    }
    Answer::Unknown(match found.first().map(Ipv4Addr::octets) {
        Some([127, 255, 255, 252]) => "The list says its zone is written wrong".to_owned(),
        Some([127, 255, 255, 254]) => {
            "The list refuses lookups through this server's DNS resolver, as Spamhaus does those through public resolvers".to_owned()
        }
        Some([127, 255, 255, 255]) => "The list says this server asks it too often".to_owned(),
        Some(_) => format!(
            "The list answered {}, which is not a listing",
            found.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
        ),
        None => "The list answered nothing".to_owned(),
    })
}

/// What `zone` says of `address`, asked through `resolver`. Only IPv4 addresses are
/// looked up: this server reaches the internet over IPv4 alone.
pub async fn look_up(resolver: &TokioResolver, zone: &str, address: IpAddr) -> Answer {
    let IpAddr::V4(address) = address else {
        return Answer::NotListed;
    };
    let [a, b, c, d] = address.octets();
    let name = format!("{d}.{c}.{b}.{a}.{zone}.");
    match tokio::time::timeout(LOOKUP_TIMEOUT, resolver.ipv4_lookup(name)).await {
        Ok(Ok(found)) => {
            let addresses: Vec<Ipv4Addr> = found
                .answers()
                .iter()
                .filter_map(|record| match &record.data {
                    RData::A(a) => Some(a.0),
                    _ => None,
                })
                .collect();
            read(Some(&addresses))
        }
        Ok(Err(error)) if error.is_no_records_found() => read(None),
        Ok(Err(error)) => Answer::Unknown(format!("The DNS did not answer: {error}")),
        Err(_) => Answer::Unknown("The DNS took too long to answer".to_owned()),
    }
}

/// Whether `zone` answers this server, in time, both ways: it lists its test entry, and
/// says in time that it does not list `127.0.0.1`. Otherwise every connection would wait
/// for an answer that does not come. `Ok` when it does, and why not otherwise.
pub async fn test(resolver: &TokioResolver, zone: &str) -> Result<(), String> {
    match look_up(resolver, zone, IpAddr::V4(TEST_ENTRY)).await {
        Answer::Listed(_) => {}
        Answer::NotListed => {
            return Err(format!(
                "The list does not list its test entry {TEST_ENTRY}, as every list should: check the zone, or the list refuses this server's DNS resolver"
            ));
        }
        Answer::Unknown(why) => return Err(why),
    }
    match look_up(resolver, zone, IpAddr::V4(NEVER_LISTED)).await {
        Answer::NotListed => Ok(()),
        Answer::Listed(_) => Err(format!(
            "The list lists {NEVER_LISTED}, which no list should: the zone answers every address, so check it"
        )),
        Answer::Unknown(why) => Err(format!(
            "The list lists its test entry, but saying an address is not listed fails: {why}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(last: &[u8]) -> Vec<Ipv4Addr> {
        last.iter().map(|last| Ipv4Addr::new(127, 0, 0, *last)).collect()
    }

    #[test]
    fn only_a_listing_counts_as_one() {
        assert_eq!(read(None), Answer::NotListed);
        assert_eq!(read(Some(&codes(&[4, 10]))), Answer::Listed(codes(&[4, 10])));
        // Spamhaus's error codes, and answers outside 127.0.0.2 and up, are no listing.
        for error in [[127, 255, 255, 252], [127, 255, 255, 254], [127, 255, 255, 255], [127, 0, 0, 1], [192, 0, 2, 1]] {
            let answer = read(Some(&[Ipv4Addr::from(error)]));
            assert!(matches!(answer, Answer::Unknown(_)), "{error:?}: {answer:?}");
        }
        assert!(matches!(read(Some(&[])), Answer::Unknown(_)));
    }

    #[test]
    fn a_zone_is_a_dns_name_and_empty_turns_the_list_off() {
        assert_eq!(zone(" Zen.Spamhaus.org. ").unwrap().as_deref(), Some(SPAMHAUS));
        assert_eq!(zone("  ").unwrap(), None);
        assert!(zone("not a zone").is_err());
        assert!(zone("https://zen.spamhaus.org/x").is_err());
    }

    #[test]
    fn spamhaus_codes_are_named_and_the_dqs_key_is_not_shown() {
        let dqs = "abc123secret.zen.dq.spamhaus.net";
        assert_eq!(
            why(dqs, &codes(&[4, 10])),
            "Listed in Spamhaus ZEN (Data Query Service) as an infected machine (XBL) and an address that should not send email directly (PBL)"
        );
        assert!(!why(dqs, &codes(&[2])).contains("abc123secret"));
        assert_eq!(why(SPAMHAUS, &codes(&[2])), "Listed in Spamhaus ZEN as a known spam source (SBL)");
        assert_eq!(why("bl.example.org", &codes(&[2])), "Listed in bl.example.org (127.0.0.2)");
        assert_eq!(
            refusal(SPAMHAUS, "203.0.113.9".parse().unwrap(), &codes(&[4])),
            "203.0.113.9 is listed in Spamhaus ZEN as an infected machine (XBL), so email from it is not accepted here. See https://check.spamhaus.org"
        );
    }

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn spamhaus_lists_its_test_entry_and_not_this_servers_address() {
        let resolver = super::super::resolver().unwrap();
        let listed = look_up(&resolver, SPAMHAUS, IpAddr::V4(TEST_ENTRY)).await;
        assert!(
            matches!(&listed, Answer::Listed(codes) if codes.contains(&TEST_ENTRY)),
            "{listed:?}"
        );
        // Some resolvers, such as Tailscale's, never say Spamhaus has no such name: that
        // counts as unknown, which is no listing either.
        let ours = look_up(&resolver, SPAMHAUS, "46.202.128.101".parse().unwrap()).await;
        assert!(!matches!(ours, Answer::Listed(_)), "{ours:?}");
    }
}
