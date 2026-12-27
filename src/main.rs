//! Lists old git worktrees and generated folders, then deletes the ones you tick.

mod caches;
mod config;
mod disk;
mod git;
mod pnpm;
mod procs;
mod remove;
mod scan;
#[cfg(test)]
mod tests;
mod ui;
mod update;

use std::io::IsTerminal;
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};

use config::Config;
use scan::{Item, Kind, Scope, printable, scan};

/// List and delete old git worktrees, builds, node_modules, Python environments and caches.
///
/// Without a command it lists everything, lets you tick what to delete, and asks before deleting.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(flatten)]
    options: Options,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Args)]
struct Options {
    /// Days without activity before worktrees, Rust builds and caches count as old
    #[arg(long, global = true, value_name = "N")]
    days: Option<u64>,
    /// Days without activity before node_modules and Python environments count as old
    #[arg(long, global = true, value_name = "N")]
    node_days: Option<u64>,
    /// Do not ask GitHub about pull requests or a newer version
    #[arg(long, global = true)]
    offline: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Only list; never delete
    List {
        /// Print JSON
        #[arg(long)]
        json: bool,
        /// List the shared package caches instead
        #[arg(long)]
        caches: bool,
    },
    /// Only Rust build folders
    Rust,
    /// Clean the shared caches of uv, pnpm, npm and Bun with their own commands
    Caches,
    /// Delete one worktree, by folder or branch name
    Rm { name: String },
    /// Choose the folders to scan
    Setup,
    /// Show or change the settings
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Show the settings
    Show,
    /// Scan another folder
    Add { folder: String },
    /// Stop scanning a folder
    Remove { folder: String },
}

const CACHES_HINT: &str =
    "Shared caches of uv, pnpm, npm and Bun are not in this list; see `treesweep caches`.";

/// Set once files start being deleted, so cancelling never claims that nothing was.
static DELETING: AtomicBool = AtomicBool::new(false);
static CANCELLED: AtomicBool = AtomicBool::new(false);

fn main() -> ExitCode {
    let _ = ctrlc::set_handler(|| cancel());
    // More threads than this only wait for each other inside the file system.
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(6));
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global();
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(e) if was_interrupted(&e) => cancel(),
        Err(e) => {
            eprintln!("treesweep: {}", printable(&format!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}

/// Ctrl+C at a prompt arrives both as a signal and as a read error.
fn was_interrupted(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<dialoguer::Error>(),
        Some(dialoguer::Error::IO(e)) if e.kind() == std::io::ErrorKind::Interrupted
    )
}

fn cancel() -> ! {
    if CANCELLED.swap(true, Ordering::SeqCst) {
        // Another thread is already printing the message and exiting.
        loop {
            std::thread::park();
        }
    }
    // The tick list hides the cursor, so it has to come back.
    let _ = console::Term::stderr().show_cursor();
    if DELETING.load(Ordering::SeqCst) {
        eprintln!(
            "\nStopped. The items marked deleted are gone, and the next one may be partly deleted."
        );
    } else {
        eprintln!("\nCancelled. Nothing deleted.");
    }
    std::process::exit(130)
}

fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Some(Command::Setup) => {
            setup(Config::load()?.unwrap_or_default())?;
            return Ok(ExitCode::SUCCESS);
        }
        Some(Command::Config { action }) => return configure(action),
        _ => {}
    }
    let mut config = match Config::load()? {
        Some(c) => c,
        None if is_interactive() => setup(Config::default())?,
        None => bail!("not set up yet; run `treesweep setup`, or `treesweep config add <folder>`"),
    };
    if let Some(days) = cli.options.days {
        config.days.worktrees = days;
        config.days.rust = days;
        config.days.caches = days;
    }
    if let Some(days) = cli.options.node_days {
        config.days.node_modules = days;
    }
    let everything = Scope {
        worktrees: true,
        rust: true,
        other_builds: true,
        pull_requests: !cli.options.offline,
    };
    let json = matches!(cli.command, Some(Command::List { json: true, .. }));
    let update = (config.update_check && !cli.options.offline && !json && is_interactive())
        .then(update::check);
    let result = act(cli.command, &config, everything);
    if let Some(notice) = update.and_then(|u| u.join().ok()).flatten() {
        eprintln!("\n{notice}");
    }
    result
}

fn act(command: Option<Command>, config: &Config, everything: Scope) -> Result<ExitCode> {
    match command {
        Some(Command::List { json, caches }) => {
            let (report, footer) = if caches {
                (look_at_caches()?, "")
            } else {
                (look(config, everything)?, CACHES_HINT)
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&report.items)?);
            } else {
                ui::print_list(&report, footer);
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Rust) => {
            let only_rust = Scope {
                worktrees: false,
                other_builds: false,
                pull_requests: false,
                ..everything
            };
            need_terminal()?;
            pick_and_delete(&look(config, only_rust)?)
        }
        Some(Command::Caches) => {
            need_terminal()?;
            pick_and_delete(&look_at_caches()?)
        }
        Some(Command::Rm { name }) => remove_named(config, everything, &name),
        _ => {
            need_terminal()?;
            pick_and_delete(&look(config, everything)?)
        }
    }
}

fn is_interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

fn need_terminal() -> Result<()> {
    if !is_interactive() {
        bail!(
            "deleting needs a terminal, so that a person confirms it; use `treesweep list` in scripts"
        );
    }
    Ok(())
}

fn look(config: &Config, scope: Scope) -> Result<scan::Report> {
    let term = console::Term::stderr();
    let shown = Mutex::new(0);
    let progress = |done: usize, total: usize| {
        // Checks finish on several threads, so an older count may arrive late.
        let Ok(mut last) = shown.lock() else { return };
        if term.is_term() && done >= *last {
            *last = done;
            let _ = term.clear_line();
            let _ = term.write_str(&format!("Checked {done} of {total} checkouts..."));
        }
    };
    if term.is_term() {
        let _ = term.write_str("Looking for repositories...");
    }
    let report = scan(config, scope, &progress);
    if term.is_term() {
        let _ = term.clear_line();
    }
    let report = report?;
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    Ok(report)
}

fn look_at_caches() -> Result<scan::Report> {
    let term = console::Term::stderr();
    if term.is_term() {
        let _ = term.write_str("Measuring package caches, which can take a minute...");
    }
    let report = caches::list();
    if term.is_term() {
        let _ = term.clear_line();
    }
    report
}

fn pick_and_delete(report: &scan::Report) -> Result<ExitCode> {
    match ui::choose(report)? {
        Some(items) if !items.is_empty() => delete(items, report),
        _ => {
            eprintln!("Nothing deleted.");
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn remove_named(config: &Config, scope: Scope, name: &str) -> Result<ExitCode> {
    need_terminal()?;
    // Builds are included, to show what goes away with the worktree.
    let report = look(config, scope)?;
    let matches: Vec<&Item> = report
        .items
        .iter()
        .filter(|i| matches!(i.kind, Kind::Worktree | Kind::Leftover))
        .filter(|i| {
            i.name == name
                || i.checkout.file_name().is_some_and(|f| f == name)
                || i.branch.as_deref() == Some(name)
        })
        .collect();
    match matches.as_slice() {
        [] => bail!("no worktree is called {name}"),
        [item] => {
            if let Some(reason) = &item.blocked {
                bail!("{} is kept: {reason}", item.name);
            }
            delete(vec![item], &report)
        }
        many => {
            let names: Vec<&str> = many.iter().map(|i| i.name.as_str()).collect();
            bail!("{name} matches several worktrees: {}", names.join(", "))
        }
    }
}

fn delete(items: Vec<&Item>, report: &scan::Report) -> Result<ExitCode> {
    let items = ui::confirm(items, report)?;
    if items.is_empty() {
        eprintln!("Nothing deleted.");
        return Ok(ExitCode::SUCCESS);
    }
    let home = config::home().context("HOME is not set")?;
    let before = disk::free_space(&home);
    let mut failed = false;
    DELETING.store(true, Ordering::SeqCst);
    for item in items {
        match remove::remove(item) {
            Ok(()) if item.kind == Kind::PackageCache => eprintln!("cleaned  {}", item.name),
            Ok(()) => eprintln!("deleted  {}", item.name),
            Err(e) => {
                failed = true;
                eprintln!("KEPT     {}: {}", item.name, printable(&format!("{e:#}")));
            }
        }
    }
    if let (Some(before), Some(after)) = (before, disk::free_space(&home)) {
        eprintln!(
            "\nFree space: {} before, {} now",
            ui::size(before),
            ui::size(after)
        );
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn setup(mut config: Config) -> Result<Config> {
    if !is_interactive() {
        bail!("setup needs a terminal; use `treesweep config add <folder>` instead");
    }
    show(&config)?;
    eprintln!("\nWhich folders hold your repositories? For example ~/code. Leave empty to finish.");
    loop {
        let folder = ui::ask_folder("Folder")?;
        if folder.is_empty() {
            break;
        }
        match config.add(&folder) {
            Ok(true) => eprintln!("added"),
            Ok(false) => eprintln!("already there"),
            Err(e) => eprintln!("{e}"),
        }
    }
    config.save()?;
    eprintln!("Saved to {}", config::path()?.display());
    Ok(config)
}

fn configure(action: Option<ConfigAction>) -> Result<ExitCode> {
    let mut config = Config::load()?.unwrap_or_default();
    match action {
        None | Some(ConfigAction::Show) => show(&config)?,
        Some(ConfigAction::Add { folder }) => {
            let added = config.add(&folder)?;
            config.save()?;
            println!("{}", if added { "added" } else { "already there" });
        }
        Some(ConfigAction::Remove { folder }) => {
            if !config.remove(&folder) {
                bail!("{folder} is not in the settings");
            }
            config.save()?;
            println!("removed");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn show(config: &Config) -> Result<()> {
    println!("Settings: {}", config::path()?.display());
    println!("\nRepository folders:");
    if config.folders.is_empty() {
        println!("  none yet");
    }
    for folder in &config.folders {
        println!("  {}", folder.display());
    }
    println!("\nCoding agent folders:");
    for folder in &config.agent_folders {
        let state = if config::resolve(folder).is_some() {
            ""
        } else {
            "  (not there yet)"
        };
        println!("  {}{state}", folder.display());
    }
    let d = &config.days;
    println!(
        "\nOld after: worktrees {}d, Rust {}d, caches {}d, node_modules and Python {}d",
        d.worktrees, d.rust, d.caches, d.node_modules
    );
    Ok(())
}
