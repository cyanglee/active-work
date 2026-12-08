//! 看板卡片上的「哪個對話、哪個 LLM 工具」：從各工具自己存的檔案讀對話名稱。
//!
//! 全部唯讀，也不會失敗——檔案不在、讀不了、格式不對都只是「沒有名字」。
//! `/tasks.json` 每 2 秒被輪詢一次，所以每個檔案都照 (路徑, 修改時間, 大小) 快取；
//! Claude 的對話檔會一直往後長，快取還記得讀到哪裡，只讀新增的部分。

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

use directories::UserDirs;
use serde_json::{Value, json};

use crate::Task;

/// 標題那幾行都很短；超過這個長度的行（對話內容）連解析都不用試。
const MAX_TITLE_LINE_BYTES: usize = 4096;

#[derive(Default)]
struct ClaudeEntry {
    len: u64,
    mtime: Option<SystemTime>,
    /// 已經讀完（含換行）的位元組數；檔案只會往後長，下次從這裡接著讀。
    offset: u64,
    custom: Option<String>,
    ai: Option<String>,
}

struct CodexEntry {
    len: u64,
    mtime: Option<SystemTime>,
    names: HashMap<String, String>,
}

static CLAUDE_FILES: LazyLock<Mutex<HashMap<PathBuf, ClaudeEntry>>> = LazyLock::new(Default::default);
/// session id -> 它在哪個專案資料夾裡（找一次就記住）。
static CLAUDE_PATHS: LazyLock<Mutex<HashMap<(PathBuf, String), PathBuf>>> = LazyLock::new(Default::default);
static CODEX_FILES: LazyLock<Mutex<HashMap<PathBuf, CodexEntry>>> = LazyLock::new(Default::default);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 兩個工具的資料夾：預設在家目錄，環境變數可以改（測試用）。
fn roots() -> (PathBuf, PathBuf) {
    let home = UserDirs::new().map(|dirs| dirs.home_dir().to_path_buf()).unwrap_or_default();
    let pick = |var: &str, fallback: &str| {
        std::env::var_os(var)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(fallback))
    };
    (pick("AW_CLAUDE_HOME", ".claude"), pick("AW_CODEX_HOME", ".codex"))
}

/// 卡片上的 `conversation`；沒有 agent 或 session 的任務沒有這個欄位。
pub fn conversation(task: &Task) -> Option<Value> {
    let (claude_root, codex_root) = roots();
    conversation_in(task, &claude_root, &codex_root)
}

fn conversation_in(task: &Task, claude_root: &Path, codex_root: &Path) -> Option<Value> {
    let agent = task.agent.as_deref()?;
    let id = task.session_id.as_deref()?;
    let (tool, name) = match agent {
        "claude" => ("Claude Code".to_owned(), claude_title(claude_root, id)),
        "codex" => ("Codex".to_owned(), codex_title(codex_root, id)),
        "agy" | "antigravity" => ("Antigravity".to_owned(), None),
        other => (other.to_owned(), None),
    };
    Some(json!({
        "tool": tool,
        "name": name,
        "id": id,
        "short": id.chars().take(8).collect::<String>(),
        "more": task.sessions.len().saturating_sub(1),
    }))
}

/// Claude Code 的對話名稱：最後一個 `custom-title`（使用者自己取的）優先，
/// 沒有才用最後一個 `ai-title`。檔案：`<root>/projects/*/<session_id>.jsonl`。
pub fn claude_title(root: &Path, session_id: &str) -> Option<String> {
    // session id 會變成檔名的一部分，只收一般的 id 字元。
    if session_id.is_empty() || !session_id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
        return None;
    }
    let path = claude_path(root, session_id)?;
    let metadata = std::fs::metadata(&path).ok()?;
    let (len, mtime) = (metadata.len(), metadata.modified().ok());
    let mut files = lock(&CLAUDE_FILES);
    let entry = files.entry(path.clone()).or_default();
    if entry.len == len && entry.mtime == mtime && entry.offset > 0 {
        return entry.custom.clone().or_else(|| entry.ai.clone());
    }
    if len < entry.offset {
        *entry = ClaudeEntry::default(); // 檔案變短了：不是只往後長，從頭來
    }
    scan_claude(&path, entry);
    entry.len = len;
    entry.mtime = mtime;
    entry.custom.clone().or_else(|| entry.ai.clone())
}

fn claude_path(root: &Path, session_id: &str) -> Option<PathBuf> {
    let key = (root.to_path_buf(), session_id.to_owned());
    if let Some(path) = lock(&CLAUDE_PATHS).get(&key)
        && path.exists()
    {
        return Some(path.clone());
    }
    let projects = root.join("projects");
    let file_name = format!("{session_id}.jsonl");
    for entry in std::fs::read_dir(&projects).ok()?.flatten() {
        let candidate = entry.path().join(&file_name);
        if candidate.is_file() {
            lock(&CLAUDE_PATHS).insert(key, candidate.clone());
            return Some(candidate);
        }
    }
    None
}

/// 從上次讀到的地方接著讀，只看完整的行；便宜的長度檢查先擋掉對話內容的長行。
fn scan_claude(path: &Path, entry: &mut ClaudeEntry) {
    let Ok(mut file) = File::open(path) else { return };
    if file.seek(SeekFrom::Start(entry.offset)).is_err() {
        return;
    }
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut line: Vec<u8> = Vec::new();
    loop {
        line.clear();
        let Ok(read) = reader.read_until(b'\n', &mut line) else { break };
        if read == 0 || line.last() != Some(&b'\n') {
            break; // 結尾還沒寫完的半行，下次再讀
        }
        entry.offset += read as u64;
        if line.len() > MAX_TITLE_LINE_BYTES {
            continue;
        }
        let custom = contains(&line, b"\"type\":\"custom-title\"");
        if !custom && !contains(&line, b"\"type\":\"ai-title\"") {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&line) else { continue };
        let field = if custom { "customTitle" } else { "aiTitle" };
        let Some(title) = value.get(field).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()) else {
            continue;
        };
        if custom {
            entry.custom = Some(title.to_owned());
        } else {
            entry.ai = Some(title.to_owned());
        }
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

/// Codex 的對話名稱：`<root>/session_index.jsonl` 裡該 id 最後一行的 `thread_name`。
pub fn codex_title(root: &Path, session_id: &str) -> Option<String> {
    let path = root.join("session_index.jsonl");
    let metadata = std::fs::metadata(&path).ok()?;
    let (len, mtime) = (metadata.len(), metadata.modified().ok());
    let mut files = lock(&CODEX_FILES);
    if let Some(entry) = files.get(&path)
        && entry.len == len
        && entry.mtime == mtime
    {
        return entry.names.get(session_id).cloned();
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let mut names: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else { continue };
        let (Some(id), Some(name)) = (
            value.get("id").and_then(Value::as_str),
            value.get("thread_name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()),
        ) else {
            continue;
        };
        names.insert(id.to_owned(), name.to_owned());
    }
    let found = names.get(session_id).cloned();
    files.insert(path, CodexEntry { len, mtime, names });
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    fn write_session(root: &Path, project: &str, id: &str, lines: &[&str]) -> PathBuf {
        let dir = root.join("projects").join(project);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.jsonl"));
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        path
    }

    #[test]
    fn a_claude_custom_title_beats_an_ai_title_and_the_last_one_wins() {
        let root = tempdir().unwrap();
        let id = "aaaaaaaa-1111-2222-3333-444444444444";
        write_session(
            root.path(),
            "-some-project",
            id,
            &[
                r#"{"type":"ai-title","aiTitle":"first-ai","sessionId":"x"}"#,
                r#"{"type":"custom-title","customTitle":"發票作廢","sessionId":"x"}"#,
                r#"{"type":"user","message":"hello"}"#,
                r#"{"type":"ai-title","aiTitle":"later-ai","sessionId":"x"}"#,
                r#"{"type":"custom-title","customTitle":"最後取的名字","sessionId":"x"}"#,
                r#"{"type":"ai-title","aiTitle":"even-later-ai","sessionId":"x"}"#,
            ],
        );
        // The custom title the user picked wins over any ai title, and the last custom one wins.
        assert_eq!(claude_title(root.path(), id).as_deref(), Some("最後取的名字"));

        // No custom title: the last ai title.
        let other = "bbbbbbbb-1111-2222-3333-444444444444";
        write_session(
            root.path(),
            "-another",
            other,
            &[r#"{"type":"ai-title","aiTitle":"one","sessionId":"x"}"#, r#"{"type":"ai-title","aiTitle":"unified-dashboard-ui","sessionId":"x"}"#],
        );
        assert_eq!(claude_title(root.path(), other).as_deref(), Some("unified-dashboard-ui"));
    }

    #[test]
    fn a_claude_file_that_grows_is_read_from_where_it_stopped() {
        let root = tempdir().unwrap();
        let id = "cccccccc-1111-2222-3333-444444444444";
        let path = write_session(root.path(), "-p", id, &[r#"{"type":"ai-title","aiTitle":"old","sessionId":"x"}"#]);
        assert_eq!(claude_title(root.path(), id).as_deref(), Some("old"));
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        // A half-written last line is not read yet; once finished it counts.
        write!(file, "{{\"type\":\"custom-title\",\"customTitle\":\"new").unwrap();
        file.flush().unwrap();
        assert_eq!(claude_title(root.path(), id).as_deref(), Some("old"));
        writeln!(file, "\",\"sessionId\":\"x\"}}").unwrap();
        file.flush().unwrap();
        assert_eq!(claude_title(root.path(), id).as_deref(), Some("new"));
    }

    #[test]
    fn a_codex_name_is_the_last_thread_name_for_that_id() {
        let root = tempdir().unwrap();
        std::fs::write(
            root.path().join("session_index.jsonl"),
            concat!(
                r#"{"id":"id-one","thread_name":"舊名字","updated_at":"2026-10-01T00:00:00Z"}"#, "\n",
                r#"{"id":"id-two","thread_name":"別的對話","updated_at":"2026-10-01T00:00:00Z"}"#, "\n",
                "not json\n",
                r#"{"id":"id-one","thread_name":"確認續借與預約取書提醒","updated_at":"2026-10-02T00:00:00Z"}"#, "\n",
            ),
        )
        .unwrap();
        assert_eq!(codex_title(root.path(), "id-one").as_deref(), Some("確認續借與預約取書提醒"));
        assert_eq!(codex_title(root.path(), "id-two").as_deref(), Some("別的對話"));
        assert_eq!(codex_title(root.path(), "id-three"), None);
    }

    #[test]
    fn missing_files_and_odd_ids_mean_no_name_never_an_error() {
        let root = tempdir().unwrap();
        assert_eq!(claude_title(root.path(), "dddddddd-1111-2222-3333-444444444444"), None);
        assert_eq!(codex_title(root.path(), "anything"), None);
        // An id that could climb out of the projects folder is refused outright.
        assert_eq!(claude_title(root.path(), "../../etc/passwd"), None);
        // An empty file, and one with no title lines at all.
        let id = "eeeeeeee-1111-2222-3333-444444444444";
        write_session(root.path(), "-p", id, &[r#"{"type":"user","message":"hi"}"#]);
        assert_eq!(claude_title(root.path(), id), None);
    }

    #[test]
    fn the_conversation_block_names_the_tool_and_counts_other_sessions() {
        let claude = tempdir().unwrap();
        let codex = tempdir().unwrap();
        let id = "ffffffff-1111-2222-3333-444444444444";
        write_session(claude.path(), "-p", id, &[r#"{"type":"ai-title","aiTitle":"my-chat","sessionId":"x"}"#]);
        let mut task = crate::Task {
            id: "AW-1".to_owned(),
            project: "p".to_owned(),
            title: "t".to_owned(),
            state: crate::State::Working,
            summary: String::new(),
            next: String::new(),
            ask: String::new(),
            details: Vec::new(),
            updated_at: chrono::Utc::now(),
            directory: PathBuf::from("/tmp"),
            branch: None,
            dirty: None,
            agent: Some("claude".to_owned()),
            session_id: Some(id.to_owned()),
            sessions: Vec::new(),
            kickoff: None,
        };
        task.sessions = vec![
            crate::TaskSession { agent: "claude".to_owned(), session_id: id.to_owned(), last_seen: chrono::Utc::now() },
            crate::TaskSession { agent: "codex".to_owned(), session_id: "zzz".to_owned(), last_seen: chrono::Utc::now() },
        ];
        let value = conversation_in(&task, claude.path(), codex.path()).unwrap();
        assert_eq!(value["tool"], "Claude Code");
        assert_eq!(value["name"], "my-chat");
        assert_eq!(value["short"], "ffffffff");
        assert_eq!(value["more"], 1);

        task.agent = Some("agy".to_owned());
        let value = conversation_in(&task, claude.path(), codex.path()).unwrap();
        assert_eq!((value["tool"].clone(), value["name"].clone()), ("Antigravity".into(), serde_json::Value::Null));
        task.agent = None;
        assert!(conversation_in(&task, claude.path(), codex.path()).is_none());
    }
}
