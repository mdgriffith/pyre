#![cfg(feature = "json")]

use pyre::ast::{ExternalIdentity, IdentityKind};
use pyre::db::bundle::{
    Bundle, BundleError, BundleHash, BundleMetadata, DraftMetadata, History, HistoryError,
    DEFAULT_GRACE_SECONDS, MIGRATION_PATH, SCHEMA_PATH,
};
use pyre::schema_contract::ApiChange;
use serde_json::{json, Value};

const SCHEMA: &str = "@syncable(false)\nrecord Note {\n    @public\n    id Id.Int @id\n}\n";

fn metadata(predecessor: Option<&BundleHash>) -> BundleMetadata {
    BundleMetadata {
        namespace: "App".into(),
        predecessor: predecessor.cloned(),
        target_api_version: "0.0.0".into(),
        grace_seconds: None,
        external_identities: vec![],
    }
}

fn file(path: &str, text: &str) -> (String, Vec<u8>) {
    (path.into(), text.as_bytes().to_vec())
}

fn files(sql: &str) -> Vec<(String, Vec<u8>)> {
    vec![file(MIGRATION_PATH, sql), file(SCHEMA_PATH, SCHEMA)]
}

fn seal(predecessor: Option<&BundleHash>, sql: &str) -> Bundle {
    Bundle::seal(metadata(predecessor), files(sql)).unwrap()
}

fn manifest(bundle: &Bundle) -> Value {
    serde_json::from_slice(&bundle.manifest_json()).unwrap()
}

fn lifecycle_bundle(
    previous: Option<&Bundle>,
    schema: &str,
) -> Result<(Bundle, pyre::schema_contract::ApiTransition), BundleError> {
    Bundle::finalize(
        DraftMetadata {
            namespace: "App".into(),
            grace_seconds: None,
            external_identities: vec![],
        },
        previous,
        [file(SCHEMA_PATH, schema), file(MIGRATION_PATH, "")],
    )
}

#[test]
fn lifecycle_versions_and_tombstones_survive_a_finalized_chain() {
    let active = format!("{SCHEMA}\ntype Status = Current | Legacy {{ detail String }}\n")
        .replace("    id", "    label String\n    id");
    let deprecated = active
        .replace("record Note", "@deprecated\nrecord Note")
        .replace("label String", "label String @deprecated")
        .replace("detail String }", "detail String } @deprecated");
    let retired = deprecated.replace("@deprecated", "@retired");
    let (root, _) = lifecycle_bundle(None, &active).unwrap();
    let (deprecation, minor) = lifecycle_bundle(Some(&root), &deprecated).unwrap();
    assert_eq!(minor.to.to_string(), "0.1.0");
    assert_ne!(
        root.runtime_fingerprint().unwrap(),
        deprecation.runtime_fingerprint().unwrap()
    );
    let (reactivated, minor) = lifecycle_bundle(Some(&deprecation), &active).unwrap();
    assert_eq!(minor.to.to_string(), "0.2.0");
    let (retirement, major) = lifecycle_bundle(Some(&reactivated), &retired).unwrap();
    assert_eq!(major.to.to_string(), "1.0.0");
    for invalid in [
        active.clone(),
        retired.replace("    label String @retired\n", ""),
        retired.replace("detail String", "detail Int"),
        retired.replace("label String", "label Int"),
        retired.replace(" | Legacy { detail String } @retired", ""),
    ] {
        assert!(
            matches!(
                lifecycle_bundle(Some(&retirement), &invalid),
                Err(BundleError::Transition(_))
            ),
            "{invalid}"
        );
    }
    let (_, unchanged) = lifecycle_bundle(
        Some(&retirement),
        &retired.replace("label String", "label String?"),
    )
    .unwrap();
    assert_eq!(unchanged.change, ApiChange::Unchanged);
    assert!(History::new("App", [retirement, deprecation, root, reactivated]).is_ok());
}

#[test]
fn removed_published_names_cannot_be_reused_after_an_intervening_bundle() {
    let (root, _) = lifecycle_bundle(None, SCHEMA).unwrap();
    let (removed, _) = lifecycle_bundle(Some(&root), "@syncable(false)\n").unwrap();
    let (reused, _) = lifecycle_bundle(Some(&removed), SCHEMA).unwrap();
    assert!(
        matches!(History::new("App", [root, removed, reused]), Err(HistoryError::ReservedName { name, .. }) if name == "Note")
    );
}

#[test]
fn published_names_cannot_switch_between_record_and_union() {
    let union = "@syncable(false)\ntype Note = Draft\n";
    for (before, after) in [(SCHEMA, union), (union, SCHEMA)] {
        let (root, _) = lifecycle_bundle(None, before).unwrap();
        let error = lifecycle_bundle(Some(&root), after).unwrap_err();
        assert!(matches!(
            error,
            BundleError::Transition(pyre::schema_contract::TransitionError::RepurposedName(name))
                if name == "Note"
        ));
    }
}

#[test]
fn empty_variant_payloads_keep_the_same_generated_contract() {
    let source = "@syncable(false)\ntype Status = Open | Closed\nrecord Note {\n @public\n id Id.Int @id\n status Status\n}\n";
    let (root, _) = lifecycle_bundle(None, source).unwrap();
    let generate_manifest = |bundle: &Bundle| {
        let context = bundle.load_target_schema().unwrap();
        let mut queries =
            pyre::parser::parse_query("queries.pyre", "query ReadNotes { note { status } }")
                .unwrap();
        pyre::generated_queries::append_generated_crud_queries(&mut queries, &context);
        let info = pyre::typecheck::check_queries(&queries, &context).unwrap();
        let mut files = Vec::new();
        pyre::generate::manifest::generate_queries(&context, &queries, &info, &mut files);
        serde_json::from_str::<Value>(&files[0].contents).unwrap()
    };
    let expected = generate_manifest(&root);
    for payload in ["{}", "{\n // comment\n }"] {
        let revised = source.replace("Closed", &format!("Closed {payload}"));
        let (next, transition) = lifecycle_bundle(Some(&root), &revised).unwrap();
        assert_eq!(transition.change, ApiChange::Unchanged);
        assert_eq!(
            root.runtime_fingerprint().unwrap(),
            next.runtime_fingerprint().unwrap()
        );
        assert_eq!(generate_manifest(&next), expected);
    }
}

#[test]
fn lifecycle_annotations_round_trip_and_invalid_annotations_are_rejected() {
    let source = "@syncable(false)\ntype Status = Open | Closed { label String } @retired\n\n@deprecated\nrecord Note {\n @public\n id Id.Int @id\n label String @retired\n status Status\n}\n";
    let compile = |s: &str| pyre::db::bundle::load_standalone_schema("App", s, &[]);
    let context = compile(source).unwrap();
    let formatted =
        pyre::generate::to_string::schema_to_string("App", &context.database.schemas[0]);
    assert_eq!(
        pyre::schema_contract::runtime_fingerprint(&context),
        pyre::schema_contract::runtime_fingerprint(&compile(&formatted).unwrap())
    );
    for invalid in [
        source.replace("label String @retired", "label String @retired @deprecated"),
        source.replace("@id", "@id @retired"),
        source.replace("@deprecated\nrecord", "@deprecated(1)\nrecord"),
        source.replace("= Open", "= Open @retired"),
        source.replace("= Open", "= Open { label Int }"),
    ] {
        assert!(compile(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn retirement_cannot_remove_required_nested_construction() {
    let source = r#"
@syncable(false)
type Tree = Tip | Node { next Json<Branch> }
type Branch = Fork { tree Json<Tree> }
record Note {
    @public
    id Id.Int @id
    tree Json<Tree>
}
"#;
    let (root, _) = lifecycle_bundle(None, source).unwrap();
    let retired = source.replace("= Tip", "= Tip @retired");
    let error = lifecycle_bundle(Some(&root), &retired).unwrap_err();
    let reason = format!("{error:?}");
    assert!(
        reason.contains("Required payload Tree.Node.next has no writable variant"),
        "{reason}"
    );
    assert!(
        reason.contains("Required column Note.tree has no writable variant"),
        "{reason}"
    );

    for optional in [
        retired.replace("next Json<Branch>", "next Json<Branch>?"),
        retired.replace("next Json<Branch>", "next Json<List<Branch>>"),
        retired.replace("next Json<Branch>", "next Json<Dict<Branch>>"),
        retired.replace("next Json<Branch>", "next Json<Branch?>"),
    ] {
        assert!(
            pyre::db::bundle::load_standalone_schema("App", &optional, &[]).is_ok(),
            "{optional}"
        );
    }
}

#[test]
fn finalized_versions_distinguish_storage_additions_and_breaking_changes() {
    let compile = |previous, schema: &str, sql: &str| {
        Bundle::finalize(
            DraftMetadata {
                namespace: "App".into(),
                grace_seconds: Some(60),
                external_identities: vec![],
            },
            previous,
            [file(SCHEMA_PATH, schema), file(MIGRATION_PATH, sql)],
        )
        .unwrap()
    };
    let (root, initial) = compile(None, SCHEMA, "");
    assert_eq!(initial.from, None);
    assert_eq!(initial.to.to_string(), "0.0.0");

    let (data_only, data) = compile(Some(&root), SCHEMA, "delete from notes;");
    assert_eq!(data.change, ApiChange::Unchanged);
    assert_eq!(data.to.to_string(), "0.0.0");
    assert_eq!(
        data_only.runtime_fingerprint().unwrap(),
        root.runtime_fingerprint().unwrap()
    );

    let indexed = SCHEMA.replace("@id", "@id @index");
    let (storage_only, storage) = compile(Some(&data_only), &indexed, "");
    assert_eq!(storage.change, ApiChange::Unchanged);
    assert_ne!(
        storage_only.runtime_fingerprint().unwrap(),
        root.runtime_fingerprint().unwrap()
    );

    let additive = format!(
        "{}    label String?\n}}\n\ntype State = Open\n",
        indexed.trim_end().strip_suffix('}').unwrap()
    );
    let (minor, addition) = compile(Some(&storage_only), &additive, "");
    assert_eq!(addition.change, ApiChange::Minor);
    assert_eq!(addition.to.to_string(), "0.1.0");

    let (major, union) = compile(
        Some(&minor),
        &additive.replace("= Open", "= Open\n    | Closed"),
        "",
    );
    assert_eq!(union.change, ApiChange::Major);
    assert_eq!(union.to.to_string(), "1.0.0");
    assert!(History::new("App", [major, minor, root, storage_only, data_only]).is_ok());
}

#[test]
fn runtime_fingerprint_ignores_layout_but_includes_runtime_semantics() {
    let compile = |namespace: &str, source: &str, kind| {
        pyre::db::bundle::load_standalone_schema(
            namespace,
            source,
            &[ExternalIdentity {
                namespace: "Auth".into(),
                record: "User".into(),
                field: "id".into(),
                kind,
            }],
        )
        .map(|context| pyre::schema_contract::runtime_fingerprint(&context))
        .unwrap()
    };
    let source = concat!(
        "@syncable(false)\n",
        "record Note {\n @public\n id Id.Int @id\n owner Auth.User.id\n}\n",
        "type State = Open\n    | Closed\n"
    );
    let reordered = concat!(
        "@syncable(false)\n",
        "// comment\ntype State = Closed\n   | Open\n\n",
        "record Note {\n owner Auth.User.id\n id Id.Int @id\n @public\n}\n"
    );
    let digest = compile("App", source, IdentityKind::Int);
    assert_eq!(digest, compile("App", reordered, IdentityKind::Int));
    assert_ne!(digest, compile("Another", source, IdentityKind::Int));
    assert_ne!(digest, compile("App", source, IdentityKind::Uuid));
    assert_ne!(
        digest,
        compile(
            "App",
            &source.replace("@public", "@allow(*) { False }"),
            IdentityKind::Int
        )
    );
    assert_eq!(
        digest,
        "v1:e4ce330eb396d6fd317520559a323a8b1d3f3fc6bbdce2cff539f20d96abf6e5"
    );
}

#[test]
fn history_rejects_resealed_artifacts_with_unearned_versions() {
    let root = seal(None, "");
    let mut metadata = metadata(Some(root.hash()));
    metadata.target_api_version = "0.1.0".into();
    let child = Bundle::seal(metadata, files("")).unwrap();
    assert!(matches!(
        History::new("App", [root, child]),
        Err(HistoryError::ApiVersion {
            source: BundleError::WrongTargetApiVersion { .. },
            ..
        })
    ));
}

#[cfg(feature = "database")]
mod execution {
    use super::*;
    use pyre::db::bundle::{
        author,
        database::DatabaseCatalog,
        execute::{self, Application, Binding, Error, Inspection},
        sql,
    };

    const SYNCED: &str = "record Note {\n @public\n id Id.Uuid @id\n text String\n }\n";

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

    async fn root(source: &str) -> History {
        let empty = History::new("App", []).unwrap();
        let generated = author::create_draft(&empty, source.into(), vec![], None)
            .await
            .unwrap();
        assert!(!generated.requires_manual_sql);
        let (bundle, _) = generated.draft.candidate(&empty).unwrap();
        author::check(&empty, Some(&bundle), None).await.unwrap();
        History::new("App", [bundle]).unwrap()
    }

    #[tokio::test]
    async fn adding_or_keeping_read_links_does_not_generate_physical_sql() {
        let original = "@syncable(false)\nrecord Parent {\n @public\n id Id.Int @id\n}\nrecord Child {\n @public\n id Id.Int @id\n parentId Parent.id\n}\n";
        let with_link = original.replace(
            "record Parent {",
            "record Parent {\n children @link(Child.parentId)",
        );
        let mut history = root(original).await;
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        execute::initialize(&conn, &history, Binding::Filesystem)
            .await
            .unwrap();
        conn.execute_batch("insert into parents (id) values (1); insert into children (id, parentId) values (2, 1);")
            .await.unwrap();
        for source in [
            &with_link,
            &with_link.replace("record Parent", "@deprecated\nrecord Parent"),
        ] {
            let draft = author::create_draft(&history, source.to_string(), vec![], None)
                .await
                .unwrap();
            assert!(!draft.requires_manual_sql);
            let (bundle, _) = draft.draft.candidate(&history).unwrap();
            assert!(sql::plan(&bundle).unwrap().statements.is_empty());
            author::check(&history, Some(&bundle), None).await.unwrap();
            // Metadata-only does not mean an unchanged runtime contract.
            assert!(pyre::server::schema::ensure_database(&conn, "App", source)
                .await
                .is_err());
            let previous = history.head().unwrap().schema_source().to_string();
            history =
                History::new("App", history.bundles().iter().cloned().chain([bundle])).unwrap();
            execute::apply_history(&conn, &history, Binding::Filesystem)
                .await
                .unwrap();
            assert_eq!(
                pyre::server::schema::ensure_database(&conn, "App", source)
                    .await
                    .unwrap(),
                pyre::server::schema::EnsureDatabaseOutcome::UpToDate
            );
            assert!(
                pyre::server::schema::ensure_database(&conn, "App", &previous)
                    .await
                    .is_err()
            );
            assert_eq!(
                scalar(
                    &conn,
                    "select cast(parentId as text) from children where id = 2"
                )
                .await,
                "1"
            );
        }
    }

    #[tokio::test]
    async fn retired_columns_keep_values_and_become_nullable_without_resetting_rowids() {
        let source = SCHEMA.replace(
            "    id",
            "    label String @default(\"old default\") @index\n    code Int? @default(17)\n    id",
        );
        let history = root(&source).await;
        let retired = source
            .replace("label String", "label String @retired")
            .replace("code Int?", "code Int? @retired");
        let generated = author::create_draft(&history, retired, vec![], None)
            .await
            .unwrap();
        assert!(
            !generated.requires_manual_sql,
            "{:?}",
            generated.diagnostics
        );
        let (bundle, transition) = generated.draft.candidate(&history).unwrap();
        assert_eq!(transition.change, ApiChange::Major);
        author::check(&history, Some(&bundle), None).await.unwrap();

        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        execute::initialize(&conn, &history, Binding::Filesystem)
            .await
            .unwrap();
        conn.execute_batch("insert into notes (id, label, code) values (2, 'historical', 5), (100, 'deleted', 8); delete from notes where id = 100; insert into notes(id) values (3);").await.unwrap();
        let history = History::new(
            "App",
            history.bundles().iter().cloned().chain([bundle.clone()]),
        )
        .unwrap();
        execute::apply_history(&conn, &history, Binding::Filesystem)
            .await
            .unwrap();
        conn.execute("insert into notes default values", ())
            .await
            .unwrap();
        assert_eq!(scalar(&conn, "select json_group_array(json_array(id, label, code)) from (select * from notes order by id)").await, r#"[[2,"historical",5],[3,"old default",17],[101,null,null]]"#);
        author::audit_bundle(&conn, &bundle).await.unwrap();
    }

    #[tokio::test]
    async fn ordinary_operations_preserve_retired_data_and_reject_the_entire_batch() {
        use pyre::server::{
            manifest::{Manifest, PyreSession},
            query,
        };
        let source = r#"
@syncable(false)
type State = Current | Legacy { detail String } @retired
type Container = Wrapped { item State }
record Note {
 @public
 id Id.Int @id
 title String
 old String @retired
 state State
 history Json<List<State>>?
 snapshot Json<State>?
 wrapper Json<Container>?
}
record Parent {
 @public
 id Id.Int @id
 children @link(Child.parentId)
}
record Child {
 @public
 id Id.Int @id
 parentId Parent.id @retired
 label String
}
@retired
record Archived {
 @public
 id Id.Int @id
}
"#;
        let history = root(source).await;
        let context = history.head().unwrap().load_target_schema().unwrap();
        for (operation, expected) in [
            ("delete Bad { archived { id } }", "retired record Archived"),
            (
                "update Bad { note { old = \"changed\" } }",
                "retired column Note.old",
            ),
            (
                "update Bad { note { state = Legacy { detail = \"changed\" } } }",
                "retired variant State.Legacy",
            ),
            (
                "update Bad { note { snapshot = Legacy { detail = \"changed\" } } }",
                "retired variant State.Legacy",
            ),
            (
                "update Bad { note { wrapper = Wrapped { item = Legacy { detail = \"changed\" } } } }",
                "retired variant State.Legacy",
            ),
            (
                "update Bad { note { snapshot = Current { _type = \"Legacy\" } } }",
                "Cannot override a typed JSON variant discriminator",
            ),
            (
                "insert Bad { parent { children { label = \"new\" } } }",
                "retired column parentId through a relationship",
            ),
        ] {
            let queries = pyre::parser::parse_query("test.pyre", operation).unwrap();
            let Err(errors) = pyre::typecheck::check_queries(&queries, &context) else {
                panic!("accepted {operation}")
            };
            assert!(format!("{errors:?}").contains(expected));
        }
        let historical_link = pyre::parser::parse_query(
            "test.pyre",
            "query Family { parent { children { id parentId } } }",
        )
        .unwrap();
        pyre::typecheck::check_queries(&historical_link, &context).unwrap();
        let mut queries = pyre::parser::parse_query(
            "test.pyre",
            r#"
            query Read { note { title old state } archived { id } }
            update SaveHistory($values: Json<List<State>>) { note { history = $values } }
        "#,
        )
        .unwrap();
        pyre::generated_queries::append_generated_crud_queries(&mut queries, &context);
        let info = pyre::typecheck::check_queries(&queries, &context).unwrap();
        let mut files = Vec::new();
        pyre::generate::manifest::generate_queries(&context, &queries, &info, &mut files);
        let manifest: Manifest = serde_json::from_str(&files[0].contents).unwrap();
        let id = |name: &str| {
            queries
                .queries
                .iter()
                .find_map(|definition| match definition {
                    pyre::ast::QueryDef::Query(q) if q.name == name => {
                        Some(q.interface_hash.as_str())
                    }
                    _ => None,
                })
        };
        assert!(id("ArchivedDelete").is_none());
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        execute::initialize(&conn, &history, Binding::Filesystem)
            .await
            .unwrap();
        conn.execute_batch("insert into notes (id,title,old,state,state__detail) values (1,'before','preserved','Legacy','historical'); insert into archiveds (id) values (1);").await.unwrap();
        let session = PyreSession::new(json!({}), &manifest.session_schema).unwrap();
        let update = id("NoteUpdate").unwrap();
        assert!(query::run(
            &conn,
            &manifest,
            update,
            json!({"id":1,"old":"invalid"}),
            &session
        )
        .await
        .is_err());
        let failed = query::run(&conn, &manifest, "$batch", json!([
            {"queryId":update,"input":{"id":1,"title":"rolled back"}},
            {"queryId":id("SaveHistory"),"input":{"values":[{"_type":"Legacy","detail":"invalid"}]}}
        ]), &session).await.unwrap_err();
        assert!(
            failed.to_string().contains("retired variant State.Legacy"),
            "{failed}"
        );
        assert_eq!(scalar(&conn, "select title from notes").await, "before");
        query::run(
            &conn,
            &manifest,
            update,
            json!({"id":1,"title":"after"}),
            &session,
        )
        .await
        .unwrap();
        let read = query::run(&conn, &manifest, id("Read").unwrap(), json!({}), &session)
            .await
            .unwrap();
        assert_eq!(
            read.response["note"][0],
            json!({"title":"after","old":"preserved","state":{"_type":"Legacy","detail":"historical"}})
        );
        assert_eq!(read.response["archived"][0]["id"], 1);
    }

    #[tokio::test]
    async fn restart_rejects_generated_schema_from_before_metadata_only_retirement() {
        use pyre::server::schema::{ensure_database, EnsureDatabaseOutcome};

        let source = "@syncable(false)\ntype State = Current | Legacy\nrecord Note {\n @public\n id Id.Int @id\n state State\n}\n";
        let retired = source.replace("| Legacy", "| Legacy @retired");
        let history = root(source).await;
        let (next, _) = lifecycle_bundle(history.head(), &retired).unwrap();
        assert!(next.migration_sql().is_empty());
        let full = History::new("App", history.bundles().iter().cloned().chain([next])).unwrap();
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        execute::initialize(&conn, &history, Binding::Filesystem)
            .await
            .unwrap();
        assert!(matches!(
            ensure_database(&conn, "App", source).await.unwrap(),
            EnsureDatabaseOutcome::UpToDate
        ));
        conn.execute_batch("insert into notes (state) values ('Legacy')")
            .await
            .unwrap();
        execute::apply_history(&conn, &full, Binding::Filesystem)
            .await
            .unwrap();
        let error = ensure_database(&conn, "App", source).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("matching the generated schema before serving"),
            "{error}"
        );
        assert!(matches!(
            ensure_database(&conn, "App", &retired).await.unwrap(),
            EnsureDatabaseOutcome::UpToDate
        ));
        assert_eq!(scalar(&conn, "select state from notes").await, "Legacy");
    }

    async fn exercise(db: &libsql::Database) {
        let conn = db.connect().unwrap();
        let root = root(SYNCED).await;
        let binding = Binding::Database;
        execute::initialize(&conn, &root, binding).await.unwrap();
        assert!(matches!(
            execute::initialize(&conn, &root, binding).await,
            Err(Error::NotApplied(_))
        ));
        let catalog = DatabaseCatalog::new(&conn);
        assert_eq!(
            catalog.history("App").await.unwrap().head().unwrap().hash(),
            root.head().unwrap().hash()
        );
        conn.execute(
            "insert into notes(id, text, updatedAt) values ('01900000-0000-7000-8000-000000000001', 'before', 0)",
            (),
        )
        .await
        .unwrap();
        let epoch = scalar(&conn, "select database_epoch from _pyre_sync").await;

        let mut draft = author::create_draft(&root, SYNCED.into(), vec![], None)
            .await
            .unwrap()
            .draft;
        draft.sql = "-- change rows; preserve exact bytes\nupdate notes set text = 'after;still a string';\n".into();
        draft.assertions.insert(
            "no_broken_rows.sql".into(),
            "select 1 from notes where text != 'after;still a string'".into(),
        );
        catalog.write_draft("rewrite", &draft, None).await.unwrap();
        let finalized = catalog.finalize("App", "rewrite", None).await.unwrap();
        let history = catalog.history("App").await.unwrap();
        assert!(matches!(
            execute::apply_history(&conn, &history, Binding::Filesystem).await,
            Err(Error::NotApplied(_))
        ));
        assert_eq!(scalar(&conn, "select text from notes").await, "before");
        let outcome = execute::apply_history(&conn, &history, binding)
            .await
            .unwrap();
        assert!(matches!(outcome[1], Application::Applied(_)));
        assert_eq!(
            scalar(&conn, "select text from notes").await,
            "after;still a string"
        );
        assert_ne!(
            scalar(&conn, "select database_epoch from _pyre_sync").await,
            epoch
        );
        let fresh = db.connect().unwrap();
        assert!(matches!(
            execute::inspect_outcome(&fresh, &finalized, binding)
                .await
                .unwrap(),
            Inspection::Applied(_)
        ));
        assert!(matches!(
            execute::apply_history(&fresh, &history, binding)
                .await
                .unwrap()[1],
            Application::AlreadyApplied(_)
        ));

        let mut draft = author::create_draft(&history, SYNCED.into(), vec![], None)
            .await
            .unwrap()
            .draft;
        draft.sql = "update notes set text = 'bad';".into();
        draft
            .assertions
            .insert("populated.sql".into(), "select 1 from notes".into());
        catalog
            .write_draft("assertion-fails", &draft, None)
            .await
            .unwrap();
        let finalized = catalog
            .finalize("App", "assertion-fails", None)
            .await
            .unwrap();
        let history = catalog.history("App").await.unwrap();
        assert!(
            matches!(execute::apply_history(&conn, &history, binding).await, Err(Error::RolledBack(reason)) if reason.contains("populated.sql"))
        );
        assert_eq!(
            scalar(&conn, "select text from notes").await,
            "after;still a string"
        );
        assert_eq!(
            execute::inspect_outcome(&fresh, &finalized, binding)
                .await
                .unwrap(),
            Inspection::NotApplied
        );
    }

    #[tokio::test]
    async fn executes_real_rows_and_reconciles_receipts_after_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let db = libsql::Builder::new_local(dir.path().join("app.db"))
            .build()
            .await
            .unwrap();
        exercise(&db).await;
    }

    #[tokio::test]
    async fn remote_libsql_executes_the_same_transactional_workflow() {
        let Ok(url) = std::env::var("PYRE_TEST_MIGRATION_SQLD_URL") else {
            return;
        };
        let db = libsql::Builder::new_remote(url, String::new())
            .build()
            .await
            .unwrap();
        exercise(&db).await;
    }

    #[test]
    fn rejects_sql_outside_the_transactional_and_read_only_boundary() {
        for sql_text in [
            "begin immediate",
            "pragma foreign_keys = off",
            "update `_pyre_sync` set id = 1",
            "create table temp.new_table (id integer)",
            "insert or rollback into notes values (1)",
            "attach database 'other.db' as other",
        ] {
            let err = sql::plan(&seal(None, sql_text)).unwrap_err();
            assert!(
                err.to_string().contains("migration.sql statement 1"),
                "{err}"
            );
        }
        let mut payload = files("");
        payload.push(file(
            "assertions/mutation.sql",
            "with candidate as (select 1) delete from notes where id in candidate returning id",
        ));
        let bundle = Bundle::seal(metadata(None), payload).unwrap();
        assert!(sql::plan(&bundle)
            .unwrap_err()
            .to_string()
            .contains("read-only SELECT"));
    }

    #[tokio::test]
    async fn baseline_requires_exact_structure_and_promotion_preserves_rows() {
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        let history = root(SCHEMA).await;
        let head = history.head().unwrap();
        let binding = Binding::Filesystem;
        pyre::db::lifecycle::init_disposable(&conn, "App", SCHEMA, &[])
            .await
            .unwrap();
        conn.execute("insert into notes(id) values (7)", ())
            .await
            .unwrap();
        assert!(execute::promote(&conn, &history, binding).await.is_err());
        conn.execute("alter table notes add column extra text", ())
            .await
            .unwrap();
        assert!(execute::baseline(&conn, &history, head.hash(), binding)
            .await
            .is_err());
        assert!(execute::installed(&conn).await.unwrap().is_none());
        conn.execute("alter table notes drop column extra", ())
            .await
            .unwrap();
        execute::baseline(&conn, &history, head.hash(), binding)
            .await
            .unwrap();
        assert!(matches!(
            execute::apply_history(&conn, &history, binding)
                .await
                .unwrap()[0],
            Application::CoveredByBaseline
        ));
        assert_eq!(
            scalar(
                &conn,
                "select cast(count(*) as text) from _pyre_migration_receipts"
            )
            .await,
            "0"
        );
        assert_eq!(
            execute::promote(&conn, &history, binding).await.unwrap(),
            pyre::db::policy::Policy::Preserved
        );
        assert_eq!(
            scalar(&conn, "select cast(id as text) from notes").await,
            "7"
        );
        assert_eq!(
            pyre::server::schema::ensure_database(&conn, "App", SCHEMA)
                .await
                .unwrap(),
            pyre::server::schema::EnsureDatabaseOutcome::UpToDate
        );
        assert!(pyre::server::schema::ensure_database(
            &conn,
            "App",
            &SCHEMA.replace("@public", "@allow(*) { False }")
        )
        .await
        .is_err());
    }
}

#[cfg(all(
    feature = "database",
    feature = "filesystem",
    feature = "serve",
    feature = "lsp"
))]
#[test]
fn cli_finalizes_checks_seeds_applies_and_audits_without_the_working_schema() {
    let directory = tempfile::tempdir().unwrap();
    let work = directory.path();
    std::fs::create_dir(work.join("pyre")).unwrap();
    std::fs::write(work.join("pyre/session.pyre"), "session {}\n").unwrap();
    std::fs::write(
        work.join("pyre/schema.pyre"),
        "@syncable(false)\nrecord Note {\n @public\n id Id.Int @id\n text String\n}\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let mut command = assert_cmd::Command::cargo_bin("pyre").unwrap();
        command.current_dir(work).args(args).assert()
    };
    run(&["migration", "create", "z_root"]).success();
    run(&["db", "init", "app.db"]).success();
    run(&["migration", "create", "a_rewrite", "--draft"]).success();
    let draft = work.join("pyre/migrations/_default/a_rewrite");
    std::fs::write(
        draft.join("migration.sql"),
        "update notes set text = 'after';\n",
    )
    .unwrap();
    std::fs::create_dir(draft.join("assertions")).unwrap();
    std::fs::write(
        draft.join("assertions/rewrite.sql"),
        "select 1 from notes where text != 'after';",
    )
    .unwrap();
    std::fs::write(
        work.join("fixtures.json"),
        r#"{"notes":[{"id":1,"text":"before"}]}"#,
    )
    .unwrap();
    run(&[
        "migration",
        "check",
        "a_rewrite",
        "--fixtures",
        "fixtures.json",
    ])
    .success();
    run(&["migration", "finalize", "a_rewrite"]).success();
    std::fs::remove_file(work.join("pyre/schema.pyre")).unwrap();
    run(&["migrate", "app.db"])
        .success()
        .stdout(predicates::str::contains("Applied 1"));
    run(&["db", "audit", "app.db"]).success();
    run(&["migration", "unfinalize", "a_rewrite"])
        .failure()
        .stderr(predicates::str::contains("evidence"));
}

#[cfg(all(
    feature = "database",
    feature = "filesystem",
    feature = "serve",
    feature = "lsp"
))]
#[test]
fn cli_database_catalog_bootstrap_does_not_read_or_create_filesystem_catalog() {
    let directory = tempfile::tempdir().unwrap();
    let work = directory.path();
    std::fs::create_dir(work.join("pyre")).unwrap();
    std::fs::write(work.join("pyre/session.pyre"), "session {}\n").unwrap();
    std::fs::write(work.join("pyre/schema.pyre"), SCHEMA).unwrap();
    std::fs::write(
        work.join("pyre/migrations"),
        "intentionally not a directory",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let mut command = assert_cmd::Command::cargo_bin("pyre").unwrap();
        command.current_dir(work).args(args).assert()
    };
    run(&["db", "init", "app.db", "--migration-catalog", "database"]).success();
    run(&["db", "init", "app.db", "--migration-catalog", "database"]).failure();
    let checked = run(&["migration", "check", "--database", "app.db"]).success();
    let output = std::str::from_utf8(&checked.get_output().stdout).unwrap();
    let hash = output
        .lines()
        .find(|line| line.starts_with("root  "))
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap();
    run(&["migrate", "app.db", "--inspect-bootstrap", hash])
        .success()
        .stdout(predicates::str::contains("applied at"));
    std::fs::File::create(work.join("empty.db")).unwrap();
    run(&["migrate", "empty.db", "--inspect-bootstrap", hash])
        .success()
        .stdout(predicates::str::contains("not applied"));
    run(&["migrate", "app.db", "--inspect-bootstrap", &"0".repeat(64)])
        .failure()
        .stderr(predicates::str::contains("different root"));
    run(&["migrate", "app.db"]).success();
    assert_eq!(
        std::fs::read_to_string(work.join("pyre/migrations")).unwrap(),
        "intentionally not a directory"
    );
}

#[cfg(all(
    feature = "database",
    feature = "filesystem",
    feature = "serve",
    feature = "lsp"
))]
#[tokio::test]
async fn rejected_init_does_not_leave_use_evidence() {
    let directory = tempfile::tempdir().unwrap();
    let work = directory.path();
    std::fs::create_dir(work.join("pyre")).unwrap();
    std::fs::write(work.join("pyre/session.pyre"), "session {}\n").unwrap();
    std::fs::write(work.join("pyre/schema.pyre"), SCHEMA).unwrap();
    let run = |args: &[&str]| {
        assert_cmd::Command::cargo_bin("pyre")
            .unwrap()
            .current_dir(work)
            .args(args)
            .assert()
    };
    run(&["migration", "create", "root"]).success();
    let occupied = libsql::Builder::new_local(work.join("occupied.db"))
        .build()
        .await
        .unwrap();
    occupied
        .connect()
        .unwrap()
        .execute_batch("create table unrelated (id integer)")
        .await
        .unwrap();
    run(&["db", "init", "occupied.db"])
        .failure()
        .stderr(predicates::str::contains("requires an empty database"));
    run(&["migration", "unfinalize", "root"]).success();
    run(&["migration", "finalize", "root"]).success();
    run(&["db", "init", "app.db"]).success();
    run(&["db", "init", "occupied.db"]).failure();
    run(&["migration", "unfinalize", "root"])
        .failure()
        .stderr(predicates::str::contains("evidence"));
}

#[cfg(all(
    feature = "database",
    feature = "filesystem",
    feature = "serve",
    feature = "lsp"
))]
#[test]
fn cli_drafts_union_payload_rewrites_and_checks_populated_predecessor() {
    let directory = tempfile::tempdir().unwrap();
    let work = directory.path();
    std::fs::create_dir(work.join("pyre")).unwrap();
    std::fs::write(work.join("pyre/session.pyre"), "session {}\n").unwrap();
    let schema = "@syncable(false)\ntype Status = Published { score String }\nrecord Note {\n @public\n id Id.Int @id\n status Json<Status>\n}\n";
    let schema_path = work.join("pyre/schema.pyre");
    std::fs::write(&schema_path, schema).unwrap();
    let run = |args: &[&str]| {
        assert_cmd::Command::cargo_bin("pyre")
            .unwrap()
            .current_dir(work)
            .args(args)
            .assert()
    };
    run(&["migration", "create", "root"]).success();
    run(&["db", "init", "app.db"]).success();
    std::fs::write(
        work.join("fixtures.json"),
        r#"{"notes":[{"id":1,"status":{"_type":"Published","score":"42"}}]}"#,
    )
    .unwrap();
    run(&["db", "seed", "app.db", "--fixtures", "fixtures.json"]).success();
    std::fs::write(&schema_path, schema.replace("score String", "score Int")).unwrap();
    run(&["migration", "create", "rewrite"])
        .success()
        .stdout(predicates::str::contains("payload (explicit SQL required)"));
    let draft = work.join("pyre/migrations/_default/rewrite");
    assert!(!draft.join("manifest.json").exists());
    std::fs::create_dir(draft.join("assertions")).unwrap();
    std::fs::write(
        draft.join("assertions/score.sql"),
        "select id from notes where json_type(status, '$.score') != 'integer';",
    )
    .unwrap();
    run(&[
        "migration",
        "check",
        "rewrite",
        "--fixtures",
        "fixtures.json",
    ])
    .failure();
    std::fs::write(draft.join("migration.sql"), "update notes set status = jsonb_set(status, '$.score', cast(json_extract(status, '$.score') as integer));").unwrap();
    run(&[
        "migration",
        "check",
        "rewrite",
        "--fixtures",
        "fixtures.json",
    ])
    .success();
    run(&["migration", "finalize", "rewrite"]).success();
    run(&["migrate", "app.db"]).success();
}

#[test]
fn canonical_format_has_a_stable_digest_and_preserves_exact_bytes() {
    let mut payload = files("");
    payload.push(file("assertions/check.sql", "select 1;\r\n"));
    let mut metadata = metadata(None);
    metadata.target_api_version = "1.0.0".into();
    let bundle = Bundle::seal(metadata, payload.clone()).unwrap();
    assert_eq!(
        bundle.hash().to_string(),
        "f94a373541ca25b363b7fec259c64a576ac96bbbb18a21c5183100bdcbd34323"
    );
    assert_eq!(bundle.migration_sql(), "");
    assert_eq!(bundle.schema_source(), SCHEMA);
    assert_eq!(bundle.grace_seconds(), DEFAULT_GRACE_SECONDS);
    assert_eq!(
        bundle.assertions().collect::<Vec<_>>(),
        [("check.sql", "select 1;\r\n")]
    );

    let reordered = format!(
        "{{\n  \"targetApiVersion\": \"1.0.0\", \"predecessor\": null, \"namespace\": \"App\", \"hash\": \"{}\", \"format\": 1, \"externalIdentities\": [], \"graceSeconds\": 86400\n}}",
        bundle.hash()
    );
    payload.reverse();
    let read = Bundle::verify("App", reordered.as_bytes(), payload).unwrap();
    assert_eq!(read.hash(), bundle.hash());
    assert_eq!(read.manifest_json(), bundle.manifest_json());
}

#[test]
fn identities_are_canonical_and_supply_the_standalone_schema() {
    let schema = "@syncable(false)\nrecord Note {\n    @public\n    id Id.Int @id\n    ownerId Auth.User.id\n    teamId Groups.Team.id\n}\n";
    let payload = || vec![file(MIGRATION_PATH, ""), file(SCHEMA_PATH, schema)];
    assert!(matches!(
        Bundle::seal(metadata(None), payload()),
        Err(BundleError::Schema(_))
    ));
    let mut metadata = metadata(None);
    metadata.external_identities = vec![
        ExternalIdentity {
            namespace: "Groups".into(),
            record: "Team".into(),
            field: "id".into(),
            kind: IdentityKind::Int,
        },
        ExternalIdentity {
            namespace: "Auth".into(),
            record: "User".into(),
            field: "id".into(),
            kind: IdentityKind::Uuid,
        },
    ];
    metadata.grace_seconds = Some(7_200);
    metadata.target_api_version = "1.2.3".into();
    let bundle = Bundle::seal(metadata, payload()).unwrap();
    let mut wire = manifest(&bundle);
    assert_eq!(wire["externalIdentities"][0]["namespace"], "Auth");
    assert_eq!(wire["externalIdentities"][1]["namespace"], "Groups");
    wire["externalIdentities"].as_array_mut().unwrap().reverse();
    let verified = Bundle::verify("App", &serde_json::to_vec(&wire).unwrap(), payload()).unwrap();
    assert_eq!(verified.manifest_json(), bundle.manifest_json());
    assert_eq!(verified.grace_seconds(), 7_200);
    assert_eq!(verified.target_api_version(), "1.2.3");
    let context = verified.load_target_schema().unwrap();
    assert_eq!(context.database.schemas.len(), 1);
    assert_eq!(context.database.schemas[0].namespace, "App");

    let mut identity_tamper = wire.clone();
    identity_tamper["externalIdentities"][0]["kind"] = json!("Id.Uuid");
    assert!(matches!(
        Bundle::verify(
            "App",
            &serde_json::to_vec(&identity_tamper).unwrap(),
            payload()
        ),
        Err(BundleError::HashMismatch { .. })
    ));
    let mut identity_extra = wire.clone();
    identity_extra["externalIdentities"][0]["extra"] = json!("unhashed");
    assert!(matches!(
        Bundle::verify(
            "App",
            &serde_json::to_vec(&identity_extra).unwrap(),
            payload()
        ),
        Err(BundleError::Json(_))
    ));
    let duplicate = wire["externalIdentities"][0].clone();
    wire["externalIdentities"]
        .as_array_mut()
        .unwrap()
        .push(duplicate);
    assert!(matches!(
        Bundle::verify("App", &serde_json::to_vec(&wire).unwrap(), payload()),
        Err(BundleError::DuplicateIdentity { .. })
    ));
}

#[test]
fn detects_payload_and_manifest_tampering() {
    let mut payload = files("select 1;\n");
    payload.push(file("assertions/check.sql", "select 2;\r\n"));
    let bundle = Bundle::seal(metadata(None), payload.clone()).unwrap();
    let manifest_bytes = bundle.manifest_json();
    for (index, replacement) in [
        (0, file(MIGRATION_PATH, "select 1;\r\n")),
        (1, file(SCHEMA_PATH, &format!("{SCHEMA}\n"))),
        (2, file("assertions/renamed.sql", "select 2;\r\n")),
        (2, file("assertions/check.sql", "select 2;\n")),
    ] {
        let mut changed = payload.clone();
        changed[index] = replacement;
        assert!(matches!(
            Bundle::verify("App", &manifest_bytes, changed),
            Err(BundleError::HashMismatch { .. })
        ));
    }
    assert!(matches!(
        Bundle::verify("App", &manifest_bytes, files("select 1;\n")),
        Err(BundleError::HashMismatch { .. })
    ));
    for (key, value) in [
        ("targetApiVersion", json!("1.0.1")),
        ("predecessor", json!("1".repeat(64))),
        ("graceSeconds", json!(60)),
        ("hash", json!("2".repeat(64))),
    ] {
        let mut changed = manifest(&bundle);
        changed[key] = value;
        assert!(
            matches!(
                Bundle::verify(
                    "App",
                    &serde_json::to_vec(&changed).unwrap(),
                    payload.clone()
                ),
                Err(BundleError::HashMismatch { .. })
            ),
            "changed {key}"
        );
    }
    assert!(matches!(
        Bundle::verify("Another", &manifest_bytes, payload),
        Err(BundleError::NamespaceMismatch { .. })
    ));
}

#[test]
fn rejects_malformed_manifest_and_payload_layout() {
    let bundle = seal(None, "");
    let verify =
        |wire: Value| Bundle::verify("App", &serde_json::to_vec(&wire).unwrap(), files(""));
    assert!(matches!(
        verify(json!([1, "App", bundle.hash().to_string(), null, "1.0.0"])),
        Err(BundleError::ManifestNotObject)
    ));
    let repeated = String::from_utf8(bundle.manifest_json()).unwrap().replacen(
        "\"format\":1",
        "\"format\":1,\"format\":1",
        1,
    );
    assert!(matches!(
        Bundle::verify("App", repeated.as_bytes(), files("")),
        Err(BundleError::Json(_))
    ));
    for required in ["format", "namespace", "predecessor", "targetApiVersion"] {
        let mut wire = manifest(&bundle);
        wire.as_object_mut().unwrap().remove(required);
        assert!(
            matches!(verify(wire), Err(BundleError::Json(_))),
            "missing {required}"
        );
    }
    let mut wire = manifest(&bundle);
    wire.as_object_mut().unwrap().remove("hash");
    assert!(matches!(verify(wire), Err(BundleError::MissingHash)));
    for (field, invalid) in [
        ("hash", json!("xyz")),
        ("graceSeconds", Value::Null),
        ("other", json!(123)),
    ] {
        let mut wire = manifest(&bundle);
        wire[field] = invalid;
        assert!(
            matches!(verify(wire), Err(BundleError::Json(_))),
            "invalid {field}"
        );
    }
    let mut wire = manifest(&bundle);
    wire["format"] = json!(2);
    assert!(matches!(
        verify(wire),
        Err(BundleError::UnsupportedFormat(2))
    ));
    let mut wire = manifest(&bundle);
    wire["graceSeconds"] = json!(0);
    assert!(matches!(verify(wire), Err(BundleError::ZeroGrace)));
    for name in [
        "schema.diff",
        "assertions/.sql",
        "assertions/../check.sql",
        "assertions/x\\y.sql",
        "assertions/nested/check.sql",
    ] {
        let mut payload = files("");
        payload.push(file(name, ""));
        assert!(
            matches!(
                Bundle::seal(metadata(None), payload),
                Err(BundleError::UnexpectedPath(_))
            ),
            "invalid path {name}"
        );
    }
    assert!(matches!(
        Bundle::seal(metadata(None), [file(SCHEMA_PATH, SCHEMA)]),
        Err(BundleError::MissingPath(MIGRATION_PATH))
    ));
    assert!(matches!(
        Bundle::seal(metadata(None), [file(MIGRATION_PATH, "")]),
        Err(BundleError::MissingPath(SCHEMA_PATH))
    ));
    let mut payload = files("");
    payload.push(file(MIGRATION_PATH, ""));
    assert!(matches!(
        Bundle::seal(metadata(None), payload),
        Err(BundleError::DuplicatePath(_))
    ));
    let mut payload = files("");
    payload[0].1 = vec![0xff];
    assert!(matches!(
        Bundle::seal(metadata(None), payload),
        Err(BundleError::InvalidUtf8(_))
    ));
}

#[test]
fn rejects_missing_predecessors_forks_multiple_roots_duplicates_and_wrong_scope() {
    let root = seal(None, "");
    let left = seal(Some(root.hash()), "-- left");
    let right = seal(Some(root.hash()), "-- right");
    assert!(matches!(
        History::new("App", [left.clone()]),
        Err(HistoryError::MissingPredecessor { .. })
    ));
    assert!(matches!(
        History::new("App", [left, root.clone(), right]),
        Err(HistoryError::Fork { .. })
    ));
    assert!(matches!(
        History::new("App", [root.clone(), seal(None, "-- other root")]),
        Err(HistoryError::MultipleRoots { .. })
    ));
    assert!(matches!(
        History::new("App", [root.clone(), root.clone()]),
        Err(HistoryError::DuplicateBundle(_))
    ));
    assert!(matches!(
        History::new("Another", [root]),
        Err(HistoryError::NamespaceMismatch { .. })
    ));
}

#[cfg(feature = "filesystem")]
mod filesystem {
    use super::*;
    use pyre::db::bundle::{
        filesystem::{Error, FilesystemCatalog},
        MANIFEST_PATH,
    };
    use std::{fs, path::Path};

    fn store(path: &Path, bundle: &Bundle) {
        fs::create_dir_all(path).unwrap();
        for (relative, contents) in bundle.files() {
            let file = path.join(relative);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, contents).unwrap();
        }
        fs::write(path.join(MANIFEST_PATH), bundle.manifest_json()).unwrap();
    }

    #[cfg(feature = "database")]
    #[tokio::test]
    async fn library_filesystem_apply_keeps_used_heads_finalized() {
        use pyre::db::bundle::author;

        let directory = tempfile::tempdir().unwrap();
        let catalog = FilesystemCatalog::new(directory.path());
        let db = libsql::Builder::new_local(":memory:")
            .build()
            .await
            .unwrap();
        let conn = db.connect().unwrap();
        for (name, initialize) in [("root", true), ("next", false)] {
            let history = catalog.read_history("App").unwrap();
            let mut draft = author::create_draft(&history, SCHEMA.into(), vec![], None)
                .await
                .unwrap()
                .draft;
            if !initialize {
                draft.sql.push_str("insert into notes default values;");
            }
            catalog.write_draft(name, &draft).unwrap();
            catalog.finalize("App", name, None).await.unwrap();
            let history = catalog.read_history("App").unwrap();
            catalog.apply_to(&conn, &history, initialize).await.unwrap();
            let error = catalog.unfinalize("App", name, |_| false).unwrap_err();
            assert!(error.to_string().contains("local-use"), "{error}");
        }
    }

    #[test]
    fn round_trips_in_chain_order_and_ignores_drafts_and_other_namespaces() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = FilesystemCatalog::new(directory.path());
        assert!(catalog.read_history("App").unwrap().head().is_none());
        assert!(matches!(
            catalog.read_history(".."),
            Err(Error::History(HistoryError::InvalidNamespace(_)))
        ));
        let root = seal(None, "");
        let mut payload = files("-- child\r\n");
        payload.extend([
            file("assertions/z.sql", "select 2;"),
            file("assertions/a.sql", "select 1;"),
        ]);
        let child = Bundle::seal(metadata(Some(root.hash())), payload).unwrap();
        let scope = directory.path().join("App");
        store(&scope.join("z_root"), &root);
        store(&scope.join("a_child"), &child);
        fs::create_dir_all(scope.join("draft")).unwrap();
        fs::write(scope.join("draft/migration.sql"), "draft").unwrap();
        let wrong_scope = directory.path().join("Other/copy");
        store(&wrong_scope, &child);

        let history = catalog.read_history("App").unwrap();
        assert_eq!(history.namespace(), "App");
        assert_eq!(
            history
                .bundles()
                .iter()
                .map(Bundle::hash)
                .collect::<Vec<_>>(),
            [root.hash(), child.hash()]
        );
        let head = history.head().unwrap();
        assert_eq!(head.manifest_json(), child.manifest_json());
        assert_eq!(head.files(), child.files());
        assert_eq!(
            head.assertions().map(|(name, _)| name).collect::<Vec<_>>(),
            ["a.sql", "z.sql"]
        );
        assert!(matches!(
            catalog.read_history("Other"),
            Err(Error::Bundle {
                source: BundleError::NamespaceMismatch { .. },
                ..
            })
        ));

        fs::remove_dir_all(scope.join("z_root")).unwrap();
        assert!(matches!(
            catalog.read_history("App"),
            Err(Error::History(HistoryError::MissingPredecessor { .. }))
        ));
    }

    #[test]
    fn finalized_directories_reject_extra_files_and_changed_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = FilesystemCatalog::new(directory.path());
        let path = directory.path().join("App/root");
        store(&path, &seal(None, ""));
        fs::write(path.join("schema.diff"), "legacy diff").unwrap();
        assert!(matches!(catalog.read_history("App"), Err(Error::Io { .. })));
        fs::remove_file(path.join("schema.diff")).unwrap();
        fs::write(path.join(MIGRATION_PATH), "-- substituted").unwrap();
        assert!(matches!(
            catalog.read_history("App"),
            Err(Error::Bundle {
                source: BundleError::HashMismatch { .. },
                ..
            })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_payload_even_if_it_resolves_to_matching_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = FilesystemCatalog::new(directory.path());
        let path = directory.path().join("App/root");
        store(&path, &seal(None, ""));
        fs::remove_file(path.join(MIGRATION_PATH)).unwrap();
        let outside = directory.path().join("other.sql");
        fs::write(&outside, "").unwrap();
        std::os::unix::fs::symlink(outside, path.join(MIGRATION_PATH)).unwrap();
        assert!(matches!(catalog.read_history("App"), Err(Error::Io { .. })));
    }
}
