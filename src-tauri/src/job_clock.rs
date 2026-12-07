//! Drives scheduled jobs and queued webhooks while the app is open.
//! The window clock does not also fire them. Closing the app stops this thread.

use crate::util::now_ms;
use crate::AppState;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Manager};

static WAKE: OnceLock<mpsc::SyncSender<()>> = OnceLock::new();

pub(crate) fn wake() {
    if let Some(sender) = WAKE.get() {
        let _ = sender.try_send(());
    }
}

pub fn spawn(app: AppHandle) {
    let (sender, receiver) = mpsc::sync_channel(1);
    if WAKE.set(sender).is_err() {
        return;
    }
    if let Some(state) = app.try_state::<AppState>() {
        let conn = crate::commands::guard(&state);
        if let Err(error) = conn.execute(
            "UPDATE chat_threads SET status='error', task_status='blocked',
                    task_next='Ronic OS closed during this assignment. Review the chat before continuing.'
             WHERE status='running' AND id GLOB 'assignment_*'",
            [],
        ) {
            crate::util::ipc_push(&state.ipc, &format!("Could not recover interrupted assignments: {error}"));
        }
    }
    std::thread::spawn(move || {
        let _ = receiver.recv_timeout(Duration::from_secs(5));
        loop {
            if !tick(&app) {
                let _ = receiver.recv_timeout(Duration::from_secs(20));
            }
        }
    });
}

fn tick(app: &AppHandle) -> bool {
    let Some(state) = app.try_state::<AppState>() else {
        return false;
    };
    if !state.unlocked.load(Ordering::SeqCst) {
        return false;
    }
    let picked = {
        let conn = state.conn.lock().unwrap_or_else(|poison| poison.into_inner());
        pick_due(&conn)
    };
    if crate::agent::turn_busy() {
        if let Some(picked) = picked {
            let conn = crate::commands::guard(&state);
            note_skipped(&conn, &picked);
        }
        return false;
    }
    match picked {
        Some(Due::Routine(id)) => run_routine(&state, &id),
        Some(Due::Workflow(id)) => run_workflow(&state, &id),
        None => {}
    }
    let assignment = crate::chief_delegation::run_next_assignment(&state);
    run_next_webhook(&state) || assignment
}

fn next_webhook(conn: &Connection) -> rusqlite::Result<Option<(String, String)>> {
    conn.query_row(
        "SELECT run.id, run.workflow_id FROM workflow_runs run JOIN workflows flow ON flow.id=run.workflow_id
         WHERE run.status='queued' AND run.trigger_kind='webhook' AND flow.schedule_enabled=1
           AND flow.current_status NOT IN ('running','paused_editable','interrupted')
           AND EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(flow.triggers_json) THEN flow.triggers_json ELSE '[]' END) WHERE value='webhook')
         ORDER BY run.rowid LIMIT 1",
        [], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()
}

fn run_next_webhook(state: &AppState) -> bool {
    if crate::agent::turn_busy() {
        return false;
    }
    let Ok(Some((run_id, workflow_id))) = next_webhook(&crate::commands::guard(state)) else {
        return false;
    };
    match crate::commands::run_saved_workflow(state, &workflow_id, "webhook", Some(&run_id)) {
        Ok(_) => true,
        Err(error) if matches!(error.0.as_str(), crate::commands::WORKFLOW_BUSY | crate::commands::WORKFLOW_AUTOMATION_UNAVAILABLE) => false,
        Err(error) => {
            let conn = crate::commands::guard(state);
            let saved = conn.execute(
                "UPDATE workflow_runs SET status='error', error=?1, finished_at=?2 WHERE id=?3 AND status='queued'",
                params![error.0, now_ms(), run_id],
            );
            if matches!(saved, Ok(1)) {
                let _ = crate::commands::trim_workflow_history(&conn, &workflow_id);
            }
            saved.is_ok()
        }
    }
}

enum Due {
    Routine(String),
    Workflow(String),
}

fn pick_due(conn: &Connection) -> Option<Due> {
    let now = now_ms();
    let mut routine_stmt = conn
        .prepare("SELECT id, routine_schedule, routine_armed_at, routine_fired_at, updated_at FROM chat_threads WHERE routine_schedule != '' AND status != 'paused' ORDER BY updated_at")
        .ok()?;
    let routines = routine_stmt
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?, row.get::<_, i64>(3)?, row.get::<_, i64>(4)?)))
        .ok()?
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()?;
    drop(routine_stmt);
    for (id, schedule, mut armed, fired, updated) in routines {
        if armed == 0 {
            armed = if updated > 0 { updated } else { now };
            let _ = conn.execute("UPDATE chat_threads SET routine_armed_at=?1 WHERE id=?2 AND routine_armed_at=0", params![armed, id]);
        }
        if crate::coworker::normalize_schedule(&schedule).is_some_and(|normalized| crate::coworker::due(&normalized, armed, fired, now)) {
            return Some(Due::Routine(id));
        }
    }
    let mut workflow_stmt = conn
        .prepare("SELECT id, triggers_json, armed_at, last_fired_at, updated_at, current_status FROM workflows WHERE schedule_enabled=1")
        .ok()?;
    let workflows = workflow_stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
            ))
        })
        .ok()?
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()?;
    drop(workflow_stmt);
    for (id, triggers_json, mut armed, fired, updated, status) in workflows {
        if crate::commands::workflow_blocks_automation(&status) {
            continue;
        }
        let triggers: Vec<String> = serde_json::from_str(&triggers_json).unwrap_or_default();
        if triggers.is_empty() {
            continue;
        }
        if armed == 0 {
            armed = if updated > 0 { updated } else { now };
            let _ = conn.execute("UPDATE workflows SET armed_at=?1 WHERE id=?2 AND armed_at=0", params![armed, id]);
        }
        if triggers.iter().any(|trigger| crate::coworker::normalize_schedule(trigger).is_some_and(|normalized| crate::coworker::due(&normalized, armed, fired, now))) {
            return Some(Due::Workflow(id));
        }
    }
    None
}

fn run_routine(state: &AppState, thread_id: &str) {
    let secrets = state.secrets.lock().unwrap_or_else(|poison| poison.into_inner()).clone();
    let (prompt, model) = {
        let conn = state.conn.lock().unwrap_or_else(|poison| poison.into_inner());
        let prompt = crate::bots::routine_prompt(&conn, thread_id).unwrap_or_default();
        let (bot, override_provider): (String, Option<String>) = conn
            .query_row(
                "SELECT bot_profile_id, active_model_override_id FROM chat_threads WHERE id=?1",
                params![thread_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap_or_default();
        let model = override_provider
            .as_deref()
            .map(|pid| crate::agent::thread_model_for(&conn, thread_id, pid))
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| crate::agent::claimed_model(&conn, &bot));
        (prompt, model)
    };
    if prompt.trim().is_empty() {
        mark_routine(&state, thread_id);
        return;
    }
    note_if_late(&state, thread_id, &schedule_of(state, thread_id));
    let model = if model.is_empty() { None } else { Some(model) };
    let _pin = crate::agent::pin_thread(thread_id);
    let result = crate::agent::dispatch(state, &prompt, &secrets, None, model.as_deref(), None, &[], None, None, None, None);
    drop(_pin);
    if result.as_ref().err().is_some_and(|error| error.0.to_ascii_lowercase().contains("still answering")) {
        return;
    }
    // Terminal failures advance the slot too; otherwise a broken routine runs
    // every 20 seconds forever. Busy-turn contention stays eligible.
    mark_routine(state, thread_id);
}

fn mark_routine(state: &AppState, thread_id: &str) {
    let conn = state.conn.lock().unwrap_or_else(|poison| poison.into_inner());
    let _ = conn.execute("UPDATE chat_threads SET routine_fired_at=?1 WHERE id=?2", params![now_ms(), thread_id]);
    retire_once_routine(&conn, thread_id);
}

fn schedule_of(state: &AppState, thread_id: &str) -> (String, i64, i64) {
    let conn = state.conn.lock().unwrap_or_else(|poison| poison.into_inner());
    conn.query_row(
        "SELECT routine_schedule, routine_armed_at, routine_fired_at FROM chat_threads WHERE id=?1",
        params![thread_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap_or_default()
}

fn note_if_late(state: &AppState, thread_id: &str, schedule: &(String, i64, i64)) {
    let Some(normalized) = crate::coworker::normalize_schedule(&schedule.0) else { return };
    let late = crate::coworker::lateness(&normalized, schedule.1, schedule.2, now_ms());
    if late < 120_000 {
        return;
    }
    let conn = state.conn.lock().unwrap_or_else(|poison| poison.into_inner());
    let _ = crate::db::insert_step_in(
        &conn,
        thread_id,
        "schedule",
        "system",
        "clock",
        "This schedule was due earlier. It runs once.",
        "message",
        &json!({}),
        0,
    );
}

/// One notice per half hour. A busy chat used to swallow the due job with no trace.
fn note_skipped(conn: &Connection, due: &Due) {
    let (id, text, workflow) = match due {
        Due::Routine(id) => (id.clone(), "This schedule is due, but another chat is still answering. It will run once that chat is free.", false),
        Due::Workflow(id) => (id.clone(), "This workflow is due, but a chat is still answering. It will run once that chat is free.", true),
    };
    let key = format!("job_skip:{id}");
    let now = now_ms();
    if let Ok(Some(prev)) = crate::db::kv_get(conn, &key) {
        if let Ok(prev) = prev.parse::<i64>() {
            if now.saturating_sub(prev) < 30 * 60_000 {
                return;
            }
        }
    }
    let _ = crate::db::kv_set(conn, &key, &now.to_string());
    if workflow {
        let run_id = crate::util::nid("wfr");
        let _ = conn.execute(
            "INSERT INTO workflow_runs (id, workflow_id, trigger_kind, status, error, nodes_json, checkpoint_json, started_at, finished_at) VALUES (?1,?2,'schedule','skipped',?3,'[]','{}',?4,?4)",
            params![run_id, id, text, now],
        );
    } else {
        let _ = crate::db::insert_step_in(&conn, &id, "schedule", "system", "clock", text, "message", &json!({}), 0);
    }
}

fn retire_once_routine(conn: &Connection, thread_id: &str) {
    let schedule: String = conn
        .query_row("SELECT routine_schedule FROM chat_threads WHERE id=?1", params![thread_id], |row| row.get(0))
        .unwrap_or_default();
    let once = crate::coworker::normalize_schedule(&schedule).is_some_and(|normalized| normalized.starts_with("once "));
    if !once {
        return;
    }
    let group_id: String = conn
        .query_row("SELECT group_id FROM chat_threads WHERE id=?1", params![thread_id], |row| row.get(0))
        .unwrap_or_default();
    let _ = conn.execute("UPDATE chat_threads SET routine_schedule='' WHERE id=?1", params![thread_id]);
    if !group_id.is_empty() {
        let _ = conn.execute("UPDATE bot_groups SET routine_schedule='' WHERE id=?1", params![group_id]);
    }
}

fn retire_once_workflow(conn: &Connection, id: &str, attempted_at: i64) {
    let (raw, armed, fired): (String, i64, i64) = conn
        .query_row("SELECT triggers_json, armed_at, last_fired_at FROM workflows WHERE id=?1", params![id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap_or_default();
    let triggers: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
    // Only the one-shot that this tick is consuming. A later one-shot stays.
    let kept: Vec<String> = triggers
        .iter()
        .filter(|trigger| match crate::coworker::normalize_schedule(trigger) {
            Some(normalized) if normalized.starts_with("once ") && crate::coworker::due(&normalized, armed, fired, attempted_at) => false,
            _ => true,
        })
        .cloned()
        .collect();
    if kept.len() == triggers.len() {
        return;
    }
    let enabled = if kept.iter().any(|trigger| crate::coworker::normalize_schedule(trigger).is_some()) { 1 } else { 0 };
    let _ = conn.execute(
        "UPDATE workflows SET triggers_json=?1, schedule_enabled=?2 WHERE id=?3",
        params![serde_json::to_string(&kept).unwrap_or_else(|_| "[]".into()), enabled, id],
    );
}

fn run_workflow(state: &AppState, id: &str) {
    let attempted_at = now_ms();
    let result = crate::commands::run_saved_workflow(state, id, "scheduled", None);
    if result.as_ref().err().is_some_and(|error| {
        let text = error.0.to_ascii_lowercase();
        text.contains("already in progress") || text.contains("still answering") || text == crate::commands::WORKFLOW_AUTOMATION_UNAVAILABLE
    }) {
        return;
    }
    let conn = state.conn.lock().unwrap_or_else(|poison| poison.into_inner());
    retire_once_workflow(&conn, id, attempted_at);
    let _ = conn.execute("UPDATE workflows SET last_fired_at=?1 WHERE id=?2 AND armed_at <= ?1", params![attempted_at, id]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_queue_is_fifo_and_keeps_waiting_runs_out_of_history_pruning() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::migrate(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO workflows (id,name,yaml_source,nodes_json,triggers_json,current_status,updated_at) VALUES
                ('paused','Paused','','[]','[\"webhook\"]','paused_editable',1),
                ('ready','Ready','','[]','[\"webhook\"]','idle',1);
             INSERT INTO workflow_runs (id,workflow_id,trigger_kind,status,started_at) VALUES
                ('first','paused','webhook','queued',100),
                ('second','ready','webhook','queued',99),
                ('third','ready','webhook','queued',98);
             WITH RECURSIVE n(value) AS (VALUES(1) UNION ALL SELECT value + 1 FROM n WHERE value < 25)
             INSERT INTO workflow_runs (id,workflow_id,trigger_kind,status,started_at) SELECT 'history_' || value,'ready','webhook','completed',1000 + value FROM n;",
        ).unwrap();
        assert_eq!(crate::commands::trim_workflow_history(&conn, "ready").unwrap(), 5);
        assert_eq!(next_webhook(&conn).unwrap(), Some(("second".into(), "ready".into())));
        conn.execute("UPDATE workflows SET current_status='idle' WHERE id='paused'", []).unwrap();
        assert_eq!(next_webhook(&conn).unwrap(), Some(("first".into(), "paused".into())));
        conn.execute("UPDATE workflow_runs SET status='running' WHERE id='first'", []).unwrap();
        conn.execute("UPDATE workflow_runs SET status='completed' WHERE id='second'", []).unwrap();
        assert_eq!(next_webhook(&conn).unwrap(), Some(("third".into(), "ready".into())));
    }

    #[test]
    fn paused_routines_and_disabled_workflows_do_not_fire() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO bot_profiles (id,handle,display_name,avatar,soul_markdown,primary_account_id,long_context_account_id,fallback_account_id,created_at) VALUES ('bot_1','@bot','Bot','','','prov_ollama','','',1)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO chat_threads (id,bot_profile_id,title,status,updated_at,routine_schedule,routine_armed_at) VALUES ('thread_1','bot_1','Routine','paused',1,'every 1m',1)",
            [],
        ).unwrap();
        let nodes = "[{\"id\":\"node_1\",\"name\":\"Step\",\"kind\":\"llm_reasoning\",\"botProfile\":\"\",\"model\":\"\",\"prompt\":\"test\",\"status\":\"pending\",\"latencyMs\":0}]";
        conn.execute(
            "INSERT INTO workflows (id,name,yaml_source,nodes_json,triggers_json,current_status,checkpoint_json,updated_at,armed_at,schedule_enabled) VALUES ('wf_1','Workflow','',?1,'[\"every 1m\"]','idle','{}',1,1,0)",
            params![nodes],
        ).unwrap();
        assert!(pick_due(&conn).is_none());
        conn.execute("UPDATE workflows SET schedule_enabled=1 WHERE id='wf_1'", []).unwrap();
        assert!(matches!(pick_due(&conn), Some(Due::Workflow(id)) if id == "wf_1"));
        conn.execute("UPDATE chat_threads SET status='idle' WHERE id='thread_1'", []).unwrap();
        conn.execute("UPDATE workflows SET schedule_enabled=0 WHERE id='wf_1'", []).unwrap();
        assert!(matches!(pick_due(&conn), Some(Due::Routine(id)) if id == "thread_1"));
    }

    #[test]
    fn a_busy_skip_is_noted_once_and_a_one_shot_retires() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO bot_profiles (id,handle,display_name,avatar,soul_markdown,primary_account_id,long_context_account_id,fallback_account_id,created_at) VALUES ('bot_1','@bot','Bot','','','prov_ollama','','',1)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO chat_threads (id,bot_profile_id,title,status,updated_at,routine_schedule,routine_armed_at) VALUES ('thread_1','bot_1','Routine','idle',1,'once 30m',1)",
            [],
        ).unwrap();
        let nodes = "[{\"id\":\"node_1\",\"name\":\"Step\",\"kind\":\"llm_reasoning\",\"botProfile\":\"\",\"model\":\"\",\"prompt\":\"test\",\"status\":\"pending\",\"latencyMs\":0}]";
        conn.execute(
            "INSERT INTO workflows (id,name,yaml_source,nodes_json,triggers_json,current_status,checkpoint_json,updated_at,armed_at,schedule_enabled) VALUES ('wf_1','Workflow','',?1,'[\"once 2h\"]','idle','{}',1,1,1)",
            params![nodes],
        ).unwrap();
        note_skipped(&conn, &Due::Routine("thread_1".into()));
        note_skipped(&conn, &Due::Routine("thread_1".into()));
        let notes: i64 = conn.query_row("SELECT COUNT(*) FROM execution_steps WHERE thread_id='thread_1' AND role='system'", [], |row| row.get(0)).unwrap();
        assert_eq!(notes, 1);
        note_skipped(&conn, &Due::Workflow("wf_1".into()));
        note_skipped(&conn, &Due::Workflow("wf_1".into()));
        let skips: i64 = conn.query_row("SELECT COUNT(*) FROM workflow_runs WHERE workflow_id='wf_1' AND status='skipped'", [], |row| row.get(0)).unwrap();
        assert_eq!(skips, 1);
        retire_once_routine(&conn, "thread_1");
        let schedule: String = conn.query_row("SELECT routine_schedule FROM chat_threads WHERE id='thread_1'", [], |row| row.get(0)).unwrap();
        assert!(schedule.is_empty());
        retire_once_workflow(&conn, "wf_1", now_ms());
        let enabled: i64 = conn.query_row("SELECT schedule_enabled FROM workflows WHERE id='wf_1'", [], |row| row.get(0)).unwrap();
        let triggers: String = conn.query_row("SELECT triggers_json FROM workflows WHERE id='wf_1'", [], |row| row.get(0)).unwrap();
        assert_eq!(enabled, 0);
        assert_eq!(triggers, "[]");
        let armed = crate::util::now_ms();
        conn.execute(
            "UPDATE workflows SET triggers_json=?1, armed_at=?2, last_fired_at=0, schedule_enabled=1 WHERE id='wf_1'",
            params!["[\"daily 08:00\",\"once 30m\"]", armed],
        ).unwrap();
        retire_once_workflow(&conn, "wf_1", armed);
        let kept: String = conn.query_row("SELECT triggers_json FROM workflows WHERE id='wf_1'", [], |row| row.get(0)).unwrap();
        assert!(kept.contains("daily 08:00"), "{kept}");
        assert!(kept.contains("once 30m"), "{kept}");
        conn.execute(
            "UPDATE workflows SET triggers_json=?1 WHERE id='wf_1'",
            params!["[\"once 15m\",\"once 30m\"]"],
        ).unwrap();
        retire_once_workflow(&conn, "wf_1", armed + 15 * 60_000);
        let kept: String = conn.query_row("SELECT triggers_json FROM workflows WHERE id='wf_1'", [], |row| row.get(0)).unwrap();
        assert_eq!(kept, "[\"once 30m\"]");
    }
}
