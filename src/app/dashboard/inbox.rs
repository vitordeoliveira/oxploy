//! The signed-in user's inboxes: what each mailbox they read received and sent, the
//! newest first. Whose mailbox it is, or who was given it on the Users page, reads it
//! here: see [`inbox`](crate::features::inbox). The super admin also reads the mail
//! server's own, postmaster and abuse. Whoever may read and send writes new messages
//! and answers from here, signed with the DKIM key of the mailbox's domain.

use mail_parser::MessageParser;
use serde::Deserialize;
use topcoat::{
    Result,
    context::Cx,
    icon::{icon, iconify::iconify_icon},
    router::{
        content::Form,
        error::{RouterErrorExt, SeeOther, bad_request, see_other},
        href, page, query_params, route,
    },
    view::{View, attributes, component, element_id, view},
};

use super::mail_server::{Check, check_line};
use super::projects::created_at;
use super::{once, require_panel};
use crate::components::button::{ButtonSize, ButtonVariant, button, button_variants};
use crate::components::field::{field, field_error, field_label};
use crate::components::input::input;
use crate::components::textarea::textarea;
use crate::db::db;
use crate::features::inbox::{self, MAX_TEXT, MailboxAccess, Written, inboxes_of};
use crate::features::mail_server::compose;
use crate::features::mail_server::dkim::DkimKey;
use crate::features::mail_server::records::{self, Dkim};
use crate::features::mail_server::receiver::{Folder, INBOX, Received, Receiver};
use crate::features::mail_server::sender::{OutgoingState, Sender, Sent};
use crate::features::time_zone;

/// The page's address: the inbox it opens, by its key, such as `m12` or `postmaster`,
/// the first without one; `sent` as the folder for what it sent, or `spam` for its spam;
/// `new`, or the ID of a message to answer, to write; and a message that could not be
/// sent, left by [`send`].
#[query_params]
struct InboxQuery {
    mailbox: Option<String>,
    folder: Option<String>,
    write: Option<String>,
    shown: Option<String>,
}

/// A message that could not be sent, to fill the form in again, with why, and whether
/// it may be sent anyway, as only the suppression list held it back.
struct Unsent {
    to: String,
    cc: String,
    subject: String,
    text: String,
    answering: Option<u64>,
    problem: String,
    confirm: bool,
}

/// What the form starts with.
#[derive(Default)]
struct Prefill {
    to: String,
    cc: String,
    subject: String,
    text: String,
    /// The message it answers, by its ID.
    answering: Option<u64>,
    problem: Option<String>,
    /// Whether it may be sent anyway: only the suppression list held it back.
    confirm: bool,
}

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let (signed_in, _, _) = require_panel(cx).await?;
    let inboxes = inboxes_of(&db(cx), &signed_in.user).await?;
    let query = query_params::<InboxQuery>(cx).ok();
    let param = |pick: fn(&InboxQuery) -> &Option<String>| query.as_ref().and_then(|query| pick(query).clone());
    let open = match param(|query| &query.mailbox) {
        Some(key) => inboxes.iter().position(|inbox| inbox.key() == key).ok_or_not_found()?,
        None => 0,
    };
    let inbox = inboxes.get(open).ok_or_not_found()?.clone();
    let sends = inbox.access >= MailboxAccess::Send;
    // Nothing leaves a mailbox until its domain publishes its DKIM key, so writing waits
    // for that, and says why.
    let domain = inbox.address.rsplit_once('@').map_or("", |(_, domain)| domain).to_owned();
    let blocked = if sends {
        let key = DkimKey::of(&db(cx), &domain).await?;
        let page = if inbox.mailbox_id.is_some() { "the domain's page under Email" } else { "the Mail server page" };
        match records::dkim_recent(&key).await {
            Dkim::Matches => None,
            Dkim::Unknown => Some(format!(
                "Writing waits: the DNS did not say whether {domain} publishes its DKIM key, which it needs to send. Reload the page to look again."
            )),
            Dkim::Missing | Dkim::Other => Some(format!(
                "Writing waits until {domain} publishes its DKIM key: add the TXT record {} that {page} shows, then reload the page.",
                key.name()
            )),
        }
    } else {
        None
    };
    let writes = sends && blocked.is_none();
    let sender_name = inbox.sender_name(&signed_in.user);
    let waiting = blocked.map(Check::Bad);
    let folder = param(|query| &query.folder);
    let sent_folder = folder.as_deref() == Some("sent");
    let spam_folder = folder.as_deref() == Some("spam");
    let here = href!(page).resolve(cx);
    let inbox_url = format!("{here}?mailbox={}", inbox.key());

    // The form, when asked for or when a message came back unsent.
    let unsent = param(|query| &query.shown).and_then(|id| once::take::<Unsent>(signed_in.user.id, &id));
    // A message that came back keeps its form, to keep what was written.
    let writing = if !sends {
        None
    } else if let Some(unsent) = unsent {
        Some(Prefill {
            to: unsent.to,
            cc: unsent.cc,
            subject: unsent.subject,
            text: unsent.text,
            answering: unsent.answering,
            problem: Some(unsent.problem),
            confirm: unsent.confirm,
        })
    } else {
        match param(|query| &query.write).as_deref().filter(|_| writes) {
            Some("new") => Some(Prefill::default()),
            Some(id) => {
                let id: u64 = id.parse().ok().ok_or_not_found()?;
                let answered = Receiver::get(cx)
                    .received_in(&inbox.address, id)
                    .await
                    .ok()
                    .flatten()
                    .ok_or_not_found()?;
                Some(reply_to(&answered))
            }
            None => None,
        }
    };

    let (messages, sent, error) = if sent_folder {
        match Sender::get(cx).sent_by(&inbox.address).await {
            Ok(sent) => (Vec::new(), grouped(sent), String::new()),
            Err(error) => (Vec::new(), Vec::new(), error),
        }
    } else {
        let shown = if spam_folder { Folder::Spam } else { Folder::Inbox };
        match Receiver::get(cx).received_at(&inbox.address, shown).await {
            Ok(messages) => (messages, Vec::new(), String::new()),
            Err(error) => (Vec::new(), Vec::new(), error),
        }
    };
    // Each inbox with its link, what kind it is, and what they may do with it.
    let links: Vec<(String, String, &'static str, &'static str, bool)> = inboxes
        .iter()
        .enumerate()
        .map(|(index, each)| {
            let kind = if each.mailbox_id.is_none() { "Server" } else { "" };
            (
                each.address.clone(),
                format!("{here}?mailbox={}", each.key()),
                kind,
                each.access.label(),
                index == open,
            )
        })
        .collect();
    let received_url = inbox_url.clone();
    let sent_url = format!("{inbox_url}&folder=sent");
    let spam_url = format!("{inbox_url}&folder=spam");
    let received_tab = !sent_folder && !spam_folder;
    let mailbox_key = inbox.key();
    let new_url = format!("{inbox_url}&write=new");
    let (to_id, cc_id, subject_id, text_id) = (element_id(cx), element_id(cx), element_id(cx), element_id(cx));
    let tab = |active: bool| {
        if active {
            "rounded-md bg-foreground/10 px-3 py-1 text-sm font-medium"
        } else {
            "rounded-md px-3 py-1 text-sm text-muted-foreground hover:text-foreground"
        }
    };

    Ok(view! {
        <div class="flex flex-1 flex-col gap-6">
            <div class="flex flex-col gap-1">
                <h1 class="text-2xl font-semibold tracking-tight">"Inbox"</h1>
                <p class="max-w-2xl text-sm text-muted-foreground">
                    "What each mailbox you read received and sent, the newest first: the last " (INBOX.to_string()) ". Reload the page to see what came in since."
                </p>
            </div>
            <div class="grid flex-1 items-start gap-4 md:grid-cols-[18rem_minmax(0,1fr)]">
                <nav aria-label="Mailboxes" class="flex flex-col gap-1 rounded-xl border border-border bg-card p-2">
                    #[key(address.clone())]
                    for (address, url, kind, access, active) in &links {
                        <a
                            href=(url)
                            aria-current=(active.then_some("page"))
                            class=(if *active { "flex flex-col gap-0.5 rounded-md bg-primary/10 px-3 py-2" } else { "flex flex-col gap-0.5 rounded-md px-3 py-2 hover:bg-foreground/5" })
                        >
                            <span class="font-mono text-sm break-all">(address)</span>
                            <span class="text-xs text-muted-foreground">
                                if !kind.is_empty() {
                                    (*kind) " · "
                                }
                                (*access)
                            </span>
                        </a>
                    }
                </nav>
                <section class="flex min-w-0 flex-col gap-3">
                    <div class="flex flex-wrap items-center justify-between gap-2">
                        <div class="flex min-w-0 flex-col">
                            <h2 class="font-mono text-sm font-semibold break-all">(&inbox.address)</h2>
                            <span class="text-xs text-muted-foreground">
                                if sends { "You read it and send as it." } else { "You read it." }
                            </span>
                        </div>
                        <div class="flex items-center gap-2">
                            <nav aria-label="Folder" class="flex items-center gap-1">
                                <a href=(&received_url) class=(tab(received_tab)) aria-current=(received_tab.then_some("page"))>"Received"</a>
                                <a href=(&spam_url) class=(tab(spam_folder)) aria-current=(spam_folder.then_some("page"))>"Spam"</a>
                                <a href=(&sent_url) class=(tab(sent_folder)) aria-current=(sent_folder.then_some("page"))>"Sent"</a>
                            </nav>
                            if writes && writing.is_none() {
                                <a href=(&new_url) class=(button_variants(ButtonVariant::Primary, ButtonSize::Sm))>
                                    icon(data: iconify_icon!("lucide:pencil"))
                                    "New message"
                                </a>
                            } else if sends && writing.is_none() {
                                button(
                                    size: ButtonSize::Sm,
                                    attrs: attributes! { type="button" disabled="" title="It sends once its domain publishes its DKIM key" },
                                    icon(data: iconify_icon!("lucide:pencil"))
                                    "New message"
                                )
                            }
                        </div>
                    </div>
                    if let Some(waiting) = &waiting {
                        check_line(check: waiting)
                    }
                    if let Some(prefill) = &writing {
                        <form method="post" action=(href!(send)) class="flex flex-col gap-3 rounded-xl border border-border bg-card p-4">
                            <input type="hidden" name="mailbox" value=(inbox.key())>
                            <input type="hidden" name="answering" value=(prefill.answering.map(|id| id.to_string()).unwrap_or_default())>
                            <p class="text-sm font-medium">
                                if prefill.answering.is_some() { "Reply" } else { "New message" }
                                <span class="font-normal text-muted-foreground">
                                    " from "
                                    if let Some(name) = &sender_name {
                                        (name) " " <span class="font-mono">"<" (&inbox.address) ">"</span>
                                    } else {
                                        <span class="font-mono">(&inbox.address)</span>
                                    }
                                </span>
                            </p>
                            field(
                                field_label(attrs: attributes! { for=(&to_id) }, "To")
                                input(attrs: attributes! { id=(&to_id) name="to" value=(&prefill.to) required="" placeholder="ana@gmail.com, bia@gmail.com" class="font-mono" autocomplete="off" autocapitalize="off" spellcheck="false" })
                            )
                            field(
                                field_label(attrs: attributes! { for=(&cc_id) }, "Cc")
                                input(attrs: attributes! { id=(&cc_id) name="cc" value=(&prefill.cc) placeholder="Optional" class="font-mono" autocomplete="off" autocapitalize="off" spellcheck="false" })
                            )
                            field(
                                field_label(attrs: attributes! { for=(&subject_id) }, "Subject")
                                input(attrs: attributes! { id=(&subject_id) name="subject" value=(&prefill.subject) autocomplete="off" })
                            )
                            field(
                                field_label(attrs: attributes! { for=(&text_id) }, "Message")
                                textarea(
                                    attrs: attributes! { id=(&text_id) name="text" class="min-h-64" maxlength=(MAX_TEXT.to_string()) },
                                    // A line break right after the tag is dropped by the browser.
                                    "\n" (&prefill.text)
                                )
                            )
                            if let Some(problem) = &prefill.problem {
                                field_error((problem))
                            }
                            <div class="flex items-center justify-end gap-2">
                                <a href=(&inbox_url) class=(button_variants(ButtonVariant::Ghost, ButtonSize::Md))>"Cancel"</a>
                                if prefill.confirm {
                                    button(
                                        variant: ButtonVariant::Outline,
                                        attrs: attributes! { type="submit" name="anyway" value="yes" disabled=((!writes).then_some("")) },
                                        "Send anyway"
                                    )
                                }
                                button(attrs: attributes! { type="submit" disabled=((!writes).then_some("")) }, icon(data: iconify_icon!("lucide:send")) "Send")
                            </div>
                        </form>
                    }
                    if !error.is_empty() {
                        <p class="rounded-lg bg-muted px-4 py-3 text-sm text-destructive">"The messages cannot be read: " (&error)</p>
                    } else if sent_folder && sent.is_empty() {
                        <p class="rounded-xl border border-dashed border-border p-10 text-center text-sm text-muted-foreground">
                            "Nothing sent from " (&inbox.address) " yet."
                        </p>
                    } else if sent_folder {
                        <ul class="divide-y divide-border rounded-xl border border-border bg-card">
                            #[key(group.id)]
                            for group in &sent {
                                sent_message(group: group)
                            }
                        </ul>
                    } else if spam_folder && messages.is_empty() {
                        <p class="rounded-xl border border-dashed border-border p-10 text-center text-sm text-muted-foreground">
                            "No spam. What you mark as spam in " (&inbox.address) " shows here, apart from what it received."
                        </p>
                    } else if messages.is_empty() {
                        <div class="flex flex-col items-center justify-center gap-3 rounded-xl border border-dashed border-border p-10 text-center">
                            <span class="flex size-12 items-center justify-center rounded-xl bg-primary/10 text-primary">
                                icon(data: iconify_icon!("lucide:inbox"), size: 24)
                            </span>
                            <h2 class="font-medium">"Nothing yet"</h2>
                            <p class="max-w-sm text-sm text-muted-foreground">
                                "Email sent to " (&inbox.address) " shows here."
                            </p>
                        </div>
                    } else {
                        <ul class="divide-y divide-border rounded-xl border border-border bg-card">
                            #[key(message.id)]
                            for message in &messages {
                                inbox_message(
                                    message: message,
                                    mailbox: &mailbox_key,
                                    reply_url: if writes && !spam_folder { format!("{inbox_url}&write={}", message.id) } else { String::new() },
                                    waits: sends && !writes && !spam_folder
                                )
                            }
                        </ul>
                    }
                </section>
            </div>
        </div>
    })
}

/// The form filled in to answer `message`: to whoever it asks answers to go to, under
/// its subject, with its text quoted.
fn reply_to(message: &Received) -> Prefill {
    let parsed = MessageParser::default().parse_headers(&message.message);
    let address = parsed.as_ref().and_then(|parsed| {
        parsed
            .reply_to()
            .and_then(|list| list.first())
            .or_else(|| parsed.from().and_then(|list| list.first()))
            .and_then(|mailbox| mailbox.address().map(str::to_owned))
    });
    let to = address.unwrap_or_else(|| message.from.clone());
    let who = message.sender.clone().unwrap_or_else(|| to.clone());
    let when = time_zone::at(jiff::Timestamp::from_second(message.at).unwrap_or_default())
        .strftime("%Y-%m-%d %H:%M")
        .to_string();
    Prefill {
        to,
        subject: compose::reply_subject(message.subject.as_deref().unwrap_or_default()),
        text: compose::quoted(&message.text, &who, &when),
        answering: Some(message.id),
        ..Prefill::default()
    }
}

/// A message sent, once for all its recipients, with how it went for each.
struct SentGroup {
    /// The ID of its first row, which names it on the page.
    id: u64,
    at: i64,
    subject: String,
    text: String,
    /// Each recipient, with how its delivery went and the color that says so.
    recipients: Vec<(String, String, &'static str)>,
}

/// The rows of `sent`, a row for each recipient, as the messages they are: rows queued
/// together with the same message are one.
fn grouped(sent: Vec<Sent>) -> Vec<SentGroup> {
    let mut groups: Vec<(i64, Vec<u8>, SentGroup)> = Vec::new();
    for row in sent {
        let (status, color) = status(&row);
        if let Some((_, _, group)) = groups
            .iter_mut()
            .find(|(at, message, _)| *at == row.queued_at && *message == row.message)
        {
            group.recipients.push((row.to, status, color));
            continue;
        }
        let parsed = MessageParser::default().parse(&row.message);
        let subject = parsed
            .as_ref()
            .and_then(|parsed| parsed.subject().map(str::to_owned))
            .filter(|subject| !subject.trim().is_empty())
            .unwrap_or_else(|| "(no subject)".to_owned());
        let text = parsed
            .as_ref()
            .and_then(|parsed| parsed.body_text(0).map(|text| text.into_owned()))
            .unwrap_or_default();
        groups.push((
            row.queued_at,
            row.message,
            SentGroup {
                id: row.id,
                at: row.queued_at,
                subject,
                text,
                recipients: vec![(row.to, status, color)],
            },
        ));
    }
    groups.into_iter().map(|(_, _, group)| group).collect()
}

/// How a message's delivery to one recipient went, and the color that says so.
fn status(sent: &Sent) -> (String, &'static str) {
    match sent.state {
        OutgoingState::Queued if sent.attempts == 0 => ("Sending…".to_owned(), "text-muted-foreground"),
        OutgoingState::Queued => (
            format!(
                "Trying again at {}",
                time_zone::at(jiff::Timestamp::from_second(sent.next_attempt_at).unwrap_or_default()).strftime("%H:%M")
            ),
            "text-amber-700 dark:text-amber-400",
        ),
        OutgoingState::Sent => ("Sent".to_owned(), "text-emerald-600 dark:text-emerald-400"),
        OutgoingState::Failed => (format!("Failed: {}", sent.reply), "text-destructive"),
    }
}

/// A message sent, which opens to its text and how it went for each recipient.
#[component]
async fn sent_message(group: &SentGroup) -> Result<impl View> {
    let to: Vec<&str> = group.recipients.iter().map(|(to, _, _)| to.as_str()).collect();
    let to = to.join(", ");
    // The status of the first recipient stands for all in the list, unless they differ.
    let summary = match group.recipients.as_slice() {
        [(_, status, color)] => (status.clone(), *color),
        many if many.iter().all(|(_, status, _)| status == "Sent") => ("Sent".to_owned(), "text-emerald-600 dark:text-emerald-400"),
        _ => ("See each recipient".to_owned(), "text-muted-foreground"),
    };

    Ok(view! {
        <li>
            <details class="group">
                <summary class="flex cursor-pointer items-start gap-3 px-4 py-3 select-none">
                    icon(data: iconify_icon!("lucide:chevron-right"), size: 14, attrs: attributes! { class="mt-1 shrink-0 transition-transform group-open:rotate-90" })
                    <div class="flex min-w-0 flex-1 flex-col gap-0.5">
                        <span class="truncate text-sm font-medium">"To " (&to)</span>
                        <span class="truncate text-sm text-muted-foreground">(&group.subject)</span>
                    </div>
                    <div class="flex shrink-0 flex-col items-end gap-0.5 text-xs">
                        <span class=(summary.1)>(&summary.0)</span>
                        <span class="text-muted-foreground">created_at(seconds: group.at)</span>
                    </div>
                </summary>
                <div class="flex flex-col gap-3 border-t border-border px-4 py-3">
                    <dl class="grid grid-cols-1 gap-x-4 gap-y-1 text-xs sm:grid-cols-[minmax(0,16rem)_minmax(0,1fr)]">
                        #[key(recipient.clone())]
                        for (recipient, status, color) in &group.recipients {
                            <dt class="font-mono break-all">(recipient)</dt>
                            <dd class=(format!("break-all {color}"))>(status)</dd>
                        }
                    </dl>
                    <pre class="max-h-[32rem] overflow-y-auto rounded-md bg-muted/40 px-3 py-2 font-sans text-sm whitespace-pre-wrap break-words">(&group.text)</pre>
                </div>
            </details>
        </li>
    })
}

/// A message of the inbox of `mailbox`, which opens to who sent it, when, and its text,
/// with the message as it arrived under that, the button that moves it to spam or back,
/// and the link that answers it when `reply_url` is one, shown but off while the mailbox
/// `waits` to send.
#[component]
async fn inbox_message(message: &Received, mailbox: &str, reply_url: String, waits: bool) -> Result<impl View> {
    let subject = message
        .subject
        .as_deref()
        .filter(|subject| !subject.trim().is_empty())
        .unwrap_or("(no subject)");
    let sender = message
        .sender
        .as_deref()
        .unwrap_or(if message.from.is_empty() { "A mail server" } else { &message.from });
    // The name alone in the list, as in `Ana Silva <ana@example.com>`.
    let name = sender
        .split_once(" <")
        .map_or(sender, |(name, _)| name.trim_matches('"'));
    let when = time_zone::at(jiff::Timestamp::from_second(message.at).unwrap_or_default())
        .strftime("%Y-%m-%d %H:%M")
        .to_string();
    let to = message.to.join(", ");
    let original: String = String::from_utf8_lossy(&message.message).chars().take(64 * 1024).collect();
    let (spam_value, spam_label, spam_icon) = match message.spam {
        Some(_) => ("no", "Not spam", iconify_icon!("lucide:inbox")),
        None => ("yes", "Mark as spam", iconify_icon!("lucide:shield-alert")),
    };

    Ok(view! {
        <li>
            <details class="group">
                <summary class="flex cursor-pointer items-start gap-3 px-4 py-3 select-none">
                    icon(data: iconify_icon!("lucide:chevron-right"), size: 14, attrs: attributes! { class="mt-1 shrink-0 transition-transform group-open:rotate-90" })
                    <div class="flex min-w-0 flex-1 flex-col gap-0.5">
                        <span class="truncate text-sm font-medium">(name)</span>
                        <span class="truncate text-sm text-muted-foreground">(subject)</span>
                    </div>
                    <span class="shrink-0 text-xs text-muted-foreground" title=(&when)>created_at(seconds: message.at)</span>
                </summary>
                <div class="flex flex-col gap-3 border-t border-border px-4 py-3">
                    <div class="flex flex-wrap items-start justify-between gap-3">
                        <dl class="grid grid-cols-1 gap-x-4 gap-y-1 text-xs sm:grid-cols-[4rem_minmax(0,1fr)]">
                            <dt class="font-medium">"From"</dt>
                            <dd class="break-all text-muted-foreground">(sender)</dd>
                            <dt class="font-medium">"To"</dt>
                            <dd class="break-all text-muted-foreground">(&to)</dd>
                            <dt class="font-medium">"Date"</dt>
                            <dd class="text-muted-foreground">(&when)</dd>
                            if let Some(why) = &message.spam {
                                <dt class="font-medium">"Spam"</dt>
                                <dd class="text-amber-700 dark:text-amber-400">(why)</dd>
                            }
                        </dl>
                        <div class="flex items-center gap-2">
                        <form method="post" action=(href!(mark_spam))>
                            <input type="hidden" name="mailbox" value=(mailbox)>
                            <input type="hidden" name="id" value=(message.id.to_string())>
                            <input type="hidden" name="spam" value=(spam_value)>
                            button(variant: ButtonVariant::Ghost, size: ButtonSize::Sm, attrs: attributes! { type="submit" }, icon(data: spam_icon) (spam_label))
                        </form>
                        if !reply_url.is_empty() {
                            <a href=(&reply_url) class=(button_variants(ButtonVariant::Outline, ButtonSize::Sm))>
                                icon(data: iconify_icon!("lucide:reply"))
                                "Reply"
                            </a>
                        } else if waits {
                            button(
                                variant: ButtonVariant::Outline,
                                size: ButtonSize::Sm,
                                attrs: attributes! { type="button" disabled="" title="It sends once its domain publishes its DKIM key" },
                                icon(data: iconify_icon!("lucide:reply"))
                                "Reply"
                            )
                        }
                        </div>
                    </div>
                    <pre class="max-h-[32rem] overflow-y-auto rounded-md bg-muted/40 px-3 py-2 font-sans text-sm whitespace-pre-wrap break-words">(&message.text)</pre>
                    <details class="group/original rounded-md border border-border">
                        <summary class="flex cursor-pointer items-center gap-2 px-3 py-2 text-xs font-medium select-none">
                            icon(data: iconify_icon!("lucide:chevron-right"), size: 12, attrs: attributes! { class="shrink-0 transition-transform group-open/original:rotate-90" })
                            "The message as it arrived"
                        </summary>
                        <pre class="max-h-96 overflow-auto border-t border-border bg-muted/40 px-3 py-2 font-mono text-xs">(&original)</pre>
                    </details>
                </div>
            </details>
        </li>
    })
}

/// The form that moves a message of an inbox to its spam, or back.
#[derive(Deserialize)]
struct SpamForm {
    mailbox: String,
    id: u64,
    /// `yes` to move it to spam, `no` to move it back.
    spam: String,
}

/// Moves a message of one of the signed-in user's inboxes to its spam, or back, and
/// shows the folder it came from.
#[route(POST "./mark-spam")]
async fn mark_spam(cx: &Cx, Form(form): Form<SpamForm>) -> Result<SeeOther> {
    let (signed_in, _, _) = require_panel(cx).await?;
    let spam = form.spam == "yes";
    let marked = inbox::mark_spam(&db(cx), Receiver::get(cx), &signed_in.user, &form.mailbox, form.id, spam).await?;
    if let Err(problem) = marked {
        return Err(bad_request(problem).into());
    }
    let back = if spam { "" } else { "&folder=spam" };
    Ok(see_other(format!("{}?mailbox={}{back}", href!(page).resolve(cx), form.mailbox)))
}

/// The form that sends a message from an inbox.
#[derive(Deserialize)]
struct SendForm {
    mailbox: String,
    #[serde(default)]
    to: String,
    #[serde(default)]
    cc: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    text: String,
    /// The ID of the message it answers, or nothing.
    #[serde(default)]
    answering: String,
    /// `yes` to send it to the addresses on the suppression list too.
    #[serde(default)]
    anyway: String,
}

/// Sends a message from one of the inboxes the signed-in user may send from, and shows
/// what that inbox sent. One that cannot be sent goes back to the form, with why.
#[route(POST "./send")]
async fn send(cx: &Cx, Form(form): Form<SendForm>) -> Result<SeeOther> {
    let (signed_in, _, _) = require_panel(cx).await?;
    let answering = form.answering.trim().parse().ok();
    let written = Written {
        to: &form.to,
        cc: &form.cc,
        subject: &form.subject,
        text: &form.text,
        answering,
    };
    let inbox_url = format!("{}?mailbox={}", href!(page).resolve(cx), form.mailbox);
    // An address on the suppression list is written to only once confirmed.
    let held = if form.anyway == "yes" {
        None
    } else {
        inbox::suppressed(&db(cx), &signed_in.user, &form.mailbox, &written).await?
    };
    let sent = match held {
        Some(problem) => Err((problem, true)),
        None => inbox::send(&db(cx), Receiver::get(cx), Sender::get(cx), &signed_in.user, &form.mailbox, &written)
            .await?
            .map_err(|problem| (problem, false)),
    };
    match sent {
        Ok(()) => Ok(see_other(format!("{inbox_url}&folder=sent"))),
        Err((problem, confirm)) => {
            let unsent = Unsent {
                to: form.to,
                cc: form.cc,
                subject: form.subject,
                text: form.text,
                answering,
                problem,
                confirm,
            };
            let id = once::leave(signed_in.user.id, unsent);
            Ok(see_other(format!("{inbox_url}&shown={id}")))
        }
    }
}
