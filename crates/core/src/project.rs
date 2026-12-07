use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    pub id: String,
    pub root: PathBuf,
}

const MARKERS: &[&str] = &[
    "Cargo.toml", "package.json", "pyproject.toml", "go.mod", "deno.json", "build.gradle", "build.gradle.kts",
    "pom.xml", "Gemfile", "composer.json", "project.godot", "CMakeLists.txt", "Makefile", ".magicbox",
];
// Compared ignoring case. The JetBrains IDEs and Android Studio each keep projects in a folder of their own in home.
const CODE_DIRS: &[&str] = &[
    "projects", "code", "src", "dev", "repos", "magicbox", "active", "developer", "arduino", "unreal projects",
    "pycharmprojects", "ideaprojects", "webstormprojects", "clionprojects", "golandprojects", "rustroverprojects",
    "phpstormprojects", "riderprojects", "rubymineprojects", "androidstudioprojects", "netbeansprojects",
];
const MAX_EDITOR_FOLDERS: usize = 512;
const DAY: f64 = 86400.0;
const FORGET_EDITOR_FOLDER_SECS: f64 = 30.0 * DAY;

pub fn project_of(path: &Path) -> Option<Project> {
    let open = |start: &Path| EDITOR.lock().ok().and_then(|e| opened_in_editor(start, e.open(unix_now())));
    project_in(path, dirs::home_dir().as_deref(), open)
}

/// `project_of` from git and project files alone, leaving out the folders editors have open.
pub fn project_from_files(path: &Path) -> Option<Project> {
    project_in(path, dirs::home_dir().as_deref(), |_| None)
}

// Git first, then a project marker file, then the deeper of a folder an editor has open and a folder right inside a code
// folder.
fn project_in(path: &Path, home: Option<&Path>, open: impl Fn(&Path) -> Option<Project>) -> Option<Project> {
    let start = if path.is_file() { path.parent()? } else { path };
    // A home folder kept in git (dotfiles) is no project, and the folders in it are as if it weren't.
    let Some(root) = start.ancestors().find(|a| a.join(".git").exists()).filter(|&r| home.is_none_or(|h| !same_path(r, h))) else {
        let plain = home.and_then(|h| folder_project(start, h));
        if let Some((p, true)) = plain {
            return Some(p);
        }
        let open = open(start);
        // Inside a folder the editor has open, a code folder's subfolder (mygame/src/utils) is part of it. It wins only when
        // the open folder is that code folder (~/Projects open, a project in it).
        let same = |a: &Path, b: &Path| under(a, b) && under(b, a);
        let plain = plain.map(|(p, _)| p).filter(|p| open.as_ref().is_none_or(|o| !under(&p.root, &o.root) || p.root.parent().is_some_and(|up| same(up, &o.root))));
        return open.into_iter().chain(plain).max_by_key(|p| p.root.components().count());
    };
    let id = git_config(root)
        .and_then(|c| fs::read_to_string(c).ok())
        .and_then(|c| origin_url(&c))
        .and_then(|u| normalize_remote(&u))
        .or_else(|| root.file_name().map(|n| n.to_string_lossy().into_owned()))?;
    Some(Project { id, root: root.to_path_buf() })
}

/// Tools that install as a git clone (nvm in ~/.nvm, Homebrew in /opt/homebrew, pyenv, asdf) are projects to git, and
/// every program they install sits inside one. A project the person works on is under home with no hidden folder on the way.
pub fn own_folder(root: &Path) -> bool {
    dirs::home_dir().is_some_and(|home| in_home(root, &home) || home.canonicalize().is_ok_and(|real| in_home(root, &real)))
}

pub(crate) fn strip_base<'a>(path: &'a Path, base: &Path) -> Option<&'a Path> {
    strip_base_in(path, base, cfg!(windows))
}

pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    strip_base(a, b).is_some_and(|rest| rest.as_os_str().is_empty())
}

fn norm_part(s: &str) -> String {
    let s = s.strip_prefix(r"\\?\").unwrap_or(s);
    if let Some(unc) = s.strip_prefix("UNC\\").or_else(|| s.strip_prefix("unc\\")) {
        format!(r"\\{}", unc.to_lowercase())
    } else {
        s.to_lowercase()
    }
}

fn strip_base_in<'a>(path: &'a Path, base: &Path, ignore_case: bool) -> Option<&'a Path> {
    let mut parts = path.components();
    for want in base.components() {
        let got = parts.next()?;
        let same = got == want
            || (ignore_case && norm_part(&got.as_os_str().to_string_lossy()) == norm_part(&want.as_os_str().to_string_lossy()));
        if !same {
            return None;
        }
    }
    Some(parts.as_path())
}

fn in_home(root: &Path, home: &Path) -> bool {
    strip_base(root, home).is_some_and(|rel| !rel.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')))
}

/// Where a tool keeps its own files: a hidden folder in home (plugins, version managers), the temp folders a runner like bunx
/// downloads into, the OS's install folders. A program that runs from there sits in a git checkout it never asked to be a project.
/// Real projects also live outside home (D:\code, /Volumes/USB, /mnt/data), so being outside home is not enough to call it a tool folder.
pub fn tool_folder(root: &Path) -> bool {
    let mut homes = Vec::new();
    let temp = std::env::temp_dir();
    let mut roots: Vec<PathBuf> = temp.canonicalize().into_iter().collect();
    roots.push(temp);
    if let Some(home) = dirs::home_dir() {
        homes.extend(home.canonicalize());
        homes.push(home);
    }
    #[cfg(windows)]
    {
        roots.extend(homes.iter().map(|h| h.join("AppData")));
        roots.extend(["ProgramFiles", "ProgramFiles(x86)"].iter().filter_map(|v| std::env::var_os(v)).map(PathBuf::from));
    }
    #[cfg(unix)]
    roots.extend(
        ["/tmp", "/var/tmp", "/private/tmp", "/private/var/folders", "/opt", "/usr", "/Library", "/System", "/nix", "/snap"].map(PathBuf::from),
    );
    tool_folder_in(root, &homes, &roots)
}

fn tool_folder_in(root: &Path, homes: &[PathBuf], roots: &[PathBuf]) -> bool {
    homes.iter().any(|h| strip_base(root, h).is_some() && !in_home(root, h)) || roots.iter().any(|b| under(root, b))
}

fn under(root: &Path, base: &Path) -> bool {
    if cfg!(windows) {
        Path::new(&root.to_string_lossy().to_lowercase()).starts_with(base.to_string_lossy().to_lowercase())
    } else {
        root.starts_with(base)
    }
}

pub fn git_config(root: &Path) -> Option<PathBuf> {
    let dot = root.join(".git");
    if dot.is_dir() {
        return Some(dot.join("config"));
    }
    let text = fs::read_to_string(&dot).ok()?;
    let gitdir = root.join(text.trim().strip_prefix("gitdir:")?.trim());
    match fs::read_to_string(gitdir.join("commondir")) {
        Ok(c) => Some(gitdir.join(c.trim()).join("config")),
        Err(_) => Some(gitdir.join("config")),
    }
}

// No git: the topmost folder under home with a project marker file (true), else the direct child of a code folder like
// ~/Projects (false).
fn folder_project(start: &Path, home: &Path) -> Option<(Project, bool)> {
    let rel = strip_base(start, home)?;
    if rel.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')) {
        return None;
    }
    let apps = app_files(rel, cfg!(target_os = "macos"));
    let mut cur = home.to_path_buf();
    let mut fallback = None;
    let mut parent_is_code_dir = false;
    for comp in rel.components() {
        cur.push(comp);
        let name = comp.as_os_str().to_string_lossy();
        if MARKERS.iter().any(|m| cur.join(m).exists()) {
            return Some((Project { id: name.into_owned(), root: cur }, true));
        }
        if parent_is_code_dir && fallback.is_none() {
            fallback = Some(Project { id: name.to_string(), root: cur.clone() });
        }
        parent_is_code_dir = !apps && code_dir(&name);
    }
    fallback.map(|p| (p, false))
}

// Apps keep their own files in AppData (VS Code's settings are in AppData\Roaming\Code) and on macOS in ~/Library (Xcode
// builds into ~/Library/Developer), so no code folder there holds projects. iCloud Drive and the synced folders in
// ~/Library are the person's own.
fn app_files(rel: &Path, macos: bool) -> bool {
    let mut parts = rel.components().map(|c| c.as_os_str().to_string_lossy());
    match parts.next() {
        Some(first) if first.eq_ignore_ascii_case("AppData") => true,
        Some(first) if macos && first == "Library" => !matches!(parts.next().as_deref(), Some("Mobile Documents" | "CloudStorage")),
        _ => false,
    }
}

fn code_dir(name: &str) -> bool {
    CODE_DIRS.iter().any(|d| d.eq_ignore_ascii_case(name))
}

// The deepest folder an editor has open that holds `start`: WakaTime names a project with no git after it.
fn opened_in_editor<'a>(start: &Path, open: impl IntoIterator<Item = &'a PathBuf>) -> Option<Project> {
    let root = open.into_iter().filter(|f| under(start, f)).max_by_key(|f| f.components().count())?;
    Some(Project { id: root.file_name()?.to_string_lossy().into_owned(), root: root.clone() })
}

/// The folders people have open in their editors, as the WakaTime plugins report them, with when each was last seen (to the
/// day), kept on disk so the projects they name outlast a restart. One not seen for 30 days is forgotten.
struct EditorFolders {
    path: Option<PathBuf>,
    seen: Vec<(PathBuf, f64)>,
    changed: bool,
}

impl EditorFolders {
    fn open(&self, now: f64) -> impl Iterator<Item = &PathBuf> {
        self.seen.iter().filter(move |(_, at)| now - at < FORGET_EDITOR_FOLDER_SECS).map(|(f, _)| f)
    }
}

static EDITOR: Mutex<EditorFolders> = Mutex::new(EditorFolders { path: None, seen: Vec::new(), changed: false });
static EDITOR_VERSION: AtomicU64 = AtomicU64::new(0);

/// Changes when a folder is added, so a project looked up before it can be looked up again.
pub fn editor_folders_version() -> u64 {
    EDITOR_VERSION.load(Ordering::Relaxed)
}

fn unix_now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// In kairosd's data folder.
pub const EDITOR_FOLDERS_FILE: &str = "editor-folders.json";

pub fn load_editor_folders(path: PathBuf) {
    let mut seen: Vec<(PathBuf, f64)> = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let now = unix_now();
    seen.retain(|(_, at)| now - at < FORGET_EDITOR_FOLDER_SECS);
    if let Ok(mut e) = EDITOR.lock() {
        *e = EditorFolders { path: Some(path), seen, changed: false };
        EDITOR_VERSION.fetch_add(1, Ordering::Relaxed);
    }
}

// Every project lookup takes the lock, so the file is written after it's let go.
pub fn save_editor_folders() {
    let (path, text) = {
        let Ok(mut e) = EDITOR.lock() else { return };
        let (Some(path), true) = (e.path.clone(), e.changed) else { return };
        let now = unix_now();
        e.seen.retain(|(_, at)| now - at < FORGET_EDITOR_FOLDER_SECS);
        let Ok(text) = serde_json::to_string(&e.seen) else { return };
        e.changed = false;
        (path, text)
    };
    let tmp = path.with_extension("json.tmp");
    if !(fs::write(&tmp, text).is_ok() && fs::rename(&tmp, &path).is_ok()) {
        if let Ok(mut e) = EDITOR.lock() {
            e.changed = true;
        }
    }
}

/// Notes a folder an editor has open. Home, the folders above it, Documents, Desktop and Downloads hold many projects,
/// and tool folders hold none, so opening one of them names no project.
pub fn note_editor_folder(folder: &Path) {
    let now = unix_now();
    if let Ok(mut guard) = EDITOR.lock() {
        let e = &mut *guard;
        if let Some((_, at)) = e.seen.iter_mut().find(|(f, _)| f == folder) {
            if now - *at >= DAY {
                *at = now;
                e.changed = true;
            }
            return;
        }
    }
    if !folder.join(".git").exists() && one_project(folder, &holders()) && !tool_folder(folder) {
        remember(folder, now);
    }
}

fn remember(folder: &Path, now: f64) {
    let Ok(mut e) = EDITOR.lock() else { return };
    if e.seen.iter().any(|(f, _)| f == folder) {
        return;
    }
    e.seen.push((folder.to_path_buf(), now));
    if e.seen.len() > MAX_EDITOR_FOLDERS {
        if let Some(oldest) = e.seen.iter().enumerate().min_by(|a, b| a.1 .1.total_cmp(&b.1 .1)).map(|(i, _)| i) {
            e.seen.remove(oldest);
        }
    }
    e.changed = true;
    EDITOR_VERSION.fetch_add(1, Ordering::Relaxed);
}

// Linux knows Documents and the rest only when its user-dirs file names them, and Windows may move them to OneDrive. Synced
// folders hold many projects too; Windows names the OneDrive ones in its environment.
fn holders() -> Vec<PathBuf> {
    let home = dirs::home_dir();
    let named = HOLDER_NAMES.iter().filter_map(|d| Some(home.as_ref()?.join(d)));
    let onedrive = ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"].into_iter().filter(|_| cfg!(windows)).filter_map(std::env::var_os);
    [home.clone(), dirs::document_dir(), dirs::desktop_dir(), dirs::download_dir()]
        .into_iter()
        .flatten()
        .chain(named)
        .chain(onedrive.map(PathBuf::from).filter(|p| p.is_absolute()))
        .collect()
}

const HOLDER_NAMES: &[&str] = &["Documents", "Desktop", "Downloads", "OneDrive", "Dropbox", "Google Drive"];

fn one_project(folder: &Path, holders: &[PathBuf]) -> bool {
    folder.file_name().is_some() && !holders.iter().any(|h| under(h, folder))
}

/// For a file an agent changed in a folder with no project: the folder right inside home, Documents, Desktop, Downloads or
/// a synced folder that holds it, the way a folder right inside ~/Projects is one. None for a file directly in one of them or in a hidden
/// or tool folder.
pub fn loose_project(dir: &Path) -> Option<Project> {
    let root = loose_root(dir, &holders())?;
    if tool_folder(&root) || (cfg!(target_os = "macos") && root.file_name()? == "Library") {
        return None;
    }
    Some(Project { id: root.file_name()?.to_string_lossy().into_owned(), root })
}

fn loose_root(dir: &Path, holders: &[PathBuf]) -> Option<PathBuf> {
    let holder = holders.iter().filter(|h| under(dir, h)).max_by_key(|h| h.components().count())?;
    let depth = holder.components().count() + 1;
    if dir.components().count() < depth {
        return None;
    }
    let root: PathBuf = dir.components().take(depth).collect();
    (!root.file_name()?.to_string_lossy().starts_with('.')).then_some(root)
}

pub fn origin_url(config: &str) -> Option<String> {
    let mut in_origin = false;
    for line in config.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            let name: Vec<&str> = line.trim_matches(|c| c == '[' || c == ']').split_whitespace().collect();
            in_origin = name == ["remote", "\"origin\""];
        } else if in_origin {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "url" {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    None
}

pub fn normalize_remote(url: &str) -> Option<String> {
    let url = url.trim();
    let path = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/').map(|(_, p)| p)?,
        None => match url.split_once(':') {
            Some((_, p)) => p,
            None => url,
        },
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != "..").collect();
    match parts.as_slice() {
        [] => None,
        [one] => Some(one.to_string()),
        [.., owner, repo] => Some(format!("{owner}/{repo}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_installs_are_not_own_folders() {
        let home = Path::new("/home/ada");
        assert!(in_home(Path::new("/home/ada/Projects/game"), home));
        assert!(in_home(Path::new("/home/ada/game"), home));
        assert!(!in_home(Path::new("/home/ada/.nvm"), home));
        assert!(!in_home(Path::new("/home/ada/.local/share/tool"), home));
        assert!(!in_home(Path::new("/opt/homebrew"), home));
        assert!(!in_home(Path::new("/home/adam/game"), home));
    }

    #[test]
    fn a_home_kept_in_git_is_no_project_and_its_folders_are_plain_folders() {
        let home = std::env::temp_dir().join(format!("kairos-home-repo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        for dir in [".git", "Projects/game/src", "notes", "site/.git"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        let at = |p: &str| project_in(&home.join(p), Some(&home), |_| None).map(|p| (p.id, p.root));
        assert_eq!(at("Projects/game/src"), Some(("game".into(), home.join("Projects/game"))));
        assert_eq!(at("site"), Some(("site".into(), home.join("site"))), "a repo of its own is still its own project");
        assert_eq!(at("notes"), None);
        assert_eq!(at(""), None);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn tool_folders_are_hidden_temp_and_install_folders() {
        let homes = [PathBuf::from("/home/ada")];
        let roots = ["/tmp", "/var/folders/xy", "/opt", "/usr", "/home/ada/AppData"].map(PathBuf::from);
        let tool = |p: &str| tool_folder_in(Path::new(p), &homes, &roots);
        assert!(tool("/home/ada/.vim/plugged/vim-wakatime"));
        assert!(tool("/home/ada/Projects/.cache/x"));
        assert!(tool("/tmp/bunx-1000-shadcn/node_modules/shadcn"));
        assert!(tool("/var/folders/xy/T/download"));
        assert!(tool("/opt/homebrew"));
        assert!(tool("/usr/local/Homebrew"));
        assert!(tool("/home/ada/AppData/Local/tool"));
        assert!(!tool("/home/ada/Projects/game"));
        assert!(!tool("/home/ada/game"));
        assert!(!tool("/Volumes/USB/app"));
        assert!(!tool("/mnt/data/app"));
        assert!(!tool("/home/adam/.hidden"));
        assert!(!tool("/tmpfiles/app"));
    }

    #[test]
    fn a_folder_an_editor_has_open_is_a_project_after_git_and_marker_files() {
        let base = std::env::temp_dir().join(format!("kairos-editor-folders-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("home");
        for dir in ["Documents/mygame/src/utils", "Projects/school/site", "Projects/marked/app", "Projects/foo", "repo/.git", "repo/web", "loose"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        fs::write(home.join("Projects/marked/Cargo.toml"), "").unwrap();
        let outside = base.join("D/code/tool");
        fs::create_dir_all(&outside).unwrap();
        let open = [
            home.join("Documents/mygame"),
            home.join("Projects"),
            home.join("Projects/school/site"),
            home.join("Projects/marked/app"),
            home.join("repo/web"),
            outside.clone(),
        ];
        let at = |p: &Path| project_in(p, Some(&home), |s| opened_in_editor(s, &open)).map(|p| (p.id, p.root));
        assert_eq!(at(&home.join("Documents/mygame/src")), Some(("mygame".into(), home.join("Documents/mygame"))));
        assert_eq!(at(&home.join("Documents/mygame/src/utils")), Some(("mygame".into(), home.join("Documents/mygame"))), "a code folder inside it");
        assert_eq!(at(&home.join("Projects/school/site")), Some(("site".into(), home.join("Projects/school/site"))), "before the code folder rule");
        assert_eq!(at(&home.join("Projects/marked/app")), Some(("marked".into(), home.join("Projects/marked"))), "a marker file first");
        assert_eq!(at(&home.join("repo/web")), Some(("repo".into(), home.join("repo"))), "git first");
        assert_eq!(at(&home.join("Projects/foo")), Some(("foo".into(), home.join("Projects/foo"))), "the deeper folder");
        assert_eq!(at(&outside), Some(("tool".into(), outside.clone())), "outside home too");
        assert_eq!(at(&home.join("loose")), None);
        let holders = [home.clone(), home.join("Documents")];
        assert!(one_project(&home.join("Documents/mygame"), &holders));
        assert!(!one_project(&home.join("Documents"), &holders), "Documents holds many projects");
        assert!(!one_project(&home, &holders), "and home");
        assert!(!one_project(&base, &holders), "and a folder above home");
        assert!(!one_project(Path::new("/"), &holders));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn editor_folders_are_kept_on_disk() {
        let dir = std::env::temp_dir().join(format!("kairos-editor-saved-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("mygame")).unwrap();
        let path = dir.join("editor-folders.json");
        load_editor_folders(path.clone());
        let now = unix_now();
        remember(&dir.join("mygame"), now);
        remember(&dir.join("mygame"), now + 5.0);
        save_editor_folders();
        assert_eq!(fs::read_to_string(&path).unwrap(), serde_json::to_string(&[(dir.join("mygame"), now)]).unwrap());
        let saved = [(dir.join("mygame"), now - 29.0 * DAY), (dir.join("old"), now - 31.0 * DAY)];
        fs::write(&path, serde_json::to_string(&saved).unwrap()).unwrap();
        fs::create_dir_all(dir.join("old")).unwrap();
        load_editor_folders(path.clone());
        assert_eq!(project_of(&dir.join("mygame")).map(|p| p.id), Some("mygame".into()));
        assert_eq!(project_from_files(&dir.join("mygame")), None, "programs only go by git and project files");
        assert_eq!(project_of(&dir.join("old")), None, "not seen for a month");
        let open = |at: f64| EditorFolders { path: None, seen: saved.to_vec(), changed: false }.open(at).cloned().collect::<Vec<_>>();
        assert_eq!(open(now + 2.0 * DAY), Vec::<PathBuf>::new(), "forgotten while running too");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folders_ides_keep_projects_in_hold_projects() {
        let home = PathBuf::from("/home/ada");
        for (dir, root) in [
            ("PycharmProjects/game/src", Some("PycharmProjects/game")),
            ("IdeaProjects/server", Some("IdeaProjects/server")),
            ("AndroidStudioProjects/app/src", Some("AndroidStudioProjects/app")),
            ("Developer/tool/Sources", Some("Developer/tool")),
            ("Documents/Arduino/blink", Some("Documents/Arduino/blink")),
            ("Code/site", Some("Code/site")),
            ("Documents/School Projects/History", None),
            ("AppData/Roaming/Code/User", None),
        ] {
            let got = folder_project(&home.join(dir), &home).map(|(p, marked)| (p.root, marked));
            assert_eq!(got, root.map(|r| (home.join(r), false)), "{dir}");
        }
        let xcode = folder_project(&home.join("Library/Developer/Xcode/DerivedData/App-abc/Build"), &home);
        assert_eq!(xcode.is_some(), !cfg!(target_os = "macos"), "Xcode's builds on a Mac");
        let mac = |p: &str| app_files(Path::new(p), true);
        assert!(mac("Library/Developer/Xcode") && mac("Library/Application Support/Code/User"));
        assert!(!mac("Library/Mobile Documents/com~apple~CloudDocs/Projects/game"), "iCloud Drive");
        assert!(!mac("Library/CloudStorage/Dropbox/Projects/game"));
        assert!(!app_files(Path::new("Library/Developer"), false), "a Library folder is the person's own off the Mac");
    }

    #[test]
    fn a_loose_folder_is_the_one_right_inside_home_documents_desktop_or_downloads() {
        let home = PathBuf::from("/home/ada");
        let holders = [home.clone(), home.join("Documents"), home.join("Desktop"), home.join("Downloads")];
        let root = |p: &str| loose_root(Path::new(p), &holders);
        assert_eq!(root("/home/ada/Documents/mygame/src"), Some(home.join("Documents/mygame")));
        assert_eq!(root("/home/ada/Documents/Default Project"), Some(home.join("Documents/Default Project")));
        assert_eq!(root("/home/ada/Desktop/game"), Some(home.join("Desktop/game")));
        assert_eq!(root("/home/ada/game/assets"), Some(home.join("game")));
        assert_eq!(root("/home/ada/Documents/school/mygame"), Some(home.join("Documents/school")), "a folder of folders");
        assert_eq!(root("/home/ada/Documents"), None, "a file right in Documents");
        assert_eq!(root("/home/ada"), None);
        assert_eq!(root("/home/ada/.config/tool"), None);
        assert_eq!(root("/srv/app"), None, "outside home");
        if let Some(home) = dirs::home_dir() {
            assert!(super::holders().contains(&home.join("Documents")), "even when the system names no Documents folder");
            assert!(super::holders().contains(&home.join("Dropbox")), "synced folders hold projects too");
        }
        let synced = [home.clone(), home.join("OneDrive"), home.join("OneDrive/Documents")];
        assert_eq!(loose_root(Path::new("/home/ada/OneDrive/game/src"), &synced), Some(home.join("OneDrive/game")));
        assert_eq!(loose_root(Path::new("/home/ada/OneDrive/Documents/game"), &synced), Some(home.join("OneDrive/Documents/game")));
    }

    #[test]
    fn strip_base_matches_case_insensitively_and_preserves_remainder_casing() {
        assert_eq!(
            strip_base_in(Path::new("c:/Users/ada/Projects/MyApp"), Path::new("C:/Users/Ada"), true),
            Some(Path::new("Projects/MyApp"))
        );
        assert_eq!(
            strip_base_in(Path::new("/HOME/ADA/Projects/MyApp"), Path::new("/home/ada"), true),
            Some(Path::new("Projects/MyApp"))
        );
        assert_eq!(strip_base_in(Path::new("/home/ada"), Path::new("/HOME/ADA"), true), Some(Path::new("")));
        assert_eq!(strip_base_in(Path::new("/home/Üser/Projects/MyApp"), Path::new("/home/üser"), true), Some(Path::new("Projects/MyApp")));
        assert_eq!(norm_part(r"\\?\C:"), norm_part("c:"));
        assert_eq!(norm_part(r"\\?\UNC\Host\Share"), norm_part(r"\\host\share"));
        assert_eq!(strip_base_in(Path::new("/home/adam/Projects/MyApp"), Path::new("/home/ada"), true), None);
        assert_eq!(strip_base_in(Path::new("/home"), Path::new("/home/ada"), true), None);
        assert_eq!(strip_base_in(Path::new("/HOME/ADA/Projects/MyApp"), Path::new("/home/ada"), false), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_tool_folders_ignore_case() {
        let homes = [PathBuf::from("C:\\Users\\Ada")];
        let roots = [PathBuf::from("C:\\Users\\Ada\\AppData"), PathBuf::from("C:\\Program Files")];
        let tool = |p: &str| tool_folder_in(Path::new(p), &homes, &roots);
        assert!(tool("c:\\users\\ada\\appdata\\local\\tool"));
        assert!(tool("C:\\PROGRAM FILES\\Tool"));
        assert!(tool("C:\\Users\\Ada\\.cargo\\registry"));
        assert!(!tool("D:\\code\\app"));
        assert!(!tool("C:\\Users\\Ada\\Projects\\game"));
    }
}
