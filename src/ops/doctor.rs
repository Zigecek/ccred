//! `doctor`: everything that could quietly be wrong, checked in one place.

use serde::Serialize;

use super::{Ctx, days_until};
use crate::journal::SwitchJournal;
use crate::lockfile::lock_path_for;
use crate::paths::{SECURE_STORAGE_DIR_VAR, storage_write_lock_target};
use crate::proc::running_sessions;
use crate::schedule::{Health, State, Warning, detect};
use crate::store::now_ms;
use crate::validate::ProfileName;
use crate::validate::validate_credentials;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub severity: Severity,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Finding {
    fn ok(title: impl Into<String>) -> Self {
        Finding {
            severity: Severity::Ok,
            title: title.into(),
            detail: None,
        }
    }
    /// An `ok` finding whose detail is worth a line of its own: a path,
    /// usually, which is the longest thing in a sentence and the least of
    /// what it says.
    fn ok_with(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Finding {
            severity: Severity::Ok,
            title: title.into(),
            detail: Some(detail.into()),
        }
    }
    fn warn(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Finding {
            severity: Severity::Warn,
            title: title.into(),
            detail: Some(detail.into()),
        }
    }
    fn error(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Finding {
            severity: Severity::Error,
            title: title.into(),
            detail: Some(detail.into()),
        }
    }
}

/// Warn this many days before a refresh token dies.
const EXPIRY_WARN_DAYS: i64 = 5;

pub fn doctor(ctx: &Ctx) -> crate::Result<Vec<Finding>> {
    let now = now_ms();
    let mut findings = Vec::new();

    // --- layout -----------------------------------------------------------
    findings.push(Finding::ok(format!(
        "config directory: {}",
        ctx.paths().claude_config_dir().display()
    )));
    findings.push(Finding::ok(format!(
        "profiles: {}",
        ctx.paths().profiles_dir().display()
    )));
    // Only when it is not where the config directory is, which is the
    // answer for everyone who has not set the variable. Said because the
    // two can be moved apart, and a file nobody expects there is worth
    // naming before anything else surprises them.
    if ctx.paths().credentials_dir() != ctx.paths().claude_config_dir() {
        findings.push(Finding::ok_with(
            format!("the credential file is where {SECURE_STORAGE_DIR_VAR} says"),
            ctx.paths().live_credentials().display().to_string(),
        ));
    }

    // --- an interrupted switch -------------------------------------------
    match SwitchJournal::load(&ctx.paths().switch_journal()) {
        Ok(Some(j)) => findings.push(Finding::warn(
            "an earlier switch did not finish",
            format!(
                "it stopped at {:?} while moving to '{}'; the next `ccred save` or `ccred switch` heals it",
                j.phase, j.to
            ),
        )),
        Ok(None) => {}
        Err(e) => findings.push(Finding::error(
            "switch journal is unreadable",
            format!("{e}; the next `ccred save` or `ccred switch` moves it aside"),
        )),
    }

    if let Some(aside) = SwitchJournal::unsettled(&ctx.paths().unsettled_switch()) {
        findings.push(Finding::error(
            "an interrupted switch could not be settled",
            format!(
                concat!(
                    "its journal was unreadable and is kept at {}. Until you run ",
                    "`ccred save <name>` for the account `claude auth status` reports, ",
                    "or `ccred switch <name>`, nothing copies the live credentials into ",
                    "a profile"
                ),
                aside.display()
            ),
        ));
    }

    // --- a lock nobody is holding ----------------------------------------
    let lock = lock_path_for(&storage_write_lock_target(ctx.paths().credentials_dir()));
    if lock.exists() {
        findings.push(Finding::warn(
            "the credential store is locked",
            format!(
                "{} exists; if no Claude Code is running it will be reclaimed after 15s",
                lock.display()
            ),
        ));
    }

    // --- running sessions -------------------------------------------------
    let sessions = running_sessions(ctx.paths().claude_config_dir());
    let count = |n: usize| match n {
        1 => "1 session".to_string(),
        n => format!("{n} sessions"),
    };
    if !sessions.store.is_empty() {
        findings.push(Finding::warn(
            "Claude Code is running",
            format!(
                "{} live; switching now needs --force and is not advised",
                count(sessions.store.len())
            ),
        ));
    }
    // Not a warning: nothing is wrong, and nothing here can change it. But
    // someone who switched and sees the Desktop still on the old account
    // needs to be told that this is the design, not a failed switch.
    if !sessions.desktop.is_empty() {
        findings.push(Finding::ok(format!(
            "Claude Desktop is running ({}); its sessions use the Desktop's own login, \
             which only `ccred switch <name>-desktop` moves",
            count(sessions.desktop.len())
        )));
    }

    // --- the Desktop's own login -------------------------------------------
    // The pointer is read again further down, where an unreadable one is a
    // finding of its own; here it only breaks a tie between two names for
    // one account.
    let pointer = ctx.repo().active().unwrap_or(None);
    if let Some(d) = super::desktop::status(ctx, pointer.as_ref()) {
        // Named, because on Windows there are two places it could be --
        // the classic `%APPDATA%\Claude` and the redirected one a
        // packaged install gets -- and someone whose Desktop is not being
        // seen has no other way to find out which ccred settled on.
        let dir = ctx.paths().desktop_dir().display().to_string();
        match (&d.profile, d.installed, d.logged_in) {
            (Some(p), _, _) => {
                findings.push(Finding::ok(format!("Claude Desktop is logged in as '{p}'")));
            }
            (None, true, true) => findings.push(Finding::warn(
                "Claude Desktop is logged in as an account that is not a saved profile",
                // The directory in the detail, not the headline: it is the
                // longest thing in the sentence and the least of what the
                // sentence says.
                format!("`ccred save <name>` records it as <name>-desktop; it is in {dir}"),
            )),
            (None, true, false) => {
                findings.push(Finding::ok_with(
                    "Claude Desktop is installed and not logged in",
                    format!("its directory is {dir}"),
                ));
            }
            (None, false, _) => findings.push(Finding::warn(
                "Claude Desktop has no live login directory",
                "a parked one exists; `ccred switch <name>-desktop` puts it back",
            )),
        }
        if !d.parked.is_empty() {
            findings.push(Finding::ok(format!(
                "parked Desktop logins: {}",
                d.parked.join(", ")
            )));
        }
    }
    let inspection = crate::desktop::inspect(ctx.paths().desktop_dir());
    if !inspection.other_accounts.is_empty() {
        findings.push(Finding::warn(
            "the Desktop's directory holds Code-session lists of other accounts",
            format!(
                "{}: the Desktop was signed out and in inside the app, which leaves them \
                 behind. `ccred switch <name>-desktop` gathers them for their profile and \
                 puts them back once it is logged in; switching with ccred instead of \
                 signing out in the app avoids it altogether",
                inspection.other_accounts.join(", ")
            ),
        ));
    }
    let stray = crate::desktop::unclaimed(ctx.paths());
    if !stray.is_empty() {
        findings.push(Finding::warn(
            format!(
                "{} parked Desktop login{} belong{} to no profile",
                stray.len(),
                if stray.len() == 1 { "" } else { "s" },
                if stray.len() == 1 { "s" } else { "" }
            ),
            format!(
                "a switch put aside a Desktop that was logged in as an account nobody had \
                 saved; nothing switches back to it. Delete when sure: {}",
                stray
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }

    // --- who is live ------------------------------------------------------
    //
    // Everything from here to the end of the profile checks is about the
    // login in `.credentials.json`. With a long-lived token in force that
    // login is bypassed, so what is wrong with it is context, not an error:
    // the range is noted and toned down below.
    let token_mode = super::token::token_mode(ctx);
    let logins_from = findings.len();
    let live = ctx.live_store();
    let account = ctx.live_account();
    match crate::store::load_unlocked(&live) {
        Ok(Some(loaded)) => match validate_credentials(&loaded.creds.oauth, now) {
            Ok(h) => {
                let days = h
                    .refresh_window_left_ms
                    .map(|ms| ms / 86_400_000)
                    .unwrap_or(0);
                if h.refresh_expired {
                    findings.push(Finding::error(
                        "the live refresh token has expired",
                        "run `claude auth login`",
                    ));
                } else {
                    findings.push(Finding::ok(format!(
                        "logged in as {} ({days} days of refresh window left)",
                        account.label()
                    )));
                }
            }
            Err(e) => findings.push(Finding::error(
                "live credentials are not usable",
                e.to_string(),
            )),
        },
        Ok(None) => findings.push(Finding::warn(
            "not logged in",
            "no live credentials; run `claude auth login`".to_string(),
        )),
        Err(e) => findings.push(Finding::error("live credentials unreadable", e.to_string())),
    }

    // --- the pointer versus reality --------------------------------------
    //
    // This is the check that would have caught a real near-miss: after logging
    // in as a second account, the pointer still named the first, and a
    // scheduled sync was minutes away from storing the wrong credentials.
    // A diagnostic command must not fail to diagnose. Anything unreadable
    // here is itself a finding -- and this is exactly the moment someone
    // reaches for `doctor`, so refusing to produce a report is the one
    // response that cannot help.
    let active = match ctx.repo().active() {
        Ok(a) => a,
        Err(e) => {
            findings.push(Finding::error(
                "the active-profile pointer is unreadable",
                e.to_string(),
            ));
            None
        }
    };
    match &active {
        None => findings.push(Finding::warn(
            "no active profile",
            "run `ccred save <name>` to record the account that is logged in",
        )),
        Some(name) => {
            // Both of these were still `?`, so corrupt metadata on the active
            // profile ended the whole diagnosis -- the same shape already
            // fixed for `list` and the profiles directory, missed here.
            if !ctx.repo().exists(name).unwrap_or(false) {
                findings.push(Finding::error(
                    "the active profile does not exist",
                    format!("the pointer names '{name}', but there is no such profile"),
                ));
            } else if let Ok(Some(meta)) = ctx.repo().meta(name)
                && account.is_known()
                && meta.account != Default::default()
                && account.identity.same_account_as(&meta.account) == Some(false)
            {
                findings.push(Finding::error(
                    "the active profile is not the account that is logged in",
                    format!(
                        "the pointer says '{}' ({}), but {} is logged in. Run \
                         `ccred save <name>` for the account you are actually using, \
                         or switch to the right profile",
                        name,
                        meta.account.label(),
                        account.label()
                    ),
                ));
            } else if ctx.repo().meta(name).is_err() {
                findings.push(broken_profile(
                    ctx,
                    name,
                    "the active profile's metadata cannot be read",
                ));
            } else {
                findings.push(Finding::ok(format!("active profile: {name}")));
            }
        }
    }

    // --- whose tokens are live -------------------------------------------
    //
    // `.claude.json` can name one account while the tokens beside it are
    // another's: a switch that died half-way leaves exactly that, and the
    // name check above cannot see it. The tokens can.
    if let Ok(Some(loaded)) = crate::store::load_unlocked(&live)
        && let Some(msg) = super::simple::tokens_belong_elsewhere(ctx, active.as_ref(), &loaded)
    {
        findings.push(Finding::error(
            msg,
            concat!(
                "if that is the account you are using, `ccred switch` to it; ",
                "otherwise log in again with `claude auth login`"
            ),
        ));
    }

    // --- profiles that share a token -------------------------------------
    //
    // Refreshing either one retires the token the other holds. Allowed before
    // `save` learned to refuse it, so it can still exist on disk.
    let mut reported = std::collections::HashSet::new();
    for name in ctx.repo().list().unwrap_or_default() {
        if reported.contains(&name) {
            continue;
        }
        let Ok(Some(loaded)) = ctx
            .repo()
            .store(&name)
            .and_then(|s| crate::store::load_unlocked(&s))
        else {
            continue;
        };
        let holders = ctx.repo().holders_of(&loaded.creds.oauth.refresh_token);
        if holders.len() > 1 {
            let names = holders
                .iter()
                .map(|n| format!("'{n}'"))
                .collect::<Vec<_>>()
                .join(", ");
            findings.push(Finding::error(
                format!("profiles {names} hold the same refresh token"),
                concat!(
                    "refreshing one signs the others out; keep the one you use ",
                    "and remove the rest with `ccred rm`"
                ),
            ));
            reported.extend(holders);
        }
    }

    // --- each profile -----------------------------------------------------
    let profiles = match ctx.repo().list() {
        Ok(p) => p,
        Err(e) => {
            findings.push(Finding::error(
                "the profiles directory cannot be read",
                e.to_string(),
            ));
            Vec::new()
        }
    };
    let profile_count = profiles.len();
    if profiles.is_empty() {
        findings.push(Finding::warn(
            "no profiles saved",
            "run `ccred save <name>` while logged in",
        ));
    }
    for name in profiles {
        let Ok(store) = ctx.repo().store(&name) else {
            findings.push(broken_profile(
                ctx,
                &name,
                "its directory cannot be resolved",
            ));
            continue;
        };
        match crate::store::load_unlocked(&store) {
            Ok(Some(loaded)) => match validate_credentials(&loaded.creds.oauth, now) {
                Ok(h) if h.refresh_expired => findings.push(Finding::error(
                    format!("profile '{name}' has expired"),
                    format!("switch to it and run `claude auth login`, then `ccred save {name}`"),
                )),
                Ok(_) => {
                    let days = loaded
                        .creds
                        .oauth
                        .refresh_token_expires_at
                        .map(|t| days_until(t, now));
                    match days {
                        Some(d) if d < EXPIRY_WARN_DAYS => findings.push(Finding::warn(
                            format!("profile '{name}' expires soon"),
                            format!("{d} days of refresh window left"),
                        )),
                        _ => findings.push(Finding::ok(format!("profile '{name}' is healthy"))),
                    }
                }
                Err(e) => findings.push(broken_profile(ctx, &name, &e.to_string())),
            },
            Ok(None) => findings.push(broken_profile(ctx, &name, "there are no credentials")),
            // Through `broken_profile` like the other arms, so the recovery
            // hint is offered here too. This is the arm a corrupt credential
            // file lands in -- precisely where an intact last-known-good copy
            // beside it makes `ccred restore` a one-command fix -- and it was
            // the one arm that sent the user to log in again instead.
            Err(e) => findings.push(broken_profile(ctx, &name, &e.to_string())),
        }
    }

    if token_mode {
        bypassed(&mut findings[logins_from..]);
    }
    findings.extend(token_findings(ctx));

    findings.push(env_auth_finding());
    findings.push(claude_binary_finding());
    findings.push(permissions_finding(ctx));
    let this_exe = std::env::current_exe().ok();
    let schedule = schedule_finding(detect().status(), profile_count, this_exe.as_deref());
    let registered = schedule.severity != Severity::Error;
    findings.push(schedule);
    if let Some(f) = last_run_finding(
        super::refresh::read_last_run(ctx).ok().flatten(),
        registered,
        profile_count,
        now,
    ) {
        findings.push(f);
    }

    Ok(findings)
}

/// Tone down what is wrong with logins that a long-lived token bypasses.
///
/// An expired login under a token in force is a fact, not a fault: nothing
/// runs on it. Reported as an error it turned `doctor` red on every machine
/// set up exactly as intended, which teaches people to ignore red.
fn bypassed(findings: &mut [Finding]) {
    for f in findings {
        if f.severity != Severity::Ok {
            f.severity = Severity::Ok;
            let note = "not in use: a long-lived token is in force";
            f.detail = Some(match f.detail.take() {
                Some(d) => format!("{note}. {d}"),
                None => note.to_string(),
            });
        }
    }
}

/// The long-lived tokens: the one in force, and every one stored.
fn token_findings(ctx: &Ctx) -> Vec<Finding> {
    use super::token::InForce;
    use crate::token::TokenHealth;

    let mut out = Vec::new();
    let overview = super::token::overview(ctx);
    if let Some(why) = &overview.settings_error {
        out.push(Finding::error(
            "Claude Code's settings.json cannot be read",
            format!("{why}; whether a long-lived token is in force is unknown"),
        ));
    }
    if overview.in_force == InForce::Unknown {
        out.push(Finding::warn(
            "settings.json puts a long-lived token in force that ccred has not stored",
            concat!(
                "nothing warns before it runs out. `ccred token add <name>` and paste it ",
                "to manage it, or `ccred token off` to go back to the login"
            ),
        ));
    }
    for row in &overview.rows {
        let whose = row
            .account
            .as_deref()
            .map(|a| format!(" ({a})"))
            .unwrap_or_default();
        let what = if row.in_force {
            format!("long-lived token '{}'{whose} is in force", row.name)
        } else {
            format!("long-lived token '{}'{whose} is stored", row.name)
        };
        let renew = format!(
            "run `claude setup-token`, then `ccred token add {}`, and `ccred token push {}` to the other machines",
            row.name, row.name
        );
        out.push(match row.health {
            TokenHealth::Ok => Finding::ok(format!("{what}, {} days left", row.days_left)),
            TokenHealth::ExpiringSoon => Finding::warn(
                format!("{what} and runs out in {} days", row.days_left),
                renew,
            ),
            // Only an error when something runs on it.
            TokenHealth::Expired if row.in_force => {
                Finding::error(format!("{what} and has run out"), renew)
            }
            TokenHealth::Expired => Finding::warn(format!("{what} and has run out"), renew),
        });
    }
    out
}

/// Variables that make Claude Code authenticate from the environment and
/// ignore the credential file entirely.
const ENV_AUTH: &[&str] = &[
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    // Credentials a host process hands over, which Claude Code reads in
    // preference to its own store.
    "CLAUDE_CODE_HOST_CREDS_FILE",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
];

/// Is Claude Code likely logged in through something other than the file?
///
/// When one of these is set, Claude Code works perfectly while
/// `.credentials.json` sits untouched and ages out -- so this tool, which only
/// reads that file, reports an account as expired that the user is actively
/// using. The report is then correct about the file and wrong about the
/// situation, which is the most confusing thing it can be.
///
/// This checks the environment `ccred` was started from, which is normally
/// the same shell Claude Code was. Only the variable's *name* is ever
/// reported, never its value.
fn env_auth_finding() -> Finding {
    env_auth_finding_from(|k| std::env::var_os(k).is_some())
}

fn env_auth_finding_from(is_set: impl Fn(&str) -> bool) -> Finding {
    let set: Vec<&str> = ENV_AUTH.iter().copied().filter(|k| is_set(k)).collect();
    if set.is_empty() {
        Finding::ok("no credential override in this shell's environment")
    } else {
        Finding::warn(
            format!("Claude Code is authenticating from {}", set.join(", ")),
            "it ignores the credential file while that is set, so the file ages out \
             and the account shows as expired here even though Claude Code works. \
             ccred manages file-based logins only",
        )
    }
}

/// Is there a `claude` to refresh with?
///
/// Every scheduled run spawns it, and a schedule that cannot find it reports
/// exit 8 into a log nobody reads. Worse, an interactive shell finds it in
/// places a timer never looks -- anything a shell profile puts on PATH -- so
/// the failure is invisible from the terminal where someone would check.
fn claude_binary_finding() -> Finding {
    claude_binary_finding_from(
        crate::claude_cli::ClaudeCli::discover(None).map(|c| c.path().to_path_buf()),
    )
}

/// A warning rather than an error: switching profiles works perfectly well
/// without ever spawning `claude`, and an exotic install this cannot see is
/// not a broken machine. What it must not do is stay quiet.
fn claude_binary_finding_from(found: crate::Result<std::path::PathBuf>) -> Finding {
    match found {
        Ok(path) => Finding::ok(format!("claude found at {}", path.display())),
        Err(e) => Finding::warn(
            "no `claude` binary to refresh with",
            format!(
                concat!(
                    "{}. Switching still works; scheduled refreshes do nothing ",
                    "until it can be found, and stored profiles go stale"
                ),
                e
            ),
        ),
    }
}

/// Can anyone but the owner read the stored credentials?
///
/// The writer asks for 0600, but a mode is only what was requested: an
/// umask cannot loosen it, yet a file restored from a backup, copied with
/// `cp -p`, or synced from another machine can arrive wide open. Checking the
/// result costs a stat and turns an assumption into a fact.
///
/// On Windows there is no mode to read. The inherited DACL under a default
/// profile is already owner-plus-SYSTEM-plus-Administrators -- measured, see
/// `atomic::write_atomic` -- but this cannot confirm it without an ACL API,
/// so it says so rather than implying the check passed.
fn permissions_finding(ctx: &Ctx) -> Finding {
    #[cfg(not(unix))]
    {
        let _ = ctx;
        Finding::ok("credential file permissions: inherited (not checkable here)")
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut exposed = Vec::new();
        let mut checked = 0usize;
        let mut paths = vec![ctx.paths().claude_config_dir().join(".credentials.json")];
        if let Ok(names) = ctx.repo().list() {
            for n in names {
                // The last-known-good copy holds the same tokens as the store.
                for p in [
                    ctx.paths().profile_credentials(&n),
                    ctx.paths().profile_lkg(&n),
                ]
                .into_iter()
                .flatten()
                {
                    paths.push(p);
                }
            }
        }
        // So does every backup, which is also the file most likely to have
        // been copied somewhere and back.
        paths.extend(backup_files(&ctx.paths().backups_dir()));

        for path in paths {
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            checked += 1;
            let mode = meta.permissions().mode();
            if mode & 0o077 != 0 {
                exposed.push(format!("{} is {:o}", path.display(), mode & 0o777));
            }
        }

        if exposed.is_empty() {
            Finding::ok(format!(
                "credential file permissions: {checked} checked, none readable by anyone else"
            ))
        } else {
            Finding::error(
                "credentials are readable by other users",
                format!("{}; run `chmod 600` on each", exposed.join(", ")),
            )
        }
    }
}

/// Every credential backup under `dir`, at any depth.
#[cfg(unix)]
fn backup_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => pending.push(path),
                Ok(t)
                    if t.is_file()
                        && entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with("credentials.") =>
                {
                    found.push(path)
                }
                _ => {}
            }
        }
    }
    found
}

/// A profile that cannot be used, and whether there is a way back.
///
/// The last-known-good copy is written after every accepted store and was,
/// on one real machine, the only thing standing between a spawned `claude`
/// and a destroyed account. Reporting a broken profile without mentioning it
/// tells the user to log in again when they may not have to.
fn broken_profile(ctx: &Ctx, name: &ProfileName, why: &str) -> Finding {
    let recoverable = ctx.repo().last_known_good(name).ok().flatten().is_some();
    Finding::error(
        format!("profile '{name}' is unusable"),
        if recoverable {
            format!("{why}; a good earlier copy exists -- run `ccred restore {name}`")
        } else {
            format!("{why}; switch to it and run `claude auth login`, then `ccred save {name}`")
        },
    )
}

/// Is anything actually keeping the idle profiles alive?
///
/// Nothing else in this function notices when the answer is no. Every check
/// above reports on a profile as it stands today, so a machine with the
/// refresh schedule switched off passes them all and then quietly loses an
/// account a fortnight later. That is precisely the class of failure this
/// command exists to catch.
///
/// Severity tracks whether it matters rather than whether it is on: with a
/// single profile the live credentials are refreshed by Claude Code itself,
/// and a scheduler would have nothing to do.
///
/// The probe is a parameter rather than a call, so the policy can be tested
/// without a scheduler. Reading the host's real one from a test would make
/// the assertion depend on the machine running it.
/// Is the schedule that exists actually doing anything?
///
/// A registered timer that fires into a failure looks identical, from the
/// terminal, to one that works: the job prints into a log nobody opens, and
/// on Windows into nothing at all. Every silent failure this program has --
/// no `claude` to spawn, a profile that needs a login, a machine asleep at
/// the appointed hour -- ends here, as a run that did not happen or did not
/// go well.
fn last_run_finding(
    last: Option<crate::ops::refresh::LastRun>,
    registered: bool,
    profile_count: usize,
    now: i64,
) -> Option<Finding> {
    // Nothing to keep alive, or nothing to keep it alive with: the schedule
    // check above already says what there is to say.
    if !registered || profile_count < 2 {
        return None;
    }
    let Some(last) = last else {
        return Some(Finding::warn(
            "no refresh has run yet",
            "the schedule is registered; if this is not a fresh install, run `ccred refresh` once to see what it does",
        ));
    };

    // A run cannot have finished after now. When the record says otherwise,
    // this machine's clock was wrong at some point, and every interval
    // computed from it -- the schedule's own rate limit included -- is
    // guesswork until it is fixed.
    if last.finished_at_ms > now + 5 * 60 * 1000 {
        return Some(Finding::warn(
            "the last refresh is recorded in the future",
            "this machine's clock was wrong when it ran; `ccred refresh --force` ignores the timing gates until the record catches up",
        ));
    }

    // The gap between scheduled runs is at most four days, so a week without
    // one means they are not happening.
    const STALE_DAYS: i64 = 7;
    let days = (now - last.finished_at_ms).div_euclid(86_400_000);
    if days >= STALE_DAYS {
        return Some(Finding::warn(
            format!("the last refresh was {days} days ago"),
            "the schedule fires twice a week, so something is stopping it: `ccred log` shows what the last runs decided",
        ));
    }
    if last.needed_attention {
        return Some(Finding::warn(
            "the last refresh needed attention",
            "`ccred log` names the profile; `ccred refresh` runs it again now",
        ));
    }
    Some(Finding::ok(format!(
        "last refresh {}, nothing needed attention",
        how_long_ago(now - last.finished_at_ms)
    )))
}

/// "19 hours ago", not "today".
///
/// A run at nine in the evening is not "today" at eight the next morning,
/// and day counts said it was: the two are nineteen hours and a date apart.
/// Below a day this counts hours, which is the unit a person checking on a
/// twice-weekly job is thinking in.
fn how_long_ago(elapsed_ms: i64) -> String {
    const HOUR_MS: i64 = 3_600_000;
    let hours = elapsed_ms.div_euclid(HOUR_MS);
    match hours {
        ..=0 => "less than an hour ago".to_string(),
        1 => "1 hour ago".to_string(),
        2..=23 => format!("{hours} hours ago"),
        _ => match elapsed_ms.div_euclid(86_400_000) {
            1 => "1 day ago".to_string(),
            days => format!("{days} days ago"),
        },
    }
}

fn schedule_finding(
    status: crate::Result<State>,
    profile_count: usize,
    this_exe: Option<&std::path::Path>,
) -> Finding {
    let state = match status {
        Ok(state) => state,
        // Not being able to ask is itself worth reporting: it leaves the same
        // observable state as "installed but never fires".
        Err(e) => {
            return Finding::warn(
                "could not query the refresh schedule",
                format!("{e}; check it by hand with `ccred schedule status`"),
            );
        }
    };

    match state {
        // First: the scheduler still reports a next run for a job whose
        // binary has gone, so every other check would call it healthy.
        State::Installed(Health {
            command: Some(command),
            ..
        }) if !command.exists() => Finding::error(
            "the refresh schedule starts a binary that no longer exists",
            format!(
                "{} is gone; run `ccred schedule install` again to point it at this one",
                command.display()
            ),
        ),
        State::Installed(h) if h.next_run.is_none() => Finding::error(
            "the refresh schedule is registered but will never run",
            "reinstall it with `ccred schedule install`, which verifies the next run".to_string(),
        ),
        State::Installed(h) if !h.enabled => Finding::warn(
            "the refresh schedule is installed but disabled",
            "profiles will go stale until it is enabled again".to_string(),
        ),
        // Found on a real machine: the schedule still ran a copy installed
        // months earlier, from before the fixes for losing credentials, while
        // every command typed by hand ran the new one. Nothing looked wrong.
        State::Installed(Health {
            command: Some(command),
            ..
        }) if this_exe.is_some_and(|me| !crate::paths::same_file(&command, me)) => Finding::warn(
            "the refresh schedule runs a different copy of ccred",
            format!(
                concat!(
                    "{} runs on schedule, not this one; ",
                    "run `ccred schedule install` from the copy you use"
                ),
                command.display()
            ),
        ),
        State::Installed(h) => {
            // Running only while signed in is the normal outcome of a
            // non-elevated install. It is worth stating once, not worth
            // colouring the whole report yellow for ever.
            let signed_in_only = h
                .warnings
                .iter()
                .any(|w| matches!(w, Warning::RunsOnlyWhenSignedIn));
            let blocking = h
                .warnings
                .iter()
                .find(|w| !matches!(w, Warning::RunsOnlyWhenSignedIn));

            match blocking {
                Some(w) => Finding::warn(
                    "the refresh schedule may not fire",
                    format!("{w}; see `ccred schedule status`"),
                ),
                None => Finding::ok(format!(
                    "refresh scheduled, next run {}{}",
                    h.next_run.as_deref().unwrap_or("unknown"),
                    if signed_in_only {
                        " (while you are signed in)"
                    } else {
                        ""
                    }
                )),
            }
        }
        State::NotInstalled if profile_count > 1 => Finding::warn(
            "nothing is refreshing the profiles you are not using",
            "an idle profile's refresh token expires and then needs a manual login; \
             run `ccred schedule install`"
                .to_string(),
        ),
        State::NotInstalled => {
            Finding::ok("no refresh schedule, and with one profile nothing goes stale".to_string())
        }
        State::Unsupported { reason, remedy } => Finding::warn(
            "no refresh schedule is possible here",
            match remedy {
                Some(r) => format!("{reason}; {r}"),
                None => reason,
            },
        ),
    }
}

/// The worst severity present, for the exit code.
pub fn worst(findings: &[Finding]) -> Severity {
    if findings.iter().any(|f| f.severity == Severity::Error) {
        Severity::Error
    } else if findings.iter().any(|f| f.severity == Severity::Warn) {
        Severity::Warn
    } else {
        Severity::Ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::CcredError;

    fn health(enabled: bool, next_run: Option<&str>) -> Health {
        Health {
            enabled,
            next_run: next_run.map(str::to_string),
            last_run: None,
            command: None,
            warnings: Vec::new(),
        }
    }

    /// The gap this check was added to close: every other finding reports on
    /// a profile as it stands today, so a machine with no refresh schedule
    /// passed `doctor` cleanly and then lost the idle account a fortnight
    /// later. Two profiles and no schedule must not be reported as healthy.
    #[test]
    fn an_idle_profile_with_nothing_refreshing_it_is_a_warning() {
        let f = schedule_finding(Ok(State::NotInstalled), 2, None);
        assert_eq!(f.severity, Severity::Warn, "{f:?}");
        assert!(f.detail.unwrap().contains("ccred schedule install"));
    }

    #[test]
    fn one_profile_needs_no_schedule() {
        // Claude Code refreshes the credentials it is actually using, so a
        // single profile cannot go stale and a warning would be noise.
        assert_eq!(
            schedule_finding(Ok(State::NotInstalled), 1, None).severity,
            Severity::Ok
        );
    }

    /// `install_checked` already refuses to register a job with no next run,
    /// but one can stop firing later -- a disabled timer, a deleted binary.
    #[test]
    fn registered_but_never_firing_is_an_error_not_a_warning() {
        let f = schedule_finding(Ok(State::Installed(health(true, None))), 2, None);
        assert_eq!(f.severity, Severity::Error, "{f:?}");
    }

    #[test]
    fn a_working_schedule_reports_when_it_next_runs() {
        let f = schedule_finding(
            Ok(State::Installed(health(true, Some("Fri 03:00")))),
            2,
            None,
        );
        assert_eq!(f.severity, Severity::Ok);
        assert!(f.title.contains("Fri 03:00"), "{f:?}");
    }

    /// The shape a package upgrade leaves behind: the job still reports a
    /// next run, and the binary it names has moved.
    #[test]
    fn a_schedule_whose_binary_has_gone_is_an_error() {
        let gone = Health {
            command: Some("/nonexistent/ccred".into()),
            ..health(true, Some("Fri 03:00"))
        };
        let f = schedule_finding(Ok(State::Installed(gone)), 2, None);
        assert_eq!(f.severity, Severity::Error, "{f:?}");
        assert!(f.detail.unwrap().contains("/nonexistent/ccred"));

        let present = Health {
            command: Some(std::env::current_exe().unwrap()),
            ..health(true, Some("Fri 03:00"))
        };
        let here = std::env::current_exe().unwrap();
        let f = schedule_finding(Ok(State::Installed(present)), 2, Some(&here));
        assert_eq!(f.severity, Severity::Ok, "{f:?}");
    }

    #[test]
    fn a_schedule_that_runs_another_copy_is_a_warning() {
        let here = std::env::current_exe().unwrap();
        // Exists, and is not this binary.
        let other = here.parent().unwrap().to_path_buf();
        let elsewhere = Health {
            command: Some(other.clone()),
            ..health(true, Some("Fri 03:00"))
        };
        let f = schedule_finding(Ok(State::Installed(elsewhere)), 2, Some(&here));
        assert_eq!(f.severity, Severity::Warn, "{f:?}");
        assert!(f.detail.unwrap().contains(&other.display().to_string()));
    }

    #[test]
    fn a_disabled_schedule_is_not_reported_as_working() {
        let f = schedule_finding(
            Ok(State::Installed(health(false, Some("Fri 03:00")))),
            2,
            None,
        );
        assert_eq!(f.severity, Severity::Warn, "{f:?}");
    }

    /// Failing to ask must not read as "nothing is wrong".
    #[test]
    fn an_unanswerable_probe_is_reported_rather_than_swallowed() {
        let f = schedule_finding(Err(CcredError::Schedule("no session bus".into())), 2, None);
        assert_eq!(f.severity, Severity::Warn, "{f:?}");
        assert!(f.detail.unwrap().contains("no session bus"));
    }

    /// A login held in the environment makes Claude Code ignore the file, so
    /// the file ages out while the account works -- and this tool, which reads
    /// only the file, reports it expired. That has to be said, by name only.
    fn ran(days_ago: i64, needed_attention: bool) -> crate::ops::refresh::LastRun {
        crate::ops::refresh::LastRun {
            finished_at_ms: 1_800_000_000_000 - days_ago * 86_400_000,
            status: "ran".into(),
            needed_attention,
        }
    }

    /// A timer firing into a failure looks exactly like one that works, from
    /// the terminal. This is the check that tells them apart.
    #[test]
    fn a_schedule_that_never_runs_is_not_reported_as_healthy() {
        let now = 1_800_000_000_000;

        // Nothing registered, or nothing to keep alive: the schedule check
        // above has already said what there is to say.
        assert!(last_run_finding(None, false, 2, now).is_none());
        assert!(last_run_finding(None, true, 1, now).is_none());

        let f = last_run_finding(None, true, 2, now).unwrap();
        assert_eq!(f.severity, Severity::Warn, "{f:?}");
        assert!(f.title.contains("no refresh has run"), "{f:?}");

        // Runs are at most four days apart, so a week is a schedule that is
        // not firing -- a laptop asleep at the appointed hour, or a job that
        // dies before it can record anything.
        let f = last_run_finding(Some(ran(9, false)), true, 2, now).unwrap();
        assert_eq!(f.severity, Severity::Warn, "{f:?}");
        assert!(f.title.contains("9 days ago"), "{f:?}");

        let f = last_run_finding(Some(ran(1, true)), true, 2, now).unwrap();
        assert_eq!(f.severity, Severity::Warn, "{f:?}");
        assert!(f.title.contains("needed attention"), "{f:?}");

        let f = last_run_finding(Some(ran(0, false)), true, 2, now).unwrap();
        assert_eq!(f.severity, Severity::Ok, "{f:?}");
        assert!(f.title.contains("less than an hour"), "{f:?}");

        // Nineteen hours ago is yesterday evening, which day counts called
        // "today" -- the machine this was found on had run at nine and was
        // asked at eight the next morning.
        assert_eq!(how_long_ago(19 * 3_600_000), "19 hours ago");
        assert_eq!(how_long_ago(3_600_000), "1 hour ago");
        assert_eq!(how_long_ago(25 * 3_600_000), "1 day ago");
        assert_eq!(how_long_ago(50 * 3_600_000), "2 days ago");
        assert_eq!(how_long_ago(-5), "less than an hour ago");

        // A run that finished after now is a clock, not a schedule. Left
        // unsaid, every interval computed from it is quietly wrong -- the
        // rate limit that decides whether the next run happens included.
        let f = last_run_finding(Some(ran(-400, false)), true, 2, now).unwrap();
        assert_eq!(f.severity, Severity::Warn, "{f:?}");
        assert!(f.title.contains("in the future"), "{f:?}");
    }

    /// Every scheduled run spawns `claude`, and the reason it cannot be found
    /// is usually a PATH a timer never sees. A warning, not an error: nothing
    /// about switching profiles needs it.
    #[test]
    fn a_missing_claude_is_a_warning_with_the_reason_in_it() {
        let f = claude_binary_finding_from(Ok(std::path::PathBuf::from("/opt/claude/claude")));
        assert_eq!(f.severity, Severity::Ok, "{f:?}");
        assert!(f.title.contains("/opt/claude/claude"), "{f:?}");

        let f = claude_binary_finding_from(Err(crate::CcredError::ClaudeMissing(
            "cannot find the `claude` binary".into(),
        )));
        assert_eq!(f.severity, Severity::Warn, "{f:?}");
        let detail = f.detail.clone().unwrap_or_default();
        assert!(detail.contains("cannot find"), "{f:?}");
        assert!(detail.contains("Switching still works"), "{f:?}");
    }

    #[test]
    fn a_login_held_in_the_environment_is_named_but_not_revealed() {
        let f = env_auth_finding_from(|k| k == "CLAUDE_CODE_OAUTH_TOKEN");
        assert_eq!(f.severity, Severity::Warn, "{f:?}");
        assert!(f.title.contains("CLAUDE_CODE_OAUTH_TOKEN"), "{f:?}");

        // A file of credentials handed over by a host process is the same
        // situation: Claude Code reads it and leaves the file this manages
        // to age out.
        let host = env_auth_finding_from(|k| k == "CLAUDE_CODE_HOST_CREDS_FILE");
        assert_eq!(host.severity, Severity::Warn, "{host:?}");
        assert!(
            host.title.contains("CLAUDE_CODE_HOST_CREDS_FILE"),
            "{host:?}"
        );

        let clean = env_auth_finding_from(|_| false);
        assert_eq!(clean.severity, Severity::Ok);
    }

    /// Every variable that makes Claude Code authenticate as something else
    /// is also kept out of a spawned probe: a probe that inherited one would
    /// rotate nothing of the profile's, and report success for it.
    #[test]
    fn what_doctor_warns_about_is_what_a_probe_is_not_given() {
        for key in ENV_AUTH {
            assert!(
                crate::store::resolve::SCRUBBED_ENV.contains(key),
                "{key} is reported but not scrubbed"
            );
        }
    }
}
