//! Relocate command - move directories and update all path references

use anyhow::{Context, Result};
use colored::Colorize;
use std::fs;
use std::path::{Path, PathBuf};

use crate::Context as AppContext;
use crate::cli::RelocateCommand;
use crate::paths;
use crate::scanner::{PathReference, ShellScanner};
use crate::state::{BossaState, TrackedSymlink};
use crate::ui;

pub fn run(ctx: &AppContext, cmd: RelocateCommand) -> Result<()> {
    run_with_confirmation(ctx, cmd, &mut ui::TerminalConfirm)
}

fn run_with_confirmation(
    _ctx: &AppContext,
    cmd: RelocateCommand,
    confirm: &mut dyn declarative::ConfirmCallback,
) -> Result<()> {
    let from_path = paths::expand(&cmd.from);
    let to_path = paths::expand(&cmd.to);

    ui::header("Relocate");
    println!("  From: {}", from_path.display());
    println!("  To:   {}", to_path.display());
    println!();

    // Validate paths
    if !to_path.exists() {
        anyhow::bail!(
            "Destination does not exist: {}\nCreate it first or use --force",
            to_path.display()
        );
    }

    // Scan for references
    ui::header("Scanning for references...");

    let scanner = ShellScanner::new(&from_path);
    let shell_refs = scanner.scan_all()?;

    // Load state to find managed symlinks
    let mut state = BossaState::load()?;
    let symlink_refs: Vec<TrackedSymlink> = state
        .symlinks
        .find_by_source_prefix(&from_path)
        .into_iter()
        // Whole path components only: `dots` is not a prefix of `dots-new`. With
        // the destination inside the old folder, what is there has moved already.
        .filter(|link| {
            let source = Path::new(&link.source);
            source.starts_with(&from_path)
                && !(to_path.starts_with(&from_path) && source.starts_with(&to_path))
        })
        .cloned()
        .collect();

    // Display findings
    println!();
    if !shell_refs.is_empty() {
        ui::header(&format!("Shell Config References ({})", shell_refs.len()));
        for r in &shell_refs {
            println!(
                "  {}:{} [{}]",
                r.file.display(),
                r.line,
                format!("{:?}", r.ref_type).dimmed()
            );
            println!("    {}", r.content.trim());
            println!(
                "    {} {}",
                "->".cyan(),
                ShellScanner::replace_path(
                    &r.content,
                    from_path.to_string_lossy().as_ref(),
                    to_path.to_string_lossy().as_ref()
                )
                .trim()
            );
            println!();
        }
    }

    if !symlink_refs.is_empty() {
        ui::header(&format!("Managed Symlinks ({})", symlink_refs.len()));
        for s in &symlink_refs {
            let new_source = relocated(s, &from_path, &to_path);
            println!("  {} -> {}", s.target, s.source);
            match tracked_link(s, &new_source) {
                TrackedLink::Moved(current) => println!(
                    "    {} it points to {}, so it is kept",
                    "!".yellow(),
                    current.display()
                ),
                TrackedLink::Gone => {
                    println!("    {} no link there, so nothing changes", "!".yellow());
                }
                _ => println!(
                    "    {} {} -> {}",
                    "->".cyan(),
                    s.target,
                    new_source.display()
                ),
            }
            println!();
        }
    }

    let total = shell_refs.len() + symlink_refs.len();
    if total == 0 {
        println!("{}", "No references found.".dimmed());
        return Ok(());
    }

    // Summary
    println!();
    println!(
        "Found {} shell references, {} managed symlinks",
        shell_refs.len(),
        symlink_refs.len()
    );

    if cmd.scan_only {
        println!();
        println!(
            "{}",
            "Scan complete. Use without --scan-only to apply changes.".dimmed()
        );
        return Ok(());
    }

    if cmd.dry_run {
        println!();
        println!("{}", "Dry run - no changes made.".dimmed());
        return Ok(());
    }

    // Confirm
    if !bossa::confirm_apply(cmd.yes, "Proceed with updates?", confirm)
        .context("Confirmation unavailable; no changes attempted")?
    {
        anyhow::bail!("Relocation cancelled; no changes attempted");
    }

    // Apply changes
    println!();
    ui::header("Applying changes...");

    // Update shell configs
    if cmd.update_configs || !cmd.symlink {
        // One rewrite covers every line of a file; a second one would back up
        // the rewritten text, and replace twice if the new path contains the old
        let mut updated = std::collections::BTreeSet::new();
        for r in &shell_refs {
            // Two names can be one file, through a link
            let file = fs::canonicalize(&r.file).unwrap_or_else(|_| r.file.clone());
            if updated.insert(file) {
                update_shell_config(r, &from_path, &to_path, !cmd.no_backup)?;
            }
        }
    }

    // Update managed symlinks
    let mut recorded = false;
    for s in &symlink_refs {
        let new_source = relocated(s, &from_path, &to_path);
        if update_symlink(s, &new_source)? {
            // Keep the record in step, so that the next relocation finds it
            state.symlinks.remove(&s.target);
            state.symlinks.add(TrackedSymlink {
                source: new_source.to_string_lossy().into_owned(),
                ..s.clone()
            });
            recorded = true;
        }
    }
    if recorded {
        state
            .save()
            .context("State recording failed; earlier symlink effects may remain")?;
    }

    // Create fallback symlink if requested
    if cmd.symlink && !from_path.exists() {
        create_fallback_symlink(&from_path, &to_path)?;
    }

    println!();
    println!("{} Relocation complete!", "✓".green());

    Ok(())
}

fn update_shell_config(
    reference: &PathReference,
    from: &Path,
    to: &Path,
    backup: bool,
) -> Result<()> {
    let content = fs::read_to_string(&reference.file)
        .with_context(|| format!("Failed to read {}", reference.file.display()))?;

    let new_content = content.replace(
        from.to_string_lossy().as_ref(),
        to.to_string_lossy().as_ref(),
    );

    if backup {
        let backup_path = crate::paths::backup_path(&reference.file);
        fs::copy(&reference.file, &backup_path)
            .with_context(|| format!("Failed to backup {}", reference.file.display()))?;
        println!("  {} Backed up {}", "->".dimmed(), backup_path.display());
    }

    fs::write(&reference.file, new_content)
        .with_context(|| format!("Failed to write {}", reference.file.display()))?;

    println!("  {} Updated {}", "✓".green(), reference.file.display());

    Ok(())
}

/// Where a tracked link should lead after the move
fn relocated(symlink: &TrackedSymlink, from: &Path, to: &Path) -> PathBuf {
    match Path::new(&symlink.source).strip_prefix(from) {
        Ok(rest) if !rest.as_os_str().is_empty() => to.join(rest),
        _ => to.to_path_buf(),
    }
}

/// What is at the place of a tracked link
enum TrackedLink {
    /// The link as it was recorded
    Recorded,
    /// Already leading to the new place
    Relocated,
    /// A link that leads somewhere else, which is not ours to replace
    Moved(PathBuf),
    /// No link
    Gone,
}

fn tracked_link(symlink: &TrackedSymlink, new_source: &Path) -> TrackedLink {
    match fs::read_link(&symlink.target) {
        Ok(current) if current == Path::new(&symlink.source) => TrackedLink::Recorded,
        Ok(current) if current == new_source => TrackedLink::Relocated,
        Ok(current) => TrackedLink::Moved(current),
        Err(_) => TrackedLink::Gone,
    }
}

/// Point a tracked link at `new_source`. Returns whether it now leads there.
fn update_symlink(symlink: &TrackedSymlink, new_source: &Path) -> Result<bool> {
    let target = Path::new(&symlink.target);
    match tracked_link(symlink, new_source) {
        TrackedLink::Recorded => {
            fs::remove_file(target)?;
            std::os::unix::fs::symlink(new_source, target)?;
            println!(
                "  {} Updated {} -> {}",
                "✓".green(),
                target.display(),
                new_source.display()
            );
        }
        TrackedLink::Relocated => {}
        TrackedLink::Moved(current) => {
            println!(
                "  {} Keeping {}: it points to {}, not to {}",
                "!".yellow(),
                target.display(),
                current.display(),
                symlink.source
            );
            return Ok(false);
        }
        TrackedLink::Gone => return Ok(false),
    }
    Ok(true)
}

fn create_fallback_symlink(from: &PathBuf, to: &PathBuf) -> Result<()> {
    // Create parent directory if needed
    if let Some(parent) = from.parent() {
        fs::create_dir_all(parent)?;
    }

    std::os::unix::fs::symlink(to, from).with_context(|| {
        format!(
            "Failed to create symlink {} -> {}",
            from.display(),
            to.display()
        )
    })?;

    println!(
        "  {} Created fallback symlink: {} -> {}",
        "✓".green(),
        from.display(),
        to.display()
    );

    Ok(())
}
