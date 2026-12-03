//! The signed-in user's inbox: what the mailbox at their email received, the newest
//! first. Anyone whose email is a mailbox of this server reads it here, members too,
//! unless the super admin turned it off on the Users page.

use topcoat::{
    Result,
    context::Cx,
    icon::{icon, iconify::iconify_icon},
    router::{error::RouterErrorExt, page},
    view::{View, attributes, component, view},
};

use super::projects::created_at;
use super::require_panel;
use crate::features::mail_server::receiver::{INBOX, Received, Receiver};
use crate::features::time_zone;

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let (_, inbox, _) = require_panel(cx).await?;
    let mailbox = inbox.ok_or_not_found()?;
    let (messages, error) = match Receiver::get(cx).received_at(&mailbox.address).await {
        Ok(messages) => (messages, String::new()),
        Err(error) => (Vec::new(), error),
    };

    Ok(view! {
        <div class="flex flex-1 flex-col gap-6">
            <div class="flex flex-col gap-1">
                <h1 class="text-2xl font-semibold tracking-tight">"Inbox"</h1>
                <p class="max-w-2xl text-sm text-muted-foreground">
                    "Email to " <span class="font-mono text-foreground">(&mailbox.address)</span>
                    ", the newest first: the last " (INBOX.to_string()) ". Reload the page to see what came in since."
                </p>
            </div>
            if !error.is_empty() {
                <p class="rounded-lg bg-muted px-4 py-3 text-sm text-destructive">"The messages cannot be read: " (&error)</p>
            } else if messages.is_empty() {
                <div class="flex flex-1 flex-col items-center justify-center gap-3 rounded-xl border border-dashed border-border p-10 text-center">
                    <span class="flex size-12 items-center justify-center rounded-xl bg-primary/10 text-primary">
                        icon(data: iconify_icon!("lucide:inbox"), size: 24)
                    </span>
                    <h2 class="font-medium">"Nothing yet"</h2>
                    <p class="max-w-sm text-sm text-muted-foreground">
                        "Email sent to " (&mailbox.address) " shows here."
                    </p>
                </div>
            } else {
                <ul class="divide-y divide-border rounded-xl border border-border bg-card">
                    #[key(message.id)]
                    for message in &messages {
                        inbox_message(message: message)
                    }
                </ul>
            }
        </div>
    })
}

/// A message, which opens to who sent it, when, and its text, with the message as it
/// arrived under that.
#[component]
async fn inbox_message(message: &Received) -> Result<impl View> {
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
                    <dl class="grid grid-cols-1 gap-x-4 gap-y-1 text-xs sm:grid-cols-[4rem_minmax(0,1fr)]">
                        <dt class="font-medium">"From"</dt>
                        <dd class="break-all text-muted-foreground">(sender)</dd>
                        <dt class="font-medium">"To"</dt>
                        <dd class="break-all text-muted-foreground">(&to)</dd>
                        <dt class="font-medium">"Date"</dt>
                        <dd class="text-muted-foreground">(&when)</dd>
                    </dl>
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
