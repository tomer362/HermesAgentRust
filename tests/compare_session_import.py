"""Compare text and completed tool batches imported from pinned Python SQLite."""

import argparse
import hashlib
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import warnings

UPSTREAM = "403e21026342e4fb5856fee10926213e10b9e678"
SESSION = "20260103_040506_ab12cd"
SECONDARY_SESSION = "20260104_040506_cd34ef"
PARENT_SESSION = "20260102_030405_ef56ab"
WAL_SESSION = "20260105_040506_ef78ab"
META_COLUMNS = (
    "source", "parent_session_id", "started_at", "ended_at", "title", "model",
    "end_reason", "input_tokens", "output_tokens", "cache_read_tokens",
    "cache_write_tokens", "reasoning_tokens", "model_config", "archived",
    "auto_archived", "pinned",
)
META_SQL = ", ".join(META_COLUMNS)


def run(binary, state, profile, *arguments):
    return subprocess.run(
        [str(binary), "--state-dir", str(state), "--profile", profile, *arguments],
        text=True,
        capture_output=True,
        check=False,
    )


def create_python_snapshot(snapshot, live_db, upstream):
    sys.path.insert(0, str(upstream))
    import hermes_state

    with warnings.catch_warnings():
        warnings.simplefilter("ignore", DeprecationWarning)
        with hermes_state.SessionDB(db_path=live_db) as database:
            database.create_session(PARENT_SESSION, "cli")
            database.create_session(
                SESSION, "cli", parent_session_id=PARENT_SESSION, model="fixture/model-δ"
            )
            database.set_session_title(SESSION, "Imported title δ")
            database.append_message(SESSION, "user", "  question δ  ")
            database.append_message(SESSION, "assistant", "answer\nsecond line")
            database.append_message(SESSION, "user", "follow-up")
            database.append_message(SESSION, "assistant", "\0json:\"literal marker text\"")
            calls = [
                {"id": "call-a", "type": "function", "function": {
                    "name": "lookup", "arguments": json.dumps({"q": "δ", "limit": 2}, ensure_ascii=False)
                }},
                {"id": "call-b", "type": "function", "function": {
                    "name": "summarize", "arguments": json.dumps({"style": "short"})
                }},
            ]
            database.append_message(
                SESSION, "assistant", "I am checking both sources.", tool_calls=calls
            )
            database.append_message(
                SESSION, "tool", "summary result", tool_call_id="call-b", tool_name="summarize"
            )
            database.append_message(
                SESSION, "tool", "lookup result", tool_call_id="call-a", tool_name="lookup"
            )
            database.append_message(SESSION, "user", "rewound question")
            database.append_message(SESSION, "assistant", "rewound answer")
            database.create_session(SECONDARY_SESSION, "tui", parent_session_id=SESSION)
            database.append_message(SECONDARY_SESSION, "user", "second conversation")
            database.append_message(SECONDARY_SESSION, "assistant", "second answer")
            database.end_session(SECONDARY_SESSION, "metadata-fixture")
            token_counts = {SESSION: (11, 22, 33, 44, 55), SECONDARY_SESSION: (1, 2, 3, 4, 5)}
            counter_connection = sqlite3.connect(live_db)
            model_configs = {
                SESSION: '{"_branched_from":"parent-δ","ui":{"theme":"dark"}}',
                SECONDARY_SESSION: '{"reasoning_effort":"high"}',
            }
            for session_id, model_config in model_configs.items():
                counter_connection.execute(
                    "UPDATE sessions SET model_config = ? WHERE id = ?",
                    (model_config, session_id),
                )
            for session_id, counts in token_counts.items():
                counter_connection.execute(
                    "UPDATE sessions SET input_tokens = ?, output_tokens = ?, cache_read_tokens = ?, "
                    "cache_write_tokens = ?, reasoning_tokens = ? WHERE id = ?",
                    (*counts, session_id),
                )
            # Exercise native session flags from Python's SQLite `sessions` table, including
            # auto-archive provenance. These are profile-local import metadata in the Rust store.
            counter_connection.execute(
                "UPDATE sessions SET archived = 1, auto_archived = 1, pinned = 1 WHERE id = ?",
                (SESSION,),
            )
            counter_connection.execute(
                "UPDATE messages SET active = 0 WHERE session_id = ? AND content IN (?, ?)",
                (SESSION, "rewound question", "rewound answer"),
            )
            counter_connection.commit()
            counter_connection.close()
            database.create_session("unsupported-session", "cli")
            database.append_message("unsupported-session", "tool", "tool output")
            database.create_session("pending-session", "cli")
            database.append_message(
                "pending-session", "assistant", None,
                tool_calls=[{"id": "call-pending", "type": "function", "function": {
                    "name": "lookup", "arguments": "{}"
                }}],
            )
            database.create_session("malformed-session", "cli")
            database.append_message(
                "malformed-session", "assistant", None,
                tool_calls=[{"id": "call-bad", "type": "function", "function": {
                    "name": "lookup", "arguments": "{broken"
                }}],
            )
            database.create_session("multimodal-session", "cli")
            database.append_message("multimodal-session", "user", [{"type": "image"}])
            reference_rows = database.get_messages(SESSION)
            assert all(not row["content"].startswith("rewound ") for row in reference_rows if row["content"])
            expected = []
            for row in reference_rows:
                role = row["role"]
                if role == "user":
                    expected.append({"role": "user", "content": row["content"]})
                elif role == "assistant" and row.get("tool_calls"):
                    calls = []
                    for call in row["tool_calls"]:
                        function = call["function"]
                        arguments = function["arguments"]
                        if isinstance(arguments, str):
                            arguments = json.loads(arguments)
                        calls.append({
                            "id": call["id"], "name": function["name"], "arguments": arguments
                        })
                    message = {"role": "assistant_tool_calls", "calls": calls}
                    if row["content"] is not None:
                        message["content"] = row["content"]
                    expected.append(message)
                elif role == "assistant":
                    expected.append({"role": "assistant", "content": row["content"]})
                elif role == "tool":
                    expected.append({
                        "role": "tool", "tool_call_id": row["tool_call_id"], "content": row["content"]
                    })
                else:
                    raise AssertionError(f"unexpected reference role: {role!r}")
            expected_secondary = [
                {"role": row["role"], "content": row["content"]}
                for row in database.get_messages(SECONDARY_SESSION)
            ]
            expected_metadata = {}
            for session_id in (SESSION, SECONDARY_SESSION):
                record = database.get_session(session_id)
                expected_metadata[session_id] = {name: record[name] for name in META_COLUMNS}

    # Make the operator input a standalone SQLite backup, not a live Hermes store.
    source_connection = sqlite3.connect(live_db)
    snapshot_connection = sqlite3.connect(snapshot)
    source_connection.backup(snapshot_connection)
    snapshot_connection.execute("PRAGMA journal_mode=DELETE")
    snapshot_connection.close()
    source_connection.close()

    # Assert the full pinned schema was copied and the legacy rows carry these values.
    connection = sqlite3.connect(f"file:{snapshot}?mode=ro", uri=True)
    session_columns = {row[1] for row in connection.execute("PRAGMA table_info(sessions)")}
    message_columns = {row[1] for row in connection.execute("PRAGMA table_info(messages)")}
    if not {"id", *META_COLUMNS} <= session_columns:
        raise AssertionError("Python fixture does not have the pinned lineage and timestamp schema")
    if not {"id", "session_id", "role", "content", "timestamp", "tool_calls"} <= message_columns:
        raise AssertionError("Python fixture does not have the pinned messages schema")
    rows = connection.execute(
        "SELECT role, content FROM messages WHERE session_id = ? AND active = 1 ORDER BY id", (SESSION,)
    ).fetchall()
    for session_id, expected_record in expected_metadata.items():
        source_record = connection.execute(
            f"SELECT {META_SQL} FROM sessions WHERE id = ?", (session_id,)
        ).fetchone()
        source_metadata = dict(zip(META_COLUMNS, source_record))
        if source_metadata != expected_record:
            raise AssertionError(f"pinned API and SQLite metadata disagree for {session_id}")
    connection.close()
    primary = expected_metadata[SESSION]
    if (primary["title"], primary["model"], primary["reasoning_tokens"]) != (
        "Imported title δ", "fixture/model-δ", 55
    ) or expected_metadata[SECONDARY_SESSION]["end_reason"] != "metadata-fixture":
        raise AssertionError("pinned fixture did not populate the metadata columns under test")
    if tuple(primary[name] for name in ("archived", "auto_archived", "pinned")) != (1, 1, 1):
        raise AssertionError("pinned fixture did not populate native archive/pin flags")
    if [role for role, _content in rows] != [row["role"] for row in reference_rows]:
        raise AssertionError("Python API and pinned SQLite message order disagree")
    return expected, expected_secondary, expected_metadata


def read_session_metadata(database, session_id):
    connection = sqlite3.connect(database)
    row = connection.execute(
        f"SELECT {META_SQL} FROM session_metadata WHERE session_id = ?",
        (session_id,),
    ).fetchone()
    connection.close()
    if row is None:
        raise AssertionError(f"missing imported metadata for {session_id}")
    return dict(zip(META_COLUMNS, row))


def input_directory_state(path):
    entries = sorted(item.name for item in path.parent.iterdir())
    contents = {
        item.name: hashlib.sha256(item.read_bytes()).hexdigest()
        for item in path.parent.iterdir()
        if item.is_file()
    }
    return entries, contents


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream", required=True, type=Path)
    parser.add_argument("--rust-binary", required=True, type=Path)
    parser.add_argument("--workspace", required=True, type=Path)
    args = parser.parse_args()
    upstream = args.upstream.resolve(strict=True)
    if subprocess.check_output(["git", "-C", str(upstream), "rev-parse", "HEAD"], text=True).strip() != UPSTREAM:
        raise AssertionError("upstream checkout is not the pinned Hermes revision")
    binary = args.rust_binary.resolve(strict=True)
    workspace = args.workspace.resolve()
    workspace.mkdir(parents=True, exist_ok=True)
    legacy_home = workspace / "legacy-python-home"
    legacy_home.mkdir(parents=True)
    live_db = legacy_home / "state.db"
    input_dir = workspace / "operator-snapshot"
    input_dir.mkdir()
    source = input_dir / "python-state.sqlite3"
    expected, expected_secondary, expected_metadata = create_python_snapshot(source, live_db, upstream)
    original_source_state = input_directory_state(source)
    if original_source_state[0] != [source.name]:
        raise AssertionError("Python backup is not a standalone SQLite snapshot")
    state = workspace / "rust-state"
    created = run(binary, state, "default", "profile", "create", "imported")
    if created.returncode != 0:
        raise AssertionError(f"profile creation failed: {created.stderr}")
    db = state / "profiles" / "imported" / "sessions.sqlite3"
    connection = sqlite3.connect(db)
    connection.executescript(
        """
        CREATE TABLE messages (
            sequence INTEGER PRIMARY KEY,
            session_id TEXT NOT NULL,
            payload TEXT NOT NULL
        );
        CREATE TABLE session_metadata (
            session_id TEXT PRIMARY KEY NOT NULL,
            parent_session_id TEXT,
            started_at REAL,
            ended_at REAL
        );
        CREATE TRIGGER fail_final_message BEFORE INSERT ON messages
        WHEN NEW.payload LIKE '%answer%'
        BEGIN SELECT RAISE(ABORT, 'injected import failure'); END;
        """
    )
    connection.close()
    journal = Path(str(source) + "-journal")
    journal.write_bytes(b"active journal marker")
    journal_state = input_directory_state(source)
    active_journal = run(
        binary, state, "imported", "import-session", "--source", source, "--session", SESSION
    )
    if active_journal.returncode == 0 or "sidecar exists" not in active_journal.stderr:
        raise AssertionError("active SQLite -journal sidecar was not refused")
    if input_directory_state(source) != journal_state:
        raise AssertionError("sidecar refusal changed source directory entries or bytes")
    journal.unlink()
    if input_directory_state(source) != original_source_state:
        raise AssertionError("removing the test sidecar did not restore source directory state")
    failed_commit = run(
        binary, state, "imported", "import-session", "--source", source, "--session", SESSION
    )
    if failed_commit.returncode == 0:
        raise AssertionError("injected destination write failure unexpectedly succeeded")
    connection = sqlite3.connect(db)
    partial = connection.execute(
        "SELECT COUNT(*) FROM messages WHERE session_id = ?", (SESSION,)
    ).fetchone()[0]
    metadata_partial = connection.execute(
        "SELECT COUNT(*) FROM session_metadata WHERE session_id = ?", (SESSION,)
    ).fetchone()[0]
    metadata_columns = {row[1] for row in connection.execute("PRAGMA table_info(session_metadata)")}
    connection.execute("DROP TRIGGER fail_final_message")
    connection.commit()
    connection.close()
    if partial != 0:
        raise AssertionError("failed transaction left a partial destination transcript")
    if metadata_partial != 0:
        raise AssertionError("failed single-session import left partial metadata")
    if "source" in metadata_columns:
        raise AssertionError("failed import committed the metadata schema upgrade")

    imported = run(binary, state, "imported", "import-session", "--source", source, "--session", SESSION)
    if imported.returncode != 0:
        raise AssertionError(f"import failed: {imported.stderr}")
    result = json.loads(imported.stdout)
    if result != {"success": True, "session_id": SESSION, "messages_imported": len(expected)}:
        raise AssertionError(f"unexpected import result: {result!r}")
    if read_session_metadata(db, SESSION) != expected_metadata[SESSION]:
        raise AssertionError("single-session import changed pinned lineage or timestamp metadata")

    transcript = run(binary, state, "imported", "transcript", SESSION)
    if transcript.returncode != 0:
        raise AssertionError(f"transcript failed: {transcript.stderr}")
    actual = json.loads(transcript.stdout)
    if actual != expected:
        raise AssertionError(f"imported transcript differs from Python rows: {actual!r}")

    wal_dir = workspace / "wal-snapshot"
    wal_dir.mkdir()
    wal_source = wal_dir / "state.db"
    sys.path.insert(0, str(upstream))
    import hermes_state
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", DeprecationWarning)
        wal_database = hermes_state.SessionDB(db_path=wal_source)
        try:
            wal_database.create_session(WAL_SESSION, "cli")
            wal_database.append_message(WAL_SESSION, "user", "committed in wal")
            wal_database.append_message(WAL_SESSION, "assistant", "wal answer")
            expected_wal = [
                {"role": row["role"], "content": row["content"]}
                for row in wal_database.get_messages(WAL_SESSION)
            ]
            wal_path = Path(str(wal_source) + "-wal")
            if not wal_path.exists():
                raise AssertionError("WAL snapshot fixture did not retain committed WAL frames")
            wal_state = input_directory_state(wal_source)
            wal_profile = run(binary, state, "default", "profile", "create", "wal-check")
            if wal_profile.returncode != 0:
                raise AssertionError(f"WAL profile creation failed: {wal_profile.stderr}")
            wal_import = run(
                binary, state, "wal-check", "import-session",
                "--source", wal_source, "--session", WAL_SESSION,
            )
            if wal_import.returncode != 0:
                raise AssertionError(f"WAL snapshot import failed: {wal_import.stderr}")
            if json.loads(wal_import.stdout) != {
                "success": True, "session_id": WAL_SESSION,
                "messages_imported": len(expected_wal),
            }:
                raise AssertionError(f"unexpected WAL import result: {wal_import.stdout!r}")
            if input_directory_state(wal_source) != wal_state:
                raise AssertionError("WAL import changed source directory entries or bytes")
        finally:
            wal_database.close()
    wal_transcript = run(binary, state, "wal-check", "transcript", WAL_SESSION)
    if wal_transcript.returncode != 0:
        raise AssertionError(f"WAL transcript failed: {wal_transcript.stderr}")
    if json.loads(wal_transcript.stdout) != expected_wal:
        raise AssertionError(
            f"WAL transcript differs from Python rows: {wal_transcript.stdout!r}"
        )

    duplicate = run(binary, state, "imported", "import-session", "--source", source, "--session", SESSION)
    if duplicate.returncode == 0 or "session ID already exists" not in duplicate.stderr:
        raise AssertionError("duplicate destination was not refused")
    after_duplicate = run(binary, state, "imported", "transcript", SESSION)
    if after_duplicate.returncode != 0 or json.loads(after_duplicate.stdout) != expected:
        raise AssertionError("duplicate attempt changed the imported transcript")

    # Retrying a fully imported out-of-order batch must continue from the
    # completed transcript without running any tool again.
    retry_text = "Retry after imported tools."
    retry_fixture = workspace / "retry-fixture.json"
    retry_fixture.write_text(json.dumps([{
        "expected_messages": expected,
        "reply": {"type": "text", "chunks": [retry_text]},
    }]), encoding="utf-8")
    resumed = run(
        binary, state, "imported", "chat", "--retry", "--resume", SESSION,
        "--fixture", retry_fixture, "--json",
    )
    if resumed.returncode != 0:
        raise AssertionError(f"retry after imported tool batch failed: {resumed.stderr}")
    events = [json.loads(line) for line in resumed.stdout.splitlines()]
    if not events or events[-1].get("response") != retry_text:
        raise AssertionError(f"unexpected resumed response: {events!r}")
    after_retry = run(binary, state, "imported", "transcript", SESSION)
    expected_after_retry = [*expected, {"role": "assistant", "content": retry_text}]
    if after_retry.returncode != 0 or json.loads(after_retry.stdout) != expected_after_retry:
        raise AssertionError("retry replayed tools or changed the imported batch")

    rollback_profile = run(binary, state, "default", "profile", "create", "rollback-check")
    if rollback_profile.returncode != 0:
        raise AssertionError(f"rollback profile creation failed: {rollback_profile.stderr}")
    rollback_db = state / "profiles" / "rollback-check" / "sessions.sqlite3"
    connection = sqlite3.connect(rollback_db)
    connection.executescript(
        """
        CREATE TABLE messages (
            sequence INTEGER PRIMARY KEY,
            session_id TEXT NOT NULL,
            payload TEXT NOT NULL
        );
        CREATE TABLE started_tools (
            session_id TEXT PRIMARY KEY NOT NULL,
            call_id TEXT NOT NULL
        );
        CREATE TABLE session_metadata (
            session_id TEXT PRIMARY KEY NOT NULL,
            parent_session_id TEXT,
            started_at REAL,
            ended_at REAL
        );
        CREATE TRIGGER reject_second BEFORE INSERT ON messages
        WHEN NEW.session_id = '20260104_040506_cd34ef'
        BEGIN SELECT RAISE(ABORT, 'injected batch failure'); END;
        """
    )
    connection.close()
    failed_batch = run(
        binary, state, "rollback-check", "import-sessions", "--source", source,
        "--session", SESSION, "--session", SECONDARY_SESSION,
    )
    if failed_batch.returncode == 0 or "injected batch failure" not in failed_batch.stderr:
        raise AssertionError("mid-batch failure was not reported")
    connection = sqlite3.connect(rollback_db)
    metadata_columns = {row[1] for row in connection.execute("PRAGMA table_info(session_metadata)")}
    if "source" in metadata_columns:
        raise AssertionError("failed batch committed the metadata schema upgrade")
    partial_batch = connection.execute(
        "SELECT COUNT(*) FROM messages WHERE session_id IN (?, ?)",
        (SESSION, SECONDARY_SESSION),
    ).fetchone()[0]
    metadata_partial_batch = connection.execute(
        "SELECT COUNT(*) FROM session_metadata WHERE session_id IN (?, ?)",
        (SESSION, SECONDARY_SESSION),
    ).fetchone()[0]
    connection.close()
    if partial_batch != 0 or metadata_partial_batch != 0:
        raise AssertionError("failed multi-session transaction left partial messages or metadata")

    batch_profile = run(binary, state, "default", "profile", "create", "batch-check")
    if batch_profile.returncode != 0:
        raise AssertionError(f"batch profile creation failed: {batch_profile.stderr}")
    batch_import = run(
        binary, state, "batch-check", "import-sessions", "--source", source,
        "--session", SESSION, "--session", SECONDARY_SESSION,
    )
    if batch_import.returncode != 0:
        raise AssertionError(f"multi-session import failed: {batch_import.stderr}")
    batch_result = json.loads(batch_import.stdout)
    expected_batch_result = {
        "success": True,
        "sessions_imported": [
            {"session_id": SESSION, "messages_imported": len(expected)},
            {"session_id": SECONDARY_SESSION, "messages_imported": len(expected_secondary)},
        ],
    }
    if batch_result != expected_batch_result:
        raise AssertionError(f"unexpected multi-session import result: {batch_result!r}")
    for session_id, transcript_expected in [
        (SESSION, expected), (SECONDARY_SESSION, expected_secondary)
    ]:
        transcript = run(binary, state, "batch-check", "transcript", session_id)
        if transcript.returncode != 0 or json.loads(transcript.stdout) != transcript_expected:
            raise AssertionError(f"multi-session transcript mismatch for {session_id}")
        if read_session_metadata(
            state / "profiles" / "batch-check" / "sessions.sqlite3", session_id
        ) != expected_metadata[session_id]:
            raise AssertionError(f"multi-session metadata mismatch for {session_id}")
    # The first profile has not received the secondary session imported into batch-check.
    imported_db = sqlite3.connect(state / "profiles" / "imported" / "sessions.sqlite3")
    isolated_count = imported_db.execute(
        "SELECT COUNT(*) FROM messages WHERE session_id = ?", (SECONDARY_SESSION,)
    ).fetchone()[0]
    imported_db.close()
    if isolated_count != 0:
        raise AssertionError("multi-session import crossed profile boundaries")

    unsupported = run(
        binary, state, "imported", "import-session", "--source", source,
        "--session", "unsupported-session",
    )
    if unsupported.returncode == 0 or "orphaned Python tool result" not in unsupported.stderr:
        raise AssertionError("unsupported tool message was not clearly refused")
    connection = sqlite3.connect(db)
    rows = connection.execute(
        "SELECT COUNT(*) FROM messages WHERE session_id = ?", ("unsupported-session",)
    ).fetchone()[0]
    connection.close()
    if rows != 0:
        raise AssertionError("failed import left a partial destination transcript")
    for session_id, refusal in [
        ("pending-session", "pending Python tool-call batch"),
        ("malformed-session", "invalid arguments JSON"),
    ]:
        rejected = run(
            binary, state, "imported", "import-session", "--source", source,
            "--session", session_id,
        )
        if rejected.returncode == 0 or refusal not in rejected.stderr:
            raise AssertionError(f"{session_id} was not refused clearly: {rejected.stderr}")
        connection = sqlite3.connect(db)
        rows = connection.execute(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?", (session_id,)
        ).fetchone()[0]
        connection.close()
        if rows != 0:
            raise AssertionError(f"rejected {session_id} left a partial destination transcript")
    multimodal = run(
        binary, state, "imported", "import-session", "--source", source,
        "--session", "multimodal-session",
    )
    if multimodal.returncode != 0:
        raise AssertionError(f"multimodal session import failed: {multimodal.stderr}")
    multimodal_transcript = run(
        binary, state, "imported", "transcript", "multimodal-session"
    )
    if multimodal_transcript.returncode != 0 or json.loads(multimodal_transcript.stdout) != [
        {"role": "user", "content": "[image]"}
    ]:
        raise AssertionError(
            "multimodal placeholders did not match the expected text projection: "
            + multimodal_transcript.stdout
        )
    if input_directory_state(source) != original_source_state:
        raise AssertionError("source snapshot directory entries or bytes changed during import")
    print("Single and multi-session imports match pinned Python SessionDB; source labels, lineage, timestamps, title/model/end reason/token counters/model_config/archive flags, exact IDs, tool arguments/order, resume, atomic message/metadata rollback, profile isolation, multimodal placeholders, WAL snapshot frames, refusals, and unchanged source entries/bytes passed.")


if __name__ == "__main__":
    main()
