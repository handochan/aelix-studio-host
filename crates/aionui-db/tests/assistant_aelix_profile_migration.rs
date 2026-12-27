//! Migration 050 adds `assistant_definitions.aelix_profile` to a database that
//! the previous release wrote (handochan/aelix-studio#146).

use std::borrow::Cow;

use sqlx::migrate::Migrator;
use sqlx::sqlite::SqlitePoolOptions;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");
const AELIX_PROFILE: i64 = 50;

/// The migrator of a release that ends at `last`.
fn release(last: i64) -> Migrator {
    Migrator {
        migrations: Cow::Owned(MIGRATOR.iter().filter(|step| step.version <= last).cloned().collect()),
        ..Migrator::DEFAULT
    }
}

#[tokio::test]
async fn existing_assistants_start_without_a_profile_and_an_older_release_refuses_the_result() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    // As the Host does while it migrates.
    sqlx::query("PRAGMA foreign_keys = OFF").execute(&pool).await.unwrap();
    let previous = release(AELIX_PROFILE - 1);
    previous.run(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO assistant_definitions
            (id, assistant_id, source, owner_type, name, agent_id, rule_resource_type, default_model_mode,
             default_permission_mode, default_skills_mode, default_mcps_mode, created_at, updated_at)
         VALUES ('definition', 'mine', 'user', 'user', 'Mine', 'builtin-aelix', 'user_file', 'auto', 'auto',
                 'fixed', 'auto', 1, 2)",
    )
    .execute(&pool)
    .await
    .unwrap();

    release(AELIX_PROFILE).run(&pool).await.unwrap();
    let row: (String, Option<String>, i64) =
        sqlx::query_as("SELECT name, aelix_profile, updated_at FROM assistant_definitions WHERE id = 'definition'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row, ("Mine".into(), None, 2));

    // Such a release would run an assistant with a profile as plain Aelix.
    assert!(matches!(
        previous.run(&pool).await,
        Err(sqlx::migrate::MigrateError::VersionMissing(AELIX_PROFILE))
    ));
}
