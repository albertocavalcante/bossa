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
        &brew_deps,
        &mut run_rsync_capture,
        &mut |pkg| {
            let _ = runner::run("brew", &["unlink", pkg]);
        },
    )
}

/// Remove non-essential kegs from `local_cellar`, but only those whose
/// external copy in `external_cellar` is verified complete (see
/// [`external_copy_problem`]).
///
/// `keep_set`, `verify` (an rsync dry-run returning its itemized output) and
/// `unlink` are injected so tests can run against temp dirs without calling
/// `brew` or `rsync`.
fn trim_at(
    local_cellar: &Path,
    external_cellar: &Path,
    dry_run: bool,
    keep_set: impl FnOnce() -> Result<BTreeSet<String>>,
    deps_of: &dyn Fn(&str) -> Result<String>,
    verify: &mut dyn FnMut(&[String]) -> Result<String>,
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

    // Verify everything first: a package that stays also needs its
    // dependencies to stay.
    let mut verified = Vec::new();
    let mut needed = BTreeSet::new();
    for pkg in &candidates {
        // Safety: the external copy must be complete, otherwise removing the
        // keg would delete the only full copy.
        if let Some(problem) = external_copy_problem(local_cellar, external_cellar, pkg, verify) {
            ui::warn(&format!(
                "Skipping {pkg}: {problem} (re-run 'bossa cellar stash' and make sure it succeeds)"
            ));
            skipped += 1;
            let deps = deps_of(pkg).with_context(|| {
                format!("Cannot determine dependencies of skipped {pkg} — aborting trim")
            })?;
            for dep in deps.lines().map(str::trim).filter(|d| !d.is_empty()) {
                keep_keg(&mut needed, dep);
            }
        } else {
            verified.push(*pkg);
        }
    }

    for pkg in verified {
        if needed.contains(pkg.as_str()) {
            ui::warn(&format!("Keeping {pkg}: a skipped package needs it"));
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
            remove_keg(local_cellar, pkg)?;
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
            "Skipped {skipped} package(s) whose external copy could not be verified complete"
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

/// Why the external copy of `pkg` is not a safe replacement for the local
/// keg, or `None` if it is.
///
/// Every local version directory must exist externally, and an rsync dry run
/// from the local keg to the external one (via `verify`, which returns rsync's
/// itemized output) must report nothing to transfer. This catches partial
/// stashes and symlinks that could not be created (e.g. on exFAT). Any
/// verification error counts as "not verified".
fn external_copy_problem(
    local_cellar: &Path,
    external_cellar: &Path,
    pkg: &str,
    verify: &mut dyn FnMut(&[String]) -> Result<String>,
) -> Option<String> {
    let missing = versions_missing_externally(local_cellar, external_cellar, pkg);
    if !missing.is_empty() {
        return Some(format!(
            "version(s) {} not in external cellar",
            missing.join(", ")
        ));
    }

    let local_keg = local_cellar.join(pkg);
    let external_keg = external_cellar.join(pkg);
    if let (Ok(local), Ok(external)) = (local_keg.canonicalize(), external_keg.canonicalize())
        && local == external
    {
        return Some("the external cellar is the local Cellar".to_string());
    }

    let args = rsync_verify_args(&local_keg, &external_keg);
    let output = match verify(&args) {
        Ok(output) => output,
        Err(e) => return Some(format!("could not verify external copy: {e:#}")),
    };

    let diffs: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if diffs.is_empty() {
        return None;
    }
    let shown = diffs.len().min(3);
    let more = if diffs.len() > shown { ", ..." } else { "" };
    Some(format!(
        "external copy is incomplete ({} difference(s): {}{more})",
        diffs.len(),
        diffs[..shown].join(", ")
    ))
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
        demote_keg(
            Path::new(LOCAL_CELLAR),
            &external,
            pkg,
            || resolve_keep_set(&config.cellar),
            &mut run_rsync_capture,
            &mut |pkg| {
                let _ = runner::run("brew", &["unlink", pkg]);
            },
        )?;
    }

    Ok(())
}

/// Trim the keg of a demoted package, unless a kept package still needs it or
/// its external copy cannot be verified.
fn demote_keg(
    local_cellar: &Path,
    external_cellar: &Path,
    pkg: &str,
    keep_set: impl FnOnce() -> Result<BTreeSet<String>>,
    verify: &mut dyn FnMut(&[String]) -> Result<String>,
    unlink: &mut dyn FnMut(&str),
) -> Result<()> {
    if !local_cellar.join(pkg).exists() || !external_cellar.join(pkg).exists() {
        return Ok(());
    }
    let keep = keep_set().context("Cannot determine packages to keep — not trimming")?;
    if keep.contains(pkg) {
        ui::warn(&format!(
            "Not trimming {pkg} locally: a kept package needs it"
        ));
    } else if let Some(problem) = external_copy_problem(local_cellar, external_cellar, pkg, verify)
    {
        ui::warn(&format!("Not trimming {pkg} locally: {problem}"));
    } else {
        unlink(pkg);
        remove_keg(local_cellar, pkg)?;
        ui::success(&format!("Trimmed {pkg} from local Cellar"));
    }
    Ok(())
}

/// Delete a keg. It is moved out of the Cellar first, so an interrupted
/// removal never leaves a partial keg that looks installed.
fn remove_keg(local_cellar: &Path, pkg: &str) -> Result<()> {
    let trash = local_cellar
        .parent()
        .context("Local Cellar has no parent directory")?
        .join(format!(".bossa-trim-{pkg}"));
    if trash.exists() {
        std::fs::remove_dir_all(&trash)?;
    }
    std::fs::rename(local_cellar.join(pkg), &trash)
        .with_context(|| format!("Failed to move {pkg} out of the Cellar"))?;
    std::fs::remove_dir_all(&trash).with_context(|| format!("Failed to remove {}", trash.display()))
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

/// Build the rsync arguments for a read-only check that `external_keg`
/// already contains everything in `local_keg`.
///
/// A dry run with `--itemize-changes` prints one line per item it would
/// transfer, so empty output means the external copy is complete. `-a` is
/// deliberately not used: exFAT cannot store Unix permissions, so `-p` would
/// flag every file. Instead every file, directory and symlink (`--links`)
/// must exist with the same size. Never `--delete`.
fn rsync_verify_args(local_keg: &Path, external_keg: &Path) -> Vec<String> {
    vec![
        "--dry-run".to_string(),
        "--recursive".to_string(),
        "--links".to_string(),
        "--size-only".to_string(),
        "--itemize-changes".to_string(),
        format!("{}/", local_keg.display()),
        format!("{}/", external_keg.display()),
    ]
}

/// Run the real `rsync` binary with `args`, returning its stdout. A non-zero
/// exit status is an error.
fn run_rsync_capture(args: &[String]) -> Result<String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    runner::run_capture("rsync", &args)
}

/// Run the real `rsync` binary with `args`. A non-zero exit status (e.g. 23,
/// partial transfer) is an error, so a failed stash is never reported as done.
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
    let names = with_formula_names(
        &config.local,
        &list_kegs(Path::new(LOCAL_CELLAR)),
        brew_formula_name,
    )?;
    resolve_keep_set_with(&names, brew_deps)
}

/// Arguments listing a formula's dependencies. `--installed` must not be used:
/// it silently omits dependencies that are installed but outdated.
fn brew_deps_args(pkg: &str) -> [&str; 2] {
    ["deps", pkg]
}

fn brew_deps(pkg: &str) -> Result<String> {
    runner::run_capture("brew", &brew_deps_args(pkg))
}

/// The real name of the formula behind an alias or an old name.
fn brew_formula_name(pkg: &str) -> Result<String> {
    let output = runner::run_capture("brew", &["info", "--json=v2", "--formula", pkg])?;
    let info: serde_json::Value = serde_json::from_str(&output)?;
    info["formulae"][0]["name"]
        .as_str()
        .map(str::to_string)
        .with_context(|| format!("brew info reported no formula named {pkg}"))
}

/// Add the real formula name of every keep-list entry that has no keg of its
/// own name, such as `python` for the keg `python@3.14`.
fn with_formula_names(
    local: &[String],
    kegs: &[String],
    name_of: impl Fn(&str) -> Result<String>,
) -> Result<Vec<String>> {
    let mut names = local.to_vec();
    for pkg in local {
        let keg = pkg.rsplit('/').next().unwrap_or(pkg);
        if !kegs.iter().any(|k| k == keg) {
            names.push(name_of(pkg).with_context(|| {
                format!(
                    "Failed to look up keep-list entry '{pkg}'. \
                     Fix or remove '{pkg}' from [cellar] local in config.toml"
                )
            })?);
        }
    }
    Ok(names)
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
        keep_keg(&mut keep, pkg);
        let deps = deps_of(pkg).with_context(|| {
            format!(
                "Failed to resolve dependencies of keep-list entry '{pkg}'. \
                 Fix or remove '{pkg}' from [cellar] local in config.toml \
                 (is it misspelled or no longer installed?)"
            )
        })?;
        for line in deps.lines() {
            let dep = line.trim();
            if !dep.is_empty() {
                keep_keg(&mut keep, dep);
            }
        }
    }

    Ok(keep)
}

/// Keep a formula under its given name and its keg directory name: tap
/// formulae are reported as `user/tap/formula` but stored as `formula`.
fn keep_keg(keep: &mut BTreeSet<String>, formula: &str) {
    keep.insert(formula.to_string());
    if let Some((_, keg)) = formula.rsplit_once('/') {
        keep.insert(keg.to_string());
    }
}

/// Resolve dependencies for a package to restore from the external cellar.
/// Only returns deps that exist in the external cellar and are missing locally.
fn resolve_deps_for_restore(pkg: &str, external_cellar: &Path) -> Result<Vec<String>> {
    let ext_kegs: BTreeSet<String> = list_kegs(external_cellar).into_iter().collect();
    let local_kegs: BTreeSet<String> = list_kegs(Path::new(LOCAL_CELLAR)).into_iter().collect();

    let deps = match brew_deps(pkg) {
        Ok(output) => {
            let mut names = BTreeSet::new();
            for dep in output.lines().map(str::trim).filter(|d| !d.is_empty()) {
                keep_keg(&mut names, dep);
            }
            names
                .into_iter()
                .filter(|d| ext_kegs.contains(d) && !local_kegs.contains(d))
                .collect()
        }
        Err(e) => {
            ui::warn(&format!(
                "Could not list dependencies of {pkg}, restoring it alone: {e:#}"
            ));
            Vec::new()
        }
    };

    Ok(deps)
}

/// Restore a single keg from external cellar to local, then `brew link`.
fn restore_single_keg(pkg: &str, external_cellar: &Path) -> Result<()> {
    copy_keg_from_external(
        pkg,
        external_cellar,
        Path::new(LOCAL_CELLAR),
        &mut run_rsync,
    )?;

    let link_status = runner::run("brew", &["link", "--overwrite", pkg])?;
    if !link_status.success() {
        ui::warn(&format!("brew link {pkg} failed — may need manual linking"));
    }

    println!("  {} Restored {}", "✓".green(), pkg);
    Ok(())
}

/// Copy `pkg` into `local_cellar`.
///
/// A new keg goes into a staging directory next to the Cellar and is renamed
/// into place only when complete, so an interrupted restore never leaves a
/// partial keg that looks restored. A keg that is already there only gets the
/// files it is missing.
fn copy_keg_from_external(
    pkg: &str,
    external_cellar: &Path,
    local_cellar: &Path,
    rsync: &mut dyn FnMut(&[String]) -> Result<()>,
) -> Result<()> {
    let src_keg = external_cellar.join(pkg);
    if !src_keg.exists() {
        bail!("Package {pkg} not found in external cellar");
    }

    let dst_keg = local_cellar.join(pkg);
    if dst_keg.exists() {
        return complete_keg(&src_keg, &dst_keg, rsync);
    }

    let staging = local_cellar
        .parent()
        .context("Local Cellar has no parent directory")?
        .join(format!(".bossa-restore-{pkg}"));
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    std::fs::create_dir_all(&staging)?;

    let args = [
        "-a".to_string(),
        "--progress".to_string(),
        format!("{}/", src_keg.display()),
        format!("{}/", staging.display()),
    ];
    if let Err(e) = rsync(&args) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e.context(format!("Failed to restore {pkg}")));
    }

    std::fs::create_dir_all(local_cellar)?;
    std::fs::rename(&staging, &dst_keg)
        .with_context(|| format!("Failed to move restored {pkg} into place"))
}

/// Add files missing from an existing keg, as an earlier interrupted restore
/// could leave. Existing files are never replaced, and other versions are only
/// copied when the local keg has none.
fn complete_keg(
    src_keg: &Path,
    dst_keg: &Path,
    rsync: &mut dyn FnMut(&[String]) -> Result<()>,
) -> Result<()> {
    let local_versions = list_kegs(dst_keg);
    for version in list_kegs(src_keg) {
        if local_versions.is_empty() || local_versions.contains(&version) {
            rsync(&[
                "-a".to_string(),
                "--ignore-existing".to_string(),
                format!("{}/", src_keg.join(&version).display()),
                format!("{}/", dst_keg.join(&version).display()),
            ])?;
        }
    }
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
    fn test_stash_to_propagates_rsync_failure() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local/Cellar");
        let caskroom = tmp.path().join("local/Caskroom");
        make_kegs(&local, &[("git", "2.47.0")]);
        std::fs::create_dir_all(&caskroom).unwrap();

        let mut calls = 0;
        let err = stash_to(
            &local,
            &caskroom,
            &tmp.path().join("ext/Cellar"),
            &tmp.path().join("ext/Caskroom"),
            false,
            &mut |_| {
                calls += 1;
                bail!("rsync failed with exit code 23")
            },
        )
        .unwrap_err();

        assert!(format!("{err:#}").contains("exit code 23"), "{err:#}");
        assert_eq!(calls, 1, "must stop after the failed Cellar rsync");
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

    /// Run `trim_at` with a fixed keep set and a verifier that always reports
    /// a clean match, returning the packages unlinked.
    fn run_trim(
        local: &Path,
        ext: &Path,
        dry_run: bool,
        keep: &[&str],
    ) -> (Result<()>, Vec<String>) {
        run_trim_verified(local, ext, dry_run, keep, &mut |_| Ok(String::new()))
    }

    /// Run `trim_at` with a fixed keep set and the given fake rsync verifier.
    fn run_trim_verified(
        local: &Path,
        ext: &Path,
        dry_run: bool,
        keep: &[&str],
        verify: &mut dyn FnMut(&[String]) -> Result<String>,
    ) -> (Result<()>, Vec<String>) {
        let keep: BTreeSet<String> = keep.iter().map(|s| (*s).to_string()).collect();
        let mut unlinked = Vec::new();
        let result = trim_at(
            local,
            ext,
            dry_run,
            || Ok(keep),
            &|_| Ok(String::new()),
            verify,
            &mut |pkg| unlinked.push(pkg.to_string()),
        );
        (result, unlinked)
    }

    #[test]
    fn test_rsync_verify_args_is_dry_run_without_delete() {
        let args = rsync_verify_args(
            Path::new("/local/Cellar/ffmpeg"),
            Path::new("/ext/Cellar/ffmpeg"),
        );
        assert!(
            args.iter().any(|a| a == "--dry-run" || a == "-n"),
            "verification must never write, got {args:?}"
        );
        assert!(args.iter().any(|a| a == "--itemize-changes"));
        assert!(
            args.iter().any(|a| a == "--links"),
            "symlinks must be compared"
        );
        assert!(!args.iter().any(|a| a.starts_with("--delete")));
        assert!(!args.iter().any(|a| a.starts_with("--info")));
        assert_eq!(
            args[args.len() - 2..],
            ["/local/Cellar/ffmpeg/", "/ext/Cellar/ffmpeg/"]
        );
    }

    #[test]
    fn test_trim_skips_keg_when_verifier_reports_differences() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local");
        let ext = tmp.path().join("ext");
        // Every version dir exists externally, but symlinks are missing
        // (e.g. rsync could not create them on exFAT).
        make_kegs(&local, &[("ffmpeg", "7.1"), ("wget", "1.25")]);
        make_kegs(&ext, &[("ffmpeg", "7.1"), ("wget", "1.25")]);

        let mut verified: Vec<Vec<String>> = Vec::new();
        let (result, unlinked) = run_trim_verified(&local, &ext, false, &[], &mut |args| {
            verified.push(args.to_vec());
            if args.iter().any(|a| a.ends_with("/ffmpeg/")) {
                Ok("cL+++++++ 7.1/lib/libavcodec.dylib -> libavcodec.61.dylib\n".to_string())
            } else {
                Ok(String::new())
            }
        });

        result.unwrap();
        assert!(
            local.join("ffmpeg/7.1").is_dir(),
            "incomplete copy: keep local"
        );
        assert!(!local.join("wget").exists());
        assert_eq!(unlinked, vec!["wget"]);
        assert_eq!(verified.len(), 2);
        assert_eq!(
            verified[0][verified[0].len() - 2..],
            [
                format!("{}/", local.join("ffmpeg").display()),
                format!("{}/", ext.join("ffmpeg").display())
            ]
        );
    }

    #[test]
    fn test_trim_removes_keg_when_verifier_reports_clean() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local");
        let ext = tmp.path().join("ext");
        make_kegs(&local, &[("ffmpeg", "7.1")]);
        make_kegs(&ext, &[("ffmpeg", "7.1")]);

        let mut calls = 0;
        let (result, unlinked) = run_trim_verified(&local, &ext, false, &[], &mut |_| {
            calls += 1;
            Ok("\n".to_string())
        });

        result.unwrap();
        assert_eq!(calls, 1);
        assert!(!local.join("ffmpeg").exists());
        assert!(ext.join("ffmpeg/7.1").is_dir());
        assert_eq!(unlinked, vec!["ffmpeg"]);
    }

    #[test]
    fn test_trim_skips_keg_when_verifier_fails() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local");
        let ext = tmp.path().join("ext");
        make_kegs(&local, &[("ffmpeg", "7.1")]);
        make_kegs(&ext, &[("ffmpeg", "7.1")]);

        let (result, unlinked) = run_trim_verified(&local, &ext, false, &[], &mut |_| {
            bail!("Command failed: rsync error: some files/attrs were not transferred (code 23)")
        });

        result.unwrap();
        assert!(local.join("ffmpeg/7.1").is_dir(), "unverified: keep local");
        assert_eq!(unlinked, Vec::<String>::new());
    }

    #[test]
    fn test_trim_dry_run_skips_unverified_keg() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local");
        let ext = tmp.path().join("ext");
        make_kegs(&local, &[("ffmpeg", "7.1")]);
        make_kegs(&ext, &[("ffmpeg", "7.1")]);

        let mut calls = 0;
        let (result, unlinked) = run_trim_verified(&local, &ext, true, &[], &mut |_| {
            calls += 1;
            Ok(">f+++++++ 7.1/bin/ffmpeg\n".to_string())
        });

        result.unwrap();
        assert_eq!(calls, 1, "dry run must verify too");
        assert!(local.join("ffmpeg/7.1").is_dir());
        assert_eq!(unlinked, Vec::<String>::new());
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
        assert_eq!(unlinked, Vec::<String>::new());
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
        assert_eq!(unlinked, Vec::<String>::new());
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
            &|_| Ok(String::new()),
            &mut |_| Ok(String::new()),
            &mut |pkg| unlinked.push(pkg.to_string()),
        );

        assert!(result.is_err());
        assert!(local.join("pcre2/10.44").is_dir());
        assert_eq!(unlinked, Vec::<String>::new());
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

    #[test]
    fn test_resolve_keep_set_with_error_names_entry_and_suggests_fix() {
        let err = resolve_keep_set_with(&["git".to_string(), "nosuchpkg".to_string()], |pkg| {
            if pkg == "nosuchpkg" {
                bail!("No such keg: /opt/homebrew/Cellar/nosuchpkg")
            }
            Ok(String::new())
        })
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("'nosuchpkg'"), "{msg}");
        assert!(!msg.contains("'git'"), "{msg}");
        assert!(msg.contains("[cellar] local"), "{msg}");
        assert!(msg.contains("remove"), "{msg}");
        assert!(msg.contains("No such keg"), "underlying error kept: {msg}");
    }

    #[test]
    fn test_keep_set_includes_keg_name_of_tap_formulae() {
        let keep = resolve_keep_set_with(&["hashicorp/tap/terraform".to_string()], |_| {
            Ok("user/tap/libfoo\n".to_string())
        })
        .unwrap();
        assert!(keep.contains("terraform"), "{keep:?}");
        assert!(keep.contains("libfoo"), "{keep:?}");
    }

    #[test]
    fn test_interrupted_restore_is_not_treated_as_restored() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local/Cellar");
        let ext = tmp.path().join("ext/Cellar");
        std::fs::create_dir_all(&local).unwrap();
        make_kegs(&ext, &[("jq", "1.7")]);
        std::fs::write(ext.join("jq/1.7/jq"), "binary").unwrap();

        // rsync copies part of the keg and then fails.
        copy_keg_from_external("jq", &ext, &local, &mut |args| {
            std::fs::create_dir_all(Path::new(args.last().unwrap()).join("1.7"))?;
            bail!("interrupted")
        })
        .unwrap_err();
        assert!(!local.join("jq").exists());
        assert_eq!(list_kegs(&local), Vec::<String>::new());

        copy_keg_from_external("jq", &ext, &local, &mut run_rsync).unwrap();
        assert_eq!(
            std::fs::read_to_string(local.join("jq/1.7/jq")).unwrap(),
            "binary"
        );
    }

    #[test]
    fn test_restore_discards_staging_left_by_a_killed_run() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local/Cellar");
        let ext = tmp.path().join("ext/Cellar");
        std::fs::create_dir_all(&local).unwrap();
        make_kegs(&ext, &[("jq", "1.7")]);
        let stale = tmp.path().join("local/.bossa-restore-jq/0.9");
        std::fs::create_dir_all(&stale).unwrap();

        copy_keg_from_external("jq", &ext, &local, &mut run_rsync).unwrap();

        assert_eq!(list_kegs(&local.join("jq")), vec!["1.7"]);
        assert!(!tmp.path().join("local/.bossa-restore-jq").exists());
    }

    #[test]
    fn test_brew_deps_does_not_hide_outdated_dependencies() {
        assert_eq!(brew_deps_args("node"), ["deps", "node"]);
    }

    #[test]
    fn test_keep_list_alias_protects_the_real_keg() {
        let names = with_formula_names(
            &["python".to_string(), "git".to_string()],
            &["git".to_string(), "python@3.14".to_string()],
            |pkg| {
                assert_eq!(pkg, "python");
                Ok("python@3.14".to_string())
            },
        )
        .unwrap();
        let keep = resolve_keep_set_with(&names, |_| Ok(String::new())).unwrap();
        assert!(keep.contains("python@3.14"), "{keep:?}");
    }

    #[test]
    fn test_trim_keeps_dependencies_of_skipped_packages() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local");
        let ext = tmp.path().join("ext");
        make_kegs(&local, &[("app", "2"), ("lib", "1")]);
        make_kegs(&ext, &[("app", "1"), ("lib", "1")]);

        trim_at(
            &local,
            &ext,
            false,
            || Ok(BTreeSet::new()),
            &|_| Ok("lib\n".to_string()),
            &mut |_| Ok(String::new()),
            &mut |pkg| panic!("unlinked {pkg}"),
        )
        .unwrap();

        assert!(local.join("app/2").is_dir());
        assert!(local.join("lib/1").is_dir());
    }

    #[test]
    fn test_demote_keeps_a_keg_that_a_kept_package_needs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local");
        let ext = tmp.path().join("ext");
        make_kegs(&local, &[("pcre2", "10")]);
        make_kegs(&ext, &[("pcre2", "10")]);
        let demote = |needed: &[&str]| {
            let keep = needed.iter().map(|s| (*s).to_string()).collect();
            demote_keg(
                &local,
                &ext,
                "pcre2",
                || Ok(keep),
                &mut |_| Ok(String::new()),
                &mut |_| {},
            )
            .unwrap();
        };

        demote(&["pcre2"]);
        assert!(local.join("pcre2").is_dir());
        demote(&[]);
        assert!(!local.join("pcre2").exists());
        assert!(!tmp.path().join(".bossa-trim-pcre2").exists());
    }

    #[test]
    #[cfg(unix)]
    fn test_trim_refuses_when_external_cellar_is_the_local_one() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local");
        make_kegs(&local, &[("jq", "1.7")]);

        let (result, unlinked) = run_trim(&local, &local, false, &[]);

        result.unwrap();
        assert_eq!(unlinked, Vec::<String>::new());
        assert!(local.join("jq/1.7").is_dir());
    }

    #[test]
    #[cfg(unix)]
    fn test_real_rsync_check_reports_missing_files_and_links() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local");
        let ext = tmp.path().join("ext");
        for root in [&local, &ext] {
            std::fs::create_dir_all(root.join("jq/1.7")).unwrap();
            std::fs::write(root.join("jq/1.7/jq"), "binary").unwrap();
            std::os::unix::fs::symlink("jq", root.join("jq/1.7/alias")).unwrap();
        }
        let problem = || external_copy_problem(&local, &ext, "jq", &mut run_rsync_capture);

        assert_eq!(problem(), None);
        std::fs::remove_file(ext.join("jq/1.7/alias")).unwrap();
        assert!(problem().is_some());
        std::os::unix::fs::symlink("jq", ext.join("jq/1.7/alias")).unwrap();
        std::fs::remove_file(ext.join("jq/1.7/jq")).unwrap();
        assert!(problem().is_some());
    }

    #[test]
    fn test_restore_completes_a_partial_keg_without_replacing_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let local = tmp.path().join("local/Cellar");
        let ext = tmp.path().join("ext/Cellar");
        make_kegs(&local, &[("jq", "1.7")]);
        make_kegs(&ext, &[("jq", "1.7"), ("jq", "1.6")]);
        std::fs::write(local.join("jq/1.7/kept"), "local").unwrap();
        std::fs::write(ext.join("jq/1.7/kept"), "external").unwrap();
        std::fs::write(ext.join("jq/1.7/missing"), "external").unwrap();

        copy_keg_from_external("jq", &ext, &local, &mut run_rsync).unwrap();

        let read = |name| std::fs::read_to_string(local.join("jq/1.7").join(name)).unwrap();
        assert_eq!(read("kept"), "local");
        assert_eq!(read("missing"), "external");
        assert!(!local.join("jq/1.6").exists());
    }
}
