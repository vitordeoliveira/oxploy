//! `oxploy.toml`, a file in an app's repository that says what the app needs. Its
//! `[env]` table lists the environment variables the app reads:
//!
//! ```toml
//! [env]
//! RUST_LOG = "info"
//! DATABASE_URL = "sqlite:${OXPLOY_STORAGE_DIR}/data.db"
//! BOT_TOKEN = { description = "The bot's token, from @BotFather" }
//! SENTRY_DSN = { description = "Where errors are sent", required = false }
//! ```
//!
//! A text, or a table's `default`, is the value the Environment tab fills in. A
//! variable is required unless it says `required = false`: a deployment stops before
//! the build when the app would get it empty.
//!
//! The file only lists: the app gets the variables saved in the Environment tab, which
//! the file fills in but never adds to. It sits in the service's build path, next to
//! the `Cargo.toml` it builds: the repository's root, or the app's folder in a
//! monorepo. Tables other than `[env]` are skipped, left for later.

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use toml::Value;
use topcoat::{Result, context::Cx};

use super::docker::HOST_VARIABLE;
use super::environment::{self, PORT_VARIABLE, SetElsewhere};
use super::github::GithubApp;
use super::service::Service;

/// The file's name.
pub const FILE_NAME: &str = "oxploy.toml";

/// The most bytes the file may take.
const MAX_LEN: usize = 64 * 1024;

/// How long the Environment tab waits for GitHub to send the file.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// What the names of the variables oxploy sets start with.
const OXPLOY_PREFIX: &str = "OXPLOY_";

/// What an app's `oxploy.toml` says.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct OxployToml {
    /// The variables of its `[env]` table, in the order it lists them.
    pub variables: Vec<Declared>,
}

/// A variable `oxploy.toml` lists.
#[derive(Debug, PartialEq, Eq)]
pub struct Declared {
    pub key: String,
    /// What it is for, to show next to it.
    pub description: Option<String>,
    /// The value the Environment tab fills in.
    pub default: Option<String>,
    /// Whether the app needs a value: a deployment stops when it would get none.
    pub required: bool,
}

/// Whether the app gets a variable `oxploy.toml` lists.
#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    /// It gets a value.
    Set,
    /// oxploy sets it, as a database of the Storage tab does, and this says what sets
    /// it, to end "Set by …".
    SetBy(String),
    /// It gets it empty, or not at all.
    Unset,
}

/// The service's `oxploy.toml`, as it stands on its branch, or why it could not be read.
pub enum Found {
    /// The service has no repository yet, or the repository no `oxploy.toml` in the
    /// build path.
    Nothing,
    Read(OxployToml),
    /// Why it could not be read.
    Unreadable(String),
}

/// Reads the `oxploy.toml` of the service's branch on GitHub, waiting a few seconds at
/// most, so a page that shows it does not hang on GitHub.
pub async fn of_branch(cx: &Cx, service: &Service, organization_id: u64) -> Result<Found> {
    let (Some(app_id), Some(repository), Some(branch)) =
        (service.github_app_id, &service.repository, &service.branch)
    else {
        return Ok(Found::Nothing);
    };
    let Some(app) = GithubApp::find_in(cx, organization_id, app_id).await? else {
        return Ok(Found::Nothing);
    };
    let read = tokio::time::timeout(READ_TIMEOUT, app.file(repository, branch, &path_in(service))).await;
    Ok(match read {
        Err(_) => Found::Unreadable("GitHub took too long to send it".to_owned()),
        Ok(Err(error)) => Found::Unreadable(error.to_string()),
        Ok(Ok(None)) => Found::Nothing,
        Ok(Ok(Some(text))) => match parse(&text) {
            Ok(read) => Found::Read(read),
            Err(problem) => Found::Unreadable(problem),
        },
    })
}

/// Where the service's `oxploy.toml` is in its repository: in its build path.
pub fn path_in(service: &Service) -> String {
    match &service.build_path {
        Some(path) => format!("{path}/{FILE_NAME}"),
        None => FILE_NAME.to_owned(),
    }
}

/// Reads the `oxploy.toml` in `dir`, the build path of the code a deployment fetched.
/// `None` if there is none. A link is not followed, since it could lead out of the
/// code.
pub fn read_in(dir: &Path) -> Result<Option<String>, String> {
    let path = dir.join(FILE_NAME);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
        Ok(metadata) if !metadata.is_file() => return Err("it is not a plain file".to_owned()),
        Ok(metadata) if metadata.len() > MAX_LEN as u64 => return Err(too_long()),
        Ok(_) => {}
    }
    fs::read_to_string(&path).map(Some).map_err(|error| error.to_string())
}

/// Reads the text of an `oxploy.toml`, or says what is wrong with it, and on which
/// line when it can.
pub fn parse(text: &str) -> Result<OxployToml, String> {
    if text.len() > MAX_LEN {
        return Err(too_long());
    }
    let table: toml::Table = toml::from_str(text).map_err(|error| {
        // The message can take several lines, about what was expected.
        let message = error.message().trim().replace('\n', "; ");
        match error.span() {
            Some(span) => {
                let before = &text.as_bytes()[..span.start.min(text.len())];
                let line = before.iter().filter(|byte| **byte == b'\n').count() + 1;
                format!("Line {line}: {message}")
            }
            None => message,
        }
    })?;
    let env = match table.get("env") {
        None => return Ok(OxployToml::default()),
        Some(Value::Table(env)) => env,
        Some(_) => return Err("env must be a table, written as [env]".to_owned()),
    };
    let mut variables = Vec::with_capacity(env.len());
    for (key, value) in env {
        if !environment::is_key(key) {
            return Err(format!(
                "env: {key:?} is not a variable name: use letters, digits and _, not starting with a digit"
            ));
        }
        if key == PORT_VARIABLE || key.starts_with(OXPLOY_PREFIX) {
            return Err(format!("env.{key} is set by oxploy itself, so oxploy.toml does not list it"));
        }
        let mut declared = Declared {
            key: key.clone(),
            description: None,
            default: None,
            required: true,
        };
        match value {
            Value::Table(fields) => {
                for (field, value) in fields {
                    match (field.as_str(), value) {
                        ("description", Value::String(text)) => {
                            declared.description = Some(text.trim().to_owned()).filter(|text| !text.is_empty());
                        }
                        ("description", _) => return Err(format!("env.{key}.description must be a text")),
                        ("default", value) => declared.default = Some(default(&format!("env.{key}.default"), value)?),
                        ("required", Value::Boolean(required)) => declared.required = *required,
                        ("required", _) => return Err(format!("env.{key}.required must be true or false")),
                        _ => {
                            return Err(format!(
                                "env.{key}.{field} is not something oxploy.toml says about a variable: use description, default and required"
                            ));
                        }
                    }
                }
            }
            value => declared.default = Some(default(&format!("env.{key}"), value)?),
        }
        variables.push(declared);
    }
    Ok(OxployToml { variables })
}

impl OxployToml {
    /// The variables the text of the Environment tab, `text`, does not write yet, as a
    /// line or a line commented out, leaving out the ones oxploy sets, in `elsewhere`.
    pub fn not_written(&self, text: &str, elsewhere: &[SetElsewhere<'_>]) -> Vec<&Declared> {
        let written = written_keys(text);
        self.variables
            .iter()
            .filter(|declared| {
                !written.contains(declared.key.as_str()) && !elsewhere.iter().any(|set| set.name == declared.key)
            })
            .collect()
    }

    /// The text of the Environment tab, `text`, with the lines of the variables it does
    /// not write yet added at the end. See [`not_written`](Self::not_written).
    pub fn fill(&self, text: &str, elsewhere: &[SetElsewhere<'_>]) -> String {
        let added = lines(&self.not_written(text, elsewhere));
        match (text.trim_end(), added.is_empty()) {
            (text, true) => text.to_owned(),
            ("", false) => added,
            (text, false) => format!("{text}\n\n{added}"),
        }
    }

    /// The required variables the app would get empty, or not at all, given `gets`, the
    /// variables it gets.
    pub fn unset(&self, gets: &[(String, String)]) -> Vec<&str> {
        self.variables
            .iter()
            .filter(|declared| declared.required && !is_set(&declared.key, gets))
            .map(|declared| declared.key.as_str())
            .collect()
    }
}

impl Declared {
    /// Whether the app gets the variable, given `gets`, the variables it gets, and
    /// `elsewhere`, the ones oxploy sets.
    pub fn status(&self, gets: &[(String, String)], elsewhere: &[SetElsewhere<'_>]) -> Status {
        if let Some(set) = elsewhere.iter().find(|set| set.name == self.key) {
            return Status::SetBy(set.by.clone());
        }
        match is_set(&self.key, gets) {
            true => Status::Set,
            false => Status::Unset,
        }
    }
}

/// The lines that set `variables` in the Environment tab, as it writes them: each set
/// to its default, or left empty to fill in, below its description as a comment. A
/// variable with a description stands apart, between blank lines. An optional variable
/// with no default stays commented out, so the app does not get it empty.
pub fn lines(variables: &[&Declared]) -> String {
    let mut text = String::new();
    for (index, declared) in variables.iter().enumerate() {
        let apart = |declared: &Declared| declared.description.is_some();
        if index > 0 && (apart(declared) || apart(variables[index - 1])) {
            text.push('\n');
        }
        if let Some(description) = &declared.description {
            for line in description.lines() {
                text.push_str(format!("# {line}").trim_end());
                text.push('\n');
            }
        }
        if !declared.required && declared.default.is_none() {
            text.push_str("# ");
        }
        text.push_str(&declared.key);
        text.push('=');
        text.push_str(&quoted(declared.default.as_deref().unwrap_or("")));
        text.push('\n');
    }
    text
}

/// Says that the app would get the required variables `unset` empty, to stop a
/// deployment.
pub fn unset_problem(unset: &[&str]) -> String {
    match unset {
        [key] => format!("{FILE_NAME} says the app needs {key}, which has no value; set it in the Environment tab"),
        [keys @ .., last] => format!(
            "{FILE_NAME} says the app needs {} and {last}, which have no value; set them in the Environment tab",
            keys.join(", ")
        ),
        [] => String::new(),
    }
}

/// The variables the service's app gets, given `variables`, the ones of its
/// Environment tab and its Storage tab: a container also gets `HOST`, unless a line
/// sets it.
pub fn app_gets(service: &Service, variables: &[(String, String)]) -> Vec<(String, String)> {
    let mut gets = variables.to_vec();
    if service.runs_in_docker() && !gets.iter().any(|(name, _)| name == HOST_VARIABLE) {
        gets.push((HOST_VARIABLE.to_owned(), "0.0.0.0".to_owned()));
    }
    gets
}

/// Whether `key` is among `gets` with a value.
fn is_set(key: &str, gets: &[(String, String)]) -> bool {
    gets.iter().any(|(name, value)| name == key && !value.is_empty())
}

/// The names a variables text writes, on a line or a line commented out.
fn written_keys(text: &str) -> HashSet<&str> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim().trim_start_matches('#').trim_start();
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (key, _) = line.split_once('=')?;
            let key = key.trim();
            environment::is_key(key).then_some(key)
        })
        .collect()
}

/// Reads a default, named `name` in what it says when it cannot: a text, or a number or
/// a boolean, as text. It must fit on one line, as a variable's line does.
fn default(name: &str, value: &Value) -> Result<String, String> {
    let text = match value {
        Value::String(text) => text.clone(),
        Value::Integer(number) => number.to_string(),
        Value::Float(number) => number.to_string(),
        Value::Boolean(boolean) => boolean.to_string(),
        _ => return Err(format!("{name} must be a text, a number or true or false")),
    };
    if text.contains(['\n', '\r']) {
        return Err(format!("{name} must fit on one line"));
    }
    Ok(text)
}

/// Writes `value` so that a variable's line reads it back as it is: in quotes when it
/// has spaces around it, which a line drops, or quotes around it, which a line removes.
fn quoted(value: &str) -> String {
    let quoted_in = |quote: char| value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote);
    if quoted_in('"') {
        // Single quotes also keep `${NAME}` as it is, which is rare in a quoted value.
        format!("'{value}'")
    } else if quoted_in('\'') || value != value.trim() {
        format!("\"{value}\"")
    } else {
        value.to_owned()
    }
}

/// Says that the file is too long.
fn too_long() -> String {
    format!("It takes more than {} KiB", MAX_LEN / 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
# What the app reads.
[env]
RUST_LOG = "info"
DATABASE_URL = "sqlite:${OXPLOY_STORAGE_DIR}/data.db"
BOT_TOKEN = { description = "The bot's token, from @BotFather" }
SENTRY_DSN = { description = "Where errors are sent", required = false }
WORKERS = { default = 4, required = false }

[build]
features = "server"
"#;

    fn keys(variables: &[&Declared]) -> Vec<String> {
        variables.iter().map(|declared| declared.key.clone()).collect()
    }

    #[test]
    fn reads_the_variables_in_the_order_they_are_listed() {
        let read = parse(EXAMPLE).unwrap();
        assert_eq!(
            read.variables,
            [
                Declared {
                    key: "RUST_LOG".to_owned(),
                    description: None,
                    default: Some("info".to_owned()),
                    required: true,
                },
                Declared {
                    key: "DATABASE_URL".to_owned(),
                    description: None,
                    default: Some("sqlite:${OXPLOY_STORAGE_DIR}/data.db".to_owned()),
                    required: true,
                },
                Declared {
                    key: "BOT_TOKEN".to_owned(),
                    description: Some("The bot's token, from @BotFather".to_owned()),
                    default: None,
                    required: true,
                },
                Declared {
                    key: "SENTRY_DSN".to_owned(),
                    description: Some("Where errors are sent".to_owned()),
                    default: None,
                    required: false,
                },
                Declared {
                    key: "WORKERS".to_owned(),
                    description: None,
                    default: Some("4".to_owned()),
                    required: false,
                },
            ]
        );
        assert_eq!(parse("").unwrap(), OxployToml::default());
        assert_eq!(parse("[build]\nbin = \"api\"").unwrap(), OxployToml::default());
    }

    #[test]
    fn says_what_is_wrong_and_where() {
        let problem = |text| parse(text).unwrap_err();
        assert!(problem("[env]\nA = \"1\"\nB = ").starts_with("Line 3: "), "{}", problem("[env]\nA = \"1\"\nB = "));
        assert_eq!(problem("env = 1"), "env must be a table, written as [env]");
        assert!(problem("[env]\n\"1A\" = \"x\"").contains("\"1A\" is not a variable name"));
        assert_eq!(problem("[env]\nPORT = \"1\""), "env.PORT is set by oxploy itself, so oxploy.toml does not list it");
        assert!(problem("[env]\nOXPLOY_STORAGE_DIR = \"x\"").contains("set by oxploy itself"));
        assert_eq!(problem("[env]\nA = { optional = true }").split(':').next(), Some("env.A.optional is not something oxploy.toml says about a variable"));
        assert_eq!(problem("[env]\nA = { required = \"no\" }"), "env.A.required must be true or false");
        assert_eq!(problem("[env]\nA = [1]"), "env.A must be a text, a number or true or false");
        assert_eq!(problem("[env]\nA = \"\"\"\none\ntwo\"\"\""), "env.A must fit on one line");
    }

    #[test]
    fn writes_the_lines_to_fill_in() {
        let read = parse(EXAMPLE).unwrap();
        let all: Vec<&Declared> = read.variables.iter().collect();
        assert_eq!(
            lines(&all),
            "RUST_LOG=info\n\
             DATABASE_URL=sqlite:${OXPLOY_STORAGE_DIR}/data.db\n\
             \n\
             # The bot's token, from @BotFather\n\
             BOT_TOKEN=\n\
             \n\
             # Where errors are sent\n\
             # SENTRY_DSN=\n\
             \n\
             WORKERS=4\n"
        );
        // The lines read back as the defaults.
        let written = environment::parse(&lines(&all), &[]).unwrap();
        assert_eq!(written.len(), 4);
    }

    #[test]
    fn keeps_defaults_as_they_are() {
        for value in [" padded ", "\"quoted\"", "'single'", "plain", ""] {
            let declared = Declared {
                key: "A".to_owned(),
                description: None,
                default: Some(value.to_owned()),
                required: true,
            };
            let text = lines(&[&declared]);
            let written = environment::parse(&text, &[]).unwrap();
            assert_eq!(written[0].value, value, "{text}");
        }
    }

    #[test]
    fn adds_only_what_the_variables_do_not_write() {
        let read = parse(EXAMPLE).unwrap();
        let saved = "RUST_LOG=debug\n# SENTRY_DSN=\nexport WORKERS = 2";
        assert_eq!(keys(&read.not_written(saved, &[])), ["DATABASE_URL", "BOT_TOKEN"]);
        let database = [SetElsewhere {
            name: "DATABASE_URL",
            by: "the database data.db in the Storage tab".to_owned(),
        }];
        assert_eq!(keys(&read.not_written(saved, &database)), ["BOT_TOKEN"]);
        assert!(keys(&read.not_written("", &[])).len() == 5);

        assert_eq!(
            read.fill("RUST_LOG=debug\n", &database),
            "RUST_LOG=debug\n\n# The bot's token, from @BotFather\nBOT_TOKEN=\n\n# Where errors are sent\n# SENTRY_DSN=\n\nWORKERS=4\n"
        );
        let all: Vec<&Declared> = read.variables.iter().collect();
        assert_eq!(read.fill("", &[]), lines(&all));
        let filled = read.fill("", &[]);
        assert_eq!(read.fill(&filled, &[]), filled.trim_end());
    }

    #[test]
    fn finds_the_required_variables_the_app_would_get_empty() {
        let read = parse(EXAMPLE).unwrap();
        let gets = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs.iter().map(|(key, value)| ((*key).to_owned(), (*value).to_owned())).collect()
        };
        let all = gets(&[("RUST_LOG", "info"), ("DATABASE_URL", "sqlite:x"), ("BOT_TOKEN", "123")]);
        assert!(read.unset(&all).is_empty());
        // Optional ones may stay unset, and an empty value is no value.
        let some = gets(&[("RUST_LOG", "info"), ("BOT_TOKEN", "")]);
        assert_eq!(read.unset(&some), ["DATABASE_URL", "BOT_TOKEN"]);
        assert_eq!(
            unset_problem(&read.unset(&some)),
            "oxploy.toml says the app needs DATABASE_URL and BOT_TOKEN, which have no value; set them in the Environment tab"
        );
        assert_eq!(
            unset_problem(&["A", "B", "C"]),
            "oxploy.toml says the app needs A, B and C, which have no value; set them in the Environment tab"
        );

        let database = [SetElsewhere {
            name: "DATABASE_URL",
            by: "the database data.db in the Storage tab".to_owned(),
        }];
        let url = &read.variables[1];
        assert_eq!(url.status(&some, &database), Status::SetBy("the database data.db in the Storage tab".to_owned()));
        assert_eq!(read.variables[0].status(&some, &[]), Status::Set);
        assert_eq!(read.variables[2].status(&some, &[]), Status::Unset);
    }

    #[test]
    fn reads_only_a_plain_file_in_the_code() {
        let dir = std::env::temp_dir().join(format!("oxploy-toml-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(read_in(&dir), Ok(None));
        fs::write(dir.join(FILE_NAME), "[env]\nA = \"1\"").unwrap();
        assert_eq!(read_in(&dir), Ok(Some("[env]\nA = \"1\"".to_owned())));
        fs::remove_file(dir.join(FILE_NAME)).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", dir.join(FILE_NAME)).unwrap();
        assert_eq!(read_in(&dir), Err("it is not a plain file".to_owned()));
        fs::remove_dir_all(&dir).unwrap();
    }
}
