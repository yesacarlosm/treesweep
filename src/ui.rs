//! The list, the tick boxes and the confirmations.

use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::Result;
use console::{Term, style, truncate_str};
use dialoguer::{Input, MultiSelect, theme::ColorfulTheme};

use crate::scan::{Item, Kind, Report, plural, printable};

pub fn size(bytes: u64) -> String {
    #[allow(clippy::cast_precision_loss, reason = "only shown to one decimal")]
    let b = bytes as f64;
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.0} KB", b / 1e3),
        1_000_000..1_000_000_000 => format!("{:.0} MB", b / 1e6),
        _ => format!("{:.1} GB", b / 1e9),
    }
}

/// The worktree among `shown` that holds this item.
fn parent<'a>(item: &Item, shown: &[&'a Item]) -> Option<&'a Item> {
    let holds = |w: &&&Item| w.kind == Kind::Worktree && w.checkout == item.checkout;
    if item.kind == Kind::Worktree {
        return None;
    }
    shown.iter().find(holds).copied()
}

/// The name, shortened under its worktree's row because that row already says the rest.
fn label(item: &Item, shown: &[&Item]) -> String {
    let Some(worktree) = parent(item, shown) else {
        return item.name.clone();
    };
    let rest = item.name.strip_prefix(&worktree.name).unwrap_or(&item.name);
    let rest = rest.trim_start_matches(['/', ' ']);
    if item.kind == Kind::NodeModules {
        return format!("└ node_modules {rest}").trim_end().to_owned();
    }
    format!("└ {rest}")
}

/// Column widths shared by the rows of one list.
#[derive(Clone, Copy)]
struct Widths {
    caution: usize,
    name: usize,
}

impl Widths {
    fn of(items: &[&Item]) -> Self {
        let widest = |texts: &mut dyn Iterator<Item = &str>| {
            texts.map(console::measure_text_width).max().unwrap_or(0)
        };
        Self {
            caution: widest(&mut items.iter().filter_map(|i| i.caution.as_deref())),
            name: items
                .iter()
                .map(|i| console::measure_text_width(&label(i, items)))
                .max()
                .unwrap_or(0)
                .min(52),
        }
    }
}

/// One line per item. The warning and the size come first, so a narrow window cannot cut them off.
fn row(item: &Item, shown: &[&Item], widths: Widths) -> String {
    let freed = match item.kind {
        Kind::StaleRecords => String::new(),
        _ if item.partial => "?".into(),
        _ => size(item.freed_bytes),
    };
    let text = format!(
        "{freed:>7}  {}",
        details(item, &label(item, shown), widths.name)
    );
    if widths.caution == 0 {
        return text;
    }
    let caution = item.caution.as_deref().unwrap_or_default();
    format!("{caution:<width$}  {text}", width = widths.caution)
}

fn details(item: &Item, label: &str, name_width: usize) -> String {
    let name =
        console::pad_str(label, name_width, console::Alignment::Left, Some("…")).into_owned();
    if item.kind == Kind::StaleRecords {
        return name;
    }
    let idle = item.days_idle.map_or_else(
        || "?".into(),
        |d| {
            if d == 0 {
                "today".into()
            } else {
                format!("{d}d ago")
            }
        },
    );
    let mut line = format!("{name}  {idle:>8}");
    if item.listed_bytes > item.freed_bytes + item.freed_bytes / 10 + 1_000_000 {
        line.push_str(&format!("  ({} listed)", size(item.listed_bytes)));
    }
    if let Some(tool) = &item.tool {
        line.push_str(&format!("  {tool}"));
    }
    if !item.notes.is_empty() {
        line.push_str(&format!("  {}", item.notes.join(", ")));
    }
    line
}

pub fn print_list(report: &Report, footer: &str) {
    if report.items.is_empty() {
        println!("Nothing to clean.");
        return;
    }
    let all: Vec<&Item> = report.items.iter().collect();
    let widths = Widths::of(&all);
    let mut kind = None;
    for item in &all {
        let section = parent(item, &all).map_or(item.kind, |w| w.kind);
        if kind != Some(section) {
            kind = Some(section);
            println!("\n{}", style(section.title()).bold());
        }
        let mark = match (&item.blocked, item.ticked) {
            (Some(_), _) => "-",
            (None, true) => "x",
            (None, false) => " ",
        };
        let reason = item
            .blocked
            .as_ref()
            .map(|b| format!("  KEPT: {b}"))
            .unwrap_or_default();
        println!("  [{mark}] {}{reason}", row(item, &all, widths));
    }
    let ticked: Vec<&Item> = report.items.iter().filter(|i| i.ticked).collect();
    println!(
        "\nSuggested [x]: {}, freeing about {}",
        plural(ticked.len(), "item"),
        size(total(&ticked))
    );
    if report.items.iter().any(|i| i.partial) {
        println!("\"?\" means that only the tool itself knows how much it can free.");
    }
    println!(
        "Sizes show what deleting really frees; \"listed\" is the size the folder appears to have."
    );
    if report.items.iter().any(|i| parent(i, &all).is_some()) {
        println!("Deleting a worktree also deletes the folders under it (└).");
    }
    if !footer.is_empty() {
        println!("{footer}");
    }
}

/// Adds up the space, without counting builds inside a chosen worktree twice.
fn total(items: &[&Item]) -> u64 {
    without_covered(items).iter().map(|i| i.freed_bytes).sum()
}

/// Drops builds that go away together with a chosen worktree.
fn without_covered<'a>(items: &[&'a Item]) -> Vec<&'a Item> {
    let worktrees: HashSet<&PathBuf> = items
        .iter()
        .filter(|i| i.kind == Kind::Worktree)
        .map(|i| &i.checkout)
        .collect();
    items
        .iter()
        .filter(|i| i.kind == Kind::Worktree || !worktrees.contains(&i.checkout))
        .copied()
        .collect()
}

/// Adds under each worktree the folders that go away with it.
fn with_contents<'a>(items: &[&'a Item], report: &'a Report) -> Vec<&'a Item> {
    items
        .iter()
        .flat_map(|item| {
            let inside = report.items.iter().filter(move |i| {
                item.kind == Kind::Worktree
                    && i.kind != Kind::Worktree
                    && i.checkout == item.checkout
            });
            std::iter::once(*item).chain(inside)
        })
        .collect()
}

/// Lets the user tick rows. `None` means they cancelled.
pub fn choose(report: &Report) -> Result<Option<Vec<&Item>>> {
    let (kept, open): (Vec<&Item>, Vec<&Item>) =
        report.items.iter().partition(|i| i.blocked.is_some());
    if !kept.is_empty() {
        eprintln!("{}", style("Kept, not offered:").bold());
        for item in &kept {
            eprintln!(
                "  {}: {}",
                item.name,
                item.blocked.as_deref().unwrap_or_default()
            );
        }
        eprintln!();
    }
    if open.is_empty() {
        eprintln!("Nothing to clean.");
        return Ok(None);
    }
    let term = Term::stderr();
    let columns = usize::from(term.size().1);
    let mut widths = Widths::of(&open);
    widths.name = widths.name.min(columns / 2);
    let rows: Vec<(String, bool)> = open
        .iter()
        .map(|i| (tick_row(i, &open, widths, columns), i.ticked))
        .collect();
    let picked = MultiSelect::with_theme(&ColorfulTheme::default())
        .with_prompt("Space ticks, A ticks all, Enter continues, Esc cancels")
        .items_checked(rows)
        .max_length(usize::from(term.size().0).saturating_sub(6).clamp(5, 25))
        .report(false)
        .interact_on_opt(&term)?;
    Ok(picked.map(|p| without_covered(&p.into_iter().map(|i| open[i]).collect::<Vec<_>>())))
}

fn tick_row(item: &Item, shown: &[&Item], widths: Widths, columns: usize) -> String {
    let kind = item.kind.word();
    // A wrapped row would break redrawing the list.
    let line = format!("{kind:<8}  {}", row(item, shown, widths));
    truncate_str(&line, columns.saturating_sub(8), "…").into_owned()
}

/// Asks for a final yes, then for each item that would lose unsaved work.
pub fn confirm<'a>(items: Vec<&'a Item>, report: &'a Report) -> Result<Vec<&'a Item>> {
    let shown = with_contents(&items, report);
    let widths = Widths::of(&shown);
    let print = |group: &[&Item]| {
        for item in with_contents(group, report) {
            let kind = style(item.kind.title()).dim();
            eprintln!("  {}  {kind}", row(item, &shown, widths));
        }
    };
    let (suggested, added): (Vec<&Item>, Vec<&Item>) = items.iter().partition(|i| i.ticked);
    if !suggested.is_empty() {
        eprintln!("\n{}", style("To delete, as suggested:").bold());
        print(&suggested);
    }
    // Last, so it is right above the question.
    if !added.is_empty() {
        let title = format!("To delete, NOT suggested ({}):", added.len());
        eprintln!("\n{}", style(title).red().bold());
        print(&added);
    }
    let more = if items.iter().any(|i| i.partial) {
        ", plus what the tools marked ? find unused"
    } else {
        ""
    };
    let branches = if items.iter().any(|i| i.kind == Kind::Worktree) {
        " Branches are kept."
    } else {
        ""
    };
    eprintln!(
        "\nFrees about {}{more}. This cannot be undone.{branches}\n",
        size(total(&items))
    );
    let mut question = format!("Type yes to delete {}", plural(items.len(), "item"));
    if !added.is_empty() {
        question.push_str(&format!(", {} NOT suggested", added.len()));
    }
    if ask(&question)? != "yes" {
        return Ok(Vec::new());
    }
    let mut confirmed = Vec::new();
    for item in items {
        if item.risky() {
            let what = if item.changes > 0 {
                format!(
                    "{} would be lost forever",
                    plural(item.changes, "uncommitted file")
                )
            } else {
                "unsaved work cannot be checked".to_owned()
            };
            eprintln!("\n{} {}: {what}", style("Warning").red().bold(), item.name);
            let word = item
                .checkout
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            if ask(&format!("Type {} to delete it anyway", printable(&word)))? != word {
                eprintln!("Kept {}", item.name);
                continue;
            }
        }
        confirmed.push(item);
    }
    Ok(confirmed)
}

fn ask(prompt: &str) -> Result<String> {
    let answer: String = Input::with_theme(&ColorfulTheme::default())
        .with_prompt(prompt)
        .allow_empty(true)
        .interact_text_on(&Term::stderr())?;
    Ok(answer.trim().to_owned())
}

pub fn ask_folder(prompt: &str) -> Result<String> {
    ask(prompt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_window_should_still_show_the_warning_and_size() {
        let mut item = Item::new(
            Kind::Worktree,
            "a-repository/with-a-very-long-worktree-name".into(),
            Vec::new(),
            PathBuf::new(),
        );
        item.caution = Some("2 UNCOMMITTED".into());
        item.freed_bytes = 348_000_000;
        let line = tick_row(&item, &[&item], Widths::of(&[&item]), 50);
        assert!(line.contains("2 UNCOMMITTED   348 MB"), "{line}");
    }

    #[test]
    fn folder_should_be_shortened_only_under_its_own_worktree() {
        let item = |kind, name: &str, checkout: &str| {
            Item::new(kind, name.into(), Vec::new(), PathBuf::from(checkout))
        };
        let worktree = item(Kind::Worktree, "app/one", "/one");
        let inside = item(Kind::Rust, "app/one/core/target", "/one");
        let elsewhere = item(Kind::Rust, "app/target", "/app");
        let shown = [&worktree, &inside, &elsewhere];
        assert_eq!(label(&inside, &shown), "└ core/target");
        assert_eq!(label(&elsewhere, &shown), "app/target");
        assert_eq!(label(&inside, &[&inside]), "app/one/core/target");
    }

    #[test]
    fn confirmation_should_show_what_goes_away_with_a_worktree() {
        let item = |kind, name: &str, checkout: &str| {
            Item::new(kind, name.into(), Vec::new(), PathBuf::from(checkout))
        };
        let report = Report {
            items: vec![
                item(Kind::Worktree, "app/one", "/one"),
                item(Kind::Output, "app/one/.sst", "/one"),
                item(Kind::Rust, "app/target", "/app"),
            ],
            warnings: Vec::new(),
        };
        let names = |chosen: &[&Item]| -> Vec<String> {
            with_contents(chosen, &report)
                .iter()
                .map(|i| i.name.clone())
                .collect()
        };
        assert_eq!(names(&[&report.items[0]]), ["app/one", "app/one/.sst"]);
        assert_eq!(names(&[&report.items[2]]), ["app/target"]);
    }

    #[test]
    fn unknown_savings_should_not_look_like_a_promise() {
        let mut item = Item::new(
            Kind::PackageCache,
            "uv".into(),
            Vec::new(),
            PathBuf::from("/uv"),
        );
        item.partial = true;
        item.listed_bytes = 60_000_000_000;
        let line = row(&item, &[&item], Widths::of(&[&item]));
        assert!(line.trim_start().starts_with("?  uv"), "{line}");
        assert!(line.contains("(60.0 GB listed)"), "{line}");
        assert_eq!(total(&[&item]), 0);
    }
}
