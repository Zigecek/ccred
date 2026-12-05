//! Command-line surface.

use clap::{Args, Parser, Subcommand};

/// clap's own help and errors, in the same palette as everything else.
///
/// Without this the help screen is the one plain thing left on the display,
/// which reads as a different program.
const STYLES: clap::builder::Styles = clap::builder::Styles::styled()
    .header(anstyle::Style::new().bold())
    .usage(anstyle::Style::new().bold())
    .literal(
        anstyle::Style::new()
            .fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Cyan)))
            .bold(),
    )
    .placeholder(anstyle::Style::new().dimmed())
    .error(
        anstyle::Style::new()
            .fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Red)))
            .bold(),
    )
    .valid(anstyle::Style::new().fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Green))))
    .invalid(
        anstyle::Style::new().fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Yellow))),
    );

const HELP_TEMPLATE: &str = "{before-help}{name} {version}
{about}

{usage-heading} {usage}

{all-args}{after-help}";

const EXAMPLES: &str = "Examples:
  ccred setup --to vps nas   a year-long token per account, here and on vps and nas
  ccred                      who is logged in right now
  ccred save work            store that account under a name (Desktop as work-desktop)
  ccred switch personal      make another saved profile the active one
  ccred list                 every profile, and how much window each has left
  ccred schedule install     keep idle profiles alive without being asked
  ccred token add work --use a year-long token from `claude setup-token`, in force
  ccred token push work vps  the same token on another machine, over ssh

Every command takes --json for machine-readable output.
A bare `ccred <name>` is not a switch alias, so a profile may safely be
called `list` or `save`.";

#[derive(Debug, Parser)]
#[command(
    name = "ccred",
    bin_name = "ccred",
    version,
    about = "Save, list and switch between named sets of local Claude Code credentials.",
    long_about = None,
    disable_help_subcommand = true,
    styles = STYLES,
    help_template = HELP_TEMPLATE,
    after_help = EXAMPLES,
    max_term_width = 100
)]
pub struct Cli {
    /// Print machine-readable JSON instead of a human summary.
    #[arg(long, global = true)]
    pub json: bool,

    /// Keep profiles and state in DIR [default: ~/.ccred]
    ///
    /// The same as $CCRED_HOME, which it overrides. A schedule installed with
    /// either is registered with this flag, because the job does not inherit
    /// the shell that set the variable.
    #[arg(long, global = true, value_name = "DIR")]
    pub ccred_home: Option<std::path::PathBuf>,

    /// Claude Code's configuration directory [default: ~/.claude]
    ///
    /// The same as $CLAUDE_CONFIG_DIR, which it overrides. A spawned `claude`
    /// is given this directory too, and a schedule carries it like
    /// --ccred-home.
    #[arg(long, global = true, value_name = "DIR")]
    pub claude_config_dir: Option<std::path::PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// One command for everything: a year-long token per account, on every machine.
    ///
    /// For each account -- the names given, or every saved login -- runs
    /// `claude setup-token` (a browser opens: sign in as that account) and
    /// takes the token it prints. Then stores them, puts one in force here,
    /// copies them all to the remembered machines over ssh (in force there
    /// too, where nothing is yet), and makes sure the refresh schedule runs,
    /// so you hear a month before they run out. Renewing a year later is the
    /// same command.
    #[command(display_order = 0)]
    Setup {
        /// The accounts, by name. Default: every saved login profile.
        names: Vec<String>,
        /// Machines to copy the tokens to, over ssh; remembered for next time.
        #[arg(long, value_name = "SSH_TARGET", num_args = 1..)]
        to: Vec<String>,
        /// Which one to put in force where nothing is yet. Default: the first.
        #[arg(long = "use", value_name = "NAME")]
        use_name: Option<String>,
        /// Path to the claude binary, when it is not on PATH.
        #[arg(long, value_name = "PATH")]
        claude_path: Option<std::path::PathBuf>,
        /// How to run ccred on the other machines.
        #[arg(long, value_name = "COMMAND", default_value = "ccred")]
        remote_ccred: String,
        /// On macOS: accept that Claude Code removes the Keychain login when
        /// a token is set.
        #[arg(long, short)]
        force: bool,
    },

    /// Show which account is logged in and which profile is active.
    #[command(display_order = 1)]
    Current,

    /// List saved profiles, with the refresh window each has left.
    #[command(alias = "ls", display_order = 2)]
    List,

    /// Save what is logged in, under a name (Claude Desktop as <name>-desktop).
    ///
    /// Claude Code's login becomes the profile, Claude Desktop's its
    /// `-desktop` namesake. Each half is saved when it is there to save, and
    /// the output says which. `-desktop` is reserved: `ccred save work`
    /// records `work` and `work-desktop`, and the two are switched
    /// separately from then on.
    #[command(display_order = 3)]
    Save {
        /// Profile name (letters, digits, dot, underscore, hyphen).
        name: String,
        /// Save only Claude Code's login.
        #[arg(long, conflicts_with = "only_desktop")]
        only_code: bool,
        /// Save only Claude Desktop's login.
        #[arg(long)]
        only_desktop: bool,
    },

    /// Make a saved profile the active account.
    ///
    /// `ccred switch work` moves Claude Code -- the terminal, the VS Code
    /// extension -- and `ccred switch work-desktop` moves Claude Desktop,
    /// which has to be closed for it. The two log in separately and can be
    /// on different accounts. With a long-lived token in force, `switch`
    /// moves the token of that name instead: that is what Claude Code runs on.
    #[command(display_order = 4)]
    Switch {
        /// The profile to make active.
        name: String,
        /// Switch even though Claude Code is running. It may then write the
        /// old account's refreshed token into the new profile's file.
        /// (Claude Desktop sessions never do, and do not need this.)
        #[arg(long, short)]
        force: bool,
    },

    /// Long-lived tokens: one login a year, on every machine at once.
    ///
    /// A `/login` lasts about thirty days and its refresh token cannot be
    /// shared between machines. `claude setup-token` prints a token that
    /// lasts a year and can: store it with `ccred token add <name>`, put it
    /// in force with `ccred token use <name>`, and copy it to other machines
    /// with `ccred token push <name> <host>...`. In force, it is what every
    /// `claude` on the machine uses, via `env` in Claude Code's
    /// settings.json. Remote Control and claude.ai connectors need a login
    /// and do not work with it.
    #[command(display_order = 5)]
    Token(TokenArgs),

    /// Give a saved profile another name.
    ///
    /// Moves the profile and the copies that belong to it, and takes the
    /// active pointer with it when it was the active one. A Desktop login
    /// saved under the same name moves with it, since the two are one
    /// profile under two roofs. No credential is written: `rm` and `save`
    /// again only works for the account that happens to be logged in.
    #[command(display_order = 6)]
    Rename {
        /// The profile to move.
        from: String,
        /// The name to move it to.
        to: String,
    },

    /// Delete a saved profile: `work`, or its Desktop login `work-desktop`.
    ///
    /// A copy of its credentials is kept in the backups directory first: a
    /// mistyped name is the one mistake here that cannot otherwise be taken
    /// back. A Desktop login has no such copy -- its token is encrypted and
    /// cannot be read, so there is nothing to keep -- and removing one only
    /// forgets a parked directory.
    #[command(alias = "remove", display_order = 7)]
    Rm {
        /// The profile to delete.
        name: String,
        /// Delete the earlier copies too, leaving nothing of this account.
        ///
        /// Ordinary `rm` keeps the last copies of a profile's credentials so
        /// a mistake can be undone. This is for when removing the account is
        /// the point.
        #[arg(long)]
        purge: bool,
    },

    /// Put a profile's credentials back, or a removed profile itself.
    ///
    /// Every accepted save also writes a copy beside the profile. This puts
    /// that copy back, for when the current credentials have been damaged --
    /// a spawned Claude Code signing itself out is the case this exists for.
    /// `ccred doctor` says when a profile has a copy worth restoring.
    ///
    /// A profile that `rm` deleted comes back the same way: `rm` copies it
    /// aside first and says where, and this is what reads that copy. Only
    /// `rm --purge` leaves nothing to come back from.
    #[command(display_order = 8)]
    Restore {
        /// The profile to put back: its credentials, or the profile itself.
        name: String,
    },

    /// Refresh stored profiles so idle accounts do not expire.
    ///
    /// Safe to run more often than needed: it checks when it last ran and
    /// exits successfully without doing anything if that was recent.
    #[command(display_order = 9)]
    Refresh {
        /// Do nothing if the last run was more recent than this many hours.
        #[arg(long, value_name = "HOURS")]
        if_older_than: Option<u32>,
        /// Try every profile now, ignoring the backoff and the window
        /// threshold.
        ///
        /// The schedule deliberately leaves a profile alone until its window
        /// runs low, and backs off after a failure. Both are right for a
        /// timer and wrong for someone who has just fixed whatever was broken
        /// and wants to see it work.
        #[arg(long)]
        force: bool,
        /// Every profile. This is the default, and the flag exists so that
        /// someone who types it gets what they expect rather than an error.
        ///
        /// Nothing passes it -- not the scheduler, which sends only
        /// `--if-older-than`. An earlier comment claimed it was there for
        /// symmetry with schedulers, which was not true of any of them.
        #[arg(long)]
        all: bool,
        /// Path to the claude binary, when it is not on PATH.
        #[arg(long, value_name = "PATH")]
        claude_path: Option<std::path::PathBuf>,
        /// Say what each profile would do, without doing any of it.
        ///
        /// Nothing is spawned and nothing is written, so this answers "why
        /// did the schedule leave that profile alone" without spending an
        /// exchange to find out.
        #[arg(long)]
        dry_run: bool,
    },

    /// Install, remove or inspect the background refresh schedule.
    #[command(display_order = 10)]
    Schedule(ScheduleArgs),

    /// Get a notice when a scheduled run needs you (ntfy-compatible URL).
    ///
    /// A scheduled run that finds a login lapsing or a token running out
    /// says so in its log, which nobody reads. With a URL set, it also posts
    /// a notice there -- `https://ntfy.sh/<topic>`, a self-hosted ntfy, or
    /// anything else that takes a plain POST.
    #[command(display_order = 11)]
    Notify(NotifyArgs),

    /// Check for anything that is quietly wrong.
    #[command(display_order = 12)]
    Doctor,

    /// Remove ccred from this machine.
    ///
    /// Removes the refresh schedule, the installer's receipt and the binary.
    /// Stored profiles are kept unless `--purge` is given. The Claude Code
    /// login in ~/.claude is never touched.
    ///
    /// A binary installed by Scoop, npm, Homebrew, apt or cargo is left for
    /// that tool to remove, and the command to do it is printed: deleting a
    /// file a package manager tracks corrupts its record of what is installed.
    #[command(display_order = 13)]
    Uninstall {
        /// Also delete every stored profile, backup and log under ~/.ccred.
        /// Those are the only copies of accounts that are not logged in.
        #[arg(long)]
        purge: bool,
        /// Do not ask before deleting stored credentials.
        #[arg(long, short)]
        yes: bool,
        /// Show what would be removed, and remove nothing.
        #[arg(long)]
        dry_run: bool,
    },

    /// Show what past refreshes did, scheduled or not.
    ///
    /// A scheduled run is otherwise invisible on Windows, where Task
    /// Scheduler discards its output entirely. Decisions and numbers only --
    /// never an error message, which could echo a token.
    #[command(display_order = 14)]
    Log {
        /// How many runs to show.
        #[arg(long, short = 'n', value_name = "COUNT", default_value_t = 20)]
        count: usize,
    },

    /// Anything else: almost always someone typing `ccred <profile>`.
    ///
    /// The bare form is deliberately not a switch alias. That ambiguity -- a
    /// profile named `list` or `save` -- is exactly what this command layout
    /// was reorganised to remove, so the answer is a hint, not a guess.
    #[command(external_subcommand)]
    Unknown(Vec<String>),
}

#[derive(Debug, Args)]
pub struct TokenArgs {
    #[command(subcommand)]
    pub action: TokenAction,
}

#[derive(Debug, Subcommand)]
pub enum TokenAction {
    /// Store a token from `claude setup-token` under a name.
    ///
    /// Asks for the token, or reads it from stdin. Adding under a name that
    /// is already in force replaces the token in force as well -- which is
    /// how a token is renewed.
    Add {
        /// Name for it: letters, digits, dot, underscore, hyphen.
        name: String,
        /// Read the token from stdin rather than asking for it.
        #[arg(long)]
        stdin: bool,
        /// Whose account it is, for the listing. Defaults to the account of
        /// the saved login with the same name.
        #[arg(long, value_name = "EMAIL")]
        account: Option<String>,
        /// How many days it lasts, counted from now.
        #[arg(long, value_name = "DAYS", default_value_t = 365,
              value_parser = clap::value_parser!(i64).range(1..=3650))]
        days: i64,
        /// Put it in force right away.
        #[arg(long = "use")]
        use_now: bool,
        /// Put it in force only if no token is in force here yet.
        #[arg(long, conflicts_with = "use_now")]
        use_if_none: bool,
        /// With --use on macOS: accept that Claude Code removes the Keychain
        /// login when a token is set.
        #[arg(long, short)]
        force: bool,
    },
    /// Put a stored token in force for every `claude` on this machine.
    ///
    /// Written to `env` in Claude Code's settings.json. Sessions already
    /// running keep what they started with.
    Use {
        /// The token to put in force.
        name: String,
        /// On macOS: accept that Claude Code removes the Keychain login when
        /// a token is set, so `token off` will need `claude auth login`.
        #[arg(long, short)]
        force: bool,
    },
    /// Take the token out of settings.json; the login is used again.
    Off,
    /// Stored tokens, how long each has left, and which is in force.
    #[command(alias = "ls")]
    List,
    /// Forget a stored token. The one in force has to be taken out first.
    #[command(alias = "remove")]
    Rm {
        /// The token to forget.
        name: String,
    },
    /// Copy a stored token to other machines over ssh.
    ///
    /// The token travels on ssh's stdin into `ccred token add --stdin` on
    /// the other side, so it is never on a command line or in a temporary
    /// file. ccred has to be installed there.
    Push {
        /// The token to copy.
        name: String,
        /// Where to: a Host from ~/.ssh/config, or user@host. Default: the
        /// machines `setup --to` remembered.
        #[arg(value_name = "SSH_TARGET")]
        targets: Vec<String>,
        /// Put it in force there too.
        #[arg(long = "use")]
        use_there: bool,
        /// How to run ccred on the other machines, when it is not on the
        /// PATH an ssh command gets.
        #[arg(long, value_name = "COMMAND", default_value = "ccred")]
        remote_ccred: String,
    },
}

#[derive(Debug, Args)]
pub struct NotifyArgs {
    #[command(subcommand)]
    pub action: Option<NotifyAction>,
}

#[derive(Debug, Subcommand)]
pub enum NotifyAction {
    /// Post notices to URL, e.g. https://ntfy.sh/<your-topic>.
    Set {
        /// Where to POST. Kept in ~/.ccred/notify.json; only its host is
        /// ever printed.
        url: String,
    },
    /// Send a test notice now.
    Test,
    /// Stop sending notices.
    Off,
    /// Where notices go (the default).
    Status,
}

#[derive(Debug, Args)]
pub struct ScheduleArgs {
    #[command(subcommand)]
    pub action: ScheduleAction,
}

#[derive(Debug, Subcommand)]
pub enum ScheduleAction {
    /// Register the periodic refresh with this platform's scheduler.
    Install {
        /// Print what would be registered, without touching anything.
        #[arg(long)]
        dry_run: bool,
        /// Path to the claude binary for the scheduled job to use.
        ///
        /// The job runs without a shell profile, so a `claude` that reaches
        /// PATH from one -- nvm, volta, bun, asdf -- is not visible to it.
        /// Those locations are searched anyway; this is for anywhere else.
        #[arg(long, value_name = "PATH")]
        claude_path: Option<std::path::PathBuf>,
    },
    /// Remove it again.
    Uninstall,
    /// Report whether it is registered and when it will next run.
    Status,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// clap validates its own configuration only in debug builds, and only
    /// when asked. Without this a duplicated short flag or a bad argument
    /// relationship is a panic the first time a user runs that command.
    #[test]
    fn the_command_tree_is_well_formed() {
        Cli::command().debug_assert();
    }

    /// The bare form is not a switch alias, which is what lets a profile be
    /// called `list` or `save`. An external subcommand is how that stays
    /// true; losing it would turn a hint into a wrong guess.
    #[test]
    fn an_unknown_word_is_captured_rather_than_rejected() {
        let cli = Cli::try_parse_from(["ccred", "some-profile"]).expect("must parse");
        assert!(
            matches!(cli.command, Some(Command::Unknown(_))),
            "{:?}",
            cli.command
        );
    }

    #[test]
    fn json_is_accepted_on_every_command_not_just_the_root() {
        for args in [
            vec!["ccred", "list", "--json"],
            vec!["ccred", "--json", "list"],
            vec!["ccred", "doctor", "--json"],
            vec!["ccred", "schedule", "status", "--json"],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
            assert!(cli.json, "{args:?}");
        }
    }

    #[test]
    fn token_commands_parse() {
        let cli = Cli::try_parse_from(["ccred", "token", "add", "karel", "--stdin", "--use"])
            .expect("must parse");
        assert!(matches!(
            cli.command,
            Some(Command::Token(TokenArgs {
                action: TokenAction::Add {
                    stdin: true,
                    use_now: true,
                    days: 365,
                    ..
                }
            }))
        ));
        let cli = Cli::try_parse_from(["ccred", "token", "push", "karel", "a", "b", "--use"])
            .expect("must parse");
        match cli.command {
            Some(Command::Token(TokenArgs {
                action:
                    TokenAction::Push {
                        targets,
                        use_there: true,
                        remote_ccred,
                        ..
                    },
            })) => {
                assert_eq!(targets, ["a", "b"]);
                assert_eq!(remote_ccred, "ccred");
            }
            other => panic!("{other:?}"),
        }
        // No targets means the remembered machines, which the push itself
        // refuses when there are none -- not a parse error.
        assert!(Cli::try_parse_from(["ccred", "token", "push", "karel"]).is_ok());
        let cli = Cli::try_parse_from(["ccred", "setup", "--to", "a", "b"]).expect("must parse");
        match cli.command {
            Some(Command::Setup { names, to, .. }) => {
                assert!(names.is_empty(), "every saved login, by default");
                assert_eq!(to, ["a", "b"]);
            }
            other => panic!("{other:?}"),
        }
        // Nor is a lifetime of zero days a token.
        assert!(Cli::try_parse_from(["ccred", "token", "add", "k", "--days", "0"]).is_err());
    }

    #[test]
    fn notify_with_no_action_is_status() {
        let cli = Cli::try_parse_from(["ccred", "notify"]).expect("must parse");
        assert!(matches!(
            cli.command,
            Some(Command::Notify(NotifyArgs { action: None }))
        ));
    }

    /// `refresh --force` and `switch --force` mean different things, and both
    /// take the short form. A collision here would be found by a user.
    #[test]
    fn both_force_flags_parse() {
        let cli = Cli::try_parse_from(["ccred", "switch", "work", "--force"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Switch { force: true, .. })
        ));
        let cli = Cli::try_parse_from(["ccred", "refresh", "--force"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Refresh { force: true, .. })
        ));
    }
}
