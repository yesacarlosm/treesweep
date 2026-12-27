//! Lists old git worktrees and generated folders, then deletes the ones you tick.

mod config;
mod disk;
mod git;
mod procs;
mod remove;
mod scan;
#[cfg(test)]
mod tests;
mod ui;

use std::io::IsTerminal;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};

use config::Config;
use scan::{Item, Kind, Scope, scan};

/// List and delete old git worktrees, Rust builds, node_modules and build caches.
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
    /// Days without activity before node_modules counts as old
    #[arg(long, global = true, value_name = "N")]
    node_days: Option<u64>,
    /// Do not ask GitHub about pull requests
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
    },
    /// Only Rust build folders
    Rust,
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

fn main() -> ExitCode {
    // The tick list hides the cursor, so Ctrl+C has to bring it back.
    let _ = ctrlc::set_handler(|| {
        let _ = console::Term::stderr().show_cursor();
        std::process::exit(130);
    });
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("treesweep: {e:#}");
            ExitCode::FAILURE
        }
    }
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
        javascript_and_caches: true,
        pull_requests: !cli.options.offline,
    };
    match cli.command {
        Some(Command::List { json }) => {
            let report = look(&config, everything)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report.items)?);
            } else {
                ui::print_list(&report);
            }
            Ok(ExitCode::SUCCESS)
        }
        Some(Command::Rust) => {
            let only_rust = Scope {
                worktrees: false,
                javascript_and_caches: false,
                pull_requests: false,
                ..everything
            };
            pick_and_delete(&config, only_rust)
        }
        Some(Command::Rm { name }) => remove_named(&config, everything, &name),
        _ => pick_and_delete(&config, everything),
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
    if std::io::stderr().is_terminal() {
        eprintln!("Looking for worktrees and builds...");
    }
    let report = scan(config, scope)?;
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    Ok(report)
}

fn pick_and_delete(config: &Config, scope: Scope) -> Result<ExitCode> {
    need_terminal()?;
    let report = look(config, scope)?;
    match ui::choose(&report)? {
        Some(items) if !items.is_empty() => delete(items),
        _ => {
            eprintln!("Nothing deleted.");
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn remove_named(config: &Config, scope: Scope, name: &str) -> Result<ExitCode> {
    need_terminal()?;
    let report = look(
        config,
        Scope {
            rust: false,
            javascript_and_caches: false,
            ..scope
        },
    )?;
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
            delete(vec![item])
        }
        many => {
            let names: Vec<&str> = many.iter().map(|i| i.name.as_str()).collect();
            bail!("{name} matches several worktrees: {}", names.join(", "))
        }
    }
}

fn delete(items: Vec<&Item>) -> Result<ExitCode> {
    let items = ui::confirm(items)?;
    if items.is_empty() {
        eprintln!("Nothing deleted.");
        return Ok(ExitCode::SUCCESS);
    }
    let home = config::home().context("HOME is not set")?;
    let before = disk::free_space(&home);
    let mut failed = false;
    for item in items {
        match remove::remove(item) {
            Ok(()) => eprintln!("deleted  {}", item.name),
            Err(e) => {
                failed = true;
                eprintln!("KEPT     {}: {e:#}", item.name);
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
        "\nOld after: worktrees {}d, Rust {}d, caches {}d, node_modules {}d",
        d.worktrees, d.rust, d.caches, d.node_modules
    );
    Ok(())
}
