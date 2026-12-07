//! DMARC aggregate reports: what the providers that received email sent as a domain here
//! say of it, once a day, as RFC 7489 describes.
//!
//! A domain's DMARC record names where reports go in its `rua` tag:
//! `postmaster@<domain>` in the one oxploy suggests. Each provider that received email
//! from the domain, such as Gmail or Outlook, then sends a file there for each day: which
//! servers sent as the domain, how many messages each, and whether they passed SPF, DKIM
//! and DMARC. It is XML, zipped by Gmail and gzipped by Outlook.
//!
//! oxploy reads each one as it arrives, and those that came before, once it starts, and
//! keeps what they say in `mail.db` for the domain's DMARC tab. The tab tells whether
//! anything other than this server sends as the domain. That must be known before the
//! DMARC record asks to quarantine or reject what fails: a service of the domain's own
//! that does not pass, such as a newsletter, would lose its email.
//!
//! Anyone can send a file that looks like a report. One counts only when its message
//! passed DMARC for the domain of its `From` field, and it is shown as that domain's,
//! such as `google.com`, not as whoever the file says made it. It must also be about a
//! domain of this server.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Cursor, Read};
use std::net::IpAddr;
use std::sync::LazyLock;

use mail_parser::MessageParser;
use roxmltree::{Document, Node, ParsingOptions};
use toasty::Db;

use super::MailServer;
use super::authentication::Authentication;
use super::receiver;
use super::store::MailStore;
use crate::features::email::EmailDomain;

/// The most a report may hold once unpacked. A day of Gmail's for a busy domain is a few
/// hundred kilobytes.
const MAX_XML: u64 = 20 * 1024 * 1024;

/// The most XML nodes a report may have, so that a crafted file cannot take the memory.
const MAX_NODES: u32 = 2_000_000;

/// The most rows of a report that are kept, a row for each server and result.
const MAX_RECORDS: usize = 10_000;

/// The most checks of a row that are kept.
const MAX_CHECKS: usize = 20;

/// The most files of a zip that are looked at for the report.
const MAX_ENTRIES: usize = 10;

/// The longest text kept of a value of the report.
const MAX_VALUE: usize = 255;

/// How many messages are read at a time when looking for reports.
const BATCH: usize = 20;

/// A DMARC aggregate report: what a provider saw of the email sent as `domain` over a
/// time, a row for each server that sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Feedback {
    /// Who the report says made it, such as `google.com` or `Outlook.com`.
    pub org_name: String,
    /// Its ID at whoever made it.
    pub report_id: String,
    /// The time it covers, in seconds since the Unix epoch.
    pub begin: i64,
    pub end: i64,
    /// The domain it is about, in lowercase.
    pub domain: String,
    /// What the domain's DMARC record asked when the report was made: `none`,
    /// `quarantine` or `reject`.
    pub policy: String,
    pub records: Vec<Record>,
}

/// The messages one server sent as the domain with the same results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// The sending server's address.
    pub source_ip: String,
    /// How many messages.
    pub count: u64,
    /// What the provider did with them: `none`, `quarantine` or `reject`.
    pub disposition: String,
    /// Whether DKIM and SPF passed aligned with the domain of the `From` field, as DMARC
    /// counts them: `pass` or `fail`.
    pub dkim: String,
    pub spf: String,
    /// The domain of the `From` field.
    pub header_from: String,
    /// Each DKIM signature and the SPF check, whatever their domain.
    pub checks: Vec<Check>,
}

/// A DKIM signature's result, or SPF's, as a provider found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    /// `dkim` or `spf`.
    pub method: String,
    /// `pass`, `fail`, `softfail`, `neutral`, `none`, `temperror` or `permerror`.
    pub result: String,
    /// The signer's domain for DKIM, the domain of `MAIL FROM` for SPF.
    pub domain: String,
    /// The DKIM key's selector, empty for SPF.
    pub selector: String,
}

impl Record {
    /// Whether its messages passed DMARC: DKIM or SPF passed, aligned.
    pub fn passed(&self) -> bool {
        self.dkim == "pass" || self.spf == "pass"
    }
}

/// A report kept, with who sent it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// The message it came in, by its ID in `emails`.
    pub email_id: u64,
    /// The domain of the `From` field of that message, which passed DMARC, such as
    /// `google.com`.
    pub reporter: String,
    pub feedback: Feedback,
}

/// What the reports of a time say of the servers that sent as a domain.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// How many messages they count, and how many of those passed DMARC.
    pub messages: u64,
    pub passed: u64,
    /// How many reports there are, from whom, and when the oldest one starts.
    pub reports: usize,
    pub reporters: Vec<String>,
    pub since: Option<i64>,
    /// What the domain's DMARC record asked, by the newest report.
    pub policy: Option<String>,
    /// Each server that sent as the domain, the one that sent the most first.
    pub sources: Vec<Source>,
}

/// What the reports say of one server that sent as a domain.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Source {
    pub ip: String,
    /// How many messages it sent, how many passed DMARC, and how many passed DKIM and
    /// SPF aligned.
    pub messages: u64,
    pub passed: u64,
    pub dkim: u64,
    pub spf: u64,
    /// How many the providers sent to spam or refused.
    pub kept_out: u64,
    /// The domains that signed them, each with its key's selector and the result, as in
    /// `example.com (oxploy) pass`.
    pub signers: Vec<String>,
    /// The domains of `MAIL FROM` that SPF checked, each with the result, as in
    /// `example.com pass`.
    pub envelopes: Vec<String>,
    /// Who reported it.
    pub reporters: Vec<String>,
}

/// A server as [`summarize`] gathers it, its lists each in order and once.
#[derive(Default)]
struct Gathered {
    source: Source,
    signers: BTreeSet<String>,
    envelopes: BTreeSet<String>,
    reporters: BTreeSet<String>,
}

/// Sums up `reports`, the newest first.
pub fn summarize(reports: &[Report]) -> Summary {
    let mut sources: HashMap<&str, Gathered> = HashMap::new();
    let mut summary = Summary {
        reports: reports.len(),
        since: reports.iter().map(|report| report.feedback.begin).min(),
        policy: reports.first().map(|report| report.feedback.policy.clone()),
        ..Summary::default()
    };
    let mut reporters = BTreeSet::new();
    for report in reports {
        reporters.insert(report.reporter.clone());
        for record in &report.feedback.records {
            summary.messages += record.count;
            let Gathered { source, signers, envelopes, reporters: by } = sources.entry(&record.source_ip).or_default();
            source.ip = record.source_ip.clone();
            source.messages += record.count;
            if record.passed() {
                summary.passed += record.count;
                source.passed += record.count;
            }
            if record.dkim == "pass" {
                source.dkim += record.count;
            }
            if record.spf == "pass" {
                source.spf += record.count;
            }
            if matches!(record.disposition.as_str(), "quarantine" | "reject") {
                source.kept_out += record.count;
            }
            for check in record.checks.iter().filter(|check| !check.domain.is_empty()) {
                match check.method.as_str() {
                    "dkim" if check.selector.is_empty() => signers.insert(format!("{} {}", check.domain, check.result)),
                    "dkim" => signers.insert(format!("{} ({}) {}", check.domain, check.selector, check.result)),
                    _ => envelopes.insert(format!("{} {}", check.domain, check.result)),
                };
            }
            by.insert(report.reporter.clone());
        }
    }
    summary.reporters = reporters.into_iter().collect();
    summary.sources = sources
        .into_values()
        .map(|gathered| Source {
            signers: gathered.signers.into_iter().collect(),
            envelopes: gathered.envelopes.into_iter().collect(),
            reporters: gathered.reporters.into_iter().collect(),
            ..gathered.source
        })
        .collect();
    summary
        .sources
        .sort_by(|a, b| b.messages.cmp(&a.messages).then_with(|| a.ip.cmp(&b.ip)));
    summary
}

/// Reads the reports kept in messages that arrived since the last look, one look at a
/// time. Run when oxploy starts, and after each message that may hold one.
pub async fn catch_up(store: MailStore, db: Db) {
    if let Err(error) = look(&store, &db).await {
        eprintln!("oxploy: could not read the DMARC reports: {error}");
    }
}

async fn look(store: &MailStore, db: &Db) -> Result<(), String> {
    static LOOKING: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
    let _alone = LOOKING.lock().await;
    let domains = domains_here(db).await.map_err(|error| error.to_string())?;
    let mut after = store.dmarc_read_up_to().await?;
    loop {
        let emails = store.emails_after(after, BATCH).await?;
        let Some(&(last, _)) = emails.last() else {
            return Ok(());
        };
        // Unpacking and reading XML takes a while for a big report, and blocks.
        let found = tokio::task::spawn_blocking(move || {
            let mut found = Vec::new();
            for (id, email) in emails {
                let Some(reporter) = receiver::checks_of(&email.message).as_ref().and_then(passed_as) else {
                    continue;
                };
                for feedback in reports_in(&email.message) {
                    found.push((id, reporter.clone(), feedback));
                }
            }
            found
        })
        .await
        .map_err(|error| error.to_string())?;
        for (id, reporter, feedback) in found {
            if domains.contains(&feedback.domain) {
                store.keep_report(id, reporter, feedback).await?;
            }
        }
        store.set_dmarc_read_up_to(last).await?;
        after = last;
    }
}

/// The domains reports may be about: those of the organizations, and the mail server's
/// hostname.
async fn domains_here(db: &Db) -> toasty::Result<HashSet<String>> {
    let mut domains: HashSet<String> = EmailDomain::all_in(db)
        .await?
        .into_iter()
        .map(|domain| bare_domain(&domain.name))
        .collect();
    if let Some(server) = MailServer::get_in(db).await? {
        domains.insert(bare_domain(&server.host));
    }
    Ok(domains)
}

/// The domain of the `From` field of a message whose checks found `authentication`, if
/// it passed DMARC: by the domain's DMARC record, or, for a domain without one, by a
/// DKIM signature or SPF of the same domain.
pub fn passed_as(authentication: &Authentication) -> Option<String> {
    let from = bare_domain(&authentication.dmarc.domain);
    if from.is_empty() {
        return None;
    }
    let aligned = |domain: &str| {
        let domain = bare_domain(domain);
        !domain.is_empty()
            && (domain == from || domain.ends_with(&format!(".{from}")) || from.ends_with(&format!(".{domain}")))
    };
    let passed = match authentication.dmarc.result.as_str() {
        "pass" => true,
        "none" => {
            authentication
                .dkim
                .iter()
                .any(|signature| signature.verdict.result == "pass" && aligned(&signature.verdict.domain))
                || (authentication.spf.result == "pass" && aligned(&authentication.spf.domain))
        }
        _ => false,
    };
    passed.then_some(from)
}

/// Whether `message` carries a file that may be a report: zipped, gzipped or XML.
pub fn may_hold_report(message: &[u8]) -> bool {
    let Some(parsed) = MessageParser::default().parse(message) else {
        return false;
    };
    parsed
        .parts()
        .filter(|part| !part.is_multipart() && !part.is_message())
        .any(|part| {
            let body = part.decoded();
            body.starts_with(ZIP) || body.starts_with(GZIP) || looks_like_report(&body)
        })
}

/// The reports `message` carries, as files or as its body.
pub fn reports_in(message: &[u8]) -> Vec<Feedback> {
    let Some(parsed) = MessageParser::default().parse(message) else {
        return Vec::new();
    };
    parsed
        .parts()
        .filter(|part| !part.is_multipart() && !part.is_message())
        .filter_map(|part| unpack(&part.decoded()))
        .filter_map(|xml| parse(&xml))
        .take(MAX_ENTRIES)
        .collect()
}

/// How a zip starts.
const ZIP: &[u8] = b"PK\x03\x04";

/// How gzip starts.
const GZIP: &[u8] = &[0x1f, 0x8b];

/// The XML of a report from `file`: unzipped, gunzipped, or as it is.
fn unpack(file: &[u8]) -> Option<Vec<u8>> {
    if file.starts_with(ZIP) {
        let mut archive = zip::ZipArchive::new(Cursor::new(file)).ok()?;
        for index in 0..archive.len().min(MAX_ENTRIES) {
            let Ok(entry) = archive.by_index(index) else {
                continue;
            };
            let is_xml = entry
                .name()
                .is_ok_and(|name| name.to_ascii_lowercase().ends_with(".xml"));
            if entry.is_file() && is_xml {
                return read_at_most(entry);
            }
        }
        None
    } else if file.starts_with(GZIP) {
        read_at_most(flate2::read::GzDecoder::new(file))
    } else if looks_like_report(file) {
        Some(file.to_vec())
    } else {
        None
    }
}

/// What `reader` gives, unless it is more than [`MAX_XML`].
fn read_at_most(reader: impl Read) -> Option<Vec<u8>> {
    let mut read = Vec::new();
    reader.take(MAX_XML + 1).read_to_end(&mut read).ok()?;
    (read.len() as u64 <= MAX_XML).then_some(read)
}

/// Whether `file` starts as a report's XML does.
fn looks_like_report(file: &[u8]) -> bool {
    let start = file.strip_prefix(b"\xef\xbb\xbf").unwrap_or(file).trim_ascii_start();
    start.starts_with(b"<?xml") || start.starts_with(b"<feedback")
}

/// Reads a report's XML. `None` when it is not one.
pub fn parse(xml: &[u8]) -> Option<Feedback> {
    let text = String::from_utf8_lossy(xml);
    let options = ParsingOptions {
        allow_dtd: false,
        nodes_limit: MAX_NODES,
        ..ParsingOptions::default()
    };
    let document = Document::parse_with_options(&text, options).ok()?;
    let root = document.root_element();
    if root.tag_name().name() != "feedback" {
        return None;
    }
    let metadata = child(root, "report_metadata")?;
    let published = child(root, "policy_published")?;
    let domain = bare_domain(&value(published, &["domain"]));
    let report_id = value(metadata, &["report_id"]);
    if domain.is_empty() || report_id.is_empty() {
        return None;
    }
    Some(Feedback {
        org_name: value(metadata, &["org_name"]),
        report_id,
        begin: value(metadata, &["date_range", "begin"]).parse().unwrap_or_default(),
        end: value(metadata, &["date_range", "end"]).parse().unwrap_or_default(),
        domain,
        policy: value(published, &["p"]).to_ascii_lowercase(),
        records: children(root, "record").take(MAX_RECORDS).filter_map(record).collect(),
    })
}

/// A row of a report, from its `record`. `None` without an address and a count.
fn record(node: Node) -> Option<Record> {
    let row = child(node, "row")?;
    let source_ip: IpAddr = value(row, &["source_ip"]).parse().ok()?;
    let count = value(row, &["count"]).parse().ok()?;
    let evaluated = |name: &str| value(row, &["policy_evaluated", name]).to_ascii_lowercase();
    let mut checks = Vec::new();
    if let Some(results) = child(node, "auth_results") {
        for method in ["dkim", "spf"] {
            for found in children(results, method).take(MAX_CHECKS) {
                checks.push(Check {
                    method: method.to_owned(),
                    result: value(found, &["result"]).to_ascii_lowercase(),
                    domain: bare_domain(&value(found, &["domain"])),
                    selector: value(found, &["selector"]),
                });
            }
        }
    }
    Some(Record {
        source_ip: source_ip.to_string(),
        count,
        disposition: evaluated("disposition"),
        dkim: evaluated("dkim"),
        spf: evaluated("spf"),
        header_from: bare_domain(&value(node, &["identifiers", "header_from"])),
        checks,
    })
}

/// The first element of `node` named `name`, whatever its namespace: the newer format
/// of reports has one.
fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name() == name)
}

/// The elements of `node` named `name`.
fn children<'a, 'input>(node: Node<'a, 'input>, name: &'static str) -> impl Iterator<Item = Node<'a, 'input>> {
    node.children()
        .filter(move |child| child.is_element() && child.tag_name().name() == name)
}

/// The text of the element at `path` under `node`, trimmed, on one line and not too
/// long, or empty.
fn value(node: Node, path: &[&str]) -> String {
    let mut found = Some(node);
    for name in path {
        found = found.and_then(|node| child(node, name));
    }
    let text = found.and_then(|node| node.text()).unwrap_or_default().trim();
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_VALUE)
        .collect()
}

/// `domain` in lowercase, without a dot ending it.
fn bare_domain(domain: &str) -> String {
    domain.trim().trim_end_matches('.').to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::db::TestDb;
    use crate::features::mail_server::authentication::{Signature, Verdict};
    use crate::features::mail_server::store::{Email, TestStore};

    /// A report as Gmail writes one.
    const GMAIL: &str = r#"<?xml version="1.0" encoding="UTF-8" ?>
<feedback>
  <report_metadata>
    <org_name>google.com</org_name>
    <email>noreply-dmarc-support@google.com</email>
    <report_id>4471205948210391</report_id>
    <date_range>
      <begin>1796256000</begin>
      <end>1796342399</end>
    </date_range>
  </report_metadata>
  <policy_published>
    <domain>example.com</domain>
    <adkim>r</adkim>
    <aspf>r</aspf>
    <p>none</p>
    <sp>none</sp>
    <pct>100</pct>
  </policy_published>
  <record>
    <row>
      <source_ip>192.0.2.10</source_ip>
      <count>3</count>
      <policy_evaluated>
        <disposition>none</disposition>
        <dkim>pass</dkim>
        <spf>pass</spf>
      </policy_evaluated>
    </row>
    <identifiers>
      <header_from>example.com</header_from>
    </identifiers>
    <auth_results>
      <dkim>
        <domain>example.com</domain>
        <result>pass</result>
        <selector>oxploy</selector>
      </dkim>
      <spf>
        <domain>example.com</domain>
        <result>pass</result>
      </spf>
    </auth_results>
  </record>
  <record>
    <row>
      <source_ip>2001:0db8:0000::0001</source_ip>
      <count>2</count>
      <policy_evaluated>
        <disposition>none</disposition>
        <dkim>fail</dkim>
        <spf>fail</spf>
      </policy_evaluated>
    </row>
    <identifiers>
      <header_from>example.com</header_from>
    </identifiers>
    <auth_results>
      <spf>
        <domain>mailer.example.net</domain>
        <result>softfail</result>
      </spf>
    </auth_results>
  </record>
</feedback>"#;

    /// A report in the newer format, with a namespace, as Outlook writes one.
    const OUTLOOK: &str = r#"<?xml version="1.0"?>
<feedback xmlns:xsd="http://www.w3.org/2001/XMLSchema" xmlns="urn:ietf:params:xml:ns:dmarc-2.0">
  <version>1.0</version>
  <report_metadata>
    <org_name>Outlook.com</org_name>
    <email>dmarcreport@microsoft.com</email>
    <report_id>d5e3b1f4a2c64b0e9a7f</report_id>
    <date_range><begin>1796256000</begin><end>1796342400</end></date_range>
  </report_metadata>
  <policy_published>
    <domain>Example.com.</domain>
    <p>quarantine</p>
  </policy_published>
  <record>
    <row>
      <source_ip>192.0.2.10</source_ip>
      <count>1</count>
      <policy_evaluated><disposition>none</disposition><dkim>pass</dkim><spf>fail</spf></policy_evaluated>
    </row>
    <identifiers><envelope_to>outlook.com</envelope_to><header_from>example.com</header_from></identifiers>
    <auth_results>
      <dkim><domain>example.com</domain><selector>oxploy</selector><result>pass</result></dkim>
    </auth_results>
  </record>
</feedback>"#;

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn zip(name: &str, bytes: &[u8]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(bytes).unwrap();
        writer.finish().unwrap().into_inner()
    }

    /// A message from `from` carrying `file` as `name`, of type `kind`.
    fn message(from: &str, kind: &str, name: &str, file: &[u8]) -> String {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(file);
        format!(
            "From: {from}\r\nTo: postmaster@example.com\r\nSubject: Report domain: example.com\r\n\
             MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
             --b\r\nContent-Type: text/plain\r\n\r\nThis is an aggregate report.\r\n\
             --b\r\nContent-Type: {kind}; name=\"{name}\"\r\nContent-Disposition: attachment; filename=\"{name}\"\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n--b--\r\n"
        )
    }

    fn verdict(result: &str, domain: &str) -> Verdict {
        Verdict {
            result: result.to_owned(),
            domain: domain.to_owned(),
            reason: String::new(),
        }
    }

    /// What the checks found of a message from `domain` that passed with `dmarc`.
    fn checked(domain: &str, dmarc: &str) -> Authentication {
        Authentication {
            spf: verdict("pass", domain),
            dkim: vec![Signature {
                verdict: verdict("pass", domain),
                selector: "s1".to_owned(),
            }],
            dmarc: verdict(dmarc, domain),
            policy: "reject".to_owned(),
        }
    }

    /// `message` as this server keeps it, under its own fields, with what the checks of
    /// its sender found.
    fn kept(message: &str, authentication: &Authentication) -> Email {
        let mut kept = format!("Return-Path: <bounce@sender.example>\r\n{}", authentication.field("mail.example.org"));
        kept.push_str("Received: from sender.example ([192.0.2.1])\r\n\tby mail.example.org with ESMTPS;\r\n\tThu, 3 Dec 2026 00:00:00 +0000\r\n");
        kept.push_str(message);
        Email {
            received_at: 1_796_342_500,
            peer: "192.0.2.1".to_owned(),
            helo: "sender.example".to_owned(),
            mail_from: "bounce@sender.example".to_owned(),
            rcpt_to: vec!["postmaster@example.com".to_owned()],
            message: kept.into_bytes(),
            delivered_to: vec!["postmaster@mail.example.org".to_owned()],
            spam: None,
        }
    }

    #[test]
    fn a_report_is_read_whatever_its_namespace() {
        let gmail = parse(GMAIL.as_bytes()).unwrap();
        assert_eq!(gmail.org_name, "google.com");
        assert_eq!(gmail.report_id, "4471205948210391");
        assert_eq!((gmail.begin, gmail.end), (1_796_256_000, 1_796_342_399));
        assert_eq!(gmail.domain, "example.com");
        assert_eq!(gmail.policy, "none");
        assert_eq!(gmail.records.len(), 2);
        assert_eq!(
            gmail.records[0],
            Record {
                source_ip: "192.0.2.10".to_owned(),
                count: 3,
                disposition: "none".to_owned(),
                dkim: "pass".to_owned(),
                spf: "pass".to_owned(),
                header_from: "example.com".to_owned(),
                checks: vec![
                    Check {
                        method: "dkim".to_owned(),
                        result: "pass".to_owned(),
                        domain: "example.com".to_owned(),
                        selector: "oxploy".to_owned(),
                    },
                    Check {
                        method: "spf".to_owned(),
                        result: "pass".to_owned(),
                        domain: "example.com".to_owned(),
                        selector: String::new(),
                    },
                ],
            }
        );
        // The address is written as one is shown.
        assert_eq!(gmail.records[1].source_ip, "2001:db8::1");
        assert!(gmail.records[0].passed() && !gmail.records[1].passed());

        let outlook = parse(OUTLOOK.as_bytes()).unwrap();
        assert_eq!(outlook.domain, "example.com");
        assert_eq!(outlook.policy, "quarantine");
        assert!(outlook.records[0].passed());

        assert_eq!(parse(b"<html><body>Hi</body></html>"), None);
        assert_eq!(parse(b"not xml"), None);
        // A document type could define entities that grow without end.
        let laughs = format!("<?xml version=\"1.0\"?><!DOCTYPE feedback [<!ENTITY a \"aaaa\">]>{}", &GMAIL[GMAIL.find("<feedback>").unwrap()..]);
        assert_eq!(parse(laughs.as_bytes()), None);
    }

    #[test]
    fn reports_come_zipped_gzipped_or_as_they_are() {
        let zipped = message("noreply@google.com", "application/zip", "google.com!example.com.zip", &zip("google.com!example.com!1796256000!1796342399.xml", GMAIL.as_bytes()));
        let gzipped = message("dmarcreport@microsoft.com", "application/gzip", "report.xml.gz", &gzip(OUTLOOK.as_bytes()));
        let plain = message("dmarc@example.net", "text/xml", "report.xml", GMAIL.as_bytes());
        for (message, org) in [(&zipped, "google.com"), (&gzipped, "Outlook.com"), (&plain, "google.com")] {
            assert!(may_hold_report(message.as_bytes()));
            let found = reports_in(message.as_bytes());
            assert_eq!(found.len(), 1, "{org}");
            assert_eq!(found[0].org_name, org);
        }
        // A zip without a report in it, and a message without a file.
        let other = message("ana@example.net", "application/zip", "photos.zip", &zip("photo.jpg", b"\xff\xd8\xff"));
        assert!(reports_in(other.as_bytes()).is_empty());
        let text = "From: ana@example.net\r\nSubject: Hi\r\n\r\nHello\r\n";
        assert!(!may_hold_report(text.as_bytes()));
        assert!(reports_in(text.as_bytes()).is_empty());
        // A file that unpacks into more than a report could be is left alone.
        let bomb = gzip(&vec![b' '; MAX_XML as usize + 1]);
        assert_eq!(unpack(&bomb), None);
    }

    #[test]
    fn a_report_counts_only_when_its_sender_passed_dmarc() {
        assert_eq!(passed_as(&checked("google.com", "pass")).as_deref(), Some("google.com"));
        assert_eq!(passed_as(&checked("Google.com.", "pass")).as_deref(), Some("google.com"));
        assert_eq!(passed_as(&checked("google.com", "fail")), None);
        assert_eq!(passed_as(&checked("google.com", "temperror")), None);
        // A domain without a DMARC record passes with a signature or SPF of its own...
        assert_eq!(passed_as(&checked("small.example", "none")).as_deref(), Some("small.example"));
        let mut other = checked("small.example", "none");
        other.dkim[0].verdict.domain = "relay.example.net".to_owned();
        other.spf.domain = "relay.example.net".to_owned();
        // ...but not with another domain's.
        assert_eq!(passed_as(&other), None);
        other.dkim[0].verdict.domain = "mail.small.example".to_owned();
        assert_eq!(passed_as(&other).as_deref(), Some("small.example"));
    }

    #[test]
    fn the_reports_add_up_by_server() {
        let report = |reporter: &str, xml: &str| Report {
            email_id: 1,
            reporter: reporter.to_owned(),
            feedback: parse(xml.as_bytes()).unwrap(),
        };
        let summary = summarize(&[report("microsoft.com", OUTLOOK), report("google.com", GMAIL)]);
        assert_eq!((summary.messages, summary.passed, summary.reports), (6, 4, 2));
        assert_eq!(summary.reporters, ["google.com", "microsoft.com"]);
        assert_eq!(summary.since, Some(1_796_256_000));
        assert_eq!(summary.policy.as_deref(), Some("quarantine"));
        assert_eq!(summary.sources.len(), 2);
        let ours = &summary.sources[0];
        assert_eq!(ours.ip, "192.0.2.10");
        assert_eq!((ours.messages, ours.passed, ours.dkim, ours.spf, ours.kept_out), (4, 4, 4, 3, 0));
        assert_eq!(ours.signers, ["example.com (oxploy) pass"]);
        assert_eq!(ours.envelopes, ["example.com pass"]);
        assert_eq!(ours.reporters, ["google.com", "microsoft.com"]);
        let other = &summary.sources[1];
        assert_eq!((other.ip.as_str(), other.messages, other.passed), ("2001:db8::1", 2, 0));
        assert!(other.signers.is_empty());
        assert_eq!(other.envelopes, ["mailer.example.net softfail"]);
        assert_eq!(summarize(&[]), Summary::default());
    }

    #[tokio::test]
    async fn reports_are_kept_once_from_whoever_passed_for_a_domain_here() {
        let test = TestStore::new();
        let store = &test.store;
        let db = TestDb::new().await;
        EmailDomain::add(&db.db, 1, "example.com").await.unwrap().unwrap();
        let zipped = zip("report.xml", GMAIL.as_bytes());
        let from_google = message("noreply-dmarc-support@google.com", "application/zip", "report.zip", &zipped);
        // From Google, and the same report again.
        let first = store.keep(kept(&from_google, &checked("google.com", "pass"))).await.unwrap();
        store.keep(kept(&from_google, &checked("google.com", "pass"))).await.unwrap();
        // The same file from someone who failed DMARC, and a report on a domain elsewhere.
        store.keep(kept(&from_google, &checked("google.com", "fail"))).await.unwrap();
        let elsewhere = message("dmarcreport@microsoft.com", "application/gzip", "r.xml.gz", &gzip(OUTLOOK.replace("Example.com.", "elsewhere.example").as_bytes()));
        store.keep(kept(&elsewhere, &checked("microsoft.com", "pass"))).await.unwrap();
        catch_up(store.clone(), db.db.clone()).await;

        let reports = store.reports_about("example.com".to_owned(), 0).await.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].email_id, first);
        assert_eq!(reports[0].reporter, "google.com");
        assert_eq!(reports[0].feedback, parse(GMAIL.as_bytes()).unwrap());
        assert!(store.reports_about("elsewhere.example".to_owned(), 0).await.unwrap().is_empty());

        // What came since is read on the next look, and only that.
        let gzipped = message("dmarcreport@microsoft.com", "application/gzip", "r.xml.gz", &gzip(OUTLOOK.as_bytes()));
        store.keep(kept(&gzipped, &checked("microsoft.com", "pass"))).await.unwrap();
        catch_up(store.clone(), db.db.clone()).await;
        let reports = store.reports_about("example.com".to_owned(), 0).await.unwrap();
        assert_eq!(reports.iter().map(|report| report.reporter.as_str()).collect::<Vec<_>>(), ["microsoft.com", "google.com"]);
        // The newest first, and only those that end after the time asked.
        assert!(store.reports_about("example.com".to_owned(), 1_796_342_400).await.unwrap().len() == 1);
    }
}
