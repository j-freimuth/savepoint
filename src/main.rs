#![expect(clippy::as_conversions)]
#![expect(unused)]
#![allow(clippy::missing_const_for_fn)]
use std::env::args;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::mpsc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use clap::Parser;
use color_eyre::Section;
use color_eyre::eyre::{self, Result};
use colored::{ColoredString, Colorize};
use command_run::{Command, Error, Output};
use notify::{Event, EventKind, RecursiveMode, Watcher};
use spinners::{Spinner, Spinners};

use crate::eyre::eyre;

static ERRFILE: &str = ".checkpoint.error";

const GIT_BRANCH_SUFFIX: &str = "__savepoint";

#[derive(Parser)]
#[command(version, about, long_about = None)]
enum Cli {
    /// Watch the application for changes, run tests, and saves in temporary
    /// commits
    Watch {
        /// Filename extension to watch (eg rs, js, py, java)
        #[arg(short, long, value_name = "filetype")]
        filetype: String,
        /// Command to run (use after -- if your shell requires it)
        command: Vec<String>,
        /// Don't run git commit when tests pass
        #[arg(short, long)]
        dryrun: bool,
        /// Clear screen between runs
        #[arg(short, long)]
        clear: bool,
        /// Don't display test output
        #[arg(short, long)]
        quiet: bool,
    },
    /// Add changes from the temporary commit to the base branch
    Complete {
        /// Do not delete the temporary branch
        #[arg(short, long, default_value_t = false)]
        no_delete: bool,
    },
}

/// State diagram:
/// ```mermaid
/// flowchart LR
/// PASSING-->|fail|FAILING
/// FAILING-->|pass; git commit|PASSING
/// ```
/// Other transitions are no-ops (such as tests passing while in passing state)
#[derive(Debug, Copy, Clone)]
struct SavePoint<'a> {
    program: &'a str,
    args: &'a [String],
    state: State,
}
#[derive(Debug, PartialEq, Clone, Copy)]
enum State {
    Passing,
    Failing,
}
#[allow(clippy::enum_glob_use)]
use State::*;

//TODO: All flags should get saved into self in new()
impl<'a> SavePoint<'a> {
    /// If error file exists, failing, if not, passing
    fn new(program: &'a str, args: &'a [String]) -> Self {
        let state = match fs::exists(ERRFILE) {
            Ok(_) => Passing,
            Err(_) => Failing,
        };
        Self {
            program,
            args,
            state,
        }
    }

    /// main state dispatcher
    fn test(mut self, program: &str, dryrun: bool, quiet: bool) -> Result<Self> {
        let res = if quiet {
            let mut sp = Spinner::new(Spinners::Line, format!("Running {program}..."));
            let res = cmdr(self.program, self.args, quiet);
            sp.stop();
            res
        } else {
            cmdr(self.program, self.args, quiet)
        };
        println!("done!");
        match (&self, res) {
            // noop
            (Self { state: Passing, .. }, Ok(_)) => Ok(self),
            (
                Self {
                    state: Failing | Passing,
                    ..
                },
                Err(_),
            ) => Ok(self.fail()),
            // notify, git commit
            (Self { state: Failing, .. }, Ok(_)) => self.pass(dryrun),
        }
    }

    /// fixed all errors, git commit
    fn pass(self, dryrun: bool) -> Result<Self> {
        commit("savepoint: SAVEPOINT REACHED!", dryrun)?;
        rm_errfile()?;
        Ok(Self {
            state: Passing,
            ..self
        })
    }

    /// test just failed
    fn fail(self) -> Self {
        log(&"Error!".red().bold());
        let _ = create_errfile();
        Self {
            state: Failing,
            ..self
        }
    }
}

/// Clear ansi terminal and put cursor at top-left
fn clear() {
    print!("{esc}[2J{esc}[1;1H", esc = 27 as char);
}

fn log(message: &ColoredString) {
    let prefix = "🏁 CHECKPOINT: ".blue().bold();
    print!("{prefix}");
    println!("{message}");
}

#[expect(clippy::result_large_err)]
fn cmdr(program: &str, args: &[String], quiet: bool) -> Result<Output, Error> {
    let mut command = Command::with_args(program, args);
    if quiet {
        let command = command.enable_capture();
        command.combine_output = true;
    }
    command.log_command = false;
    command.run()
}
#[allow(clippy::panic_in_result_fn)]
#[allow(clippy::panic)]
fn main() -> Result<()> {
    color_eyre::install()?;
    let cli = Cli::parse();
    match cli {
        Cli::Watch {
            filetype,
            command,
            dryrun,
            clear,
            quiet,
        } => watch(&filetype, &command, dryrun, clear, quiet),
        Cli::Complete { no_delete } => complete(no_delete),
    }
}

fn watch(
    extension: &str,
    command: &[String],
    dryrun: bool,
    clear_screen: bool,
    quiet: bool,
) -> Result<()> {
    // INFO: Setup
    let program = command
        .first()
        .ok_or_else(|| eyre!("Missing argument: COMMAND"))?;
    let args = command.get(1..).ok_or_else(|| eyre!("no program arg"))?;

    //INFO: File Watcher
    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let mut watcher = notify::recommended_watcher(tx)?;
    watcher.watch(Path::new("."), RecursiveMode::Recursive)?;
    let mut machine = SavePoint::new(program, args);
    //INFO: Main UI Loop
    loop {
        log(&"Monitoring...".white().bold());
        machine = machine.test(program, dryrun, quiet)?;
        blockforfile(&rx, &extension);
        if clear_screen {
            clear();
        }
    }
}

fn complete(no_delete: bool) -> Result<()> {
    log(&"Completing...".white().bold());
    checkout_base_branch()?;
    merge_tmp_branch()?;
    if !no_delete {
        delete_tmp_branch()?;
    }
    log(&"Completed - Ready for commit".white());
    Ok(())
}

fn blockforfile(rx: &Receiver<Result<Event, notify::Error>>, extension: &str) {
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(Ok(Event {
                kind: EventKind::Modify(_),
                paths,
                ..
            })) if paths.first().map(|p| p.extension()) == Some(Some(OsStr::new(extension))) => {
                break;
            }
            _ => {
                // ignoring
            }
        }
    }
    while rx.recv_timeout(Duration::from_millis(100)).is_ok() {
        // DRAIN THE CHANNEL
    }
}

fn commit(msg: &str, dryrun: bool) -> Result<()> {
    if dryrun {
        log(&"(dry run) Autosaving!".green().bold());
        return Ok(());
    }
    log(&"Autosaving!".green().bold());
    switch_to_savepoint_branch()?;
    let mut command = Command::with_args("git", ["commit", "-am", msg]);
    command.log_command = false;
    if command.run().is_ok() {
        Ok(())
    } else {
        log(&"Fatal error!".red().bold());
        Err(eyre!("Git command error.")
            .with_suggestion(|| "Consider manually removing the `.checkpoint.error` file"))
    }
}

fn switch_to_savepoint_branch() -> Result<()> {
    let current_branch_name = get_current_branch_name()?;
    if !current_branch_name.ends_with(GIT_BRANCH_SUFFIX) {
        let new_branch = get_savepoint_branch_name()?;
        dbg!(&new_branch);
        checkout_branch(&new_branch, true)?;
    }
    Ok(())
}

fn get_savepoint_branch_name() -> Result<String> {
    let branch = get_current_branch_name()?;
    if branch.ends_with(GIT_BRANCH_SUFFIX) {
        Ok(branch)
    } else {
        Ok(branch + GIT_BRANCH_SUFFIX)
    }
}

fn get_current_branch_name() -> Result<String> {
    let mut command = Command::with_args("git", ["branch", "--show-current"]);
    command.log_command = false;
    command.capture = true;
    if let Ok(output) = command.run()
        && output.status.success()
        && let Ok(output) = String::from_utf8(output.stdout)
    {
        let output = output.trim();
        Ok(output.into())
    } else {
        log(&"Fatal error!".red().bold());
        Err(eyre!("Git branch error.")
            .with_suggestion(|| "Does the current branch consist of valid UTF characters?"))
    }
}

fn checkout_base_branch() -> Result<()> {
    let current_name = get_current_branch_name()?;
    if let Some(base_name) = current_name.strip_suffix(GIT_BRANCH_SUFFIX) {
        checkout_branch(base_name, false)?;
    }

    Ok(())
}

fn checkout_branch(branch_name: &str, create: bool) -> Result<()> {
    let mut command = Command::with_args("git", ["switch"]);
    if create {
        command.add_arg("-c");
    }
    command.add_arg(branch_name);
    command.log_command = false;
    let result = command.run();
    if result.is_err() {
        log(&"Fatal error!".red().bold());
        Err(eyre!("Git branch switch or create error."))?;
    } else if let Ok(output) = result
        && !output.status.success()
    {
        log(&"Fatal error!".red().bold());
        Err(eyre!("Git branch switch or create error."))?;
    }
    Ok(())
}

fn merge_tmp_branch() -> Result<()> {
    let tmp_branch = get_savepoint_branch_name()?;
    let mut command = Command::with_args("git", ["merge", "--squash", &tmp_branch]);
    command.log_command = false;
    let result = command.run();
    if result.is_err() {
        log(&"Fatal merge error!".red().bold());
        Err(eyre!("Git merge error."))?;
    } else if let Ok(output) = result
        && !output.status.success()
    {
        log(&"Fatal merge error!".red().bold());
        Err(eyre!("Git merge error."))?;
    }

    Ok(())
}

fn delete_tmp_branch() -> Result<()> {
    let tmp_branch = get_savepoint_branch_name()?;
    let mut command = Command::with_args("git", ["branch", "-D", &tmp_branch]);
    let result = command.run();
    if result.is_err() {
        log(&"Fatal branch-delete error!".red().bold());
        Err(eyre!("Git branch-delete error."))?;
    } else if let Ok(output) = result
        && !output.status.success()
    {
        log(&"Fatal branch-delete error!".red().bold());
        Err(eyre!("Git branch-delete error."))?;
    }

    Ok(())
}

fn create_errfile() -> Result<()> {
    let mut command = Command::with_args("touch", [ERRFILE]);
    command.log_command = false;
    command.run()?;
    Ok(())
}

fn rm_errfile() -> Result<()> {
    let mut command = Command::with_args("rm", [ERRFILE]);
    command.log_command = false;
    command.run()?;
    Ok(())
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use rstest::*;

    use super::*;

    #[rstest]
    #[case(State::Passing, "which", "which")]
    #[case(State::Failing, "which", "nonexistingbin12345")]
    #[timeout(Duration::from_secs(1))]
    // TODO: Refactor this
    fn app_test(#[case] state: State, #[case] program: &str, #[case] params: String) {
        let params = &[params];
        let app = SavePoint::new(program, params);
        let run = app.test(program, true, true);
        assert_eq!(run.unwrap().state, state);
    }
}
