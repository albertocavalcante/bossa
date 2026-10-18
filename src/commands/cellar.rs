//! Homebrew cellar warehousing on external SSD.
//!
//! Copies the local Homebrew Cellar to an external drive via rsync (adding
//! only, never deleting), then trims non-essential packages locally to save internal SSD space.
//! Packages can be restored on demand.

use anyhow::{Context, Result, bail};
use colored::Colorize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::Context as AppContext;
use crate::cli::CellarCommand;
use crate::runner;
use crate::schema::{BossaConfig, CellarConfig};
use crate::ui;

/// Standard Homebrew Cellar path on Apple Silicon Macs.
const LOCAL_CELLAR: &str = "/opt/homebrew/Cellar";

/// Standard Homebrew Caskroom path on Apple Silicon Macs.
const LOCAL_CASKROOM: &str = "/opt/homebrew/Caskroom";

pub fn run(ctx: &AppContext, cmd: CellarCommand) -> Result<()> {
    match cmd {
        CellarCommand::Init => init(ctx),
        CellarCommand::Stash { dry_run } => stash(ctx, dry_run),
        CellarCommand::Trim { dry_run } => trim(ctx, dry_run),
        CellarCommand::Restore { package, all } => {
            if all {
                restore_all(ctx)
            } else if let Some(pkg) = package {
                restore(ctx, &pkg)
            } else {
                bail!("Provide a package name or use --all");
            }
        }
        CellarCommand::Sync { dry_run } => sync(ctx, dry_run),
        CellarCommand::Status => status(ctx),
        CellarCommand::Promote { package } => promote(ctx, &package),
        CellarCommand::Demote { package } => demote(ctx, &package),
    }
}

// ============================================================================
// Commands
// ============================================================================

fn init(_ctx: &AppContext) -> Result<()> {
    ui::header("Cellar Init");

    let config = load_validated_config()?;

    let cellar_dir = external_cellar_path(&config);
    let caskroom_dir = external_caskroom_path(&config);

    for dir in [&cellar_dir, &caskroom_dir] {
        if dir.exists() {
            println!("  {} {} (exists)", "✓".green(), dir.display());
        } else {
            std::fs::create_dir_all(dir)?;
            println!("  {} Created {}", "✓".green(), dir.display());
        }
    }

    ui::success("Cellar directory structure ready");
    Ok(())
}

fn stash(_ctx: &AppContext, dry_run: bool) -> Result<()> {
    ui::header("Cellar Stash");

    let config = load_validated_config()?;

    stash_to(
        Path::new(LOCAL_CELLAR),
        Path::new(LOCAL_CASKROOM),
        &external_cellar_path(&config),
        &external_caskroom_path(&config),
        dry_run,
        &mut run_rsync,
    )?;

    if dry_run {
        ui::warn("Dry run — no changes made");
    } else {
        ui::success("Cellar stashed to external drive");
    }
    Ok(())
}

/// Copy the local Cellar (and Caskroom, if present) to the external drive.
///
/// The copy is additive: nothing is ever deleted from the external side, so
/// kegs that `trim` removed locally survive the next stash. `rsync` is
/// injected so tests can run against temp dirs without spawning it.
fn stash_to(
    local_cellar: &Path,
    local_caskroom: &Path,
    external_cellar: &Path,
    external_caskroom: &Path,
    dry_run: bool,
    rsync: &mut dyn FnMut(&[String]) -> Result<()>,
) -> Result<()> {
    if !local_cellar.exists() {
        bail!("Local Cellar not found at {}", local_cellar.display());
    }

    if !dry_run {
        std::fs::create_dir_all(external_cellar)?;
    }

    rsync_stash(local_cellar, external_cellar, dry_run, rsync)?;

    // Also stash Caskroom metadata
    if local_caskroom.exists() {
        if !dry_run {
            std::fs::create_dir_all(external_caskroom)?;
        }
        println!();
        rsync_stash(local_caskroom, external_caskroom, dry_run, rsync)?;
    }

    Ok(())
}

fn trim(_ctx: &AppContext, dry_run: bool) -> Result<()> {
    ui::header("Cellar Trim");

    let config = load_validated_config()?;

    trim_at(
        Path::new(LOCAL_CELLAR),
        &external_cellar_path(&config),
        dry_run,
        || resolve_keep_set(&config),
        &mut |pkg| {
            let _ = runner::run("brew", &["unlink", pkg]);
        },
    )
}

/// Remove non-essential kegs from `local_cellar`, but only those whose every
/// version directory is present in `external_cellar`.
///
/// `keep_set` and `unlink` are injected so tests can run against temp dirs
/// without calling `brew`.
fn trim_at(
    local_cellar: &Path,
    external_cellar: &Path,
    dry_run: bool,
    keep_set: impl FnOnce() -> Result<BTreeSet<String>>,
    unlink: &mut dyn FnMut(&str),
) -> Result<()> {
    let ext_kegs = list_kegs(external_cellar);
    if ext_kegs.is_empty() {
        bail!(
            "External cellar is empty at {}. Run 'bossa cellar stash' first.",
            external_cellar.display()
        );
    }

    let local_kegs = list_kegs(local_cellar);
    if local_kegs.is_empty() {
        ui::info("No local kegs found — nothing to trim");
        return Ok(());
    }

    let keep_set = keep_set().context("Cannot determine packages to keep — aborting trim")?;

    let candidates: Vec<&String> = local_kegs
        .iter()
        .filter(|pkg| !keep_set.contains(pkg.as_str()))
        .collect();

    if candidates.is_empty() {
        ui::success("All local packages are essential — nothing to trim");
        return Ok(());
    }

    let mut total_reclaimed: u64 = 0;
    let mut trimmed = 0usize;
    let mut skipped = 0usize;

    println!(
        "  {} packages to trim (keeping {} essential)\n",
        candidates.len().to_string().bold(),
        keep_set.len().to_string().green()
    );

    for pkg in &candidates {
        // Safety: every local version must already be on the external drive,
        // otherwise removing the keg would delete the only copy.
        let missing = versions_missing_externally(local_cellar, external_cellar, pkg);
        if !missing.is_empty() {
            ui::warn(&format!(
                "Skipping {pkg}: version(s) {} not in external cellar (run 'bossa cellar stash' first)",
                missing.join(", ")
            ));
            skipped += 1;
            continue;
        }

        let keg_path = local_cellar.join(pkg);
        let size = runner::dir_size(&keg_path).unwrap_or(0);

        if dry_run {
            println!(
                "  {} Would trim {} ({})",
                "→".cyan(),
                pkg,
                ui::format_size(size)
            );
        } else {
            unlink(pkg);
            std::fs::remove_dir_all(&keg_path)?;
            println!(
                "  {} Trimmed {} ({})",
                "✓".green(),
                pkg,
                ui::format_size(size)
            );
        }
        trimmed += 1;
        total_reclaimed += size;
    }

    println!();
    if skipped > 0 {
        ui::warn(&format!(
            "Skipped {skipped} package(s) not fully stashed to the external drive"
        ));
    }
    if dry_run {
        println!(
            "  Would reclaim {}",
            ui::format_size(total_reclaimed).bold()
        );
        ui::warn("Dry run — no changes made");
    } else {
        ui::success(&format!(
            "Trimmed {trimmed} packages, reclaimed {}",
            ui::format_size(total_reclaimed)
        ));
    }

    Ok(())
}

/// Version directories of `pkg` that exist locally but not in the external
/// keg (e.g. local `ffmpeg/7.1` when the external drive only has `ffmpeg/7.0`).
fn versions_missing_externally(
    local_cellar: &Path,
    external_cellar: &Path,
    pkg: &str,
) -> Vec<String> {
    let external_keg = external_cellar.join(pkg);
    list_kegs(&local_cellar.join(pkg))
        .into_iter()
        .filter(|version| !external_keg.join(version).is_dir())
        .collect()
}

fn restore(_ctx: &AppContext, pkg: &str) -> Result<()> {
    ui::header("Cellar Restore");

    let config = load_validated_config()?;
    let external = external_cellar_path(&config);

    // Resolve deps so we restore the full dependency tree
    let deps = resolve_deps_for_restore(pkg, &external)?;

    for dep in &deps {
        restore_single_keg(dep, &external)?;
    }

    restore_single_keg(pkg, &external)?;

    ui::success(&format!("Restored {pkg} (and {} deps)", deps.len()));
    Ok(())
}

fn restore_all(_ctx: &AppContext) -> Result<()> {
    ui::header("Cellar Restore All");

    let config = load_validated_config()?;
    let external = external_cellar_path(&config);
    let ext_kegs = list_kegs(&external);

    if ext_kegs.is_empty() {
        ui::info("External cellar is empty — nothing to restore");
        return Ok(());
    }

    let local_kegs: BTreeSet<String> = list_kegs(Path::new(LOCAL_CELLAR)).into_iter().collect();
    let mut restored = 0u32;

    for pkg in &ext_kegs {
        if !local_kegs.contains(pkg) {
            restore_single_keg(pkg, &external)?;
            restored += 1;
        }
    }

    if restored == 0 {
        ui::success("All external packages already present locally");
    } else {
        ui::success(&format!("Restored {restored} packages"));
    }
    Ok(())
}

fn sync(ctx: &AppContext, dry_run: bool) -> Result<()> {
    stash(ctx, dry_run)?;
    println!();
    trim(ctx, dry_run)
}

fn status(_ctx: &AppContext) -> Result<()> {
    ui::header("Cellar Status");

    let config = BossaConfig::load()?.into_desired().cellar;

    if config.path.is_empty() {
        ui::warn("Cellar not configured. Add [cellar] section to config.toml.");
        return Ok(());
    }

    let volume = volume_mount_point(&config);
    if !volume.exists() {
        println!(
            "  {} External volume not mounted ({})",
            "✗".red(),
            volume.display()
        );
        return Ok(());
    }

    let external = external_cellar_path(&config);
    let local_kegs: BTreeSet<String> = list_kegs(Path::new(LOCAL_CELLAR)).into_iter().collect();
    let ext_kegs: BTreeSet<String> = list_kegs(&external).into_iter().collect();

    let both: BTreeSet<&String> = local_kegs.intersection(&ext_kegs).collect();
    let local_only: BTreeSet<&String> = local_kegs.difference(&ext_kegs).collect();
    let ext_only: BTreeSet<&String> = ext_kegs.difference(&local_kegs).collect();

    let keep_set = resolve_keep_set(&config).unwrap_or_else(|e| {
        ui::warn(&format!("{e:#}"));
        BTreeSet::new()
    });

    let local_size = runner::dir_size(Path::new(LOCAL_CELLAR)).unwrap_or(0);
    let ext_size = runner::dir_size(&external).unwrap_or(0);

    println!(
        "  Local Cellar:    {} ({})",
        LOCAL_CELLAR,
        ui::format_size(local_size)
    );
    println!(
        "  External Cellar: {} ({})",
        external.display(),
        ui::format_size(ext_size)
    );
    println!(
        "  Essential list:  {} packages",
        config.local.len().to_string().green()
    );
    println!(
        "  Keep set (with deps): {} packages",
        keep_set.len().to_string().green()
    );
    println!();

    println!(
        "  {} local-only, {} external-only, {} both",
        local_only.len().to_string().cyan(),
        ext_only.len().to_string().yellow(),
        both.len().to_string().green()
    );
    println!();

    if !local_only.is_empty() {
        println!("{}", "  Local only (not yet stashed):".bold());
        for pkg in &local_only {
            let marker = if keep_set.contains(pkg.as_str()) {
                "★".green()
            } else {
                "○".yellow()
            };
            let size = runner::dir_size(&Path::new(LOCAL_CELLAR).join(pkg)).unwrap_or(0);
            println!(
                "    {} {:<30} {}",
                marker,
                pkg,
                ui::format_size(size).dimmed()
            );
        }
        println!();
    }

    if !ext_only.is_empty() {
        println!("{}", "  External only (trimmed locally):".bold());
        for pkg in &ext_only {
            let size = runner::dir_size(&external.join(pkg)).unwrap_or(0);
            println!(
                "    {} {:<30} {}",
                "●".yellow(),
                pkg,
                ui::format_size(size).dimmed()
            );
        }
        println!();
    }

    Ok(())
}

fn promote(_ctx: &AppContext, pkg: &str) -> Result<()> {
    ui::header("Cellar Promote");

    let mut config = BossaConfig::load()?;

    if config.cellar.local.iter().any(|p| p == pkg) {
        ui::info(&format!("{pkg} is already in the local keep-list"));
    } else {
        config.cellar.local.push(pkg.to_string());
        config.cellar.local.sort();
        config.save()?;
        ui::success(&format!("Added {pkg} to local keep-list"));
    }

    // Restore if available externally and not present locally
    let external = external_cellar_path(&config.cellar);
    let local_path = Path::new(LOCAL_CELLAR).join(pkg);
    if !local_path.exists() && external.join(pkg).exists() {
        restore_single_keg(pkg, &external)?;
        ui::success(&format!("Restored {pkg} from external cellar"));
    }

    Ok(())
}

fn demote(_ctx: &AppContext, pkg: &str) -> Result<()> {
    ui::header("Cellar Demote");

    let mut config = BossaConfig::load()?;

    let before_len = config.cellar.local.len();
    config.cellar.local.retain(|p| p != pkg);

    if config.cellar.local.len() == before_len {
        ui::warn(&format!("{pkg} was not in the local keep-list"));
        return Ok(());
    }

    config.save()?;
    ui::success(&format!("Removed {pkg} from local keep-list"));

    // If external cellar has it backed up, trim locally
    if !config.cellar.path.is_empty() && volume_mount_point(&config.cellar).exists() {
        let external = external_cellar_path(&config.cellar);
        let local_path = Path::new(LOCAL_CELLAR).join(pkg);
        if local_path.exists() && external.join(pkg).exists() {
            let _ = runner::run("brew", &["unlink", pkg]);
            std::fs::remove_dir_all(&local_path)?;
            ui::success(&format!("Trimmed {pkg} from local Cellar"));
        }
    }

    Ok(())
}

// ============================================================================
// Helpers
// ============================================================================

/// Load cellar config, validate the path is set, and ensure the volume is mounted.
fn load_validated_config() -> Result<CellarConfig> {
    let config = BossaConfig::load()?.into_desired().cellar;

    if config.path.is_empty() {
        bail!(
            "Cellar path not configured. Add [cellar] section to config.toml:\n\n\
             [cellar]\n\
             path = \"/Volumes/T9/homebrew\"\n\
             local = [\"git\", \"neovim\"]"
        );
    }

    let mount = volume_mount_point(&config);
    if !mount.exists() {
        bail!("External volume not mounted at {}", mount.display());
    }

    Ok(config)
}

/// Find the volume mount point from a cellar path.
///
/// For macOS paths under `/Volumes/X/...`, returns `/Volumes/X`.
/// For other paths (e.g., `/mnt/external/...`), falls back to the cellar
/// path's parent directory.
fn volume_mount_point(config: &CellarConfig) -> PathBuf {
    let path = PathBuf::from(&config.path);
    path.ancestors()
        .find(|p| p.parent() == Some(Path::new("/Volumes")))
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            path.parent()
                .map(PathBuf::from)
                .unwrap_or_else(|| path.clone())
        })
}

fn external_cellar_path(config: &CellarConfig) -> PathBuf {
    PathBuf::from(&config.path).join("Cellar")
}

fn external_caskroom_path(config: &CellarConfig) -> PathBuf {
    PathBuf::from(&config.path).join("Caskroom")
}

/// Build the rsync arguments for an additive copy from `src_dir` to `dst_dir`.
///
/// Never pass `--delete`: the external drive is the only copy of trimmed kegs.
fn rsync_stash_args(src_dir: &Path, dst_dir: &Path, dry_run: bool) -> Vec<String> {
    // `--progress` (not `--info=progress2`) so macOS openrsync works too.
    let mut args = vec!["-a".to_string(), "--progress".to_string()];
    if dry_run {
        args.push("--dry-run".to_string());
    }
    args.push(format!("{}/", src_dir.display()));
    args.push(format!("{}/", dst_dir.display()));
    args
}

/// Additively copy `src_dir` into `dst_dir` (no `--delete`).
fn rsync_stash(
    src_dir: &Path,
    dst_dir: &Path,
    dry_run: bool,
    rsync: &mut dyn FnMut(&[String]) -> Result<()>,
) -> Result<()> {
    let args = rsync_stash_args(src_dir, dst_dir, dry_run);

    println!(
        "  rsync {} → {}",
        format!("{}/", src_dir.display()).dimmed(),
        format!("{}/", dst_dir.display()).dimmed()
    );
    if dry_run {
        println!("  {}", "(dry run)".yellow());
    }

    rsync(&args)
}

/// Run the real `rsync` binary with `args`.
fn run_rsync(args: &[String]) -> Result<()> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let status = runner::run("rsync", &args)?;
    if !status.success() {
        bail!("rsync failed with exit code {status}");
    }
    Ok(())
}

/// List formula names (directories) under a Cellar path.
fn list_kegs(cellar: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(cellar) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(std::result::Result::ok)
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

/// Resolve the full keep-local set: user list + transitive deps of each.
fn resolve_keep_set(config: &CellarConfig) -> Result<BTreeSet<String>> {
    resolve_keep_set_with(&config.local, |pkg| {
        runner::run_capture("brew", &["deps", "--installed", pkg])
    })
}

/// Build the keep set from `local` using `deps_of` to list each entry's deps.
///
/// A failure to resolve deps is an error: an incomplete keep set would let
/// trim remove dependencies of essential packages.
fn resolve_keep_set_with(
    local: &[String],
    deps_of: impl Fn(&str) -> Result<String>,
) -> Result<BTreeSet<String>> {
    let mut keep = BTreeSet::new();

    for pkg in local {
        keep.insert(pkg.clone());
        let deps = deps_of(pkg).with_context(|| {
            format!("Failed to resolve dependencies of keep-list package {pkg}")
        })?;
        for line in deps.lines() {
            let dep = line.trim();
            if !dep.is_empty() {
                keep.insert(dep.to_string());
            }
        }
    }

    Ok(keep)
}

/// Resolve dependencies for a package to restore from the external cellar.
/// Only returns deps that exist in the external cellar and are missing locally.
fn resolve_deps_for_restore(pkg: &str, external_cellar: &Path) -> Result<Vec<String>> {
    let ext_kegs: BTreeSet<String> = list_kegs(external_cellar).into_iter().collect();
    let local_kegs: BTreeSet<String> = list_kegs(Path::new(LOCAL_CELLAR)).into_iter().collect();

    let deps = match runner::run_capture("brew", &["deps", pkg]) {
        Ok(output) => output
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|d| !d.is_empty())
            .filter(|d| ext_kegs.contains(d) && !local_kegs.contains(d))
            .collect(),
        Err(_) => Vec::new(),
    };

    Ok(deps)
}

/// Restore a single keg from external cellar to local, then `brew link`.
fn restore_single_keg(pkg: &str, external_cellar: &Path) -> Result<()> {
    let src_keg = external_cellar.join(pkg);
    if !src_keg.exists() {
        bail!("Package {pkg} not found in external cellar");
    }

    let dst_keg = Path::new(LOCAL_CELLAR).join(pkg);
    if dst_keg.exists() {
        return Ok(());
    }

    let src = format!("{}/", src_keg.display());
    let dst = format!("{}/", dst_keg.display());

    std::fs::create_dir_all(&dst_keg)?;

    let status = runner::run("rsync", &["-a", "--progress", &src, &dst])?;
    if !status.success() {
        bail!("rsync failed restoring {pkg}");
    }

    let link_status = runner::run("brew", &["link", "--overwrite", pkg])?;
    if !link_status.success() {
        ui::warn(&format!("brew link {pkg} failed — may need manual linking"));
    }

    println!("  {} Restored {}", "✓".green(), pkg);
    Ok(())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_list_kegs_nonexistent_path() {
        let kegs = list_kegs(Path::new("/nonexistent/cellar/path"));
        assert_eq!(kegs.len(), 0);
    }

    #[test]
    fn test_list_kegs_empty_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        let kegs = list_kegs(tmp.path());
        assert_eq!(kegs.len(), 0);
    }

    #[test]
    fn test_list_kegs_with_entries() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("git")).unwrap();
        std::fs::create_dir(tmp.path().join("neovim")).unwrap();
        std::fs::write(tmp.path().join("some_file"), "not a dir").unwrap();

        let kegs = list_kegs(tmp.path());
        assert_eq!(kegs, vec!["git", "neovim"]);
    }

    #[test]
    fn test_list_kegs_sorted() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("zsh")).unwrap();
        std::fs::create_dir(tmp.path().join("awk")).unwrap();
        std::fs::create_dir(tmp.path().join("make")).unwrap();

        let kegs = list_kegs(tmp.path());
        assert_eq!(kegs, vec!["awk", "make", "zsh"]);
    }

    #[test]
    fn test_list_kegs_ignores_hidden_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("git")).unwrap();
        std::fs::create_dir(tmp.path().join(".hidden")).unwrap();

        let kegs = list_kegs(tmp.path());
        // .hidden is still a directory, so it will appear — this tests that
        // list_kegs returns all directories without filtering hidden ones.
        assert_eq!(kegs, vec![".hidden", "git"]);
    }

    #[test]
    fn test_external_cellar_path() {
        let config = CellarConfig {
            path: "/Volumes/T9/homebrew".to_string(),
            local: vec![],
        };
        assert_eq!(
            external_cellar_path(&config),
            PathBuf::from("/Volumes/T9/homebrew/Cellar")
        );
    }

    #[test]
    fn test_external_caskroom_path() {
        let config = CellarConfig {
            path: "/Volumes/T9/homebrew".to_string(),
            local: vec![],
        };
        assert_eq!(
            external_caskroom_path(&config),
            PathBuf::from("/Volumes/T9/homebrew/Caskroom")
        );
    }

    #[test]
    fn test_volume_mount_point_standard() {
        let config = CellarConfig {
            path: "/Volumes/T9/homebrew".to_string(),
            local: vec![],
        };
        assert_eq!(volume_mount_point(&config), PathBuf::from("/Volumes/T9"));
    }

    #[test]
    fn test_volume_mount_point_deep() {
        let config = CellarConfig {
            path: "/Volumes/MyDrive/deep/path/homebrew".to_string(),
            local: vec![],
        };
        assert_eq!(
            volume_mount_point(&config),
            PathBuf::from("/Volumes/MyDrive")
        );
    }

    #[test]
    fn test_volume_mount_point_non_volumes_path() {
        let config = CellarConfig {
            path: "/mnt/external/homebrew".to_string(),
            local: vec![],
        };
        // Falls back to parent directory
        assert_eq!(volume_mount_point(&config), PathBuf::from("/mnt/external"));
    }

    #[test]
    fn test_volume_mount_point_root_path() {
        let config = CellarConfig {
            path: "/homebrew".to_string(),
            local: vec![],
        };
        assert_eq!(volume_mount_point(&config), PathBuf::from("/"));
    }

    #[test]
    fn test_cellar_config_default() {
        let config = CellarConfig::default();
        assert_eq!(config.path, "");
        assert_eq!(config.local.len(), 0);
    }

    #[test]
    fn test_cellar_config_deserialize_empty_toml() {
        let config: CellarConfig = toml::from_str("").unwrap();
        assert_eq!(config.path, "");
        assert_eq!(config.local.len(), 0);
    }

    #[test]
    fn test_cellar_config_deserialize_full() {
        let toml_str = r#"
path = "/Volumes/T9/homebrew"
local = ["git", "neovim", "ripgrep"]
"#;
        let config: CellarConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.path, "/Volumes/T9/homebrew");
        assert_eq!(config.local, vec!["git", "neovim", "ripgrep"]);
    }

    // ------------------------------------------------------------------------
    // stash
    // ------------------------------------------------------------------------

    /// Create `<cellar>/<pkg>/<version>/` for each `(pkg, version)` pair.
    fn make_kegs(cellar: &Path, kegs: &[(&str, &str)]) {
        for (pkg, version) in kegs {
            std::fs::create_dir_all(cellar.join(pkg).join(version)).unwrap();
        }
    }

    #[test]
    fn test_rsync_stash_args_has_no_delete() {
        for dry_run in [false, true] {
            let args = rsync_stash_args(Path::new("/src"), Path::new("/dst"), dry_run);
            assert!(
                !args.iter().any(|a| a.starts_with("--delete")),
                "stash must be additive, got {args:?}"
            );
            assert_eq!(args[args.len() - 2..], ["/src/", "/dst/"]);
            assert_eq!(args.iter().any(|a| a == "--dry-run"), dry_run);
            // macOS /usr/bin/rsync (openrsync) rejects --info=...
            assert!(!args.iter().any(|a| a.starts_with("--info")));
        }
    }

    #[test]
    fn test_stash_to_never_passes_delete_and_copies_both_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local/Cellar");
        let caskroom = tmp.path().join("local/Caskroom");
        let ext = tmp.path().join("ext/Cellar");
        let ext_cask = tmp.path().join("ext/Caskroom");
        make_kegs(&local, &[("git", "2.47.0")]);
        std::fs::create_dir_all(&caskroom).unwrap();

        let mut calls: Vec<Vec<String>> = Vec::new();
        stash_to(&local, &caskroom, &ext, &ext_cask, false, &mut |args| {
            calls.push(args.to_vec());
            Ok(())
        })
        .unwrap();

        assert_eq!(calls.len(), 2);
        for args in &calls {
            assert!(!args.iter().any(|a| a.starts_with("--delete")));
        }
        assert!(ext.is_dir());
        assert!(ext_cask.is_dir());
    }

    #[test]
    fn test_stash_to_dry_run_creates_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local/Cellar");
        let ext = tmp.path().join("ext/Cellar");
        make_kegs(&local, &[("git", "2.47.0")]);

        let mut calls: Vec<Vec<String>> = Vec::new();
        stash_to(
            &local,
            &tmp.path().join("local/Caskroom"),
            &ext,
            &tmp.path().join("ext/Caskroom"),
            true,
            &mut |args| {
                calls.push(args.to_vec());
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(calls.len(), 1);
        assert!(calls[0].iter().any(|a| a == "--dry-run"));
        assert!(!tmp.path().join("ext").exists());
    }

    #[test]
    fn test_stash_to_empty_local_keeps_external_and_copies_caskroom() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local/Cellar");
        let caskroom = tmp.path().join("local/Caskroom");
        let ext = tmp.path().join("ext/Cellar");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(caskroom.join("app")).unwrap();
        make_kegs(&ext, &[("ffmpeg", "7.1")]);

        stash_to(
            &local,
            &caskroom,
            &ext,
            &tmp.path().join("ext/Caskroom"),
            false,
            &mut run_rsync,
        )
        .unwrap();

        assert!(ext.join("ffmpeg/7.1").is_dir());
        assert!(tmp.path().join("ext/Caskroom/app").is_dir());
    }

    #[test]
    fn test_stash_to_allows_empty_local_with_empty_external() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local/Cellar");
        std::fs::create_dir_all(&local).unwrap();

        stash_to(
            &local,
            &tmp.path().join("local/Caskroom"),
            &tmp.path().join("ext/Cellar"),
            &tmp.path().join("ext/Caskroom"),
            false,
            &mut |_| Ok(()),
        )
        .unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn test_second_stash_keeps_trimmed_kegs_with_real_rsync() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local/Cellar");
        let caskroom = tmp.path().join("local/Caskroom");
        let ext = tmp.path().join("ext/Cellar");
        let ext_cask = tmp.path().join("ext/Caskroom");
        make_kegs(&local, &[("git", "2.47.0"), ("jq", "1.7")]);
        std::fs::write(local.join("jq/1.7/jq"), "binary").unwrap();

        stash_to(&local, &caskroom, &ext, &ext_cask, false, &mut run_rsync).unwrap();
        std::fs::remove_dir_all(local.join("jq")).unwrap();
        stash_to(&local, &caskroom, &ext, &ext_cask, false, &mut run_rsync).unwrap();

        assert_eq!(
            std::fs::read_to_string(ext.join("jq/1.7/jq")).unwrap(),
            "binary"
        );
    }

    // ------------------------------------------------------------------------
    // trim
    // ------------------------------------------------------------------------

    /// Run `trim_at` with a fixed keep set, returning the packages unlinked.
    fn run_trim(
        local: &Path,
        ext: &Path,
        dry_run: bool,
        keep: &[&str],
    ) -> (Result<()>, Vec<String>) {
        let keep: BTreeSet<String> = keep.iter().map(|s| (*s).to_string()).collect();
        let mut unlinked = Vec::new();
        let result = trim_at(local, ext, dry_run, || Ok(keep), &mut |pkg| {
            unlinked.push(pkg.to_string());
        });
        (result, unlinked)
    }

    #[test]
    fn test_trim_skips_keg_with_version_missing_externally() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local");
        let ext = tmp.path().join("ext");
        // External drive only has the old version (stale stash after upgrade).
        make_kegs(&local, &[("ffmpeg", "7.1")]);
        make_kegs(&ext, &[("ffmpeg", "7.0")]);

        let (result, unlinked) = run_trim(&local, &ext, false, &[]);

        result.unwrap();
        assert!(local.join("ffmpeg/7.1").is_dir(), "only copy must survive");
        assert!(unlinked.is_empty());
    }

    #[test]
    fn test_trim_skips_keg_missing_externally() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local");
        let ext = tmp.path().join("ext");
        make_kegs(&local, &[("ffmpeg", "7.1"), ("wget", "1.25")]);
        make_kegs(&ext, &[("wget", "1.25")]);

        let (result, unlinked) = run_trim(&local, &ext, false, &[]);

        result.unwrap();
        assert!(local.join("ffmpeg/7.1").is_dir());
        assert!(!local.join("wget").exists());
        assert_eq!(unlinked, vec!["wget"]);
    }

    #[test]
    fn test_trim_removes_keg_when_all_versions_exist_externally() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local");
        let ext = tmp.path().join("ext");
        make_kegs(
            &local,
            &[("ffmpeg", "7.0"), ("ffmpeg", "7.1"), ("git", "2.47.0")],
        );
        make_kegs(
            &ext,
            &[
                ("ffmpeg", "6.1"),
                ("ffmpeg", "7.0"),
                ("ffmpeg", "7.1"),
                ("git", "2.47.0"),
            ],
        );

        let (result, unlinked) = run_trim(&local, &ext, false, &["git"]);

        result.unwrap();
        assert!(!local.join("ffmpeg").exists());
        assert!(local.join("git/2.47.0").is_dir(), "keep set must survive");
        assert!(ext.join("ffmpeg/7.1").is_dir());
        assert_eq!(unlinked, vec!["ffmpeg"]);
    }

    #[test]
    fn test_trim_dry_run_removes_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local");
        let ext = tmp.path().join("ext");
        make_kegs(&local, &[("ffmpeg", "7.1")]);
        make_kegs(&ext, &[("ffmpeg", "7.1")]);

        let (result, unlinked) = run_trim(&local, &ext, true, &[]);

        result.unwrap();
        assert!(local.join("ffmpeg/7.1").is_dir());
        assert!(unlinked.is_empty());
    }

    #[test]
    fn test_trim_aborts_when_keep_set_fails() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local");
        let ext = tmp.path().join("ext");
        make_kegs(&local, &[("pcre2", "10.44")]);
        make_kegs(&ext, &[("pcre2", "10.44")]);

        let mut unlinked = Vec::new();
        let result = trim_at(
            &local,
            &ext,
            false,
            || resolve_keep_set_with(&["git".to_string()], |_| bail!("brew not found")),
            &mut |pkg| unlinked.push(pkg.to_string()),
        );

        assert!(result.is_err());
        assert!(local.join("pcre2/10.44").is_dir());
        assert!(unlinked.is_empty());
    }

    #[test]
    fn test_resolve_keep_set_with_includes_deps() {
        let keep = resolve_keep_set_with(&["git".to_string()], |pkg| {
            assert_eq!(pkg, "git");
            Ok("gettext\npcre2\n\n".to_string())
        })
        .unwrap();
        let expected: BTreeSet<String> = ["gettext", "git", "pcre2"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(keep, expected);
    }

    #[test]
    fn test_resolve_keep_set_with_propagates_deps_failure() {
        let err =
            resolve_keep_set_with(&["git".to_string()], |_| bail!("No such keg")).unwrap_err();
        assert!(format!("{err:#}").contains("git"), "{err:#}");
    }
}
