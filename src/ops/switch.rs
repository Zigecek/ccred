//! Switching the active account.
//!
//! The ordering below is not arbitrary. Credentials are written before the
//! account identity in `.claude.json`, because `oauthAccount` is a cache that
//! Claude Code refetches: a window where the credentials say B but the
//! identity still says A is cosmetic and self-heals. The reverse -- showing
//! account B while acting as account A -- would be actively misleading.
//!
//! Claude Desktop is not looked at here. It logs in separately, its login
//! is switched by name (`work-desktop`, see `ops::desktop`), and a running
//! Desktop is no reason to refuse Claude Code its switch.

use std::time::Duration;

use serde::Serialize;

use super::Ctx;
use crate::error::CcredError;
use crate::journal::{Recovery, SwitchJournal, SwitchPhase};
use crate::model::ClaudeJsonDoc;
use crate::proc::running_sessions;
use crate::store::{CredentialStore, now_ms};
use crate::validate::{ProfileName, validate_credentials, validate_profile_name};

/// How long to wait for the credential store lock.
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize)]
pub enum OutgoingSync {
    /// No profile was active, so there was nothing to preserve.
    NothingActive,
    Synced(String),
    /// Deliberately not synced. The reason is always worth showing.
    Skipped {
        profile: String,
        reason: String,
        /// Where the live credentials were copied before being overwritten.
        /// `None` means there was nothing usable to keep.
        #[serde(skip_serializing_if = "Option::is_none")]
        backup: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct SwitchReport {
    pub from: Option<String>,
    pub to: String,
    pub account: String,
    pub outgoing: OutgoingSync,
    pub identity_restored: bool,
    /// Set when an interrupted earlier switch was healed first.
    pub recovered: Option<String>,
    pub warnings: Vec<String>,
    /// Store-backed sessions that were live: only ever non-empty under
    /// `--force`, and each of them still holds the account switched away
    /// from.
    pub claude_running: Vec<u32>,
    /// Claude Desktop sessions that were live. They stay on the Desktop's
    /// own account; the switch does not reach them.
    pub desktop_sessions: Vec<u32>,
}

pub fn switch(ctx: &Ctx, target: &ProfileName, force: bool) -> crate::Result<SwitchReport> {
    let target = &ctx.repo().canonical_name(target);
    let mut warnings = Vec::new();

    // Held from before recovery to the end. A journal left by a crash and a
    // journal belonging to a switch that is still running look the same from
    // outside; only the lock tells them apart.
    let _profiles = ctx.lock_profiles(LOCK_TIMEOUT)?;
    let live = ctx.live_store();
    let _guard = live.lock(LOCK_TIMEOUT)?;
    let recovered = recover_locked(ctx, &mut warnings)?;

    if !ctx.repo().exists(target)? {
        return Err(CcredError::ProfileNotFound(target.as_str().to_string()));
    }

    // Preflight the target BEFORE touching anything. A profile that cannot be
    // switched to must not cost us the live state on the way to finding out.
    let target_store = ctx.repo().store(target)?;
    let Some(target_loaded) = target_store.load()? else {
        return Err(CcredError::UnsafeWrite(format!(
            "profile '{target}' has no stored credentials"
        )));
    };
    let now = now_ms();
    let health = validate_credentials(&target_loaded.creds.oauth, now)?;
    if health.refresh_expired {
        return Err(CcredError::UnsafeWrite(format!(
            "profile '{target}' has an expired refresh token; run `claude auth login` \
             and then `ccred save {target}`"
        )));
    }

    // Only the store-backed sessions matter here. A Claude Desktop session
    // runs on the Desktop's own token and never writes the file, so it is
    // reported but does not refuse; see `proc` for why that distinction is
    // worth making.
    let sessions = running_sessions(ctx.paths().claude_config_dir());
    if !sessions.store.is_empty() && !force {
        return Err(CcredError::UnsafeWrite(format!(
            "Claude Code is running (pid {:?}); it would write the old account's \
             refreshed token into the new profile's file. Quit it, or pass --force",
            sessions.store
        )));
    }

    // A pointer too damaged to read is not a reason to refuse: this command
    // writes a new one at the end, so it is also the repair. What it costs is
    // knowing which profile to mirror into, and the backup below covers that.
    let from = match ctx.repo().active() {
        Ok(a) => a,
        Err(e) => {
            warnings.push(format!("{e}; this switch writes a new one"));
            None
        }
    };
    let journal_path = ctx.paths().switch_journal();
    let mut journal = SwitchJournal::new(
        from.as_ref().map(|n| n.as_str().to_string()),
        target.as_str().to_string(),
        now,
    );
    journal.save(&journal_path)?;

    let mut outgoing = sync_outgoing(ctx, from.as_ref())?;

    // The mirror above is skipped precisely when the live account is not the
    // one the pointer names -- which is the case where those credentials are
    // stored nowhere else. The next line destroys them, so copy them aside
    // first. This is the step whose absence made `switch` able to lose an
    // account outright.
    if let OutgoingSync::Skipped { backup, .. } = &mut outgoing {
        *backup = ctx
            .repo()
            .backup_orphaned_live(&live, &ctx.live_account().identity)?
            .map(|p| p.display().to_string());
    } else if matches!(outgoing, OutgoingSync::NothingActive) {
        // Nothing was mirrored, because nothing claimed to be active. If no
        // profile holds these tokens either, this is the last moment they
        // exist -- the same loss the branch above exists to prevent, reached
        // by a pointer that was missing rather than wrong.
        if let Some(path) = backup_unclaimed_live(ctx, &live)? {
            warnings.push(format!(
                "the credentials that were live are not in any profile; copied to {path}"
            ));
        }
    }
    journal.advance(&journal_path, SwitchPhase::OutgoingSynced)?;

    // A deliberate account change, so the monotonic window rule is skipped.
    live.replace(&target_loaded.creds)?;
    journal.advance(&journal_path, SwitchPhase::LiveCredsWritten)?;

    let identity_restored = restore_identity(ctx, target, &mut warnings)?;
    journal.advance(&journal_path, SwitchPhase::LiveIdentityWritten)?;

    ctx.repo().set_active(target)?;
    journal.advance(&journal_path, SwitchPhase::PointerUpdated)?;
    SwitchJournal::clear(&journal_path)?;
    // The live store now holds exactly the target's stored credentials and
    // `.claude.json` names its account: whatever was unsettled, is not.
    SwitchJournal::clear_unsettled(&ctx.paths().unsettled_switch())?;

    let account = ctx
        .repo()
        .meta(target)?
        .map(|m| m.account.label())
        .unwrap_or_else(|| "<unknown account>".into());

    // The switch is real and the login moved, but nothing will run on it
    // while a token outranks it -- which, unsaid, reads as a switch that
    // did not work.
    if super::token::token_mode(ctx) {
        warnings.push(
            concat!(
                "a long-lived token in settings.json is what Claude Code uses here, not ",
                "this login; `ccred token use <name>` switches that, `ccred token off` ",
                "goes back to logins"
            )
            .to_string(),
        );
    }

    Ok(SwitchReport {
        from: from.map(|n| n.as_str().to_string()),
        to: target.as_str().to_string(),
        account,
        outgoing,
        identity_restored,
        recovered,
        warnings,
        claude_running: sessions.store,
        desktop_sessions: sessions.desktop,
    })
}

/// Mirror the live credentials into the profile we are leaving.
///
/// This is the step that preserves a freshly refreshed token: until it runs,
/// the outgoing account's newest credentials exist only in the live file, and
/// the next write would replace them.
///
/// An account mismatch here is NOT a failure. It means the pointer disagrees
/// with who is really logged in -- exactly the situation a switch is being
/// used to fix -- and syncing anyway would store the wrong account's
/// credentials into the profile.
fn sync_outgoing(ctx: &Ctx, from: Option<&ProfileName>) -> crate::Result<OutgoingSync> {
    let Some(from) = from else {
        return Ok(OutgoingSync::NothingActive);
    };
    if SwitchJournal::unsettled(&ctx.paths().unsettled_switch()).is_some() {
        return Ok(OutgoingSync::Skipped {
            profile: from.as_str().to_string(),
            reason: concat!(
                "an interrupted switch could not be read, so the live credentials ",
                "may belong to another account"
            )
            .into(),
            backup: None,
        });
    }
    if !ctx.repo().exists(from)? {
        return Ok(OutgoingSync::Skipped {
            profile: from.as_str().to_string(),
            reason: "the profile no longer exists".into(),
            backup: None,
        });
    }

    let account = ctx.live_account();
    match ctx.repo().save_from(from, &ctx.live_store(), &account) {
        Ok(_) => Ok(OutgoingSync::Synced(from.as_str().to_string())),
        // A lock is the one failure worth waiting out: the profile is fine
        // and someone else is mid-write, so exit 6 and let a retry do it.
        Err(e @ CcredError::Busy(_)) => Err(e),
        // Everything else means this profile cannot take the live
        // credentials -- a refused mirror, a file that will not parse, one
        // that has been replaced by a directory. None of those is a reason to
        // strand someone on a profile they are trying to leave, and the
        // caller copies the live credentials aside before overwriting them,
        // which is the loss that mattered.
        Err(e) => Ok(OutgoingSync::Skipped {
            profile: from.as_str().to_string(),
            reason: e.to_string(),
            backup: None,
        }),
    }
}

/// Copy the live credentials aside when no profile holds them.
///
/// Checked by refresh token rather than by name: that is what says whose
/// credentials these are, and the pointer is exactly what is not trusted here.
fn backup_unclaimed_live(
    ctx: &Ctx,
    live: &dyn crate::store::CredentialStore,
) -> crate::Result<Option<String>> {
    let Ok(Some(loaded)) = live.load() else {
        return Ok(None); // logged out, or unreadable: nothing to keep
    };
    if !ctx
        .repo()
        .holders_of(&loaded.creds.oauth.refresh_token)
        .is_empty()
    {
        return Ok(None); // already stored under some profile
    }
    Ok(ctx
        .repo()
        .backup_orphaned_live(live, &ctx.live_account().identity)?
        .map(|p| p.display().to_string()))
}

/// Put the target profile's `oauthAccount` blob back into `.claude.json`.
fn restore_identity(
    ctx: &Ctx,
    target: &ProfileName,
    warnings: &mut Vec<String>,
) -> crate::Result<bool> {
    // A blob that cannot be read is treated as one that is not there. It is a
    // cached copy of what Claude Code refetches on next start, while the
    // credentials -- the part that cannot be refetched -- are already the
    // target's by the time this runs. Raising here would leave the switch
    // half-applied and stop every later `save` and `switch`, since both
    // replay the journal first.
    let blob = match ctx.repo().oauth_account(target) {
        Ok(Some(blob)) => blob,
        Ok(None) => {
            warnings.push(format!(
                "profile '{target}' has no stored account details; Claude Code will \
                 refetch them on next start"
            ));
            return Ok(false);
        }
        Err(e) => {
            warnings.push(format!(
                "profile '{target}' has account details that cannot be read ({e}); \
                 Claude Code will refetch them on next start"
            ));
            return Ok(false);
        }
    };
    let config_path = ctx.paths().claude_config_file();
    let mut doc = match ClaudeJsonDoc::load(config_path) {
        Ok(d) => d,
        Err(e) => {
            warnings.push(format!("could not update {}: {e}", config_path.display()));
            return Ok(false);
        }
    };
    // Warned about, not raised, and for the same reason the load above is:
    // by the time this runs the live credentials are already the target's,
    // so failing here leaves the switch half-applied *and* stops every later
    // `save` and `switch`, since both replay the journal first. A stale
    // account name is a mismatch `current` and `doctor` both report, and the
    // next successful switch or save fixes it.
    if let Err(e) = doc
        .set_oauth_account(blob)
        .and_then(|()| doc.save_atomic(config_path))
    {
        warnings.push(format!(
            "could not update {}: {e}; `ccred doctor` says how it looks now",
            config_path.display()
        ));
        return Ok(false);
    }
    Ok(true)
}

/// Heal an interrupted switch, for a caller that holds the live lock.
///
/// Only ever under that lock, which `switch` holds for its whole run. A
/// journal is also what a switch *in progress* looks like, and "healing" one
/// of those from outside rolled the pointer back underneath a switch that was
/// about to write it -- leaving the pointer naming one account and the live
/// credentials another.
pub(crate) fn recover_locked(
    ctx: &Ctx,
    warnings: &mut Vec<String>,
) -> crate::Result<Option<String>> {
    let path = ctx.paths().switch_journal();
    // Read under the lock: the switch that held it may have finished and
    // cleared its journal while we waited.
    let journal = match SwitchJournal::load(&path) {
        Ok(Some(journal)) => journal,
        Ok(None) => return Ok(None),
        Err(CcredError::Json { .. }) => {
            // Moved aside so the next attempt is not refused for ever -- but
            // this one stops. The journal described a switch that may have
            // replaced the live credentials without updating the account
            // `.claude.json` names, and carrying on would trust that name.
            let aside = SwitchJournal::set_aside(&path, now_ms())?;
            SwitchJournal::mark_unsettled(&ctx.paths().unsettled_switch(), &aside)?;
            return Err(CcredError::UnsafeWrite(format!(
                concat!(
                    "an interrupted switch left a journal that cannot be read; it was moved ",
                    "to {}. Check that `ccred current` shows the account you expect ",
                    "(log in again if not), then run the command again"
                ),
                aside.display()
            )));
        }
        Err(e) => return Err(e),
    };

    let summary = match journal.recovery() {
        Recovery::RollBackTo(from) => {
            // Live was never modified, so the pointer is the only thing that
            // can be wrong.
            match from {
                Some(name) => {
                    let name = validate_profile_name(&name)?;
                    ctx.repo().set_active(&name)?;
                    format!("rolled an interrupted switch back to '{name}'")
                }
                None => "discarded an interrupted switch that had no previous profile".to_string(),
            }
        }
        Recovery::CompleteForward(to) => {
            let name = validate_profile_name(&to)?;
            let restored = restore_identity(ctx, &name, warnings)?;
            ctx.repo().set_active(&name)?;
            if restored {
                format!("completed an interrupted switch to '{name}'")
            } else {
                format!("completed an interrupted switch to '{name}' (account details missing)")
            }
        }
        Recovery::AlreadyDone => "cleared a finished switch journal".to_string(),
    };

    SwitchJournal::clear(&path)?;
    Ok(Some(summary))
}
