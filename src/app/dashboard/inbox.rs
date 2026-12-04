//! The signed-in user's inboxes, laid out as people know from Gmail: the mailboxes they
//! read down the side, each with its folders and how many messages they have not read,
//! a page of messages, and a message opened in its place. Whose mailbox it is, or who
//! was given it on the Users page, reads it here: see
//! [`inbox`](crate::features::inbox). The super admin also reads the mail server's own,
//! postmaster and abuse. Whoever may read and send writes new messages in a window, and
//! answers under the message, signed with the DKIM key of the mailbox's domain.
//!
//! Each person reads on their own: a message one opens stays unread for the others,
//! who see who read it and who answered it, here or from their own email, so that
//! nobody answers twice.
//!
//! What a message says comes from anyone, so its HTML shows in a frame of its own, made
//! safe and served with a policy that runs nothing and loads no image from elsewhere
//! until the reader asks: see [`content`]. Its files download, and never open in the
//! panel.

use std::collections::{HashMap, HashSet};

use mail_parser::MessageParser;
use serde::Deserialize;
use topcoat::{
    Result,
    context::Cx,
    icon::{IconData, icon, iconify::iconify_icon},
    router::{
        content::Form,
        error::{RouterErrorExt, SeeOther, bad_request, see_other},
        header::{
            CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HeaderName,
            REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
        },
        href, page, query_params, route,
    },
    view::{View, attributes, component, view},
};
use topcoat::asset::asset;

use super::mail_server::{Check, check_line};
use super::projects::created_at;
use super::{once, require_panel};
use crate::components::button::{ButtonSize, ButtonVariant, button, button_variants};
use crate::components::field::field_error;
use crate::db::db;
use crate::features::inbox::{self, Inbox, MAX_TEXT, MailboxAccess, Written, inboxes_of};
use crate::features::mail_server::compose;
use crate::features::mail_server::content::{self, Attachment, Body};
use crate::features::mail_server::dkim::DkimKey;
use crate::features::mail_server::receiver::{Folder, Received, Receiver};
use crate::features::mail_server::records::{self, Dkim};
use crate::features::mail_server::sender::{OutgoingState, Sender, Sent};
use crate::features::time_zone;
use crate::features::user::User;

/// How many messages a page lists.
const PER_PAGE: usize = 50;

/// How many characters of a message the list shows after its subject.
const SNIPPET: usize = 140;

/// The page's address: the inbox it opens, by its key, such as `m12` or `postmaster`,
/// the first without one; its folder, `sent` or `spam`, its inbox without one; the page
/// of the folder, from 1; the message opened, with `images` once its reader asks for its
/// images; `new`, or the ID of a message to answer, to write; and a message that could
/// not be sent, left by [`send`].
#[query_params]
struct InboxQuery {
    mailbox: Option<String>,
    folder: Option<String>,
    page: Option<usize>,
    open: Option<u64>,
    images: Option<String>,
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

/// A folder of an inbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    Inbox,
    Sent,
    Spam,
}

impl Shown {
    const ALL: [Shown; 3] = [Shown::Inbox, Shown::Sent, Shown::Spam];

    /// The folder `key` names in the page's address: its inbox without one.
    fn parse(key: Option<&str>) -> Shown {
        match key {
            Some("sent") => Shown::Sent,
            Some("spam") => Shown::Spam,
            _ => Shown::Inbox,
        }
    }

    /// Its name in the page's address, empty for the inbox.
    fn key(self) -> &'static str {
        match self {
            Shown::Inbox => "",
            Shown::Sent => "sent",
            Shown::Spam => "spam",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Shown::Inbox => "Inbox",
            Shown::Sent => "Sent",
            Shown::Spam => "Spam",
        }
    }

    fn symbol(self) -> IconData {
        match self {
            Shown::Inbox => iconify_icon!("lucide:inbox"),
            Shown::Sent => iconify_icon!("lucide:send"),
            Shown::Spam => iconify_icon!("lucide:shield-alert"),
        }
    }
}

/// The links of the page, from where it is.
struct Links {
    /// The page's own address, without its query.
    base: String,
    /// The inbox open, by its key.
    mailbox: String,
    folder: Shown,
    /// The page of the folder, from 1.
    page: usize,
}

impl Links {
    /// The first page of `folder` of the inbox of `mailbox`.
    fn folder_of(&self, mailbox: &str, folder: Shown) -> String {
        match folder {
            Shown::Inbox => format!("{}?mailbox={mailbox}", self.base),
            folder => format!("{}?mailbox={mailbox}&folder={}", self.base, folder.key()),
        }
    }

    /// Page `number` of the folder open.
    fn page(&self, number: usize) -> String {
        let folder = self.folder_of(&self.mailbox, self.folder);
        if number > 1 { format!("{folder}&page={number}") } else { folder }
    }

    /// The page of the folder open, where a message goes back to.
    fn list(&self) -> String {
        self.page(self.page)
    }

    /// The message of `id` opened, in the folder open.
    fn open(&self, id: u64) -> String {
        format!("{}&open={id}", self.list())
    }

    /// The window that writes a new message, over the folder open.
    fn new_message(&self) -> String {
        format!("{}&write=new", self.list())
    }

    /// The message of `id` opened, with the answer to it being written.
    fn answer(&self, id: u64) -> String {
        format!("{}&write={id}", self.open(id))
    }
}

/// A mailbox down the side, with its folders when it is open.
struct NavMailbox {
    local: String,
    domain: String,
    /// One of the mail server's own, rather than an organization's.
    server: bool,
    url: String,
    open: bool,
    unread: usize,
    /// Each folder, while it is open: where it goes, whether it is the one shown, and how
    /// many of its messages are unread.
    folders: Vec<(Shown, String, bool, usize)>,
}

/// What someone did with a message, which the people who read it see: read it, or
/// answered it.
struct Done {
    symbol: IconData,
    text: String,
    at: i64,
}

/// A message received, opened.
struct Opened {
    message: Received,
    /// Who sent it, and their address.
    name: String,
    address: String,
    kind: OpenedBody,
    files: Vec<(Attachment, String)>,
    done: Vec<Done>,
}

/// What an opened message says, as the page shows it.
enum OpenedBody {
    Text(String),
    /// Its HTML, in a frame loaded from `url`, with whether its images elsewhere wait,
    /// and the address that shows them.
    Frame { url: String, blocked: bool, images_url: String },
}

/// A message sent, once for all its recipients, with how it went for each.
struct SentGroup {
    /// The ID of its first row, which names it on the page.
    id: u64,
    at: i64,
    subject: String,
    text: String,
    /// Who wrote it, as the page names them, if known.
    by: Option<String>,
    /// Each recipient, with how its delivery went and the color that says so.
    recipients: Vec<(String, String, &'static str)>,
    message: Vec<u8>,
}

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let (signed_in, _, _) = require_panel(cx).await?;
    let user = &signed_in.user;
    let inboxes = inboxes_of(&db(cx), user).await?;
    let query = query_params::<InboxQuery>(cx).ok();
    let param = |pick: fn(&InboxQuery) -> &Option<String>| query.as_ref().and_then(|query| pick(query).clone());
    let open_index = match param(|query| &query.mailbox) {
        Some(key) => inboxes.iter().position(|inbox| inbox.key() == key).ok_or_not_found()?,
        None => 0,
    };
    let inbox = inboxes.get(open_index).ok_or_not_found()?.clone();
    let folder = Shown::parse(param(|query| &query.folder).as_deref());
    let page_number = query.as_ref().and_then(|query| query.page).unwrap_or(1).max(1);
    let opened_id = query.as_ref().and_then(|query| query.open);
    let images = param(|query| &query.images).as_deref() == Some("1");
    let links = Links {
        base: href!(page).resolve(cx),
        mailbox: inbox.key(),
        folder,
        page: page_number,
    };
    let receiver = Receiver::get(cx);
    let sender = Sender::get(cx);

    // Nothing leaves a mailbox until its domain publishes its DKIM key, so writing waits
    // for that, and says why.
    let sends = inbox.access >= MailboxAccess::Send;
    let blocked = if sends { dkim_wait(cx, &inbox).await? } else { None };
    let writes = sends && blocked.is_none();
    let waiting = blocked.map(Check::Bad);
    let sender_name = inbox.sender_name(user);

    // The people of the panel, to name who read and who answered.
    let people = User::list(cx).await?;
    let name_of_user: HashMap<u64, String> =
        people.iter().map(|person| (person.id, format!("{} {}", person.first_name, person.last_name))).collect();
    let name_by_email: HashMap<String, String> = people
        .iter()
        .map(|person| (person.email.clone(), format!("{} {}", person.first_name, person.last_name)))
        .collect();

    // The form, when asked for or when a message came back unsent. A message that came
    // back keeps its form, to keep what was written.
    let unsent = param(|query| &query.shown).and_then(|id| once::take::<Unsent>(user.id, &id));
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
                let answered = receiver.received_in(&inbox.address, id).await.ok().flatten().ok_or_not_found()?;
                Some(reply_to(&answered))
            }
            None => None,
        }
    };
    // An answer is written under the message it answers, which is opened for it.
    let opened_id = opened_id.or(writing.as_ref().and_then(|prefill| prefill.answering));
    let (composing, answering) = match writing {
        Some(prefill) if prefill.answering.is_some() => (None, Some(prefill)),
        Some(prefill) => (Some(prefill), None),
        None => (None, None),
    };

    // The message opened, or the page of the folder.
    let mut opened = None;
    let mut opened_sent = None;
    let mut messages = Vec::new();
    let mut sent_groups = Vec::new();
    let mut total = 0;
    let mut error = String::new();
    let mut answered_ids = HashSet::new();
    let mut read_ids = HashSet::new();
    match (folder, opened_id) {
        (Shown::Sent, Some(id)) => {
            let rows = sender.sent_group(&inbox.address, id).await.unwrap_or_default();
            let group = grouped(rows, &name_by_email, user).into_iter().next().ok_or_not_found()?;
            let kind = opened_body(&links, &inbox, group.id, true, images, &group.message);
            opened_sent = Some((group, kind));
        }
        (_, Some(id)) => {
            let message = receiver.received_in(&inbox.address, id).await.ok().flatten().ok_or_not_found()?;
            if receiver.set_read(&inbox.address, id, user.id, true).await.is_err() {
                // Reading it still works when the note that it was read cannot be kept.
            }
            let readers = receiver.readers(id).await.unwrap_or_default();
            let answers = sender.answers_to(vec![id]).await.unwrap_or_default();
            let mut done: Vec<Done> = readers
                .into_iter()
                .filter(|(reader, _)| *reader != user.id)
                .filter_map(|(reader, at)| {
                    Some(Done {
                        symbol: iconify_icon!("lucide:eye"),
                        text: format!("Read by {}", name_of_user.get(&reader)?),
                        at,
                    })
                })
                .collect();
            done.extend(answers.into_iter().map(|answer| Done {
                symbol: iconify_icon!("lucide:reply"),
                text: answered_by(&answer.by, &name_by_email, user),
                at: answer.at,
            }));
            done.sort_by_key(|done| done.at);
            let files = content::attachments(&message.message)
                .into_iter()
                .map(|attachment| {
                    let url = file_url(&links.base, &inbox, id, attachment.part, false);
                    (attachment, url)
                })
                .collect();
            let (name, address) = person(&message);
            let kind = opened_body(&links, &inbox, id, false, images, &message.message);
            opened = Some(Opened {
                message,
                name,
                address,
                kind,
                files,
                done,
            });
        }
        (Shown::Sent, None) => match sender.sent_page(&inbox.address, page_number - 1, PER_PAGE).await {
            Ok((rows, rows_total)) => {
                sent_groups = grouped(rows, &name_by_email, user);
                total = rows_total;
            }
            Err(problem) => error = problem,
        },
        (shown, None) => {
            let in_folder = if shown == Shown::Spam { Folder::Spam } else { Folder::Inbox };
            match receiver.page_at(&inbox.address, in_folder, page_number - 1, PER_PAGE).await {
                Ok(page) => {
                    let ids: Vec<u64> = page.messages.iter().map(|message| message.id).collect();
                    answered_ids = sender
                        .answers_to(ids)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|answer| answer.email_id)
                        .collect();
                    read_ids = receiver.read_by(user.id).await.unwrap_or_default();
                    messages = page.messages;
                    total = page.total;
                }
                Err(problem) => error = problem,
            }
        }
    }

    // Down the side: each inbox, with how many it holds unread, counted once the message
    // opened is read.
    let addresses: Vec<String> = inboxes.iter().map(|each| each.address.clone()).collect();
    let unread = receiver.unread(addresses, user.id).await.unwrap_or_default();
    let nav: Vec<NavMailbox> = inboxes
        .iter()
        .enumerate()
        .map(|(index, each)| {
            let (inbox_unread, spam_unread) = unread.get(index).copied().unwrap_or_default();
            let (local, domain) = each.address.split_once('@').unwrap_or((&each.address, ""));
            let key = each.key();
            let open = index == open_index;
            NavMailbox {
                local: local.to_owned(),
                domain: domain.to_owned(),
                server: each.mailbox_id.is_none(),
                url: links.folder_of(&key, Shown::Inbox),
                open,
                unread: inbox_unread,
                folders: if open {
                    Shown::ALL
                        .into_iter()
                        .map(|shown| {
                            let count = match shown {
                                Shown::Inbox => inbox_unread,
                                Shown::Spam => spam_unread,
                                Shown::Sent => 0,
                            };
                            (shown, links.folder_of(&key, shown), shown == folder, count)
                        })
                        .collect()
                } else {
                    Vec::new()
                },
            }
        })
        .collect();

    let first = (page_number - 1) * PER_PAGE;
    let shown_count = if folder == Shown::Sent { total.min(first + PER_PAGE) } else { (first + messages.len()).min(total) };
    let range = if total == 0 { String::new() } else { format!("{}–{} of {}", first + 1, shown_count, total) };
    let previous = (page_number > 1).then(|| links.page(page_number - 1));
    let next = (first + PER_PAGE < total).then(|| links.page(page_number + 1));
    let list_url = links.list();
    let new_url = links.new_message();
    let mailbox_key = inbox.key();
    let inbox_local = inbox.address.split('@').next().unwrap_or_default().to_owned();
    let nothing_sent = format!("What {} sends shows here.", inbox.address);
    let nothing_yet = format!("Email sent to {} shows here.", inbox.address);
    let reading = opened.is_some() || opened_sent.is_some();

    Ok(view! {
        <div class="-m-6 flex min-h-[calc(100svh-3.5rem)] flex-1">
            <aside class="sticky top-0 hidden max-h-svh w-64 shrink-0 flex-col gap-4 self-start overflow-y-auto p-3 md:flex">
                compose_button(url: &new_url, writes: writes, sends: sends)
                mailbox_nav(mailboxes: &nav)
            </aside>
            <section class="flex min-w-0 flex-1 flex-col md:border-l md:border-border">
                <details class="group border-b border-border md:hidden">
                    <summary class="flex cursor-pointer list-none items-center gap-2 px-4 py-3 text-sm font-medium select-none">
                        icon(data: folder.symbol(), size: 16)
                        <span class="min-w-0 flex-1 truncate">(&inbox_local) " · " (folder.label())</span>
                        icon(data: iconify_icon!("lucide:chevron-down"), size: 16, attrs: attributes! { class="transition-transform group-open:rotate-180" })
                    </summary>
                    <div class="flex flex-col gap-4 px-3 pb-3">
                        compose_button(url: &new_url, writes: writes, sends: sends)
                        mailbox_nav(mailboxes: &nav)
                    </div>
                </details>
                if let Some(waiting) = &waiting {
                    <div class="border-b border-border px-4 py-2">
                        check_line(check: waiting)
                    </div>
                }
                if reading {
                    <div class="flex h-12 shrink-0 items-center gap-1 border-b border-border px-2">
                        <a href=(&list_url) title="Back" aria-label="Back" class=(button_variants(ButtonVariant::Ghost, ButtonSize::Icon))>
                            icon(data: iconify_icon!("lucide:arrow-left"))
                        </a>
                        if let Some(opened) = &opened {
                            reading_actions(
                                mailbox: &mailbox_key,
                                id: opened.message.id,
                                spam: opened.message.spam.is_some(),
                                folder: folder.key(),
                                page_number: page_number,
                                reply_url: if writes && opened.message.spam.is_none() { links.answer(opened.message.id) } else { String::new() },
                                waits: sends && !writes
                            )
                        }
                    </div>
                } else {
                    <div class="flex h-12 shrink-0 items-center gap-2 border-b border-border px-4">
                        <h1 class="min-w-0 flex-1 truncate text-sm font-semibold">
                            (folder.label())
                            <span class="font-normal text-muted-foreground">" · " (&inbox.address)</span>
                        </h1>
                        <span class="text-xs text-muted-foreground tabular-nums max-sm:hidden">(&range)</span>
                        pager(previous: previous.as_deref().unwrap_or(""), next: next.as_deref().unwrap_or(""))
                        <a href=(&list_url) title="Refresh" aria-label="Refresh" class=(button_variants(ButtonVariant::Ghost, ButtonSize::Icon))>
                            icon(data: iconify_icon!("lucide:rotate-cw"))
                        </a>
                    </div>
                }
                if folder == Shown::Spam && !reading {
                    <p class="border-b border-border bg-muted/40 px-4 py-2 text-xs text-muted-foreground">
                        "Spam stays here, apart from the inbox, and is never copied to the mailbox's members."
                    </p>
                }
                <div class="flex flex-1 flex-col">
                    if let Some(opened) = &opened {
                        opened_message(opened: opened, inbox: &inbox, answering: answering.as_ref(), sender_name: sender_name.as_deref(), writes: writes)
                    } else if let Some((group, kind)) = &opened_sent {
                        opened_sent_message(group: group, kind: kind, inbox: &inbox)
                    } else if !error.is_empty() {
                        <p class="m-4 rounded-lg bg-muted px-4 py-3 text-sm text-destructive">"The messages cannot be read: " (&error)</p>
                    } else if folder == Shown::Sent && sent_groups.is_empty() {
                        empty(symbol: iconify_icon!("lucide:send"), title: "Nothing sent yet", text: &nothing_sent)
                    } else if folder == Shown::Sent {
                        <ul class="flex flex-col">
                            #[key(group.id)]
                            for group in &sent_groups {
                                sent_row(group: group, url: links.open(group.id))
                            }
                        </ul>
                    } else if messages.is_empty() && folder == Shown::Spam {
                        empty(symbol: iconify_icon!("lucide:shield-check"), title: "No spam", text: "What fails its sender's checks, comes from a blocklisted server, or someone marks as spam shows here.")
                    } else if messages.is_empty() {
                        empty(symbol: iconify_icon!("lucide:inbox"), title: "Nothing here yet", text: &nothing_yet)
                    } else {
                        <ul class="flex flex-col">
                            #[key(message.id)]
                            for message in &messages {
                                message_row(
                                    message: message,
                                    url: links.open(message.id),
                                    unread: !read_ids.contains(&message.id),
                                    answered: answered_ids.contains(&message.id)
                                )
                            }
                        </ul>
                    }
                </div>
            </section>
        </div>
        if let Some(prefill) = &composing {
            compose_window(inbox: &inbox, prefill: prefill, sender_name: sender_name.as_deref(), close: &list_url, writes: writes)
        }
        <script type="module" src=(asset!("assets/inbox.js"))></script>
    })
}

/// Why the inbox may not write yet, if it may not: its domain does not publish its DKIM
/// key, or the DNS did not say.
async fn dkim_wait(cx: &Cx, inbox: &Inbox) -> Result<Option<String>> {
    let domain = inbox.address.rsplit_once('@').map_or("", |(_, domain)| domain).to_owned();
    let key = DkimKey::of(&db(cx), &domain).await?;
    let shown_on = if inbox.mailbox_id.is_some() { "the domain's DNS tab under Email" } else { "the Mail server page" };
    Ok(match records::dkim_recent(&key).await {
        Dkim::Matches => None,
        Dkim::Unknown => Some(format!(
            "Writing waits: the DNS did not say whether {domain} publishes its DKIM key, which it needs to send. Reload the page to look again."
        )),
        Dkim::Missing | Dkim::Other => Some(format!(
            "Writing waits until {domain} publishes its DKIM key: add the TXT record {} that {shown_on} shows, then reload the page.",
            key.name()
        )),
    })
}

/// How the page shows what a message says: its text, or a frame for its HTML.
fn opened_body(links: &Links, inbox: &Inbox, id: u64, sent: bool, images: bool, message: &[u8]) -> OpenedBody {
    match content::body(message, images, |_| String::new()) {
        Body::Text(text) => OpenedBody::Text(text),
        Body::Html { blocked_images, .. } => {
            let kind = if sent { "&sent=1" } else { "" };
            let url = format!("{}/message?mailbox={}&id={id}{kind}{}", links.base, inbox.key(), if images { "&images=1" } else { "" });
            let open = links.open(id);
            OpenedBody::Frame {
                url,
                blocked: blocked_images && !images,
                images_url: format!("{open}&images=1"),
            }
        }
    }
}

/// The address that downloads part `part` of the message of `id` in `inbox`, or shows it
/// as an image when `inline`.
fn file_url(base: &str, inbox: &Inbox, id: u64, part: usize, inline: bool) -> String {
    let inline = if inline { "&inline=1" } else { "" };
    format!("{base}/file?mailbox={}&id={id}&part={part}{inline}", inbox.key())
}

/// Who sent `message`, by name, and their address.
fn person(message: &Received) -> (String, String) {
    let sender = message.sender.clone().unwrap_or_default();
    let (name, address) = match sender.rsplit_once(" <") {
        Some((name, address)) => (name.trim().trim_matches('"').to_owned(), address.trim_end_matches('>').to_owned()),
        None => (String::new(), sender),
    };
    let address = if address.is_empty() { message.from.clone() } else { address };
    let name = if !name.is_empty() {
        name
    } else if !address.is_empty() {
        address.clone()
    } else {
        "A mail server".to_owned()
    };
    (name, address)
}

/// Who answered a message, from `by`, the email they sign in with or a member's address,
/// as `user` reads it.
fn answered_by(by: &str, name_by_email: &HashMap<String, String>, user: &User) -> String {
    if by.is_empty() {
        "Answered".to_owned()
    } else if by == user.email {
        "Answered by you".to_owned()
    } else if let Some(name) = name_by_email.get(by) {
        format!("Answered by {name}")
    } else {
        format!("Answered by {by}, from their own email")
    }
}

/// When a message came, as the list shows it: the time today, the day this year, and
/// the date before.
fn short_time(at: i64) -> String {
    let moment = time_zone::at(jiff::Timestamp::from_second(at).unwrap_or_default());
    let now = time_zone::at(jiff::Timestamp::now());
    if moment.date() == now.date() {
        moment.strftime("%H:%M").to_string()
    } else if moment.year() == now.year() {
        format!("{} {}", moment.strftime("%b"), moment.day())
    } else {
        format!("{} {}, {}", moment.strftime("%b"), moment.day(), moment.year())
    }
}

/// When a message came, in full.
fn long_time(at: i64) -> String {
    time_zone::at(jiff::Timestamp::from_second(at).unwrap_or_default())
        .strftime("%a, %b %-d, %Y, %H:%M")
        .to_string()
}

/// The colors a person's initial shows on, one picked by their address.
const AVATARS: [&str; 8] = [
    "bg-sky-600", "bg-emerald-600", "bg-violet-600", "bg-amber-600", "bg-rose-600", "bg-teal-600", "bg-indigo-600",
    "bg-fuchsia-600",
];

/// The classes of the circle with the initial of whoever has `address`.
fn avatar_color(address: &str) -> &'static str {
    let sum: usize = address.bytes().map(usize::from).sum();
    AVATARS[sum % AVATARS.len()]
}

/// The initial of `name`, in uppercase.
fn initial(name: &str) -> String {
    name.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().collect()).unwrap_or_else(|| "?".to_owned())
}

/// The button that opens the window to write, off while the inbox waits to send, and
/// left out for an inbox only read.
#[component]
async fn compose_button(url: &str, writes: bool, sends: bool) -> Result<impl View> {
    let class = "inline-flex items-center gap-3 self-start rounded-2xl bg-primary px-5 py-3.5 text-sm font-medium text-primary-foreground shadow-sm transition-colors hover:bg-primary/90";
    Ok(view! {
        if writes {
            <a href=(url) class=(class)>
                icon(data: iconify_icon!("lucide:pencil"), size: 18)
                "Compose"
            </a>
        } else if sends {
            <span class=(format!("{class} pointer-events-none opacity-50")) title="It sends once its domain publishes its DKIM key">
                icon(data: iconify_icon!("lucide:pencil"), size: 18)
                "Compose"
            </span>
        }
    })
}

/// The mailboxes down the side, each with its unread messages, and the folders of the
/// one open.
#[component]
async fn mailbox_nav(mailboxes: &[NavMailbox]) -> Result<impl View> {
    Ok(view! {
        <nav aria-label="Mailboxes" class="flex flex-col gap-0.5">
            <span class="px-3 pb-1 text-xs font-medium tracking-wide text-muted-foreground uppercase">"Mailboxes"</span>
            #[key(format!("{}@{}", mailbox.local, mailbox.domain))]
            for mailbox in mailboxes {
                <a
                    href=(&mailbox.url)
                    title=(format!("{}@{}", mailbox.local, mailbox.domain))
                    class=(if mailbox.open { "flex items-center gap-2 rounded-full bg-primary/10 px-3 py-1.5 text-sm" } else { "flex items-center gap-2 rounded-full px-3 py-1.5 text-sm hover:bg-muted" })
                >
                    <span class=(format!("flex size-6 shrink-0 items-center justify-center rounded-full text-[11px] font-semibold text-white {}", avatar_color(&mailbox.local)))>
                        (initial(&mailbox.local))
                    </span>
                    <span class="min-w-0 flex-1 truncate">
                        <span class=(if mailbox.unread > 0 { "font-semibold" } else { "font-medium" })>(&mailbox.local)</span>
                        <span class="text-muted-foreground">"@" (&mailbox.domain)</span>
                    </span>
                    if mailbox.server {
                        <span class="rounded-full border border-border px-1.5 text-[10px] text-muted-foreground">"Server"</span>
                    }
                    if mailbox.unread > 0 {
                        <span class="text-xs font-semibold tabular-nums">(mailbox.unread.to_string())</span>
                    }
                </a>
                if !mailbox.folders.is_empty() {
                    <div class="mb-1 ml-5 flex flex-col gap-0.5 border-l border-border pl-2">
                        #[key(shown.label())]
                        for (shown, url, active, count) in &mailbox.folders {
                            <a
                                href=(url)
                                aria-current=(active.then_some("page"))
                                class=(if *active { "flex items-center gap-3 rounded-full bg-primary/15 px-3 py-1.5 text-sm font-semibold text-foreground" } else { "flex items-center gap-3 rounded-full px-3 py-1.5 text-sm text-muted-foreground hover:bg-muted hover:text-foreground" })
                            >
                                icon(data: shown.symbol(), size: 16)
                                <span class="flex-1">(shown.label())</span>
                                if *count > 0 {
                                    <span class="text-xs font-semibold tabular-nums">(count.to_string())</span>
                                }
                            </a>
                        }
                    </div>
                }
            }
        </nav>
    })
}

/// The buttons to the previous page and the next, off when there is none.
#[component]
async fn pager(previous: &str, next: &str) -> Result<impl View> {
    Ok(view! {
        if previous.is_empty() {
            button(variant: ButtonVariant::Ghost, size: ButtonSize::Icon, attrs: attributes! { type="button" disabled="" aria-label="Newer" }, icon(data: iconify_icon!("lucide:chevron-left")))
        } else {
            <a href=(previous) title="Newer" aria-label="Newer" class=(button_variants(ButtonVariant::Ghost, ButtonSize::Icon))>icon(data: iconify_icon!("lucide:chevron-left"))</a>
        }
        if next.is_empty() {
            button(variant: ButtonVariant::Ghost, size: ButtonSize::Icon, attrs: attributes! { type="button" disabled="" aria-label="Older" }, icon(data: iconify_icon!("lucide:chevron-right")))
        } else {
            <a href=(next) title="Older" aria-label="Older" class=(button_variants(ButtonVariant::Ghost, ButtonSize::Icon))>icon(data: iconify_icon!("lucide:chevron-right"))</a>
        }
    })
}

/// What a folder shows while it has nothing.
#[component]
async fn empty(symbol: IconData, title: &str, text: &str) -> Result<impl View> {
    Ok(view! {
        <div class="flex flex-1 flex-col items-center justify-center gap-3 p-10 text-center">
            <span class="flex size-12 items-center justify-center rounded-full bg-primary/10 text-primary">
                icon(data: symbol, size: 24)
            </span>
            <h2 class="font-medium">(title)</h2>
            <p class="max-w-sm text-sm text-muted-foreground">(text)</p>
        </div>
    })
}

/// A message in the list, which opens at `url`: bold while `unread`, with who sent it,
/// its subject and its start, whether it carries files or was `answered`, and when it
/// came.
#[component]
async fn message_row(message: &Received, url: String, unread: bool, answered: bool) -> Result<impl View> {
    let (name, address) = person(message);
    let subject = message.subject.as_deref().filter(|subject| !subject.trim().is_empty()).unwrap_or("(no subject)");
    let snippet = content::snippet(&message.text, SNIPPET);
    let row = if unread {
        "flex items-center gap-3 bg-card px-4 py-2.5 transition-colors hover:bg-muted/60"
    } else {
        "flex items-center gap-3 px-4 py-2.5 transition-colors hover:bg-muted/60"
    };

    Ok(view! {
        <li class="border-b border-border/60">
            <a href=(&url) class=(row)>
                <span class=(if unread { "size-2 shrink-0 rounded-full bg-primary" } else { "size-2 shrink-0" }) aria-hidden="true"></span>
                <span class=(format!("flex size-8 shrink-0 items-center justify-center rounded-full text-xs font-semibold text-white {}", avatar_color(&address)))>
                    (initial(&name))
                </span>
                <span class="flex min-w-0 flex-1 flex-col md:flex-row md:items-center md:gap-4">
                    <span class=(if unread { "truncate text-sm font-semibold md:w-48 md:shrink-0" } else { "truncate text-sm text-foreground/80 md:w-48 md:shrink-0" })>
                        if unread { <span class="sr-only">"Unread: "</span> }
                        (&name)
                    </span>
                    <span class="min-w-0 flex-1 truncate text-sm">
                        <span class=(if unread { "font-semibold" } else { "text-foreground/80" })>(subject)</span>
                        if !snippet.is_empty() {
                            <span class="text-muted-foreground">" — " (&snippet)</span>
                        }
                    </span>
                </span>
                <span class="flex shrink-0 items-center gap-2 text-muted-foreground">
                    if answered {
                        <span title="Answered">icon(data: iconify_icon!("lucide:reply"), size: 14)</span>
                    }
                    if message.has_files {
                        <span title="Has files">icon(data: iconify_icon!("lucide:paperclip"), size: 14)</span>
                    }
                    <time class=(if unread { "text-xs font-semibold text-foreground tabular-nums" } else { "text-xs tabular-nums" }) title=(long_time(message.at))>
                        (short_time(message.at))
                    </time>
                </span>
            </a>
        </li>
    })
}

/// A message sent in the list, which opens at `url`.
#[component]
async fn sent_row(group: &SentGroup, url: String) -> Result<impl View> {
    let to: Vec<&str> = group.recipients.iter().map(|(to, _, _)| to.as_str()).collect();
    let to = to.join(", ");
    let snippet = content::snippet(&group.text, SNIPPET);
    let failed = group.recipients.iter().any(|(_, status, _)| status.starts_with("Failed"));
    let waiting = group.recipients.iter().any(|(_, status, _)| status.starts_with("Trying") || status.starts_with("Sending"));

    Ok(view! {
        <li class="border-b border-border/60">
            <a href=(&url) class="flex items-center gap-3 px-4 py-2.5 transition-colors hover:bg-muted/60">
                <span class="size-2 shrink-0" aria-hidden="true"></span>
                <span class=(format!("flex size-8 shrink-0 items-center justify-center rounded-full text-xs font-semibold text-white {}", avatar_color(&to)))>
                    (initial(&to))
                </span>
                <span class="flex min-w-0 flex-1 flex-col md:flex-row md:items-center md:gap-4">
                    <span class="truncate text-sm text-foreground/80 md:w-48 md:shrink-0">"To: " (&to)</span>
                    <span class="min-w-0 flex-1 truncate text-sm">
                        <span class="text-foreground/80">(&group.subject)</span>
                        if !snippet.is_empty() {
                            <span class="text-muted-foreground">" — " (&snippet)</span>
                        }
                    </span>
                </span>
                <span class="flex shrink-0 items-center gap-2">
                    if failed {
                        <span class="rounded-full bg-destructive/10 px-2 py-0.5 text-xs text-destructive">"Failed"</span>
                    } else if waiting {
                        <span class="rounded-full bg-amber-500/10 px-2 py-0.5 text-xs text-amber-700 dark:text-amber-400">"Sending"</span>
                    }
                    <time class="text-xs text-muted-foreground tabular-nums" title=(long_time(group.at))>(short_time(group.at))</time>
                </span>
            </a>
        </li>
    })
}

/// The buttons over an opened message: answer it, mark it unread, and move it to spam
/// or back.
#[component]
async fn reading_actions(
    mailbox: &str,
    id: u64,
    spam: bool,
    folder: &str,
    page_number: usize,
    reply_url: String,
    waits: bool,
) -> Result<impl View> {
    let (spam_value, spam_label, spam_icon) = if spam {
        ("no", "Not spam", iconify_icon!("lucide:inbox"))
    } else {
        ("yes", "Report spam", iconify_icon!("lucide:shield-alert"))
    };
    let id = id.to_string();

    Ok(view! {
        if !reply_url.is_empty() {
            <a href=(&reply_url) title="Reply" class=(button_variants(ButtonVariant::Ghost, ButtonSize::Sm))>
                icon(data: iconify_icon!("lucide:reply"))
                <span class="max-sm:hidden">"Reply"</span>
            </a>
        } else if waits {
            button(
                variant: ButtonVariant::Ghost,
                size: ButtonSize::Sm,
                attrs: attributes! { type="button" disabled="" title="It sends once its domain publishes its DKIM key" },
                icon(data: iconify_icon!("lucide:reply"))
                <span class="max-sm:hidden">"Reply"</span>
            )
        }
        <form method="post" action=(href!(mark_unread))>
            <input type="hidden" name="mailbox" value=(mailbox)>
            <input type="hidden" name="id" value=(&id)>
            <input type="hidden" name="folder" value=(folder)>
            <input type="hidden" name="page" value=(page_number.to_string())>
            button(variant: ButtonVariant::Ghost, size: ButtonSize::Sm, attrs: attributes! { type="submit" title="Mark as unread" },
                icon(data: iconify_icon!("lucide:mail"))
                <span class="max-sm:hidden">"Mark as unread"</span>
            )
        </form>
        <form method="post" action=(href!(mark_spam))>
            <input type="hidden" name="mailbox" value=(mailbox)>
            <input type="hidden" name="id" value=(&id)>
            <input type="hidden" name="spam" value=(spam_value)>
            button(variant: ButtonVariant::Ghost, size: ButtonSize::Sm, attrs: attributes! { type="submit" title=(spam_label) },
                icon(data: spam_icon)
                <span class="max-sm:hidden">(spam_label)</span>
            )
        </form>
    })
}

/// A message received, opened: its subject, who sent it to whom and when, who else read
/// or answered it, what it says, its files, the answer being written under it, and the
/// message as it arrived.
#[component]
async fn opened_message(
    opened: &Opened,
    inbox: &Inbox,
    answering: Option<&Prefill>,
    sender_name: Option<&str>,
    writes: bool,
) -> Result<impl View> {
    let message = &opened.message;
    let subject = message.subject.as_deref().filter(|subject| !subject.trim().is_empty()).unwrap_or("(no subject)");
    let to = message.to.join(", ");
    let original: String = String::from_utf8_lossy(&message.message).chars().take(64 * 1024).collect();

    Ok(view! {
        <article class="flex flex-col gap-5 p-4 md:p-6">
            <div class="flex flex-wrap items-center gap-2">
                <h1 class="text-xl font-semibold break-words">(subject)</h1>
                if message.spam.is_some() {
                    <span class="rounded-md bg-amber-500/15 px-2 py-0.5 text-xs font-medium text-amber-700 dark:text-amber-400">"Spam"</span>
                }
            </div>
            if let Some(why) = &message.spam {
                <p class="flex items-start gap-2 rounded-lg bg-amber-500/10 px-3 py-2 text-sm text-amber-800 dark:text-amber-300">
                    icon(data: iconify_icon!("lucide:shield-alert"), size: 16, attrs: attributes! { class="mt-0.5 shrink-0" })
                    <span>"Why it is spam: " (why)</span>
                </p>
            }
            <div class="flex items-start gap-3">
                <span class=(format!("flex size-10 shrink-0 items-center justify-center rounded-full text-sm font-semibold text-white {}", avatar_color(&opened.address)))>
                    (initial(&opened.name))
                </span>
                <div class="flex min-w-0 flex-1 flex-col">
                    <p class="text-sm break-all">
                        <span class="font-semibold">(&opened.name)</span>
                        if opened.address != opened.name {
                            <span class="text-muted-foreground">" <" (&opened.address) ">"</span>
                        }
                    </p>
                    <p class="text-xs break-all text-muted-foreground">"to " (&to)</p>
                </div>
                <p class="shrink-0 text-right text-xs text-muted-foreground">
                    <span class="max-sm:hidden">(long_time(message.at)) " ("</span>
                    created_at(seconds: message.at)
                    <span class="max-sm:hidden">")"</span>
                </p>
            </div>
            if !opened.done.is_empty() {
                <ul class="flex flex-wrap gap-2">
                    #[key(index)]
                    for (index, done) in opened.done.iter().enumerate() {
                        <li class="flex items-center gap-1.5 rounded-full border border-border px-2.5 py-1 text-xs text-muted-foreground">
                            icon(data: done.symbol.clone(), size: 12)
                            (&done.text) " · "
                            created_at(seconds: done.at)
                        </li>
                    }
                </ul>
            }
            message_body(kind: &opened.kind)
            if !opened.files.is_empty() {
                <div class="flex flex-col gap-2">
                    <h2 class="text-sm font-medium">
                        (opened.files.len().to_string())
                        if opened.files.len() == 1 { " file" } else { " files" }
                    </h2>
                    <ul class="grid gap-2 sm:grid-cols-2 xl:grid-cols-3">
                        #[key(attachment.part)]
                        for (attachment, url) in &opened.files {
                            <li>
                                <a href=(url) download=(&attachment.name) class="flex items-center gap-3 rounded-lg border border-border p-3 transition-colors hover:bg-muted/60">
                                    <span class="flex size-9 shrink-0 items-center justify-center rounded-md bg-primary/10 text-primary">
                                        icon(data: file_symbol(&attachment.kind), size: 18)
                                    </span>
                                    <span class="flex min-w-0 flex-1 flex-col">
                                        <span class="truncate text-sm font-medium">(&attachment.name)</span>
                                        <span class="truncate text-xs text-muted-foreground">(content::size(attachment.size)) " · " (&attachment.kind)</span>
                                    </span>
                                    icon(data: iconify_icon!("lucide:download"), size: 16, attrs: attributes! { class="shrink-0 text-muted-foreground" })
                                </a>
                            </li>
                        }
                    </ul>
                </div>
            }
            if let Some(prefill) = answering {
                reply_form(inbox: inbox, prefill: prefill, sender_name: sender_name, writes: writes)
            }
            <details class="group rounded-lg border border-border">
                <summary class="flex cursor-pointer items-center gap-2 px-3 py-2 text-xs font-medium text-muted-foreground select-none">
                    icon(data: iconify_icon!("lucide:chevron-right"), size: 12, attrs: attributes! { class="shrink-0 transition-transform group-open:rotate-90" })
                    "Show original"
                </summary>
                <pre class="max-h-96 overflow-auto border-t border-border bg-muted/40 px-3 py-2 font-mono text-xs">(&original)</pre>
            </details>
        </article>
    })
}

/// The icon of a file of type `kind`.
fn file_symbol(kind: &str) -> IconData {
    if kind.starts_with("image/") {
        iconify_icon!("lucide:image")
    } else if kind == "application/pdf" || kind.starts_with("text/") {
        iconify_icon!("lucide:file-text")
    } else if kind.contains("zip") || kind.contains("compressed") || kind.contains("gzip") {
        iconify_icon!("lucide:file-archive")
    } else {
        iconify_icon!("lucide:file")
    }
}

/// What an opened message says: its text, or its HTML in a frame, with the bar that
/// shows its images elsewhere while they wait.
#[component]
async fn message_body(kind: &OpenedBody) -> Result<impl View> {
    Ok(view! {
        match kind {
            OpenedBody::Text(text) => {
                <div class="text-sm leading-relaxed break-words whitespace-pre-wrap">(text)</div>
            }
            OpenedBody::Frame { url, blocked, images_url } => {
                if *blocked {
                    <p class="flex flex-wrap items-center gap-x-3 gap-y-1 rounded-lg bg-muted px-3 py-2 text-xs text-muted-foreground">
                        icon(data: iconify_icon!("lucide:image-off"), size: 14)
                        <span class="flex-1">"Images from elsewhere are hidden: they would tell the sender you opened it."</span>
                        <a href=(images_url) class="font-medium text-foreground underline underline-offset-2">"Show images"</a>
                    </p>
                }
                <iframe
                    data-message=""
                    src=(url)
                    title="The message"
                    sandbox="allow-same-origin allow-popups allow-popups-to-escape-sandbox"
                    referrerpolicy="no-referrer"
                    class="block h-96 w-full rounded-lg border border-border bg-white"
                ></iframe>
            }
        }
    })
}

/// A message sent, opened: its subject, who wrote it, how it went for each recipient,
/// and what it says.
#[component]
async fn opened_sent_message(group: &SentGroup, kind: &OpenedBody, inbox: &Inbox) -> Result<impl View> {
    Ok(view! {
        <article class="flex flex-col gap-5 p-4 md:p-6">
            <h1 class="text-xl font-semibold break-words">(&group.subject)</h1>
            <div class="flex items-start gap-3">
                <span class=(format!("flex size-10 shrink-0 items-center justify-center rounded-full text-sm font-semibold text-white {}", avatar_color(&inbox.address)))>
                    (initial(&inbox.address))
                </span>
                <div class="flex min-w-0 flex-1 flex-col">
                    <p class="text-sm break-all">
                        <span class="font-semibold">(&inbox.address)</span>
                        if let Some(by) = &group.by {
                            <span class="text-muted-foreground">" · " (by)</span>
                        }
                    </p>
                    <dl class="mt-1 grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-0.5 text-xs">
                        #[key(recipient.clone())]
                        for (recipient, status, color) in &group.recipients {
                            <dt class="break-all text-muted-foreground">"to " (recipient)</dt>
                            <dd class=(format!("break-words {color}"))>(status)</dd>
                        }
                    </dl>
                </div>
                <p class="shrink-0 text-right text-xs text-muted-foreground">
                    <span class="max-sm:hidden">(long_time(group.at)) " ("</span>
                    created_at(seconds: group.at)
                    <span class="max-sm:hidden">")"</span>
                </p>
            </div>
            message_body(kind: kind)
        </article>
    })
}

/// The fields of a message being written: who it goes to, its subject and its text,
/// with what was wrong when it came back unsent, and its buttons.
#[component]
async fn draft_fields(inbox: &Inbox, prefill: &Prefill, close: &str, writes: bool, subject_shown: bool) -> Result<impl View> {
    let line = "w-full border-0 bg-transparent px-0 py-2 text-sm outline-none placeholder:text-muted-foreground focus:ring-0";
    Ok(view! {
        <input type="hidden" name="mailbox" value=(inbox.key())>
        <input type="hidden" name="answering" value=(prefill.answering.map(|id| id.to_string()).unwrap_or_default())>
        <label class="flex items-center gap-3 border-b border-border px-4">
            <span class="w-12 shrink-0 text-sm text-muted-foreground">"To"</span>
            <input name="to" value=(&prefill.to) required="" placeholder="ana@gmail.com, bia@gmail.com" class=(line) autocomplete="off" autocapitalize="off" spellcheck="false">
        </label>
        <label class="flex items-center gap-3 border-b border-border px-4">
            <span class="w-12 shrink-0 text-sm text-muted-foreground">"Cc"</span>
            <input name="cc" value=(&prefill.cc) class=(line) autocomplete="off" autocapitalize="off" spellcheck="false">
        </label>
        if subject_shown {
            <label class="flex items-center gap-3 border-b border-border px-4">
                <span class="w-12 shrink-0 text-sm text-muted-foreground">"Subject"</span>
                <input name="subject" value=(&prefill.subject) class=(line) autocomplete="off">
            </label>
        } else {
            <input type="hidden" name="subject" value=(&prefill.subject)>
        }
        <textarea
            name="text"
            aria-label="Message"
            maxlength=(MAX_TEXT.to_string())
            class="min-h-64 w-full flex-1 resize-y border-0 bg-transparent px-4 py-3 text-sm leading-relaxed outline-none focus:ring-0"
        >
            // A line break right after the tag is dropped by the browser.
            "\n" (&prefill.text)
        </textarea>
        if let Some(problem) = &prefill.problem {
            <div class="px-4">field_error((problem))</div>
        }
        <div class="flex items-center gap-2 border-t border-border px-4 py-3">
            button(attrs: attributes! { type="submit" disabled=((!writes).then_some("")) class="rounded-full px-5" }, icon(data: iconify_icon!("lucide:send")) "Send")
            if prefill.confirm {
                button(
                    variant: ButtonVariant::Outline,
                    attrs: attributes! { type="submit" name="anyway" value="yes" disabled=((!writes).then_some("")) class="rounded-full" },
                    "Send anyway"
                )
            }
            <span class="flex-1"></span>
            <a href=(close) title="Discard" aria-label="Discard" class=(button_variants(ButtonVariant::Ghost, ButtonSize::Icon))>
                icon(data: iconify_icon!("lucide:trash-2"))
            </a>
        </div>
    })
}

/// The window that writes a new message, over the page, as in Gmail: down to the right,
/// or the whole screen on a phone.
#[component]
async fn compose_window(inbox: &Inbox, prefill: &Prefill, sender_name: Option<&str>, close: &str, writes: bool) -> Result<impl View> {
    Ok(view! {
        <form
            method="post"
            action=(href!(send))
            class="fixed inset-0 z-40 flex flex-col overflow-hidden border border-border bg-card shadow-2xl md:inset-auto md:right-6 md:bottom-0 md:h-[36rem] md:max-h-[85svh] md:w-[34rem] md:rounded-t-xl"
        >
            <div class="flex items-center gap-2 bg-muted px-4 py-2.5">
                <span class="min-w-0 flex-1 truncate text-sm font-medium">
                    "New message"
                    <span class="font-normal text-muted-foreground">
                        " from "
                        if let Some(name) = sender_name {
                            (name) " <" (&inbox.address) ">"
                        } else {
                            (&inbox.address)
                        }
                    </span>
                </span>
                <a href=(close) title="Close" aria-label="Close" class=(button_variants(ButtonVariant::Ghost, ButtonSize::Icon))>
                    icon(data: iconify_icon!("lucide:x"))
                </a>
            </div>
            draft_fields(inbox: inbox, prefill: prefill, close: close, writes: writes, subject_shown: true)
        </form>
    })
}

/// The answer being written, under the message it answers.
#[component]
async fn reply_form(cx: &Cx, inbox: &Inbox, prefill: &Prefill, sender_name: Option<&str>, writes: bool) -> Result<impl View> {
    let close = format!(
        "{}?mailbox={}&open={}",
        href!(page).resolve(cx),
        inbox.key(),
        prefill.answering.unwrap_or_default()
    );
    Ok(view! {
        <form method="post" action=(href!(send)) class="flex flex-col overflow-hidden rounded-xl border border-border bg-card shadow-sm">
            <p class="flex items-center gap-2 border-b border-border bg-muted/50 px-4 py-2 text-sm">
                icon(data: iconify_icon!("lucide:reply"), size: 14)
                <span class="min-w-0 flex-1 truncate">
                    "Reply"
                    <span class="text-muted-foreground">
                        " from "
                        if let Some(name) = sender_name {
                            (name) " <" (&inbox.address) ">"
                        } else {
                            (&inbox.address)
                        }
                    </span>
                </span>
            </p>
            draft_fields(inbox: inbox, prefill: prefill, close: &close, writes: writes, subject_shown: false)
        </form>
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

/// The rows of `sent`, a row for each recipient, as the messages they are: rows queued
/// together with the same message are one. Who wrote each is named as `user` reads it.
fn grouped(sent: Vec<Sent>, name_by_email: &HashMap<String, String>, user: &User) -> Vec<SentGroup> {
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
        let by = (!row.sent_by.is_empty()).then(|| {
            if row.sent_by == user.email {
                "sent by you".to_owned()
            } else if let Some(name) = name_by_email.get(&row.sent_by) {
                format!("sent by {name}")
            } else {
                format!("sent by {}, from their own email", row.sent_by)
            }
        });
        groups.push((
            row.queued_at,
            row.message.clone(),
            SentGroup {
                id: row.id,
                at: row.queued_at,
                subject,
                text,
                by,
                recipients: vec![(row.to, status, color)],
                message: row.message,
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

/// What names a message of one of the signed-in user's inboxes.
#[query_params(error = bad_request)]
struct MessageQuery {
    mailbox: String,
    id: u64,
    /// `1` for a message the inbox sent.
    sent: Option<String>,
    /// `1` once the reader asks for its images elsewhere.
    images: Option<String>,
}

/// What a message of one of the signed-in user's inboxes says, as a document of its own
/// for its frame: its HTML made safe, under a policy that runs nothing and loads only the
/// images it carries, and those elsewhere once its reader asks.
#[route(GET "./message")]
async fn message_document(cx: &Cx) -> Result<([(HeaderName, String); 5], String)> {
    let (signed_in, _, _) = require_panel(cx).await?;
    let query = query_params::<MessageQuery>(cx)?;
    let inbox = inboxes_of(&db(cx), &signed_in.user)
        .await?
        .into_iter()
        .find(|inbox| inbox.key() == query.mailbox)
        .ok_or_not_found()?;
    let sent = query.sent.as_deref() == Some("1");
    let message = if sent {
        Sender::get(cx)
            .sent_group(&inbox.address, query.id)
            .await
            .ok()
            .and_then(|mut rows| (!rows.is_empty()).then(|| rows.remove(0).message))
    } else {
        Receiver::get(cx).received_in(&inbox.address, query.id).await.ok().flatten().map(|message| message.message)
    }
    .ok_or_not_found()?;
    let images = query.images.as_deref() == Some("1");
    let base = href!(page).resolve(cx);
    let inline = |part: usize| if sent { String::new() } else { file_url(&base, &inbox, query.id, part, true) };
    let document = match content::body(&message, images, inline) {
        Body::Html { document, .. } => document,
        Body::Text(text) => format!(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body><pre style=\"white-space:pre-wrap;font:14px/1.6 sans-serif\">{}</pre></body></html>",
            text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
        ),
    };
    let elsewhere = if images { " https: http:" } else { "" };
    Ok((
        [
            (CONTENT_TYPE, "text/html; charset=utf-8".to_owned()),
            (
                CONTENT_SECURITY_POLICY,
                format!(
                    "default-src 'none'; style-src 'unsafe-inline'; img-src 'self' data:{elsewhere}; font-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'"
                ),
            ),
            (X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
            (REFERRER_POLICY, "no-referrer".to_owned()),
            (CACHE_CONTROL, "private, no-store".to_owned()),
        ],
        document,
    ))
}

/// What names a file of a message of one of the signed-in user's inboxes.
#[query_params(error = bad_request)]
struct FileQuery {
    mailbox: String,
    id: u64,
    part: usize,
    /// `1` to show it as an image inside its message, which only images of the types that
    /// cannot run anything may.
    inline: Option<String>,
}

/// A file of a message of one of the signed-in user's inboxes, which always downloads,
/// or an image its message shows. Neither may run anything in the panel.
#[route(GET "./file")]
async fn download_file(cx: &Cx) -> Result<([(HeaderName, String); 5], Vec<u8>)> {
    let (signed_in, _, _) = require_panel(cx).await?;
    let query = query_params::<FileQuery>(cx)?;
    let inbox = inboxes_of(&db(cx), &signed_in.user)
        .await?
        .into_iter()
        .find(|inbox| inbox.key() == query.mailbox)
        .ok_or_not_found()?;
    let message = Receiver::get(cx).received_in(&inbox.address, query.id).await.ok().flatten().ok_or_not_found()?;
    let (found, bytes) = content::attachment(&message.message, query.part).ok_or_not_found()?;
    let inline = query.inline.as_deref() == Some("1") && content::shows_inline(&found.kind);
    let (kind, disposition) = if inline {
        (found.kind.clone(), "inline".to_owned())
    } else {
        ("application/octet-stream".to_owned(), attachment_disposition(&found.name))
    };
    Ok((
        [
            (CONTENT_TYPE, kind),
            (CONTENT_DISPOSITION, disposition),
            (X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
            (CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox".to_owned()),
            (CACHE_CONTROL, "private, max-age=3600".to_owned()),
        ],
        bytes,
    ))
}

/// The `Content-Disposition` that downloads a file as `name`: in ASCII for every browser,
/// and in UTF-8 for those that read it, as RFC 6266 describes.
fn attachment_disposition(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if c.is_ascii() && !c.is_ascii_control() { c } else { '_' }).collect();
    let encoded: String = name
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect();
    format!("attachment; filename=\"{}\"; filename*=UTF-8''{encoded}", ascii.replace(['"', '\\'], ""))
}

/// The form that marks a message unread.
#[derive(Deserialize)]
struct UnreadForm {
    mailbox: String,
    id: u64,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    page: Option<usize>,
}

/// Marks a message of one of the signed-in user's inboxes unread for them, and goes back
/// to the folder it is in.
#[route(POST "./mark-unread")]
async fn mark_unread(cx: &Cx, Form(form): Form<UnreadForm>) -> Result<SeeOther> {
    let (signed_in, _, _) = require_panel(cx).await?;
    let inbox = inboxes_of(&db(cx), &signed_in.user)
        .await?
        .into_iter()
        .find(|inbox| inbox.key() == form.mailbox)
        .ok_or_not_found()?;
    let marked = Receiver::get(cx)
        .set_read(&inbox.address, form.id, signed_in.user.id, false)
        .await
        .map_err(bad_request)?;
    if !marked {
        return Err(bad_request("The message is not in this mailbox").into());
    }
    let links = Links {
        base: href!(page).resolve(cx),
        mailbox: inbox.key(),
        folder: Shown::parse(Some(&form.folder)),
        page: form.page.unwrap_or(1).max(1),
    };
    Ok(see_other(links.list()))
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
/// the message it answers, or what that inbox sent. One that cannot be sent goes back to
/// the form, with why.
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
        Ok(()) => Ok(see_other(match answering {
            Some(id) => format!("{inbox_url}&open={id}"),
            None => format!("{inbox_url}&folder=sent"),
        })),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_downloads_under_its_name_in_any_language() {
        assert_eq!(
            attachment_disposition("Orçamento \"final\".pdf"),
            "attachment; filename=\"Or_amento final.pdf\"; filename*=UTF-8''Or%C3%A7amento%20%22final%22.pdf"
        );
    }

    #[test]
    fn the_links_keep_the_folder_and_page() {
        let links = Links { base: "/dashboard/inbox".to_owned(), mailbox: "m3".to_owned(), folder: Shown::Spam, page: 2 };
        assert_eq!(links.list(), "/dashboard/inbox?mailbox=m3&folder=spam&page=2");
        assert_eq!(links.open(9), "/dashboard/inbox?mailbox=m3&folder=spam&page=2&open=9");
        assert_eq!(links.answer(9), "/dashboard/inbox?mailbox=m3&folder=spam&page=2&open=9&write=9");
        assert_eq!(links.folder_of("m4", Shown::Inbox), "/dashboard/inbox?mailbox=m4");
        assert_eq!(links.page(1), "/dashboard/inbox?mailbox=m3&folder=spam");
    }
}
