use pyre::{
    db::lifecycle::init_disposable,
    server::schema::{ensure_database, EnsureDatabaseError, EnsureDatabaseOutcome},
};

const SCHEMA: &str = r#"record World {
    id          Id.Uuid @id
    assetLayers @link(Campaign.AssetLayer.worldId)
    @public
}

record AssetLayer {
    id      Id.Uuid @id
    worldId World.id
    @public
}
"#;

mod pyre_generated {
    pub mod campaign {
        pub const NAME: &str = "Campaign";
        pub const SCHEMA_SOURCE: &str = super::super::SCHEMA;

        pub async fn ensure_database(
            conn: &libsql::Connection,
        ) -> Result<
            pyre::server::schema::EnsureDatabaseOutcome,
            pyre::server::schema::EnsureDatabaseError,
        > {
            pyre::server::schema::ensure_database(conn, NAME, SCHEMA_SOURCE).await
        }
    }
}

async fn connection() -> Result<(tempfile::TempDir, libsql::Connection), Box<dyn std::error::Error>>
{
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("database.db");
    let db = libsql::Builder::new_local(path.to_string_lossy().as_ref())
        .build()
        .await?;
    let conn = db.connect()?;
    Ok((temp, conn))
}

#[tokio::test]
async fn generated_ensure_requires_explicit_creation_and_reuses_the_database(
) -> Result<(), Box<dyn std::error::Error>> {
    let (_temp, conn) = connection().await?;

    assert!(matches!(
        pyre_generated::campaign::ensure_database(&conn).await,
        Err(EnsureDatabaseError::FinalizedRequired(_))
    ));
    init_disposable(&conn, "Campaign", SCHEMA, &[]).await?;
    assert_eq!(
        pyre_generated::campaign::ensure_database(&conn).await?,
        EnsureDatabaseOutcome::UpToDate
    );

    let table_count: i64 = conn
        .query(
            "select count(*) from sqlite_master where name in ('worlds', 'assetLayers')",
            (),
        )
        .await?
        .next()
        .await?
        .expect("table count row")
        .get(0)?;
    let migration_count: i64 = conn
        .query("select count(*) from _pyre_migrations", ())
        .await?
        .next()
        .await?
        .expect("migration count row")
        .get(0)?;

    assert_eq!(table_count, 2);
    assert_eq!(migration_count, 1);
    Ok(())
}

#[tokio::test]
async fn ensure_database_records_schema_only_changes() -> Result<(), Box<dyn std::error::Error>> {
    let (_temp, conn) = connection().await?;
    init_disposable(&conn, "Campaign", SCHEMA, &[]).await?;
    let changed = format!("// generated schema revision\n{SCHEMA}");

    assert_eq!(
        ensure_database(&conn, "Campaign", &changed).await?,
        EnsureDatabaseOutcome::Migrated
    );

    let schema: String = conn
        .query(
            "select schema from _pyre_migrations order by id desc limit 1",
            (),
        )
        .await?
        .next()
        .await?
        .expect("schema row")
        .get(0)?;
    assert_eq!(schema, changed);
    Ok(())
}

const RELATIONSHIP_SCHEMA: &str = r#"@syncable(false)
record Document {
    @public
    id Id.Int @id
    title String
    // reverse relationship
}
record DocumentAuthoringNoteAttachment {
    @public
    id Id.Int @id
    documentId Document.id
    alternateDocumentId Document.id?
}
"#;

fn relationship_schema(link: &str, extra_field: &str) -> String {
    RELATIONSHIP_SCHEMA
        .replace("// reverse relationship", link)
        .replace(
            "    title String",
            &format!("    title String\n{extra_field}"),
        )
}

fn relationship_context(source: &str) -> pyre::typecheck::Context {
    let mut schema = pyre::ast::Schema {
        namespace: "Campaign".into(),
        ..Default::default()
    };
    pyre::parser::run("schema.pyre", source, &mut schema).unwrap();
    pyre::typecheck::check_schema(&pyre::ast::Database {
        schemas: vec![schema],
    })
    .unwrap()
}

#[tokio::test]
async fn relationship_diffs_never_generate_columns() -> Result<(), Box<dyn std::error::Error>> {
    for synced in [false, true] {
        let (_temp, conn) = connection().await?;
        let initial = relationship_schema("", "")
            .replace("@syncable(false)", &format!("@syncable({synced})"))
            .replace("Id.Int", "Id.Uuid");
        init_disposable(&conn, "Campaign", &initial, &[]).await?;
        let loaded = pyre::server::schema::load_schema_from_database(&conn).await?;
        let current = relationship_schema(
            "documentAuthoringNoteAttachments @link(DocumentAuthoringNoteAttachment.documentId)",
            "",
        )
        .replace("@syncable(false)", &format!("@syncable({synced})"))
        .replace("Id.Int", "Id.Uuid");
        let context = relationship_context(&current);
        let diff = pyre::db::diff::diff(
            &context,
            &context.database.schemas[0],
            loaded.introspection(),
        );
        assert!(
            !pyre::db::diff::is_empty(&diff),
            "metadata change must be detected"
        );
        assert!(
            pyre::db::diff::to_sql::to_sql(&diff).is_empty(),
            "relationship metadata must never generate physical SQL: {diff:?}"
        );
        let plan = pyre::db::migrate::migrate_dynamic_with_external_identities(
            "relationship-only".into(),
            loaded.introspection(),
            &current,
            "schema.pyre",
            "Campaign",
            &[],
        )
        .unwrap();
        assert!(
            plan.sql.is_empty(),
            "relationship-only plan must contain no DDL"
        );
        assert_eq!(diff.modified_records.len(), 1);
        assert!(diff.modified_records[0].changes.is_empty());
        // A combined change must generate SQL for only the real column.
        let mixed = current.replace("    title String", "    title String\n    summary String?");
        let context = relationship_context(&mixed);
        let diff = pyre::db::diff::diff(
            &context,
            &context.database.schemas[0],
            loaded.introspection(),
        );
        assert!(!pyre::db::diff::is_empty(&diff));
        let statements = pyre::db::diff::to_sql::to_sql(&diff);
        assert_eq!(
            statements.len(),
            1,
            "only the real column gets SQL: {diff:?}"
        );
        assert!(matches!(
            &statements[0],
            pyre::generate::sql::to_sql::SqlAndParams::Sql(sql)
                if sql == "alter table \"documents\" add column `summary` TEXT"
        ));
    }
    Ok(())
}

#[tokio::test]
async fn relationship_updates_preserve_records_and_remain_compatible(
) -> Result<(), Box<dyn std::error::Error>> {
    let original =
        "documentAuthoringNoteAttachments @link(DocumentAuthoringNoteAttachment.documentId)";
    let renamed = "attachments @link(DocumentAuthoringNoteAttachment.documentId)";
    let retargeted =
        "documentAuthoringNoteAttachments @link(DocumentAuthoringNoteAttachment.alternateDocumentId)";
    for (case, old_link, new_link, extra_field) in [
        ("add", "", original, ""),
        ("remove", original, "", ""),
        ("rename", original, renamed, ""),
        ("retarget", original, retargeted, ""),
        ("mixed", "", original, "    summary String?"),
    ] {
        let (_temp, conn) = connection().await?;
        let initial = relationship_schema(old_link, "");
        let current = relationship_schema(new_link, extra_field);
        init_disposable(&conn, "Campaign", &initial, &[]).await?;
        conn.execute(
            "insert into documents (id, title) values (1, 'authored document')",
            (),
        )
        .await?;
        conn.execute(
            "insert into documentAuthoringNoteAttachments (id, documentId, alternateDocumentId) values (7, 1, 1)",
            (),
        )
        .await?;
        let physical_before: String = conn
            .query("select sql from sqlite_schema where name = 'documents'", ())
            .await?
            .next()
            .await?
            .unwrap()
            .get(0)?;

        assert_eq!(
            ensure_database(&conn, "Campaign", &current).await?,
            EnsureDatabaseOutcome::Migrated,
            "{case}"
        );
        let recorded: String = conn
            .query(
                "select schema from _pyre_migrations order by id desc limit 1",
                (),
            )
            .await?
            .next()
            .await?
            .unwrap()
            .get(0)?;
        assert_eq!(recorded, current, "{case}: persist exact schema metadata");
        let physical_after: String = conn
            .query("select sql from sqlite_schema where name = 'documents'", ())
            .await?
            .next()
            .await?
            .unwrap()
            .get(0)?;
        assert!(
            !physical_after.contains("__relationship_change__"),
            "{case}"
        );
        if extra_field.is_empty() {
            assert_eq!(
                physical_before, physical_after,
                "{case}: no physical change"
            );
        } else {
            let row = conn
                .query("select summary from documents", ())
                .await?
                .next()
                .await?
                .unwrap();
            assert_eq!(row.get_value(0)?, libsql::Value::Null);
        }
        let row = conn.query(
            "select d.title, a.id, a.documentId, a.alternateDocumentId from documents d join documentAuthoringNoteAttachments a on a.documentId = d.id",
            (),
        ).await?.next().await?.unwrap();
        assert_eq!(row.get::<String>(0)?, "authored document", "{case}");
        assert_eq!(row.get::<i64>(1)?, 7, "{case}");
        assert_eq!(row.get::<i64>(2)?, 1, "{case}");
        assert_eq!(row.get::<i64>(3)?, 1, "{case}");
        let loaded = pyre::server::schema::load_schema_from_database(&conn).await?;
        let context = relationship_context(&current);
        let diff = pyre::db::diff::diff(
            &context,
            &context.database.schemas[0],
            loaded.introspection(),
        );
        assert!(
            pyre::db::diff::is_empty(&diff),
            "{case}: incompatible schema: {diff:?}"
        );
        assert_eq!(
            ensure_database(&conn, "Campaign", &current).await?,
            EnsureDatabaseOutcome::UpToDate,
            "{case}"
        );
        let count: i64 = conn
            .query("select count(*) from _pyre_migrations", ())
            .await?
            .next()
            .await?
            .unwrap()
            .get(0)?;
        assert_eq!(
            count, 2,
            "{case}: repeat ensure must not record another migration"
        );
    }
    Ok(())
}

#[tokio::test]
async fn ensure_database_repairs_an_existing_synthetic_column_without_losing_records(
) -> Result<(), Box<dyn std::error::Error>> {
    let (_temp, conn) = connection().await?;
    let current = relationship_schema(
        "documentAuthoringNoteAttachments @link(DocumentAuthoringNoteAttachment.documentId)",
        "",
    );
    init_disposable(&conn, "Campaign", &current, &[]).await?;
    // Reproduce the state left by the old relationship-only migration: current
    // recorded metadata, plus an unexpected physical column.
    conn.execute(
        "alter table documents add column __relationship_change__ TEXT",
        (),
    )
    .await?;
    conn.execute(
        "insert into documents (id, title) values (1, 'keep me')",
        (),
    )
    .await?;
    assert_eq!(
        ensure_database(&conn, "Campaign", &current).await?,
        EnsureDatabaseOutcome::Migrated
    );
    let row = conn
        .query("select title from documents where id = 1", ())
        .await?
        .next()
        .await?
        .unwrap();
    assert_eq!(row.get::<String>(0)?, "keep me");
    let loaded = pyre::server::schema::load_schema_from_database(&conn).await?;
    let context = relationship_context(&current);
    let diff = pyre::db::diff::diff(
        &context,
        &context.database.schemas[0],
        loaded.introspection(),
    );
    assert!(pyre::db::diff::is_empty(&diff), "{diff:?}");
    assert_eq!(
        ensure_database(&conn, "Campaign", &current).await?,
        EnsureDatabaseOutcome::UpToDate
    );
    Ok(())
}

#[test]
fn relationship_diff_detects_a_changed_target_namespace() {
    let project = |namespace: &str| {
        let parse = |namespace: &str, source: &str| {
            let mut schema = pyre::ast::Schema {
                namespace: namespace.into(),
                ..Default::default()
            };
            pyre::parser::run("schema.pyre", source, &mut schema).unwrap();
            schema
        };
        let app = parse("Campaign", &format!(
            "@syncable(false)\nrecord Document {{\n @public\n id Id.Int @id\n authorId {namespace}.Author.id\n author @link(authorId, {namespace}.Author.id)\n}}\n"
        ));
        let auth = parse(
            namespace,
            "@syncable(false)\nrecord Author {\n @public\n id Id.Int @id\n}\n",
        );
        pyre::typecheck::check_schema(&pyre::ast::Database {
            schemas: vec![app, auth],
        })
        .unwrap()
    };
    let old = project("OldAuth");
    let mut introspection = pyre::db::introspect::Introspection {
        tables: vec![],
        migration_state: pyre::db::introspect::MigrationState::NoMigrationTable,
        schema: pyre::db::introspect::SchemaResult::Success {
            schema: old.database.schemas[0].clone(),
            context: project("OldAuth"),
        },
    };
    introspection.tables =
        pyre::db::diff::diff(&old, &old.database.schemas[0], &introspection).added;
    let context = project("NewAuth");
    let diff = pyre::db::diff::diff(&context, &context.database.schemas[0], &introspection);
    assert!(
        !pyre::db::diff::is_empty(&diff),
        "changed relationship namespace was missed"
    );
    assert!(pyre::db::diff::to_sql::to_sql(&diff).is_empty());
}

#[tokio::test]
async fn relationship_update_metadata_failure_rolls_back_and_can_be_retried(
) -> Result<(), Box<dyn std::error::Error>> {
    for extra in ["", "    summary String?"] {
        let (_temp, conn) = connection().await?;
        let initial = relationship_schema("", "");
        let current = relationship_schema(
            "documentAuthoringNoteAttachments @link(DocumentAuthoringNoteAttachment.documentId)",
            extra,
        );
        init_disposable(&conn, "Campaign", &initial, &[]).await?;
        conn.execute(
            "insert into documents (id, title) values (1, 'keep me')",
            (),
        )
        .await?;
        conn.execute(
            "create trigger fail_schema_update before insert on _pyre_migrations begin select raise(abort, 'injected metadata failure'); end",
            (),
        ).await?;
        let error = ensure_database(&conn, "Campaign", &current)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("injected metadata failure"),
            "{error}"
        );
        let loaded = pyre::server::schema::load_schema_from_database(&conn).await?;
        let context = relationship_context(&initial);
        let diff = pyre::db::diff::diff(
            &context,
            &context.database.schemas[0],
            loaded.introspection(),
        );
        assert!(pyre::db::diff::is_empty(&diff), "partial update: {diff:?}");
        let count: i64 = conn
            .query("select count(*) from _pyre_migrations", ())
            .await?
            .next()
            .await?
            .unwrap()
            .get(0)?;
        assert_eq!(count, 1);
        conn.execute("drop trigger fail_schema_update", ()).await?;
        assert_eq!(
            ensure_database(&conn, "Campaign", &current).await?,
            EnsureDatabaseOutcome::Migrated
        );
        let row = conn
            .query("select title from documents where id = 1", ())
            .await?
            .next()
            .await?
            .unwrap();
        assert_eq!(row.get::<String>(0)?, "keep me");
        assert_eq!(
            ensure_database(&conn, "Campaign", &current).await?,
            EnsureDatabaseOutcome::UpToDate
        );
    }
    Ok(())
}

#[tokio::test]
async fn ensure_database_rejects_an_unmanaged_database() -> Result<(), Box<dyn std::error::Error>> {
    let (_temp, conn) = connection().await?;
    conn.execute("create table legacy (id integer primary key)", ())
        .await?;

    let error = ensure_database(&conn, "Campaign", SCHEMA)
        .await
        .expect_err("unmanaged database should be rejected");
    assert!(matches!(error, EnsureDatabaseError::FinalizedRequired(_)));
    assert!(conn
        .query(
            "select name from sqlite_schema where name like '_pyre_%'",
            ()
        )
        .await?
        .next()
        .await?
        .is_none());
    Ok(())
}

#[tokio::test]
async fn ensure_database_rejects_the_wrong_schema_family() -> Result<(), Box<dyn std::error::Error>>
{
    let (_temp, conn) = connection().await?;
    init_disposable(&conn, "Campaign", SCHEMA, &[]).await?;
    let clocktower_schema = r#"record Player {
    id Id.Uuid @id
    name String
    @public
}
"#;

    let error = ensure_database(&conn, "Clocktower", clocktower_schema)
        .await
        .expect_err("a different schema family should be rejected");
    assert!(matches!(error, EnsureDatabaseError::FinalizedRequired(_)));
    Ok(())
}
