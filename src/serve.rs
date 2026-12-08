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

use crate::milestones::{self, MilestoneStage};
use crate::{
    AddRequest, JournalBuildOptions, JournalDay, JournalSummary, KickAgent, KickOptions, State,
    Store, Summarizer,
};

const BOARD_HTML: &str = include_str!("board.html");
const DIARY_HTML: &str = include_str!("diary.html");
const TIME_HTML: &str = include_str!("time.html");
const MILESTONES_HTML: &str = include_str!("milestones.html");
// Shared by all pages: tokens, shell and components (css), helpers and tab wiring (js).
const AW_CSS: &str = include_str!("aw.css");
const AW_JS: &str = include_str!("aw.js");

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
            (Method::Get, "/time") => page(TIME_HTML.to_owned(), "text/html; charset=utf-8", 200),
            (Method::Get, "/milestones") => {
                page(MILESTONES_HTML.to_owned(), "text/html; charset=utf-8", 200)
            }
            (Method::Get, "/aw.css") => page(AW_CSS.to_owned(), "text/css; charset=utf-8", 200),
            (Method::Get, "/aw.js") => {
                page(AW_JS.to_owned(), "text/javascript; charset=utf-8", 200)
            }
            (Method::Get, "/tasks.json") => match tasks_json(store) {
                Ok(payload) => page(payload, "application/json", 200),
                Err(error) => error_page(error),
            },
            (Method::Get, "/milestones.json") => match milestones_json(store) {
                Ok(payload) => page(payload, "application/json", 200),
                Err(error) => error_page(error),
            },
            // The month is the only thing a caller supplies here, so a failure
            // is the request's to fix, not the server's.
            (Method::Get, "/journal.json") => match journal_response(store, query) {
                Ok(payload) => page(payload, "application/json", 200),
                Err(error) => json_error(error, 400),
            },
            // Dates are the caller's to get right, so a failure is a 400.
            (Method::Get, "/time.json") => match time_json(store, query) {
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
            (Method::Get, "/report.json") => match report_json(store, query) {
                Ok(payload) => page(payload, "application/json", 200),
                Err(error) => json_error(error, 400),
            },
            (Method::Get, "/report.tsv") => match report_tsv(store, query) {
                Ok((body, filename)) => page(body, "text/tab-separated-values; charset=utf-8", 200)
                    .with_header(
                        Header::from_bytes(
                            &b"Content-Disposition"[..],
                            format!("attachment; filename=\"{filename}\"").as_bytes(),
                        )
                        .expect("filename is plain ASCII"),
                    ),
                Err(error) => json_error(error, 400),
            },
            (Method::Post, "/billable") if has_aw_header(&request) => {
                match set_billable(store, query) {
                    Ok(payload) => page(payload, "application/json", 200),
                    Err(error) => json_error(error, 400),
                }
            }
            (Method::Post, "/state" | "/add" | "/kick" | "/remove" | "/billable") => {
                page("missing X-AW header".to_owned(), "text/plain", 403)
            }
            (Method::Post, p) if parse_milestone_item_action(p).is_some() => {
                if !has_aw_header(&request) && !has_json_content_type(&request) {
                    page("missing X-AW header".to_owned(), "text/plain", 403)
                } else {
                    let (mid, iid, action) = parse_milestone_item_action(p).unwrap();
                    match read_body(&mut request) {
                        Ok(Some(body)) => match action {
                            "stage" => match set_milestone_stage(store, &mid, &iid, &body) {
                                Ok(payload) => page(payload, "application/json", 200),
                                Err(error) => json_error(error, 400),
                            },
                            "check" => match set_milestone_check(store, &mid, &iid, &body) {
                                Ok(payload) => page(payload, "application/json", 200),
                                Err(error) => json_error(error, 400),
                            },
                            "kick" => {
                                match kick_milestone_item(store, &mid, &iid, &body, &current_dir) {
                                    Ok(payload) => page(payload, "application/json", 200),
                                    Err(error) => json_error(error, 400),
                                }
                            }
                            _ => page("not found".to_owned(), "text/plain; charset=utf-8", 404),
                        },
                        Ok(None) => oversized_page(),
                        Err(error) => error_page(error),
                    }
                }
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
    // puma-dev proxies `aw.test` to this port with the original Host header,
    // so that one name is accepted with no port or :443 and nowhere else —
    // never on :80 or this server's own port, and no other `.test` name or
    // lookalike domain.
    if name.eq_ignore_ascii_case("aw.test") {
        return matches!(declared, None | Some("443"));
    }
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

fn has_json_content_type(request: &tiny_http::Request) -> bool {
    request.headers().iter().any(|header| {
        header.field.equiv("content-type")
            && header
                .value
                .as_str()
                .to_ascii_lowercase()
                .starts_with("application/json")
    })
}

fn parse_milestone_item_action(path: &str) -> Option<(String, String, &str)> {
    let rest = path.strip_prefix("/api/milestones/")?;
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 4 || parts[1] != "items" {
        return None;
    }
    let action = parts[3];
    if !matches!(action, "stage" | "check" | "kick") {
        return None;
    }
    Some((percent_decode(parts[0]), percent_decode(parts[2]), action))
}

pub fn milestones_json(store: &Store) -> Result<String> {
    let payload = milestones::build_payload(store)?;
    serde_json::to_string(&payload).context("could not serialize milestones")
}

pub fn set_milestone_stage(store: &Store, mid: &str, iid: &str, body: &str) -> Result<String> {
    #[derive(Debug, Deserialize)]
    struct StageBody {
        stage: MilestoneStage,
    }
    let parsed: StageBody =
        serde_json::from_str(body).context("could not read stage request body as JSON")?;
    let updated = milestones::set_stage(store, mid, iid, parsed.stage)?;
    serde_json::to_string(&updated).context("could not serialize milestone")
}

pub fn set_milestone_check(store: &Store, mid: &str, iid: &str, body: &str) -> Result<String> {
    #[derive(Debug, Deserialize)]
    struct CheckBody {
        index: usize,
        done: bool,
    }
    let parsed: CheckBody =
        serde_json::from_str(body).context("could not read check request body as JSON")?;
    let updated = milestones::set_check_zero_based(store, mid, iid, parsed.index, parsed.done)?;
    serde_json::to_string(&updated).context("could not serialize milestone")
}

pub fn kick_milestone_item(
    store: &Store,
    mid: &str,
    iid: &str,
    body: &str,
    current_dir: &Path,
) -> Result<String> {
    #[derive(Debug, Default, Deserialize)]
    struct KickBody {
        agent: Option<String>,
        worktree: Option<bool>,
    }
    let parsed: KickBody = if body.trim().is_empty() {
        KickBody::default()
    } else {
        serde_json::from_str(body).context("could not read kick request body as JSON")?
    };
    let agent = match parsed.agent {
        Some(value) => KickAgent::from_str(&value, true)
            .map_err(|_| anyhow!("unknown agent {value:?}; use claude or codex"))?,
        None => KickAgent::Claude,
    };
    let worktree = parsed.worktree.unwrap_or(false);
    let result = milestones::kick_item(
        store,
        mid,
        iid,
        KickOptions {
            agent,
            worktree,
            print: false,
            extra: Vec::new(),
        },
        current_dir,
    )?;
    serde_json::to_string(&serde_json::json!({
        "aw_id": result.aw_id,
        "milestone": result.milestone,
    }))
    .context("could not serialize milestone kick result")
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
                crate::active_seconds(&pings, crate::IDLE_GAP_SECONDS).into(),
            );
            object.insert("last_ping".to_owned(), pings.last().copied().into());
            // Which conversation and which tool the card belongs to. Only for
            // what the board shows (unfinished, or finished within a week):
            // resolving it reads the tools' own files.
            let shown = task.state != State::Done || Utc::now() - task.updated_at < chrono::TimeDelta::days(7);
            if shown && let Some(conversation) = crate::conversation::conversation(task) {
                object.insert("conversation".to_owned(), conversation);
            }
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

/// The time tab's feed for `from`..=`to`. Read-only like the other feeds.
/// `hide` is the sidebar's unticked projects, newline-separated, so every
/// number on the page (the heat map and wall-clock time included) is computed
/// without them rather than patched up in the browser. `only_billable=1` does
/// the same for every project that is not marked billable.
pub fn time_json(store: &Store, query: &str) -> Result<String> {
    let (from, to, hidden, only_billable) = time_params(query)?;
    let report = crate::time_report(store, &from, &to, &hidden, only_billable)?;
    serde_json::to_string(&report).context("could not serialize the time report")
}

/// The query every time-page feed shares: range, hidden projects, billable-only.
fn time_params(query: &str) -> Result<(String, String, Vec<String>, bool)> {
    let (Some(from), Some(to)) = (query_param(query, "from"), query_param(query, "to")) else {
        bail!("缺少日期；用 ?from=YYYY-MM-DD&to=YYYY-MM-DD");
    };
    let hidden: Vec<String> = query_param(query, "hide")
        .map(|value| value.lines().map(str::to_owned).collect())
        .unwrap_or_default();
    let only_billable = query_param(query, "only_billable").is_some_and(|value| value == "1");
    Ok((from, to, hidden, only_billable))
}

/// The work-hours report for the range, as JSON for the preview. It only ever
/// holds billable projects, so `only_billable` is deliberately not read here.
pub fn report_json(store: &Store, query: &str) -> Result<String> {
    let (from, to, hidden, _) = time_params(query)?;
    let report = crate::work_report(store, &from, &to, &hidden)?;
    serde_json::to_string(&report).context("could not serialize the work report")
}

/// The same report as the TSV a spreadsheet takes, with its download file name.
pub fn report_tsv(store: &Store, query: &str) -> Result<(String, String)> {
    let (from, to, hidden, _) = time_params(query)?;
    let report = crate::work_report(store, &from, &to, &hidden)?;
    Ok((crate::work_report_tsv(&report), report.filename))
}

/// Mark or unmark a project as billable; answers with the new list.
pub fn set_billable(store: &Store, query: &str) -> Result<String> {
    let project = query_param(query, "project").unwrap_or_default();
    if project.trim().is_empty() {
        bail!("missing project parameter");
    }
    let on = match query_param(query, "on").as_deref() {
        Some("1") => true,
        Some("0") => false,
        _ => bail!("on must be 1 or 0"),
    };
    let projects = store.set_billable(&project, on)?;
    serde_json::to_string(&projects).context("could not serialize the billable list")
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
    fn aw_test_is_accepted_only_without_a_port_or_on_443() {
        // puma-dev proxies aw.test with its Host header: no port or :443.
        assert!(host_is_local("aw.test", 7337));
        assert!(host_is_local("AW.test", 7337));
        assert!(host_is_local("aw.test:443", 7337));
        // Not :80, not on this server's own port, not another .test name, not a lookalike.
        assert!(!host_is_local("aw.test:80", 7337));
        assert!(!host_is_local("aw.test:7337", 7337));
        assert!(!host_is_local("aw.test:8080", 7337));
        assert!(!host_is_local("evil.test", 7337));
        assert!(!host_is_local("aw.test.evil.com", 7337));
        assert!(!host_is_local("xaw.test", 7337));
        assert!(!host_is_local("aw.test:", 7337));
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
    fn both_pages_link_the_embedded_shared_assets() {
        // The routes serve these constants verbatim, so a page that links an
        // empty or missing asset would silently render unstyled.
        assert!(AW_CSS.contains("--accent"));
        assert!(AW_JS.contains("window.AW"));
        for html in [BOARD_HTML, DIARY_HTML, TIME_HTML] {
            assert!(html.contains(r#"href="/aw.css""#));
            assert!(html.contains(r#"src="/aw.js""#));
        }
    }

    // ---- 時間統計：對客戶請款的數字，一秒都不能差 ----

    fn local_day_start(date: &str) -> i64 {
        crate::local_midnight(chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap()).unwrap()
    }

    /// A task of `project` with heartbeats at the given epoch seconds.
    fn worked(store: &Store, id: &str, project: &str, pings: &[i64]) {
        let mut fixture = task(id, State::Working);
        fixture.project = project.to_owned();
        store.save(&fixture).unwrap();
        for ping in pings {
            store.record_ping(id, *ping).unwrap();
        }
    }

    fn time_value(store: &Store, query: &str) -> serde_json::Value {
        serde_json::from_str(&time_json(store, query).unwrap()).unwrap()
    }

    #[test]
    fn overlapping_tasks_each_count_in_full_but_wall_clock_counts_once() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let t = local_day_start("2026-10-05") + 10 * 3600;
        // Alpha works 0..600 and Beta 150..750: the 450 seconds in between are
        // worked on both, and a client of each is billed for them.
        worked(&store, "AW-0001", "Alpha", &[t, t + 300, t + 600]);
        worked(&store, "AW-0002", "Beta", &[t + 150, t + 450, t + 750]);

        let value = time_value(&store, "from=2026-10-05&to=2026-10-05");

        let seconds = |name: &str| {
            value["projects"]
                .as_array()
                .unwrap()
                .iter()
                .find(|project| project["name"] == name)
                .unwrap()["seconds"]
                .as_i64()
                .unwrap()
        };
        assert_eq!(seconds("Alpha"), 600);
        assert_eq!(seconds("Beta"), 600);
        // Overlap is NOT deduplicated for billing...
        assert_eq!(value["total_seconds"], 1200);
        // ...but the wall clock saw 0..750 once.
        assert_eq!(value["wall_seconds"], 750);
        // The day split and the heat map add back up to the same total.
        assert_eq!(value["days"][0]["date"], "2026-10-05");
        assert_eq!(value["days"][0]["projects"]["Alpha"], 600);
        assert_eq!(value["days"][0]["projects"]["Beta"], 600);
        let heat: i64 = value["heat"]
            .as_array()
            .unwrap()
            .iter()
            .map(|cell| cell[2].as_i64().unwrap())
            .sum();
        assert_eq!(heat, 1200);
    }

    #[test]
    fn a_gap_over_fifteen_minutes_adds_nothing_and_exactly_fifteen_adds_the_difference() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let t = local_day_start("2026-10-05") + 9 * 3600;
        let gap = crate::IDLE_GAP_SECONDS;
        assert_eq!(gap, 900);
        // Exactly the gap is still continuous (counts the gap); one second more is a
        // break (counts 0); a lone ping at the end counts nothing either.
        worked(
            &store,
            "AW-0001",
            "Alpha",
            &[t, t + gap, t + 2 * gap + 1, t + 3 * gap + 1, t + 3 * gap + 1 + gap + 1],
        );

        let value = time_value(&store, "from=2026-10-05&to=2026-10-05");

        assert_eq!(value["total_seconds"], 2 * gap);
        assert_eq!(value["tasks"][0]["seconds"], 2 * gap);
        assert_eq!(value["projects"][0]["tasks"], 1);
    }

    #[test]
    fn the_range_cuts_pings_first_and_a_month_matches_aw_time() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let oct1 = local_day_start("2026-10-01");
        let nov1 = local_day_start("2026-11-01");
        // Straddles the start of October: only the two October pings remain,
        // and the 5-minute hop from September into October is not counted.
        worked(
            &store,
            "AW-0001",
            "Alpha",
            &[oct1 - 600, oct1 - 300, oct1, oct1 + 300, oct1 + 600],
        );
        // Straddles the end: the last October ping is alone once Nov 1 is cut.
        worked(&store, "AW-0002", "Beta", &[nov1 - 300, nov1, nov1 + 300]);
        // Entirely outside.
        worked(&store, "AW-0003", "Gamma", &[nov1 + 3600, nov1 + 3900]);

        let value = time_value(&store, "from=2026-10-01&to=2026-10-31");

        // 0..600 only; September's 300 and November's hops are excluded.
        assert_eq!(value["total_seconds"], 600);
        assert_eq!(value["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(value["tasks"][0]["id"], "AW-0001");

        // Same answer as the `aw time --month` code path, task by task.
        let range = Some(crate::month_range_local("2026-10").unwrap());
        let mut aw_time_total = 0;
        for task in store.list().unwrap() {
            let pings = crate::pings_in_range(store.pings(&task.id).unwrap(), range);
            aw_time_total += crate::active_seconds(&pings, crate::IDLE_GAP_SECONDS);
        }
        assert_eq!(value["total_seconds"].as_i64().unwrap(), aw_time_total);
        let printed = crate::execute(
            Some(crate::Command::Time {
                id: None,
                month: Some("2026-10".to_owned()),
                project: None,
                gap: crate::IDLE_GAP_SECONDS,
            }),
            &store,
            Path::new("."),
        )
        .unwrap();
        assert!(
            printed.ends_with(&format!("{:>8}  total", crate::human_duration(aw_time_total))),
            "{printed}"
        );
        assert!(printed.contains("AW-0001") && !printed.contains("AW-0002"), "{printed}");

        // A day later the second range sees the other task instead.
        let november = time_value(&store, "from=2026-11-01&to=2026-11-30");
        assert_eq!(november["total_seconds"], 300 + 300);
    }

    #[test]
    fn day_split_and_heat_use_the_same_gap_rule_as_the_total() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let t = local_day_start("2026-10-05") + 9 * 3600;
        // Gaps of exactly the idle gap (counts), one second more (does not), then the gap again.
        let gap = crate::IDLE_GAP_SECONDS;
        worked(&store, "AW-0001", "Alpha", &[t, t + gap, t + 2 * gap + 1, t + 3 * gap + 1]);

        let value = time_value(&store, "from=2026-10-05&to=2026-10-05");

        let day: i64 = value["days"][0]["projects"]
            .as_object()
            .unwrap()
            .values()
            .map(|seconds| seconds.as_i64().unwrap())
            .sum();
        let heat: i64 = value["heat"]
            .as_array()
            .unwrap()
            .iter()
            .map(|cell| cell[2].as_i64().unwrap())
            .sum();
        assert_eq!(value["total_seconds"], 2 * gap);
        assert_eq!(day, 2 * gap);
        assert_eq!(heat, 2 * gap);
    }

    #[test]
    fn billable_matches_across_dash_and_underscore_in_the_report() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let t = local_day_start("2026-10-05") + 9 * 3600;
        worked(&store, "AW-0001", "order_hub", &[t, t + 300]);
        store.set_billable("order-hub", true).unwrap();

        let value = time_value(&store, "from=2026-10-05&to=2026-10-05");

        // The billable list's spelling names the project, not the task's.
        assert_eq!(value["projects"][0]["name"], "order-hub");
        assert_eq!(value["projects"][0]["billable"], true);
        assert_eq!(value["billable_seconds"], 300);
        let only = time_value(&store, "from=2026-10-05&to=2026-10-05&only_billable=1");
        assert_eq!(only["total_seconds"], 300);
    }

    /// Start the real server on a free port and return it.
    fn start_server(store: &Store) -> u16 {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let store = store.clone();
        std::thread::spawn(move || {
            let _ = run(&store, port);
        });
        for _ in 0..200 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return port;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("the test server never came up");
    }

    /// One raw HTTP/1.1 exchange: (status, body).
    fn http(port: u16, method: &str, target: &str, extra_header: &str) -> (u16, String) {
        use std::io::Write;
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            stream,
            "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra_header}Content-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        // Bytes, then lossy: a big page may be cut by the peer closing, which
        // must not turn into a UTF-8 error halfway through a character.
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes);
        let response = String::from_utf8_lossy(&bytes).into_owned();
        let status = response.split(' ').nth(1).unwrap().parse().unwrap();
        let body = response.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
        (status, body.to_owned())
    }

    #[test]
    fn billable_matches_case_insensitively_and_only_billable_time_is_billed() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let t = local_day_start("2026-10-05") + 9 * 3600;
        worked(&store, "AW-0001", "Landtop", &[t, t + 300]);
        worked(&store, "AW-0002", "internal", &[t, t + 120]);
        let file = directory.path().join("billable.json");
        let port = start_server(&store);
        let query = "/time.json?from=2026-10-05&to=2026-10-05";

        // Without the X-AW header nothing may change: that is what stops
        // another origin's page from flipping what the user bills.
        let (status, _) = http(port, "POST", "/billable?project=landtop&on=1", "");
        assert_eq!(status, 403);
        assert!(!file.exists());

        // The stored name is lowercase; the project's own spelling is Landtop.
        let (status, body) = http(port, "POST", "/billable?project=LANDTOP&on=1", "X-AW: 1\r\n");
        assert_eq!(status, 200);
        assert_eq!(body, r#"["landtop"]"#);
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved, serde_json::json!({ "projects": ["landtop"] }));

        let (status, body) = http(port, "GET", query, "");
        assert_eq!(status, 200);
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["total_seconds"], 420);
        assert_eq!(value["billable_seconds"], 300);
        assert_eq!(value["billable"], serde_json::json!(["landtop"]));
        let landtop = value["projects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|project| project["name"] == "landtop")
            .unwrap();
        assert_eq!(landtop["billable"], true);

        // Toggling off persists too, and a blank project is the caller's error.
        let (status, body) = http(port, "POST", "/billable?project=landtop&on=0", "X-AW: 1\r\n");
        assert_eq!((status, body.as_str()), (200, "[]"));
        assert_eq!(store.billable().unwrap(), Vec::<String>::new());
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(saved, serde_json::json!({ "projects": [] }));
        let (status, _) = http(port, "POST", "/billable?project=%20%20&on=1", "X-AW: 1\r\n");
        assert_eq!(status, 400);
        let (status, _) = http(port, "POST", "/billable?on=1", "X-AW: 1\r\n");
        assert_eq!(status, 400);
    }

    #[test]
    fn time_json_rejects_bad_dates_and_backwards_or_huge_ranges() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        for query in [
            "",
            "from=2026-10-01",
            "from=2026-10-01&to=",
            "from=2026-13-01&to=2026-13-02",
            "from=2026-02-30&to=2026-03-01",
            "from=2026-1-5&to=2026-10-19",
            "from=tomorrow&to=today",
            "from=2026-10-19&to=2026-10-18",
            "from=2025-01-01&to=2026-12-31",
        ] {
            assert!(time_json(&store, query).is_err(), "{query:?} should be refused");
        }
        // The edges are fine: one day, and exactly 400 days.
        assert!(time_json(&store, "from=2026-10-19&to=2026-10-19").is_ok());
        assert!(time_json(&store, "from=2025-10-01&to=2026-11-04").is_ok());

        // Over HTTP that is a 400 with a JSON error, and the page itself serves.
        let port = start_server(&store);
        let (status, body) = http(port, "GET", "/time.json?from=2026-10-19&to=2026-10-18", "");
        assert_eq!(status, 400);
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(value["error"].is_string());
        let (status, body) = http(port, "GET", "/time", "");
        assert_eq!(status, 200);
        assert!(body.contains("時間"));
    }

    // ---- 工時報表匯出：時數加總必須剛好等於目標，每一列都是 0.5 的倍數 ----

    /// Heartbeats every 300 s from `start`, long enough to count `seconds`
    /// of continuous work (pass a multiple of 300).
    fn burst(start: i64, seconds: i64) -> Vec<i64> {
        (0..=seconds / 300).map(|step| start + step * 300).collect()
    }

    /// The export only holds billable projects, so fixtures that are about the
    /// report itself mark every project in the store billable first.
    fn bill_all(store: &Store) {
        for task in store.list().unwrap() {
            store.set_billable(&task.project, true).unwrap();
        }
    }

    fn report_value(store: &Store, query: &str) -> serde_json::Value {
        bill_all(store);
        serde_json::from_str(&report_json(store, query).unwrap()).unwrap()
    }

    fn piece(date: &str, task: &str, seconds: i64) -> crate::Piece {
        project_piece(date, task, "P", seconds)
    }

    fn project_piece(date: &str, task: &str, project: &str, seconds: i64) -> crate::Piece {
        crate::Piece {
            date: chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").unwrap(),
            ids: vec![task.to_owned()],
            titles: vec![task.to_owned()],
            headline: vec![task.to_owned()],
            project: project.to_owned(),
            seconds,
            notes: Vec::new(),
            extra: Vec::new(),
            primary: Some(task.to_owned()),
        }
    }

    fn ids(piece: &crate::Piece) -> String {
        piece.ids.join(",")
    }

    #[test]
    fn report_hours_add_up_to_the_target_and_stay_on_half_hours() {
        // Fixture through the real pipeline: several tasks over several days.
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let d = |day: &str| local_day_start(day) + 9 * 3600;
        worked(&store, "AW-0001", "Alpha", &[burst(d("2026-10-01"), 5400), burst(d("2026-10-02"), 600), burst(d("2026-10-06"), 2700)].concat());
        worked(&store, "AW-0002", "Alpha", &[burst(d("2026-10-01"), 1200), burst(d("2026-10-03"), 900)].concat());
        worked(&store, "AW-0003", "Beta", &[burst(d("2026-10-02"), 3300), burst(d("2026-10-04"), 300)].concat());
        let value = report_value(&store, "from=2026-10-01&to=2026-10-31");
        let target = value["target_hours"].as_f64().unwrap();
        // The target is the sum of each project's own rounded total.
        let time = time_value(&store, "from=2026-10-01&to=2026-10-31");
        let per_project: f64 = time["projects"].as_array().unwrap().iter()
            .map(|p| ((p["seconds"].as_i64().unwrap() + 900) / 1800) as f64 / 2.0).sum();
        assert_eq!(target, per_project);
        let hours: Vec<f64> = value["rows"].as_array().unwrap().iter().map(|r| r["hours"].as_f64().unwrap()).collect();
        assert_eq!(hours.iter().sum::<f64>(), target);
        assert!(hours.iter().all(|h| *h >= 0.5 && (h * 2.0).fract() == 0.0), "{hours:?}");

        // And the allocator alone, over many pseudo-random shapes.
        let mut seed: u64 = 12345;
        let mut next = |modulus: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % modulus
        };
        for _ in 0..300 {
            let count = 1 + next(12) as usize;
            // A task belongs to one project; one piece per (date, task), as the report feeds it.
            let pieces: Vec<crate::Piece> = (0..count)
                .map(|_| {
                    let task = next(6);
                    project_piece(&format!("2026-10-{:02}", 1 + next(9)), &format!("T{task}"), &format!("P{}", task % 3), 1 + next(5000) as i64)
                })
                .collect();
            let mut seen = std::collections::HashSet::new();
            let pieces: Vec<crate::Piece> = pieces.into_iter().filter(|p| seen.insert((p.date, ids(p)))).collect();
            let total: i64 = pieces.iter().map(|p| p.seconds).sum();
            let mut project_seconds: std::collections::BTreeMap<String, i64> = Default::default();
            for p in &pieces {
                *project_seconds.entry(p.project.clone()).or_default() += p.seconds;
            }
            let (target, rows, omitted) = crate::allocate_report_rows(pieces);
            assert_eq!(rows.iter().map(|(_, units)| units).sum::<i64>(), target, "total {total}");
            assert!(rows.iter().all(|(_, units)| *units >= 1));
            // Nothing lost: rows plus omitted is everything.
            let kept: i64 = rows.iter().map(|(p, _)| p.seconds).sum();
            let dropped: i64 = omitted.iter().map(|p| p.seconds).sum();
            assert_eq!(kept + dropped, total);
            // Each project's hours come from its own seconds only.
            for (project, seconds) in &project_seconds {
                let units: i64 = rows.iter().filter(|(p, _)| p.project == *project).map(|(_, u)| u).sum();
                let own: i64 = rows.iter().filter(|(p, _)| p.project == *project).map(|(p, _)| p.seconds).sum();
                if *seconds < 900 {
                    assert_eq!((units, own), (0, 0), "{project} is under 15 minutes in total");
                } else {
                    assert_eq!(own, *seconds);
                    assert_eq!(units, (seconds + 900) / 1800, "{project}");
                }
            }
        }
    }

    #[test]
    fn a_piece_under_fifteen_minutes_moves_to_the_nearest_real_day_of_its_task() {
        // 10 minutes on the 2nd goes to the 1st (distance 1), not the 5th (3).
        let pieces = vec![piece("2026-10-01", "A", 10800), piece("2026-10-02", "A", 600), piece("2026-10-05", "A", 7200)];
        let (target, rows, _) = crate::allocate_report_rows(pieces);
        assert_eq!(target, 10); // 18600 / 1800 = 10.33 -> 10 units
        let by_date: Vec<(String, i64)> = rows.iter().map(|(p, _)| (p.date.to_string(), p.seconds)).collect();
        assert_eq!(by_date, vec![("2026-10-01".to_owned(), 11400), ("2026-10-05".to_owned(), 7200)]);
        // A tie goes to the earlier day.
        let (_, rows, _) = crate::allocate_report_rows(vec![piece("2026-10-01", "A", 3600), piece("2026-10-03", "A", 600), piece("2026-10-05", "A", 3600)]);
        assert_eq!(rows[0].0.seconds, 4200);
        // A task with only small pieces keeps them: merged into its biggest day.
        let (_, rows, _) = crate::allocate_report_rows(vec![piece("2026-10-01", "B", 400), piece("2026-10-02", "B", 800)]);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].0.date.to_string(), rows[0].0.seconds), ("2026-10-02".to_owned(), 1200));
    }

    #[test]
    fn largest_remainder_beats_per_row_rounding() {
        // Four 1000 s rows: rounding each to the nearest half hour gives 4
        // units (2 h) for 4000 s of work. The target is 2 units, split by
        // remainder, ties to the earlier date.
        let pieces = vec![piece("2026-10-01", "A", 1000), piece("2026-10-02", "B", 1000), piece("2026-10-03", "C", 1000), piece("2026-10-04", "D", 1000)];
        let (target, rows, _) = crate::allocate_report_rows(pieces);
        assert_eq!(target, 2);
        let got: Vec<(String, i64)> = rows.iter().map(|(p, u)| (p.primary.clone().unwrap_or_default(), *u)).collect();
        assert_eq!(got, vec![("A".to_owned(), 1), ("B".to_owned(), 1)]);
        // Larger remainders win before earlier dates do.
        let pieces = vec![piece("2026-10-01", "A", 1000), piece("2026-10-02", "B", 1000), piece("2026-10-03", "C", 1700), piece("2026-10-04", "D", 1700)];
        let (target, rows, _) = crate::allocate_report_rows(pieces);
        assert_eq!(target, 3);
        let got: Vec<String> = rows.iter().map(|(p, _)| p.primary.clone().unwrap()).collect();
        assert_eq!(got, vec!["A", "C", "D"]);
        // Floors are kept: 3700 s is 2 whole units, the remainder adds none.
        let (target, rows, _) = crate::allocate_report_rows(vec![piece("2026-10-01", "A", 3700)]);
        assert_eq!((target, rows[0].1), (2, 2));
    }

    #[test]
    fn tsv_has_six_fields_per_line_and_no_header_or_total() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let t = local_day_start("2026-10-05") + 9 * 3600;
        let mut a = task("AW-0001", State::Working);
        a.project = "Alpha".to_owned();
        a.title = "改\t版面\n第二行".to_owned();
        a.details = vec![Detail::Timed { at: chrono::DateTime::from_timestamp(t, 0).unwrap(), text: "新增\t欄位\n換行".to_owned() }];
        store.save(&a).unwrap();
        for ping in burst(t, 3600) {
            store.record_ping("AW-0001", ping).unwrap();
        }
        worked(&store, "AW-0002", "Beta", &burst(t, 1800));

        bill_all(&store);
        let (body, name) = report_tsv(&store, "from=2026-10-01&to=2026-10-31").unwrap();
        assert_eq!(name, "billable-work-hours-2026-10.tsv");
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 2, "{body:?}");
        assert!(body.ends_with('\n') && !body.ends_with("\n\n"));
        for line in &lines {
            assert_eq!(line.matches('\t').count(), 5, "{line:?}");
            assert!(line.starts_with("2026-10-05\t"), "no header, no total: {line:?}");
            let fields: Vec<&str> = line.split('\t').collect();
            assert_eq!((fields[3], fields[4]), ("", ""));
        }
        // More than one project: the title carries its project, tabs are gone.
        assert!(lines[0].contains("[alpha] 改 版面 第二行\t1.0\t"), "{}", lines[0]);
        assert!(lines[0].ends_with("\t・新增 欄位 換行"), "{}", lines[0]);
        assert!(lines[1].contains("[beta] "), "{}", lines[1]);

        // One project only: no prefix.
        let (body, name) = report_tsv(&store, "from=2026-10-01&to=2026-10-31&hide=beta").unwrap();
        assert!(body.starts_with("2026-10-05\t改 版面 第二行\t1.0\t"), "{body:?}");
        assert_eq!(name, "alpha-work-hours-2026-10.tsv");
        // Nothing to export: no rows, an empty body.
        let (body, _) = report_tsv(&store, "from=2026-11-01&to=2026-11-30").unwrap();
        assert_eq!(body, "");
    }

    #[test]
    fn notes_skip_sweep_messages_and_follow_the_local_day() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let day1 = local_day_start("2026-10-05") + 9 * 3600;
        let day2 = local_day_start("2026-10-06") + 9 * 3600;
        let at = |ts: i64| chrono::DateTime::from_timestamp(ts, 0).unwrap();
        let mut fixture = task("AW-0001", State::Done);
        fixture.project = "Alpha".to_owned();
        fixture.details = vec![
            Detail::Timed { at: at(day1 + 60), text: "新增欄位".to_owned() },
            Detail::Timed { at: at(day1 + 120), text: "修正權限".to_owned() },
            Detail::Timed { at: at(day1 + 180), text: "超過 5 天沒有更新，備份時自動結案".to_owned() },
            Detail::Timed { at: at(day2 + 60), text: "隔天的紀錄".to_owned() },
            Detail::Plain("沒有時間戳".to_owned()),
        ];
        store.save(&fixture).unwrap();
        for ping in [burst(day1, 3600), burst(day2, 3600)].concat() {
            store.record_ping("AW-0001", ping).unwrap();
        }

        let value = report_value(&store, "from=2026-10-05&to=2026-10-06");

        let rows = value["rows"].as_array().unwrap();
        assert_eq!(rows[0]["date"], "2026-10-05");
        assert_eq!(rows[0]["notes"], "・新增欄位・修正權限");
        assert_eq!(rows[1]["date"], "2026-10-06");
        // The untimed bullet rides on the task's last row.
        assert_eq!(rows[1]["notes"], "・隔天的紀錄・沒有時間戳");
    }

    #[test]
    fn work_that_cannot_reach_half_an_hour_is_listed_as_omitted_not_lost() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let t = local_day_start("2026-10-05") + 9 * 3600;
        worked(&store, "AW-0001", "Alpha", &burst(t, 7200));
        worked(&store, "AW-0002", "Beta", &burst(t + 20000, 600)); // 10 minutes

        let value = report_value(&store, "from=2026-10-05&to=2026-10-05");

        let omitted = value["omitted"].as_array().unwrap();
        assert_eq!(omitted.len(), 1, "{value}");
        assert_eq!(omitted[0]["task_id"], "AW-0002");
        assert_eq!(omitted[0]["project"], "beta");
        assert_eq!(omitted[0]["seconds"], 600);
        assert_eq!(value["rows"].as_array().unwrap().len(), 1);
        // The hours still add up to the target, and no seconds went missing:
        // what is in the rows plus what is omitted is the whole total.
        assert_eq!(value["target_hours"], 2.0);
        let omitted_seconds: i64 = omitted.iter().map(|o| o["seconds"].as_i64().unwrap()).sum();
        assert_eq!(1800 * 2 * 2 + omitted_seconds, value["total_seconds"].as_i64().unwrap());
    }

    #[test]
    fn untimed_notes_go_on_the_tasks_last_row_without_sweep_notes_or_repeats() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let day1 = local_day_start("2026-10-05") + 9 * 3600;
        let day2 = local_day_start("2026-10-06") + 9 * 3600;
        let at = |ts: i64| chrono::DateTime::from_timestamp(ts, 0).unwrap();
        let mut fixture = task("AW-0001", State::Working);
        fixture.project = "Alpha".to_owned();
        fixture.details = vec![
            Detail::Plain("舊的紀錄".to_owned()),
            Detail::Timed { at: at(day2 + 60), text: "舊的紀錄".to_owned() },
            Detail::Plain("超過 5 天沒有更新，備份時自動結案".to_owned()),
            Detail::Plain("舊的紀錄".to_owned()),
            Detail::Plain("另一條".to_owned()),
        ];
        store.save(&fixture).unwrap();
        for ping in [burst(day1, 3600), burst(day2, 3600)].concat() {
            store.record_ping("AW-0001", ping).unwrap();
        }

        let value = report_value(&store, "from=2026-10-05&to=2026-10-06");

        let rows = value["rows"].as_array().unwrap();
        assert_eq!(rows[0]["date"], "2026-10-05");
        assert_eq!(rows[0]["notes"], "");
        // Latest day carries the untimed ones; identical bullets appear once.
        assert_eq!(rows[1]["date"], "2026-10-06");
        assert_eq!(rows[1]["notes"], "・舊的紀錄・另一條");
    }

    #[test]
    fn a_billable_projects_display_name_is_the_billable_spelling_everywhere() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let t = local_day_start("2026-10-05") + 9 * 3600;
        worked(&store, "AW-0001", "order_hub", &burst(t, 1800));
        worked(&store, "AW-0002", "Order-Hub", &burst(t + 7200, 1800));
        store.set_billable("order-hub", true).unwrap();

        let time = time_value(&store, "from=2026-10-05&to=2026-10-05");
        // Both spellings are one project, named the way the billable list spells it.
        assert_eq!(time["projects"].as_array().unwrap().len(), 1);
        assert_eq!(time["projects"][0]["name"], "order-hub");
        assert_eq!(time["projects"][0]["tasks"], 2);
        assert_eq!(time["days"][0]["projects"]["order-hub"], 3600);
        let report = report_value(&store, "from=2026-10-05&to=2026-10-05");
        assert_eq!(report["projects"], serde_json::json!(["order-hub"]));
        assert_eq!(report["rows"][0]["project"], "order-hub");
        // Hiding the project by its displayed name hides both spellings.
        let hidden = time_value(&store, "from=2026-10-05&to=2026-10-05&hide=order-hub");
        assert_eq!(hidden["total_seconds"], 0);
    }

    #[test]
    fn each_projects_hours_come_only_from_its_own_seconds() {
        // 1000 s each: pooled, 2000 s would be 1 half hour; per project each
        // earns its own half hour and neither absorbs the other's time.
        let pieces = vec![project_piece("2026-10-01", "A", "P1", 1000), project_piece("2026-10-01", "B", "P2", 1000)];
        let (target, rows, omitted) = crate::allocate_report_rows(pieces);
        assert_eq!(target, 2);
        assert!(omitted.is_empty());
        let got: Vec<(String, i64)> = rows.iter().map(|(p, u)| (p.project.clone(), *u)).collect();
        assert_eq!(got, vec![("P1".to_owned(), 1), ("P2".to_owned(), 1)]);
        // A project's zero-unit row folds into its own project, not a neighbour's.
        let pieces = vec![
            project_piece("2026-10-01", "A", "P1", 1000), project_piece("2026-10-02", "B", "P1", 1000),
            project_piece("2026-10-01", "C", "P2", 7200),
        ];
        let (target, rows, _) = crate::allocate_report_rows(pieces);
        assert_eq!(target, 1 + 4); // P1: 2000 s -> 1 unit; P2: 7200 s -> 4 units
        let p1: i64 = rows.iter().filter(|(p, _)| p.project == "P1").map(|(p, _)| p.seconds).sum();
        let p2: i64 = rows.iter().filter(|(p, _)| p.project == "P2").map(|(p, _)| p.seconds).sum();
        assert_eq!((p1, p2), (2000, 7200));
    }

    #[test]
    fn pieces_under_fifteen_minutes_merge_by_project_and_day() {
        let mut a = project_piece("2026-10-05", "AW-1", "P", 300);
        a.notes = vec!["改欄位".to_owned()];
        let b = project_piece("2026-10-05", "AW-2", "P", 400);
        let c = project_piece("2026-10-05", "AW-3", "P", 500);
        let other_project = project_piece("2026-10-05", "AW-9", "Q", 3600);
        let big = project_piece("2026-10-01", "AW-4", "P", 3600);
        let (_, rows, omitted) = crate::allocate_report_rows(vec![a, b, c, other_project, big]);
        assert!(omitted.is_empty());
        let group = rows.iter().find(|(p, _)| p.ids.len() == 3).expect("one merged row").0.clone();
        assert_eq!(ids(&group), "AW-1,AW-2,AW-3");
        assert_eq!(group.seconds, 1200);
        assert_eq!(group.project, "P");
        assert_eq!(crate::piece_title(&group), "AW-1、AW-2、AW-3");
        // Notes carry the title of the task they came from.
        assert_eq!(crate::piece_notes(&group), vec!["AW-1：改欄位", "AW-2", "AW-3"]);
        // The other project's task on the same day is not pulled in.
        assert!(rows.iter().any(|(p, _)| p.project == "Q" && ids(p) == "AW-9"));
        // Long title lists shorten to the first plus a count.
        let long: Vec<crate::Piece> = (0..4)
            .map(|i| {
                let mut p = project_piece("2026-10-05", &format!("AW-{i}"), "P", 300);
                p.headline = vec![format!("一個相當長的零碎工作標題 {i}")];
                p
            })
            .collect();
        let (_, rows, _) = crate::allocate_report_rows(long);
        assert_eq!(crate::piece_title(&rows[0].0), "一個相當長的零碎工作標題 0等 4 項零碎工作");
    }

    #[test]
    fn a_small_project_day_joins_the_nearest_day_of_its_own_project() {
        let big_early = project_piece("2026-10-01", "A", "P", 3600);
        let big_late = project_piece("2026-10-09", "B", "P", 3600);
        let s1 = project_piece("2026-10-05", "C", "P", 300);
        let s2 = project_piece("2026-10-05", "D", "P", 300);
        // 10/05 is 4 days from both: the tie goes to the earlier day.
        let (_, rows, omitted) = crate::allocate_report_rows(vec![big_early, big_late, s1, s2]);
        assert!(omitted.is_empty());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0.seconds, 4200);
        assert_eq!(crate::piece_notes(&rows[0].0), vec!["C", "D"]);
        assert_eq!(rows[1].0.seconds, 3600);
    }

    #[test]
    fn only_a_project_under_fifteen_minutes_in_total_is_omitted() {
        // P2 has 800 s over two days: nothing to merge into, so it is omitted whole.
        let pieces = vec![
            project_piece("2026-10-01", "A", "P1", 7200),
            project_piece("2026-10-01", "B", "P2", 400), project_piece("2026-10-02", "C", "P2", 400),
            // P3 has 1200 s spread thin: it still gets one row, not omitted.
            project_piece("2026-10-03", "D", "P3", 600), project_piece("2026-10-04", "E", "P3", 600),
        ];
        let total: i64 = pieces.iter().map(|p| p.seconds).sum();
        let (target, rows, omitted) = crate::allocate_report_rows(pieces);
        let omitted_projects: Vec<&str> = omitted.iter().map(|p| p.project.as_str()).collect();
        assert_eq!(omitted_projects, vec!["P2", "P2"]);
        // P2's 800 s are not in the target: P1 4 units, P3 (1200 s) 1 unit.
        assert_eq!(target, 4 + 1);
        let p3: Vec<&(crate::Piece, i64)> = rows.iter().filter(|(p, _)| p.project == "P3").collect();
        assert_eq!(p3.len(), 1);
        assert_eq!(p3[0].0.seconds, 1200);
        let kept: i64 = rows.iter().map(|(p, _)| p.seconds).sum();
        assert_eq!(kept + omitted.iter().map(|p| p.seconds).sum::<i64>(), total);
    }

    // ---- 備註與任務 ID 不能在併列時掉東西 ----

    #[test]
    fn a_merged_task_keeps_its_id_and_all_its_notes_on_the_row_that_took_it() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let t = local_day_start("2026-10-05") + 9 * 3600;
        let at = |ts: i64| chrono::DateTime::from_timestamp(ts, 0).unwrap();
        worked(&store, "AW-0001", "Alpha", &burst(t, 3600));
        // 5 minutes: too small for a row, so it is folded into AW-0001's row.
        let mut small = task("AW-0002", State::Working);
        small.project = "Alpha".to_owned();
        small.title = "小修".to_owned();
        small.details = vec![
            Detail::Timed { at: at(t + 120), text: "當天的紀錄".to_owned() },
            Detail::Plain("沒有時間戳的紀錄".to_owned()),
        ];
        store.save(&small).unwrap();
        for ping in burst(t + 7200, 300) {
            store.record_ping("AW-0002", ping).unwrap();
        }

        let value = report_value(&store, "from=2026-10-05&to=2026-10-05");

        let rows = value["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["task_id"], "AW-0001,AW-0002");
        // The row keeps its own task's title; the folded task only appears in the notes.
        assert_eq!(rows[0]["title"], "Fix invoice rounding");
        let notes = rows[0]["notes"].as_str().unwrap();
        assert!(notes.contains("・小修：當天的紀錄"), "{notes}");
        assert!(notes.contains("・小修：沒有時間戳的紀錄"), "{notes}");
        // Every task with time in the range is in a row's task_id or in omitted.
        let covered: Vec<String> = rows.iter().flat_map(|r| r["task_id"].as_str().unwrap().split(',').map(str::to_owned).collect::<Vec<_>>()).collect();
        for id in ["AW-0001", "AW-0002"] {
            assert!(covered.iter().any(|c| c == id), "{id} missing from {covered:?}");
        }
    }

    #[test]
    fn a_note_dated_on_a_day_without_time_goes_to_the_tasks_nearest_row() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let day = |d: &str| local_day_start(d) + 9 * 3600;
        let at = |ts: i64| chrono::DateTime::from_timestamp(ts, 0).unwrap();
        let mut fixture = task("AW-0001", State::Working);
        fixture.project = "Alpha".to_owned();
        fixture.details = vec![
            Detail::Timed { at: at(day("2026-10-04") + 60), text: "靠近第五天".to_owned() },
            Detail::Timed { at: at(day("2026-10-03") + 60), text: "正中間取較早".to_owned() },
        ];
        store.save(&fixture).unwrap();
        for ping in [burst(day("2026-10-01"), 3600), burst(day("2026-10-05"), 3600)].concat() {
            store.record_ping("AW-0001", ping).unwrap();
        }

        let value = report_value(&store, "from=2026-10-01&to=2026-10-31");

        let rows = value["rows"].as_array().unwrap();
        assert_eq!((rows[0]["date"].as_str().unwrap(), rows[0]["notes"].as_str().unwrap()), ("2026-10-01", "・正中間取較早"));
        assert_eq!((rows[1]["date"].as_str().unwrap(), rows[1]["notes"].as_str().unwrap()), ("2026-10-05", "・靠近第五天"));
    }

    #[test]
    fn a_zero_unit_row_joins_the_same_task_then_the_nearest_day_before_the_biggest_row() {
        // Z (task Z, day 5) rounds to nothing. No same-task row exists, so it joins
        // the nearest day (B on day 6), not the row with the most hours (A on day 9).
        let pieces = vec![project_piece("2026-10-05", "Z", "P", 900), project_piece("2026-10-06", "B", "P", 1790), project_piece("2026-10-09", "A", "P", 3500)];
        let (_, rows, _) = crate::allocate_report_rows(pieces);
        let b = rows.iter().find(|(p, _)| p.primary.as_deref() == Some("B")).unwrap();
        assert_eq!(b.0.seconds, 1790 + 900);
        assert!(b.0.ids.contains(&"Z".to_owned()));
        // With a row of its own task further away, the same task still comes first.
        let pieces = vec![project_piece("2026-10-05", "X", "P", 900), project_piece("2026-10-06", "Y", "P", 1790), project_piece("2026-10-09", "X", "P", 3500)];
        let (_, rows, _) = crate::allocate_report_rows(pieces);
        let x = rows.iter().find(|(p, _)| p.date.to_string() == "2026-10-09").unwrap();
        assert_eq!(x.0.seconds, 3500 + 900);
        let y = rows.iter().find(|(p, _)| p.primary.as_deref() == Some("Y")).unwrap();
        assert_eq!(y.0.seconds, 1790);
    }

    #[test]
    fn a_same_task_small_piece_never_moves_more_than_three_days() {
        // 8 days from AW-A's big day: it takes part in the project-day group instead.
        let mut far_a = project_piece("2026-10-09", "A", "P", 500);
        far_a.notes = vec!["遠的".to_owned()];
        let pieces = vec![project_piece("2026-10-01", "A", "P", 3600), far_a, project_piece("2026-10-09", "C", "P", 500)];
        let (_, rows, _) = crate::allocate_report_rows(pieces);
        let dates: Vec<String> = rows.iter().map(|(p, _)| p.date.to_string()).collect();
        assert_eq!(dates, vec!["2026-10-01", "2026-10-09"]);
        assert_eq!(rows[0].0.seconds, 3600);
        assert_eq!(rows[1].0.ids, vec!["A", "C"]);
        // Within three days it still folds into the task's own row.
        let near = vec![project_piece("2026-10-01", "A", "P", 3600), project_piece("2026-10-04", "A", "P", 500)];
        let (_, rows, _) = crate::allocate_report_rows(near);
        assert_eq!((rows.len(), rows[0].0.seconds), (1, 4100));
    }

    #[test]
    fn exactly_a_quarter_hour_rounds_the_target_up() {
        let units = |seconds: i64| crate::allocate_report_rows(vec![piece("2026-10-01", "A", seconds)]).0;
        assert_eq!(units(4500), 3); // 1.25 h -> 1.5 h
        assert_eq!(units(4499), 2); // just under -> 1.0 h
        assert_eq!(units(2700), 2); // 0.75 h -> 1.0 h
        assert_eq!(units(2699), 1); // just under -> 0.5 h
        assert_eq!(units(900), 1); // 0.25 h -> 0.5 h
    }

    #[test]
    fn projects_group_by_lowercase_with_dash_and_underscore_equal() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let t = local_day_start("2026-10-05") + 9 * 3600;
        worked(&store, "AW-0001", "My_App", &burst(t, 600));
        worked(&store, "AW-0002", "my-app", &burst(t + 3600, 600));

        let value = time_value(&store, "from=2026-10-05&to=2026-10-05");

        assert_eq!(value["projects"].as_array().unwrap().len(), 1);
        assert_eq!(value["total_seconds"], 1200);
        assert_eq!(value["projects"][0]["tasks"], 2);
    }

    #[test]
    fn the_export_only_ever_holds_billable_projects() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let t = local_day_start("2026-10-05") + 9 * 3600;
        worked(&store, "AW-0001", "Billed", &burst(t, 3600));
        worked(&store, "AW-0002", "Free", &burst(t + 7200, 5400));
        // Nothing is billable yet: the export is empty and says why.
        let none: serde_json::Value = serde_json::from_str(&report_json(&store, "from=2026-10-05&to=2026-10-05").unwrap()).unwrap();
        assert_eq!(none["rows"], serde_json::json!([]));
        assert_eq!(none["billable_empty"], true);
        assert_eq!(none["target_hours"], 0.0);
        assert_eq!(report_tsv(&store, "from=2026-10-05&to=2026-10-05").unwrap().0, "");

        store.set_billable("billed", true).unwrap();
        // Even with no only_billable parameter, and even if one asks for the opposite.
        for query in ["from=2026-10-05&to=2026-10-05", "from=2026-10-05&to=2026-10-05&only_billable=0"] {
            let value: serde_json::Value = serde_json::from_str(&report_json(&store, query).unwrap()).unwrap();
            assert_eq!(value["projects"], serde_json::json!(["billed"]));
            assert_eq!(value["target_hours"], 1.0, "the 1.5 h of Free must not count");
            assert_eq!(value["total_seconds"], 3600);
            assert_eq!(value["omitted"], serde_json::json!([]));
            assert_eq!(value["billable_empty"], false);
            assert!(!value.to_string().contains("AW-0002"));
            assert_eq!(value["filename"], "billed-work-hours-2026-10-05_2026-10-05.tsv");
        }
        let (body, _) = report_tsv(&store, "from=2026-10-05&to=2026-10-05").unwrap();
        assert!(!body.contains("AW-0002") && body.lines().count() == 1, "{body:?}");

        // A billable project with no time in the range: empty, but not "no billable list".
        let quiet: serde_json::Value = serde_json::from_str(&report_json(&store, "from=2026-11-01&to=2026-11-30").unwrap()).unwrap();
        assert_eq!(quiet["rows"], serde_json::json!([]));
        assert_eq!(quiet["billable_empty"], false);
        assert_eq!(quiet["total_seconds"], 0);
        // Over HTTP the route answers the same without any parameter.
        let port = start_server(&store);
        let (status, body) = http(port, "GET", "/report.tsv?from=2026-10-05&to=2026-10-05", "");
        assert_eq!(status, 200);
        assert!(body.contains("\tFix invoice rounding\t") || body.contains("Fix invoice rounding"), "{body}");
        assert_eq!(body.lines().filter(|l| l.contains("2026-10-05")).count(), 1);
    }

    #[test]
    fn report_filenames_follow_the_month_and_project_rules() {
        let one = vec!["order-hub".to_owned()];
        let two = vec!["a".to_owned(), "b".to_owned()];
        assert_eq!(crate::report_filename("2026-09-01", "2026-09-30", &one), "order-hub-work-hours-2026-09.tsv");
        assert_eq!(crate::report_filename("2026-12-01", "2026-12-31", &two), "billable-work-hours-2026-12.tsv");
        assert_eq!(crate::report_filename("2026-02-01", "2026-02-28", &one), "order-hub-work-hours-2026-02.tsv");
        assert_eq!(crate::report_filename("2026-09-01", "2026-09-29", &one), "order-hub-work-hours-2026-09-01_2026-09-29.tsv");
        assert_eq!(crate::report_filename("2026-09-02", "2026-09-30", &one), "order-hub-work-hours-2026-09-02_2026-09-30.tsv");
        assert_eq!(crate::report_filename("2026-09-01", "2026-10-31", &one), "order-hub-work-hours-2026-09-01_2026-10-31.tsv");
        // The project part is cut down to [a-z0-9-].
        assert_eq!(crate::report_filename("2026-09-01", "2026-09-30", &["Clinic Base_v2!".to_owned()]), "clinic-base-v2-work-hours-2026-09.tsv");
        assert_eq!(crate::report_filename("2026-09-01", "2026-09-30", &[]), "billable-work-hours-2026-09.tsv");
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
