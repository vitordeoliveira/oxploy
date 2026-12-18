// The views nest deeply enough, as in the MCP page's tools dialog, that checking their
// async types needs more than the compiler's default depth of 128.
#![recursion_limit = "256"]

mod app;
// Installed components come with variants and helpers the app may not use yet.
#[allow(dead_code)]
mod components;
mod db;
mod features;

/// The stack of each of the runtime's threads. A page renders as one future holding its
/// deepest tab's, which in a debug build outgrows the 2 MiB a thread gets otherwise.
const THREAD_STACK: usize = 8 * 1024 * 1024;

fn main() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(THREAD_STACK)
        .build()
        .expect("the runtime starts")
        .block_on(run());
}

async fn run() {
    // An update runs `oxploy --version` to check the binary it downloaded.
    if std::env::args().nth(1).is_some_and(|arg| arg == "--version") {
        println!("oxploy {}", features::update::VERSION);
        return;
    }

    let db = db::connect().await.unwrap();

    // `cargo run -- toasty migration <command>` manages the database schema.
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().is_some_and(|arg| arg == "toasty") {
        if let Err(error) = toasty_cli::ToastyCli::new(db).parse_from(args).await {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
        return;
    }

    // The time zone the super admin picked, which the panel shows times in.
    features::time_zone::PanelTimeZone::load(&db).await.unwrap();
    // Apps made before ports came with them get one, so their project's other apps can
    // use where they answer.
    features::service::Service::give_ports(&db).await.unwrap();
    let monitor = features::monitoring::Monitor::start().unwrap();
    // Keeps Caddy's routes to the apps in step with their domains.
    let caddy = features::caddy::Caddy::start(db.clone());
    // Takes back the apps a previous run started, and starts the ones that should run.
    let deployer = features::deploy::Deployer::start(db.clone(), caddy.clone())
        .await
        .unwrap();
    // Until the super admin exists, creating it asks for a code from the log.
    let open_at = caddy
        .ports()
        .panel_urls()
        .into_iter()
        .next()
        .unwrap_or_else(|| format!("http://{}", caddy.ports().panel));
    let setup_code = features::setup_code::SetupCode::start(&db, &open_at)
        .await
        .unwrap();
    // Sends the email queued in mail.db, trying again later what could not go out.
    let sender = features::mail_server::sender::Sender::start(&db, &caddy.ports().public_ips);
    // Listens for email on port 25 while the mail server is on, and has the members of
    // each inbox sent a copy of what it receives.
    let mail = features::mail_server::receiver::Receiver::start(&db, caddy.clone(), sender.clone()).await;
    // Looks for a newer release, which the super admin can install from the panel.
    let updater = features::update::Updater::start();
    // Tells oxploy.com once a day that this server runs, unless it is turned off.
    features::telemetry::Telemetry::get_in(&db).await.unwrap();
    features::telemetry::Telemetry::start(db.clone());
    topcoat::start(
        app::router()
            .app_context(db)
            .app_context(monitor)
            .app_context(deployer)
            .app_context(caddy)
            .app_context(setup_code)
            .app_context(updater)
            .app_context(mail)
            .app_context(sender)
            .build(),
    )
    .await
    .unwrap();
}
