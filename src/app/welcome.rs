//! What a signed-in user who reaches nothing of the panel sees, as a member the super
//! admin added without an inbox to read: that their account works, and a way to sign
//! out.

use topcoat::{
    Result,
    context::Cx,
    icon::{icon, iconify::iconify_icon},
    router::{error::redirect, href, page},
    view::{View, attributes, view},
};

use super::onboarding::onboarding;
use crate::components::button::{ButtonSize, ButtonVariant, button};
use crate::db::db;
use crate::features::inbox::inboxes_of;
use crate::features::session::UserSession;

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let Some(signed_in) = UserSession::current(cx).await? else {
        return Err(redirect(href!(super::login::page).resolve(cx)).into());
    };
    if signed_in.user.has_temporary_password() {
        return Err(redirect(href!(super::password::page).resolve(cx)).into());
    }
    let reads_inbox = !inboxes_of(&db(cx), &signed_in.user).await?.is_empty();
    if signed_in.user.reaches_workspace(&db(cx)).await? || reads_inbox {
        return Err(redirect(href!(super::dashboard::page).resolve(cx)).into());
    }
    let user = signed_in.user;

    Ok(view! {
        onboarding(
            <div class="flex flex-col gap-2">
                <h1 class="text-2xl font-semibold tracking-tight">"Hi, " (&user.first_name)</h1>
                <p class="text-sm text-muted-foreground">
                    "Your account is ready, but it doesn't reach anything on this server yet. The server's admin will give you access."
                </p>
            </div>
            <div class="flex items-center gap-3 rounded-lg border border-border p-3 text-sm">
                icon(data: iconify_icon!("lucide:circle-user-round"), size: 18, attrs: attributes! { class="shrink-0 text-muted-foreground" })
                <div class="flex min-w-0 flex-col">
                    <span class="truncate font-medium">(&user.first_name) " " (&user.last_name)</span>
                    <span class="truncate text-xs text-muted-foreground">(&user.email)</span>
                </div>
            </div>
            <form method="post" action=(href!(crate::app::logout::logout))>
                button(
                    variant: ButtonVariant::Outline,
                    size: ButtonSize::Lg,
                    attrs: attributes! { type="submit" class="w-full" },
                    icon(data: iconify_icon!("lucide:log-out"), size: 16)
                    "Sign out"
                )
            </form>
        )
    })
}
