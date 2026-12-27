//! A request can go away at any await point, and its write is dropped there. The
//! dropped write must not leave its transaction open on the pooled connection:
//! later writes would fail, or report success and never be stored.

use std::future::Future;
use std::path::Path;
use std::task::Poll;

use aionui_db::models::MessageRow;
use aionui_db::{
    ClaimCronRunParams, CronRunClaimResult, DbError, IConversationRepository, ICronRepository, IUserOrderStore,
    OrderItemRef, OrderItemType, OrderScene, SqliteConversationRepository, SqliteCronRepository, SqliteUserOrderStore,
    init_database,
};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

const USER: &str = "system_default_user";

/// Run `write`, but drop it when it waits for the time numbered `step`, counted
/// from zero. Returns its output if it finishes without waiting that often.
async fn abandon_at<F: Future>(step: usize, write: F) -> Option<F::Output> {
    let mut write = std::pin::pin!(write);
    let mut waits = 0;
    std::future::poll_fn(|cx| match write.as_mut().poll(cx) {
        Poll::Ready(output) => Poll::Ready(Some(output)),
        Poll::Pending if waits == step => Poll::Ready(None),
        Poll::Pending => {
            waits += 1;
            Poll::Pending
        }
    })
    .await
}

/// One database file with two conversations and one cron job.
struct TestDatabase {
    /// A single connection, so a later write gets the one that an abandoned write
    /// gave back.
    pool: SqlitePool,
    /// An independent connection. It sees only what is committed.
    reader: SqlitePool,
    _directory: tempfile::TempDir,
}

impl TestDatabase {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("test.db");
        init_database(&path).await.unwrap().close().await;
        let connect = || {
            let options = SqliteConnectOptions::new().filename(&path).foreign_keys(true);
            SqlitePoolOptions::new().max_connections(1).connect_with(options)
        };
        let (pool, reader) = (connect().await.unwrap(), connect().await.unwrap());
        for statement in [
            "INSERT INTO conversations (id, user_id, name, type, created_at, updated_at) VALUES \
             ('chat', 'system_default_user', 'Chat', 'acp', 1, 1), ('fork', 'system_default_user', 'Fork', 'acp', 1, 1)",
            "INSERT INTO cron_jobs (id, user_id, name, enabled, schedule_kind, schedule_value, payload_message, \
             execution_mode, conversation_id, created_by, created_at, updated_at) VALUES \
             ('job', 'system_default_user', 'Job', 1, 'every', '60000', 'Go', 'existing', 'chat', 'user', 1, 1)",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        Self {
            pool,
            reader,
            _directory: directory,
        }
    }

    /// An ordinary write on the same connection must be stored when it succeeds.
    async fn an_ordinary_write_is_stored(&self, name: &str) {
        sqlx::query("UPDATE conversations SET name = ? WHERE id = 'chat'")
            .bind(name)
            .execute(&self.pool)
            .await
            .unwrap();
        let stored: String = sqlx::query_scalar("SELECT name FROM conversations WHERE id = 'chat'")
            .fetch_one(&self.reader)
            .await
            .unwrap();
        assert_eq!(stored, name, "an ordinary write reported success");
    }

    /// Abandon `write` at each of its await points in turn. After every time, an
    /// ordinary write must be stored and a complete `write` must succeed. Every
    /// call of `write` gets a number of its own.
    async fn later_writes_are_stored<T, F>(&self, write: impl Fn(usize) -> F)
    where
        F: Future<Output = Result<T, DbError>>,
    {
        let mut numbers = 0..;
        let mut next_write = || write(numbers.next().unwrap());
        // How often a write waits depends on how fast SQLite's thread answers. A
        // pass that hardly waited proves little, so it is repeated.
        for pass in 0..50 {
            for step in 0.. {
                let abandoned = abandon_at(step, next_write()).await;

                self.an_ordinary_write_is_stored(&format!("Renamed after await point {step} of pass {pass}"))
                    .await;
                if let Err(error) = next_write().await {
                    panic!("a write failed after one was abandoned at await point {step}: {error}");
                }

                if let Some(finished) = abandoned {
                    finished.unwrap();
                    if step > 2 {
                        return;
                    }
                    break;
                }
            }
        }
        panic!("the write never waited more than twice");
    }
}

fn message(n: usize) -> MessageRow {
    MessageRow {
        id: format!("message-{n}"),
        conversation_id: "chat".into(),
        msg_id: None,
        r#type: "text".into(),
        content: format!(r#"{{"content":"{n}"}}"#),
        position: Some("left".into()),
        status: Some("finish".into()),
        hidden: false,
        created_at: 1 + n as i64,
        backend_turn_id: None,
    }
}

fn item(name: impl Into<String>) -> OrderItemRef {
    OrderItemRef {
        item_type: OrderItemType::Conversation,
        item_id: name.into(),
    }
}

#[tokio::test]
async fn an_abandoned_message_insert_does_not_affect_later_writes() {
    let db = TestDatabase::new().await;
    let repo = &SqliteConversationRepository::new(db.pool.clone());
    db.later_writes_are_stored(|n| async move { repo.insert_message(USER, &message(n)).await })
        .await;
}

#[tokio::test]
async fn an_abandoned_message_upsert_does_not_affect_later_writes() {
    let db = TestDatabase::new().await;
    let repo = &SqliteConversationRepository::new(db.pool.clone());
    db.later_writes_are_stored(|n| async move { repo.upsert_message(USER, &message(n)).await })
        .await;
}

#[tokio::test]
async fn an_abandoned_history_copy_does_not_affect_later_writes() {
    let db = TestDatabase::new().await;
    let repo = &SqliteConversationRepository::new(db.pool.clone());
    for n in 0..3 {
        repo.insert_message(USER, &message(n)).await.unwrap();
    }
    db.later_writes_are_stored(|_| repo.copy_messages_up_to(USER, "chat", "fork", (i64::MAX, "~"), false))
        .await;

    // Every copy is stored as a whole or not at all.
    let copied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE conversation_id = 'fork'")
        .fetch_one(&db.reader)
        .await
        .unwrap();
    assert!(copied > 0 && copied % 3 == 0, "{copied} rows");
}

#[tokio::test]
async fn an_abandoned_pin_does_not_affect_later_writes() {
    let db = TestDatabase::new().await;
    let store = &SqliteUserOrderStore::new(db.pool.clone());
    db.later_writes_are_stored(|n| async move { store.pin(USER, OrderScene::Pinned, &item(n.to_string())).await })
        .await;
}

#[tokio::test]
async fn an_abandoned_move_does_not_affect_later_writes() {
    let db = TestDatabase::new().await;
    let store = &SqliteUserOrderStore::new(db.pool.clone());
    for name in ["a", "b", "c"] {
        store.pin(USER, OrderScene::Pinned, &item(name)).await.unwrap();
    }
    db.later_writes_are_stored(|_| async move {
        store
            .move_item(USER, OrderScene::Pinned, &item("c"), Some(&item("a")))
            .await
    })
    .await;
}

#[tokio::test]
async fn an_abandoned_cascade_does_not_affect_later_writes() {
    let db = TestDatabase::new().await;
    let store = &SqliteUserOrderStore::new(db.pool.clone());
    db.later_writes_are_stored(|_| async move { store.remove_items(USER, &[item("a"), item("b"), item("c")]).await })
        .await;
}

#[tokio::test]
async fn an_abandoned_cron_claim_does_not_affect_later_writes() {
    let db = TestDatabase::new().await;
    let repo = &SqliteCronRepository::new(db.pool.clone());
    db.later_writes_are_stored(|n| async move {
        let params = ClaimCronRunParams {
            job_id: "job",
            scheduled_at: n as i64,
            owner_id: "owner",
            now: 1,
            lease_until: 2,
            queue_enabled: false,
        };
        let claim = repo.claim_run(&params).await?;
        assert_eq!(claim, CronRunClaimResult::Claimed);
        Ok(claim)
    })
    .await;
}

#[tokio::test]
async fn a_failed_commit_does_not_affect_later_writes() {
    let db = TestDatabase::new().await;
    let repo = SqliteConversationRepository::new(db.pool.clone());
    // SQLite checks a deferred foreign key in the commit. A commit that fails
    // there leaves its transaction open.
    for statement in [
        "CREATE TABLE unresolved (id TEXT REFERENCES conversations (id) DEFERRABLE INITIALLY DEFERRED)",
        "CREATE TRIGGER unresolve AFTER INSERT ON messages BEGIN INSERT INTO unresolved VALUES ('missing'); END",
    ] {
        sqlx::query(statement).execute(&db.pool).await.unwrap();
    }
    let error = repo.insert_message(USER, &message(0)).await.unwrap_err();
    assert!(error.to_string().contains("FOREIGN KEY"), "{error}");

    db.an_ordinary_write_is_stored("Renamed after a failed commit").await;
    sqlx::query("DROP TRIGGER unresolve").execute(&db.pool).await.unwrap();
    repo.insert_message(USER, &message(0)).await.unwrap();
}

/// Lines with a string that opens a transaction and is not given to `begin_with`.
/// Only a transaction that sqlx opened rolls back when it is dropped.
fn hand_opened_transactions(source: &str) -> Vec<usize> {
    let opens = |quote: usize| {
        let statement: String = source[quote + 1..].trim_start().chars().take(32).collect();
        let statement = statement.to_ascii_uppercase();
        let begins = statement.strip_prefix("BEGIN").is_some_and(|rest| {
            ["\"", ";", "DEFERRED", "IMMEDIATE", "EXCLUSIVE", "TRANSACTION"]
                .iter()
                .any(|next| rest.trim_start().starts_with(next))
        });
        begins || statement.starts_with("SAVEPOINT ")
    };
    let given_to_sqlx = |quote: usize| {
        let before = source[..quote].trim_end_matches(['r', '#']).trim_end();
        before.ends_with("begin_with(")
    };
    source
        .match_indices('"')
        .filter(|&(quote, _)| opens(quote) && !given_to_sqlx(quote))
        .map(|(quote, _)| source[..quote].matches('\n').count() + 1)
        .collect()
}

#[test]
fn the_source_check_finds_hand_opened_transactions() {
    let source = r##"
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *connection)
        sqlx::raw_sql(
            r#"begin; DELETE FROM a; COMMIT"#,
        )
        connection.execute("SAVEPOINT a")
        pool.begin_with("BEGIN IMMEDIATE")
        pool.begin_with(
            "BEGIN EXCLUSIVE",
        )
        "CREATE TRIGGER a AFTER INSERT ON b BEGIN SELECT 1; END"
        "beginning" "Begin a new chat"
    "##;
    assert_eq!(hand_opened_transactions(source), [2, 4, 6]);
}

#[test]
fn production_code_leaves_opening_transactions_to_sqlx() {
    fn check(directory: &Path, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                check(&path, found);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let lines = hand_opened_transactions(&std::fs::read_to_string(&path).unwrap());
                found.extend(lines.iter().map(|line| format!("{}:{line}", path.display())));
            }
        }
    }

    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut found = Vec::new();
    for package in std::fs::read_dir(crates).unwrap() {
        let sources = package.unwrap().path().join("src");
        if sources.is_dir() {
            check(&sources, &mut found);
        }
    }
    assert!(found.is_empty(), "use `pool.begin_with(…)` here: {found:#?}");
}
