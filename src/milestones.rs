use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, NaiveDate, Utc};
use clap::{Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{
    AddRequest, KickAgent, KickOptions, KickResult, State, Store, Task, add_backlog,
    kick_with_prompt, validate_task_id,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum MilestoneStage {
    #[default]
    Queued,
    Spec,
    Build,
    Verify,
    Deploy,
    Done,
}

impl MilestoneStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Spec => "spec",
            Self::Build => "build",
            Self::Verify => "verify",
            Self::Deploy => "deploy",
            Self::Done => "done",
        }
    }
}

impl fmt::Display for MilestoneStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MilestoneStage {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "queued" => Ok(Self::Queued),
            "spec" => Ok(Self::Spec),
            "build" => Ok(Self::Build),
            "verify" => Ok(Self::Verify),
            "deploy" => Ok(Self::Deploy),
            "done" => Ok(Self::Done),
            other => bail!(
                "unknown stage {other:?}; use queued, spec, build, verify, deploy, or done"
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckItem {
    pub text: String,
    #[serde(default)]
    pub done: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverableItem {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub stage: MilestoneStage,
    #[serde(default)]
    pub checks: Vec<CheckItem>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub aw_ids: Vec<String>,
    #[serde(default)]
    pub external_wait: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Milestone {
    pub id: String,
    pub project: String,
    pub title: String,
    #[serde(default)]
    pub endgame: String,
    #[serde(default)]
    pub due_date: Option<String>,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub items: Vec<DeliverableItem>,
}

/// Live AW task projection included in `/milestones.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwTaskCue {
    pub id: String,
    pub project: String,
    pub title: String,
    pub state: State,
    pub summary: String,
    pub next: String,
    pub ask: Option<String>,
    pub branch: Option<String>,
    pub dirty: Option<bool>,
    pub updated_at: DateTime<Utc>,
}

impl From<Task> for AwTaskCue {
    fn from(task: Task) -> Self {
        Self {
            id: task.id,
            project: task.project,
            title: task.title,
            state: task.state,
            summary: task.summary,
            next: task.next,
            ask: (!task.ask.is_empty()).then_some(task.ask),
            branch: task.branch,
            dirty: task.dirty,
            updated_at: task.updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MilestonesPayload {
    pub generated_at: DateTime<Utc>,
    pub milestones: Vec<Milestone>,
    pub aw_tasks: BTreeMap<String, AwTaskCue>,
}

#[derive(Debug, Clone)]
pub struct MilestoneKickResult {
    pub aw_id: String,
    pub milestone: Milestone,
    pub kick: KickResult,
}

#[derive(Debug, Subcommand)]
pub enum MilestoneCommand {
    /// List all milestones, optionally filtered by project.
    List {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show one milestone with its items and exit checks.
    Show {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Initialize a new empty milestone.
    Init {
        #[arg(long)]
        id: String,
        #[arg(long)]
        project: String,
        #[arg(long)]
        title: String,
        #[arg(long, allow_hyphen_values = true)]
        endgame: String,
        #[arg(long = "due")]
        due: Option<String>,
    },
    /// Upsert a milestone JSON from a file path or `-` for stdin.
    Sync {
        /// Path to a milestone JSON file, or `-` to read from stdin.
        file: String,
    },
    /// Manage deliverable items within a milestone.
    Item {
        #[command(subcommand)]
        command: MilestoneItemCommand,
    },
    /// Set a deliverable item's lifecycle stage.
    Stage {
        mid: String,
        iid: String,
        #[arg(value_enum)]
        stage: MilestoneStage,
    },
    /// Toggle a 1-based exit check on a deliverable item.
    Check {
        mid: String,
        iid: String,
        /// 1-based index of the exit check.
        index: usize,
        /// Mark the check as not done instead of done.
        #[arg(long)]
        undo: bool,
    },
    /// Replace all exit checks on a deliverable item (all initialized as not done).
    Checks {
        mid: String,
        iid: String,
        #[arg(long = "set", required = true, num_args = 1.., allow_hyphen_values = true)]
        set: Vec<String>,
    },
    /// Link or unlink an AW task ID on a deliverable item.
    Link {
        mid: String,
        iid: String,
        aw_id: String,
        #[arg(long)]
        unlink: bool,
    },
    /// Set or clear an external wait reason on a deliverable item.
    Wait {
        mid: String,
        iid: String,
        #[arg(long, conflicts_with = "clear", allow_hyphen_values = true)]
        reason: Option<String>,
        #[arg(long, conflicts_with = "reason")]
        clear: bool,
    },
    /// Launch an agent on a milestone item, creating or reusing a linked AW task.
    Kick {
        mid: String,
        iid: String,
        #[arg(long, value_enum, default_value_t = KickAgent::Claude)]
        agent: KickAgent,
        #[arg(long)]
        worktree: bool,
        #[arg(long)]
        print: bool,
        #[arg(last = true)]
        extra: Vec<String>,
    },
    /// Delete a milestone JSON file.
    Delete { id: String },
}

#[derive(Debug, Subcommand)]
pub enum MilestoneItemCommand {
    /// Add a new deliverable item to a milestone.
    Add {
        mid: String,
        #[arg(long)]
        id: String,
        #[arg(long)]
        title: String,
        #[arg(long, value_enum, default_value_t = MilestoneStage::Queued)]
        stage: MilestoneStage,
        #[arg(long = "depends-on")]
        depends_on: Vec<String>,
        #[arg(long = "check", allow_hyphen_values = true)]
        check: Vec<String>,
    },
}

pub fn milestones_dir(store: &Store) -> PathBuf {
    store.root().join("milestones")
}

fn milestone_path(store: &Store, id: &str) -> Result<PathBuf> {
    validate_milestone_id(id)?;
    Ok(milestones_dir(store).join(format!("{id}.json")))
}

pub fn validate_milestone_id(id: &str) -> Result<()> {
    let valid = !id.is_empty()
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if !valid {
        bail!("invalid milestone ID {id:?}; use letters, numbers, '-', '_', or '.'");
    }
    Ok(())
}

fn validate_item_id(id: &str) -> Result<()> {
    let valid = !id.is_empty()
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if !valid {
        bail!("invalid item ID {id:?}; use letters, numbers, '-', '_', or '.'");
    }
    Ok(())
}

fn validate_due_date(due: &str) -> Result<()> {
    NaiveDate::parse_from_str(due, "%Y-%m-%d")
        .with_context(|| format!("invalid due date {due:?}; use YYYY-MM-DD"))?;
    Ok(())
}

pub fn validate_milestone(milestone: &Milestone) -> Result<()> {
    validate_milestone_id(&milestone.id)?;
    if milestone.project.trim().is_empty() {
        bail!("milestone project cannot be empty");
    }
    if milestone.title.trim().is_empty() {
        bail!("milestone title cannot be empty");
    }
    if let Some(due) = &milestone.due_date
        && !due.trim().is_empty()
    {
        validate_due_date(due.trim())?;
    }

    let mut seen = HashSet::new();
    for item in &milestone.items {
        validate_item_id(&item.id)?;
        if item.title.trim().is_empty() {
            bail!("item {} title cannot be empty", item.id);
        }
        if !seen.insert(item.id.as_str()) {
            bail!(
                "duplicate item ID {:?} in milestone {}",
                item.id,
                milestone.id
            );
        }
        for aw_id in &item.aw_ids {
            validate_task_id(aw_id)?;
        }
    }

    let mut adj: HashMap<&str, Vec<&str>> = HashMap::with_capacity(milestone.items.len());
    for item in &milestone.items {
        let mut deps = Vec::with_capacity(item.depends_on.len());
        for dep in &item.depends_on {
            if dep == &item.id {
                bail!("item {:?} cannot depend on itself", item.id);
            }
            if !seen.contains(dep.as_str()) {
                bail!(
                    "item {:?} depends on unknown item {:?} in milestone {}",
                    item.id,
                    dep,
                    milestone.id
                );
            }
            deps.push(dep.as_str());
        }
        adj.insert(item.id.as_str(), deps);
    }

    // 3-color DFS cycle detection: 0 = unvisited, 1 = visiting, 2 = visited.
    let mut color: HashMap<&str, u8> = HashMap::with_capacity(milestone.items.len());
    fn dfs<'a>(
        node: &'a str,
        adj: &HashMap<&'a str, Vec<&'a str>>,
        color: &mut HashMap<&'a str, u8>,
    ) -> Result<()> {
        color.insert(node, 1);
        if let Some(neighbors) = adj.get(node) {
            for &next in neighbors {
                match color.get(next).copied().unwrap_or(0) {
                    1 => bail!("dependency cycle detected involving {node:?} -> {next:?}"),
                    0 => dfs(next, adj, color)?,
                    _ => {}
                }
            }
        }
        color.insert(node, 2);
        Ok(())
    }

    for item in &milestone.items {
        if color.get(item.id.as_str()).copied().unwrap_or(0) == 0 {
            dfs(item.id.as_str(), &adj, &mut color)?;
        }
    }

    Ok(())
}

fn save_milestone_unlocked(store: &Store, milestone: &Milestone) -> Result<()> {
    validate_milestone(milestone)?;
    let path = milestone_path(store, &milestone.id)?;
    let dir = milestones_dir(store);
    fs::create_dir_all(&dir).with_context(|| format!("could not create {}", dir.display()))?;

    let mut temporary = NamedTempFile::new_in(&dir)
        .with_context(|| format!("could not create a temporary file in {}", dir.display()))?;
    serde_json::to_writer_pretty(&mut temporary, milestone)
        .context("could not serialize milestone")?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(&path)
        .map_err(|error| error.error)
        .with_context(|| format!("could not replace {}", path.display()))?;
    Ok(())
}

pub fn load_milestone(store: &Store, id: &str) -> Result<Milestone> {
    let path = milestone_path(store, id)?;
    let file = File::open(&path).with_context(|| format!("milestone {id} does not exist"))?;
    serde_json::from_reader(BufReader::new(file))
        .with_context(|| format!("could not read {}", path.display()))
}

pub fn list_milestones(store: &Store, project: Option<&str>) -> Result<Vec<Milestone>> {
    let dir = milestones_dir(store);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut milestones = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("could not read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let file = File::open(&path)
            .with_context(|| format!("could not open {}", path.display()))?;
        let milestone: Milestone = serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("could not read {}", path.display()))?;
        if let Some(filter) = project
            && !milestone.project.eq_ignore_ascii_case(filter.trim())
        {
            continue;
        }
        milestones.push(milestone);
    }
    milestones.sort_by(|a, b| match (&a.due_date, &b.due_date) {
        (Some(da), Some(db)) => da.cmp(db).then_with(|| a.id.cmp(&b.id)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.id.cmp(&b.id),
    });
    Ok(milestones)
}

pub fn init_milestone(
    store: &Store,
    id: String,
    project: String,
    title: String,
    endgame: String,
    due_date: Option<String>,
) -> Result<Milestone> {
    validate_milestone_id(&id)?;
    let due_date = due_date.and_then(|d| {
        let trimmed = d.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    });
    let resolved_project = store.canonical_project_name(project)?;
    store.with_exclusive_lock(|| {
        let path = milestone_path(store, &id)?;
        if path.exists() {
            bail!("milestone {id} already exists; use `aw milestone sync` to update it");
        }
        let milestone = Milestone {
            id,
            project: resolved_project,
            title,
            endgame,
            due_date,
            updated_at: Utc::now(),
            items: Vec::new(),
        };
        save_milestone_unlocked(store, &milestone)?;
        Ok(milestone)
    })
}

pub fn sync_milestone(store: &Store, mut milestone: Milestone) -> Result<Milestone> {
    if !milestone.project.trim().is_empty() {
        milestone.project = store.canonical_project_name(milestone.project)?;
    }
    milestone.due_date = milestone.due_date.and_then(|d| {
        let trimmed = d.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    });
    milestone.updated_at = Utc::now();
    store.with_exclusive_lock(|| {
        save_milestone_unlocked(store, &milestone)?;
        Ok(milestone)
    })
}

pub fn edit_milestone<F>(store: &Store, id: &str, edit: F) -> Result<Milestone>
where
    F: FnOnce(&mut Milestone) -> Result<()>,
{
    store.with_exclusive_lock(|| {
        let mut milestone = load_milestone(store, id)?;
        edit(&mut milestone)?;
        milestone.updated_at = Utc::now();
        save_milestone_unlocked(store, &milestone)?;
        Ok(milestone)
    })
}

pub fn delete_milestone(store: &Store, id: &str) -> Result<()> {
    store.with_exclusive_lock(|| {
        let path = milestone_path(store, id)?;
        if !path.exists() {
            bail!("milestone {id} does not exist");
        }
        fs::remove_file(&path).with_context(|| format!("could not remove {}", path.display()))?;
        Ok(())
    })
}

fn find_item_mut<'a>(
    milestone: &'a mut Milestone,
    iid: &str,
) -> Result<&'a mut DeliverableItem> {
    let mid = milestone.id.clone();
    milestone
        .items
        .iter_mut()
        .find(|item| item.id == iid)
        .ok_or_else(|| anyhow!("item {iid:?} not found in milestone {mid}"))
}

pub fn add_item(
    store: &Store,
    mid: &str,
    id: String,
    title: String,
    stage: MilestoneStage,
    depends_on: Vec<String>,
    checks: Vec<String>,
) -> Result<Milestone> {
    edit_milestone(store, mid, |milestone| {
        if milestone.items.iter().any(|item| item.id == id) {
            bail!("item {id:?} already exists in milestone {mid}");
        }
        milestone.items.push(DeliverableItem {
            id,
            title,
            stage,
            checks: checks
                .into_iter()
                .map(|text| CheckItem { text, done: false })
                .collect(),
            depends_on,
            aw_ids: Vec::new(),
            external_wait: None,
        });
        Ok(())
    })
}

pub fn set_stage(
    store: &Store,
    mid: &str,
    iid: &str,
    stage: MilestoneStage,
) -> Result<Milestone> {
    edit_milestone(store, mid, |milestone| {
        let item = find_item_mut(milestone, iid)?;
        item.stage = stage;
        Ok(())
    })
}

/// Set a check item by 0-based index (used by the HTTP API and CLI wrapper).
pub fn set_check_zero_based(
    store: &Store,
    mid: &str,
    iid: &str,
    index: usize,
    done: bool,
) -> Result<Milestone> {
    edit_milestone(store, mid, |milestone| {
        let item = find_item_mut(milestone, iid)?;
        let Some(check) = item.checks.get_mut(index) else {
            bail!(
                "check index {index} out of range (item {iid} has {} checks)",
                item.checks.len()
            );
        };
        check.done = done;
        Ok(())
    })
}

pub fn set_checks(
    store: &Store,
    mid: &str,
    iid: &str,
    texts: Vec<String>,
) -> Result<Milestone> {
    edit_milestone(store, mid, |milestone| {
        let item = find_item_mut(milestone, iid)?;
        item.checks = texts
            .into_iter()
            .map(|text| CheckItem { text, done: false })
            .collect();
        Ok(())
    })
}

pub fn link_aw_task(
    store: &Store,
    mid: &str,
    iid: &str,
    aw_id: &str,
    unlink: bool,
) -> Result<Milestone> {
    validate_task_id(aw_id)?;
    edit_milestone(store, mid, |milestone| {
        let item = find_item_mut(milestone, iid)?;
        if unlink {
            item.aw_ids.retain(|existing| existing != aw_id);
        } else if !item.aw_ids.iter().any(|existing| existing == aw_id) {
            item.aw_ids.push(aw_id.to_owned());
        }
        Ok(())
    })
}

pub fn set_external_wait(
    store: &Store,
    mid: &str,
    iid: &str,
    reason: Option<String>,
) -> Result<Milestone> {
    edit_milestone(store, mid, |milestone| {
        let item = find_item_mut(milestone, iid)?;
        item.external_wait = reason.and_then(|value| {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        Ok(())
    })
}

pub fn milestone_kick_context(milestone: &Milestone, item: &DeliverableItem) -> String {
    let mut text = format!(
        "\n\n里程碑上下文（{} — {}）：\n\
         最終目標（Endgame）：{}\n\
         目前交付項目：{}（{}，目前階段：{}）\n",
        milestone.id, milestone.title, milestone.endgame, item.title, item.id, item.stage
    );
    let remaining: Vec<(usize, &CheckItem)> = item
        .checks
        .iter()
        .enumerate()
        .filter(|(_, check)| !check.done)
        .collect();
    if !remaining.is_empty() {
        text.push_str("尚未完成的驗收條件（Exit Criteria）：\n");
        for (idx, check) in remaining {
            text.push_str(&format!("  {}. [ ] {}\n", idx + 1, check.text));
        }
    }
    text.push_str(&format!(
        "里程碑進度更新：\n\
         - 完成驗收條件時執行 `aw milestone check {mid} {iid} <編號>`\n\
         - 推進階段時執行 `aw milestone stage {mid} {iid} <spec|build|verify|deploy|done>`",
        mid = milestone.id,
        iid = item.id
    ));
    text
}

pub fn kick_item(
    store: &Store,
    mid: &str,
    iid: &str,
    options: KickOptions,
    current_dir: &Path,
) -> Result<MilestoneKickResult> {
    let milestone = load_milestone(store, mid)?;
    let item = milestone
        .items
        .iter()
        .find(|item| item.id == iid)
        .ok_or_else(|| anyhow!("item {iid:?} not found in milestone {mid}"))?
        .clone();

    let extra_prompt = milestone_kick_context(&milestone, &item);

    // Prefer reusing an existing linked backlog task so repeated kicks don't
    // spawn duplicate cards.
    let existing_backlog = item
        .aw_ids
        .iter()
        .find(|aw_id| store.load(aw_id).is_ok_and(|t| t.state == State::Backlog))
        .cloned();

    let (task_id, created_fresh) = match existing_backlog {
        Some(id) => (id, false),
        None => {
            let next = item
                .checks
                .iter()
                .find(|check| !check.done)
                .map(|check| check.text.clone());
            let task = add_backlog(
                store,
                AddRequest {
                    id: None,
                    title: item.title.clone(),
                    project: Some(milestone.project.clone()),
                    dir: None,
                    summary: Some(format!("里程碑 {}：{}", milestone.id, milestone.title)),
                    next,
                },
                current_dir,
            )?;
            (task.id, true)
        }
    };

    let kick_result = match kick_with_prompt(store, &task_id, options.clone(), Some(&extra_prompt))
    {
        Ok(result) => result,
        Err(error) => {
            if created_fresh {
                let _ = store.remove_backlog(&task_id);
            }
            return Err(error);
        }
    };

    if options.print {
        if created_fresh {
            let _ = store.remove_backlog(&task_id);
        }
        return Ok(MilestoneKickResult {
            aw_id: task_id,
            milestone,
            kick: kick_result,
        });
    }

    let updated = edit_milestone(store, mid, |m| {
        let target = find_item_mut(m, iid)?;
        if !target.aw_ids.iter().any(|existing| existing == &task_id) {
            target.aw_ids.push(task_id.clone());
        }
        if target.stage == MilestoneStage::Queued {
            target.stage = MilestoneStage::Spec;
        }
        Ok(())
    })?;

    Ok(MilestoneKickResult {
        aw_id: task_id,
        milestone: updated,
        kick: kick_result,
    })
}

pub fn build_payload(store: &Store) -> Result<MilestonesPayload> {
    let milestones = list_milestones(store, None)?;
    let mut aw_tasks = BTreeMap::new();
    for milestone in &milestones {
        for item in &milestone.items {
            for aw_id in &item.aw_ids {
                if aw_tasks.contains_key(aw_id) {
                    continue;
                }
                if let Ok(task) = store.load(aw_id) {
                    aw_tasks.insert(aw_id.clone(), AwTaskCue::from(task));
                }
            }
        }
    }
    Ok(MilestonesPayload {
        generated_at: Utc::now(),
        milestones,
        aw_tasks,
    })
}

pub fn execute_milestone(
    command: MilestoneCommand,
    store: &Store,
    current_dir: &Path,
) -> Result<String> {
    match command {
        MilestoneCommand::List { project, json } => {
            let milestones = list_milestones(store, project.as_deref())?;
            if json {
                return serde_json::to_string_pretty(&milestones)
                    .context("could not serialize milestones");
            }
            if milestones.is_empty() {
                return Ok("No milestones found.".to_owned());
            }
            let lines: Vec<String> = milestones
                .iter()
                .map(|m| {
                    let done = m
                        .items
                        .iter()
                        .filter(|i| i.stage == MilestoneStage::Done)
                        .count();
                    let due = m
                        .due_date
                        .as_deref()
                        .map(|d| format!(" (due {d})"))
                        .unwrap_or_default();
                    format!(
                        "{} [{}] {} — {}/{} done{}",
                        m.id,
                        m.project,
                        m.title,
                        done,
                        m.items.len(),
                        due
                    )
                })
                .collect();
            Ok(lines.join("\n"))
        }
        MilestoneCommand::Show { id, json } => {
            let milestone = load_milestone(store, &id)?;
            if json {
                return serde_json::to_string_pretty(&milestone)
                    .context("could not serialize milestone");
            }
            Ok(format_milestone(&milestone))
        }
        MilestoneCommand::Init {
            id,
            project,
            title,
            endgame,
            due,
        } => {
            let milestone = init_milestone(store, id, project, title, endgame, due)?;
            Ok(format!("Initialized milestone {}", milestone.id))
        }
        MilestoneCommand::Sync { file } => {
            let raw = if file == "-" {
                let mut buf = String::new();
                io::stdin()
                    .read_to_string(&mut buf)
                    .context("could not read milestone JSON from stdin")?;
                buf
            } else {
                fs::read_to_string(&file).with_context(|| format!("could not read {file}"))?
            };
            let milestone: Milestone = serde_json::from_str(&raw)
                .context("could not parse milestone JSON")?;
            let saved = sync_milestone(store, milestone)?;
            Ok(format!(
                "Synced milestone {} ({} items)",
                saved.id,
                saved.items.len()
            ))
        }
        MilestoneCommand::Item { command } => match command {
            MilestoneItemCommand::Add {
                mid,
                id,
                title,
                stage,
                depends_on,
                check,
            } => {
                let saved = add_item(store, &mid, id.clone(), title, stage, depends_on, check)?;
                Ok(format!("Added item {id} to milestone {}", saved.id))
            }
        },
        MilestoneCommand::Stage { mid, iid, stage } => {
            let saved = set_stage(store, &mid, &iid, stage)?;
            Ok(format!(
                "Updated {}/{} stage to {}",
                saved.id, iid, stage
            ))
        }
        MilestoneCommand::Check {
            mid,
            iid,
            index,
            undo,
        } => {
            if index == 0 {
                bail!("check index is 1-based; use 1 or greater");
            }
            let saved = set_check_zero_based(store, &mid, &iid, index - 1, !undo)?;
            let verb = if undo { "Unchecked" } else { "Checked" };
            Ok(format!("{verb} {}/{} check #{index}", saved.id, iid))
        }
        MilestoneCommand::Checks { mid, iid, set } => {
            let count = set.len();
            let saved = set_checks(store, &mid, &iid, set)?;
            Ok(format!(
                "Set {count} checks on {}/{}",
                saved.id, iid
            ))
        }
        MilestoneCommand::Link {
            mid,
            iid,
            aw_id,
            unlink,
        } => {
            let saved = link_aw_task(store, &mid, &iid, &aw_id, unlink)?;
            if unlink {
                Ok(format!("Unlinked {aw_id} from {}/{}", saved.id, iid))
            } else {
                Ok(format!("Linked {aw_id} to {}/{}", saved.id, iid))
            }
        }
        MilestoneCommand::Wait {
            mid,
            iid,
            reason,
            clear,
        } => {
            if !clear && reason.is_none() {
                bail!("pass --reason <text> or --clear");
            }
            let value = if clear { None } else { reason };
            let saved = set_external_wait(store, &mid, &iid, value)?;
            if clear {
                Ok(format!("Cleared external wait on {}/{}", saved.id, iid))
            } else {
                Ok(format!("Set external wait on {}/{}", saved.id, iid))
            }
        }
        MilestoneCommand::Kick {
            mid,
            iid,
            agent,
            worktree,
            print,
            extra,
        } => {
            let result = kick_item(
                store,
                &mid,
                &iid,
                KickOptions {
                    agent,
                    worktree,
                    print,
                    extra,
                },
                current_dir,
            )?;
            Ok(result.kick.describe())
        }
        MilestoneCommand::Delete { id } => {
            delete_milestone(store, &id)?;
            Ok(format!("Deleted milestone {id}"))
        }
    }
}

fn format_milestone(m: &Milestone) -> String {
    let done = m
        .items
        .iter()
        .filter(|i| i.stage == MilestoneStage::Done)
        .count();
    let mut out = format!(
        "{} [{}] {}\nEndgame: {}\nProgress: {}/{} done",
        m.id,
        m.project,
        m.title,
        m.endgame,
        done,
        m.items.len()
    );
    if let Some(due) = &m.due_date {
        out.push_str(&format!("  |  Due: {due}"));
    }
    for item in &m.items {
        let checks_done = item.checks.iter().filter(|c| c.done).count();
        out.push_str(&format!(
            "\n- [{}] {} ({}) checks {}/{}",
            item.stage,
            item.id,
            item.title,
            checks_done,
            item.checks.len()
        ));
        if !item.depends_on.is_empty() {
            out.push_str(&format!("  deps: {}", item.depends_on.join(", ")));
        }
        if !item.aw_ids.is_empty() {
            out.push_str(&format!("  aw: {}", item.aw_ids.join(", ")));
        }
        if let Some(wait) = &item.external_wait {
            out.push_str(&format!("  wait: {wait}"));
        }
    }
    out
}
