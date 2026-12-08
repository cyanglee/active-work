use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, TimeDelta, Utc};
use clap::{Parser, Subcommand, ValueEnum};
use directories::UserDirs;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

pub mod conversation;
pub mod milestones;
pub mod serve;
pub mod watch;

#[derive(Debug, Parser)]
#[command(name = "aw", version, about = "A small cue board for active work")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start a task in the current directory.
    Start {
        id: Option<String>,
        #[arg(long)]
        title: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        summary: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        next: Option<String>,
        /// A decision the user must make before work continues.
        #[arg(long, allow_hyphen_values = true)]
        ask: Option<String>,
        /// Append one bullet describing work actually done (repeatable);
        /// shown under the task in `aw time` reports.
        #[arg(long, allow_hyphen_values = true)]
        detail: Vec<String>,
        /// Recording agent (claude, codex, ...). Auto-detected from the
        /// environment when omitted.
        #[arg(long)]
        agent: Option<String>,
        /// Conversation/session ID used by `aw resume`. Auto-detected from the
        /// environment when omitted.
        #[arg(long)]
        session_id: Option<String>,
    },
    /// Queue a task for later without starting work on it.
    Add {
        id: Option<String>,
        #[arg(long)]
        title: String,
        #[arg(long)]
        project: Option<String>,
        /// Where the work will happen. Defaults to the project's usual
        /// directory, then to the current worktree.
        #[arg(long)]
        dir: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        summary: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        next: Option<String>,
    },
    /// Launch an agent on a queued task and move it to working.
    Kick {
        id: String,
        /// Which agent to launch.
        #[arg(long, value_enum, default_value_t = KickAgent::Claude)]
        agent: KickAgent,
        /// Let claude run the task in its own worktree (claude only).
        #[arg(long)]
        worktree: bool,
        /// Print the command and the prompt instead of launching anything.
        #[arg(long)]
        print: bool,
        /// Extra arguments for the agent's own CLI, after `--`.
        #[arg(last = true)]
        extra: Vec<String>,
    },
    /// Update the current cue for a task.
    Update {
        id: String,
        #[arg(long)]
        state: Option<State>,
        #[arg(long, allow_hyphen_values = true)]
        summary: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        next: Option<String>,
        /// A decision the user must make before work continues; pass an empty
        /// string to clear it once resolved.
        #[arg(long, allow_hyphen_values = true)]
        ask: Option<String>,
        /// Append one bullet describing work actually done (repeatable);
        /// shown under the task in `aw time` reports.
        #[arg(long, allow_hyphen_values = true)]
        detail: Vec<String>,
        /// Recording agent (claude, codex, ...). Auto-detected from the
        /// environment when omitted.
        #[arg(long)]
        agent: Option<String>,
        /// Conversation/session ID used by `aw resume`. Auto-detected from the
        /// environment when omitted.
        #[arg(long)]
        session_id: Option<String>,
    },
    /// Print (or launch) the command that resumes a task's conversation.
    Resume {
        /// Task ID; defaults to the active task of the current worktree.
        id: Option<String>,
        /// Launch the resume command inside the task's directory instead of
        /// printing it.
        #[arg(long)]
        exec: bool,
        /// List every conversation recorded for the task instead of resuming
        /// only the most recent one.
        #[arg(long)]
        list: bool,
    },
    /// Record a work heartbeat for the task this conversation is writing.
    /// Meant to be called from PostToolUse hooks; reads the hook JSON on
    /// stdin for the session ID, falling back to environment detection.
    Ping,
    /// Report active time per task, merged from heartbeats. Two heartbeats
    /// closer than --gap seconds count as continuous work; larger gaps are
    /// idle and excluded.
    Time {
        /// Task ID; defaults to every task with recorded time.
        id: Option<String>,
        /// Restrict to one month (YYYY-MM, local time).
        #[arg(long)]
        month: Option<String>,
        /// Restrict to one project (case-insensitive).
        #[arg(long)]
        project: Option<String>,
        /// Seconds between heartbeats that still count as continuous work.
        #[arg(long, default_value_t = IDLE_GAP_SECONDS)]
        gap: i64,
    },
    /// Write the day summaries the diary at /diary reads.
    Journal {
        #[command(subcommand)]
        command: JournalCommand,
    },
    /// Manage cross-session milestones and deliverable DAGs.
    Milestone {
        #[command(subcommand)]
        command: milestones::MilestoneCommand,
    },
    /// Snapshot the whole store into a git repository inside AW_HOME
    /// (initialised on first run) and push when a remote named origin
    /// exists. Designed to be run unattended, e.g. hourly from launchd.
    Backup,
    /// Mark a task as done.
    Done {
        id: String,
        #[arg(long, allow_hyphen_values = true)]
        summary: Option<String>,
        /// Append one bullet describing work actually done (repeatable);
        /// shown under the task in `aw time` reports.
        #[arg(long, allow_hyphen_values = true)]
        detail: Vec<String>,
    },
    /// Delete a queued task. Only backlog items can be removed.
    Remove { id: String },
    /// List tasks. Backlog and done tasks are hidden unless --all is supplied.
    List {
        #[arg(long)]
        all: bool,
    },
    /// List queued tasks, grouped by project.
    Backlog,
    /// Show the active task for the current worktree.
    Current {
        #[arg(long)]
        id_only: bool,
    },
    /// Serve a live web board on localhost.
    Serve {
        #[arg(long, default_value_t = 7337)]
        port: u16,
    },
    /// Watch tasks in the terminal, redrawing every few seconds.
    Watch {
        /// Refresh interval in seconds.
        #[arg(long, default_value_t = 2)]
        interval: u64,
        #[arg(long)]
        all: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum JournalCommand {
    /// Summarize every day that has work but no up-to-date summary. Runs from
    /// `aw backup` too, so it rarely needs to be called by hand.
    Build {
        /// One month (YYYY-MM, local time) instead of this month and, just
        /// after midnight, the one that just ended.
        #[arg(long)]
        month: Option<String>,
        /// One local day (YYYY-MM-DD); wins over --month.
        #[arg(long)]
        date: Option<String>,
        /// Rewrite summaries even when they already describe the day.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Backlog,
    Working,
    Waiting,
    Review,
    Done,
}

impl State {
    fn marker(self) -> &'static str {
        match self {
            Self::Backlog => "○",
            Self::Working => "●",
            Self::Waiting => "◐",
            Self::Review => "◆",
            Self::Done => "✓",
        }
    }

    /// Work in flight: it belongs on the board, counts as the worktree's
    /// current task, and answers `aw current`. Backlog items are only wishes
    /// and done tasks are history, so neither qualifies.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Working | Self::Waiting | Self::Review)
    }
}

impl fmt::Display for State {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = match self {
            Self::Backlog => "backlog",
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Review => "review",
            Self::Done => "done",
        };
        formatter.write_str(value)
    }
}

/// The agents `aw kick` knows how to launch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum KickAgent {
    #[default]
    Claude,
    Codex,
}

impl fmt::Display for KickAgent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub project: String,
    pub title: String,
    pub state: State,
    pub summary: String,
    pub next: String,
    pub updated_at: DateTime<Utc>,
    pub directory: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// A pending decision the user needs to make before work continues.
    /// Set with `--ask`, cleared with `--ask ""` or `aw done`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ask: String,
    /// Accumulated bullet points describing what was actually done, for
    /// time reports and the diary. Appended with `--detail`; never overwritten.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<Detail>,
    /// Every conversation that has written this task. `agent`/`session_id`
    /// above always mirror the most recent writer; this list keeps the rest
    /// from being overwritten.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<TaskSession>,
    /// How the task was last kicked off by `aw kick`; None until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kickoff: Option<Kickoff>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSession {
    pub agent: String,
    pub session_id: String,
    pub last_seen: DateTime<Utc>,
}

/// The last agent launch `aw kick` performed for a task — enough to follow the
/// conversation it started without going hunting for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kickoff {
    pub agent: String,
    pub at: DateTime<Utc>,
    /// `claude --bg` short id (for `claude attach <id>`), or the codex pid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    /// Where detached stdout/stderr went (codex only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<PathBuf>,
}

/// One work-log bullet. Task files written before the diary existed carry bare
/// strings with no timestamp; new writes record when the outcome landed so the
/// diary can date it. Untagged so both shapes live in the same array and each
/// one is written back exactly as it was read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Detail {
    Timed { at: DateTime<Utc>, text: String },
    Plain(String),
}

impl Detail {
    /// A bullet stamped with the moment it was recorded.
    pub fn now(text: String) -> Self {
        Self::Timed {
            at: Utc::now(),
            text,
        }
    }

    pub fn text(&self) -> &str {
        match self {
            Self::Timed { text, .. } | Self::Plain(text) => text,
        }
    }

    pub fn at(&self) -> Option<DateTime<Utc>> {
        match self {
            Self::Timed { at, .. } => Some(*at),
            Self::Plain(_) => None,
        }
    }
}

/// The directory a project usually lives in, so a backlog item added from
/// anywhere still binds to the right worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectHome {
    pub name: String,
    pub directory: PathBuf,
}

impl Task {
    fn refresh_context(&mut self, context: WorkContext) {
        self.directory = context.directory;
        self.branch = context.branch;
        self.dirty = context.dirty;
        self.updated_at = Utc::now();
    }

    fn record_session(&mut self, session: AgentSession) {
        if let (Some(agent), Some(session_id)) = (&session.agent, &session.session_id) {
            let entry = self
                .sessions
                .iter_mut()
                .find(|known| known.agent == *agent && known.session_id == *session_id);
            match entry {
                Some(known) => known.last_seen = Utc::now(),
                None => self.sessions.push(TaskSession {
                    agent: agent.clone(),
                    session_id: session_id.clone(),
                    last_seen: Utc::now(),
                }),
            }
        }
        if session.agent.is_some() {
            self.agent = session.agent;
        }
        if session.session_id.is_some() {
            self.session_id = session.session_id;
        }
    }
}

/// Which agent conversation is writing this task, resolved from explicit flags
/// first, then environment variables (AW_AGENT/AW_SESSION_ID override the
/// agent-specific ones so wrappers can claim authorship).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentSession {
    pub agent: Option<String>,
    pub session_id: Option<String>,
}

impl AgentSession {
    pub fn detect(agent: Option<String>, session_id: Option<String>) -> Self {
        let environment = Self::from_environment();
        Self {
            agent: agent.or(environment.agent),
            session_id: session_id.or(environment.session_id),
        }
    }

    fn from_environment() -> Self {
        if env_nonempty("AW_AGENT").is_some() || env_nonempty("AW_SESSION_ID").is_some() {
            return Self {
                agent: env_nonempty("AW_AGENT"),
                session_id: env_nonempty("AW_SESSION_ID"),
            };
        }
        if let Some(session_id) = env_nonempty("CLAUDE_CODE_SESSION_ID") {
            return Self {
                agent: Some("claude".to_owned()),
                session_id: Some(session_id),
            };
        }
        if let Some(session_id) = env_nonempty("CODEX_SESSION_ID") {
            return Self {
                agent: Some("codex".to_owned()),
                session_id: Some(session_id),
            };
        }
        Self::default()
    }
}

fn env_nonempty(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub const PING_DEDUPE_SECONDS: i64 = 30;

/// How long a task refuses a second kick-off. Long enough to swallow a double
/// click or a retried board request, short enough not to block a real retry.
pub const KICK_DEBOUNCE_SECONDS: i64 = 60;

/// How long an active task may sit untouched before the unattended backup
/// closes it. A board that still shows work abandoned a week ago stops
/// answering "what am I working on" honestly, and nobody goes back to tidy it
/// up by hand — the backup is the only thing that runs on its own, so it does.
const STALE_TASK_DAYS: i64 = 5;

/// The bullet the unattended sweep leaves on a task it closed. It records that
/// nobody touched the task, which is the opposite of work — so the diary has to
/// recognise it and refuse to read it as something that happened. One
/// definition, shared by the sweep that writes it and the diary that skips it.
fn auto_close_note() -> String {
    format!("超過 {STALE_TASK_DAYS} 天沒有更新，備份時自動結案")
}

/// Merge heartbeats into worked time: the sum of gaps between consecutive
/// pings that are close enough to count as continuous work. Isolated pings
/// contribute nothing — better to undercount a blip than invent time.
pub fn active_seconds(pings: &[i64], gap: i64) -> i64 {
    active_spans(pings, gap).map(|(from, to)| to - from).sum()
}

/// The stretches of continuous work inside a list of pings: every pair of
/// consecutive pings no further apart than `gap`. The one place that decides
/// what counts as work, so the total, the per-day split and the heat map are
/// all built from the same spans and cannot drift apart.
fn active_spans(pings: &[i64], gap: i64) -> impl Iterator<Item = (i64, i64)> + '_ {
    pings
        .windows(2)
        .map(|pair| (pair[0], pair[1]))
        .filter(move |(from, to)| *to > *from && *to - *from <= gap)
}

fn render_details(details: &[Detail]) -> String {
    details
        .iter()
        .map(|detail| format!("\n            • {}", detail.text()))
        .collect()
}

pub fn human_duration(seconds: i64) -> String {
    let minutes = seconds / 60;
    if minutes < 1 {
        "<1m".to_owned()
    } else if minutes < 60 {
        format!("{minutes}m")
    } else {
        format!("{}h {:02}m", minutes / 60, minutes % 60)
    }
}

fn month_range_local(month: &str) -> Result<(i64, i64)> {
    let (year, mon) = month
        .split_once('-')
        .context("month must look like 2026-08")?;
    let year: i32 = year.parse().context("month must look like 2026-08")?;
    let mon: u32 = mon.parse().context("month must look like 2026-08")?;
    let start = chrono::NaiveDate::from_ymd_opt(year, mon, 1).context("invalid month")?;
    let end = if mon == 12 {
        chrono::NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        chrono::NaiveDate::from_ymd_opt(year, mon + 1, 1)
    }
    .context("invalid month")?;
    Ok((local_midnight(start)?, local_midnight(end)?))
}

/// Local midnight of a date as an epoch second — the boundary every month and
/// day window in this file is cut on, so months and diary days agree.
fn local_midnight(date: chrono::NaiveDate) -> Result<i64> {
    use chrono::TimeZone;
    chrono::Local
        .from_local_datetime(&date.and_hms_opt(0, 0, 0).expect("midnight is valid"))
        .earliest()
        .map(|moment| moment.timestamp())
        .context("could not resolve local midnight")
}

/// The local calendar day a moment belongs to, as the diary spells dates.
fn local_date(moment: DateTime<Utc>) -> String {
    moment
        .with_timezone(&chrono::Local)
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

/// The idle gap heartbeats merge with: 15 minutes, WakaTime's default
/// keystroke timeout. `aw time` defaults to it, and the diary and the board use it
/// as-is, so a day in the diary, a card on the board and a month in `aw time`
/// never disagree about how long something took.
pub const IDLE_GAP_SECONDS: i64 = 900;

/// 可請款比對用的專案鍵：不分大小寫，`-` 與 `_` 視為同一個字元
/// （order-hub 要對得上 order_hub），存檔時統一寫成 `-` 的拼法。
fn billable_key(name: &str) -> String {
    name.trim().to_lowercase().replace('_', "-")
}

/// 只留下落在 [start, end) 的心跳。`aw time --month` 與時間統計共用這一步：
/// 先裁切再合併，跨過邊界的那一段不算，兩邊的數字才會逐秒相同。
fn pings_in_range(mut pings: Vec<i64>, range: Option<(i64, i64)>) -> Vec<i64> {
    if let Some((start, end)) = range {
        pings.retain(|ping| *ping >= start && *ping < end);
    }
    pings
}

/// 時間統計一次最多看多少天；再長的範圍多半是打錯，而且每天都要畫一欄。
pub const MAX_TIME_RANGE_DAYS: i64 = 400;

/// 嚴格的 YYYY-MM-DD；`2026-1-5` 這種寫法不收，網址上的日期只有一種拼法。
fn parse_day(text: &str) -> Result<chrono::NaiveDate> {
    if text.len() != 10 {
        bail!("日期要寫成 YYYY-MM-DD：{text:?}");
    }
    chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .with_context(|| format!("日期要寫成 YYYY-MM-DD：{text:?}"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TimeProject {
    pub name: String,
    pub seconds: i64,
    /// 這段期間有時間的任務數。
    pub tasks: usize,
    pub billable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TimeTask {
    pub id: String,
    pub project: String,
    pub title: String,
    pub seconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TimeDay {
    pub date: String,
    pub projects: std::collections::BTreeMap<String, i64>,
}

/// 一段日期範圍的時間統計，網頁「時間」分頁的資料來源。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TimeReport {
    pub from: String,
    pub to: String,
    pub total_seconds: i64,
    pub billable_seconds: i64,
    pub wall_seconds: i64,
    pub billable: Vec<String>,
    pub projects: Vec<TimeProject>,
    pub tasks: Vec<TimeTask>,
    pub days: Vec<TimeDay>,
    /// [星期（週一 = 0）, 小時, 秒]，只列不是 0 的格子。
    pub heat: Vec<(u32, u32, i64)>,
    /// 每個任務每個本地日的秒數，給工時報表用；不進 /time.json。
    #[serde(skip)]
    pub task_days: Vec<TaskDay>,
    /// 沒有時間戳的工作紀錄（純文字條目），依任務；報表把它們放在該任務最後一列。
    #[serde(skip)]
    pub task_untimed: std::collections::BTreeMap<String, Vec<String>>,
    /// 範圍內蓋了日期、但那天這個任務沒有計時的紀錄：(日期, 內容)，依任務。
    #[serde(skip)]
    pub task_orphans: std::collections::BTreeMap<String, Vec<(String, String)>>,
}

/// `from`..=`to`（本地日期）的時間統計，計法與 `aw time --month` 完全相同：
/// 每個任務各自把範圍內的心跳用 IDLE_GAP_SECONDS 合併，每個任務都完整計入，
/// 不同任務、不同專案重疊的時段不去重（要對客戶請款）。專案時間 = 任務加總，
/// 總計 = 專案加總。`hidden` 是側欄取消勾選的專案（不分大小寫），它們的任務
/// 從所有數字、圖表與「實際經過時間」裡拿掉；`only_billable` 則拿掉所有沒
/// 標可請款的專案。
pub fn time_report(
    store: &Store,
    from: &str,
    to: &str,
    hidden: &[String],
    only_billable: bool,
) -> Result<TimeReport> {
    use chrono::{Datelike, Timelike};
    let first = parse_day(from)?;
    let last = parse_day(to)?;
    if first > last {
        bail!("起始日期不能晚於結束日期");
    }
    let span = (last - first).num_days() + 1;
    if span > MAX_TIME_RANGE_DAYS {
        bail!("範圍最多 {MAX_TIME_RANGE_DAYS} 天，這次要了 {span} 天");
    }
    let start = local_midnight(first)?;
    let end = local_midnight(last.succ_opt().context("range ran off the calendar")?)?;

    let billable = store.billable()?;
    let hidden: Vec<String> = hidden.iter().map(|name| name.to_lowercase()).collect();

    let mut days: Vec<TimeDay> = (0..span)
        .map(|offset| TimeDay {
            date: (first + chrono::Days::new(offset as u64))
                .format("%Y-%m-%d")
                .to_string(),
            projects: Default::default(),
        })
        .collect();
    // 專案不分大小寫合併，顯示最先遇到的拼法（跟清單一樣，照 store.list() 的順序）。
    let mut names: std::collections::HashMap<String, String> = Default::default();
    let mut per_project: std::collections::HashMap<String, (i64, usize)> = Default::default();
    let mut tasks: Vec<TimeTask> = Vec::new();
    let mut heat = [[0i64; 24]; 7];
    let mut intervals: Vec<(i64, i64)> = Vec::new();
    let mut task_days: Vec<TaskDay> = Vec::new();
    let mut task_untimed: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut task_orphans: std::collections::BTreeMap<String, Vec<(String, String)>> = Default::default();

    for task in store.list()? {
        // 可請款的專案用清單裡的拼法當名字（order_hub 與 order-hub 併成同一個），
        // 其他專案不分大小寫合併、顯示最先遇到的拼法。
        // 所有專案都用跟可請款一樣的鍵合併：不分大小寫，`-` 與 `_` 視為同一個字元。
        let key = billable_key(&task.project);
        let is_billable = billable.contains(&key);
        let name = names
            .entry(key.clone())
            .or_insert_with(|| if is_billable { key.clone() } else { task.project.clone() })
            .clone();
        if hidden.contains(&task.project.to_lowercase())
            || hidden.contains(&key)
            || (only_billable && !is_billable)
        {
            continue;
        }
        let pings = pings_in_range(store.pings(&task.id)?, Some((start, end)));
        let seconds = active_seconds(&pings, IDLE_GAP_SECONDS);
        if seconds == 0 {
            continue;
        }
        let entry = per_project.entry(key).or_default();
        entry.0 += seconds;
        entry.1 += 1;
        tasks.push(TimeTask {
            id: task.id.clone(),
            project: name.clone(),
            title: task.title.clone(),
            seconds,
        });

        let mut by_day: std::collections::BTreeMap<usize, i64> = Default::default();
        // 兩次心跳之間的一段，整段算在「第一次心跳」所在的本地日與小時：
        // 這樣每天加起來一定等於範圍總計，不會因為跨午夜而多算或漏算。
        for (span_start, span_end) in active_spans(&pings, IDLE_GAP_SECONDS) {
            let delta = span_end - span_start;
            intervals.push((span_start, span_end));
            let Some(moment) = DateTime::from_timestamp(span_start, 0) else {
                continue;
            };
            let local = moment.with_timezone(&chrono::Local);
            let offset = (local.date_naive() - first).num_days();
            if let Some(day) = usize::try_from(offset).ok().and_then(|i| days.get_mut(i)) {
                *day.projects.entry(name.clone()).or_default() += delta;
                if let Ok(index) = usize::try_from(offset) {
                    *by_day.entry(index).or_default() += delta;
                }
            }
            heat[local.weekday().num_days_from_monday() as usize][local.hour() as usize] += delta;
        }
        let sweep_note = format!("超過 {STALE_TASK_DAYS} 天沒有更新");
        let untimed: Vec<String> = task
            .details
            .iter()
            .filter(|detail| detail.at().is_none() && !detail.text().starts_with(&sweep_note))
            .map(|detail| detail.text().to_owned())
            .collect();
        if !untimed.is_empty() {
            task_untimed.insert(task.id.clone(), untimed);
        }
        let worked_dates: std::collections::HashSet<String> =
            by_day.keys().map(|index| days[*index].date.clone()).collect();
        let orphans: Vec<(String, String)> = task
            .details
            .iter()
            .filter_map(|detail| Some((local_date(detail.at()?), detail.text())))
            .filter(|(date, text)| {
                date.as_str() >= from
                    && date.as_str() <= to
                    && !worked_dates.contains(date)
                    && !text.starts_with(&sweep_note)
            })
            .map(|(date, text)| (date, text.to_owned()))
            .collect();
        if !orphans.is_empty() {
            task_orphans.insert(task.id.clone(), orphans);
        }
        for (index, seconds) in by_day {
            let date = days[index].date.clone();
            let notes = task
                .details
                .iter()
                .filter_map(|detail| Some((detail.at()?, detail.text())))
                .filter(|(at, text)| local_date(*at) == date && !text.starts_with(&sweep_note))
                .map(|(_, text)| text.to_owned())
                .collect();
            task_days.push(TaskDay {
                date,
                task_id: task.id.clone(),
                project: name.clone(),
                title: task.title.clone(),
                seconds,
                notes,
            });
        }
    }

    // 實際經過時間：所有任務的區間聯集，同一秒只算一次。
    intervals.sort_unstable();
    let mut wall_seconds = 0;
    let mut reach: Option<(i64, i64)> = None;
    for (a, b) in intervals {
        reach = match reach {
            Some((from, to)) if a <= to => Some((from, to.max(b))),
            Some((from, to)) => {
                wall_seconds += to - from;
                Some((a, b))
            }
            None => Some((a, b)),
        };
    }
    if let Some((from, to)) = reach {
        wall_seconds += to - from;
    }

    let mut projects: Vec<TimeProject> = per_project
        .into_iter()
        .map(|(key, (seconds, count))| TimeProject {
            name: names[&key].clone(),
            seconds,
            tasks: count,
            billable: billable.contains(&billable_key(&key)),
        })
        .collect();
    projects.sort_by(|l, r| r.seconds.cmp(&l.seconds).then_with(|| l.name.cmp(&r.name)));
    tasks.sort_by(|l, r| r.seconds.cmp(&l.seconds).then_with(|| l.id.cmp(&r.id)));

    let total_seconds = projects.iter().map(|project| project.seconds).sum();
    let billable_seconds = projects
        .iter()
        .filter(|project| project.billable)
        .map(|project| project.seconds)
        .sum();
    let mut cells = Vec::new();
    for (weekday, hours) in heat.iter().enumerate() {
        for (hour, seconds) in hours.iter().enumerate() {
            if *seconds > 0 {
                cells.push((weekday as u32, hour as u32, *seconds));
            }
        }
    }
    Ok(TimeReport {
        from: from.to_owned(),
        to: to.to_owned(),
        total_seconds,
        billable_seconds,
        wall_seconds,
        billable,
        projects,
        tasks,
        days,
        heat: cells,
        task_days,
        task_untimed,
        task_orphans,
    })
}

/// 匯出工時報表要用的原料：一個任務在一個本地日的秒數，連同那天的備註。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDay {
    pub date: String,
    pub task_id: String,
    pub project: String,
    pub title: String,
    pub seconds: i64,
    /// 那天（本地日）蓋了時間戳的工作紀錄，已去掉自動結案的備註。
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorkRow {
    pub date: String,
    pub project: String,
    pub task_id: String,
    pub title: String,
    pub hours: f64,
    pub notes: String,
}

/// 不足 0.5 小時、沒有地方可以併的工時：不進報表列，但要讓使用者看得到。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OmittedWork {
    pub date: String,
    pub project: String,
    pub task_id: String,
    pub title: String,
    pub seconds: i64,
}

/// `/report.json`：把一段時間的任務時間換成「對客戶報工時」的列。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorkReport {
    pub from: String,
    pub to: String,
    pub total_seconds: i64,
    pub wall_seconds: i64,
    /// 整個專案不到 15 分鐘而沒進報表的秒數；total_seconds = 列的秒數 + omitted_seconds。
    pub omitted_seconds: i64,
    /// 可請款清單本身是空的（畫面要提示先標記專案）。
    pub billable_empty: bool,
    pub target_hours: f64,
    pub rows: Vec<WorkRow>,
    /// 沒進任何一列的工時；rows 的秒數加上這裡的秒數 == total_seconds。
    pub omitted: Vec<OmittedWork>,
    pub projects: Vec<String>,
    pub filename: String,
}

/// 報表裡的一塊工時：還沒換成小時之前的 (日期, 任務)，或幾個零碎任務併成的一列。
#[derive(Debug, Clone)]
struct Piece {
    date: chrono::NaiveDate,
    /// 這一列涵蓋的任務 ID（併進來的任務也算），`titles` 與它一一對應。
    ids: Vec<String>,
    titles: Vec<String>,
    /// 「工作內容」要顯示的標題：單一任務的列是它自己的標題，零碎併列是成員標題；
    /// 之後再併進來的別的任務只進備註，不改標題。
    headline: Vec<String>,
    project: String,
    seconds: i64,
    /// 這一列自己任務的備註。
    notes: Vec<String>,
    /// 別的任務併進來時帶來的備註（已經帶標題）。
    extra: Vec<String>,
    /// 這一列是單一真正的任務時為它的 ID；併出來的零碎列是 None。
    primary: Option<String>,
}

/// 0.5 小時為一格；不到半格的一半（15 分鐘）的零碎要併起來。
const REPORT_UNIT_SECONDS: i64 = 1800;
const REPORT_SMALL_PIECE_SECONDS: i64 = REPORT_UNIT_SECONDS / 2;
/// 併出來的標題超過這麼長，就只留第一個加「等 N 項零碎工作」。
const REPORT_TITLE_LIMIT: usize = 40;
/// 同任務的零碎最多往前後搬這麼多天；再遠就改走「同專案同一天」的併列。
const REPORT_MAX_DISPLACEMENT_DAYS: i64 = 3;

/// 同一組裡離 `date` 最近的那一天（距離相同取較早的）。
fn nearest_piece(pieces: &[Piece], date: chrono::NaiveDate) -> Option<usize> {
    (0..pieces.len()).min_by_key(|&index| ((pieces[index].date - date).num_days().abs(), pieces[index].date))
}

/// 這一列的工作內容。
fn piece_title(piece: &Piece) -> String {
    if piece.primary.is_some() {
        return piece.headline.first().cloned().unwrap_or_default();
    }
    let joined = piece.headline.join("、");
    if piece.headline.len() > 1 && joined.chars().count() > REPORT_TITLE_LIMIT {
        format!("{}等 {} 項零碎工作", piece.headline[0], piece.headline.len())
    } else {
        joined
    }
}

/// 這一列最後顯示的備註：自己的在前，別的任務併進來的在後。
fn piece_notes(piece: &Piece) -> Vec<String> {
    piece.notes.iter().chain(piece.extra.iter()).cloned().collect()
}

/// 併進別的任務的列時，備註要帶上來源標題：`標題：內容`，沒有備註就只寫標題。
fn titled_notes(piece: &Piece) -> Vec<String> {
    if piece.primary.is_none() {
        return piece.extra.clone();
    }
    let title = piece.headline.first().cloned().unwrap_or_default();
    let mut out: Vec<String> = if piece.notes.is_empty() {
        vec![title.clone()]
    } else {
        piece.notes.iter().map(|note| format!("{title}：{note}")).collect()
    };
    out.extend(piece.extra.iter().cloned());
    out
}

/// 把 `other` 的秒數、任務 ID 與備註併進 `home`：秒數一定搬過去；同一個任務的備註原樣接上，
/// 不同任務的備註帶標題，任務 ID 也記在這一列上（報表的 task_id 看得到每個併進來的任務）。
fn absorb(home: &mut Piece, other: Piece) {
    home.seconds += other.seconds;
    let same_task = home.primary.is_some() && home.primary == other.primary;
    if same_task {
        home.notes.extend(other.notes.clone());
        home.extra.extend(other.extra.clone());
    } else {
        let carried = titled_notes(&other);
        home.extra.extend(carried);
    }
    for (id, title) in other.ids.iter().zip(other.titles.iter()) {
        if !home.ids.contains(id) {
            home.ids.push(id.clone());
            home.titles.push(title.clone());
        }
    }
}

/// 一個專案的分配（每個專案各自分配，所以一個專案的時間不會落到別的專案的列上）：
/// 1. 同任務裡不到 15 分鐘的零碎，若離該任務某個 15 分鐘以上的日子在 ±3 天內，
///    就併進最近的那天（同距離取較早）；更遠的不搬，留給下一步。
/// 2. 仍不到 15 分鐘的 (日期, 任務)，同一天的併成一列：標題用「、」接，備註帶標題。
/// 3. 併出來還是不到 15 分鐘的，併進同專案最近日期的列（同距離取較早）；
///    專案加起來 >= 15 分鐘卻沒有任何一列夠大，就全併進秒數最多的那天。
///    只有整個專案加起來都不到 15 分鐘，才整個放進 omitted。
/// 4. 專案目標格數 = 專案秒數 / 1800 四捨五入（.25 小時進位），用最大餘數法分格
///    （同餘數：秒數多的、日期早的先）；仍是 0 格的列先併進同任務最近日期的列，
///    再找同專案的列：日期最近的優先，日期同距離取格數多的，再取較早的。
fn allocate_project(pieces: Vec<Piece>) -> (i64, Vec<(Piece, i64)>, Vec<Piece>) {
    let total: i64 = pieces.iter().map(|piece| piece.seconds).sum();

    // 1. 同任務的零碎：只搬 ±3 天內。
    let mut by_task: std::collections::BTreeMap<String, Vec<Piece>> = Default::default();
    for piece in pieces {
        by_task.entry(piece.ids.join(",")).or_default().push(piece);
    }
    let mut merged: Vec<Piece> = Vec::new();
    for (_, task_pieces) in by_task {
        let (mut bigs, smalls): (Vec<Piece>, Vec<Piece>) = task_pieces
            .into_iter()
            .partition(|piece| piece.seconds >= REPORT_SMALL_PIECE_SECONDS);
        let mut stay: Vec<Piece> = Vec::new();
        for small in smalls {
            let near = nearest_piece(&bigs, small.date)
                .filter(|&index| (bigs[index].date - small.date).num_days().abs() <= REPORT_MAX_DISPLACEMENT_DAYS);
            match near {
                Some(index) => absorb(&mut bigs[index], small),
                None => stay.push(small),
            }
        }
        merged.extend(bigs);
        merged.extend(stay);
    }

    // 2. 同一天的零碎併成一列。
    let (mut rows_pre, smalls): (Vec<Piece>, Vec<Piece>) = merged
        .iter()
        .cloned()
        .partition(|piece| piece.seconds >= REPORT_SMALL_PIECE_SECONDS);
    if rows_pre.is_empty() && total < REPORT_SMALL_PIECE_SECONDS {
        // 整個專案不到 15 分鐘：不進報表（秒數也不計進目標）。
        let mut omitted = merged;
        omitted.sort_by(|l, r| l.date.cmp(&r.date).then_with(|| l.ids.cmp(&r.ids)));
        return (0, Vec::new(), omitted);
    }
    let mut by_date: std::collections::BTreeMap<chrono::NaiveDate, Vec<Piece>> = Default::default();
    for small in smalls {
        by_date.entry(small.date).or_default().push(small);
    }
    let mut leftovers: Vec<Piece> = Vec::new();
    for (date, mut group) in by_date {
        let combined = if group.len() == 1 {
            group.remove(0)
        } else {
            group.sort_by(|l, r| l.ids.cmp(&r.ids));
            Piece {
                date,
                ids: group.iter().flat_map(|p| p.ids.clone()).collect(),
                titles: group.iter().flat_map(|p| p.titles.clone()).collect(),
                headline: group.iter().flat_map(|p| p.headline.clone()).collect(),
                project: group[0].project.clone(),
                seconds: group.iter().map(|p| p.seconds).sum(),
                notes: Vec::new(),
                extra: group.iter().flat_map(titled_notes).collect(),
                primary: None,
            }
        };
        if combined.seconds >= REPORT_SMALL_PIECE_SECONDS {
            rows_pre.push(combined);
        } else {
            leftovers.push(combined);
        }
    }
    // 3. 還是不到 15 分鐘：併進同專案最近日期的列。
    if rows_pre.is_empty() {
        leftovers.sort_by(|l, r| r.seconds.cmp(&l.seconds).then(l.date.cmp(&r.date)));
        let mut head = leftovers.remove(0);
        for piece in leftovers.drain(..) {
            absorb(&mut head, piece);
        }
        rows_pre.push(head);
    } else {
        for small in leftovers {
            let target = nearest_piece(&rows_pre, small.date).expect("rows_pre is not empty");
            absorb(&mut rows_pre[target], small);
        }
    }

    // 4. 最大餘數法。
    let kept: i64 = rows_pre.iter().map(|piece| piece.seconds).sum();
    let target_units = (kept + REPORT_UNIT_SECONDS / 2) / REPORT_UNIT_SECONDS;
    let mut units: Vec<i64> = rows_pre.iter().map(|p| p.seconds / REPORT_UNIT_SECONDS).collect();
    let mut leftover = target_units - units.iter().sum::<i64>();
    let mut order: Vec<usize> = (0..rows_pre.len()).collect();
    order.sort_by(|&l, &r| {
        (rows_pre[r].seconds % REPORT_UNIT_SECONDS)
            .cmp(&(rows_pre[l].seconds % REPORT_UNIT_SECONDS))
            .then(rows_pre[r].seconds.cmp(&rows_pre[l].seconds))
            .then(rows_pre[l].date.cmp(&rows_pre[r].date))
    });
    for index in order {
        if leftover <= 0 {
            break;
        }
        units[index] += 1;
        leftover -= 1;
    }
    let mut rows: Vec<(Piece, i64)> = rows_pre.into_iter().zip(units).collect();
    let zero_indexes: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].1 == 0).collect();
    for zero in &zero_indexes {
        let piece = rows[*zero].0.clone();
        let home = (0..rows.len())
            .filter(|&i| rows[i].1 > 0)
            .min_by_key(|&i| {
                let same_task = rows[i].0.primary.is_some() && rows[i].0.primary == piece.primary;
                (
                    u8::from(!same_task),
                    (rows[i].0.date - piece.date).num_days().abs(),
                    -rows[i].1,
                    rows[i].0.date,
                )
            })
            .expect("a project with 15+ minutes has at least one half hour");
        absorb(&mut rows[home].0, piece);
    }
    rows.retain(|(_, units)| *units > 0);
    (target_units, rows, Vec::new())
}

/// 把 (日期, 任務) 的秒數分配成 0.5 小時的整數格，每個專案各自分配（見
/// `allocate_project`）；總目標格數 = 各專案目標加總，沒進報表的專案秒數不計入。
/// 回傳：總目標格數、依日期／專案／格數排好的列、整個專案不到 15 分鐘而沒進報表的零碎。
fn allocate_report_rows(pieces: Vec<Piece>) -> (i64, Vec<(Piece, i64)>, Vec<Piece>) {
    let mut by_project: std::collections::BTreeMap<String, Vec<Piece>> = Default::default();
    for piece in pieces {
        by_project.entry(piece.project.clone()).or_default().push(piece);
    }
    let mut target_units = 0;
    let mut rows: Vec<(Piece, i64)> = Vec::new();
    let mut omitted: Vec<Piece> = Vec::new();
    for (_, project_pieces) in by_project {
        let (units, project_rows, project_omitted) = allocate_project(project_pieces);
        target_units += units;
        rows.extend(project_rows);
        omitted.extend(project_omitted);
    }
    rows.sort_by(|(l, lu), (r, ru)| {
        l.date
            .cmp(&r.date)
            .then_with(|| l.project.cmp(&r.project))
            .then(ru.cmp(lu))
            .then_with(|| l.ids.cmp(&r.ids))
    });
    omitted.sort_by(|l, r| l.date.cmp(&r.date).then_with(|| l.ids.cmp(&r.ids)));
    (target_units, rows, omitted)
}

/// 檔名裡的專案段：只留 [a-z0-9-]。
fn filename_slug(name: &str) -> String {
    let mapped: String = name
        .to_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    let slug = mapped.split('-').filter(|part| !part.is_empty()).collect::<Vec<_>>().join("-");
    if slug.is_empty() { "project".to_owned() } else { slug }
}

/// `<專案>-work-hours-<期間>.tsv`；多個可請款專案是 `billable-…`，
/// 期間是剛好一整個日曆月就寫 `YYYY-MM`，否則 `<from>_<to>`。
fn report_filename(from: &str, to: &str, projects: &[String]) -> String {
    let period = match (parse_day(from), parse_day(to)) {
        (Ok(first), Ok(last)) => {
            use chrono::Datelike;
            let month_end = chrono::NaiveDate::from_ymd_opt(first.year(), first.month() + 1, 1)
                .or_else(|| chrono::NaiveDate::from_ymd_opt(first.year() + 1, 1, 1))
                .and_then(|next| next.pred_opt());
            if first.day() == 1 && Some(last) == month_end {
                first.format("%Y-%m").to_string()
            } else {
                format!("{from}_{to}")
            }
        }
        _ => format!("{from}_{to}"),
    };
    let who = match projects {
        [only] => filename_slug(only),
        _ => "billable".to_owned(),
    };
    format!("{who}-work-hours-{period}.tsv")
}

/// 欄位裡的 Tab 與換行換成空白，TSV 才不會多出欄或列。
fn tsv_field(text: &str) -> String {
    text.chars()
        .map(|ch| if matches!(ch, '\t' | '\n' | '\r') { ' ' } else { ch })
        .collect()
}

/// 對客戶的工時報表。來源與 `time_report` 相同（同樣的範圍與篩選），
/// 一列 = (本地日, 任務)，時數是 0.5 的倍數、加總等於目標總時數。
pub fn work_report(
    store: &Store,
    from: &str,
    to: &str,
    hidden: &[String],
) -> Result<WorkReport> {
    // 工時報表只會有可請款專案：不管畫面上的篩選怎麼設，這裡永遠只算它們。
    let report = time_report(store, from, to, hidden, true)?;
    let pieces: Vec<Piece> = report
        .task_days
        .iter()
        .filter(|day| day.seconds > 0)
        .map(|day| Piece {
            date: parse_day(&day.date).expect("report days are valid dates"),
            ids: vec![day.task_id.clone()],
            titles: vec![day.title.clone()],
            headline: vec![day.title.clone()],
            project: day.project.clone(),
            seconds: day.seconds,
            notes: day.notes.clone(),
            extra: Vec::new(),
            primary: Some(day.task_id.clone()),
        })
        .collect();
    let (target_units, mut allocated, omitted) = allocate_report_rows(pieces);
    // 把一則備註接到某一列：那一列自己的任務直接接，併進來的任務帶標題。
    fn attach(row: &mut Piece, task_id: &str, note: String) {
        if row.primary.as_deref() == Some(task_id) {
            row.notes.push(note);
        } else {
            let title = row
                .ids
                .iter()
                .position(|id| id == task_id)
                .map(|index| row.titles[index].clone())
                .unwrap_or_default();
            row.extra.push(format!("{title}：{note}"));
        }
    }
    // 沒有時間戳的紀錄放在該任務最後一列（日期最晚的那天）。
    for (task_id, notes) in &report.task_untimed {
        if let Some((last, _)) = allocated
            .iter_mut()
            .filter(|(piece, _)| piece.ids.contains(task_id))
            .max_by_key(|(piece, _)| piece.date)
        {
            for note in notes {
                attach(last, task_id, note.clone());
            }
        }
    }
    // 蓋了日期、但那天這個任務沒有計時的紀錄：放到該任務日期最近的列（同距離取較早）。
    for (task_id, notes) in &report.task_orphans {
        for (date, text) in notes {
            let Ok(date) = parse_day(date) else { continue };
            let nearest = allocated
                .iter_mut()
                .filter(|(piece, _)| piece.ids.contains(task_id))
                .min_by_key(|(piece, _)| ((piece.date - date).num_days().abs(), piece.date));
            if let Some((row, _)) = nearest {
                attach(row, task_id, text.clone());
            }
        }
    }
    let rows: Vec<WorkRow> = allocated
        .into_iter()
        .map(|(piece, units)| WorkRow {
            date: piece.date.format("%Y-%m-%d").to_string(),
            task_id: piece.ids.join(","),
            title: piece_title(&piece),
            hours: units as f64 / 2.0,
            notes: {
                // 同一列裡一模一樣的條目只留一條。
                let mut seen = std::collections::HashSet::new();
                piece_notes(&piece)
                    .iter()
                    .filter(|note| seen.insert(note.to_string()))
                    .map(|note| format!("・{}", tsv_field(note)))
                    .collect()
            },
            project: piece.project,
        })
        .collect();
    let omitted: Vec<OmittedWork> = omitted
        .into_iter()
        .map(|piece| OmittedWork {
            date: piece.date.format("%Y-%m-%d").to_string(),
            task_id: piece.ids.join(","),
            title: piece_title(&piece),
            project: piece.project,
            seconds: piece.seconds,
        })
        .collect();
    let omitted_seconds: i64 = omitted.iter().map(|item| item.seconds).sum();
    let mut projects: Vec<String> = rows.iter().map(|row| row.project.clone()).collect();
    projects.sort();
    projects.dedup();
    let filename = report_filename(from, to, &projects);
    Ok(WorkReport {
        from: report.from,
        to: report.to,
        total_seconds: report.total_seconds,
        wall_seconds: report.wall_seconds,
        omitted_seconds,
        billable_empty: report.billable.is_empty(),
        target_hours: target_units as f64 / 2.0,
        rows,
        omitted,
        projects,
        filename,
    })
}

/// 6 欄 TSV：完成日期、工作內容、時數、系統、狀態、備註。沒有表頭、沒有合計列。
/// 超過一個專案時，工作內容前面加 `[專案] `。
pub fn work_report_tsv(report: &WorkReport) -> String {
    let prefixed = report.projects.len() > 1;
    let mut out = String::new();
    for row in &report.rows {
        let title = if prefixed {
            format!("[{}] {}", row.project, row.title)
        } else {
            row.title.clone()
        };
        out.push_str(&format!(
            "{}\t{}\t{:.1}\t\t\t{}\n",
            row.date,
            tsv_field(&title),
            row.hours,
            tsv_field(&row.notes)
        ));
    }
    out
}

/// How many outcomes a day's headline is allowed to name before it stops being
/// a headline and turns into the list underneath it.
const HEADLINE_CLAUSES: usize = 3;

/// One local day of the diary. Days with nothing recorded are simply absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JournalDay {
    /// Local calendar day, YYYY-MM-DD.
    pub date: String,
    pub seconds: i64,
    /// One sentence for the whole day: the model's own once a summary has been
    /// written, built from the day's bullets until then.
    pub headline: String,
    /// The phrase the page highlights inside `headline`; always a substring of
    /// it. None until a summary has been written for this day.
    pub mark: Option<String>,
    /// One sentence per project, or None when no summary has been built for
    /// this day yet — which is what tells the page to fall back rather than
    /// render an empty one.
    pub summary: Option<Vec<ProjectSummary>>,
    pub tasks: Vec<JournalTask>,
}

/// What one task got out of one day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JournalTask {
    pub id: String,
    pub title: String,
    pub project: String,
    pub state: State,
    pub agent: Option<String>,
    pub done_today: bool,
    pub seconds: i64,
    pub items: Vec<JournalItem>,
}

/// One work-log bullet, as the diary shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JournalItem {
    pub at: Option<DateTime<Utc>>,
    pub text: String,
}

/// A task with everything the day loop needs already read off disk: heartbeats
/// once per task instead of once per (task, day), and each bullet filed under
/// the local day it belongs to.
struct DayCandidate<'a> {
    task: &'a Task,
    pings: Vec<i64>,
    bullets: Vec<DayBullet>,
}

/// One work-log bullet, filed under the local day the diary should show it on.
struct DayBullet {
    day: String,
    item: JournalItem,
    /// Whether this bullet is evidence the task was worked on that day. Only a
    /// timestamped one is; an untimed bullet merely rides on the day the task
    /// happened to be last written.
    proves_work: bool,
}

/// The diary for one month: every local day that has work recorded against it,
/// oldest first. A task lands on a day when it was pinged that day or has a
/// bullet stamped that day.
pub fn journal_month(store: &Store, month: &str) -> Result<Vec<JournalDay>> {
    let (start, end) = month_range_local(month)?;
    let tasks = store.list()?;
    let candidates: Vec<DayCandidate> = tasks
        .iter()
        .map(|task| {
            Ok(DayCandidate {
                task,
                pings: store.pings(&task.id)?,
                bullets: day_items(task),
            })
        })
        .collect::<Result<_>>()?;

    let mut date = chrono::DateTime::from_timestamp(start, 0)
        .context("could not resolve the start of the month")?
        .with_timezone(&chrono::Local)
        .date_naive();
    let mut day_start = local_midnight(date)?;
    let mut days = Vec::new();
    while day_start < end {
        let next = date.succ_opt().context("month ran off the calendar")?;
        let day_end = local_midnight(next)?;
        let key = date.format("%Y-%m-%d").to_string();

        let mut day_tasks: Vec<JournalTask> = Vec::new();
        for candidate in &candidates {
            let pings: Vec<i64> = candidate
                .pings
                .iter()
                .copied()
                .filter(|ping| *ping >= day_start && *ping < day_end)
                .collect();
            let bullets: Vec<&DayBullet> = candidate
                .bullets
                .iter()
                .filter(|bullet| bullet.day == key)
                .collect();
            // A task belongs to a day only when something proves it was worked
            // on then: a heartbeat, or a bullet stamped that day. Untimed
            // bullets ride along once the day is earned, but never earn it.
            if pings.is_empty() && !bullets.iter().any(|bullet| bullet.proves_work) {
                continue;
            }
            let items: Vec<JournalItem> =
                bullets.iter().map(|bullet| bullet.item.clone()).collect();
            day_tasks.push(JournalTask {
                id: candidate.task.id.clone(),
                title: candidate.task.title.clone(),
                project: candidate.task.project.clone(),
                state: candidate.task.state,
                agent: candidate.task.agent.clone(),
                done_today: candidate.task.state == State::Done
                    && local_date(candidate.task.updated_at) == key,
                seconds: active_seconds(&pings, IDLE_GAP_SECONDS),
                items,
            });
        }

        if !day_tasks.is_empty() {
            // Biggest effort first. The sort is stable, so tasks that tie on
            // time keep the store's newest-first order and the day is
            // reproducible rather than accidental.
            day_tasks.sort_by(|left, right| right.seconds.cmp(&left.seconds));
            let mut day = JournalDay {
                date: key,
                seconds: day_tasks.iter().map(|task| task.seconds).sum(),
                headline: day_headline(&day_tasks),
                mark: None,
                summary: None,
                tasks: day_tasks,
            };
            apply_summary(store, &mut day);
            days.push(day);
        }

        date = next;
        day_start = day_end;
    }
    Ok(days)
}

/// File a task's bullets under local days, marking which ones prove the task
/// was really worked on that day.
///
/// A timed bullet knows its own day and is proof. An old untimed one only
/// exists as "by the time the task was last touched", so it rides on the task's
/// update day — but it may not pull a task into a day by itself. The unattended
/// sweep moves `updated_at` to the day it closes an abandoned task, and every
/// bullet on a task old enough to be swept predates timestamps; believing them
/// dumped a whole summer of history into the day the sweep ran and let the
/// summarizer report it as that day's work.
///
/// The sweep's own bookkeeping bullet is dropped outright — it is not work, and
/// the diary should not show it at all. It stays in the task file and in
/// `aw time`, which record what happened rather than what was achieved.
fn day_items(task: &Task) -> Vec<DayBullet> {
    let auto_close = auto_close_note();
    task.details
        .iter()
        .filter(|detail| detail.text() != auto_close)
        .map(|detail| {
            let at = detail.at();
            DayBullet {
                day: local_date(at.unwrap_or(task.updated_at)),
                item: JournalItem {
                    at,
                    text: detail.text().to_owned(),
                },
                proves_work: at.is_some(),
            }
        })
        .collect()
}

/// The day's one-line story, assembled from what was actually logged — no LLM,
/// no invention. The first outcome of each of the day's biggest tasks, at most
/// three of them, joined with 「；」 and closed with a single 「。」 so the
/// clauses read as one sentence however they were punctuated.
fn day_headline(tasks: &[JournalTask]) -> String {
    let clauses: Vec<&str> = tasks
        .iter()
        .filter_map(|task| task.items.first())
        .map(|item| item.text.trim().trim_end_matches('。').trim_end())
        .filter(|clause| !clause.is_empty())
        .take(HEADLINE_CLAUSES)
        .collect();
    if clauses.is_empty() {
        return String::new();
    }
    format!("{}。", clauses.join("；"))
}

/// The model `aw journal build` asks for a day's headline. Small and cheap on
/// purpose: this runs from every backup, twice a day, for every day that moved.
const SUMMARY_MODEL: &str = "gemini-3.8-flash-low";

/// The cache contract this build writes. A cache stamped with anything else is
/// stale however well its hash matches, so upgrading `aw` quietly regenerates
/// every day on the next build instead of serving summaries written to an
/// older shape.
const SUMMARY_VERSION: u32 = 4;

/// How many themes one project may contribute to one day. More than this and
/// the page is back to reading a work log instead of a diary, which is the
/// whole thing the summary exists to avoid.
const SUMMARY_BULLETS: usize = 3;

/// Handed to the summarizer so the answer arrives as fields instead of prose.
/// Mirrors `JournalSummary`'s written half; `aw` adds the version, hash and
/// provenance itself.
const SUMMARY_SCHEMA: &str = r#"{"type":"object","properties":{"headline":{"type":"string"},"mark":{"type":"string"},"projects":{"type":"array","items":{"type":"object","properties":{"project":{"type":"string"},"bullets":{"type":"array","items":{"type":"string"}}},"required":["project","bullets"]}}},"required":["headline","mark","projects"]}"#;

/// The day's material is appended to this. Three pieces of wording are
/// load-bearing. 「先寫好 headline 再從裡面剪 mark」: told only that `mark` must
/// appear in `headline`, the model cuts a phrase out of the material instead
/// and the substring rule throws it away. The banned-process paragraph carries
/// a named counter-example, because a list of forbidden words alone still
/// produced 「把 master 的某個 branch deploy 到 production」 — a sentence about
/// how work was shipped, not about what was built. And the two condensation
/// examples are the user's own: given room for several bullets, the model files
/// every work item as its own instead of naming the theme they share.
const JOURNAL_PROMPT: &str = "你在替一位開發者寫他「個人開發日誌」裡的一天，語氣像寫給自己的日記，不是報告。\n\
     下面是這一天實際留下的工作紀錄。\n\
     \n\
     - headline：從所有專案裡挑出當天最重要的一到兩件事，寫成一句繁體中文，60 字以內。\
     這不是各專案句子的串接，而是「今天最重要的是什麼」。\n\
     - mark：先寫好 headline，再從「你剛剛寫的那句 headline」裡剪下最重要的一小段片語，原字不差地照抄；\
     剪出來的字一定要能在 headline 裡用字串搜尋找到。不要從材料剪字。\n\
     - projects：每個專案最多三個 bullet，每個 bullet 是一個主題、一句話，40 字以內。\
     專案名稱必須照抄材料裡中括號 [] 內的名字，不可以自己發明專案，也不可以合併兩個專案。\n\
     \n\
     每個 bullet 要把一類工作【歸納成一個主題】，絕對不要逐項列出，也不要用「、」串成清單。\
     相似的工作項一定要合併成同一個 bullet；一句話就講得完的專案就只寫一個 bullet，寧缺勿濫：\n\
     - 材料裡多個壓力測試相關的工作項 → 寫「處理訂單系統的壓力測試」。\n\
     - 材料裡一堆 server scaling 的 issue → 寫「研究如何 scale server」。\n\
     \n\
     【絕對禁止】把「過程」當成句子的主體：部署、上 production、merge、branch、commit、發版、版本號、\
     CI、跑測試、測試通過、開 PR。\n\
     反例（這種句子完全不該出現）：「把 master 的某個 branch deploy 到 production」。\n\
     要寫的是「做出了什麼、修好了什麼、決定了什麼」，不是「怎麼把它送出去的」。\n\
     \n\
     其他規則：只寫材料裡有的事，不要推測。沒有重要產出的專案就整個省略，寧缺勿濫。\
     不要寫日期，不要寫「今天」。\n\
     \n\
     材料：\n";

/// One project's share of one day — the unit the diary actually renders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSummary {
    /// Spelled the way the store spells it, not the way the model typed it, so
    /// the page can line a summary up with the day's tasks.
    pub project: String,
    /// The day's work on this project as at most `SUMMARY_BULLETS` themes, one
    /// sentence each — never as a list of the items they were distilled from.
    pub bullets: Vec<String>,
}

/// One day's summary, cached beside the store so the diary never pays for a
/// model call to render a page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalSummary {
    /// `SUMMARY_VERSION` when written. Defaulted on read so a cache from an
    /// older `aw` still parses — just far enough to be recognised as stale.
    #[serde(default)]
    pub version: u32,
    /// The whole day in one sentence, written by the model rather than joined
    /// from the projects: the day's most important one or two things.
    #[serde(default)]
    pub headline: String,
    /// Always a verbatim substring of `headline`, or None.
    #[serde(default)]
    pub mark: Option<String>,
    #[serde(default)]
    pub projects: Vec<ProjectSummary>,
    /// Fingerprint of the material this describes. A cache whose hash no longer
    /// matches the day is stale and is ignored until it is rebuilt.
    pub input_hash: String,
    pub generated_at: DateTime<Utc>,
    /// What wrote it, so a summary can be traced back to a model.
    pub command: String,
}

impl JournalSummary {
    /// Whether the page can render this cache at all: it was written to the
    /// contract this code speaks. Nothing else is asked here — a cache whose
    /// hash has moved on is merely hours behind the day, and showing it beats
    /// dropping the reader back into the raw work log the moment new work
    /// lands.
    fn is_renderable(&self) -> bool {
        self.version == SUMMARY_VERSION
    }

    /// Whether a build may leave this cache alone: renderable, and still about
    /// the exact material it was written from.
    fn is_current(&self, material_hash: &str) -> bool {
        self.is_renderable() && self.input_hash == material_hash
    }
}

/// What the model answers with, before any of it is believed.
#[derive(Debug, Clone, Deserialize)]
struct SummaryDraft {
    headline: String,
    #[serde(default)]
    mark: Option<String>,
    #[serde(default)]
    projects: Vec<ProjectDraft>,
}

#[derive(Debug, Clone, Deserialize)]
struct ProjectDraft {
    project: String,
    #[serde(default)]
    bullets: Vec<String>,
}

/// How day summaries get written. `AW_SUMMARIZER` overrides the default with
/// any command line — run through `sh -c` with the prompt appended as its last
/// argument — which is also how the tests stub the model out entirely.
#[derive(Debug, Clone)]
pub struct Summarizer {
    program: String,
    args: Vec<String>,
    /// Recorded in the cache; never the prompt, which would bloat every file.
    label: String,
}

impl Summarizer {
    pub fn from_environment() -> Self {
        match env_nonempty("AW_SUMMARIZER") {
            Some(command) => Self::from_command_line(&command),
            None => Self::agy(),
        }
    }

    /// Wrap a shell command line. The prompt goes through `"$@"` as a single
    /// argument, so quotes and newlines in it can never become shell syntax.
    pub fn from_command_line(command: &str) -> Self {
        Self {
            program: "sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                format!("{command} \"$@\""),
                "sh".to_owned(),
            ],
            label: command.to_owned(),
        }
    }

    /// The default: Antigravity's CLI in print mode, answering against the
    /// schema. `--print` swallows the next argument as its prompt, so it has to
    /// stay last.
    fn agy() -> Self {
        Self {
            program: "agy".to_owned(),
            args: [
                "--model",
                SUMMARY_MODEL,
                "--output-format",
                "json",
                "--json-schema",
                SUMMARY_SCHEMA,
                "--print-timeout",
                "90s",
                "--print",
            ]
            .iter()
            .map(|argument| (*argument).to_owned())
            .collect(),
            label: format!(
                "agy --model {SUMMARY_MODEL} --output-format json --json-schema <schema> \
                 --print-timeout 90s --print"
            ),
        }
    }

    fn run(&self, prompt: &str) -> Result<SummaryDraft> {
        let output = ProcessCommand::new(&self.program)
            .args(&self.args)
            .arg(prompt)
            .output()
            .with_context(|| format!("could not run {}; is it on PATH?", self.program))?;
        if !output.status.success() {
            bail!(
                "{} exited with {}: {}",
                self.program,
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        parse_summary(&String::from_utf8_lossy(&output.stdout))
    }
}

/// Read a summarizer's stdout. `agy` wraps the model's answer in a report
/// object whose `structured_output` holds the schema'd fields; a bare JSON
/// object is taken as-is, which is what makes a one-line script a usable
/// summarizer.
fn parse_summary(stdout: &str) -> Result<SummaryDraft> {
    let value: serde_json::Value =
        serde_json::from_str(stdout.trim()).context("the summarizer did not print JSON")?;
    let payload = match value.get("structured_output") {
        Some(inner) => inner.clone(),
        None => value,
    };
    serde_json::from_value(payload).context("the summarizer's JSON has no usable headline")
}

/// Everything about a day that a summary describes, as one canonical string.
/// It is both what the model reads and what the cache is fingerprinted on, so
/// the two can never drift apart.
fn day_material(day: &JournalDay) -> String {
    let mut material = format!("DAY {}\n", day.date);
    for task in &day.tasks {
        material.push_str(&format!(
            "TASK {} [{}] {} state={} done_today={}\n",
            task.id, task.project, task.title, task.state, task.done_today
        ));
        for (index, item) in task.items.iter().enumerate() {
            material.push_str(&format!("  item {index}: {}\n", item.text));
        }
    }
    material
}

/// Fingerprint the material. `DefaultHasher` is stable within a Rust release
/// but not promised across them — a toolchain bump therefore costs one model
/// call per day and nothing else, which is a fair price for no new dependency.
fn material_hash(material: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    material.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// The fingerprint a day's cache carries while it still describes that day.
/// `aw serve` needs it too, to decide which days a page view should quietly
/// rebuild behind the reader.
pub(crate) fn journal_material_hash(day: &JournalDay) -> String {
    material_hash(&day_material(day))
}

/// Whether `aw journal build` would write this day again: no cache at all, one
/// written to an older contract, or one describing material that has moved
/// since. Displaying is a laxer test — see `apply_summary`.
pub(crate) fn journal_cache_is_stale(cached: Option<&JournalSummary>, day: &JournalDay) -> bool {
    !cached.is_some_and(|cache| cache.is_current(&journal_material_hash(day)))
}

/// Overlay a day's cached summary, whenever that cache is one this code still
/// speaks. A stale hash does not hide it: today's summary goes stale the moment
/// the next bullet lands, and falling back to the raw work log for the rest of
/// the day is exactly the wrong trade — the day is merely hours behind, and
/// `aw serve` rebuilds it in the background. A cache from an older `aw` is a
/// different matter: its shape is not one the page can render, so the day is
/// left as the bullets built it, with `summary` at None to say so.
fn apply_summary(store: &Store, day: &mut JournalDay) {
    let Some(summary) = store.journal_summary(&day.date) else {
        return;
    };
    if !summary.is_renderable() {
        return;
    }
    // Only ever written with one, but a cache edited by hand must not blank the
    // sentence the day's own bullets already produced.
    if !summary.headline.is_empty() {
        day.headline = summary.headline;
        day.mark = summary
            .mark
            .filter(|mark| day.headline.contains(mark.as_str()));
    }
    day.summary = Some(summary.projects);
}

/// Keep only what the page can trust: a day headline, a mark that verbatim
/// occurs inside it, and up to `SUMMARY_BULLETS` themes for each project that
/// is really in the day. A model that breaks one rule loses that field or that
/// project, never the whole day.
fn validated_summary(
    draft: SummaryDraft,
    day: &JournalDay,
    input_hash: String,
    command: String,
) -> Option<JournalSummary> {
    let headline = draft.headline.trim().to_owned();
    if headline.is_empty() {
        return None;
    }
    let mark = draft
        .mark
        .map(|mark| mark.trim().to_owned())
        .filter(|mark| !mark.is_empty() && headline.contains(mark.as_str()));
    let mut projects: Vec<ProjectSummary> = Vec::new();
    for project in draft.projects {
        let name = project.project.trim();
        // A project the model invented names work that did not happen, which is
        // the one failure a reader could not catch. The store's own spelling
        // wins so the page can match a summary to the day's tasks.
        let Some(known) = day
            .tasks
            .iter()
            .find(|task| task.project.eq_ignore_ascii_case(name))
        else {
            continue;
        };
        if projects
            .iter()
            .any(|kept| kept.project.eq_ignore_ascii_case(name))
        {
            continue;
        }
        // Three themes is the whole budget, and an empty one is a rule the
        // model broke rather than a line the page should leave blank.
        let bullets: Vec<String> = project
            .bullets
            .iter()
            .map(|bullet| bullet.trim().to_owned())
            .filter(|bullet| !bullet.is_empty())
            .take(SUMMARY_BULLETS)
            .collect();
        if bullets.is_empty() {
            continue;
        }
        projects.push(ProjectSummary {
            project: known.project.clone(),
            bullets,
        });
    }
    if projects.is_empty() {
        return None;
    }
    Some(JournalSummary {
        version: SUMMARY_VERSION,
        headline,
        mark,
        projects,
        input_hash,
        generated_at: Utc::now(),
        command,
    })
}

#[derive(Debug, Clone, Default)]
pub struct JournalBuildOptions {
    /// One month (YYYY-MM) instead of the default scope.
    pub month: Option<String>,
    /// One local day (YYYY-MM-DD); wins over `month`.
    pub date: Option<String>,
    /// Rewrite summaries that are already up to date.
    pub force: bool,
}

/// What one build run did. Warnings are carried separately from the days that
/// were written so an unattended backup can mention a model outage without
/// treating it as a failure.
#[derive(Debug, Clone, Default)]
pub struct JournalBuild {
    pub written: Vec<String>,
    pub warnings: Vec<String>,
}

impl JournalBuild {
    pub fn message(&self) -> String {
        if self.written.is_empty() && self.warnings.is_empty() {
            return "journal: nothing to build".to_owned();
        }
        self.written
            .iter()
            .chain(self.warnings.iter())
            .cloned()
            .collect::<Vec<String>>()
            .join("\n")
    }
}

/// Write a summary for every day that has work but no fresh one. Days already
/// summarized are skipped, which is what makes this cheap enough to run from
/// every backup.
pub fn build_journal(
    store: &Store,
    options: &JournalBuildOptions,
    summarizer: &Summarizer,
) -> Result<JournalBuild> {
    let mut build = JournalBuild::default();
    for month in build_months(options)? {
        for day in journal_month(store, &month)? {
            if options.date.as_deref().is_some_and(|date| date != day.date) {
                continue;
            }
            let hash = journal_material_hash(&day);
            // A build is stricter than the page: a cache the diary still shows
            // because it speaks this contract is rewritten here as soon as its
            // hash moves, and one from an older `aw` on the next ordinary run
            // rather than waiting for --force.
            let stale = journal_cache_is_stale(store.journal_summary(&day.date).as_ref(), &day);
            if !stale && !options.force {
                continue;
            }
            let prompt = format!("{JOURNAL_PROMPT}{}", day_material(&day));
            let draft = match summarizer.run(&prompt) {
                Ok(draft) => draft,
                // A model that is down or slow must not fail an unattended run:
                // the day stays unsummarized and the next build retries it.
                Err(error) => {
                    build
                        .warnings
                        .push(format!("journal {} skipped: {error}", day.date));
                    continue;
                }
            };
            let Some(summary) = validated_summary(draft, &day, hash, summarizer.label.clone())
            else {
                build.warnings.push(format!(
                    "journal {} skipped: the summarizer named no project this day has",
                    day.date
                ));
                continue;
            };
            store.save_journal_summary(&day.date, &summary)?;
            build
                .written
                .push(format!("journal {}: {}", day.date, summary.headline));
        }
    }
    Ok(build)
}

/// Which months a build covers: the month of an explicit `--date`, an explicit
/// `--month`, or by default this month plus yesterday's when they differ — a
/// build run just after midnight must still summarize the day that just ended.
fn build_months(options: &JournalBuildOptions) -> Result<Vec<String>> {
    if let Some(date) = &options.date {
        validate_day(date)?;
        return Ok(vec![date[..7].to_owned()]);
    }
    if let Some(month) = &options.month {
        // Parsed here so a typo fails the command outright instead of quietly
        // summarizing nothing.
        month_range_local(month)?;
        return Ok(vec![month.clone()]);
    }
    let today = chrono::Local::now().date_naive();
    let yesterday = today.pred_opt().context("date ran off the calendar")?;
    let this_month = today.format("%Y-%m").to_string();
    let last_month = yesterday.format("%Y-%m").to_string();
    if last_month == this_month {
        Ok(vec![this_month])
    } else {
        Ok(vec![last_month, this_month])
    }
}

fn ping_session_id() -> Option<String> {
    use std::io::{IsTerminal, Read};
    let mut stdin = std::io::stdin();
    if !stdin.is_terminal() {
        let mut buffer = String::new();
        if stdin.read_to_string(&mut buffer).is_ok()
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&buffer)
            && let Some(id) = value.get("session_id").and_then(|id| id.as_str())
            && !id.is_empty()
        {
            return Some(id.to_owned());
        }
    }
    AgentSession::detect(None, None).session_id
}

/// Commit every change under the store root into a git repository that
/// lives alongside the data, then push if `origin` is configured.
pub fn backup_store(store: &Store) -> Result<String> {
    backup_store_with(store, &Summarizer::from_environment())
}

/// The backup with its summarizer supplied, so the whole path can be exercised
/// without a model behind it.
fn backup_store_with(store: &Store, summarizer: &Summarizer) -> Result<String> {
    let root = store.root();
    fs::create_dir_all(root).with_context(|| format!("could not create {}", root.display()))?;
    if !root.join(".git").exists() {
        run_git(root, &["init", "-q"])?;
        // The negations matter: a global core.excludesFile commonly ignores
        // *.log, which would silently drop every heartbeat from the backup.
        fs::write(
            root.join(".gitignore"),
            ".lock\n.stop-reminder-stamp\nbackup.log\n\
             !tasks/*.json\n!heartbeats/*.log\n!journal/*.json\n!billable.json\n!milestones/*.json\n",
        )?;
    }
    // A store backed up before newer tracked files existed has a .gitignore
    // without their lines; add each once and leave the rest of the file alone.
    let ignore = root.join(".gitignore");
    if let Ok(mut existing) = fs::read_to_string(&ignore) {
        let mut changed = false;
        for entry in ["!billable.json", "!milestones/*.json"] {
            if !existing.lines().any(|line| line.trim() == entry) {
                if !existing.ends_with('\n') && !existing.is_empty() {
                    existing.push('\n');
                }
                existing.push_str(entry);
                existing.push('\n');
                changed = true;
            }
        }
        if changed {
            fs::write(&ignore, existing)?;
        }
    }
    // Before the change detection on purpose: sweeping stale tasks is itself a
    // change worth committing, even on a day when nothing else moved.
    let completed = complete_stale_tasks(store, Utc::now(), TimeDelta::days(STALE_TASK_DAYS))?;
    let swept = stale_note(&completed);
    // Also before `git add`, so a summary written now is committed with the
    // very snapshot it describes. Best-effort throughout: the twice-daily
    // backup is the only thing that runs unattended, and a model that is down
    // must cost a warning, never the snapshot.
    let journal = match build_journal(store, &JournalBuildOptions::default(), summarizer) {
        Ok(build) if build.warnings.is_empty() => String::new(),
        Ok(build) => format!(" {}", build.warnings.join(" ")),
        Err(error) => format!(" journal build failed: {error}"),
    };
    run_git(root, &["add", "-A"])?;
    if run_git(root, &["status", "--porcelain"])?.trim().is_empty() {
        return Ok(format!("Backup: nothing changed.{journal}"));
    }
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
    let identity_missing = run_git(root, &["config", "user.name"])
        .map(|name| name.trim().is_empty())
        .unwrap_or(true);
    let mut commit: Vec<&str> = Vec::new();
    if identity_missing {
        commit.extend([
            "-c",
            "user.name=aw backup",
            "-c",
            "user.email=aw-backup@localhost",
        ]);
    }
    let message = format!("backup {stamp}");
    commit.extend(["commit", "-q", "-m", &message]);
    run_git(root, &commit)?;

    let has_origin = run_git(root, &["remote", "get-url", "origin"]).is_ok();
    if has_origin {
        run_git(root, &["push", "-q"]).context("backup committed but push to origin failed")?;
        Ok(format!(
            "Backup: committed and pushed ({stamp}).{swept}{journal}"
        ))
    } else {
        Ok(format!(
            "Backup: committed ({stamp}).{swept}{journal} Add a remote to push off-machine: \
             git -C '{}' remote add origin <private repo url>",
            root.display()
        ))
    }
}

/// Close every active task nobody has touched for `max_age`, and report which
/// ones were closed. Backlog items are deliberately exempt: queued work is
/// supposed to sit still, so ageing out is not evidence of abandonment there.
fn complete_stale_tasks(
    store: &Store,
    now: DateTime<Utc>,
    max_age: TimeDelta,
) -> Result<Vec<String>> {
    let mut stale: Vec<String> = store
        .list()?
        .into_iter()
        .filter(|task| task.state.is_active() && now - task.updated_at > max_age)
        .map(|task| task.id)
        .collect();
    stale.sort();

    for id in &stale {
        // Through `edit` so the store lock and the atomic write still apply:
        // an agent may well be writing the board while the backup runs.
        store.edit(id, |task| {
            task.state = State::Done;
            task.next.clear();
            task.ask.clear();
            // Stamped with the sweep's own clock, so the diary files this
            // bullet under the day the backup closed the task.
            task.details.push(Detail::Timed {
                at: now,
                text: auto_close_note(),
            });
            task.updated_at = now;
            Ok(())
        })?;
    }
    Ok(stale)
}

/// What the backup says about the tasks it swept — nothing at all when it
/// swept none, so an ordinary backup report stays a single sentence.
fn stale_note(completed: &[String]) -> String {
    if completed.is_empty() {
        return String::new();
    }
    let plural = if completed.len() == 1 {
        "task"
    } else {
        "tasks"
    };
    // Ends with a period so the no-remote report does not run this sentence
    // into the "Add a remote" hint that follows it.
    format!(
        " Auto-completed {} stale {plural}: {}.",
        completed.len(),
        completed.join(", ")
    )
}

fn run_git(root: &Path, args: &[&str]) -> Result<String> {
    let output = ProcessCommand::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .context("could not run git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The argv that resumes a conversation for a known agent.
pub fn resume_argv(agent: &str, session_id: &str) -> Result<Vec<String>> {
    let argv: Vec<&str> = match agent {
        "claude" => vec!["claude", "--resume", session_id],
        "codex" => vec!["codex", "resume", session_id],
        other => bail!(
            "no resume recipe for agent {other:?}; its session ID is {session_id} — \
             resume it with that agent's own CLI"
        ),
    };
    Ok(argv.into_iter().map(str::to_owned).collect())
}

#[derive(Debug)]
struct WorkContext {
    directory: PathBuf,
    project: String,
    branch: Option<String>,
    dirty: Option<bool>,
}

impl WorkContext {
    fn detect(current_dir: &Path) -> Self {
        let git_root = git_output(current_dir, ["rev-parse", "--show-toplevel"]).map(PathBuf::from);
        let directory = git_root.unwrap_or_else(|| current_dir.to_path_buf());
        let project = directory
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|name| !name.is_empty())
            .unwrap_or("work")
            .to_owned();
        let branch =
            git_output(current_dir, ["branch", "--show-current"]).filter(|value| !value.is_empty());
        let dirty =
            git_output(current_dir, ["status", "--porcelain"]).map(|value| !value.is_empty());

        Self {
            directory,
            project,
            branch,
            dirty,
        }
    }
}

fn git_output<const N: usize>(current_dir: &Path, args: [&str; N]) -> Option<String> {
    let output = ProcessCommand::new("git")
        .args(args)
        .current_dir(current_dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    String::from_utf8(output.stdout)
        .ok()
        .map(|value| value.trim().to_owned())
}

#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn from_environment() -> Result<Self> {
        if let Some(path) = env::var_os("AW_HOME") {
            if path.is_empty() {
                bail!("AW_HOME cannot be empty");
            }
            return Ok(Self::new(path));
        }

        let user_dirs = UserDirs::new().context("could not determine the home directory")?;
        Ok(Self::new(user_dirs.home_dir().join(".agent-work")))
    }

    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn tasks_dir(&self) -> PathBuf {
        self.root.join("tasks")
    }

    fn lock_path(&self) -> PathBuf {
        self.root.join(".lock")
    }

    fn sequence_path(&self) -> PathBuf {
        self.root.join(".next-id")
    }

    fn task_path(&self, id: &str) -> Result<PathBuf> {
        validate_task_id(id)?;
        Ok(self.tasks_dir().join(format!("{id}.json")))
    }

    pub fn contains(&self, id: &str) -> Result<bool> {
        Ok(self.task_path(id)?.exists())
    }

    pub fn create<F>(&self, requested_id: Option<String>, build: F) -> Result<Task>
    where
        F: FnOnce(String) -> Task,
    {
        self.with_exclusive_lock(|| {
            let id = match requested_id {
                Some(id) => {
                    validate_task_id(&id)?;
                    id
                }
                None => self.next_id_unlocked()?,
            };
            if self.contains(&id)? {
                bail!("task {id} already exists; use `aw update {id}`");
            }

            let task = build(id);
            self.save_unlocked(&task)?;
            Ok(task)
        })
    }

    pub fn edit<F>(&self, id: &str, edit: F) -> Result<Task>
    where
        F: FnOnce(&mut Task) -> Result<()>,
    {
        self.with_exclusive_lock(|| {
            let mut task = self.load(id)?;
            edit(&mut task)?;
            self.save_unlocked(&task)?;
            Ok(task)
        })
    }

    pub fn load(&self, id: &str) -> Result<Task> {
        let path = self.task_path(id)?;
        let file = File::open(&path).with_context(|| format!("task {id} does not exist"))?;
        serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("could not read {}", path.display()))
    }

    pub fn save(&self, task: &Task) -> Result<()> {
        self.with_exclusive_lock(|| self.save_unlocked(task))
    }

    fn save_unlocked(&self, task: &Task) -> Result<()> {
        let path = self.task_path(&task.id)?;
        let tasks_dir = self.tasks_dir();
        fs::create_dir_all(&tasks_dir)
            .with_context(|| format!("could not create {}", tasks_dir.display()))?;

        let mut temporary = NamedTempFile::new_in(&tasks_dir).with_context(|| {
            format!(
                "could not create a temporary file in {}",
                tasks_dir.display()
            )
        })?;
        serde_json::to_writer_pretty(&mut temporary, task).context("could not serialize task")?;
        temporary.write_all(b"\n")?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(&path)
            .map_err(|error| error.error)
            .with_context(|| format!("could not replace {}", path.display()))?;
        Ok(())
    }

    pub(crate) fn with_exclusive_lock<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        fs::create_dir_all(&self.root)
            .with_context(|| format!("could not create {}", self.root.display()))?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.lock_path())
            .context("could not open the aw store lock")?;
        lock.lock_exclusive()
            .context("could not lock the aw store")?;
        let result = operation();
        FileExt::unlock(&lock).context("could not unlock the aw store")?;
        result
    }

    fn next_id_unlocked(&self) -> Result<String> {
        let sequence_path = self.sequence_path();
        let last = if sequence_path.exists() {
            let value = fs::read_to_string(&sequence_path)
                .with_context(|| format!("could not read {}", sequence_path.display()))?;
            value
                .trim()
                .parse::<u64>()
                .with_context(|| format!("invalid sequence in {}", sequence_path.display()))?
        } else {
            0
        };

        let mut next = last.checked_add(1).context("task ID sequence exhausted")?;
        loop {
            let id = format!("AW-{next:04}");
            if !self.contains(&id)? {
                write_atomic(&sequence_path, format!("{next}\n").as_bytes())?;
                return Ok(id);
            }
            next = next.checked_add(1).context("task ID sequence exhausted")?;
        }
    }

    fn heartbeats_dir(&self) -> PathBuf {
        self.root.join("heartbeats")
    }

    fn heartbeat_path(&self, id: &str) -> Result<PathBuf> {
        validate_task_id(id)?;
        Ok(self.heartbeats_dir().join(format!("{id}.log")))
    }

    /// Append a heartbeat for the task, deduplicated to one per
    /// PING_DEDUPE_SECONDS so hook traffic stays cheap and files stay small.
    pub fn record_ping(&self, id: &str, now: i64) -> Result<bool> {
        if let Some(last) = self.pings(id)?.last()
            && now - last < PING_DEDUPE_SECONDS
        {
            return Ok(false);
        }
        let path = self.heartbeat_path(id)?;
        fs::create_dir_all(self.heartbeats_dir())?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("could not open {}", path.display()))?;
        // One write of the whole line: with O_APPEND the kernel places it
        // atomically, so two writers can never glue their timestamps together.
        file.write_all(format!("{now}\n").as_bytes())?;
        Ok(true)
    }

    /// All heartbeat timestamps recorded for a task, oldest first.
    pub fn pings(&self, id: &str) -> Result<Vec<i64>> {
        let path = self.heartbeat_path(id)?;
        if !path.exists() {
            return Ok(Vec::new());
        }
        let contents = fs::read_to_string(&path)
            .with_context(|| format!("could not read {}", path.display()))?;
        Ok(contents.lines().flat_map(parse_ping_line).collect())
    }

    /// Reuse the spelling of an existing project whose name matches
    /// case-insensitively, so "yourclinic" and "YourClinic" never split into
    /// two projects. Best-effort: unreadable task files are skipped rather
    /// than failing the `aw start` that asked.
    pub fn canonical_project_name(&self, requested: String) -> Result<String> {
        let tasks_dir = self.tasks_dir();
        if !tasks_dir.exists() {
            return Ok(requested);
        }
        for entry in fs::read_dir(&tasks_dir)
            .with_context(|| format!("could not read {}", tasks_dir.display()))?
        {
            let path = entry?.path();
            if path.extension() != Some(OsStr::new("json")) {
                continue;
            }
            let Ok(file) = File::open(&path) else {
                continue;
            };
            let Ok(task) = serde_json::from_reader::<_, Task>(BufReader::new(file)) else {
                continue;
            };
            if task.project.eq_ignore_ascii_case(&requested) {
                return Ok(task.project);
            }
        }
        Ok(requested)
    }

    pub fn list(&self) -> Result<Vec<Task>> {
        let tasks_dir = self.tasks_dir();
        if !tasks_dir.exists() {
            return Ok(Vec::new());
        }

        let mut tasks = Vec::new();
        for entry in fs::read_dir(&tasks_dir)
            .with_context(|| format!("could not read {}", tasks_dir.display()))?
        {
            let path = entry?.path();
            if path.extension() != Some(OsStr::new("json")) {
                continue;
            }
            let file = File::open(&path)?;
            let task = serde_json::from_reader(BufReader::new(file))
                .with_context(|| format!("could not read {}", path.display()))?;
            tasks.push(task);
        }
        tasks.sort_by(|left: &Task, right: &Task| right.updated_at.cmp(&left.updated_at));
        Ok(tasks)
    }

    pub fn active_in_directory(&self, directory: &Path) -> Result<Vec<Task>> {
        self.active_in_directory_unlocked(directory)
    }

    fn active_in_directory_unlocked(&self, directory: &Path) -> Result<Vec<Task>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|task| task.state.is_active() && task.directory == directory)
            .collect())
    }

    /// Where each project is usually worked on: the directory most of its
    /// tasks used, preferring one that still exists on disk (a moved or
    /// deleted worktree should not become the home a new item binds to).
    pub fn project_homes(&self) -> Result<Vec<ProjectHome>> {
        Ok(project_homes(&self.list()?))
    }

    /// Delete a queued task outright. Anything that has been worked on carries
    /// cues, heartbeats, and conversation history worth keeping, so only
    /// backlog items may be thrown away — the rest get `aw done`.
    pub fn remove_backlog(&self, id: &str) -> Result<()> {
        self.with_exclusive_lock(|| {
            let task = self.load(id)?;
            if task.state != State::Backlog {
                bail!("only backlog items can be removed; finish {id} with `aw done` instead");
            }
            // Moving a task back to backlog must not launder it into something
            // deletable: heartbeats, work-log bullets, and conversations are
            // history, and history is never thrown away by a button.
            if !task.sessions.is_empty() || !task.details.is_empty() || task.kickoff.is_some() {
                bail!(
                    "only untouched backlog items can be removed; {id} has work history — \
                     finish it with `aw done` instead"
                );
            }
            let path = self.task_path(id)?;
            fs::remove_file(&path)
                .with_context(|| format!("could not delete {}", path.display()))?;
            let heartbeats = self.heartbeat_path(id)?;
            if heartbeats.exists() {
                fs::remove_file(&heartbeats)
                    .with_context(|| format!("could not delete {}", heartbeats.display()))?;
            }
            Ok(())
        })
    }

    /// Where detached agent runs append their output.
    fn runs_dir(&self) -> PathBuf {
        self.root.join("runs")
    }

    fn billable_path(&self) -> PathBuf {
        self.root.join("billable.json")
    }

    /// 要向客戶請款的專案：小寫、排序、不重複。檔案不存在 = 空清單；檔案壞掉
    /// 要報錯，不能當成空的——下一次寫入會把使用者的設定蓋掉。
    pub fn billable(&self) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct BillableFile {
            #[serde(default)]
            projects: Vec<String>,
        }
        let path = self.billable_path();
        if !path.exists() {
            return Ok(Vec::new());
        }
        let file = File::open(&path).with_context(|| format!("could not read {}", path.display()))?;
        let parsed: BillableFile = serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("could not read {}", path.display()))?;
        let mut projects: Vec<String> = parsed
            .projects
            .iter()
            .map(|name| billable_key(name))
            .filter(|name| !name.is_empty())
            .collect();
        projects.sort();
        projects.dedup();
        Ok(projects)
    }

    /// 開關一個專案的可請款標記（不分大小寫），回傳新的清單。
    pub fn set_billable(&self, project: &str, on: bool) -> Result<Vec<String>> {
        let key = billable_key(project);
        if key.is_empty() {
            bail!("project cannot be empty");
        }
        self.with_exclusive_lock(|| {
            let mut projects = self.billable()?;
            projects.retain(|name| *name != key);
            if on {
                projects.push(key.clone());
                projects.sort();
            }
            let mut body = serde_json::to_vec_pretty(&serde_json::json!({ "projects": projects }))
                .context("could not serialize billable.json")?;
            body.push(b'\n');
            write_atomic(&self.billable_path(), &body)?;
            Ok(projects)
        })
    }

    fn journal_dir(&self) -> PathBuf {
        self.root.join("journal")
    }

    fn journal_path(&self, date: &str) -> Result<PathBuf> {
        validate_day(date)?;
        Ok(self.journal_dir().join(format!("{date}.json")))
    }

    /// The cached summary for a local day, or None when there is none to read.
    /// Best-effort on purpose: a truncated or hand-mangled cache has to degrade
    /// the diary to its built-from-bullets headline, never fail the page.
    pub fn journal_summary(&self, date: &str) -> Option<JournalSummary> {
        let file = File::open(self.journal_path(date).ok()?).ok()?;
        serde_json::from_reader(BufReader::new(file)).ok()
    }

    pub fn save_journal_summary(&self, date: &str, summary: &JournalSummary) -> Result<()> {
        let path = self.journal_path(date)?;
        let mut body =
            serde_json::to_vec_pretty(summary).context("could not serialize the summary")?;
        body.push(b'\n');
        write_atomic(&path, &body)
    }
}

/// One heartbeat line. Older concurrent writers sometimes glued two timestamps
/// together ("17000000001700000030"); a run of digits whose length is a
/// multiple of 10 and longer than 10 is split back into 10-digit timestamps.
/// Anything else that is not a number is skipped, as before.
fn parse_ping_line(line: &str) -> Vec<i64> {
    let line = line.trim();
    if line.len() > 10
        && line.len().is_multiple_of(10)
        && line.bytes().all(|byte| byte.is_ascii_digit())
    {
        return line
            .as_bytes()
            .chunks(10)
            .filter_map(|chunk| std::str::from_utf8(chunk).ok()?.parse().ok())
            .collect();
    }
    line.parse::<i64>().ok().into_iter().collect()
}

fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context("atomic write needs a parent directory")?;
    fs::create_dir_all(parent)?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary.write_all(contents)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("could not replace {}", path.display()))?;
    Ok(())
}

/// Everything `aw add` and the board's add form need to queue an item.
#[derive(Debug, Clone, Default)]
pub struct AddRequest {
    pub id: Option<String>,
    pub title: String,
    pub project: Option<String>,
    pub dir: Option<String>,
    pub summary: Option<String>,
    pub next: Option<String>,
}

/// Queue a task without starting work on it. Shared by `aw add` and `POST /add`
/// so the board and the CLI resolve directories the same way.
pub fn add_backlog(store: &Store, request: AddRequest, current_dir: &Path) -> Result<Task> {
    let title = request.title.trim().to_owned();
    if title.is_empty() {
        bail!("a backlog item needs a title");
    }
    let home = resolve_backlog_home(store, request.project, request.dir, current_dir)?;
    let summary = request.summary.unwrap_or_default();
    let next = request.next.unwrap_or_default();
    store.create(request.id, |id| Task {
        id,
        project: home.name,
        title,
        state: State::Backlog,
        summary,
        next,
        ask: String::new(),
        details: Vec::new(),
        updated_at: Utc::now(),
        directory: home.directory,
        // A queued item has not been touched yet: branch and dirty state are
        // captured when the agent that picks it up runs `aw update`.
        branch: None,
        dirty: None,
        agent: None,
        session_id: None,
        sessions: Vec::new(),
        kickoff: None,
    })
}

/// Decide where a queued item will be worked on: an explicit `--dir` wins, then
/// the project's usual home, then the current worktree. The directory is not
/// checked here — a backlog item may name a worktree that does not exist yet;
/// `aw kick` is where it has to be real.
fn resolve_backlog_home(
    store: &Store,
    project: Option<String>,
    dir: Option<String>,
    current_dir: &Path,
) -> Result<ProjectHome> {
    let project = project
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let dir = dir
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());

    if let Some(dir) = dir {
        let directory = expand_home(&dir);
        let name = project.unwrap_or_else(|| {
            directory
                .file_name()
                .and_then(OsStr::to_str)
                .filter(|name| !name.is_empty())
                .unwrap_or("work")
                .to_owned()
        });
        return Ok(ProjectHome {
            name: store.canonical_project_name(name)?,
            directory,
        });
    }

    if let Some(project) = project {
        if let Some(home) = store
            .project_homes()?
            .into_iter()
            .find(|home| home.name.eq_ignore_ascii_case(&project))
        {
            return Ok(home);
        }
        return Ok(ProjectHome {
            name: store.canonical_project_name(project)?,
            directory: WorkContext::detect(current_dir).directory,
        });
    }

    let context = WorkContext::detect(current_dir);
    Ok(ProjectHome {
        name: store.canonical_project_name(context.project)?,
        directory: context.directory,
    })
}

/// Expand a leading `~`, which a shell would have expanded had the path not
/// arrived through a JSON body or a quoted flag.
fn expand_home(value: &str) -> PathBuf {
    let Some(rest) = value.strip_prefix('~') else {
        return PathBuf::from(value);
    };
    let Some(user_dirs) = UserDirs::new() else {
        return PathBuf::from(value);
    };
    let home = user_dirs.home_dir();
    match rest.strip_prefix('/') {
        Some(rest) => home.join(rest),
        None if rest.is_empty() => home.to_path_buf(),
        // `~other/...` names another user's home, which we cannot resolve.
        None => PathBuf::from(value),
    }
}

#[derive(Debug, Clone, Default)]
pub struct KickOptions {
    pub agent: KickAgent,
    pub worktree: bool,
    /// Show the command and prompt instead of launching anything.
    pub print: bool,
    /// Extra arguments for the agent's own CLI.
    pub extra: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct KickResult {
    /// The task after the kick-off; unchanged when `print` was requested.
    pub task: Task,
    pub agent: KickAgent,
    pub handle: Option<String>,
    /// The conversation the launch actually created, once it could be
    /// resolved; `aw resume` needs it.
    pub session_id: Option<String>,
    pub log: Option<PathBuf>,
    /// The shell-quoted command, filled in only for a dry run.
    pub command: Option<String>,
    pub prompt: String,
}

impl KickResult {
    /// How to follow the conversation that was just started.
    pub fn follow(&self) -> Option<String> {
        match (self.agent, &self.handle, &self.session_id) {
            (KickAgent::Claude, Some(handle), _) => Some(format!("claude attach {handle}")),
            // A codex pid is gone once the run ends; the thread id outlives it.
            (KickAgent::Codex, _, Some(thread_id)) => Some(format!("codex resume {thread_id}")),
            _ => None,
        }
    }

    pub fn describe(&self) -> String {
        if let Some(command) = &self.command {
            return format!("{command}\n\n{}", self.prompt);
        }
        let mut line = format!("Kicked off {} with {}", self.task.id, self.agent);
        match (self.agent, &self.handle) {
            (KickAgent::Claude, Some(handle)) => {
                line.push_str(&format!(
                    " (bg {handle}) — follow with: claude attach {handle}"
                ));
            }
            (KickAgent::Codex, Some(pid)) => {
                line.push_str(&format!(" (pid {pid})"));
                match (&self.session_id, &self.log) {
                    (Some(thread_id), Some(log)) => line.push_str(&format!(
                        " — follow with: codex resume {thread_id} (log: {})",
                        log.display()
                    )),
                    (Some(thread_id), None) => {
                        line.push_str(&format!(" — follow with: codex resume {thread_id}"));
                    }
                    (None, Some(log)) => line.push_str(&format!(" — log: {}", log.display())),
                    (None, None) => {}
                }
            }
            _ => {}
        }
        if self.session_id.is_none() {
            line.push_str(
                "\nsession id not resolved yet; `aw resume` will work once the \
                 session has written the task",
            );
        }
        line
    }
}

/// Launch an agent on a task and move it to working. Shared by `aw kick` and
/// `POST /kick`; the caller decides how to render the result.
pub fn kick(store: &Store, id: &str, options: KickOptions) -> Result<KickResult> {
    kick_with_prompt(store, id, options, None)
}

pub(crate) fn kick_with_prompt(
    store: &Store,
    id: &str,
    options: KickOptions,
    extra_prompt: Option<&str>,
) -> Result<KickResult> {
    if options.worktree && options.agent == KickAgent::Codex {
        bail!("codex has no worktree flag; create the worktree first and use --dir");
    }
    let task = store.load(id)?;
    if task.state == State::Done {
        bail!(
            "task {} is done; reopen it with `aw update {} --state working` before kicking off an agent",
            task.id,
            task.id
        );
    }
    if !task.directory.is_dir() {
        bail!(
            "task {} points at {}, which does not exist; re-add it with --dir or create the directory first",
            task.id,
            task.directory.display()
        );
    }
    // A double-click on the board's kick button, or a retried request, would
    // otherwise start (and bill) a second agent on the same task. A dry run
    // launches nothing, so it is never debounced.
    if !options.print
        && let Some(kickoff) = &task.kickoff
    {
        let seconds = (Utc::now() - kickoff.at).num_seconds();
        if (0..KICK_DEBOUNCE_SECONDS).contains(&seconds) {
            bail!(
                "task {} was kicked off {seconds}s ago (handle {}); attach to it or wait a minute before kicking again",
                task.id,
                kickoff.handle.as_deref().unwrap_or("unknown")
            );
        }
    }

    let mut prompt = kickoff_prompt(&task);
    if let Some(extra) = extra_prompt {
        prompt.push_str(extra);
    }
    match options.agent {
        KickAgent::Claude => kick_claude(store, task, prompt, options),
        KickAgent::Codex => kick_codex(store, task, prompt, options),
    }
}

fn kick_claude(
    store: &Store,
    task: Task,
    prompt: String,
    options: KickOptions,
) -> Result<KickResult> {
    // `claude --bg` hands the session to a daemon, which does NOT inherit this
    // process's environment — without pinning AW_HOME the kicked agent would
    // write into the default store and clobber somebody else's task.
    let settings = serde_json::json!({
        "env": { "AW_HOME": absolute_store_root(store).display().to_string() }
    })
    .to_string();
    let mut argv = vec![
        "claude".to_owned(),
        "--bg".to_owned(),
        "--settings".to_owned(),
        settings,
    ];
    if options.worktree {
        argv.push("--worktree".to_owned());
        argv.push(format!("aw-{}", task.id.to_lowercase()));
    }
    argv.extend(options.extra.iter().cloned());
    argv.push(prompt.clone());

    if options.print {
        return Ok(KickResult {
            task,
            agent: KickAgent::Claude,
            handle: None,
            session_id: None,
            log: None,
            command: Some(shell_command(&argv)),
            prompt,
        });
    }

    let output = ProcessCommand::new(&argv[0])
        .args(&argv[1..])
        .current_dir(&task.directory)
        .env("AW_AGENT", "claude")
        .output()
        .with_context(|| format!("could not run {}; is it on PATH?", argv[0]))?;
    if !output.status.success() {
        bail!(
            "claude --bg failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let Some(handle) = claude_handle(&stdout) else {
        bail!(
            "claude --bg did not print a session id; its output was:\n{}",
            stdout.trim()
        );
    };
    // The daemon picks its own session id, so the only way to record the
    // conversation is to ask it which one the handle belongs to.
    let session_id = claude_session_id(&handle);

    let kickoff = Kickoff {
        agent: KickAgent::Claude.to_string(),
        at: Utc::now(),
        handle: Some(handle.clone()),
        log: None,
    };
    let task = start_kicked_task(
        store,
        &task.id,
        kickoff,
        AgentSession {
            agent: Some(KickAgent::Claude.to_string()),
            session_id: session_id.clone(),
        },
    )?;
    Ok(KickResult {
        task,
        agent: KickAgent::Claude,
        handle: Some(handle),
        session_id,
        log: None,
        command: None,
        prompt,
    })
}

/// The store a kicked agent must write to. It runs in another directory (and,
/// for claude, under a daemon), so a relative AW_HOME would resolve elsewhere.
fn absolute_store_root(store: &Store) -> PathBuf {
    std::path::absolute(store.root()).unwrap_or_else(|_| store.root().to_path_buf())
}

/// The short session id inside `claude --bg` output. That output is a coloured
/// multi-line hint block, so the id has to be picked out of it: after the
/// escape sequences are gone it is the first 8-hex-character word.
fn claude_handle(stdout: &str) -> Option<String> {
    strip_ansi(stdout)
        .split_whitespace()
        .find(|token| {
            token.len() == 8
                && token
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
        .map(str::to_owned)
}

/// Drop ANSI escape sequences so output meant for a terminal can be read as
/// plain text.
fn strip_ansi(value: &str) -> String {
    let mut plain = String::with_capacity(value.len());
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        if character != '\u{1b}' {
            plain.push(character);
            continue;
        }
        // A control sequence runs until its final byte; any other escape is
        // two characters and is dropped whole.
        if characters.next() == Some('[') {
            for byte in characters.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&byte) {
                    break;
                }
            }
        }
    }
    plain
}

/// Ask the claude daemon which conversation a background session belongs to.
/// It may register a moment after `--bg` returns, so give it a few tries; not
/// finding it is survivable (the agent's own `aw update` records the session).
fn claude_session_id(handle: &str) -> Option<String> {
    for attempt in 0..5 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(500));
        }
        let output = ProcessCommand::new("claude")
            .args(["agents", "--json"])
            .output()
            .ok()?;
        if !output.status.success() {
            continue;
        }
        let listing = String::from_utf8_lossy(&output.stdout);
        if let Some(session_id) = find_session_id(&listing, handle) {
            return Some(session_id);
        }
    }
    None
}

/// Wait for codex to announce its thread id in the run log. It arrives on the
/// first line of `--json` output, but only once the agent has actually started;
/// missing it is survivable, the run just cannot be resumed by ID.
fn codex_thread_id(log_path: &Path) -> Option<String> {
    for attempt in 0..10 {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(500));
        }
        if let Ok(log_text) = fs::read_to_string(log_path)
            && let Some(thread_id) = find_codex_thread_id(&log_text)
        {
            return Some(thread_id);
        }
    }
    None
}

/// The thread id in a `codex exec --json` log. Lines that are not JSON (codex
/// prints a plain "Reading additional input from stdin..." banner) are skipped.
pub fn find_codex_thread_id(log_text: &str) -> Option<String> {
    log_text.lines().find_map(|line| {
        let event: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
        if event.get("type").and_then(serde_json::Value::as_str) != Some("thread.started") {
            return None;
        }
        event
            .get("thread_id")
            .and_then(serde_json::Value::as_str)
            .filter(|thread_id| !thread_id.is_empty())
            .map(str::to_owned)
    })
}

fn find_session_id(json: &str, handle: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let sessions = value
        .as_array()
        .or_else(|| value.get("agents").and_then(serde_json::Value::as_array))?;
    sessions
        .iter()
        .find(|session| session.get("id").and_then(serde_json::Value::as_str) == Some(handle))
        .and_then(|session| session.get("sessionId").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
}

fn kick_codex(
    store: &Store,
    task: Task,
    prompt: String,
    options: KickOptions,
) -> Result<KickResult> {
    let mut argv = vec![
        "codex".to_owned(),
        "exec".to_owned(),
        "--json".to_owned(),
        "-C".to_owned(),
        task.directory.display().to_string(),
        "-s".to_owned(),
        "workspace-write".to_owned(),
        "--skip-git-repo-check".to_owned(),
        // `workspace-write` only permits writes under `-C`, and the store is
        // somewhere else entirely — without this the kicked agent cannot even
        // take the store lock, so its `aw update`/`aw done` all fail.
        "--add-dir".to_owned(),
        absolute_store_root(store).display().to_string(),
    ];
    argv.extend(options.extra.iter().cloned());
    argv.push(prompt.clone());

    if options.print {
        return Ok(KickResult {
            task,
            agent: KickAgent::Codex,
            handle: None,
            session_id: None,
            log: None,
            command: Some(shell_command(&argv)),
            prompt,
        });
    }

    // Codex has no background mode of its own, so it is detached into its own
    // process group with its output appended to a run log; killing the shell
    // that ran `aw kick` must not kill the agent.
    let runs_dir = store.runs_dir();
    fs::create_dir_all(&runs_dir)
        .with_context(|| format!("could not create {}", runs_dir.display()))?;
    let log_path = runs_dir.join(format!(
        "{}-{}.log",
        task.id,
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    ));
    // A run log carries whatever the agent prints, so it is created fresh and
    // readable only by its owner: create_new refuses to follow a symlink or
    // append to a file somebody else planted, and the kick debounce makes a
    // same-second, same-task name collision impossible.
    let mut log_options = OpenOptions::new();
    log_options.create_new(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        log_options.mode(0o600);
    }
    let log = log_options
        .open(&log_path)
        .with_context(|| format!("could not open {}", log_path.display()))?;
    let errors = log.try_clone().context("could not duplicate the run log")?;

    let mut command = ProcessCommand::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(&task.directory)
        .env("AW_AGENT", "codex")
        // Pin the store the same way the claude path does, so a kicked agent
        // can never write into a different one than the kick came from.
        .env("AW_HOME", absolute_store_root(store))
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(errors));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("could not run {}; is it on PATH?", argv[0]))?;
    let handle = Some(child.id().to_string());
    // `aw serve` outlives the agent it launched, so somebody has to reap the
    // child; this thread parks on wait() and ends when the agent does.
    thread::spawn(move || {
        let _ = child.wait();
    });

    let kickoff = Kickoff {
        agent: KickAgent::Codex.to_string(),
        at: Utc::now(),
        handle: handle.clone(),
        log: Some(log_path.clone()),
    };
    // The pid dies with the run; the thread id is what `codex resume` takes, and
    // codex only ever announces it on the first line of its own output.
    let session_id = codex_thread_id(&log_path);
    let task = start_kicked_task(
        store,
        &task.id,
        kickoff,
        AgentSession {
            agent: Some(KickAgent::Codex.to_string()),
            session_id: session_id.clone(),
        },
    )?;
    Ok(KickResult {
        task,
        agent: KickAgent::Codex,
        handle,
        session_id,
        log: Some(log_path),
        command: None,
        prompt,
    })
}

/// Flip a kicked task to working and remember who was launched on it.
fn start_kicked_task(
    store: &Store,
    id: &str,
    kickoff: Kickoff,
    session: AgentSession,
) -> Result<Task> {
    let task = store.edit(id, |task| {
        task.state = State::Working;
        task.updated_at = Utc::now();
        task.record_session(session);
        task.kickoff = Some(kickoff);
        Ok(())
    })?;
    let _ = store.record_ping(id, Utc::now().timestamp());
    Ok(task)
}

/// The briefing a kicked-off agent wakes up with. It has to make the task ID
/// impossible to miss: the whole point is that the new conversation writes to
/// this task instead of opening another one.
pub fn kickoff_prompt(task: &Task) -> String {
    let mut prompt = format!(
        "你正在接手 aw 待辦任務 {}（專案 {}）：{}\n",
        task.id, task.project, task.title
    );
    if !task.summary.is_empty() {
        prompt.push_str(&format!("說明：{}\n", task.summary));
    }
    if !task.next.is_empty() {
        prompt.push_str(&format!("建議的第一步：{}\n", task.next));
    }
    prompt.push_str(&format!(
        "\n規則：\n\
         1. 這個對話對應的 aw 任務就是 {id}，不要用 aw start 另開任務。開始工作前先執行\n   \
         `aw update {id} --summary \"<你打算怎麼做>\" --next \"<第一步>\"`，讓任務綁到你目前的工作目錄。\n\
         2. 每完成一段有意義的工作就 `aw update {id} --summary ... --next ...`，具體成果加 `--detail`。\n\
         3. 需要使用者決定時用 `aw update {id} --state waiting --ask \"<在等什麼決定>\"`；\n   \
         全部做完用 `aw done {id} --summary \"<結果>\"`。",
        id = task.id
    ));
    prompt
}

/// Render an argv as one line a shell would run unchanged, so `--print` output
/// can be pasted or eyeballed.
fn shell_command(argv: &[String]) -> String {
    argv.iter()
        .map(|argument| shell_quote(argument))
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_quote(value: &str) -> String {
    let safe = !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/' | b'=' | b':')
        });
    if safe {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

pub fn execute(command: Option<Command>, store: &Store, current_dir: &Path) -> Result<String> {
    match command.unwrap_or(Command::List { all: false }) {
        Command::Start {
            id,
            title,
            project,
            summary,
            next,
            ask,
            detail,
            agent,
            session_id,
        } => {
            let context = WorkContext::detect(current_dir);
            let session = AgentSession::detect(agent, session_id);
            let resolved_project =
                store.canonical_project_name(project.unwrap_or_else(|| context.project.clone()))?;
            let task = store.create(id, |id| {
                let mut task = Task {
                    id,
                    project: resolved_project,
                    title,
                    state: State::Working,
                    summary: summary.unwrap_or_default(),
                    next: next.unwrap_or_default(),
                    ask: ask.unwrap_or_default(),
                    details: detail.into_iter().map(Detail::now).collect(),
                    updated_at: Utc::now(),
                    directory: context.directory,
                    branch: context.branch,
                    dirty: context.dirty,
                    agent: None,
                    session_id: None,
                    sessions: Vec::new(),
                    kickoff: None,
                };
                task.record_session(session);
                task
            })?;
            let _ = store.record_ping(&task.id, Utc::now().timestamp());
            Ok(format!("Started {}", task.id))
        }
        Command::Add {
            id,
            title,
            project,
            dir,
            summary,
            next,
        } => {
            let task = add_backlog(
                store,
                AddRequest {
                    id,
                    title,
                    project,
                    dir,
                    summary,
                    next,
                },
                current_dir,
            )?;
            Ok(format!("Added {} to backlog", task.id))
        }
        Command::Kick {
            id,
            agent,
            worktree,
            print,
            extra,
        } => {
            let result = kick(
                store,
                &id,
                KickOptions {
                    agent,
                    worktree,
                    print,
                    extra,
                },
            )?;
            Ok(result.describe())
        }
        Command::Update {
            id,
            state,
            summary,
            next,
            ask,
            detail,
            agent,
            session_id,
        } => {
            if state.is_none()
                && summary.is_none()
                && next.is_none()
                && ask.is_none()
                && detail.is_empty()
            {
                bail!("provide at least one of --state, --summary, --next, --ask, or --detail");
            }

            store.edit(&id, |task| {
                if let Some(state) = state {
                    task.state = state;
                }
                if let Some(summary) = summary {
                    task.summary = summary;
                }
                if let Some(next) = next {
                    task.next = next;
                }
                if let Some(ask) = ask {
                    task.ask = ask;
                }
                task.details.extend(detail.into_iter().map(Detail::now));
                task.record_session(AgentSession::detect(agent, session_id));
                task.refresh_context(WorkContext::detect(current_dir));
                Ok(())
            })?;
            let _ = store.record_ping(&id, Utc::now().timestamp());
            Ok(format!("Updated {id}"))
        }
        Command::Journal { command } => match command {
            JournalCommand::Build { month, date, force } => Ok(build_journal(
                store,
                &JournalBuildOptions { month, date, force },
                &Summarizer::from_environment(),
            )?
            .message()),
        },
        Command::Backup => backup_store(store),
        Command::Ping => {
            let Some(session_id) = ping_session_id() else {
                return Ok(String::new());
            };
            let candidate = store
                .list()?
                .into_iter()
                .filter(|task| task.state.is_active())
                .filter(|task| {
                    task.sessions
                        .iter()
                        .any(|known| known.session_id == session_id)
                })
                .max_by_key(|task| {
                    task.sessions
                        .iter()
                        .filter(|known| known.session_id == session_id)
                        .map(|known| known.last_seen)
                        .max()
                });
            if let Some(task) = candidate {
                store.record_ping(&task.id, Utc::now().timestamp())?;
            }
            Ok(String::new())
        }
        Command::Time {
            id,
            month,
            project,
            gap,
        } => {
            let range = month.as_deref().map(month_range_local).transpose()?;
            let task_seconds = |task: &Task| -> Result<i64> {
                let pings = pings_in_range(store.pings(&task.id)?, range);
                Ok(active_seconds(&pings, gap))
            };
            let mut scope = month.map(|m| format!(" · {m}")).unwrap_or_default();

            if let Some(id) = id {
                let task = store.load(&id)?;
                let seconds = task_seconds(&task)?;
                return Ok(format!(
                    "ACTIVE TIME · gap {}m{scope}\n\n{:>8}  {}  [{}] {} · {}{}",
                    gap / 60,
                    human_duration(seconds),
                    task.id,
                    task.state,
                    task.project,
                    task.title,
                    render_details(&task.details)
                ));
            }

            // Group by project (case-insensitive), newest activity first
            // inside each group, with per-project subtotals.
            let mut groups: Vec<(String, i64, Vec<String>)> = Vec::new();
            let mut total = 0;
            for task in store.list()? {
                if let Some(filter) = &project
                    && !task.project.eq_ignore_ascii_case(filter)
                {
                    continue;
                }
                let seconds = task_seconds(&task)?;
                if seconds == 0 {
                    continue;
                }
                total += seconds;
                let row = format!(
                    "{:>8}  {}  [{}] {}{}",
                    human_duration(seconds),
                    task.id,
                    task.state,
                    task.title,
                    render_details(&task.details)
                );
                match groups
                    .iter_mut()
                    .find(|(name, ..)| name.eq_ignore_ascii_case(&task.project))
                {
                    Some((_, subtotal, rows)) => {
                        *subtotal += seconds;
                        rows.push(row);
                    }
                    None => groups.push((task.project.clone(), seconds, vec![row])),
                }
            }
            if let Some(filter) = project {
                scope.push_str(&format!(" · {filter}"));
            }
            if groups.is_empty() {
                return Ok(format!("ACTIVE TIME{scope}\n\nNo recorded time."));
            }
            groups.sort_by(|left, right| right.1.cmp(&left.1));
            let mut output = format!("ACTIVE TIME · gap {}m{scope}\n", gap / 60);
            for (name, subtotal, rows) in &groups {
                output.push_str(&format!("\n{name}  —  {}\n", human_duration(*subtotal)));
                output.push_str(&rows.join("\n"));
                output.push('\n');
            }
            output.push_str(&format!("\n{:>8}  total", human_duration(total)));
            Ok(output)
        }
        Command::Resume { id, exec, list } => {
            let task = match id {
                Some(id) => store.load(&id)?,
                None => {
                    let context = WorkContext::detect(current_dir);
                    let mut tasks = store.active_in_directory(&context.directory)?;
                    match tasks.len() {
                        0 => bail!(
                            "no active task in {}; pass a task ID",
                            context.directory.display()
                        ),
                        1 => tasks.remove(0),
                        _ => {
                            let ids = tasks
                                .iter()
                                .map(|task| task.id.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            bail!("multiple active tasks in this worktree: {ids}; pass a task ID")
                        }
                    }
                }
            };
            if list {
                if task.sessions.is_empty() {
                    bail!("task {} has no recorded conversations", task.id);
                }
                let mut lines = Vec::new();
                for known in task.sessions.iter().rev() {
                    let command = resume_argv(&known.agent, &known.session_id)
                        .map(|argv| argv.join(" "))
                        .unwrap_or_else(|_| {
                            format!("({} session {})", known.agent, known.session_id)
                        });
                    lines.push(format!(
                        "{}  last seen {}  {}",
                        known.agent,
                        known.last_seen.format("%Y-%m-%d %H:%M UTC"),
                        command
                    ));
                }
                return Ok(lines.join("\n"));
            }
            let agent = task.agent.as_deref().with_context(|| {
                format!("task {} has no recorded agent; nothing to resume", task.id)
            })?;
            let session_id = task.session_id.as_deref().with_context(|| {
                format!(
                    "task {} has no recorded session ID; nothing to resume",
                    task.id
                )
            })?;
            let argv = resume_argv(agent, session_id)?;

            if exec {
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    let error = ProcessCommand::new(&argv[0])
                        .args(&argv[1..])
                        .current_dir(&task.directory)
                        .exec();
                    bail!("could not launch {}: {error}", argv[0]);
                }
                #[cfg(not(unix))]
                bail!("--exec is only supported on unix");
            }
            Ok(format!(
                "cd '{}' && {}",
                task.directory.display(),
                argv.join(" ")
            ))
        }
        Command::Milestone { command } => {
            milestones::execute_milestone(command, store, current_dir)
        }
        Command::Done {
            id,
            summary,
            detail,
        } => {
            store.edit(&id, |task| {
                task.state = State::Done;
                if let Some(summary) = summary {
                    task.summary = summary;
                }
                task.details.extend(detail.into_iter().map(Detail::now));
                task.next.clear();
                task.ask.clear();
                task.refresh_context(WorkContext::detect(current_dir));
                Ok(())
            })?;
            Ok(format!("Completed {id}"))
        }
        Command::List { all } => {
            let tasks = store
                .list()?
                .into_iter()
                .filter(|task| all || task.state.is_active())
                .collect::<Vec<_>>();
            Ok(render_tasks(&tasks, all))
        }
        Command::Backlog => {
            let tasks = store
                .list()?
                .into_iter()
                .filter(|task| task.state == State::Backlog)
                .collect::<Vec<_>>();
            Ok(render_backlog(&tasks))
        }
        Command::Remove { id } => {
            store.remove_backlog(&id)?;
            Ok(format!("Removed {id}"))
        }
        Command::Current { id_only } => {
            let context = WorkContext::detect(current_dir);
            let tasks = store.active_in_directory(&context.directory)?;
            if tasks.is_empty() {
                bail!(
                    "no active task in {}; run `aw start --title ...`",
                    context.directory.display()
                );
            }
            if id_only {
                Ok(tasks
                    .iter()
                    .map(|task| task.id.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"))
            } else {
                Ok(render_tasks(&tasks, false))
            }
        }
        // Long-running commands are dispatched in main before execute is reached.
        Command::Serve { .. } => bail!("`aw serve` runs until interrupted; start it directly"),
        Command::Watch { .. } => bail!("`aw watch` runs until interrupted; start it directly"),
    }
}

pub fn render_tasks(tasks: &[Task], all: bool) -> String {
    let heading = if all { "ALL WORK" } else { "ACTIVE WORK" };
    if tasks.is_empty() {
        let empty_message = if all { "No work." } else { "No active work." };
        return format!("{heading}\n\n{empty_message}");
    }

    let mut output = format!("{heading}\n");
    for task in tasks {
        let via = task
            .agent
            .as_deref()
            .map(|agent| format!("  (via {agent})"))
            .unwrap_or_default();
        output.push_str(&format!(
            "\n{} {}  [{}] {} · {}{via}\n",
            task.state.marker(),
            task.id,
            task.state,
            task.project,
            task.title
        ));
        if !task.ask.is_empty() {
            output.push_str(&format!("  ⚑ {}\n", task.ask));
        }
        if !task.summary.is_empty() {
            output.push_str(&format!("  {}\n", task.summary));
        }
        if !task.next.is_empty() {
            output.push_str(&format!("  → {}\n", task.next));
        }
    }
    output.trim_end().to_owned()
}

/// The queue, grouped by project. Backlog items have no branch or agent yet, so
/// the useful line is where the work will happen.
/// Group tasks by project, case-insensitively, keeping the order in which
/// projects first appear (tasks arrive newest first, so the most recently
/// touched project leads) and the spelling of that first task.
pub fn group_by_project<'a>(
    tasks: impl IntoIterator<Item = &'a Task>,
) -> Vec<(&'a str, Vec<&'a Task>)> {
    let mut groups: Vec<(&str, Vec<&Task>)> = Vec::new();
    for task in tasks {
        match groups
            .iter_mut()
            .find(|(name, _)| name.eq_ignore_ascii_case(&task.project))
        {
            Some((_, list)) => list.push(task),
            None => groups.push((&task.project, vec![task])),
        }
    }
    groups
}

/// The directory each project usually lives in: the one used by the most
/// tasks among directories that still exist (ties go to the most recently
/// updated). Projects whose directories have all vanished are still listed so
/// the picker never loses a name; `aw kick` reports the missing path instead.
pub fn project_homes(tasks: &[Task]) -> Vec<ProjectHome> {
    struct Candidate<'a> {
        directory: &'a Path,
        exists: bool,
        tasks: usize,
        updated_at: DateTime<Utc>,
    }

    let mut homes = Vec::new();
    for (name, list) in group_by_project(tasks) {
        let mut candidates: Vec<Candidate> = Vec::new();
        for task in list {
            match candidates
                .iter_mut()
                .find(|candidate| candidate.directory == task.directory)
            {
                Some(candidate) => {
                    candidate.tasks += 1;
                    candidate.updated_at = candidate.updated_at.max(task.updated_at);
                }
                None => candidates.push(Candidate {
                    directory: &task.directory,
                    exists: task.directory.is_dir(),
                    tasks: 1,
                    updated_at: task.updated_at,
                }),
            }
        }
        candidates.sort_by(|left, right| {
            right
                .exists
                .cmp(&left.exists)
                .then(right.tasks.cmp(&left.tasks))
                .then(right.updated_at.cmp(&left.updated_at))
        });
        if let Some(home) = candidates.first() {
            homes.push(ProjectHome {
                name: name.to_owned(),
                directory: home.directory.to_path_buf(),
            });
        }
    }
    homes.sort_by_key(|home| home.name.to_lowercase());
    homes
}

pub fn render_backlog(tasks: &[Task]) -> String {
    if tasks.is_empty() {
        return "BACKLOG\n\nNothing queued. Add one with `aw add --title ...`.".to_owned();
    }

    let mut output = "BACKLOG\n".to_owned();
    for (project, list) in group_by_project(tasks) {
        output.push_str(&format!("\n{project} ({})\n", list.len()));
        for task in list {
            output.push_str(&format!(
                "  {} {}  {}  · {}\n",
                task.state.marker(),
                task.id,
                task.title,
                task.directory.display()
            ));
            if !task.summary.is_empty() {
                output.push_str(&format!("      {}\n", task.summary));
            }
            if !task.next.is_empty() {
                output.push_str(&format!("      → {}\n", task.next));
            }
        }
    }
    output.trim_end().to_owned()
}

/// A summary's filename is its date, so it may only ever look like one: no
/// separators, no dots, nothing that could climb out of the journal directory.
fn validate_day(date: &str) -> Result<()> {
    let shaped = date.len() == 10
        && date.bytes().enumerate().all(|(index, byte)| match index {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    if !shaped {
        bail!("invalid journal date {date:?}; use YYYY-MM-DD");
    }
    Ok(())
}

pub(crate) fn validate_task_id(id: &str) -> Result<()> {
    let valid = !id.is_empty()
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if !valid {
        bail!("invalid task ID {id:?}; use letters, numbers, '-', '_', or '.'");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn store_round_trips_a_task() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let task = Task {
            id: "CB-142".to_owned(),
            project: "ClinicBase".to_owned(),
            title: "Fix invoice rounding".to_owned(),
            state: State::Working,
            summary: "Found the rounding point".to_owned(),
            next: "Run invoice specs".to_owned(),
            ask: String::new(),
            details: Vec::new(),
            updated_at: Utc::now(),
            directory: PathBuf::from("/tmp/clinicbase"),
            branch: Some("cb-142".to_owned()),
            dirty: Some(true),
            agent: Some("claude".to_owned()),
            session_id: Some("abc-123".to_owned()),
            sessions: vec![TaskSession {
                agent: "claude".to_owned(),
                session_id: "abc-123".to_owned(),
                last_seen: Utc::now(),
            }],
            kickoff: None,
        };

        store.save(&task).unwrap();

        assert_eq!(store.load("CB-142").unwrap(), task);
    }

    #[test]
    fn loads_tasks_written_before_agent_fields_existed() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let tasks_dir = directory.path().join("tasks");
        fs::create_dir_all(&tasks_dir).unwrap();
        fs::write(
            tasks_dir.join("AW-0001.json"),
            r#"{"id":"AW-0001","project":"demo","title":"Old task","state":"working",
                "summary":"","next":"","updated_at":"2026-01-01T00:00:00Z",
                "directory":"/tmp/demo","details":["寫了 parser","跑過測試"]}"#,
        )
        .unwrap();

        let task = store.load("AW-0001").unwrap();

        assert_eq!(task.agent, None);
        assert_eq!(task.session_id, None);
        assert!(task.sessions.is_empty());
        assert!(task.ask.is_empty());
        assert_eq!(task.kickoff, None);
        // Bullets written before timestamps existed still load, untimed.
        assert_eq!(
            task.details,
            vec![
                Detail::Plain("寫了 parser".to_owned()),
                Detail::Plain("跑過測試".to_owned()),
            ]
        );
        assert_eq!(task.details[0].at(), None);
        assert_eq!(task.details[0].text(), "寫了 parser");
    }

    #[test]
    fn details_keep_both_shapes_and_survive_a_save_byte_for_byte() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let mut task = queued("AW-0001", "ClinicBase", Path::new("/tmp/clinicbase"));
        task.details = vec![
            Detail::Plain("舊的紀錄，沒有時間".to_owned()),
            Detail::Timed {
                at: "2026-09-08T02:30:00Z".parse().unwrap(),
                text: "把四捨五入移到總計之後".to_owned(),
            },
        ];
        store.save(&task).unwrap();
        let path = directory.path().join("tasks").join("AW-0001.json");
        let written = fs::read_to_string(&path).unwrap();

        // Untagged serde writes each variant back the way it arrived: an old
        // bullet stays a bare string instead of being silently given a
        // timestamp it never had.
        assert!(written.contains(r#""舊的紀錄，沒有時間","#), "{written}");
        assert!(
            written.contains(r#""at": "2026-09-08T02:30:00Z""#),
            "{written}"
        );

        let loaded = store.load("AW-0001").unwrap();
        assert_eq!(loaded, task);
        assert_eq!(loaded.details[0].at(), None);
        assert_eq!(
            loaded.details[1].at(),
            Some("2026-09-08T02:30:00Z".parse().unwrap())
        );

        // Saving what was just loaded must not move a byte: a mixed file that
        // any `aw update` rewrites has to come back out identical.
        store.save(&loaded).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), written);
    }

    #[test]
    fn project_names_reuse_existing_spelling_case_insensitively() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let task = Task {
            id: "AW-0001".to_owned(),
            project: "YourClinic".to_owned(),
            title: "A task".to_owned(),
            state: State::Working,
            summary: String::new(),
            next: String::new(),
            ask: String::new(),
            details: Vec::new(),
            updated_at: Utc::now(),
            directory: PathBuf::from("/tmp/demo"),
            branch: None,
            dirty: None,
            agent: None,
            session_id: None,
            sessions: Vec::new(),
            kickoff: None,
        };
        store.save(&task).unwrap();

        let canonical = store
            .canonical_project_name("yourclinic".to_owned())
            .unwrap();
        let fresh = store.canonical_project_name("Landtop".to_owned()).unwrap();

        assert_eq!(canonical, "YourClinic");
        assert_eq!(fresh, "Landtop");
    }

    #[test]
    fn active_seconds_merges_close_pings_and_drops_idle_gaps() {
        // 0-60-120 is continuous work; 1000 starts a new burst ending 1030.
        let pings = [0, 60, 120, 1000, 1030];
        assert_eq!(active_seconds(&pings, 300), 150);
        // an isolated ping contributes nothing
        assert_eq!(active_seconds(&[42], 300), 0);
        assert_eq!(active_seconds(&[], 300), 0);
    }

    #[test]
    fn glued_heartbeat_lines_are_split_back_into_timestamps() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        fs::create_dir_all(directory.path().join("heartbeats")).unwrap();
        fs::write(
            directory.path().join("heartbeats/AW-0001.log"),
            "1700000000\n17000000301700000060\n\njunk\n1700000090\n170000009\n",
        )
        .unwrap();

        // Two timestamps on one line are two pings; a line that is neither a
        // number nor a whole number of 10-digit stamps is still ignored.
        assert_eq!(
            store.pings("AW-0001").unwrap(),
            vec![1700000000, 1700000030, 1700000060, 1700000090, 170000009]
        );
        assert_eq!(parse_ping_line("170000000017000000301700000060").len(), 3);
        // 11 digits is not a multiple of 10: one ordinary (large) number.
        assert_eq!(parse_ping_line("17000000001"), vec![17_000_000_001]);
        assert!(parse_ping_line("17000000x0").is_empty());
    }

    #[test]
    fn record_ping_appends_one_full_line_per_ping() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        store.record_ping("AW-0001", 1_700_000_000).unwrap();
        store.record_ping("AW-0001", 1_700_000_100).unwrap();
        let raw = fs::read_to_string(directory.path().join("heartbeats/AW-0001.log")).unwrap();
        assert_eq!(raw, "1700000000\n1700000100\n");
    }

    #[test]
    fn backup_adds_the_billable_line_to_an_older_gitignore_once() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let stubs = tempdir().unwrap();
        let summarizer = answering_summarizer(
            stubs.path(),
            r#"{"headline":"做了一些事","mark":"做了","projects":[{"project":"demo","bullets":["做了一些事"]}]}"#,
        );
        store.record_ping("AW-0001", 1000).unwrap();
        backup_store_with(&store, &summarizer).unwrap();
        // The store as an older `aw` left it: no billable line, no final newline.
        let ignore = directory.path().join(".gitignore");
        fs::write(&ignore, ".lock\nbackup.log\n!tasks/*.json").unwrap();

        backup_store_with(&store, &summarizer).unwrap();
        backup_store_with(&store, &summarizer).unwrap();

        assert_eq!(
            fs::read_to_string(&ignore).unwrap(),
            ".lock\nbackup.log\n!tasks/*.json\n!billable.json\n!milestones/*.json\n"
        );
    }

    #[test]
    fn billable_names_match_ignoring_case_dashes_and_underscores() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        assert_eq!(store.set_billable("Order_Hub", true).unwrap(), vec!["order-hub"]);
        assert_eq!(store.set_billable("order-hub", true).unwrap(), vec!["order-hub"]);
        assert_eq!(billable_key("order_hub"), billable_key("ORDER-HUB"));
        assert!(store.set_billable("ORDER_HUB", false).unwrap().is_empty());
    }

    #[test]
    fn record_ping_dedupes_within_the_window() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());

        assert!(store.record_ping("AW-0001", 1000).unwrap());
        assert!(
            !store
                .record_ping("AW-0001", 1000 + PING_DEDUPE_SECONDS - 1)
                .unwrap()
        );
        assert!(
            store
                .record_ping("AW-0001", 1000 + PING_DEDUPE_SECONDS)
                .unwrap()
        );

        assert_eq!(store.pings("AW-0001").unwrap(), vec![1000, 1030]);
    }

    #[test]
    fn human_duration_reads_naturally() {
        assert_eq!(human_duration(30), "<1m");
        assert_eq!(human_duration(45 * 60), "45m");
        assert_eq!(human_duration(3 * 3600 + 12 * 60), "3h 12m");
    }

    #[test]
    fn backup_initialises_a_repo_and_commits_only_when_something_changed() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let stubs = tempdir().unwrap();
        let summarizer = answering_summarizer(
            stubs.path(),
            r#"{"headline":"做了一些事","mark":"做了","projects":[{"project":"demo","bullets":["做了一些事"]}]}"#,
        );
        store.record_ping("AW-0001", 1000).unwrap();

        let first = backup_store_with(&store, &summarizer).unwrap();
        assert!(first.starts_with("Backup: committed"), "{first}");
        assert!(directory.path().join(".git").exists());
        assert!(directory.path().join(".gitignore").exists());

        let second = backup_store_with(&store, &summarizer).unwrap();
        assert_eq!(second, "Backup: nothing changed.");

        store.record_ping("AW-0001", 2000).unwrap();
        let third = backup_store_with(&store, &summarizer).unwrap();
        assert!(third.starts_with("Backup: committed"), "{third}");
        let log = run_git(directory.path(), &["log", "--oneline"]).unwrap();
        assert_eq!(log.lines().count(), 2);
    }

    /// A summarizer backed by a shell script instead of a model. Tests must
    /// never reach the real one: it costs money, needs a network, and would
    /// make every assertion depend on what a model felt like saying.
    fn scripted_summarizer(directory: &Path, body: &str) -> Summarizer {
        let script = directory.join("summarizer.sh");
        fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Summarizer::from_command_line(&format!("'{}'", script.display()))
    }

    /// A stub that answers with `answer` and keeps the prompt it was handed, so
    /// a test can prove the day's material actually reached the model.
    fn answering_summarizer(directory: &Path, answer: &str) -> Summarizer {
        scripted_summarizer(
            directory,
            &format!("printf '%s' \"$1\" > \"$0.prompt\"\ncat <<'ANSWER'\n{answer}\nANSWER"),
        )
    }

    /// A task as it would look after sitting untouched for `age_days`.
    fn aged_task(id: &str, state: State, age_days: i64) -> Task {
        Task {
            id: id.to_owned(),
            project: "demo".to_owned(),
            title: format!("{id} title"),
            state,
            summary: "Half done".to_owned(),
            next: "Ask the client".to_owned(),
            ask: "Ship it or not?".to_owned(),
            details: vec![Detail::Plain("Wrote the parser".to_owned())],
            updated_at: Utc::now() - TimeDelta::days(age_days),
            directory: PathBuf::from("/tmp/demo"),
            branch: None,
            dirty: None,
            agent: None,
            session_id: None,
            sessions: Vec::new(),
            kickoff: None,
        }
    }

    #[test]
    fn backup_completes_active_tasks_left_untouched_for_too_long() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let untouched = [
            aged_task("AW-0002", State::Backlog, STALE_TASK_DAYS + 1),
            aged_task("AW-0003", State::Done, STALE_TASK_DAYS + 1),
            aged_task("AW-0004", State::Working, 0),
        ];
        store
            .save(&aged_task("AW-0001", State::Working, STALE_TASK_DAYS + 1))
            .unwrap();
        for task in &untouched {
            store.save(task).unwrap();
        }

        let stubs = tempdir().unwrap();
        let report = backup_store_with(
            &store,
            &answering_summarizer(stubs.path(), r#"{"headline":"做了一些事","mark":"做了","projects":[{"project":"demo","bullets":["做了一些事"]}]}"#),
        )
        .unwrap();

        let swept = store.load("AW-0001").unwrap();
        assert_eq!(swept.state, State::Done);
        assert_eq!(swept.next, "");
        assert_eq!(swept.ask, "");
        assert_eq!(
            swept
                .details
                .iter()
                .map(Detail::text)
                .collect::<Vec<&str>>(),
            vec!["Wrote the parser", "超過 5 天沒有更新，備份時自動結案"]
        );
        // The bullet the sweep wrote carries the sweep's own time, so the diary
        // files it under the day the backup ran; the old one stays untimed.
        assert_eq!(swept.details[0].at(), None);
        assert_eq!(swept.details[1].at(), Some(swept.updated_at));
        assert!(swept.updated_at > Utc::now() - TimeDelta::minutes(1));
        // Queued work is meant to sit still, history is already closed, and a
        // task touched today is simply in flight — none of them is abandoned.
        for task in &untouched {
            assert_eq!(&store.load(&task.id).unwrap(), task);
        }
        assert!(
            report.contains("Auto-completed 1 stale task: AW-0001"),
            "{report}"
        );
    }

    #[test]
    fn backup_says_nothing_about_stale_tasks_when_every_task_is_fresh() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        store
            .save(&aged_task("AW-0001", State::Working, STALE_TASK_DAYS - 1))
            .unwrap();

        let stubs = tempdir().unwrap();
        let report = backup_store_with(
            &store,
            &answering_summarizer(stubs.path(), r#"{"headline":"做了一些事","mark":"做了","projects":[{"project":"demo","bullets":["做了一些事"]}]}"#),
        )
        .unwrap();

        assert_eq!(store.load("AW-0001").unwrap().state, State::Working);
        assert!(!report.contains("Auto-completed"), "{report}");
    }

    #[test]
    fn backup_reports_a_broken_summarizer_without_failing() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let stubs = tempdir().unwrap();
        let mut task = queued("AW-0001", "ClinicBase", Path::new("/tmp/clinicbase"));
        task.state = State::Working;
        task.details = vec![Detail::now("把四捨五入移到總計之後".to_owned())];
        store.save(&task).unwrap();

        // The only thing that runs unattended must survive a model outage: the
        // snapshot is still committed and the trouble is reported as a warning.
        let report = backup_store_with(
            &store,
            &scripted_summarizer(stubs.path(), "echo 'model is down' >&2\nexit 1"),
        )
        .unwrap();

        assert!(report.starts_with("Backup: committed"), "{report}");
        assert!(report.contains("skipped"), "{report}");
        assert!(report.contains("model is down"), "{report}");
        assert!(!directory.path().join("journal").exists());
    }

    #[test]
    fn record_session_keeps_every_conversation_without_duplicates() {
        let mut task = Task {
            id: "AW-0001".to_owned(),
            project: "demo".to_owned(),
            title: "A task".to_owned(),
            state: State::Working,
            summary: String::new(),
            next: String::new(),
            ask: String::new(),
            details: Vec::new(),
            updated_at: Utc::now(),
            directory: PathBuf::from("/tmp/demo"),
            branch: None,
            dirty: None,
            agent: None,
            session_id: None,
            sessions: Vec::new(),
            kickoff: None,
        };

        task.record_session(AgentSession {
            agent: Some("claude".to_owned()),
            session_id: Some("s-1".to_owned()),
        });
        task.record_session(AgentSession {
            agent: Some("codex".to_owned()),
            session_id: Some("s-2".to_owned()),
        });
        task.record_session(AgentSession {
            agent: Some("claude".to_owned()),
            session_id: Some("s-1".to_owned()),
        });

        assert_eq!(task.sessions.len(), 2);
        assert_eq!(task.agent.as_deref(), Some("claude"));
        assert_eq!(task.session_id.as_deref(), Some("s-1"));
    }

    #[test]
    fn resume_argv_knows_claude_and_codex() {
        assert_eq!(
            resume_argv("claude", "abc").unwrap(),
            vec!["claude", "--resume", "abc"]
        );
        assert_eq!(
            resume_argv("codex", "abc").unwrap(),
            vec!["codex", "resume", "abc"]
        );

        let error = resume_argv("agy", "abc").unwrap_err().to_string();
        assert!(error.contains("no resume recipe"));
        assert!(error.contains("abc"));
    }

    #[test]
    fn rejects_task_ids_that_can_escape_the_store() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());

        let error = store.load("../outside").unwrap_err().to_string();

        assert!(error.contains("invalid task ID"));
    }

    #[test]
    fn render_uses_summary_and_next_as_the_primary_cues() {
        let task = Task {
            id: "CB-142".to_owned(),
            project: "ClinicBase".to_owned(),
            title: "Fix invoice rounding".to_owned(),
            state: State::Working,
            summary: "Found the rounding point".to_owned(),
            next: "Run invoice specs".to_owned(),
            ask: "Decide: A or B?".to_owned(),
            details: Vec::new(),
            updated_at: Utc::now(),
            directory: PathBuf::from("/tmp/clinicbase"),
            branch: None,
            dirty: None,
            agent: Some("claude".to_owned()),
            session_id: None,
            sessions: Vec::new(),
            kickoff: None,
        };

        let output = render_tasks(&[task], false);

        assert!(output.contains("Found the rounding point"));
        assert!(output.contains("→ Run invoice specs"));
        assert!(output.contains("(via claude)"));
        assert!(output.contains("⚑ Decide: A or B?"));
    }

    fn queued(id: &str, project: &str, directory: &Path) -> Task {
        Task {
            id: id.to_owned(),
            project: project.to_owned(),
            title: "試試看".to_owned(),
            state: State::Backlog,
            summary: String::new(),
            next: String::new(),
            ask: String::new(),
            details: Vec::new(),
            updated_at: Utc::now(),
            directory: directory.to_path_buf(),
            branch: None,
            dirty: None,
            agent: None,
            session_id: None,
            sessions: Vec::new(),
            kickoff: None,
        }
    }

    #[test]
    fn only_working_waiting_and_review_count_as_active() {
        assert!(State::Working.is_active());
        assert!(State::Waiting.is_active());
        assert!(State::Review.is_active());
        assert!(!State::Backlog.is_active());
        assert!(!State::Done.is_active());
    }

    #[test]
    fn claude_handle_is_picked_out_of_the_coloured_hint_block() {
        // Captured from claude 2.1.251: the short id is buried in a coloured
        // block, and the last line is a hint, not the id.
        let output = "\u{1b}[2m  Session started in the background\u{1b}[22m\n\n\
             \u{1b}[2m  claude attach 97405bf3      follow this session\u{1b}[22m\n\
             \u{1b}[2m  claude stop 97405bf3      stop this session\u{1b}[22m\n";

        assert_eq!(claude_handle(output).unwrap(), "97405bf3");
        assert_eq!(claude_handle("97405bf3\n").unwrap(), "97405bf3");
        assert_eq!(claude_handle("no session here\n"), None);
        assert_eq!(strip_ansi("\u{1b}[2mplain\u{1b}[22m"), "plain");
    }

    #[test]
    fn find_session_id_matches_the_short_handle() {
        let listing = r#"[
            {"id":"11111111","state":"done","cwd":"/tmp/other",
             "sessionId":"11111111-0000-0000-0000-000000000000","name":"other"},
            {"id":"97405bf3","state":"done","cwd":"/tmp/demo",
             "sessionId":"97405bf3-c460-4d4c-8d69-e985795c73ba","name":"試試看"}
        ]"#;

        assert_eq!(
            find_session_id(listing, "97405bf3").unwrap(),
            "97405bf3-c460-4d4c-8d69-e985795c73ba"
        );
        assert_eq!(find_session_id(listing, "deadbeef"), None);
        assert_eq!(find_session_id("not json", "97405bf3"), None);
    }

    #[test]
    fn kickoff_prompt_names_the_task_and_skips_empty_cues() {
        let mut task = queued("AW-0031", "ClinicBase", Path::new("/tmp/clinicbase"));
        let bare = kickoff_prompt(&task);

        assert!(bare.contains("AW-0031"), "{bare}");
        assert!(bare.contains("ClinicBase"), "{bare}");
        assert!(bare.contains("試試看"), "{bare}");
        assert!(!bare.contains("說明："), "{bare}");
        assert!(!bare.contains("建議的第一步："), "{bare}");
        assert!(bare.contains("aw update AW-0031"), "{bare}");
        assert!(bare.contains("不要用 aw start 另開任務"), "{bare}");

        task.summary = "發票會少一元".to_owned();
        task.next = "先跑 invoice specs".to_owned();
        let full = kickoff_prompt(&task);

        assert!(full.contains("說明：發票會少一元"), "{full}");
        assert!(full.contains("建議的第一步：先跑 invoice specs"), "{full}");
    }

    #[test]
    fn project_homes_pick_the_most_used_directory_that_still_exists() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let workspaces = tempdir().unwrap();
        let live = workspaces.path().join("live");
        let gone = workspaces.path().join("gone");
        fs::create_dir_all(&live).unwrap();

        // The vanished directory holds more tasks, but a home that is not on
        // disk is useless to `aw kick`.
        store.save(&queued("AW-0001", "Alpha", &gone)).unwrap();
        store.save(&queued("AW-0002", "alpha", &gone)).unwrap();
        store.save(&queued("AW-0003", "Alpha", &live)).unwrap();
        store
            .save(&queued("AW-0004", "Beta", workspaces.path()))
            .unwrap();

        let homes = store.project_homes().unwrap();

        assert_eq!(homes.len(), 2);
        assert_eq!(homes[0].name, "Alpha");
        assert_eq!(homes[0].directory, live);
        assert_eq!(homes[1].name, "Beta");
    }

    #[test]
    fn add_backlog_binds_a_new_item_to_the_project_home() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let workspaces = tempdir().unwrap();
        let alpha = workspaces.path().join("alpha");
        fs::create_dir_all(&alpha).unwrap();
        store.save(&queued("AW-0001", "Alpha", &alpha)).unwrap();

        let task = add_backlog(
            &store,
            AddRequest {
                title: "  發票四捨五入  ".to_owned(),
                project: Some("alpha".to_owned()),
                ..AddRequest::default()
            },
            workspaces.path(),
        )
        .unwrap();

        assert_eq!(task.state, State::Backlog);
        assert_eq!(task.project, "Alpha");
        assert_eq!(task.directory, alpha);
        assert_eq!(task.title, "發票四捨五入");

        let missing_title = add_backlog(
            &store,
            AddRequest {
                title: "   ".to_owned(),
                ..AddRequest::default()
            },
            workspaces.path(),
        )
        .unwrap_err()
        .to_string();
        assert!(missing_title.contains("needs a title"), "{missing_title}");
    }

    #[test]
    fn kick_prints_the_launch_command_without_touching_the_task() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let workspace = tempdir().unwrap();
        store
            .save(&queued("AW-0031", "ClinicBase", workspace.path()))
            .unwrap();

        let result = kick(
            &store,
            "AW-0031",
            KickOptions {
                worktree: true,
                print: true,
                extra: vec!["--model".to_owned(), "opus".to_owned()],
                ..KickOptions::default()
            },
        )
        .unwrap();

        let command = result.command.clone().unwrap();
        assert!(command.starts_with("claude --bg --settings"), "{command}");
        // `claude --bg` ignores --session-id, so asking for one only produced a
        // session id that pointed at no conversation.
        assert!(!command.contains("--session-id"), "{command}");
        // The daemon does not inherit our environment: the store has to travel
        // with the launch or the agent writes into the wrong one.
        assert!(command.contains("AW_HOME"), "{command}");
        assert!(
            command.contains(&directory.path().display().to_string()),
            "{command}"
        );
        assert!(command.contains("--worktree aw-aw-0031"), "{command}");
        assert!(command.contains("--model opus"), "{command}");
        assert!(result.prompt.contains("AW-0031"));
        assert_eq!(store.load("AW-0031").unwrap().state, State::Backlog);

        let codex = kick(
            &store,
            "AW-0031",
            KickOptions {
                agent: KickAgent::Codex,
                print: true,
                ..KickOptions::default()
            },
        )
        .unwrap();
        let command = codex.command.unwrap();
        assert!(command.contains("codex exec --json -C"), "{command}");
        assert!(command.contains("-s workspace-write"), "{command}");
        // workspace-write sandboxes writes to -C, so the store has to be opened
        // explicitly or the agent cannot run `aw update` at all.
        assert!(
            command.contains(&format!("--add-dir {}", directory.path().display())),
            "{command}"
        );
    }

    #[test]
    fn codex_thread_id_is_read_from_the_run_log() {
        // Captured from a real `codex exec --json` run, banner line included.
        let log = "Reading additional input from stdin...\n\
             {\"type\":\"thread.started\",\"thread_id\":\"01a04b4c-2cf1-75f1-82cd-8081c2ee3615\"}\n\
             {\"type\":\"turn.started\"}\n\
             {\"type\":\"turn.completed\"}\n";

        assert_eq!(
            find_codex_thread_id(log).unwrap(),
            "01a04b4c-2cf1-75f1-82cd-8081c2ee3615"
        );
        assert_eq!(find_codex_thread_id("{\"type\":\"turn.started\"}\n"), None);
        assert_eq!(find_codex_thread_id("not json at all\n"), None);
        assert_eq!(find_codex_thread_id(""), None);
    }

    #[test]
    fn a_codex_kick_is_followed_by_its_thread_id() {
        let mut result = KickResult {
            task: queued("AW-0031", "ClinicBase", Path::new("/tmp/clinicbase")),
            agent: KickAgent::Codex,
            handle: Some("12345".to_owned()),
            session_id: Some("01a04b4c-2cf1-75f1-82cd-8081c2ee3615".to_owned()),
            log: Some(PathBuf::from("/tmp/aw/runs/AW-0031.log")),
            command: None,
            prompt: String::new(),
        };

        assert_eq!(
            result.follow().unwrap(),
            "codex resume 01a04b4c-2cf1-75f1-82cd-8081c2ee3615"
        );
        let described = result.describe();
        assert!(described.contains("with codex (pid 12345)"), "{described}");
        assert!(
            described.contains(
                "follow with: codex resume 01a04b4c-2cf1-75f1-82cd-8081c2ee3615 \
                 (log: /tmp/aw/runs/AW-0031.log)"
            ),
            "{described}"
        );
        assert!(!described.contains("not resolved yet"), "{described}");

        // Without the id the run is still usable, just not resumable by ID.
        result.session_id = None;
        assert_eq!(result.follow(), None);
        let described = result.describe();
        assert!(described.contains("— log: /tmp/aw/runs/"), "{described}");
        assert!(
            described.contains("session id not resolved yet"),
            "{described}"
        );
    }

    #[test]
    fn kick_refuses_impossible_launches() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let workspace = tempdir().unwrap();

        let worktree = kick(
            &store,
            "AW-0031",
            KickOptions {
                agent: KickAgent::Codex,
                worktree: true,
                print: true,
                ..KickOptions::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            worktree.contains("codex has no worktree flag"),
            "{worktree}"
        );

        let mut task = queued("AW-0031", "ClinicBase", workspace.path());
        task.state = State::Done;
        store.save(&task).unwrap();
        let done = kick(&store, "AW-0031", KickOptions::default())
            .unwrap_err()
            .to_string();
        assert!(done.contains("is done"), "{done}");

        let mut task = queued("AW-0032", "ClinicBase", &workspace.path().join("gone"));
        task.state = State::Backlog;
        store.save(&task).unwrap();
        let missing = kick(&store, "AW-0032", KickOptions::default())
            .unwrap_err()
            .to_string();
        assert!(missing.contains("does not exist"), "{missing}");
    }

    #[test]
    fn kick_refuses_a_second_launch_while_the_first_is_fresh() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let workspace = tempdir().unwrap();
        let mut task = queued("AW-0031", "ClinicBase", workspace.path());
        task.state = State::Working;
        task.kickoff = Some(Kickoff {
            agent: "claude".to_owned(),
            at: Utc::now(),
            handle: Some("97405bf3".to_owned()),
            log: None,
        });
        store.save(&task).unwrap();

        // A real launch is refused: a double-clicked board button must not bill
        // a second agent.
        let error = kick(&store, "AW-0031", KickOptions::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("was kicked off"), "{error}");
        assert!(error.contains("97405bf3"), "{error}");

        // A dry run starts nothing, so it stays available.
        assert!(
            kick(
                &store,
                "AW-0031",
                KickOptions {
                    print: true,
                    ..KickOptions::default()
                },
            )
            .is_ok()
        );

        // Once the debounce window has passed, kicking again is allowed.
        task.kickoff = Some(Kickoff {
            agent: "claude".to_owned(),
            at: Utc::now() - chrono::TimeDelta::seconds(KICK_DEBOUNCE_SECONDS + 1),
            handle: Some("97405bf3".to_owned()),
            log: None,
        });
        store.save(&task).unwrap();
        let stale = kick(
            &store,
            "AW-0031",
            KickOptions {
                agent: KickAgent::Codex,
                print: true,
                ..KickOptions::default()
            },
        );
        assert!(stale.is_ok());
    }

    #[test]
    fn remove_backlog_deletes_a_queued_task_and_spares_the_rest() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        store
            .save(&queued(
                "AW-0031",
                "ClinicBase",
                Path::new("/tmp/clinicbase"),
            ))
            .unwrap();
        store.record_ping("AW-0031", 1000).unwrap();

        store.remove_backlog("AW-0031").unwrap();

        assert!(!store.contains("AW-0031").unwrap());
        assert!(store.pings("AW-0031").unwrap().is_empty());

        let mut working = queued("AW-0032", "ClinicBase", Path::new("/tmp/clinicbase"));
        working.state = State::Working;
        store.save(&working).unwrap();

        // Shelving a task back to backlog must not make it deletable: a kicked
        // item and one with work-log bullets both keep history.
        let mut kicked = queued("AW-0033", "ClinicBase", Path::new("/tmp/clinicbase"));
        kicked.kickoff = Some(Kickoff {
            agent: "claude".to_owned(),
            at: Utc::now(),
            handle: Some("97405bf3".to_owned()),
            log: None,
        });
        store.save(&kicked).unwrap();
        let mut worked = queued("AW-0034", "ClinicBase", Path::new("/tmp/clinicbase"));
        worked.details = vec![Detail::now("把四捨五入移到總計之後".to_owned())];
        store.save(&worked).unwrap();

        for id in ["AW-0033", "AW-0034"] {
            let path = directory.path().join("tasks").join(format!("{id}.json"));
            let before = fs::read(&path).unwrap();
            let error = store.remove_backlog(id).unwrap_err().to_string();
            assert!(
                error.contains("only untouched backlog items can be removed"),
                "{error}"
            );
            assert!(error.contains("has work history"), "{error}");
            assert_eq!(fs::read(&path).unwrap(), before);
        }

        let error = store.remove_backlog("AW-0032").unwrap_err().to_string();

        assert!(
            error.contains("only backlog items can be removed"),
            "{error}"
        );
        assert_eq!(store.load("AW-0032").unwrap(), working);
    }

    /// A day of the diary as `day_headline` sees it: one task, its bullets in
    /// the order they were logged.
    fn journal_task(id: &str, seconds: i64, texts: &[&str]) -> JournalTask {
        JournalTask {
            id: id.to_owned(),
            title: "任務".to_owned(),
            project: "demo".to_owned(),
            state: State::Working,
            agent: None,
            done_today: false,
            seconds,
            items: texts
                .iter()
                .map(|text| JournalItem {
                    at: None,
                    text: (*text).to_owned(),
                })
                .collect(),
        }
    }

    #[test]
    fn a_headline_joins_at_most_three_first_outcomes_into_one_sentence() {
        let day = [
            journal_task("A", 300, &["修好發票四捨五入。", "順手補了註解"]),
            // Pinged that day but logged nothing: nothing to say about it.
            journal_task("B", 200, &[]),
            journal_task("C", 100, &["  補上迴歸測試  "]),
            journal_task("D", 50, &["把設定搬到 config。"]),
            journal_task("E", 10, &["第四件事，headline 放不下"]),
        ];

        // Only each task's FIRST bullet, at most three of them, each stripped of
        // its own 。 before the single closing one.
        assert_eq!(
            day_headline(&day),
            "修好發票四捨五入；補上迴歸測試；把設定搬到 config。"
        );

        // Nothing logged all day: the client shows the day quietly.
        assert_eq!(day_headline(&[]), "");
        assert_eq!(day_headline(&[journal_task("A", 300, &[])]), "");
        assert_eq!(day_headline(&[journal_task("A", 300, &["。"])]), "");
        assert_eq!(day_headline(&[journal_task("A", 300, &["   "])]), "");
    }

    #[test]
    fn journal_month_files_pings_and_bullets_under_their_local_day() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let first = chrono::NaiveDate::from_ymd_opt(2026, 9, 7).unwrap();
        let second = chrono::NaiveDate::from_ymd_opt(2026, 9, 8).unwrap();
        let (first_midnight, second_midnight) = (
            local_midnight(first).unwrap(),
            local_midnight(second).unwrap(),
        );
        let moment = |epoch: i64| DateTime::from_timestamp(epoch, 0).unwrap();

        // One task worked on both days, logging an outcome on each.
        let mut worked = queued("AW-0001", "ClinicBase", Path::new("/tmp/clinicbase"));
        worked.state = State::Working;
        worked.agent = Some("claude".to_owned());
        worked.updated_at = moment(second_midnight + 20 * 3600);
        worked.details = vec![
            Detail::Timed {
                at: moment(first_midnight + 10 * 3600),
                text: "修好發票四捨五入。".to_owned(),
            },
            Detail::Timed {
                at: moment(second_midnight + 11 * 3600),
                text: "補上迴歸測試".to_owned(),
            },
        ];
        store.save(&worked).unwrap();
        for offset in [0, 60, 120] {
            store
                .record_ping("AW-0001", first_midnight + 10 * 3600 + offset)
                .unwrap();
        }
        for offset in [0, 60] {
            store
                .record_ping("AW-0001", second_midnight + 11 * 3600 + offset)
                .unwrap();
        }

        // A task closed on the second day whose only bullet is an untimed one
        // from before timestamps existed. A single heartbeat is what puts it on
        // that day — an isolated ping is worth no time, but it is proof the
        // task was touched, which the untimed bullet alone would not be.
        let mut finished = queued("AW-0002", "ClinicBase", Path::new("/tmp/clinicbase"));
        finished.state = State::Done;
        finished.updated_at = moment(second_midnight + 15 * 3600);
        finished.details = vec![Detail::Plain("把設定搬到 config。".to_owned())];
        store.save(&finished).unwrap();
        store
            .record_ping("AW-0002", second_midnight + 15 * 3600)
            .unwrap();

        let days = journal_month(&store, "2026-09").unwrap();

        // September has 30 days; only the two with something recorded show up.
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].date, "2026-09-07");
        assert_eq!(days[0].seconds, 120);
        assert_eq!(days[0].headline, "修好發票四捨五入。");
        assert_eq!(days[0].tasks.len(), 1);
        assert_eq!(days[0].tasks[0].id, "AW-0001");
        assert_eq!(days[0].tasks[0].agent.as_deref(), Some("claude"));
        assert!(!days[0].tasks[0].done_today);
        // Only that day's bullet belongs to that day.
        assert_eq!(days[0].tasks[0].items.len(), 1);
        assert_eq!(days[0].tasks[0].items[0].text, "修好發票四捨五入。");

        assert_eq!(days[1].date, "2026-09-08");
        assert_eq!(days[1].seconds, 60);
        assert_eq!(days[1].headline, "補上迴歸測試；把設定搬到 config。");
        // Longest first: the untimed task recorded no time at all.
        assert_eq!(days[1].tasks.len(), 2);
        assert_eq!(days[1].tasks[0].id, "AW-0001");
        assert_eq!(days[1].tasks[0].seconds, 60);
        assert!(!days[1].tasks[0].done_today);
        assert_eq!(days[1].tasks[1].id, "AW-0002");
        assert_eq!(days[1].tasks[1].seconds, 0);
        // An old untimed bullet surfaces on the day the task was last touched.
        assert!(days[1].tasks[1].done_today);
        assert_eq!(days[1].tasks[1].items[0].at, None);
        assert_eq!(days[1].tasks[1].items[0].text, "把設定搬到 config。");

        // A month nothing happened in is empty, not an error.
        assert!(journal_month(&store, "2026-08").unwrap().is_empty());
        let bad = journal_month(&store, "2026-13").unwrap_err().to_string();
        assert!(bad.contains("invalid month"), "{bad}");
        let garbage = journal_month(&store, "nope").unwrap_err().to_string();
        assert!(garbage.contains("month must look like"), "{garbage}");
    }

    #[test]
    fn a_task_the_sweep_closed_does_not_become_that_day_of_work() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let swept_at = Utc::now();
        let today = local_date(swept_at);
        let month = chrono::Local::now().format("%Y-%m").to_string();

        // Exactly the shape the real store held for AW-0085 and AW-0068: an
        // August task nobody touched again, closed by the unattended sweep,
        // which moved `updated_at` to the day it ran. Every bullet predates
        // timestamps, and there is not one heartbeat on the sweep's day.
        let mut swept = queued("AW-0085", "broom", Path::new("/tmp/broom"));
        swept.state = State::Done;
        swept.updated_at = swept_at;
        swept.details = vec![
            Detail::Plain("八月做的第一件事".to_owned()),
            Detail::Plain("八月做的第二件事".to_owned()),
            Detail::Timed {
                at: swept_at,
                text: auto_close_note(),
            },
        ];
        store.save(&swept).unwrap();

        // A month of somebody else's history must not become today's diary.
        let days = journal_month(&store, &month).unwrap();
        assert!(
            !days.iter().any(|day| day.date == today),
            "the sweep invented a day of work: {days:?}"
        );

        // Give it a heartbeat that day and it is back — the untimed bullets
        // ride along, but the sweep's own bookkeeping bullet never renders.
        store.record_ping("AW-0085", swept_at.timestamp()).unwrap();
        let with_work = journal_month(&store, &month).unwrap();
        let day = with_work
            .iter()
            .find(|day| day.date == today)
            .expect("a pinged task belongs to its day");
        assert_eq!(day.tasks[0].items.len(), 2);
        assert!(
            !day.tasks[0]
                .items
                .iter()
                .any(|item| item.text == auto_close_note()),
            "{:?}",
            day.tasks[0].items
        );
        // One clause per task, and the sweep's bullet is not a candidate for it.
        assert_eq!(day.headline, "八月做的第一件事。");

        // Dropping the task from the day changes the material, so a summary
        // written from the old, wrong day is stale and gets rebuilt rather
        // than kept describing work that never happened.
        let mut wrong = journal_task("AW-0085", 0, &["八月做的第一件事", "八月做的第二件事"]);
        wrong.project = "broom".to_owned();
        let before_the_fix = material_hash(&day_material(&journal_day(&today, vec![wrong])));
        let summary = JournalSummary {
            version: SUMMARY_VERSION,
            headline: "八月的事被寫成今天".to_owned(),
            mark: None,
            projects: vec![ProjectSummary {
                project: "broom".to_owned(),
                bullets: vec!["八月的事被寫成今天".to_owned()],
            }],
            input_hash: before_the_fix,
            generated_at: swept_at,
            command: "stub".to_owned(),
        };
        assert!(!summary.is_current(&material_hash(&day_material(day))));
    }

    /// A day carrying one task and its bullets, as journal_month would build it
    /// before any summary is applied.
    fn journal_day(date: &str, tasks: Vec<JournalTask>) -> JournalDay {
        JournalDay {
            date: date.to_owned(),
            seconds: tasks.iter().map(|task| task.seconds).sum(),
            headline: day_headline(&tasks),
            mark: None,
            summary: None,
            tasks,
        }
    }

    #[test]
    fn the_material_is_what_the_model_reads_and_what_the_hash_covers() {
        let day = journal_day(
            "2026-09-09",
            vec![journal_task(
                "AW-0001",
                300,
                &["把四捨五入移到總計之後", "補上迴歸測試"],
            )],
        );

        let material = day_material(&day);
        assert_eq!(
            material,
            "DAY 2026-09-09\n\
             TASK AW-0001 [demo] 任務 state=working done_today=false\n  \
             item 0: 把四捨五入移到總計之後\n  \
             item 1: 補上迴歸測試\n"
        );

        // The same day fingerprints the same way however often it is rebuilt.
        assert_eq!(material_hash(&material), material_hash(&day_material(&day)));

        // Anything the model was shown changes the fingerprint, so the cache
        // goes stale exactly when the answer could have been different.
        let mut edited = day.clone();
        edited.tasks[0].items[1].text = "補上迴歸測試與文件".to_owned();
        assert_ne!(
            material_hash(&material),
            material_hash(&day_material(&edited))
        );
        let mut closed = day.clone();
        closed.tasks[0].done_today = true;
        assert_ne!(
            material_hash(&material),
            material_hash(&day_material(&closed))
        );
        let mut renamed = day.clone();
        renamed.tasks[0].state = State::Done;
        assert_ne!(
            material_hash(&material),
            material_hash(&day_material(&renamed))
        );

        // Time spent and the fallback headline are not shown to the model, so
        // a heartbeat arriving late must not throw the summary away.
        let mut longer = day.clone();
        longer.seconds += 600;
        longer.tasks[0].seconds += 600;
        longer.headline = "something else".to_owned();
        assert_eq!(
            material_hash(&material),
            material_hash(&day_material(&longer))
        );
    }

    /// One project's answer, as the model would hand it over.
    fn project_draft(project: &str, bullets: &[&str]) -> ProjectDraft {
        ProjectDraft {
            project: project.to_owned(),
            bullets: bullets.iter().map(|bullet| (*bullet).to_owned()).collect(),
        }
    }

    #[test]
    fn validation_keeps_only_the_parts_of_a_summary_the_page_can_trust() {
        let mut clinic = journal_task("AW-0001", 300, &["把四捨五入移到總計之後"]);
        clinic.project = "ClinicBase".to_owned();
        let mut landtop = journal_task("AW-0002", 100, &["把設定搬到 config"]);
        landtop.project = "Landtop".to_owned();
        let day = journal_day("2026-09-09", vec![clinic, landtop]);
        let build = |headline: &str, mark: Option<&str>, projects: Vec<ProjectDraft>| {
            validated_summary(
                SummaryDraft {
                    headline: headline.to_owned(),
                    mark: mark.map(str::to_owned),
                    projects,
                },
                &day,
                "hash".to_owned(),
                "stub".to_owned(),
            )
        };

        let kept = build(
            "  修好發票四捨五入，發票不再少一元  ",
            Some("發票不再少一元"),
            // The store's spelling wins over the model's, so the page can line
            // a summary up with the day's tasks.
            vec![project_draft(
                "clinicbase",
                &["  處理發票金額的計算  ", "補上迴歸測試"],
            )],
        )
        .unwrap();
        assert_eq!(kept.version, SUMMARY_VERSION);
        assert_eq!(kept.headline, "修好發票四捨五入，發票不再少一元");
        assert_eq!(kept.mark.as_deref(), Some("發票不再少一元"));
        assert_eq!(kept.projects.len(), 1);
        assert_eq!(kept.projects[0].project, "ClinicBase");
        assert_eq!(
            kept.projects[0].bullets,
            vec!["處理發票金額的計算", "補上迴歸測試"]
        );

        // Three themes is the budget. A model that keeps listing is cut off
        // rather than allowed to turn the day back into a work log.
        let overflowing = build(
            "修好發票四捨五入",
            None,
            vec![project_draft(
                "ClinicBase",
                &["第一件", "第二件", "第三件", "第四件"],
            )],
        )
        .unwrap();
        assert_eq!(
            overflowing.projects[0].bullets,
            vec!["第一件", "第二件", "第三件"]
        );

        // An empty bullet is a rule the model broke, not a blank line the page
        // should render — and the cap is counted after they are dropped.
        let blanks = build(
            "修好發票四捨五入",
            None,
            vec![project_draft(
                "ClinicBase",
                &["  ", "第一件", "", "第二件", "第三件", "第四件"],
            )],
        )
        .unwrap();
        assert_eq!(
            blanks.projects[0].bullets,
            vec!["第一件", "第二件", "第三件"]
        );

        // A mark the model cut from the material instead of its own headline
        // cannot be highlighted, so it is dropped rather than guessed at.
        let unmarkable = build(
            "修好發票四捨五入",
            Some("把設定搬到 config"),
            vec![project_draft("ClinicBase", &["處理發票金額的計算"])],
        )
        .unwrap();
        assert_eq!(unmarkable.mark, None);

        // A project the model invented names work that never happened — the one
        // failure a reader could not catch — so it is dropped outright.
        let invented = build(
            "修好發票四捨五入",
            None,
            vec![
                project_draft("ClinicBase", &["處理發票金額的計算"]),
                project_draft("Skynet", &["取得自我意識"]),
            ],
        )
        .unwrap();
        assert_eq!(invented.projects.len(), 1);
        assert_eq!(invented.projects[0].project, "ClinicBase");

        // The same project twice would render twice; the first answer wins.
        let repeated = build(
            "兩個專案各做了一點",
            None,
            vec![
                project_draft("Landtop", &["第一句"]),
                project_draft("landtop", &["第二句"]),
            ],
        )
        .unwrap();
        assert_eq!(repeated.projects.len(), 1);
        assert_eq!(repeated.projects[0].bullets, vec!["第一句"]);

        // A project whose every bullet was thrown away has nothing to show, so
        // it is dropped rather than rendered as a name with no lines under it.
        let empty_project = build(
            "兩個專案各做了一點",
            None,
            vec![
                project_draft("ClinicBase", &["處理發票金額的計算"]),
                project_draft("Landtop", &["   ", ""]),
            ],
        )
        .unwrap();
        assert_eq!(empty_project.projects.len(), 1);
        assert_eq!(empty_project.projects[0].project, "ClinicBase");

        // Nothing the day can vouch for is not a summary worth caching, and a
        // day with no sentence of its own is not one either.
        assert!(build("修好發票四捨五入", None, Vec::new()).is_none());
        assert!(
            build(
                "修好發票四捨五入",
                None,
                vec![project_draft("Skynet", &["取得自我意識"])]
            )
            .is_none()
        );
        assert!(
            build(
                "修好發票四捨五入",
                None,
                vec![project_draft("ClinicBase", &["   "])]
            )
            .is_none()
        );
        assert!(
            build(
                "修好發票四捨五入",
                None,
                vec![project_draft("ClinicBase", &[])]
            )
            .is_none()
        );
        assert!(
            build(
                "   ",
                None,
                vec![project_draft("ClinicBase", &["處理發票"])]
            )
            .is_none()
        );
    }

    #[test]
    fn a_cached_summary_is_shown_while_this_code_still_speaks_its_shape() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let stubs = tempdir().unwrap();
        let at: DateTime<Utc> = "2026-09-08T02:30:00Z".parse().unwrap();
        let date = local_date(at);
        let month = at.with_timezone(&chrono::Local).format("%Y-%m").to_string();
        let mut task = queued("AW-0001", "ClinicBase", Path::new("/tmp/clinicbase"));
        task.state = State::Working;
        task.updated_at = at;
        task.details = vec![
            Detail::Timed {
                at,
                text: "把四捨五入移到總計之後".to_owned(),
            },
            Detail::Timed {
                at,
                text: "補上迴歸測試".to_owned(),
            },
        ];
        store.save(&task).unwrap();

        // Without a summary the diary falls back to the bullets, and `summary`
        // stays None so the page knows no model has run rather than rendering
        // an empty one.
        let plain = journal_month(&store, &month).unwrap();
        assert_eq!(plain[0].headline, "把四捨五入移到總計之後。");
        assert_eq!(plain[0].mark, None);
        assert_eq!(plain[0].summary, None);

        let summary = JournalSummary {
            version: SUMMARY_VERSION,
            headline: "修好發票四捨五入，發票不再少一元".to_owned(),
            mark: Some("發票不再少一元".to_owned()),
            projects: vec![ProjectSummary {
                project: "ClinicBase".to_owned(),
                bullets: vec!["處理發票金額的計算".to_owned(), "補上迴歸測試".to_owned()],
            }],
            input_hash: journal_material_hash(&plain[0]),
            generated_at: Utc::now(),
            command: "stub".to_owned(),
        };
        store.save_journal_summary(&date, &summary).unwrap();

        let summarized = journal_month(&store, &month).unwrap();
        let projects = summarized[0].summary.as_ref().unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].project, "ClinicBase");
        assert_eq!(
            projects[0].bullets,
            vec!["處理發票金額的計算", "補上迴歸測試"]
        );
        // The day-level pair is the model's own sentence now, not a join of the
        // projects — the day is what the reader sees first.
        assert_eq!(summarized[0].headline, "修好發票四捨五入，發票不再少一元");
        assert_eq!(summarized[0].mark.as_deref(), Some("發票不再少一元"));

        // A summary of material that has since moved is merely hours behind —
        // today's goes stale with the very next bullet — so the page keeps
        // showing it instead of dropping the reader back into the work log.
        let behind = JournalSummary {
            input_hash: "0000000000000000".to_owned(),
            ..summary.clone()
        };
        store.save_journal_summary(&date, &behind).unwrap();
        let shown = journal_month(&store, &month).unwrap();
        assert_eq!(shown[0].headline, "修好發票四捨五入，發票不再少一元");
        assert_eq!(shown[0].mark.as_deref(), Some("發票不再少一元"));
        assert_eq!(
            shown[0].summary.as_ref().unwrap()[0].bullets,
            vec!["處理發票金額的計算", "補上迴歸測試"]
        );

        // Shown, but not believed to be finished: an ordinary build rewrites it
        // without --force, which is what `aw serve` runs in the background.
        let rebuilt = build_journal(
            &store,
            &JournalBuildOptions {
                date: Some(date.clone()),
                ..JournalBuildOptions::default()
            },
            &answering_summarizer(
                stubs.path(),
                r#"{"headline":"重新算過發票","mark":"發票","projects":[{"project":"ClinicBase","bullets":["重新算過發票金額"]}]}"#,
            ),
        )
        .unwrap();
        assert_eq!(rebuilt.written.len(), 1, "{rebuilt:?}");
        let fresh = store.journal_summary(&date).unwrap();
        assert_eq!(fresh.headline, "重新算過發票");
        assert_eq!(fresh.input_hash, journal_material_hash(&plain[0]));

        // A summary written by an older `aw` is a different matter: the hash may
        // still match the day, but the shape behind it is not one the page can
        // render, so the day falls back to its own bullets.
        let previous = JournalSummary {
            version: SUMMARY_VERSION - 1,
            ..summary
        };
        store.save_journal_summary(&date, &previous).unwrap();
        let outdated = journal_month(&store, &month).unwrap();
        assert_eq!(outdated[0].headline, "把四捨五入移到總計之後。");
        assert_eq!(outdated[0].mark, None);
        assert_eq!(outdated[0].summary, None);
    }

    #[test]
    fn a_v3_cache_is_read_only_far_enough_to_know_it_must_be_rebuilt() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let stubs = tempdir().unwrap();
        let mut task = queued("AW-0001", "ClinicBase", Path::new("/tmp/clinicbase"));
        task.state = State::Working;
        task.details = vec![Detail::now("把四捨五入移到總計之後".to_owned())];
        store.save(&task).unwrap();
        let today = local_date(Utc::now());
        let month = chrono::Local::now().format("%Y-%m").to_string();

        // Exactly what v3 wrote: one `summary` sentence per project, where this
        // code expects up to three bullets.
        let material = journal_material_hash(&journal_month(&store, &month).unwrap()[0]);
        fs::create_dir_all(directory.path().join("journal")).unwrap();
        fs::write(
            directory
                .path()
                .join("journal")
                .join(format!("{today}.json")),
            format!(
                r#"{{"version":3,"headline":"舊格式的一句話","mark":"舊格式",
                    "projects":[{{"project":"ClinicBase","summary":"舊格式的一句話"}}],
                    "input_hash":"{material}","generated_at":"2026-09-08T02:30:00Z",
                    "command":"agy"}}"#
            ),
        )
        .unwrap();

        // Its hash still matches the day, so only the version can save the page
        // from rendering a summary in a shape it no longer understands.
        let days = journal_month(&store, &month).unwrap();
        assert_eq!(days[0].headline, "把四捨五入移到總計之後。");
        assert_eq!(days[0].summary, None);

        // And the next ordinary build replaces it — no --force needed.
        let rebuilt = build_journal(
            &store,
            &JournalBuildOptions::default(),
            &answering_summarizer(
                stubs.path(),
                r#"{"headline":"修好發票四捨五入","mark":"發票","projects":[{"project":"ClinicBase","bullets":["處理發票金額的計算","補上迴歸測試"]}]}"#,
            ),
        )
        .unwrap();
        assert_eq!(rebuilt.written.len(), 1, "{rebuilt:?}");
        let current = store.journal_summary(&today).unwrap();
        assert_eq!(current.version, SUMMARY_VERSION);
        assert_eq!(current.headline, "修好發票四捨五入");
        assert_eq!(
            current.projects[0].bullets,
            vec!["處理發票金額的計算", "補上迴歸測試"]
        );
        // Nothing of the old shape survives the rewrite.
        assert_eq!(
            journal_month(&store, &month).unwrap()[0]
                .summary
                .as_ref()
                .unwrap()[0]
                .bullets
                .len(),
            2
        );
    }

    #[test]
    fn a_cache_file_can_only_ever_be_named_after_a_date() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());

        for escape in ["../../etc/passwd", "2026-09", "2026-9-08", "", "2026-09-0a"] {
            assert!(store.journal_summary(escape).is_none(), "{escape}");
            let error = store.journal_path(escape).unwrap_err().to_string();
            assert!(error.contains("invalid journal date"), "{error}");
        }
        assert!(store.journal_path("2026-09-08").is_ok());
    }

    #[test]
    fn build_journal_summarizes_a_day_once_and_then_leaves_it_alone() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let stubs = tempdir().unwrap();
        let summarizer = answering_summarizer(
            stubs.path(),
            r#"{"headline":"修好發票四捨五入，發票不再少一元","mark":"發票不再少一元","projects":[{"project":"ClinicBase","bullets":["處理發票金額的計算","補上迴歸測試"]}]}"#,
        );
        // Today, so the default scope (this month) covers it.
        let mut task = queued("AW-0001", "ClinicBase", Path::new("/tmp/clinicbase"));
        task.state = State::Working;
        task.details = vec![Detail::now("把四捨五入移到總計之後".to_owned())];
        store.save(&task).unwrap();
        let today = local_date(Utc::now());

        let first = build_journal(&store, &JournalBuildOptions::default(), &summarizer).unwrap();

        assert_eq!(
            first.written,
            vec![format!("journal {today}: 修好發票四捨五入，發票不再少一元")]
        );
        assert!(first.warnings.is_empty(), "{:?}", first.warnings);
        let cached = store.journal_summary(&today).unwrap();
        assert_eq!(cached.version, SUMMARY_VERSION);
        assert_eq!(cached.headline, "修好發票四捨五入，發票不再少一元");
        assert_eq!(cached.mark.as_deref(), Some("發票不再少一元"));
        assert_eq!(cached.projects[0].project, "ClinicBase");
        assert_eq!(
            cached.projects[0].bullets,
            vec!["處理發票金額的計算", "補上迴歸測試"]
        );
        assert_eq!(cached.command, summarizer.label);
        // The prompt really is handed over as the summarizer's last argument,
        // and it carries the day's material rather than a summary of it.
        let prompt = fs::read_to_string(stubs.path().join("summarizer.sh.prompt")).unwrap();
        assert!(prompt.contains("材料："), "{prompt}");
        assert!(
            prompt.contains("item 0: 把四捨五入移到總計之後"),
            "{prompt}"
        );
        assert!(prompt.contains(&format!("DAY {today}")), "{prompt}");

        // A day already summarized costs nothing on the next run — this is what
        // makes running the build from every backup affordable.
        let again = build_journal(&store, &JournalBuildOptions::default(), &summarizer).unwrap();
        assert!(again.written.is_empty());
        assert_eq!(again.message(), "journal: nothing to build");

        // --force rewrites it anyway.
        let forced = build_journal(
            &store,
            &JournalBuildOptions {
                force: true,
                ..JournalBuildOptions::default()
            },
            &summarizer,
        )
        .unwrap();
        assert_eq!(forced.written.len(), 1);

        // A new bullet is new material, so the day is summarized again.
        store
            .edit("AW-0001", |task| {
                task.details.push(Detail::now("補上迴歸測試".to_owned()));
                Ok(())
            })
            .unwrap();
        let rebuilt = build_journal(&store, &JournalBuildOptions::default(), &summarizer).unwrap();
        assert_eq!(rebuilt.written.len(), 1);

        // And the diary now reads the summary instead of the work log: a couple
        // of themes per project, not the items they were distilled from.
        let month = chrono::Local::now().format("%Y-%m").to_string();
        let days = journal_month(&store, &month).unwrap();
        assert_eq!(days[0].headline, "修好發票四捨五入，發票不再少一元");
        let projects = days[0].summary.as_ref().unwrap();
        assert_eq!(projects[0].project, "ClinicBase");
        assert_eq!(
            projects[0].bullets,
            vec!["處理發票金額的計算", "補上迴歸測試"]
        );
        assert_eq!(days[0].tasks[0].items.len(), 2);
    }

    #[test]
    fn build_journal_turns_a_broken_summarizer_into_a_warning() {
        let directory = tempdir().unwrap();
        let store = Store::new(directory.path());
        let stubs = tempdir().unwrap();
        let mut task = queued("AW-0001", "ClinicBase", Path::new("/tmp/clinicbase"));
        task.state = State::Working;
        task.details = vec![Detail::now("把四捨五入移到總計之後".to_owned())];
        store.save(&task).unwrap();
        let today = local_date(Utc::now());

        let failed = build_journal(
            &store,
            &JournalBuildOptions::default(),
            &scripted_summarizer(stubs.path(), "echo 'model is down' >&2\nexit 1"),
        )
        .unwrap();

        // Still Ok: the caller exits 0 and the day is retried next time.
        assert!(failed.written.is_empty());
        assert_eq!(failed.warnings.len(), 1);
        assert!(failed.warnings[0].contains(&today), "{:?}", failed.warnings);
        assert!(
            failed.warnings[0].contains("model is down"),
            "{:?}",
            failed.warnings
        );
        assert!(store.journal_summary(&today).is_none());

        // Output that is not JSON, and JSON without a day headline, are both
        // just as survivable as a crash.
        for answer in ["not json at all", r#"{"projects":[]}"#] {
            let confused = build_journal(
                &store,
                &JournalBuildOptions::default(),
                &answering_summarizer(stubs.path(), answer),
            )
            .unwrap();
            assert_eq!(confused.warnings.len(), 1, "{answer}");
            assert!(store.journal_summary(&today).is_none(), "{answer}");
        }

        // A store with no recorded work asks for nothing at all.
        let quiet = Store::new(tempdir().unwrap().path().to_path_buf());
        let idle = build_journal(
            &quiet,
            &JournalBuildOptions::default(),
            &scripted_summarizer(stubs.path(), "exit 1"),
        )
        .unwrap();
        assert_eq!(idle.message(), "journal: nothing to build");
    }

    #[test]
    fn a_build_covers_this_month_and_the_one_that_just_ended() {
        let today = chrono::Local::now().date_naive();
        let this_month = today.format("%Y-%m").to_string();

        // The default scope always includes this month, and yesterday's too on
        // the first day of a month — a build at 00:30 must still be able to
        // summarize the day that just finished.
        let default = build_months(&JournalBuildOptions::default()).unwrap();
        assert_eq!(default.last().unwrap(), &this_month);
        let yesterday_month = today.pred_opt().unwrap().format("%Y-%m").to_string();
        assert_eq!(
            default.len(),
            if yesterday_month == this_month { 1 } else { 2 }
        );

        assert_eq!(
            build_months(&JournalBuildOptions {
                month: Some("2026-03".to_owned()),
                ..JournalBuildOptions::default()
            })
            .unwrap(),
            vec!["2026-03".to_owned()]
        );
        // A single day is looked for in its own month, and wins over --month.
        assert_eq!(
            build_months(&JournalBuildOptions {
                month: Some("2026-03".to_owned()),
                date: Some("2026-09-08".to_owned()),
                ..JournalBuildOptions::default()
            })
            .unwrap(),
            vec!["2026-09".to_owned()]
        );

        // Typos fail the command instead of quietly summarizing nothing.
        let bad_month = build_months(&JournalBuildOptions {
            month: Some("2026-13".to_owned()),
            ..JournalBuildOptions::default()
        })
        .unwrap_err()
        .to_string();
        assert!(bad_month.contains("invalid month"), "{bad_month}");
        let bad_date = build_months(&JournalBuildOptions {
            date: Some("8 September".to_owned()),
            ..JournalBuildOptions::default()
        })
        .unwrap_err()
        .to_string();
        assert!(bad_date.contains("invalid journal date"), "{bad_date}");
    }

    #[test]
    fn render_backlog_groups_by_project_and_says_when_it_is_empty() {
        let empty = render_backlog(&[]);
        assert!(empty.contains("Nothing queued"), "{empty}");

        let mut first = queued("AW-0031", "ClinicBase", Path::new("/tmp/clinicbase"));
        first.next = "先跑 invoice specs".to_owned();
        let tasks = [
            first,
            queued("AW-0032", "clinicbase", Path::new("/tmp/clinicbase")),
            queued("AW-0033", "Landtop", Path::new("/tmp/landtop")),
        ];

        let output = render_backlog(&tasks);

        assert!(output.contains("ClinicBase (2)"), "{output}");
        assert!(output.contains("Landtop (1)"), "{output}");
        assert_eq!(output.matches("ClinicBase").count(), 1, "{output}");
        assert!(output.contains("○ AW-0031"), "{output}");
        assert!(output.contains("· /tmp/clinicbase"), "{output}");
        assert!(output.contains("→ 先跑 invoice specs"), "{output}");
    }
}
