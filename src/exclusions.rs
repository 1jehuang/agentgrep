//! Apply the same exclusions *before* descent in rg and the native walker.
//! These are independent of repository ignore files and positive user globs.
use crate::control;
use std::path::{Path, PathBuf};

pub(crate) struct Exclusions {
    pub globs: Vec<String>,
    homes: Vec<PathBuf>,
    root: PathBuf,
}

impl Exclusions {
    pub fn for_directory(root: &Path) -> Result<Self, String> {
        let mut exclusions = Self {
            globs: vec!["!.jcode/".into(), "!.codex/".into(), "!*.log".into()],
            homes: Vec::new(),
            root: root.canonicalize().unwrap_or_else(|_| root.to_owned()),
        };
        for dir in control::state_dirs().iter() {
            if let Ok(path) = dir.canonicalize() {
                exclusions.homes.push(path);
            }
        }

        // Neither rg nor ignore applies ignore rules to an explicit walk root.
        // Check both spellings so a symlink or `sessions/../` isn't a bypass.
        if exclusions.is_state_tree(root) || exclusions.is_state_tree(&exclusions.root) {
            return Err(format!(
                "refusing recursive search of agent state at {}; specify a single file instead",
                root.display()
            ));
        }
        for home in &exclusions.homes {
            if let Ok(relative) = home.strip_prefix(&exclusions.root) {
                // Anchor configured homes to this root. A literal directory like
                // `state[1]` must not hide an unrelated directory named `state1`.
                let relative = relative
                    .to_str()
                    .ok_or("non-UTF-8 agent state directory; narrow the search path")?;
                let relative = relative.replace(std::path::MAIN_SEPARATOR, "/");
                let escaped = globset::escape(&relative).replace('\\', "\\\\");
                exclusions.globs.push(format!("!/{escaped}/"));
            }
        }
        Ok(exclusions)
    }

    fn is_home(&self, dir: &Path) -> bool {
        matches!(
            dir.file_name().and_then(|s| s.to_str()),
            Some(".jcode" | ".codex")
        ) || self.homes.iter().any(|home| dir == home)
    }

    // A deliberately selected project/skills directory inside a home is fine.
    // Don't forbid workspaces merely because they're hosted below JCODE_HOME.
    fn is_state_tree(&self, path: &Path) -> bool {
        self.is_home(path)
            || path.ancestors().any(|dir| {
                matches!(
                    dir.file_name().and_then(|s| s.to_str()),
                    Some("log" | "logs" | "sessions" | "archived_sessions")
                ) && dir.parent().is_some_and(|parent| self.is_home(parent))
            })
    }

    pub fn allow_entry(&self, entry: &ignore::DirEntry) -> bool {
        // A link to a *parent* of a configured home defeats an anchored glob.
        // Canonicalize links and candidate home directories, not every file.
        let path = entry.path();
        if !entry.path_is_symlink() {
            return !entry.file_type().is_some_and(|ty| ty.is_dir())
                || !self
                    .homes
                    .iter()
                    .any(|home| home.file_name() == path.file_name())
                || path
                    .canonicalize()
                    .is_ok_and(|target| !self.is_home(&target));
        }
        path.canonicalize().is_ok_and(|target| {
            !self.is_state_tree(&target)
                && target.extension().is_none_or(|ext| ext != "log")
                && !target
                    .ancestors()
                    .take_while(|dir| *dir != self.root)
                    .any(|dir| self.is_home(dir))
        })
    }
}
