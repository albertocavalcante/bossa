//! Git subprocesses that act only on the repository they are pointed at.

use std::ffi::OsStr;
use std::process::Command;

/// Variables that bind git to a repository, as listed by
/// `git rev-parse --local-env-vars`. Git exports some of them to hooks and
/// aliases; inherited, they override `git -C <dir>` and redirect reads and
/// commits to the caller's repository.
const REPOSITORY_ENV: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Returns a `git` command with repository-binding variables removed.
pub fn command() -> Command {
    command_for("git")
}

/// Returns a command for a specific git executable with repository-binding
/// variables removed.
pub fn command_for(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    for key in REPOSITORY_ENV {
        command.env_remove(key);
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_every_repository_variable() {
        let command = command();
        let removed: Vec<_> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        for key in REPOSITORY_ENV {
            assert!(removed.iter().any(|k| k == key), "{key} is inherited");
        }
    }

    #[test]
    fn matches_the_installed_git_list() {
        let output = Command::new("git")
            .args(["rev-parse", "--local-env-vars"])
            .output()
            .expect("git is required to run the tests");
        let listed = String::from_utf8(output.stdout).unwrap();
        for key in listed.lines() {
            assert!(REPOSITORY_ENV.contains(&key), "{key} is missing");
        }
    }
}
