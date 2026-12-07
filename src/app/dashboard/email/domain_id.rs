//! One of the organization's email domains, in tabs: its mailboxes with their members
//! and its catch-all, the DNS records it needs with what its DNS holds and a test email,
//! what the DMARC reports about it say, and what came in and went out.

pub mod tab;

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use serde::Deserialize;
use topcoat::{
    Result,
    context::Cx,
    icon::{icon, iconify::iconify_icon},
    router::{
        content::Form,
        error::{RouterErrorExt, SeeOther, bad_request, not_found, see_other},
        href, module_param, page, path_param, route,
    },
    runtime::{Event, Signal, connected, shard, signal},
    view::{View, attributes, component, element_id, view},
};

use super::super::mail_server::{Check, check_line, dns_record, received_list, sending_records, sent_list};
use super::super::projects::created_at;
use super::super::projects::project_id::services::service_id::settings_card;
use super::super::{allows, require_access, require_sign_in};
use crate::features::permission::{Access, Area};
use super::{DnsChecks, look_up, mail_server_off, mailbox_members};
use crate::components::alert_dialog::alert_dialog;
use crate::components::tabs::{tabs, tabs_content, tabs_list, tabs_trigger};
use crate::components::button::{ButtonSize, ButtonVariant, button};
use crate::components::copy_text::copy_text;
use crate::components::dialog::{dialog_content, dialog_description, dialog_footer, dialog_header, dialog_title};
use crate::components::field::{field, field_description, field_label};
use crate::components::input::input;
use crate::components::select::select;
use crate::db::db;
use crate::features::email::{
    self, EmailDomain, MAX_ADDRESS, MAX_DISPLAY_NAME, MAX_LOCAL_PART, Mail, Mailbox, MailboxMember,
};
use crate::features::inbox;
use crate::features::caddy::Caddy;
use crate::features::mail_server::dkim::DkimKey;
use crate::features::mail_server::dmarc::{self, Report, Source};
use crate::features::mail_server::receiver::Receiver;
use crate::features::mail_server::records;
use crate::features::mail_server::sender::Sender;
use crate::features::mail_server::MailServer;
use crate::features::user::Role;
use tab::Tab;

module_param!(pub domain_id: u64, error = not_found);

/// Returns the domain in the URL, once the signed-in user may do `access` in the Email
/// area of the organization the browser is working in, or a not found error unless it
/// belongs to that organization.
pub async fn current_domain(cx: &Cx, access: Access) -> Result<EmailDomain> {
    let organization = require_access(cx, Area::Email, access).await?;
    let id = *path_param::<DomainId>(cx)?;
    let domain = EmailDomain::find_of(&db(cx), organization.id, id)
        .await?
        .ok_or_not_found()?;
    Ok(domain)
}

/// A part of a domain's page, shown in a tab of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DomainTab {
    Mailboxes,
    Dns,
    Dmarc,
    Received,
    Sent,
}

impl DomainTab {
    /// Every tab, in the order they are shown.
    const ALL: [DomainTab; 5] = [Self::Mailboxes, Self::Dns, Self::Dmarc, Self::Received, Self::Sent];

    /// The tab's segment in the URL.
    fn slug(self) -> &'static str {
        match self {
            Self::Mailboxes => "mailboxes",
            Self::Dns => "dns",
            Self::Dmarc => "dmarc",
            Self::Received => "received",
            Self::Sent => "sent",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Mailboxes => "Mailboxes",
            Self::Dns => "DNS",
            Self::Dmarc => "DMARC",
            Self::Received => "Received",
            Self::Sent => "Sent",
        }
    }

    /// The URL of the tab on the page of the domain of `domain_id`.
    fn url(self, cx: &Cx, domain_id: u64) -> String {
        match self {
            Self::Mailboxes => href!(page, DomainId(domain_id)).resolve(cx),
            tab => href!(tab::page, DomainId(domain_id), Tab(tab)).resolve(cx),
        }
    }
}

impl fmt::Display for DomainTab {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.slug())
    }
}

/// The URL segment did not name a tab.
#[derive(Debug)]
pub struct UnknownTab;

impl fmt::Display for UnknownTab {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unknown tab")
    }
}

impl std::error::Error for UnknownTab {}

impl FromStr for DomainTab {
    type Err = UnknownTab;

    /// Parses a tab's slug. Mailboxes has no segment of its own: it is the domain's page.
    fn from_str(slug: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .filter(|tab| *tab != Self::Mailboxes)
            .find(|tab| tab.slug() == slug)
            .ok_or(UnknownTab)
    }
}

/// The domain's Mailboxes tab.
#[page]
pub async fn page() -> Result<impl View> {
    Ok(view! { domain_view(tab: DomainTab::Mailboxes) })
}

/// The domain's name and its button above its tabs, with `tab` open.
#[component]
async fn domain_view(cx: &Cx, tab: DomainTab) -> Result<impl View> {
    let owns_server = require_sign_in(cx).await?.user.role == Role::SuperAdmin;
    let domain = current_domain(cx, Access::View).await?;
    let manages = allows(cx, Area::Email, Access::Manage).await?;
    let server = MailServer::get_in(&db(cx)).await?;
    let mailboxes = Mail::of(&db(cx), domain.organization_id)
        .await?
        .mailboxes
        .iter()
        .filter(|(mailbox, _)| mailbox.domain_id == domain.id)
        .count();
    let remove_url = href!(remove_domain, DomainId(domain.id)).resolve(cx);
    let removing = signal(cx, || false);
    let open_removing = removing.clone();
    let remove_title = format!("Remove {}", domain.name);
    let rest = "email to it is refused from then on. What it received stays, and its MX record stays as it is.";
    let remove_text = match mailboxes {
        0 => format!("From then on, {rest}"),
        1 => format!("Its mailbox goes with it, and {rest}"),
        count => format!("Its {count} mailboxes go with it, and {rest}"),
    };
    let links: Vec<_> = DomainTab::ALL
        .into_iter()
        .map(|other| (other, other.url(cx, domain.id)))
        .collect();

    Ok(view! {
        <div class="flex flex-1 flex-col gap-6">
            <div class="flex flex-wrap items-start justify-between gap-4">
                <div class="flex min-w-0 items-start gap-3">
                    <span class="flex size-11 shrink-0 items-center justify-center rounded-xl bg-primary/10 text-primary">
                        icon(data: iconify_icon!("lucide:mail"), size: 22)
                    </span>
                    <div class="flex min-w-0 flex-col gap-1">
                        <h1 class="truncate font-mono text-2xl font-semibold tracking-tight">(&domain.name)</h1>
                        <p class="text-sm text-muted-foreground">"Added " created_at(seconds: domain.created_at)</p>
                    </div>
                </div>
                if manages {
                    button(
                        variant: ButtonVariant::Ghost,
                        size: ButtonSize::Icon,
                        attrs: attributes! {
                            type="button"
                            class="hover:text-destructive"
                            title="Remove domain"
                            aria-label="Remove domain"
                            @click=$(|_e: Event| open_removing.set(true))
                        },
                        icon(data: iconify_icon!("lucide:trash-2"))
                    )
                }
            </div>
            if server.is_none() {
                mail_server_off(owns_server: owns_server)
            }
            tabs(
                attrs: attributes! { class="flex-1" },
                // The tabs scroll sideways when they do not fit.
                <nav aria-label="Domain" class="overflow-x-auto">
                    tabs_list(
                        #[key(other.slug())]
                        for (other, url) in &links {
                            tabs_trigger(
                                active: *other == tab,
                                attrs: attributes! { href=(url) },
                                (other.label())
                            )
                        }
                    )
                </nav>
                tabs_content(
                    attrs: attributes! { class="flex flex-1 flex-col gap-6" },
                    match tab {
                        DomainTab::Mailboxes => {
                            mailboxes_tab(domain: &domain)
                        }
                        DomainTab::Dns => {
                            dns_tab(domain: &domain, server_on: server.is_some())
                        }
                        DomainTab::Dmarc => {
                            dmarc_tab(domain: &domain)
                        }
                        DomainTab::Received => {
                            received_tab(domain: &domain)
                        }
                        DomainTab::Sent => {
                            sent_tab(domain: &domain)
                        }
                    }
                )
            )
        </div>
        remove_dialog(
            open: &removing,
            title: &remove_title,
            text: &remove_text,
            action: &remove_url,
            id: domain.id,
            submit: "Remove domain"
        )
    })
}

/// The domain's mailboxes, each with its display name, its members and who reads it,
/// and its catch-all.
#[component]
async fn mailboxes_tab(cx: &Cx, domain: &EmailDomain) -> Result<impl View> {
    let manages = allows(cx, Area::Email, Access::Manage).await?;
    let operates = allows(cx, Area::Email, Access::Operate).await?;
    let mail = Mail::of(&db(cx), domain.organization_id).await?;
    let add_mailbox_url = href!(add_mailbox, DomainId(domain.id)).resolve(cx);
    let remove_mailbox_url = href!(remove_mailbox, DomainId(domain.id)).resolve(cx);
    let display_name_url = href!(set_display_name, DomainId(domain.id)).resolve(cx);
    let add_member_url = href!(add_member, DomainId(domain.id)).resolve(cx);
    let remove_member_url = href!(remove_member, DomainId(domain.id)).resolve(cx);
    let catch_all_url = href!(set_catch_all, DomainId(domain.id)).resolve(cx);
    // The domain's mailboxes, and the organization's others.
    let (mailboxes, others): (Vec<(Mailbox, Vec<MailboxMember>)>, Vec<_>) = mail
        .mailboxes
        .into_iter()
        .partition(|(mailbox, _)| mailbox.domain_id == domain.id);
    let address_of = |id: u64| {
        mailboxes
            .iter()
            .chain(&others)
            .find(|(mailbox, _)| mailbox.id == id)
            .map(|(mailbox, _)| mailbox.address.clone())
    };
    // Who reads each mailbox in the panel, as given on the Users page.
    let mut readers = Vec::new();
    for (mailbox, _) in &mailboxes {
        let names: Vec<String> = inbox::readers_of(&db(cx), mailbox)
            .await?
            .into_iter()
            .map(|(user, access)| format!("{} {} ({})", user.first_name, user.last_name, access.label().to_lowercase()))
            .collect();
        readers.push(if names.is_empty() { "Nobody yet".to_owned() } else { names.join(", ") });
    }
    // Keyed by mailbox, so each one gets a dialog of its own.
    let removing_mailboxes: Vec<Signal<bool>> = mailboxes
        .iter()
        .map(|(mailbox, _)| signal(&cx.keyed(("mailbox", mailbox.id)), || false))
        .collect();
    let mailbox_dialogs: Vec<(String, String)> = mailboxes
        .iter()
        .map(|(mailbox, _)| {
            // Where email to it goes once it is gone: to the catch-all, unless it is that.
            let caught = domain
                .catch_all_mailbox_id
                .filter(|id| *id != mailbox.id)
                .and_then(address_of);
            let mut text = match caught {
                Some(catch_all) => format!(
                    "Email to it goes to {catch_all}, the domain's catch-all, from then on, and its members are forgotten."
                ),
                None => "Email to it is refused from then on, and its members are forgotten.".to_owned(),
            };
            let catching: Vec<&str> = mail
                .domains
                .iter()
                .filter(|other| other.catch_all_mailbox_id == Some(mailbox.id))
                .map(|other| other.name.as_str())
                .collect();
            match catching.as_slice() {
                [] => {}
                [name] => text.push_str(&format!(
                    " It is the catch-all of {name}, which then refuses email to addresses without a mailbox."
                )),
                names => text.push_str(&format!(
                    " It is the catch-all of {}, which then refuse email to addresses without a mailbox.",
                    names.join(" and ")
                )),
            }
            text.push_str(" What it received stays.");
            (format!("Remove {}", mailbox.address), text)
        })
        .collect();
    // The catch-all is one of the domain's mailboxes, or, set before domains had pages
    // of their own, another of the organization's, which stays a choice while it is.
    let mut catch_all_choices: Vec<(u64, String)> = mailboxes
        .iter()
        .map(|(mailbox, _)| (mailbox.id, mailbox.address.clone()))
        .collect();
    if let Some(id) = domain.catch_all_mailbox_id
        && !catch_all_choices.iter().any(|(choice, _)| *choice == id)
        && let Some(address) = address_of(id)
    {
        catch_all_choices.push((id, address));
    }
    let (local_id, catch_all_id) = (element_id(cx), element_id(cx));

    Ok(view! {
    settings_card(
        title: "Mailboxes",
        text: "The addresses that receive email. Their members get a copy of what each receives, except spam, at their own address, such as a Gmail or Outlook one. A member's reply from there goes out as the mailbox, so whoever wrote never sees the member's own address.",
        if manages {
        <form method="post" action=(&add_mailbox_url) class="flex flex-col gap-3 sm:flex-row sm:items-end">
            field(
                attrs: attributes! { class="flex-1" },
                field_label(attrs: attributes! { for=(&local_id) }, "Address")
                // The domain wraps under the name, rather than being cut, when they do not fit.
                <div class="flex flex-wrap items-center gap-2">
                    input(
                        attrs: attributes! {
                            id=(&local_id)
                            name="local_part"
                            placeholder="sales"
                            required=""
                            maxlength=(MAX_LOCAL_PART.to_string())
                            class="min-w-40 flex-1 font-mono"
                            spellcheck="false"
                            autocomplete="off"
                            autocapitalize="off"
                        }
                    )
                    <span class="font-mono text-sm break-all text-muted-foreground">"@" (&domain.name)</span>
                </div>
            )
            button(attrs: attributes! { type="submit" }, icon(data: iconify_icon!("lucide:plus")) "Add mailbox")
        </form>
        }
        if mailboxes.is_empty() {
            <p class="rounded-lg border border-dashed border-border p-4 text-sm text-muted-foreground">
                "No mailbox yet. Email to any address but postmaster is refused until there is one."
            </p>
        } else {
            <ul class="divide-y divide-border rounded-lg border border-border">
                #[key(mailbox.id)]
                for (index, (mailbox, members)) in mailboxes.iter().enumerate() {
                    mailbox_row(
                        mailbox: mailbox,
                        members: members,
                        display_name_url: &display_name_url,
                        add_member_url: &add_member_url,
                        remove_member_url: &remove_member_url,
                        removing: &removing_mailboxes[index],
                        manages: manages,
                        operates: operates,
                        readers: &readers[index]
                    )
                }
            </ul>
            <form method="post" action=(&catch_all_url) class="flex flex-col gap-2 sm:flex-row sm:items-center">
                <label for=(&catch_all_id) class="shrink-0 text-sm font-medium">"Catch-all"</label>
                select(
                    attrs: attributes! { id=(&catch_all_id) name="mailbox_id" class="font-mono sm:max-w-xs" disabled=((!manages).then_some("")) },
                    <option value="" selected=(domain.catch_all_mailbox_id.is_none().then_some(""))>"Off: other addresses are refused"</option>
                    #[key(*id)]
                    for (id, address) in &catch_all_choices {
                        <option value=(id.to_string()) selected=((domain.catch_all_mailbox_id == Some(*id)).then_some(""))>(address)</option>
                    }
                )
                if manages {
                    button(variant: ButtonVariant::Outline, size: ButtonSize::Sm, attrs: attributes! { type="submit" }, "Save")
                }
            </form>
            field_description(
                "Email to an address of the domain that no mailbox has goes to the one picked, instead of being refused. It takes in the spam sent to made-up addresses too."
            )
        }
    )
        #[key(mailbox.id)]
        for (index, (mailbox, _)) in mailboxes.iter().enumerate() {
            remove_dialog(
                open: &removing_mailboxes[index],
                title: &mailbox_dialogs[index].0,
                text: &mailbox_dialogs[index].1,
                action: &remove_mailbox_url,
                id: mailbox.id,
                submit: "Remove mailbox"
            )
        }
    })
}

/// The records the domain needs, while the mail server is on, and the form that sends a
/// test email for whoever operates it.
#[component]
async fn dns_tab(cx: &Cx, domain: &EmailDomain, server_on: bool) -> Result<impl View> {
    let operates = allows(cx, Area::Email, Access::Operate).await?;

    Ok(view! {
        if server_on {
            settings_card(
                title: "DNS",
                text: "The records the domain needs, each with what its DNS says now. The MX record brings its email here, and the TXT records let it send.",
                domain_dns(domain_id: domain.id)
            )
        }
        if operates {
            settings_card(
                title: "Send a test email",
                text: "From one of the mailboxes, signed with the domain's DKIM key. It goes out once the domain's DKIM record holds the key.",
                test_email_form(domain_id: domain.id)
            )
        }
    })
}

/// How many days back the DMARC tab looks.
const DMARC_DAYS: i64 = 30;

/// The most reports the DMARC tab lists.
const MAX_REPORTS_SHOWN: usize = 100;

/// The most servers whose name the DMARC tab looks up.
const MAX_NAMES: usize = 25;

/// When the DMARC tab's time starts, in seconds since the Unix epoch.
fn dmarc_since() -> i64 {
    jiff::Timestamp::now().as_second() - DMARC_DAYS * 86_400
}

/// What the DMARC reports of the last days say of the domain: whether anything other
/// than this server sends as it, which must be known before its DMARC record asks to
/// quarantine what fails.
#[component]
async fn dmarc_tab(cx: &Cx, domain: &EmailDomain) -> Result<impl View> {
    let (reports, error) = match Receiver::get(cx).dmarc_reports(&domain.name, dmarc_since()).await {
        Ok(reports) => (reports, String::new()),
        Err(error) => (Vec::new(), error),
    };
    let summary = dmarc::summarize(&reports);
    let failed = summary.messages - summary.passed;
    // Rounded down, so that 100% means that every message passed.
    let percent = (summary.passed * 100).checked_div(summary.messages).unwrap_or_default();
    let messages = summary.messages.to_string();
    let percent = format!("{percent}%");
    let passed = format!("{} of {}", summary.passed, summary.messages);
    let report_count = summary.reports.to_string();
    let reporters = format!("from {}", summary.reporters.join(", "));
    let since = summary.since.map(utc_day).unwrap_or_default();
    let reports_since = match summary.reports {
        1 => format!("by the report of {since}"),
        count => format!("by {count} reports since {since}"),
    };
    let asks = match summary.policy.as_deref() {
        Some(policy @ ("quarantine" | "reject")) => Some(policy.to_owned()),
        _ => None,
    };
    let (good, title, text) = match (failed, asks) {
        (0, None) => (
            true,
            "Only this domain's own email so far".to_owned(),
            format!(
                "Every message sent as {} in the last {DMARC_DAYS} days passed DMARC, {reports_since}. Once that holds for a few weeks, its DMARC record can ask to quarantine what fails: change p=none to p=quarantine on the DNS tab's record. A message that fails then goes to spam, so nobody else can pass for the domain.",
                domain.name
            ),
        ),
        (0, Some(policy)) => (
            true,
            "Only this domain's own email".to_owned(),
            format!("Every message sent as {} in the last {DMARC_DAYS} days passed DMARC, {reports_since}, and its DMARC record asks to {policy} what fails.", domain.name),
        ),
        (failed, asks) => (
            false,
            format!("{failed} of {} messages failed DMARC", summary.messages),
            format!(
                "{} Each server below other than this server either sends as the domain without its say, or is a service of the domain's own, such as a newsletter, that needs to be in its SPF record or to sign with DKIM. A message someone forwarded can fail too, from their provider's servers. {}",
                reports_since[..1].to_uppercase() + &reports_since[1..] + ".",
                match asks {
                    Some(policy) => format!("The DMARC record asks to {policy} what fails, so the providers keep those out."),
                    None => "Keep p=none until each one is known.".to_owned(),
                }
            ),
        ),
    };
    let (symbol, tone) = if good {
        (iconify_icon!("lucide:circle-check"), "border-emerald-600/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-400")
    } else {
        (iconify_icon!("lucide:triangle-alert"), "border-amber-600/30 bg-amber-500/10 text-amber-800 dark:text-amber-400")
    };
    let lines: Vec<(usize, String, String, String, String, &'static str)> = reports
        .iter()
        .take(MAX_REPORTS_SHOWN)
        .enumerate()
        .map(|(index, report)| {
            let (reporter, detail, days, result, color) = report_line(report);
            (index, reporter, detail, days, result, color)
        })
        .collect();

    Ok(view! {
        settings_card(
            title: "DMARC reports",
            text: "Gmail, Outlook and other providers send a report a day to the address in the rua tag of the domain's DMARC record, for each day they got email from it: which servers sent as the domain, and whether each message passed. oxploy reads them as they arrive. Here is what the last 30 days say.",
            if !error.is_empty() {
                <p class="rounded-lg bg-muted px-4 py-3 text-sm text-destructive">"The reports cannot be read: " (&error)</p>
            } else if reports.is_empty() {
                <p class="rounded-lg border border-dashed border-border px-4 py-3 text-sm text-muted-foreground">
                    "No report yet. The first comes the day after a provider gets email from the domain, once its DMARC record names where reports go, as the one on the DNS tab does."
                </p>
            } else {
                <div class="grid grid-cols-1 gap-3 sm:grid-cols-3">
                    <div class="flex flex-col gap-0.5 rounded-lg border border-border px-4 py-3">
                        <span class="text-xs text-muted-foreground">"Messages"</span>
                        <span class="text-2xl font-semibold tabular-nums">(&messages)</span>
                        <span class="text-xs text-muted-foreground">"sent as the domain"</span>
                    </div>
                    <div class="flex flex-col gap-0.5 rounded-lg border border-border px-4 py-3">
                        <span class="text-xs text-muted-foreground">"Passed DMARC"</span>
                        <span class=(if good { "text-2xl font-semibold tabular-nums text-emerald-600 dark:text-emerald-400" } else { "text-2xl font-semibold tabular-nums text-amber-700 dark:text-amber-400" })>(&percent)</span>
                        <span class="text-xs text-muted-foreground">(&passed)</span>
                    </div>
                    <div class="flex flex-col gap-0.5 rounded-lg border border-border px-4 py-3">
                        <span class="text-xs text-muted-foreground">"Reports"</span>
                        <span class="text-2xl font-semibold tabular-nums">(&report_count)</span>
                        <span class="truncate text-xs text-muted-foreground" title=(&reporters)>(&reporters)</span>
                    </div>
                </div>
                <div class=(format!("flex items-start gap-3 rounded-lg border px-4 py-3 {tone}"))>
                    icon(data: symbol, size: 18, attrs: attributes! { class="mt-0.5 shrink-0" })
                    <div class="flex min-w-0 flex-col gap-1">
                        <p class="text-sm font-medium">(&title)</p>
                        <p class="text-sm text-foreground/80">(&text)</p>
                    </div>
                </div>
            }
        )
        if !reports.is_empty() {
            settings_card(
                title: "Who sends as the domain",
                text: "Each server that sent email with the domain in its From field, by the reports of the last 30 days, the one that sent the most first.",
                dmarc_sources(domain_id: domain.id)
            )
            settings_card(
                title: "Reports",
                text: "The newest first, each with who sent it. A report covers a day, in UTC.",
                <div class="flex flex-col divide-y divide-border rounded-lg border border-border">
                    #[key(*index)]
                    for (index, reporter, detail, days, result, color) in &lines {
                        <div class="flex items-start justify-between gap-3 px-4 py-3">
                            <div class="flex min-w-0 flex-col gap-0.5">
                                <span class="truncate font-mono text-sm">(reporter)</span>
                                <span class="truncate text-xs text-muted-foreground" title=(detail)>(detail)</span>
                            </div>
                            <div class="flex shrink-0 flex-col items-end gap-0.5 text-xs">
                                <span>(days)</span>
                                <span class=(*color)>(result)</span>
                            </div>
                        </div>
                    }
                </div>
            )
        }
    })
}

/// A report as the DMARC tab lists it: who sent it, its ID, the days it covers, and how
/// many of its messages passed, with that line's color.
fn report_line(report: &Report) -> (String, String, String, String, &'static str) {
    let feedback = &report.feedback;
    let detail = if feedback.org_name.is_empty() || feedback.org_name.eq_ignore_ascii_case(&report.reporter) {
        format!("Report {}", feedback.report_id)
    } else {
        format!("Report {} · as {}", feedback.report_id, feedback.org_name)
    };
    let messages: u64 = feedback.records.iter().map(|record| record.count).sum();
    let passed: u64 = feedback.records.iter().filter(|record| record.passed()).map(|record| record.count).sum();
    let counted = match messages {
        1 => "1 message".to_owned(),
        count => format!("{count} messages"),
    };
    let (result, color) = if passed == messages {
        let all = if messages == 1 { "passed" } else { "all passed" };
        (format!("{counted}, {all}"), "text-emerald-600 dark:text-emerald-400")
    } else {
        (format!("{counted}, {} failed", messages - passed), "text-amber-700 dark:text-amber-400")
    };
    (report.reporter.clone(), detail, utc_days(feedback.begin, feedback.end), result, color)
}

/// The day of `at` seconds since the Unix epoch, in UTC, as in `Dec 3, 2026`.
fn utc_day(at: i64) -> String {
    jiff::Timestamp::from_second(at)
        .unwrap_or_default()
        .to_zoned(jiff::tz::TimeZone::UTC)
        .strftime("%b %-d, %Y")
        .to_string()
}

/// The days from `begin` up to `end`, in UTC, as in `Dec 3, 2026` for a report of one
/// day, which ends at the next midnight or a second before.
fn utc_days(begin: i64, end: i64) -> String {
    let first = utc_day(begin);
    let last = utc_day((end - 1).max(begin));
    if first == last {
        return first;
    }
    let day = |at: i64| {
        jiff::Timestamp::from_second(at)
            .unwrap_or_default()
            .to_zoned(jiff::tz::TimeZone::UTC)
            .strftime("%b %-d")
            .to_string()
    };
    if first[first.len() - 4..] == last[last.len() - 4..] {
        format!("{} – {last}", day(begin))
    } else {
        format!("{first} – {last}")
    }
}

/// Each server that sent as the domain of `domain_id`, by the reports of the DMARC tab's
/// time, with its name in the reverse DNS, looked up once the page is connected, since a
/// lookup can take seconds. A shard answers requests of its own, so it checks access
/// itself.
#[shard]
async fn dmarc_sources(cx: &Cx, domain_id: u64) -> Result<impl View> {
    let organization = require_access(cx, Area::Email, Access::View).await?;
    let domain = EmailDomain::find_of(&db(cx), organization.id, domain_id)
        .await?
        .ok_or_not_found()?;
    let reports = Receiver::get(cx)
        .dmarc_reports(&domain.name, dmarc_since())
        .await
        .unwrap_or_default();
    let sources = dmarc::summarize(&reports).sources;
    let ours = crate::features::mail_server::address(&Caddy::get(cx).ports().public_ips).map(|address| address.to_string());
    let names = if connected(cx) { Some(reverse_names(&sources).await) } else { None };
    let lines: Vec<SourceLine> = sources
        .iter()
        .map(|source| source_line(source, ours.as_deref(), names.as_ref()))
        .collect();

    Ok(view! {
        <div class="flex flex-col divide-y divide-border rounded-lg border border-border">
            #[key(line.ip.clone())]
            for line in &lines {
                <div class="flex flex-col gap-2 px-4 py-3">
                    <div class="flex items-start justify-between gap-3">
                        <div class="flex min-w-0 flex-col gap-0.5">
                            <div class="flex flex-wrap items-center gap-2">
                                <span class="font-mono text-sm break-all">(&line.ip)</span>
                                if line.ours {
                                    <span class="rounded-full bg-primary/10 px-2 py-0.5 text-xs font-medium text-primary">"This server"</span>
                                }
                            </div>
                            <span class="font-mono text-xs break-words text-muted-foreground">(&line.name)</span>
                        </div>
                        <div class="flex shrink-0 flex-col items-end gap-0.5 text-xs">
                            <span class="font-medium">(&line.messages)</span>
                            <span class=(line.color)>(&line.verdict)</span>
                        </div>
                    </div>
                    <dl class="grid grid-cols-1 gap-x-4 gap-y-1 text-xs sm:grid-cols-[7rem_minmax(0,1fr)]">
                        #[key(*name)]
                        for (name, text) in &line.details {
                            <dt class="font-medium">(*name)</dt>
                            <dd class="break-words text-muted-foreground">(text)</dd>
                        }
                    </dl>
                </div>
            }
        </div>
    })
}

/// A server that sent as a domain, as the DMARC tab shows it.
struct SourceLine {
    ip: String,
    /// Whether it is this server.
    ours: bool,
    /// Its name in the reverse DNS, or why there is none.
    name: String,
    /// How many messages it sent, and how many of them passed DMARC, with that line's
    /// color.
    messages: String,
    verdict: String,
    color: &'static str,
    /// DKIM's and SPF's results, what the providers kept out, and who reported it.
    details: Vec<(&'static str, String)>,
}

/// How the DMARC tab shows `source`, given this server's address, `ours`, and the names
/// of the servers, once looked up.
fn source_line(source: &Source, ours: Option<&str>, names: Option<&HashMap<String, Option<String>>>) -> SourceLine {
    let name = match names {
        None => "Looking up its name…".to_owned(),
        Some(names) => names
            .get(&source.ip)
            .cloned()
            .flatten()
            .unwrap_or_else(|| "No name in its reverse DNS".to_owned()),
    };
    let messages = match source.messages {
        1 => "1 message".to_owned(),
        count => format!("{count} messages"),
    };
    let (verdict, color) = if source.passed == source.messages {
        ("All passed DMARC".to_owned(), "text-emerald-600 dark:text-emerald-400")
    } else if source.passed == 0 {
        ("None passed DMARC".to_owned(), "text-amber-700 dark:text-amber-400")
    } else {
        (format!("{} of {} passed DMARC", source.passed, source.messages), "text-amber-700 dark:text-amber-400")
    };
    let result = |passed: u64, domains: &[String], nothing: &str| {
        let count = format!("passed for {passed} of {}", source.messages);
        if domains.is_empty() {
            format!("{count} · {nothing}")
        } else {
            format!("{count} · {}", domains.join(", "))
        }
    };
    let mut details = vec![
        ("DKIM", result(source.dkim, &source.signers, "not signed")),
        ("SPF", result(source.spf, &source.envelopes, "no domain checked")),
    ];
    if source.kept_out > 0 {
        details.push(("Kept out", format!("{} sent to spam or refused by the providers", source.kept_out)));
    }
    details.push(("Reported by", source.reporters.join(", ")));
    SourceLine {
        ip: source.ip.clone(),
        ours: ours == Some(source.ip.as_str()),
        name,
        messages,
        verdict,
        color,
        details,
    }
}

/// The names the reverse DNS gives the addresses of `sources`, each looked up at once,
/// the first [`MAX_NAMES`] of them. An address it gives none, or that took too long, has
/// `None`.
async fn reverse_names(sources: &[Source]) -> HashMap<String, Option<String>> {
    let mut lookups = tokio::task::JoinSet::new();
    for source in sources.iter().take(MAX_NAMES) {
        let ip = source.ip.clone();
        lookups.spawn(async move {
            let name = match ip.parse() {
                Ok(address) => tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    crate::features::mail_server::reverse_name(address),
                )
                .await
                .ok()
                .flatten(),
                Err(_) => None,
            };
            (ip, name.map(|name| name.trim_end_matches('.').to_owned()))
        });
    }
    let mut names = HashMap::new();
    while let Some(found) = lookups.join_next().await {
        if let Ok((ip, name)) = found {
            names.insert(ip, name);
        }
    }
    names
}

/// What came in for the domain.
#[component]
async fn received_tab(cx: &Cx, domain: &EmailDomain) -> Result<impl View> {
    let (received, error) = match Receiver::get(cx).received_for(vec![domain.name.clone()]).await {
        Ok(received) => (received, String::new()),
        Err(error) => (Vec::new(), error),
    };

    Ok(view! {
        settings_card(
            title: "Received",
            text: "What came in for the domain, the newest first, with whether each sender passed SPF, DKIM and DMARC. What each one says shows only in the Inbox of whoever reads its mailbox.",
            received_list(
                messages: &received,
                error: &error,
                empty: "Nothing yet. Reload the page after sending an email to one of the mailboxes."
            )
        )
    })
}

/// What the domain's mailboxes sent, and the copies of what they received for their
/// members.
#[component]
async fn sent_tab(cx: &Cx, domain: &EmailDomain) -> Result<impl View> {
    let (sent, error) = match Sender::get(cx).sent_from(vec![domain.name.clone()]).await {
        Ok(sent) => (sent, String::new()),
        Err(error) => (Vec::new(), error),
    };

    Ok(view! {
        settings_card(
            title: "Sent",
            text: "What the domain's mailboxes sent, and the copies of what they received for their members, the newest first, with what each receiving server said, but not what it said. Reload the page to follow one. When a server says to try later, or cannot be reached, oxploy tries again for up to 5 days.",
            sent_list(messages: &sent, error: &error, empty: "Nothing yet. Send a test email from the DNS tab.")
        )
    })
}

/// The records the domain of `domain_id` needs, with what its DNS holds, looked up once
/// the page is connected, since a lookup can take seconds. A shard answers requests of
/// its own, so it checks access itself.
#[shard]
async fn domain_dns(cx: &Cx, domain_id: u64) -> Result<impl View> {
    let organization = require_access(cx, Area::Email, Access::View).await?;
    let domain = EmailDomain::find_of(&db(cx), organization.id, domain_id)
        .await?
        .ok_or_not_found()?;
    let host = MailServer::get_in(&db(cx)).await?.map(|server| server.host);
    let key = DkimKey::of(&db(cx), &domain.name).await?;
    let checks = match &host {
        Some(host) if connected(cx) => look_up(cx, &domain.name, host, &key).await,
        _ => DnsChecks::checking(),
    };

    Ok(view! {
        if let Some(host) = &host {
            <div class="flex flex-col divide-y divide-border rounded-lg border border-border">
                dns_record(
                    kind: "MX",
                    name: &domain.name,
                    value: host,
                    check: &checks.mx,
                    note: "With priority 10. Any other MX record of the domain takes its email too, so remove the old ones."
                )
                sending_records(
                    domain: &domain.name,
                    host: host,
                    key: &key,
                    spf: &checks.spf,
                    dkim: &checks.dkim,
                    dmarc: &checks.dmarc
                )
            </div>
            field_description(
                "oxploy asks the DNS servers in charge of each name, so a change shows here once they have it. Other mail servers may keep seeing the old value for a while."
            )
        }
    })
}

/// The form that sends a test email from one of the domain's mailboxes, which may send
/// once the domain's DKIM record holds its key, looked up once the page is connected. A
/// shard answers requests of its own, so it checks access itself.
#[shard]
async fn test_email_form(cx: &Cx, domain_id: u64) -> Result<impl View> {
    let organization = require_access(cx, Area::Email, Access::Operate).await?;
    let domain = EmailDomain::find_of(&db(cx), organization.id, domain_id)
        .await?
        .ok_or_not_found()?;
    let mail = Mail::of(&db(cx), organization.id).await?;
    let choices: Vec<(u64, String)> = mail
        .mailboxes
        .iter()
        .filter(|(mailbox, _)| mailbox.domain_id == domain.id)
        .map(|(mailbox, _)| (mailbox.id, mailbox.address.clone()))
        .collect();
    // Why the button waits, if it does.
    let waiting = if !connected(cx) {
        Some(Check::Checking)
    } else {
        match records::dkim(&DkimKey::of(&db(cx), &domain.name).await?).await {
            records::Dkim::Matches => None,
            records::Dkim::Unknown => Some(Check::Bad(
                "The DNS did not say what the DKIM record holds. Reload the page to look again.".to_owned(),
            )),
            records::Dkim::Missing | records::Dkim::Other => Some(Check::Bad(
                "The mailboxes send once the domain's DKIM record above holds its key. Publish it, then reload the page."
                    .to_owned(),
            )),
        }
    };
    let action = href!(send_test_email, DomainId(domain.id)).resolve(cx);
    let (from_id, to_id) = (element_id(cx), element_id(cx));

    Ok(view! {
        if choices.is_empty() {
            <p class="rounded-lg border border-dashed border-border p-4 text-sm text-muted-foreground">
                "Add a mailbox first, for it to come from."
            </p>
        } else {
            <form method="post" action=(&action) class="flex flex-col gap-3 sm:flex-row sm:items-end">
                field(
                    field_label(attrs: attributes! { for=(&from_id) }, "From")
                    select(
                        attrs: attributes! { id=(&from_id) name="mailbox_id" class="font-mono" },
                        #[key(*id)]
                        for (id, address) in &choices {
                            <option value=(id.to_string())>(address)</option>
                        }
                    )
                )
                field(
                    attrs: attributes! { class="flex-1" },
                    field_label(attrs: attributes! { for=(&to_id) }, "To")
                    input(
                        attrs: attributes! {
                            id=(&to_id)
                            name="to"
                            type="email"
                            placeholder="ana@gmail.com"
                            required=""
                            maxlength=(MAX_ADDRESS.to_string())
                            class="font-mono"
                            spellcheck="false"
                            autocomplete="off"
                            autocapitalize="off"
                        }
                    )
                )
                button(
                    attrs: attributes! { type="submit" disabled=(waiting.is_some().then_some("")) },
                    icon(data: iconify_icon!("lucide:send"))
                    "Send"
                )
            </form>
            if let Some(waiting) = &waiting {
                check_line(check: waiting)
            }
            field_description(
                "Send it to a Gmail address, then open it there with Show original to see whether SPF, DKIM and DMARC passed. It shows on the Sent tab."
            )
        }
    })
}

/// One mailbox: its address, its display name, its members with a button each and the
/// form that adds one for whoever `operates`, and its button and the display name's form
/// for whoever `manages`.
#[component]
async fn mailbox_row(
    mailbox: &Mailbox,
    members: &[MailboxMember],
    display_name_url: &str,
    add_member_url: &str,
    remove_member_url: &str,
    removing: &Signal<bool>,
    manages: bool,
    operates: bool,
    readers: &str,
) -> Result<impl View> {
    let removing = removing.clone();
    let mailbox_id = mailbox.id.to_string();
    let members: Vec<(u64, String)> = members.iter().map(|member| (member.id, member.address.clone())).collect();
    // Built from the mailbox, since the rows share one element ID otherwise.
    let (name_id, name_description_id) = (format!("display-name-{}", mailbox.id), format!("display-name-{}-about", mailbox.id));
    let display_name = mailbox.display_name.clone().unwrap_or_default();

    Ok(view! {
        <li class="flex flex-col gap-3 p-4">
            <div class="flex items-center justify-between gap-2">
                copy_text(text: &mailbox.address)
                if manages {
                    button(
                        variant: ButtonVariant::Ghost,
                        size: ButtonSize::Icon,
                        attrs: attributes! {
                            type="button"
                            class="hover:text-destructive"
                            title="Remove"
                            aria-label=(format!("Remove {}", mailbox.address))
                            @click=$(|_e: Event| removing.set(true))
                        },
                        icon(data: iconify_icon!("lucide:trash-2"))
                    )
                }
            </div>
            if manages {
                <form method="post" action=(display_name_url) class="flex flex-col gap-2 sm:flex-row sm:items-center">
                    <input type="hidden" name="mailbox_id" value=(&mailbox_id)>
                    <label for=(&name_id) class="shrink-0 text-xs font-medium text-muted-foreground">"Display name"</label>
                    input(
                        attrs: attributes! {
                            id=(&name_id)
                            name="display_name"
                            value=(&display_name)
                            placeholder="Acme Support"
                            maxlength=(MAX_DISPLAY_NAME.to_string())
                            aria-describedby=(&name_description_id)
                            class="sm:max-w-xs"
                            autocomplete="off"
                        }
                    )
                    button(variant: ButtonVariant::Outline, size: ButtonSize::Sm, attrs: attributes! { type="submit" }, "Save")
                </form>
                field_description(
                    attrs: attributes! { id=(&name_description_id) },
                    "Shown beside the address in what it sends, as in Acme Support <support@acme.com>. Without one, it sends the address alone, or, from someone's own mailbox, their name."
                )
            } else if !display_name.is_empty() {
                <p class="flex flex-wrap items-center gap-2 text-sm">
                    <span class="text-xs font-medium text-muted-foreground">"Display name"</span>
                    <span class="text-xs">(&display_name)</span>
                </p>
            }
            <p class="flex flex-wrap items-center gap-2 text-sm">
                <span class="text-xs font-medium text-muted-foreground">"Read here by"</span>
                <span class="text-xs">(readers)</span>
            </p>
            mailbox_members(
                address: &mailbox.address,
                name: "mailbox_id",
                value: &mailbox_id,
                members: &members,
                add_url: add_member_url,
                remove_url: remove_member_url,
                description: "An address elsewhere, such as a Gmail one, of someone who reads and answers this mailbox.",
                read_only: !operates
            )
        </li>
    })
}

/// A dialog that confirms removing the domain or a mailbox, which sends `id` to
/// `action`.
#[component]
async fn remove_dialog(
    cx: &Cx,
    open: &Signal<bool>,
    title: &str,
    text: &str,
    action: &str,
    id: u64,
    submit: &str,
) -> Result<impl View> {
    let open = open.clone();
    let title_id = element_id(cx);

    Ok(view! {
        alert_dialog(
            open: $(open.get()),
            attrs: attributes! { aria-labelledby=(&title_id) },
            dialog_content(
                dialog_header(
                    dialog_title(attrs: attributes! { id=(&title_id) }, (title))
                    dialog_description((text))
                )
                dialog_footer(
                    button(
                        variant: ButtonVariant::Ghost,
                        attrs: attributes! { type="button" @click=$(|_e: Event| open.set(false)) },
                        "Cancel"
                    )
                    <form method="post" action=(action)>
                        <input type="hidden" name="id" value=(id.to_string())>
                        button(variant: ButtonVariant::Destructive, attrs: attributes! { type="submit" }, (submit))
                    </form>
                )
            )
        )
    })
}

/// The domain's Mailboxes tab, where the forms of mailboxes go back to.
fn back(cx: &Cx, domain: &EmailDomain) -> SeeOther {
    see_other(DomainTab::Mailboxes.url(cx, domain.id))
}

/// A form that names the domain or a mailbox.
#[derive(Deserialize)]
struct Chosen {
    id: u64,
}

/// Removes the domain, with its mailboxes, and goes back to the organization's domains.
#[route(POST "./remove")]
async fn remove_domain(cx: &Cx, Form(form): Form<Chosen>) -> Result<SeeOther> {
    let domain = current_domain(cx, Access::Manage).await?;
    if form.id != domain.id {
        return Err(not_found().into());
    }
    domain.remove(&db(cx)).await?;
    Ok(see_other(href!(super::page).resolve(cx)))
}

/// The catch-all form: a mailbox, or nothing to turn it off.
#[derive(Deserialize)]
struct CatchAllForm {
    mailbox_id: String,
}

/// Sends the email to the domain's addresses that no mailbox has to one of the
/// organization's mailboxes, or refuses it again.
#[route(POST "./set-catch-all")]
async fn set_catch_all(cx: &Cx, Form(form): Form<CatchAllForm>) -> Result<SeeOther> {
    let domain = current_domain(cx, Access::Manage).await?;
    let mailbox = match form.mailbox_id.trim() {
        "" => None,
        id => {
            let id = id.parse().map_err(|_| bad_request("Choose one of the domain's mailboxes"))?;
            Some(Mailbox::find_of(&db(cx), domain.organization_id, id).await?.ok_or_not_found()?)
        }
    };
    let back = back(cx, &domain);
    if let Err(problem) = domain.set_catch_all(&db(cx), mailbox.as_ref()).await? {
        return Err(bad_request(problem).into());
    }
    Ok(back)
}

/// The mailbox form.
#[derive(Deserialize)]
struct MailboxForm {
    local_part: String,
}

/// Makes a mailbox at the domain.
#[route(POST "./add-mailbox")]
async fn add_mailbox(cx: &Cx, Form(form): Form<MailboxForm>) -> Result<SeeOther> {
    let domain = current_domain(cx, Access::Manage).await?;
    if let Err(problem) = Mailbox::add(&db(cx), domain.organization_id, domain.id, &form.local_part).await? {
        return Err(bad_request(problem).into());
    }
    Ok(back(cx, &domain))
}

/// The mailbox of `id`, if it is one of the domain's.
async fn mailbox_of(cx: &Cx, domain: &EmailDomain, id: u64) -> Result<Mailbox> {
    let mailbox = Mailbox::find_of(&db(cx), domain.organization_id, id)
        .await?
        .filter(|mailbox| mailbox.domain_id == domain.id)
        .ok_or_not_found()?;
    Ok(mailbox)
}

/// Removes one of the domain's mailboxes, with its members.
#[route(POST "./remove-mailbox")]
async fn remove_mailbox(cx: &Cx, Form(form): Form<Chosen>) -> Result<SeeOther> {
    let domain = current_domain(cx, Access::Manage).await?;
    mailbox_of(cx, &domain, form.id).await?.remove(&db(cx)).await?;
    Ok(back(cx, &domain))
}

/// The display name form: the mailbox, and the name it sends by, empty for none.
#[derive(Deserialize)]
struct DisplayNameForm {
    mailbox_id: u64,
    display_name: String,
}

/// Sets the name one of the domain's mailboxes sends by.
#[route(POST "./set-display-name")]
async fn set_display_name(cx: &Cx, Form(form): Form<DisplayNameForm>) -> Result<SeeOther> {
    let domain = current_domain(cx, Access::Manage).await?;
    let mut mailbox = mailbox_of(cx, &domain, form.mailbox_id).await?;
    if let Err(problem) = mailbox.set_display_name(&db(cx), &form.display_name).await? {
        return Err(bad_request(problem).into());
    }
    Ok(back(cx, &domain))
}

/// The test email form: the mailbox it comes from, and who it goes to.
#[derive(Deserialize)]
struct TestEmailForm {
    mailbox_id: u64,
    to: String,
}

/// Sends a test email from one of the domain's mailboxes.
#[route(POST "./send-test-email")]
async fn send_test_email(cx: &Cx, Form(form): Form<TestEmailForm>) -> Result<SeeOther> {
    let domain = current_domain(cx, Access::Operate).await?;
    let mailbox = mailbox_of(cx, &domain, form.mailbox_id).await?;
    if let Err(problem) = email::send_test(
        &db(cx),
        Sender::get(cx),
        &mailbox.address,
        mailbox.display_name.as_deref(),
        &form.to,
    ).await? {
        return Err(bad_request(problem).into());
    }
    Ok(see_other(DomainTab::Dns.url(cx, domain.id)))
}

/// The member form.
#[derive(Deserialize)]
struct MemberForm {
    mailbox_id: u64,
    address: String,
}

/// Adds a member to one of the domain's mailboxes.
#[route(POST "./add-member")]
async fn add_member(cx: &Cx, Form(form): Form<MemberForm>) -> Result<SeeOther> {
    let domain = current_domain(cx, Access::Operate).await?;
    let mailbox = mailbox_of(cx, &domain, form.mailbox_id).await?;
    if let Err(problem) = MailboxMember::add(&db(cx), &mailbox, &form.address).await? {
        return Err(bad_request(problem).into());
    }
    Ok(back(cx, &domain))
}

/// A form that names a member of a mailbox.
#[derive(Deserialize)]
struct ChosenMember {
    mailbox_id: u64,
    id: u64,
}

/// Removes a member of one of the domain's mailboxes.
#[route(POST "./remove-member")]
async fn remove_member(cx: &Cx, Form(form): Form<ChosenMember>) -> Result<SeeOther> {
    let domain = current_domain(cx, Access::Operate).await?;
    let mailbox = mailbox_of(cx, &domain, form.mailbox_id).await?;
    let member = MailboxMember::find_of(&db(cx), &mailbox, form.id).await?.ok_or_not_found()?;
    member.remove(&db(cx)).await?;
    Ok(back(cx, &domain))
}
