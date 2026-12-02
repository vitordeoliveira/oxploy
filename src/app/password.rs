//! Where a user who signed in with a temporary password chooses their own, before they
//! reach anything else.

use serde::Deserialize;
use topcoat::{
    Result,
    context::Cx,
    icon::{icon, iconify::iconify_icon},
    router::{content::Form, error::see_other, href, page},
    view::{View, attributes, component, view},
};

use super::onboarding::onboarding;
use super::register::setup_field;
use crate::components::button::{ButtonSize, ButtonVariant, button};
use crate::features::session::{SignedIn, UserSession};
use crate::features::user::{MIN_PASSWORD_LEN, User};

/// The form, as the browser submits it.
#[derive(Default, Deserialize)]
#[serde(default)]
struct PasswordForm {
    password: String,
    confirm_password: String,
}

/// What to fix in each field of a [`PasswordForm`], if anything.
#[derive(Default)]
struct PasswordErrors {
    password: Option<&'static str>,
    confirm_password: Option<&'static str>,
}

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let signed_in = with_temporary_password(cx).await?;
    Ok(view! { choose(user: &signed_in.user, errors: PasswordErrors::default()) })
}

/// Keeps the password the user chose, signs them out on other browsers, and sends them
/// on to the panel. Shows the form again with what to fix instead.
#[page(POST)]
async fn submit(cx: &Cx, Form(form): Form<PasswordForm>) -> Result<impl View> {
    let mut signed_in = with_temporary_password(cx).await?;
    let mut errors = PasswordErrors {
        password: if form.password.chars().count() < MIN_PASSWORD_LEN {
            Some("Password must be at least 8 characters")
        } else {
            None
        },
        confirm_password: (form.confirm_password != form.password)
            .then_some("Passwords do not match"),
    };
    if errors.password.is_none() && errors.confirm_password.is_none() {
        if signed_in.user.choose_password(cx, &form.password).await? {
            signed_in.end_other_sessions(cx).await?;
            return Err(see_other(href!(super::dashboard::projects::page).resolve(cx)).into());
        }
        errors.password = Some("Choose a password other than the temporary one");
    }

    Ok(view! { choose(user: &signed_in.user, errors: errors) })
}

/// Returns who is signed in with a temporary password. Anyone else goes on: to sign
/// in, or to the panel.
async fn with_temporary_password(cx: &Cx) -> Result<SignedIn> {
    match UserSession::current(cx).await? {
        None => Err(see_other(href!(super::login::page).resolve(cx)).into()),
        Some(signed_in) if !signed_in.user.has_temporary_password() => {
            Err(see_other(href!(super::dashboard::projects::page).resolve(cx)).into())
        }
        Some(signed_in) => Ok(signed_in),
    }
}

/// The page: the form, with `errors` under its fields, and a way to sign out.
#[component]
async fn choose(user: &User, errors: PasswordErrors) -> Result<impl View> {
    Ok(view! {
        onboarding(
            <div class="flex flex-col gap-2">
                <h1 class="text-2xl font-semibold tracking-tight">"Choose your password"</h1>
                <p class="text-sm text-muted-foreground">
                    "Hi, " (&user.first_name) ". You signed in with a temporary password. Choose your own to go on."
                </p>
            </div>
            <form class="flex flex-col gap-4" method="post">
                // Lets a password manager save the new password with the right email.
                <input type="email" name="username" value=(&user.email) autocomplete="username" hidden="" readonly="">
                setup_field(
                    label: "New password",
                    error: errors.password,
                    password: true,
                    attrs: attributes! {
                        name="password"
                        placeholder="At least 8 characters"
                        autocomplete="new-password"
                        minlength=(MIN_PASSWORD_LEN.to_string())
                        required=""
                        autofocus=""
                    }
                )
                setup_field(
                    label: "Confirm password",
                    error: errors.confirm_password,
                    password: true,
                    attrs: attributes! {
                        name="confirm_password"
                        placeholder="Repeat the password"
                        autocomplete="new-password"
                        required=""
                    }
                )
                button(
                    size: ButtonSize::Lg,
                    attrs: attributes! { type="submit" class="mt-2 w-full" },
                    "Save password"
                    icon(data: iconify_icon!("lucide:arrow-right"), size: 16)
                )
            </form>
            <form method="post" action=(href!(crate::app::logout::logout))>
                button(
                    variant: ButtonVariant::Ghost,
                    attrs: attributes! { type="submit" class="w-full text-muted-foreground" },
                    "Not " (&user.first_name) "? Sign out"
                )
            </form>
        )
    })
}
