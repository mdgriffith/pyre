#![allow(dead_code)]

mod baseline {
    include!("baseline/databases.rs");
}
mod unused_added {
    include!("unused_added/databases.rs");
}
mod unused_changed {
    include!("unused_changed/databases.rs");
}
mod referenced_changed {
    include!("referenced_changed/databases.rs");
}
mod permission_changed {
    include!("permission_changed/databases.rs");
}
mod retirement_changed {
    include!("retirement_changed/databases.rs");
}

use pyre::db::bundle::{self, Bundle, History};
use pyre::server::schema::{EnsureDatabaseError, EnsureDatabaseOutcome};

fn read_bundle(input: &serde_json::Value) -> Bundle {
    Bundle::verify(
        "App",
        input["manifest"].as_str().unwrap().as_bytes(),
        input["files"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(path, contents)| (path.clone(), contents.as_str().unwrap().as_bytes().to_vec())),
    )
    .unwrap()
}

async fn initialize(case: &str, name: &str) -> (libsql::Database, libsql::Connection, String) {
    let input: serde_json::Value =
        serde_json::from_slice(&std::fs::read(format!("{case}/bundle.json")).unwrap()).unwrap();
    let bundle = read_bundle(&input);
    let history = History::new("App", [bundle]).unwrap();
    let path = format!("{case}/{name}.db");
    let db = libsql::Builder::new_local(&path).build().await.unwrap();
    let conn = db.connect().unwrap();
    bundle::execute::initialize(&conn, &history, bundle::execute::Binding::Filesystem)
        .await
        .unwrap();
    assert_eq!(
        pyre::db::policy::inspect(&conn, Some("App")).await.unwrap(),
        pyre::db::policy::Policy::Preserved,
    );
    let owner = if case == "referenced_changed" {
        "42"
    } else {
        "'01900000-0000-7000-8000-000000000001'"
    };
    conn.execute(
        &format!(
            "insert into notes (id, owner, title, state) values (1, {owner}, 'keep me', 'Current')"
        ),
        (),
    )
    .await
    .unwrap();
    (db, conn, path)
}

async fn scalar(conn: &libsql::Connection, sql: &str) -> String {
    conn.query(sql, ())
        .await
        .unwrap()
        .next()
        .await
        .unwrap()
        .unwrap()
        .get(0)
        .unwrap()
}

async fn physical_schema(conn: &libsql::Connection) -> String {
    scalar(conn, "select sql from sqlite_master where name = 'notes'").await
}

const ROWS: &str = "select json_group_array(json_array(row_id, id, owner, title, state)) from \
    (select rowid as row_id, * from notes order by id)";

#[tokio::main]
async fn main() {
    let (_db, conn, path) = initialize("baseline", "rust").await;
    let baseline_physical_schema = physical_schema(&conn).await;
    let before = std::fs::read(&path).unwrap();
    // Repeat startup, then restart with code regenerated after unrelated project
    // changes. No migration, opt-in to disposable policy, or metadata rewrite.
    for _ in 0..2 {
        assert_eq!(
            baseline::app::ensure_database(&conn).await.unwrap(),
            EnsureDatabaseOutcome::UpToDate
        );
        assert_eq!(
            unused_added::app::ensure_database(&conn).await.unwrap(),
            EnsureDatabaseOutcome::UpToDate
        );
        assert_eq!(
            unused_changed::app::ensure_database(&conn).await.unwrap(),
            EnsureDatabaseOutcome::UpToDate
        );
    }
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "startup must be read-only"
    );

    macro_rules! incompatible {
        ($module:ident) => {{
            let error = $module::app::ensure_database(&conn).await.unwrap_err();
            assert!(
                matches!(error, EnsureDatabaseError::FinalizedRequired(_)),
                "{error:?}"
            );
            assert_eq!(
                std::fs::read(&path).unwrap(),
                before,
                "rejection must be read-only"
            );
            let (_db, matching, matching_path) = initialize(stringify!($module), "rust").await;
            if stringify!($module) != "referenced_changed" {
                assert_eq!(
                    physical_schema(&matching).await,
                    baseline_physical_schema,
                    "permission/retirement changes must exercise metadata-only incompatibility"
                );
            }
            let matching_before = std::fs::read(&matching_path).unwrap();
            assert_eq!(
                $module::app::ensure_database(&matching).await.unwrap(),
                EnsureDatabaseOutcome::UpToDate,
                "changed contract is valid once matching finalized provenance is installed"
            );
            assert!(
                matches!(
                    baseline::app::ensure_database(&matching).await,
                    Err(EnsureDatabaseError::FinalizedRequired(_))
                ),
                "old code must not accept a changed contract"
            );
            assert_eq!(std::fs::read(&matching_path).unwrap(), matching_before);
        }};
    }
    incompatible!(referenced_changed);
    incompatible!(permission_changed);
    incompatible!(retirement_changed);

    macro_rules! upgrade {
        ($module:ident) => {{
            let (_db, upgrading, upgrade_path) =
                initialize("baseline", concat!("rust-upgrade-", stringify!($module))).await;
            upgrading
                .execute(
                    "insert into notes (id, owner, title, state) values \
                 (2, '01900000-0000-7000-8000-000000000001', 'historical', 'Legacy')",
                    (),
                )
                .await
                .unwrap();
            let rows = scalar(&upgrading, ROWS).await;
            let owner = "01900000-0000-7000-8000-000000000001";
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&rows).unwrap(),
                serde_json::json!([
                    [1, 1, owner, "keep me", "Current"],
                    [2, 2, owner, "historical", "Legacy"]
                ]),
                "the populated upgrade fixture must actually contain active and historical rows"
            );
            let bytes = std::fs::read(&upgrade_path).unwrap();
            assert_eq!(
                baseline::app::ensure_database(&upgrading).await.unwrap(),
                EnsureDatabaseOutcome::UpToDate
            );
            assert!(matches!(
                $module::app::ensure_database(&upgrading).await,
                Err(EnsureDatabaseError::FinalizedRequired(_))
            ));
            assert_eq!(std::fs::read(&upgrade_path).unwrap(), bytes);
            let input: Vec<serde_json::Value> = serde_json::from_slice(
                &std::fs::read(concat!(stringify!($module), "/history.json")).unwrap(),
            )
            .unwrap();
            let history = History::new("App", input.iter().map(read_bundle)).unwrap();
            let outcomes = bundle::execute::apply_history(
                &upgrading,
                &history,
                bundle::execute::Binding::Filesystem,
            )
            .await
            .unwrap();
            assert!(matches!(
                outcomes.as_slice(),
                [
                    bundle::execute::Application::AlreadyApplied(_),
                    bundle::execute::Application::Applied(_)
                ]
            ));
            assert_eq!(
                scalar(&upgrading, ROWS).await,
                rows,
                "upgrade must preserve values and rowids"
            );
            assert_eq!(physical_schema(&upgrading).await, baseline_physical_schema);
            let installed = bundle::execute::installed(&upgrading)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&installed.head, history.head().unwrap().hash());
            assert_eq!(
                installed.fingerprint,
                history.head().unwrap().runtime_fingerprint().unwrap()
            );
            let after = std::fs::read(&upgrade_path).unwrap();
            for _ in 0..2 {
                assert_eq!(
                    $module::app::ensure_database(&upgrading).await.unwrap(),
                    EnsureDatabaseOutcome::UpToDate
                );
                assert!(matches!(
                    baseline::app::ensure_database(&upgrading).await,
                    Err(EnsureDatabaseError::FinalizedRequired(_))
                ));
            }
            // Reapplying finalized history must not rewrite rows or receipts.
            assert!(bundle::execute::apply_history(
                &upgrading,
                &history,
                bundle::execute::Binding::Filesystem
            )
            .await
            .unwrap()
            .iter()
            .all(|outcome| matches!(outcome, bundle::execute::Application::AlreadyApplied(_))));
            assert_eq!(std::fs::read(&upgrade_path).unwrap(), after);
            drop(upgrading);
            let reopened = libsql::Builder::new_local(&upgrade_path)
                .build()
                .await
                .unwrap();
            let restarted = reopened.connect().unwrap();
            assert_eq!(
                $module::app::ensure_database(&restarted).await.unwrap(),
                EnsureDatabaseOutcome::UpToDate
            );
            assert_eq!(scalar(&restarted, ROWS).await, rows);
            assert_eq!(std::fs::read(&upgrade_path).unwrap(), after);
        }};
    }
    upgrade!(permission_changed);
    upgrade!(retirement_changed);

    drop(conn);
    let reopened = libsql::Builder::new_local(&path).build().await.unwrap();
    assert_eq!(
        baseline::app::ensure_database(&reopened.connect().unwrap())
            .await
            .unwrap(),
        EnsureDatabaseOutcome::UpToDate
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}
