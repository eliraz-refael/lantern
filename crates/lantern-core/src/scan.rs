//! Walking lit folders to find the files an agent can describe.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{Match, WalkBuilder};

/// How much of a text file is checked for secrets and sent to the agent.
pub const TEXT_LIMIT: usize = 64 * 1024;

/// Larger images are left out rather than decoded.
const IMAGE_LIMIT: u64 = 50 * 1024 * 1024;

/// Folders that are never worth describing, besides hidden ones: installed dependencies.
const SKIPPED_DIRS: &[&str] = &[
    "node_modules",
    "bower_components",
    "vendor",
    "venv",
    "site-packages",
    "__pycache__",
];

/// Generated files that say nothing about what a folder is for.
const SKIPPED_FILES: &[&str] = &[
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lockb",
    "Cargo.lock",
    "poetry.lock",
    "Pipfile.lock",
    "Gemfile.lock",
    "composer.lock",
    "go.sum",
    "flake.lock",
];

/// Whether a file is generated or minified rather than written by someone.
fn is_generated(name: &str) -> bool {
    SKIPPED_FILES.contains(&name)
        || name.ends_with(".min.js")
        || name.ends_with(".min.css")
        || name.ends_with(".map")
}

const IMAGE_EXTENSIONS: &[&str] = &["bmp", "gif", "jpeg", "jpg", "png", "tif", "tiff", "webp"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    Image,
    Text,
}

impl FileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Text => "text",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "image" => Some(Self::Image),
            "text" => Some(Self::Text),
            _ => None,
        }
    }
}

/// A regular file seen while walking, before its content is looked at.
pub(crate) struct Seen {
    pub path: PathBuf,
    pub size: u64,
    pub modified: i64,
}

/// Collects the visible regular files under `root`, leaving out what `.gitignore` files ignore.
/// Those inside `root` count whether or not it's a repository; those above it count only up to
/// the root of the repository it's in (see [`parent_rules`]). Symlinks are skipped so a walk
/// never leaves the folder, and `other_roots` are left to their own walk. Paths that can't be
/// read, `root` or any below it, are added to `unreadable`, and so is a folder whose
/// `.gitignore` can't be read.
pub(crate) fn walk(
    root: &Path,
    other_roots: &[PathBuf],
    out: &mut Vec<Seen>,
    unreadable: &mut Vec<PathBuf>,
) {
    let Ok(parents) = parent_rules(root) else {
        // What the rules above `root` leave out is unknown, so nothing in it is sent for now.
        unreadable.push(root.to_owned());
        return;
    };
    let other_roots = other_roots.to_vec();
    let start = out.len();
    // Folders whose ignore rules couldn't be read: the files under them may be ones those rules
    // leave out, so none of them are sent until the rules can be read again.
    let mut held: Vec<PathBuf> = Vec::new();
    let walker = WalkBuilder::new(root)
        .hidden(true)
        .follow_links(false)
        .require_git(false)
        // Rules above `root` come from `parent_rules` instead.
        .parents(false)
        // Only `.gitignore` files (and a repository's own exclude file) count: not `.ignore`
        // files, nor the user's global excludes, which have nothing to do with this folder.
        .ignore(false)
        .git_global(false)
        .filter_entry(move |entry| {
            let name = entry.file_name().to_string_lossy();
            let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
            if is_ignored(&parents, entry.path(), is_dir) {
                false
            } else if is_dir {
                !SKIPPED_DIRS.contains(&name.as_ref())
                    && !other_roots.iter().any(|r| r == entry.path())
            } else {
                !is_generated(&name)
            }
        })
        .build();
    for entry in walker {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                unreadable.extend(error_path(&e).map(Path::to_owned));
                continue;
            }
        };
        // The walker drops errors reading ignore files, so look for them here.
        if entry.file_type().is_some_and(|t| t.is_dir()) && !rules_readable(entry.path()) {
            held.push(entry.path().to_owned());
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            unreadable.push(entry.into_path());
            continue;
        };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64);
        out.push(Seen {
            path: entry.into_path(),
            size: meta.len(),
            modified,
        });
    }
    if !held.is_empty() {
        let mine = out.split_off(start);
        out.extend(
            mine.into_iter()
                .filter(|s| !held.iter().any(|d| s.path.starts_with(d))),
        );
        unreadable.extend(held);
    }
}

/// The `.gitignore` rules from the folders above `root`, deepest first, up to the root of the
/// repository `root` is in, plus that repository's exclude file. Outside a repository there are
/// none, as git would apply none. There are none either when they ignore `root` itself: lighting
/// a folder says it's wanted, even one a home folder's dotfiles repository ignores whole.
/// Err if one of the files can't be read.
fn parent_rules(root: &Path) -> Result<Vec<Gitignore>, ignore::Error> {
    let Some(repo) = root.ancestors().find(|d| d.join(".git").exists()) else {
        return Ok(Vec::new());
    };
    let mut rules = Vec::new();
    for dir in root.ancestors().skip(1) {
        if !dir.starts_with(repo) {
            break;
        }
        rules.push(rules_in(dir, &dir.join(".gitignore"))?);
    }
    if rules.is_empty() {
        return Ok(rules);
    }
    rules.push(rules_in(
        repo,
        &repo.join(".git").join("info").join("exclude"),
    )?);
    let lit_is_ignored = root
        .ancestors()
        .take_while(|a| *a != repo)
        .any(|a| is_ignored(&rules, a, true));
    Ok(if lit_is_ignored { Vec::new() } else { rules })
}

/// The rules in `file`, relative to `base`; none if there's no such file.
fn rules_in(base: &Path, file: &Path) -> Result<Gitignore, ignore::Error> {
    if !file.is_file() {
        return Ok(Gitignore::empty());
    }
    let mut builder = GitignoreBuilder::new(base);
    if let Some(e) = builder.add(file)
        && ignore_file_unreadable(&e)
    {
        return Err(e);
    }
    // Bad patterns are left out, as git leaves them out.
    Ok(builder.build().unwrap_or_else(|_| Gitignore::empty()))
}

/// Whether the first of `rules` (deepest first) with something to say about `path` ignores it.
/// Only rules from folders above `path` apply to it.
fn is_ignored(rules: &[Gitignore], path: &Path, is_dir: bool) -> bool {
    for rule in rules {
        if path == rule.path() || !path.starts_with(rule.path()) {
            continue;
        }
        match rule.matched(path, is_dir) {
            Match::Ignore(_) => return true,
            Match::Whitelist(_) => return false,
            Match::None => {}
        }
    }
    false
}

/// Whether the ignore files in `dir` that exist can be read.
fn rules_readable(dir: &Path) -> bool {
    [
        dir.join(".gitignore"),
        dir.join(".git").join("info").join("exclude"),
    ]
    .iter()
    .all(|f| !f.is_file() || File::open(f).is_ok())
}

/// Whether an error says a `.gitignore` (or a repository's exclude file) couldn't be read,
/// so what it ignores is unknown. A line that isn't valid UTF-8 or a bad pattern doesn't count.
fn ignore_file_unreadable(e: &ignore::Error) -> bool {
    match e {
        ignore::Error::Partial(errs) => errs.iter().any(ignore_file_unreadable),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            ignore_file_unreadable(err)
        }
        ignore::Error::WithPath { path, err } => {
            (path.file_name() == Some(OsStr::new(".gitignore"))
                || path.ends_with(".git/info/exclude"))
                && err
                    .io_error()
                    .is_some_and(|e| e.kind() != io::ErrorKind::InvalidData)
        }
        _ => false,
    }
}

/// The path a walk error is about, if it names one.
fn error_path(e: &ignore::Error) -> Option<&Path> {
    match e {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            error_path(err)
        }
        _ => None,
    }
}

/// What kind of file this is, with the text an agent would see for text files, or None if an
/// agent can't read it yet (PDFs, archives, video...).
pub(crate) fn classify(path: &Path, size: u64) -> io::Result<Option<(FileKind, Option<String>)>> {
    let is_image = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| IMAGE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()));
    if is_image {
        return Ok((size <= IMAGE_LIMIT).then_some((FileKind::Image, None)));
    }
    Ok(read_text(path)?.map(|text| (FileKind::Text, Some(text))))
}

/// The first [`TEXT_LIMIT`] bytes of a file as text, or None if it looks binary.
pub fn read_text(path: &Path) -> io::Result<Option<String>> {
    let mut bytes = Vec::with_capacity(TEXT_LIMIT.min(8192));
    File::open(path)?
        .take(TEXT_LIMIT as u64)
        .read_to_end(&mut bytes)?;
    if bytes.contains(&0) {
        return Ok(None);
    }
    match std::str::from_utf8(&bytes) {
        Ok(text) => Ok(Some(text.to_owned())),
        // The limit can cut a character in half; anything else isn't UTF-8 text.
        Err(e) if e.error_len().is_none() => {
            bytes.truncate(e.valid_up_to());
            Ok(Some(String::from_utf8(bytes).expect("checked above")))
        }
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::tempdir;
    use std::fs;

    fn walked(root: &Path, others: &[PathBuf]) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut unreadable = Vec::new();
        walk(root, others, &mut out, &mut unreadable);
        assert!(unreadable.is_empty());
        let mut names: Vec<_> = out
            .iter()
            .map(|s| s.path.strip_prefix(root).unwrap().to_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn walk_skips_hidden_and_other_roots() {
        let dir = tempdir("walk");
        fs::create_dir_all(dir.join("a/.git")).unwrap();
        fs::create_dir_all(dir.join("b")).unwrap();
        fs::write(dir.join("a/one.txt"), "1").unwrap();
        fs::write(dir.join("a/package-lock.json"), "{}").unwrap();
        fs::create_dir_all(dir.join("a/node_modules/x")).unwrap();
        fs::write(dir.join("a/node_modules/x/index.js"), "x").unwrap();
        fs::write(dir.join("a/.git/config"), "x").unwrap();
        fs::write(dir.join(".hidden"), "x").unwrap();
        fs::write(dir.join("b/two.txt"), "2").unwrap();

        assert_eq!(
            walked(&dir, &[dir.join("b")]),
            vec![Path::new("a").join("one.txt")]
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn walk_leaves_out_what_gitignore_ignores() {
        let dir = tempdir("gitignore");
        let project = dir.join("project");
        fs::create_dir_all(dir.join(".git").join("info")).unwrap();
        fs::create_dir_all(project.join("build")).unwrap();
        fs::create_dir_all(project.join("src")).unwrap();
        // Rules above the lit folder count up to the repository's root, exclude file included.
        fs::write(dir.join(".gitignore"), "*.log\n").unwrap();
        fs::write(dir.join(".git/info/exclude"), "notes.tmp\n").unwrap();
        fs::write(project.join(".gitignore"), "build/\n").unwrap();
        fs::write(project.join("src/.gitignore"), "scratch.txt\n").unwrap();
        fs::write(project.join("build/out.txt"), "x").unwrap();
        fs::write(project.join("run.log"), "x").unwrap();
        fs::write(project.join("notes.tmp"), "x").unwrap();
        fs::write(project.join("src/scratch.txt"), "x").unwrap();
        fs::write(project.join("src/main.txt"), "x").unwrap();
        fs::write(project.join("README.md"), "x").unwrap();

        let src = Path::new("src");
        assert_eq!(
            walked(&project, &[]),
            vec![PathBuf::from("README.md"), src.join("main.txt")]
        );
        // The lit folder's own .gitignore files count outside a repository too, but the ones
        // above it don't: git wouldn't apply them.
        fs::remove_dir_all(dir.join(".git")).unwrap();
        assert_eq!(
            walked(&project, &[]),
            vec![
                PathBuf::from("README.md"),
                PathBuf::from("notes.tmp"),
                PathBuf::from("run.log"),
                src.join("main.txt"),
            ]
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_lit_folder_its_repository_ignores_is_walked_anyway() {
        // A home folder kept as a dotfiles repository that ignores everything but its dotfiles.
        let home = tempdir("dotfiles");
        let docs = home.join("Documents");
        fs::create_dir_all(home.join(".git")).unwrap();
        fs::create_dir_all(docs.join("taxes")).unwrap();
        fs::write(home.join(".gitignore"), "*\n!.bashrc\n").unwrap();
        fs::write(docs.join("taxes/2025.txt"), "x").unwrap();

        assert_eq!(
            walked(&docs, &[]),
            vec![Path::new("taxes").join("2025.txt")]
        );
        assert_eq!(
            walked(&docs.join("taxes"), &[]),
            vec![PathBuf::from("2025.txt")]
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_gitignore_holds_back_its_folder() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir("gitignore-unreadable");
        fs::create_dir_all(dir.join("private")).unwrap();
        fs::write(dir.join("readme.txt"), "x").unwrap();
        fs::write(dir.join("private/creds.txt"), "x").unwrap();
        let rules = dir.join("private/.gitignore");
        fs::write(&rules, "creds.txt\n").unwrap();
        fs::set_permissions(&rules, fs::Permissions::from_mode(0o000)).unwrap();

        let mut out = Vec::new();
        let mut unreadable = Vec::new();
        walk(&dir, &[], &mut out, &mut unreadable);
        fs::set_permissions(&rules, fs::Permissions::from_mode(0o644)).unwrap();
        let names: Vec<_> = out
            .iter()
            .map(|s| s.path.strip_prefix(&dir).unwrap())
            .collect();
        assert_eq!(names, vec![Path::new("readme.txt")]);
        assert_eq!(unreadable, vec![dir.join("private")]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn text_is_cut_on_a_character_boundary() {
        let dir = tempdir("text");
        let path = dir.join("long.txt");
        // "é" is two bytes, so the limit falls inside one.
        fs::write(&path, format!("a{}", "é".repeat(TEXT_LIMIT))).unwrap();
        let text = read_text(&path).unwrap().unwrap();
        assert_eq!(text.len(), TEXT_LIMIT - 1);
        fs::write(&path, b"\x00\x01binary").unwrap();
        assert_eq!(read_text(&path).unwrap(), None);
        fs::remove_dir_all(dir).unwrap();
    }
}
