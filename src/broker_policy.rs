//! Broker command classification. All eligible commands require Owner review.

use std::path::Path;

use crate::{broker_runner::LaunchCommand, read_files::CommandRoots};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision { Deny, Review }

pub struct BrokerPolicy {
    roots: CommandRoots,
}

impl BrokerPolicy {
    pub(crate) fn roots(&self) -> &CommandRoots { &self.roots }

    pub fn new(roots: CommandRoots) -> Self { Self { roots } }

    pub fn classify(&self, command: &LaunchCommand) -> Decision {
        if self.roots.check_cwd(command.cwd()).is_err() {
            return Decision::Deny;
        }
        let stem = Path::new(command.executable()).file_stem().and_then(|stem| stem.to_str());
        let Some(name) = stem.map(str::to_lowercase) else { return Decision::Deny };
        if matches!(name.as_str(), "sudo" | "su" | "runas" | "psexec")
            || command.argv().iter().any(|arg| arg.eq_ignore_ascii_case("runas"))
            || push_refused(&name, command.argv())
        {
            return Decision::Deny;
        }
        Decision::Review
    }
}

// Frozen Python git_push_guard.py. This is a request-text policy, including
// Git global/options parsing. It cannot attest repository hooks or filters.
const REVIEWABLE: &[&str] = &[
    "add", "apply", "bisect", "blame", "branch", "cat-file", "check-attr", "check-ignore", "checkout",
    "cherry-pick", "clean", "commit", "commit-tree", "config", "count-objects", "describe", "diff",
    "diff-index", "diff-tree", "fetch", "for-each-ref", "format-patch", "fsck", "grep", "hash-object",
    "help", "log", "ls-files", "ls-remote", "ls-tree", "merge", "merge-base", "mv", "name-rev", "pull",
    "rebase", "reflog", "remote", "rev-list", "rev-parse", "revert", "rm", "show", "show-ref", "shortlog",
    "stash", "status", "submodule", "switch", "tag", "var", "version", "write-tree",
];

fn push_refused(name: &str, argv: &[String]) -> bool {
    match name {
        "git-push" => true,
        "git" => git_refused(argv),
        "cmd" | "powershell" | "pwsh" | "bash" | "sh" => {
            let words = argv.iter().flat_map(|arg| arg.split(|c: char| !c.is_alphanumeric() && c != '_'));
            let mut git_seen = false;
            for word in words {
                let word = word.to_lowercase();
                if git_seen && matches!(word.as_str(), "push" | "reset" | "clean" | "checkout" | "restore" | "stash" | "rm" | "mv") {
                    return true;
                }
                git_seen |= word == "git";
            }
            false
        }
        _ => false,
    }
}

fn git_refused(argv: &[String]) -> bool {
    let mut rest = argv;
    while let Some(option) = rest.first().filter(|arg| arg.starts_with('-')) {
        match option.as_str() {
            "-c" if rest.get(1).is_some_and(|value| {
                let value = value.to_lowercase();
                value.starts_with("core.quotepath=") || value.starts_with("color.ui=")
            }) => rest = &rest[2..],
            "--no-pager" | "-P" | "--version" | "--no-optional-locks" | "--literal-pathspecs" => rest = &rest[1..],
            _ => return true,
        }
    }
    let Some((command, arguments)) = rest.split_first() else { return false };
    if command.eq_ignore_ascii_case("push") {
        return rest.len() != argv.len() || !reviewable_push(arguments);
    }
    !REVIEWABLE.contains(&command.as_str()) || form_refused(command, arguments)
}

fn reviewable_push(arguments: &[String]) -> bool {
    let [remote, refspec] = arguments else { return false };
    let Some((source, branch)) = refspec.split_once(":refs/heads/") else { return false };
    remote == "origin" && !source.is_empty() && !source.starts_with(['+', '-']) && !branch.is_empty()
        && !refspec.chars().any(char::is_whitespace)
        && !source.contains([':', '*']) && !branch.contains([':', '*'])
        && !branch.eq_ignore_ascii_case("main") && !branch.eq_ignore_ascii_case("master")
}

fn form_refused(command: &str, args: &[String]) -> bool {
    if args.iter().any(|arg| abbreviates(arg, "--output")) {
        return true;
    }
    let before = &args[..args.iter().position(|arg| arg == "--").unwrap_or(args.len())];
    let only_options = |allowed: &[&str]| before.iter().all(|arg| !arg.starts_with('-') || allowed.contains(&arg.as_str()));
    let first_is = |allowed: &[&str]| args.first().is_some_and(|arg| allowed.contains(&arg.as_str()));
    let has_before = |options: &[&str]| before.iter().any(|arg| options.contains(&arg.as_str()));
    let first_word_refused = |allowed: &[&str]| args.iter().find(|arg| !arg.starts_with('-'))
        .is_some_and(|arg| !allowed.contains(&arg.as_str()));
    match command {
        "checkout" => !new_branch_form(args, "-b"),
        "switch" => !((args.len() == 1 && !args[0].starts_with('-')) || new_branch_form(args, "-c")),
        "stash" => !first_is(&["list", "show"]),
        "clean" => !only_options(&["-n", "--dry-run", "-d", "-x", "-X", "-q", "--quiet"]) || !has_before(&["-n", "--dry-run"]),
        "rm" => !only_options(&["-q", "--quiet"]) || !names_files(before.iter().filter(|arg| !arg.starts_with('-'))
            .chain(args.iter().skip(before.len() + 1))),
        "add" => !first_is(&["--"]) || !names_files(args.iter().skip(1)),
        "apply" => {
            let read_only = &["--check", "--stat", "--numstat", "--summary"];
            !only_options(read_only) || !has_before(read_only)
        }
        "mv" => !only_options(&["-n", "--dry-run", "-v", "--verbose"]),
        "commit" => {
            let consumed = args.chunks_exact(2).take_while(|pair| pair[0] == "-m").count() * 2;
            consumed == 0 || args.get(consumed).is_none_or(|arg| arg != "--")
                || !names_files(args.iter().skip(consumed + 1))
        }
        "branch" => !branch_keeps_refs(args),
        "config" => !config_only_reads(args),
        "rebase" => args.iter().filter(|arg| arg.starts_with('-')).any(|arg| ![
            "--continue", "--abort", "--skip", "--quit", "--onto", "--keep-base", "--autostash",
            "--no-autostash", "--quiet", "-q", "--verbose", "-v", "--stat", "--no-stat",
        ].contains(&head(arg))),
        "bisect" => first_word_refused(&["start", "bad", "good", "new", "old", "skip", "reset", "log", "terms"]),
        "submodule" => first_word_refused(&["status", "summary"]),
        "remote" => first_word_refused(&["show", "get-url"]),
        "reflog" => first_word_refused(&["show"]),
        "fetch" | "pull" => args.iter().any(|arg| abbreviates(arg, "--upload-pack")),
        "ls-remote" => args.iter().any(|arg| abbreviates(arg, "--upload-pack") || abbreviates(arg, "--exec")),
        "grep" => args.iter().any(|arg| abbreviates(arg, "--open-files-in-pager")
            || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('O'))),
        _ => false,
    }
}

fn head(argument: &str) -> &str { argument.split_once('=').map_or(argument, |(head, _)| head) }

fn abbreviates(argument: &str, option: &str) -> bool {
    let head = head(argument).to_lowercase();
    head.len() > 2 && option.starts_with(&head)
}

fn new_branch_form(args: &[String], flag: &str) -> bool {
    matches!(args.len(), 2 | 3) && args[0] == flag && args[1..].iter().all(|arg| !arg.starts_with('-'))
}

fn names_files<'a>(mut paths: impl Iterator<Item = &'a String>) -> bool {
    let file = |path: &String| {
        let last = path.rsplit(['\\', '/']).next().unwrap_or_default();
        !path.starts_with(':') && !path.contains(['*', '?', '[']) && last.contains('.') && !last.trim_matches('.').is_empty()
    };
    paths.next().is_some_and(|path| file(path) && paths.all(file))
}

fn branch_keeps_refs(args: &[String]) -> bool {
    const LIST: &[&str] = &["--list", "-l"];
    const OPTIONS: &[&str] = &["-a", "--all", "-r", "--remotes", "-v", "-vv", "--verbose", "--show-current"];
    let (flags, words): (Vec<_>, Vec<_>) = args.iter().map(String::as_str).partition(|arg| arg.starts_with('-'));
    flags.iter().all(|arg| OPTIONS.contains(arg) || LIST.contains(arg)) && if flags.is_empty() {
        words.len() <= 2
    } else {
        words.is_empty() || flags.iter().any(|arg| LIST.contains(arg))
    }
}

fn config_only_reads(args: &[String]) -> bool {
    const READ: &[&str] = &["--get", "--get-all", "--get-regexp", "--list", "-l"];
    const MODIFIERS: &[&str] = &["--local", "--global", "--system", "--worktree", "--show-origin", "--show-scope",
        "--name-only", "--null", "-z", "--includes", "--no-includes"];
    let (flags, words): (Vec<_>, Vec<_>) = args.iter().map(String::as_str).partition(|arg| arg.starts_with('-'));
    if !flags.iter().all(|flag| READ.contains(flag) || MODIFIERS.contains(flag)) {
        return false;
    }
    if matches!(words.first(), Some(&("get" | "list"))) {
        return true;
    }
    if flags.iter().any(|flag| READ.contains(flag)) {
        return words.iter().all(|word| !matches!(*word, "set" | "unset" | "edit" | "rename-section" | "remove-section"));
    }
    words.len() == 1 && words[0].contains('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> { values.iter().map(|value| (*value).to_owned()).collect() }

    #[test]
    fn classify_requires_full_root_and_reviews_even_version_queries() {
        let root = crate::broker_runner::tests::fixture();
        let read_only = crate::broker_runner::tests::fixture();
        let root_path = root.to_str().unwrap();
        let read_path = read_only.to_str().unwrap();
        let policy = BrokerPolicy::new(CommandRoots::from_paths(&[root_path.into()], &[read_path.into()]).unwrap());
        let decision = |name: &str, arguments, cwd: &str| {
            let executable = root.join(name).to_str().unwrap().to_owned();
            policy.classify(&LaunchCommand::new(executable, args(arguments), cwd.into(), 5.0, 8192,
                "11111111111111111111111111111111".into()).unwrap())
        };
        assert_eq!(decision("tool.exe", &["--version"], root_path), Decision::Review);
        let lexical = LaunchCommand::new(r"Z:\Synthetic\Tool.exe".into(), args(&["--version"]),
            root_path.into(), 5.0, 8192, "11111111111111111111111111111111".into()).unwrap();
        assert_eq!(policy.classify(&lexical), Decision::Review);
        assert_eq!(decision("tool.exe", &["-V"], read_path), Decision::Deny);
        assert_eq!(decision("git.exe", &["push", "origin", "HEAD:refs/heads/work"], root_path), Decision::Review);
        assert_eq!(decision("git.exe", &["push", "origin", "HEAD:refs/heads/Main"], root_path), Decision::Deny);
        for executable in ["SUDO.exe", "su.exe", "runAs.exe", "PSEXEC.exe"] {
            assert_eq!(decision(executable, &[], root_path), Decision::Deny);
        }
        assert_eq!(decision("tool.exe", &["rUnAs"], root_path), Decision::Deny);
    }

    #[test]
    fn frozen_git_form_vectors_cover_each_refusal_rule() {
        for (name, argv, denied) in [
            ("git-push", vec![], true), ("bash", vec!["GIT.exe", "push"], true),
            ("cmd", vec!["gitman", "push"], false), ("pwsh", vec!["push", "git"], false),
            ("git", vec!["--version"], false), ("git", vec!["--git-dir=dummy", "status"], true),
            ("git", vec!["-c", "core.quotePath=true", "status"], false),
            ("git", vec!["-c", "core.hooksPath=elsewhere", "status"], true),
            ("git", vec!["--no-pager", "push", "origin", "HEAD:refs/heads/work"], true),
            ("git", vec!["push", "origin", "+HEAD:refs/heads/work"], true),
            ("git", vec!["push", "other", "HEAD:refs/heads/work"], true),
            ("git", vec!["push", "origin", "HEAD:refs/heads/MASTER"], true),
            ("git", vec!["push", "origin", "work+tag:refs/heads/work"], false),
            ("git", vec!["unrecognized"], true), ("git", vec!["status", "--ou=tmp"], true),
            ("git", vec!["checkout", "-b", "work"], false), ("git", vec!["checkout", "--", "a.txt"], true),
            ("git", vec!["switch", "work"], false), ("git", vec!["switch", "--detach", "work"], true),
            ("git", vec!["stash", "show"], false), ("git", vec!["stash", "pop"], true),
            ("git", vec!["clean", "-n", "-d"], false), ("git", vec!["clean", "-nd"], true),
            ("git", vec!["rm", "--quiet", "--", "a.txt"], false), ("git", vec!["rm", "--", "dir"], true),
            ("git", vec!["add", "--", "a.txt"], false), ("git", vec!["add", "--", "*.txt"], true),
            ("git", vec!["apply", "--check", "patch.diff"], false), ("git", vec!["apply", "patch.diff"], true),
            ("git", vec!["mv", "--dry-run", "a", "b"], false), ("git", vec!["mv", "-f", "a", "b"], true),
            ("git", vec!["commit", "-m", "msg", "--", "a.txt"], false), ("git", vec!["commit", "-m", "msg"], true),
            ("git", vec!["branch", "--list", "work*"], false), ("git", vec!["branch", "-D", "work"], true),
            ("git", vec!["config", "--local", "--get", "user.name"], false),
            ("git", vec!["config", "--global", "user.name", "dummy"], true),
            ("git", vec!["rebase", "--onto=next", "work"], false), ("git", vec!["rebase", "--exec=dummy"], true),
            ("git", vec!["bisect", "log"], false), ("git", vec!["bisect", "run"], true),
            ("git", vec!["submodule", "status"], false), ("git", vec!["submodule", "add"], true),
            ("git", vec!["remote", "get-url"], false), ("git", vec!["remote", "set-url"], true),
            ("git", vec!["reflog", "show"], false), ("git", vec!["reflog", "expire"], true),
            ("git", vec!["fetch", "--upload=dummy"], true), ("git", vec!["pull", "origin"], false),
            ("git", vec!["ls-remote", "--ex=dummy"], true), ("git", vec!["grep", "-iO"], true),
            ("git", vec!["grep", "--open-files=dummy"], true), ("git", vec!["grep", "--", "dummy"], false),
        ] {
            assert_eq!(push_refused(name, &args(&argv)), denied, "synthetic Git vector {argv:?}");
        }
    }
}
