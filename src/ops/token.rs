//! `ccred token`: long-lived tokens, and the setting that puts one in force.
//!
//! See `crate::token` for why they exist. This is what a person does with
//! them: store one, put it in force for every `claude` on this machine, take
//! it out again, and copy it to the other machines it should be on.

use std::io::Write;
use std::process::{Command, Stdio};

use serde::Serialize;

use super::Ctx;
use crate::error::CcredError;
use crate::model::SettingsDoc;
use crate::redact::Secret;
use crate::store::now_ms;
use crate::token::{self as tokens, TokenHealth, TokenRecord};
use crate::validate::ProfileName;

/// One row of `ccred token list` and of the token table in `ccred list`.
#[derive(Debug, Clone, Serialize)]
pub struct TokenRow {
    pub name: String,
    pub account: Option<String>,
    pub added_at_ms: i64,
    pub expires_at_ms: i64,
    pub days_left: i64,
    pub health: TokenHealth,
    /// It is the token `settings.json` puts in force.
    pub in_force: bool,
}

/// What `settings.json` puts in force.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum InForce {
    /// No long-lived token: the login in `.credentials.json` is what runs.
    None,
    /// A stored token, by name.
    Stored { name: String },
    /// A token ccred has not stored -- put there by hand, or stored on
    /// another machine and never added here.
    Unknown,
}

impl InForce {
    pub fn is_some(&self) -> bool {
        !matches!(self, InForce::None)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TokenOverview {
    pub rows: Vec<TokenRow>,
    pub in_force: InForce,
    /// `settings.json` could not be read, so what is in force is not known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_error: Option<String>,
}

/// The token `settings.json` holds, if it holds one.
pub fn settings_token(ctx: &Ctx) -> crate::Result<Option<Secret>> {
    Ok(SettingsDoc::load(&ctx.paths().claude_settings_file())?.env_token())
}

/// What is in force, as a name where ccred knows the token.
pub fn in_force(ctx: &Ctx) -> crate::Result<InForce> {
    Ok(match settings_token(ctx)? {
        None => InForce::None,
        Some(t) => match tokens::find(ctx.paths(), &t) {
            Some(name) => InForce::Stored {
                name: name.as_str().to_string(),
            },
            None => InForce::Unknown,
        },
    })
}

/// Is a long-lived token what Claude Code uses on this machine?
///
/// Then the login in `.credentials.json` is bypassed: a probe against a
/// profile's store would run on the token instead and exchange nothing, so
/// `refresh` leaves the logins alone, and `doctor` stops calling an expired
/// one an error. An unreadable `settings.json` counts as "no": refusing to
/// refresh because a file is damaged would be the wrong failure.
pub fn token_mode(ctx: &Ctx) -> bool {
    matches!(settings_token(ctx), Ok(Some(_)))
}

/// Every stored token, and which one is in force.
pub fn overview(ctx: &Ctx) -> TokenOverview {
    let now = now_ms();
    let (in_force, settings_error) = match in_force(ctx) {
        Ok(f) => (f, None),
        Err(e) => (InForce::None, Some(e.to_string())),
    };
    let rows = tokens::list(ctx.paths())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|name| {
            let r = tokens::load(ctx.paths(), &name).ok().flatten()?;
            Some(TokenRow {
                in_force: in_force
                    == InForce::Stored {
                        name: name.as_str().to_string(),
                    },
                name: name.as_str().to_string(),
                account: r.account.clone(),
                added_at_ms: r.added_at_ms,
                expires_at_ms: r.expires_at_ms,
                days_left: r.days_left(now),
                health: r.health(now),
            })
        })
        .collect();
    TokenOverview {
        rows,
        in_force,
        settings_error,
    }
}

/// The token in force, for `current`: the stored one's details, or only the
/// fact that there is one ccred does not know.
#[derive(Debug, Clone, Serialize)]
pub struct TokenInForce {
    /// `None` when the token in `settings.json` is not a stored one.
    pub name: Option<String>,
    pub account: Option<String>,
    pub days_left: Option<i64>,
    pub health: Option<TokenHealth>,
}

pub fn token_in_force(ctx: &Ctx) -> Option<TokenInForce> {
    let o = overview(ctx);
    match &o.in_force {
        InForce::None => None,
        InForce::Unknown => Some(TokenInForce {
            name: None,
            account: None,
            days_left: None,
            health: None,
        }),
        InForce::Stored { .. } => o
            .rows
            .into_iter()
            .find(|r| r.in_force)
            .map(|r| TokenInForce {
                name: Some(r.name),
                account: r.account,
                days_left: Some(r.days_left),
                health: Some(r.health),
            }),
    }
}

// --- add --------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct AddReport {
    pub name: String,
    pub account: Option<String>,
    pub expires_at_ms: i64,
    pub days_left: i64,
    /// A token was stored under this name before, and this replaced it.
    pub replaced: bool,
    /// Put in force as part of the same command.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used: Option<UseReport>,
}

pub struct AddOptions {
    /// Who the token is for, when the person says.
    pub account: Option<String>,
    /// For a bare token: how long from now it lasts.
    pub lifetime_days: i64,
    /// Put it in force too.
    pub use_now: bool,
    /// Put it in force only if no token is in force yet: a first setup gets
    /// one, a renewal leaves whatever this machine was switched to.
    pub use_if_none: bool,
    /// `--force` for the `use` part.
    pub force: bool,
}

/// Store a token under `name`.
///
/// Replacing the token that is in force puts the new one in force as well:
/// renewing it is the commonest reason to add a token under a name that
/// already has one, and leaving `settings.json` on the old value would make
/// the renewal look done while every session went on using the token about
/// to run out.
pub fn add(
    ctx: &Ctx,
    name: &ProfileName,
    input: &str,
    opts: &AddOptions,
) -> crate::Result<AddReport> {
    let now = now_ms();
    let mut record = tokens::parse_input(input, now, opts.lifetime_days)?;

    if let Some(other) = tokens::find(ctx.paths(), &record.token)
        && &other != name
    {
        return Err(CcredError::UnsafeWrite(format!(
            "this token is already stored as '{other}'; `ccred token rm {other}` first if the name is wrong"
        )));
    }

    // Whose it is: what was said, else what came with it, else the account
    // of the login profile of the same name -- `karel` the token and `karel`
    // the login are the same person far more often than not.
    if let Some(account) = &opts.account {
        record.account = Some(account.clone());
    }
    if record.account.is_none()
        && let Ok(Some(meta)) = ctx.repo().meta(name)
        && meta.account != Default::default()
    {
        record.account = Some(meta.account.label());
    }

    let previous = tokens::load(ctx.paths(), name).ok().flatten();
    let live = settings_token(ctx);
    let was_in_force = match (&previous, &live) {
        (Some(prev), Ok(Some(live))) => &prev.token == live,
        _ => false,
    };
    let nothing_in_force = matches!(live, Ok(None));
    tokens::save(ctx.paths(), name, &record)?;

    // Renewing the token in force is not a new decision: on macOS the
    // Keychain login went when it was first put in force, so asking for
    // `--force` again would only make a renewal fail half-done -- stored
    // here, while every session went on using the old token.
    let used = if opts.use_now || was_in_force || (opts.use_if_none && nothing_in_force) {
        Some(use_token(ctx, name, opts.force || was_in_force)?)
    } else {
        None
    };

    Ok(AddReport {
        name: name.as_str().to_string(),
        account: record.account.clone(),
        expires_at_ms: record.expires_at_ms,
        days_left: record.days_left(now),
        replaced: previous.is_some(),
        used,
    })
}

// --- use / off ----------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct UseReport {
    pub name: String,
    pub account: Option<String>,
    pub days_left: i64,
    pub settings_file: String,
    /// What was in force before.
    pub previous: InForce,
    /// Sessions already running keep whatever they started with.
    pub running: Vec<u32>,
}

/// Put a stored token in force for every `claude` started from now on.
pub fn use_token(ctx: &Ctx, name: &ProfileName, force: bool) -> crate::Result<UseReport> {
    // On macOS the variable makes Claude Code write the token in plain text
    // and delete the Keychain item that holds the login (see CLAUDE.md). The
    // token works regardless, but `token off` then has no login to return to.
    if cfg!(target_os = "macos") && !force {
        return Err(CcredError::UnsafeWrite(
            concat!(
                "on macOS Claude Code removes the Keychain login when a token is set; ",
                "pass --force to accept that `ccred token off` will then need ",
                "`claude auth login`"
            )
            .into(),
        ));
    }
    let now = now_ms();
    let record = load_existing(ctx, name)?;
    if record.health(now) == TokenHealth::Expired {
        return Err(CcredError::UnsafeWrite(format!(
            "token '{name}' has expired; run `claude setup-token`, then `ccred token add {name}`"
        )));
    }
    let previous = in_force(ctx).unwrap_or(InForce::Unknown);
    let path = ctx.paths().claude_settings_file();
    let mut doc = SettingsDoc::load(&path)?;
    doc.set_env_token(&record.token)?;
    doc.save_atomic(&path)?;

    Ok(UseReport {
        name: name.as_str().to_string(),
        account: record.account.clone(),
        days_left: record.days_left(now),
        settings_file: path.display().to_string(),
        previous,
        running: crate::proc::running_sessions(ctx.paths().claude_config_dir()).store,
    })
}

/// `ccred switch <name>` while a token is in force.
///
/// Then the login is bypassed: swapping it changes nothing anyone runs on,
/// and the swap is refused while any session is open -- which, on a machine
/// running agents, is always. So with a token in force `switch` means the
/// token, and a login profile and a token that share a name are one account
/// switched with one command.
///
/// No `--force` on macOS: the choice to run on a token was made when the
/// first one was put in force, and that is when the Keychain login went.
pub fn switch(ctx: &Ctx, name: &ProfileName) -> crate::Result<UseReport> {
    use_token(ctx, name, true)
}

#[derive(Debug, Clone, Serialize)]
pub struct OffReport {
    /// What was in force; `None` when nothing was and nothing changed.
    pub previous: InForce,
    pub running: Vec<u32>,
}

/// Take the token out of `settings.json`, so the login is used again.
pub fn off(ctx: &Ctx) -> crate::Result<OffReport> {
    let previous = in_force(ctx)?;
    if previous.is_some() {
        let path = ctx.paths().claude_settings_file();
        let mut doc = SettingsDoc::load(&path)?;
        if doc.remove_env_token() {
            doc.save_atomic(&path)?;
        }
    }
    Ok(OffReport {
        previous,
        running: crate::proc::running_sessions(ctx.paths().claude_config_dir()).store,
    })
}

// --- rm -----------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct TokenRemoveReport {
    pub name: String,
}

/// Forget a stored token. The one in force is refused: deleting it would
/// leave `settings.json` holding a token nothing manages or warns about.
pub fn remove(ctx: &Ctx, name: &ProfileName) -> crate::Result<TokenRemoveReport> {
    let record = load_existing(ctx, name)?;
    if matches!(settings_token(ctx), Ok(Some(live)) if live == record.token) {
        return Err(CcredError::UnsafeWrite(format!(
            "token '{name}' is the one in force; `ccred token off` or `ccred token use <other>` first"
        )));
    }
    tokens::remove(ctx.paths(), name)?;
    Ok(TokenRemoveReport {
        name: name.as_str().to_string(),
    })
}

// --- push ---------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct PushOutcome {
    pub target: String,
    pub ok: bool,
    /// Why it failed, in ssh's or the remote ccred's own words. Neither ever
    /// prints the token: it travels on stdin, which nothing echoes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PushReport {
    pub name: String,
    pub targets: Vec<PushOutcome>,
}

impl PushReport {
    pub fn all_ok(&self) -> bool {
        self.targets.iter().all(|t| t.ok)
    }
}

pub struct PushOptions<'a> {
    /// Put it in force on the other machine too.
    pub use_there: bool,
    /// Put it in force there only if nothing is in force there yet.
    pub use_if_none: bool,
    /// How to run ccred there.
    pub remote_ccred: &'a str,
}

/// The machines `setup` copies tokens to, as `setup --to` last named them.
pub fn machines(ctx: &Ctx) -> Vec<String> {
    #[derive(serde::Deserialize)]
    struct File {
        machines: Vec<String>,
    }
    std::fs::read(ctx.paths().machines_file())
        .ok()
        .and_then(|raw| serde_json::from_slice::<File>(&raw).ok())
        .map(|f| f.machines)
        .unwrap_or_default()
}

/// Remember the machines to copy tokens to, so a renewal a year from now is
/// one command with nothing to look up.
pub fn remember_machines(ctx: &Ctx, machines: &[String]) -> crate::Result<()> {
    if let Some(bad) = machines
        .iter()
        .find(|m| m.starts_with('-') || m.trim().is_empty())
    {
        return Err(CcredError::UnsafeWrite(format!(
            "'{bad}' is not a machine an ssh command can be pointed at"
        )));
    }
    let path = ctx.paths().machines_file();
    let bytes = serde_json::to_vec_pretty(&serde_json::json!({ "machines": machines })).map_err(
        |source| CcredError::Json {
            path: path.clone(),
            source,
        },
    )?;
    crate::atomic::write_atomic(&path, &bytes, true)
}

/// Copy a stored token to other machines over `ssh`.
///
/// The record travels on ssh's stdin into `ccred token add --stdin` on the
/// other side, dates and account included, so the copy warns on the same
/// day as the original. Nothing is written to disk on the way, and nothing
/// puts the token on a command line, where any user on either machine could
/// read it.
pub fn push(
    ctx: &Ctx,
    name: &ProfileName,
    targets: &[String],
    opts: &PushOptions<'_>,
) -> crate::Result<PushReport> {
    let record = load_existing(ctx, name)?;
    let payload = serde_json::to_vec(&record).map_err(|source| CcredError::Json {
        path: std::path::PathBuf::from("<token>"),
        source,
    })?;
    // An empty list means the remembered machines.
    let remembered;
    let targets = if targets.is_empty() {
        remembered = machines(ctx);
        if remembered.is_empty() {
            return Err(CcredError::NotConfigured(
                "no machines to copy to; name them, or let `ccred setup --to <host>...` remember them"
                    .into(),
            ));
        }
        &remembered[..]
    } else {
        targets
    };
    let mut remote = format!("{} token add {} --stdin", opts.remote_ccred, name.as_str());
    if opts.use_there {
        remote.push_str(" --use");
    } else if opts.use_if_none {
        remote.push_str(" --use-if-none");
    }
    let outcomes = targets
        .iter()
        .map(|target| match push_one(target, &remote, &payload) {
            Ok(()) => PushOutcome {
                target: target.clone(),
                ok: true,
                error: None,
            },
            Err(why) => PushOutcome {
                target: target.clone(),
                ok: false,
                error: Some(why),
            },
        })
        .collect();
    Ok(PushReport {
        name: name.as_str().to_string(),
        targets: outcomes,
    })
}

fn push_one(target: &str, remote: &str, payload: &[u8]) -> Result<(), String> {
    if target.starts_with('-') {
        return Err("a target cannot start with '-'".into());
    }
    let mut child = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=15",
            "-o",
            "ServerAliveInterval=15",
            "--",
        ])
        .arg(target)
        .arg(remote)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "`ssh` is not installed".to_string(),
            _ => "`ssh` could not be started".to_string(),
        })?;
    if let Some(mut stdin) = child.stdin.take()
        && stdin.write_all(payload).is_err()
    {
        // Carry on to the exit status: it says why far better than a
        // broken pipe does.
    }
    let out = child
        .wait_with_output()
        .map_err(|_| "`ssh` did not finish".to_string())?;
    if out.status.success() {
        return Ok(());
    }
    // The last thing said is the reason; earlier lines are banners.
    let said = String::from_utf8_lossy(&out.stderr);
    let last = said
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect::<String>();
    Err(match (out.status.code(), last.is_empty()) {
        (Some(255), true) => "ssh could not connect".to_string(),
        (Some(code), true) => format!("exited with code {code}"),
        (_, false) => last,
        (None, true) => "ssh was stopped".to_string(),
    })
}

// --- refresh ------------------------------------------------------------------

/// How one stored token stood when a refresh looked at it.
#[derive(Debug, Clone, Serialize)]
pub struct TokenCheck {
    pub name: String,
    pub health: TokenHealth,
    pub days_left: i64,
    pub in_force: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

/// What a scheduled run says about the tokens. Nothing is exchanged: a
/// long-lived token has nothing to exchange, so the deadline is the only
/// thing about it worth watching.
pub fn checks(ctx: &Ctx) -> Vec<TokenCheck> {
    overview(ctx)
        .rows
        .into_iter()
        .map(|r| TokenCheck {
            name: r.name,
            health: r.health,
            days_left: r.days_left,
            in_force: r.in_force,
            account: r.account,
        })
        .collect()
}

fn load_existing(ctx: &Ctx, name: &ProfileName) -> crate::Result<TokenRecord> {
    tokens::load(ctx.paths(), name)?.ok_or_else(|| CcredError::TokenNotFound(name.to_string()))
}
