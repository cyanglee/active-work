use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use tempfile::tempdir;

fn aw(home: &Path, args: &[&str]) -> Output {
    aw_in(home, Path::new(env!("CARGO_MANIFEST_DIR")), args)
}

fn aw_in(home: &Path, current_dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_aw"))
        .env("AW_HOME", home)
        .current_dir(current_dir)
        .args(args)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

#[test]
fn start_update_list_and_finish_a_task() {
    let home = tempdir().unwrap();

    let started = aw(
        home.path(),
        &[
            "start",
            "CB-142",
            "--project",
            "ClinicBase",
            "--title",
            "Fix invoice rounding",
            "--summary",
            "Reproduced the bug",
            "--next",
            "Inspect the calculator",
        ],
    );
    assert!(started.status.success(), "{}", stderr(&started));

    let updated = aw(
        home.path(),
        &[
            "update",
            "CB-142",
            "--summary",
            "Found the rounding point",
            "--next",
            "Run invoice specs",
        ],
    );
    assert!(updated.status.success(), "{}", stderr(&updated));

    let listed = aw(home.path(), &[]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let listing = stdout(&listed);
    assert!(listing.contains("CB-142"));
    assert!(listing.contains("Found the rounding point"));
    assert!(listing.contains("→ Run invoice specs"));

    let completed = aw(
        home.path(),
        &["done", "CB-142", "--summary", "Verified and complete"],
    );
    assert!(completed.status.success(), "{}", stderr(&completed));

    let active = aw(home.path(), &[]);
    assert_eq!(stdout(&active), "ACTIVE WORK\n\nNo active work.\n");

    let all = aw(home.path(), &["list", "--all"]);
    let all_listing = stdout(&all);
    assert!(all_listing.contains("[done]"));
    assert!(all_listing.contains("Verified and complete"));
    assert!(!all_listing.contains("Run invoice specs"));
}

#[test]
fn invalid_task_ids_fail_without_writing_outside_the_store() {
    let home = tempdir().unwrap();

    let output = aw(
        home.path(),
        &["start", "../outside", "--title", "Unsafe task"],
    );

    assert!(!output.status.success());
    assert!(stderr(&output).contains("invalid task ID"));
    assert!(!home.path().join("outside.json").exists());
}

#[test]
fn update_requires_at_least_one_changed_cue() {
    let home = tempdir().unwrap();
    let started = aw(home.path(), &["start", "CB-142", "--title", "A task"]);
    assert!(started.status.success(), "{}", stderr(&started));

    let output = aw(home.path(), &["update", "CB-142"]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("provide at least one"));
}

#[test]
fn start_never_overwrites_an_existing_unreadable_task() {
    let home = tempdir().unwrap();
    let tasks = home.path().join("tasks");
    std::fs::create_dir(&tasks).unwrap();
    let task_path = tasks.join("CB-142.json");
    std::fs::write(&task_path, "not json").unwrap();

    let output = aw(home.path(), &["start", "CB-142", "--title", "A task"]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("task CB-142 already exists"));
    assert_eq!(std::fs::read_to_string(task_path).unwrap(), "not json");
}

#[test]
fn start_allocates_an_id_and_current_resolves_it_by_worktree() {
    let home = tempdir().unwrap();
    let worktrees = tempdir().unwrap();
    let first = worktrees.path().join("first");
    let second = worktrees.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();

    let started = aw_in(home.path(), &first, &["start", "--title", "First task"]);
    assert!(started.status.success(), "{}", stderr(&started));
    assert_eq!(stdout(&started), "Started AW-0001\n");

    let current = aw_in(home.path(), &first, &["current", "--id-only"]);
    assert!(current.status.success(), "{}", stderr(&current));
    assert_eq!(stdout(&current), "AW-0001\n");

    // The same worktree can hold several active tasks; `current --id-only`
    // lists them all, newest first, one per line.
    let sibling = aw_in(home.path(), &first, &["start", "--title", "Other task"]);
    assert!(sibling.status.success(), "{}", stderr(&sibling));
    assert_eq!(stdout(&sibling), "Started AW-0002\n");

    let both = aw_in(home.path(), &first, &["current", "--id-only"]);
    assert!(both.status.success(), "{}", stderr(&both));
    assert_eq!(stdout(&both), "AW-0002\nAW-0001\n");

    let next = aw_in(home.path(), &second, &["start", "--title", "Second task"]);
    assert!(next.status.success(), "{}", stderr(&next));
    assert_eq!(stdout(&next), "Started AW-0003\n");
}

#[test]
fn time_groups_tasks_by_project_with_subtotals() {
    let home = tempdir().unwrap();
    let dirs = tempdir().unwrap();
    let first = dirs.path().join("one");
    let second = dirs.path().join("two");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    aw_in(
        home.path(),
        &first,
        &["start", "--project", "Alpha", "--title", "A"],
    );
    aw_in(
        home.path(),
        &second,
        &["start", "--project", "Beta", "--title", "B"],
    );
    let heartbeats = home.path().join("heartbeats");
    std::fs::write(heartbeats.join("AW-0001.log"), "1000\n1100\n1200\n").unwrap();
    std::fs::write(heartbeats.join("AW-0002.log"), "1000\n1060\n").unwrap();

    let output = aw(home.path(), &["time"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);

    assert!(text.contains("Alpha  —  3m"), "{text}");
    assert!(text.contains("Beta  —  1m"), "{text}");
    assert!(text.contains("4m  total"), "{text}");

    let filtered = aw(home.path(), &["time", "--project", "alpha"]);
    let text = stdout(&filtered);
    assert!(text.contains("Alpha"), "{text}");
    assert!(!text.contains("Beta"), "{text}");
}

#[test]
fn time_merges_heartbeats_up_to_fifteen_minutes_apart_by_default() {
    let home = tempdir().unwrap();
    let started = aw(home.path(), &["start", "CB-1", "--title", "Rounding"]);
    assert!(started.status.success(), "{}", stderr(&started));
    // 500s apart: more than the old 5 minute gap, well inside the 15 minute one.
    std::fs::write(home.path().join("heartbeats/CB-1.log"), "1000\n1500\n").unwrap();

    let default = aw(home.path(), &["time"]);
    assert!(default.status.success(), "{}", stderr(&default));
    let text = stdout(&default);
    assert!(text.contains("gap 15m"), "{text}");
    assert!(text.contains("CB-1"), "{text}");
    assert!(text.contains("8m  total"), "{text}");

    let narrow = aw(home.path(), &["time", "--gap", "300"]);
    assert!(narrow.status.success(), "{}", stderr(&narrow));
    let text = stdout(&narrow);
    assert!(text.contains("No recorded time."), "{text}");
    assert!(!text.contains("CB-1"), "{text}");
}

#[test]
fn details_accumulate_and_show_as_bullets_in_time_report() {
    let home = tempdir().unwrap();
    aw(
        home.path(),
        &[
            "start",
            "CB-1",
            "--title",
            "Rounding",
            "--detail",
            "Found the bug",
        ],
    );
    let updated = aw(
        home.path(),
        &["update", "CB-1", "--detail", "Moved rounding to the total"],
    );
    assert!(updated.status.success(), "{}", stderr(&updated));
    std::fs::write(home.path().join("heartbeats/CB-1.log"), "1000\n1100\n").unwrap();

    let output = aw(home.path(), &["time", "CB-1"]);
    let text = stdout(&output);

    assert!(text.contains("• Found the bug"), "{text}");
    assert!(text.contains("• Moved rounding to the total"), "{text}");
    assert!(text.find("Found the bug").unwrap() < text.find("Moved rounding").unwrap());

    // Every new bullet is stamped, so the diary can date it. Both entry points
    // — `aw start --detail` and `aw update --detail` — have to do it.
    let stored = task_json(home.path(), "CB-1");
    assert_eq!(stored["details"][0]["text"], "Found the bug");
    assert!(stored["details"][0]["at"].is_string(), "{stored}");
    assert_eq!(stored["details"][1]["text"], "Moved rounding to the total");
    assert!(stored["details"][1]["at"].is_string(), "{stored}");
}

#[test]
fn journal_build_summarizes_through_the_configured_summarizer() {
    let home = tempdir().unwrap();
    let stubs = tempdir().unwrap();
    let started = aw(
        home.path(),
        &[
            "start",
            "CB-1",
            "--project",
            "ClinicBase",
            "--title",
            "Rounding",
            "--detail",
            "把四捨五入移到總計之後",
        ],
    );
    assert!(started.status.success(), "{}", stderr(&started));

    // AW_SUMMARIZER is a command line; `aw` appends the prompt as its last
    // argument. Standing in for the model keeps this test offline and free.
    let script = stubs.path().join("stub.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '%s' \"$1\" > \"$0.prompt\"\n\
         printf '%s' '{\"headline\":\"修好發票四捨五入\",\"mark\":\"發票\",\
         \"projects\":[{\"project\":\"ClinicBase\",\
         \"bullets\":[\"處理發票金額的計算\",\"補上迴歸測試\"]}]}'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let summarizer = format!("'{}'", script.display());
    let build = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_aw"))
            .env("AW_HOME", home.path())
            .env("AW_SUMMARIZER", &summarizer)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(args)
            .output()
            .unwrap()
    };

    let built = build(&["journal", "build"]);
    assert!(built.status.success(), "{}", stderr(&built));
    assert!(
        stdout(&built).contains("修好發票四捨五入"),
        "{}",
        stdout(&built)
    );

    // One cache file, named after the local day it summarizes.
    let cached: Vec<_> = std::fs::read_dir(home.path().join("journal"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(cached.len(), 1, "{cached:?}");
    let summary: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(home.path().join("journal").join(&cached[0])).unwrap(),
    )
    .unwrap();
    assert_eq!(summary["version"], 4);
    assert_eq!(summary["headline"], "修好發票四捨五入");
    assert_eq!(summary["mark"], "發票");
    assert_eq!(summary["projects"][0]["project"], "ClinicBase");
    // A project is up to three themes now, not the single sentence of v3.
    assert_eq!(
        summary["projects"][0]["bullets"],
        serde_json::json!(["處理發票金額的計算", "補上迴歸測試"])
    );
    assert!(summary["projects"][0].get("summary").is_none(), "{summary}");
    assert_eq!(summary["command"], summarizer);
    assert!(summary["input_hash"].is_string());

    // The prompt reached the stub as one argument, material and all.
    let prompt = std::fs::read_to_string(stubs.path().join("stub.sh.prompt")).unwrap();
    assert!(
        prompt.contains("item 0: 把四捨五入移到總計之後"),
        "{prompt}"
    );

    // A day already summarized is left alone on the next run.
    let again = build(&["journal", "build"]);
    assert!(again.status.success(), "{}", stderr(&again));
    assert_eq!(stdout(&again), "journal: nothing to build\n");

    // A summarizer that dies is a warning, not a failed command — the twice
    // daily backup that calls this must never break on a model outage.
    let broken = Command::new(env!("CARGO_BIN_EXE_aw"))
        .env("AW_HOME", home.path())
        .env("AW_SUMMARIZER", "exit 7 ")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["journal", "build", "--force"])
        .output()
        .unwrap();
    assert!(broken.status.success(), "{}", stderr(&broken));
    assert!(stdout(&broken).contains("skipped"), "{}", stdout(&broken));
}

fn task_json(home: &Path, id: &str) -> serde_json::Value {
    let path = home.join("tasks").join(format!("{id}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn add_queues_a_backlog_item_hidden_from_the_active_board() {
    let home = tempdir().unwrap();
    let workspace = tempdir().unwrap();

    let added = aw_in(
        home.path(),
        workspace.path(),
        &["add", "--project", "ClinicBase", "--title", "發票四捨五入"],
    );
    assert!(added.status.success(), "{}", stderr(&added));
    assert_eq!(stdout(&added), "Added AW-0001 to backlog\n");

    // A queued item is a wish, not work: it stays off the active board.
    let board = aw(home.path(), &[]);
    assert_eq!(stdout(&board), "ACTIVE WORK\n\nNo active work.\n");

    let backlog = aw(home.path(), &["backlog"]);
    assert!(backlog.status.success(), "{}", stderr(&backlog));
    let queued = stdout(&backlog);
    assert!(queued.contains("ClinicBase (1)"), "{queued}");
    assert!(queued.contains("○ AW-0001"), "{queued}");
    assert!(queued.contains("發票四捨五入"), "{queued}");

    let all = aw(home.path(), &["list", "--all"]);
    assert!(stdout(&all).contains("[backlog]"), "{}", stdout(&all));

    let current = aw_in(home.path(), workspace.path(), &["current", "--id-only"]);
    assert!(!current.status.success());
    assert!(
        stderr(&current).contains("no active task"),
        "{}",
        stderr(&current)
    );
}

#[test]
fn add_resolves_the_directory_from_the_project_home() {
    let home = tempdir().unwrap();
    let workspaces = tempdir().unwrap();
    let alpha = workspaces.path().join("alpha");
    let elsewhere = workspaces.path().join("elsewhere");
    std::fs::create_dir_all(&alpha).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();

    let started = aw_in(
        home.path(),
        &alpha,
        &["start", "--project", "Alpha", "--title", "First task"],
    );
    assert!(started.status.success(), "{}", stderr(&started));

    let added = aw_in(
        home.path(),
        &elsewhere,
        &["add", "--project", "alpha", "--title", "Later task"],
    );
    assert!(added.status.success(), "{}", stderr(&added));

    let queued = task_json(home.path(), "AW-0002");
    assert_eq!(
        queued["directory"],
        task_json(home.path(), "AW-0001")["directory"]
    );
    assert_eq!(queued["project"], "Alpha");
}

#[test]
fn kick_print_shows_the_launch_command_and_leaves_the_task_alone() {
    let home = tempdir().unwrap();
    let workspace = tempdir().unwrap();
    let added = aw(
        home.path(),
        &[
            "add",
            "--title",
            "試試看",
            "--project",
            "demo",
            "--dir",
            workspace.path().to_str().unwrap(),
        ],
    );
    assert!(added.status.success(), "{}", stderr(&added));

    let printed = aw(home.path(), &["kick", "AW-0001", "--print"]);
    assert!(printed.status.success(), "{}", stderr(&printed));
    let text = stdout(&printed);
    assert!(text.contains("claude --bg --settings"), "{text}");
    // The kicked session must land in the same store as the kick itself.
    assert!(text.contains("AW_HOME"), "{text}");
    assert!(text.contains(home.path().to_str().unwrap()), "{text}");
    assert!(!text.contains("--session-id"), "{text}");
    assert!(text.contains("AW-0001"), "{text}");
    assert!(text.contains("試試看"), "{text}");
    assert_eq!(task_json(home.path(), "AW-0001")["state"], "backlog");

    let codex = aw(
        home.path(),
        &["kick", "AW-0001", "--agent", "codex", "--print"],
    );
    assert!(codex.status.success(), "{}", stderr(&codex));
    let codex_text = stdout(&codex);
    assert!(codex_text.contains("codex exec"), "{codex_text}");
    // The sandbox only allows writes under -C, so the store must be opened too.
    assert!(
        codex_text.contains(&format!("--add-dir {}", home.path().display())),
        "{codex_text}"
    );

    let worktree = aw(
        home.path(),
        &[
            "kick",
            "AW-0001",
            "--agent",
            "codex",
            "--worktree",
            "--print",
        ],
    );
    assert!(!worktree.status.success());
    assert!(
        stderr(&worktree).contains("codex has no worktree flag"),
        "{}",
        stderr(&worktree)
    );

    aw(home.path(), &["start", "CB-1", "--title", "Finished work"]);
    aw(home.path(), &["done", "CB-1"]);
    let finished = aw(home.path(), &["kick", "CB-1", "--print"]);
    assert!(!finished.status.success());
    assert!(
        stderr(&finished).contains("is done"),
        "{}",
        stderr(&finished)
    );
}

#[test]
fn remove_only_deletes_backlog_items() {
    let home = tempdir().unwrap();
    let workspace = tempdir().unwrap();
    let added = aw_in(home.path(), workspace.path(), &["add", "--title", "Queued"]);
    assert!(added.status.success(), "{}", stderr(&added));

    let removed = aw(home.path(), &["remove", "AW-0001"]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert_eq!(stdout(&removed), "Removed AW-0001\n");
    assert!(!home.path().join("tasks/AW-0001.json").exists());

    let started = aw(home.path(), &["start", "CB-1", "--title", "Real work"]);
    assert!(started.status.success(), "{}", stderr(&started));
    let path = home.path().join("tasks/CB-1.json");
    let before = std::fs::read(&path).unwrap();

    let refused = aw(home.path(), &["remove", "CB-1"]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("only backlog items can be removed"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let invalid = aw(home.path(), &["remove", "../outside"]);
    assert!(!invalid.status.success());
    assert!(
        stderr(&invalid).contains("invalid task ID"),
        "{}",
        stderr(&invalid)
    );
}

#[test]
fn concurrent_agents_receive_unique_ids() {
    let home = tempdir().unwrap();
    let worktrees = tempdir().unwrap();
    let mut children = Vec::new();

    for index in 0..8 {
        let worktree = worktrees.path().join(format!("worktree-{index}"));
        std::fs::create_dir_all(&worktree).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_aw"))
            .env("AW_HOME", home.path())
            .current_dir(worktree)
            .args(["start", "--title", &format!("Task {index}")])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        children.push(child);
    }

    let mut ids = HashSet::new();
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        let id = stdout(&output)
            .trim()
            .strip_prefix("Started ")
            .unwrap()
            .to_owned();
        ids.insert(id);
    }

    assert_eq!(ids.len(), 8);
    assert!(aw(home.path(), &["list", "--all"]).status.success());
}
