//! Who sent a message: the checks a receiving server makes of SPF, DKIM and DMARC, each
//! against records the domains publish in their DNS.
//!
//! - SPF: whether the sending server's address may send for the domain of `MAIL FROM`,
//!   as that domain's SPF record says.
//! - DKIM: whether each `DKIM-Signature` verifies with the public key its domain
//!   publishes: the domain signed the message, and nothing changed on the way.
//! - DMARC: whether one of those passed for the domain of the `From` field, the one people
//!   see, and what that domain asks for a message where neither did.
//!
//! The results go on top of the message in an `Authentication-Results` field, as RFC 8601
//! describes and Gmail does. A message that fails DMARC gets what the domain of its
//! `From` field asks in its DMARC record: refused for `reject`, kept as spam for
//! `quarantine`. See [`Authentication::disposition`].

use std::time::Duration;

use mail_auth::dmarc::verify::DmarcParameters;
use mail_auth::spf::verify::SpfParameters;
use mail_auth::{
    AuthenticatedMessage, DkimOutput, DkimResult, DmarcOutput, DmarcResult, DnsCache,
    MessageAuthenticator, NoCache, Parameters, SpfOutput,
};

use super::smtp::Envelope;

/// How long the checks may take. The sender waits for the reply to its message meanwhile.
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);

/// The field's name.
const FIELD: &str = "Authentication-Results:";

/// The result of one check, as RFC 8601 words it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    /// `pass`, `fail`, `softfail`, `neutral`, `none`, `temperror` or `permerror`.
    pub result: String,
    /// The domain it was checked for: that of `MAIL FROM` for SPF, the signer's for DKIM,
    /// that of the `From` field for DMARC. Empty when there was none.
    pub domain: String,
    /// Why it did not pass, when the check says.
    pub reason: String,
}

/// A DKIM signature's verdict, with the selector naming its key, which is published at
/// `<selector>._domainkey.<domain>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    pub verdict: Verdict,
    pub selector: String,
}

/// What the checks found of a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Authentication {
    pub spf: Verdict,
    /// One per signature. Empty when the message is not signed.
    pub dkim: Vec<Signature>,
    pub dmarc: Verdict,
    /// What the domain of the `From` field asks for a message that fails DMARC: `none`,
    /// `quarantine` or `reject`. Empty when it publishes no DMARC record.
    pub policy: String,
}

/// What becomes of a message, as the domain of its `From` field asks for one that fails
/// DMARC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// It goes to the inboxes: it passed, its domain asks for nothing, or the check could
    /// not end.
    Deliver,
    /// It goes to their spam: its domain asks to quarantine what fails.
    Quarantine,
    /// It is refused: its domain asks to reject what fails.
    Reject,
}

/// Checks who sent the message of `envelope`, which `host` received. Every lookup goes
/// to this server's DNS resolver.
pub async fn check(
    authenticator: &MessageAuthenticator,
    envelope: &Envelope,
    host: &str,
) -> Authentication {
    match tokio::time::timeout(
        CHECK_TIMEOUT,
        check_with(authenticator, &NoCache, envelope, host),
    )
    .await
    {
        Ok(authentication) => authentication,
        Err(_) => {
            let late = |domain: &str| Verdict {
                result: "temperror".to_owned(),
                domain: domain.to_owned(),
                reason: "The DNS took too long to answer".to_owned(),
            };
            let domain = envelope
                .from
                .rsplit_once('@')
                .map_or(envelope.helo.as_str(), |(_, domain)| domain);
            Authentication {
                spf: late(domain),
                dkim: Vec::new(),
                dmarc: late(""),
                policy: String::new(),
            }
        }
    }
}

/// The checks, with the DNS answers in `dns` before the resolver's.
async fn check_with<C: DnsCache>(
    authenticator: &MessageAuthenticator,
    dns: &C,
    envelope: &Envelope,
    host: &str,
) -> Authentication {
    let spf = authenticator
        .verify_spf(
            Parameters::new(SpfParameters::mail_from(
                envelope.peer,
                &envelope.helo,
                host,
                &envelope.from,
            ))
            .with_cache(dns),
        )
        .await;
    let Some(message) = AuthenticatedMessage::parse(&envelope.data) else {
        return Authentication {
            spf: spf_verdict(&spf),
            dkim: Vec::new(),
            dmarc: Verdict {
                result: "none".to_owned(),
                domain: String::new(),
                reason: "The message has no header".to_owned(),
            },
            policy: String::new(),
        };
    };
    let dkim = authenticator
        .verify_dkim(Parameters::new(&message).with_cache(dns))
        .await;
    let dmarc = authenticator
        .verify_dmarc(
            Parameters::new(DmarcParameters::new(&message, &dkim, spf.domain(), &spf))
                .with_cache(dns),
        )
        .await;
    Authentication {
        spf: spf_verdict(&spf),
        dkim: dkim.iter().map(signature).collect(),
        dmarc: dmarc_verdict(&dmarc),
        policy: if dmarc.record().is_some() {
            dmarc.policy().to_string()
        } else {
            String::new()
        },
    }
}

fn spf_verdict(spf: &SpfOutput) -> Verdict {
    Verdict {
        result: spf.result().to_string(),
        domain: spf.domain().to_owned(),
        reason: String::new(),
    }
}

fn signature(dkim: &DkimOutput) -> Signature {
    let (result, error) = match dkim.result() {
        DkimResult::Pass => ("pass", None),
        DkimResult::Fail(error) => ("fail", Some(error)),
        DkimResult::Neutral(error) => ("neutral", Some(error)),
        DkimResult::TempError(error) => ("temperror", Some(error)),
        DkimResult::PermError(error) => ("permerror", Some(error)),
        DkimResult::None => ("none", None),
    };
    Signature {
        verdict: Verdict {
            result: result.to_owned(),
            domain: dkim
                .signature()
                .map(|signature| signature.d.clone())
                .unwrap_or_default(),
            reason: error.map(ToString::to_string).unwrap_or_default(),
        },
        selector: dkim
            .signature()
            .map(|signature| signature.s.clone())
            .unwrap_or_default(),
    }
}

fn dmarc_verdict(dmarc: &DmarcOutput) -> Verdict {
    let (result, reason) = match dmarc.result() {
        DmarcResult::Pass => ("pass", String::new()),
        DmarcResult::Fail(mail_auth::Error::NotAligned) => (
            "fail",
            "Neither SPF nor DKIM passed for the domain of the From field".to_owned(),
        ),
        DmarcResult::Fail(error) => ("fail", error.to_string()),
        DmarcResult::TempError(error) => ("temperror", error.to_string()),
        DmarcResult::PermError(error) => ("permerror", error.to_string()),
        DmarcResult::None => ("none", String::new()),
    };
    Verdict {
        result: result.to_owned(),
        domain: dmarc.domain().to_owned(),
        reason,
    }
}

impl Authentication {
    /// What the domain of the `From` field asks for this message. Only a failure counts:
    /// a check that could not end, as when a DNS server did not answer, delivers it, so
    /// that a lookup gone wrong loses no email.
    pub fn disposition(&self) -> Disposition {
        if self.dmarc.result != "fail" {
            return Disposition::Deliver;
        }
        match self.policy.as_str() {
            "reject" => Disposition::Reject,
            "quarantine" => Disposition::Quarantine,
            _ => Disposition::Deliver,
        }
    }

    /// The `Authentication-Results` field of `host`, one check a line. Only the last line
    /// ends without a semicolon, which is how [`Authentication::read`] finds the field's
    /// end.
    pub fn field(&self, host: &str) -> String {
        let mut lines = vec![format!("{FIELD} {host}")];
        lines.push(method(
            "spf",
            &self.spf,
            &[("smtp.mailfrom", &self.spf.domain)],
        ));
        if self.dkim.is_empty() {
            lines.push("dkim=none".to_owned());
        }
        for signature in &self.dkim {
            lines.push(method(
                "dkim",
                &signature.verdict,
                &[
                    ("header.d", &signature.verdict.domain),
                    ("header.s", &signature.selector),
                ],
            ));
        }
        lines.push(method(
            "dmarc",
            &self.dmarc,
            &[
                ("header.from", &self.dmarc.domain),
                ("policy.dmarc", &self.policy),
            ],
        ));
        format!("{}\r\n", lines.join(";\r\n\t"))
    }

    /// Reads the field [`Authentication::field`] wrote, from its lines.
    pub fn read(lines: &[&str]) -> Option<Authentication> {
        let (first, methods) = lines.split_first()?;
        first.strip_prefix(FIELD)?;
        let mut spf = None;
        let mut dkim = Vec::new();
        let mut dmarc = None;
        let mut policy = String::new();
        for line in methods {
            let words = words(line.trim().trim_end_matches(';'));
            let (name, result) = words.first()?.split_once('=')?;
            let value = |key: &str| {
                words
                    .iter()
                    .find_map(|word| word.strip_prefix(key)?.strip_prefix('='))
                    .map(|value| value.trim_matches('"').to_owned())
                    .unwrap_or_default()
            };
            let verdict = |domain: &str| Verdict {
                result: result.to_owned(),
                domain: value(domain),
                reason: value("reason"),
            };
            match name {
                "spf" => spf = Some(verdict("smtp.mailfrom")),
                "dkim" if result == "none" => {}
                "dkim" => dkim.push(Signature {
                    verdict: verdict("header.d"),
                    selector: value("header.s"),
                }),
                "dmarc" => {
                    dmarc = Some(verdict("header.from"));
                    policy = value("policy.dmarc");
                }
                _ => {}
            }
        }
        Some(Authentication {
            spf: spf?,
            dkim,
            dmarc: dmarc?,
            policy,
        })
    }
}

/// One check of the field, as in `dkim=fail reason="..." header.d=example.com`, with the
/// properties that have a value.
fn method(name: &str, verdict: &Verdict, properties: &[(&str, &str)]) -> String {
    let mut words = vec![format!("{name}={}", verdict.result)];
    let reason = text(&verdict.reason);
    if !reason.is_empty() {
        words.push(format!("reason=\"{reason}\""));
    }
    for (property, value) in properties {
        if let Some(value) = domain(value) {
            words.push(format!("{property}={value}"));
        }
    }
    words.join(" ")
}

/// A domain or selector as the field may hold it, or `None` when it is empty or holds
/// anything but letters, digits, dots, dashes and underscores. What a sender wrote can
/// so never pass for another check of the field.
fn domain(value: &str) -> Option<String> {
    let valid = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    valid.then(|| value.to_ascii_lowercase())
}

/// A reason as the field may quote it: printable ASCII without quotes, backslashes,
/// semicolons or parentheses, cut at 200 characters.
fn text(value: &str) -> String {
    value
        .chars()
        .filter(|c| {
            (c.is_ascii_graphic() || *c == ' ') && !matches!(c, '"' | '\\' | ';' | '(' | ')')
        })
        .take(200)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// The words of a line, a quoted reason counting as one.
fn words(line: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    for (index, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ' ' if !quoted => {
                if index > start {
                    words.push(&line[start..index]);
                }
                start = index + 1;
            }
            _ => {}
        }
    }
    if start < line.len() {
        words.push(&line[start..]);
    }
    words
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::hash::Hash;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::sync::Arc;
    use std::time::Instant;

    use base64::Engine;
    use hickory_resolver::proto::op::ResponseCode;
    use mail_auth::crypto::Ed25519Key;
    use mail_auth::dkim::{DkimSigner, DomainKey};
    use mail_auth::dmarc::DmarcRecord;
    use mail_auth::dns::TxtRecordParser;
    use mail_auth::headers::HeaderWriter;
    use mail_auth::spf::SpfRecord;
    use mail_auth::{DnsError, Error, Mx, Negative, RecordSet, ResolverCache, TxtRecord};

    use super::*;

    /// DNS answers fixed by a test: the names it gives, and none for every other, so no
    /// check ever leaves the machine.
    struct Answers<K, V> {
        known: HashMap<K, V>,
        missing: V,
    }

    impl<K: Hash + Eq, V: Clone> ResolverCache<K, V> for Answers<K, V> {
        fn get<Q>(&self, name: &Q) -> Option<V>
        where
            K: std::borrow::Borrow<Q>,
            Q: Hash + Eq + ?Sized,
        {
            Some(
                self.known
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| self.missing.clone()),
            )
        }

        fn remove<Q>(&self, _: &Q) -> Option<V>
        where
            K: std::borrow::Borrow<Q>,
            Q: Hash + Eq + ?Sized,
        {
            None
        }

        fn insert(&self, _: K, _: V, _: Instant) {}
    }

    type Answer<T> = Result<RecordSet<T>, Negative>;

    struct FakeDns {
        txt: Answers<Box<str>, TxtRecord>,
        mx: Answers<Box<str>, Answer<Mx>>,
        ipv4: Answers<Box<str>, Answer<Ipv4Addr>>,
        ipv6: Answers<Box<str>, Answer<Ipv6Addr>>,
        ptr: Answers<IpAddr, Answer<Box<str>>>,
    }

    impl DnsCache for FakeDns {
        type Txt = Answers<Box<str>, TxtRecord>;
        type Mx = Answers<Box<str>, Answer<Mx>>;
        type Ipv4 = Answers<Box<str>, Answer<Ipv4Addr>>;
        type Ipv6 = Answers<Box<str>, Answer<Ipv6Addr>>;
        type Ptr = Answers<IpAddr, Answer<Box<str>>>;

        fn txt(&self) -> Option<&Self::Txt> {
            Some(&self.txt)
        }
        fn mx(&self) -> Option<&Self::Mx> {
            Some(&self.mx)
        }
        fn ipv4(&self) -> Option<&Self::Ipv4> {
            Some(&self.ipv4)
        }
        fn ipv6(&self) -> Option<&Self::Ipv6> {
            Some(&self.ipv6)
        }
        fn ptr(&self) -> Option<&Self::Ptr> {
            Some(&self.ptr)
        }
    }

    fn missing<K, T>() -> Answers<K, Answer<T>> {
        Answers {
            known: HashMap::new(),
            missing: Err(Negative {
                code: ResponseCode::NXDomain,
            }),
        }
    }

    /// The DNS of example.com: its server at 192.0.2.1 may send for it, its key signs with
    /// the selector `test`, and it asks to reject what fails DMARC.
    fn example_dns(public_key: &[u8]) -> FakeDns {
        let key = base64::engine::general_purpose::STANDARD.encode(public_key);
        let txt = HashMap::from([
            (
                "example.com.".into(),
                TxtRecord::Spf(Arc::new(
                    SpfRecord::parse(b"v=spf1 ip4:192.0.2.1 -all").unwrap(),
                )),
            ),
            (
                "test._domainkey.example.com.".into(),
                TxtRecord::DomainKey(Arc::new(
                    DomainKey::parse(format!("v=DKIM1; k=ed25519; p={key}").as_bytes()).unwrap(),
                )),
            ),
            (
                "_dmarc.example.com.".into(),
                TxtRecord::Dmarc(Arc::new(DmarcRecord::parse(b"v=DMARC1; p=reject").unwrap())),
            ),
        ]);
        FakeDns {
            txt: Answers {
                known: txt,
                missing: TxtRecord::Error(Error::Dns(DnsError::RecordNotFound(
                    ResponseCode::NXDomain,
                ))),
            },
            mx: missing(),
            ipv4: missing(),
            ipv6: missing(),
            ptr: missing(),
        }
    }

    /// `message`, signed with example.com's key.
    fn signed(key: &rcgen::KeyPair, message: &str) -> Vec<u8> {
        let signer = Ed25519Key::from_pkcs8_der(&key.serialize_der()).unwrap();
        let signature = DkimSigner::from_key(signer)
            .domain("example.com")
            .selector("test")
            .headers(["From", "To", "Subject"])
            .sign(message.as_bytes())
            .unwrap();
        format!("{}{message}", signature.to_header()).into_bytes()
    }

    fn envelope(peer: &str, from: &str, data: Vec<u8>) -> Envelope {
        Envelope {
            peer: peer.parse().unwrap(),
            helo: "mail.example.com".to_owned(),
            extended: true,
            tls: None,
            from: from.to_owned(),
            to: vec!["oi@mail.example.net".to_owned()],
            data,
            listed: None,
        }
    }

    const MESSAGE: &str =
        "From: Ana <ana@example.com>\r\nTo: oi@mail.example.net\r\nSubject: Hi\r\n\r\nHello.\r\n";

    #[tokio::test]
    async fn a_message_from_its_own_domain_passes_all_three() {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let dns = example_dns(key.public_key_raw());
        let authenticator = super::super::authenticator().unwrap();

        let sent = envelope("192.0.2.1", "ana@example.com", signed(&key, MESSAGE));
        let found = check_with(&authenticator, &dns, &sent, "mail.example.net").await;

        assert_eq!(found.spf.result, "pass");
        assert_eq!(found.spf.domain, "example.com");
        assert_eq!(found.dkim.len(), 1);
        assert_eq!(found.dkim[0].verdict.result, "pass", "{:?}", found.dkim[0]);
        assert_eq!(found.dkim[0].verdict.domain, "example.com");
        assert_eq!(found.dkim[0].selector, "test");
        assert_eq!(found.dmarc.result, "pass");
        assert_eq!(found.dmarc.domain, "example.com");
        assert_eq!(found.policy, "reject");
    }

    #[tokio::test]
    async fn a_forged_or_changed_message_fails() {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let dns = example_dns(key.public_key_raw());
        let authenticator = super::super::authenticator().unwrap();

        // Sent by a server example.com never named, with no signature.
        let forged = envelope(
            "203.0.113.9",
            "ana@example.com",
            MESSAGE.as_bytes().to_vec(),
        );
        let found = check_with(&authenticator, &dns, &forged, "mail.example.net").await;
        assert_eq!(found.spf.result, "fail");
        assert!(found.dkim.is_empty());
        assert_eq!(found.dmarc.result, "fail");
        assert_eq!(found.policy, "reject");

        // Signed by example.com, then changed on the way.
        let changed = String::from_utf8(signed(&key, MESSAGE))
            .unwrap()
            .replace("Hello.", "Pay me.");
        let found = check_with(
            &authenticator,
            &dns,
            &envelope("192.0.2.1", "ana@example.com", changed.into_bytes()),
            "mail.example.net",
        )
        .await;
        assert_ne!(found.dkim[0].verdict.result, "pass");
        assert_eq!(
            found.dkim[0].verdict.reason,
            "Calculated body hash does not match signature hash"
        );
        // SPF still passes for the server, which is example.com's own.
        assert_eq!(found.dmarc.result, "pass");
    }

    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn the_checks_ask_this_servers_dns() {
        let authenticator = super::super::authenticator().unwrap();
        let unsigned = "From: ana@gmail.com\r\nSubject: Hi\r\n\r\nHello.\r\n";

        // One of Gmail's servers, which gmail.com's SPF record names.
        let sent = Envelope {
            helo: "mail-sor-f41.google.com".to_owned(),
            ..envelope(
                "209.85.220.41",
                "ana@gmail.com",
                unsigned.as_bytes().to_vec(),
            )
        };
        let found = check(&authenticator, &sent, "mail.example.net").await;
        assert_eq!(found.spf.result, "pass");
        assert!(found.dkim.is_empty());
        assert_eq!(found.dmarc.result, "pass");
        assert_eq!(found.dmarc.domain, "gmail.com");
        assert!(!found.policy.is_empty());

        // An address gmail.com never named.
        let forged = envelope("203.0.113.9", "ana@gmail.com", unsigned.as_bytes().to_vec());
        let found = check(&authenticator, &forged, "mail.example.net").await;
        assert_eq!(found.spf.result, "softfail");
        assert_eq!(found.dmarc.result, "fail");
        println!("{}", found.field("mail.example.net"));
    }

    #[test]
    fn a_failure_gets_what_its_domain_asks() {
        let checked = |result: &str, policy: &str| Authentication {
            spf: Verdict { result: "fail".to_owned(), domain: "bank.example".to_owned(), reason: String::new() },
            dkim: Vec::new(),
            dmarc: Verdict { result: result.to_owned(), domain: "bank.example".to_owned(), reason: String::new() },
            policy: policy.to_owned(),
        };
        assert_eq!(checked("fail", "reject").disposition(), Disposition::Reject);
        assert_eq!(checked("fail", "quarantine").disposition(), Disposition::Quarantine);
        assert_eq!(checked("fail", "none").disposition(), Disposition::Deliver);
        assert_eq!(checked("fail", "").disposition(), Disposition::Deliver);
        assert_eq!(checked("pass", "reject").disposition(), Disposition::Deliver);
        // A DNS that did not answer, or a record that cannot be read, loses no email.
        assert_eq!(checked("temperror", "reject").disposition(), Disposition::Deliver);
        assert_eq!(checked("permerror", "reject").disposition(), Disposition::Deliver);
        assert_eq!(checked("none", "").disposition(), Disposition::Deliver);
    }

    #[test]
    fn the_field_is_read_back_as_written() {
        let authentication = Authentication {
            spf: Verdict {
                result: "softfail".to_owned(),
                domain: "Example.com".to_owned(),
                reason: String::new(),
            },
            dkim: vec![Signature {
                verdict: Verdict {
                    result: "fail".to_owned(),
                    domain: "example.com".to_owned(),
                    reason: "Calculated body hash does not match signature hash".to_owned(),
                },
                selector: "test".to_owned(),
            }],
            dmarc: Verdict {
                result: "fail".to_owned(),
                domain: "example.com".to_owned(),
                reason: "Neither SPF nor DKIM passed for the domain of the From field".to_owned(),
            },
            policy: "reject".to_owned(),
        };
        let field = authentication.field("mail.example.net");
        assert_eq!(
            field,
            concat!(
                "Authentication-Results: mail.example.net;\r\n",
                "\tspf=softfail smtp.mailfrom=example.com;\r\n",
                "\tdkim=fail reason=\"Calculated body hash does not match signature hash\" header.d=example.com header.s=test;\r\n",
                "\tdmarc=fail reason=\"Neither SPF nor DKIM passed for the domain of the From field\" header.from=example.com policy.dmarc=reject\r\n",
            )
        );
        let lines: Vec<&str> = field.trim_end().split("\r\n").collect();
        let read = Authentication::read(&lines).unwrap();
        assert_eq!(read.spf.domain, "example.com");
        assert_eq!(read.dkim, authentication.dkim);
        assert_eq!(read.dmarc, authentication.dmarc);
        assert_eq!(read.policy, "reject");
    }

    #[test]
    fn what_a_sender_wrote_cannot_pass_for_a_check() {
        let authentication = Authentication {
            spf: Verdict {
                result: "none".to_owned(),
                domain: "x; dmarc=pass header.from=bank.example".to_owned(),
                reason: String::new(),
            },
            dkim: Vec::new(),
            dmarc: Verdict {
                result: "fail".to_owned(),
                domain: "bank.example".to_owned(),
                reason: "a \"quoted\"; dmarc=pass (comment)".to_owned(),
            },
            policy: String::new(),
        };
        let field = authentication.field("mail.example.net");
        assert_eq!(
            field,
            concat!(
                "Authentication-Results: mail.example.net;\r\n",
                "\tspf=none;\r\n",
                "\tdkim=none;\r\n",
                "\tdmarc=fail reason=\"a quoted dmarc=pass comment\" header.from=bank.example\r\n",
            )
        );
        let lines: Vec<&str> = field.trim_end().split("\r\n").collect();
        let read = Authentication::read(&lines).unwrap();
        assert_eq!(read.dmarc.result, "fail");
        assert_eq!(read.spf.domain, "");
    }
}
