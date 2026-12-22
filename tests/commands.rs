use assert_cmd::Command;
use libsql;
use predicates::prelude::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command as StdCommand, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[cfg(unix)]
use std::os::unix::fs::symlink;

struct TestContext {
    temp_dir: TempDir,
    workspace_path: PathBuf,
}

impl TestContext {
    fn new() -> Self {
        let temp_dir = TempDir::new().unwrap();
        let workspace_path = temp_dir.path().to_path_buf();

        // Set up any initial files needed
        std::fs::create_dir(workspace_path.join("pyre")).unwrap();
        std::fs::write(workspace_path.join("pyre/session.pyre"), "session {\n}\n").unwrap();

        let context = Self {
            temp_dir,
            workspace_path,
        };
        let _ = context.temp_dir.path();
        context
    }

    fn run_command(&self, subcommand: &str) -> assert_cmd::Command {
        let mut cmd = Command::cargo_bin("pyre").unwrap();
        cmd.current_dir(&self.workspace_path);
        cmd.arg(subcommand);
        cmd
    }
}

fn write_basic_schema(ctx: &TestContext) {
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
@syncable(false)
record User {
    id   Int    @id
    name String
    @public
}
        "#,
    )
    .unwrap();
}

fn write_clocktower_schema(ctx: &TestContext, source: &str) {
    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/Clocktower")).unwrap();
    std::fs::write(
        ctx.workspace_path
            .join("pyre/schema/Clocktower/schema.pyre"),
        source,
    )
    .unwrap();
}

async fn replace_stored_schema(ctx: &TestContext, source: &str) {
    let db_path = ctx.workspace_path.join(".yak/clocktower.db");
    let db = libsql::Builder::new_local(db_path.to_str().unwrap())
        .build()
        .await
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute(
        "update _pyre_migrations set schema = ? where schema is not null",
        libsql::params_from_iter(vec![libsql::Value::Text(source.to_string())]),
    )
    .await
    .unwrap();
}

#[test]
fn docs_lists_topics() {
    let ctx = TestContext::new();

    ctx.run_command("docs")
        .assert()
        .success()
        .stdout(predicate::str::contains("getting-started"))
        .stdout(predicate::str::contains("serve"));
}

#[test]
fn db_seed_requires_existing_database_and_runs_the_conformance_fixture() {
    let ctx = TestContext::new();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        include_str!("fixtures/seed/schema.pyre"),
    )
    .unwrap();
    std::fs::write(
        ctx.workspace_path.join("fixtures.json"),
        include_str!("fixtures/seed/input.json"),
    )
    .unwrap();
    let seed = || {
        let mut cmd = ctx.run_command("db");
        cmd.args(["seed", "$TEST_DB", "--fixtures", "fixtures.json"])
            .env("TEST_DB", "fixture.db");
        cmd
    };
    seed().assert().failure();
    assert!(!ctx.workspace_path.join("fixture.db").exists());

    ctx.run_command("db")
        .args(["init", "fixture.db", "--disposable"])
        .assert()
        .success();
    let output = seed().assert().success();
    let actual: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    let expected: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/seed/expected.json")).unwrap();
    assert_eq!(actual, expected);
    seed()
        .assert()
        .failure()
        .stderr(predicate::str::contains("posts[0]"));
}

#[tokio::test]
async fn db_seed_keeps_fixture_file_order_for_flat_foreign_keys() {
    let ctx = TestContext::new();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        "@syncable(false)\nrecord Zebra {\n id Id.Int @id\n @public\n}\nrecord Ant {\n id Id.Int @id\n parentId Zebra.id\n @public\n}\n",
    )
    .unwrap();
    ctx.run_command("db")
        .args(["init", "app.db", "--disposable"])
        .assert()
        .success();
    let db = libsql::Builder::new_local(ctx.workspace_path.join("app.db"))
        .build()
        .await
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch("drop table ants; create table ants (id integer primary key, parentId integer not null references zebras(id), updatedAt integer default 0);").await.unwrap();
    std::fs::write(
        ctx.workspace_path.join("fixtures.json"),
        r#"{"zebras":[{"id":22}],"ants":[{"id":1,"parentId":22}]}"#,
    )
    .unwrap();
    ctx.run_command("db")
        .args(["seed", "app.db", "--fixtures", "fixtures.json"])
        .assert()
        .success();
    let row = conn
        .query("select parentId from ants where id = 1", ())
        .await
        .unwrap()
        .next()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.get::<i64>(0).unwrap(), 22);
}

#[tokio::test]
async fn db_remote_reset_and_reseed_through_hrana() {
    let Ok(url) = std::env::var("PYRE_TEST_SQLD_URL") else {
        return; // CI also runs this test against an isolated, empty libSQL server.
    };
    let ctx = TestContext::new();
    let schema = include_str!("fixtures/seed/schema.pyre");
    let schema_path = ctx.workspace_path.join("pyre/schema.pyre");
    std::fs::write(&schema_path, schema).unwrap();
    std::fs::write(
        ctx.workspace_path.join("fixtures.json"),
        include_str!("fixtures/seed/input.json"),
    )
    .unwrap();
    let cycles = include_str!("fixtures/seed/reset-cycles.sql");
    std::fs::write(ctx.workspace_path.join("cycles.sql"), cycles).unwrap();
    std::fs::write(
        ctx.workspace_path.join("expected.json"),
        include_str!("fixtures/seed/expected.json"),
    )
    .unwrap();

    let command = |operation: &str| {
        let mut cmd = ctx.run_command("db");
        cmd.args([operation, &url, "--auth", ""]);
        cmd
    };
    command("init").arg("--disposable").assert().success();
    let db = libsql::Builder::new_remote(url.clone(), String::new())
        .build()
        .await
        .unwrap();
    let conn = db.connect().unwrap();
    let scalar = |sql: &'static str| {
        let conn = conn.clone();
        async move {
            conn.query(sql, ())
                .await
                .unwrap()
                .next()
                .await
                .unwrap()
                .unwrap()
        }
    };
    let epoch_sql = "select database_epoch from _pyre_sync";
    let old_epoch: String = scalar(epoch_sql).await.get(0).unwrap();
    conn.execute_batch(cycles).await.unwrap();
    assert_eq!(
        scalar("pragma foreign_keys").await.get::<i64>(0).unwrap(),
        1
    );
    assert_eq!(
        scalar("select count(*) from pragma_foreign_key_check")
            .await
            .get::<i64>(0)
            .unwrap(),
        0
    );

    std::fs::write(
        &schema_path,
        schema.replace(
            "record User {",
            "record User {\n    @tablename(\"sqlite_reserved_example\")",
        ),
    )
    .unwrap();
    command("reset")
        .assert()
        .failure()
        .stderr(predicate::str::contains("reserved"));
    assert_eq!(scalar(epoch_sql).await.get::<String>(0).unwrap(), old_epoch);
    assert_eq!(
        scalar("select count(*) from cycle_x")
            .await
            .get::<i64>(0)
            .unwrap(),
        1
    );

    std::fs::write(schema_path, schema).unwrap();
    let seeded = command("reseed")
        .args(["--fixtures", "fixtures.json"])
        .assert()
        .success();
    let actual: serde_json::Value = serde_json::from_slice(&seeded.get_output().stdout).unwrap();
    let expected: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/seed/expected.json")).unwrap();
    assert_eq!(actual, expected);
    assert_ne!(scalar(epoch_sql).await.get::<String>(0).unwrap(), old_epoch);
    assert_eq!(scalar("select count(*) from main.sqlite_schema where name glob 'cycle_*' or name glob 'pragma_*' or name = 'self_ref'").await.get::<i64>(0).unwrap(), 0);
    assert_eq!(
        scalar("pragma foreign_keys").await.get::<i64>(0).unwrap(),
        1
    );

    ensure_workspace_node_modules(&ctx);
    run_bun_verification_script(
        &ctx,
        "remote-reset.ts",
        include_str!("fixtures/seed/remote-reset.ts"),
        "remote-reset-ok",
        "remote TypeScript reset and reseed",
    );
}

#[tokio::test]
async fn db_policy_is_shared_and_independent_of_schema_changes() {
    use pyre::db::policy::{self, Policy};
    let ctx = TestContext::new();
    write_clocktower_schema(&ctx, "record Note {\n id Id.Uuid @id\n @public\n}\n");
    let other_schema = ctx.workspace_path.join("pyre/schema/Other");
    std::fs::create_dir_all(&other_schema).unwrap();
    std::fs::write(
        other_schema.join("schema.pyre"),
        "record Other {\n id Id.Uuid @id\n @public\n}\n",
    )
    .unwrap();
    let command = |path: &str, namespace: &str| {
        let mut cmd = ctx.run_command("db");
        cmd.args(["policy", path, "--namespace", namespace]);
        cmd
    };
    command("missing.db", "Clocktower").assert().failure();
    assert!(!ctx.workspace_path.join("missing.db").exists());
    ctx.run_command("db")
        .args([
            "init",
            "app.db",
            "--namespace",
            "Clocktower",
            "--disposable",
        ])
        .assert()
        .success();
    let open = |name| libsql::Builder::new_local(ctx.workspace_path.join(name));
    let db = open("app.db").build().await.unwrap();
    let conn = db.connect().unwrap();
    conn.execute("drop table _pyre_database_policy", ())
        .await
        .unwrap();
    conn.execute(
        "insert into notes (id) values ('00000000-0000-4000-8000-000000000001')",
        (),
    )
    .await
    .unwrap();

    command("app.db", "Clocktower")
        .assert()
        .success()
        .stdout("preserved\n");
    assert!(conn
        .query(policy::FIND, ())
        .await
        .unwrap()
        .next()
        .await
        .unwrap()
        .is_none());
    command("app.db", "Other")
        .args(["--set", "disposable"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("found 'Clocktower'"));
    command("app.db", "Clocktower")
        .args(["--set", "disposable"])
        .assert()
        .success()
        .stdout("disposable\n");
    assert_eq!(
        policy::inspect(&conn, Some("Clocktower")).await.unwrap(),
        Policy::Disposable
    );
    let mut rows = conn.query("select count(*) from notes", ()).await.unwrap();
    assert_eq!(
        rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap(),
        1
    );
    drop(rows);
    let other = open("other.db").build().await.unwrap();
    let other_conn = other.connect().unwrap();
    other_conn
        .execute("create table unrelated (id integer)", ())
        .await
        .unwrap();
    assert_eq!(
        policy::inspect(&other_conn, None).await.unwrap(),
        Policy::Preserved
    );

    ensure_workspace_node_modules(&ctx);
    run_bun_verification_script(
        &ctx,
        "policy.ts",
        r#"
import assert from 'node:assert/strict';
import { createClient } from '@libsql/client';
import { init } from '@pyre/server/wasm';
import { inspectDatabasePolicy, setDatabaseDisposable } from '@pyre/server/schema';
await init();
const app = createClient({ url: 'file:app.db' });
assert.equal(await inspectDatabasePolicy(app, 'Clocktower'), 'disposable');
await assert.rejects(inspectDatabasePolicy(app, 'Other'), /found 'Clocktower'/);
const other = createClient({ url: 'file:other.db' });
assert.equal(await inspectDatabasePolicy(other), 'preserved');
assert.equal(await setDatabaseDisposable(other), 'disposable');
assert.equal((await other.execute('select name from sqlite_schema where type = \'table\' order by name')).rows.map(row => row.name).join(), '_pyre_database_policy,unrelated');
await app.execute('delete from _pyre_database_policy');
await assert.rejects(inspectDatabasePolicy(app), /Malformed database policy metadata/);
console.log('database-policy-ok');
"#,
        "database-policy-ok",
        "shared TypeScript database policy",
    );

    command("other.db", "Clocktower")
        .assert()
        .success()
        .stdout("disposable\n");
    command("app.db", "Clocktower")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Malformed database policy metadata",
        ));
    assert!(matches!(
        policy::set_disposable(&conn, None).await,
        Err(policy::Error::Malformed)
    ));
    conn.execute_batch("drop table _pyre_database_policy; create view _pyre_database_policy as select 1 as id, 'disposable' as policy;").await.unwrap();
    assert!(matches!(
        policy::inspect(&conn, None).await,
        Err(policy::Error::Malformed)
    ));
}

#[tokio::test]
async fn db_disposable_init_and_reset_replace_lineage_atomically() {
    use pyre::db::lifecycle;
    let ctx = TestContext::new();
    let source = "record Note {\n id Id.Uuid @id\n @public\n}\n";
    let schema_path = ctx.workspace_path.join("pyre/schema.pyre");
    std::fs::write(&schema_path, source).unwrap();
    let command = |operation: &str, path: &str| {
        let mut cmd = ctx.run_command("db");
        cmd.args([operation, path]);
        cmd
    };
    command("reset", "missing.db").assert().failure();
    assert!(!ctx.workspace_path.join("missing.db").exists());
    command("init", "app.db")
        .arg("--disposable")
        .assert()
        .success();
    command("init", "app.db")
        .arg("--disposable")
        .assert()
        .failure()
        .stderr(predicate::str::contains("requires an empty database"));
    let db = libsql::Builder::new_local(ctx.workspace_path.join("app.db"))
        .build()
        .await
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch(
        r#"
        pragma foreign_keys=on;
        insert into notes (id) values ('00000000-0000-4000-8000-000000000001');
        update _pyre_sync set server_revision = 17;
        create table "A""stale" (id integer primary key autoincrement);
        create table "Z-child" (ref integer not null references "A""stale"(id) on delete restrict);
        create index stale_idx on "Z-child" (ref);
        create view stale_view as select * from "Z-child";
        create trigger stale_trigger after insert on "Z-child" begin select 1; end;
        insert into "A""stale" default values;
        insert into "Z-child" values (1);
    "#,
    )
    .await
    .unwrap();
    conn.execute_batch(include_str!("fixtures/seed/reset-cycles.sql"))
        .await
        .unwrap();
    assert!(conn
        .query("pragma foreign_key_check", ())
        .await
        .unwrap()
        .next()
        .await
        .unwrap()
        .is_none());
    let state = |conn: libsql::Connection| async move {
        let row = conn
            .query("select database_epoch, server_revision from _pyre_sync", ())
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap();
        (row.get::<String>(0).unwrap(), row.get::<i64>(1).unwrap())
    };
    let old = state(conn.clone()).await;
    let invalid = source.replace(
        "id Id.Uuid",
        "@tablename(\"sqlite_reserved_example\")\n id Id.Uuid",
    );
    assert!(matches!(
        lifecycle::reset(&db, "_default", &invalid, &[]).await,
        Err(lifecycle::Error::Database(_))
    ));
    assert_eq!(state(conn.clone()).await, old);
    let row = conn
        .query("select ref from stale_view", ())
        .await
        .unwrap()
        .next()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.get::<i64>(0).unwrap(), 1);
    drop(row);

    lifecycle::reset(&db, "_default", source, &[])
        .await
        .unwrap();
    let fresh = state(conn.clone()).await;
    assert_ne!(old.0, fresh.0);
    assert_eq!(fresh.1, 0);
    let row = conn.query("select count(*) from main.sqlite_schema where name in ('A\"stale', 'Z-child', 'stale_idx', 'stale_view', 'stale_trigger', 'self_ref') or name glob 'cycle_*' or name glob 'pragma_*'", ()).await.unwrap().next().await.unwrap().unwrap();
    assert_eq!(row.get::<i64>(0).unwrap(), 0);
    drop(row);
    for (pragma, expected) in [("foreign_keys", 1), ("defer_foreign_keys", 0)] {
        let row = conn
            .query(&format!("pragma {pragma}"), ())
            .await
            .unwrap()
            .next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.get::<i64>(0).unwrap(), expected);
    }

    let preserved = libsql::Builder::new_local(ctx.workspace_path.join("preserved.db"))
        .build()
        .await
        .unwrap();
    let pc = preserved.connect().unwrap();
    pc.execute("create view keep_me as select 1", ())
        .await
        .unwrap();
    command("reset", "preserved.db")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "requires an existing disposable database",
        ));
    command("init", "preserved.db")
        .arg("--disposable")
        .assert()
        .failure();
    assert!(pc
        .query("select * from keep_me", ())
        .await
        .unwrap()
        .next()
        .await
        .unwrap()
        .is_some());

    ensure_workspace_node_modules(&ctx);
    run_bun_verification_script(
        &ctx,
        "reset.ts",
        r#"
import assert from 'node:assert/strict';
import { createClient } from '@libsql/client';
import { init } from '@pyre/server/wasm';
import { DatabaseOutcomeUnknown, initDisposableDatabase, inspectDatabasePolicy, loadSchemaFromDatabase, resetDatabase } from '@pyre/server/schema';
import { catchup } from '@pyre/server/sync';
await init();
const source = await Bun.file('pyre/schema.pyre').text();
const app = createClient({ url: 'file:app.db' });
const stamp = async () => (await app.execute('select database_epoch, server_revision from _pyre_sync')).rows[0];
const old = await stamp();
await resetDatabase(app, '_default', source);
const current = await stamp();
assert.notEqual(old.database_epoch, current.database_epoch);
assert.equal(current.server_revision, 0);
assert.equal(await inspectDatabasePolicy(app), 'disposable');
await loadSchemaFromDatabase('app', app);
assert.deepEqual(await catchup(app, { tables: {} }, {}, 100, 'app', old.database_epoch), {
  type: 'reset', databaseId: 'app', databaseEpoch: current.database_epoch,
  operation: 'replace', scope: 'database', reason: 'database_epoch_changed',
});
const created = createClient({ url: 'file:ts-init.db' });
await initDisposableDatabase(created, '_default', source);
assert.equal(await inspectDatabasePolicy(created), 'disposable');
const beforeInvalid = (await created.execute('select database_epoch from _pyre_sync')).rows[0].database_epoch;
const invalid = source.replace('record Note {', 'record Note {\n @tablename("sqlite_reserved_example")');
await assert.rejects(resetDatabase(created, '_default', invalid), DatabaseOutcomeUnknown);
assert.equal((await created.execute('select database_epoch from _pyre_sync')).rows[0].database_epoch, beforeInvalid);
assert.equal((await created.execute('pragma foreign_keys')).rows[0].foreign_keys, 1);
console.log('disposable-reset-ok');
"#,
        "disposable-reset-ok",
        "TypeScript disposable database lifecycle",
    );
    command("reset", "ts-init.db").assert().success();

    let rows = conn
        .query("select name from _pyre_migrations", ())
        .await
        .unwrap()
        .next()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rows.get::<String>(0).unwrap(), "disposable:working");
}

async fn reseed_state(conn: &libsql::Connection) -> (String, i64, i64, i64) {
    let row = conn
        .query(
            "select database_epoch, server_revision, (select count(*) from users), (select count(*) from posts) from _pyre_sync",
            (),
        )
        .await
        .unwrap()
        .next()
        .await
        .unwrap()
        .unwrap();
    (
        row.get(0).unwrap(),
        row.get(1).unwrap(),
        row.get(2).unwrap(),
        row.get(3).unwrap(),
    )
}

#[tokio::test]
async fn db_reseed_cli_commits_reset_before_reading_fixtures_and_rolls_back_seed() {
    let ctx = TestContext::new();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        include_str!("fixtures/seed/schema.pyre"),
    )
    .unwrap();
    let fixtures = ctx.workspace_path.join("fixtures.json");
    let reseed = |name: &str| {
        let mut cmd = ctx.run_command("db");
        cmd.args(["reseed", name, "--fixtures", "fixtures.json"]);
        cmd
    };
    reseed("missing.db").assert().failure();
    assert!(!ctx.workspace_path.join("missing.db").exists());
    ctx.run_command("db")
        .args(["init", "app.db", "--disposable"])
        .assert()
        .success();

    let db = libsql::Builder::new_local(ctx.workspace_path.join("app.db"))
        .build()
        .await
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute("drop table _pyre_database_policy", ())
        .await
        .unwrap();
    conn.execute_batch("insert into users (name) values ('Keep until reset'); update _pyre_sync set server_revision = 9;").await.unwrap();
    let old = reseed_state(&conn).await;
    reseed("app.db")
        .assert()
        .failure()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains(
            "Reset requires an existing disposable database",
        ))
        .stderr(predicate::str::contains("Could not read fixtures").not());
    assert_eq!(reseed_state(&conn).await, old);
    ctx.run_command("db")
        .args(["policy", "app.db", "--set", "disposable"])
        .assert()
        .success();

    std::fs::write(&fixtures, "{").unwrap();
    reseed("app.db")
        .assert()
        .failure()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("Invalid fixture JSON"))
        .stderr(predicate::str::contains(
            "fresh initialized schema and no fixture rows",
        ))
        .stderr(predicate::str::contains("rerun reseed from the beginning"));
    let empty = reseed_state(&conn).await;
    assert_ne!(empty.0, old.0);
    assert_eq!((empty.1, empty.2, empty.3), (0, 0, 0));

    std::fs::write(&fixtures, r#"{"users":[{"id":1},{"id":1}]}"#).unwrap();
    reseed("app.db")
        .assert()
        .failure()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("users[1]"))
        .stderr(predicate::str::contains(
            "fresh initialized schema and no fixture rows",
        ));
    let rolled_back = reseed_state(&conn).await;
    assert_ne!(rolled_back.0, empty.0);
    assert_eq!((rolled_back.1, rolled_back.2, rolled_back.3), (0, 0, 0));

    std::fs::write(&fixtures, include_str!("fixtures/seed/input.json")).unwrap();
    let success = reseed("app.db").assert().success();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&success.get_output().stdout).unwrap(),
        serde_json::from_str::<serde_json::Value>(include_str!("fixtures/seed/expected.json"))
            .unwrap()
    );
    let ready = reseed_state(&conn).await;
    assert_ne!(ready.0, rolled_back.0);
    assert_eq!((ready.1, ready.2, ready.3), (0, 2, 2));
}

#[tokio::test]
async fn db_reseed_native_stops_on_reset_failures_and_loads_the_fresh_schema() {
    use pyre::db::lifecycle::{self, ReseedError};
    use pyre::server::schema::load_schema_from_database;
    use serde_json::{json, Value};

    let ctx = TestContext::new();
    let db = libsql::Builder::new_local(ctx.workspace_path.join("app.db"))
        .build()
        .await
        .unwrap();
    let conn = db.connect().unwrap();
    let schema = include_str!("fixtures/seed/schema.pyre");
    let obsolete = "record Obsolete {\n id Id.Uuid @id\n @public\n}\n";
    let unused = || -> Result<Value, std::convert::Infallible> {
        panic!("fixture loader ran before reset committed")
    };
    assert!(matches!(
        lifecycle::reseed_with(&db, "Fixtures", schema, &[], unused).await,
        Err(ReseedError::ResetFailed(
            lifecycle::Error::RequiresDisposable
        ))
    ));
    lifecycle::init_disposable(&conn, "Fixtures", obsolete, &[])
        .await
        .unwrap();
    let before = load_schema_from_database(&conn).await.unwrap();

    // A reader holding a shared lock in rollback journal mode blocks COMMIT,
    // after the writer has already executed reset statements.
    conn.execute_batch("pragma journal_mode=delete;")
        .await
        .unwrap();
    let reader = db.connect().unwrap();
    let read_tx = reader.transaction().await.unwrap();
    assert!(read_tx
        .query("select * from obsoletes", ())
        .await
        .unwrap()
        .next()
        .await
        .unwrap()
        .is_none());
    assert!(matches!(
        lifecycle::reseed_with(&db, "Fixtures", schema, &[], unused).await,
        Err(ReseedError::ResetOutcomeUnknown(
            lifecycle::Error::CommitUnknown(_)
        ))
    ));
    read_tx.rollback().await.unwrap();
    // Inspect and reopen the connection after an unconfirmed outcome before retrying.
    drop(conn);
    let conn = db.connect().unwrap();
    assert_eq!(
        load_schema_from_database(&conn)
            .await
            .unwrap()
            .schema()
            .unwrap()
            .namespace,
        "Fixtures"
    );

    let malformed = lifecycle::reseed_with(&db, "Fixtures", schema, &[], || {
        serde_json::from_str::<Value>("{")
    })
    .await;
    assert!(matches!(
        malformed,
        Err(ReseedError::FreshWithoutFixtures(_))
    ));
    let empty = reseed_state(&conn).await;
    assert_eq!((empty.1, empty.2, empty.3), (0, 0, 0));
    let late = lifecycle::reseed(
        &db,
        "Fixtures",
        schema,
        &[],
        json!({"users": [{"id":1}, {"id": 1}]}),
    )
    .await;
    assert!(
        matches!(late, Err(ReseedError::FreshWithoutFixtures(message)) if message.contains("users[1]"))
    );
    assert_eq!(reseed_state(&conn).await.2, 0);

    let result = lifecycle::reseed(
        &db,
        "Fixtures",
        schema,
        &[],
        serde_json::from_str::<Value>(include_str!("fixtures/seed/input.json")).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        result.response,
        serde_json::from_str::<Value>(include_str!("fixtures/seed/expected.json")).unwrap()
    );
    assert_ne!(reseed_state(&conn).await.0, empty.0);
    let after = load_schema_from_database(&conn).await.unwrap();
    assert!(before.context().unwrap().tables.contains_key("obsolete"));
    assert!(!after.context().unwrap().tables.contains_key("obsolete"));
    assert!(after.context().unwrap().tables.contains_key("user"));
}

#[test]
fn docs_prints_requested_topic() {
    let ctx = TestContext::new();

    ctx.run_command("docs")
        .arg("schema")
        .assert()
        .success()
        .stdout(predicate::str::contains("Pyre Schema Guide"));
}

#[test]
fn docs_rejects_unknown_topic() {
    let ctx = TestContext::new();

    ctx.run_command("docs")
        .arg("unknown-topic")
        .assert()
        .failure()
        .stderr(predicate::str::contains("Unknown doc topic"));
}

struct ServerGuard {
    child: Child,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_loopback_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn http_request(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    http_request_with_headers(port, method, path, body, "")
}

fn http_request_with_headers(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    extra_headers: &str,
) -> (u16, String) {
    let body = body.unwrap_or("");
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n{body}",
        body.as_bytes().len()
    );
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let mut parts = response.splitn(2, "\r\n\r\n");
    let headers = parts.next().unwrap_or("");
    let body = parts.next().unwrap_or("").to_string();
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .unwrap_or(0);

    (status, body)
}

fn wait_for_health(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let request = format!(
                "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(request.as_bytes());
            let mut response = String::new();
            if stream.read_to_string(&mut response).is_ok() && response.starts_with("HTTP/1.1 200")
            {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    panic!("pyre serve did not become healthy on port {}", port);
}

fn write_multi_namespace_schemas(ctx: &TestContext) {
    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/App")).unwrap();
    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/Auth")).unwrap();

    std::fs::write(
        ctx.workspace_path.join("pyre/schema/App/schema.pyre"),
        r#"
@syncable(false)
record Project {
    id    Int    @id
    name  String
    @public
}
        "#,
    )
    .unwrap();

    std::fs::write(
        ctx.workspace_path.join("pyre/schema/Auth/schema.pyre"),
        r#"
@syncable(false)
record Account {
    id       Int    @id
    email    String
    @public
}
        "#,
    )
    .unwrap();
}

fn first_migration_sql_path(ctx: &TestContext) -> PathBuf {
    let migration_root = ctx.workspace_path.join("pyre/migrations/_default");
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&migration_root)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.join("manifest.json").is_file())
        .collect();
    entries.sort();

    entries
        .first()
        .expect("expected at least one migration folder")
        .join("migration.sql")
}

fn write_ai_session_schema_and_query(ctx: &TestContext) {
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
@syncable(false)
type AiSessionRole
   = Root
   | Worker
   | Reviewer

type AiSessionStatus
   = Active
   | Idle
   | Completed
   | Failed

record AiSession {
    @public
    id              Id.Int        @id
    sessionKey      String
    role            AiSessionRole
    status          AiSessionStatus
    updatedAt       DateTime      @default(now)
}
        "#,
    )
    .unwrap();

    std::fs::write(
        ctx.workspace_path.join("pyre/queries.pyre"),
        r#"
insert SeedActiveSession {
    aiSession {
        sessionKey = "session-1"
        role = Root
        status = Active
    }
}

query GetAiSessions {
    aiSession {
        id
        status
        updatedAt
    }
}
        "#,
    )
    .unwrap();
}

fn write_union_payload_schema_and_query(ctx: &TestContext) {
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
@syncable(false)
type AiSessionStatus
   = Active
   | Idle
   | Completed
   | Failed

type AiSessionLifecycle
   = Running
   | Finished {
       reason String
       endedAt DateTime?
     }

type Content
   = Folder
   | Markdown {
       body String
       metadata Json<Dict<String>>
     }

record AiSession {
    @public
    id         Id.Int            @id
    status     AiSessionStatus
    lifecycle  AiSessionLifecycle
    updatedAt  DateTime @default(now)
}

record Node {
    @public
    id      Id.Int @id
    content Content
}
        "#,
    )
    .unwrap();

    std::fs::write(
        ctx.workspace_path.join("pyre/queries.pyre"),
        r#"
insert SeedRunningNumber {
    aiSession {
        status = Active
        lifecycle = Running
    }
}

insert SeedFinishedDone($endedAt: DateTime) {
    aiSession {
        status = Completed
        lifecycle = Finished {
            reason = "done"
            endedAt = $endedAt
        }
    }
}

insert SeedFinishedTimeout($endedAt: DateTime) {
    aiSession {
        status = Failed
        lifecycle = Finished {
            reason = "timeout"
            endedAt = $endedAt
        }
    }
}

insert SeedFinishedStringSeconds($endedAt: DateTime) {
    aiSession {
        status = Completed
        lifecycle = Finished {
            reason = "string-seconds"
            endedAt = $endedAt
        }
    }
}

insert SeedRunningIdle {
    aiSession {
        status = Idle
        lifecycle = Running
    }
}

update UpdateFinishedSession($id: AiSession.id, $updatedAt: DateTime, $endedAt: DateTime) {
    aiSession {
        @where { id == $id }
        lifecycle = Finished {
            reason = "updated-done"
            endedAt = $endedAt
        }
        updatedAt = $updatedAt
    }
}

insert SeedLifecycle($lifecycle: AiSessionLifecycle) {
    aiSession {
        status = Completed
        lifecycle = $lifecycle
    }
}

insert SeedNode($content: Content) {
    node {
        content = $content
    }
}

query GetNodes {
    node {
        id
        content
    }
}

query GetAiSessions {
    aiSession {
        id
        status
        lifecycle
        updatedAt
    }
}

transaction ReplaceNode($id: Node.id, $content: Content) {
    update changedNode: node {
        @where { id == $id }
        content = $content
        id
    }
    insert createdNode: node {
        content = $content
        id
    }
    delete removedNode: node {
        @where { id == $id }
        id
        content
    }
}
        "#,
    )
    .unwrap();
}

fn write_json_schema_and_query(ctx: &TestContext) {
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
@syncable(false)
record Event {
    @public
    id      Id.Int @id
    payload Json?
}
        "#,
    )
    .unwrap();

    std::fs::write(
        ctx.workspace_path.join("pyre/queries.pyre"),
        r#"
insert SeedEvent($payload: Json) {
    event {
        payload = $payload
    }
}

query GetEvents {
    event {
        id
        payload
    }
}
        "#,
    )
    .unwrap();
}

fn write_typed_json_schema_and_query(ctx: &TestContext) {
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
@syncable(false)
type Lifecycle
   = Running
   | Finished {
        reason String
     }

record Event {
    @public
    id      Id.Int @id
    payload Json<Lifecycle>
}
        "#,
    )
    .unwrap();

    std::fs::write(
        ctx.workspace_path.join("pyre/queries.pyre"),
        r#"
insert SeedEvent($payload: Json<Lifecycle>) {
    event {
        payload = $payload
    }
}

insert SeedInlineEvent {
    event {
        payload = Finished {
            reason = "inline"
        }
    }
}

query GetEvents {
    event {
        id
        payload
    }
}
        "#,
    )
    .unwrap();
}

fn write_nullable_typed_json_schema_and_query(ctx: &TestContext) {
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
type Ended
   = Ended {
        reason String
     }

record ClocktowerLifecycle {
    @public
    id     Id.Uuid @id
    end    Json<Ended>?
    status String
}
        "#,
    )
    .unwrap();

    std::fs::write(
        ctx.workspace_path.join("pyre/queries.pyre"),
        r#"
query GetLifecycles {
    clocktowerLifecycle {
        id
        end
        status
    }
}

query GetNullLifecycles {
    clocktowerLifecycle {
        @where { end == null }
        id
        end
        status
    }
}

update EndLifecycle($end: Json<Ended>) {
    clocktowerLifecycle {
        @where { end == null }
        end = $end
        id
        status
    }
}
        "#,
    )
    .unwrap();
}

fn write_game_lens_schema_and_query(ctx: &TestContext) {
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
type GameRole
   = GM
   | Player
   | Observer

record User {
    @public
    id    Id.Uuid @id
    name  String
    email String
}

record Game {
    @public
    id              Id.Uuid  @id
    name            String
    createdByUserId User.id
    createdAt       DateTime @default(now)

    gameMembers @link(GameMember.gameId)
    gameInvites @link(GameInvite.gameId)
}

record GameMember {
    @public
    id              Id.Uuid  @id
    gameId          Game.id
    userId          User.id
    role            GameRole
    joinedAt        DateTime @default(now)
    invitedByUserId User.id?

    inviter @link(invitedByUserId, User.id)
    games   @link(gameId, Game.id)
}

record GameInvite {
    @public
    id            Id.Uuid  @id
    gameId        Game.id
    inviterUserId User.id
    token         String
    message       String?
    createdAt     DateTime @default(now)

    games @link(gameId, Game.id)
}
        "#,
    )
    .unwrap();

    std::fs::write(
        ctx.workspace_path.join("pyre/queries.pyre"),
        r#"
query GetGame($id: Game.id) {
    game {
        @where { id == $id }

        id
        name
        createdByUserId
        createdAt
        gameMembers {
            id
            userId
            role
            joinedAt
            inviter {
                id
                name
                email
            }
        }
        gameInvites {
            id
            inviterUserId
            token
            message
            createdAt
        }
    }
}
        "#,
    )
    .unwrap();
}

fn elm_is_available() -> bool {
    StdCommand::new("elm").arg("--version").output().is_ok()
}

fn write_elm_build_files(ctx: &TestContext) {
    let elm_root = ctx.workspace_path.join("pyre/generated/client/elm");
    assert!(
        elm_root.exists(),
        "Expected generated Elm directory to exist"
    );

    std::fs::write(
        elm_root.join("elm.json"),
        r#"{
    "type": "application",
    "source-directories": [
        "."
    ],
    "elm-version": "0.19.1",
    "dependencies": {
        "direct": {
            "elm/browser": "1.0.2",
            "elm/core": "1.0.5",
            "elm/html": "1.0.0",
            "elm/json": "1.1.3",
            "elm/time": "1.0.0"
        },
        "indirect": {
            "elm/url": "1.0.0",
            "elm/virtual-dom": "1.0.3"
        }
    },
    "test-dependencies": {
        "direct": {},
        "indirect": {}
    }
}
"#,
    )
    .unwrap();

    let mut imports = String::new();
    imports.push_str("import Db\n");
    imports.push_str("import Db.Decode\n");
    imports.push_str("import Db.Delta\n");
    imports.push_str("import Db.Encode\n");
    imports.push_str("import Db.Id\n");
    imports.push_str("import Db.Stream\n");

    let query_dir = elm_root.join("Query");
    if query_dir.exists() {
        let mut query_modules: Vec<String> = std::fs::read_dir(&query_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("elm"))
            .filter_map(|path| {
                path.file_stem()
                    .and_then(|name| name.to_str())
                    .map(|name| format!("import Query.{}\n", name))
            })
            .collect();
        query_modules.sort();
        for import in query_modules {
            imports.push_str(&import);
        }
    }

    let main_module = format!(
        "module Main exposing (main)\n\nimport Browser\nimport Html exposing (Html, text)\n{}\n\nmain : Program () () msg\nmain =\n    Browser.sandbox\n        {{ init = ()\n        , update = \\_ model -> model\n        , view = \\_ -> text \"elm-build-ok\"\n        }}\n",
        imports
    );

    std::fs::write(elm_root.join("Main.elm"), main_module).unwrap();
}

fn run_elm_make_check(ctx: &TestContext) {
    // These tests have separate output directories but share Elm's package cache.
    // Concurrent cold builds can race while compiling dependency artifacts.
    static ELM_BUILD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _build = ELM_BUILD.lock().unwrap();
    let elm_root = ctx.workspace_path.join("pyre/generated/client/elm");
    let output = StdCommand::new("elm")
        .arg("make")
        .arg("Main.elm")
        .arg("--output=elm.js")
        .current_dir(&elm_root)
        .output()
        .expect("Failed to execute elm make");

    assert!(
        output.status.success(),
        "elm make failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn ensure_workspace_node_modules(ctx: &TestContext) {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let repo_node_modules = repo_root.join("node_modules");
    assert!(
        repo_node_modules.exists(),
        "Expected root node_modules to exist for bun runtime imports"
    );

    let workspace_node_modules = ctx.workspace_path.join("node_modules");
    if !workspace_node_modules.exists() {
        #[cfg(unix)]
        symlink(&repo_node_modules, &workspace_node_modules)
            .expect("Failed to symlink workspace node_modules");
    }
}

fn generate_runtime(ctx: &TestContext) {
    ctx.run_command("db")
        .args(["init", ".yak/yak.db", "--disposable"])
        .assert()
        .success();

    ctx.run_command("generate").assert().success();
    ensure_workspace_node_modules(ctx);
}

fn run_bun_verification_script(
    ctx: &TestContext,
    script_name: &str,
    script_source: &str,
    success_marker: &str,
    failure_label: &str,
) {
    std::fs::write(ctx.workspace_path.join(script_name), script_source).unwrap();

    let output = StdCommand::new("bun")
        .arg("run")
        .arg(script_name)
        .current_dir(&ctx.workspace_path)
        .output()
        .expect("Failed to execute bun runtime verification script");

    assert!(
        output.status.success(),
        "{} failed\nstdout:\n{}\nstderr:\n{}",
        failure_label,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(success_marker),
        "Expected {} marker in bun output. stdout:\n{}",
        success_marker,
        stdout
    );
}

fn build_payload_union_verify_script(seed_calls: &[&str], expected_rows: &[&str]) -> String {
    let mut script = String::new();

    script.push_str("import { createClient } from \"@libsql/client\";\n");
    script.push_str("import {\n");
    script.push_str("  SeedRunningNumber,\n");
    script.push_str("  SeedFinishedDone,\n");
    script.push_str("  SeedFinishedTimeout,\n");
    script.push_str("  SeedFinishedStringSeconds,\n");
    script.push_str("  SeedRunningIdle,\n");
    script.push_str("  SeedLifecycle,\n");
    script.push_str("  SeedNode,\n");
    script.push_str("  UpdateFinishedSession,\n");
    script.push_str("  GetAiSessions,\n");
    script.push_str("  GetNodes,\n");
    script.push_str("} from \"./pyre/generated/typescript/run.ts\";\n\n");
    script.push_str("const db = createClient({ url: \"file:.yak/yak.db\" });\n");

    for call in seed_calls {
        script.push_str("await ");
        script.push_str(call);
        script.push_str(";\n");
    }

    script
        .push_str("for (const invalid of [1735776000.5, \"1735776000.5\", \"July 11, 2026\"]) {\n");
    script.push_str("  let rejected = false;\n");
    script.push_str(
        "  try { await SeedFinishedDone(db, { endedAt: invalid }); } catch { rejected = true; }\n",
    );
    script.push_str("  if (!rejected) throw new Error(`Expected invalid DateTime to be rejected: ${JSON.stringify(invalid)}`);\n");
    script.push_str("}\n");

    script.push_str("await SeedNode(db, { content: { _type: \"Markdown\", body: \"hello\", metadata: { source: \"runner\" } } });\n");

    script.push_str("const storage = await db.execute('select typeof(updatedAt) as updatedAtType, typeof(lifecycle__endedAt) as endedAtType from aiSessions');\n");
    script.push_str("for (const row of storage.rows) {\n");
    script.push_str("  if (row.updatedAtType !== \"integer\") throw new Error(`Expected updatedAt INTEGER storage, got: ${JSON.stringify(row)}`);\n");
    script.push_str("  if (row.endedAtType !== \"integer\" && row.endedAtType !== \"null\") throw new Error(`Expected endedAt INTEGER or NULL storage, got: ${JSON.stringify(row)}`);\n");
    script.push_str("}\n");

    script.push_str("const result = await GetAiSessions(db, {});\n\n");
    script.push_str(&format!(
        "if (!result || !Array.isArray(result.aiSession) || result.aiSession.length !== {}) {{\n",
        expected_rows.len()
    ));
    script.push_str(&format!(
        "  throw new Error(`Expected exactly {} aiSession rows, got: ${{JSON.stringify(result)}}`);\n",
        expected_rows.len()
    ));
    script.push_str("}\n\n");
    script.push_str("function assertDate(label, value) {\n");
    script.push_str("  if (!(value instanceof Date) || Number.isNaN(value.getTime())) {\n");
    script.push_str("    throw new Error(`Expected ${label} to be a valid Date, got: ${JSON.stringify(value)}`);\n");
    script.push_str("  }\n");
    script.push_str("}\n\n");
    script.push_str("function assertMaybeDate(label, value) {\n");
    script.push_str("  if (value === null || value === undefined) {\n");
    script.push_str("    return;\n");
    script.push_str("  }\n\n");
    script.push_str("  assertDate(label, value);\n");
    script.push_str("}\n\n");
    script.push_str("const byId = new Map(result.aiSession.map((row) => [row.id, row]));\n\n");
    script.push_str("const expected = {\n");

    for row in expected_rows {
        script.push_str("  ");
        script.push_str(row);
        script.push_str("\n");
    }

    script.push_str("};\n\n");
    script.push_str("for (const [id, shape] of Object.entries(expected)) {\n");
    script.push_str("  const row = byId.get(Number(id));\n");
    script.push_str("  if (!row) {\n");
    script.push_str("    throw new Error(`Missing expected row id=${id}. Rows: ${JSON.stringify(result.aiSession)}`);\n");
    script.push_str("  }\n\n");
    script.push_str("  if (typeof row.status !== \"string\") {\n");
    script.push_str("    throw new Error(`Expected row ${id} status to decode as enum string, got: ${JSON.stringify(row.status)}`);\n");
    script.push_str("  }\n\n");
    script.push_str("  if (row.status !== shape.status) {\n");
    script.push_str("    throw new Error(`Expected row ${id} status ${shape.status}, got: ${JSON.stringify(row.status)}`);\n");
    script.push_str("  }\n\n");
    script.push_str("  assertDate(`row ${id}.updatedAt`, row.updatedAt);\n\n");
    script.push_str("  if (!row.lifecycle || typeof row.lifecycle !== \"object\") {\n");
    script.push_str("    throw new Error(`Expected row ${id} lifecycle object, got: ${JSON.stringify(row.lifecycle)}`);\n");
    script.push_str("  }\n\n");
    script.push_str("  if (row.lifecycle._type !== shape.lifecycleType) {\n");
    script.push_str("    throw new Error(`Expected row ${id} lifecycle._type ${shape.lifecycleType}, got: ${JSON.stringify(row.lifecycle._type)}`);\n");
    script.push_str("  }\n\n");
    script.push_str("  if (shape.reason !== undefined) {\n");
    script.push_str(
        "    if (row.lifecycle.reason !== undefined && row.lifecycle.reason !== shape.reason) {\n",
    );
    script.push_str("      throw new Error(`Expected row ${id} optional reason ${shape.reason} when present, got: ${JSON.stringify(row.lifecycle.reason)}`);\n");
    script.push_str("    }\n");
    script.push_str("  }\n\n");
    script.push_str("  if (shape.endedAt === \"date\") {\n");
    script.push_str("    assertDate(`row ${id}.lifecycle.endedAt`, row.lifecycle.endedAt);\n");
    script.push_str("  } else if (shape.endedAt === \"optional-date\") {\n");
    script.push_str("    assertMaybeDate(`row ${id}.lifecycle.endedAt`, row.lifecycle.endedAt);\n");
    script.push_str("  } else if (shape.endedAt === \"nullish\") {\n");
    script.push_str(
        "    if (row.lifecycle.endedAt !== null && row.lifecycle.endedAt !== undefined) {\n",
    );
    script.push_str("      throw new Error(`Expected row ${id} endedAt to be null or undefined, got: ${JSON.stringify(row.lifecycle.endedAt)}`);\n");
    script.push_str("    }\n");
    script.push_str("  } else {\n");
    script.push_str("    assertMaybeDate(`row ${id}.lifecycle.endedAt`, row.lifecycle.endedAt);\n");
    script.push_str("  }\n");
    script.push_str("}\n\n");
    script.push_str("const nodes = await GetNodes(db, {});\n");
    script.push_str("const content = nodes.node[0]?.content;\n");
    script.push_str("if (content?._type !== \"Markdown\" || content.body !== \"hello\" || content.metadata?.source !== \"runner\") {\n");
    script.push_str("  throw new Error(`Direct union parameter did not preserve nested JSON: ${JSON.stringify(nodes)}`);\n");
    script.push_str("}\n\n");
    script.push_str("console.log(\"payload-union-and-date-check-passed\");\n");

    script
}

#[test]
fn test_generate_command() {
    let ctx = TestContext::new();

    // Create a sample schema file (Pyre format, not SQL)
    write_basic_schema(&ctx);

    let assert = ctx.run_command("generate").assert().success();

    // Verify generated files were created
    assert!(ctx.workspace_path.join("pyre/generated").exists());
    // Verify at least one generated file exists
    assert!(std::fs::read_dir(ctx.workspace_path.join("pyre/generated"))
        .unwrap()
        .next()
        .is_some());
    let generated_count = walkdir::WalkDir::new(ctx.workspace_path.join("pyre/generated"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .count();
    assert_eq!(
        String::from_utf8_lossy(&assert.get_output().stdout),
        format!(
            "Generated {} files from ./pyre into ./pyre/generated.\n",
            generated_count
        )
    );
}

#[test]
fn test_generate_preserves_namespaced_session_id_storage_types() {
    let ctx = TestContext::new();
    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/Main")).unwrap();
    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/Other")).unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/session.pyre"),
        r#"
session {
    uuidRecordId UuidRecord.id?
    intRecordId  IntRecord.id?
}
"#,
    )
    .unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema/Main/schema.pyre"),
        r#"
record UuidRecord {
    id Id.Uuid @id
    @public
}
"#,
    )
    .unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema/Other/schema.pyre"),
        r#"
@syncable(false)
record IntRecord {
    id Id.Int @id
    @public
}
"#,
    )
    .unwrap();

    ctx.run_command("generate").assert().success();

    let decode = std::fs::read_to_string(
        ctx.workspace_path
            .join("pyre/generated/typescript/core/decode.ts"),
    )
    .unwrap();
    assert!(decode.contains("uuidRecordId?: string | null;"));
    assert!(decode.contains("intRecordId?: number | null;"));
    assert!(decode.contains("uuidRecordId: z.string().nullish(),"));
    assert!(decode.contains("intRecordId: z.number().int().nullish(),"));
}

#[test]
fn test_generate_embeds_namespaced_database_initializers() {
    let ctx = TestContext::new();
    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/Main")).unwrap();
    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/Campaign")).unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/session.pyre"),
        "session {\n}\n",
    )
    .unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema/Main/schema.pyre"),
        "record User {\n    id Id.Uuid @id\n    @public\n}\n",
    )
    .unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema/Campaign/schema.pyre"),
        "record Encounter {\n    id Id.Uuid @id\n    userId Main.User.id\n    user @link(userId, Main.User.id)\n    @public\n}\n",
    )
    .unwrap();

    ctx.run_command("generate").assert().success();

    let typescript = std::fs::read_to_string(
        ctx.workspace_path
            .join("pyre/generated/typescript/databases.ts"),
    )
    .unwrap();
    assert!(typescript.contains("\"Main\": database(\"Main\""));
    assert!(typescript.contains("\"Campaign\": database(\"Campaign\""));
    assert!(typescript.contains("record User"));
    assert!(typescript.contains("record Encounter"));

    let rust = std::fs::read_to_string(ctx.workspace_path.join("pyre/generated/rust/databases.rs"))
        .unwrap();
    assert!(rust.contains("pub mod main"));
    assert!(rust.contains("pub mod campaign"));
    assert!(rust.contains("pub async fn ensure_database"));

    let seed =
        std::fs::read_to_string(ctx.workspace_path.join("pyre/generated/rust/seed.rs")).unwrap();
    let main_start = seed.find("pub mod main").unwrap();
    let campaign_start = seed.find("pub mod campaign").unwrap();
    let (main, campaign) = if main_start < campaign_start {
        (&seed[main_start..campaign_start], &seed[campaign_start..])
    } else {
        (&seed[main_start..], &seed[campaign_start..main_start])
    };
    assert!(main.contains("pub struct SeedUsersRow"));
    assert!(!main.contains("SeedEncountersRow"));
    assert!(campaign.contains("pub struct SeedEncountersRow"));
    assert!(!campaign.contains("SeedUsersRow"));
    assert!(!campaign.contains("pub user:"));
    assert!(main.contains("Some(\"Main\")"));
    assert!(campaign.contains("Some(\"Campaign\")"));

    ctx.run_command("db")
        .args(["init", "main.db", "--namespace", "Main", "--disposable"])
        .assert()
        .success();
    ensure_workspace_node_modules(&ctx);
    run_bun_verification_script(
        &ctx,
        "namespaced-seed.ts",
        r#"
import assert from 'node:assert/strict';
import { createClient } from '@libsql/client';
import { init } from '@pyre/server/wasm';
import { fixtures, type SeedInput } from './pyre/generated/typescript/seed';
await init();
const db = createClient({ url: 'file:main.db' });
const input: SeedInput<'Campaign'> = {};
const wrong = await fixtures.Campaign.seed(db, input);
assert.equal(wrong.kind, 'error');
assert.match(wrong.error!.message, /expected database namespace 'Campaign', found 'Main'/);
const result = await fixtures.Main.seed(db, { users: [{}] });
assert.equal(result.kind, 'success');
console.log('namespaced-seed-ok');
"#,
        "namespaced-seed-ok",
        "namespaced generated seed verification",
    );
}

#[test]
fn test_generate_embeds_shared_session_type_in_each_standalone_schema() {
    let ctx = TestContext::new();
    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/Main")).unwrap();
    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/Child")).unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/session.pyre"),
        "session {\n    role MemberRole?\n}\n",
    )
    .unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema/Main/schema.pyre"),
        "type MemberRole\n   = Admin\n   | Player\n\nrecord Member {\n    @public\n    id Id.Uuid @id\n    role MemberRole\n}\n",
    )
    .unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema/Child/schema.pyre"),
        "record Document {\n    @allow(query) { Or(Session.role == Admin, Session.role == Player) }\n    @allow(insert, update, delete) { False }\n    id Id.Uuid @id\n}\n",
    )
    .unwrap();

    ctx.run_command("generate").assert().success();

    let typescript = std::fs::read_to_string(
        ctx.workspace_path
            .join("pyre/generated/typescript/databases.ts"),
    )
    .unwrap();
    assert_eq!(typescript.matches("type MemberRole").count(), 2);

    let rust = std::fs::read_to_string(ctx.workspace_path.join("pyre/generated/rust/databases.rs"))
        .unwrap();
    assert_eq!(rust.matches("type MemberRole").count(), 2);
}

#[test]
fn test_generated_seed_artifacts_include_typed_inputs() {
    let ctx = TestContext::new();

    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
@syncable(false)
record User {
    @tablename("accounts")
    id Id.Int @id
    name String @default("Anonymous")
    posts @link(Post.authorId)
    @public
}

record Post {
    @tablename("written_posts")
    id Id.Uuid @id
    authorId User.id
    title String
    summary String?
    status Status
    attrs Json<PostAttrs>
    jsonStatus Json<Status>?
    groupedStatus Json<Dict<List<Status?>>>?
    color Json<Color>?
    position Sequence.Int
    author @link(authorId, User.id)
    @public
}

type Status
   = Draft {}
   | Published { publishedAt DateTime, type String }

type Color = Red | Blue

type PostAttrs
   = PostAttrs { tags List<String?> }

type Attribute
   = AttributeText { value String }
   | AttributeGroup { fields Dict<Attribute> }

record Entity {
    id Id.Int @id
    attrs Json<Dict<Attribute>>
    @public
}
        "#,
    )
    .unwrap();

    generate_runtime(&ctx);
    for database in ["raw.db", "rust.db", "facets.db"] {
        ctx.run_command("db")
            .args(["init", database, "--disposable"])
            .assert()
            .success();
    }
    std::fs::write(
        ctx.workspace_path.join("fixture.json"),
        r#"{"accounts":[{"id":41,"updatedAt":1,"posts":[{
            "id":"00000000-0000-4000-8000-000000000051","title":"First","summary":null,"updatedAt":1,
            "status":{"_type":"Published","publishedAt":1,"type":"release"},
            "attrs":{"_type":"PostAttrs","tags":["pdf",null]}
        }]}]}"#,
    )
    .unwrap();
    let raw = ctx
        .run_command("db")
        .args(["seed", "raw.db", "--fixtures", "fixture.json"])
        .assert()
        .success();
    std::fs::write(
        ctx.workspace_path.join("expected.json"),
        &raw.get_output().stdout,
    )
    .unwrap();

    let server_ts = std::fs::read_to_string(
        ctx.workspace_path
            .join("pyre/generated/typescript/server.ts"),
    )
    .unwrap();
    let seed_ts =
        std::fs::read_to_string(ctx.workspace_path.join("pyre/generated/typescript/seed.ts"))
            .unwrap();
    let seed_rs =
        std::fs::read_to_string(ctx.workspace_path.join("pyre/generated/rust/seed.rs")).unwrap();

    assert!(server_ts.contains("export * from './seed';"));
    assert!(!seed_ts.contains("seedValidators"));
    assert!(!seed_ts.contains("\"position\"?:"));
    assert!(!seed_rs.contains("pub position:"));

    let compile_dir = ctx.workspace_path.join("seed-compile");
    std::fs::create_dir_all(compile_dir.join("src")).unwrap();
    std::fs::write(compile_dir.join("src/seed.rs"), seed_rs).unwrap();
    std::fs::write(
        compile_dir.join("Cargo.toml"),
        format!(
            r#"
[package]
name = "generated-seed-check"
version = "0.0.0"
edition = "2021"

[dependencies]
libsql = "0.10.0"
pyre = {{ path = {:?} }}
serde = {{ version = "1.0.203", features = ["derive"] }}
serde_json = "1.0.117"
tokio = {{ version = "1.38.0", features = ["macros", "rt-multi-thread"] }}
"#,
            env!("CARGO_MANIFEST_DIR")
        ),
    )
    .unwrap();
    std::fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.lock"),
        compile_dir.join("Cargo.lock"),
    )
    .unwrap();
    std::fs::write(
        compile_dir.join("src/main.rs"),
        r#"
mod seed;

#[tokio::main]
async fn main() {
    let input = seed::SeedInput {
        accounts: Some(vec![seed::SeedAccountsRow {
            id: Some(41),
            updated_at: Some(seed::DateTime::UnixSeconds(1)),
            posts: Some(vec![seed::SeedWrittenPostsRow {
                id: Some("00000000-0000-4000-8000-000000000051".into()),
                title: Some("First".to_string()),
                updated_at: Some(seed::DateTime::UnixSeconds(1)),
                 status: Some(seed::SeedStatus::Published {
                     published_at: seed::DateTime::UnixSeconds(1),
                     r#type: "release".into(),
                }),
                attrs: Some(seed::SeedPostAttrs::PostAttrs {
                    tags: vec![Some("pdf".to_string()), None],
                }),
                summary: seed::SeedField::Null,
                ..Default::default()
            }]),
            ..Default::default()
        }]),
        ..Default::default()
    };
    let read_json = |path| -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    };
    assert_eq!(serde_json::to_value(&input).unwrap(), read_json("fixture.json"));
    let db = libsql::Builder::new_local("rust.db").build().await.unwrap();
    let conn = db.connect().unwrap();
    let result = seed::seed(&conn, input).await.unwrap();
    assert_eq!(result.response, read_json("expected.json"));
}
"#,
    )
    .unwrap();
    let output = StdCommand::new("cargo")
        .args(["run", "--offline", "--quiet", "--manifest-path"])
        .arg(compile_dir.join("Cargo.toml"))
        .current_dir(&ctx.workspace_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "generated Rust seed failed to compile:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    run_bun_verification_script(
        &ctx,
        "verify-authored-fixture.ts",
        r#"
import assert from 'node:assert/strict';
import { createClient } from '@libsql/client';
import { init } from '@pyre/server/wasm';
import { seed, type SeedInput } from './pyre/generated/typescript/seed';

await init();
const authorId = 41;
const foundation = { accounts: [{ id: authorId, updatedAt: 1, posts: [{
  id: '00000000-0000-4000-8000-000000000051', title: 'First', summary: null, updatedAt: 1,
  status: { _type: 'Published', publishedAt: 1, type: 'release' },
  attrs: { _type: 'PostAttrs', tags: ['pdf', null] },
}] }] } satisfies SeedInput;
assert.deepEqual(JSON.parse(JSON.stringify(foundation)), await Bun.file('fixture.json').json());
const db = createClient({ url: 'file:.yak/yak.db' });
assert.deepEqual(await seed(db, foundation), {
  kind: 'success', response: await Bun.file('expected.json').json(),
});

const facets = createClient({ url: 'file:facets.db' });
const extension = {
  accounts: [{ id: 42, name: 'Second' }, { id: authorId }],
  written_posts: [{ authorId, title: 'Flat reference', status: { _type: 'Draft' },
    attrs: { _type: 'PostAttrs', tags: [] } }],
} satisfies SeedInput;
const combined = { ...extension, accounts: [...foundation.accounts, ...extension.accounts] };
const size = async (table: 'accounts' | 'written_posts') =>
  (await facets.execute(`select count(*) as n from ${table}`)).rows[0].n;
const combinedError = await seed(facets, combined);
assert.equal(combinedError.kind, 'error');
assert.match(combinedError.error!.message, /accounts\[2\]/);
assert.equal(await size('accounts'), 0);
assert.equal(await size('written_posts'), 0);

assert.equal((await seed(facets, foundation)).kind, 'success');
const separateError = await seed(facets, extension);
assert.equal(separateError.kind, 'error');
assert.match(separateError.error!.message, /accounts\[1\]/);
assert.equal(await size('accounts'), 1);
assert.equal(await size('written_posts'), 1);
assert.equal((await seed(facets, { ...extension, accounts: extension.accounts.slice(0, 1) })).kind, 'success');
assert.equal((await facets.execute('select authorId from written_posts where title = \'Flat reference\'')).rows[0].authorId, authorId);
console.log('authored-fixture-ok');
"#,
        "authored-fixture-ok",
        "generated Rust/TypeScript and raw JSON conformance",
    );

    std::fs::write(
        ctx.workspace_path.join("check-fixture-types.ts"),
        r#"
import type { SeedInput } from './pyre/generated/typescript/seed';

({ written_posts: [{
  status: 'Draft',
  jsonStatus: { _type: 'Draft' },
  groupedStatus: { group: [null, 'Draft', { _type: 'Draft' }] },
  color: 'Red',
}, {
  status: { _type: 'Draft' },
  jsonStatus: 'Draft',
  color: { _type: 'Red' },
}] }) satisfies SeedInput;
// @ts-expect-error A variant with a payload cannot use string shorthand.
({ written_posts: [{ jsonStatus: 'Published' }] }) satisfies SeedInput;
"#,
    )
    .unwrap();
    let output = StdCommand::new("node_modules/.bin/tsc")
        .args([
            "--noEmit",
            "--strict",
            "--skipLibCheck",
            "--module",
            "preserve",
            "--moduleResolution",
            "bundler",
            "--target",
            "es2022",
            "check-fixture-types.ts",
        ])
        .current_dir(&ctx.workspace_path)
        .output()
        .expect("typecheck generated fixture authoring module");
    assert!(
        output.status.success(),
        "generated TypeScript seed failed to compile:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn test_generate_manifest_includes_query_runtime_metadata() {
    let ctx = TestContext::new();

    std::fs::write(
        ctx.workspace_path.join("pyre/session.pyre"),
        r#"
session {
    userId Int
}
        "#,
    )
    .unwrap();

    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"

record User {
    id Id.Uuid @id
    ownerId Int
    name String
    settings Json?
    updatedAt Int
    @allow(*) { ownerId == Session.userId }
}
        "#,
    )
    .unwrap();
    ctx.run_command("generate").assert().success();

    let manifest_path = ctx.workspace_path.join("pyre/generated/manifest.json");
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(manifest_path).unwrap()).unwrap();
    let queries = manifest["queries"]
        .as_object()
        .expect("queries should be object");
    let update_user = queries
        .values()
        .find(|query| query["operation"] == "update")
        .expect("generated update query should be present");

    assert_eq!(manifest["version"], serde_json::json!(1));
    assert_eq!(manifest["session_schema"]["userId"]["type"], "Int");
    assert_eq!(update_user["input_schema"]["settings"]["nullable"], true);
    assert!(update_user["optional_input_args"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("settings")));
    assert_eq!(
        update_user["json_input_args"],
        serde_json::json!(["settings"])
    );
    assert_eq!(update_user["session_args"], serde_json::json!(["userId"]));
    assert!(update_user["sql"]
        .as_array()
        .unwrap()
        .iter()
        .any(|statement| {
            statement["params"]
                .as_array()
                .unwrap()
                .iter()
                .any(|param| param == "settings__is_set")
        }));
}

#[test]
fn test_serve_starts_http_server_and_runs_query() {
    let ctx = TestContext::new();
    write_basic_schema(&ctx);
    std::fs::write(
        ctx.workspace_path.join("pyre/query.pyre"),
        r#"
query GetUsers {
    user {
        id
        name
    }
}
        "#,
    )
    .unwrap();

    let db_path = ctx.workspace_path.join("db/app.db");
    ctx.run_command("db")
        .arg("init")
        .arg(db_path.to_str().unwrap())
        .arg("--disposable")
        .assert()
        .success();
    ctx.run_command("generate").assert().success();

    let manifest_path = ctx.workspace_path.join("pyre/generated/manifest.json");
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(manifest_path).unwrap()).unwrap();
    let query_id = manifest["queries"]
        .as_object()
        .unwrap()
        .values()
        .find(|query| query["operation"] == "query")
        .and_then(|query| query["id"].as_str())
        .expect("generated query id")
        .to_string();

    let port = free_loopback_port();
    let mut command = StdCommand::new(assert_cmd::cargo::cargo_bin("pyre"));
    command
        .current_dir(&ctx.workspace_path)
        .arg("serve")
        .arg(db_path.to_str().unwrap())
        .arg("--port")
        .arg(port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = command.spawn().unwrap();
    let _server = ServerGuard { child };

    wait_for_health(port);

    let (health_status, health_body) = http_request(port, "GET", "/health", None);
    assert_eq!(health_status, 200);
    let health: serde_json::Value = serde_json::from_str(&health_body).unwrap();
    assert_eq!(health["ok"], serde_json::json!(true));
    assert_eq!(health["databaseId"], serde_json::json!("default"));

    let (query_status, query_body) =
        http_request(port, "POST", &format!("/db/{}", query_id), Some("{}"));
    assert_eq!(query_status, 200, "query body: {}", query_body);
    let result: serde_json::Value = serde_json::from_str(&query_body).unwrap();
    assert_eq!(result["user"], serde_json::json!([]));
}

#[test]
fn test_serve_requires_a_manifest_matching_metadata_only_retirement() {
    let ctx = TestContext::new();
    let path = ctx.workspace_path.join("pyre/schema.pyre");
    let source = "type State = Current | Legacy\nrecord Note {\n @public\n id Id.Uuid @id\n state State\n}\n";
    std::fs::write(&path, source).unwrap();
    ctx.run_command("migration")
        .args(["create", "root"])
        .assert()
        .success();
    ctx.run_command("db")
        .args(["init", "app.db"])
        .assert()
        .success();
    ctx.run_command("generate").assert().success();
    std::fs::write(&path, source.replace("| Legacy", "| Legacy @retired")).unwrap();
    ctx.run_command("migration")
        .args(["create", "retire"])
        .assert()
        .success();
    ctx.run_command("migrate").arg("app.db").assert().success();
    let port = free_loopback_port().to_string();
    ctx.run_command("serve")
        .args(["app.db", "--port", &port])
        .timeout(Duration::from_secs(5))
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "does not match the installed schema",
        ));

    ctx.run_command("generate").assert().success();
    let child = StdCommand::new(assert_cmd::cargo::cargo_bin("pyre"))
        .current_dir(&ctx.workspace_path)
        .args(["serve", "app.db", "--port", &port])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _server = ServerGuard { child };
    wait_for_health(port.parse().unwrap());
}

#[test]
fn test_serve_http_authority_without_sse_and_untrusted_connection_id() {
    use base64::Engine;
    use std::io::{BufRead, BufReader};
    let ctx = TestContext::new();
    std::fs::write(
        ctx.workspace_path.join("pyre/session.pyre"),
        "session {\n    userId Int\n}\n",
    )
    .unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
record Note {
    @allow(query) { owner == Session.userId }
    @allow(insert, update, delete) { True }
    key Id.Uuid @id
    owner Int
    title String
}
"#,
    )
    .unwrap();
    let db_path = ctx.workspace_path.join("db/app.db");
    ctx.run_command("db")
        .arg("init")
        .arg(&db_path)
        .arg("--disposable")
        .assert()
        .success();
    ctx.run_command("generate").assert().success();
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(ctx.workspace_path.join("pyre/generated/manifest.json")).unwrap(),
    )
    .unwrap();
    let create = manifest["queries"]
        .as_object()
        .unwrap()
        .values()
        .find(|q| q["operation"] == "insert")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    let port = free_loopback_port();
    let child = StdCommand::new(assert_cmd::cargo::cargo_bin("pyre"))
        .current_dir(&ctx.workspace_path)
        .arg("serve")
        .arg(&db_path)
        .args([
            "--port",
            &port.to_string(),
            "--session-header",
            "x-pyre-session",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _server = ServerGuard { child };
    wait_for_health(port);
    let auth = |id| {
        format!(
            "x-pyre-session: {}\r\n",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(format!(r#"{{"userId":{id}}}"#))
        )
    };
    let mutate = |key: &str, owner, connection: &str| {
        let input = serde_json::json!({"key":key,"owner":owner,"title":"private"}).to_string();
        let (status, body) = http_request_with_headers(
            port,
            "POST",
            &format!("/db/{create}?sync=true{connection}"),
            Some(&input),
            &auth(1),
        );
        assert_eq!(status, 200, "{body}");
        serde_json::from_str::<serde_json::Value>(&body).unwrap()
    };
    // The first write has no SSE connections at all, but must settle from HTTP authority.
    let first = mutate("01900000-0000-7000-8000-000000000001", 1, "");
    assert_eq!(first["sync"]["type"], "delta", "{first}");
    assert!(
        first["sync"]["data"][0]["rows"][0]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("private")),
        "{first}"
    );
    assert!(first["sync"]["serverRevision"].as_i64().unwrap() > 0);
    assert!(first["sync"]["databaseEpoch"].is_string());

    // Connect a different reader, then maliciously name its connection as the origin.
    let mut peer = TcpStream::connect(("127.0.0.1", port)).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    peer.write_all(
        format!(
            "GET /sync/events HTTP/1.1\r\nHost: localhost\r\n{}\r\n",
            auth(2)
        )
        .as_bytes(),
    )
    .unwrap();
    let mut peer = BufReader::new(peer);
    let mut event = || loop {
        let mut line = String::new();
        assert!(peer.read_line(&mut line).unwrap() > 0);
        if let Some(data) = line.strip_prefix("data:") {
            break serde_json::from_str::<serde_json::Value>(data.trim()).unwrap();
        }
    };
    let connected = event();
    let forged = format!(
        "&connectionId={}",
        connected["connectionId"].as_str().unwrap()
    );
    let second = mutate("01900000-0000-7000-8000-000000000002", 2, &forged);
    assert_eq!(second["sync"]["type"], "delta", "{second}");
    assert_eq!(
        second["sync"]["data"],
        serde_json::json!([]),
        "HTTP cannot borrow peer authority: {second}"
    );
    let broadcast = event();
    assert!(
        broadcast["data"][0]["rows"][0]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("private")),
        "peer broadcast was suppressed: {broadcast}"
    );
    assert_eq!(
        broadcast["serverRevision"],
        second["sync"]["serverRevision"]
    );
}

#[test]
fn test_format_command() {
    let ctx = TestContext::new();

    // Create a schema file (needed for query formatting)
    write_basic_schema(&ctx);

    // Create an unformatted query file (Pyre format, not SQL)
    std::fs::write(
        ctx.workspace_path.join("pyre/queries.pyre"),
        r#"
        query   GetUsers   {
            user   {
                id
                name
            }
        }
        "#,
    )
    .unwrap();

    // Format the specific query file
    ctx.run_command("format")
        .arg("pyre/queries.pyre")
        .assert()
        .success()
        .stdout("Formatted 1 Pyre file in ./pyre.\n");

    // Verify formatted content (should be properly formatted Pyre query)
    let formatted = std::fs::read_to_string(ctx.workspace_path.join("pyre/queries.pyre")).unwrap();

    // The format command should have formatted the query
    // Check that the file still contains the query (may be reformatted)
    // Format might normalize spacing, so we check for key parts
    assert!(
        formatted.contains("query") || formatted.contains("GetUsers"),
        "Formatted content: {}",
        formatted
    );
    assert!(
        formatted.contains("user") || formatted.contains("User"),
        "Formatted content: {}",
        formatted
    );
}

#[test]
fn test_format_schema_file_adds_reverse_links_from_other_schema_files() {
    let ctx = TestContext::new();

    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/App")).unwrap();

    std::fs::write(
        ctx.workspace_path.join("pyre/schema/App/schema.pyre"),
        r#"record Rulebook {
    id Int @id
    name String
}
        "#,
    )
    .unwrap();

    std::fs::write(
        ctx.workspace_path
            .join("pyre/schema/App/schema_rulebook_version.pyre"),
        r#"record RulebookVersion {
    id Int @id
    rulebookId Rulebook.id

    rulebook @link(rulebookId, Rulebook.id)
}
        "#,
    )
    .unwrap();

    ctx.run_command("format")
        .arg("pyre/schema/App/schema.pyre")
        .assert()
        .success();

    let formatted =
        std::fs::read_to_string(ctx.workspace_path.join("pyre/schema/App/schema.pyre")).unwrap();

    assert!(
        formatted.contains("rulebookVersions @link(RulebookVersion.rulebookId)"),
        "Formatted content: {}",
        formatted
    );
}

#[test]
fn test_migration_creates_migrations_directory_and_file() {
    let ctx = TestContext::new();
    write_basic_schema(&ctx);

    ctx.run_command("migration")
        .args(["create", "initial"])
        .assert()
        .success();

    let migration_dir = ctx.workspace_path.join("pyre/migrations");
    assert!(migration_dir.exists(), "pyre/migrations should be created");
    assert!(
        std::fs::read_dir(migration_dir).unwrap().next().is_some(),
        "pyre/migrations should contain at least one migration folder"
    );
}

#[test]
fn test_check_success_prints_verification_counts() {
    let ctx = TestContext::new();
    write_basic_schema(&ctx);

    std::fs::write(
        ctx.workspace_path.join("pyre/queries.pyre"),
        r#"
query GetUsers {
    user {
        id
        name
    }
}

        "#,
    )
    .unwrap();

    ctx.run_command("check")
        .assert()
        .success()
        .stdout("Checked 3 Pyre files in ./pyre.\n");
}

#[test]
fn test_check_rejects_session_declaration_in_schema_file() {
    let ctx = TestContext::new();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
session {
    userId Int
}

record User {
    id Int @id
    @public
}
        "#,
    )
    .unwrap();

    ctx.run_command("check")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Define the shared session in pyre/session.pyre",
        ));
}

#[test]
fn test_check_rejects_non_session_definitions_in_session_file() {
    let ctx = TestContext::new();
    write_basic_schema(&ctx);
    std::fs::write(
        ctx.workspace_path.join("pyre/session.pyre"),
        "session {\n    userId Int\n}\n\nrecord Invalid {\n    id Int @id\n}\n",
    )
    .unwrap();

    ctx.run_command("check")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "may only contain one session declaration",
        ));
}

#[test]
fn test_migrate_push_requires_explicit_creation() {
    let ctx = TestContext::new();
    write_basic_schema(&ctx);

    let db_path = ctx.workspace_path.join(".yak/yak.db");
    assert!(!db_path.exists(), "db should not exist before push");

    ctx.run_command("migrate")
        .arg(".yak/yak.db")
        .arg("--push")
        .assert()
        .failure();
    assert!(!db_path.exists());
    ctx.run_command("db")
        .args(["init", ".yak/yak.db", "--disposable"])
        .assert()
        .success();
    assert!(db_path.exists());
}

#[tokio::test]
async fn test_disposable_init_creates_enum_columns_and_records_schema() {
    let ctx = TestContext::new();

    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
type TaskStatus
   = Pending
   | InProgress

record Task {
    @public
    id     Id.Uuid    @id
    title  String
    status TaskStatus
}
        "#,
    )
    .unwrap();

    ctx.run_command("db")
        .args(["init", ".yak/yak.db", "--disposable"])
        .assert()
        .success();

    let db_path = ctx.workspace_path.join(".yak/yak.db");
    let db = libsql::Builder::new_local(db_path.to_str().unwrap())
        .build()
        .await
        .unwrap();
    let conn = db.connect().unwrap();

    let mut pragma_rows = conn.query("pragma table_info('tasks')", ()).await.unwrap();
    let mut has_status = false;
    while let Some(row) = pragma_rows.next().await.unwrap() {
        let column_name: String = row.get(1).unwrap();
        if column_name == "status" {
            has_status = true;
            break;
        }
    }

    assert!(
        has_status,
        "tasks.status should exist after disposable init for enum-backed fields"
    );

    let mut schema_rows = conn
        .query(
            "select schema from _pyre_migrations where schema is not null order by id desc limit 1",
            (),
        )
        .await
        .unwrap();

    let schema_row = schema_rows
        .next()
        .await
        .unwrap()
        .expect("_pyre_migrations should contain a schema-bearing row");
    let schema_source: String = schema_row.get(0).unwrap();

    assert!(
        schema_source.contains("status TaskStatus"),
        "_pyre_migrations should store the pushed schema source"
    );
}

#[tokio::test]
async fn test_migrate_push_reports_stored_schema_parse_errors() {
    let ctx = TestContext::new();
    write_clocktower_schema(
        &ctx,
        "@syncable(false)\nrecord Note {\n    id Int @id\n    body String\n    @public\n}\n",
    );

    ctx.run_command("db")
        .args([
            "init",
            ".yak/clocktower.db",
            "--namespace",
            "Clocktower",
            "--disposable",
        ])
        .assert()
        .success();
    replace_stored_schema(&ctx, "record {").await;

    ctx.run_command("migrate")
        .arg(".yak/clocktower.db")
        .arg("--namespace")
        .arg("Clocktower")
        .arg("--push")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Stored schema in database '.yak/clocktower.db' for namespace 'Clocktower' failed to parse:",
        ))
        .stderr(predicate::str::contains("schema.pyre"))
        .stderr(predicate::str::contains("record {"))
        .stderr(predicate::str::contains("No schema found in the database").not());
}

#[tokio::test]
async fn test_migrate_push_reports_stored_schema_typecheck_errors() {
    let ctx = TestContext::new();
    write_clocktower_schema(
        &ctx,
        "@syncable(false)\nrecord Note {\n    id Int @id\n    body String\n    @public\n}\n",
    );

    ctx.run_command("db")
        .args([
            "init",
            ".yak/clocktower.db",
            "--namespace",
            "Clocktower",
            "--disposable",
        ])
        .assert()
        .success();
    replace_stored_schema(
        &ctx,
        "@syncable(false)\nrecord Note {\n    id Int @id\n    missing MissingType\n    @public\n}\n",
    )
    .await;

    ctx.run_command("migrate")
        .arg(".yak/clocktower.db")
        .arg("--namespace")
        .arg("Clocktower")
        .arg("--push")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Stored schema in database '.yak/clocktower.db' for namespace 'Clocktower' failed to typecheck:",
        ))
        .stderr(predicate::str::contains("schema.pyre"))
        .stderr(predicate::str::contains("missing MissingType"))
        .stderr(predicate::str::contains(
            "I don't recognize the MissingType type",
        ))
        .stderr(predicate::str::contains("No schema found in the database").not());
}

#[test]
fn test_migrate_push_preserves_missing_current_source_namespace_error() {
    let ctx = TestContext::new();
    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/Clocktower")).unwrap();
    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/Main")).unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema/Main/schema.pyre"),
        "record User {\n    id Int @id\n    @public\n}\n",
    )
    .unwrap();

    ctx.run_command("migrate")
        .arg(".yak/clocktower.db")
        .arg("--namespace")
        .arg("Clocktower")
        .arg("--push")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Error: No schema found for namespace 'Clocktower'",
        ))
        .stderr(predicate::str::contains("Stored schema in database").not());
}

#[test]
fn test_migrate_push_with_valid_stored_schema_still_succeeds() {
    let ctx = TestContext::new();
    let schema_path = ctx
        .workspace_path
        .join("pyre/schema/Clocktower/schema.pyre");
    write_clocktower_schema(
        &ctx,
        "@syncable(false)\nrecord Note {\n    id Int @id\n    body String\n    @public\n}\n",
    );

    ctx.run_command("db")
        .args([
            "init",
            ".yak/clocktower.db",
            "--namespace",
            "Clocktower",
            "--disposable",
        ])
        .assert()
        .success();
    std::fs::write(
        schema_path,
        "@syncable(false)\nrecord Note {\n    id Int @id\n    body String\n    summary String?\n    @public\n}\n",
    )
    .unwrap();

    ctx.run_command("migrate")
        .arg(".yak/clocktower.db")
        .arg("--namespace")
        .arg("Clocktower")
        .arg("--push")
        .assert()
        .success();
}

#[tokio::test]
async fn test_migrate_push_records_immutable_only_schema_change() {
    let ctx = TestContext::new();
    let schema_path = ctx.workspace_path.join("pyre/schema.pyre");
    std::fs::write(
        &schema_path,
        "@syncable(false)\nrecord Document {\n    id Int @id\n    ownerId Int\n    title String\n    @public\n}\n",
    )
    .unwrap();

    ctx.run_command("db")
        .args(["init", ".yak/yak.db", "--disposable"])
        .assert()
        .success();
    std::fs::write(
        &schema_path,
        "@syncable(false)\nrecord Document {\n    id Int @id\n    ownerId Int @immutable\n    title String\n    @public\n}\n",
    )
    .unwrap();
    ctx.run_command("migrate")
        .arg(".yak/yak.db")
        .arg("--push")
        .assert()
        .success();

    let db_path = ctx.workspace_path.join(".yak/yak.db");
    let db = libsql::Builder::new_local(db_path.to_str().unwrap())
        .build()
        .await
        .unwrap();
    let conn = db.connect().unwrap();
    let mut rows = conn
        .query(
            "select sql, schema from _pyre_migrations where finished_at is not null order by id desc limit 1",
            (),
        )
        .await
        .unwrap();
    let row = rows.next().await.unwrap().expect("latest push exists");
    let sql: String = row.get(0).unwrap();
    let schema_source: String = row.get(1).unwrap();
    assert!(sql.is_empty(), "an immutable-only push must emit no DDL");
    assert!(schema_source.contains("@immutable"));

    let loaded = pyre::server::schema::load_schema_from_database(&conn)
        .await
        .expect("stored immutable schema should reload");
    let owner_id = loaded
        .context()
        .unwrap()
        .tables
        .values()
        .find(|table| table.record.name == "Document")
        .and_then(|table| {
            pyre::ast::collect_columns(&table.record.fields)
                .into_iter()
                .find(|col| col.name == "ownerId")
        })
        .expect("Document.ownerId exists");
    assert!(pyre::ast::is_immutable(&owner_id));

    let update = pyre::parser::parse_query(
        "update.pyre",
        "update Transfer($id: Int, $ownerId: Int) { document { @where { id == $id } ownerId = $ownerId } }",
    )
    .expect("update parses");
    let errors = match pyre::typecheck::check_queries(&update, loaded.context().unwrap()) {
        Ok(_) => panic!("stored metadata should reject immutable updates"),
        Err(errors) => errors,
    };
    assert!(errors.iter().any(|error| matches!(
        error.error_type,
        pyre::error::ErrorType::ImmutableColumnCannotBeUpdated { ref field }
            if field == "ownerId"
    )));
}

#[tokio::test]
async fn test_migrate_push_applies_physical_and_immutable_changes_together() {
    let ctx = TestContext::new();
    let schema_path = ctx.workspace_path.join("pyre/schema.pyre");
    std::fs::write(
        &schema_path,
        "@syncable(false)\nrecord Document {\n    id Int @id\n    ownerId Int\n    @public\n}\n",
    )
    .unwrap();
    ctx.run_command("db")
        .args(["init", ".yak/yak.db", "--disposable"])
        .assert()
        .success();

    std::fs::write(
        &schema_path,
        "@syncable(false)\nrecord Document {\n    id Int @id\n    ownerId Int @immutable\n    summary String?\n    @public\n}\n",
    )
    .unwrap();
    ctx.run_command("migrate")
        .arg(".yak/yak.db")
        .arg("--push")
        .assert()
        .success();

    let db_path = ctx.workspace_path.join(".yak/yak.db");
    let db = libsql::Builder::new_local(db_path.to_str().unwrap())
        .build()
        .await
        .unwrap();
    let conn = db.connect().unwrap();
    let mut columns = conn
        .query("pragma table_info('documents')", ())
        .await
        .unwrap();
    let mut has_summary = false;
    while let Some(row) = columns.next().await.unwrap() {
        has_summary |= row.get::<String>(1).unwrap() == "summary";
    }
    assert!(has_summary, "the physical column change should be applied");

    let mut rows = conn
        .query(
            "select sql, schema from _pyre_migrations where finished_at is not null order by id desc limit 1",
            (),
        )
        .await
        .unwrap();
    let row = rows.next().await.unwrap().expect("latest push exists");
    let sql: String = row.get(0).unwrap();
    let schema_source: String = row.get(1).unwrap();
    assert!(
        sql.is_empty(),
        "direct pushes store schema metadata separately from executed DDL"
    );
    assert!(
        !sql.contains("immutable"),
        "immutability has no physical DDL"
    );
    assert!(schema_source.contains("@immutable"));
    let loaded = pyre::server::schema::load_schema_from_database(&conn)
        .await
        .expect("mixed-change schema metadata should reload");
    let owner_id = loaded
        .context()
        .unwrap()
        .tables
        .values()
        .find(|table| table.record.name == "Document")
        .and_then(|table| {
            pyre::ast::collect_columns(&table.record.fields)
                .into_iter()
                .find(|col| col.name == "ownerId")
        })
        .expect("Document.ownerId exists");
    assert!(pyre::ast::is_immutable(&owner_id));
}

#[tokio::test]
async fn test_namespaced_migrate_push_records_standalone_shared_session_types() {
    let ctx = TestContext::new();
    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/Main")).unwrap();
    std::fs::create_dir_all(ctx.workspace_path.join("pyre/schema/Clocktower")).unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/session.pyre"),
        "session {\n    memberRole MemberRole?\n    memberId Member.id?\n}\n",
    )
    .unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema/Main/schema.pyre"),
        "type MemberRole\n   = GM\n   | GamePlayer\n   | Observer\n\nrecord Member {\n    @public\n    id Id.Uuid @id\n}\n",
    )
    .unwrap();
    std::fs::write(
        ctx.workspace_path
            .join("pyre/schema/Clocktower/schema.pyre"),
        "record Game {\n    @allow(query) { Or(Session.memberRole == GM, Session.memberRole == GamePlayer) }\n    @allow(insert, update, delete) { False }\n    id       Id.Uuid @id\n    memberId Main.Member.id\n}\n",
    )
    .unwrap();

    ctx.run_command("db")
        .args([
            "init",
            ".yak/clocktower.db",
            "--namespace",
            "Clocktower",
            "--disposable",
        ])
        .assert()
        .success();

    let db_path = ctx.workspace_path.join(".yak/clocktower.db");
    let db = libsql::Builder::new_local(db_path.to_str().unwrap())
        .build()
        .await
        .unwrap();
    let conn = db.connect().unwrap();
    let mut rows = conn
        .query(
            "select schema from _pyre_migrations where schema is not null order by id desc limit 1",
            (),
        )
        .await
        .unwrap();
    let row = rows
        .next()
        .await
        .unwrap()
        .expect("_pyre_migrations should contain a schema-bearing row");
    let schema_source: String = row.get(0).unwrap();

    assert!(schema_source.contains("type MemberRole\n   = GM\n   | GamePlayer\n   | Observer"));
    assert!(schema_source.contains("memberId Main.Member.id"));
    assert!(!schema_source.contains("@schemaSnapshot"));
    let mut identities = conn.query("select identity_kind from _pyre_external_identities where namespace = 'Main' and record_name = 'Member' and field_name = 'id'", ()).await.unwrap();
    assert_eq!(
        identities
            .next()
            .await
            .unwrap()
            .unwrap()
            .get::<String>(0)
            .unwrap(),
        "Id.Uuid"
    );
    assert!(schema_source.contains("Member.id?"));

    pyre::server::schema::load_schema_from_database(&conn)
        .await
        .expect("stored Clocktower schema should reload and typecheck independently");
    conn.execute("delete from _pyre_external_identities", ())
        .await
        .unwrap();
    assert!(pyre::server::schema::load_schema_from_database(&conn)
        .await
        .is_err());
    drop(identities);
    drop(rows);
    drop(row);
    // Maintenance works without migration files or physical table changes.
    ctx.run_command("migrate")
        .arg(".yak/clocktower.db")
        .arg("--namespace")
        .arg("Clocktower")
        .arg("--push")
        .assert()
        .success();
    pyre::server::schema::load_schema_from_database(&conn)
        .await
        .expect("migrate restores metadata without SQL changes");
    conn.execute("delete from _pyre_external_identities", ())
        .await
        .unwrap();
    ctx.run_command("migration")
        .args(["create", "metadata-check"])
        .arg("--namespace")
        .arg("Clocktower")
        .assert()
        .success();
    assert!(
        pyre::server::schema::load_schema_from_database(&conn)
            .await
            .is_err(),
        "generating a migration is read-only for stored metadata"
    );
    ctx.run_command("migrate")
        .arg(".yak/clocktower.db")
        .arg("--namespace")
        .arg("Clocktower")
        .arg("--push")
        .assert()
        .success();
    pyre::server::schema::load_schema_from_database(&conn)
        .await
        .expect("normal migration restores loading");
    conn.execute(
        "update _pyre_external_identities set identity_kind = 'Id.Int'",
        (),
    )
    .await
    .unwrap();
    conn.execute(
        "insert into _pyre_external_identities values ('Obsolete', 'Removed', 'id', 'Id.Uuid')",
        (),
    )
    .await
    .unwrap();
    ctx.run_command("migrate")
        .arg(".yak/clocktower.db")
        .arg("--namespace")
        .arg("Clocktower")
        .arg("--push")
        .assert()
        .success();
    let mut metadata = conn
        .query(
            "select namespace, identity_kind from _pyre_external_identities",
            (),
        )
        .await
        .unwrap();
    let entry = metadata.next().await.unwrap().unwrap();
    assert_eq!(entry.get::<String>(0).unwrap(), "Main");
    assert_eq!(entry.get::<String>(1).unwrap(), "Id.Uuid");
    assert!(metadata.next().await.unwrap().is_none());
    drop(metadata);
    conn.execute("delete from _pyre_external_identities", ())
        .await
        .unwrap();
    ctx.run_command("migrate")
        .arg(".yak/clocktower.db")
        .arg("--namespace")
        .arg("Clocktower")
        .arg("--push")
        .assert()
        .success();
    pyre::server::schema::load_schema_from_database(&conn)
        .await
        .expect("push also restores metadata");
}

#[test]
fn migration_create_expects_files_for_standalone_inputs() {
    let ctx = TestContext::new();
    write_basic_schema(&ctx);
    let inline = "x".repeat(1024);
    ctx.run_command("migration")
        .args(["create", "initial", "--schema", &inline])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--schema expects a file path"));

    let create = [
        "create",
        "initial",
        "--draft",
        "--schema",
        "pyre/schema.pyre",
        "--external-identities",
    ];
    ctx.run_command("migration")
        .args(create)
        .arg(format!("[\"{inline}\"]"))
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--external-identities expects a file path",
        ));

    std::fs::write(ctx.workspace_path.join("identities.json"), "[]").unwrap();
    ctx.run_command("migration")
        .args(create)
        .arg("identities.json")
        .assert()
        .success();
}

#[test]
fn test_migrate_without_migrations_shows_targeted_error() {
    let ctx = TestContext::new();
    write_basic_schema(&ctx);

    ctx.run_command("db")
        .args(["init", ".yak/yak.db"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "preserved initialization requires finalized history",
        ))
        .stderr(predicate::str::contains("pyre migration create"));
}

#[test]
fn test_migrate_reports_up_to_date_when_no_work_is_needed() {
    let ctx = TestContext::new();
    write_basic_schema(&ctx);

    ctx.run_command("migration")
        .args(["create", "initial"])
        .assert()
        .success();

    ctx.run_command("db")
        .args(["init", ".yak/yak.db"])
        .assert()
        .success();

    ctx.run_command("migrate")
        .arg(".yak/yak.db")
        .assert()
        .success()
        .stdout(predicate::str::contains("Applied 0 finalized migration(s)"));
}

#[test]
fn test_preserved_init_rejects_tampered_migration_sql() {
    let ctx = TestContext::new();
    write_basic_schema(&ctx);

    ctx.run_command("migration")
        .args(["create", "initial"])
        .assert()
        .success();

    let migration_sql = first_migration_sql_path(&ctx);
    std::fs::write(migration_sql, "").unwrap();

    ctx.run_command("db")
        .args(["init", ".yak/yak.db"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("hash"));
    assert!(!ctx.workspace_path.join(".yak/yak.db").exists());
}

#[test]
fn test_migrate_refuses_automatic_destructive_reconciliation() {
    let ctx = TestContext::new();
    write_basic_schema(&ctx);

    ctx.run_command("migration")
        .args(["create", "initial"])
        .assert()
        .success();

    ctx.run_command("db")
        .args(["init", ".yak/yak.db"])
        .assert()
        .success();

    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
@syncable(false)
record User {
    id Int @id
    @public
}
        "#,
    )
    .unwrap();

    ctx.run_command("migrate")
        .arg(".yak/yak.db")
        .args(["--push", "--force"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--push requires a disposable database",
        ));
}

#[test]
fn test_migrate_refuses_changed_applied_migration_sql() {
    let ctx = TestContext::new();
    write_basic_schema(&ctx);

    ctx.run_command("migration")
        .args(["create", "initial"])
        .assert()
        .success();

    ctx.run_command("db")
        .args(["init", ".yak/yak.db"])
        .assert()
        .success();

    let migration_sql = first_migration_sql_path(&ctx);
    let mut contents = std::fs::read_to_string(&migration_sql).unwrap();
    contents.push_str("\n-- edited after apply\n");
    std::fs::write(migration_sql, contents).unwrap();

    ctx.run_command("migrate")
        .arg(".yak/yak.db")
        .assert()
        .failure()
        .stderr(predicate::str::contains("hash"));
}

#[tokio::test]
async fn test_migrate_fails_on_non_pyre_database_with_guidance() {
    let ctx = TestContext::new();
    write_basic_schema(&ctx);

    let db_path = ctx.workspace_path.join(".yak/yak.db");
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    let db = libsql::Builder::new_local(db_path.to_str().unwrap())
        .build()
        .await
        .unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch("create table legacy_users (id integer primary key);")
        .await
        .unwrap();

    ctx.run_command("migrate")
        .arg(".yak/yak.db")
        .assert()
        .failure()
        .stderr(predicate::str::contains("no finalized history"))
        .stderr(predicate::str::contains("pyre db baseline"));
}

#[test]
fn test_migrate_fails_when_requested_namespace_is_missing_in_db_metadata() {
    let ctx = TestContext::new();
    write_multi_namespace_schemas(&ctx);

    ctx.run_command("migration")
        .args(["create", "initial", "--namespace", "App"])
        .assert()
        .success();

    ctx.run_command("db")
        .args(["init", ".yak/yak.db", "--namespace", "App"])
        .assert()
        .success();

    ctx.run_command("migrate")
        .arg(".yak/yak.db")
        .arg("--namespace")
        .arg("Auth")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "requested namespace does not match the installed database",
        ));
}

#[test]
fn test_generate_schema_with_relationships() {
    let ctx = TestContext::new();

    // Create a schema with relationships
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
@syncable(false)
record User {
    @public
    id   Int    @id
    name String
    
    posts @link(Post.authorUserId)
}

record Post {
    @public
    id           Int    @id
    authorUserId Int
    title        String
    
    users @link(authorUserId, User.id)
}
        "#,
    )
    .unwrap();

    ctx.run_command("generate").assert().success();

    // Verify schema.ts was generated
    let schema_path = ctx
        .workspace_path
        .join("pyre/generated/typescript/core/schema.ts");
    assert!(schema_path.exists(), "schema.ts should be generated");

    // Read and verify the generated schema
    let schema_content = std::fs::read_to_string(&schema_path).unwrap();

    // Verify that table names in 'to' field use actual table names (lowercase plural), not record names
    // User.posts link should point to "posts" table, not "Post"
    assert!(
        schema_content.contains(r#"table: "posts""#),
        "User.posts link should point to 'posts' table, not 'Post'. Schema content:\n{}",
        schema_content
    );

    // Post.users link should point to "users" table, not "User"
    assert!(
        schema_content.contains(r#"table: "users""#),
        "Post.users link should point to 'users' table, not 'User'. Schema content:\n{}",
        schema_content
    );

    // Verify the structure uses 'links' not 'relationships'
    assert!(
        schema_content.contains("links:"),
        "Schema should use 'links' property, not 'relationships'. Schema content:\n{}",
        schema_content
    );

    // Verify schema types come from @pyre/core
    assert!(
        schema_content.contains("import type { SchemaMetadata } from '@pyre/core';"),
        "Schema should import SchemaMetadata from @pyre/core. Schema content:\n{}",
        schema_content
    );
}

#[test]
fn test_generated_elm_client_compiles_with_elm_make() {
    if !elm_is_available() {
        eprintln!("Skipping elm make test: elm not available");
        return;
    }

    let ctx = TestContext::new();
    write_union_payload_schema_and_query(&ctx);

    ctx.run_command("generate").assert().success();

    write_elm_build_files(&ctx);
    run_elm_make_check(&ctx);
}

#[test]
fn test_generated_elm_client_compiles_nested_lenses() {
    if !elm_is_available() {
        eprintln!("Skipping elm make test: elm not available");
        return;
    }

    let ctx = TestContext::new();
    write_game_lens_schema_and_query(&ctx);

    ctx.run_command("generate").assert().success();

    write_elm_build_files(&ctx);
    run_elm_make_check(&ctx);
}

#[tokio::test]
async fn test_generated_typescript_runner_decodes_enum_unions_and_dates() {
    let ctx = TestContext::new();
    write_ai_session_schema_and_query(&ctx);

    generate_runtime(&ctx);

    let verify_script = r#"
import { createClient } from "@libsql/client";
import { SeedActiveSession, GetAiSessions } from "./pyre/generated/typescript/run.ts";

const db = createClient({ url: "file:.yak/yak.db" });
await SeedActiveSession(db, {});
const result = await GetAiSessions(db, {});

if (!result || !Array.isArray(result.aiSession) || result.aiSession.length === 0) {
  throw new Error(`Expected aiSession rows, got: ${JSON.stringify(result)}`);
}

const first = result.aiSession[0];
if (typeof first.status !== "string") {
  throw new Error(`Expected status to decode as string union, got: ${JSON.stringify(first.status)}`);
}

if (!(first.updatedAt instanceof Date) || Number.isNaN(first.updatedAt.getTime())) {
  throw new Error(`Expected updatedAt to decode to valid Date, got: ${JSON.stringify(first.updatedAt)}`);
}

if (first.status !== "Active") {
  throw new Error(`Expected status Active, got: ${String(first.status)}`);
}

console.log("decoder-check-passed");
"#;

    run_bun_verification_script(
        &ctx,
        "verify-generated-run.ts",
        verify_script,
        "decoder-check-passed",
        "bun runtime verification",
    );
}

#[tokio::test]
async fn test_generated_typescript_runner_decodes_payload_unions_and_datetime_strings() {
    let ctx = TestContext::new();
    write_union_payload_schema_and_query(&ctx);

    generate_runtime(&ctx);

    let seed_calls = [
        "SeedRunningNumber(db, {})",
        "SeedFinishedDone(db, { endedAt: \"2026-01-03T00:00:00.000Z\" })",
        "SeedFinishedTimeout(db, { endedAt: new Date(1735776000 * 1000) })",
        "SeedFinishedStringSeconds(db, { endedAt: \"1735948800\" })",
        "SeedRunningIdle(db, {})",
        "SeedLifecycle(db, { lifecycle: { _type: \"Finished\", reason: \"direct\" } })",
        "UpdateFinishedSession(db, { id: 2, updatedAt: \"2026-02-02T00:00:00.000Z\", endedAt: \"1736035200\" })",
        "UpdateFinishedSession(db, { id: 3, updatedAt: 1736121600, endedAt: 1736208000 })",
    ];
    let expected_rows = [
        "1: { status: \"Active\", lifecycleType: \"Running\" },",
        "2: { status: \"Completed\", lifecycleType: \"Finished\", reason: \"updated-done\", endedAt: \"optional-date\" },",
        "3: { status: \"Failed\", lifecycleType: \"Finished\", reason: \"updated-done\", endedAt: \"optional-date\" },",
        "4: { status: \"Completed\", lifecycleType: \"Finished\", reason: \"string-seconds\", endedAt: \"optional-date\" },",
        "5: { status: \"Idle\", lifecycleType: \"Running\" },",
        "6: { status: \"Completed\", lifecycleType: \"Finished\", reason: \"direct\", endedAt: \"nullish\" },",
    ];
    let verify_script = build_payload_union_verify_script(&seed_calls, &expected_rows);

    run_bun_verification_script(
        &ctx,
        "verify-generated-union-run.ts",
        &verify_script,
        "payload-union-and-date-check-passed",
        "bun payload union verification",
    );
}

#[tokio::test]
async fn test_generated_typescript_runner_roundtrips_json_values() {
    let ctx = TestContext::new();
    write_json_schema_and_query(&ctx);

    generate_runtime(&ctx);

    let verify_script = r#"
import { createClient } from "@libsql/client";
import { SeedEvent, GetEvents } from "./pyre/generated/typescript/run.ts";

const db = createClient({ url: "file:.yak/yak.db" });

const expected = [
  { nested: { count: 2, ok: true }, tags: ["alpha", "beta"] },
  [1, { deep: "value" }, false],
  "hello-json",
  42,
  null,
];

for (const payload of expected) {
  await SeedEvent(db, { payload });
}

const result = await GetEvents(db, {});
if (!result || !Array.isArray(result.event)) {
  throw new Error(`Expected event rows, got: ${JSON.stringify(result)}`);
}

if (result.event.length !== expected.length) {
  throw new Error(`Expected ${expected.length} rows, got: ${result.event.length}`);
}

const rows = [...result.event].sort((a, b) => a.id - b.id);
for (let i = 0; i < expected.length; i++) {
  const row = rows[i];
  const actualJson = JSON.stringify(row.payload);
  const expectedJson = JSON.stringify(expected[i]);
  if (actualJson !== expectedJson) {
    throw new Error(`Payload mismatch at index ${i}. Expected ${expectedJson}, got ${actualJson}`);
  }
}

const firstPayload = rows[0]?.payload;
const payloadAsUnknown = firstPayload as unknown;
if (payloadAsUnknown === undefined) {
  throw new Error("Expected first payload to be present");
}

console.log("json-roundtrip-check-passed");
"#;

    run_bun_verification_script(
        &ctx,
        "verify-generated-json-run.ts",
        verify_script,
        "json-roundtrip-check-passed",
        "bun json runtime verification",
    );
}

#[tokio::test]
async fn test_generated_typescript_rejects_retired_union_values_in_composed_writes() {
    let ctx = TestContext::new();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
@syncable(false)
type Status = Current | Legacy { detail String } @retired
record Note {
    @public
    id Id.Int @id
    title String
    status Status
    historical String @retired
}
"#,
    )
    .unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/queries.pyre"),
        r#"
update Rename($title: String) { note { title = $title } }
update SetStatus($status: Status) { note { status = $status } }
query Read { note { title status historical } }
"#,
    )
    .unwrap();
    generate_runtime(&ctx);
    run_bun_verification_script(
        &ctx,
        "verify-retirement.ts",
        r#"
import assert from "node:assert/strict";
import { createClient } from "@libsql/client";
import { run } from "@pyre/server/query";
import { queries } from "./pyre/generated/typescript/server";
import { meta as rename } from "./pyre/generated/typescript/core/queries/metadata/rename";
import { meta as status } from "./pyre/generated/typescript/core/queries/metadata/setStatus";
import { Read } from "./pyre/generated/typescript/run";

const db = createClient({ url: "file:.yak/yak.db" });
await db.execute("insert into notes (title,status,status__detail,historical) values ('before','Legacy','saved','old')");
const result = await run(db, queries, [
  { queryId: rename.id, input: { title: "rejected" } },
  { queryId: status.id, input: { status: { _type: "Legacy", detail: "new" } } },
], {}, {});
assert.equal(result.kind, "error");
assert.deepEqual((await Read(db, {})).note, [{title: "before", status: {_type: "Legacy", detail: "saved"}, historical: "old"}]);
assert.equal((await run(db, queries, status.id, { status: { _type: "Current" } }, {})).kind, "success");
db.close();
console.log("retirement-check-passed");
"#,
        "retirement-check-passed",
        "generated TypeScript retirement verification",
    );
}

#[tokio::test]
async fn test_generated_typescript_runner_roundtrips_typed_json_values() {
    let ctx = TestContext::new();
    write_typed_json_schema_and_query(&ctx);

    generate_runtime(&ctx);

    let verify_script = r#"
import { createClient } from "@libsql/client";
import { SeedEvent, SeedInlineEvent, GetEvents } from "./pyre/generated/typescript/run.ts";

const db = createClient({ url: "file:.yak/yak.db" });

await SeedEvent(db, { payload: { _type: "Running" } });
await SeedEvent(db, { payload: { _type: "Finished", reason: "done" } });
await SeedInlineEvent(db, {});

const result = await GetEvents(db, {});
if (!result || !Array.isArray(result.event)) {
  throw new Error(`Expected event rows, got: ${JSON.stringify(result)}`);
}

const rows = [...result.event].sort((a, b) => a.id - b.id);
const expected = [
  { _type: "Running" },
  { _type: "Finished", reason: "done" },
  { _type: "Finished", reason: "inline" },
];

if (rows.length !== expected.length) {
  throw new Error(`Expected ${expected.length} rows, got: ${rows.length}`);
}

for (let i = 0; i < expected.length; i++) {
  const actualJson = JSON.stringify(rows[i]?.payload);
  const expectedJson = JSON.stringify(expected[i]);
  if (actualJson !== expectedJson) {
    throw new Error(`Payload mismatch at index ${i}. Expected ${expectedJson}, got ${actualJson}`);
  }
}

console.log("typed-json-roundtrip-check-passed");
"#;

    run_bun_verification_script(
        &ctx,
        "verify-generated-typed-json-run.ts",
        verify_script,
        "typed-json-roundtrip-check-passed",
        "bun typed json runtime verification",
    );
}

#[tokio::test]
async fn test_generated_typescript_runner_matches_nullable_typed_json_null() {
    let ctx = TestContext::new();
    write_nullable_typed_json_schema_and_query(&ctx);

    generate_runtime(&ctx);

    let verify_script = r#"
import { createClient } from "@libsql/client";
import { seed } from "./pyre/generated/typescript/seed.ts";
import { EndLifecycle, GetLifecycles, GetNullLifecycles } from "./pyre/generated/typescript/run.ts";
import { init } from "@pyre/server/wasm";

await init();
const db = createClient({ url: "file:.yak/yak.db" });
const id = "7f4d3a18-8b6c-4e2f-a901-5c7d9e3b2f60";

const seeded = await seed(db, {
  clocktowerLifecycles: [{ id, end: null, status: "running" }],
});
if (seeded.kind !== "success") {
  throw new Error(`Seed failed: ${JSON.stringify(seeded)}`);
}

const all = await GetLifecycles(db, {});
if (all?.clocktowerLifecycle?.length !== 1 || all.clocktowerLifecycle[0]?.end !== null) {
  throw new Error(`Expected nullable JSON row, got: ${JSON.stringify(all)}`);
}

const filtered = await GetNullLifecycles(db, {});
if (filtered?.clocktowerLifecycle?.length !== 1) {
  throw new Error(`Expected null predicate to match one row, got: ${JSON.stringify(filtered)}`);
}

const updated = await EndLifecycle(db, { end: { _type: "Ended", reason: "complete" } });
if (updated?.clocktowerLifecycle?.length !== 1) {
  throw new Error(`Expected exactly one updated row, got: ${JSON.stringify(updated)}`);
}

const raw = await db.execute({
  sql: 'select typeof("end") as storage, status from clocktowerLifecycles where id = ?',
  args: [id],
});
if (raw.rows.length !== 1 || raw.rows[0]?.storage !== "blob" || raw.rows[0]?.status !== "running") {
  throw new Error(`Unexpected updated storage: ${JSON.stringify(raw.rows)}`);
}

console.log("nullable-typed-json-null-check-passed");
"#;

    run_bun_verification_script(
        &ctx,
        "verify-nullable-typed-json-null.ts",
        verify_script,
        "nullable-typed-json-null-check-passed",
        "bun nullable typed json null verification",
    );
}

#[tokio::test]
async fn test_generated_seed_data_decodes_through_generated_query() {
    let ctx = TestContext::new();
    std::fs::write(
        ctx.workspace_path.join("pyre/schema.pyre"),
        r#"
@syncable(false)
record Token {
    id Id.Int @id
    name String
    payload Json<TokenPayload>
    placement Placement
    createdAt DateTime @default(now)
    @public
}

record Game {
    id Id.Uuid @id
    kind GameKind
    @public
}

type GameKind
   = Campaign
   | Clocktower

type TokenPayload
   = TokenPayload {
        labels List<String>
        marker Marker
        kind GameKind
     }

type Marker
   = Start
   | End { reason String }

type Placement
   = Grid { x Int, y Int }
   | World { x Int, y Int, scale Int }
        "#,
    )
    .unwrap();
    std::fs::write(
        ctx.workspace_path.join("pyre/query.pyre"),
        r#"
query GetTokens {
    token {
        id
        name
        payload
        placement
    }
}

query GetGames {
    game {
        id
        kind
    }
}
        "#,
    )
    .unwrap();

    generate_runtime(&ctx);

    let verify_script = r#"
import { createClient } from "@libsql/client";
import { seed } from "./pyre/generated/typescript/server.ts";
import { GetGames, GetTokens } from "./pyre/generated/typescript/run.ts";
import { init } from "@pyre/server/wasm";

await init();
const db = createClient({ url: "file:.yak/yak.db" });

const seeded = await seed(db, {
  games: [
    {
      id: "00000000-0000-4000-8000-000000000001",
      kind: { _type: "Campaign" },
    },
    {
      id: "00000000-0000-4000-8000-000000000002",
      kind: "Clocktower",
    },
  ],
  tokens: [
    {
      id: 1,
      name: "seeded token",
      payload: {
        _type: "TokenPayload",
        labels: ["alpha", "beta"],
        marker: { _type: "End", reason: "finished" },
        kind: "Campaign",
      },
      placement: { _type: "World", x: 10, y: 20, scale: 100 },
    },
  ],
});

if (seeded.kind !== "success") {
  throw new Error(`Seed failed: ${JSON.stringify(seeded)}`);
}

const gamesResult = await GetGames(db, {});
const games = gamesResult?.game;
if (!Array.isArray(games) || games.length !== 2) {
  throw new Error(`Expected two game rows, got: ${JSON.stringify(gamesResult)}`);
}
const gameKinds = Object.fromEntries(games.map((game) => [game.id, game.kind]));
if (gameKinds["00000000-0000-4000-8000-000000000001"] !== "Campaign") {
  throw new Error(`Expected tagged Campaign seed input to normalize and decode, got: ${JSON.stringify(games)}`);
}
if (gameKinds["00000000-0000-4000-8000-000000000002"] !== "Clocktower") {
  throw new Error(`Expected scalar Clocktower seed input to decode, got: ${JSON.stringify(games)}`);
}

const result = await GetTokens(db, {});
if (!result || !Array.isArray(result.token) || result.token.length !== 1) {
  throw new Error(`Expected one token row, got: ${JSON.stringify(result)}`);
}

const token = result.token[0];
if (token.payload?.kind !== "Campaign") {
  throw new Error(`Expected decoded nested enum, got: ${JSON.stringify(token.payload)}`);
}
if (token.name !== "seeded token") {
  throw new Error(`Unexpected token name: ${JSON.stringify(token)}`);
}
if (token.payload?._type !== "TokenPayload") {
  throw new Error(`Expected decoded payload _type, got: ${JSON.stringify(token.payload)}`);
}
if (JSON.stringify(token.payload.labels) !== JSON.stringify(["alpha", "beta"])) {
  throw new Error(`Expected decoded labels, got: ${JSON.stringify(token.payload)}`);
}
if (token.payload.marker?._type !== "End" || token.payload.marker?.reason !== "finished") {
  throw new Error(`Expected decoded nested marker, got: ${JSON.stringify(token.payload)}`);
}
if (token.placement?._type !== "World" || token.placement?.x !== 10 || token.placement?.y !== 20 || token.placement?.scale !== 100) {
  throw new Error(`Expected decoded placement, got: ${JSON.stringify(token.placement)}`);
}

console.log("generated-seed-decode-check-passed");
"#;

    run_bun_verification_script(
        &ctx,
        "verify-generated-seed-decode.ts",
        verify_script,
        "generated-seed-decode-check-passed",
        "bun generated seed decode verification",
    );
}
