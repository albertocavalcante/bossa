use anyhow::{Context, Result, bail};
use chrono::Utc;
use colored::Colorize;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs as unix_fs;
use std::path::Path;

use crate::cli::CachesCommand;
use crate::config::CachesConfig;
use crate::runner;
use crate::state::{BossaState, TrackedSymlink};
use crate::ui;
use crate::ui::format_size;

/// Get home directory with proper error handling
fn home_dir() -> Result<std::path::PathBuf> {
    dirs::home_dir().context("Could not determine home directory")
}

pub fn run(cmd: CachesCommand) -> Result<()> {
    match cmd {
        CachesCommand::Status => status(),
        CachesCommand::Apply { dry_run } => apply(dry_run),
        CachesCommand::Audit => audit(),
        CachesCommand::Doctor => doctor(),
        CachesCommand::Init { force } => init(force),
    }
}

/// Show current cache status
fn status() -> Result<()> {
    ui::header("Cache Status");

    let config = match CachesConfig::load() {
        Ok(c) => c,
        Err(_) => {
            ui::warn("No caches.toml found. Run 'bossa caches init' to create one.");
            return Ok(());
        }
    };

    // Check drive status
    let drive = &config.external_drive;
    if config.is_drive_mounted() {
        println!(
            "  {} {} mounted at {}",
            "✓".green(),
            drive.name.cyan(),
            drive.mount_point
        );

        // Show cache root size
        let cache_root = config.cache_root();
        if cache_root.exists()
            && let Ok(size) = dir_size(&cache_root)
        {
            println!(
                "    Cache root: {} ({})",
                cache_root.display(),
                format_size(size)
            );
        }
    } else {
        println!(
            "  {} {} not mounted (expected at {})",
            "✗".red(),
            drive.name.cyan(),
            drive.mount_point
        );
        return Ok(());
    }

    println!();
    println!("{}", "Symlinks:".bold());

    for symlink in &config.symlinks {
        let source = config.expand_source(&symlink.source);
        let target = config.target_path(&symlink.target);

        let status = check_symlink_status(&source, &target);
        let icon = match &status {
            SymlinkStatus::Valid => "✓".green(),
            SymlinkStatus::NotCreated => "○".yellow(),
            SymlinkStatus::Broken => "✗".red(),
            SymlinkStatus::NotSymlink => "⚠".yellow(),
        };

        let size_str = if target.exists() {
            if let Ok(size) = dir_size(&target) {
                format!(" ({})", format_size(size))
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        println!(
            "  {} {:<25} → {}{}",
            icon,
            symlink.name.cyan(),
            symlink.target,
            size_str.dimmed()
        );

        if matches!(status, SymlinkStatus::Broken) {
            println!("      {} Symlink target missing", "↳".dimmed());
        } else if matches!(status, SymlinkStatus::NotSymlink) {
            println!("      {} Source exists but is not a symlink", "↳".dimmed());
        }
    }

    // Show bazelrc status
    if let Some(bazelrc) = &config.bazelrc {
        println!();
        println!("{}", "Bazel:".bold());
        let bazelrc_path = home_dir()?.join(".bazelrc");
        if bazelrc_path.exists() {
            println!("  {} ~/.bazelrc exists", "✓".green());
            if let Some(output_base) = &bazelrc.output_base {
                match configured_output_base(&read_if_exists(&bazelrc_path)?) {
                    Some(current) if current == *output_base => {
                        println!("    output_base: {current}");
                    }
                    Some(current) => println!(
                        "  {} ~/.bazelrc uses output_base {current}, config says {output_base}",
                        "○".yellow()
                    ),
                    None => println!(
                        "  {} output_base not configured in ~/.bazelrc",
                        "○".yellow()
                    ),
                }
            }
        } else {
            println!("  {} ~/.bazelrc not found", "○".yellow());
        }
    }

    // Show JetBrains status
    if !config.jetbrains.is_empty() {
        println!();
        println!("{}", "JetBrains:".bold());
        for jb in &config.jetbrains {
            let props_path = home_dir()?
                .join("Library/Application Support/JetBrains")
                .join(&jb.product)
                .join("idea.properties");
            if props_path.exists() {
                println!("  {} {} configured", "✓".green(), jb.product);
            } else {
                println!("  {} {} not configured", "○".yellow(), jb.product);
            }
        }
    }

    Ok(())
}

/// Apply cache configuration (create symlinks, configs)
fn apply(dry_run: bool) -> Result<()> {
    ui::header("Applying Cache Configuration");

    let config = CachesConfig::load()
        .context("No caches.toml found. Run 'bossa caches init' to create one.")?;
    if !dry_run {
        BossaState::load().context("State unavailable; no cache changes attempted")?;
    }

    // Check drive is mounted
    if !config.is_drive_mounted() {
        bail!(
            "External drive {} is not mounted at {}",
            config.external_drive.name,
            config.external_drive.mount_point
        );
    }

    let cache_root = config.cache_root();
    if !cache_root.exists() {
        if dry_run {
            println!("  {} Would create {}", "→".cyan(), cache_root.display());
        } else {
            fs::create_dir_all(&cache_root)?;
            ui::success(&format!("Created {}", cache_root.display()));
        }
    }

    // Process symlinks
    println!();
    println!("{}", "Symlinks:".bold());

    // Refused moves; everything else is still applied. A move that fails part
    // way stops the run, since the drive may be full or gone.
    let mut failed: Vec<String> = Vec::new();
    for symlink in &config.symlinks {
        let source = config.expand_source(&symlink.source);
        let target = config.target_path(&symlink.target);

        let status = check_symlink_status(&source, &target);

        match status {
            SymlinkStatus::Valid => {
                println!("  {} {} (already configured)", "✓".green(), symlink.name);
            }
            SymlinkStatus::NotCreated => {
                if dry_run {
                    println!(
                        "  {} Would create symlink: {} → {}",
                        "→".cyan(),
                        source.display(),
                        target.display()
                    );
                } else {
                    // Create target directory if needed
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent)?;
                    }

                    // Create empty target dir if source doesn't exist
                    if !source.exists() && !target.exists() {
                        fs::create_dir_all(&target)?;
                    }

                    // If source exists and is not a symlink, move it
                    if source.exists() && !source.is_symlink() {
                        println!("    Moving {} to {}", source.display(), target.display());
                        if let Err(e) = check_move_target(&source, &target) {
                            ui::warn(&format!("{e:#}"));
                            failed.push(symlink.name.clone());
                            continue;
                        }
                        move_into_place(&source, &target)?;
                    }

                    // Create symlink
                    if let Some(parent) = source.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    unix_fs::symlink(&target, &source)?;
                    // Track in unified symlink inventory
                    track_symlink_in_inventory(&source, &target)?;
                    println!("  {} {} → {}", "✓".green(), symlink.name, symlink.target);
                }
            }
            SymlinkStatus::Broken => {
                if dry_run {
                    println!(
                        "  {} Would fix broken symlink: {}",
                        "→".cyan(),
                        symlink.name
                    );
                } else {
                    // Remove broken symlink and recreate
                    fs::remove_file(&source)?;
                    if !target.exists() {
                        fs::create_dir_all(&target)?;
                    }
                    unix_fs::symlink(&target, &source)?;
                    // Track in unified symlink inventory
                    track_symlink_in_inventory(&source, &target)?;
                    println!("  {} {} (fixed)", "✓".green(), symlink.name);
                }
            }
            SymlinkStatus::NotSymlink => {
                if dry_run {
                    if let Err(e) = check_move_target(&source, &target) {
                        ui::warn(&format!("{e:#}"));
                        continue;
                    }
                    println!(
                        "  {} Would move and symlink: {} → {}",
                        "→".cyan(),
                        source.display(),
                        target.display()
                    );
                } else {
                    // Create target parent
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    if let Err(e) = check_move_target(&source, &target) {
                        ui::warn(&format!("{e:#}"));
                        failed.push(symlink.name.clone());
                        continue;
                    }
                    move_into_place(&source, &target)?;
                    // Create symlink
                    unix_fs::symlink(&target, &source)?;
                    // Track in unified symlink inventory
                    track_symlink_in_inventory(&source, &target)?;
                    println!("  {} {} (migrated)", "✓".green(), symlink.name);
                }
            }
        }
    }

    // Configure bazelrc
    if let Some(bazelrc) = &config.bazelrc {
        println!();
        println!("{}", "Bazel:".bold());
        if let Some(output_base) = &bazelrc.output_base {
            let bazelrc_path = home_dir()?.join(".bazelrc");
            // Create output_base dir
            let output_base_path = Path::new(output_base);
            if !output_base_path.exists() {
                if dry_run {
                    println!("  {} Would create {output_base}", "→".cyan());
                } else {
                    fs::create_dir_all(output_base_path)?;
                }
            }

            // Only ever append: the rest of the file belongs to the user.
            let existing = read_if_exists(&bazelrc_path)?;
            if let Some(current) = configured_output_base(&existing) {
                if current == output_base {
                    println!("  {} ~/.bazelrc already configured", "✓".green());
                } else {
                    println!(
                        "  {} ~/.bazelrc keeps its own output_base {current} (config: {output_base})",
                        "○".yellow()
                    );
                }
            } else if dry_run {
                println!("  {} Would add output_base to ~/.bazelrc", "→".cyan());
            } else {
                append_lines(
                    &bazelrc_path,
                    &existing,
                    &[
                        "# Added by bossa caches: keep the output base on the external drive"
                            .to_string(),
                        format!("startup --output_base={output_base}"),
                    ],
                )?;
                println!("  {} ~/.bazelrc configured", "✓".green());
            }
        }
    }

    // Configure JetBrains IDEs
    if !config.jetbrains.is_empty() {
        println!();
        println!("{}", "JetBrains:".bold());

        for jb in &config.jetbrains {
            let props_dir = home_dir()?
                .join("Library/Application Support/JetBrains")
                .join(&jb.product);
            let props_path = props_dir.join("idea.properties");

            let mut lines = Vec::new();
            if let Some(system_path) = &jb.system_path {
                lines.push(format!("idea.system.path={system_path}"));
                if !dry_run {
                    fs::create_dir_all(system_path)?;
                }
            }
            if let Some(log_path) = &jb.log_path {
                lines.push(format!("idea.log.path={log_path}"));
                if !dry_run {
                    fs::create_dir_all(log_path)?;
                }
            }

            if !lines.is_empty() {
                // Only ever append; the last value of a property wins.
                let existing = read_if_exists(&props_path)?;
                lines.retain(|line| !property_is_set(&existing, line));

                if lines.is_empty() {
                    println!("  {} {} already configured", "✓".green(), jb.product);
                } else if dry_run {
                    println!("  {} Would add to {}", "→".cyan(), props_path.display());
                } else {
                    fs::create_dir_all(&props_dir)?;
                    lines.insert(0, "# Added by bossa caches".to_string());
                    append_lines(&props_path, &existing, &lines)?;
                    println!("  {} {} configured", "✓".green(), jb.product);
                }
            }
        }
    }

    if !failed.is_empty() {
        bail!("Could not move: {}", failed.join(", "));
    }

    if dry_run {
        println!();
        ui::warn("Dry run - no changes made");
    } else {
        println!();
        ui::success("Cache configuration applied!");
    }

    Ok(())
}

/// A cache can only be moved to a target that is absent or an empty, real
/// folder: `mv` would nest it inside any other folder and overwrite a file.
fn check_move_target(source: &Path, target: &Path) -> Result<()> {
    let empty_folder = || {
        !target.is_symlink()
            && fs::read_dir(target).is_ok_and(|mut entries| entries.next().is_none())
    };
    if (target.is_symlink() || target.exists()) && !empty_folder() {
        bail!(
            "Not moving {}: {} already exists and is not an empty folder (hidden files count). \
             Merge them by hand, then run this again.",
            source.display(),
            target.display()
        );
    }
    Ok(())
}

/// Move a cache so that `target` becomes it, replacing an empty folder there.
fn move_into_place(source: &Path, target: &Path) -> Result<()> {
    check_move_target(source, target)?;
    if target.exists() {
        fs::remove_dir(target).with_context(|| format!("Cannot replace {}", target.display()))?;
    }

    let status = std::process::Command::new("mv")
        .arg(source)
        .arg(target)
        .status()
        .context("Failed to execute mv command")?;
    if !status.success() {
        bail!(
            "Failed to move {} to {}. Both may now hold part of the data: \
             compare them before removing either.",
            source.display(),
            target.display()
        );
    }
    Ok(())
}

/// Contents of a text file, or nothing if it does not exist yet.
fn read_if_exists(path: &Path) -> Result<String> {
    match fs::read(path) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("Failed to read {}", path.display())),
    }
}

/// The `--output_base` that a bazelrc sets, ignoring comments.
fn configured_output_base(bazelrc: &str) -> Option<&str> {
    bazelrc
        .lines()
        .filter_map(|line| {
            let code = line.split('#').next().unwrap_or_default();
            let (_, value) = code.split_once("--output_base")?;
            value
                .trim_start_matches(['=', ' ', '\t'])
                .split_whitespace()
                .next()
        })
        .next_back()
}

/// Append `lines` to `path`, whose current contents are `existing`.
fn append_lines(path: &Path, existing: &str, lines: &[String]) -> Result<()> {
    // A blank line, so a line ending in `\` cannot swallow what follows
    let separator = if existing.is_empty() {
        ""
    } else if existing.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| writeln!(file, "{separator}{}", lines.join("\n")))
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// Whether the effective value in a properties file already matches the
/// `key=value` in `wanted`.
fn property_is_set(existing: &str, wanted: &str) -> bool {
    let Some((key, value)) = wanted.split_once('=') else {
        return false;
    };
    existing
        .lines()
        .map(str::trim_start)
        .filter(|line| !line.starts_with(['#', '!']))
        .filter_map(|line| line.split_once(['=', ':']))
        .rfind(|(k, _)| k.trim() == key)
        .is_some_and(|(_, v)| v.trim() == value.trim())
}

/// Audit cache configuration for drift
fn audit() -> Result<()> {
    ui::header("Cache Audit");

    let config = match CachesConfig::load() {
        Ok(c) => c,
        Err(_) => {
            ui::warn("No caches.toml found");
            return Ok(());
        }
    };

    let mut issues = Vec::new();

    // Check drive
    if !config.is_drive_mounted() {
        issues.push(format!(
            "External drive {} not mounted",
            config.external_drive.name
        ));
    }

    // Check symlinks
    for symlink in &config.symlinks {
        let source = config.expand_source(&symlink.source);
        let target = config.target_path(&symlink.target);
        let status = check_symlink_status(&source, &target);

        match status {
            SymlinkStatus::Valid => {}
            SymlinkStatus::NotCreated => {
                issues.push(format!("Symlink not created: {}", symlink.name));
            }
            SymlinkStatus::Broken => {
                issues.push(format!("Broken symlink: {}", symlink.name));
            }
            SymlinkStatus::NotSymlink => {
                issues.push(format!("Source exists but not symlinked: {}", symlink.name));
            }
        }
    }

    if issues.is_empty() {
        ui::success("No issues found - all caches properly configured");
    } else {
        println!("{} issue(s) found:\n", issues.len());
        for issue in &issues {
            println!("  {} {}", "✗".red(), issue);
        }
        println!();
        ui::info("Run 'bossa caches apply' to fix these issues");
    }

    Ok(())
}

/// Health check for cache system
fn doctor() -> Result<()> {
    ui::header("Cache Health Check");

    let mut all_ok = true;

    // Check config exists
    if CachesConfig::exists() {
        println!("  {} caches.toml found", "✓".green());
    } else {
        println!("  {} caches.toml not found", "✗".red());
        println!("      Run 'bossa caches init' to create one");
        return Ok(());
    }

    let config = CachesConfig::load()?;

    // Check drive mounted
    if config.is_drive_mounted() {
        println!("  {} {} mounted", "✓".green(), config.external_drive.name);
    } else {
        println!("  {} {} not mounted", "✗".red(), config.external_drive.name);
        all_ok = false;
    }

    // Check cache root exists
    let cache_root = config.cache_root();
    if cache_root.exists() {
        println!("  {} Cache root exists", "✓".green());
    } else {
        println!(
            "  {} Cache root missing: {}",
            "✗".red(),
            cache_root.display()
        );
        all_ok = false;
    }

    // Check symlinks
    let mut symlink_ok = 0;
    let mut symlink_bad = 0;
    for symlink in &config.symlinks {
        let source = config.expand_source(&symlink.source);
        let target = config.target_path(&symlink.target);
        match check_symlink_status(&source, &target) {
            SymlinkStatus::Valid => symlink_ok += 1,
            _ => symlink_bad += 1,
        }
    }

    if symlink_bad == 0 {
        println!("  {} All {} symlinks valid", "✓".green(), symlink_ok);
    } else {
        println!(
            "  {} {}/{} symlinks have issues",
            "✗".red(),
            symlink_bad,
            symlink_ok + symlink_bad
        );
        all_ok = false;
    }

    println!();
    if all_ok {
        ui::success("All cache systems healthy!");
    } else {
        ui::warn("Some issues found. Run 'bossa caches apply' to fix.");
    }

    Ok(())
}

/// Initialize cache configuration
fn init(force: bool) -> Result<()> {
    ui::header("Initialize Cache Configuration");

    let Some(path) = CachesConfig::initialize(force)? else {
        ui::warn("Cache configuration already exists; use --force to replace it");
        return Ok(());
    };

    ui::success(&format!("Created {}", path.display()));
    println!();
    ui::info("Edit the config file to customize, then run 'bossa caches apply'");

    Ok(())
}

// ============================================================================
// Helpers
// ============================================================================

/// Track a symlink in the unified inventory.
/// This is called after successful symlink creation to record it in BossaState.
/// Recording is required; failure reports retained possible filesystem effects.
fn track_symlink_in_inventory(link_path: &Path, backing_path: &Path) -> Result<()> {
    let link_path = link_path
        .to_str()
        .context("Legacy inventory needs a UTF-8 link path; symlink effects may remain")?;
    let backing_path = backing_path
        .to_str()
        .context("Legacy inventory needs a UTF-8 backing path; symlink effects may remain")?;
    BossaState::update(|state| {
        record_cache_symlink(state, link_path, backing_path);
        Ok(())
    })
    .context("Symlink inventory recording failed; earlier filesystem effects may remain")
}

fn record_cache_symlink(state: &mut BossaState, link_path: &str, backing_path: &str) {
    state.symlinks.entries.retain(|link| {
        link.target != link_path
            // Earlier cache writers reversed this exact pair. Replace only a
            // proven matching cache row; other historical records stay intact.
            && !(link.subsystem == "caches"
                && link.source == link_path
                && link.target == backing_path)
    });
    state.symlinks.add(TrackedSymlink {
        source: backing_path.into(),
        target: link_path.into(),
        subsystem: "caches".into(),
        created_at: Utc::now(),
    });
}

#[derive(Debug)]
enum SymlinkStatus {
    Valid,
    NotCreated,
    Broken,
    NotSymlink,
}

fn check_symlink_status(source: &Path, target: &Path) -> SymlinkStatus {
    if !source.exists() && !source.is_symlink() {
        return SymlinkStatus::NotCreated;
    }

    if source.is_symlink() {
        if let Ok(link_target) = fs::read_link(source)
            && link_target == target
            && target.exists()
        {
            return SymlinkStatus::Valid;
        }
        return SymlinkStatus::Broken;
    }

    SymlinkStatus::NotSymlink
}

fn dir_size(path: &Path) -> Result<u64> {
    runner::dir_size(path)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_check_symlink_status_not_created() {
        let temp_dir = TempDir::new().unwrap();
        let source = temp_dir.path().join("nonexistent_source");
        let target = temp_dir.path().join("nonexistent_target");

        let status = check_symlink_status(&source, &target);
        assert!(matches!(status, SymlinkStatus::NotCreated));
    }

    #[test]
    fn test_check_symlink_status_valid() {
        let temp_dir = TempDir::new().unwrap();
        let target = temp_dir.path().join("target_dir");
        let source = temp_dir.path().join("source_link");

        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &source).unwrap();

        let status = check_symlink_status(&source, &target);
        assert!(matches!(status, SymlinkStatus::Valid));
    }

    #[test]
    fn test_check_symlink_status_broken() {
        let temp_dir = TempDir::new().unwrap();
        let target = temp_dir.path().join("target_that_will_be_removed");
        let source = temp_dir.path().join("source_link");

        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &source).unwrap();
        std::fs::remove_dir(&target).unwrap();

        let status = check_symlink_status(&source, &target);
        assert!(matches!(status, SymlinkStatus::Broken));
    }

    #[test]
    fn test_check_symlink_status_not_symlink() {
        let temp_dir = TempDir::new().unwrap();
        let source = temp_dir.path().join("regular_dir");
        let target = temp_dir.path().join("target_dir");

        std::fs::create_dir(&source).unwrap();

        let status = check_symlink_status(&source, &target);
        assert!(matches!(status, SymlinkStatus::NotSymlink));
    }

    #[test]
    fn inventory_uses_link_identity_and_preserves_other_links_to_the_same_backing_path() {
        let mut state = BossaState::default();
        for (source, target, subsystem) in [
            ("/links/a", "/backing", "caches"), // historical reversed row
            ("/other", "/backing", "stow"),
        ] {
            state.symlinks.add(TrackedSymlink {
                source: source.into(),
                target: target.into(),
                subsystem: subsystem.into(),
                created_at: Utc::now(),
            });
        }
        record_cache_symlink(&mut state, "/links/a", "/backing");
        record_cache_symlink(&mut state, "/links/b", "/backing");
        record_cache_symlink(&mut state, "/links/a", "/backing");
        assert_eq!(state.symlinks.entries.len(), 3);
        for path in ["/links/a", "/links/b"] {
            let row = state
                .symlinks
                .entries
                .iter()
                .find(|row| row.target == path)
                .unwrap();
            assert_eq!(row.source, "/backing");
            assert_eq!(row.subsystem, "caches");
        }
        assert!(
            state
                .symlinks
                .entries
                .iter()
                .any(|row| row.source == "/other"
                    && row.target == "/backing"
                    && row.subsystem == "stow")
        );
    }
}
