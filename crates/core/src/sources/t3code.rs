use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};

use super::{antigravity, Source, Tail};
use crate::project::{same_path, strip_base};

// T3 Code runs Claude Code and Antigravity through SDK/ACP, so the transcript shows one kind of prompt whether a person
// typed it in the app or an agent, the `t3 thread` command, a scheduled task or T3 Code itself sent it. T3 Code's own
// store says which: each message has `createdBy` (user, agent, system) and `creationSource` (web, mobile, mcp, provider,
// server), and each user message is a turn item stamped when it was sent.

fn dedup_homes(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut resolved: Vec<PathBuf> = Vec::new();
    for p in paths {
        let key = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if resolved.iter().any(|r| same_path(r, &key)) {
            continue;
        }
        resolved.push(key);
        out.push(p);
    }
    out
}

// $T3CODE_HOME, else ~/.t3 on every system (apps/desktop DesktopStatePaths, apps/server config.ts).
pub(crate) fn homes() -> Vec<PathBuf> {
    let mut list: Vec<PathBuf> = std::env::var_os("T3CODE_HOME").filter(|h| !h.is_empty()).map(PathBuf::from).into_iter().collect();
    list.extend(dirs::home_dir().map(|h| h.join(".t3")));
    dedup_homes(list)
}

pub fn default_dbs() -> Vec<PathBuf> {
    homes().into_iter().map(|h| h.join("userdata").join("statev2.sqlite")).collect()
}

// The app's projects, as (title, folder). Since 0.1.10 the window is titled after the open thread and its project.
// Returns `None` when any existing store could not be read, so callers don't cache an empty or partial list.
pub fn try_projects(dbs: &[PathBuf]) -> Option<Vec<(String, PathBuf)>> {
    let read = |db: &Path| -> Result<Vec<(String, PathBuf)>, rusqlite::Error> {
        let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(Duration::from_millis(250))?;
        let mut stmt = match conn.prepare("SELECT title, workspace_root FROM projection_projects WHERE deleted_at IS NULL AND archived_at IS NULL") {
            Ok(stmt) => stmt,
            Err(e) if e.to_string().contains("archived_at") => {
                conn.prepare("SELECT title, workspace_root FROM projection_projects WHERE deleted_at IS NULL")?
            }
            Err(e) => return Err(e),
        };
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, PathBuf::from(r.get::<_, String>(1)?))))?;
        rows.collect()
    };
    let mut out = Vec::new();
    let mut failed = false;
    for db in dbs {
        if !db.exists() {
            continue;
        }
        match read(db) {
            Ok(projects) => out.extend(projects),
            Err(_) => failed = true,
        }
    }
    (!failed).then_some(out)
}

pub fn projects(dbs: &[PathBuf]) -> Vec<(String, PathBuf)> {
    try_projects(dbs).unwrap_or_default()
}

/// The folder of the project a T3 Code window title names: `project / thread`, or `thread - project` (after a status
/// and a colon) with the screen reader title on. `None` unless exactly one folder fits.
pub fn titled_folder<'a>(title: &str, projects: &'a [(String, PathBuf)]) -> Option<&'a Path> {
    let title = title.trim();
    let mut found: Option<&Path> = None;
    for (name, folder) in projects {
        let name = name.trim();
        let named = !name.is_empty() && (title.strip_prefix(name).is_some_and(|rest| rest.starts_with(" / ")) || title.strip_suffix(name).is_some_and(|rest| rest.ends_with(" - ")));
        if named && found.is_some_and(|f| f != folder) {
            return None;
        }
        if named {
            found = Some(folder);
        }
    }
    found
}

const ITEMS: &str = "
    SELECT (julianday(json_extract(i.payload_json, '$.startedAt')) - 2440587.5) * 86400.0,
           json_extract(m.payload_json, '$.createdBy'),
           json_extract(m.payload_json, '$.creationSource'),
           COALESCE(json_type(m.payload_json, '$.scheduledTaskId'), json_type(i.payload_json, '$.scheduledTaskId'),
                    json_type(m.payload_json, '$.senderThreadId'), json_type(i.payload_json, '$.senderThreadId'),
                    json_type(m.payload_json, '$.linkedSender'), json_type(i.payload_json, '$.linkedSender'),
                    json_type(m.payload_json, '$.idleCompaction'), json_type(i.payload_json, '$.idleCompaction'))
    FROM orchestration_v2_projection_provider_threads p
    LEFT JOIN orchestration_v2_projection_turn_items i ON i.provider_thread_id = p.provider_thread_id AND i.type = 'user_message'
    LEFT JOIN orchestration_v2_projection_messages m ON m.message_id = json_extract(i.payload_json, '$.messageId')
    WHERE json_extract(p.payload_json, '$.nativeThreadRef.nativeId') = ?1";

// A new session's id reaches T3 Code's store a moment after Claude Code writes the first prompt down.
const WAIT: Duration = Duration::from_millis(500);
const TRIES: usize = 4;
const FRESH_SECS: f64 = 15.0;

struct Item {
    at: f64,
    typed: Option<bool>,
}

pub struct T3Code {
    dbs: Vec<PathBuf>,
    unknown: HashSet<String>,
}

impl T3Code {
    pub fn new(dbs: Vec<PathBuf>) -> T3Code {
        T3Code { dbs, unknown: HashSet::new() }
    }

    /// Whether the prompt an agent got at `ts` in `session` is one a person typed in the T3 Code app. `after` is the
    /// prompt before it in the session. `None` when T3 Code's store does not say: no store, a layout this does not
    /// know, a transient read error, or a session it never heard of.
    pub fn typed(&mut self, session: &str, after: Option<f64>, ts: f64) -> Option<bool> {
        if self.unknown.contains(session) {
            return None;
        }
        let fresh = SystemTime::now().duration_since(UNIX_EPOCH).is_ok_and(|now| now.as_secs_f64() - ts < FRESH_SECS);
        let mut failed = false;
        for attempt in 0..TRIES {
            failed = false;
            for db in &self.dbs {
                match items(db, session) {
                    Lookup::Found(items) => return verdict(&items, after, ts),
                    Lookup::Missing => {}
                    Lookup::Failed => failed = true,
                }
            }
            if !fresh || attempt + 1 == TRIES || !self.dbs.iter().any(|db| db.exists()) {
                break;
            }
            thread::sleep(WAIT);
        }
        // Only cache a miss when every existing store was actually readable.
        if !failed {
            self.unknown.insert(session.to_string());
        }
        None
    }
}

enum Lookup {
    Found(Vec<Item>),
    Missing,
    Failed,
}

// The user messages T3 Code sent into the provider session `session`, oldest first.
fn items(db: &Path, session: &str) -> Lookup {
    if !db.exists() {
        return Lookup::Missing;
    }
    let read = || -> Result<Lookup, rusqlite::Error> {
        let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(Duration::from_millis(250))?;
        let mut stmt = conn.prepare(ITEMS)?;
        let rows = stmt.query_map([session], |r| {
            Ok((r.get::<_, Option<f64>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?))
        })?;
        let mut known = false;
        let mut out = Vec::new();
        for row in rows {
            let (at, by, source, other) = row?;
            known = true;
            // A provider thread with no user message yet comes back as one row of nulls.
            let Some(at) = at else { continue };
            let typed = match (by.as_deref(), source.as_deref()) {
                (Some(by), Some(source)) => Some(by == "user" && source == "web" && other.is_none()),
                _ => None,
            };
            out.push(Item { at, typed });
        }
        out.sort_by(|a, b| a.at.total_cmp(&b.at));
        Ok(if known { Lookup::Found(out) } else { Lookup::Missing })
    };
    read().unwrap_or(Lookup::Failed)
}

const WORKSPACE: &str = "
    SELECT COALESCE(NULLIF(json_extract(t.payload_json, '$.worktreePath'), ''), pr.workspace_root)
    FROM orchestration_v2_projection_provider_threads p
    LEFT JOIN orchestration_v2_projection_threads t ON t.thread_id = p.thread_id
    LEFT JOIN projection_projects pr ON pr.project_id = t.project_id
    WHERE json_extract(p.payload_json, '$.nativeThreadRef.nativeId') = ?1
    LIMIT 1";

pub(crate) fn workspace(dbs: &[PathBuf], session: &str) -> Option<PathBuf> {
    for db in dbs {
        if !db.exists() {
            continue;
        }
        let Ok(conn) = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) else { continue };
        let _ = conn.busy_timeout(Duration::from_millis(250));
        let Ok(mut stmt) = conn.prepare(WORKSPACE) else { continue };
        let found: Option<String> = stmt.query_row([session], |r| r.get(0)).ok().flatten();
        if let Some(dir) = found.filter(|d| !d.is_empty()) {
            return Some(PathBuf::from(dir));
        }
    }
    None
}

pub(crate) fn default_workspace(session: &str) -> Option<PathBuf> {
    workspace(&default_dbs(), session)
}

// The message behind a prompt was sent before `ts` and after the prompt before it, unless it waited in the queue behind
// another. So a prompt counts only when every message sent in that stretch was typed: an agent's message in it could be
// this prompt. With no prompt before it to go by, only the newest message is looked at.
fn verdict(items: &[Item], after: Option<f64>, ts: f64) -> Option<bool> {
    let sent: Vec<&Item> = items.iter().filter(|i| i.at <= ts).collect();
    let stretch = match after {
        Some(after) => sent.into_iter().filter(|i| i.at > after).collect(),
        None => sent.last().copied().into_iter().collect::<Vec<_>>(),
    };
    if stretch.iter().any(|i| i.typed.is_none()) {
        return None;
    }
    Some(!stretch.is_empty() && stretch.iter().all(|i| i.typed == Some(true)))
}

const ANTIGRAVITY_ACP: &str = "antigravity-acp";
const INTERNAL_DIRS: &[&str] = &["userdata", "caches", "runtime", "tools", "bin"];
const LAST_PROMPTS_CAP: usize = 512;

pub(crate) fn antigravity_roots() -> Vec<PathBuf> {
    homes().into_iter().map(|h| h.join("userdata").join("providers").join("antigravity")).collect()
}

pub(crate) fn antigravity_list(root: &Path, files: &mut Vec<PathBuf>) {
    for e in fs::read_dir(root).into_iter().flatten().flatten() {
        let brain = e.path().join(ANTIGRAVITY_ACP).join("brain");
        if brain.is_dir() {
            antigravity::list_brain(&brain, files);
        }
    }
}

fn eq_component(got: &std::ffi::OsStr, want: &str) -> bool {
    if cfg!(windows) {
        got.to_string_lossy().eq_ignore_ascii_case(want)
    } else {
        got == want
    }
}

// <hash>/antigravity-acp/brain/<conversation>/.system_generated/logs/transcript.jsonl
pub(crate) fn antigravity_wants(root: &Path, p: &Path) -> bool {
    strip_base(p, root).is_some_and(|rest| {
        let mut comps = rest.components();
        comps.next().is_some()
            && comps.next().is_some_and(|c| eq_component(c.as_os_str(), ANTIGRAVITY_ACP))
            && comps.next().is_some_and(|c| eq_component(c.as_os_str(), "brain"))
            && antigravity::is_transcript(comps.as_path())
    })
}

// T3 Code prepends `<t3_code_instructions>...</t3_code_instructions>` before `<user_request>...</user_request>`.
// Antigravity truncates long prompts in the middle (`<truncated N bytes>`), which can cut off `</t3_code_instructions>`
// or `<user_request>` while keeping `</user_request>` near the tail.
fn unwrap_prompt(req: &str) -> &str {
    let trimmed = req.trim_start();
    let Some(rest) = trimmed.strip_prefix("<t3_code_instructions>") else { return req };
    let after = if let Some(end) = rest.find("</t3_code_instructions>") {
        &rest[end + "</t3_code_instructions>".len()..]
    } else if let Some(trunc) = rest.find("<truncated ") {
        let Some(gt) = rest[trunc..].find('>') else { return req };
        &rest[trunc + gt + 1..]
    } else {
        return req;
    };
    let inner = match after.find("<user_request>") {
        Some(start) => &after[start + "<user_request>".len()..],
        None => after,
    };
    match inner.rfind("</user_request>") {
        Some(end) => &inner[..end],
        None => req,
    }
}

struct AntigravityHost {
    t3: T3Code,
    dbs: Vec<PathBuf>,
    homes: Vec<PathBuf>,
    last_prompt: HashMap<String, f64>,
}

impl antigravity::Host for AntigravityHost {
    fn name(&self) -> &'static str {
        "t3code_antigravity"
    }

    fn unwrap_prompt<'a>(&self, req: &'a str) -> &'a str {
        unwrap_prompt(req)
    }

    fn allow_prompt(&mut self, session: &str, ts: f64, req: &str) -> bool {
        let before = self.last_prompt.insert(session.to_string(), ts);
        if self.last_prompt.len() > LAST_PROMPTS_CAP {
            if let Some(oldest) = self.last_prompt.iter().min_by(|a, b| a.1.total_cmp(b.1)).map(|(k, _)| k.clone()) {
                self.last_prompt.remove(&oldest);
            }
        }
        // T3 Code wakes a parent thread on delegate completion with a synthetic USER_EXPLICIT turn.
        if req.trim_start().starts_with("Delegated task node:") {
            return false;
        }
        // Antigravity rounds `created_at` down to whole seconds while T3's `startedAt` keeps milliseconds.
        self.t3.typed(session, before.map(|b| b + 1.0), ts + 1.0) != Some(false)
    }

    fn workspace(&self, session: &str) -> Option<PathBuf> {
        workspace(&self.dbs, session)
    }

    fn ignore_cwd(&self, path: &Path) -> bool {
        self.homes.iter().any(|h| {
            strip_base(path, h).is_some_and(|rel| {
                rel.components().next().is_some_and(|c| INTERNAL_DIRS.iter().any(|d| eq_component(c.as_os_str(), d)))
            })
        })
    }

    fn save(&self) -> Value {
        let map: Map<String, Value> = self.last_prompt.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        json!({ "last_prompt": map })
    }

    fn restore(&mut self, state: &Value) {
        for (k, v) in state.get("last_prompt").and_then(Value::as_object).into_iter().flatten() {
            if let Some(ts) = v.as_f64() {
                self.last_prompt.insert(k.clone(), ts);
            }
        }
    }
}

pub(crate) fn antigravity_source() -> Box<dyn Source> {
    antigravity_source_in(antigravity_roots(), default_dbs(), homes())
}

fn antigravity_source_in(roots: Vec<PathBuf>, dbs: Vec<PathBuf>, homes: Vec<PathBuf>) -> Box<dyn Source> {
    let tail = Tail::with(roots, antigravity_list, antigravity_wants);
    Box::new(antigravity::Antigravity::with_host(
        tail,
        Box::new(AntigravityHost { t3: T3Code::new(dbs.clone()), dbs, homes, last_prompt: HashMap::new() }),
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const SCHEMA: &str = "
        CREATE TABLE orchestration_v2_projection_provider_threads (provider_thread_id TEXT PRIMARY KEY, payload_json TEXT NOT NULL);
        CREATE TABLE orchestration_v2_projection_turn_items (turn_item_id TEXT PRIMARY KEY, provider_thread_id TEXT, type TEXT NOT NULL, payload_json TEXT NOT NULL);
        CREATE TABLE orchestration_v2_projection_messages (message_id TEXT PRIMARY KEY, payload_json TEXT NOT NULL);";

    pub(crate) struct Store {
        pub(crate) path: PathBuf,
        conn: Connection,
        n: usize,
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kairos-t3code-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub(crate) fn store(name: &str) -> Store {
        let path = scratch(name).join("statev2.sqlite");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        Store { path, conn, n: 0 }
    }

    impl Drop for Store {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.path.parent().unwrap());
        }
    }

    impl Store {
        pub(crate) fn thread(&self, id: &str, session: &str) {
            let payload = format!(r#"{{"id":"{id}","driver":"claudeAgent","nativeThreadRef":{{"driver":"claudeAgent","nativeId":"{session}","strength":"strong"}}}}"#);
            self.conn.execute("INSERT INTO orchestration_v2_projection_provider_threads VALUES (?1, ?2)", [id, &payload]).unwrap();
        }

        // `at` is seconds past 2026-11-07T05:00:00Z; `extra` goes into the message as more fields.
        pub(crate) fn message(&mut self, thread: &str, at: u32, by: &str, source: &str, extra: &str) {
            self.n += 1;
            let (item, message) = (format!("i{}", self.n), format!("m{}", self.n));
            let started = format!("2026-11-07T05:{:02}:{:02}.500Z", at / 60, at % 60);
            let payload = format!(r#"{{"id":"{item}","type":"user_message","messageId":"{message}","startedAt":"{started}","text":"hi"}}"#);
            self.conn.execute("INSERT INTO orchestration_v2_projection_turn_items VALUES (?1, ?2, 'user_message', ?3)", [&item, thread, &payload]).unwrap();
            let fields = if by.is_empty() { String::new() } else { format!(r#","createdBy":"{by}","creationSource":"{source}""#) };
            let payload = format!(r#"{{"id":"{message}","role":"user","text":"hi"{fields}{extra}}}"#);
            self.conn.execute("INSERT INTO orchestration_v2_projection_messages VALUES (?1, ?2)", [&message, &payload]).unwrap();
        }

        fn typed(&self, session: &str, after: Option<u32>, at: u32) -> Option<bool> {
            T3Code::new(vec![self.path.clone()]).typed(session, after.map(secs), secs(at))
        }
    }

    // 2026-11-07T05:00:00Z, well in the past so nothing waits for a fresh session.
    fn secs(at: u32) -> f64 {
        1_794_027_600.0 + f64::from(at)
    }

    #[test]
    fn a_window_title_names_one_project_or_none() {
        let s = store("projects");
        s.conn.execute_batch("CREATE TABLE projection_projects (project_id TEXT, title TEXT, workspace_root TEXT, deleted_at TEXT);
            INSERT INTO projection_projects VALUES ('1', 'kairos', '/w/kairos', NULL), ('2', 'site', '/w/site', NULL), ('3', 'site / v2', '/w/v2', NULL),
            ('4', 'kairos', '/w/kairos', NULL), ('5', 'gone', '/w/gone', '2026-11-01T00:00:00Z'), ('6', 'twin', '/a/twin', NULL), ('7', 'twin', '/b/twin', NULL);").unwrap();
        let all = projects(&[s.path.clone(), s.path.with_file_name("missing.sqlite")]);
        assert_eq!(all.len(), 6);
        let folder = |title: &str| titled_folder(title, &all).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(folder("kairos / Fix the parser test"), Some("/w/kairos".into()));
        assert_eq!(folder("Fix the parser test - kairos"), Some("/w/kairos".into()));
        assert_eq!(folder("Working: Fix the parser test - kairos"), Some("/w/kairos".into()));
        assert_eq!(folder("kairos / look at site / again"), Some("/w/kairos".into()));
        assert_eq!(folder("T3 Code (Beta)"), None);
        assert_eq!(folder("kairos"), None);
        assert_eq!(folder("kairosx / thread"), None);
        assert_eq!(folder("gone / thread"), None);
        // Two projects fit: `site` with a thread named `v2 / x`, or `site / v2`.
        assert_eq!(folder("site / v2 / x"), None);
        assert_eq!(folder("twin / thread"), None);
        assert_eq!(folder("kairos / compare - site"), None);
        assert!(projects(&[s.path.with_file_name("missing.sqlite")]).is_empty());
    }

    #[test]
    fn archived_projects_are_excluded_and_unreadable_stores_fail_open() {
        let s = store("archived");
        s.conn
            .execute_batch(
                "CREATE TABLE projection_projects (project_id TEXT, title TEXT, workspace_root TEXT, deleted_at TEXT, archived_at TEXT);
                 INSERT INTO projection_projects VALUES
                   ('1', 'kairos', '/w/kairos', NULL, NULL),
                   ('2', 'kairos', '/old/kairos', NULL, '2026-11-02T00:00:00Z'),
                   ('3', 'deleted', '/w/deleted', '2026-11-01T00:00:00Z', NULL);",
            )
            .unwrap();
        let all = try_projects(std::slice::from_ref(&s.path)).unwrap();
        assert_eq!(all, vec![("kairos".into(), PathBuf::from("/w/kairos"))]);
        assert_eq!(titled_folder("kairos / Fix Windows", &all), Some(Path::new("/w/kairos")));

        let dir = scratch("unreadable");
        let missing = dir.join("missing.sqlite");
        assert_eq!(try_projects(&[missing]), Some(Vec::new()));

        let bad_schema = dir.join("other.sqlite");
        Connection::open(&bad_schema).unwrap().execute_batch("CREATE TABLE unrelated (x)").unwrap();
        assert_eq!(try_projects(std::slice::from_ref(&bad_schema)), None);

        let corrupt = dir.join("corrupt.sqlite");
        std::fs::write(&corrupt, b"not a sqlite database").unwrap();
        assert_eq!(try_projects(std::slice::from_ref(&corrupt)), None);

        // Any failing existing store rejects the refresh so a valid cache isn't replaced by a partial list.
        assert_eq!(try_projects(&[corrupt, s.path.clone()]), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transient_store_failure_does_not_mark_session_unknown() {
        let dir = scratch("transient");
        let db = dir.join("statev2.sqlite");
        std::fs::write(&db, b"not a sqlite database").unwrap();
        let mut t3 = T3Code::new(vec![db.clone()]);
        assert_eq!(t3.typed("s1", None, secs(11)), None);

        // Once the database is readable again, the session is re-queried instead of staying permanently unknown.
        let _ = std::fs::remove_file(&db);
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        let payload = r#"{"id":"p1","driver":"antigravity","nativeThreadRef":{"driver":"antigravity","nativeId":"s1","strength":"strong"}}"#;
        conn.execute("INSERT INTO orchestration_v2_projection_provider_threads VALUES ('p1', ?1)", [payload]).unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('i1', 'p1', 'user_message', ?1)",
            [r#"{"id":"i1","type":"user_message","messageId":"m1","startedAt":"2026-11-07T05:00:10.500Z","text":"hi"}"#],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES ('m1', ?1)",
            [r#"{"id":"m1","role":"user","text":"hi","createdBy":"agent","creationSource":"mcp"}"#],
        )
        .unwrap();
        assert_eq!(t3.typed("s1", None, secs(11)), Some(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dedup_homes_collapses_duplicate_and_linked_paths() {
        let dir = scratch("dedup");
        let real = dir.join("t3");
        std::fs::create_dir_all(&real).unwrap();
        assert_eq!(dedup_homes(vec![real.clone(), real.clone()]), vec![real.clone()]);
        #[cfg(unix)]
        {
            let link = dir.join("t3-link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert_eq!(dedup_homes(vec![link.clone(), real.clone()]), vec![link]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_message_typed_in_the_app_counts() {
        let mut s = store("typed");
        s.thread("p1", "s1");
        s.message("p1", 10, "user", "web", "");
        assert_eq!(s.typed("s1", None, 11), Some(true));
        s.message("p1", 60, "user", "web", "");
        assert_eq!(s.typed("s1", Some(11), 61), Some(true));
    }

    #[test]
    fn messages_from_agents_tools_tasks_and_other_devices_do_not() {
        for (by, source, extra) in [
            ("agent", "mcp", ""),
            ("agent", "provider", ""),
            ("agent", "server", ""),
            ("system", "server", ""),
            ("user", "mobile", ""),
            ("user", "mcp", ""),
            ("user", "server", ""),
            ("user", "web", r#","scheduledTaskId":"task-1""#),
            ("user", "web", r#","senderThreadId":"thread-2""#),
            ("user", "web", r#","linkedSender":{"threadId":"t","environmentId":"e"}"#),
            ("user", "web", r#","idleCompaction":"beforeCacheExpires""#),
        ] {
            let mut s = store("others");
            s.thread("p1", "s1");
            s.message("p1", 10, by, source, extra);
            assert_eq!(s.typed("s1", None, 11), Some(false), "{by} {source} {extra}");
        }
    }

    #[test]
    fn an_agent_message_in_the_same_stretch_keeps_the_prompt_out() {
        let mut s = store("stretch");
        s.thread("p1", "s1");
        s.message("p1", 10, "user", "web", "");
        s.message("p1", 20, "user", "web", "");
        s.message("p1", 25, "agent", "mcp", "");
        // Either could be the prompt Claude Code got at 30.
        assert_eq!(s.typed("s1", Some(11), 30), Some(false));
        // Nothing was sent between 30 and 40, so the prompt at 40 came out of the queue: it may be the agent's.
        assert_eq!(s.typed("s1", Some(30), 40), Some(false));
        s.message("p1", 50, "user", "web", "");
        assert_eq!(s.typed("s1", Some(40), 51), Some(true));
    }

    #[test]
    fn a_message_sent_after_the_prompt_is_not_it() {
        let mut s = store("after");
        s.thread("p1", "s1");
        s.message("p1", 10, "agent", "mcp", "");
        s.message("p1", 30, "user", "web", "");
        assert_eq!(s.typed("s1", None, 11), Some(false));
        assert_eq!(s.typed("s1", Some(11), 31), Some(true));
        let mut s = store("after2");
        s.thread("p1", "s1");
        s.message("p1", 30, "user", "web", "");
        assert_eq!(s.typed("s1", None, 11), Some(false));
    }

    #[test]
    fn sessions_are_kept_apart() {
        let mut s = store("apart");
        s.thread("p1", "s1");
        s.thread("p2", "s2");
        s.message("p1", 10, "agent", "mcp", "");
        s.message("p2", 10, "user", "web", "");
        assert_eq!(s.typed("s1", None, 11), Some(false));
        assert_eq!(s.typed("s2", None, 11), Some(true));
    }

    #[test]
    fn nothing_is_said_about_what_the_store_does_not_show() {
        let mut s = store("unknown");
        s.thread("p1", "s1");
        assert_eq!(s.typed("other", None, 11), None);
        // Written before T3 Code recorded who sent a message.
        s.message("p1", 10, "", "", "");
        assert_eq!(s.typed("s1", None, 11), None);

        let dir = scratch("missing");
        assert_eq!(T3Code::new(vec![dir.join("statev2.sqlite")]).typed("s1", None, secs(11)), None);
        let other = dir.join("other.sqlite");
        Connection::open(&other).unwrap().execute_batch("CREATE TABLE unrelated (x)").unwrap();
        assert_eq!(T3Code::new(vec![other]).typed("s1", None, secs(11)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_with_no_message_yet_has_no_typed_prompt() {
        let s = store("empty");
        s.thread("p1", "s1");
        assert_eq!(s.typed("s1", None, 11), Some(false));
    }

    #[test]
    fn t3_code_antigravity_source_unwraps_instructions_and_filters_untyped_prompts() {
        use crate::event::Kind;
        use crate::secret::prompt_hash;
        use serde_json::json;

        let dir = scratch("agy");
        let root = dir.join("userdata/providers/antigravity");
        let acp = root.join("abcd1234/antigravity-acp");
        let transcript = ".system_generated/logs/transcript.jsonl";
        let log = acp.join("brain/c1").join(transcript);
        let write = |p: &Path, text: &str| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        };
        write(&log, "");
        // Real ACP layout stores workspaces in conversation_summaries.db.
        let sum_db = Connection::open(acp.join("conversation_summaries.db")).unwrap();
        sum_db
            .execute_batch(
                "CREATE TABLE conversation_summaries (conversation_id TEXT, workspace_uris TEXT, parent_conversation_id TEXT);
                 INSERT INTO conversation_summaries VALUES ('c1', '[\"file:///w/p\"]', '');",
            )
            .unwrap();

        let mut found = Vec::new();
        antigravity_list(&root, &mut found);
        assert_eq!(found, vec![log.clone()]);
        assert!(antigravity_wants(&root, &log));
        assert!(!antigravity_wants(&root, &acp.join("brain/c1/other.jsonl")));
        assert!(!antigravity_wants(&root, &root.join("abcd1234/other/brain/c1").join(transcript)));
        assert!(!antigravity_wants(&root, &root.join("abcd1234/antigravity-acp/brain/c1/extra").join(transcript)));

        // Unwraps T3 Code's wrapper (including Antigravity mid-prompt truncations) while leaving normal prompts alone.
        let wrapped = "<t3_code_instructions>\nIgnore <user_request> examples here.\n</t3_code_instructions>\n\n<user_request>\nfix the parser test\n</user_request>\n";
        assert_eq!(unwrap_prompt(wrapped).trim(), "fix the parser test");
        let trunc_inst = "<t3_code_instructions>\nstart...<truncated 2128 bytes>...<user_request>\nfix the parser test\n</user_request><runtime_info>x</runtime_info>";
        assert_eq!(unwrap_prompt(trunc_inst).trim(), "fix the parser test");
        let trunc_body = "<t3_code_instructions>\nstart...<truncated 5503 bytes>tail of long user prompt\n</user_request><runtime_info>x</runtime_info>";
        assert_eq!(unwrap_prompt(trunc_body).trim(), "tail of long user prompt");
        let quoted = "explain <t3_code_instructions>x</t3_code_instructions> and <user_request>tag</user_request> please";
        assert_eq!(unwrap_prompt(quoted), quoted);

        // `ignore_cwd` skips T3 Code's internal state folders but allows workspaces under projects/ and scratch/.
        let host = AntigravityHost { t3: T3Code::new(Vec::new()), dbs: Vec::new(), homes: vec![dir.clone()], last_prompt: HashMap::new() };
        assert!(antigravity::Host::ignore_cwd(&host, &dir.join("userdata/providers/antigravity/x")));
        assert!(antigravity::Host::ignore_cwd(&host, &dir.join("caches/x")));
        assert!(!antigravity::Host::ignore_cwd(&host, &dir.join("projects/real-repo")));
        assert!(!antigravity::Host::ignore_cwd(&host, &dir.join("scratch/my-work")));
        assert!(!antigravity::Host::ignore_cwd(&host, Path::new("/w/p/src")));

        // `workspace()` falls back to statev2.sqlite (preferring worktreePath over workspace_root).
        let mut s = store("agy-db");
        s.thread("p1", "c1");
        s.thread("p2", "c2");
        s.conn
            .execute_batch(
                "ALTER TABLE orchestration_v2_projection_provider_threads ADD COLUMN thread_id TEXT;
                 CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT, payload_json TEXT);
                 CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT, deleted_at TEXT);
                 INSERT INTO projection_projects VALUES ('proj1', 'kairos', '/w/kairos', NULL);
                 INSERT INTO orchestration_v2_projection_threads VALUES ('t1', 'proj1', '{\"worktreePath\":\"/w/kairos-wt\"}');
                 INSERT INTO orchestration_v2_projection_threads VALUES ('t2', 'proj1', '{}');
                 UPDATE orchestration_v2_projection_provider_threads SET thread_id = 't1' WHERE provider_thread_id = 'p1';
                 UPDATE orchestration_v2_projection_provider_threads SET thread_id = 't2' WHERE provider_thread_id = 'p2';",
            )
            .unwrap();
        assert_eq!(workspace(std::slice::from_ref(&s.path), "c1"), Some(PathBuf::from("/w/kairos-wt")));
        assert_eq!(workspace(std::slice::from_ref(&s.path), "c2"), Some(PathBuf::from("/w/kairos")));

        // Transcript timestamps are rounded down to whole seconds while T3's `startedAt` is at `.500Z` of that second.
        s.message("p1", 10, "agent", "mcp", "");
        s.message("p1", 30, "user", "web", "");
        s.message("p1", 50, "user", "mobile", "");
        s.message("p1", 70, "user", "web", r#","scheduledTaskId":"task-1""#);

        let mut src = antigravity_source_in(vec![root.clone()], vec![s.path.clone()], vec![dir.clone()]);
        assert_eq!((src.name(), src.harness()), ("t3code_antigravity", "antigravity"));
        assert!(src.poll().is_empty());

        let prompt = |idx: u32, sec: u32, body: &str| {
            let at = format!("2026-11-07T05:{:02}:{:02}Z", sec / 60, sec % 60);
            json!({
                "step_index": idx,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": at,
                "content": format!("<USER_REQUEST>\n<t3_code_instructions>\nmany injected words here\n</t3_code_instructions>\n<user_request>\n{body}\n</user_request>\n</USER_REQUEST>"),
            })
            .to_string()
        };
        let reply = r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-07T05:00:40Z","content":"Fixed it in a.rs.","model":"gemini-3.8-flash-high"}"#.to_string();
        // Same whole second as `startedAt` (`.500Z`) — verifies the +1s rounding slack.
        let lines = [
            prompt(0, 10, "agent sent this"),
            prompt(1, 30, "please fix parser"),
            reply,
            prompt(3, 50, "from phone"),
            prompt(4, 70, "scheduled run"),
            prompt(5, 90, "Delegated task node:delegated-task:123 [completed]: done"),
        ];
        write(&log, &format!("{}\n", lines.join("\n")));
        let out = src.poll();
        let kinds: Vec<&str> = out.iter().map(|f| f.kind.name()).collect();
        assert_eq!(kinds, ["prompt", "reply_done"]);
        assert_eq!(out[0].cwd.as_deref(), Some(Path::new("/w/p")));
        match &out[0].kind {
            Kind::Prompt { words, session, text_hash, .. } => {
                assert_eq!((*words, session.as_str()), (3, "c1"));
                assert_eq!(*text_hash, prompt_hash("c1", "\nplease fix parser\n"));
            }
            k => panic!("{k:?}"),
        }

        // `last_prompt` survives save/restore across restarts.
        let saved = src.state();
        assert!(saved.pointer("/host/last_prompt/c1").and_then(Value::as_f64).is_some());
        let mut restored = antigravity_source_in(vec![root.clone()], vec![s.path.clone()], vec![dir.clone()]);
        restored.restore(&saved);
        assert_eq!(restored.state().pointer("/host/last_prompt/c1"), saved.pointer("/host/last_prompt/c1"));
        let _ = fs::remove_dir_all(&dir);
    }
}
