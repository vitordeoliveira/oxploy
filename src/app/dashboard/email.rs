//! The email server's page, which only the super admin sees: whether Stalwart runs, how
//! to finish its setup, and what it prints. Settings turns the email server on, which
//! adds this page to the sidebar.

use std::time::{Duration, SystemTime};

use topcoat::{
    Result,
    context::Cx,
    icon::{icon, iconify::iconify_icon},
    router::{
        error::{SeeOther, see_other},
        href, page, route,
    },
    runtime::{Event, Signal, connected, signal},
    view::{View, attributes, component, element_id, emit, live, view},
};

use super::projects::created_at;
use super::require_server_owner;
use crate::app::dashboard::projects::project_id::services::service_id::{log_lines, settings_card};
use crate::components::alert_dialog::alert_dialog;
use crate::components::button::{ButtonSize, ButtonVariant, button, button_variants};
use crate::components::copy_text::copy_text;
use crate::components::dialog::{dialog_content, dialog_description, dialog_footer, dialog_header, dialog_title};
use crate::db::db;
use crate::features::app_files::tail;
use crate::features::email_server::{
    self, EmailServer, Exits, PANEL_PORT, SETUP_ADMIN, Stalwart, StalwartFiles, Step, VERSION,
};

/// How often the page shows Stalwart's state and log again.
const INTERVAL: Duration = Duration::from_secs(1);

/// How many lines of Stalwart's log the page shows, from its end.
const LOG_LINES: usize = 1000;

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    require_server_owner(cx).await?;
    let server = EmailServer::get_in(&db(cx)).await?;
    let settings_url = href!(super::settings::page).resolve(cx);
    let files = StalwartFiles::get();
    let turning_off = signal(cx, || false);
    let open_turning_off = turning_off.clone();
    let turn_off_url = href!(turn_off).resolve(cx);

    Ok(view! {
        <div class="flex flex-1 flex-col gap-6">
            <div class="flex flex-col gap-1">
                <h1 class="text-2xl font-semibold tracking-tight">"Email server"</h1>
                <p class="max-w-2xl text-sm text-muted-foreground">
                    "Stalwart v" (VERSION) ", a mail server written in Rust, which oxploy downloads and runs on this machine and starts again if it stops."
                </p>
            </div>
            if let Some(server) = &server {
                settings_card(
                    title: "Stalwart",
                    text: "Whether it runs. It keeps running when the panel restarts.",
                    state_card()
                )
                setup_card(password: &server.setup_password)
                settings_card(
                    title: "Logs",
                    text: "What Stalwart prints, newest at the bottom. The lines oxploy adds are in bold.",
                    (live! {
                        loop {
                            let log = without_colors(&tail(&files.log(), LOG_LINES));
                            let token = emit! { log_lines(log: &log, empty: "Nothing yet: Stalwart has not run.") }?;
                            if !connected(cx) {
                                break Ok(token);
                            }
                            tokio::time::sleep(INTERVAL).await;
                        }
                    })
                )
                settings_card(
                    title: "Turn off",
                    text: "Stops Stalwart and takes this page out of the sidebar. Its configuration and data stay on this machine, and turning it on again in Settings takes them up.",
                    <div>
                        button(
                            variant: ButtonVariant::Outline,
                            attrs: attributes! { type="button" @click=$(|_e: Event| open_turning_off.set(true)) },
                            "Turn off the email server"
                        )
                    </div>
                )
            } else {
                <div class="flex max-w-2xl flex-col items-start gap-4 rounded-xl border border-border bg-card p-6">
                    <p class="text-sm text-muted-foreground">"The email server is off. Turn it on in Settings."</p>
                    <a href=(&settings_url) class=(button_variants(ButtonVariant::Outline, ButtonSize::Md))>"Open Settings"</a>
                </div>
            }
        </div>
        if server.is_some() {
            turn_off_dialog(open: &turning_off, action: &turn_off_url)
        }
    })
}

/// Whether Stalwart is downloaded and runs, with what can be done about it, refreshed
/// while the page is open.
#[component]
async fn state_card(cx: &Cx) -> Result<impl View> {
    let install_url = href!(install).resolve(cx);
    let restart_url = href!(restart).resolve(cx);
    let stop_url = href!(stop).resolve(cx);

    Ok(view! {
        (live! {
            loop {
                let stalwart = Stalwart::get(cx);
                let stopped = EmailServer::get_in(&db(cx))
                    .await?
                    .is_some_and(|server| server.stopped_at.is_some());
                let since = stalwart
                    .running_since()
                    .and_then(|since| since.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .and_then(|since| i64::try_from(since.as_secs()).ok());
                let installing = stalwart.installing();
                let exits = stalwart.exits();
                let token = emit! {
                    state_view(
                        installing: installing.as_ref(),
                        installed: stalwart.is_installed(),
                        stopped: stopped,
                        since: since,
                        exits: &exits,
                        install_url: &install_url,
                        restart_url: &restart_url,
                        stop_url: &stop_url
                    )
                }?;
                if !connected(cx) {
                    break Ok(token);
                }
                tokio::time::sleep(INTERVAL).await;
            }
        })
    })
}

/// What [`state_card`] shows at one moment.
#[component]
async fn state_view(
    installing: Option<&Step>,
    installed: bool,
    stopped: bool,
    since: Option<i64>,
    exits: &Exits,
    install_url: &str,
    restart_url: &str,
    stop_url: &str,
) -> Result<impl View> {
    let downloading = match installing {
        Some(Step::Downloading) => Some(format!("Downloading Stalwart v{VERSION}…")),
        Some(Step::Checking) => Some("Checking the download against its checksum…".to_owned()),
        _ => None,
    };
    let failed = match installing {
        Some(Step::Failed(error)) => Some(error.as_str()),
        _ => None,
    };
    let last_exit = exits.last.as_ref().map(|(_, how)| how.as_str());

    Ok(view! {
        if let Some(text) = &downloading {
            <p class="flex items-center gap-2.5 text-sm font-medium">
                icon(data: iconify_icon!("lucide:loader-circle"), size: 16, attrs: attributes! { class="shrink-0 animate-spin text-primary" })
                (text)
            </p>
        } else if !installed {
            if let Some(error) = failed {
                <div class="flex items-start gap-3 rounded-lg border border-destructive/40 bg-destructive/10 p-4 text-sm">
                    icon(data: iconify_icon!("lucide:circle-x"), size: 16, attrs: attributes! { class="mt-0.5 shrink-0 text-destructive" })
                    <p class="min-w-0 break-words">"The download failed: " (error) "."</p>
                </div>
            } else {
                <p class="text-sm text-muted-foreground">"Stalwart is not downloaded yet."</p>
            }
            <form method="post" action=(install_url)>
                button(
                    attrs: attributes! { type="submit" },
                    icon(data: iconify_icon!("lucide:download"))
                    (if failed.is_some() { "Try again" } else { "Download Stalwart" })
                )
            </form>
        } else {
            <div class="flex flex-wrap items-center justify-between gap-3">
                <p class="flex items-center gap-2 text-sm">
                    if stopped {
                        <span class="size-2 rounded-full bg-muted-foreground"></span>
                        <span class="font-medium">"Stopped"</span>
                    } else if let Some(since) = since {
                        <span class="size-2 rounded-full bg-emerald-500"></span>
                        <span class="font-medium">"Running"</span>
                        <span class="text-muted-foreground">"· started " created_at(seconds: since)</span>
                    } else if let Some(how) = last_exit {
                        <span class="size-2 rounded-full bg-destructive"></span>
                        <span class="font-medium">"Not running"</span>
                        <span class="text-muted-foreground">
                            (format!("· exited {} since it was started, last {how}", times(exits.count)))
                        </span>
                    } else {
                        icon(data: iconify_icon!("lucide:loader-circle"), size: 14, attrs: attributes! { class="shrink-0 animate-spin text-primary" })
                        <span class="font-medium">"Starting…"</span>
                    }
                </p>
                <div class="flex items-center gap-2">
                    <form method="post" action=(restart_url)>
                        button(
                            variant: ButtonVariant::Outline,
                            size: ButtonSize::Sm,
                            attrs: attributes! { type="submit" },
                            (if stopped { "Start" } else { "Restart" })
                        )
                    </form>
                    if !stopped {
                        <form method="post" action=(stop_url)>
                            button(
                                variant: ButtonVariant::Outline,
                                size: ButtonSize::Sm,
                                attrs: attributes! { type="submit" },
                                "Stop"
                            )
                        </form>
                    }
                </div>
            </div>
        }
    })
}

/// How to open Stalwart's panel and, until its setup has run, how to sign in to it.
#[component]
async fn setup_card(password: &str) -> Result<impl View> {
    let panel = email_server::panel_url();
    let data = StalwartFiles::get().data().display().to_string();
    let tunnel = format!("ssh -L {PANEL_PORT}:127.0.0.1:{PANEL_PORT} <this server>");
    let sign_in = if email_server::is_set_up() { email_server::sign_in_url().await } else { None };

    Ok(view! {
        if email_server::is_set_up() {
            settings_card(
                title: "Panel",
                text: "Stalwart's own panel, where its domains, accounts and listeners are set.",
                if let Some(sign_in) = &sign_in {
                    <p class="text-sm">
                        <a href=(sign_in) target="_blank" rel="noreferrer" class="font-mono font-medium underline underline-offset-4">(sign_in)</a>
                        ". Sign in with the administrator its setup made."
                    </p>
                    <p class="text-sm text-muted-foreground">
                        "Stalwart signs in only at the HTTPS address of the hostname its setup gave it. "
                        <span class="font-mono">(&panel)</span>
                        " shows the same panel but refuses the sign-in with \"Unknown client id\"."
                    </p>
                } else {
                    <p class="text-sm">
                        "Stalwart does not answer at " <span class="font-mono font-medium">(&panel)</span>
                        ", so oxploy cannot tell its address. Its log below says why."
                    </p>
                }
                <p class="text-sm text-muted-foreground">
                    "Stalwart opens the ports of its listeners on every network interface of this machine. The ones below 1024, such as SMTP's 25, need a privilege oxploy's user may not have: Stalwart skips those, and says so in its log."
                </p>
            )
        } else {
            settings_card(
                title: "Setup",
                text: "Stalwart has no configuration yet, so it serves only its setup, which writes one.",
                <ol class="flex list-decimal flex-col gap-4 pl-5 text-sm">
                    <li>
                        "Open "
                        <a href=(&panel) target="_blank" rel="noreferrer" class="font-mono font-medium underline underline-offset-4">(&panel)</a>
                        ". It answers only on this machine; from another one, open it through an SSH tunnel:"
                        <div class="mt-2">copy_text(text: &tunnel, block: true)</div>
                    </li>
                    <li>
                        "Sign in as " <span class="font-mono font-medium">(SETUP_ADMIN)</span> " with this password, which oxploy made:"
                        <div class="mt-2">copy_text(text: password, block: true)</div>
                    </li>
                    <li>
                        "If the setup asks where to keep the data, use Stalwart's folder, which stays when the email server is off:"
                        <div class="mt-2">copy_text(text: &data, block: true)</div>
                    </li>
                    <li>
                        "When the setup ends, write down the administrator it shows, then restart Stalwart above. It then runs the server you set up, and this password stops working."
                    </li>
                </ol>
            )
        }
    })
}

/// A dialog that confirms turning the email server off.
#[component]
async fn turn_off_dialog(cx: &Cx, open: &Signal<bool>, action: &str) -> Result<impl View> {
    let open = open.clone();
    let title_id = element_id(cx);

    Ok(view! {
        alert_dialog(
            open: $(open.get()),
            attrs: attributes! { aria-labelledby=(&title_id) },
            dialog_content(
                dialog_header(
                    dialog_title(attrs: attributes! { id=(&title_id) }, "Turn off the email server")
                    dialog_description(
                        "Stalwart stops, and no mail goes in or out. Its configuration and data stay, and turning it on again in Settings takes them up."
                    )
                )
                dialog_footer(
                    button(
                        variant: ButtonVariant::Ghost,
                        attrs: attributes! { type="button" @click=$(|_e: Event| open.set(false)) },
                        "Cancel"
                    )
                    <form method="post" action=(action)>
                        button(
                            variant: ButtonVariant::Destructive,
                            attrs: attributes! { type="submit" },
                            "Turn off"
                        )
                    </form>
                )
            )
        )
    })
}

/// "once", "twice" or "3 times".
fn times(count: u32) -> String {
    match count {
        1 => "once".to_owned(),
        2 => "twice".to_owned(),
        count => format!("{count} times"),
    }
}

/// `text` without the escape sequences that color a terminal, which Stalwart writes
/// even to a file.
fn without_colors(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            plain.push(c);
            continue;
        }
        // A sequence is `ESC [`, parameters, and a final character from `@` to `~`.
        if chars.next_if_eq(&'[').is_some() {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    plain
}

/// Downloads Stalwart, turning the email server on if it is not.
#[route(POST "./install")]
async fn install(cx: &Cx) -> Result<SeeOther> {
    require_server_owner(cx).await?;
    Stalwart::get(cx).turn_on().await?;
    Ok(see_other(href!(page).resolve(cx)))
}

/// Starts Stalwart, stopping it first if it runs.
#[route(POST "./restart")]
async fn restart(cx: &Cx) -> Result<SeeOther> {
    require_server_owner(cx).await?;
    Stalwart::get(cx).restart().await?;
    Ok(see_other(href!(page).resolve(cx)))
}

/// Stops Stalwart until it is started again.
#[route(POST "./stop")]
async fn stop(cx: &Cx) -> Result<SeeOther> {
    require_server_owner(cx).await?;
    Stalwart::get(cx).stop().await?;
    Ok(see_other(href!(page).resolve(cx)))
}

/// Stops Stalwart and turns the email server off, then shows Settings.
#[route(POST "./turn-off")]
async fn turn_off(cx: &Cx) -> Result<SeeOther> {
    require_server_owner(cx).await?;
    Stalwart::get(cx).turn_off().await?;
    Ok(see_other(href!(super::settings::page).resolve(cx)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_are_taken_out_of_the_log() {
        let line = "\u{1b}[37m2026-11-30T14:46:26Z\u{1b}[0m \u{1b}[33;1mWARN\u{1b}[0m Server started";
        assert_eq!(without_colors(line), "2026-11-30T14:46:26Z WARN Server started");
        assert_eq!(without_colors("no colors"), "no colors");
    }
}
