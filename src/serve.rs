use std::collections::HashMap;
use std::env;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use clap::ValueEnum;
use serde::Deserialize;
use tiny_http::{Header, Method, Response, Server};

use crate::{
    AddRequest, JournalBuildOptions, JournalDay, JournalSummary, KickAgent, KickOptions, State,
    Store, Summarizer,
};

const BOARD_HTML: &str = include_str!("board.html");
const DIARY_HTML: &str = include_str!("diary.html");

/// A board button never sends more than a few hundred bytes; anything larger is
/// a mistake or an attack, and reading it would only waste memory.
const MAX_BODY_BYTES: usize = 64 * 1024;

pub fn run(store: &Store, port: u16) -> Result<()> {
    let address = format!("127.0.0.1:{port}");
    let server =
        Server::http(&address).map_err(|error| anyhow!("could not bind {address}: {error}"))?;
    println!("aw board on http://{address} (Ctrl-C to stop)");

    // Items added from the board fall back to the directory `aw serve` runs in,
    // exactly as `aw add` falls back to the shell's.
    let current_dir = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    for mut request in server.incoming_requests() {
        // Binding to 127.0.0.1 is not enough on its own: a page on evil.com
        // whose DNS flips to 127.0.0.1 becomes same-origin with this board and
        // may set X-AW freely. Only the browser's Host header still names the
        // original site, so every route — the page itself included — is served
        // only when Host is this local board.
        if !host_header(&request).is_some_and(|host| host_is_local(&host, port)) {
            let _ = request.respond(page(
                "unexpected Host header".to_owned(),
                "text/plain; charset=utf-8",
                403,
            ));
            continue;
        }
        let url = request.url().to_owned();
        let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
        let method = request.method().clone();
        let response = match (&method, path) {
            (Method::Get, "/" | "/index.html") => {
                page(BOARD_HTML.to_owned(), "text/html; charset=utf-8", 200)
            }
            (Method::Get, "/diary") => page(DIARY_HTML.to_owned(), "text/html; charset=utf-8", 200),
            (Method::Get, "/tasks.json") => match tasks_json(store) {
                Ok(payload) => page(payload, "application/json", 200),
                Err(error) => error_page(error),
            },
            // The month is the only thing a caller supplies here, so a failure
            // is the request's to fix, not the server's.
            (Method::Get, "/journal.json") => match journal_response(store, query) {
                Ok(payload) => page(payload, "application/json", 200),
                Err(error) => json_error(error, 400),
            },
            // The X-AW header forces a CORS preflight, which this server never
            // answers — so cross-origin pages cannot fire these state changes.
            (Method::Post, "/state") if has_aw_header(&request) => json_result(
                state_from_query(query).and_then(|state| set_state(store, query, state)),
            ),
            (Method::Post, "/add") if has_aw_header(&request) => match read_body(&mut request) {
                Ok(Some(body)) => match add_task(store, &body, &current_dir) {
                    Ok(payload) => page(payload, "application/json", 200),
                    // Only the caller's own JSON can fail here, so it is a 400.
                    Err(error) => json_error(error, 400),
                },
                Ok(None) => oversized_page(),
                Err(error) => error_page(error),
            },
            (Method::Post, "/kick") if has_aw_header(&request) => {
                json_result(kick_task(store, query))
            }
            (Method::Post, "/remove") if has_aw_header(&request) => {
                json_result(remove_task(store, query))
            }
            (Method::Post, "/state" | "/add" | "/kick" | "/remove") => {
                page("missing X-AW header".to_owned(), "text/plain", 403)
            }
            _ => page("not found".to_owned(), "text/plain; charset=utf-8", 404),
        };
        let _ = request.respond(response);
    }
    Ok(())
}

/// Handle a board button: flip a task's state without touching its worktree
/// binding (the server's cwd is unrelated to the task's directory).
pub fn set_state(store: &Store, query: &str, state: State) -> Result<String> {
    let Some(id) = query_param(query, "id") else {
        bail!("missing id parameter");
    };
    let task = store.edit(&id, |task| {
        task.state = state;
        if state == State::Done {
            task.next.clear();
            task.ask.clear();
        }
        task.updated_at = Utc::now();
        Ok(())
    })?;
    serde_json::to_string(&task).context("could not serialize task")
}

/// `POST /state` generalises the done/reopen buttons to any column the kanban
/// view can drop a card into.
fn state_from_query(query: &str) -> Result<State> {
    let Some(value) = query_param(query, "state") else {
        bail!("missing state parameter");
    };
    State::from_str(&value, true).map_err(|_| anyhow!("unknown state {value:?}"))
}

/// Queue a task from the board's add form.
pub fn add_task(store: &Store, body: &str, current_dir: &Path) -> Result<String> {
    #[derive(Debug, Deserialize)]
    struct AddBody {
        title: Option<String>,
        project: Option<String>,
        dir: Option<String>,
        summary: Option<String>,
        next: Option<String>,
    }

    let body: AddBody =
        serde_json::from_str(body).context("could not read the request body as JSON")?;
    let task = crate::add_backlog(
        store,
        AddRequest {
            id: None,
            title: body.title.unwrap_or_default(),
            project: body.project,
            dir: body.dir,
            summary: body.summary,
            next: body.next,
        },
        current_dir,
    )?;
    serde_json::to_string(&task).context("could not serialize task")
}

/// Launch an agent on a queued task, the board's kick-off button.
pub fn kick_task(store: &Store, query: &str) -> Result<String> {
    let Some(id) = query_param(query, "id") else {
        bail!("missing id parameter");
    };
    let agent = match query_param(query, "agent") {
        Some(value) => KickAgent::from_str(&value, true)
            .map_err(|_| anyhow!("unknown agent {value:?}; use claude or codex"))?,
        None => KickAgent::Claude,
    };
    let worktree = query_param(query, "worktree")
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    let result = crate::kick(
        store,
        &id,
        KickOptions {
            agent,
            worktree,
            print: false,
            extra: Vec::new(),
        },
    )?;
    let payload = serde_json::json!({
        "task": result.task,
        "handle": result.handle,
        "log": result.log,
        "follow": result.follow(),
    });
    serde_json::to_string(&payload).context("could not serialize the kick-off")
}

/// Drop a queued task, the board's delete button. Only backlog items qualify.
pub fn remove_task(store: &Store, query: &str) -> Result<String> {
    let Some(id) = query_param(query, "id") else {
        bail!("missing id parameter");
    };
    store.remove_backlog(&id)?;
    Ok(serde_json::json!({ "removed": id }).to_string())
}

/// One query parameter, percent-decoded. Task IDs and state names are all this
/// server takes, so `%XX` and `+` are the whole grammar — no crate needed.
fn query_param(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .find_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            (name == key).then(|| percent_decode(value))
        })
        .filter(|value| !value.is_empty())
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let pair = std::str::from_utf8(&bytes[index + 1..index + 3])
                    .ok()
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok());
                match pair {
                    Some(byte) => {
                        decoded.push(byte);
                        index += 3;
                    }
                    None => {
                        decoded.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Read a POST body, or `None` when it is bigger than a board button could
/// possibly send.
fn read_body(request: &mut tiny_http::Request) -> Result<Option<String>> {
    if request
        .body_length()
        .is_some_and(|length| length > MAX_BODY_BYTES)
    {
        return Ok(None);
    }
    let mut body = String::new();
    request
        .as_reader()
        .take(MAX_BODY_BYTES as u64 + 1)
        .read_to_string(&mut body)
        .context("could not read the request body")?;
    if body.len() > MAX_BODY_BYTES {
        return Ok(None);
    }
    Ok(Some(body))
}

fn host_header(request: &tiny_http::Request) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv("host"))
        .map(|header| header.value.as_str().to_owned())
}

/// Whether a Host header names this board. Anything else — a rebound domain
/// above all — is refused, so only a page actually loaded from localhost can
/// talk to the server.
fn host_is_local(host: &str, port: u16) -> bool {
    let host = host.trim();
    // A trailing `:digits` is the port; an IPv6 literal keeps its brackets, so
    // `[::1]` alone never looks like one.
    let (name, declared) = match host.rsplit_once(':') {
        Some((name, value))
            if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            (name, Some(value))
        }
        _ => (host, None),
    };
    if !["127.0.0.1", "localhost", "[::1]"]
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(name))
    {
        return false;
    }
    match declared {
        Some(declared) => declared.parse::<u16>().is_ok_and(|value| value == port),
        // A Host without a port means the scheme's default.
        None => port == 80,
    }
}

fn has_aw_header(request: &tiny_http::Request) -> bool {
    request
        .headers()
        .iter()
        .any(|header| header.field.equiv("x-aw"))
}

fn json_result(result: Result<String>) -> Response<Cursor<Vec<u8>>> {
    match result {
        Ok(payload) => page(payload, "application/json", 200),
        Err(error) => error_page(error),
    }
}

fn error_page(error: anyhow::Error) -> Response<Cursor<Vec<u8>>> {
    json_error(error, 500)
}

fn json_error(error: anyhow::Error, status: u16) -> Response<Cursor<Vec<u8>>> {
    let body = serde_json::json!({ "error": error.to_string() }).to_string();
    page(body, "application/json", status)
}

fn oversized_page() -> Response<Cursor<Vec<u8>>> {
    page(
        format!("request body larger than {} KiB", MAX_BODY_BYTES / 1024),
        "text/plain",
        413,
    )
}

pub fn tasks_json(store: &Store) -> Result<String> {
    let tasks = store.list()?;
    let mut values = Vec::with_capacity(tasks.len());
    for task in &tasks {
        let pings = store.pings(&task.id).unwrap_or_default();
        let mut value = serde_json::to_value(task).context("could not serialize task")?;
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "time_seconds".to_owned(),
                crate::active_seconds(&pings, 300).into(),
            );
            object.insert("last_ping".to_owned(), pings.last().copied().into());
            // The board only ever prints bullets, and half of them are still
            // bare strings on disk. Flattening here keeps one shape for it to
            // render; timestamps reach the diary through /journal.json.
            if !task.details.is_empty() {
                let bullets: Vec<serde_json::Value> = task
                    .details
                    .iter()
                    .map(|detail| serde_json::Value::from(detail.text()))
                    .collect();
                object.insert("details".to_owned(), bullets.into());
            }
        }
        values.push(value);
    }
    let payload = serde_json::json!({
        "generated_at": Utc::now(),
        "tasks": values,
        // The add form needs to know which projects exist and where they live.
        "projects": crate::project_homes(&tasks),
    });
    serde_json::to_string(&payload).context("could not serialize tasks")
}

/// The diary's month feed: one entry per local day that has anything to show.
/// Read-only, like `/tasks.json`, so it needs no X-AW header — the Host guard
/// above is what keeps another origin from reading it.
pub fn journal_json(store: &Store, query: &str) -> Result<String> {
    let (month, days) = journal_days(store, query)?;
    journal_payload(&month, &days)
}

/// What the route itself answers: the same payload, served from whatever caches
/// exist right now, plus a background rebuild of the days that have moved on
/// since they were last summarized. Kept apart from `journal_json` so the
/// payload can be tested without any chance of reaching for a model.
fn journal_response(store: &Store, query: &str) -> Result<String> {
    let (month, days) = journal_days(store, query)?;
    start_refresh(store, &days);
    journal_payload(&month, &days)
}

fn journal_days(store: &Store, query: &str) -> Result<(String, Vec<JournalDay>)> {
    let Some(month) = query_param(query, "month") else {
        bail!("missing month parameter; use ?month=YYYY-MM");
    };
    let days = crate::journal_month(store, &month)?;
    Ok((month, days))
}

fn journal_payload(month: &str, days: &[JournalDay]) -> Result<String> {
    let payload = serde_json::json!({
        "generated_at": Utc::now(),
        "month": month,
        "days": days,
    });
    serde_json::to_string(&payload).context("could not serialize the journal")
}

/// How long a day waits before another page view may spend a model call on it.
/// Opening the diary must not queue a build per refresh; five minutes is longer
/// than a build takes and shorter than a stretch of work worth resummarizing.
const REFRESH_DEBOUNCE: Duration = Duration::from_secs(300);

/// What the background refresh remembers between requests: whether a thread is
/// already working, and when each day was last handed to the summarizer.
#[derive(Debug, Default)]
struct RefreshState {
    running: bool,
    started: HashMap<String, Instant>,
}

static REFRESH: LazyLock<Mutex<RefreshState>> =
    LazyLock::new(|| Mutex::new(RefreshState::default()));

/// A poisoned lock here means a refresh thread panicked, which says nothing
/// about the bookkeeping inside — the next page view should still get its
/// summaries rebuilt rather than inherit the panic.
fn refresh_state() -> MutexGuard<'static, RefreshState> {
    REFRESH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Which of a month's days a page view should rebuild behind the reader: the
/// ones a build would write again, minus the ones already handed to the
/// summarizer inside the debounce window. Pure, so the decision is testable
/// without ever starting the thread that acts on it.
fn dates_needing_refresh(
    days: &[(&JournalDay, Option<JournalSummary>)],
    started: &HashMap<String, Instant>,
    now: Instant,
) -> Vec<String> {
    days.iter()
        .filter(|(day, cached)| crate::journal_cache_is_stale(cached.as_ref(), day))
        .map(|(day, _)| day.date.clone())
        .filter(|date| {
            started
                .get(date)
                .is_none_or(|last| now.duration_since(*last) >= REFRESH_DEBOUNCE)
        })
        .collect()
}

/// Rebuild the month's stale days in the background. The response has already
/// been decided by the time this runs: the reader gets today's summary as it
/// stood, and the model call that brings it up to date lands on the next view.
/// One thread at a time, so a slow model cannot stack up builds behind a reader
/// clicking through months.
fn start_refresh(store: &Store, days: &[JournalDay]) {
    let cached: Vec<(&JournalDay, Option<JournalSummary>)> = days
        .iter()
        .map(|day| (day, store.journal_summary(&day.date)))
        .collect();
    let now = Instant::now();
    let mut state = refresh_state();
    if state.running {
        return;
    }
    let dates = dates_needing_refresh(&cached, &state.started, now);
    if dates.is_empty() {
        return;
    }
    for date in &dates {
        state.started.insert(date.clone(), now);
    }
    state.running = true;
    drop(state);

    let root = store.root().to_owned();
    std::thread::spawn(move || {
        let store = Store::new(root);
        let summarizer = Summarizer::from_environment();
        for date in dates {
            let options = JournalBuildOptions {
                date: Some(date.clone()),
                ..JournalBuildOptions::default()
            };
            // A model outage is the ordinary case here, not an incident: the day
            // keeps the summary it had and the next view tries again.
            match crate::build_journal(&store, &options, &summarizer) {
                Ok(build) => {
                    for warning in &build.warnings {
                        eprintln!("{warning}");
                    }
                }
                Err(error) => eprintln!("journal refresh {date} failed: {error}"),
            }
        }
        refresh_state().running = false;
    });
}

fn page(body: String, content_type: &str, status: u16) -> Response<Cursor<Vec<u8>>> {
    Response::from_string(body)
        .with_status_code(status)
        .with_header(
            Header::from_bytes(&b"Content-Type"[..], content_type.as_bytes())
                .expect("static header is valid"),
        )
        .with_header(
            Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..])
                .expect("static header is valid"),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Detail, State, Task};
    use std::path::PathBuf;
    use tempfile::tempdir;

    fn task(id: &str, state: State) -> Task {
        Task {
            id: id.to_owned(),
            project: "ClinicBase".to_owned(),
            title: "Fix invoice rounding".to_owned(),
            state,
            summary: "Found the rounding point".to_owned(),
            next: "Run invoice specs".to_owned(),
            ask: String::new(),
            details: Vec::new(),
            updated_at: Utc::now(),
            directory: PathBuf::from("/tmp/clinicbase"),
            branch: Some("cb-142".to_owned()),
            dirty: Some(true),
            agent: None,
            session_id: None,
            sessions: Vec::new(),
            kickoff: None,
        }
    }

    #[test]
    fn board_done_button_completes_a_task_and_clears_its_cues() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let mut fixture = task("CB-1", State::Review);
        fixture.ask = "A or B?".to_owned();
        store.save(&fixture).unwrap();

        set_state(&store, "id=CB-1", State::Done).unwrap();

        let done = store.load("CB-1").unwrap();
        assert_eq!(done.state, State::Done);
        assert!(done.next.is_empty());
        assert!(done.ask.is_empty());

        set_state(&store, "id=CB-1", State::Working).unwrap();
        assert_eq!(store.load("CB-1").unwrap().state, State::Working);

        let missing = set_state(&store, "", State::Done).unwrap_err();
        assert!(missing.to_string().contains("missing id"));
    }

    #[test]
    fn tasks_json_keeps_done_tasks_so_the_board_can_toggle_them() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        store.save(&task("CB-1", State::Working)).unwrap();
        store.save(&task("CB-2", State::Done)).unwrap();

        let payload = tasks_json(&store).unwrap();

        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(value["tasks"].as_array().unwrap().len(), 2);
        assert!(value["generated_at"].is_string());
        // The add form picks a project from this list.
        assert_eq!(value["projects"][0]["name"], "ClinicBase");
    }

    #[test]
    fn tasks_json_flattens_bullets_so_the_board_can_print_them() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let mut fixture = task("CB-1", State::Working);
        fixture.details = vec![
            Detail::Plain("舊的紀錄".to_owned()),
            Detail::now("補上迴歸測試".to_owned()),
        ];
        store.save(&fixture).unwrap();

        let value: serde_json::Value = serde_json::from_str(&tasks_json(&store).unwrap()).unwrap();

        // The board renders each bullet as a string; the timestamps behind them
        // reach the diary through /journal.json instead.
        assert_eq!(value["tasks"][0]["details"][0], "舊的紀錄");
        assert_eq!(value["tasks"][0]["details"][1], "補上迴歸測試");
    }

    #[test]
    fn journal_endpoint_reports_a_day_and_refuses_a_bad_month() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let at: chrono::DateTime<Utc> = "2026-09-08T02:30:00Z".parse().unwrap();
        // Whatever the machine's timezone, the diary files this by its local
        // day — so the expectations are derived the same way the code is.
        let local = at.with_timezone(&chrono::Local);
        let month = local.format("%Y-%m").to_string();
        let mut fixture = task("CB-1", State::Done);
        fixture.updated_at = at;
        fixture.details = vec![Detail::Timed {
            at,
            text: "修好發票四捨五入。".to_owned(),
        }];
        store.save(&fixture).unwrap();

        let payload = journal_json(&store, &format!("month={month}")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();

        assert_eq!(value["month"], month);
        assert!(value["generated_at"].is_string());
        let days = value["days"].as_array().unwrap();
        assert_eq!(days.len(), 1);
        assert_eq!(days[0]["date"], local.format("%Y-%m-%d").to_string());
        assert_eq!(days[0]["headline"], "修好發票四捨五入。");
        assert_eq!(days[0]["seconds"], 0);
        assert_eq!(days[0]["tasks"][0]["id"], "CB-1");
        assert_eq!(days[0]["tasks"][0]["project"], "ClinicBase");
        assert_eq!(days[0]["tasks"][0]["done_today"], true);
        assert_eq!(days[0]["tasks"][0]["state"], "done");
        // No summary has been built for this day, so the page is told to fall
        // back to the bullets rather than render an empty summary.
        assert!(days[0]["mark"].is_null());
        assert!(days[0]["summary"].is_null());
        // Per-item importance is gone: the summary carries one distilled
        // sentence per project, and the raw items are the record behind it.
        assert!(
            days[0]["tasks"][0]["items"][0].get("important").is_none(),
            "{}",
            days[0]["tasks"][0]["items"][0]
        );
        assert_eq!(
            days[0]["tasks"][0]["items"][0]["text"],
            "修好發票四捨五入。"
        );
        assert_eq!(
            days[0]["tasks"][0]["items"][0]["at"],
            "2026-09-08T02:30:00Z"
        );

        // The month is the caller's to get right, and the route answers 400.
        let bad = journal_json(&store, "month=2026-13")
            .unwrap_err()
            .to_string();
        assert!(bad.contains("invalid month"), "{bad}");
        let missing = journal_json(&store, "").unwrap_err().to_string();
        assert!(missing.contains("missing month"), "{missing}");
    }

    #[test]
    fn state_endpoint_moves_a_card_to_any_column() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        store.save(&task("CB-1", State::Working)).unwrap();

        let state = state_from_query("id=CB-1&state=backlog").unwrap();
        set_state(&store, "id=CB-1&state=backlog", state).unwrap();
        assert_eq!(store.load("CB-1").unwrap().state, State::Backlog);

        let unknown = state_from_query("id=CB-1&state=parked")
            .unwrap_err()
            .to_string();
        assert!(unknown.contains("unknown state"), "{unknown}");
        let missing = state_from_query("id=CB-1").unwrap_err().to_string();
        assert!(missing.contains("missing state"), "{missing}");
    }

    #[test]
    fn add_endpoint_queues_an_item_and_rejects_an_empty_title() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let workspace = tempdir().unwrap();

        let payload = add_task(
            &store,
            &format!(
                r#"{{"title":"發票四捨五入","project":"ClinicBase","dir":{}}}"#,
                serde_json::to_string(&workspace.path().display().to_string()).unwrap()
            ),
            workspace.path(),
        )
        .unwrap();

        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(value["state"], "backlog");
        assert_eq!(value["project"], "ClinicBase");
        assert_eq!(value["title"], "發票四捨五入");

        let empty = add_task(&store, r#"{"title":"  "}"#, workspace.path())
            .unwrap_err()
            .to_string();
        assert!(empty.contains("needs a title"), "{empty}");
    }

    #[test]
    fn remove_endpoint_only_deletes_queued_items() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        store.save(&task("CB-1", State::Backlog)).unwrap();
        store.save(&task("CB-2", State::Working)).unwrap();

        let payload = remove_task(&store, "id=CB-1").unwrap();
        assert_eq!(payload, r#"{"removed":"CB-1"}"#);
        assert!(!store.contains("CB-1").unwrap());

        let refused = remove_task(&store, "id=CB-2").unwrap_err().to_string();
        assert!(refused.contains("only backlog items"), "{refused}");
        assert!(store.contains("CB-2").unwrap());

        let missing = remove_task(&store, "").unwrap_err().to_string();
        assert!(missing.contains("missing id"), "{missing}");
    }

    #[test]
    fn kick_endpoint_refuses_a_done_task_and_an_unknown_agent() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        store.save(&task("CB-1", State::Done)).unwrap();

        let done = kick_task(&store, "id=CB-1").unwrap_err().to_string();
        assert!(done.contains("is done"), "{done}");

        let agent = kick_task(&store, "id=CB-1&agent=gpt")
            .unwrap_err()
            .to_string();
        assert!(agent.contains("unknown agent"), "{agent}");
    }

    #[test]
    fn only_a_local_host_header_is_accepted() {
        assert!(host_is_local("127.0.0.1:7337", 7337));
        assert!(host_is_local("localhost:7337", 7337));
        assert!(host_is_local("LocalHost:7337", 7337));
        assert!(host_is_local("[::1]:7337", 7337));

        // A rebound domain resolving to 127.0.0.1 still names itself here.
        assert!(!host_is_local("evil.com:7337", 7337));
        assert!(!host_is_local("localhost.evil.com:7337", 7337));
        // Wrong port: another local service, not this board.
        assert!(!host_is_local("127.0.0.1:9999", 7337));
        // A bare host only means this board when it is on the default port.
        assert!(!host_is_local("127.0.0.1", 7337));
        assert!(host_is_local("127.0.0.1", 80));
        assert!(host_is_local("[::1]", 80));
        assert!(!host_is_local("", 7337));
    }

    #[test]
    fn only_the_days_a_build_would_rewrite_are_refreshed_behind_the_page() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let at: chrono::DateTime<Utc> = "2026-09-08T02:30:00Z".parse().unwrap();
        let local = at.with_timezone(&chrono::Local);
        let month = local.format("%Y-%m").to_string();
        let mut fixture = task("CB-1", State::Working);
        fixture.updated_at = at;
        fixture.details = vec![Detail::Timed {
            at,
            text: "修好發票四捨五入。".to_owned(),
        }];
        store.save(&fixture).unwrap();
        let days = crate::journal_month(&store, &month).unwrap();
        let day = &days[0];

        let summary = |input_hash: String, version: u32| JournalSummary {
            version,
            headline: "修好發票四捨五入".to_owned(),
            mark: None,
            projects: vec![crate::ProjectSummary {
                project: "ClinicBase".to_owned(),
                bullets: vec!["處理發票金額的計算".to_owned()],
            }],
            input_hash,
            generated_at: Utc::now(),
            command: "stub".to_owned(),
        };
        let fresh = summary(crate::journal_material_hash(day), 4);
        let now = Instant::now();
        let quiet = HashMap::new();

        // No cache at all, and a cache whose day has moved on since: both are
        // days a build would write, so both are worth a model call.
        assert_eq!(
            dates_needing_refresh(&[(day, None)], &quiet, now),
            vec![day.date.clone()]
        );
        assert_eq!(
            dates_needing_refresh(
                &[(day, Some(summary("0000000000000000".to_owned(), 4)))],
                &quiet,
                now
            ),
            vec![day.date.clone()]
        );
        // A cache from an older `aw` is invisible to the page, so it is exactly
        // the case a refresh has to fix.
        assert_eq!(
            dates_needing_refresh(
                &[(day, Some(summary(crate::journal_material_hash(day), 3)))],
                &quiet,
                now
            ),
            vec![day.date.clone()]
        );

        // A day that is already up to date costs nothing.
        assert!(dates_needing_refresh(&[(day, Some(fresh))], &quiet, now).is_empty());

        // And a day handed to the summarizer moments ago is left alone until the
        // debounce window passes, so refreshing the page cannot spam the model.
        let just_started = HashMap::from([(day.date.clone(), now)]);
        assert!(dates_needing_refresh(&[(day, None)], &just_started, now).is_empty());
        assert_eq!(
            dates_needing_refresh(&[(day, None)], &just_started, now + REFRESH_DEBOUNCE),
            vec![day.date.clone()]
        );
    }

    #[test]
    fn query_parameters_are_percent_decoded() {
        assert_eq!(query_param("id=AW-0001", "id").unwrap(), "AW-0001");
        assert_eq!(
            query_param("id=%E8%A9%A6%E8%A9%A6&state=done", "id").unwrap(),
            "試試"
        );
        assert_eq!(query_param("q=a+b", "q").unwrap(), "a b");
        assert_eq!(query_param("id=&state=done", "id"), None);
        assert_eq!(query_param("state=done", "id"), None);
        // A stray percent is data, not a decoding failure.
        assert_eq!(query_param("id=100%", "id").unwrap(), "100%");
    }
}
