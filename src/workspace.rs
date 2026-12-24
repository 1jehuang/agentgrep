use crate::exclusions::Exclusions;
use ignore::WalkBuilder;
use ignore::overrides::{Override, OverrideBuilder};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct SearchScope<'a> {
    pub root: &'a Path,
    pub file_type: Option<&'a str>,
    pub glob: Option<&'a str>,
    pub hidden: bool,
    pub no_ignore: bool,
    /// Follow symlinks during the walk. Defaults to true at call sites to
    /// match the rg fast path (--follow); set false via --no-follow as a
    /// guardrail when a symlink points at a huge external tree.
    pub follow: bool,
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub path: PathBuf,
    /// Lossy relative path used for matching, scoring, and role inference.
    pub relative_path: String,
    /// Raw bytes of the relative path when it is not valid UTF-8 (Unix only).
    /// `None` for ordinary UTF-8 paths.
    pub relative_raw: Option<Vec<u8>>,
}

impl FileEntry {
    /// Display path that is unique per file: the lossy relative path, plus a
    /// stable suffix derived from the native bytes when the name is not
    /// valid UTF-8 (see [`disambiguate_display_path`]).
    pub fn display_path(&self) -> String {
        disambiguate_display_path(&self.relative_path, self.relative_raw.as_deref())
    }

    /// Full hex encoding of the raw relative path bytes for JSON consumers,
    /// present only when the path is not valid UTF-8.
    pub fn path_bytes_hex(&self) -> Option<String> {
        self.relative_raw.as_deref().map(path_bytes_hex)
    }
}

#[derive(Debug, Clone)]
pub struct TextFile {
    pub path: PathBuf,
    /// Lossy relative path used for matching, scoring, and role inference.
    pub relative_path: String,
    /// Raw bytes of the relative path when it is not valid UTF-8 (Unix only).
    pub relative_raw: Option<Vec<u8>>,
    pub text: String,
}

impl TextFile {
    /// See [`FileEntry::display_path`].
    pub fn display_path(&self) -> String {
        disambiguate_display_path(&self.relative_path, self.relative_raw.as_deref())
    }

    /// See [`FileEntry::path_bytes_hex`].
    pub fn path_bytes_hex(&self) -> Option<String> {
        self.relative_raw.as_deref().map(path_bytes_hex)
    }
}

fn directory_walk(
    scope: &SearchScope<'_>,
    rg_glob: Option<&str>,
) -> Result<(WalkBuilder, Exclusions), String> {
    let exclusions = Exclusions::for_directory(scope.root)?;
    let mut builder = WalkBuilder::new(scope.root);
    // Use the same ordered -g rules as rg. In particular a positive glob may
    // select hidden files, but must never re-include state or log files.
    let mut overrides = OverrideBuilder::new(scope.root);
    for glob in rg_glob
        .into_iter()
        .chain(exclusions.globs.iter().map(String::as_str))
    {
        overrides.add(glob).map_err(|e| e.to_string())?;
    }
    builder.overrides(overrides.build().map_err(|e| e.to_string())?);
    builder.hidden(!scope.hidden);
    // Follow symlinks so directly-symlinked files and symlinked directories are
    // searched, matching the rg fast path (which passes --follow). The ignore
    // crate detects symlink loops when following, and broken symlinks simply
    // fail the `is_file` check below and are skipped. Tradeoff: content outside
    // the root becomes searchable through links, and hardlink-style duplicates
    // can appear under both their real and linked paths.
    builder.follow_links(scope.follow);
    if scope.no_ignore {
        builder.git_ignore(false);
        builder.git_global(false);
        builder.git_exclude(false);
        builder.ignore(false);
    } else {
        // ripgrep honors `.rgignore` files by default, but the ignore crate
        // only knows about `.ignore`/`.gitignore`. Register `.rgignore` as a
        // custom ignore file so the native fallback matches the rg fast path.
        builder.add_custom_ignore_filename(".rgignore");
    }

    Ok((builder, exclusions))
}

/// rg's --follow matches globs against the *alias*, not its target. Inspect
/// names only, with a separate traversal budget even for no-match searches.
/// If a link would cross into state, use the pruning native walker instead.
pub(crate) fn can_use_rg(scope: &SearchScope<'_>) -> Result<bool, String> {
    if scope.root.is_file() {
        return Ok(false);
    }
    let (builder, exclusions) = directory_walk(scope, scope.glob)?;
    for entry in builder.build() {
        crate::control::charge("walk entries", 1)?;
        if scope.follow
            && let Ok(entry) = entry
            && !exclusions.allow_entry(&entry)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn collect_file_entries(scope: &SearchScope<'_>) -> Vec<FileEntry> {
    collect_entries(scope, None)
}

pub(crate) fn collect_entries(scope: &SearchScope<'_>, max_size: Option<u64>) -> Vec<FileEntry> {
    let explicit_file = scope.root.is_file();
    let (base, builder) = if explicit_file {
        // Direct file access must never enumerate a parent directory or
        // interpret the file's name as a glob. Normal read limits still apply.
        let mut builder = WalkBuilder::new(scope.root);
        builder.max_depth(Some(0));
        (scope.root.parent().unwrap_or(scope.root), builder)
    } else {
        let Ok((mut builder, exclusions)) =
            directory_walk(scope, None).map_err(crate::control::fail)
        else {
            return Vec::new();
        };
        if scope.follow {
            builder.filter_entry(move |entry| exclusions.allow_entry(entry));
        }
        (scope.root, builder)
    };
    let file_type = scope.file_type.map(normalize_file_type);
    let glob = scope.glob.and_then(|g| build_glob(base, g));
    let mut files = Vec::new();

    for entry in builder.build() {
        if crate::control::charge("entries", 1).is_err() {
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        // Without --follow, rg skips symlinked files entirely (the walker
        // yields the symlink entry, but `is_file()` stats through it). Skip
        // them here too so the native path stays in parity.
        if !explicit_file && !scope.follow && entry.path_is_symlink() {
            continue;
        }
        let Ok(metadata) = path.metadata() else {
            continue;
        };
        if !metadata.is_file()
            || (!explicit_file && max_size.is_some_and(|max| metadata.len() > max))
        {
            continue;
        }
        if let Some(expected_ext) = file_type.as_deref()
            && path.extension().and_then(|s| s.to_str()) != Some(expected_ext)
        {
            continue;
        }
        if let Some(glob) = &glob
            && glob.matched(path, false).is_ignore()
        {
            continue;
        }
        let relative_path = normalize_display_path(base, path);

        let relative_raw = relative_raw_bytes(base, path);
        files.push(FileEntry {
            path: path.to_path_buf(),
            relative_path,
            relative_raw,
        });
    }

    // Sort by native path bytes so result ordering (including tie-breaks
    // between names whose lossy display strings collide) is deterministic and
    // portable instead of leaking filesystem readdir order.
    files.sort_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));

    files
}

pub fn read_text_file(path: &Path) -> Option<String> {
    crate::control::checkpoint().ok()?;
    let limits = crate::control::limits();
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = options.open(path).ok()?;
    // Do not read devices, FIFOs or sockets. The bounded chunk loop also
    // handles files growing after metadata was checked.
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    if metadata.len() > limits.max_file_bytes as u64 {
        crate::control::fail(format!(
            "search resource limit exceeded: file bytes (limit {})",
            limits.max_file_bytes
        ));
        return None;
    }
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        crate::control::checkpoint().ok()?;
        let n = file.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        if n > limits.max_file_bytes.saturating_sub(bytes.len()) {
            crate::control::fail(format!(
                "search resource limit exceeded: file bytes (limit {})",
                limits.max_file_bytes
            ));
            return None;
        }
        crate::control::charge("read bytes", n).ok()?;
        bytes.extend_from_slice(&chunk[..n]);
    }
    if bytes.contains(&0) {
        return None;
    }
    for (index, line) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
        crate::control::checkpoint().ok()?;
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        if line.len() > limits.max_line_bytes || index >= limits.max_file_lines {
            crate::control::fail(format!(
                "search resource limit exceeded: file lines or line bytes (limits {} lines, {} bytes/line)",
                limits.max_file_lines, limits.max_line_bytes
            ));
            return None;
        }
    }

    match String::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(err) => Some(String::from_utf8_lossy(err.as_bytes()).into_owned()),
    }
}

pub fn collect_text_files(scope: &SearchScope<'_>) -> Vec<TextFile> {
    let mut files = Vec::new();

    for entry in collect_file_entries(scope) {
        if crate::control::checkpoint().is_err() {
            break;
        }
        let Some(text) = read_text_file(&entry.path) else {
            continue;
        };

        files.push(TextFile {
            path: entry.path,
            relative_path: entry.relative_path,
            relative_raw: entry.relative_raw,
            text,
        });
    }

    files
}

// Build the glob filter with the exact machinery ripgrep uses for `-g`:
// `ignore::overrides::Override`. This gives gitignore-style semantics
// (bare names match at any depth, `*` does not cross `/`, leading `/`
// anchors to the root, `!` negates) and matches on raw path bytes, so
// non-UTF-8 file names behave the same on the rg fast path and the
// native fallback.
fn build_glob(root: &Path, glob: &str) -> Option<Override> {
    let mut builder = OverrideBuilder::new(root);
    builder.add(glob).ok()?;
    builder.build().ok()
}

pub fn normalize_file_type(file_type: &str) -> String {
    match file_type {
        "rust" => "rs".to_string(),
        "javascript" => "js".to_string(),
        "typescript" => "ts".to_string(),
        other => other.trim_start_matches('.').to_string(),
    }
}

pub fn normalize_display_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// Raw bytes of the root-relative path when it is not valid UTF-8.
///
/// Returns `None` for ordinary UTF-8 paths (the common case) and on
/// non-Unix targets, where raw path bytes are not exposed.
pub fn relative_raw_bytes(root: &Path, path: &Path) -> Option<Vec<u8>> {
    let relative = path.strip_prefix(root).unwrap_or(path);
    if relative.to_str().is_some() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(relative.as_os_str().as_bytes().to_vec())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Hex encoding of raw path bytes, e.g. `61ff2e747874` for `b"a\xff.txt"`.
pub fn path_bytes_hex(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len() * 2);
    for byte in raw {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Make a lossy display path unique by appending a short stable suffix that
/// encodes, per U+FFFD slot in the display string (left to right), what the
/// underlying bytes are: the hex of the invalid byte run that lossy decoding
/// replaced, or `-` when the name literally contains U+FFFD. Examples:
///
/// - `b"a\xff.txt"`           -> `a\u{FFFD}.txt#b=ff`
/// - `b"a\xffb\xfe\xfd.txt"`  -> `a\u{FFFD}b\u{FFFD}\u{FFFD}.txt#b=ff.fe.fd`
/// - literal `a\u{FFFD}.txt`  -> `a\u{FFFD}.txt#b=-`
/// - `b"a\xff\xef\xbf\xbd.txt"` -> `a\u{FFFD}\u{FFFD}.txt#b=ff.-`
///
/// This mapping is injective: a suffix is appended exactly when the display
/// contains U+FFFD, tokens never contain `#`, so the appended suffix is the
/// text after the LAST `#b=` in the output, and replaying the tokens over the
/// U+FFFD slots reconstructs the original bytes exactly. Distinct native
/// names therefore always render differently, so consumers that dedup on the
/// displayed path cannot silently drop a file, and a real UTF-8 file whose
/// literal name mimics a disambiguated display cannot collide with it.
/// Names without U+FFFD are returned unchanged, and the suffix is a
/// display-level annotation only: internal opens always use the native
/// `PathBuf`/raw bytes.
pub fn disambiguate_display_path(lossy: &str, raw: Option<&[u8]>) -> String {
    let mut tokens: Vec<String> = Vec::new();
    let push_literals = |tokens: &mut Vec<String>, valid: &str| {
        for ch in valid.chars() {
            if ch == '\u{FFFD}' {
                tokens.push("-".to_string());
            }
        }
    };
    match raw {
        Some(raw) if std::str::from_utf8(raw).is_err() => {
            // Walk the raw bytes, interleaving literal-U+FFFD tokens from the
            // valid chunks with hex tokens for the invalid runs, in display
            // order.
            let mut cursor = raw;
            loop {
                match std::str::from_utf8(cursor) {
                    Ok(valid) => {
                        push_literals(&mut tokens, valid);
                        break;
                    }
                    Err(err) => {
                        let valid_up_to = err.valid_up_to();
                        let valid = std::str::from_utf8(&cursor[..valid_up_to])
                            .expect("prefix up to valid_up_to is valid UTF-8");
                        push_literals(&mut tokens, valid);
                        let invalid_len = err.error_len().unwrap_or(cursor.len() - valid_up_to);
                        tokens.push(path_bytes_hex(
                            &cursor[valid_up_to..valid_up_to + invalid_len],
                        ));
                        cursor = &cursor[valid_up_to + invalid_len..];
                    }
                }
            }
        }
        // Valid UTF-8 (or no raw bytes supplied): the name may still
        // literally contain U+FFFD, which must be marked so it cannot
        // impersonate a lossy-decoded name (or vice versa).
        _ => push_literals(&mut tokens, lossy),
    }
    if tokens.is_empty() {
        return lossy.to_string();
    }
    format!("{lossy}#b={}", tokens.join("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disambiguate_keeps_utf8_paths_unchanged() {
        assert_eq!(disambiguate_display_path("src/app.rs", None), "src/app.rs");
        // Raw bytes that are valid UTF-8 also produce no suffix.
        assert_eq!(
            disambiguate_display_path("src/app.rs", Some(b"src/app.rs")),
            "src/app.rs"
        );
    }

    #[test]
    fn disambiguate_appends_stable_hex_suffix_for_invalid_bytes() {
        assert_eq!(
            disambiguate_display_path("a\u{FFFD}.txt", Some(b"a\xff.txt")),
            "a\u{FFFD}.txt#b=ff"
        );
        assert_eq!(
            disambiguate_display_path("a\u{FFFD}.txt", Some(b"a\xfe.txt")),
            "a\u{FFFD}.txt#b=fe"
        );
        // Multiple invalid runs are joined with '.'.
        assert_eq!(
            disambiguate_display_path(
                "a\u{FFFD}b\u{FFFD}\u{FFFD}.txt",
                Some(b"a\xffb\xfe\xfd.txt")
            ),
            "a\u{FFFD}b\u{FFFD}\u{FFFD}.txt#b=ff.fe.fd"
        );
    }

    #[test]
    fn path_bytes_hex_encodes_all_bytes() {
        assert_eq!(path_bytes_hex(b"a\xff.txt"), "61ff2e747874");
    }

    #[cfg(unix)]
    #[test]
    fn relative_raw_bytes_only_set_for_non_utf8_names() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let root = Path::new("/root");
        assert_eq!(relative_raw_bytes(root, Path::new("/root/a.txt")), None);
        let bad = Path::new("/root").join(OsStr::from_bytes(b"a\xff.txt"));
        assert_eq!(
            relative_raw_bytes(root, &bad).as_deref(),
            Some(b"a\xff.txt".as_slice())
        );
    }

    #[cfg(unix)]
    #[test]
    fn collect_file_entries_sorted_by_native_bytes_regardless_of_creation_order() {
        use std::ffi::OsStr;
        use std::fs;
        use std::os::unix::ffi::OsStrExt;
        use tempfile::tempdir;

        let names: [&[u8]; 4] = [b"a\xff.rs", b"a\xfe.rs", b"zz.rs", b"aa.rs"];

        let make_corpus = |order: &[&[u8]]| {
            let dir = tempdir().unwrap();
            for name in order {
                fs::write(dir.path().join(OsStr::from_bytes(name)), "fn x() {}\n").unwrap();
            }
            dir
        };

        let forward = make_corpus(&names);
        let reversed_names: Vec<&[u8]> = names.iter().rev().copied().collect();
        let backward = make_corpus(&reversed_names);

        let display = |root: &Path| {
            let scope = SearchScope {
                root,
                file_type: None,
                glob: None,
                hidden: false,
                no_ignore: true,
                follow: true,
            };
            collect_file_entries(&scope)
                .iter()
                .map(FileEntry::display_path)
                .collect::<Vec<_>>()
        };

        // Native byte order: 'a'(0x61) < 0xfe < 0xff, so "aa.rs" sorts before
        // both collider names.
        let expected = vec![
            "aa.rs".to_string(),
            "a\u{FFFD}.rs#b=fe".to_string(),
            "a\u{FFFD}.rs#b=ff".to_string(),
            "zz.rs".to_string(),
        ];
        assert_eq!(display(forward.path()), expected);
        assert_eq!(
            display(backward.path()),
            expected,
            "entry order must not depend on filesystem creation/readdir order"
        );
    }

    #[cfg(unix)]
    #[test]
    fn glob_and_type_filters_match_raw_bytes_not_lossy_display() {
        use std::ffi::OsStr;
        use std::fs;
        use std::os::unix::ffi::OsStrExt;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        for name in [
            b"a\xff.txt".as_slice(),
            b"a\xfe.txt",
            b"c\xff.rs",
            b"plain.txt",
            b"plain.rs",
        ] {
            fs::write(dir.path().join(OsStr::from_bytes(name)), "x\n").unwrap();
        }

        let collect = |glob: Option<&str>, file_type: Option<&str>| {
            let scope = SearchScope {
                root: dir.path(),
                file_type,
                glob,
                hidden: false,
                no_ignore: true,
                follow: false,
            };
            collect_file_entries(&scope)
                .iter()
                .map(FileEntry::display_path)
                .collect::<Vec<_>>()
        };

        // Extension globs and --type must include non-UTF-8 names, matching
        // the raw bytes exactly as the rg fast path does.
        assert_eq!(
            collect(Some("*.txt"), None),
            vec![
                "a\u{FFFD}.txt#b=fe".to_string(),
                "a\u{FFFD}.txt#b=ff".to_string(),
                "plain.txt".to_string(),
            ]
        );
        assert_eq!(
            collect(None, Some("rs")),
            vec!["c\u{FFFD}.rs#b=ff".to_string(), "plain.rs".to_string()]
        );
        // `?` matches a single byte-run on raw paths (rg semantics), so it
        // matches the single invalid byte; a literal U+FFFD glob must NOT
        // match because the raw name contains 0xff, not the replacement char.
        assert_eq!(
            collect(Some("a?.txt"), None),
            vec![
                "a\u{FFFD}.txt#b=fe".to_string(),
                "a\u{FFFD}.txt#b=ff".to_string(),
            ]
        );
        assert_eq!(collect(Some("a\u{FFFD}.txt"), None), Vec::<String>::new());
        // The '#b=' display suffix is display-only and must never leak into
        // glob matching.
        assert_eq!(collect(Some("*ff"), None), Vec::<String>::new());
        assert_eq!(collect(Some("*#b=*"), None), Vec::<String>::new());
    }
}
