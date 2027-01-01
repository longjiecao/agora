//! SQLite WAL storage layer for Agora.
//!
//! A single [`Db`] wraps a `rusqlite::Connection` behind a `std::sync::Mutex`
//! so it is `Send + Sync` and can be shared via `Arc<Db>` across Tokio tasks
//! and Tauri state. All writes go through the same mutex, so the process never
//! contends with itself; WAL mode lets concurrent readers (other processes)
//! proceed without blocking the writer.

use std::path::Path;

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::models::{
    adapter, canonical_engine_key, new_id, now_ms, Agent, AgentStatus, Artifact, ArtifactRevision,
    AuthorizedPeerInfo, ChainStatus, CollabMode, CollabPolicy, DispatchPlan, MeshSettings,
    Message, MsgType, RemoteNodeProfile, Room, RoomPolicyOverrides, RoomStatus, TurnChain,
    UsageEntry, UsageSummary, VerifyStatus, WorktreeRecord, WorktreeStatus, WriteMode,
};

/// A thread-safe SQLite database handle.
pub struct Db {
    conn: std::sync::Mutex<Connection>,
}

/// A registered skill (mirrors the `skills_registry` table).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillRecord {
    pub name: String,
    pub scope: String,
    pub canonical_path: String,
    pub description: String,
    pub updated_at: i64,
}

/// A registered MCP server (mirrors the `mcp_servers_registry` table).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerRecord {
    pub id: String,
    pub transport: String,
    pub config: serde_json::Value,
    pub lazy: bool,
    pub allowed_agents: Vec<String>,
    pub enabled: bool,
}

/// A persisted parked failed turn (survives app restart so rescue card buttons never die).
#[derive(Debug, Clone)]
pub struct PendingTurnRecord {
    pub id: String,
    pub room_id: String,
    pub agent_handle: String,
    pub chain_id: String,
    pub prompt: String,
    pub image_path: Option<String>,
    pub trigger_msg_id: Option<String>,
    pub reply_to_id: Option<String>,
    pub role_label: String,
    pub outcome: String,
    pub error_message: String,
    pub failed_model: Option<String>,
    pub created_at: i64,
}

/// A persisted follow-up queued behind a busy agent (survives app restart).
#[derive(Debug, Clone)]
pub struct QueuedTurnRecord {
    pub id: String,
    pub room_id: String,
    pub target_handle: String,
    pub text: String,
    pub image_path: Option<String>,
    pub reply_to_id: Option<String>,
    pub mentions: Vec<String>,
    pub prompt_override: Option<String>,
    pub is_handoff: bool,
    /// Already-committed message id (Case B mixed busy+idle) reused on drain; None for Case A.
    pub posted_msg_id: Option<String>,
    pub chain_id: Option<String>,
    pub created_at: i64,
}

// Column lists keep SELECT statements in sync with the row mappers below.
const ROOM_COLS: &str = "id, name, repo_path, base_branch, collab_mode, lead_agent_id, \
     max_auto_hops, anti_sycophancy, roundtable_all, rolling_summary, pinned_context, \
     compact_summary, compacted_before_seq, cold_start_context_limit, \
     run_budget_secs, verify_command, worktree_env_files, local_only, policy_overrides_json, status, created_at";
const AGENT_COLS: &str = "id, room_id, handle, display_name, adapter_type, model, reasoning, \
     write_mode, system_prompt, external_session_id, adapter_config_json, capabilities_json, status, \
     last_seen_seq, fallback_models_json";
const WORKTREE_COLS: &str = "id, room_id, agent_id, branch_name, worktree_path, base_commit, \
     verify_status, verify_summary_json, status, created_at";
const CHAIN_COLS: &str = "id, room_id, root_message_id, auto_hops, status, pending_plan_json, \
     created_at";
const MESSAGE_COLS: &str = "id, room_id, chain_id, reply_to_id, sender_handle, msg_type, \
     mentions_json, summary_text, detail_json, is_resolved, created_at";

// ---------------------------------------------------------------------------
// JSON helpers
// ---------------------------------------------------------------------------

fn to_json<T: Serialize>(value: &T) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

fn opt_json<T: serde::de::DeserializeOwned>(raw: Option<String>) -> Option<T> {
    raw.and_then(|s| serde_json::from_str(&s).ok())
}

fn json_or_default<T: serde::de::DeserializeOwned + Default>(raw: &str) -> T {
    serde_json::from_str(raw).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Row mappers
// ---------------------------------------------------------------------------

fn room_from_row(row: &rusqlite::Row) -> rusqlite::Result<Room> {
    let env: String = row.get("worktree_env_files")?;
    let overrides_raw: String = row
        .get::<_, String>("policy_overrides_json")
        .unwrap_or_else(|_| "{}".to_string());
    Ok(Room {
        id: row.get("id")?,
        name: row.get("name")?,
        repo_path: row.get("repo_path")?,
        base_branch: row.get("base_branch")?,
        collab_mode: CollabMode::parse(&row.get::<_, String>("collab_mode")?),
        lead_agent_id: row.get("lead_agent_id")?,
        max_auto_hops: row.get("max_auto_hops")?,
        anti_sycophancy: row.get("anti_sycophancy")?,
        roundtable_all: row.get::<_, bool>("roundtable_all").unwrap_or(true),
        rolling_summary: row.get("rolling_summary")?,
        pinned_context: row.get::<_, String>("pinned_context").unwrap_or_default(),
        compact_summary: row.get::<_, String>("compact_summary").unwrap_or_default(),
        compacted_before_seq: row
            .get::<_, i64>("compacted_before_seq")
            .unwrap_or(0),
        cold_start_context_limit: row.get::<_, i64>("cold_start_context_limit").unwrap_or(8),
        run_budget_secs: row
            .get::<_, i64>("run_budget_secs")
            .ok()
            .filter(|v| *v > 0)
            .map(|v| v as u64)
            .unwrap_or(crate::models::DEFAULT_RUN_BUDGET_SECS),
        verify_command: row.get::<_, String>("verify_command").unwrap_or_default(),
        worktree_env_files: json_or_default(&env),
        local_only: row.get("local_only")?,
        policy_overrides: json_or_default(&overrides_raw),
        status: RoomStatus::parse(&row.get::<_, String>("status")?),
        created_at: row.get("created_at")?,
    })
}

fn agent_from_row(row: &rusqlite::Row) -> rusqlite::Result<Agent> {
    let cfg: String = row.get("adapter_config_json")?;
    let caps: String = row.get("capabilities_json")?;
    let fb_raw: Option<String> = row.get::<_, Option<String>>("fallback_models_json").unwrap_or(None);
    Ok(Agent {
        id: row.get("id")?,
        room_id: row.get("room_id")?,
        handle: row.get("handle")?,
        display_name: row.get("display_name")?,
        adapter_type: row.get("adapter_type")?,
        model: row.get("model")?,
        reasoning: row.get("reasoning")?,
        write_mode: WriteMode::parse(&row.get::<_, String>("write_mode")?),
        system_prompt: row.get("system_prompt")?,
        external_session_id: row.get("external_session_id")?,
        adapter_config: json_or_default(&cfg),
        capabilities: json_or_default(&caps),
        status: AgentStatus::parse(&row.get::<_, String>("status")?),
        last_seen_seq: row.get::<_, i64>("last_seen_seq").unwrap_or(0),
        fallback_models: opt_json(fb_raw),
    })
}

fn worktree_from_row(row: &rusqlite::Row) -> rusqlite::Result<WorktreeRecord> {
    let summary: Option<String> = row.get("verify_summary_json")?;
    Ok(WorktreeRecord {
        id: row.get("id")?,
        room_id: row.get("room_id")?,
        agent_id: row.get("agent_id")?,
        branch_name: row.get("branch_name")?,
        worktree_path: row.get("worktree_path")?,
        base_commit: row.get("base_commit")?,
        verify_status: VerifyStatus::parse(&row.get::<_, String>("verify_status")?),
        verify_summary: opt_json(summary),
        status: WorktreeStatus::parse(&row.get::<_, String>("status")?),
        created_at: row.get("created_at")?,
    })
}

fn chain_from_row(row: &rusqlite::Row) -> rusqlite::Result<TurnChain> {
    let plan: Option<String> = row.get("pending_plan_json")?;
    Ok(TurnChain {
        id: row.get("id")?,
        room_id: row.get("room_id")?,
        root_message_id: row.get("root_message_id")?,
        auto_hops: row.get("auto_hops")?,
        status: ChainStatus::parse(&row.get::<_, String>("status")?),
        pending_plan: opt_json(plan),
        created_at: row.get("created_at")?,
    })
}

fn message_from_row(row: &rusqlite::Row) -> rusqlite::Result<Message> {
    let mentions: String = row.get("mentions_json")?;
    let detail: Option<String> = row.get("detail_json")?;
    Ok(Message {
        id: row.get("id")?,
        room_id: row.get("room_id")?,
        chain_id: row.get("chain_id")?,
        reply_to_id: row.get("reply_to_id")?,
        sender_handle: row.get("sender_handle")?,
        msg_type: MsgType::parse(&row.get::<_, String>("msg_type")?),
        mentions: json_or_default(&mentions),
        summary_text: row.get("summary_text")?,
        detail: opt_json(detail),
        is_resolved: row.get("is_resolved")?,
        created_at: row.get("created_at")?,
    })
}

fn queued_turn_from_row(row: &rusqlite::Row) -> rusqlite::Result<QueuedTurnRecord> {
    let mentions: String = row.get("mentions_json")?;
    Ok(QueuedTurnRecord {
        id: row.get("id")?,
        room_id: row.get("room_id")?,
        target_handle: row.get("target_handle")?,
        text: row.get("text")?,
        image_path: row.get("image_path")?,
        reply_to_id: row.get("reply_to_id")?,
        mentions: json_or_default(&mentions),
        prompt_override: row.get("prompt_override")?,
        is_handoff: row.get("is_handoff")?,
        posted_msg_id: row.get("posted_msg_id")?,
        chain_id: row.get("chain_id")?,
        created_at: row.get("created_at")?,
    })
}

// ---------------------------------------------------------------------------
// Constructors & migration
// ---------------------------------------------------------------------------

impl Db {
    /// Open (or create) the database at `path`, enabling WAL mode, foreign
    /// keys, a 5s busy timeout, then run migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        let db = Self {
            conn: std::sync::Mutex::new(conn),
        };
        db.configure()?;
        db.migrate()?;
        Ok(db)
    }

    /// Open an in-memory database (used by tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let db = Self {
            conn: std::sync::Mutex::new(conn),
        };
        db.configure()?;
        db.migrate()?;
        Ok(db)
    }

    fn configure(&self) -> Result<()> {
        let conn = self.conn()?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        Ok(())
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.conn()?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS rooms (
                id                TEXT PRIMARY KEY,
                name              TEXT NOT NULL,
                repo_path         TEXT NOT NULL,
                base_branch       TEXT NOT NULL DEFAULT 'main',
                collab_mode       TEXT NOT NULL DEFAULT 'lead',
                lead_agent_id     TEXT,
                max_auto_hops     INTEGER NOT NULL DEFAULT -1,
                anti_sycophancy   INTEGER NOT NULL DEFAULT 1,
                rolling_summary   TEXT NOT NULL DEFAULT '',
                worktree_env_files TEXT NOT NULL DEFAULT '[]',
                local_only        INTEGER NOT NULL DEFAULT 0,
                status            TEXT NOT NULL DEFAULT 'idle',
                created_at        INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS agents (
                id                   TEXT PRIMARY KEY,
                room_id              TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
                handle               TEXT NOT NULL,
                display_name         TEXT NOT NULL,
                adapter_type         TEXT NOT NULL,
                model                TEXT,
                reasoning            TEXT,
                write_mode           TEXT NOT NULL DEFAULT 'read_only',
                system_prompt        TEXT NOT NULL DEFAULT '',
                external_session_id  TEXT,
                adapter_config_json  TEXT NOT NULL DEFAULT '{}',
                capabilities_json    TEXT NOT NULL DEFAULT '{}',
                status               TEXT NOT NULL DEFAULT 'offline',
                UNIQUE(room_id, handle)
            );

            CREATE TABLE IF NOT EXISTS worktrees (
                id                  TEXT PRIMARY KEY,
                room_id             TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
                agent_id            TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
                branch_name         TEXT NOT NULL,
                worktree_path       TEXT NOT NULL,
                base_commit         TEXT NOT NULL DEFAULT '',
                verify_status       TEXT NOT NULL DEFAULT 'none',
                verify_summary_json TEXT,
                status              TEXT NOT NULL DEFAULT 'active',
                created_at          INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS turn_chains (
                id                TEXT PRIMARY KEY,
                room_id           TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
                root_message_id   TEXT NOT NULL,
                auto_hops         INTEGER NOT NULL DEFAULT 0,
                status            TEXT NOT NULL DEFAULT 'active',
                pending_plan_json TEXT,
                created_at        INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS messages (
                id            TEXT PRIMARY KEY,
                room_id       TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
                chain_id      TEXT REFERENCES turn_chains(id) ON DELETE SET NULL,
                reply_to_id   TEXT REFERENCES messages(id) ON DELETE SET NULL,
                sender_handle TEXT NOT NULL,
                msg_type      TEXT NOT NULL DEFAULT 'chat',
                mentions_json TEXT NOT NULL DEFAULT '[]',
                summary_text  TEXT NOT NULL DEFAULT '',
                detail_json   TEXT,
                is_resolved   INTEGER NOT NULL DEFAULT 0,
                created_at    INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_messages_room_time
                ON messages(room_id, created_at);

            CREATE TABLE IF NOT EXISTS usage_ledger (
                id            INTEGER PRIMARY KEY AUTOINCREMENT,
                date_str      TEXT NOT NULL,
                room_id       TEXT,
                agent_handle  TEXT NOT NULL,
                model         TEXT,
                input_tokens  INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                cost_usd      REAL NOT NULL DEFAULT 0,
                source        TEXT NOT NULL DEFAULT 'estimate',
                created_at    INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS skills_registry (
                name           TEXT PRIMARY KEY,
                scope          TEXT NOT NULL,
                canonical_path TEXT NOT NULL,
                description    TEXT NOT NULL DEFAULT '',
                updated_at     INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS mcp_servers_registry (
                id                  TEXT PRIMARY KEY,
                transport           TEXT NOT NULL,
                config_json         TEXT NOT NULL DEFAULT '{}',
                lazy                INTEGER NOT NULL DEFAULT 0,
                allowed_agents_json TEXT NOT NULL DEFAULT '[]',
                enabled             INTEGER NOT NULL DEFAULT 1
            );

            CREATE TABLE IF NOT EXISTS remote_nodes (
                node_id        TEXT PRIMARY KEY,
                node_name      TEXT NOT NULL,
                endpoints_json TEXT NOT NULL DEFAULT '[]',
                proxy_url      TEXT,
                transport_mode TEXT NOT NULL DEFAULT 'auto',
                enabled        INTEGER NOT NULL DEFAULT 1,
                updated_at     INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS queued_turns (
                id              TEXT NOT NULL,
                room_id         TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
                target_handle   TEXT NOT NULL,
                text            TEXT NOT NULL DEFAULT '',
                image_path      TEXT,
                reply_to_id     TEXT,
                mentions_json   TEXT NOT NULL DEFAULT '[]',
                prompt_override TEXT,
                is_handoff      INTEGER NOT NULL DEFAULT 0,
                posted_msg_id   TEXT,
                chain_id        TEXT,
                created_at      INTEGER NOT NULL,
                PRIMARY KEY (id, target_handle)
            );

            CREATE INDEX IF NOT EXISTS idx_queued_turns_room ON queued_turns(room_id);",
        )?;

        Self::ensure_column(
            &conn,
            "rooms",
            "local_only",
            "ALTER TABLE rooms ADD COLUMN local_only INTEGER NOT NULL DEFAULT 0",
        )?;
        Self::ensure_column(
            &conn,
            "agents",
            "sort_order",
            "ALTER TABLE agents ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 0",
        )?;
        Self::ensure_column(
            &conn,
            "agents",
            "last_seen_seq",
            "ALTER TABLE agents ADD COLUMN last_seen_seq INTEGER NOT NULL DEFAULT 0",
        )?;

        let rooms_ddl: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'rooms'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if rooms_ddl
            .as_deref()
            .map(|s| s.to_ascii_uppercase().contains("UNIQUE"))
            .unwrap_or(false)
        {
            conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
            let migrate_res = conn.execute_batch(
                "BEGIN IMMEDIATE;
                 CREATE TABLE rooms_new (
                     id                 TEXT PRIMARY KEY,
                     name               TEXT NOT NULL,
                     repo_path          TEXT NOT NULL,
                     base_branch        TEXT NOT NULL DEFAULT 'main',
                     collab_mode        TEXT NOT NULL DEFAULT 'lead',
                     lead_agent_id      TEXT,
                     max_auto_hops      INTEGER NOT NULL DEFAULT -1,
                     anti_sycophancy    INTEGER NOT NULL DEFAULT 1,
                     rolling_summary    TEXT NOT NULL DEFAULT '',
                     worktree_env_files TEXT NOT NULL DEFAULT '[]',
                     local_only         INTEGER NOT NULL DEFAULT 0,
                     status             TEXT NOT NULL DEFAULT 'idle',
                     created_at         INTEGER NOT NULL
                 );
                 INSERT INTO rooms_new (
                     id, name, repo_path, base_branch, collab_mode, lead_agent_id,
                     max_auto_hops, anti_sycophancy, rolling_summary,
                     worktree_env_files, local_only, status, created_at
                 )
                 SELECT
                     id, name, repo_path, base_branch, collab_mode, lead_agent_id,
                     max_auto_hops, anti_sycophancy, rolling_summary,
                     worktree_env_files, local_only, status, created_at
                 FROM rooms;
                 DROP TABLE rooms;
                 ALTER TABLE rooms_new RENAME TO rooms;
                 COMMIT;",
            );
            if migrate_res.is_err() {
                let _ = conn.execute_batch("ROLLBACK;");
            }
            conn.execute_batch("PRAGMA foreign_keys = ON;")?;
            migrate_res?;
        }

        conn.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_rooms_repo_path_unique
             ON rooms(repo_path) WHERE repo_path != '';",
        )?;
        Self::ensure_column(
            &conn,
            "rooms",
            "pinned_context",
            "ALTER TABLE rooms ADD COLUMN pinned_context TEXT NOT NULL DEFAULT ''",
        )?;
        Self::ensure_column(
            &conn,
            "rooms",
            "cold_start_context_limit",
            "ALTER TABLE rooms ADD COLUMN cold_start_context_limit INTEGER NOT NULL DEFAULT 8",
        )?;
        Self::ensure_column(
            &conn,
            "rooms",
            "run_budget_secs",
            "ALTER TABLE rooms ADD COLUMN run_budget_secs INTEGER NOT NULL DEFAULT 1800",
        )?;
        Self::ensure_column(
            &conn,
            "rooms",
            "verify_command",
            "ALTER TABLE rooms ADD COLUMN verify_command TEXT NOT NULL DEFAULT ''",
        )?;
        Self::ensure_column(
            &conn,
            "rooms",
            "roundtable_all",
            "ALTER TABLE rooms ADD COLUMN roundtable_all INTEGER NOT NULL DEFAULT 1",
        )?;
        Self::ensure_column(
            &conn,
            "rooms",
            "compact_summary",
            "ALTER TABLE rooms ADD COLUMN compact_summary TEXT NOT NULL DEFAULT ''",
        )?;
        Self::ensure_column(
            &conn,
            "rooms",
            "compacted_before_seq",
            "ALTER TABLE rooms ADD COLUMN compacted_before_seq INTEGER NOT NULL DEFAULT 0",
        )?;

        // R-14 A+B: remote_nodes extensions + mesh_settings + hashed mesh_peer_tokens
        Self::ensure_column(
            &conn,
            "remote_nodes",
            "relay_url",
            "ALTER TABLE remote_nodes ADD COLUMN relay_url TEXT",
        )?;
        Self::ensure_column(
            &conn,
            "remote_nodes",
            "relay_channel",
            "ALTER TABLE remote_nodes ADD COLUMN relay_channel TEXT",
        )?;
        Self::ensure_column(
            &conn,
            "remote_nodes",
            "iroh_endpoint_id",
            "ALTER TABLE remote_nodes ADD COLUMN iroh_endpoint_id TEXT",
        )?;
        Self::ensure_column(
            &conn,
            "remote_nodes",
            "iroh_relay_url",
            "ALTER TABLE remote_nodes ADD COLUMN iroh_relay_url TEXT",
        )?;
        Self::ensure_column(
            &conn,
            "remote_nodes",
            "auto_connect",
            "ALTER TABLE remote_nodes ADD COLUMN auto_connect INTEGER NOT NULL DEFAULT 1",
        )?;
        Self::ensure_column(
            &conn,
            "remote_nodes",
            "last_connected_at",
            "ALTER TABLE remote_nodes ADD COLUMN last_connected_at INTEGER",
        )?;
        Self::ensure_column(
            &conn,
            "remote_nodes",
            "last_error",
            "ALTER TABLE remote_nodes ADD COLUMN last_error TEXT",
        )?;
        Self::ensure_column(
            &conn,
            "remote_nodes",
            "relay_secret",
            "ALTER TABLE remote_nodes ADD COLUMN relay_secret TEXT",
        )?;
        Self::ensure_column(
            &conn,
            "remote_nodes",
            "iroh_addrs_json",
            "ALTER TABLE remote_nodes ADD COLUMN iroh_addrs_json TEXT NOT NULL DEFAULT '[]'",
        )?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS mesh_settings (
                id               INTEGER PRIMARY KEY CHECK (id = 1),
                routing_policy   TEXT NOT NULL DEFAULT 'auto',
                relay_mode       TEXT NOT NULL DEFAULT 'default',
                custom_relay_url TEXT,
                relay_auth_key   TEXT,
                iroh_enabled     INTEGER NOT NULL DEFAULT 1,
                updated_at       INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS mesh_peer_tokens (
                token_id     TEXT PRIMARY KEY,
                peer_node_id TEXT NOT NULL,
                peer_name    TEXT NOT NULL,
                token_hash   TEXT NOT NULL UNIQUE,
                issued_at    INTEGER NOT NULL,
                last_used_at INTEGER,
                revoked_at   INTEGER
            );

            CREATE INDEX IF NOT EXISTS idx_mesh_peer_tokens_node ON mesh_peer_tokens(peer_node_id);",
        )?;
        Self::ensure_column(
            &conn,
            "mesh_settings",
            "relay_proxy_url",
            "ALTER TABLE mesh_settings ADD COLUMN relay_proxy_url TEXT",
        )?;

        // R-18: Room-scoped persistent Artifacts & versioned revisions (preserved across chat clears)
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS artifacts (
                id             TEXT PRIMARY KEY,
                room_id        TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
                title          TEXT NOT NULL,
                kind           TEXT NOT NULL DEFAULT 'doc',
                pinned         INTEGER NOT NULL DEFAULT 0,
                active_version INTEGER NOT NULL DEFAULT 1,
                created_at     INTEGER NOT NULL,
                updated_at     INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS artifact_revisions (
                id            TEXT PRIMARY KEY,
                artifact_id   TEXT NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
                version       INTEGER NOT NULL,
                content       TEXT NOT NULL,
                author_handle TEXT NOT NULL,
                source_msg_id TEXT,
                note          TEXT NOT NULL DEFAULT '',
                created_at    INTEGER NOT NULL,
                UNIQUE(artifact_id, version)
            );

            CREATE INDEX IF NOT EXISTS idx_artifacts_room ON artifacts(room_id, pinned DESC, updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_artifact_revisions_art ON artifact_revisions(artifact_id, version DESC);

            CREATE TABLE IF NOT EXISTS app_settings (
                key        TEXT PRIMARY KEY,
                value_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS pending_turns (
                id             TEXT NOT NULL,
                room_id        TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
                agent_handle   TEXT NOT NULL,
                chain_id       TEXT NOT NULL,
                prompt         TEXT NOT NULL,
                image_path     TEXT,
                trigger_msg_id TEXT,
                reply_to_id    TEXT,
                role_label     TEXT NOT NULL,
                outcome        TEXT NOT NULL,
                error_message  TEXT NOT NULL,
                failed_model   TEXT,
                created_at     INTEGER NOT NULL,
                PRIMARY KEY (room_id, agent_handle)
            );
            CREATE INDEX IF NOT EXISTS idx_pending_turns_room ON pending_turns(room_id, created_at ASC);",
        )?;
        // R-31: Two-tier collaboration & resilience policy overrides (global -> room -> agent)
        Self::ensure_column(
            &conn,
            "rooms",
            "policy_overrides_json",
            "ALTER TABLE rooms ADD COLUMN policy_overrides_json TEXT NOT NULL DEFAULT '{}'",
        )?;
        Self::ensure_column(
            &conn,
            "agents",
            "fallback_models_json",
            "ALTER TABLE agents ADD COLUMN fallback_models_json TEXT",
        )?;
        Ok(())
    }

    fn ensure_column(conn: &Connection, table: &str, column: &str, alter_sql: &str) -> Result<()> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let exists = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(|r| r.ok())
            .any(|name| name == column);
        if !exists {
            conn.execute(alter_sql, [])?;
        }
        Ok(())
    }

    /// Lock the underlying connection, mapping a poisoned mutex to an error.
    fn conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| anyhow::anyhow!("database connection mutex poisoned"))
    }
}

// ---------------------------------------------------------------------------
// Rooms
// ---------------------------------------------------------------------------

impl Db {
    pub fn create_room(&self, room: &Room) -> Result<()> {
        let conn = self.conn()?;
        let cold_limit = room.cold_start_context_limit.clamp(2, 30);
        let budget = if room.run_budget_secs == 0 {
            crate::models::DEFAULT_RUN_BUDGET_SECS
        } else {
            room.run_budget_secs.clamp(120, 7200)
        } as i64;
        conn.execute(
            "INSERT INTO rooms (id, name, repo_path, base_branch, collab_mode, lead_agent_id,
                                max_auto_hops, anti_sycophancy, roundtable_all, rolling_summary, pinned_context,
                                compact_summary, compacted_before_seq,
                                cold_start_context_limit, run_budget_secs, verify_command,
                                worktree_env_files, local_only, policy_overrides_json, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
            params![
                room.id,
                room.name,
                room.repo_path,
                room.base_branch,
                room.collab_mode.as_str(),
                room.lead_agent_id.as_deref(),
                room.max_auto_hops,
                room.anti_sycophancy,
                room.roundtable_all,
                room.rolling_summary,
                room.pinned_context,
                room.compact_summary,
                room.compacted_before_seq,
                cold_limit,
                budget,
                room.verify_command,
                to_json(&room.worktree_env_files)?,
                room.local_only,
                to_json(&room.policy_overrides)?,
                room.status.as_str(),
                room.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_rooms(&self) -> Result<Vec<Room>> {
        let conn = self.conn()?;
        let mut stmt =
            conn.prepare(&format!("SELECT {ROOM_COLS} FROM rooms ORDER BY created_at ASC"))?;
        let rows = stmt
            .query_map([], room_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_room(&self, id: &str) -> Result<Option<Room>> {
        let conn = self.conn()?;
        let row = conn
            .query_row(
                &format!("SELECT {ROOM_COLS} FROM rooms WHERE id = ?1"),
                params![id],
                room_from_row,
            )
            .optional()?;
        Ok(row)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_room_settings(
        &self,
        room_id: &str,
        collab_mode: CollabMode,
        lead_agent_id: Option<&str>,
        max_auto_hops: i64,
        anti_sycophancy: bool,
        worktree_env_files: &[String],
    ) -> Result<()> {
        let clamped_hops = max_auto_hops.clamp(-1, 50);
        let prev_room = self.get_room(room_id)?;
        let conn = self.conn()?;
        conn.execute(
            "UPDATE rooms
             SET collab_mode = ?2, lead_agent_id = ?3, max_auto_hops = ?4,
                 anti_sycophancy = ?5, worktree_env_files = ?6
             WHERE id = ?1",
            params![
                room_id,
                collab_mode.as_str(),
                lead_agent_id,
                clamped_hops,
                anti_sycophancy,
                to_json(&worktree_env_files.to_vec())?,
            ],
        )?;
        // Only record a per-room `max_auto_hops` override when the caller explicitly changed it,
        // so unrelated room edits (mode/strict toggle) never break global-default inheritance.
        if let Some(prev) = prev_room {
            if prev.max_auto_hops != clamped_hops {
                let mut ov = prev.policy_overrides;
                ov.max_auto_hops = Some(clamped_hops);
                conn.execute(
                    "UPDATE rooms SET policy_overrides_json = ?2 WHERE id = ?1",
                    params![room_id, to_json(&ov)?],
                )?;
            }
        }
        Ok(())
    }

    pub fn set_room_local_only(&self, room_id: &str, local_only: bool) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE rooms SET local_only = ?2 WHERE id = ?1",
            params![room_id, local_only],
        )?;
        Ok(())
    }

    pub fn set_room_roundtable_all(&self, room_id: &str, roundtable_all: bool) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE rooms SET roundtable_all = ?2 WHERE id = ?1",
            params![room_id, roundtable_all],
        )?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Two-tier Collaboration & Resilience Policies (R-31)
    // -----------------------------------------------------------------------

    pub fn get_collab_policy_defaults(&self) -> Result<CollabPolicy> {
        let conn = self.conn()?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM app_settings WHERE key = 'collab_policy_defaults'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let parsed: CollabPolicy = raw
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Ok(parsed.sanitized())
    }

    pub fn set_collab_policy_defaults(&self, policy: &CollabPolicy) -> Result<()> {
        let clean = policy.clone().sanitized();
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO app_settings (key, value_json, updated_at)
             VALUES ('collab_policy_defaults', ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET
                 value_json = excluded.value_json,
                 updated_at = excluded.updated_at",
            params![to_json(&clean)?, now_ms()],
        )?;
        Ok(())
    }

    pub fn update_room_policy_overrides(
        &self,
        room_id: &str,
        overrides: &RoomPolicyOverrides,
    ) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE rooms SET policy_overrides_json = ?2 WHERE id = ?1",
            params![room_id, to_json(overrides)?],
        )?;
        Ok(())
    }

    /// Resolve effective policy for `room_id`: Global Defaults -> Room Overrides.
    pub fn resolve_room_policy(&self, room_id: &str) -> CollabPolicy {
        let defaults = self.get_collab_policy_defaults().unwrap_or_default();
        if let Ok(Some(room)) = self.get_room(room_id) {
            defaults.apply_overrides(&room.policy_overrides)
        } else {
            defaults
        }
    }

    /// Update an agent's per-room fallback model chain:
    /// - `None` = inherit global engine fallback defaults;
    /// - `Some(vec![])` = explicitly disable fallback for this agent in this room;
    /// - `Some(vec![...])` = ordered room-specific fallback models (capped at 3).
    pub fn update_agent_fallback_models(
        &self,
        room_id: &str,
        agent_id: &str,
        fallbacks: Option<Vec<String>>,
    ) -> Result<()> {
        let serialized: Option<String> = match fallbacks {
            None => None,
            Some(list) => {
                let mut dedup: Vec<String> = Vec::new();
                for item in list {
                    let t = item.trim();
                    if !t.is_empty() && !dedup.iter().any(|x| x == t) {
                        dedup.push(t.to_string());
                        if dedup.len() >= 3 {
                            break;
                        }
                    }
                }
                Some(to_json(&dedup)?)
            }
        };
        let conn = self.conn()?;
        conn.execute(
            "UPDATE agents SET fallback_models_json = ?3 WHERE id = ?1 AND room_id = ?2",
            params![agent_id, room_id, serialized],
        )?;
        Ok(())
    }

    /// Resolve ordered fallback models for `agent` (per-room agent override > global engine default),
    /// excluding the agent's current primary model.
    pub fn resolve_agent_fallbacks(&self, agent: &Agent) -> Vec<String> {
        let raw = match &agent.fallback_models {
            Some(custom) => custom.clone(),
            None => {
                let defaults = self.get_collab_policy_defaults().unwrap_or_default();
                let key = canonical_engine_key(&agent.adapter_type, &agent.adapter_config);
                defaults
                    .engine_fallback_models
                    .get(&key)
                    .cloned()
                    .unwrap_or_default()
            }
        };
        let primary = agent.model.as_deref().map(str::trim).unwrap_or("");
        let mut out = Vec::new();
        for m in raw {
            let t = m.trim();
            if !t.is_empty() && t != primary && !out.iter().any(|x| x == t) {
                out.push(t.to_string());
                if out.len() >= 3 {
                    break;
                }
            }
        }
        out
    }

    pub fn update_room_repo_path(
        &self,
        room_id: &str,
        repo_path: &str,
        base_branch: &str,
    ) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE rooms SET repo_path = ?2, base_branch = ?3 WHERE id = ?1",
            params![room_id, repo_path, base_branch],
        )?;
        Ok(())
    }

    pub fn update_room_status(&self, room_id: &str, status: RoomStatus) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE rooms SET status = ?2 WHERE id = ?1",
            params![room_id, status.as_str()],
        )?;
        Ok(())
    }

    pub fn update_room_summary(&self, room_id: &str, summary: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE rooms SET rolling_summary = ?2 WHERE id = ?1",
            params![room_id, summary],
        )?;
        Ok(())
    }

    /// Persist a `/compact` result: structured archive summary + rowid waterline.
    /// Optionally clears the 5-line `rolling_summary` so the old mechanical digest
    /// is not injected alongside the new compact summary.
    pub fn set_room_compact(
        &self,
        room_id: &str,
        compact_summary: &str,
        compacted_before_seq: i64,
        clear_rolling: bool,
    ) -> Result<()> {
        let conn = self.conn()?;
        if clear_rolling {
            conn.execute(
                "UPDATE rooms
                 SET compact_summary = ?2, compacted_before_seq = ?3, rolling_summary = ''
                 WHERE id = ?1",
                params![room_id, compact_summary, compacted_before_seq],
            )?;
        } else {
            conn.execute(
                "UPDATE rooms SET compact_summary = ?2, compacted_before_seq = ?3 WHERE id = ?1",
                params![room_id, compact_summary, compacted_before_seq],
            )?;
        }
        Ok(())
    }

    /// Manually edit / clear the archived compact summary (keeps the waterline intact).
    pub fn update_room_compact_summary(&self, room_id: &str, compact_summary: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE rooms SET compact_summary = ?2 WHERE id = ?1",
            params![room_id, compact_summary],
        )?;
        Ok(())
    }

    pub fn update_room_context(
        &self,
        room_id: &str,
        pinned_context: &str,
        rolling_summary: &str,
        cold_start_context_limit: i64,
        run_budget_secs: Option<u64>,
    ) -> Result<()> {
        let conn = self.conn()?;
        let clamped = cold_start_context_limit.clamp(2, 30);
        if let Some(budget) = run_budget_secs {
            let clamped_budget = budget.clamp(120, 7200) as i64;
            conn.execute(
                "UPDATE rooms
                 SET pinned_context = ?2, rolling_summary = ?3,
                     cold_start_context_limit = ?4, run_budget_secs = ?5
                 WHERE id = ?1",
                params![room_id, pinned_context, rolling_summary, clamped, clamped_budget],
            )?;
        } else {
            conn.execute(
                "UPDATE rooms
                 SET pinned_context = ?2, rolling_summary = ?3, cold_start_context_limit = ?4
                 WHERE id = ?1",
                params![room_id, pinned_context, rolling_summary, clamped],
            )?;
        }
        Ok(())
    }

    pub fn delete_room(&self, room_id: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute("DELETE FROM rooms WHERE id = ?1", params![room_id])?;
        Ok(())
    }

    pub fn delete_agent(&self, agent_id: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute("DELETE FROM agents WHERE id = ?1", params![agent_id])?;
        Ok(())
    }

    pub fn clear_room_messages(&self, room_id: &str) -> Result<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM messages WHERE room_id = ?1", params![room_id])?;
        tx.execute("DELETE FROM turn_chains WHERE room_id = ?1", params![room_id])?;
        tx.execute("DELETE FROM queued_turns WHERE room_id = ?1", params![room_id])?;
        tx.execute(
            "UPDATE rooms SET rolling_summary = '', compact_summary = '', compacted_before_seq = 0, status = 'idle' WHERE id = ?1",
            params![room_id],
        )?;
        tx.execute(
            "UPDATE agents SET external_session_id = NULL, status = 'idle', last_seen_seq = 0 WHERE room_id = ?1",
            params![room_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Insert the three default agents for a freshly created room and set the
    /// room's `lead_agent_id` to `@agy`'s id. Returns the inserted agents.
    /// `@agy` (MCP client, read-only, lead), `@hermes-arch` (read-only,
    /// high reasoning) and `@hermes-coder` (worktree, medium reasoning).
    pub fn seed_default_agents(&self, room_id: &str) -> Result<Vec<Agent>> {
        let now = now_ms();
        let make = |handle: &str,
                        display_name: &str,
                        adapter_type: &str,
                        write_mode: WriteMode,
                        reasoning: Option<&str>| Agent {
            id: new_id(),
            room_id: room_id.to_string(),
            handle: handle.to_string(),
            display_name: display_name.to_string(),
            adapter_type: adapter_type.to_string(),
            model: None,
            reasoning: reasoning.map(|s| s.to_string()),
            write_mode,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: serde_json::json!({}),
            capabilities: serde_json::json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };

        // `@agy` is the lead agent (referenced by rooms.lead_agent_id).
        let mut agy = make(
            "agy",
            "AGY (Lead)",
            adapter::MCP_CLIENT,
            WriteMode::ReadOnly,
            None,
        );
        agy.capabilities = serde_json::json!({ "lead": true, "created_at": now });
        let arch = make(
            "hermes-arch",
            "Hermes Architect",
            adapter::CLI_HERMES,
            WriteMode::ReadOnly,
            Some("high"),
        );
        let coder = make(
            "hermes-coder",
            "Hermes Coder",
            adapter::CLI_HERMES,
            WriteMode::Worktree,
            Some("medium"),
        );

        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        for agent in [&agy, &arch, &coder] {
            tx.execute(
                "INSERT INTO agents (id, room_id, handle, display_name, adapter_type, model,
                                     reasoning, write_mode, system_prompt, external_session_id,
                                     adapter_config_json, capabilities_json, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(room_id, handle) DO UPDATE SET
                     display_name = excluded.display_name,
                     adapter_type = excluded.adapter_type,
                     model = excluded.model,
                     reasoning = excluded.reasoning,
                     write_mode = excluded.write_mode,
                     system_prompt = excluded.system_prompt,
                     adapter_config_json = excluded.adapter_config_json,
                     capabilities_json = excluded.capabilities_json",
                params![
                    agent.id,
                    agent.room_id,
                    agent.handle,
                    agent.display_name,
                    agent.adapter_type,
                    agent.model.as_deref(),
                    agent.reasoning.as_deref(),
                    agent.write_mode.as_str(),
                    agent.system_prompt,
                    agent.external_session_id.as_deref(),
                    to_json(&agent.adapter_config)?,
                    to_json(&agent.capabilities)?,
                    agent.status.as_str(),
                ],
            )?;
        }

        let lead_id: String = tx.query_row(
            "SELECT id FROM agents WHERE room_id = ?1 AND handle = 'agy'",
            params![room_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "UPDATE rooms SET lead_agent_id = ?2 WHERE id = ?1",
            params![room_id, lead_id],
        )?;
        let mut out = Vec::with_capacity(3);
        for handle in ["agy", "hermes-arch", "hermes-coder"] {
            let row = tx.query_row(
                &format!("SELECT {AGENT_COLS} FROM agents WHERE room_id = ?1 AND handle = ?2"),
                params![room_id, handle],
                agent_from_row,
            )?;
            out.push(row);
        }
        tx.commit()?;

        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Agents
// ---------------------------------------------------------------------------

impl Db {
    /// Insert or update an agent keyed by `(room_id, handle)`. Runtime state
    /// (`status`, `external_session_id`) is intentionally NOT clobbered on
    /// conflict — use the dedicated update methods for those.
    pub fn upsert_agent(&self, agent: &Agent) -> Result<()> {
        let conn = self.conn()?;
        let fb_json = match &agent.fallback_models {
            Some(v) => Some(to_json(v)?),
            None => None,
        };
        conn.execute(
            "INSERT INTO agents (id, room_id, handle, display_name, adapter_type, model,
                                 reasoning, write_mode, system_prompt, external_session_id,
                                 adapter_config_json, capabilities_json, status, fallback_models_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(room_id, handle) DO UPDATE SET
                 display_name = excluded.display_name,
                 adapter_type = excluded.adapter_type,
                 model = excluded.model,
                 reasoning = excluded.reasoning,
                 write_mode = excluded.write_mode,
                 system_prompt = excluded.system_prompt,
                 adapter_config_json = excluded.adapter_config_json,
                 capabilities_json = excluded.capabilities_json",
            params![
                agent.id,
                agent.room_id,
                agent.handle,
                agent.display_name,
                agent.adapter_type,
                agent.model.as_deref(),
                agent.reasoning.as_deref(),
                agent.write_mode.as_str(),
                agent.system_prompt,
                agent.external_session_id.as_deref(),
                to_json(&agent.adapter_config)?,
                to_json(&agent.capabilities)?,
                agent.status.as_str(),
                fb_json,
            ],
        )?;
        Ok(())
    }

    pub fn list_agents(&self, room_id: &str) -> Result<Vec<Agent>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {AGENT_COLS} FROM agents WHERE room_id = ?1 ORDER BY sort_order ASC, rowid ASC"
        ))?;
        let rows = stmt
            .query_map(params![room_id], agent_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn reorder_agents(&self, room_id: &str, agent_ids: &[String]) -> Result<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        for (idx, aid) in agent_ids.iter().enumerate() {
            tx.execute(
                "UPDATE agents SET sort_order = ?1 WHERE id = ?2 AND room_id = ?3",
                params![idx as i64, aid, room_id],
            )?;
        }
        // Rank #1 is always the room's Lead so sidebar drag order and Lead mode stay 100% synced.
        if let Some(first_id) = agent_ids.first() {
            tx.execute(
                "UPDATE rooms SET lead_agent_id = ?1 WHERE id = ?2",
                params![first_id, room_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Upgrade an existing CLI agent in-place to `cli_acp` with the given ACP preset
    /// while preserving `bin_path`, `node_id`, `strict_review`, handle, and sort order.
    pub fn switch_agent_to_acp(&self, room_id: &str, agent_id: &str, acp_preset: &str) -> Result<()> {
        let conn = self.conn()?;
        let existing_cfg: Option<String> = conn
            .query_row(
                "SELECT adapter_config_json FROM agents WHERE id = ?1 AND room_id = ?2",
                params![agent_id, room_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(raw) = existing_cfg else {
            anyhow::bail!("agent not found");
        };
        let mut cfg: serde_json::Value =
            serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({}));
        if let Some(obj) = cfg.as_object_mut() {
            obj.insert("preset".to_string(), serde_json::json!(acp_preset));
        }
        conn.execute(
            "UPDATE agents SET adapter_type = ?1, adapter_config_json = ?2, external_session_id = NULL WHERE id = ?3 AND room_id = ?4",
            params![
                crate::models::adapter::CLI_ACP,
                serde_json::to_string(&cfg)?,
                agent_id,
                room_id
            ],
        )?;
        Ok(())
    }

    pub fn get_agent_by_handle(&self, room_id: &str, handle: &str) -> Result<Option<Agent>> {
        let conn = self.conn()?;
        let row = conn
            .query_row(
                &format!("SELECT {AGENT_COLS} FROM agents WHERE room_id = ?1 AND handle = ?2"),
                params![room_id, handle],
                agent_from_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn update_agent_status(&self, agent_id: &str, status: AgentStatus) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE agents SET status = ?2 WHERE id = ?1",
            params![agent_id, status.as_str()],
        )?;
        Ok(())
    }

    pub fn update_agent_session(&self, agent_id: &str, session_id: Option<&str>) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE agents SET external_session_id = ?2 WHERE id = ?1",
            params![agent_id, session_id],
        )?;
        Ok(())
    }

    /// Update an agent's model & reasoning override while strictly preserving
    /// `external_session_id` and `last_seen_seq` so live conversation context stays intact (R-26).
    pub fn update_agent_model(
        &self,
        room_id: &str,
        agent_id: &str,
        model: Option<&str>,
        reasoning: Option<&str>,
    ) -> Result<()> {
        let norm_model = model.map(str::trim).filter(|s| !s.is_empty());
        let norm_reasoning = reasoning.map(str::trim).filter(|s| !s.is_empty());
        let conn = self.conn()?;
        conn.execute(
            "UPDATE agents SET model = ?3, reasoning = ?4 WHERE id = ?1 AND room_id = ?2",
            params![agent_id, room_id, norm_model, norm_reasoning],
        )?;
        Ok(())
    }

    pub fn update_agent_write_mode(&self, agent_id: &str, mode: WriteMode) -> Result<()> {
        let conn = self.conn()?;
        // Switching write_mode changes CLI `--in` cwd (main repo <-> worktree), so clear
        // `external_session_id` and `last_seen_seq` to prevent resume cwd-mismatch errors.
        conn.execute(
            "UPDATE agents SET write_mode = ?2, external_session_id = NULL, last_seen_seq = 0 WHERE id = ?1",
            params![agent_id, mode.as_str()],
        )?;
        Ok(())
    }

    pub fn reset_room_agent_sessions(&self, room_id: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE agents SET external_session_id = NULL, last_seen_seq = 0 WHERE room_id = ?1",
            params![room_id],
        )?;
        Ok(())
    }

    /// Monotonically advance an agent's read watermark (`MAX(last_seen_seq, seq)`).
    /// Concurrent or older exiting runs can never regress the cursor.
    pub fn advance_agent_seen_seq(&self, agent_id: &str, seq: i64) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE agents SET last_seen_seq = MAX(last_seen_seq, ?2) WHERE id = ?1",
            params![agent_id, seq],
        )?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Worktrees
// ---------------------------------------------------------------------------

impl Db {
    pub fn insert_worktree(&self, wt: &WorktreeRecord) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO worktrees (id, room_id, agent_id, branch_name, worktree_path,
                                    base_commit, verify_status, verify_summary_json, status,
                                    created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                wt.id,
                wt.room_id,
                wt.agent_id,
                wt.branch_name,
                wt.worktree_path,
                wt.base_commit,
                wt.verify_status.as_str(),
                wt.verify_summary.as_ref().map(to_json).transpose()?,
                wt.status.as_str(),
                wt.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_worktrees(&self, room_id: &str) -> Result<Vec<WorktreeRecord>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {WORKTREE_COLS} FROM worktrees WHERE room_id = ?1 ORDER BY created_at ASC"
        ))?;
        let rows = stmt
            .query_map(params![room_id], worktree_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_active_worktree_for_agent(
        &self,
        room_id: &str,
        agent_id: &str,
    ) -> Result<Option<WorktreeRecord>> {
        let conn = self.conn()?;
        let row = conn
            .query_row(
                &format!(
                    "SELECT {WORKTREE_COLS} FROM worktrees
                     WHERE room_id = ?1 AND agent_id = ?2 AND status = 'active'
                     ORDER BY created_at DESC LIMIT 1"
                ),
                params![room_id, agent_id],
                worktree_from_row,
            )
            .optional()?;
        Ok(row)
    }

    pub fn update_worktree_status(&self, id: &str, status: WorktreeStatus) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE worktrees SET status = ?2 WHERE id = ?1",
            params![id, status.as_str()],
        )?;
        Ok(())
    }

    pub fn update_worktree_verify(
        &self,
        id: &str,
        verify_status: VerifyStatus,
        summary: Option<&serde_json::Value>,
    ) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE worktrees SET verify_status = ?2, verify_summary_json = ?3 WHERE id = ?1",
            params![
                id,
                verify_status.as_str(),
                summary.map(to_json).transpose()?,
            ],
        )?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Turn chains
// ---------------------------------------------------------------------------

impl Db {
    pub fn create_chain(&self, chain: &TurnChain) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO turn_chains (id, room_id, root_message_id, auto_hops, status,
                                      pending_plan_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                chain.id,
                chain.room_id,
                chain.root_message_id,
                chain.auto_hops,
                chain.status.as_str(),
                chain.pending_plan.as_ref().map(to_json).transpose()?,
                chain.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_chain(&self, id: &str) -> Result<Option<TurnChain>> {
        let conn = self.conn()?;
        let row = conn
            .query_row(
                &format!("SELECT {CHAIN_COLS} FROM turn_chains WHERE id = ?1"),
                params![id],
                chain_from_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Bump the chain's auto-hop counter and return the new value.
    pub fn increment_chain_hops(&self, id: &str) -> Result<i64> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE turn_chains SET auto_hops = auto_hops + 1 WHERE id = ?1",
            params![id],
        )?;
        let hops: i64 = conn.query_row(
            "SELECT auto_hops FROM turn_chains WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        Ok(hops)
    }

    pub fn update_chain_status(&self, id: &str, status: ChainStatus) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE turn_chains SET status = ?2 WHERE id = ?1",
            params![id, status.as_str()],
        )?;
        Ok(())
    }

    pub fn set_chain_pending_plan(
        &self,
        id: &str,
        plan: Option<&DispatchPlan>,
    ) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE turn_chains SET pending_plan_json = ?2 WHERE id = ?1",
            params![id, plan.map(to_json).transpose()?],
        )?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

impl Db {
    pub fn insert_message(&self, msg: &Message) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO messages (id, room_id, chain_id, reply_to_id, sender_handle, msg_type,
                                   mentions_json, summary_text, detail_json, is_resolved,
                                   created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                msg.id,
                msg.room_id,
                msg.chain_id.as_deref(),
                msg.reply_to_id.as_deref(),
                msg.sender_handle,
                msg.msg_type.as_str(),
                to_json(&msg.mentions)?,
                msg.summary_text,
                msg.detail.as_ref().map(to_json).transpose()?,
                msg.is_resolved,
                msg.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_message_by_id(&self, msg_id: &str) -> Result<Option<Message>> {
        let conn = self.conn()?;
        let row = conn
            .query_row(
                &format!("SELECT {MESSAGE_COLS} FROM messages WHERE id = ?1"),
                params![msg_id],
                message_from_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Return the most recent `limit` messages in chronological (ascending)
    /// order, optionally only those created after `since_created_at`.
    pub fn list_messages(
        &self,
        room_id: &str,
        limit: usize,
        since_created_at: Option<i64>,
    ) -> Result<Vec<Message>> {
        let conn = self.conn()?;
        let mut rows: Vec<Message>;
        match since_created_at {
            Some(ts) => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {MESSAGE_COLS} FROM messages
                     WHERE room_id = ?1 AND created_at > ?2
                     ORDER BY rowid DESC LIMIT ?3"
                ))?;
                rows = stmt
                    .query_map(params![room_id, ts, limit], message_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
            }
            None => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {MESSAGE_COLS} FROM messages
                     WHERE room_id = ?1
                     ORDER BY rowid DESC LIMIT ?2"
                ))?;
                rows = stmt
                    .query_map(params![room_id, limit], message_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
            }
        }
        rows.reverse();
        Ok(rows)
    }

    /// Latest SQLite `rowid` sequence number for messages in a room (0 if empty).
    pub fn latest_room_message_seq(&self, room_id: &str) -> Result<i64> {
        let conn = self.conn()?;
        let seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(rowid), 0) FROM messages WHERE room_id = ?1",
            params![room_id],
            |row| row.get(0),
        )?;
        Ok(seq)
    }

    pub fn get_message_seq(&self, msg_id: &str) -> Result<Option<i64>> {
        let conn = self.conn()?;
        let seq = conn
            .query_row(
                "SELECT rowid FROM messages WHERE id = ?1",
                params![msg_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(seq)
    }

    /// Returns true if a message represents an invalid/failed turn (`transient_error`,
    /// `model_invalid`, `account_error`, `timeout`, `cancelled`) that must NEVER pollute future context.
    pub fn is_invalid_turn_message(msg: &Message) -> bool {
        let Some(outcome) = msg
            .detail
            .as_ref()
            .and_then(|d| d.get("turn_outcome"))
            .and_then(|v| v.as_str())
        else {
            return false;
        };
        matches!(
            outcome,
            "transient_error" | "model_invalid" | "account_error" | "timeout" | "cancelled"
        )
    }

    const SQL_EXCLUDE_INVALID_TURN: &'static str =
        " AND (detail_json IS NULL OR COALESCE(json_extract(detail_json, '$.turn_outcome'), 'valid') NOT IN ('transient_error', 'model_invalid', 'account_error', 'timeout', 'cancelled'))";

    /// Strictly ordered unread delta messages (`rowid > after_seq`), filtering out
    /// transient UI `status_capsule` noise and invalid failed turns directly in SQL before `LIMIT`.
    pub fn list_messages_after_seq(
        &self,
        room_id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<(i64, Message)>> {
        let conn = self.conn()?;
        let sql = format!(
            "SELECT rowid AS _seq, {MESSAGE_COLS} FROM messages
             WHERE room_id = ?1 AND rowid > ?2 AND msg_type != 'status_capsule'{}
             ORDER BY rowid DESC LIMIT ?3",
            Self::SQL_EXCLUDE_INVALID_TURN
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows: Vec<(i64, Message)> = stmt
            .query_map(params![room_id, after_seq, limit], |row| {
                Ok((row.get::<_, i64>("_seq")?, message_from_row(row)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(_, m)| !Self::is_invalid_turn_message(m))
            .collect();
        rows.reverse();
        Ok(rows)
    }

    /// Recent substantive messages strictly after `after_seq` (excluding `status_capsule`,
    /// `@system` noise, and invalid failed turns in SQL before `LIMIT`) in chronological order.
    pub fn list_substantive_messages_after(
        &self,
        room_id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<(i64, Message)>> {
        let conn = self.conn()?;
        let sql = format!(
            "SELECT rowid AS _seq, {MESSAGE_COLS} FROM messages
             WHERE room_id = ?1 AND rowid > ?2 AND msg_type != 'status_capsule' AND sender_handle != 'system'{}
             ORDER BY rowid DESC LIMIT ?3",
            Self::SQL_EXCLUDE_INVALID_TURN
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows: Vec<(i64, Message)> = stmt
            .query_map(params![room_id, after_seq, limit], |row| {
                Ok((row.get::<_, i64>("_seq")?, message_from_row(row)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(_, m)| !Self::is_invalid_turn_message(m))
            .collect();
        rows.reverse();
        Ok(rows)
    }

    /// Recent substantive messages (excluding `status_capsule`, `@system` noise, and invalid failed turns
    /// directly in SQL before `LIMIT`) in chronological order.
    pub fn list_recent_substantive_messages(
        &self,
        room_id: &str,
        limit: usize,
    ) -> Result<Vec<(i64, Message)>> {
        let conn = self.conn()?;
        let sql = format!(
            "SELECT rowid AS _seq, {MESSAGE_COLS} FROM messages
             WHERE room_id = ?1 AND msg_type != 'status_capsule' AND sender_handle != 'system'{}
             ORDER BY rowid DESC LIMIT ?2",
            Self::SQL_EXCLUDE_INVALID_TURN
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows: Vec<(i64, Message)> = stmt
            .query_map(params![room_id, limit], |row| {
                Ok((row.get::<_, i64>("_seq")?, message_from_row(row)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(_, m)| !Self::is_invalid_turn_message(m))
            .collect();
        rows.reverse();
        Ok(rows)
    }

    // -----------------------------------------------------------------------
    // Persisted Pending Failed Turns (P1 #6: survive restart, no dead buttons)
    // -----------------------------------------------------------------------

    pub fn upsert_pending_turn(&self, rec: &PendingTurnRecord) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO pending_turns (
                 id, room_id, agent_handle, chain_id, prompt, image_path,
                 trigger_msg_id, reply_to_id, role_label, outcome,
                 error_message, failed_model, created_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(room_id, agent_handle) DO UPDATE SET
                 id = excluded.id,
                 chain_id = excluded.chain_id,
                 prompt = excluded.prompt,
                 image_path = excluded.image_path,
                 trigger_msg_id = excluded.trigger_msg_id,
                 reply_to_id = excluded.reply_to_id,
                 role_label = excluded.role_label,
                 outcome = excluded.outcome,
                 error_message = excluded.error_message,
                 failed_model = excluded.failed_model,
                 created_at = excluded.created_at",
            params![
                rec.id,
                rec.room_id,
                rec.agent_handle.to_ascii_lowercase(),
                rec.chain_id,
                rec.prompt,
                rec.image_path.as_deref(),
                rec.trigger_msg_id.as_deref(),
                rec.reply_to_id.as_deref(),
                rec.role_label,
                rec.outcome,
                rec.error_message,
                rec.failed_model.as_deref(),
                rec.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn delete_pending_turn(&self, room_id: &str, agent_handle: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM pending_turns WHERE room_id = ?1 AND agent_handle = ?2",
            params![room_id, agent_handle.trim().to_ascii_lowercase()],
        )?;
        Ok(())
    }

    pub fn delete_pending_turns_for_room(&self, room_id: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM pending_turns WHERE room_id = ?1",
            params![room_id],
        )?;
        Ok(())
    }

    pub fn list_all_pending_turns(&self) -> Result<Vec<PendingTurnRecord>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, room_id, agent_handle, chain_id, prompt, image_path,
                    trigger_msg_id, reply_to_id, role_label, outcome,
                    error_message, failed_model, created_at
             FROM pending_turns
             ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(PendingTurnRecord {
                    id: row.get(0)?,
                    room_id: row.get(1)?,
                    agent_handle: row.get(2)?,
                    chain_id: row.get(3)?,
                    prompt: row.get(4)?,
                    image_path: row.get(5)?,
                    trigger_msg_id: row.get(6)?,
                    reply_to_id: row.get(7)?,
                    role_label: row.get(8)?,
                    outcome: row.get(9)?,
                    error_message: row.get(10)?,
                    failed_model: row.get(11)?,
                    created_at: row.get(12)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Anchor neighborhood window around a quoted message (`before_n` prior substantive messages
    /// + the anchor message itself + `after_n` subsequent substantive messages), strictly ordered.
    pub fn list_messages_around_id(
        &self,
        room_id: &str,
        target_msg_id: &str,
        before_n: usize,
        after_n: usize,
    ) -> Result<Vec<(i64, Message)>> {
        self.list_messages_around_id_filtered(room_id, target_msg_id, before_n, after_n, false)
    }

    /// Anchor neighborhood window with optional exclusion of `@system` noise (used for prompt context).
    pub fn list_messages_around_id_filtered(
        &self,
        room_id: &str,
        target_msg_id: &str,
        before_n: usize,
        after_n: usize,
        exclude_system: bool,
    ) -> Result<Vec<(i64, Message)>> {
        let conn = self.conn()?;
        let anchor_seq: Option<i64> = conn
            .query_row(
                "SELECT rowid FROM messages WHERE room_id = ?1 AND id = ?2",
                params![room_id, target_msg_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(seq) = anchor_seq else {
            return Ok(Vec::new());
        };
        let sys_clause = if exclude_system {
            " AND sender_handle != 'system'"
        } else {
            ""
        };

        let mut before_stmt = conn.prepare(&format!(
            "SELECT rowid AS _seq, {MESSAGE_COLS} FROM messages
             WHERE room_id = ?1 AND rowid < ?2 AND msg_type != 'status_capsule'{sys_clause}
             ORDER BY rowid DESC LIMIT ?3"
        ))?;
        let mut before = before_stmt
            .query_map(params![room_id, seq, before_n], |row| {
                Ok((row.get::<_, i64>("_seq")?, message_from_row(row)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        before.reverse();

        let anchor = conn.query_row(
            &format!(
                "SELECT rowid AS _seq, {MESSAGE_COLS} FROM messages WHERE room_id = ?1 AND rowid = ?2"
            ),
            params![room_id, seq],
            |row| Ok((row.get::<_, i64>("_seq")?, message_from_row(row)?)),
        )?;

        let mut after_stmt = conn.prepare(&format!(
            "SELECT rowid AS _seq, {MESSAGE_COLS} FROM messages
             WHERE room_id = ?1 AND rowid > ?2 AND msg_type != 'status_capsule'{sys_clause}
             ORDER BY rowid ASC LIMIT ?3"
        ))?;
        let after = after_stmt
            .query_map(params![room_id, seq, after_n], |row| {
                Ok((row.get::<_, i64>("_seq")?, message_from_row(row)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut out = Vec::with_capacity(before.len() + 1 + after.len());
        out.extend(before);
        out.push(anchor);
        out.extend(after);
        Ok(out)
    }

    /// Unresolved `dispatch_plan` / `decision_card` messages, optionally
    /// scoped to a single room, oldest first.
    pub fn list_pending_decisions(&self, room_id: Option<&str>) -> Result<Vec<Message>> {
        let conn = self.conn()?;
        let mut rows: Vec<Message>;
        match room_id {
            Some(rid) => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {MESSAGE_COLS} FROM messages
                     WHERE room_id = ?1 AND is_resolved = 0
                       AND msg_type IN ('dispatch_plan', 'decision_card')
                     ORDER BY created_at ASC, id ASC"
                ))?;
                rows = stmt
                    .query_map(params![rid], message_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
            }
            None => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {MESSAGE_COLS} FROM messages
                     WHERE is_resolved = 0
                       AND msg_type IN ('dispatch_plan', 'decision_card')
                     ORDER BY created_at ASC, id ASC"
                ))?;
                rows = stmt
                    .query_map([], message_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
            }
        }
        rows.sort_by_key(|m| m.created_at);
        Ok(rows)
    }

    pub fn mark_message_resolved(&self, msg_id: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE messages SET is_resolved = 1 WHERE id = ?1",
            params![msg_id],
        )?;
        Ok(())
    }

    pub fn update_message_detail(
        &self,
        msg_id: &str,
        summary_text: &str,
        detail: Option<&serde_json::Value>,
    ) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE messages SET summary_text = ?2, detail_json = ?3 WHERE id = ?1",
            params![msg_id, summary_text, detail.map(to_json).transpose()?],
        )?;
        Ok(())
    }

    /// R-24: Mark a message as recalled (converting it to a resolved `status_capsule`
    /// while preserving original payload inside `detail` so the user can click "Re-edit").
    pub fn recall_message(
        &self,
        room_id: &str,
        msg_id: &str,
        summary_text: &str,
        detail: &serde_json::Value,
    ) -> Result<bool> {
        let conn = self.conn()?;
        let affected = conn.execute(
            "UPDATE messages
             SET msg_type = 'status_capsule', summary_text = ?3, detail_json = ?4, is_resolved = 1
             WHERE id = ?1 AND room_id = ?2",
            params![msg_id, room_id, summary_text, to_json(detail)?],
        )?;
        Ok(affected > 0)
    }

    /// R-24: Permanently remove a single message from a room (`reply_to_id` references cascade to NULL).
    pub fn delete_message(&self, room_id: &str, msg_id: &str) -> Result<bool> {
        let conn = self.conn()?;
        let affected = conn.execute(
            "DELETE FROM messages WHERE id = ?1 AND room_id = ?2",
            params![msg_id, room_id],
        )?;
        Ok(affected > 0)
    }
}

// ---------------------------------------------------------------------------
// Usage ledger
// ---------------------------------------------------------------------------

impl Db {
    pub fn record_usage(&self, entry: &UsageEntry) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO usage_ledger (date_str, room_id, agent_handle, model, input_tokens,
                                       output_tokens, cost_usd, source, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                entry.date_str,
                entry.room_id.as_deref(),
                entry.agent_handle,
                entry.model.as_deref(),
                entry.input_tokens,
                entry.output_tokens,
                entry.cost_usd,
                entry.source,
                now_ms(),
            ],
        )?;
        Ok(())
    }

    pub fn get_usage_summary(&self, date_str: &str) -> Result<UsageSummary> {
        let conn = self.conn()?;
        let (total_cost_usd, input_tokens, output_tokens, calls): (f64, i64, i64, i64) = conn
            .query_row(
                "SELECT COALESCE(SUM(cost_usd), 0), COALESCE(SUM(input_tokens), 0),
                        COALESCE(SUM(output_tokens), 0), COUNT(*)
                 FROM usage_ledger WHERE date_str = ?1",
                params![date_str],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        Ok(UsageSummary {
            date_str: date_str.to_string(),
            total_cost_usd,
            input_tokens,
            output_tokens,
            calls,
        })
    }
}

// ---------------------------------------------------------------------------
// Crash recovery
// ---------------------------------------------------------------------------

impl Db {
    /// Reconcile state left behind by an interrupted run. Returns
    /// `(rooms_recovered, agents_recovered)`.
    pub fn recover_interrupted_on_startup(&self) -> Result<(usize, usize)> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let rooms = tx.execute(
            "UPDATE rooms SET status = 'interrupted' WHERE status = 'running'",
            params![],
        )?;
        let agents = tx.execute(
            "UPDATE agents SET status = 'idle' WHERE status IN ('thinking', 'working')",
            params![],
        )?;
        tx.commit()?;
        Ok((rooms, agents))
    }
}

// ---------------------------------------------------------------------------
// Skills & MCP registry
// ---------------------------------------------------------------------------

impl Db {
    pub fn upsert_skill(&self, skill: &SkillRecord) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO skills_registry (name, scope, canonical_path, description, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(name) DO UPDATE SET
                 scope = excluded.scope,
                 canonical_path = excluded.canonical_path,
                 description = excluded.description,
                 updated_at = excluded.updated_at",
            params![
                skill.name,
                skill.scope,
                skill.canonical_path,
                skill.description,
                skill.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_skills(&self) -> Result<Vec<SkillRecord>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT name, scope, canonical_path, description, updated_at
             FROM skills_registry ORDER BY name ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(SkillRecord {
                    name: row.get(0)?,
                    scope: row.get(1)?,
                    canonical_path: row.get(2)?,
                    description: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn upsert_mcp_server(&self, server: &McpServerRecord) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO mcp_servers_registry (id, transport, config_json, lazy,
                                               allowed_agents_json, enabled)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                 transport = excluded.transport,
                 config_json = excluded.config_json,
                 lazy = excluded.lazy,
                 allowed_agents_json = excluded.allowed_agents_json,
                 enabled = excluded.enabled",
            params![
                server.id,
                server.transport,
                to_json(&server.config)?,
                server.lazy,
                to_json(&server.allowed_agents)?,
                server.enabled,
            ],
        )?;
        Ok(())
    }

    pub fn list_mcp_servers(&self) -> Result<Vec<McpServerRecord>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, transport, config_json, lazy, allowed_agents_json, enabled
             FROM mcp_servers_registry ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let cfg: String = row.get(2)?;
                let allowed: String = row.get(4)?;
                Ok(McpServerRecord {
                    id: row.get(0)?,
                    transport: row.get(1)?,
                    config: json_or_default(&cfg),
                    lazy: row.get(3)?,
                    allowed_agents: json_or_default(&allowed),
                    enabled: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

// ---------------------------------------------------------------------------
// Remote nodes
// ---------------------------------------------------------------------------

impl Db {
    pub fn upsert_remote_node_profile(&self, p: &RemoteNodeProfile) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO remote_nodes (
                 node_id, node_name, endpoints_json, proxy_url, transport_mode, enabled, updated_at,
                 relay_url, relay_channel, relay_secret, iroh_endpoint_id, iroh_relay_url,
                 iroh_addrs_json, auto_connect, last_connected_at, last_error
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT(node_id) DO UPDATE SET
                 node_name = excluded.node_name,
                 endpoints_json = excluded.endpoints_json,
                 proxy_url = excluded.proxy_url,
                 transport_mode = excluded.transport_mode,
                 enabled = excluded.enabled,
                 updated_at = excluded.updated_at,
                 relay_url = excluded.relay_url,
                 relay_channel = excluded.relay_channel,
                 relay_secret = COALESCE(excluded.relay_secret, remote_nodes.relay_secret),
                 iroh_endpoint_id = excluded.iroh_endpoint_id,
                 iroh_relay_url = excluded.iroh_relay_url,
                 iroh_addrs_json = excluded.iroh_addrs_json,
                 auto_connect = excluded.auto_connect,
                 last_connected_at = COALESCE(excluded.last_connected_at, remote_nodes.last_connected_at),
                 last_error = excluded.last_error",
            params![
                p.node_id,
                p.node_name,
                to_json(&p.endpoints)?,
                p.proxy_url.as_deref(),
                p.transport_mode,
                p.enabled,
                p.updated_at,
                p.relay_url.as_deref(),
                p.relay_channel.as_deref(),
                p.relay_secret.as_deref(),
                p.iroh_endpoint_id.as_deref(),
                p.iroh_relay_url.as_deref(),
                to_json(&p.iroh_addrs)?,
                p.auto_connect,
                p.last_connected_at,
                p.last_error.as_deref(),
            ],
        )?;
        Ok(())
    }

    pub fn list_remote_node_profiles(&self) -> Result<Vec<RemoteNodeProfile>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT node_id, node_name, endpoints_json, proxy_url, transport_mode, enabled,
                    updated_at, relay_url, relay_channel, relay_secret, iroh_endpoint_id,
                    iroh_relay_url, iroh_addrs_json, auto_connect, last_connected_at, last_error
             FROM remote_nodes ORDER BY node_id ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let endpoints: String = row.get(2)?;
                let iroh_addrs: String = row.get(12)?;
                Ok(RemoteNodeProfile {
                    node_id: row.get(0)?,
                    node_name: row.get(1)?,
                    endpoints: json_or_default(&endpoints),
                    proxy_url: row.get(3)?,
                    transport_mode: row.get(4)?,
                    enabled: row.get(5)?,
                    updated_at: row.get(6)?,
                    relay_url: row.get(7)?,
                    relay_channel: row.get(8)?,
                    relay_secret: row.get(9)?,
                    iroh_endpoint_id: row.get(10)?,
                    iroh_relay_url: row.get(11)?,
                    iroh_addrs: json_or_default(&iroh_addrs),
                    auto_connect: row.get(13)?,
                    last_connected_at: row.get(14)?,
                    last_error: row.get(15)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn set_remote_node_auto_connect(&self, node_id: &str, auto_connect: bool) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE remote_nodes SET auto_connect = ?2 WHERE node_id = ?1",
            params![node_id, auto_connect],
        )?;
        Ok(())
    }

    pub fn delete_remote_node_profile(&self, node_id: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM remote_nodes WHERE node_id = ?1",
            params![node_id],
        )?;
        Ok(())
    }

    pub fn update_remote_node_status(
        &self,
        node_id: &str,
        last_connected_at: Option<i64>,
        last_error: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE remote_nodes
             SET last_connected_at = COALESCE(?2, last_connected_at),
                 last_error = ?3
             WHERE node_id = ?1",
            params![node_id, last_connected_at, last_error],
        )?;
        Ok(())
    }

    pub fn get_mesh_settings(&self) -> Result<MeshSettings> {
        let conn = self.conn()?;
        let row = conn
            .query_row(
                "SELECT routing_policy, relay_mode, custom_relay_url, relay_auth_key,
                        relay_proxy_url, iroh_enabled
                 FROM mesh_settings WHERE id = 1",
                [],
                |row| {
                    let key: Option<String> = row.get(3)?;
                    let has_key = key.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false);
                    Ok(MeshSettings {
                        routing_policy: row.get(0)?,
                        relay_mode: row.get(1)?,
                        custom_relay_url: row.get(2)?,
                        relay_auth_key: key,
                        has_relay_auth_key: has_key,
                        clear_relay_auth_key: false,
                        relay_proxy_url: row.get(4)?,
                        iroh_enabled: row.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_default())
    }

    pub fn save_mesh_settings(&self, s: &MeshSettings) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO mesh_settings (
                 id, routing_policy, relay_mode, custom_relay_url, relay_auth_key,
                 relay_proxy_url, iroh_enabled, updated_at
             )
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
                 routing_policy = excluded.routing_policy,
                 relay_mode = excluded.relay_mode,
                 custom_relay_url = excluded.custom_relay_url,
                 relay_auth_key = excluded.relay_auth_key,
                 relay_proxy_url = excluded.relay_proxy_url,
                 iroh_enabled = excluded.iroh_enabled,
                 updated_at = excluded.updated_at",
            params![
                s.routing_policy,
                s.relay_mode,
                s.custom_relay_url.as_deref(),
                s.relay_auth_key.as_deref(),
                s.relay_proxy_url.as_deref(),
                s.iroh_enabled,
                now_ms(),
            ],
        )?;
        Ok(())
    }

    pub fn insert_peer_token_hash(
        &self,
        token_id: &str,
        peer_node_id: &str,
        peer_name: &str,
        token_hash: &str,
    ) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO mesh_peer_tokens (token_id, peer_node_id, peer_name, token_hash, issued_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![token_id, peer_node_id, peer_name, token_hash, now_ms()],
        )?;
        Ok(())
    }

    pub fn verify_and_touch_peer_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<AuthorizedPeerInfo>> {
        let conn = self.conn()?;
        let found = conn
            .query_row(
                "SELECT token_id, peer_node_id, peer_name, issued_at, last_used_at, revoked_at
                 FROM mesh_peer_tokens
                 WHERE token_hash = ?1 AND revoked_at IS NULL",
                params![token_hash],
                |row| {
                    Ok(AuthorizedPeerInfo {
                        token_id: row.get(0)?,
                        peer_node_id: row.get(1)?,
                        peer_name: row.get(2)?,
                        issued_at: row.get(3)?,
                        last_used_at: row.get(4)?,
                        revoked_at: row.get(5)?,
                        online: false,
                    })
                },
            )
            .optional()?;
        if let Some(ref info) = found {
            let now = now_ms();
            let _ = conn.execute(
                "UPDATE mesh_peer_tokens SET last_used_at = ?2 WHERE token_id = ?1",
                params![info.token_id, now],
            );
        }
        Ok(found)
    }

    pub fn list_authorized_peers(&self) -> Result<Vec<AuthorizedPeerInfo>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT token_id, peer_node_id, peer_name, issued_at, last_used_at, revoked_at
             FROM mesh_peer_tokens
             ORDER BY issued_at DESC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(AuthorizedPeerInfo {
                    token_id: row.get(0)?,
                    peer_node_id: row.get(1)?,
                    peer_name: row.get(2)?,
                    issued_at: row.get(3)?,
                    last_used_at: row.get(4)?,
                    revoked_at: row.get(5)?,
                    online: false,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn revoke_peer_token_by_node(&self, peer_node_id: &str) -> Result<usize> {
        let conn = self.conn()?;
        Ok(conn.execute(
            "UPDATE mesh_peer_tokens SET revoked_at = ?2
             WHERE peer_node_id = ?1 AND revoked_at IS NULL",
            params![peer_node_id, now_ms()],
        )?)
    }

    pub fn revoke_peer_token_by_id(&self, token_id: &str) -> Result<Option<String>> {
        let conn = self.conn()?;
        let node_id: Option<String> = conn
            .query_row(
                "SELECT peer_node_id FROM mesh_peer_tokens WHERE token_id = ?1",
                params![token_id],
                |row| row.get(0),
            )
            .optional()?;
        if node_id.is_some() {
            conn.execute(
                "UPDATE mesh_peer_tokens SET revoked_at = ?2 WHERE token_id = ?1",
                params![token_id, now_ms()],
            )?;
        }
        Ok(node_id)
    }
}

// ---------------------------------------------------------------------------
// Queued follow-ups (persistent per-agent queue)
// ---------------------------------------------------------------------------

impl Db {
    pub fn insert_queued_turn(&self, q: &QueuedTurnRecord) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT OR REPLACE INTO queued_turns (id, room_id, target_handle, text, image_path,
                                                  reply_to_id, mentions_json, prompt_override,
                                                  is_handoff, posted_msg_id, chain_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                q.id,
                q.room_id,
                q.target_handle,
                q.text,
                q.image_path.as_deref(),
                q.reply_to_id.as_deref(),
                to_json(&q.mentions)?,
                q.prompt_override.as_deref(),
                q.is_handoff,
                q.posted_msg_id.as_deref(),
                q.chain_id.as_deref(),
                q.created_at,
            ],
        )?;
        Ok(())
    }

    /// All persisted queued turns across every room, in insertion (`rowid`) order.
    pub fn list_all_queued_turns(&self) -> Result<Vec<QueuedTurnRecord>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, room_id, target_handle, text, image_path, reply_to_id, mentions_json,
                    prompt_override, is_handoff, posted_msg_id, chain_id, created_at
             FROM queued_turns ORDER BY rowid ASC",
        )?;
        let rows = stmt
            .query_map([], queued_turn_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn delete_queued_turn(&self, id: &str, target_handle: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM queued_turns WHERE id = ?1 AND target_handle = ?2",
            params![id, target_handle],
        )?;
        Ok(())
    }

    pub fn delete_queued_turn_by_id(&self, id: &str) -> Result<usize> {
        let conn = self.conn()?;
        Ok(conn.execute("DELETE FROM queued_turns WHERE id = ?1", params![id])?)
    }

    /// Persist `posted_msg_id` and `chain_id` on all sibling rows sharing the same queued
    /// follow-up ID via `UPDATE` (never `INSERT OR REPLACE`, which would alter `rowid` FIFO order).
    pub fn update_queued_turn_posted(
        &self,
        id: &str,
        posted_msg_id: &str,
        chain_id: &str,
    ) -> Result<usize> {
        let conn = self.conn()?;
        Ok(conn.execute(
            "UPDATE queued_turns SET posted_msg_id = ?2, chain_id = ?3 WHERE id = ?1",
            params![id, posted_msg_id, chain_id],
        )?)
    }

    pub fn delete_queued_turns_for_agent(&self, room_id: &str, target_handle: &str) -> Result<usize> {
        let conn = self.conn()?;
        Ok(conn.execute(
            "DELETE FROM queued_turns WHERE room_id = ?1 AND target_handle = ?2",
            params![room_id, target_handle],
        )?)
    }

    pub fn delete_queued_turns_for_room(&self, room_id: &str) -> Result<usize> {
        let conn = self.conn()?;
        Ok(conn.execute(
            "DELETE FROM queued_turns WHERE room_id = ?1",
            params![room_id],
        )?)
    }

    pub fn update_room_verify_command(&self, room_id: &str, command: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE rooms SET verify_command = ?1 WHERE id = ?2",
            params![command.trim(), room_id],
        )?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Artifacts & Revisions (R-18)
    // -----------------------------------------------------------------------

    pub fn list_artifacts(&self, room_id: &str) -> Result<Vec<Artifact>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT a.id, a.room_id, a.title, a.kind, a.pinned, a.active_version,
                    a.created_at, a.updated_at,
                    COALESCE(r.content, '') AS latest_content,
                    COALESCE(r.author_handle, 'human') AS author_handle,
                    r.source_msg_id
             FROM artifacts a
             LEFT JOIN artifact_revisions r
               ON r.artifact_id = a.id AND r.version = a.active_version
             WHERE a.room_id = ?1
             ORDER BY a.pinned DESC, a.updated_at DESC",
        )?;
        let rows = stmt
            .query_map(params![room_id], |row| {
                Ok(Artifact {
                    id: row.get(0)?,
                    room_id: row.get(1)?,
                    title: row.get(2)?,
                    kind: row.get(3)?,
                    pinned: row.get::<_, i64>(4)? != 0,
                    active_version: row.get(5)?,
                    created_at: row.get(6)?,
                    updated_at: row.get(7)?,
                    latest_content: row.get(8)?,
                    author_handle: row.get(9)?,
                    source_msg_id: row.get(10)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn list_artifact_revisions(&self, artifact_id: &str) -> Result<Vec<ArtifactRevision>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, artifact_id, version, content, author_handle, source_msg_id, note, created_at
             FROM artifact_revisions
             WHERE artifact_id = ?1
             ORDER BY version DESC",
        )?;
        let rows = stmt
            .query_map(params![artifact_id], |row| {
                Ok(ArtifactRevision {
                    id: row.get(0)?,
                    artifact_id: row.get(1)?,
                    version: row.get(2)?,
                    content: row.get(3)?,
                    author_handle: row.get(4)?,
                    source_msg_id: row.get(5)?,
                    note: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_artifact(
        &self,
        room_id: &str,
        title: &str,
        kind: &str,
        content: &str,
        author_handle: &str,
        source_msg_id: Option<&str>,
        note: &str,
    ) -> Result<Artifact> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let now = now_ms();
        let art_id = new_id();
        let rev_id = new_id();
        let clean_title = title.trim();
        let final_title = if clean_title.is_empty() {
            "Untitled Artifact"
        } else {
            clean_title
        };
        let clean_kind = match kind.trim() {
            "code" | "diagram" | "table" | "doc" => kind.trim(),
            _ => "doc",
        };
        let author = if author_handle.trim().is_empty() {
            "human"
        } else {
            author_handle.trim()
        };
        tx.execute(
            "INSERT INTO artifacts (id, room_id, title, kind, pinned, active_version, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 0, 1, ?5, ?5)",
            params![art_id, room_id, final_title, clean_kind, now],
        )?;
        tx.execute(
            "INSERT INTO artifact_revisions (id, artifact_id, version, content, author_handle, source_msg_id, note, created_at)
             VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, ?7)",
            params![rev_id, art_id, content, author, source_msg_id, note.trim(), now],
        )?;
        tx.commit()?;
        Ok(Artifact {
            id: art_id,
            room_id: room_id.to_string(),
            title: final_title.to_string(),
            kind: clean_kind.to_string(),
            pinned: false,
            active_version: 1,
            latest_content: content.to_string(),
            author_handle: author.to_string(),
            source_msg_id: source_msg_id.map(|s| s.to_string()),
            created_at: now,
            updated_at: now,
        })
    }

    pub fn append_artifact_revision(
        &self,
        artifact_id: &str,
        content: &str,
        author_handle: &str,
        source_msg_id: Option<&str>,
        note: &str,
    ) -> Result<Artifact> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let now = now_ms();
        let (room_id, title, kind, pinned, created_at): (String, String, String, i64, i64) = tx
            .query_row(
                "SELECT room_id, title, kind, pinned, created_at FROM artifacts WHERE id = ?1",
                params![artifact_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .map_err(|_| anyhow::anyhow!("artifact not found"))?;
        let max_ver: i64 = tx.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM artifact_revisions WHERE artifact_id = ?1",
            params![artifact_id],
            |row| row.get(0),
        )?;
        let next_ver = max_ver + 1;
        let rev_id = new_id();
        let author = if author_handle.trim().is_empty() {
            "human"
        } else {
            author_handle.trim()
        };
        tx.execute(
            "INSERT INTO artifact_revisions (id, artifact_id, version, content, author_handle, source_msg_id, note, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![rev_id, artifact_id, next_ver, content, author, source_msg_id, note.trim(), now],
        )?;
        tx.execute(
            "UPDATE artifacts SET active_version = ?1, updated_at = ?2 WHERE id = ?3",
            params![next_ver, now, artifact_id],
        )?;
        tx.commit()?;
        Ok(Artifact {
            id: artifact_id.to_string(),
            room_id,
            title,
            kind,
            pinned: pinned != 0,
            active_version: next_ver,
            latest_content: content.to_string(),
            author_handle: author.to_string(),
            source_msg_id: source_msg_id.map(|s| s.to_string()),
            created_at,
            updated_at: now,
        })
    }

    pub fn update_artifact_meta(
        &self,
        artifact_id: &str,
        title: Option<&str>,
        pinned: Option<bool>,
        active_version: Option<i64>,
    ) -> Result<()> {
        let conn = self.conn()?;
        let now = now_ms();
        if let Some(t) = title {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                conn.execute(
                    "UPDATE artifacts SET title = ?1, updated_at = ?2 WHERE id = ?3",
                    params![trimmed, now, artifact_id],
                )?;
            }
        }
        if let Some(p) = pinned {
            conn.execute(
                "UPDATE artifacts SET pinned = ?1, updated_at = ?2 WHERE id = ?3",
                params![if p { 1i64 } else { 0i64 }, now, artifact_id],
            )?;
        }
        if let Some(v) = active_version {
            let exists: i64 = conn.query_row(
                "SELECT COUNT(*) FROM artifact_revisions WHERE artifact_id = ?1 AND version = ?2",
                params![artifact_id, v],
                |row| row.get(0),
            )?;
            if exists > 0 {
                conn.execute(
                    "UPDATE artifacts SET active_version = ?1, updated_at = ?2 WHERE id = ?3",
                    params![v, now, artifact_id],
                )?;
            }
        }
        Ok(())
    }

    pub fn delete_artifact(&self, artifact_id: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute("DELETE FROM artifacts WHERE id = ?1", params![artifact_id])?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::PlanTask;

    fn assert_send_sync<T: Send + Sync>() {}
    fn test_room() -> Room {
        Room {
            id: new_id(),
            name: "test-room".to_string(),
            repo_path: format!("/tmp/repo-{}", new_id()),
            base_branch: "main".to_string(),
            collab_mode: CollabMode::Lead,
            lead_agent_id: None,
            max_auto_hops: 2,
            anti_sycophancy: true,
            roundtable_all: true,
            rolling_summary: String::new(),
            pinned_context: String::new(),
            compact_summary: String::new(),
            compacted_before_seq: 0,
            cold_start_context_limit: 8,
            run_budget_secs: crate::models::DEFAULT_RUN_BUDGET_SECS,
            verify_command: String::new(),
            worktree_env_files: vec![".env".to_string()],
            local_only: false,
            policy_overrides: RoomPolicyOverrides::default(),
            status: RoomStatus::Idle,
            created_at: now_ms(),
        }
    }

    fn test_message(
        room_id: &str,
        sender: &str,
        msg_type: MsgType,
        created_at: i64,
        is_resolved: bool,
    ) -> Message {
        Message {
            id: new_id(),
            room_id: room_id.to_string(),
            chain_id: None,
            reply_to_id: None,
            sender_handle: sender.to_string(),
            msg_type,
            mentions: vec![],
            summary_text: format!("msg at {created_at}"),
            detail: None,
            is_resolved,
            created_at,
        }
    }

    #[test]
    fn open_in_memory_is_send_sync_and_seeds_agents() {
        assert_send_sync::<Db>();
        let db = Db::open_in_memory().unwrap();
        let room = test_room();
        db.create_room(&room).unwrap();
        let seeded = db.seed_default_agents(&room.id).unwrap();
        assert_eq!(seeded.len(), 3);

        let agents = db.list_agents(&room.id).unwrap();
        assert_eq!(agents.len(), 3);

        let agy = db.get_agent_by_handle(&room.id, "agy").unwrap().unwrap();
        assert_eq!(agy.adapter_type, "mcp_client");
        assert_eq!(agy.write_mode, WriteMode::ReadOnly);

        // `@agy` is set as the room's lead.
        assert_eq!(
            db.get_room(&room.id).unwrap().unwrap().lead_agent_id.as_deref(),
            Some(agy.id.as_str())
        );

        let arch = db
            .get_agent_by_handle(&room.id, "hermes-arch")
            .unwrap()
            .unwrap();
        assert_eq!(arch.write_mode, WriteMode::ReadOnly);
        assert_eq!(arch.reasoning.as_deref(), Some("high"));

        let coder = db
            .get_agent_by_handle(&room.id, "hermes-coder")
            .unwrap()
            .unwrap();
        assert_eq!(coder.write_mode, WriteMode::Worktree);
        assert_eq!(coder.reasoning.as_deref(), Some("medium"));

        // Seeding again is idempotent thanks to UNIQUE(room_id, handle), and
        // the lead link stays stable across re-seeds.
        db.seed_default_agents(&room.id).unwrap();
        assert_eq!(db.list_agents(&room.id).unwrap().len(), 3);
        assert_eq!(
            db.get_room(&room.id).unwrap().unwrap().lead_agent_id.as_deref(),
            Some(agy.id.as_str())
        );
    }

    #[test]
    fn messages_ordering_and_pending_decisions() {
        let db = Db::open_in_memory().unwrap();
        let room = test_room();
        db.create_room(&room).unwrap();

        db.insert_message(&test_message(&room.id, "human", MsgType::Chat, 1000, true)).unwrap();
        db.insert_message(&test_message(&room.id, "agy", MsgType::Chat, 2000, true)).unwrap();
        db.insert_message(&test_message(&room.id, "agy", MsgType::DispatchPlan, 3000, false))
            .unwrap();
        db.insert_message(&test_message(&room.id, "agy", MsgType::DecisionCard, 4000, false))
            .unwrap();

        // Full list is chronological (ascending).
        let all = db.list_messages(&room.id, 100, None).unwrap();
        let times: Vec<i64> = all.iter().map(|m| m.created_at).collect();
        assert_eq!(times, vec![1000, 2000, 3000, 4000]);

        // `limit` keeps the most recent N.
        let recent = db.list_messages(&room.id, 2, None).unwrap();
        assert_eq!(
            recent.iter().map(|m| m.created_at).collect::<Vec<_>>(),
            vec![3000, 4000]
        );

        // `since_created_at` filters strictly by creation time.
        let since = db.list_messages(&room.id, 100, Some(1500)).unwrap();
        assert_eq!(
            since.iter().map(|m| m.created_at).collect::<Vec<_>>(),
            vec![2000, 3000, 4000]
        );

        // Two unresolved decisions.
        let pending = db.list_pending_decisions(Some(&room.id)).unwrap();
        assert_eq!(pending.len(), 2);
        assert!(pending.iter().all(|m| !m.is_resolved));

        // Resolve one, only the other remains.
        let target = pending[0].id.clone();
        db.mark_message_resolved(&target).unwrap();
        let pending = db.list_pending_decisions(Some(&room.id)).unwrap();
        assert_eq!(pending.len(), 1);
        assert_ne!(pending[0].id, target);
    }

    #[test]
    fn chain_hop_increment_and_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        let room = test_room();
        db.create_room(&room).unwrap();

        let chain = TurnChain {
            id: new_id(),
            room_id: room.id.clone(),
            root_message_id: new_id(),
            auto_hops: 0,
            status: ChainStatus::Active,
            pending_plan: Some(DispatchPlan {
                summary: "split work".to_string(),
                tasks: vec![PlanTask {
                    target: "hermes-coder".to_string(),
                    worktree: true,
                    task: "write tests".to_string(),
                }],
            }),
            created_at: now_ms(),
        };
        db.create_chain(&chain).unwrap();

        // Pending plan round-trips through JSON.
        let loaded = db.get_chain(&chain.id).unwrap().unwrap();
        let plan = loaded.pending_plan.unwrap();
        assert_eq!(plan.summary, "split work");
        assert_eq!(plan.tasks.len(), 1);
        assert_eq!(plan.tasks[0].target, "hermes-coder");

        assert_eq!(db.increment_chain_hops(&chain.id).unwrap(), 1);
        assert_eq!(db.increment_chain_hops(&chain.id).unwrap(), 2);
        assert_eq!(db.get_chain(&chain.id).unwrap().unwrap().auto_hops, 2);

        db.update_chain_status(&chain.id, ChainStatus::Completed).unwrap();
        assert_eq!(
            db.get_chain(&chain.id).unwrap().unwrap().status,
            ChainStatus::Completed
        );
    }

    #[test]
    fn usage_aggregation_sums_rows() {
        let db = Db::open_in_memory().unwrap();
        let room = test_room();
        db.create_room(&room).unwrap();

        let mk = |input: i64, output: i64, cost: f64| UsageEntry {
            date_str: "2026-12-15".to_string(),
            room_id: Some(room.id.clone()),
            agent_handle: "hermes-coder".to_string(),
            model: Some("gpt-4o".to_string()),
            input_tokens: input,
            output_tokens: output,
            cost_usd: cost,
            source: "stream_json".to_string(),
        };
        db.record_usage(&mk(100, 20, 0.5)).unwrap();
        db.record_usage(&mk(300, 60, 1.5)).unwrap();

        let summary = db.get_usage_summary("2026-12-15").unwrap();
        assert_eq!(summary.calls, 2);
        assert_eq!(summary.input_tokens, 400);
        assert_eq!(summary.output_tokens, 80);
        assert!((summary.total_cost_usd - 2.0).abs() < 1e-9);

        // Different date has no rows.
        let other = db.get_usage_summary("2026-12-16").unwrap();
        assert_eq!(other.calls, 0);
        assert_eq!(other.total_cost_usd, 0.0);
    }

    #[test]
    fn crash_recovery_resets_stale_state() {
        let db = Db::open_in_memory().unwrap();
        let room = test_room();
        db.create_room(&room).unwrap();
        db.seed_default_agents(&room.id).unwrap();

        db.update_room_status(&room.id, RoomStatus::Running).unwrap();

        let agents = db.list_agents(&room.id).unwrap();
        db.update_agent_status(&agents[0].id, AgentStatus::Thinking).unwrap();
        db.update_agent_status(&agents[1].id, AgentStatus::Working).unwrap();
        db.update_agent_status(&agents[2].id, AgentStatus::Idle).unwrap();

        let (rooms, recovered_agents) = db.recover_interrupted_on_startup().unwrap();
        assert_eq!(rooms, 1);
        assert_eq!(recovered_agents, 2);

        assert_eq!(db.get_room(&room.id).unwrap().unwrap().status, RoomStatus::Interrupted);

        let agents = db.list_agents(&room.id).unwrap();
        assert!(agents.iter().all(|a| a.status == AgentStatus::Idle));

        // Idempotent: a second pass changes nothing.
        let (r2, a2) = db.recover_interrupted_on_startup().unwrap();
        assert_eq!((r2, a2), (0, 0));
    }

    #[test]
    fn remote_node_profiles_and_local_only_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        let room = test_room();
        db.create_room(&room).unwrap();

        // `local_only` defaults to false and flips via `set_room_local_only`.
        assert!(!db.get_room(&room.id).unwrap().unwrap().local_only);
        db.set_room_local_only(&room.id, true).unwrap();
        assert!(db.get_room(&room.id).unwrap().unwrap().local_only);
        assert!(db.list_rooms().unwrap()[0].local_only);

        // Round-trip a remote node profile with a per-node proxy.
        let p = RemoteNodeProfile {
            node_id: "node-a".to_string(),
            node_name: "Alpha".to_string(),
            endpoints: vec![
                "ws://192.168.1.10:19420".to_string(),
                "wss://relay.example.com/ws".to_string(),
            ],
            proxy_url: Some("socks5://127.0.0.1:1080".to_string()),
            transport_mode: "auto".to_string(),
            enabled: true,
            updated_at: now_ms(),
            relay_url: Some("https://relay.example.com".to_string()),
            relay_channel: Some("abcdef1234567890".to_string()),
            relay_secret: None,
            iroh_endpoint_id: None,
            iroh_relay_url: None,
            iroh_addrs: Vec::new(),
            auto_connect: true,
            last_connected_at: None,
            last_error: None,
        };
        db.upsert_remote_node_profile(&p).unwrap();

        let listed = db.list_remote_node_profiles().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].node_id, "node-a");
        assert_eq!(&listed[0].endpoints, &p.endpoints);
        assert_eq!(
            listed[0].proxy_url.as_deref(),
            Some("socks5://127.0.0.1:1080")
        );
        assert_eq!(listed[0].transport_mode, "auto");
        assert!(listed[0].enabled);

        // Upsert updates in place (no duplicate row).
        let mut updated = p.clone();
        updated.node_name = "Alpha (updated)".to_string();
        updated.proxy_url = None;
        updated.enabled = false;
        db.upsert_remote_node_profile(&updated).unwrap();
        let listed = db.list_remote_node_profiles().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].node_name, "Alpha (updated)");
        assert_eq!(listed[0].proxy_url, None);
        assert!(!listed[0].enabled);

        // Delete removes the row.
        db.delete_remote_node_profile("node-a").unwrap();
        assert!(db.list_remote_node_profiles().unwrap().is_empty());
    }

    #[test]
    fn multiple_free_discussion_rooms_and_legacy_migration() {
        // 1. Fresh DB allows multiple free-discussion rooms (repo_path == "")
        //    while still preventing duplicate non-empty repo paths.
        let db = Db::open_in_memory().unwrap();
        let mut free1 = test_room();
        free1.id = "room-free-1".to_string();
        free1.repo_path = String::new();
        let mut free2 = test_room();
        free2.id = "room-free-2".to_string();
        free2.repo_path = String::new();
        db.create_room(&free1).unwrap();
        db.create_room(&free2).unwrap();

        let mut git1 = test_room();
        git1.id = "room-git-1".to_string();
        git1.repo_path = "D:/repo-one".to_string();
        let mut git2 = test_room();
        git2.id = "room-git-2".to_string();
        git2.repo_path = "D:/repo-one".to_string();
        db.create_room(&git1).unwrap();
        assert!(db.create_room(&git2).is_err());

        // 2. Existing legacy DB with table-level `repo_path TEXT NOT NULL UNIQUE`
        //    migrates cleanly preserving rooms + agents and unlocks free rooms.
        let tmp_dir = std::env::temp_dir().join(format!("agora_legacy_db_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let db_path = tmp_dir.join("legacy.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE rooms (
                    id                 TEXT PRIMARY KEY,
                    name               TEXT NOT NULL,
                    repo_path          TEXT NOT NULL UNIQUE,
                    base_branch        TEXT NOT NULL DEFAULT 'main',
                    collab_mode        TEXT NOT NULL DEFAULT 'lead',
                    lead_agent_id      TEXT,
                    max_auto_hops      INTEGER NOT NULL DEFAULT -1,
                    anti_sycophancy    INTEGER NOT NULL DEFAULT 1,
                    rolling_summary    TEXT NOT NULL DEFAULT '',
                    worktree_env_files TEXT NOT NULL DEFAULT '[]',
                    local_only         INTEGER NOT NULL DEFAULT 0,
                    status             TEXT NOT NULL DEFAULT 'idle',
                    created_at         INTEGER NOT NULL
                );
                CREATE TABLE agents (
                    id                   TEXT PRIMARY KEY,
                    room_id              TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
                    handle               TEXT NOT NULL,
                    display_name         TEXT NOT NULL,
                    adapter_type         TEXT NOT NULL,
                    model                TEXT,
                    reasoning            TEXT,
                    write_mode           TEXT NOT NULL DEFAULT 'read_only',
                    system_prompt        TEXT NOT NULL DEFAULT '',
                    external_session_id  TEXT,
                    adapter_config_json  TEXT NOT NULL DEFAULT '{}',
                    capabilities_json    TEXT NOT NULL DEFAULT '{}',
                    status               TEXT NOT NULL DEFAULT 'offline',
                    UNIQUE(room_id, handle)
                );
                INSERT INTO rooms (id, name, repo_path, created_at) VALUES ('r-legacy', 'Legacy Free', '', 1);
                INSERT INTO agents (id, room_id, handle, display_name, adapter_type)
                VALUES ('a-legacy', 'r-legacy', 'claude', 'Claude', 'cli_generic');",
            )
            .unwrap();
        }
        let migrated = Db::open(&db_path).unwrap();
        assert_eq!(migrated.list_agents("r-legacy").unwrap().len(), 1);
        let mut free3 = test_room();
        free3.id = "r-free-new".to_string();
        free3.repo_path = String::new();
        migrated.create_room(&free3).unwrap();
        assert_eq!(migrated.list_rooms().unwrap().len(), 2);
        drop(migrated);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn verify_command_and_artifacts_survive_chat_clear() {
        let db = Db::open_in_memory().unwrap();
        let room = test_room();
        db.create_room(&room).unwrap();

        db.update_room_verify_command(&room.id, "cargo test -p agora-core")
            .unwrap();
        let updated = db.get_room(&room.id).unwrap().unwrap();
        assert_eq!(updated.verify_command, "cargo test -p agora-core");

        let art = db
            .create_artifact(
                &room.id,
                "Architecture Spec",
                "doc",
                "# v1\nInitial spec",
                "hermes",
                None,
                "v1",
            )
            .unwrap();
        assert_eq!(art.active_version, 1);

        let art_v2 = db
            .append_artifact_revision(&art.id, "# v2\nRevised spec", "agy", None, "review fix")
            .unwrap();
        assert_eq!(art_v2.active_version, 2);
        assert_eq!(art_v2.latest_content, "# v2\nRevised spec");

        let revs = db.list_artifact_revisions(&art.id).unwrap();
        assert_eq!(revs.len(), 2);
        assert_eq!(revs[0].version, 2);
        assert_eq!(revs[1].version, 1);

        // Clearing chat messages MUST preserve room artifacts.
        db.clear_room_messages(&room.id).unwrap();
        let list = db.list_artifacts(&room.id).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "Architecture Spec");

        // Switching active version back to v1 and pinning works.
        db.update_artifact_meta(&art.id, Some("Spec Final"), Some(true), Some(1))
            .unwrap();
        let list2 = db.list_artifacts(&room.id).unwrap();
        assert!(list2[0].pinned);
        assert_eq!(list2[0].title, "Spec Final");
        assert_eq!(list2[0].active_version, 1);
        assert_eq!(list2[0].latest_content, "# v1\nInitial spec");

        db.delete_artifact(&art.id).unwrap();
        assert!(db.list_artifacts(&room.id).unwrap().is_empty());
    }

    #[test]
    fn reorder_agents_syncs_lead_to_first_and_switch_to_acp_preserves_config() {
        let db = Db::open_in_memory().unwrap();
        let room = Room {
            id: "r-lead".into(),
            name: "Lead Sync".into(),
            repo_path: ".".into(),
            base_branch: "main".into(),
            collab_mode: CollabMode::Lead,
            lead_agent_id: Some("a2".into()),
            max_auto_hops: 3,
            anti_sycophancy: false,
            roundtable_all: true,
            rolling_summary: String::new(),
            pinned_context: String::new(),
            compact_summary: String::new(),
            compacted_before_seq: 0,
            cold_start_context_limit: 8,
            run_budget_secs: crate::models::DEFAULT_RUN_BUDGET_SECS,
            verify_command: String::new(),
            worktree_env_files: vec![],
            local_only: false,
            policy_overrides: RoomPolicyOverrides::default(),
            status: RoomStatus::Idle,
            created_at: now_ms(),
        };
        db.create_room(&room).unwrap();
        let mk = |id: &str, handle: &str| Agent {
            id: id.into(),
            room_id: "r-lead".into(),
            handle: handle.into(),
            display_name: handle.into(),
            adapter_type: adapter::CLI_GENERIC.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::Direct,
            system_prompt: String::new(),
            external_session_id: Some("old-sess".into()),
            adapter_config: serde_json::json!({ "preset": "agy-cli", "bin_path": "G:\\agy\\bin\\agy.exe" }),
            capabilities: serde_json::json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        db.upsert_agent(&mk("a1", "agy-cli")).unwrap();
        db.upsert_agent(&mk("a2", "hermes")).unwrap();

        // Dragging a1 to position #1 must automatically update rooms.lead_agent_id to a1.
        db.reorder_agents("r-lead", &["a1".into(), "a2".into()]).unwrap();
        let r_after = db.get_room("r-lead").unwrap().unwrap();
        assert_eq!(r_after.lead_agent_id.as_deref(), Some("a1"));

        // Upgrading a1 in-place to ACP updates adapter_type & preset, clears stale session, preserves bin_path.
        db.switch_agent_to_acp("r-lead", "a1", "agy-acp").unwrap();
        db.update_agent_session("a1", Some("live-acp-sid")).unwrap();
        db.advance_agent_seen_seq("a1", 42).unwrap();

        // Updating model & reasoning MUST preserve external_session_id and last_seen_seq!
        db.update_agent_model("r-lead", "a1", Some("claude-opus-5-5-high"), Some("high"))
            .unwrap();
        let agents = db.list_agents("r-lead").unwrap();
        let a1 = agents.iter().find(|a| a.id == "a1").unwrap();
        assert_eq!(a1.adapter_type, adapter::CLI_ACP);
        assert_eq!(a1.adapter_config["preset"], "agy-acp");
        assert_eq!(a1.adapter_config["bin_path"], "G:\\agy\\bin\\agy.exe");
        assert_eq!(a1.model.as_deref(), Some("claude-opus-5-5-high"));
        assert_eq!(a1.reasoning.as_deref(), Some("high"));
        assert_eq!(a1.external_session_id.as_deref(), Some("live-acp-sid"));
        assert_eq!(a1.last_seen_seq, 42);
    }

    #[test]
    fn two_tier_policy_fallbacks_and_invalid_turn_context_exclusion() {
        let db = Db::open_in_memory().unwrap();
        let room = test_room();
        db.create_room(&room).unwrap();

        // 1. Set global policy defaults + engine fallback pool
        let mut defaults = CollabPolicy::default();
        defaults.transient_retry_count = 3;
        defaults.on_model_switch_resume = crate::models::OnModelSwitchResume::AlwaysAuto;
        defaults.engine_fallback_models.insert(
            "hermes".into(),
            vec!["glm-5.4".into(), "minimax-m4".into(), "glm-5.4".into()],
        );
        db.set_collab_policy_defaults(&defaults).unwrap();

        // 2. Room inherits global defaults, then overrides selectively
        let resolved_before = db.resolve_room_policy(&room.id);
        assert_eq!(resolved_before.transient_retry_count, 3);
        assert_eq!(
            resolved_before.on_model_switch_resume,
            crate::models::OnModelSwitchResume::AlwaysAuto
        );
        assert_eq!(
            resolved_before.engine_fallback_models.get("hermes").unwrap(),
            &vec!["glm-5.4".to_string(), "minimax-m4".to_string()]
        );

        let ov = RoomPolicyOverrides {
            transient_retry_count: Some(1),
            auto_review_enabled: Some(false),
            ..Default::default()
        };
        db.update_room_policy_overrides(&room.id, &ov).unwrap();
        let resolved_after = db.resolve_room_policy(&room.id);
        assert_eq!(resolved_after.transient_retry_count, 1);
        assert!(!resolved_after.auto_review_enabled);
        // Unoverridden field still inherits global
        assert_eq!(
            resolved_after.on_model_switch_resume,
            crate::models::OnModelSwitchResume::AlwaysAuto
        );

        // 3. Per-agent fallback inheritance vs custom vs explicit disable
        let mut ag = Agent {
            id: "ag-fb".into(),
            room_id: room.id.clone(),
            handle: "hermes".into(),
            display_name: "Hermes".into(),
            adapter_type: adapter::CLI_HERMES.into(),
            model: Some("glm-5.4".into()),
            reasoning: None,
            write_mode: WriteMode::Direct,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: serde_json::json!({}),
            capabilities: serde_json::json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        db.upsert_agent(&ag).unwrap();
        // Primary is glm-5.4 -> excluded from inherited global fallbacks!
        assert_eq!(db.resolve_agent_fallbacks(&ag), vec!["minimax-m4".to_string()]);

        // Custom per-room override
        db.update_agent_fallback_models(
            &room.id,
            &ag.id,
            Some(vec!["deepseek-v4-pro".into(), "kimi-k3.1-pro".into()]),
        )
        .unwrap();
        ag = db.get_agent_by_handle(&room.id, "hermes").unwrap().unwrap();
        assert_eq!(
            db.resolve_agent_fallbacks(&ag),
            vec!["deepseek-v4-pro".to_string(), "kimi-k3.1-pro".to_string()]
        );

        // Explicit empty Vec disables fallback even when global defaults exist
        db.update_agent_fallback_models(&room.id, &ag.id, Some(vec![]))
            .unwrap();
        ag = db.get_agent_by_handle(&room.id, "hermes").unwrap().unwrap();
        assert!(db.resolve_agent_fallbacks(&ag).is_empty());

        // 4. Invalid turns must be excluded from context queries (list_messages_after_seq & substantive)
        let mut m_ok = test_message(&room.id, "hermes", MsgType::Chat, 100, false);
        m_ok.summary_text = "Valid reply".into();
        m_ok.detail = Some(serde_json::json!({ "turn_outcome": "valid" }));
        db.insert_message(&m_ok).unwrap();

        let mut m_fail = test_message(&room.id, "hermes", MsgType::Chat, 200, false);
        m_fail.summary_text = "HTTP 429 Model busy".into();
        m_fail.detail = Some(serde_json::json!({ "turn_outcome": "transient_error" }));
        db.insert_message(&m_fail).unwrap();

        let after = db.list_messages_after_seq(&room.id, 0, 20).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].1.id, m_ok.id);

        let sub = db.list_recent_substantive_messages(&room.id, 20).unwrap();
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].1.id, m_ok.id);
    }

    #[test]
    fn sql_invalid_turn_filter_survives_30_error_storm_and_pending_turns_persist() {
        let db = Db::open_in_memory().unwrap();
        let room = test_room();
        db.create_room(&room).unwrap();

        // Insert 5 valid messages followed by a storm of 30 invalid turns (429 / 401 / timeout / cancelled)
        let mut valid_ids = Vec::new();
        for i in 0..5 {
            let mut m = test_message(&room.id, "hermes", MsgType::Chat, 100 + i, false);
            m.summary_text = format!("valid #{i}");
            m.detail = Some(serde_json::json!({ "turn_outcome": "valid" }));
            valid_ids.push(m.id.clone());
            db.insert_message(&m).unwrap();
        }
        let bad_outcomes = [
            "transient_error",
            "model_invalid",
            "account_error",
            "timeout",
            "cancelled",
        ];
        for i in 0..30 {
            let mut m = test_message(&room.id, "hermes", MsgType::Chat, 200 + i, false);
            m.summary_text = format!("bad #{i}");
            m.detail = Some(serde_json::json!({ "turn_outcome": bad_outcomes[(i as usize) % bad_outcomes.len()] }));
            db.insert_message(&m).unwrap();
        }

        // Exact SQL filtering MUST return all 5 valid messages with zero under-fill!
        let recent = db.list_recent_substantive_messages(&room.id, 5).unwrap();
        assert_eq!(recent.len(), 5);
        assert_eq!(
            recent.iter().map(|(_, m)| m.id.clone()).collect::<Vec<_>>(),
            valid_ids
        );
        let after = db.list_messages_after_seq(&room.id, 0, 5).unwrap();
        assert_eq!(after.len(), 5);

        // Pending turns SQLite persistence roundtrip
        let pt = PendingTurnRecord {
            id: "pt-1".into(),
            room_id: room.id.clone(),
            agent_handle: "Hermes".into(),
            chain_id: "ch-1".into(),
            prompt: "fix bug".into(),
            image_path: None,
            trigger_msg_id: None,
            reply_to_id: None,
            role_label: "代码复检".into(),
            outcome: "transient_error".into(),
            error_message: "HTTP 504 Gateway Timeout".into(),
            failed_model: Some("glm-5.4".into()),
            created_at: 999,
        };
        db.upsert_pending_turn(&pt).unwrap();
        let all = db.list_all_pending_turns().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].agent_handle, "hermes");
        assert_eq!(all[0].role_label, "代码复检");

        db.delete_pending_turn(&room.id, "HERMES").unwrap();
        assert!(db.list_all_pending_turns().unwrap().is_empty());
    }
}
