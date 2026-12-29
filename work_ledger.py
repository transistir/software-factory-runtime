#!/usr/bin/env python3
"""P2: transactional work ledger — projects/tasks/lanes/attempts, leases, reboot recovery.
SQLite (WAL) + JSON export. States: queued→running→review→done|failed|quarantine."""
import sqlite3, os, json, time, argparse

DB = os.path.expanduser("~/dev/factory/state/work-ledger.db")
SCHEMA = """
CREATE TABLE IF NOT EXISTS lanes(
  name TEXT PRIMARY KEY, worktree TEXT, lease_until REAL DEFAULT 0, task_id TEXT);
CREATE TABLE IF NOT EXISTS tasks(
  id INTEGER PRIMARY KEY AUTOINCREMENT, project TEXT, title TEXT,
  state TEXT DEFAULT 'queued', lane TEXT, attempt INT DEFAULT 0,
  updated_at REAL, note TEXT DEFAULT '');
"""
def conn():
    os.makedirs(os.path.dirname(DB), exist_ok=True)
    c = sqlite3.connect(DB, timeout=10)
    c.execute("PRAGMA journal_mode=WAL")
    c.executescript(SCHEMA)
    return c

def add_task(project, title):
    c = conn(); now = time.time()
    cur = c.execute("INSERT INTO tasks(project,title,state,updated_at) VALUES(?,?, 'queued',?)",
                    (project, title, now))
    c.commit(); tid = cur.lastrowid; c.close(); return tid

def claim(task_id, lane, lease_s=3600):
    c = conn(); now = time.time()
    t = c.execute("SELECT state FROM tasks WHERE id=?", (task_id,)).fetchone()
    if not t or t[0] not in ("queued", "running"):
        c.close(); return False, f"state={t[0] if t else 'missing'}"
    l = c.execute("SELECT lease_until, task_id FROM lanes WHERE name=?", (lane,)).fetchone()
    if l and l[0] > now and l[1] != task_id:
        c.close(); return False, "lane-leased"
    c.execute("INSERT OR REPLACE INTO lanes(name,worktree,lease_until,task_id) VALUES(?,?,?,?)",
              (lane, f"~/dev/factory/lanes/{lane}", now + lease_s, task_id))
    c.execute("UPDATE tasks SET state='running', lane=?, attempt=attempt+1, updated_at=? WHERE id=?",
              (lane, now, task_id))
    c.commit(); c.close(); return True, "claimed"

def advance(task_id, state, note=""):
    assert state in ("queued","running","review","done","failed","quarantine")
    c = conn()
    c.execute("UPDATE tasks SET state=?, note=?, updated_at=? WHERE id=?", (state, note, time.time(), task_id))
    if state in ("done","failed","quarantine"):
        c.execute("UPDATE lanes SET task_id=NULL, lease_until=0 WHERE task_id=?", (task_id,))
    c.commit(); c.close()

def recover():
    """@reboot: lanes with expired leases whose task isn't terminal → back to queued."""
    c = conn(); now = time.time()
    rows = c.execute("""SELECT t.id, t.state, l.name FROM tasks t
        JOIN lanes l ON l.task_id=t.id
        WHERE t.state IN ('running','review') AND l.lease_until < ?""", (now,)).fetchall()
    for tid, st, lane in rows:
        c.execute("UPDATE tasks SET state='queued', note='recovered: stale lease', updated_at=? WHERE id=?", (now, tid))
        c.execute("UPDATE lanes SET task_id=NULL, lease_until=0 WHERE name=?", (lane,))
    c.commit(); n = len(rows); c.close(); return n

def export_json():
    c = conn()
    tasks = [dict(zip(("id","project","title","state","lane","attempt","updated_at","note"), r))
             for r in c.execute("SELECT * FROM tasks")]
    lanes = [dict(zip(("name","worktree","lease_until","task_id"), r))
             for r in c.execute("SELECT * FROM lanes")]
    c.close()
    return {"tasks": tasks, "lanes": lanes}

import sqlite3, os, json, time, argparse

DB = os.environ.get("WORK_LEDGER_DB", os.path.expanduser("~/dev/factory/state/work-ledger.db"))
SCHEMA_V2 = """
ALTER TABLE tasks ADD COLUMN risk REAL;
ALTER TABLE tasks ADD COLUMN difficulty REAL;
ALTER TABLE tasks ADD COLUMN confidence REAL;
ALTER TABLE tasks ADD COLUMN jev_state TEXT DEFAULT 'unscored';
"""

def ensure_columns():
    c = conn()
    cols = [r[1] for r in c.execute("PRAGMA table_info(tasks)")]
    if "risk" not in cols:
        for stmt in SCHEMA_V2.strip().split(";"):
            if stmt.strip():
                try: c.execute(stmt)
                except sqlite3.OperationalError: pass
        c.commit()
    c.close()

def score_task(task_id, risk, difficulty, confidence):
    """Jev-proposed task state: risk/difficulty in [0,1], confidence in [0,1].
    Routing rule (deterministic, Jev only proposes): single co-reviewer
    gpt-6.1-sol at medium effort for all tasks (owner 2026-10-02: astra
    dropped; risk/difficulty still recorded for triage ordering)."""
    ensure_columns()
    assert all(0.0 <= v <= 1.0 for v in (risk, difficulty, confidence))
    reviewer = "codex/gpt-6.1-sol"
    c = conn()
    c.execute("""UPDATE tasks SET risk=?, difficulty=?, confidence=?, jev_state=? WHERE id=?""",
              (risk, difficulty, confidence, json.dumps({"reviewer": reviewer}), task_id))
    c.commit(); c.close()
    return reviewer

if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("cmd", choices=["add","claim","advance","recover","export"])
    p.add_argument("args", nargs="*")
    a = p.parse_args()
    if a.cmd == "add": print(add_task(a.args[0], a.args[1]))
    elif a.cmd == "claim": print(json.dumps(claim(int(a.args[0]), a.args[1])))
    elif a.cmd == "advance": advance(int(a.args[0]), a.args[1], " ".join(a.args[2:]) if len(a.args)>2 else ""); print("ok")
    elif a.cmd == "recover": print(f"recovered {recover()} stale task(s)")
    elif a.cmd == "export": print(json.dumps(export_json(), indent=1))
