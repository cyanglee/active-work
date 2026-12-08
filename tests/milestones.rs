use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

use active_work::Store;
use active_work::milestones::{Milestone, MilestoneStage, load_milestone};
use active_work::serve;
use serde_json::Value;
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

fn aw_stdin(home: &Path, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_aw"))
        .env("AW_HOME", home)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

#[test]
fn milestone_cli_full_lifecycle() {
    let home = tempdir().unwrap();

    // Init
    let out = aw(
        home.path(),
        &[
            "milestone",
            "init",
            "--id",
            "cb-launch",
            "--project",
            "clinicbase",
            "--title",
            "診所正式上線",
            "--endgame",
            "所有個案與課表匯入完成且試跑零誤差",
            "--due",
            "2026-12-18",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("cb-launch"));

    // Duplicate init fails
    let dup = aw(
        home.path(),
        &[
            "milestone",
            "init",
            "--id",
            "cb-launch",
            "--project",
            "clinicbase",
            "--title",
            "dup",
            "--endgame",
            "dup",
        ],
    );
    assert!(!dup.status.success());

    // Invalid due date fails
    let bad_due = aw(
        home.path(),
        &[
            "milestone",
            "init",
            "--id",
            "bad-due",
            "--project",
            "clinicbase",
            "--title",
            "Bad due",
            "--endgame",
            "none",
            "--due",
            "2026/12/18",
        ],
    );
    assert!(!bad_due.status.success());

    // Add items with dependencies and checks
    let add1 = aw(
        home.path(),
        &[
            "milestone",
            "item",
            "add",
            "cb-launch",
            "--id",
            "tpl",
            "--title",
            "匯入範本定稿",
            "--stage",
            "done",
            "--check",
            "場地費分頁完成",
            "--check",
            "民國年驗證通過",
        ],
    );
    assert!(add1.status.success(), "{}", stderr(&add1));

    let add2 = aw(
        home.path(),
        &[
            "milestone",
            "item",
            "add",
            "cb-launch",
            "--id",
            "importer",
            "--title",
            "Importer 對齊範本",
            "--depends-on",
            "tpl",
            "--check",
            "支援場地費",
            "--check",
            "PR 合併進 main",
        ],
    );
    assert!(add2.status.success(), "{}", stderr(&add2));

    // Unknown depends-on rejected
    let bad_dep = aw(
        home.path(),
        &[
            "milestone",
            "item",
            "add",
            "cb-launch",
            "--id",
            "broken",
            "--title",
            "Broken",
            "--depends-on",
            "nonexistent",
        ],
    );
    assert!(!bad_dep.status.success());
    assert!(stderr(&bad_dep).contains("unknown item"));

    // Stage transition
    let st = aw(
        home.path(),
        &["milestone", "stage", "cb-launch", "importer", "verify"],
    );
    assert!(st.status.success(), "{}", stderr(&st));

    // Check 1-based toggle & undo
    let ck0 = aw(
        home.path(),
        &["milestone", "check", "cb-launch", "importer", "0"],
    );
    assert!(!ck0.status.success());

    let ck1 = aw(
        home.path(),
        &["milestone", "check", "cb-launch", "importer", "1"],
    );
    assert!(ck1.status.success(), "{}", stderr(&ck1));

    let show_json = aw(home.path(), &["milestone", "show", "cb-launch", "--json"]);
    assert!(show_json.status.success(), "{}", stderr(&show_json));
    let m: Milestone = serde_json::from_str(&stdout(&show_json)).unwrap();
    let importer = m.items.iter().find(|i| i.id == "importer").unwrap();
    assert_eq!(importer.stage, MilestoneStage::Verify);
    assert!(importer.checks[0].done);
    assert!(!importer.checks[1].done);

    let undo = aw(
        home.path(),
        &["milestone", "check", "cb-launch", "importer", "1", "--undo"],
    );
    assert!(undo.status.success(), "{}", stderr(&undo));
    let store = Store::new(home.path());
    let m = load_milestone(&store, "cb-launch").unwrap();
    assert!(!m.items[1].checks[0].done);

    // Replace checks via `--set` (multi-arg)
    let set_checks = aw(
        home.path(),
        &[
            "milestone",
            "checks",
            "cb-launch",
            "importer",
            "--set",
            "完成 dry run 零錯誤",
            "RSpec 全過",
            "PR 合併",
        ],
    );
    assert!(set_checks.status.success(), "{}", stderr(&set_checks));
    let m = load_milestone(&store, "cb-launch").unwrap();
    assert_eq!(m.items[1].checks.len(), 3);
    assert!(m.items[1].checks.iter().all(|c| !c.done));

    // Link & unlink AW task
    let link = aw(
        home.path(),
        &["milestone", "link", "cb-launch", "importer", "AW-0492"],
    );
    assert!(link.status.success(), "{}", stderr(&link));
    let link_dup = aw(
        home.path(),
        &["milestone", "link", "cb-launch", "importer", "AW-0492"],
    );
    assert!(link_dup.status.success());
    let m = load_milestone(&store, "cb-launch").unwrap();
    assert_eq!(m.items[1].aw_ids, vec!["AW-0492"]);

    let unlink = aw(
        home.path(),
        &[
            "milestone",
            "link",
            "cb-launch",
            "importer",
            "AW-0492",
            "--unlink",
        ],
    );
    assert!(unlink.status.success(), "{}", stderr(&unlink));
    let m = load_milestone(&store, "cb-launch").unwrap();
    assert!(m.items[1].aw_ids.is_empty());

    // Wait reason & clear
    let wait = aw(
        home.path(),
        &[
            "milestone",
            "wait",
            "cb-launch",
            "importer",
            "--reason",
            "等窗口確認",
        ],
    );
    assert!(wait.status.success(), "{}", stderr(&wait));
    let m = load_milestone(&store, "cb-launch").unwrap();
    assert_eq!(m.items[1].external_wait.as_deref(), Some("等窗口確認"));

    let clear = aw(
        home.path(),
        &["milestone", "wait", "cb-launch", "importer", "--clear"],
    );
    assert!(clear.status.success(), "{}", stderr(&clear));
    let m = load_milestone(&store, "cb-launch").unwrap();
    assert_eq!(m.items[1].external_wait, None);

    // List with project filter and --json
    let list_ok = aw(
        home.path(),
        &["milestone", "list", "--project", "CLINICBASE", "--json"],
    );
    assert!(list_ok.status.success(), "{}", stderr(&list_ok));
    let listed: Vec<Milestone> = serde_json::from_str(&stdout(&list_ok)).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "cb-launch");

    let list_other = aw(
        home.path(),
        &["milestone", "list", "--project", "daybook", "--json"],
    );
    assert!(list_other.status.success());
    let empty: Vec<Milestone> = serde_json::from_str(&stdout(&list_other)).unwrap();
    assert!(empty.is_empty());

    // Delete
    let del = aw(home.path(), &["milestone", "delete", "cb-launch"]);
    assert!(del.status.success(), "{}", stderr(&del));
    assert!(!home.path().join("milestones/cb-launch.json").exists());
}

#[test]
fn milestone_sync_validates_dag_and_supports_file_and_stdin() {
    let home = tempdir().unwrap();

    // Cyclic DAG must be rejected
    let cyclic = r#"{
        "id": "cyclic-ms",
        "project": "demo",
        "title": "Cyclic",
        "endgame": "Never",
        "items": [
            { "id": "a", "title": "A", "stage": "queued", "checks": [], "depends_on": ["b"], "aw_ids": [] },
            { "id": "b", "title": "B", "stage": "queued", "checks": [], "depends_on": ["a"], "aw_ids": [] }
        ]
    }"#;
    let out = aw_stdin(home.path(), &["milestone", "sync", "-"], cyclic);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("cycle"),
        "expected cycle error, got: {}",
        stderr(&out)
    );

    // Valid DAG via stdin
    let valid = r#"{
        "id": "demo-ms",
        "project": "demo",
        "title": "Demo Launch",
        "endgame": "Live on prod",
        "due_date": "2026-12-30",
        "items": [
            { "id": "a", "title": "Step A", "stage": "done", "checks": [{"text": "A done", "done": true}], "depends_on": [], "aw_ids": [] },
            { "id": "b", "title": "Step B", "stage": "queued", "checks": [{"text": "B done", "done": false}], "depends_on": ["a"], "aw_ids": [] }
        ]
    }"#;
    let out = aw_stdin(home.path(), &["milestone", "sync", "-"], valid);
    assert!(out.status.success(), "{}", stderr(&out));

    // Upsert from file path
    let file_path = home.path().join("upsert.json");
    fs::write(
        &file_path,
        valid.replace("Demo Launch", "Demo Launch Updated"),
    )
    .unwrap();
    let out = aw(
        home.path(),
        &["milestone", "sync", file_path.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", stderr(&out));

    let store = Store::new(home.path());
    let loaded = load_milestone(&store, "demo-ms").unwrap();
    assert_eq!(loaded.title, "Demo Launch Updated");
    assert_eq!(loaded.items.len(), 2);
}

#[test]
fn milestone_kick_print_injects_endgame_and_remaining_checks() {
    let home = tempdir().unwrap();

    let payload = r#"{
        "id": "kick-ms",
        "project": "clinicbase",
        "title": "一粒麥子上線",
        "endgame": "治療師完成 3 天實單試跑且對帳零誤差",
        "items": [
            {
                "id": "dryrun",
                "title": "Staging 匯入 dry run",
                "stage": "queued",
                "checks": [
                    { "text": "已取得試算表", "done": true },
                    { "text": "清空匯入檢查紅字錯誤", "done": false },
                    { "text": "確認重跑冪等性", "done": false }
                ],
                "depends_on": [],
                "aw_ids": []
            }
        ]
    }"#;
    let synced = aw_stdin(home.path(), &["milestone", "sync", "-"], payload);
    assert!(synced.status.success(), "{}", stderr(&synced));

    let kicked = aw(
        home.path(),
        &["milestone", "kick", "kick-ms", "dryrun", "--print"],
    );
    assert!(kicked.status.success(), "{}", stderr(&kicked));
    let out = stdout(&kicked);
    assert!(out.contains("治療師完成 3 天實單試跑且對帳零誤差"), "{out}");
    assert!(out.contains("Staging 匯入 dry run"), "{out}");
    assert!(out.contains("清空匯入檢查紅字錯誤"), "{out}");
    assert!(out.contains("確認重跑冪等性"), "{out}");
    assert!(!out.contains("已取得試算表"), "done check should be omitted: {out}");
    assert!(out.contains("aw milestone check kick-ms dryrun"), "{out}");

    // Dry run (--print) must not leave orphan backlog tasks or mutate stage.
    let store = Store::new(home.path());
    assert!(store.list().unwrap().is_empty());
    let m = load_milestone(&store, "kick-ms").unwrap();
    assert_eq!(m.items[0].stage, MilestoneStage::Queued);
}

#[test]
fn backup_includes_milestones_directory() {
    let home = tempdir().unwrap();

    let init = aw(
        home.path(),
        &[
            "milestone",
            "init",
            "--id",
            "ms-bak",
            "--project",
            "demo",
            "--title",
            "Backup test",
            "--endgame",
            "Committed to backup repo",
        ],
    );
    assert!(init.status.success(), "{}", stderr(&init));

    let backup = aw(home.path(), &["backup"]);
    assert!(backup.status.success(), "{}", stderr(&backup));

    let gitignore = fs::read_to_string(home.path().join(".gitignore")).unwrap();
    assert!(gitignore.contains("!milestones/*.json"));

    let ls_files = Command::new("git")
        .current_dir(home.path())
        .args(["ls-files", "milestones/ms-bak.json"])
        .output()
        .unwrap();
    assert!(ls_files.status.success());
    assert_eq!(
        String::from_utf8_lossy(&ls_files.stdout).trim(),
        "milestones/ms-bak.json"
    );
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn http_request(port: u16, method: &str, path: &str, headers: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, resp_body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    (status, resp_body.to_owned())
}

#[test]
fn serve_milestones_endpoints_and_persistence() {
    let home = tempdir().unwrap();

    // Start a real AW task so /milestones.json joins it
    let started = aw(
        home.path(),
        &[
            "start",
            "AW-0100",
            "--project",
            "clinicbase",
            "--title",
            "Importer PR",
            "--summary",
            "Commits ready locally",
            "--next",
            "Push and open PR",
            "--ask",
            "要不要直接 push？",
        ],
    );
    assert!(started.status.success(), "{}", stderr(&started));

    let ms_json = r#"{
        "id": "cb-api-test",
        "project": "clinicbase",
        "title": "API 整合測試",
        "endgame": "HTTP API 讀寫皆正常持久化",
        "due_date": "2026-12-20",
        "items": [
            {
                "id": "item-1",
                "title": "驗證 API",
                "stage": "build",
                "checks": [
                    { "text": "GET /milestones.json 正常", "done": false },
                    { "text": "POST stage/check 持久化", "done": false }
                ],
                "depends_on": [],
                "aw_ids": ["AW-0100"]
            }
        ]
    }"#;
    let synced = aw_stdin(home.path(), &["milestone", "sync", "-"], ms_json);
    assert!(synced.status.success(), "{}", stderr(&synced));

    let port = free_port();
    let store = Store::new(home.path());
    let server_store = store.clone();
    thread::spawn(move || {
        let _ = serve::run(&server_store, port);
    });

    // Wait briefly for server bind
    for _ in 0..30 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    // GET /milestones HTML
    let (status, html) = http_request(port, "GET", "/milestones", "", "");
    assert_eq!(status, 200);
    assert!(html.contains("<!doctype html>") || html.contains("<!DOCTYPE html>"));

    // GET /milestones.json
    let (status, body) = http_request(port, "GET", "/milestones.json", "", "");
    assert_eq!(status, 200, "{body}");
    let payload: Value = serde_json::from_str(&body).unwrap();
    assert!(payload["generated_at"].as_str().is_some());
    assert_eq!(payload["milestones"].as_array().unwrap().len(), 1);
    assert_eq!(payload["aw_tasks"]["AW-0100"]["ask"], "要不要直接 push？");
    assert_eq!(payload["aw_tasks"]["AW-0100"]["state"], "working");

    // POST without X-AW or application/json -> 403
    let (status, _) = http_request(
        port,
        "POST",
        "/api/milestones/cb-api-test/items/item-1/stage",
        "Content-Type: text/plain\r\n",
        r#"{"stage":"verify"}"#,
    );
    assert_eq!(status, 403);

    // POST stage with X-AW: 1 -> 200 and persists
    let (status, body) = http_request(
        port,
        "POST",
        "/api/milestones/cb-api-test/items/item-1/stage",
        "X-AW: 1\r\nContent-Type: application/json\r\n",
        r#"{"stage":"verify"}"#,
    );
    assert_eq!(status, 200, "{body}");
    let updated: Milestone = serde_json::from_str(&body).unwrap();
    assert_eq!(updated.items[0].stage, MilestoneStage::Verify);

    // POST check (0-based index) -> 200 and persists
    let (status, body) = http_request(
        port,
        "POST",
        "/api/milestones/cb-api-test/items/item-1/check",
        "X-AW: 1\r\nContent-Type: application/json\r\n",
        r#"{"index":0,"done":true}"#,
    );
    assert_eq!(status, 200, "{body}");
    let updated: Milestone = serde_json::from_str(&body).unwrap();
    assert!(updated.items[0].checks[0].done);
    assert!(!updated.items[0].checks[1].done);

    // Verify persisted on disk
    let persisted = load_milestone(&store, "cb-api-test").unwrap();
    assert_eq!(persisted.items[0].stage, MilestoneStage::Verify);
    assert!(persisted.items[0].checks[0].done);
}
