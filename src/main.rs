//! Entry point: parse, dispatch, render, and map failures onto exit codes.
//!
//! Formatting lives in `ccred::ui::render`, which is the one place to audit
//! for the rule that no output may ever contain a token. This file decides
//! *what* to show and what to exit with; it does not decide how it looks.

use anstream::println;
use clap::Parser;

use ccred::cli::{Cli, Command, NotifyAction, ScheduleAction, TokenAction};
use ccred::desktop::Handle;
use ccred::error::ExitCode;
use ccred::ops::{
    Ctx, desktop as desktop_ops, doctor, refresh, schedule as sched_ops, simple, switch,
    token as token_ops, uninstall,
};
use ccred::ui::{Theme, render};
use ccred::validate::validate_profile_name;

fn main() {
    let cli = Cli::parse();
    let theme = Theme::detect();
    let code = match run(&cli, &theme) {
        Ok(code) => code,
        Err(e) => {
            render::error(&theme, &e);
            e.exit_code()
        }
    };
    std::process::exit(code as i32);
}

fn run(cli: &Cli, theme: &Theme) -> ccred::Result<ExitCode> {
    let ctx = Ctx::resolve(ccred::paths::Locations {
        ccred_home: cli.ccred_home.clone(),
        claude_config_dir: cli.claude_config_dir.clone(),
    })?;

    match cli.command.as_ref() {
        Some(Command::Setup {
            names,
            to,
            use_name,
            claude_path,
            remote_ccred,
            force,
        }) => setup(
            &ctx,
            theme,
            &SetupArgs {
                names,
                to,
                use_name: use_name.as_deref(),
                claude_path: claude_path.as_deref(),
                remote_ccred,
                force: *force,
                json: cli.json,
            },
        ),

        None | Some(Command::Current) => {
            let report = simple::current(&ctx)?;
            if cli.json {
                print_json(&report);
            } else {
                render::current(theme, &report);
            }
            Ok(ExitCode::Ok)
        }

        Some(Command::List) => {
            let listing = simple::listing(&ctx)?;
            if cli.json {
                // The shape stays one array: a script that reads `ccred list
                // --json` predates the note below, and `current --json`
                // already reports a pointer that matches nothing. Desktop
                // rows come after the profiles, each row saying its `kind`.
                print_json(&listing.rows());
            } else {
                render::list(theme, &listing, simple::pointer_note(&ctx).as_ref());
            }
            Ok(ExitCode::Ok)
        }

        Some(Command::Save {
            name,
            only_code,
            only_desktop,
        }) => {
            let name = validate_profile_name(name)?;
            let scope = if *only_code {
                simple::SaveScope::CodeOnly
            } else if *only_desktop {
                simple::SaveScope::DesktopOnly
            } else {
                simple::SaveScope::Both
            };
            let report = simple::save(&ctx, &name, scope)?;
            if cli.json {
                print_json(&report);
            } else {
                render::save(theme, &report);
            }
            Ok(ExitCode::Ok)
        }

        Some(Command::Switch { name, force }) => match Handle::parse(name)? {
            // With a token in force, the token is what runs, so it is what
            // a switch moves. See `token_ops::switch`.
            Handle::ClaudeCode(name) if token_ops::token_mode(&ctx) => {
                let report = token_ops::switch(&ctx, &name)?;
                if cli.json {
                    print_json(&report);
                } else {
                    render::token_switched(theme, &report);
                }
                Ok(ExitCode::Ok)
            }
            Handle::ClaudeCode(name) => {
                let report = switch::switch(&ctx, &name, *force)?;
                if cli.json {
                    print_json(&report);
                } else {
                    render::switch(theme, &report);
                }
                Ok(ExitCode::Ok)
            }
            Handle::Desktop(name) => {
                let report = desktop_ops::switch(&ctx, &name)?;
                if cli.json {
                    print_json(&report);
                } else {
                    render::desktop_switch(theme, &report);
                }
                // A move that stopped half-way leaves the Desktop with no
                // directory and the live login under a parked name. Reported
                // and then exited 0, a script would read that as done; the
                // whole point of the outcome is that a person has to finish
                // it by hand.
                Ok(if report.failed() {
                    ExitCode::Unsafe
                } else {
                    ExitCode::Ok
                })
            }
        },

        Some(Command::Rename { from, to }) => {
            // The source may be a name saved before `-desktop` meant a
            // Desktop login; the destination may not, since that is a new
            // name being chosen now.
            let from = ccred::validate::validate_existing_profile_name(from)?;
            let to = validate_profile_name(to)?;
            let report = simple::rename(&ctx, &from, &to)?;
            if cli.json {
                print_json(&report);
            } else {
                render::renamed(theme, &report);
            }
            Ok(ExitCode::Ok)
        }

        Some(Command::Rm { name, purge }) => match Handle::parse(name)? {
            Handle::ClaudeCode(name) => {
                let report = simple::remove(&ctx, &name, *purge)?;
                if cli.json {
                    print_json(&report);
                } else {
                    render::removed(theme, &report);
                }
                Ok(ExitCode::Ok)
            }
            Handle::Desktop(name) => {
                let report = desktop_ops::remove(&ctx, &name, *purge)?;
                if cli.json {
                    print_json(&report);
                } else {
                    render::desktop_removed(theme, &report);
                }
                Ok(ExitCode::Ok)
            }
        },

        Some(Command::Restore { name }) => {
            // A Desktop login reaches the generic "that name is taken by a
            // Desktop login" refusal otherwise, whose advice is about
            // `save`. Here the name is not the problem: the thing it names
            // is a directory holding an encrypted token, which is never
            // copied aside, so there has never been anything to restore.
            if let Ok(Handle::Desktop(profile)) = Handle::parse(name) {
                return Err(ccred::error::CcredError::UnsafeWrite(format!(
                    concat!(
                        "'{name}' is a Claude Desktop login, and one is never copied ",
                        "aside: its token is encrypted, so there is nothing to restore ",
                        "it from. `ccred switch {name}` brings a parked one back, and ",
                        "`ccred save {profile} --only-desktop` records the live one again"
                    ),
                    name = name,
                    profile = profile
                )));
            }
            let name = validate_profile_name(name)?;
            let report = simple::restore(&ctx, &name)?;
            if cli.json {
                print_json(&report);
            } else {
                render::restored(theme, &report);
            }
            Ok(ExitCode::Ok)
        }

        Some(Command::Refresh {
            if_older_than,
            force,
            all: _,
            claude_path,
            dry_run,
        }) => {
            let opts = refresh::RefreshOptions {
                if_older_than_ms: if_older_than.map(|h| i64::from(h) * 3_600_000),
                claude_path: claude_path.clone(),
                force: *force,
                ..Default::default()
            };
            if *dry_run {
                let report = refresh::preview(&ctx, &opts)?;
                if cli.json {
                    print_json(&report);
                } else {
                    render::refresh_preview(theme, &report);
                }
                // A preview is a report, not a verdict: it must not turn a
                // scheduler red for something it only looked at.
                return Ok(ExitCode::Ok);
            }
            let report = refresh::refresh(&ctx, &opts)?;
            if cli.json {
                print_json(&report);
            } else {
                render::refresh(theme, &report);
            }
            // Only a scheduled run notifies: someone who typed the command
            // is already reading its answer.
            if opts.if_older_than_ms.is_some()
                && let Some(message) = render::notification(&report, &ccred::notify::host_name())
                && let Ok(Some(config)) = ccred::notify::load(ctx.paths())
                && let Err(why) = ccred::notify::send(&config, &message)
                && !cli.json
            {
                render::notify_failed(theme, &why);
            }
            // A scheduler must be able to tell "nothing to do" from "a person
            // is needed". Transient trouble stays at 0 on purpose, so a lost
            // network connection does not paint the unit red.
            Ok(if report.needs_attention() {
                ExitCode::NeedsLogin
            } else {
                ExitCode::Ok
            })
        }

        Some(Command::Token(args)) => match &args.action {
            TokenAction::Add {
                name,
                stdin,
                account,
                days,
                use_now,
                use_if_none,
                force,
            } => {
                let name = validate_profile_name(name)?;
                let input = read_token(*stdin)?;
                let report = token_ops::add(
                    &ctx,
                    &name,
                    &input,
                    &token_ops::AddOptions {
                        account: account.clone(),
                        lifetime_days: *days,
                        use_now: *use_now,
                        use_if_none: *use_if_none,
                        force: *force,
                    },
                )?;
                if cli.json {
                    print_json(&report);
                } else {
                    render::token_added(theme, &report);
                }
                Ok(ExitCode::Ok)
            }
            TokenAction::Use { name, force } => {
                let name = validate_profile_name(name)?;
                let report = token_ops::use_token(&ctx, &name, *force)?;
                if cli.json {
                    print_json(&report);
                } else {
                    render::token_used(theme, &report);
                }
                Ok(ExitCode::Ok)
            }
            TokenAction::Off => {
                let report = token_ops::off(&ctx)?;
                if cli.json {
                    print_json(&report);
                } else {
                    render::token_off(theme, &report);
                }
                Ok(ExitCode::Ok)
            }
            TokenAction::List => {
                let overview = token_ops::overview(&ctx);
                if cli.json {
                    print_json(&overview);
                } else {
                    render::token_list(theme, &overview);
                }
                Ok(ExitCode::Ok)
            }
            TokenAction::Rm { name } => {
                let name = validate_profile_name(name)?;
                let report = token_ops::remove(&ctx, &name)?;
                if cli.json {
                    print_json(&report);
                } else {
                    render::token_removed(theme, &report);
                }
                Ok(ExitCode::Ok)
            }
            TokenAction::Push {
                name,
                targets,
                use_there,
                remote_ccred,
            } => {
                let name = validate_profile_name(name)?;
                let report = token_ops::push(
                    &ctx,
                    &name,
                    targets,
                    &token_ops::PushOptions {
                        use_there: *use_there,
                        use_if_none: false,
                        remote_ccred,
                    },
                )?;
                if cli.json {
                    print_json(&report);
                } else {
                    render::token_pushed(theme, &report);
                }
                Ok(if report.all_ok() {
                    ExitCode::Ok
                } else {
                    ExitCode::Internal
                })
            }
        },

        Some(Command::Notify(args)) => {
            match args.action.as_ref().unwrap_or(&NotifyAction::Status) {
                NotifyAction::Set { url } => {
                    let config = ccred::notify::NotifyConfig { url: url.clone() };
                    ccred::notify::save(ctx.paths(), &config)?;
                    if cli.json {
                        print_json(&serde_json::json!({
                            "url": ccred::notify::describe(&config.url)
                        }));
                    } else {
                        render::notify_status(theme, Some(&config));
                    }
                    Ok(ExitCode::Ok)
                }
                NotifyAction::Off => {
                    let was_on = ccred::notify::clear(ctx.paths())?;
                    if cli.json {
                        print_json(&serde_json::json!({ "was_on": was_on }));
                    } else {
                        render::notify_off(theme, was_on);
                    }
                    Ok(ExitCode::Ok)
                }
                NotifyAction::Status => {
                    let config = ccred::notify::load(ctx.paths())?;
                    if cli.json {
                        print_json(&serde_json::json!({
                            "url": config.as_ref().map(|c| ccred::notify::describe(&c.url))
                        }));
                    } else {
                        render::notify_status(theme, config.as_ref());
                    }
                    Ok(ExitCode::Ok)
                }
                NotifyAction::Test => {
                    let Some(config) = ccred::notify::load(ctx.paths())? else {
                        return Err(ccred::CcredError::NotConfigured(
                            "no notification URL is set; `ccred notify set <url>` first".into(),
                        ));
                    };
                    let result = ccred::notify::send(
                        &config,
                        &ccred::notify::Message {
                            title: format!("ccred on {}", ccred::notify::host_name()),
                            body: "Test notice: a scheduled run that needs you will post here."
                                .into(),
                            priority: 3,
                        },
                    );
                    if cli.json {
                        print_json(&serde_json::json!({ "sent": result.is_ok() }));
                    } else {
                        render::notify_sent(theme, &result);
                    }
                    Ok(if result.is_ok() {
                        ExitCode::Ok
                    } else {
                        ExitCode::Internal
                    })
                }
            }
        }

        Some(Command::Schedule(args)) => {
            let backend = sched_ops::backend();
            let kind = backend.backend();
            match &args.action {
                ScheduleAction::Install {
                    dry_run,
                    claude_path,
                } => {
                    // Refused here rather than twice a week in a log nobody
                    // reads: the job cannot ask a person for a better path.
                    if let Some(p) = claude_path
                        && !p.is_file()
                    {
                        return Err(ccred::CcredError::ClaudeMissing(format!(
                            "the path given with --claude-path does not exist: {}",
                            p.display()
                        )));
                    }
                    let spec = sched_ops::spec_for(&ctx)?.with_claude_path(claude_path.as_deref());
                    if *dry_run {
                        let files = backend.render(&spec)?;
                        if cli.json {
                            print_json(&files);
                        } else {
                            render::dry_run(theme, &files);
                        }
                        return Ok(ExitCode::Ok);
                    }
                    let health = ccred::schedule::install_checked(backend.as_ref(), &spec)?;
                    if cli.json {
                        print_json(&health);
                    } else {
                        render::schedule_installed(theme, &health, kind);
                    }
                    Ok(ExitCode::Ok)
                }
                ScheduleAction::Uninstall => {
                    ccred::schedule::uninstall_checked(backend.as_ref())?;
                    if cli.json {
                        // The state afterwards, in the shape `schedule status`
                        // reports, so a script reads one thing either way.
                        print_json(&ccred::schedule::State::NotInstalled);
                    } else {
                        render::schedule_removed(theme);
                    }
                    Ok(ExitCode::Ok)
                }
                ScheduleAction::Status => {
                    let state = backend.status()?;
                    if cli.json {
                        print_json(&state);
                    } else {
                        render::schedule_status(theme, &state, kind);
                    }
                    Ok(ExitCode::Ok)
                }
            }
        }

        Some(Command::Uninstall {
            purge,
            yes,
            dry_run,
        }) => {
            let plan = uninstall::plan(&ctx, *purge)?;
            if *dry_run {
                if cli.json {
                    print_json(&plan);
                } else {
                    render::uninstall_plan(theme, &plan, true);
                }
                return Ok(ExitCode::Ok);
            }

            // JSON output has no room for a prompt, so it counts as unattended.
            let can_ask = {
                use std::io::IsTerminal;
                !cli.json && std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
            };
            match uninstall::consent(&plan, *yes, can_ask) {
                uninstall::Consent::Proceed => {}
                uninstall::Consent::Blocked(why) => {
                    return Err(ccred::CcredError::UnsafeWrite(format!(
                        "{why}; nothing was removed"
                    )));
                }
                uninstall::Consent::Refuse => {
                    return Err(ccred::CcredError::UnsafeWrite(
                        concat!(
                            "`--purge` would delete stored credentials; pass --yes ",
                            "to confirm when running without a terminal"
                        )
                        .into(),
                    ));
                }
                uninstall::Consent::Ask => {
                    render::uninstall_plan(theme, &plan, false);
                    render::uninstall_confirm(theme, &plan);
                    let mut answer = String::new();
                    let _ = std::io::stdin().read_line(&mut answer);
                    if answer.trim() != "yes" {
                        render::uninstall_cancelled(theme);
                        return Ok(ExitCode::Usage);
                    }
                }
            }

            let outcome = uninstall::execute(&plan);
            if cli.json {
                print_json(&outcome);
            } else {
                render::uninstalled(theme, &plan, &outcome);
            }
            Ok(if outcome.problems.is_empty() {
                ExitCode::Ok
            } else {
                ExitCode::Internal
            })
        }

        Some(Command::Log { count }) => {
            let entries = ccred::logbook::tail(&ctx.paths().log_dir(), *count);
            if cli.json {
                print_json(&entries);
            } else {
                render::log(
                    theme,
                    &entries,
                    &ccred::logbook::log_path(&ctx.paths().log_dir()),
                );
            }
            Ok(ExitCode::Ok)
        }

        Some(Command::Doctor) => {
            let findings = doctor::doctor(&ctx)?;
            if cli.json {
                print_json(&findings);
            } else {
                render::doctor(theme, &findings);
            }
            Ok(match doctor::worst(&findings) {
                doctor::Severity::Error => ExitCode::Unsafe,
                _ => ExitCode::Ok,
            })
        }

        Some(Command::Unknown(args)) => {
            let guess = args.first().map(String::as_str).unwrap_or("<name>");
            render::unknown_command(theme, guess);
            Ok(ExitCode::Usage)
        }
    }
}

struct SetupArgs<'a> {
    names: &'a [String],
    to: &'a [String],
    use_name: Option<&'a str>,
    claude_path: Option<&'a std::path::Path>,
    remote_ccred: &'a str,
    force: bool,
    json: bool,
}

/// What `setup` did, for `--json`.
#[derive(serde::Serialize)]
struct SetupReport {
    tokens: Vec<token_ops::AddReport>,
    in_force: token_ops::InForce,
    machines: Vec<token_ops::PushReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schedule: Option<simple::ScheduleSetup>,
    notices: bool,
}

/// `ccred setup`: everything a person would otherwise type one by one.
///
/// This is the one command that talks to a person mid-way -- the browser
/// login is theirs to do -- so it lives here rather than in `ops`, which
/// return data and never ask.
fn setup(ctx: &Ctx, theme: &Theme, args: &SetupArgs<'_>) -> ccred::Result<ExitCode> {
    // Every account this machine knows, unless told which.
    let names: Vec<ccred::validate::ProfileName> = if args.names.is_empty() {
        ctx.repo().list()?
    } else {
        args.names
            .iter()
            .map(|n| validate_profile_name(n))
            .collect::<ccred::Result<_>>()?
    };
    if names.is_empty() {
        return Err(ccred::CcredError::NotConfigured(
            "name the accounts to set up: `ccred setup <name>...`, one name per account".into(),
        ));
    }
    let first_choice = match args.use_name {
        Some(n) => {
            let n = validate_profile_name(n)?;
            if !names.contains(&n) {
                return Err(ccred::CcredError::NotConfigured(format!(
                    "--use {n} is not one of the accounts being set up"
                )));
            }
            n
        }
        None => names[0].clone(),
    };
    if !args.to.is_empty() {
        token_ops::remember_machines(ctx, args.to)?;
    }
    let machines = token_ops::machines(ctx);
    let claude = ccred::claude_cli::ClaudeCli::discover(args.claude_path)?;

    // One account at a time: the browser login is the person's to do, and
    // which account the browser is signed in as is the one thing that can
    // go wrong here without anything noticing.
    let mut tokens = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let account = ctx
            .repo()
            .meta(name)
            .ok()
            .flatten()
            .filter(|m| m.account != Default::default())
            .map(|m| m.account.label());
        render::setup_account(theme, i + 1, names.len(), name.as_str(), account.as_deref());
        let status = std::process::Command::new(claude.path())
            .arg("setup-token")
            .status()
            .map_err(|_| {
                ccred::CcredError::ClaudeMissing(format!(
                    "`{}` could not be started",
                    claude.path().display()
                ))
            })?;
        if !status.success() {
            return Err(ccred::CcredError::NotConfigured(format!(
                "`claude setup-token` did not finish for '{name}', so nothing was stored for it; \
                 run `ccred setup {name}` to try again"
            )));
        }
        render::token_prompt();
        let input = read_token_line()?;
        tokens.push(token_ops::add(
            ctx,
            name,
            &input,
            &token_ops::AddOptions {
                account: None,
                lifetime_days: ccred::token::LIFETIME_DAYS,
                use_now: false,
                // A renewal of the name in force re-applies itself inside
                // `add`; a first setup puts the chosen one in force here.
                use_if_none: name == &first_choice,
                force: args.force || !cfg!(target_os = "macos"),
            },
        )?);
    }

    // The same choice on every other machine: in force where nothing is.
    let mut pushed = Vec::new();
    if !machines.is_empty() {
        for name in &names {
            pushed.push(token_ops::push(
                ctx,
                name,
                &machines,
                &token_ops::PushOptions {
                    use_there: false,
                    use_if_none: name == &first_choice,
                    remote_ccred: args.remote_ccred,
                },
            )?);
        }
    }
    let report = SetupReport {
        tokens,
        in_force: token_ops::in_force(ctx).unwrap_or(token_ops::InForce::Unknown),
        machines: pushed,
        schedule: simple::ensure_schedule(ctx),
        notices: ccred::notify::load(ctx.paths()).ok().flatten().is_some(),
    };
    if args.json {
        print_json(&report);
    } else {
        render::setup_done(
            theme,
            &report.tokens,
            &report.in_force,
            &report.machines,
            report.schedule.as_ref(),
            report.notices,
        );
    }
    Ok(if report.machines.iter().all(|p| p.all_ok()) {
        ExitCode::Ok
    } else {
        ExitCode::Internal
    })
}

/// One line: the token `claude setup-token` printed. One line rather than
/// all of stdin, so a script can feed `setup` one token per account.
fn read_token_line() -> ccred::Result<zeroize::Zeroizing<String>> {
    let mut text = zeroize::Zeroizing::new(String::new());
    std::io::stdin()
        .read_line(&mut text)
        .map_err(|source| ccred::CcredError::Io {
            path: std::path::PathBuf::from("<stdin>"),
            source,
        })?;
    Ok(text)
}

/// The token, typed at a prompt or piped in.
///
/// Held in a `Zeroizing` buffer: it is the raw token until `parse_input`
/// wraps it, and a plain `String` would leave it in freed memory.
fn read_token(from_stdin: bool) -> ccred::Result<zeroize::Zeroizing<String>> {
    use std::io::{IsTerminal, Read};
    let mut text = zeroize::Zeroizing::new(String::new());
    let interactive = !from_stdin && std::io::stdin().is_terminal();
    let read = if interactive {
        render::token_prompt();
        std::io::stdin().read_line(&mut text).map(|_| ())
    } else {
        std::io::stdin().read_to_string(&mut text).map(|_| ())
    };
    read.map_err(|source| ccred::CcredError::Io {
        path: std::path::PathBuf::from("<stdin>"),
        source,
    })?;
    Ok(text)
}

fn print_json<T: serde::Serialize>(value: &T) {
    match serde_json::to_string_pretty(value) {
        Ok(text) => println!("{text}"),
        Err(e) => anstream::eprintln!("ccred: could not render JSON: {e}"),
    }
}
