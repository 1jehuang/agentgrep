//! Exercise both full searches and the paths-only backend. Never change the
//! test runner's environment or scan a developer's real state directories.
use agentgrep::control::SearchLimits;
use std::fs;
use std::path::Path;
use std::process::Command;

fn run(root: &Path, args: &[&str], success: bool) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agentgrep"));
    command
        .current_dir(root)
        .env("JCODE_HOME", root.join("user data[1]"))
        .env("CODEX_HOME", root.join("custom-codex"))
        .args(args);
    let output = |cmd: &mut Command| {
        let result = cmd.output().expect("launch agentgrep");
        let stdout = String::from_utf8(result.stdout).unwrap();
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert_eq!(
            result.status.success(),
            success,
            "{args:?}: {stdout} {stderr}"
        );
        if success { stdout } else { stderr }
    };
    let actual = output(&mut command);
    if args[0] == "grep" {
        let native = output(command.env("PATH", root.join("no-rg")));
        assert_eq!(actual, native, "{args:?}");
    }
    actual
}

fn file(root: &Path, name: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "fn needle() {}\n").unwrap();
}

#[test]
fn positive_globs_and_hidden_searches_do_not_opt_in_to_state_or_logs() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for path in [
        ".jcode/logs/needle.jsonl",
        "nested/.codex/sessions/needle.rs",
        "user data[1]/needle.rs",
        "custom-codex/needle.rs",
        "output/needle.log",
        "user data1/logs/needle.rs",
    ] {
        file(root, path);
    }
    for mut args in [
        vec!["grep", "needle"],
        vec!["grep", "needle", "--paths-only"],
        vec!["find", "needle", "--paths-only"],
        vec![
            "trace",
            "subject:needle",
            "relation:defined",
            "--paths-only",
        ],
    ] {
        args.extend(["--hidden", "--no-ignore", "--glob", "**/*"]);
        let text = run(root, &args, true).replace('\\', "/");
        assert!(
            text.contains("user data1/logs/needle.rs"),
            "{args:?}: {text}"
        );
        assert_eq!(text.matches("needle.rs").count(), 1, "{args:?}: {text}");
        assert!(!text.contains(".log") && !text.contains(".jsonl"), "{text}");
    }
}

#[test]
fn directory_roots_are_checked_but_exact_paths_are_read_without_walking() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for dir in [
        ".jcode",
        ".codex/sessions",
        ".codex/log",
        "custom-codex/logs",
        "user data[1]",
    ] {
        let name = format!("{dir}/needle[1].rs");
        file(root, &name);
        for mode in ["grep", "find", "trace"] {
            let mut args = vec![mode, "--path", dir];
            if mode == "trace" {
                args.extend(["subject:needle", "relation:defined"]);
            } else {
                args.push("needle");
            }
            assert!(run(root, &args, false).contains("single file"));
            args[2] = &name;
            let text = run(root, &args, true);
            assert!(text.contains("needle[1].rs"), "{args:?}: {text}");
        }
    }
    file(root, ".jcode/logs/needle.log");
    assert!(
        run(
            root,
            &["grep", "needle", "--path", ".jcode/logs/needle.log"],
            true
        )
        .contains("needle.log")
    );
    file(root, ".jcode/skills/needle.rs");
    assert!(run(root, &["grep", "needle", "--path", ".jcode/skills"], true).contains("needle.rs"));
}

#[test]
fn recursive_grep_skips_oversized_inputs_before_reading_even_for_paths_only() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    file(root, "source.rs");
    file(root, "large.txt");
    fs::OpenOptions::new()
        .write(true)
        .open(root.join("large.txt"))
        .unwrap()
        .set_len(SearchLimits::default().max_file_bytes as u64 + 1)
        .unwrap();
    for args in [
        vec!["grep", "needle"],
        vec!["grep", "needle", "--paths-only"],
    ] {
        let text = run(root, &args, true);
        assert!(
            text.contains("source.rs") && !text.contains("large.txt"),
            "{text}"
        );
    }
    let error = run(root, &["grep", "needle", "--path", "large.txt"], false);
    assert!(error.contains("file bytes"), "{error}");
}

#[cfg(unix)]
#[test]
fn link_aliases_cannot_reintroduce_excluded_state() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    file(root, ".codex/sessions/secret.rs");
    file(root, ".jcode/top.rs");
    file(root, "custom-codex/top.rs");
    file(root, "debug.log");
    file(root, "apps/main.rs");
    symlink(".codex/sessions", root.join("linked")).unwrap();
    symlink(".jcode/top.rs", root.join("top.rs")).unwrap();
    symlink("custom-codex/top.rs", root.join("copy.rs")).unwrap();
    symlink("debug.log", root.join("output.txt")).unwrap();
    symlink("apps", root.join("code")).unwrap();
    let text = run(root, &["grep", "needle", "--paths-only"], true);
    assert_eq!(text.trim(), "apps/main.rs\ncode/main.rs");
    assert!(run(root, &["grep", "needle", "--path", "linked"], false).contains("single file"));
}

#[cfg(unix)]
#[test]
fn aliased_parent_of_a_configured_home_keeps_only_ordinary_sources() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    file(root, "shared/custom-codex/secret.rs");
    file(root, "shared/code.rs");
    fs::create_dir(root.join("workspace")).unwrap();
    std::os::unix::fs::symlink("shared/custom-codex", root.join("custom-codex")).unwrap();
    std::os::unix::fs::symlink("../shared", root.join("workspace/alias")).unwrap();
    let text = run(
        root,
        &["grep", "needle", "--path", "workspace", "--paths-only"],
        true,
    );
    assert_eq!(text.trim(), "alias/code.rs");
}
