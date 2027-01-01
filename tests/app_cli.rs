//! Real dispatch with isolated roots. These fixtures are not an OS sandbox.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[cfg(unix)]
#[path = "../src/test_script.rs"]
mod test_script;

fn fixture_process_capacity() -> std::sync::MutexGuard<'static, ()> {
    static CAPACITY: std::sync::Mutex<()> = std::sync::Mutex::new(());
    CAPACITY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(unix)]
fn fixture_git() -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    static GIT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    GIT.get_or_init(|| {
        let path = std::env::var_os("PATH").expect("Git fixtures need an explicit tool PATH");
        std::env::split_paths(&path)
            .map(|dir| dir.join("git"))
            .find(|path| {
                path.metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
            .expect("Git fixtures require Git on the test runner PATH")
            .canonicalize()
            .unwrap()
    })
    .clone()
}

#[cfg(unix)]
impl Fixture {
    fn real_git(&self) {
        std::os::unix::fs::symlink(fixture_git(), self.root.path().join("bin/git")).unwrap();
    }

    fn git(&self, args: &[&str]) -> Output {
        use bossa::ProcessRunner as _;
        let _capacity = fixture_process_capacity();
        let root = self.root.path();
        let environment = std::collections::BTreeMap::from([
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("HOME".into(), root.join("home").into_os_string()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            (
                "GIT_CONFIG_GLOBAL".into(),
                root.join("home/unused-gitconfig").into_os_string(),
            ),
            ("GIT_AUTHOR_NAME".into(), "Fixture".into()),
            ("GIT_COMMITTER_NAME".into(), "Fixture".into()),
            ("GIT_AUTHOR_EMAIL".into(), "fixture@example.invalid".into()),
            (
                "GIT_COMMITTER_EMAIL".into(),
                "fixture@example.invalid".into(),
            ),
        ]);
        let mut all: Vec<std::ffi::OsString> = [
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        all.extend(args.iter().map(|arg| (*arg).into()));
        let output = bossa::SystemRunner::new(environment)
            .with_limits(bossa::ProcessLimits {
                timeout: Duration::from_secs(10),
                max_output_bytes: 64 * 1024,
            })
            .run(
                &bossa::CommandRequest {
                    program: fixture_git().into_os_string(),
                    args: all,
                    working_dir: root.into(),
                },
                bossa::IoMode::Capture,
            )
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn seed_repository(&self) -> PathBuf {
        self.real_git();
        let source = self.root.path().join("source with spaces");
        self.git(&[
            "init",
            "--initial-branch=main",
            "--template=",
            source.to_str().unwrap(),
        ]);
        fs::write(source.join("content"), "committed\n").unwrap();
        self.git(&["-C", source.to_str().unwrap(), "add", "content"]);
        self.git(&["-C", source.to_str().unwrap(), "commit", "-m", "fixture"]);
        self.git(&["-C", source.to_str().unwrap(), "branch", "dev"]);
        source
    }

    fn workspace_config(&self, source: &std::path::Path, branches: &str) {
        fs::write(self.root.path().join("config/config.toml"), format!("[workspaces]\n[[workspaces.repos]]\nname='repo'\ncategory='work'\nurl='{}'\nworktrees=[{branches}]\n", source.display())).unwrap();
    }

    fn assert_command(&self, args: &[&str], success: bool) -> Output {
        let output = self.command(args).unwrap();
        assert_eq!(
            output.status.success(),
            success,
            "{args:?}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
}

#[test]
#[cfg(unix)]
fn collections_failed_clone_stays_visible_to_status_sync_and_add() {
    let fixture = Fixture::new();
    fixture.real_git();
    let root = fixture.root.path();
    let collection = root.join("collection");
    let missing = root.join("missing.git");
    let records = root.join("state/collection-clones");
    fs::write(root.join("config/config.toml"), format!(
        "[collections.fixture]\npath='{}'\n[[collections.fixture.repos]]\nname='repo'\nurl='{}'\n",
        collection.display(), missing.display()
    )).unwrap();
    fixture.assert_command(&["collections", "sync", "fixture"], false);
    assert_eq!(fs::read_dir(&records).unwrap().count(), 1);
    fixture.assert_command(&["collections", "status", "fixture"], false);
    fixture.assert_command(&["collections", "sync", "fixture"], false);
    fixture.assert_command(
        &[
            "collections",
            "add",
            "fixture",
            missing.to_str().unwrap(),
            "--name",
            "repo",
            "--clone",
        ],
        false,
    );
    assert_eq!(fs::read_dir(&records).unwrap().count(), 1);
}

#[test]
#[cfg(unix)]
fn collections_add_reaches_clone_and_retains_pending_failure() {
    let fixture = Fixture::new();
    fixture.real_git();
    let root = fixture.root.path();
    let collection = root.join("collection");
    let missing = root.join("missing.git");
    fs::write(
        root.join("config/config.toml"),
        format!("[collections.fixture]\npath='{}'\n", collection.display()),
    )
    .unwrap();
    let output = fixture.assert_command(
        &[
            "collections",
            "add",
            "fixture",
            missing.to_str().unwrap(),
            "--name",
            "newrepo",
            "--clone",
        ],
        false,
    );
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(diagnostic.contains("pending"), "{diagnostic}");
    assert!(collection.join("newrepo").is_dir());
    assert_eq!(
        fs::read_dir(root.join("state/collection-clones"))
            .unwrap()
            .count(),
        1
    );
    assert!(
        fs::read_to_string(root.join("config/config.toml"))
            .unwrap()
            .contains("newrepo")
    );
}

#[test]
#[cfg(unix)]
fn verified_setup_normalizes_local_locators_and_requires_read_only_git_capability() {
    for locator in [
        "./source with spaces/",
        "./home/../source with spaces",
        "./source:local",
    ] {
        let fixture = Fixture::new();
        let mut source = fixture.seed_repository();
        if locator == "./source:local" {
            let renamed = fixture.root.path().join("source:local");
            fs::rename(&source, &renamed).unwrap();
            source = renamed;
        }
        fixture.workspace_config(std::path::Path::new(locator), "'main'");
        fixture.assert_command(&["apply", "workspaces", "--yes"], true);
        let bare = fixture.root.path().join("workspaces/work/repo.git");
        let spelled_origin = format!("{}/./", source.display());
        fixture.git(&[
            "-C",
            bare.to_str().unwrap(),
            "config",
            "remote.origin.url",
            &spelled_origin,
        ]);
        fixture.assert_command(&["apply", "workspaces", "--yes"], true);
    }
    let fixture = Fixture::new();
    fixture.executable("git", include_str!("fixtures/setup-git.sh"));
    fixture.workspace_config(&fixture.root.path().join("absent-source"), "'main'");
    for args in [
        vec!["apply", "workspaces", "--dry-run"],
        vec!["apply", "workspaces", "--yes"],
    ] {
        let output = fixture
            .command_with_env(
                &args,
                &[("BOSSA_TEST_GIT_FAILURE", Some("unsupported-observation"))],
            )
            .unwrap();
        assert!(!output.status.success());
        assert!(!fixture.root.path().join("workspaces/work").exists());
    }
}

fn binary() -> PathBuf {
    // Cargo supplies an absolute path; rules_rust also defines this variable,
    // but relative to the test's runfiles workspace. Resolve either before cwd
    // changes for the child.
    let binary = option_env!("CARGO_BIN_EXE_bossa").map_or_else(
        || {
            std::env::var_os("BOSSA_TEST_BINARY")
                .map(PathBuf::from)
                .expect("Cargo or Bazel must supply the executable")
        },
        PathBuf::from,
    );
    if binary.is_absolute() {
        binary
    } else {
        std::env::current_dir().unwrap().join(binary)
    }
}

#[test]
#[cfg(unix)]
fn verified_workspace_preview_creation_and_dirty_rerun_use_real_git() {
    let fixture = Fixture::new();
    let source = fixture.seed_repository();
    fixture.workspace_config(&source, "'main','dev'");
    let root = fixture.root.path();
    fixture.assert_command(&["apply", "workspaces", "--dry-run", "--yes"], true);
    fixture.assert_command(&["diff", "workspaces"], true);
    assert!(!root.join("workspaces/work").exists());
    fixture.assert_command(&["apply", "workspaces", "--yes"], true);
    let bare = root.join("workspaces/work/repo.git");
    for branch in ["main", "dev"] {
        let tree = root.join("workspaces/work/repo").join(branch);
        assert!(tree.join(".git").is_file());
        assert_eq!(
            fs::read_to_string(tree.join("content")).unwrap(),
            "committed\n"
        );
        let common = fixture.git(&[
            "-C",
            tree.to_str().unwrap(),
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ]);
        assert_eq!(
            PathBuf::from(String::from_utf8(common.stdout).unwrap().trim())
                .canonicalize()
                .unwrap(),
            bare.canonicalize().unwrap()
        );
        fs::write(tree.join("content"), "dirty kept\n").unwrap();
        fs::write(tree.join("untracked"), "untracked kept\n").unwrap();
    }
    fixture.assert_command(&["apply", "workspaces.repo", "--yes"], true);
    fixture.assert_command(&["status", "workspaces.repo"], true);
    fixture.assert_command(&["diff", "workspaces.repo"], true);
    for branch in ["main", "dev"] {
        let tree = root.join("workspaces/work/repo").join(branch);
        assert_eq!(
            fs::read_to_string(tree.join("content")).unwrap(),
            "dirty kept\n"
        );
        assert_eq!(
            fs::read_to_string(tree.join("untracked")).unwrap(),
            "untracked kept\n"
        );
    }
    assert_eq!(fs::read_dir(root.join("state")).unwrap().count(), 0);
}

#[test]
#[cfg(unix)]
fn verified_workspace_conflicts_are_preserved_and_block_the_entire_selection() {
    for conflict in [
        "ordinary-directory",
        "wrong-origin",
        "wrong-branch",
        "unregistered",
        "branch-elsewhere",
        "missing-branch",
        "locked",
    ] {
        let fixture = Fixture::new();
        let source = fixture.seed_repository();
        fixture.workspace_config(
            &source,
            if conflict == "missing-branch" {
                "'main','absent'"
            } else {
                "'main','dev'"
            },
        );
        let root = fixture.root.path();
        let bare = root.join("workspaces/work/repo.git");
        let tree = root.join("workspaces/work/repo/main");
        if conflict == "ordinary-directory" {
            fs::create_dir_all(&tree).unwrap();
            fs::write(tree.join("keep"), "owner data").unwrap();
        } else if conflict != "missing-branch" {
            fs::create_dir_all(bare.parent().unwrap()).unwrap();
            fixture.git(&[
                "clone",
                "--bare",
                "--template=",
                source.to_str().unwrap(),
                bare.to_str().unwrap(),
            ]);
            match conflict {
                "wrong-origin" => {
                    fixture.git(&[
                        "-C",
                        bare.to_str().unwrap(),
                        "config",
                        "remote.origin.url",
                        "wrong-source",
                    ]);
                }
                "wrong-branch" | "locked" => {
                    fixture.git(&[
                        "-C",
                        bare.to_str().unwrap(),
                        "worktree",
                        "add",
                        tree.to_str().unwrap(),
                        if conflict == "wrong-branch" {
                            "dev"
                        } else {
                            "main"
                        },
                    ]);
                    if conflict == "locked" {
                        fixture.git(&[
                            "-C",
                            bare.to_str().unwrap(),
                            "worktree",
                            "lock",
                            tree.to_str().unwrap(),
                        ]);
                    }
                }
                "unregistered" => {
                    fixture.git(&[
                        "clone",
                        "--template=",
                        source.to_str().unwrap(),
                        tree.to_str().unwrap(),
                    ]);
                }
                "branch-elsewhere" => {
                    fixture.git(&[
                        "-C",
                        bare.to_str().unwrap(),
                        "worktree",
                        "add",
                        root.join("elsewhere").to_str().unwrap(),
                        "main",
                    ]);
                }
                _ => unreachable!(),
            }
        }
        // An earlier collection would clone unless every selected observation
        // is completed before effects.
        let config = root.join("config/config.toml");
        let mut text = fs::read_to_string(&config).unwrap();
        text.push_str(&format!(
            "\n[collections.first]\npath='{}'\n[[collections.first.repos]]\nname='new'\nurl='{}'\n",
            root.join("collection").display(),
            source.display()
        ));
        fs::write(config, text).unwrap();
        fixture.assert_command(&["apply", "--yes"], false);
        assert!(!root.join("collection").exists(), "{conflict}");
        assert!(
            !root.join("workspaces/work/repo/dev").exists(),
            "{conflict}"
        );
        if conflict == "ordinary-directory" {
            assert_eq!(fs::read_to_string(tree.join("keep")).unwrap(), "owner data");
        }
        if conflict == "missing-branch" {
            assert!(!bare.exists());
        }
    }
}

#[test]
#[cfg(unix)]
fn verified_collection_honors_clone_settings_and_preserves_existing_conflicts() {
    let fixture = Fixture::new();
    let source = fixture.seed_repository();
    let root = fixture.root.path();
    fs::write(root.join("config/config.toml"), format!("[collections.fixture]\npath='{}'\n[collections.fixture.clone]\ndepth=1\nsingle_branch=true\noptions=['--no-checkout']\n[[collections.fixture.repos]]\nname='repo'\nurl='{}'\ndefault_branch='dev'\n", root.join("collection").display(), source.display())).unwrap();
    fixture.assert_command(&["apply", "collections.fixture", "--yes"], true);
    let checkout = root.join("collection/repo");
    assert!(checkout.join(".git").is_dir());
    assert!(!checkout.join("content").exists());
    assert_eq!(
        fixture
            .git(&[
                "-C",
                checkout.to_str().unwrap(),
                "rev-parse",
                "--is-shallow-repository"
            ])
            .stdout,
        b"true\n"
    );
    assert_eq!(
        fixture
            .git(&[
                "-C",
                checkout.to_str().unwrap(),
                "config",
                "--local",
                "--get",
                "remote.origin.fetch"
            ])
            .stdout,
        b"+refs/heads/dev:refs/remotes/origin/dev\n"
    );
    fs::write(checkout.join("keep"), "untracked").unwrap();
    fixture.assert_command(&["apply", "collections", "--yes"], true);
    fixture.git(&[
        "-C",
        checkout.to_str().unwrap(),
        "symbolic-ref",
        "HEAD",
        "refs/heads/main",
    ]);
    fixture.assert_command(&["apply", "collections", "--yes"], false);
    assert_eq!(
        fs::read_to_string(checkout.join("keep")).unwrap(),
        "untracked"
    );
}

#[test]
#[cfg(unix)]
fn verified_setup_rejects_wrong_links_unavailable_mounts_and_unknown_selectors() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let mount = root.join("mount");
    fs::create_dir(&mount).unwrap();
    fs::write(mount.join("content"), "source").unwrap();
    let link = root.join("link");
    let config = root.join("config/config.toml");
    let text = format!(
        "[storage.disk]\nmount='{}'\ntype='internal'\n[[storage.disk.symlinks]]\nfrom='{}'\nto='{{mount}}/content'\n",
        mount.display(),
        link.display()
    );
    fs::write(&config, &text).unwrap();
    fixture.assert_command(&["apply", "storage", "--yes"], true);
    fixture.assert_command(&["apply", "storage.disk", "--yes"], true);
    fixture.assert_command(&["status", "storage"], true);
    fs::remove_file(&link).unwrap();
    for kind in ["wrong", "dangling", "file"] {
        let wrong = root.join("wrong");
        if kind == "file" {
            fs::write(&link, "keep").unwrap();
        } else {
            if kind == "wrong" {
                fs::write(&wrong, "keep").unwrap();
            }
            std::os::unix::fs::symlink(&wrong, &link).unwrap();
        }
        fixture.assert_command(&["apply", "storage", "--yes"], false);
        if kind == "file" {
            assert_eq!(fs::read_to_string(&link).unwrap(), "keep");
        } else {
            assert_eq!(fs::read_link(&link).unwrap(), wrong);
        }
        fs::remove_file(&link).unwrap();
        if wrong.exists() {
            fs::remove_file(wrong).unwrap();
        }
    }
    fs::write(&config, text.replace("type='internal'", "type='external'")).unwrap();
    fixture.assert_command(&["apply", "storage", "--yes"], false);
    assert!(!link.exists());
    for target in ["unknown", "storage.missing", "unknown.disk", "storage."] {
        for command in ["status", "diff", "apply"] {
            fixture.assert_command(&[command, target], false);
        }
    }
}

#[test]
#[cfg(unix)]
fn verified_setup_reports_failed_clone_and_never_accepts_marker_directories_as_repositories() {
    for case in ["missing-source", "marker-only"] {
        let fixture = Fixture::new();
        fixture.real_git();
        let root = fixture.root.path();
        if case == "marker-only" {
            fs::create_dir_all(root.join("collection/repo/.git")).unwrap();
        }
        fs::write(root.join("config/config.toml"), format!("[collections.fixture]\npath='{}'\n[[collections.fixture.repos]]\nname='repo'\nurl='{}'\n", root.join("collection").display(), root.join("absent-source").display())).unwrap();
        let output = fixture.assert_command(&["apply", "collections", "--yes"], false);
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("Selected postconditions verified")
        );
        if case == "marker-only" {
            assert!(root.join("collection/repo/.git").is_dir());
        }
    }
}

#[test]
#[cfg(unix)]
fn verified_setup_retains_partial_effects_and_rejects_success_without_a_repository() {
    for mode in ["clone", "no-repository", "worktree"] {
        let fixture = Fixture::new();
        let source = fixture.seed_repository();
        fixture.workspace_config(&source, "'main','dev'");
        let root = fixture.root.path();
        fs::remove_file(root.join("bin/git")).unwrap();
        fixture.executable("git", include_str!("fixtures/setup-git.sh"));
        let output = fixture
            .command_with_env(
                &["apply", "workspaces", "--yes"],
                &[("BOSSA_TEST_GIT_FAILURE", Some(mode))],
            )
            .unwrap();
        assert!(!output.status.success(), "{mode}");
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("Selected postconditions verified")
        );
        let bare = root.join("workspaces/work/repo.git");
        let main = root.join("workspaces/work/repo/main");
        let dev = root.join("workspaces/work/repo/dev");
        match mode {
            "clone" => {
                assert_eq!(
                    fs::read_to_string(bare.join("partial")).unwrap(),
                    "partial clone retained\n"
                );
            }
            "worktree" => {
                assert!(main.join(".git").is_file());
                assert_eq!(
                    fs::read_to_string(dev.join("partial")).unwrap(),
                    "partial worktree retained\n"
                );
            }
            _ => {
                assert!(bare.is_dir());
                assert_eq!(fs::read_dir(&bare).unwrap().count(), 0);
            }
        }
        // A partial destination is retained and blocked on rerun, never repaired.
        fixture.assert_command(&["apply", "workspaces", "--yes"], false);
        if mode == "clone" {
            assert!(bare.join("partial").is_file());
        }
        if mode == "worktree" {
            assert!(dev.join("partial").is_file());
        }
    }
}

#[test]
#[cfg(unix)]
fn verified_selection_ignores_unused_workspace_paths_and_rejects_ambiguous_names() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    fs::create_dir(root.join("mount")).unwrap();
    std::os::unix::fs::symlink(root.join("absent"), root.join("unused-root")).unwrap();
    fs::write(root.join("config/config.toml"), format!("[collections.same]\npath='{}'\n[storage.same]\nmount='{}'\ntype='internal'\n[workspaces]\nroot='{}'\n[[workspaces.repos]]\nname='unused'\nurl='unused-source'\n", root.join("collection").display(), root.join("mount").display(), root.join("unused-root").display())).unwrap();
    for target in ["collections", "storage.same"] {
        for command in ["status", "diff"] {
            let output = fixture
                .command_with_env(&[command, target], &[("BOSSA_WORKSPACES_DIR", None)])
                .unwrap();
            assert!(
                output.status.success(),
                "{command} {target}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let output = fixture
            .command_with_env(
                &["apply", target, "--yes"],
                &[("BOSSA_WORKSPACES_DIR", None)],
            )
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    for command in ["status", "diff", "apply"] {
        fixture.assert_command(&[command, "same"], false);
    }
}

#[test]
#[cfg(unix)]
fn verified_setup_clears_inherited_git_repository_and_command_config_injection() {
    let fixture = Fixture::new();
    let source = fixture.seed_repository();
    fixture.workspace_config(&source, "'main'");
    let root = fixture.root.path();
    let external = root.join("external.git");
    fixture.git(&["init", "--bare", "--template=", external.to_str().unwrap()]);
    let output = fixture
        .command_with_env(
            &["apply", "workspaces", "--yes"],
            &[
                ("GIT_DIR", Some(external.to_str().unwrap())),
                ("GIT_WORK_TREE", Some(root.to_str().unwrap())),
                (
                    "GIT_INDEX_FILE",
                    Some(root.join("external-index").to_str().unwrap()),
                ),
                ("GIT_CONFIG_COUNT", Some("1")),
                ("GIT_CONFIG_KEY_0", Some("core.bare")),
                ("GIT_CONFIG_VALUE_0", Some("true")),
                ("GIT_CONFIG_PARAMETERS", Some("'core.bare'='true'")),
            ],
        )
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(root.join("workspaces/work/repo/main/.git").is_file());
    assert!(!root.join("external-index").exists());
    assert!(!external.join("worktrees").exists());
}

struct Fixture {
    root: TempDir,
}

struct RunningChild(Child);

impl Drop for RunningChild {
    fn drop(&mut self) {
        // Also covers output/metadata/read errors while the child is running.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Fixture {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        for name in ["home", "config", "state", "workspaces", "bin"] {
            fs::create_dir(root.path().join(name)).unwrap();
        }
        Self { root }
    }

    fn command(&self, args: &[&str]) -> io::Result<Output> {
        self.command_with_env(args, &[])
    }

    fn command_with_env(
        &self,
        args: &[&str],
        overrides: &[(&str, Option<&str>)],
    ) -> io::Result<Output> {
        self.command_after_spawn(args, overrides, |_| Ok(()))
    }

    fn command_after_spawn(
        &self,
        args: &[&str],
        overrides: &[(&str, Option<&str>)],
        started: impl FnOnce(u32) -> io::Result<()>,
    ) -> io::Result<Output> {
        // Bound real-CLI process pressure so timing assertions have stable
        // scheduler capacity. Supervisor concurrency has dedicated library tests.
        let _capacity = fixture_process_capacity();
        let root = self.root.path();
        // File-backed output avoids pipe deadlock while the parent enforces a
        // deadline. Process-supervision cases use finite, owned child fixtures.
        let stdout = fs::File::create(root.join("stdout"))?;
        let stderr = fs::File::create(root.join("stderr"))?;
        let mut command = Command::new(binary());
        command
            .args(args)
            .current_dir(root)
            .env_clear()
            .env("HOME", root.join("home"))
            .env("USERPROFILE", root.join("home"))
            .env("BOSSA_CONFIG_DIR", root.join("config"))
            .env("BOSSA_STATE_DIR", root.join("state"))
            .env("BOSSA_WORKSPACES_DIR", root.join("workspaces"))
            .env("XDG_CONFIG_HOME", root.join("home/.config"))
            .env("XDG_STATE_HOME", root.join("home/.local/state"))
            .env("PATH", root.join("bin"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.join("home/unused-gitconfig"))
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr);
        #[cfg(unix)]
        command.env("BOSSA_TEST_REAL_GIT", fixture_git());
        for (key, value) in overrides {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        let mut child = RunningChild(command.spawn()?);
        let deadline = Instant::now() + Duration::from_secs(10);
        if let Err(error) = started(child.0.id()) {
            let stdout = fs::read(root.join("stdout"))?;
            let stderr = fs::read(root.join("stderr"))?;
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "{error}; fixture stdout: {}; fixture stderr: {}",
                    String::from_utf8_lossy(&stdout),
                    String::from_utf8_lossy(&stderr)
                ),
            ));
        }
        let status = loop {
            if let Some(status) = child.0.try_wait()? {
                break status;
            }
            let output_size =
                fs::metadata(root.join("stdout"))?.len() + fs::metadata(root.join("stderr"))?.len();
            if Instant::now() >= deadline || output_size >= 64 * 1024 {
                use std::io::Read as _;
                let read = |name| -> io::Result<String> {
                    let mut bytes = Vec::new();
                    fs::File::open(root.join(name))?
                        .take(64 * 1024)
                        .read_to_end(&mut bytes)?;
                    Ok(String::from_utf8_lossy(&bytes).into_owned())
                };
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "fixture {args:?} exceeded time or output limit; stdout: {}; stderr: {}",
                        read("stdout")?,
                        read("stderr")?
                    ),
                ));
            }
            thread::sleep(Duration::from_millis(10));
        };
        let stdout = fs::read(root.join("stdout"))?;
        let stderr = fs::read(root.join("stderr"))?;
        assert!(stdout.len() + stderr.len() < 64 * 1024);
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }
}

#[test]
fn actual_add_collection_dispatch_writes_only_the_selected_config_root() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let config = root.join("config/config.toml");
    let output = fixture
        .command(&["add", "collection", "fixture", "~/collections"])
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document = fs::read_to_string(&config).unwrap();
    assert!(document.contains("[collections.fixture]"));
    assert!(document.contains("~/collections"));
    for name in ["home", "state", "workspaces", "bin"] {
        assert_eq!(fs::read_dir(root.join(name)).unwrap().count(), 0, "{name}");
    }
}

#[test]
#[cfg(unix)]
fn concurrent_crud_preserves_both_updates_and_noop_preserves_source_bytes() {
    use bossa::ProcessRunner as _;
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let capacity = fixture_process_capacity();
    let environment = std::collections::BTreeMap::from([
        ("HOME".into(), root.join("home").into_os_string()),
        (
            "BOSSA_CONFIG_DIR".into(),
            root.join("config").into_os_string(),
        ),
        (
            "BOSSA_STATE_DIR".into(),
            root.join("state").into_os_string(),
        ),
        ("PATH".into(), root.join("bin").into_os_string()),
    ]);
    thread::scope(|scope| {
        let jobs = ["first", "second"].map(|name| {
            scope.spawn(|| {
                let output = bossa::SystemRunner::new(environment.clone())
                    .with_limits(bossa::ProcessLimits {
                        timeout: Duration::from_secs(10),
                        max_output_bytes: 64 * 1024,
                    })
                    .run(
                        &bossa::CommandRequest {
                            program: binary().into_os_string(),
                            args: ["add", "collection", name, "~/fixture"]
                                .into_iter()
                                .map(Into::into)
                                .collect(),
                            working_dir: root.into(),
                        },
                        bossa::IoMode::Capture,
                    )
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            })
        });
        for job in jobs {
            job.join().unwrap();
        }
    });
    let path = root.join("config/config.toml");
    let content = fs::read_to_string(&path).unwrap();
    let parsed: toml::Value = toml::from_str(&content).unwrap();
    assert_eq!(parsed["collections"].as_table().unwrap().len(), 2);
    let with_comment = format!("# Owner comment\n{content}");
    fs::write(&path, &with_comment).unwrap();
    drop(capacity);
    assert!(
        fixture
            .command(&["add", "collection", "first", "~/fixture"])
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(path).unwrap(), with_comment);
}

#[test]
fn malformed_inventory_stops_stow_and_caches_before_directory_creation() {
    for command in [["stow", "sync"], ["caches", "apply"]] {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        let source = root.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(
            root.join("config/config.toml"),
            format!(
                "[symlinks]\nsource='{}'\ntarget='{}'\npackages=['missing']\n",
                source.display(),
                root.join("home").display()
            ),
        )
        .unwrap();
        fs::write(
            root.join("config/caches.toml"),
            format!(
                "[external_drive]\nname='fixture'\nmount_point='{}'\nbase_path='cache-data'\n",
                root.display()
            ),
        )
        .unwrap();
        let state = root.join("state/state.toml");
        fs::write(&state, "[broken").unwrap();
        let output = fixture.command(&command).unwrap();
        assert!(!output.status.success(), "{command:?}");
        assert_eq!(fs::read(&state).unwrap(), b"[broken");
        assert!(!source.join("missing").exists());
        assert!(!root.join("cache-data").exists());
        assert_eq!(fs::read_dir(root.join("state")).unwrap().count(), 1);
    }
}

#[test]
#[cfg(unix)]
fn stow_reports_failed_required_recording_and_retains_the_completed_link() {
    use std::os::unix::fs::PermissionsExt as _;
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let source = root.join("source");
    fs::create_dir_all(source.join("shell")).unwrap();
    fs::write(source.join("shell/.fixture-rc"), "owned\n").unwrap();
    fs::write(
        root.join("config/config.toml"),
        format!(
            "[symlinks]\nsource='{}'\ntarget='{}'\npackages=['shell']\n",
            source.display(),
            root.join("home").display()
        ),
    )
    .unwrap();
    let state = root.join("state/state.toml");
    let original = "last_updated = '2026-11-07T00:00:00Z'\n";
    fs::write(&state, original).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o400)).unwrap();
    let output = fixture.command(&["stow", "sync"]).unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("earlier symlink effects may remain"));
    assert_eq!(fs::read_to_string(&state).unwrap(), original);
    assert_eq!(
        fs::read_link(root.join("home/.fixture-rc")).unwrap(),
        source.join("shell/.fixture-rc")
    );
    fs::set_permissions(state, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn selected_empty_nova_preview_needs_no_live_tools_or_state() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    fs::write(root.join("config/config.toml"), "[defaults]\n").unwrap();
    let before = fs::read(root.join("config/config.toml")).unwrap();
    let output = fixture
        .command(&["nova", "--only", "defaults", "--dry-run"])
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(root.join("config/config.toml")).unwrap(), before);
    for name in ["home", "state", "workspaces", "bin"] {
        assert_eq!(fs::read_dir(root.join(name)).unwrap().count(), 0, "{name}");
    }
}

#[test]
fn malformed_configuration_is_an_error_and_preserves_original_bytes() {
    let fixture = Fixture::new();
    let path = fixture.root.path().join("config/config.toml");
    let original = b"[defaults\nbroken";
    fs::write(&path, original).unwrap();
    let output = fixture
        .command(&["nova", "--only", "defaults", "--dry-run"])
        .unwrap();
    assert!(
        !output.status.success(),
        "Malformed input must not become an empty successful preview"
    );
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn crud_and_status_share_the_canonical_collection_shape() {
    let fixture = Fixture::new();
    let added = fixture
        .command(&["add", "collection", "fixture", "~/collections"])
        .unwrap();
    assert!(added.status.success());
    let status = fixture.command(&["status", "collections"]).unwrap();
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).contains("fixture"));
}

#[test]
fn editing_json_configuration_keeps_its_source_and_unrelated_collection() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let path = root.join("config/config.json");
    fs::write(
        &path,
        r#"{"collections":{"original":{"path":"~/original"}}}"#,
    )
    .unwrap();
    let output = fixture
        .command(&["add", "collection", "fixture", "~/collections"])
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!root.join("config/config.toml").exists());
    let json = fs::read_to_string(path).unwrap();
    assert!(json.contains("original"));
    assert!(json.contains("fixture"));
}

#[test]
fn higher_priority_parse_failure_blocks_readers_and_crud_without_fallback() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let original = b"[broken";
    fs::write(root.join("config/config.toml"), original).unwrap();
    fs::write(root.join("config/config.json"), "{}").unwrap();
    for args in [
        vec!["status"],
        vec!["diff"],
        vec!["apply", "--dry-run"],
        vec!["add", "collection", "fixture", "~/collections"],
    ] {
        let result = fixture.command(&args).unwrap();
        assert!(!result.status.success(), "{args:?}");
        assert_eq!(fs::read(root.join("config/config.toml")).unwrap(), original);
        assert_eq!(fs::read(root.join("config/config.json")).unwrap(), b"{}");
    }
}

#[test]
fn missing_configuration_is_unconfigured_for_status_but_not_apply() {
    let fixture = Fixture::new();
    assert!(fixture.command(&["status"]).unwrap().status.success());
    assert!(
        !fixture
            .command(&["apply", "--dry-run"])
            .unwrap()
            .status
            .success()
    );
    assert!(
        !fixture
            .command(&["nova", "--only", "defaults", "--dry-run"])
            .unwrap()
            .status
            .success()
    );
    assert_eq!(
        fs::read_dir(fixture.root.path().join("config"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn unknown_fields_are_errors_and_legacy_reads_never_rewrite_or_autoconvert() {
    let fixture = Fixture::new();
    let path = fixture.root.path().join("config/config.json");
    fs::write(&path, r#"{"packges":{}}"#).unwrap();
    assert!(!fixture.command(&["status"]).unwrap().status.success());
    let legacy = br#"{"collections":[{"name":"legacy","path":"~/legacy"}]}"#;
    fs::write(&path, legacy).unwrap();
    let status = fixture.command(&["status", "collections"]).unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(String::from_utf8_lossy(&status.stdout).contains("legacy"));
    assert_eq!(fs::read(&path).unwrap(), legacy);
    assert!(
        !fixture
            .command(&["add", "collection", "new", "~/new"])
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read(path).unwrap(), legacy);
}

#[test]
fn duplicate_json_keys_block_editing_without_losing_original_bytes() {
    let fixture = Fixture::new();
    let path = fixture.root.path().join("config/config.json");
    let original = br#"{"collections":{"original":{"path":"~/original"}},"collections":{"later":{"path":"~/later"}}}"#;
    fs::write(&path, original).unwrap();
    assert!(
        !fixture
            .command(&["add", "collection", "added", "~/added"])
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn historical_unused_workspace_defaults_remain_readable_and_editable() {
    let fixture = Fixture::new();
    let path = fixture.root.path().join("config/config.toml");
    let original =
        "[collections.old]\npath = '~/old'\n[workspaces]\nroot = ''\nstructure = ''\nrepos = []\n";
    fs::write(&path, original).unwrap();
    assert!(
        fixture
            .command(&["status", "collections"])
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    let added = fixture
        .command(&["add", "collection", "added", "~/added"])
        .unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let updated = fs::read_to_string(path).unwrap();
    assert!(updated.contains("collections.old"));
    assert!(updated.contains("collections.added"));
    assert!(updated.contains("root = \"\""));
}

#[test]
fn native_toml_values_survive_loading_and_unrelated_edits() {
    let fixture = Fixture::new();
    let path = fixture.root.path().join("config/config.toml");
    fs::write(
        &path,
        "[defaults]\n'com.example.Float' = nan\n[configs.git.core]\nwhen = 1979-05-27T07:32:00Z\n",
    )
    .unwrap();
    let status = fixture.command(&["status"]).unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(
        fixture
            .command(&["add", "collection", "added", "~/added"])
            .unwrap()
            .status
            .success()
    );
    let updated: toml::Value = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert!(
        updated["defaults"]["com.example.Float"]
            .as_float()
            .unwrap()
            .is_nan()
    );
    assert!(updated["configs"]["git"]["core"]["when"].is_datetime());
}

#[test]
fn invalid_workspace_categories_branches_and_layouts_fail_before_creating_directories() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    for workspace in [
        "root = '~/workspaces'\nstructure = 'unsupported'\n",
        "root = '~/workspaces'\n[[workspaces.repos]]\nname='repo'\nurl='fixture-source'\ncategory='../outside'\n",
        "root = '~/workspaces'\n[[workspaces.repos]]\nname='repo'\nurl='fixture-source'\ncategory='/outside'\n",
        "root = '~/workspaces'\n[[workspaces.repos]]\nname='repo'\nurl='fixture-source'\nworktrees=['../outside']\n",
    ] {
        fs::write(
            root.join("config/config.toml"),
            format!("[workspaces]\n{workspace}"),
        )
        .unwrap();
        let applied = fixture.command(&["apply", "workspaces"]).unwrap();
        assert!(!applied.status.success(), "{workspace}");
        let error = String::from_utf8_lossy(&applied.stderr);
        assert!(
            error.contains("safe relative") || error.contains("Unsupported workspace structure"),
            "{error}"
        );
        assert_eq!(fs::read_dir(root.join("home")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(root.join("workspaces")).unwrap().count(), 0);
    }
}

#[cfg(unix)]
#[test]
fn existing_directory_symlinks_cannot_redirect_workspace_apply_outside_its_root() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let outside = root.join("outside");
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("workspaces/linked")).unwrap();
    fs::write(root.join("config/config.toml"), "[workspaces]\nroot='~/ignored'\n[[workspaces.repos]]\nname='repo'\nurl='fixture-source'\ncategory='linked'\n").unwrap();
    let result = fixture.command(&["apply", "workspaces"]).unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("outside the configured root"));
    assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
}

#[test]
fn relocation_does_not_replace_malformed_required_state_with_an_empty_state() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let state = root.join("state/state.toml");
    fs::write(&state, "[broken").unwrap();
    let result = fixture
        .command(&["relocate", "~/old", "~/", "--dry-run"])
        .unwrap();
    assert!(!result.status.success());
    assert_eq!(fs::read(state).unwrap(), b"[broken");
    assert_eq!(fs::read_dir(root.join("home")).unwrap().count(), 0);
}

#[test]
fn migration_never_turns_selected_source_errors_into_an_empty_replacement() {
    for (name, original) in [
        ("config.toml", "[broken"),
        (
            "config.toml",
            "[collections.keep]\npath='~/keep'\n[extension]\nvalue=true\n",
        ),
        (
            "config.json",
            r#"{"collections":{"keep":{"path":"~/keep"}},"collections":{}}"#,
        ),
    ] {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        let path = root.join("config").join(name);
        fs::write(&path, original).unwrap();
        let legacy = br#"{"root_directory":"~/refs","repositories":[]}"#;
        fs::write(root.join("config/refs.json"), legacy).unwrap();
        let result = fixture.command(&["migrate"]).unwrap();
        assert!(!result.status.success());
        assert_eq!(fs::read(path).unwrap(), original.as_bytes());
        assert_eq!(fs::read(root.join("config/refs.json")).unwrap(), legacy);
    }
}

#[test]
fn migration_preview_and_apply_preserve_json_source_and_unrelated_configuration() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let path = root.join("config/config.json");
    let original = br#"{"collections":{"keep":{"path":"~/keep"}}}"#;
    let legacy = br#"{"root_directory":"~/refs","repositories":[]}"#;
    fs::write(&path, original).unwrap();
    fs::write(root.join("config/refs.json"), legacy).unwrap();
    let preview = fixture.command(&["migrate", "--dry-run"]).unwrap();
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    assert!(String::from_utf8_lossy(&preview.stdout).contains("config.json"));
    assert_eq!(fs::read(&path).unwrap(), original);
    let result = fixture.command(&["migrate"]).unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let updated = fs::read_to_string(path).unwrap();
    assert!(updated.contains("keep"));
    assert!(updated.contains("refs"));
    assert!(!root.join("config/config.toml").exists());
    assert_eq!(fs::read(root.join("config/refs.json")).unwrap(), legacy);
}

#[test]
fn relative_workspace_roots_execute_at_the_same_absolute_destination_as_preflight() {
    for override_value in [None, Some("relative-override")] {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        fs::write(root.join("config/config.toml"), "[workspaces]\nroot='relative-config'\n[[workspaces.repos]]\nname='repo'\nurl='fixture-source'\ncategory='work'\n").unwrap();
        fixture.executable("git", include_str!("fixtures/setup-git.sh"));
        // A failing fixture Git preserves the checked absolute parent; no
        // clone, network, or default-home write occurs.
        let result = fixture
            .command_with_env(
                &["apply", "workspaces", "--yes"],
                &[
                    ("BOSSA_WORKSPACES_DIR", override_value),
                    ("BOSSA_TEST_GIT_FAILURE", Some("clone")),
                ],
            )
            .unwrap();
        assert!(!result.status.success());
        let selected = override_value.unwrap_or("relative-config");
        assert!(root.join(selected).join("work").is_dir());
        assert!(!root.join("home/dev").exists());
        assert!(!root.join(selected).join(selected).exists());
    }
}

#[cfg(unix)]
#[test]
fn storage_mount_expansion_and_placeholders_match_canonical_intent() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let mount = root.join("home/disk");
    fs::create_dir(&mount).unwrap();
    fs::write(mount.join("content"), "fixture").unwrap();
    for selected in ["~/disk", "$EXTERNAL"] {
        fs::write(root.join("config/config.toml"), format!("[storage.disk]\nmount='{selected}'\ntype='internal'\n[[storage.disk.symlinks]]\nfrom='~/link'\nto='{{mount}}/content'\n")).unwrap();
        let result = fixture
            .command_with_env(
                &["apply", "storage", "--yes"],
                &[("EXTERNAL", Some(mount.to_str().unwrap()))],
            )
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            fs::read_link(root.join("home/link")).unwrap(),
            mount.join("content")
        );
        fs::remove_file(root.join("home/link")).unwrap();
    }
}

#[cfg(unix)]
impl Fixture {
    fn executable(&self, name: &str, contents: &str) {
        test_script::write_script(&self.root.path().join("bin").join(name), contents);
    }
}

// These recording scripts never run a real installer or Git operation. Their
// exact contents are checked with ShellCheck and shfmt during native validation.
#[cfg(unix)]
const RECORD_CURL: &str =
    "#!/bin/sh\nset -eu\nprintf 'installer\\n' >>\"$BOSSA_TEST_TRACE\"\nprintf '%s\\n' ':'\n";
#[cfg(unix)]
const RECORD_GIT: &str =
    "#!/bin/sh\nset -eu\nprintf 'git %s\\n' \"$*\" >>\"$BOSSA_TEST_TRACE\"\nexit 1\n";

#[test]
#[cfg(unix)]
fn nova_homebrew_preview_never_runs_an_installer_even_with_yes() {
    for yes in [true, false] {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        fs::write(root.join("config/config.toml"), "").unwrap();
        fixture.executable("curl", RECORD_CURL);
        let trace = root.join("trace");
        let mut args = vec!["nova", "--only", "homebrew", "--dry-run"];
        if yes {
            args.push("--yes");
        }
        let output = fixture
            .command_with_env(
                &args,
                &[("BOSSA_TEST_TRACE", Some(trace.to_str().unwrap()))],
            )
            .unwrap();
        assert!(!trace.exists(), "preview invoked an installer");
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("blocked"));
        assert_eq!(fs::read_dir(root.join("home")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(root.join("state")).unwrap().count(), 0);
    }
}

#[test]
#[cfg(unix)]
fn nova_dotfiles_preview_never_clones_and_reports_its_blocker() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let contents = format!(
        "[dotfiles]\nrepo = 'fixture-source'\npath = '{}'\n",
        root.join("home/dotfiles").display()
    );
    fs::write(root.join("config/config.toml"), &contents).unwrap();
    fixture.executable("git", RECORD_GIT);
    let trace = root.join("trace");
    let output = fixture
        .command_with_env(
            &["nova", "--only", "dotfiles", "--dry-run", "--yes"],
            &[("BOSSA_TEST_TRACE", Some(trace.to_str().unwrap()))],
        )
        .unwrap();
    assert!(!trace.exists(), "preview invoked Git mutation");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("blocked"));
    assert_eq!(fs::read_dir(root.join("home")).unwrap().count(), 0);
    assert_eq!(fs::read_dir(root.join("state")).unwrap().count(), 0);
    assert_eq!(
        fs::read_to_string(root.join("config/config.toml")).unwrap(),
        contents
    );
}

#[test]
fn nova_cellar_preview_reports_blocked_without_creating_staging_directories() {
    for yes in [false, true] {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        fs::write(
            root.join("config/config.toml"),
            format!("[cellar]\npath = '{}'\n", root.join("warehouse").display()),
        )
        .unwrap();
        let mut args = vec!["nova", "--only", "cellar", "--dry-run"];
        if yes {
            args.push("--yes");
        }
        let output = fixture.command(&args).unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Nova blocked"));
        assert!(!root.join("warehouse").exists());
        assert_eq!(fs::read_dir(root.join("state")).unwrap().count(), 0);
    }
}

#[test]
fn nova_rejects_unsupported_values_and_unknown_stage_selections() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    fs::write(
        root.join("config/config.toml"),
        "[defaults]\n'com.example.Array' = [1, 2]\n",
    )
    .unwrap();
    for args in [
        vec!["nova", "--only", "defaults", "--dry-run", "--yes"],
        vec!["nova", "--only", "typo", "--dry-run"],
        vec!["nova", "--skip", "typo", "--dry-run"],
        vec![
            "nova",
            "--only",
            "defaults",
            "--skip",
            "homebrew",
            "--dry-run",
        ],
    ] {
        let output = fixture.command(&args).unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("already configured"));
        assert_eq!(fs::read_dir(root.join("state")).unwrap().count(), 0);
    }
    // Unsupported values in a different scope do not block an empty symlink preview.
    assert!(
        fixture
            .command(&["nova", "--only", "symlinks", "--dry-run"])
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn nova_observation_failure_is_unsuccessful_without_any_mutation() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let contents = "[defaults]\n'com.example.Value' = true\n";
    fs::write(root.join("config/config.toml"), contents).unwrap();
    let output = fixture
        .command(&["nova", "--only", "defaults", "--dry-run", "--yes"])
        .unwrap();
    assert!(
        !output.status.success(),
        "failed defaults observation disappeared"
    );
    assert_eq!(
        fs::read_to_string(root.join("config/config.toml")).unwrap(),
        contents
    );
    for name in ["state", "home", "workspaces"] {
        assert_eq!(fs::read_dir(root.join(name)).unwrap().count(), 0);
    }
}

#[test]
#[cfg(unix)]
fn quiet_nova_needs_consent_and_verified_fixture_apply_is_idempotent() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let source = root.join("dot-source/shell");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join(".fixture-rc"), "preserved content").unwrap();
    fs::write(
        root.join("config/config.toml"),
        format!(
            "[symlinks]\nsource = '{}'\ntarget = '{}'\npackages = ['shell']\n",
            root.join("dot-source").display(),
            root.join("home").display()
        ),
    )
    .unwrap();
    let target = root.join("home/.fixture-rc");
    let declined = fixture
        .command(&["--quiet", "nova", "--only", "symlinks"])
        .unwrap();
    assert!(!declined.status.success());
    assert!(!target.exists());
    assert_eq!(declined.stdout, b"");
    let preview = fixture
        .command(&[
            "--quiet",
            "nova",
            "--only",
            "symlinks",
            "--dry-run",
            "--yes",
        ])
        .unwrap();
    assert!(preview.status.success());
    assert!(!target.exists());
    assert_eq!(preview.stdout, b"");
    for _ in 0..2 {
        let applied = fixture
            .command(&["--quiet", "nova", "--only", "symlinks", "--yes"])
            .unwrap();
        assert!(
            applied.status.success(),
            "{}",
            String::from_utf8_lossy(&applied.stderr)
        );
        assert_eq!(applied.stdout, b"");
        assert_eq!(fs::read_link(&target).unwrap(), source.join(".fixture-rc"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "preserved content");
        assert_eq!(fs::read_dir(root.join("state")).unwrap().count(), 0);
    }
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn termination_signals_cancel_native_followup_jobs_and_preserve_prior_effects() {
    for (signal, status) in [("-INT", 130), ("-TERM", 143)] {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        fixture.executable("defaults", include_str!("fixtures/defaults-state.sh"));
        fixture.executable("killall", include_str!("fixtures/process-tree.sh"));
        let contents =
            "[defaults]\n'com.example.Enabled' = true\n[defaults.restart]\nservices = ['pids']\n";
        fs::write(root.join("config/config.toml"), contents).unwrap();
        let state = root.join("observed-default");
        let pids = root.join("pids");
        let output = fixture
            .command_after_spawn(
                &["nova", "--only", "defaults", "--yes"],
                &[("BOSSA_TEST_DEFAULT_STATE", Some(state.to_str().unwrap()))],
                |pid| {
                    // Startup includes repeated native observations. Give the
                    // fixture scheduler headroom; cancellation is checked below.
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !fs::read_to_string(&pids)
                        .is_ok_and(|contents| contents.lines().count() == 2)
                    {
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "fixture follow-up did not start",
                            ));
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    // This ID comes directly from our unreaped child handle.
                    let result = Command::new("/bin/kill")
                        .args([signal, &pid.to_string()])
                        .status()?;
                    assert!(result.success());
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(output.status.code(), Some(status));
        assert!(state.is_file(), "the earlier verified effect was lost");
        assert_eq!(
            fs::read_to_string(root.join("config/config.toml")).unwrap(),
            contents
        );
        assert_eq!(fs::read_dir(root.join("state")).unwrap().count(), 0);
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains("Selected postconditions verified")
        );
        for pid in fs::read_to_string(&pids).unwrap().lines() {
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                let observed = Command::new("/bin/ps")
                    .env_clear()
                    .args(["-o", "stat=", "-p", pid])
                    .output()
                    .unwrap();
                let state = String::from_utf8(observed.stdout).unwrap();
                if (observed.status.code() == Some(1)
                    && state.is_empty()
                    && observed.stderr.is_empty())
                    || (observed.status.success() && state.trim_start().starts_with('Z'))
                {
                    break;
                }
                assert!(observed.status.success(), "process observation failed");
                assert!(
                    Instant::now() < deadline,
                    "fixture child remained live: {pid}: {state}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn failed_native_observations_never_become_successful_previews() {
    let mut hidden = Vec::new();
    for (name, stage, program, contents) in [
        (
            "defaults",
            "defaults",
            "defaults",
            "[defaults]\n'com.example.Value' = true\n",
        ),
        (
            "brew",
            "packages",
            "brew",
            "[packages.brew]\nformulas = ['git']\n",
        ),
        (
            "pnpm",
            "ecosystem",
            "pnpm",
            "[packages.pnpm]\nglobals = ['typescript']\n",
        ),
        (
            "gh",
            "ecosystem",
            "gh",
            "[packages.gh]\nextensions = ['owner/gh-tool']\n",
        ),
        (
            "code",
            "ecosystem",
            "code",
            "[packages.vscode]\nextensions = ['publisher.extension']\n",
        ),
        (
            "handler",
            "handlers",
            "duti",
            "[handlers]\n'com.example.App' = ['public.text']\n",
        ),
        ("dock", "dock", "defaults", ""),
    ] {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        let contents = if name == "dock" {
            let app = root.join("Apps/Fixture.app");
            fs::create_dir_all(&app).unwrap();
            format!("[dock]\napps = ['{}']\n", app.display())
        } else {
            contents.into()
        };
        fs::write(root.join("config/config.toml"), &contents).unwrap();
        fixture.executable(program, include_str!("fixtures/failed-command.sh"));
        if name == "dock" {
            fixture.executable("killall", include_str!("fixtures/failed-command.sh"));
        }
        let trace = root.join("native-trace");
        let output = fixture
            .command_with_env(
                &["nova", "--only", stage, "--dry-run", "--yes"],
                &[("BOSSA_TEST_TRACE", Some(trace.to_str().unwrap()))],
            )
            .unwrap();
        if output.status.success() {
            hidden.push(name);
        }
        assert!(trace.is_file(), "{name}: observation was not exercised");
        assert_eq!(
            fs::read_to_string(root.join("config/config.toml")).unwrap(),
            contents
        );
        for directory in ["home", "state", "workspaces"] {
            assert_eq!(fs::read_dir(root.join(directory)).unwrap().count(), 0);
        }
    }
    assert_eq!(
        hidden,
        Vec::<&str>::new(),
        "failed observations disappeared"
    );
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn native_inventory_decode_errors_and_unverified_effects_fail_closed() {
    for (stage, program, contents, absent, malformed) in [
        (
            "defaults",
            "defaults",
            "[defaults]\n'com.example.Enabled' = true\n",
            "<plist><dict/></plist>",
            "<plist><array/></plist>",
        ),
        (
            "ecosystem",
            "pnpm",
            "[packages.pnpm]\nglobals = ['typescript']\n",
            "[]",
            "{}",
        ),
        (
            "ecosystem",
            "gh",
            "[packages.gh]\nextensions = ['owner/gh-tool']\n",
            "",
            "unsupported inventory format",
        ),
        (
            "ecosystem",
            "code",
            "[packages.vscode]\nextensions = ['publisher.extension']\n",
            "",
            "not an extension",
        ),
        (
            "handlers",
            "duti",
            "[handlers]\n'com.example.App' = ['public.text']\n",
            "com.example.Other\n",
            "",
        ),
    ] {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        fs::write(root.join("config/config.toml"), contents).unwrap();
        fixture.executable(program, include_str!("fixtures/native-snapshot.sh"));
        let trace = root.join("trace");
        let response = root.join("response");
        let overrides = [
            ("BOSSA_TEST_TRACE", Some(trace.to_str().unwrap())),
            ("BOSSA_TEST_RESPONSE", Some(response.to_str().unwrap())),
        ];
        fs::write(&response, malformed).unwrap();
        assert!(
            !fixture
                .command_with_env(&["nova", "--only", stage, "--dry-run", "--yes"], &overrides)
                .unwrap()
                .status
                .success(),
            "{program}: invalid observation accepted"
        );
        fs::write(&trace, "").unwrap();
        fs::write(&response, absent).unwrap();
        assert!(
            fixture
                .command_with_env(&["nova", "--only", stage, "--dry-run", "--yes"], &overrides)
                .unwrap()
                .status
                .success(),
            "{program}: supported absence rejected"
        );
        let preview = fs::read_to_string(&trace).unwrap();
        let effect = match program {
            "defaults" => "write ",
            "brew" => "install ",
            "pnpm" => "add ",
            "gh" => "extension install ",
            "code" => "--install-extension ",
            "duti" => "-s ",
            _ => unreachable!(),
        };
        assert!(
            !preview.lines().any(|line| line.starts_with(effect)),
            "{preview}"
        );
        let output = fixture
            .command_with_env(&["nova", "--only", stage, "--yes"], &overrides)
            .unwrap();
        assert!(
            !output.status.success(),
            "{program}: successful command falsely proved its effect"
        );
        let trace = fs::read_to_string(&trace).unwrap();
        assert!(
            trace.lines().any(|line| line.starts_with(effect)),
            "{program}: effect was not exercised: {trace}"
        );
        assert_eq!(
            fs::read_to_string(root.join("config/config.toml")).unwrap(),
            contents
        );
        for directory in ["home", "state", "workspaces"] {
            assert_eq!(fs::read_dir(root.join(directory)).unwrap().count(), 0);
        }
    }
}

#[test]
#[cfg(unix)]
fn symlink_preflight_rejects_missing_packages_and_preserves_conflicts() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let source = root.join("source");
    let config = format!(
        "[symlinks]\nsource = '{}'\ntarget = '{}'\npackages = ['shell']\n",
        source.display(),
        root.join("home").display()
    );
    fs::write(root.join("config/config.toml"), config).unwrap();
    assert!(
        !fixture
            .command(&["nova", "--only", "symlinks", "--dry-run"])
            .unwrap()
            .status
            .success()
    );
    fs::create_dir_all(source.join("shell")).unwrap();
    fs::write(source.join("shell/a-new"), "new").unwrap();
    fs::write(source.join("shell/z-existing"), "desired").unwrap();
    let target = root.join("home/z-existing");
    symlink(root.join("retained-missing-source"), &target).unwrap();
    assert!(
        !fixture
            .command(&["nova", "--only", "symlinks", "--yes"])
            .unwrap()
            .status
            .success()
    );
    assert_eq!(
        fs::read_link(target).unwrap(),
        root.join("retained-missing-source")
    );
    assert!(!root.join("home/a-new").exists());
    fs::remove_file(root.join("home/z-existing")).unwrap();
    fs::remove_file(source.join("shell/z-existing")).unwrap();
    fs::create_dir(source.join("shell/z-parent")).unwrap();
    fs::write(source.join("shell/z-parent/file"), "nested").unwrap();
    symlink(root.join("missing-directory"), root.join("home/z-parent")).unwrap();
    assert!(
        !fixture
            .command(&["nova", "--only", "symlinks", "--yes"])
            .unwrap()
            .status
            .success()
    );
    assert!(!root.join("home/a-new").exists());
    assert_eq!(
        fs::read_link(root.join("home/z-parent")).unwrap(),
        root.join("missing-directory")
    );
}

#[test]
#[cfg(unix)]
fn discovered_symlink_names_remain_literal_native_paths() {
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStringExt;
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let source = root.join("source");
    fs::create_dir_all(source.join("shell")).unwrap();
    let names = vec![std::ffi::OsString::from("literal-$HOME")];
    #[cfg(target_os = "linux")]
    let names = {
        let mut names = names;
        names.push(std::ffi::OsString::from_vec(vec![b'n', 0xff]));
        names
    };
    for name in &names {
        fs::write(source.join("shell").join(name), "fixture").unwrap();
    }
    fs::write(
        root.join("config/config.toml"),
        format!(
            "[symlinks]\nsource = '{}'\ntarget = '{}'\npackages = ['shell']\n",
            source.display(),
            root.join("home").display()
        ),
    )
    .unwrap();
    for _ in 0..2 {
        let output = fixture
            .command(&["nova", "--only", "symlinks", "--yes"])
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        for name in &names {
            assert_eq!(
                fs::read_link(root.join("home").join(name)).unwrap(),
                source.join("shell").join(name)
            );
        }
    }
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn dock_layout_is_one_verified_action_and_reapplication_is_read_only() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let apps = root.join("Apps");
    let snapshots = root.join("snapshots");
    fs::create_dir(&snapshots).unwrap();
    for name in ["A", "B", "C"] {
        fs::create_dir_all(apps.join(format!("{name}.app"))).unwrap();
    }
    let mut config = String::from("[dock]\napps = [");
    for name in ["A", "B", "C"] {
        config.push_str(&format!(
            "'{}',",
            apps.join(format!("{name}.app")).display()
        ));
    }
    config.push_str("]\n");
    fs::write(root.join("config/config.toml"), config).unwrap();
    for (stage, names) in [
        (0, ["C", "B", "A"]),
        (1, ["A", "C", "B"]),
        (2, ["A", "B", "C"]),
    ] {
        let mut xml = String::from(
            "<plist><dict><key>persistent-others</key><array/><key>persistent-apps</key><array>",
        );
        for name in names {
            xml.push_str(&format!("<dict><key>tile-data</key><dict><key>file-label</key><string>{name}</string><key>file-data</key><dict><key>_CFURLString</key><string>{}</string><key>_CFURLStringType</key><integer>0</integer></dict></dict></dict>", apps.join(format!("{name}.app")).display()));
        }
        xml.push_str("</array></dict></plist>");
        fs::write(snapshots.join(stage.to_string()), xml).unwrap();
    }
    for program in ["defaults", "dockutil", "killall"] {
        fixture.executable(program, include_str!("fixtures/dock-state.sh"));
    }
    let trace = root.join("trace");
    let state = root.join("dock-state");
    let overrides = [
        ("BOSSA_TEST_TRACE", Some(trace.to_str().unwrap())),
        ("BOSSA_TEST_DOCK_STATE", Some(state.to_str().unwrap())),
        (
            "BOSSA_TEST_DOCK_SNAPSHOTS",
            Some(snapshots.to_str().unwrap()),
        ),
    ];
    let output = fixture
        .command_with_env(&["nova", "--only", "dock", "--yes"], &overrides)
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first = fs::read_to_string(&trace).unwrap();
    assert_eq!(
        first
            .lines()
            .filter(|line| line.starts_with("--move"))
            .count(),
        2
    );
    assert_eq!(first.lines().filter(|line| *line == "Dock").count(), 1);
    fs::write(&trace, "").unwrap();
    assert!(
        fixture
            .command_with_env(&["nova", "--only", "dock", "--yes"], &overrides)
            .unwrap()
            .status
            .success()
    );
    let repeat = fs::read_to_string(trace).unwrap();
    assert!(
        repeat.lines().all(|line| line == "export com.apple.dock -"),
        "{repeat}"
    );
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn dock_folder_updates_use_the_exact_preflight_label_and_declared_section() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let folder = root.join("Foo.app");
    fs::create_dir(&folder).unwrap();
    fs::write(
        root.join("config/config.toml"),
        format!("[[dock.folders]]\npath = '{}'\n", folder.display()),
    )
    .unwrap();
    for program in ["defaults", "dockutil", "killall"] {
        fixture.executable(program, include_str!("fixtures/native-snapshot.sh"));
    }
    let trace = root.join("trace");
    let response = root.join("response");
    let overrides = [
        ("BOSSA_TEST_TRACE", Some(trace.to_str().unwrap())),
        ("BOSSA_TEST_RESPONSE", Some(response.to_str().unwrap())),
    ];
    for (others, label) in [
        (String::new(), "Foo.app"),
        (
            format!(
                "<dict><key>tile-data</key><dict><key>file-label</key><string>Custom Label</string><key>file-data</key><dict><key>_CFURLString</key><string>{}</string><key>_CFURLStringType</key><integer>0</integer></dict><key>showas</key><integer>3</integer><key>displayas</key><integer>0</integer><key>arrangement</key><integer>2</integer></dict></dict>",
                folder.display()
            ),
            "Custom Label",
        ),
    ] {
        fs::write(&response, format!("<plist><dict><key>persistent-apps</key><array><dict><key>tile-data</key><dict><key>file-label</key><string>Foo</string></dict></dict></array><key>persistent-others</key><array>{others}</array></dict></plist>")).unwrap();
        fs::write(&trace, "").unwrap();
        assert!(
            !fixture
                .command_with_env(&["nova", "--only", "dock", "--yes"], &overrides)
                .unwrap()
                .status
                .success()
        ); // fake effect leaves the snapshot unchanged.
        let trace = fs::read_to_string(&trace).unwrap();
        let effect = trace
            .lines()
            .find(|line| line.starts_with("--add "))
            .unwrap();
        assert!(
            effect.contains("--section others --type directory"),
            "{effect}"
        );
        assert!(
            effect.contains(&format!("--label {label} --view")),
            "{effect}"
        );
        if label == "Custom Label" {
            assert!(effect.ends_with("--replacing Custom Label"), "{effect}");
        }
    }
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unsupported_native_elevation_is_blocked_before_any_effect() {
    for contents in [
        "[packages.brew]\nfonts = ['fixture-font']\n[sudo]\ncasks = ['fixture-font']\n",
        "[defaults]\n'com.example.Enabled' = true\n[sudo]\ndefaults = ['com.example.Enabled']\n",
    ] {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        fs::write(root.join("config/config.toml"), contents).unwrap();
        for program in ["brew", "defaults", "sudo"] {
            fixture.executable(program, include_str!("fixtures/failed-command.sh"));
        }
        // A version-only prerequisite has no install or privilege effects.
        fixture.executable("brew", include_str!("fixtures/native-snapshot.sh"));
        let trace = root.join("trace");
        let output = fixture
            .command_with_env(
                &["nova", "--only", "packages,defaults", "--yes"],
                &[("BOSSA_TEST_TRACE", Some(trace.to_str().unwrap()))],
            )
            .unwrap();
        assert!(!output.status.success());
        let trace = fs::read_to_string(trace).unwrap_or_default();
        assert!(trace.lines().all(|line| line == "--version"), "{trace}");
        assert_eq!(fs::read_dir(root.join("home")).unwrap().count(), 0);
    }
}

#[test]
#[cfg(unix)]
fn legacy_apply_and_relocation_never_infer_consent_from_quiet_or_closed_input() {
    let mut unsafe_cases = Vec::new();
    for quiet in [false, true] {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        let collection = root.join("collection");
        let trace = root.join("trace");
        fs::write(root.join("config/config.toml"), format!("[collections.fixture]\npath='{}'\n[[collections.fixture.repos]]\nname='repo'\nurl='fixture-source'\n", collection.display())).unwrap();
        fixture.real_git();
        let mut args = vec!["apply", "collections"];
        if quiet {
            args.insert(0, "--quiet");
        }
        let result = fixture
            .command_with_env(
                &args,
                &[("BOSSA_TEST_TRACE", Some(trace.to_str().unwrap()))],
            )
            .unwrap();
        if result.status.success() || collection.exists() || trace.exists() {
            unsafe_cases.push(format!("apply quiet={quiet}"));
        }

        let fixture = Fixture::new();
        let root = fixture.root.path();
        fs::create_dir(root.join("home/new")).unwrap();
        let shell = root.join("home/.zshrc");
        let original = "export PATH=\"$HOME/old/bin:$PATH\"\n";
        // An absolute fixture reference makes scanner behavior independent of
        // shell expansion and checks only the confirmation boundary.
        let original = original.replace("$HOME/old", root.join("home/old").to_str().unwrap());
        fs::write(&shell, &original).unwrap();
        let mut args = vec!["relocate", "~/old", "~/new"];
        if quiet {
            args.insert(0, "--quiet");
        }
        let result = fixture.command(&args).unwrap();
        if result.status.success()
            || fs::read_to_string(&shell).unwrap() != original
            || root.join("home/.zshrc.bak").exists()
        {
            unsafe_cases.push(format!("relocate quiet={quiet}"));
        }
    }
    assert!(
        unsafe_cases.is_empty(),
        "Missing consent accepted or cancellation reported success: {unsafe_cases:?}"
    );
}

#[test]
#[cfg(unix)]
fn legacy_previews_stay_read_only_with_yes_and_relocation_needs_explicit_authorization() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let collection = root.join("collection");
    let trace = root.join("trace");
    fs::write(root.join("config/config.toml"), format!("[collections.fixture]\npath='{}'\n[[collections.fixture.repos]]\nname='repo'\nurl='fixture-source'\n", collection.display())).unwrap();
    fixture.real_git();
    let preview = fixture
        .command_with_env(
            &["apply", "collections", "--dry-run", "--yes"],
            &[("BOSSA_TEST_TRACE", Some(trace.to_str().unwrap()))],
        )
        .unwrap();
    assert!(preview.status.success());
    assert!(!collection.exists());
    assert!(!trace.exists());
    assert!(!String::from_utf8_lossy(&preview.stdout).contains("Apply complete!"));
    assert!(!String::from_utf8_lossy(&preview.stdout).contains("Everything is up to date"));

    fs::create_dir(root.join("home/new")).unwrap();
    let shell = root.join("home/.zshrc");
    let old = root.join("home/old");
    let new = root.join("home/new");
    let original = format!("export PATH=\"{}/bin:$PATH\"\n", old.display());
    fs::write(&shell, &original).unwrap();
    for flag in ["--dry-run", "--scan-only"] {
        assert!(
            fixture
                .command(&["relocate", "~/old", "~/new", flag, "--yes"])
                .unwrap()
                .status
                .success()
        );
        assert_eq!(fs::read_to_string(&shell).unwrap(), original);
        assert!(!root.join("home/.zshrc.bak").exists());
    }
    let blocked = fixture
        .command(&["--quiet", "relocate", "~/old", "~/new", "--force"])
        .unwrap();
    assert!(!blocked.status.success());
    assert_eq!(fs::read_to_string(&shell).unwrap(), original);
    let applied = fixture
        .command(&["--quiet", "relocate", "~/old", "~/new", "--yes"])
        .unwrap();
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(
        fs::read_to_string(&shell).unwrap(),
        format!("export PATH=\"{}/bin:$PATH\"\n", new.display())
    );
    assert_eq!(
        fs::read_to_string(root.join("home/.zshrc.bak")).unwrap(),
        original
    );
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn homebrew_reads_receipts_without_metadata_commands_or_unverified_success() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let brew = root.join("brew");
    fs::create_dir_all(brew.join("Cellar")).unwrap();
    fs::create_dir_all(brew.join("Caskroom")).unwrap();
    fs::create_dir_all(brew.join("repo/Library/Taps/homebrew/homebrew-core/Formula")).unwrap();
    fs::write(
        brew.join("repo/Library/Taps/homebrew/homebrew-core/Formula/git.rb"),
        "fixture metadata only",
    )
    .unwrap();
    fs::write(
        root.join("config/config.toml"),
        "[packages.brew]\nformulas = ['git']\n",
    )
    .unwrap();
    fixture.executable("brew", include_str!("fixtures/brew-state.sh"));
    let trace = root.join("trace");
    let overrides = [
        ("BOSSA_TEST_TRACE", Some(trace.to_str().unwrap())),
        ("BOSSA_TEST_BREW_ROOT", Some(brew.to_str().unwrap())),
    ];
    assert!(
        fixture
            .command_with_env(&["nova", "--only", "packages", "--dry-run"], &overrides)
            .unwrap()
            .status
            .success()
    );
    assert!(
        fs::read_to_string(&trace)
            .unwrap()
            .lines()
            .all(|line| line.starts_with("--"))
    );
    assert!(
        !fixture
            .command_with_env(&["nova", "--only", "packages", "--yes"], &overrides)
            .unwrap()
            .status
            .success()
    );
    assert!(
        fs::read_to_string(&trace)
            .unwrap()
            .contains("install --formula git")
    );
    fs::create_dir_all(brew.join("Cellar/git/1")).unwrap();
    let receipt = brew.join("Cellar/git/1/INSTALL_RECEIPT.json");
    fs::write(&receipt, r#"{"source":{"tap":"homebrew/core"}}"#).unwrap();
    fs::write(&trace, "").unwrap();
    assert!(
        fixture
            .command_with_env(&["nova", "--only", "packages", "--yes"], &overrides)
            .unwrap()
            .status
            .success()
    );
    assert!(
        fs::read_to_string(&trace)
            .unwrap()
            .lines()
            .all(|line| line.starts_with("--"))
    );
    for invalid in [
        "{}",
        r#"{"source":{"tap":"homebrew/core","tap":"other/tap"}}"#,
    ] {
        fs::write(&receipt, invalid).unwrap();
        fs::write(&trace, "").unwrap();
        assert!(
            !fixture
                .command_with_env(&["nova", "--only", "packages", "--yes"], &overrides)
                .unwrap()
                .status
                .success()
        );
        assert!(!fs::read_to_string(&trace).unwrap().contains("install"));
    }
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn global_package_observation_and_effect_keep_the_same_manager_selection() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    fs::write(
        root.join("config/config.toml"),
        "[packages.pnpm]\nglobals = ['typescript']\n",
    )
    .unwrap();
    fs::write(
        root.join("home/package.json"),
        r#"{"packageManager":"pnpm@fixture"}"#,
    )
    .unwrap();
    fixture.executable("pnpm", include_str!("fixtures/native-snapshot.sh"));
    let trace = root.join("trace");
    let response = root.join("response");
    let environment = root.join("environment");
    fs::write(&response, "[]").unwrap();
    let overrides = [
        ("BOSSA_TEST_TRACE", Some(trace.to_str().unwrap())),
        ("BOSSA_TEST_RESPONSE", Some(response.to_str().unwrap())),
        ("BOSSA_TEST_ENV_TRACE", Some(environment.to_str().unwrap())),
        ("COREPACK_ENABLE_PROJECT_SPEC", Some("1")),
        ("COREPACK_ENABLE_AUTO_PIN", Some("1")),
        ("COREPACK_ENABLE_NETWORK", Some("1")),
    ];
    assert!(
        !fixture
            .command_with_env(&["nova", "--only", "ecosystem", "--yes"], &overrides)
            .unwrap()
            .status
            .success()
    );
    let env = fs::read_to_string(environment).unwrap();
    assert!(
        env.lines()
            .any(|line| line.starts_with("add -g typescript|C|0|0|1|")),
        "{env}"
    );
    assert!(
        env.lines()
            .any(|line| line.starts_with("list --global --depth=0 --json|C|0|0|0|")),
        "{env}"
    );
    for line in env.lines() {
        assert_eq!(
            std::path::Path::new(line.rsplit('|').next().unwrap())
                .canonicalize()
                .unwrap(),
            root.join("home").canonicalize().unwrap()
        );
    }
    assert_eq!(
        fs::read_to_string(root.join("home/package.json")).unwrap(),
        r#"{"packageManager":"pnpm@fixture"}"#
    );
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn missing_dock_and_restart_capabilities_block_before_other_selected_effects() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let app = root.join("Apps/Fixture.app");
    fs::create_dir_all(&app).unwrap();
    fs::write(
        root.join("config/config.toml"),
        format!(
            "[defaults]\n'com.example.Enabled' = true\n[dock]\napps = ['{}']\n",
            app.display()
        ),
    )
    .unwrap();
    fixture.executable("defaults", include_str!("fixtures/native-snapshot.sh"));
    let trace = root.join("trace");
    let response = root.join("response");
    let overrides = [
        ("BOSSA_TEST_TRACE", Some(trace.to_str().unwrap())),
        ("BOSSA_TEST_RESPONSE", Some(response.to_str().unwrap())),
    ];
    fs::write(&response, "<plist><dict><key>Enabled</key><false/><key>persistent-apps</key><array/><key>persistent-others</key><array/></dict></plist>").unwrap();
    fixture.executable("killall", include_str!("fixtures/native-snapshot.sh"));
    for capability in ["dockutil", "killall"] {
        let output = fixture
            .command_with_env(&["nova", "--only", "defaults,dock", "--yes"], &overrides)
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(capability));
        assert!(
            fs::read_to_string(&trace)
                .unwrap()
                .lines()
                .all(|line| line.starts_with("export "))
        );
        if capability == "dockutil" {
            fixture.executable("dockutil", include_str!("fixtures/native-snapshot.sh"));
            fs::remove_file(root.join("bin/killall")).unwrap();
        }
    }
    fs::remove_file(root.join("bin/dockutil")).unwrap();
    fs::write(&response, format!("<plist><dict><key>Enabled</key><true/><key>persistent-apps</key><array><dict><key>tile-data</key><dict><key>file-label</key><string>Fixture</string><key>file-data</key><dict><key>_CFURLString</key><string>{}</string><key>_CFURLStringType</key><integer>0</integer></dict></dict></dict></array><key>persistent-others</key><array/></dict></plist>", app.display())).unwrap();
    // Configured follow-ups require their executable even when currently
    // unchanged; this cannot race a second snapshot that needs an effect.
    assert!(
        !fixture
            .command_with_env(&["nova", "--only", "defaults,dock", "--yes"], &overrides)
            .unwrap()
            .status
            .success()
    );
    fixture.executable("killall", include_str!("fixtures/native-snapshot.sh"));
    assert!(
        fixture
            .command_with_env(&["nova", "--only", "defaults,dock", "--yes"], &overrides)
            .unwrap()
            .status
            .success()
    );
}

#[test]
#[cfg(unix)]
fn configured_sdk_and_cli_share_fixture_selection_and_outcomes() {
    use bossa::{
        AppEnvironment, ConfigFormat, IoMode, ProcessRunner, ResourceApplyOptions, SystemRunner,
        decode_bossa_config, setup,
    };
    use declarative::{
        AutoDecline, CommandOutput, ConfirmCallback, NoProgress, ResourceState, SudoProvider,
    };
    use std::{collections::BTreeMap, ffi::OsString, sync::Arc};

    struct NoSudo;
    impl SudoProvider for NoSudo {
        fn run(&self, _: &str, _: &[&str]) -> anyhow::Result<CommandOutput> {
            anyhow::bail!("unexpected sudo")
        }
    }
    struct UnavailableConsent;
    impl ConfirmCallback for UnavailableConsent {
        fn confirm(&mut self, _: &str) -> anyhow::Result<bool> {
            anyhow::bail!("fixture input unavailable")
        }
    }
    struct MissingGit;
    impl ProcessRunner for MissingGit {
        fn run(&self, _: &bossa::CommandRequest, _: IoMode) -> io::Result<Output> {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "fixture Git unavailable",
            ))
        }
    }
    let fixture = Fixture::new();
    let source = fixture.seed_repository();
    let root = fixture.root.path().canonicalize().unwrap();
    let home = root.join("home");
    let mount = home.join("mount");
    fs::create_dir(&mount).unwrap();
    fs::write(mount.join("content"), "fixture").unwrap();
    let text = format!(
        "[collections.refs]\npath='~/collection'\n[[collections.refs.repos]]\nname='repo'\nurl='{}'\ndefault_branch='main'\n[workspaces]\nroot='~/ignored-root'\n[[workspaces.repos]]\nname='workspace'\ncategory='work'\nurl='{}'\nworktrees=['dev']\n[storage.disk]\nmount='~/mount'\ntype='internal'\n[[storage.disk.symlinks]]\nfrom='~/link'\nto='{{mount}}/content'\n",
        source.display(),
        source.display()
    );
    fs::write(root.join("config/config.toml"), &text).unwrap();
    let config = decode_bossa_config(ConfigFormat::Toml, text.as_bytes())
        .unwrap()
        .desired;
    let vars = BTreeMap::<OsString, OsString>::from([
        ("HOME".into(), home.clone().into_os_string()),
        ("PATH".into(), root.join("bin").into_os_string()),
        (
            "BOSSA_WORKSPACES_DIR".into(),
            root.join("workspaces").into_os_string(),
        ),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        (
            "GIT_CONFIG_GLOBAL".into(),
            home.join("unused-gitconfig").into_os_string(),
        ),
    ]);
    let environment = AppEnvironment::new(Some(home.clone()), vars.clone());
    let runner = setup::git_runner(SystemRunner::new(vars));
    let plan = || {
        let selected = setup::select_configured(&config, None, &environment, &root).unwrap();
        assert_eq!(
            selected.groups,
            ["collections.refs", "storage.disk", "workspaces.workspace"]
        );
        setup::plan(
            selected.specs,
            Arc::new(runner.clone()),
            Arc::new(runner.clone()),
            root.clone(),
        )
        .unwrap()
    };
    let observations = setup::observe(&plan());
    let cli = fixture.assert_command(&["status"], true);
    let output = String::from_utf8_lossy(&cli.stdout);
    for row in &observations {
        assert!(row.state.is_ok());
        assert!(output.contains(&row.id), "{output}");
    }
    fixture.assert_command(&["diff"], true);
    let preview = setup::apply(
        plan(),
        ResourceApplyOptions {
            dry_run: true,
            ..Default::default()
        },
        &runner,
        &root,
        || Ok(NoSudo),
        &mut NoProgress,
        &mut AutoDecline,
    )
    .unwrap();
    assert!(preview.is_success());
    let declined = setup::apply(
        plan(),
        ResourceApplyOptions::default(),
        &runner,
        &root,
        || Ok(NoSudo),
        &mut NoProgress,
        &mut AutoDecline,
    )
    .unwrap();
    assert!(!declined.is_success());
    let unavailable = setup::apply(
        plan(),
        ResourceApplyOptions::default(),
        &runner,
        &root,
        || Ok(NoSudo),
        &mut NoProgress,
        &mut UnavailableConsent,
    )
    .unwrap();
    assert!(!unavailable.is_success());
    assert!(!home.join("collection").exists());
    assert!(!home.join("link").exists());
    let selected =
        setup::select_configured(&config, Some("collections"), &environment, &root).unwrap();
    let missing = setup::plan(
        selected.specs,
        Arc::new(MissingGit),
        Arc::new(MissingGit),
        root.clone(),
    )
    .unwrap();
    assert!(
        setup::observe(&missing)
            .iter()
            .any(|row| row.state.is_err())
    );
    let empty_bin = root.join("empty-bin");
    fs::create_dir(&empty_bin).unwrap();
    assert!(
        !fixture
            .command_with_env(
                &["status", "collections"],
                &[("PATH", Some(empty_bin.to_str().unwrap()))]
            )
            .unwrap()
            .status
            .success()
    );
    fixture.assert_command(&["apply", "--yes"], true);
    let observed = setup::observe(&plan());
    assert!(
        observed
            .iter()
            .all(|row| matches!(&row.state, Ok(ResourceState::Present { .. })))
    );
    let repeat = setup::apply(
        plan(),
        ResourceApplyOptions {
            yes: true,
            ..Default::default()
        },
        &runner,
        &root,
        || Ok(NoSudo),
        &mut NoProgress,
        &mut AutoDecline,
    )
    .unwrap();
    assert!(repeat.is_success());
    assert_eq!(repeat.total_changes(), 0);
    assert!(root.join("workspaces/work/workspace/dev").is_dir());
    assert!(!home.join("ignored-root").exists());
    assert!(
        fs::symlink_metadata(home.join("link"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

// A stand-in for npm or pnpm. Installed packages are files in
// `<root>/<manager>-packages`, and global programs live in `<root>/<manager>/bin`.
#[cfg(unix)]
const FAKE_PACKAGE_MANAGER: &str = r#"#!/bin/sh
set -eu
root=${HOME%/home}
me=${0##*/}
list="$root/$me-packages"
case "$1 ${2:-}" in
"--version ") echo 1 ;;
"config get") if [ "$me" = npm ]; then echo "$root/npm"; else echo undefined; fi ;;
"bin -g") echo "$root/pnpm/bin" ;;
"install -g")
	: >"$root/$me/bin/mytool"
	: >"$list"
	;;
"ls -g")
	if [ -e "$list" ]; then deps='"mytool-pkg":{}'; else deps=; fi
	if [ "$me" = npm ]; then
		echo "{\"dependencies\":{$deps}}"
	else
		echo "[{\"dependencies\":{$deps}}]"
	fi
	;;
"remove -g" | "uninstall -g")
	if [ -e "$root/refuse" ]; then
		echo "refused by $me"
		exit 1
	fi
	echo "$me $1 $3" >>"$root/removed"
	/bin/rm "$list" "$root/$me/bin/mytool"
	;;
*) exit 1 ;;
esac
"#;

#[cfg(unix)]
fn npm_tool_fixture(managers: &[&str], package: &str) -> Fixture {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    for manager in managers {
        fs::create_dir_all(root.join(manager).join("bin")).unwrap();
        fixture.executable(manager, FAKE_PACKAGE_MANAGER);
    }
    fs::write(
        root.join("config/config.toml"),
        format!("[tools.mytool]\nsource='npm'\nnpm_package='{package}'\n"),
    )
    .unwrap();
    fixture.executable("mytool", "#!/bin/sh\n");
    std::os::unix::fs::symlink("/usr/bin/which", root.join("bin/which")).unwrap();
    fixture
}

#[cfg(unix)]
fn write_legacy_record(fixture: &Fixture, install_path: &std::path::Path) {
    fs::write(
        fixture.root.path().join("config/tools.toml"),
        format!(
            "[tools.mytool]\nurl='npm:mytool-pkg'\nbinary='mytool'\ninstall_path='{}'\ninstalled_at='2026-01-01T00:00:00Z'\nsource='npm'\n",
            install_path.display()
        ),
    )
    .unwrap();
}

#[cfg(unix)]
fn recorded_tools(fixture: &Fixture) -> String {
    fs::read_to_string(fixture.root.path().join("config/tools.toml")).unwrap()
}

#[test]
#[cfg(unix)]
fn npm_tool_uninstall_never_touches_another_program_with_the_same_name() {
    for (manager, package, expected) in [
        ("pnpm", "mytool-pkg", "pnpm remove mytool-pkg\n"),
        ("npm", "mytool-pkg@1.0.0", "npm uninstall mytool-pkg\n"),
    ] {
        let fixture = npm_tool_fixture(&[manager], package);
        let root = fixture.root.path();
        fixture.assert_command(&["tools", "apply", "mytool"], true);
        fixture.assert_command(&["tools", "uninstall", "mytool", "--yes"], true);

        assert!(
            root.join("bin/mytool").exists(),
            "unrelated program removed"
        );
        assert!(!root.join(manager).join("bin/mytool").exists());
        assert_eq!(fs::read_to_string(root.join("removed")).unwrap(), expected);
        assert!(!recorded_tools(&fixture).contains("mytool"));
    }
}

#[test]
#[cfg(unix)]
fn old_npm_record_is_removed_by_the_manager_that_has_the_package() {
    let fixture = npm_tool_fixture(&["pnpm", "npm"], "mytool-pkg");
    let root = fixture.root.path();
    fs::write(root.join("pnpm-packages"), "").unwrap();
    fs::write(root.join("pnpm/bin/mytool"), "").unwrap();
    // The old lookup could record a program in npm's own directory.
    fs::write(root.join("npm/bin/mytool"), "other").unwrap();
    write_legacy_record(&fixture, &root.join("npm/bin/mytool"));

    fixture.assert_command(&["tools", "uninstall", "mytool", "--yes"], true);

    assert!(root.join("npm/bin/mytool").exists());
    assert_eq!(
        fs::read_to_string(root.join("removed")).unwrap(),
        "pnpm remove mytool-pkg\n"
    );
}

#[test]
#[cfg(unix)]
fn old_npm_record_installed_by_both_managers_is_not_guessed() {
    let fixture = npm_tool_fixture(&["pnpm", "npm"], "mytool-pkg");
    let root = fixture.root.path();
    fs::write(root.join("pnpm-packages"), "").unwrap();
    fs::write(root.join("npm-packages"), "").unwrap();
    write_legacy_record(&fixture, &root.join("bin/mytool"));

    fixture.assert_command(&["tools", "uninstall", "mytool", "--yes"], false);

    assert!(!root.join("removed").exists());
    assert!(root.join("bin/mytool").exists());
    assert!(recorded_tools(&fixture).contains("mytool"));
}

#[test]
#[cfg(unix)]
fn npm_tool_already_removed_only_drops_the_record() {
    let fixture = npm_tool_fixture(&["pnpm"], "mytool-pkg");
    let root = fixture.root.path();
    fixture.assert_command(&["tools", "apply", "mytool"], true);
    fs::remove_file(root.join("pnpm-packages")).unwrap();
    fs::remove_file(root.join("pnpm/bin/mytool")).unwrap();

    fixture.assert_command(&["tools", "uninstall", "mytool", "--yes"], true);

    assert!(!root.join("removed").exists());
    assert!(root.join("bin/mytool").exists());
    assert!(!recorded_tools(&fixture).contains("mytool"));
}

#[test]
#[cfg(unix)]
fn failed_npm_tool_removal_keeps_the_record_and_says_why() {
    let fixture = npm_tool_fixture(&["pnpm"], "mytool-pkg");
    let root = fixture.root.path();
    fixture.assert_command(&["tools", "apply", "mytool"], true);
    fs::write(root.join("refuse"), "").unwrap();

    let output = fixture.assert_command(&["tools", "uninstall", "mytool", "--yes"], false);

    assert!(String::from_utf8_lossy(&output.stderr).contains("refused by pnpm"));
    assert!(recorded_tools(&fixture).contains("mytool"));
}

#[test]
#[cfg(unix)]
fn pnpm_tool_not_listed_but_still_present_keeps_the_record() {
    let fixture = npm_tool_fixture(&["pnpm"], "mytool-pkg");
    let root = fixture.root.path();
    fixture.assert_command(&["tools", "apply", "mytool"], true);
    // As after a pnpm upgrade: the program stays but is no longer listed.
    fs::remove_file(root.join("pnpm-packages")).unwrap();

    for dry_run in [&["--dry-run"][..], &[]] {
        let mut args = vec!["tools", "uninstall", "mytool", "--yes"];
        args.extend(dry_run);
        fixture.assert_command(&args, false);
    }

    assert!(root.join("pnpm/bin/mytool").exists());
    assert!(recorded_tools(&fixture).contains("mytool"));
}

#[test]
#[cfg(unix)]
fn old_npm_record_without_an_owner_leaves_the_file_and_says_so() {
    let fixture = npm_tool_fixture(&["pnpm", "npm"], "mytool-pkg");
    let root = fixture.root.path();
    write_legacy_record(&fixture, &root.join("bin/mytool"));

    let output = fixture.assert_command(&["tools", "uninstall", "mytool", "--yes"], true);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(text.contains("left"), "{text}");
    assert!(!text.contains("uninstalled successfully"), "{text}");
    assert!(root.join("bin/mytool").exists());
    assert!(!recorded_tools(&fixture).contains("mytool"));
}

#[cfg(unix)]
fn caches_fixture(extra: &str) -> Fixture {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    fs::create_dir(root.join("drive")).unwrap();
    fs::write(
        root.join("config/caches.toml"),
        format!(
            "[external_drive]\nname='fixture'\nmount_point='{}'\n{extra}",
            root.join("drive").display()
        ),
    )
    .unwrap();
    fixture
}

#[test]
#[cfg(unix)]
fn caches_apply_keeps_existing_bazelrc_and_idea_properties_lines() {
    let base = TempDir::new().unwrap();
    let base = base.path().display();
    let fixture = caches_fixture(&format!(
        "[bazelrc]\noutput_base='{base}/bazel'\n[[jetbrains]]\nproduct='Idea'\nsystem_path='{base}/system'\n"
    ));
    let home = fixture.root.path().join("home");
    let bazelrc = home.join(".bazelrc");
    fs::write(&bazelrc, "# --output_base=old\nbuild --config=ci").unwrap();
    let properties = home.join("Library/Application Support/JetBrains/Idea/idea.properties");
    fs::create_dir_all(properties.parent().unwrap()).unwrap();
    fs::write(&properties, "idea.max.intellisense.filesize=9000\n").unwrap();

    fixture.assert_command(&["caches", "apply"], true);
    let first_bazelrc = fs::read_to_string(&bazelrc).unwrap();
    let first_properties = fs::read_to_string(&properties).unwrap();
    fixture.assert_command(&["caches", "apply"], true);

    assert!(first_bazelrc.starts_with("# --output_base=old\nbuild --config=ci\n"));
    assert!(first_bazelrc.contains(&format!("\nstartup --output_base={base}/bazel\n")));
    assert!(first_properties.starts_with("idea.max.intellisense.filesize=9000\n"));
    assert!(first_properties.contains(&format!("\nidea.system.path={base}/system\n")));
    assert_eq!(fs::read_to_string(&bazelrc).unwrap(), first_bazelrc);
    assert_eq!(fs::read_to_string(&properties).unwrap(), first_properties);
}

#[test]
#[cfg(unix)]
fn caches_apply_respects_own_output_base_and_replaces_a_differing_property() {
    let base = TempDir::new().unwrap();
    let base = base.path().display();
    let fixture = caches_fixture(&format!(
        "[bazelrc]\noutput_base='{base}/bazel'\n[[jetbrains]]\nproduct='Idea'\nsystem_path='{base}/system '\n"
    ));
    let home = fixture.root.path().join("home");
    let bazelrc = home.join(".bazelrc");
    fs::write(&bazelrc, "startup --output_base=/mine\n").unwrap();
    let properties = home.join("Library/Application Support/JetBrains/Idea/idea.properties");
    fs::create_dir_all(properties.parent().unwrap()).unwrap();
    fs::write(&properties, "idea.system.path=/mine\nidea.list=a,\\\n").unwrap();

    let output = fixture.assert_command(&["caches", "apply"], true);
    fixture.assert_command(&["caches", "apply"], true);

    assert!(String::from_utf8_lossy(&output.stdout).contains("keeps its own output_base /mine"));
    assert_eq!(
        fs::read_to_string(&bazelrc).unwrap(),
        "startup --output_base=/mine\n"
    );
    assert_eq!(
        fs::read_to_string(&properties).unwrap(),
        format!(
            "idea.system.path=/mine\nidea.list=a,\\\n\n# Added by bossa caches\nidea.system.path={base}/system \n"
        )
    );

    // A comment that only mentions the option configures nothing.
    fs::write(&bazelrc, "build --config=ci # not --output_base\n").unwrap();
    fixture.assert_command(&["caches", "apply"], true);
    assert!(
        fs::read_to_string(&bazelrc)
            .unwrap()
            .contains(&format!("startup --output_base={base}/bazel\n"))
    );
}

#[test]
#[cfg(unix)]
fn caches_apply_moves_into_an_empty_target_and_refuses_a_used_one() {
    let fixture = caches_fixture(
        "[[symlinks]]\nname='npm'\nsource='~/.npm'\ntarget='npm'\n[[symlinks]]\nname='pip'\nsource='~/.pip'\ntarget='pip'\n",
    );
    let root = fixture.root.path();
    // The mover is the system one, so the fixture PATH needs it.
    std::os::unix::fs::symlink("/bin/mv", root.join("bin/mv")).unwrap();
    let source = root.join("home/.npm");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("entry"), "cached").unwrap();
    let cache_root = root.join("drive/caches");
    let target = cache_root.join("npm");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("theirs"), "other").unwrap();

    let preview = fixture.assert_command(&["caches", "apply", "--dry-run"], true);
    assert!(!String::from_utf8_lossy(&preview.stdout).contains("Would move and symlink"));

    fixture.assert_command(&["caches", "apply"], false);
    // The refused cache does not stop the ones after it.
    assert!(root.join("home/.pip").is_symlink());
    assert_eq!(fs::read_to_string(target.join("theirs")).unwrap(), "other");
    assert!(!source.is_symlink());
    assert!(source.join("entry").exists());
    assert!(!target.join(".npm").exists());

    fs::remove_file(target.join("theirs")).unwrap();
    fixture.assert_command(&["caches", "apply"], true);
    assert!(source.is_symlink());
    assert_eq!(fs::read_to_string(target.join("entry")).unwrap(), "cached");
    assert!(!target.join(".npm").exists());
}

/// A remote with one commit, clones of it under `collection/<name>` and a
/// config listing every one of them
#[cfg(unix)]
fn cloned_collection(names: &[&str]) -> (Fixture, std::path::PathBuf) {
    let fixture = Fixture::new();
    fixture.real_git();
    let root = fixture.root.path();
    let seed = root.join("seed");
    let collection = root.join("collection");
    fs::create_dir_all(&collection).unwrap();
    fixture.git(&["init", "-q", "-b", "main", seed.to_str().unwrap()]);
    fs::write(seed.join(".gitignore"), "ignored/\n").unwrap();
    fixture.git(&["-C", seed.to_str().unwrap(), "add", ".gitignore"]);
    commit(&fixture, &seed);
    let remote = root.join("remote.git");
    fixture.git(&[
        "clone",
        "-q",
        "--bare",
        seed.to_str().unwrap(),
        remote.to_str().unwrap(),
    ]);
    let mut config = format!("[collections.fixture]\npath='{}'\n", collection.display());
    for name in names {
        let path = collection.join(name);
        fixture.git(&[
            "clone",
            "-q",
            remote.to_str().unwrap(),
            path.to_str().unwrap(),
        ]);
        config.push_str(&format!(
            "[[collections.fixture.repos]]\nname='{name}'\nurl='{}'\n",
            remote.display()
        ));
    }
    fs::write(root.join("config/config.toml"), config).unwrap();
    (fixture, collection)
}

#[cfg(unix)]
fn commit(fixture: &Fixture, repo: &std::path::Path) {
    let repo = repo.to_str().unwrap();
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    let mut args = vec!["-C", repo];
    args.extend(identity);
    args.extend(["commit", "-q", "--allow-empty", "-m", "work"]);
    fixture.git(&args);
}

#[test]
#[cfg(unix)]
fn collections_clean_deletes_only_clones_that_lose_nothing() {
    let names = [
        "clean", "dirty", "unpushed", "stashed", "worktree", "moved", "nested",
    ];
    let (fixture, collection) = cloned_collection(&names);
    let at = |name: &str| collection.join(name);
    let git = |name: &str, args: &[&str]| {
        let path = at(name);
        let mut all = vec!["-C", path.to_str().unwrap()];
        all.extend(args);
        fixture.git(&all);
    };
    fs::write(at("dirty").join("new"), "work").unwrap();
    commit(&fixture, &at("unpushed"));
    fs::write(at("stashed").join(".gitignore"), "changed\n").unwrap();
    git(
        "stashed",
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "stash",
            "-q",
        ],
    );
    let other = fixture.root.path().join("linked");
    git(
        "worktree",
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            other.to_str().unwrap(),
        ],
    );
    git(
        "moved",
        &[
            "remote",
            "set-url",
            "origin",
            "https://example.invalid/other",
        ],
    );
    fs::create_dir_all(at("nested").join("ignored")).unwrap();
    git("nested", &["init", "-q", "ignored/inner"]);

    let output = fixture.assert_command(&["collections", "clean", "fixture", "--yes"], true);

    let shown = String::from_utf8_lossy(&output.stdout);
    assert_eq!(entry_names(&collection), {
        let mut kept: Vec<String> = names[1..].iter().map(ToString::to_string).collect();
        kept.sort();
        kept
    });
    for reason in [
        "uncommitted changes",
        "commits that the remote does not have",
        "linked worktrees",
        "no remote of it has the configured URL",
        "another repository",
    ] {
        assert!(shown.contains(reason), "{reason}: {shown}");
    }
}

#[test]
#[cfg(unix)]
fn collections_clean_keeps_work_that_status_does_not_show() {
    let names = ["marked", "reset", "tagged", "bare", "submodule"];
    let (fixture, collection) = cloned_collection(&names);
    let git = |name: &str, args: &[&str]| {
        let path = collection.join(name);
        let mut all = vec!["-C", path.to_str().unwrap()];
        all.extend(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]);
        all.extend(["-c", "protocol.file.allow=always"]);
        all.extend(args);
        fixture.git(&all);
    };
    git("marked", &["update-index", "--skip-worktree", ".gitignore"]);
    fs::write(collection.join("marked/.gitignore"), "local\n").unwrap();
    commit(&fixture, &collection.join("reset"));
    git("reset", &["reset", "-q", "--hard", "HEAD~1"]);
    git("tagged", &["tag", "-a", "-m", "note", "mine"]);
    fs::create_dir_all(collection.join("bare/ignored")).unwrap();
    git("bare", &["init", "-q", "--bare", "ignored/kept.git"]);
    // A commit in a submodule that is then removed from the working tree
    let remote = fixture.root.path().join("remote.git");
    git(
        "submodule",
        &["submodule", "add", "-q", remote.to_str().unwrap(), "sub"],
    );
    git("submodule", &["commit", "-q", "-m", "add"]);
    git("submodule", &["push", "-q", "origin", "main"]);
    commit(&fixture, &collection.join("submodule/sub"));
    git("submodule", &["submodule", "deinit", "-q", "-f", "sub"]);

    let output = fixture.assert_command(&["collections", "clean", "fixture", "--yes"], true);

    let shown = String::from_utf8_lossy(&output.stdout);
    let mut kept = names.to_vec();
    kept.sort_unstable();
    assert_eq!(entry_names(&collection), kept, "{shown}");
    for reason in [
        "told not to check",
        "only the reflog",
        "tags that the remote does not have",
        "another repository",
        ".git/modules/sub",
    ] {
        assert!(shown.contains(reason), "{reason}: {shown}");
    }
}

#[test]
#[cfg(unix)]
fn collections_clean_deletes_clones_the_remote_can_give_back() {
    let (fixture, collection) = cloned_collection(&["behind", "renamed"]);
    let root = fixture.root.path();
    let remote = root.join("remote.git");
    let seed = root.join("seed");
    let seed_git = |args: &[&str]| {
        let mut all = vec!["-C", seed.to_str().unwrap()];
        all.extend(args);
        fixture.git(&all);
    };
    // A release tag on a commit that no branch has
    seed_git(&["checkout", "-q", "-b", "release"]);
    commit(&fixture, &seed);
    seed_git(&["tag", "v1"]);
    seed_git(&["push", "-q", remote.to_str().unwrap(), "v1"]);
    let renamed = collection.join("renamed");
    fixture.git(&["-C", renamed.to_str().unwrap(), "fetch", "-q", "--tags"]);
    fixture.git(&[
        "-C",
        renamed.to_str().unwrap(),
        "remote",
        "rename",
        "origin",
        "up",
    ]);
    // The remote moves on after the clone
    seed_git(&["checkout", "-q", "main"]);
    commit(&fixture, &seed);
    seed_git(&["push", "-q", remote.to_str().unwrap(), "main"]);

    fixture.assert_command(&["collections", "clean", "fixture", "--yes"], true);

    assert_eq!(entry_names(&collection), [] as [String; 0]);
}

#[test]
#[cfg(unix)]
fn collections_clean_keeps_clones_it_cannot_compare() {
    let (fixture, collection) = cloned_collection(&["gone"]);
    fs::remove_dir_all(fixture.root.path().join("remote.git")).unwrap();

    let output = fixture.assert_command(&["collections", "clean", "fixture", "--yes"], true);

    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("cannot be reached"), "{shown}");
    assert_eq!(entry_names(&collection), ["gone"]);
}

#[test]
#[cfg(unix)]
fn collections_rm_delete_refuses_to_lose_work() {
    let (fixture, collection) = cloned_collection(&["clean", "dirty", "spelled"]);
    fs::write(collection.join("dirty/new"), "work").unwrap();
    // Another spelling of a configured name is another folder
    fs::rename(collection.join("spelled"), collection.join("Spelled")).unwrap();
    let config = fixture.root.path().join("config/config.toml");
    let before = fs::read_to_string(&config).unwrap();

    let output = fixture.assert_command(
        &["collections", "rm", "fixture", "dirty", "--delete"],
        false,
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("uncommitted changes"));
    assert_eq!(fs::read_to_string(&config).unwrap(), before);
    assert!(collection.join("dirty/new").exists());

    for name in ["clean", "spelled"] {
        fixture.assert_command(&["collections", "rm", "fixture", name, "--delete"], true);
    }
    assert_eq!(entry_names(&collection), ["Spelled", "dirty"]);
}

#[test]
#[cfg(unix)]
fn collections_clean_keeps_checkouts_the_config_does_not_list() {
    let (fixture, collection) = cloned_collection(&["listed"]);
    fs::create_dir_all(collection.join("mine/.git")).unwrap();

    let preview = fixture.assert_command(&["collections", "clean", "fixture", "--dry-run"], true);
    assert!(String::from_utf8_lossy(&preview.stdout).contains("Keeping mine"));
    assert!(collection.join("listed").exists());
    fixture.assert_command(&["collections", "clean", "fixture", "--yes"], true);

    assert_eq!(entry_names(&collection), ["mine"]);
}

#[test]
#[cfg(unix)]
fn stow_force_backs_up_files_that_differ_only_by_extension_separately() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let source = root.join("source");
    fs::create_dir_all(source.join("app")).unwrap();
    for name in ["settings.json", "settings.toml"] {
        fs::write(source.join("app").join(name), "managed").unwrap();
        fs::write(root.join("home").join(name), name).unwrap();
    }
    fs::write(
        root.join("config/config.toml"),
        format!(
            "[symlinks]\nsource='{}'\ntarget='{}'\npackages=['app']\n",
            source.display(),
            root.join("home").display()
        ),
    )
    .unwrap();

    fixture.assert_command(&["stow", "sync", "--force"], true);

    for name in ["settings.json", "settings.toml"] {
        assert_eq!(
            fs::read_to_string(root.join(format!("home/{name}.bak"))).unwrap(),
            name
        );
    }
}

#[test]
#[cfg(unix)]
fn configs_apply_keeps_the_first_backup() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let target = root.join("home/.gitconfig");
    fs::write(&target, "original").unwrap();
    let configure = |name: &str| {
        fs::write(
            root.join("config/config.toml"),
            format!(
                "[configs.git]\ntarget='{}'\n[configs.git.user]\nname='{name}'\n",
                target.display()
            ),
        )
        .unwrap();
    };

    configure("first");
    fixture.assert_command(&["configs", "apply"], true);
    let generated = fs::read_to_string(&target).unwrap();
    // Applying the same settings again needs no backup.
    fixture.assert_command(&["configs", "apply"], true);
    assert!(!root.join("home/.gitconfig.bak.1").exists());
    configure("second");
    fixture.assert_command(&["configs", "apply"], true);

    assert_eq!(
        fs::read_to_string(root.join("home/.gitconfig.bak")).unwrap(),
        "original"
    );
    assert_eq!(
        fs::read_to_string(root.join("home/.gitconfig.bak.1")).unwrap(),
        generated
    );
}

#[test]
#[cfg(unix)]
fn relocate_backs_up_a_file_once_before_any_change() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    fs::write(root.join("config/config.toml"), "").unwrap();
    fs::create_dir(root.join("home/new")).unwrap();
    let shell = root.join("home/.zshrc");
    let old = root.join("home/old");
    let original = format!("export A=\"{0}/a\"\nexport B=\"{0}/b\"\n", old.display());
    fs::write(&shell, &original).unwrap();
    // A second name for the same file must not rewrite it again
    std::os::unix::fs::symlink(&shell, root.join("home/.zprofile")).unwrap();

    fixture.assert_command(&["relocate", "~/old", "~/new", "--yes"], true);

    assert!(!root.join("home/.zprofile.bak").exists() || !root.join("home/.zshrc.bak").exists());
    let backup = ["home/.zshrc.bak", "home/.zprofile.bak"]
        .into_iter()
        .find(|name| root.join(name).exists())
        .unwrap();
    assert_eq!(fs::read_to_string(root.join(backup)).unwrap(), original);
    assert_eq!(
        fs::read_to_string(&shell).unwrap(),
        original.replace("/old/", "/new/")
    );
    assert!(!root.join("home/.zshrc.bak.1").exists());
}

/// A `dotfiles reconcile` fixture with one package, and the three copies of a
/// file in it: source A, source B and the target.
fn reconcile_fixture(contents: [&str; 3]) -> (Fixture, [std::path::PathBuf; 3]) {
    let fixture = Fixture::new();
    let root = fixture.root.path().to_path_buf();
    let paths = ["a", "b", "home"].map(|side| root.join(side).join("sh/rc"));
    for (path, content) in paths.iter().zip(contents) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    fs::write(
        root.join("config/config.toml"),
        format!(
            // Every `dotfiles` subcommand also asks for a `[dotfiles]` section
            "[dotfiles]\nrepo='unused'\npath='{}'\n[dotfiles_reconcile]\nsource_a='{}'\nsource_b='{}'\ntarget='{}'\npackages=['sh']\n",
            root.join("a").display(),
            root.join("a").display(),
            root.join("b").display(),
            root.join("home").display()
        ),
    )
    .unwrap();
    (fixture, paths)
}

fn read_all(paths: &[std::path::PathBuf; 3]) -> [String; 3] {
    std::array::from_fn(|i| fs::read_to_string(&paths[i]).unwrap())
}

#[test]
#[cfg(unix)]
fn reconcile_keeps_a_target_edit_unless_told_otherwise() {
    let (fixture, paths) = reconcile_fixture(["source", "source", "edited"]);

    fixture.assert_command(&["dotfiles", "reconcile"], true);
    assert_eq!(read_all(&paths), ["source", "source", "edited"]);

    fixture.assert_command(&["dotfiles", "reconcile", "--strategy", "a-wins"], true);
    assert_eq!(read_all(&paths), ["source", "source", "source"]);
    let backup = paths[2].with_file_name("rc.bak");
    assert_eq!(fs::read_to_string(backup).unwrap(), "edited");

    let after = fixture.assert_command(&["dotfiles", "reconcile"], true);
    assert!(String::from_utf8_lossy(&after.stdout).contains("in sync"));
}

#[test]
#[cfg(unix)]
fn reconcile_applies_the_chosen_side_when_all_three_differ() {
    for (strategy, expected) in [("a-wins", "a"), ("b-wins", "b")] {
        let (fixture, paths) = reconcile_fixture(["a", "b", "t"]);

        fixture.assert_command(&["dotfiles", "reconcile", "--strategy", strategy], true);

        assert_eq!(read_all(&paths), [expected; 3], "{strategy}");
        let backup = paths[2].with_file_name("rc.bak");
        assert_eq!(fs::read_to_string(backup).unwrap(), "t");
    }
}

#[test]
#[cfg(unix)]
fn reconcile_newest_wins_counts_the_target() {
    let (fixture, paths) = reconcile_fixture(["old", "old", "newer"]);
    let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for path in &paths[..2] {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(earlier)
            .unwrap();
    }

    fixture.assert_command(
        &["dotfiles", "reconcile", "--strategy", "newest-wins"],
        true,
    );

    assert_eq!(read_all(&paths), ["newer"; 3]);
}

#[test]
#[cfg(unix)]
fn reconcile_newest_wins_ignores_the_time_of_an_unedited_target() {
    let (fixture, paths) = reconcile_fixture(["old", "edit in b", "old"]);
    let now = std::time::SystemTime::now();
    // Deployed last, so newer than the edit made in B
    for (path, age) in paths.iter().zip([7200, 3600, 0]) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(now - std::time::Duration::from_secs(age))
            .unwrap();
    }

    fixture.assert_command(
        &["dotfiles", "reconcile", "--strategy", "newest-wins"],
        true,
    );

    assert_eq!(read_all(&paths), ["edit in b"; 3]);
}

#[test]
#[cfg(unix)]
fn reconcile_backs_up_a_target_linked_to_the_losing_source() {
    let (fixture, paths) = reconcile_fixture(["a", "b", "unused"]);
    fs::remove_file(&paths[2]).unwrap();
    std::os::unix::fs::symlink(&paths[1], &paths[2]).unwrap();

    fixture.assert_command(&["dotfiles", "reconcile", "--strategy", "a-wins"], true);

    assert_eq!(read_all(&paths), ["a"; 3]);
    let backup = paths[2].with_file_name("rc.bak");
    assert_eq!(fs::read_to_string(backup).unwrap(), "b");
}

#[test]
#[cfg(unix)]
fn reconcile_leaves_backups_in_a_folded_source_alone() {
    let (fixture, paths) = reconcile_fixture(["a", "b", "unused"]);
    let folder = paths[2].parent().unwrap();
    fs::remove_dir_all(folder).unwrap();
    std::os::unix::fs::symlink(paths[0].parent().unwrap(), folder).unwrap();

    fixture.assert_command(&["dotfiles", "reconcile", "--strategy", "b-wins"], true);
    let after = fixture.assert_command(&["dotfiles", "reconcile"], true);

    assert!(String::from_utf8_lossy(&after.stdout).contains("in sync"));
    assert!(!paths[1].with_file_name("rc.bak").exists());
}

#[test]
#[cfg(unix)]
fn stow_unlink_keeps_links_that_point_somewhere_else() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let source = root.join("source");
    fs::create_dir_all(source.join("shell")).unwrap();
    fs::write(source.join("shell/.ours"), "managed").unwrap();
    fs::write(source.join("shell/.theirs"), "managed").unwrap();
    std::os::unix::fs::symlink(source.join("shell/.ours"), root.join("home/.ours")).unwrap();
    std::os::unix::fs::symlink(root.join("elsewhere"), root.join("home/.theirs")).unwrap();
    fs::write(
        root.join("config/config.toml"),
        format!(
            "[symlinks]\nsource='{}'\ntarget='{}'\npackages=['shell']\n",
            source.display(),
            root.join("home").display()
        ),
    )
    .unwrap();

    let output = fixture.assert_command(&["stow", "unlink", "shell"], true);

    assert!(String::from_utf8_lossy(&output.stdout).contains("Keeping"));
    assert!(root.join("home/.ours").symlink_metadata().is_err());
    assert_eq!(
        fs::read_link(root.join("home/.theirs")).unwrap(),
        root.join("elsewhere")
    );
}

#[test]
#[cfg(unix)]
fn stow_unlink_keeps_links_that_only_end_at_the_same_file() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let package = root.join("source/shell");
    fs::create_dir_all(package.join(".config")).unwrap();
    // A package entry that is itself a link
    fs::write(root.join("shared"), "shared").unwrap();
    symlink(root.join("shared"), package.join(".rc")).unwrap();
    // The user's own link to the same final file
    symlink(root.join("shared"), root.join("home/.rc")).unwrap();
    // A folder linked into the package: its entries are the package's own
    fs::write(package.join(".config/plain"), "plain").unwrap();
    symlink("plain", package.join(".config/alias")).unwrap();
    symlink(package.join(".config"), root.join("home/.config")).unwrap();
    fs::write(
        root.join("config/config.toml"),
        format!(
            "[symlinks]\nsource='{}'\ntarget='{}'\npackages=['shell']\n",
            root.join("source").display(),
            root.join("home").display()
        ),
    )
    .unwrap();

    fixture.assert_command(&["stow", "unlink", "shell"], true);

    assert!(root.join("home/.rc").is_symlink());
    assert!(package.join(".config/alias").is_symlink());
}

/// `~/.config/app` is a link to a folder inside the stow source tree, so the
/// targets of the package's files resolve to entries of that tree.
#[cfg(unix)]
fn folded_stow_fixture(link_to: &str) -> (Fixture, std::path::PathBuf) {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let source = root.join("source");
    let package = source.join("pkg/.config/app");
    fs::create_dir_all(&package).unwrap();
    fs::write(package.join("init.lua"), "LUA").unwrap();
    fs::write(package.join("init.vim"), "VIM").unwrap();
    fs::create_dir_all(source.join(link_to)).unwrap();
    fs::create_dir_all(root.join("home/.config")).unwrap();
    std::os::unix::fs::symlink(source.join(link_to), root.join("home/.config/app")).unwrap();
    fs::write(
        root.join("config/config.toml"),
        format!(
            "[symlinks]\nsource='{}'\ntarget='{}'\npackages=['pkg']\n",
            source.display(),
            root.join("home").display()
        ),
    )
    .unwrap();
    (fixture, source)
}

#[cfg(unix)]
fn entry_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
#[cfg(unix)]
fn stow_counts_files_reached_through_a_linked_folder_as_linked() {
    let (fixture, source) = folded_stow_fixture("pkg/.config/app");
    let package = source.join("pkg/.config/app");

    let output = fixture.assert_command(&["stow", "sync", "--force"], true);
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("up to date"), "{shown}");
    let output = fixture.assert_command(&["stow", "status"], true);
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("All 2 symlinks are in place"), "{shown}");
    let output = fixture.assert_command(&["stow", "unlink"], true);
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("through a linked folder"), "{shown}");

    assert_eq!(entry_names(&package), ["init.lua", "init.vim"]);
    for (name, text) in [("init.lua", "LUA"), ("init.vim", "VIM")] {
        let path = package.join(name);
        assert!(fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(fs::read_to_string(path).unwrap(), text);
    }
}

#[test]
#[cfg(unix)]
fn stow_never_changes_the_source_tree_through_a_linked_folder() {
    // The link leads to another folder of the source tree, which holds a file
    // in the way of one target, a link elsewhere at none and nothing at the other
    let (fixture, source) = folded_stow_fixture("other");
    let other = source.join("other");
    fs::write(other.join("init.lua"), "OTHER").unwrap();

    for args in [&["stow", "diff"][..], &["stow", "sync", "--force"][..]] {
        let output = fixture.assert_command(args, true);
        let shown = String::from_utf8_lossy(&output.stdout);
        assert!(shown.contains("inside the source"), "{shown}");
        assert!(!shown.contains("up to date"), "{shown}");
        assert_eq!(entry_names(&other), ["init.lua"]);
        assert_eq!(fs::read_to_string(other.join("init.lua")).unwrap(), "OTHER");
    }

    let output = fixture.assert_command(&["stow", "status"], true);
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("inside the source tree: 2"), "{shown}");
    let output = fixture.assert_command(&["stow", "unlink"], true);
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("inside the source tree"), "{shown}");

    // A link kept in the source tree is not replaced or removed either
    let elsewhere = fixture.root.path().join("elsewhere");
    std::os::unix::fs::symlink(&elsewhere, other.join("init.vim")).unwrap();
    fixture.assert_command(&["stow", "sync", "--force"], true);
    assert_eq!(fs::read_link(other.join("init.vim")).unwrap(), elsewhere);
    fs::remove_file(other.join("init.vim")).unwrap();
    let own = source.join("pkg/.config/app/init.vim");
    std::os::unix::fs::symlink(&own, other.join("init.vim")).unwrap();
    fixture.assert_command(&["stow", "unlink"], true);
    assert_eq!(fs::read_link(other.join("init.vim")).unwrap(), own);
}

#[test]
#[cfg(unix)]
fn stow_does_not_write_through_a_folder_link_created_by_the_same_sync() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let source = root.join("source");
    // `first` links `.app` to a folder of its own; `second` has a file below it
    fs::create_dir_all(source.join("real")).unwrap();
    fs::create_dir_all(source.join("first")).unwrap();
    fs::create_dir_all(source.join("second/.app")).unwrap();
    std::os::unix::fs::symlink(source.join("real"), source.join("first/.app")).unwrap();
    fs::write(source.join("second/.app/rc"), "RC").unwrap();
    fs::write(
        root.join("config/config.toml"),
        format!(
            "[symlinks]\nsource='{}'\ntarget='{}'\npackages=['first','second']\n",
            source.display(),
            root.join("home").display()
        ),
    )
    .unwrap();

    fixture.assert_command(&["stow", "sync"], true);

    assert!(root.join("home/.app").is_symlink());
    assert_eq!(entry_names(&source.join("real")), [] as [String; 0]);
}

#[test]
#[cfg(unix)]
fn stow_does_not_change_the_source_through_a_link_it_repointed() {
    for own_rc_is_a_link in [false, true] {
        let fixture = Fixture::new();
        let root = fixture.root.path();
        let source = root.join("source");
        // `.app` points elsewhere until `first` repoints it into the source
        for folder in ["source/real", "source/first", "source/second/.app", "old"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        std::os::unix::fs::symlink(source.join("real"), source.join("first/.app")).unwrap();
        std::os::unix::fs::symlink(root.join("old"), root.join("home/.app")).unwrap();
        fs::write(source.join("second/.app/rc"), "SECOND").unwrap();
        let kept = root.join("kept");
        fs::write(&kept, "KEPT").unwrap();
        for folder in [source.join("real"), root.join("old")] {
            if own_rc_is_a_link {
                std::os::unix::fs::symlink(&kept, folder.join("rc")).unwrap();
            } else {
                fs::write(folder.join("rc"), "KEPT").unwrap();
            }
        }
        fs::write(
            root.join("config/config.toml"),
            format!(
                "[symlinks]\nsource='{}'\ntarget='{}'\npackages=['first','second']\n",
                source.display(),
                root.join("home").display()
            ),
        )
        .unwrap();

        fixture.assert_command(&["stow", "sync", "--force"], true);

        let real = source.join("real");
        assert_eq!(entry_names(&real), ["rc"]);
        assert_eq!(real.join("rc").is_symlink(), own_rc_is_a_link);
        if own_rc_is_a_link {
            assert_eq!(fs::read_link(real.join("rc")).unwrap(), kept);
        } else {
            assert_eq!(fs::read_to_string(real.join("rc")).unwrap(), "KEPT");
        }
    }
}

#[test]
#[cfg(unix)]
fn stow_protects_packages_that_were_not_selected() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let source = root.join("source");
    // Package `b` is a folder kept outside the source folder
    for folder in ["source/a/.app", "outside/.app"] {
        fs::create_dir_all(root.join(folder)).unwrap();
    }
    std::os::unix::fs::symlink(root.join("outside"), source.join("b")).unwrap();
    std::os::unix::fs::symlink(source.join("b/.app"), root.join("home/.app")).unwrap();
    fs::write(source.join("a/.app/rc"), "A").unwrap();
    fs::write(root.join("outside/.app/rc"), "B").unwrap();
    fs::write(
        root.join("config/config.toml"),
        format!(
            "[symlinks]\nsource='{}'\ntarget='{}'\npackages=['a','b']\n",
            source.display(),
            root.join("home").display()
        ),
    )
    .unwrap();

    fixture.assert_command(&["stow", "sync", "a", "--force"], true);

    let package = root.join("outside/.app");
    assert_eq!(entry_names(&package), ["rc"]);
    assert_eq!(fs::read_to_string(package.join("rc")).unwrap(), "B");
}

#[test]
#[cfg(unix)]
fn stow_links_packages_kept_directly_in_the_target_folder() {
    let fixture = Fixture::new();
    let home = fixture.root.path().join("home");
    fs::create_dir_all(home.join("pkg")).unwrap();
    fs::write(home.join("pkg/.rc"), "RC").unwrap();
    fs::write(
        fixture.root.path().join("config/config.toml"),
        format!(
            "[symlinks]\nsource='{0}'\ntarget='{0}'\npackages=['pkg']\n",
            home.display()
        ),
    )
    .unwrap();

    fixture.assert_command(&["stow", "sync"], true);
    assert_eq!(
        fs::read_link(home.join(".rc")).unwrap(),
        home.join("pkg/.rc")
    );
    fixture.assert_command(&["stow", "unlink"], true);
    assert!(!home.join(".rc").is_symlink());

    // A target folder that sync has yet to create
    fs::write(
        fixture.root.path().join("config/config.toml"),
        format!(
            "[symlinks]\nsource='{}'\ntarget='{}'\npackages=['pkg']\n",
            home.display(),
            home.join("new").display()
        ),
    )
    .unwrap();
    fixture.assert_command(&["stow", "sync"], true);
    assert!(home.join("new/.rc").is_symlink());
}

#[test]
#[cfg(unix)]
fn stow_links_when_the_shared_source_and_target_folder_is_a_link() {
    let fixture = Fixture::new();
    let home = fixture.root.path().join("home");
    let linked = fixture.root.path().join("linked-home");
    std::os::unix::fs::symlink(&home, &linked).unwrap();
    fs::create_dir_all(home.join("pkg")).unwrap();
    fs::write(home.join("pkg/.rc"), "RC").unwrap();
    fs::write(
        fixture.root.path().join("config/config.toml"),
        format!(
            "[symlinks]\nsource='{0}'\ntarget='{0}'\npackages=['pkg']\n",
            linked.display()
        ),
    )
    .unwrap();

    fixture.assert_command(&["stow", "sync"], true);

    assert!(home.join(".rc").is_symlink());
}

/// A package with `.mine`, `.rel` and `.moved`, each with a link already at the
/// target: one to the user's own file, one relative link to the package's file
/// and one to a place in the source tree that no longer exists.
#[cfg(unix)]
fn linked_elsewhere_fixture() -> (Fixture, std::path::PathBuf, std::path::PathBuf) {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let source = root.join("source");
    let home = root.join("home");
    fs::create_dir_all(source.join("pkg/.app")).unwrap();
    for name in [".mine", ".rel", ".moved", ".app/rc"] {
        fs::write(source.join("pkg").join(name), "REPO").unwrap();
    }
    std::os::unix::fs::symlink("rc", source.join("pkg/.app/alias")).unwrap();
    std::os::unix::fs::symlink(source.join("pkg/.app"), home.join(".app")).unwrap();
    fs::write(root.join("users-file"), "USER").unwrap();
    std::os::unix::fs::symlink(root.join("users-file"), home.join(".mine")).unwrap();
    std::os::unix::fs::symlink("../source/pkg/.rel", home.join(".rel")).unwrap();
    std::os::unix::fs::symlink(source.join("old/.moved"), home.join(".moved")).unwrap();
    fs::write(
        root.join("config/config.toml"),
        format!(
            "[dotfiles]\nrepo='https://invalid.example/repo'\npath='{0}'\n\
             [symlinks]\nsource='{0}'\ntarget='{1}'\npackages=['pkg']\n",
            source.display(),
            home.display()
        ),
    )
    .unwrap();
    (fixture, source, home)
}

#[test]
#[cfg(unix)]
fn sync_keeps_links_that_point_somewhere_else() {
    for command in [&["stow", "sync"][..], &["dotfiles", "sync"][..]] {
        let (fixture, source, home) = linked_elsewhere_fixture();
        let mine = fixture.root.path().join("users-file");

        let output = fixture.assert_command(command, true);

        let shown = String::from_utf8_lossy(&output.stdout);
        assert!(shown.contains("--force"), "{shown}");
        assert!(shown.contains("users-file"), "{shown}");
        assert!(shown.contains("old/.moved"), "{shown}");
        assert_eq!(fs::read_link(home.join(".mine")).unwrap(), mine);
        assert_eq!(
            fs::read_link(home.join(".rel")).unwrap(),
            std::path::Path::new("../source/pkg/.rel")
        );
        // Our own link, left behind when the file moved, is repaired
        assert_eq!(
            fs::read_link(home.join(".moved")).unwrap(),
            source.join("pkg/.moved")
        );
        // The tracked link reached through a linked folder is untouched
        assert_eq!(
            fs::read_link(source.join("pkg/.app/alias")).unwrap(),
            std::path::Path::new("rc")
        );
    }
}

#[test]
#[cfg(unix)]
fn stow_force_keeps_a_backup_of_a_replaced_link() {
    let (fixture, source, home) = linked_elsewhere_fixture();
    let mine = fixture.root.path().join("users-file");

    fixture.assert_command(&["stow", "sync", "--force"], true);

    assert_eq!(fs::read_link(home.join(".mine.bak")).unwrap(), mine);
    assert_eq!(
        fs::read_link(home.join(".mine")).unwrap(),
        source.join("pkg/.mine")
    );
}

#[test]
#[cfg(unix)]
fn stow_rechecks_a_target_that_changed_during_the_same_sync() {
    let fixture = Fixture::new();
    let root = fixture.root.path();
    let source = root.join("source");
    // `first` repoints `.app` to `outside`, where `rc` is a file, not the link
    // that was there when the run started
    for folder in ["source/first", "source/second/.app", "old", "outside"] {
        fs::create_dir_all(root.join(folder)).unwrap();
    }
    std::os::unix::fs::symlink(root.join("outside"), source.join("first/.app")).unwrap();
    fs::write(source.join("second/.app/rc"), "SECOND").unwrap();
    std::os::unix::fs::symlink(source.join("gone/rc"), root.join("old/rc")).unwrap();
    std::os::unix::fs::symlink(root.join("old"), root.join("home/.app")).unwrap();
    fs::write(root.join("outside/rc"), "KEPT").unwrap();
    fs::write(
        root.join("config/config.toml"),
        format!(
            "[symlinks]\nsource='{}'\ntarget='{}'\npackages=['first','second']\n",
            source.display(),
            root.join("home").display()
        ),
    )
    .unwrap();

    fixture.assert_command(&["stow", "sync", "--force"], true);

    assert_eq!(
        fs::read_to_string(root.join("outside/rc.bak")).unwrap(),
        "KEPT"
    );
}

#[test]
#[cfg(unix)]
fn sync_keeps_links_to_tracked_links_that_lead_nowhere_for_now() {
    for command in [&["stow", "sync"][..], &["dotfiles", "sync"][..]] {
        let (fixture, source, home) = linked_elsewhere_fixture();
        // Tracked links to something absent, such as an unmounted volume
        let absent = fixture.root.path().join("absent");
        fs::create_dir_all(source.join("other")).unwrap();
        for path in ["other/.kept", "pkg/.own", "pkg/.kept"] {
            std::os::unix::fs::symlink(&absent, source.join(path)).unwrap();
        }
        std::os::unix::fs::symlink(source.join("other/.kept"), home.join(".kept")).unwrap();
        std::os::unix::fs::symlink("../source/pkg/.own", home.join(".own")).unwrap();
        // A link through a tracked folder link that leads nowhere for now
        std::os::unix::fs::symlink(&absent, source.join("private")).unwrap();
        fs::write(source.join("pkg/.behind"), "REPO").unwrap();
        std::os::unix::fs::symlink(source.join("private/.behind"), home.join(".behind")).unwrap();

        fixture.assert_command(command, true);

        assert_eq!(
            fs::read_link(home.join(".behind")).unwrap(),
            source.join("private/.behind")
        );
        assert_eq!(
            fs::read_link(home.join(".kept")).unwrap(),
            source.join("other/.kept")
        );
        assert_eq!(
            fs::read_link(home.join(".own")).unwrap(),
            std::path::Path::new("../source/pkg/.own")
        );
    }
}

#[test]
#[cfg(unix)]
fn sync_previews_say_what_would_be_replaced_and_change_nothing() {
    let (fixture, source, home) = linked_elsewhere_fixture();
    fs::write(source.join("pkg/.file"), "REPO").unwrap();
    fs::write(home.join(".file"), "USER").unwrap();

    let output = fixture.assert_command(&["stow", "sync", "--force", "--dry-run"], true);
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("to a backup"), "{shown}");
    assert!(shown.contains("would replace"), "{shown}");
    let output = fixture.assert_command(&["dotfiles", "sync", "--dry-run"], true);
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("create/update 1 symlink"), "{shown}");
    assert!(shown.contains("files blocked"), "{shown}");
    fixture.assert_command(&["dotfiles", "sync"], true);

    assert_eq!(fs::read_to_string(home.join(".file")).unwrap(), "USER");
    assert!(!home.join(".file.bak").exists());
}

#[test]
#[cfg(unix)]
fn relocate_keeps_a_tracked_link_that_was_repointed() {
    let fixture = Fixture::new();
    let home = fixture.root.path().join("home");
    for folder in ["old/pkg", "new/pkg"] {
        fs::create_dir_all(home.join(folder)).unwrap();
        fs::write(home.join(folder).join(".mine"), "REPO").unwrap();
        fs::write(home.join(folder).join(".tracked"), "REPO").unwrap();
    }
    fs::write(
        fixture.root.path().join("config/config.toml"),
        format!(
            "[symlinks]\nsource='{}'\ntarget='{}'\npackages=['pkg']\n",
            home.join("old").display(),
            home.display()
        ),
    )
    .unwrap();
    fixture.assert_command(&["stow", "sync"], true);
    // The user puts a link of their own where a tracked one was
    let mine = fixture.root.path().join("users-file");
    fs::write(&mine, "USER").unwrap();
    fs::remove_file(home.join(".mine")).unwrap();
    std::os::unix::fs::symlink(&mine, home.join(".mine")).unwrap();

    let output = fixture.assert_command(&["relocate", "~/old", "~/new", "--dry-run"], true);
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("so it is kept"), "{shown}");

    let output = fixture.assert_command(&["relocate", "~/old", "~/new", "--yes"], true);

    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("Keeping"), "{shown}");
    assert_eq!(fs::read_link(home.join(".mine")).unwrap(), mine);
    assert_eq!(
        fs::read_link(home.join(".tracked")).unwrap(),
        home.join("new/pkg/.tracked")
    );

    // The record follows, so a second move finds the link again
    fs::create_dir_all(home.join("newer/pkg")).unwrap();
    fs::write(home.join("newer/pkg/.tracked"), "REPO").unwrap();
    fixture.assert_command(&["relocate", "~/new", "~/newer", "--yes"], true);
    assert_eq!(
        fs::read_link(home.join(".tracked")).unwrap(),
        home.join("newer/pkg/.tracked")
    );
}

#[test]
#[cfg(unix)]
fn relocate_run_twice_does_not_move_links_again() {
    // A new path that starts with the old one's text, or lies inside it
    for moved_to in ["dots-new", "dots/archive"] {
        let fixture = Fixture::new();
        let home = fixture.root.path().join("home");
        for folder in ["dots", moved_to, "dots-other"] {
            fs::create_dir_all(home.join(folder).join("pkg")).unwrap();
        }
        for folder in ["dots", moved_to] {
            fs::write(home.join(folder).join("pkg/.f"), "REPO").unwrap();
        }
        fs::write(
            fixture.root.path().join("config/config.toml"),
            format!(
                "[symlinks]\nsource='{}'\ntarget='{}'\npackages=['pkg']\n",
                home.join("dots").display(),
                home.display()
            ),
        )
        .unwrap();
        fixture.assert_command(&["stow", "sync"], true);

        let to = format!("~/{moved_to}");
        for _ in 0..2 {
            fixture.assert_command(&["relocate", "~/dots", &to, "--yes"], true);
            assert_eq!(
                fs::read_link(home.join(".f")).unwrap(),
                home.join(moved_to).join("pkg/.f")
            );
        }
    }
}
