//! Services, the Rust apps a project deploys, stored in the database. A project may also
//! have external MCP servers, which oxploy only calls, and Email services, which receive
//! email for the project's domains: see [`email`](super::email).

use std::collections::HashSet;

use toasty::Db;
use tokio::sync::Mutex;
use topcoat::{Result, context::Cx};

use super::app_mcp::{self, McpTool};
use super::archive;
use super::caddy::Caddy;
use super::databases::{self, ManagedDatabase};
use super::deploy::Deployer;
use super::domain::Domain;
use super::email::EmailDomain;
use super::environment::{self, EnvironmentError};
use super::github::is_repository_name;
use super::mcp::McpTokenTool;
use super::project::{Details, Project, now};
use super::runtime::FromOxploy;
use crate::db::db;

/// A Rust app deployed from a repository.
#[derive(Debug, toasty::Model)]
pub struct Service {
    #[key]
    #[auto]
    pub id: u64,

    pub name: String,

    /// Names the app on the server, such as its container and the folders it builds
    /// in. Derived from the project and service names when the service is created, and
    /// fixed from then on.
    #[unique]
    pub app_name: String,

    pub description: Option<String>,

    #[index]
    pub project_id: u64,

    /// When the service was created, in seconds since the Unix epoch.
    pub created_at: i64,

    /// The GitHub App that reads the repository. It belongs to the service's
    /// organization, and may have been removed since.
    pub github_app_id: Option<u64>,

    /// The repository to build, as `owner/name`.
    pub repository: Option<String>,

    pub branch: Option<String>,

    /// The folder with the `Cargo.toml` to build, from the repository root, such as
    /// `crates/api`. `None` builds the root.
    pub build_path: Option<String>,

    /// The Rust toolchain to build with, such as `stable` or `1.85`. `None` uses the
    /// repository's `rust-toolchain.toml`, or stable when it has none.
    pub rust_version: Option<String>,

    /// The binary to build, passed to `cargo build --bin`. `None` builds the package's
    /// only binary.
    pub cargo_bin: Option<String>,

    /// The features to enable, comma separated, passed to `cargo build --features`.
    pub cargo_features: Option<String>,

    /// How the service is built. `None` is cargo, as for services made before build
    /// scripts.
    pub build_kind: Option<BuildKind>,

    /// The shell script that builds the service, when it builds with a script.
    pub build_script: Option<String>,

    /// The file the build script leaves in `OXPLOY_OUTPUT_DIR`, which oxploy starts.
    pub script_binary: Option<String>,

    /// The file of the repository's GitHub release to deploy, when the service deploys
    /// releases, such as `api-x86_64-linux.tar.gz`. A `*` stands for any text, such as
    /// the version.
    pub github_asset: Option<String>,

    /// The tag of the release to deploy, when the service deploys releases, such as
    /// `api/v*` for the newest release of a monorepo's app, or `api/v*-beta.*` for its
    /// newest beta. A `*` stands for any text without a `-`, so `v*` leaves out
    /// `v1.4.0-beta.1`. `None` deploys the repository's latest release, as GitHub
    /// marks it. See [`release_tag_matches`].
    pub github_tag: Option<String>,

    /// The binary in the release's file, when the file is an archive, such as `api` or
    /// `bin/api`. A file that is not an archive is the binary itself.
    pub github_asset_binary: Option<String>,

    /// Whether a new GitHub release deploys the service on its own. `None` is no.
    pub deploys_new_releases: Option<bool>,

    /// A shell script that runs after each build, before the new release starts, such
    /// as one that migrates the database.
    pub after_build: Option<String>,

    /// The environment variables, written like a `.env` file, as the user wrote them.
    /// See [`environment`].
    pub environment: Option<String>,

    /// The port on 127.0.0.1 the app answers at: where it listens, passed to it as
    /// `PORT`, or where its container is published. Chosen when the app is made, and
    /// kept.
    pub port: Option<u64>,

    /// The deployment whose build runs: the latest one that went live.
    pub release_id: Option<u64>,

    /// When the user stopped the app, in seconds since the Unix epoch. `None` while it
    /// should run.
    pub stopped_at: Option<i64>,

    /// When oxploy decided whether the app needed a domain at the server's address, in
    /// seconds since the Unix epoch: the first time it deployed while the server had a
    /// public address, before the build, so that the app already gets the domain's
    /// address. It gives one only if the service had no domain then, and only that once,
    /// so a domain the user removes stays removed.
    pub domain_offered_at: Option<i64>,

    /// The domain the service's Open button opens. Without one, or once it is deleted, it
    /// opens the first domain of the user's own, or else the one oxploy gave the app.
    pub default_domain_id: Option<u64>,

    /// The path the app serves MCP at on its port, such as `/mcp`, or `None` when it
    /// serves none. See [`app_mcp`].
    pub mcp_path: Option<String>,

    /// The token oxploy gives the app in `OXPLOY_MCP_TOKEN` and calls its MCP server
    /// with. Made the first time MCP is turned on, and kept when it is turned off, so
    /// turning it on again needs no restart. An external MCP server's is the one it
    /// takes, which oxploy made or the user gave.
    pub mcp_token: Option<String>,

    /// What the service is. `None` is an app, as for services made before external MCP
    /// servers.
    pub kind: Option<ServiceKind>,

    /// Where an external MCP server answers, such as `https://api.example.com/mcp`.
    /// See [`app_mcp::external_url`].
    pub mcp_url: Option<String>,

    /// The Dockerfile a service built with Docker builds, from the build path, such as
    /// `deploy/Dockerfile`. `None` is `Dockerfile`.
    pub dockerfile: Option<String>,

    /// The port the app listens on in its container, which oxploy publishes at
    /// [`port`](Self::port) on 127.0.0.1. `None` is the same port.
    pub container_port: Option<u64>,

    /// Where the service goes among its project's, from 0, once the user put them in
    /// an order of their own. The ones without come after, oldest first, as a service
    /// made since does.
    pub position: Option<u64>,
}

/// What a service is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, toasty::Embed)]
pub enum ServiceKind {
    /// A Rust app that oxploy builds and runs.
    App,
    /// An MCP server that runs elsewhere, which oxploy only calls, at its URL.
    ExternalMcp,
    /// The domains whose email the mail server receives for the project, with their
    /// mailboxes. Nothing to build or run.
    Email,
}

/// Why an external MCP server's URL or token was turned down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalProblem {
    /// The name or description is not valid.
    Details,
    /// The URL is not one oxploy calls; see [`app_mcp::external_url`].
    Url,
    /// The token cannot be sent in a header; see [`app_mcp::is_token`].
    Token,
}

impl std::fmt::Display for ExternalProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Details => "The name is required, and the name and description must not be too long.",
            Self::Url => "The URL starts with https:// and names a host, such as https://api.example.com/mcp, without a user or a #.",
            Self::Token => "The token has letters, digits and symbols only, without spaces, and up to 512 of them.",
        })
    }
}

/// How a service is built.
#[derive(Clone, Copy, Debug, PartialEq, Eq, toasty::Embed)]
pub enum BuildKind {
    /// `cargo build --release`, with the options in the cargo settings.
    Cargo,
    /// A shell script the user writes.
    Script,
    /// A file of one of the repository's GitHub releases, built elsewhere: the binary,
    /// or an archive with it.
    Release,
    /// `docker build` with the repository's Dockerfile, whose image runs in a
    /// container. See [`docker`](super::docker).
    Dockerfile,
}

/// How Docker builds and runs a service, as the user typed it.
pub struct DockerfileBuild<'a> {
    /// The Dockerfile, from the build path. Empty is `Dockerfile`.
    pub dockerfile: &'a str,
    /// The port the app listens on in its container. Empty is the one oxploy passes in
    /// `PORT`.
    pub port: &'a str,
}

/// A build script, as the user wrote it.
pub struct BuildScript<'a> {
    pub script: &'a str,
    /// The file the script leaves in `OXPLOY_OUTPUT_DIR`.
    pub binary: &'a str,
}

/// The file of a GitHub release a service deploys, as the user typed it.
pub struct ReleaseBuild<'a> {
    /// The release's tag, where `*` stands for any text without a `-`. Empty is the
    /// repository's latest release.
    pub tag: &'a str,
    /// The file's name, where `*` stands for any text.
    pub file: &'a str,
    /// The binary in the file, when it is an archive.
    pub binary: &'a str,
    /// Whether new releases deploy on their own.
    pub automatic: bool,
}

/// The most bytes a build script may take.
pub const MAX_SCRIPT_LEN: usize = 16 * 1024;

/// Where a service's code comes from, as the user chose it.
pub struct Source<'a> {
    pub github_app_id: u64,
    pub repository: &'a str,
    pub branch: &'a str,
    pub build_path: &'a str,
}

/// How cargo builds a service, as the user typed it.
pub struct CargoBuild<'a> {
    pub rust_version: &'a str,
    pub binary: &'a str,
    pub features: &'a str,
}

/// The most features a build may enable.
const MAX_FEATURES: usize = 32;

/// The most characters an app name may have, which keeps it a valid DNS label.
const MAX_APP_NAME_LEN: usize = 63;

/// Serializes picking app names, so two services created at once cannot get the same
/// one.
static NAMING: Mutex<()> = Mutex::const_new(());

/// The ports oxploy gives apps, on 127.0.0.1.
const PORTS: std::ops::RangeInclusive<u64> = 10_000..=19_999;

/// Serializes picking ports, so two apps cannot get the same one.
static PORTING: Mutex<()> = Mutex::const_new(());

impl Service {
    /// Returns the services of a project, in the order the user put them, then oldest
    /// first.
    pub async fn in_project(cx: &Cx, project_id: u64) -> Result<Vec<Service>> {
        let mut services = Service::filter_by_project_id(project_id)
            .exec(&mut db(cx))
            .await?;
        services.sort_by_key(|service| (service.position.is_none(), service.position, service.id));
        Ok(services)
    }

    /// Moves the service with this ID to `index` among its project's services, in the
    /// order [`in_project`](Self::in_project) gives them, and keeps that order. The
    /// service takes the place of the one there, which moves aside. Returns `false`,
    /// changing nothing, if the project has no such service.
    pub async fn place(cx: &Cx, project_id: u64, service_id: u64, index: usize) -> Result<bool> {
        let mut services = Self::in_project(cx, project_id).await?;
        let Some(from) = services.iter().position(|service| service.id == service_id) else {
            return Ok(false);
        };
        let moving = services.remove(from);
        services.insert(index.min(services.len()), moving);
        for (position, service) in services.iter_mut().enumerate() {
            let position = Some(position as u64);
            if service.position != position {
                service.update().position(position).exec(&mut db(cx)).await?;
            }
        }
        Ok(true)
    }

    /// Returns how many services a project has.
    pub async fn count_in(cx: &Cx, project_id: u64) -> Result<u64> {
        let count = Service::filter_by_project_id(project_id)
            .count()
            .exec(&mut db(cx))
            .await?;
        Ok(count)
    }

    /// Returns the service with this ID if it belongs to the project.
    pub async fn find_in(cx: &Cx, project_id: u64, id: u64) -> Result<Option<Service>> {
        let service = Service::filter_by_id(id).first().exec(&mut db(cx)).await?;
        Ok(service.filter(|service| service.project_id == project_id))
    }

    /// Creates an app in `project`. Returns `None`, creating nothing, if the details
    /// are invalid.
    pub async fn add(cx: &Cx, project: &Project, details: &Details<'_>) -> Result<Option<Service>> {
        let Some((name, description)) = details.normalize() else {
            return Ok(None);
        };
        Self::insert(cx, project, name, description, ServiceKind::App, None)
            .await
            .map(Some)
    }

    /// Creates an external MCP server in `project`, which oxploy calls at `url` with
    /// `token`, or with a token it makes when there is none. Returns why not instead,
    /// creating nothing, if the details, the URL or the token are not valid.
    pub async fn add_external(
        cx: &Cx,
        project: &Project,
        details: &Details<'_>,
        url: &str,
        token: Option<&str>,
    ) -> Result<Result<Service, ExternalProblem>> {
        let Some((name, description)) = details.normalize() else {
            return Ok(Err(ExternalProblem::Details));
        };
        let (url, token) = match external_settings(url, token) {
            Ok(settings) => settings,
            Err(problem) => return Ok(Err(problem)),
        };
        let external = (url, token.unwrap_or_else(app_mcp::new_token));
        Self::insert(cx, project, name, description, ServiceKind::ExternalMcp, Some(external))
            .await
            .map(Ok)
    }

    /// Creates an Email service in `project`. Returns `None`, creating nothing, if the
    /// details are invalid.
    pub async fn add_email(cx: &Cx, project: &Project, details: &Details<'_>) -> Result<Option<Service>> {
        let Some((name, description)) = details.normalize() else {
            return Ok(None);
        };
        Self::insert(cx, project, name, description, ServiceKind::Email, None)
            .await
            .map(Some)
    }

    /// Changes where an external MCP server answers and the token it takes, keeping the
    /// token when `token` is `None`. Returns why not instead, changing nothing, if the
    /// URL or the token are not valid.
    pub async fn set_external_mcp(
        &mut self,
        cx: &Cx,
        url: &str,
        token: Option<&str>,
    ) -> Result<Result<(), ExternalProblem>> {
        let (url, token) = match external_settings(url, token) {
            Ok(settings) => settings,
            Err(problem) => return Ok(Err(problem)),
        };
        let token = token.or_else(|| self.mcp_token.clone()).unwrap_or_else(app_mcp::new_token);
        self.update()
            .mcp_url(Some(url))
            .mcp_token(Some(token))
            .exec(&mut db(cx))
            .await?;
        Ok(Ok(()))
    }

    /// Gives an external MCP server a new token oxploy made, for the server to take in
    /// place of the old one.
    pub async fn renew_mcp_token(&mut self, cx: &Cx) -> Result<()> {
        self.update()
            .mcp_token(Some(app_mcp::new_token()))
            .exec(&mut db(cx))
            .await?;
        Ok(())
    }

    /// Whether it is an MCP server that runs elsewhere, rather than an app.
    pub fn is_external(&self) -> bool {
        self.kind == Some(ServiceKind::ExternalMcp)
    }

    /// Whether it is an Email service, rather than an app.
    pub fn is_email(&self) -> bool {
        self.kind == Some(ServiceKind::Email)
    }

    /// Whether it is an app that oxploy builds and runs.
    pub fn is_app(&self) -> bool {
        matches!(self.kind, None | Some(ServiceKind::App))
    }

    /// Whether it serves MCP: an app with MCP turned on in its MCP tab, or an external
    /// MCP server.
    pub fn serves_mcp(&self) -> bool {
        if self.is_external() {
            self.mcp_url.is_some() && self.mcp_token.is_some()
        } else {
            self.mcp_token_in_use().is_some()
        }
    }

    /// Creates a service of `kind` named `name`, with `external`'s URL and token for an
    /// external MCP server.
    async fn insert(
        cx: &Cx,
        project: &Project,
        name: String,
        description: Option<String>,
        kind: ServiceKind,
        external: Option<(String, String)>,
    ) -> Result<Service> {
        let _naming = NAMING.lock().await;
        let app_name = unused_app_name(cx, &project.name, &name).await?;
        let service = toasty::create!(Service {
            name,
            app_name,
            description,
            project_id: project.id,
            created_at: now(),
            github_app_id: None,
            repository: None,
            branch: None,
            build_path: None,
            rust_version: None,
            cargo_bin: None,
            cargo_features: None,
            build_kind: None,
            build_script: None,
            script_binary: None,
            github_asset: None,
            github_tag: None,
            github_asset_binary: None,
            deploys_new_releases: None,
            after_build: None,
            environment: None,
            port: None,
            release_id: None,
            stopped_at: None,
            domain_offered_at: None,
            default_domain_id: None,
            mcp_path: None,
            mcp_token: external.as_ref().map(|(_, token)| token.clone()),
            kind: Some(kind),
            mcp_url: external.map(|(url, _)| url),
            dockerfile: None,
            container_port: None,
            position: None,
        })
        .exec(&mut db(cx))
        .await?;
        let mut service = service;
        if service.is_app() {
            // The port comes with the app, so the project's other apps can use where it
            // answers before its first deploy.
            service.port = assign_port(&db(cx), service.id).await?;
        }
        Ok(service)
    }

    /// Gives a port to each app that has none, as apps made before ports came with
    /// them, which got theirs at their first deploy.
    pub async fn give_ports(db: &Db) -> toasty::Result<()> {
        let services = Service::all().exec(&mut db.clone()).await?;
        for service in services {
            if service.port.is_none() && service.is_app() {
                assign_port(db, service.id).await?;
            }
        }
        Ok(())
    }

    /// Replaces the name and description. The app name stays. Returns `false`, changing
    /// nothing, if the details are invalid.
    pub async fn edit(&mut self, cx: &Cx, details: &Details<'_>) -> Result<bool> {
        let Some((name, description)) = details.normalize() else {
            return Ok(false);
        };
        self.update()
            .name(name)
            .description(description)
            .exec(&mut db(cx))
            .await?;
        Ok(true)
    }

    /// Sets where the code comes from. Returns `false`, changing nothing, if a value is
    /// invalid. The caller checks that the app belongs to the service's organization.
    pub async fn set_source(&mut self, cx: &Cx, source: &Source<'_>) -> Result<bool> {
        let repository = source.repository.trim();
        let branch = source.branch.trim();
        let Some(build_path) = normalize_build_path(source.build_path) else {
            return Ok(false);
        };
        if !is_repository_name(repository) || !is_branch_name(branch) {
            return Ok(false);
        }
        self.update()
            .github_app_id(Some(source.github_app_id))
            .repository(Some(repository.to_owned()))
            .branch(Some(branch.to_owned()))
            .build_path(build_path)
            .exec(&mut db(cx))
            .await?;
        Ok(true)
    }

    /// Sets how cargo builds the service. Returns `false`, changing nothing, if a value
    /// is invalid. Empty values mean the defaults.
    pub async fn set_build(&mut self, cx: &Cx, build: &CargoBuild<'_>) -> Result<bool> {
        let rust_version = build.rust_version.trim();
        let binary = build.binary.trim();
        let Some(features) = normalize_features(build.features) else {
            return Ok(false);
        };
        let valid = (rust_version.is_empty() || is_rust_version(rust_version))
            && (binary.is_empty() || is_target_name(binary));
        if !valid {
            return Ok(false);
        }
        let optional = |value: &str| (!value.is_empty()).then(|| value.to_owned());
        self.update()
            .build_kind(Some(BuildKind::Cargo))
            .rust_version(optional(rust_version))
            .cargo_bin(optional(binary))
            .cargo_features(features)
            .exec(&mut db(cx))
            .await?;
        Ok(true)
    }

    /// Replaces the environment variables, keeping them as written. Returns the problem,
    /// changing nothing, if a line is not a variable oxploy can pass on.
    pub async fn set_environment(
        &mut self,
        cx: &Cx,
        text: &str,
    ) -> Result<Result<(), EnvironmentError>> {
        let text = text.replace("\r\n", "\n");
        let text = text.trim();
        let databases = ManagedDatabase::of_service(cx, self.id).await?;
        if let Err(error) = environment::parse(text, &databases::set_elsewhere(&databases)) {
            return Ok(Err(error));
        }
        let oxploy = FromOxploy::of(&db(cx), self).await?;
        if let Err(error) = environment::check_references(text, &oxploy.usable()) {
            return Ok(Err(error));
        }
        let text = (!text.is_empty()).then(|| text.to_owned());
        self.update().environment(text).exec(&mut db(cx)).await?;
        Ok(Ok(()))
    }

    /// Makes the service build with a script. Returns `false`, changing nothing, if the
    /// script is empty or too long, or the binary is not a plain file name.
    pub async fn set_build_script(&mut self, cx: &Cx, build: &BuildScript<'_>) -> Result<bool> {
        let script = build.script.replace("\r\n", "\n");
        let script = script.trim();
        let binary = build.binary.trim();
        let valid = !script.is_empty() && script.len() <= MAX_SCRIPT_LEN && is_file_name(binary);
        if !valid {
            return Ok(false);
        }
        self.update()
            .build_kind(Some(BuildKind::Script))
            .build_script(Some(script.to_owned()))
            .script_binary(Some(binary.to_owned()))
            .exec(&mut db(cx))
            .await?;
        Ok(true)
    }

    /// Makes the service build with Docker and run in a container. Returns `false`,
    /// changing nothing, if the Dockerfile is not a path inside the repository or the
    /// port is not one.
    pub async fn set_dockerfile(&mut self, cx: &Cx, build: &DockerfileBuild<'_>) -> Result<bool> {
        let dockerfile = build.dockerfile.trim().trim_start_matches("./");
        let port = build.port.trim();
        let dockerfile = match dockerfile {
            "" => None,
            path if is_path_inside(path) => Some(path.to_owned()),
            _ => return Ok(false),
        };
        let container_port = match port {
            "" => None,
            port => match port.parse::<u64>() {
                Ok(port @ 1..=65_535) => Some(port),
                _ => return Ok(false),
            },
        };
        self.update()
            .build_kind(Some(BuildKind::Dockerfile))
            .dockerfile(dockerfile)
            .container_port(container_port)
            .exec(&mut db(cx))
            .await?;
        Ok(true)
    }

    /// Makes the service deploy a file of one of its repository's GitHub releases: the
    /// latest, or the newest whose tag matches the build's. Returns `false`, changing
    /// nothing, if the tag is not a tag, the file is not a file name, or the binary is
    /// not a path inside the archive. The binary is kept only for an archive.
    pub async fn set_release(&mut self, cx: &Cx, build: &ReleaseBuild<'_>) -> Result<bool> {
        let tag = build.tag.trim();
        let file = build.file.trim();
        let binary = build.binary.trim().trim_start_matches("./");
        if !is_release_file(file) || !(tag.is_empty() || is_release_tag(tag)) {
            return Ok(false);
        }
        let binary = if archive::is_archive(file) {
            if !is_path_inside(binary) {
                return Ok(false);
            }
            Some(binary.to_owned())
        } else {
            None
        };
        self.update()
            .build_kind(Some(BuildKind::Release))
            .github_tag((!tag.is_empty()).then(|| tag.to_owned()))
            .github_asset(Some(file.to_owned()))
            .github_asset_binary(binary)
            .deploys_new_releases(Some(build.automatic))
            .exec(&mut db(cx))
            .await?;
        Ok(true)
    }

    /// Makes the domain with this ID the one the service's Open button opens. The
    /// caller checks that it is one of the service's.
    pub async fn set_default_domain(&mut self, cx: &Cx, domain_id: u64) -> Result<()> {
        self.update()
            .default_domain_id(Some(domain_id))
            .exec(&mut db(cx))
            .await?;
        Ok(())
    }

    /// Sets the script that runs after each build. An empty one means none. Returns
    /// `false`, changing nothing, if it is too long.
    pub async fn set_after_build(&mut self, cx: &Cx, script: &str) -> Result<bool> {
        let script = script.replace("\r\n", "\n");
        let script = script.trim();
        if script.len() > MAX_SCRIPT_LEN {
            return Ok(false);
        }
        let script = (!script.is_empty()).then(|| script.to_owned());
        self.update().after_build(script).exec(&mut db(cx)).await?;
        Ok(true)
    }

    /// Turns the app's MCP server on at `path`, or off with `None`, and has Caddy hide
    /// the path from the app's domains. Returns `false`, changing nothing, if the path
    /// cannot be one; see [`app_mcp::is_path`].
    pub async fn set_mcp(&mut self, cx: &Cx, path: Option<&str>) -> Result<bool> {
        let path = path.map(str::trim);
        if path.is_some_and(|path| !app_mcp::is_path(path)) {
            return Ok(false);
        }
        let token = match (&self.mcp_token, path) {
            (None, Some(_)) => Some(app_mcp::new_token()),
            (token, _) => token.clone(),
        };
        self.update()
            .mcp_path(path.map(str::to_owned))
            .mcp_token(token)
            .exec(&mut db(cx))
            .await?;
        Caddy::get(cx).changed();
        Ok(true)
    }

    /// The token the app's MCP server takes, while it serves one.
    pub fn mcp_token_in_use(&self) -> Option<&str> {
        self.mcp_path.as_ref().and(self.mcp_token.as_deref())
    }

    /// Whether its app runs in a container: one built with Docker.
    pub fn runs_in_docker(&self) -> bool {
        self.is_app() && self.builds_with() == BuildKind::Dockerfile
    }

    /// The port the app itself listens on: inside its container for one that runs in
    /// Docker, or else its port on 127.0.0.1.
    pub fn app_port(&self) -> Option<u64> {
        match self.runs_in_docker() {
            true => self.container_port.or(self.port),
            false => self.port,
        }
    }

    /// The Dockerfile it builds, from the build path.
    pub fn dockerfile(&self) -> &str {
        self.dockerfile.as_deref().unwrap_or("Dockerfile")
    }

    /// How the service is built.
    pub fn builds_with(&self) -> BuildKind {
        self.build_kind.unwrap_or(BuildKind::Cargo)
    }

    /// The cargo command that builds the service.
    pub fn build_command(&self) -> String {
        cargo_command(
            self.rust_version.as_deref().unwrap_or(""),
            self.cargo_bin.as_deref().unwrap_or(""),
            self.cargo_features.as_deref().unwrap_or(""),
        )
    }

    /// Stops the service and deletes it, with its deployments and files.
    pub async fn remove(self, cx: &Cx) -> Result<()> {
        Deployer::get(cx).forget(&self).await?;
        Domain::remove_all(&db(cx), self.id).await?;
        EmailDomain::remove_all(&db(cx), self.id).await?;
        McpTool::remove_all(&db(cx), self.id).await?;
        McpTokenTool::remove_all(&db(cx), self.id).await?;
        Caddy::get(cx).changed();
        Service::filter_by_id(self.id)
            .delete()
            .exec(&mut db(cx))
            .await?;
        Ok(())
    }

    /// Deletes every service of a project, as [`remove`](Self::remove) does.
    pub async fn remove_all_in(cx: &Cx, project_id: u64) -> Result<()> {
        for service in Self::in_project(cx, project_id).await? {
            service.remove(cx).await?;
        }
        Ok(())
    }
}

/// An external MCP server's URL, as oxploy keeps it, and the token the user gave, or
/// why either is not valid. An empty token is none.
fn external_settings(url: &str, token: Option<&str>) -> Result<(String, Option<String>), ExternalProblem> {
    let url = app_mcp::external_url(url).ok_or(ExternalProblem::Url)?;
    let token = token.map(str::trim).filter(|token| !token.is_empty());
    if token.is_some_and(|token| !app_mcp::is_token(token)) {
        return Err(ExternalProblem::Token);
    }
    Ok((url, token.map(str::to_owned)))
}

/// Returns the app's port on 127.0.0.1, giving it one that no other service has and
/// nothing listens on if it has none yet, or `None` if every port is taken.
pub async fn assign_port(db: &Db, service_id: u64) -> toasty::Result<Option<u64>> {
    let _porting = PORTING.lock().await;
    let mut db = db.clone();
    let services = Service::all().exec(&mut db).await?;
    if let Some(port) = services
        .iter()
        .find(|service| service.id == service_id)
        .and_then(|service| service.port)
    {
        return Ok(Some(port));
    }
    let taken: HashSet<u64> = services.iter().filter_map(|service| service.port).collect();
    let Some(port) = PORTS.into_iter().find(|port| {
        !taken.contains(port)
            && u16::try_from(*port).is_ok_and(|port| std::net::TcpListener::bind(("127.0.0.1", port)).is_ok())
    }) else {
        return Ok(None);
    };
    Service::filter_by_id(service_id)
        .update()
        .port(Some(port))
        .exec(&mut db)
        .await?;
    Ok(Some(port))
}

/// Returns an app name no other service uses, such as `shop-api`, or `shop-api-2`
/// when that one is taken.
async fn unused_app_name(cx: &Cx, project: &str, service: &str) -> Result<String> {
    let mut base: String = [slug(project), slug(service)]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if base.is_empty() {
        base = "app".to_owned();
    }
    // Leaves room for a suffix.
    base.truncate(MAX_APP_NAME_LEN - 4);
    let base = base.trim_end_matches('-');

    let mut db = db(cx);
    for attempt in 1.. {
        let candidate = match attempt {
            1 => base.to_owned(),
            n => format!("{base}-{n}"),
        };
        let taken = Service::filter_by_app_name(&candidate)
            .first()
            .exec(&mut db)
            .await?
            .is_some();
        if !taken {
            return Ok(candidate);
        }
    }
    unreachable!("some suffix is free")
}

/// Lowercases ASCII letters and digits and joins the runs between them with dashes,
/// so `My API!` becomes `my-api`.
pub fn slug(text: &str) -> String {
    let mut slug = String::new();
    for character in text.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_end_matches('-').to_owned()
}

/// Returns the build path without its outer slashes, `None` for the repository root,
/// or no answer if it leaves the repository or is not a plain folder path.
fn normalize_build_path(path: &str) -> Option<Option<String>> {
    let path = path.trim().trim_matches('/');
    if path.is_empty() {
        return Some(None);
    }
    let valid = path.len() <= 255
        && path.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && !segment.chars().any(|c| c.is_control() || c == '\\')
        });
    valid.then(|| Some(path.to_owned()))
}

/// Returns whether `name` names a release's file: a file name, where `*` stands for
/// any text, that is not only stars.
fn is_release_file(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.chars().any(|c| c != '*')
        && !name.chars().any(|c| c == '/' || c == '\\' || c.is_control())
        && name != "."
        && name != ".."
}

/// Returns whether `tag` names a release's tag, where `*` stands for any text: text
/// a git tag can be named, that is not only stars.
fn is_release_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 255
        && tag.chars().any(|c| c != '*')
        && !tag.contains("..")
        && !tag.starts_with('/')
        && !tag.ends_with('/')
        && !tag.chars().any(|c| c.is_whitespace() || c.is_control() || "~^:?[\\".contains(c))
}

/// Returns whether `path` is a file path that stays inside the folder it starts from,
/// such as `api` or `bin/api`.
fn is_path_inside(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 255
        && path.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && !segment.chars().any(|c| c.is_control() || c == '\\')
        })
}

/// Returns whether `name` matches a release file's name as the user typed it, where
/// `*` stands for any text.
pub fn release_file_matches(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        // No star: the whole name must match.
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

/// Returns whether `tag` matches a release tag's name as the user typed it, where `*`
/// stands for any text without a `-`: the version, and no prerelease after it. `v*`
/// matches `v1.4.0` and not `v1.4.0-beta.1`, which `v*-beta.*` matches.
pub fn release_tag_matches(pattern: &str, tag: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = tag.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            // The star's text is up to the part, where it must have no dash.
            Some(at) if !rest[..at].contains('-') => rest = &rest[at + part.len()..],
            _ => return false,
        }
    }
    rest.len() >= last.len()
        && rest.ends_with(last)
        && !rest[..rest.len() - last.len()].contains('-')
}

/// The name to save for a file of the release tagged `tag`: the file's name, with the
/// release's version in it as `*`, so that the files of the next releases match too.
/// `api-v1.2.0-linux.tar.gz` of `v1.2.0` is `api-*-linux.tar.gz`, and of a monorepo's
/// `api/v1.2.0` too.
pub fn release_file_pattern(tag: &str, name: &str) -> String {
    let tag = tag.rsplit('/').next().unwrap_or(tag);
    let version = tag.trim_start_matches('v');
    // A short version, such as `1`, could be part of anything else in the name.
    [tag, version]
        .into_iter()
        .find(|version| version.len() >= 3 && name.contains(version))
        .map_or_else(|| name.to_owned(), |version| name.replacen(version, "*", 1))
}

/// A guess at the binary in a release's archive, from the archive's name without its
/// extension, version and platform: `api` for `api-v1.2.0-x86_64-unknown-linux-gnu.tar.gz`.
pub fn guess_binary(file: &str) -> String {
    const PLATFORM: [&str; 16] = [
        "x86_64", "amd64", "aarch64", "arm64", "armv7", "i686", "linux", "gnu", "musl",
        "unknown", "apple", "darwin", "macos", "windows", "msvc", "pc",
    ];
    let stem = file.trim_end_matches(".tar.gz").trim_end_matches(".tgz");
    let kept: Vec<&str> = stem
        .split('-')
        .filter(|part| {
            let version = part.trim_start_matches('v');
            !part.is_empty()
                && *part != "*"
                && !version.starts_with(|c: char| c.is_ascii_digit())
                && !PLATFORM.contains(part)
        })
        .collect();
    if kept.is_empty() { stem.to_owned() } else { kept.join("-") }
}

/// Returns whether `name` is a branch name git accepts, following
/// `git check-ref-format`.
fn is_branch_name(name: &str) -> bool {
    const FORBIDDEN: [char; 9] = [' ', '~', '^', ':', '?', '*', '[', '\\', '\u{7f}'];
    !name.is_empty()
        && name.len() <= 255
        && name != "@"
        && !name.starts_with('-')
        && !name.contains("..")
        && !name.contains("@{")
        && !name.ends_with('.')
        && !name.chars().any(|c| c.is_control() || FORBIDDEN.contains(&c))
        && name.split('/').all(|component| {
            !component.is_empty() && !component.starts_with('.') && !component.ends_with(".lock")
        })
}

/// Returns whether `version` names a Rust toolchain: a channel such as `stable`, a
/// dated `nightly-2025-01-31`, or a release such as `1.85` or `1.85.0`.
fn is_rust_version(version: &str) -> bool {
    let is_number = |part: &str| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit());
    let is_date = |date: &str| {
        let parts: Vec<_> = date.split('-').collect();
        matches!(parts.as_slice(), [year, month, day]
            if year.len() == 4 && month.len() == 2 && day.len() == 2
                && parts.iter().all(|part| is_number(part)))
    };
    match version {
        "stable" | "beta" | "nightly" => true,
        _ => {
            if let Some(date) = version
                .strip_prefix("nightly-")
                .or_else(|| version.strip_prefix("beta-"))
            {
                return is_date(date);
            }
            let parts: Vec<_> = version.split('.').collect();
            (2..=3).contains(&parts.len()) && parts.iter().all(|part| is_number(part))
        }
    }
}

/// Returns whether `name` is a plain file name, without folders, that is not hidden.
fn is_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Returns whether `name` is a valid name for a cargo target, such as a binary.
fn is_target_name(name: &str) -> bool {
    name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The cargo command a build runs, from the Build card's fields as typed. The Rust
/// version shows as rustup's `+toolchain`, which picks the same toolchain as the
/// `RUSTUP_TOOLCHAIN` the build sets, and the features as they are saved. The Build
/// card repeats this in JavaScript to update it while the user types.
pub fn cargo_command(rust_version: &str, binary: &str, features: &str) -> String {
    let mut command = "cargo".to_owned();
    if !rust_version.trim().is_empty() {
        command += &format!(" +{}", rust_version.trim());
    }
    command += " build --release";
    if !binary.trim().is_empty() {
        command += &format!(" --bin {}", binary.trim());
    }
    let features: Vec<_> = features
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|feature| !feature.is_empty())
        .collect();
    if !features.is_empty() {
        command += &format!(" --features {}", features.join(","));
    }
    command
}

/// Returns the features as a comma separated list, `None` for no features, or no
/// answer if one is not a feature name. Features may be separated by commas or spaces,
/// and may name a dependency's feature, as in `serde/derive`.
fn normalize_features(features: &str) -> Option<Option<String>> {
    let features: Vec<_> = features
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|feature| !feature.is_empty())
        .collect();
    let valid = features.len() <= MAX_FEATURES
        && features.iter().all(|feature| {
            feature.len() <= 64
                && feature
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '.' | '/' | '?'))
        });
    valid.then(|| (!features.is_empty()).then(|| features.join(",")))
}

#[cfg(test)]
mod tests {
    use topcoat::context::CxTestBuilder;

    use super::*;
    use crate::db::TestDb;

    #[tokio::test]
    async fn an_app_gets_only_the_organizations_tokens_its_variables_use() {
        use crate::features::app_files::AppFiles;
        use crate::features::mcp::{McpToken, NewToken};
        use crate::features::runtime::variables_with_port;

        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let project = Project::add(&cx, 7, &Details { name: "Oxmate", description: "" })
            .await
            .unwrap()
            .unwrap();
        let mut bot = Service::add(&cx, &project, &Details { name: "Bot", description: "" })
            .await
            .unwrap()
            .unwrap();
        let for_apps = |name| NewToken { name, for_apps: true, ..NewToken::default() };
        let (token, secret) = McpToken::issue(&cx, Some(7), &for_apps("Receptionist")).await.unwrap().unwrap();
        McpToken::issue(&cx, Some(7), &for_apps("Other bot")).await.unwrap().unwrap();
        McpToken::issue(&cx, Some(8), &for_apps("Shop bot")).await.unwrap().unwrap();
        let plain = NewToken { name: "Claude", ..NewToken::default() };
        McpToken::issue(&cx, Some(7), &plain).await.unwrap().unwrap();

        // Only a token of the organization made for apps can be used.
        for unknown in ["${OXPLOY_MCP_SHOP_BOT}", "${OXPLOY_MCP_CLAUDE}", "${OXPLOY_MCP_GONE}"] {
            let refused = bot.set_environment(&cx, &format!("A=1\nTOKEN={unknown}")).await.unwrap().unwrap_err();
            assert_eq!(refused.line, 2, "{unknown}");
        }
        let text = "A=1\nTOKEN=${OXPLOY_MCP_RECEPTIONIST}\nMCP=${OXPLOY_MCP_URL}";
        bot.set_environment(&cx, text).await.unwrap().unwrap();

        let gets = |bot: &Service, oxploy: &FromOxploy| {
            variables_with_port(bot, &AppFiles::of(&bot.app_name), "4000", &[], oxploy)
        };
        let oxploy = FromOxploy::of(&test.db, &bot).await.unwrap();
        let variables = gets(&bot, &oxploy);
        let value = |name: &str| variables.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone());
        assert_eq!(value("TOKEN"), Some(secret));
        assert!(value("MCP").is_some_and(|url| url.starts_with("http://") && url.ends_with("/mcp")));
        assert_eq!(value("OXPLOY_MCP_URL"), value("MCP"));
        // The tokens it does not use stay out.
        assert!(variables.iter().all(|(key, _)| !key.starts_with("OXPLOY_MCP_") || key == "OXPLOY_MCP_URL"));

        // A token revoked since is empty, and the app keeps its other variables.
        token.revoke(&cx).await.unwrap();
        let oxploy = FromOxploy::of(&test.db, &bot).await.unwrap();
        let variables = gets(&bot, &oxploy);
        let value = |name: &str| variables.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone());
        assert_eq!(value("A").as_deref(), Some("1"));
        assert_eq!(value("TOKEN").as_deref(), Some(""));
    }

    #[tokio::test]
    async fn services_keep_the_order_the_user_puts_them_in() {
        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let add_project = async |name| {
            Project::add(&cx, 7, &Details { name, description: "" }).await.unwrap().unwrap()
        };
        let add = async |project: &Project, name| {
            Service::add(&cx, project, &Details { name, description: "" }).await.unwrap().unwrap().id
        };
        let shop = add_project("Shop").await;
        let [a, _b, c, d] = [add(&shop, "A").await, add(&shop, "B").await, add(&shop, "C").await, add(&shop, "D").await];
        let order = async || -> Vec<String> {
            let services = Service::in_project(&cx, shop.id).await.unwrap();
            services.into_iter().map(|service| service.name).collect()
        };
        assert_eq!(order().await, ["A", "B", "C", "D"]);

        // A service takes the place of the one there, which moves aside, either way.
        assert!(Service::place(&cx, shop.id, a, 2).await.unwrap());
        assert_eq!(order().await, ["B", "C", "A", "D"]);
        assert!(Service::place(&cx, shop.id, d, 0).await.unwrap());
        assert_eq!(order().await, ["D", "B", "C", "A"]);

        // A service made since comes last, and a place past the end is the last one.
        add(&shop, "E").await;
        assert_eq!(order().await, ["D", "B", "C", "A", "E"]);
        assert!(Service::place(&cx, shop.id, c, 99).await.unwrap());
        assert_eq!(order().await, ["D", "B", "A", "E", "C"]);

        // Another project's service does not move.
        let blog = add_project("Blog").await;
        let site = add(&blog, "Site").await;
        assert!(!Service::place(&cx, shop.id, site, 0).await.unwrap());
        assert_eq!(order().await, ["D", "B", "A", "E", "C"]);
    }

    #[tokio::test]
    async fn an_app_gets_the_address_of_its_default_domain() {
        use std::net::Ipv4Addr;

        use crate::features::app_files::AppFiles;
        use crate::features::domain::NewDomain;
        use crate::features::runtime::variables_with_port;

        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let project = Project::add(&cx, 7, &Details { name: "Shop", description: "" })
            .await
            .unwrap()
            .unwrap();
        let mut web = Service::add(&cx, &project, &Details { name: "Web", description: "" })
            .await
            .unwrap()
            .unwrap();
        web.set_environment(&cx, "PUBLIC_URL=${OXPLOY_PUBLIC_URL}").await.unwrap().unwrap();
        let gets = async |web: &Service| {
            let oxploy = FromOxploy::of(&test.db, web).await.unwrap();
            let variables = variables_with_port(web, &AppFiles::of(&web.app_name), "4000", &[], &oxploy);
            let value = |name: &str| variables.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone());
            (value("OXPLOY_PUBLIC_URL"), value("PUBLIC_URL"))
        };

        // Without a domain, the app does not get it, and a line that uses it gets it
        // empty.
        assert_eq!(gets(&web).await, (None, Some(String::new())));

        let generated = Domain::add_generated(&test.db, &web, Ipv4Addr::new(203, 0, 113, 7))
            .await
            .unwrap()
            .unwrap();
        let generated_url = format!("https://{}.203-0-113-7.sslip.io", web.app_name);
        assert_eq!(gets(&web).await, (Some(generated_url.clone()), Some(generated_url.clone())));

        // The user's own domain comes before the generated one, as for the Open button.
        let own = NewDomain {
            host: "shop.example.com",
            path: "/app",
            strip_path: false,
            https: true,
            redirect_www: false,
        };
        Domain::add(&cx, &web, &own).await.unwrap().unwrap();
        let own_url = "https://shop.example.com/app".to_owned();
        assert_eq!(gets(&web).await, (Some(own_url.clone()), Some(own_url)));

        // Unless the user chose another default.
        web.set_default_domain(&cx, generated.id).await.unwrap();
        assert_eq!(gets(&web).await, (Some(generated_url.clone()), Some(generated_url)));
    }

    #[tokio::test]
    async fn an_app_uses_where_the_other_apps_of_its_project_answer() {
        use crate::features::app_files::AppFiles;
        use crate::features::mcp::{McpToken, NewToken};
        use crate::features::runtime::variables_with_port;

        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        async fn add_project(cx: &Cx, name: &str) -> Project {
            Project::add(cx, 7, &Details { name, description: "" }).await.unwrap().unwrap()
        }
        async fn add(cx: &Cx, project: &Project, name: &str) -> Service {
            Service::add(cx, project, &Details { name, description: "" }).await.unwrap().unwrap()
        }
        let shop = add_project(&cx, "Shop").await;
        let blog = add_project(&cx, "Blog").await;
        let mut web = add(&cx, &shop, "Web").await;
        let api = add(&cx, &shop, "API").await;
        let site = add(&cx, &blog, "Site").await;
        let external = Details { name: "Docs", description: "" };
        Service::add_external(&cx, &shop, &external, "https://docs.example.com/mcp", None)
            .await
            .unwrap()
            .unwrap();

        // An app has its port from the start, and an external MCP server none.
        let (web_port, api_port) = (web.port.unwrap(), api.port.unwrap());
        assert_ne!(web_port, api_port);
        assert!(site.port.is_some());
        assert_eq!(Service::filter_by_id(api.id).first().exec(&mut test.db.clone()).await.unwrap().unwrap().port, Some(api_port));

        // Only the project's other apps: not itself, another project's or an external server.
        let oxploy = FromOxploy::of(&test.db, &web).await.unwrap();
        let names: Vec<&str> = oxploy.apps.iter().map(|app| app.name.as_str()).collect();
        assert_eq!(names, ["API"]);
        assert_eq!(
            oxploy.apps[0].variables,
            [
                ("OXPLOY_SHOP_API_URL".to_owned(), format!("http://127.0.0.1:{api_port}")),
                ("OXPLOY_SHOP_API_HOST".to_owned(), "127.0.0.1".to_owned()),
                ("OXPLOY_SHOP_API_PORT".to_owned(), api_port.to_string()),
            ]
        );

        let refused = web.set_environment(&cx, "A=1\nSITE=${OXPLOY_BLOG_SITE_URL}").await.unwrap().unwrap_err();
        assert_eq!(refused.line, 2);
        assert!(refused.problem.contains("no other app of this project"), "{}", refused.problem);
        web.set_environment(&cx, "API_URL=${OXPLOY_SHOP_API_URL}\nAPI_PORT=${OXPLOY_SHOP_API_PORT}")
            .await
            .unwrap()
            .unwrap();
        let web = Service::filter_by_id(web.id).first().exec(&mut test.db.clone()).await.unwrap().unwrap();
        let variables = variables_with_port(&web, &AppFiles::of(&web.app_name), "4000", &[], &oxploy);
        let value = |name: &str| variables.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone());
        assert_eq!(value("API_URL"), Some(format!("http://127.0.0.1:{api_port}")));
        assert_eq!(value("API_PORT"), Some(api_port.to_string()));
        // The app gets them only through its own lines.
        assert!(variables.iter().all(|(key, _)| !key.starts_with("OXPLOY_SHOP_")));

        // When a token's variable takes the same name, the token wins.
        let mcp = add_project(&cx, "MCP").await;
        let mut caller = add(&cx, &mcp, "Caller").await;
        add(&cx, &mcp, "Bot").await;
        let for_apps = NewToken { name: "Bot URL", for_apps: true, ..NewToken::default() };
        let (_, secret) = McpToken::issue(&cx, Some(7), &for_apps).await.unwrap().unwrap();
        let oxploy = FromOxploy::of(&test.db, &caller).await.unwrap();
        assert!(oxploy.apps.iter().all(|app| app.blocked == Some(crate::features::runtime::Blocked::Clashes)));
        assert!(!oxploy.usable().contains(&"OXPLOY_MCP_BOT_HOST"));
        caller.set_environment(&cx, "BOT=${OXPLOY_MCP_BOT_URL}").await.unwrap().unwrap();
        let caller = Service::filter_by_id(caller.id).first().exec(&mut test.db.clone()).await.unwrap().unwrap();
        let variables = variables_with_port(&caller, &AppFiles::of(&caller.app_name), "4000", &[], &oxploy);
        assert_eq!(variables.iter().find(|(key, _)| key == "BOT").map(|(_, value)| value.clone()), Some(secret));
    }

    #[tokio::test]
    async fn a_container_reaches_the_projects_other_containers_by_name() {
        use crate::features::runtime::Blocked;

        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let shop = Project::add(&cx, 7, &Details { name: "Shop", description: "" })
            .await
            .unwrap()
            .unwrap();
        let add = async |name| {
            Service::add(&cx, &shop, &Details { name, description: "" })
                .await
                .unwrap()
                .unwrap()
        };
        let mut web = add("Web").await;
        let mut api = add("API").await;
        let worker = add("Worker").await;
        let dockerfile = |dockerfile, port| DockerfileBuild { dockerfile, port };

        // Only a path inside the repository, and a port.
        for (path, port) in [("../Dockerfile", ""), ("/etc/Dockerfile", ""), ("", "0"), ("", "70000"), ("", "http")] {
            assert!(!api.set_dockerfile(&cx, &dockerfile(path, port)).await.unwrap(), "{path} {port}");
        }
        assert!(!api.runs_in_docker());
        assert!(api.set_dockerfile(&cx, &dockerfile(" ./deploy/Dockerfile ", "8080")).await.unwrap());
        assert!(web.set_dockerfile(&cx, &dockerfile("", "")).await.unwrap());
        let reload = async |service: &Service| {
            Service::filter_by_id(service.id).first().exec(&mut test.db.clone()).await.unwrap().unwrap()
        };
        let (web, api) = (reload(&web).await, reload(&api).await);
        assert!(api.runs_in_docker() && web.runs_in_docker() && !worker.runs_in_docker());
        assert_eq!(api.dockerfile(), "deploy/Dockerfile");
        assert_eq!(web.dockerfile(), "Dockerfile");
        // In its container, an app listens on its own port, or else on the one it is
        // published at.
        assert_eq!(api.app_port(), Some(8080));
        assert_eq!(web.app_port(), web.port);

        let from_web = FromOxploy::of(&test.db, &web).await.unwrap();
        let reached = |oxploy: &FromOxploy, name: &str| {
            oxploy.apps.iter().find(|app| app.name == name).cloned().unwrap()
        };
        let api_from_web = reached(&from_web, "API");
        assert_eq!(api_from_web.blocked, None);
        assert_eq!(api_from_web.variables[0], ("OXPLOY_SHOP_API_URL".to_owned(), "http://shop-api:8080".to_owned()));
        assert_eq!(api_from_web.variables[1].1, "shop-api");
        assert_eq!(reached(&from_web, "Worker").blocked, Some(Blocked::NativeFromContainer));
        let mut web = web;
        let refused = web.set_environment(&cx, "W=${OXPLOY_SHOP_WORKER_URL}").await.unwrap();
        assert!(refused.is_err());

        // A native app reaches a container where it is published.
        let from_worker = FromOxploy::of(&test.db, &worker).await.unwrap();
        let api_from_worker = reached(&from_worker, "API");
        assert_eq!(api_from_worker.blocked, None);
        assert_eq!(api_from_worker.variables[0].1, format!("http://127.0.0.1:{}", api.port.unwrap()));
    }

    #[tokio::test]
    async fn an_external_mcp_server_is_called_at_its_url_with_its_token() {
        let test = TestDb::new().await;
        let cx = CxTestBuilder::new().app_context(test.db.clone()).build();
        let project = Project::add(&cx, 7, &Details { name: "Inumero", description: "" })
            .await
            .unwrap()
            .unwrap();
        let details = Details { name: "API", description: "" };

        let made = Service::add_external(&cx, &project, &details, " https://api.inumero.test/mcp ", None)
            .await
            .unwrap()
            .unwrap();
        assert!(made.is_external() && made.serves_mcp());
        assert_eq!(made.app_name, "inumero-api");
        assert_eq!(made.mcp_url.as_deref(), Some("https://api.inumero.test/mcp"));
        let made_token = made.mcp_token.clone().unwrap();
        assert_eq!(made_token.len(), 64);
        // No Deployer is needed: an external server is called whether or not anything
        // runs here.
        let endpoint = app_mcp::endpoint(&cx, &made).unwrap();
        assert_eq!(endpoint.url, "https://api.inumero.test/mcp");
        assert_eq!(endpoint.token, made_token);
        assert!(endpoint.external);

        let mut pasted = Service::add_external(&cx, &project, &details, "https://mcp.example.com", Some(" sk-live-1 "))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pasted.app_name, "inumero-api-2");
        assert_eq!(pasted.mcp_token.as_deref(), Some("sk-live-1"));

        // A bad URL, token or name makes nothing.
        for (url, token, problem) in [
            ("http://api.inumero.test/mcp", None, ExternalProblem::Url),
            ("https://api.inumero.test/mcp", Some("two words"), ExternalProblem::Token),
        ] {
            let refused = Service::add_external(&cx, &project, &details, url, token).await.unwrap();
            assert_eq!(refused.unwrap_err(), problem);
        }
        let nameless = Details { name: " ", description: "" };
        let refused = Service::add_external(&cx, &project, &nameless, "https://a.test", None).await.unwrap();
        assert_eq!(refused.unwrap_err(), ExternalProblem::Details);
        assert_eq!(Service::count_in(&cx, project.id).await.unwrap(), 2);

        // Changing the URL keeps the token unless one is given.
        pasted.set_external_mcp(&cx, "https://mcp.example.com/v2", None).await.unwrap().unwrap();
        assert_eq!(pasted.mcp_url.as_deref(), Some("https://mcp.example.com/v2"));
        assert_eq!(pasted.mcp_token.as_deref(), Some("sk-live-1"));
        pasted.set_external_mcp(&cx, "https://mcp.example.com/v2", Some("sk-live-2")).await.unwrap().unwrap();
        assert_eq!(pasted.mcp_token.as_deref(), Some("sk-live-2"));
        assert_eq!(
            pasted.set_external_mcp(&cx, "https://10.0.0.1:x/mcp", None).await.unwrap(),
            Err(ExternalProblem::Url)
        );
        pasted.renew_mcp_token(&cx).await.unwrap();
        assert_ne!(pasted.mcp_token.as_deref(), Some("sk-live-2"));

        // Its tools reach the organization once turned on, as an app's do.
        McpTool::set(&cx, made.id, "list_clients", true).await.unwrap();
        let serving = app_mcp::serving(&cx, 7).await.unwrap();
        let names: Vec<_> = serving.iter().map(|app| (app.service.app_name.as_str(), app.enabled.clone())).collect();
        assert_eq!(names, [("inumero-api", vec!["list_clients".to_owned()])]);

        // An app is none of this.
        let app = Service::add(&cx, &project, &Details { name: "Site", description: "" })
            .await
            .unwrap()
            .unwrap();
        assert!(!app.is_external() && !app.serves_mcp());
    }

    #[test]
    fn build_paths_stay_inside_the_repository() {
        assert_eq!(normalize_build_path(" / "), Some(None));
        assert_eq!(normalize_build_path("/crates/api/"), Some(Some("crates/api".to_owned())));
        assert_eq!(normalize_build_path("../secrets"), None);
        assert_eq!(normalize_build_path("crates//api"), None);
        assert_eq!(normalize_build_path("crates\\api"), None);
    }

    #[test]
    fn branch_names_follow_git() {
        assert!(is_branch_name("main"));
        assert!(is_branch_name("feature/login-2"));
        assert!(!is_branch_name("-x"));
        assert!(!is_branch_name("a..b"));
        assert!(!is_branch_name("with space"));
        assert!(!is_branch_name("topic.lock"));
        assert!(!is_branch_name("a/.hidden"));
    }

    #[test]
    fn rust_versions_are_channels_or_releases() {
        for version in ["stable", "nightly", "1.85", "1.85.0", "nightly-2025-01-31"] {
            assert!(is_rust_version(version), "{version}");
        }
        for version in ["1", "1.x", "latest", "nightly-2025-1-31", "1.85.0.1"] {
            assert!(!is_rust_version(version), "{version}");
        }
    }

    #[test]
    fn features_are_joined_with_commas() {
        assert_eq!(normalize_features(""), Some(None));
        assert_eq!(
            normalize_features("postgres, tls serde/derive"),
            Some(Some("postgres,tls,serde/derive".to_owned()))
        );
        assert_eq!(normalize_features("bad;feature"), None);
    }

    #[test]
    fn cargo_commands_show_the_typed_fields() {
        assert_eq!(cargo_command("", " ", ""), "cargo build --release");
        assert_eq!(
            cargo_command(" 1.85 ", "api", "postgres, tls  serde/derive,"),
            "cargo +1.85 build --release --bin api --features postgres,tls,serde/derive"
        );
    }

    #[test]
    fn script_binaries_are_plain_file_names() {
        assert!(is_file_name("api"));
        assert!(is_file_name("shop-api.bin"));
        assert!(!is_file_name("../api"));
        assert!(!is_file_name("bin/api"));
        assert!(!is_file_name(".hidden"));
        assert!(!is_file_name(""));
    }

    #[test]
    fn app_names_are_slugs() {
        assert_eq!(slug("My API!"), "my-api");
        assert_eq!(slug("  Ação  "), "a-o");
    }

    #[test]
    fn release_files_match_with_stars() {
        assert!(release_file_matches("api-x86_64-linux.tar.gz", "api-x86_64-linux.tar.gz"));
        assert!(!release_file_matches("api-x86_64-linux.tar.gz", "api-x86_64-linux.tar.gz.sha256"));
        assert!(release_file_matches("api-*-linux.tar.gz", "api-v1.2.0-x86_64-linux.tar.gz"));
        assert!(release_file_matches("api-*", "api-"));
        assert!(release_file_matches("*.tar.gz", "api.tar.gz"));
        assert!(release_file_matches("api-*-*.tar.gz", "api-1.2-linux.tar.gz"));
        assert!(!release_file_matches("api-*-linux.tar.gz", "api-linux.tar.gz"));
        assert!(!release_file_matches("api-*.tar.gz", "web-1.0.tar.gz"));
        assert!(!release_file_matches("a*a", "a"));
    }

    #[test]
    fn release_tags_match_with_stars_up_to_a_dash() {
        assert!(release_tag_matches("v*", "v1.4.0"));
        assert!(!release_tag_matches("v*", "v1.4.0-beta.1"));
        assert!(release_tag_matches("v*-beta.*", "v1.4.0-beta.1"));
        assert!(!release_tag_matches("v*-beta.*", "v1.4.0"));
        assert!(release_tag_matches("api/v*", "api/v1.4.0"));
        assert!(!release_tag_matches("api/v*", "web/v1.4.0"));
        assert!(!release_tag_matches("api/v*", "api/v1.4.0-rc.1"));
        assert!(release_tag_matches("api/v*-*", "api/v1.4.0-rc.1"));
        assert!(release_tag_matches("nightly-*-*-*", "nightly-2025-01-31"));
        assert!(!release_tag_matches("nightly-*", "nightly-2025-01-31"));
        assert!(release_tag_matches("v1.4.0", "v1.4.0"));
        assert!(!release_tag_matches("v1.4.0", "v1.4.0-beta.1"));
        assert!(!release_tag_matches("a*a", "a"));
    }

    #[test]
    fn release_tags_are_git_tags() {
        assert!(is_release_tag("api/v*-beta.*"));
        assert!(is_release_tag("v1.4.0"));
        assert!(!is_release_tag("*"));
        assert!(!is_release_tag(""));
        assert!(!is_release_tag("v 1"));
        assert!(!is_release_tag("v1..2"));
        assert!(!is_release_tag("/v1"));
        assert!(!is_release_tag("v1^"));
    }

    #[test]
    fn release_files_and_binaries_stay_plain() {
        assert!(is_release_file("api-*-x86_64-linux.tar.gz"));
        assert!(!is_release_file("*"));
        assert!(!is_release_file("dist/api"));
        assert!(!is_release_file(""));
        assert!(is_path_inside("bin/api"));
        assert!(!is_path_inside("../api"));
        assert!(!is_path_inside("/usr/bin/api"));
        assert!(!is_path_inside("bin//api"));
    }

    #[test]
    fn versions_in_release_files_become_stars() {
        assert_eq!(release_file_pattern("v1.2.0", "api-v1.2.0-linux.tar.gz"), "api-*-linux.tar.gz");
        assert_eq!(release_file_pattern("v1.2.0", "api-1.2.0-linux.tar.gz"), "api-*-linux.tar.gz");
        assert_eq!(
            release_file_pattern("v0.1.0", "oxploy-website-x86_64-linux.tar.gz"),
            "oxploy-website-x86_64-linux.tar.gz"
        );
        assert_eq!(release_file_pattern("v1", "api-v1-x86_64.tar.gz"), "api-v1-x86_64.tar.gz");
        assert_eq!(release_file_pattern("api/v1.2.0", "api-v1.2.0-linux.tar.gz"), "api-*-linux.tar.gz");
        assert_eq!(
            release_file_pattern("api/v1.4.0-beta.1", "api-1.4.0-beta.1-linux.tar.gz"),
            "api-*-linux.tar.gz"
        );
    }

    #[test]
    fn binaries_are_guessed_from_archive_names() {
        assert_eq!(guess_binary("oxploy-website-x86_64-linux.tar.gz"), "oxploy-website");
        assert_eq!(guess_binary("api-v1.2.0-x86_64-unknown-linux-gnu.tar.gz"), "api");
        assert_eq!(guess_binary("api-*-linux.tar.gz"), "api");
        assert_eq!(guess_binary("x86_64-linux.tgz"), "x86_64-linux");
    }
}
