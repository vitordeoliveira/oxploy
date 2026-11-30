//! The email server: Stalwart, a mail server written in Rust, which oxploy downloads and
//! runs on this machine once the super admin turns it on in Settings.
//!
//! oxploy runs one fixed version of Stalwart, [`VERSION`], and knows the checksum of its
//! file for each machine, so a file changed on GitHub is refused. The binary goes in
//! `stalwart/<version>` under the data folder, and Stalwart's configuration and data in
//! `stalwart/data`, which stay when it is turned off.
//!
//! Like an app, Stalwart runs in a process group of its own, so it outlives the panel,
//! and its PID is written in its folder, so a restarted panel takes it back instead of
//! starting a second one. While the panel runs, it starts Stalwart again after it exits,
//! waiting longer after each crash.
//!
//! Its first start finds no configuration, so Stalwart serves only its setup, at
//! [`panel_url`], where the super admin signs in as [`SETUP_ADMIN`] with the password
//! oxploy made. The setup writes the configuration, and the next start runs the server
//! it set up.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use toasty::Db;
use topcoat::context::{Cx, app_context};

use super::app_files::data_dir;
use super::archive::{sha256, unpack};
use super::project::now;
use super::runtime::{backoff, group_is_alive, is_alive, signal_group, system_env};
use super::time_zone;
use super::update::{download, version_of};

/// The version of Stalwart oxploy runs.
pub const VERSION: &str = "1.2.2";

/// The port on 127.0.0.1 that Stalwart serves its setup on. It is also the port of the
/// plain HTTP listener a finished setup makes, so its panel stays there.
pub const PANEL_PORT: u16 = 8080;

/// The administrator Stalwart's setup signs in as.
pub const SETUP_ADMIN: &str = "admin";

/// Stalwart's files for each machine oxploy runs on: its architecture and system, as
/// Rust names them, the target in the file's name, and the file's SHA-256 checksum.
const BUILDS: [(&str, &str, &str, &str); 4] = [
    (
        "aarch64",
        "macos",
        "aarch64-apple-darwin",
        "322936b9bf923253f6fecd8e2d071aa4d6a268a5e809a92dd9d9d973c73473f3",
    ),
    (
        "x86_64",
        "macos",
        "x86_64-apple-darwin",
        "60378d7a5cf7afbea7e60f0aca866c114e6e6be35d2a6f02bf9511d9eaf7201a",
    ),
    (
        "x86_64",
        "linux",
        "x86_64-unknown-linux-gnu",
        "2c1afc7aaf809ec940e7f6edfa17d2193ad6893efd91a76e3d5d923b366583d2",
    ),
    (
        "aarch64",
        "linux",
        "aarch64-unknown-linux-gnu",
        "df635aece4c10c45a9b62a7d0b2fdcd7e4ab258191db2681d723634ee97ef37f",
    ),
];

/// How often the panel checks that Stalwart runs when it should.
const WATCH_INTERVAL: Duration = Duration::from_secs(2);

/// How long Stalwart may take to exit after being asked to, before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// How long Stalwart must run before its earlier crashes stop lengthening the wait
/// before the next start.
const STABLE_AFTER: Duration = Duration::from_secs(60);

/// The largest Stalwart's log grows before the next start moves it aside.
const MAX_LOG_LEN: u64 = 10 * 1024 * 1024;

/// The email server, once the super admin turned it on. There is at most one.
#[derive(Debug, toasty::Model)]
pub struct EmailServer {
    #[key]
    #[auto]
    pub id: u64,

    /// The password of [`SETUP_ADMIN`], which signs in to Stalwart's setup.
    pub setup_password: String,

    /// When the super admin stopped it, in seconds since the Unix epoch, while it
    /// should not run.
    pub stopped_at: Option<i64>,

    /// When it was turned on, in seconds since the Unix epoch.
    pub created_at: i64,
}

impl EmailServer {
    /// The email server, if it is turned on.
    pub async fn get_in(db: &Db) -> toasty::Result<Option<EmailServer>> {
        EmailServer::all().first().exec(&mut db.clone()).await
    }
}

/// Where Stalwart's panel answers on this machine.
pub fn panel_url() -> String {
    format!("http://127.0.0.1:{PANEL_PORT}")
}

/// The address where Stalwart's panel signs in once its setup has run: `https://` and the
/// hostname the setup gave it. Its sign-in takes the page's own address as its OAuth
/// client, and Stalwart knows only this one, so [`panel_url`] shows the panel but refuses
/// the sign-in. Stalwart says the address as the issuer of its OAuth. `None` when it does
/// not answer.
pub async fn sign_in_url() -> Option<String> {
    let ask = || {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .into();
        let mut response = agent
            .get(format!("{}/.well-known/oauth-authorization-server", panel_url()))
            .call()
            .ok()?;
        sign_in_url_from(&response.body_mut().read_to_string().ok()?)
    };
    tokio::task::spawn_blocking(ask).await.ok().flatten()
}

/// The panel's address in Stalwart's OAuth metadata.
fn sign_in_url_from(metadata: &str) -> Option<String> {
    let metadata: serde_json::Value = serde_json::from_str(metadata).ok()?;
    let issuer = metadata.get("issuer")?.as_str()?.trim_end_matches('/');
    (!issuer.is_empty()).then(|| format!("{issuer}/admin/"))
}

/// Stalwart's files, in `stalwart` under the data folder.
pub struct StalwartFiles {
    root: PathBuf,
}

impl StalwartFiles {
    pub fn get() -> StalwartFiles {
        StalwartFiles {
            root: data_dir().join("stalwart"),
        }
    }

    /// The binary of [`VERSION`].
    pub fn binary(&self) -> PathBuf {
        self.root.join(VERSION).join("stalwart")
    }

    /// The folder Stalwart runs in, with its configuration, where its setup can keep
    /// its data too.
    pub fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    /// The configuration Stalwart's setup writes.
    pub fn config(&self) -> PathBuf {
        self.data().join("config.json")
    }

    /// What Stalwart prints, with the lines oxploy adds.
    pub fn log(&self) -> PathBuf {
        self.root.join("stalwart.log")
    }

    fn pid_file(&self) -> PathBuf {
        self.root.join("stalwart.pid")
    }

    /// Where a download is prepared.
    fn download(&self) -> PathBuf {
        self.root.join(".download")
    }
}

/// Whether Stalwart's setup has written its configuration.
pub fn is_set_up() -> bool {
    StalwartFiles::get().config().is_file()
}

/// How far the download of Stalwart got.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Downloading,
    /// Checking the download against its checksum, and that it runs here.
    Checking,
    Failed(String),
}

/// The times Stalwart exited on its own since it was last started, as this run of the
/// panel saw them.
#[derive(Clone, Debug, Default)]
pub struct Exits {
    pub count: u32,
    /// When it last exited, and how.
    pub last: Option<(SystemTime, String)>,
}

/// Downloads Stalwart, and keeps it running while the email server is on and not
/// stopped.
#[derive(Clone)]
pub struct Stalwart {
    shared: Arc<Shared>,
}

struct Shared {
    db: Db,
    /// The download under way, or the last one, which failed.
    installing: Mutex<Option<Step>>,
    process: Mutex<Option<Process>>,
    /// Whether the super admin is starting or stopping it, which the watcher leaves
    /// alone meanwhile.
    busy: Mutex<bool>,
    exits: Mutex<Exits>,
    crashes: Mutex<Crashes>,
}

/// Stalwart's running process.
struct Process {
    pid: u32,
    /// The child, when this run of the panel started it. A process taken back after the
    /// panel restarted is not its child.
    child: Option<Child>,
    /// When this run of the panel started it, or took it back.
    started: Instant,
    /// When it started, as the system says for one taken back.
    since: SystemTime,
}

impl Process {
    /// Describes how the process exited, or returns `None` while it runs.
    fn exited(&mut self) -> Option<String> {
        match &mut self.child {
            Some(child) => match child.try_wait() {
                Ok(None) => None,
                Ok(Some(status)) => Some(status.to_string()),
                Err(error) => Some(error.to_string()),
            },
            None => (!is_alive(self.pid)).then(|| "it exited".to_owned()),
        }
    }
}

/// The restarts of a Stalwart that keeps exiting.
#[derive(Default)]
struct Crashes {
    count: u32,
    retry_at: Option<Instant>,
}

/// Keeps the watcher away until dropped.
struct Hold<'a> {
    shared: &'a Shared,
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        *lock(&self.shared.busy) = false;
    }
}

impl Stalwart {
    /// Starts checking, on a task of its own, that Stalwart runs while the email server
    /// is on: taking back the process a previous run of the panel started, or starting
    /// it.
    pub fn start(db: Db) -> Stalwart {
        let stalwart = Stalwart {
            shared: Arc::new(Shared {
                db,
                installing: Mutex::default(),
                process: Mutex::default(),
                busy: Mutex::default(),
                exits: Mutex::default(),
                crashes: Mutex::default(),
            }),
        };
        let watcher = stalwart.clone();
        tokio::spawn(async move {
            loop {
                if let Err(error) = watcher.check().await {
                    eprintln!("oxploy: could not check the email server: {error}");
                }
                tokio::time::sleep(WATCH_INTERVAL).await;
            }
        });
        stalwart
    }

    /// Returns the one registered on the router.
    pub fn get(cx: &Cx) -> &Stalwart {
        app_context::<Stalwart>(cx)
    }

    /// Turns the email server on, and downloads Stalwart unless it is here already.
    pub async fn turn_on(&self) -> toasty::Result<()> {
        if EmailServer::get_in(&self.shared.db).await?.is_none() {
            toasty::create!(EmailServer {
                setup_password: new_password(),
                stopped_at: None,
                created_at: now(),
            })
            .exec(&mut self.shared.db.clone())
            .await?;
        }
        if !self.is_installed() {
            self.install();
        }
        Ok(())
    }

    /// Whether Stalwart's binary is here.
    pub fn is_installed(&self) -> bool {
        StalwartFiles::get().binary().is_file()
    }

    /// The download under way, or the last one, which failed.
    pub fn installing(&self) -> Option<Step> {
        lock(&self.shared.installing).clone()
    }

    /// Starts downloading Stalwart on a task of its own, unless a download is under way.
    pub fn install(&self) {
        let mut installing = lock(&self.shared.installing);
        if matches!(*installing, Some(Step::Downloading | Step::Checking)) {
            return;
        }
        let Some(build) = build_for(std::env::consts::ARCH, std::env::consts::OS) else {
            *installing = Some(Step::Failed(format!(
                "Stalwart v{VERSION} has no build oxploy knows for {}-{}",
                std::env::consts::ARCH,
                std::env::consts::OS
            )));
            return;
        };
        *installing = Some(Step::Downloading);
        let shared = self.shared.clone();
        tokio::spawn(async move {
            let preparing = shared.clone();
            let prepared = tokio::task::spawn_blocking(move || {
                prepare(&StalwartFiles::get(), build, |step| *lock(&preparing.installing) = Some(step))
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            *lock(&shared.installing) = prepared.err().map(Step::Failed);
        });
    }

    /// When Stalwart's process started, while it runs.
    pub fn running_since(&self) -> Option<SystemTime> {
        let mut process = lock(&self.shared.process);
        let process = process.as_mut()?;
        process.exited().is_none().then_some(process.since)
    }

    /// How often Stalwart exited on its own since it was last started.
    pub fn exits(&self) -> Exits {
        lock(&self.shared.exits).clone()
    }

    /// Stops Stalwart until it is started again.
    pub async fn stop(&self) -> toasty::Result<()> {
        let _hold = self.hold();
        if let Some(mut server) = EmailServer::get_in(&self.shared.db).await? {
            server
                .update()
                .stopped_at(Some(now()))
                .exec(&mut self.shared.db.clone())
                .await?;
        }
        self.stop_process().await;
        Ok(())
    }

    /// Starts Stalwart, stopping it first if it runs, as after its setup.
    pub async fn restart(&self) -> toasty::Result<()> {
        let _hold = self.hold();
        let Some(mut server) = EmailServer::get_in(&self.shared.db).await? else {
            return Ok(());
        };
        self.stop_process().await;
        if server.stopped_at.is_some() {
            server
                .update()
                .stopped_at(None)
                .exec(&mut self.shared.db.clone())
                .await?;
        }
        *lock(&self.shared.crashes) = Crashes::default();
        *lock(&self.shared.exits) = Exits::default();
        if self.is_installed()
            && let Err(error) = self.spawn(&server)
        {
            note(&format!("Stalwart could not start: {error}"));
        }
        Ok(())
    }

    /// Stops Stalwart and turns the email server off. Stalwart's files stay, so turning
    /// it on again takes up its configuration and data.
    pub async fn turn_off(&self) -> toasty::Result<()> {
        let _hold = self.hold();
        self.stop_process().await;
        EmailServer::all()
            .delete()
            .exec(&mut self.shared.db.clone())
            .await
    }

    /// Keeps the watcher away while the returned value lives.
    fn hold(&self) -> Hold<'_> {
        *lock(&self.shared.busy) = true;
        Hold {
            shared: &self.shared,
        }
    }

    /// Makes sure Stalwart runs if it should, once.
    async fn check(&self) -> toasty::Result<()> {
        let server = EmailServer::get_in(&self.shared.db).await?;
        let Some(server) = server.filter(|server| server.stopped_at.is_none()) else {
            *lock(&self.shared.crashes) = Crashes::default();
            return Ok(());
        };
        if *lock(&self.shared.busy) || !self.is_installed() {
            return Ok(());
        }

        let exited = {
            let mut process = lock(&self.shared.process);
            let state = process
                .as_mut()
                .map(|running| (running.exited(), running.started.elapsed(), running.pid));
            match state {
                None => None,
                Some((None, running_for, _)) => {
                    drop(process);
                    if running_for > STABLE_AFTER {
                        *lock(&self.shared.crashes) = Crashes::default();
                    }
                    return Ok(());
                }
                Some((Some(how), _, pid)) => {
                    *process = None;
                    drop(process);
                    // What Stalwart started would go on running beside the next start,
                    // so it goes too.
                    if group_is_alive(pid) {
                        signal_group(pid, libc::SIGKILL);
                    }
                    Some(how)
                }
            }
        };
        let mut crashes = lock(&self.shared.crashes);
        if let Some(how) = exited {
            crashes.count += 1;
            let wait = backoff(crashes.count);
            crashes.retry_at = Some(Instant::now() + wait);
            note(&format!("Stalwart exited ({how}). Starting it again in {}s.", wait.as_secs()));
            let mut exits = lock(&self.shared.exits);
            exits.count += 1;
            exits.last = Some((SystemTime::now(), how));
        } else if crashes.retry_at.is_none() && self.take_back() {
            return Ok(());
        }
        if crashes.retry_at.is_some_and(|retry_at| Instant::now() < retry_at) {
            return Ok(());
        }
        if let Err(error) = self.spawn(&server) {
            crashes.count += 1;
            crashes.retry_at = Some(Instant::now() + backoff(crashes.count));
            note(&format!("Stalwart could not start: {error}"));
        }
        Ok(())
    }

    /// Starts Stalwart. Until its setup wrote the configuration, it serves only the
    /// setup, which [`SETUP_ADMIN`] signs in to with the server's password.
    fn spawn(&self, server: &EmailServer) -> io::Result<()> {
        let files = StalwartFiles::get();
        fs::create_dir_all(files.data())?;
        let log_path = files.log();
        if fs::metadata(&log_path).is_ok_and(|metadata| metadata.len() > MAX_LOG_LEN) {
            let _ = fs::rename(&log_path, log_path.with_extension("log.1"));
        }
        note(&format!("Starting Stalwart v{VERSION}"));
        let log = OpenOptions::new().create(true).append(true).open(&log_path)?;
        let mut command = Command::new(files.binary());
        command
            .current_dir(files.data())
            .env_clear()
            .envs(system_env())
            .env("CONFIG_PATH", files.config())
            .env("STALWART_RECOVERY_MODE_PORT", PANEL_PORT.to_string())
            .env("STALWART_RECOVERY_MODE_BIND", "127.0.0.1");
        // This administrator passes two-factor authentication by, so it is set only
        // while the setup needs it.
        if !files.config().is_file() {
            command.env(
                "STALWART_RECOVERY_ADMIN",
                format!("{SETUP_ADMIN}:{}", server.setup_password),
            );
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            // A group of its own keeps it running when the panel stops.
            .process_group(0)
            .spawn()?;
        fs::write(files.pid_file(), format!("{}\n", child.id()))?;
        *lock(&self.shared.process) = Some(Process {
            pid: child.id(),
            child: Some(child),
            started: Instant::now(),
            since: SystemTime::now(),
        });
        Ok(())
    }

    /// Tracks the Stalwart a previous run of the panel started, if it still runs.
    fn take_back(&self) -> bool {
        let Some((pid, since)) = running_from(&StalwartFiles::get()) else {
            return false;
        };
        *lock(&self.shared.process) = Some(Process {
            pid,
            child: None,
            started: Instant::now(),
            since,
        });
        true
    }

    /// Stops Stalwart's process, if it runs: asks it and what it started in its group
    /// to exit, and kills them if they have not after [`STOP_TIMEOUT`].
    async fn stop_process(&self) {
        let files = StalwartFiles::get();
        let process = lock(&self.shared.process).take().or_else(|| {
            running_from(&files).map(|(pid, since)| Process {
                pid,
                child: None,
                started: Instant::now(),
                since,
            })
        });
        if let Some(mut process) = process {
            signal_group(process.pid, libc::SIGTERM);
            let deadline = Instant::now() + STOP_TIMEOUT;
            while process.exited().is_none() || group_is_alive(process.pid) {
                if Instant::now() >= deadline {
                    signal_group(process.pid, libc::SIGKILL);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        let _ = fs::remove_file(files.pid_file());
    }
}

/// The target in the name of Stalwart's file for this architecture and system, with
/// the file's checksum, if oxploy knows one.
fn build_for(arch: &str, os: &str) -> Option<(&'static str, &'static str)> {
    BUILDS
        .iter()
        .find(|(build_arch, build_os, _, _)| *build_arch == arch && *build_os == os)
        .map(|(_, _, target, checksum)| (*target, *checksum))
}

/// Downloads Stalwart's file for `target`, checks it against `checksum` and that its
/// binary runs here, and puts the binary in its version's folder. `step` hears how far
/// it got.
fn prepare(
    files: &StalwartFiles,
    (target, checksum): (&str, &str),
    step: impl Fn(Step),
) -> Result<(), String> {
    let work = files.download();
    let _ = fs::remove_dir_all(&work);
    let unpacked = work.join("unpacked");
    fs::create_dir_all(&unpacked)
        .map_err(|error| format!("{} could not be made: {error}", work.display()))?;
    let archive = work.join("stalwart.tar.gz");
    let url = format!(
        "https://github.com/stalwartlabs/stalwart/releases/download/v{VERSION}/stalwart-{target}.tar.gz"
    );
    let result = (|| {
        download(&url, &archive)?;
        step(Step::Checking);
        let actual = sha256(&archive).map_err(|error| format!("the download could not be read: {error}"))?;
        if actual != checksum {
            return Err(format!(
                "the download does not match the checksum oxploy knows for Stalwart v{VERSION}"
            ));
        }
        unpack(&archive, &unpacked)?;
        put_in_place(&unpacked.join("stalwart"), &files.binary())
    })();
    let _ = fs::remove_dir_all(&work);
    result
}

/// Makes the unpacked binary at `from` runnable, which its archive does not, checks that
/// it is [`VERSION`] and runs here, and moves it to `to`.
fn put_in_place(from: &Path, to: &Path) -> Result<(), String> {
    if !from.is_file() {
        return Err("the download has no stalwart binary".to_owned());
    }
    fs::set_permissions(from, fs::Permissions::from_mode(0o755))
        .map_err(|error| format!("the binary could not be made runnable: {error}"))?;
    let printed = version_of(from)?;
    if printed != VERSION {
        return Err(format!("the binary says it is \"{printed}\", not {VERSION}"));
    }
    let folder = to.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(folder)
        .map_err(|error| format!("{} could not be made: {error}", folder.display()))?;
    fs::rename(from, to).map_err(|error| format!("the binary could not be put in place: {error}"))
}

/// Returns the process in Stalwart's PID file and when it started, if it is alive and
/// runs a binary in Stalwart's folder, which rules out a PID since reused by another
/// program.
fn running_from(files: &StalwartFiles) -> Option<(u32, SystemTime)> {
    let text = fs::read_to_string(files.pid_file()).ok()?;
    let pid: u32 = text.lines().next()?.parse().ok()?;
    let mut system = System::new().ok()?;
    let process_id = Pid::from_u32(pid);
    let read = ProcessRefreshKind::nothing().with_exe(UpdateKind::Always);
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[process_id]), true, read);
    let process = system.process(process_id)?;
    let root = fs::canonicalize(&files.root).ok()?;
    let ours = fs::canonicalize(process.exe()?).ok()?.starts_with(&root);
    let since = SystemTime::UNIX_EPOCH + Duration::from_secs(process.start_time());
    ours.then_some((pid, since))
}

/// A password for Stalwart's setup.
fn new_password() -> String {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).expect("the system provides random bytes");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Adds a line from oxploy to Stalwart's log, between Stalwart's own lines.
fn note(text: &str) {
    let files = StalwartFiles::get();
    let _ = fs::create_dir_all(&files.root);
    let log = OpenOptions::new().create(true).append(true).open(files.log());
    if let Ok(mut log) = log {
        let now = time_zone::now().strftime("%Y-%m-%d %H:%M:%S");
        let _ = writeln!(log, "==> {now} {text}");
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_signs_in_at_the_issuer() {
        assert_eq!(
            sign_in_url_from(r#"{"issuer":"https://localhost","token_endpoint":"https://localhost/auth/token"}"#),
            Some("https://localhost/admin/".to_owned())
        );
        assert_eq!(
            sign_in_url_from(r#"{"issuer":"https://mail.example.com/"}"#),
            Some("https://mail.example.com/admin/".to_owned())
        );
        assert_eq!(sign_in_url_from(r#"{"issuer":""}"#), None);
        assert_eq!(sign_in_url_from(r#"{"error":"not found"}"#), None);
        assert_eq!(sign_in_url_from("not json"), None);
    }

    #[test]
    fn each_machine_gets_its_own_build() {
        assert_eq!(build_for("aarch64", "macos").map(|(target, _)| target), Some("aarch64-apple-darwin"));
        assert_eq!(build_for("x86_64", "linux").map(|(target, _)| target), Some("x86_64-unknown-linux-gnu"));
        assert_eq!(build_for("riscv64", "linux"), None);
        assert_eq!(build_for("x86_64", "windows"), None);
        for (_, _, _, checksum) in BUILDS {
            assert!(checksum.len() == 64 && checksum.bytes().all(|byte| byte.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn a_binary_that_is_not_there_is_not_installed() {
        let root = std::env::temp_dir().join(format!("oxploy-stalwart-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let error = put_in_place(&root.join("stalwart"), &root.join(VERSION).join("stalwart")).unwrap_err();
        assert_eq!(error, "the download has no stalwart binary");
        fs::remove_dir_all(&root).unwrap();
    }
}
