//! Long-lived tokens from `claude setup-token`.
//!
//! # Why they exist here
//!
//! A login made with `/login` has a deadline fixed when it is made -- about
//! thirty days, measured: a login on 2026-12-05 reported `loginExpiresAt`
//! 2027-01-04 -- and `refresh` can keep its tokens rotating but never move
//! that deadline (see `ops::refresh`). Its refresh token is also single-use,
//! so one login cannot serve two machines: the first to refresh signs the
//! other out. Someone with two accounts on four machines logs in eight times
//! a month.
//!
//! `claude setup-token` issues an OAuth token that lasts a year and has no
//! refresh token. Nothing rotates, so the same token works on every machine at
//! once, and one login a year per account is the whole cost. What it does not
//! do, per Claude Code's documentation: Remote Control sessions and fetching
//! claude.ai connectors. Everything that runs on the subscription -- the CLI,
//! the agents, `-p` -- works.
//!
//! # What is stored
//!
//! `~/.ccred/tokens/<name>/token.json`, private like every credential here.
//! The token itself is a [`Secret`]: it reaches `settings.json` and the stdin
//! of `ssh` through serde, which writes it without a call to `expose`, and it
//! reaches nothing else.

use serde::{Deserialize, Serialize};

use crate::atomic::write_atomic;
use crate::error::CcredError;
use crate::paths::Paths;
use crate::redact::Secret;
use crate::validate::{ProfileName, validate_profile_name, validate_token};

/// How long `claude setup-token` says its token lasts.
pub const LIFETIME_DAYS: i64 = 365;

/// Start saying so this many days before a token runs out.
///
/// A month, not the five days a login gets: renewing means a browser and
/// then every machine the token is on, and a reminder that arrives the week
/// before a holiday is one that gets acted on after it.
pub const WARN_DAYS: i64 = 30;

const DAY_MS: i64 = 86_400_000;

/// One stored token and what is known about it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenRecord {
    #[serde(default = "record_version")]
    pub version: u32,
    pub token: Secret,
    /// Whose it is, as far as anyone said. Claude Code cannot be asked
    /// without putting the token in a spawned process's environment, which
    /// this project does not do (see CLAUDE.md), so it is what the person
    /// gave, or the account of the login profile with the same name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub added_at_ms: i64,
    /// Counted from when it was added, which is no later than when it was
    /// issued, so the warning comes early rather than late.
    pub expires_at_ms: i64,
}

fn record_version() -> u32 {
    1
}

/// How a token stands against the clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenHealth {
    Ok,
    ExpiringSoon,
    Expired,
}

impl TokenHealth {
    pub fn at(expires_at_ms: i64, now_ms: i64) -> Self {
        if expires_at_ms <= now_ms {
            TokenHealth::Expired
        } else if expires_at_ms - now_ms < WARN_DAYS * DAY_MS {
            TokenHealth::ExpiringSoon
        } else {
            TokenHealth::Ok
        }
    }

    /// Something a person has to do something about.
    pub fn needs_attention(self) -> bool {
        !matches!(self, TokenHealth::Ok)
    }
}

impl TokenRecord {
    pub fn new(token: Secret, account: Option<String>, now_ms: i64, lifetime_days: i64) -> Self {
        TokenRecord {
            version: record_version(),
            token,
            account,
            added_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(lifetime_days.saturating_mul(DAY_MS)),
        }
    }

    pub fn health(&self, now_ms: i64) -> TokenHealth {
        TokenHealth::at(self.expires_at_ms, now_ms)
    }

    pub fn days_left(&self, now_ms: i64) -> i64 {
        crate::ops::days_until(self.expires_at_ms, now_ms)
    }
}

/// Read what was pasted or piped in.
///
/// Two shapes: the bare token `claude setup-token` prints, or a whole record
/// as `ccred token push` sends it, which keeps the date it was first added so
/// a copy on another machine warns on the same day as the original.
pub fn parse_input(text: &str, now_ms: i64, lifetime_days: i64) -> crate::Result<TokenRecord> {
    let trimmed = text.trim();
    let record = if trimmed.starts_with('{') {
        serde_json::from_str::<TokenRecord>(trimmed).map_err(|source| CcredError::Json {
            path: std::path::PathBuf::from("<stdin>"),
            source,
        })?
    } else {
        TokenRecord::new(Secret::new(trimmed), None, now_ms, lifetime_days)
    };
    // The same gate as every other credential, blankness first.
    validate_token("token", Some(&record.token))?;
    if record.expires_at_ms <= record.added_at_ms {
        return Err(CcredError::UnsafeWrite(
            "the token's expiry is not after the time it was added".into(),
        ));
    }
    Ok(record)
}

/// Every stored token's name, sorted. A directory that is not a valid name
/// or holds no token is not a token.
pub fn list(paths: &Paths) -> crate::Result<Vec<ProfileName>> {
    let dir = paths.tokens_dir();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(CcredError::Io { path: dir, source }),
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = validate_profile_name(&entry.file_name().to_string_lossy()) else {
            continue;
        };
        if paths.token_file(&name).is_ok_and(|p| p.is_file()) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

pub fn load(paths: &Paths, name: &ProfileName) -> crate::Result<Option<TokenRecord>> {
    let path = paths.token_file(name)?;
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(CcredError::Io { path, source }),
    };
    serde_json::from_slice(&raw)
        .map(Some)
        .map_err(|source| CcredError::Json { path, source })
}

pub fn save(paths: &Paths, name: &ProfileName, record: &TokenRecord) -> crate::Result<()> {
    let path = paths.token_file(name)?;
    let bytes = serde_json::to_vec_pretty(record).map_err(|source| CcredError::Json {
        path: path.clone(),
        source,
    })?;
    write_atomic(&path, &bytes, true)
}

/// Delete one. Returns whether there was anything to delete.
pub fn remove(paths: &Paths, name: &ProfileName) -> crate::Result<bool> {
    let dir = paths.token_dir(name)?;
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(CcredError::Io { path: dir, source }),
    }
}

/// The stored token whose value is `token`, if one is.
pub fn find(paths: &Paths, token: &Secret) -> Option<ProfileName> {
    list(paths)
        .unwrap_or_default()
        .into_iter()
        .find(|name| matches!(load(paths, name), Ok(Some(r)) if &r.token == token))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_788_000_000_000;
    const TOKEN: &str = "sk-ant-oat01-TOKENSENTINEL0000000000000000000000000000000";

    #[test]
    fn a_bare_token_gets_a_year_from_now() {
        let r = parse_input(&format!("  {TOKEN}\n"), NOW, LIFETIME_DAYS).unwrap();
        assert_eq!(r.token, Secret::new(TOKEN));
        assert_eq!(r.added_at_ms, NOW);
        assert_eq!(r.expires_at_ms, NOW + 365 * DAY_MS);
        assert_eq!(r.days_left(NOW), 365);
    }

    #[test]
    fn a_pushed_record_keeps_its_own_dates() {
        let sent = TokenRecord::new(Secret::new(TOKEN), Some("a@b".into()), NOW - DAY_MS, 365);
        let json = serde_json::to_string(&sent).unwrap();
        let r = parse_input(&json, NOW, LIFETIME_DAYS).unwrap();
        assert_eq!(r.added_at_ms, NOW - DAY_MS);
        assert_eq!(r.expires_at_ms, sent.expires_at_ms);
        assert_eq!(r.account.as_deref(), Some("a@b"));
    }

    #[test]
    fn blank_and_bogus_input_is_refused() {
        for bad in ["", "   \n", "null", "not-a-token", "sk-ant-oat01-short"] {
            assert!(
                parse_input(bad, NOW, LIFETIME_DAYS).is_err(),
                "{bad:?} was accepted"
            );
        }
        // A record whose token is blank is the same trap in a JSON coat.
        let blank = r#"{"token":"","added_at_ms":1,"expires_at_ms":2}"#;
        assert!(parse_input(blank, NOW, LIFETIME_DAYS).is_err());
    }

    #[test]
    fn health_turns_at_thirty_days_and_at_the_deadline() {
        let exp = NOW + 40 * DAY_MS;
        assert_eq!(TokenHealth::at(exp, NOW), TokenHealth::Ok);
        assert_eq!(
            TokenHealth::at(exp, exp - 29 * DAY_MS),
            TokenHealth::ExpiringSoon
        );
        assert_eq!(TokenHealth::at(exp, exp), TokenHealth::Expired);
        assert!(!TokenHealth::Ok.needs_attention());
        assert!(TokenHealth::ExpiringSoon.needs_attention());
    }

    #[test]
    fn store_list_find_and_remove() {
        let home = tempfile::TempDir::new().unwrap();
        let paths = Paths::with_overrides(home.path().to_path_buf(), None, None);
        let name = validate_profile_name("karel").unwrap();
        assert!(list(&paths).unwrap().is_empty());

        let rec = TokenRecord::new(Secret::new(TOKEN), None, NOW, 365);
        save(&paths, &name, &rec).unwrap();
        assert_eq!(list(&paths).unwrap(), vec![name.clone()]);
        assert_eq!(find(&paths, &Secret::new(TOKEN)), Some(name.clone()));
        assert_eq!(load(&paths, &name).unwrap().unwrap().token, rec.token);

        assert!(remove(&paths, &name).unwrap());
        assert!(!remove(&paths, &name).unwrap());
        assert!(list(&paths).unwrap().is_empty());
    }

    #[test]
    fn debug_of_a_record_leaks_nothing() {
        let rec = TokenRecord::new(Secret::new(TOKEN), None, NOW, 365);
        assert!(!format!("{rec:?}").contains("TOKENSENTINEL"));
    }
}
