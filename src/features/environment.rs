//! A service's environment variables, written like a `.env` file: one `KEY=value` per
//! line. oxploy passes them to cargo while it builds and to the binary when it runs, and
//! the app decides which ones it reads.
//!
//! A value can use `${NAME}` for a variable oxploy sets, such as
//! `DATABASE_URL=sqlite:${OXPLOY_STORAGE_DIR}/data.db`, or for one set on an earlier
//! line, and `${OXPLOY_PUBLIC_URL}` for the address of the service's default domain,
//! such as `PUBLIC_URL=${OXPLOY_PUBLIC_URL}`.
//!
//! It can also use one of its organization's MCP tokens that were made available to
//! its apps, as `${OXPLOY_MCP_<TOKEN>}`, such as `MCP_TOKEN=${OXPLOY_MCP_TELEGRAM_BOT}`,
//! and where another app of its project answers, as `${OXPLOY_<APP>_URL}`, `_HOST` and
//! `_PORT`, such as `API_URL=${OXPLOY_SHOP_API_URL}`. Only an app that does gets them.
//! Saving checks that what a value uses exists, with [`check_references`], but reading
//! the saved variables does not: a token revoked or an app deleted since is empty,
//! rather than making the app lose all of its variables.

use std::collections::HashMap;
use std::fmt;

/// The most bytes a service's variables may take, as written.
pub const MAX_LEN: usize = 64 * 1024;

/// The variable with the port Caddy sends the app's traffic to.
pub const PORT_VARIABLE: &str = "PORT";

/// The variable with the service's storage folder, which survives deploys.
pub const STORAGE_VARIABLE: &str = "OXPLOY_STORAGE_DIR";

/// The variable with the token oxploy calls the app's MCP server with, set while the
/// app serves one. Values can use it either way: it is empty while the app serves none.
pub const MCP_TOKEN_VARIABLE: &str = "OXPLOY_MCP_TOKEN";

/// The variable with the address of this server's MCP, on 127.0.0.1, where an app
/// that is an MCP client of its organization calls it.
pub const MCP_URL_VARIABLE: &str = "OXPLOY_MCP_URL";

/// The variable with the address of the service's default domain, the one its Open
/// button opens, such as `https://shop.example.com/api`. An app without a domain does
/// not get it, and values that use it get it empty.
pub const PUBLIC_URL_VARIABLE: &str = "OXPLOY_PUBLIC_URL";

/// The variables of an app that sends email, which the others get empty: where it
/// posts each message, the token it sends with it, and the mailbox it sends as.
pub const EMAIL_URL_VARIABLE: &str = "OXPLOY_EMAIL_URL";
pub const EMAIL_TOKEN_VARIABLE: &str = "OXPLOY_EMAIL_TOKEN";
pub const EMAIL_FROM_VARIABLE: &str = "OXPLOY_EMAIL_FROM";

/// What the variable of an organization's MCP token starts with, before the token's
/// name.
pub const TOKEN_PREFIX: &str = "OXPLOY_MCP_";

/// The variables oxploy sets for every app, which values can use.
const PROVIDED: [&str; 8] = [
    PORT_VARIABLE,
    STORAGE_VARIABLE,
    MCP_TOKEN_VARIABLE,
    MCP_URL_VARIABLE,
    PUBLIC_URL_VARIABLE,
    EMAIL_URL_VARIABLE,
    EMAIL_TOKEN_VARIABLE,
    EMAIL_FROM_VARIABLE,
];

/// What the names of the variables oxploy sets start with.
const OXPLOY_PREFIX: &str = "OXPLOY_";

/// Whether oxploy sets the variable `name` for every app.
pub fn is_set_by_oxploy(name: &str) -> bool {
    PROVIDED.contains(&name)
}

/// The variables that tell where the app named `app_name` answers: its URL, its host
/// and its port, such as `OXPLOY_SHOP_API_URL` for the app `shop-api`.
pub fn address_variables(app_name: &str) -> [String; 3] {
    let app = app_name.to_ascii_uppercase().replace('-', "_");
    ["URL", "HOST", "PORT"].map(|part| format!("{OXPLOY_PREFIX}{app}_{part}"))
}

/// One variable.
#[derive(Debug, PartialEq, Eq)]
pub struct Variable {
    pub key: String,
    pub value: String,
    /// Whether `${NAME}` in the value is replaced. Single quotes around a value turn it
    /// off, as in a `.env` file.
    pub expands: bool,
}

/// Why variables could not be read, and on which line.
#[derive(Debug, PartialEq, Eq)]
pub struct EnvironmentError {
    /// Counted from 1, or 0 for a problem with the whole text.
    pub line: usize,
    pub problem: String,
}

impl fmt::Display for EnvironmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            0 => f.write_str(&self.problem),
            line => write!(f, "Line {line}: {}", self.problem),
        }
    }
}

/// A variable oxploy sets for the app besides [`PORT_VARIABLE`] and
/// [`STORAGE_VARIABLE`], such as the one a database connects through. Lines may use it
/// as `${NAME}` but not set it.
pub struct SetElsewhere<'a> {
    pub name: &'a str,
    /// What sets it, to end "NAME is set by …".
    pub by: String,
}

/// Reads variables written like a `.env` file. Blank lines and lines starting with `#`
/// are skipped, a leading `export ` is allowed, and quotes around a value are removed.
/// `elsewhere` lists the other variables oxploy sets.
pub fn parse(text: &str, elsewhere: &[SetElsewhere<'_>]) -> Result<Vec<Variable>, EnvironmentError> {
    if text.len() > MAX_LEN {
        return Err(EnvironmentError {
            line: 0,
            problem: format!("The variables take more than {} KiB", MAX_LEN / 1024),
        });
    }
    let mut variables = Vec::new();
    let mut lines_by_key = HashMap::new();
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let problem = |problem: String| EnvironmentError {
            line: number,
            problem,
        };
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            return Err(problem("Write it as KEY=value".to_owned()));
        };
        let key = key.trim();
        if !is_key(key) {
            return Err(problem(format!(
                "{key:?} is not a variable name: use letters, digits and _, not starting with a digit"
            )));
        }
        if key == PORT_VARIABLE {
            return Err(problem(
                "oxploy sets PORT itself, to the port Caddy sends traffic to".to_owned(),
            ));
        }
        if key.starts_with(OXPLOY_PREFIX) {
            return Err(problem(format!(
                "{key} starts with OXPLOY_, which is for the variables oxploy sets"
            )));
        }
        if let Some(set) = elsewhere.iter().find(|set| set.name == key) {
            return Err(problem(format!("{key} is set by {}", set.by)));
        }
        let value = value.trim();
        let expands = !(value.len() >= 2 && value.starts_with('\'') && value.ends_with('\''));
        let value = unquote(value);
        if expands {
            for name in references(value).map_err(problem)? {
                // A token's or an app's variable is checked when saving, by
                // `check_references`.
                let provided = PROVIDED.contains(&name)
                    || name.starts_with(OXPLOY_PREFIX)
                    || elsewhere.iter().any(|set| set.name == name);
                if !provided && !lines_by_key.contains_key(name) {
                    return Err(problem(format!(
                        "${{{name}}} is not set on an earlier line, and oxploy does not set it"
                    )));
                }
            }
        }
        if let Some(first) = lines_by_key.insert(key.to_owned(), number) {
            return Err(problem(format!("{key} is already set on line {first}")));
        }
        variables.push(Variable {
            key: key.to_owned(),
            value: value.to_owned(),
            expands,
        });
    }
    Ok(variables)
}

/// Replaces `${NAME}` in the values with what oxploy sets, in `provided`, or with an
/// earlier variable, and returns the variables to pass on.
pub fn resolve(variables: Vec<Variable>, provided: &[(&str, String)]) -> Vec<(String, String)> {
    let mut known: HashMap<String, String> = provided
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect();
    let mut resolved = Vec::with_capacity(variables.len());
    for variable in variables {
        let value = if variable.expands {
            expand(&variable.value, &known)
        } else {
            variable.value
        };
        known.insert(variable.key.clone(), value.clone());
        resolved.push((variable.key, value));
    }
    resolved
}

/// Returns the names a value uses as `${NAME}`, or why it cannot be read.
fn references(value: &str) -> Result<Vec<&str>, String> {
    let mut names = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let end = after.find('}').ok_or("${ is not closed with }")?;
        let name = &after[..end];
        if !is_key(name) {
            return Err(format!("${{{name}}} is not a variable name"));
        }
        names.push(name);
        rest = &after[end + 1..];
    }
    Ok(names)
}

/// Checks that each variable starting with `OXPLOY_` that the values in `text` use is
/// one oxploy sets for every app, or one named in `available`: the organization's MCP
/// tokens made available to its apps, and the variables of the project's other apps.
/// `text` must already read as variables; see [`parse`].
pub fn check_references(text: &str, available: &[&str]) -> Result<(), EnvironmentError> {
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        let Some((_, value)) = line.split_once('=').filter(|_| !line.starts_with('#')) else {
            continue;
        };
        let value = value.trim();
        if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
            continue;
        }
        for name in references(unquote(value)).unwrap_or_default() {
            let checked = name.starts_with(OXPLOY_PREFIX) && !PROVIDED.contains(&name);
            if !checked || available.contains(&name) {
                continue;
            }
            let problem = if name.starts_with(TOKEN_PREFIX) {
                format!("${{{name}}} is no MCP token of this organization that its apps can use. The MCP page lists them.")
            } else if ["_URL", "_HOST", "_PORT"].iter().any(|part| name.ends_with(part)) {
                format!("${{{name}}} is no other app of this project. What the app gets, below, lists them.")
            } else {
                format!("${{{name}}} is not set on an earlier line, and oxploy does not set it")
            };
            return Err(EnvironmentError {
                line: index + 1,
                problem,
            });
        }
    }
    Ok(())
}

/// Replaces each `${NAME}` in `value` with its value in `known`. A variable starting
/// with `OXPLOY_` that is not known, as a token revoked or an app deleted since, is
/// empty.
fn expand(value: &str, known: &HashMap<String, String>) -> String {
    let mut expanded = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        expanded.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            break;
        };
        match known.get(&after[..end]) {
            Some(value) => expanded.push_str(value),
            None if after[..end].starts_with(OXPLOY_PREFIX) => {}
            None => expanded.push_str(&rest[start..start + 2 + end + 1]),
        }
        rest = &after[end + 1..];
    }
    expanded.push_str(rest);
    expanded
}

/// Returns whether `key` can name an environment variable.
pub fn is_key(key: &str) -> bool {
    let mut chars = key.chars();
    key.len() <= 128
        && chars
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Removes one pair of matching single or double quotes around a value.
fn unquote(value: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner;
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_the_organizations_mcp_tokens_only_when_asked_for() {
        let text = "BOT_TOKEN=${OXPLOY_MCP_TELEGRAM_BOT}\nGONE=${OXPLOY_MCP_REVOKED}\nURL=${OXPLOY_MCP_URL}\nLITERAL='${OXPLOY_MCP_TELEGRAM_BOT}'";
        let variables = parse(text, &[]).unwrap();
        let provided = [
            (MCP_URL_VARIABLE, "http://127.0.0.1:3000/mcp".to_owned()),
            ("OXPLOY_MCP_TELEGRAM_BOT", "oxp_1".to_owned()),
        ];
        assert_eq!(
            resolve(variables, &provided),
            [
                ("BOT_TOKEN".to_owned(), "oxp_1".to_owned()),
                // A token revoked since is empty, and the other variables stay.
                ("GONE".to_owned(), String::new()),
                ("URL".to_owned(), "http://127.0.0.1:3000/mcp".to_owned()),
                ("LITERAL".to_owned(), "${OXPLOY_MCP_TELEGRAM_BOT}".to_owned()),
            ]
        );

        let available = ["OXPLOY_MCP_TELEGRAM_BOT"];
        assert_eq!(check_references("BOT=${OXPLOY_MCP_TELEGRAM_BOT}\nURL=${OXPLOY_MCP_URL}", &available), Ok(()));
        assert_eq!(check_references("# A=${OXPLOY_MCP_NONE}\nB='${OXPLOY_MCP_NONE}'", &available), Ok(()));
        let error = check_references("A=1\nGONE=${OXPLOY_MCP_REVOKED}", &available).unwrap_err();
        assert_eq!(error.line, 2);
        assert!(error.problem.contains("OXPLOY_MCP_REVOKED"), "{}", error.problem);
    }

    #[test]
    fn uses_where_the_projects_other_apps_answer() {
        assert_eq!(
            address_variables("shop-api-2"),
            ["OXPLOY_SHOP_API_2_URL", "OXPLOY_SHOP_API_2_HOST", "OXPLOY_SHOP_API_2_PORT"]
        );
        let text = "API=${OXPLOY_SHOP_API_URL}\nGONE=http://${OXPLOY_SHOP_OLD_HOST}:${OXPLOY_SHOP_OLD_PORT}/";
        let provided = [("OXPLOY_SHOP_API_URL", "http://127.0.0.1:10001".to_owned())];
        assert_eq!(
            resolve(parse(text, &[]).unwrap(), &provided),
            [
                ("API".to_owned(), "http://127.0.0.1:10001".to_owned()),
                // An app deleted since leaves its variables empty.
                ("GONE".to_owned(), "http://:/".to_owned()),
            ]
        );

        let available = ["OXPLOY_SHOP_API_URL"];
        assert_eq!(check_references("API=${OXPLOY_SHOP_API_URL}", &available), Ok(()));
        let gone = check_references("API=${OXPLOY_SHOP_OLD_URL}", &available).unwrap_err();
        assert!(gone.problem.contains("no other app of this project"), "{}", gone.problem);
        let typo = check_references("DIR=${OXPLOY_STORAGE}", &available).unwrap_err();
        assert!(typo.problem.contains("oxploy does not set it"), "{}", typo.problem);
    }

    fn pairs(text: &str) -> Vec<(String, String)> {
        parse(text, &[])
            .unwrap()
            .into_iter()
            .map(|variable| (variable.key, variable.value))
            .collect()
    }

    fn resolved(text: &str) -> Vec<(String, String)> {
        let provided = [
            (PORT_VARIABLE, "10000".to_owned()),
            (STORAGE_VARIABLE, "/srv/shop".to_owned()),
        ];
        resolve(parse(text, &[]).unwrap(), &provided)
    }

    #[test]
    fn reads_a_dotenv_file() {
        let text = "# Database\nDATABASE_URL=postgres://db/shop?ssl=true\n\nexport RUST_LOG = info\nGREETING=\"hello world\"\nEMPTY=\n";
        assert_eq!(
            pairs(text),
            [
                ("DATABASE_URL".to_owned(), "postgres://db/shop?ssl=true".to_owned()),
                ("RUST_LOG".to_owned(), "info".to_owned()),
                ("GREETING".to_owned(), "hello world".to_owned()),
                ("EMPTY".to_owned(), String::new()),
            ]
        );
    }

    #[test]
    fn names_the_line_with_a_problem() {
        let error = |text| parse(text, &[]).unwrap_err().to_string();
        assert_eq!(error("A=1\njust text"), "Line 2: Write it as KEY=value");
        assert!(error("1A=x").starts_with("Line 1: \"1A\" is not a variable name"));
        assert_eq!(error("A=1\n\nA=2"), "Line 3: A is already set on line 1");
        assert!(error("PORT=8080").contains("oxploy sets PORT itself"));
        assert!(error("OXPLOY_STORAGE_DIR=/tmp").contains("starts with OXPLOY_"));
    }

    #[test]
    fn uses_but_does_not_set_what_a_database_sets() {
        let database = [SetElsewhere {
            name: "DATABASE_URL",
            by: "the database data.db in the Storage tab".to_owned(),
        }];
        assert!(parse("BACKUP_URL=${DATABASE_URL}", &database).is_ok());
        assert_eq!(
            parse("DATABASE_URL=sqlite:x.db", &database).unwrap_err().to_string(),
            "Line 1: DATABASE_URL is set by the database data.db in the Storage tab"
        );
    }

    #[test]
    fn uses_what_oxploy_sets_and_earlier_lines() {
        let text = "DATABASE_URL=sqlite:${OXPLOY_STORAGE_DIR}/data.db\nHOST=127.0.0.1\nPUBLIC_URL=http://${HOST}:${PORT}/\nLITERAL='${HOST}'";
        assert_eq!(
            resolved(text),
            [
                ("DATABASE_URL".to_owned(), "sqlite:/srv/shop/data.db".to_owned()),
                ("HOST".to_owned(), "127.0.0.1".to_owned()),
                ("PUBLIC_URL".to_owned(), "http://127.0.0.1:10000/".to_owned()),
                ("LITERAL".to_owned(), "${HOST}".to_owned()),
            ]
        );
    }

    #[test]
    fn passes_the_mcp_token_under_the_name_an_app_reads() {
        let variables = parse("MCP_TOKEN=${OXPLOY_MCP_TOKEN}", &[]).unwrap();
        let on = resolve(variables, &[(MCP_TOKEN_VARIABLE, "3f9a".to_owned())]);
        assert_eq!(on, [("MCP_TOKEN".to_owned(), "3f9a".to_owned())]);

        // Turned off, the app gets an empty token, which serves no one.
        let variables = parse("MCP_TOKEN=${OXPLOY_MCP_TOKEN}", &[]).unwrap();
        let off = resolve(variables, &[(MCP_TOKEN_VARIABLE, String::new())]);
        assert_eq!(off, [("MCP_TOKEN".to_owned(), String::new())]);

        assert!(parse("OXPLOY_MCP_TOKEN=mine", &[]).is_err());
    }

    #[test]
    fn refuses_names_it_cannot_fill() {
        let error = |text| parse(text, &[]).unwrap_err().to_string();
        assert_eq!(
            error("A=${LATER}\nLATER=1"),
            "Line 1: ${LATER} is not set on an earlier line, and oxploy does not set it"
        );
        assert_eq!(error("A=${HOME"), "Line 1: ${ is not closed with }");
        assert_eq!(error("A=${1X}"), "Line 1: ${1X} is not a variable name");
        assert_eq!(pairs("PRICE=$5"), [("PRICE".to_owned(), "$5".to_owned())]);
    }

    #[test]
    fn keeps_quotes_that_do_not_match() {
        assert_eq!(pairs("A='it\"s"), [("A".to_owned(), "'it\"s".to_owned())]);
    }
}
