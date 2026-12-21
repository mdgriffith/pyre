#[allow(dead_code, unused_imports)]
mod helpers;

use helpers::test_database::TestDatabase;
use pyre::server::manifest::{Manifest, PyreSession, QueryManifest};
use pyre::server::query;
use pyre::server::sync::{ConnectedSessions, SyncServer, SyncSession};
use pyre::{ast, parser, typecheck};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::Command;

fn manifest_for(
    context: &pyre::typecheck::Context,
    query_source: &str,
    include_generated_crud: bool,
) -> Result<Manifest, Box<dyn std::error::Error>> {
    let mut query_list = if query_source.trim().is_empty() {
        pyre::ast::QueryList {
            queries: Vec::new(),
        }
    } else {
        pyre::parser::parse_query("query.pyre", query_source)
            .map_err(|err| format!("query parse failed: {:?}", err))?
    };

    if include_generated_crud {
        pyre::generated_queries::append_generated_crud_queries(&mut query_list, context);
    }

    let query_info = pyre::typecheck::check_queries(&query_list, context)
        .map_err(|errors| format!("query typecheck failed: {:?}", errors))?;
    let mut files = Vec::new();
    pyre::generate::manifest::generate_queries(context, &query_list, &query_info, &mut files);
    let manifest_file = files
        .into_iter()
        .find(|file| file.path == std::path::Path::new("manifest.json"))
        .ok_or("manifest file should be generated")?;

    Ok(serde_json::from_str(&manifest_file.contents)?)
}

fn only_query(manifest: &Manifest) -> &QueryManifest {
    manifest
        .queries
        .values()
        .next()
        .expect("manifest should contain a query")
}

#[tokio::test]
async fn native_composed_generated_writes_are_atomic_and_revision_order_is_commit_order(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
record Note {
    @public
    key Id.Uuid @id
    id String
    title String
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(&db.context, "", true)?;
    let create = &query_by_operation(&manifest, "insert").id;
    let update = &query_by_operation(&manifest, "update").id;
    let delete = &query_by_operation(&manifest, "delete").id;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let key = "01900000-0000-7000-8000-000000000001";
    let mut first = query::run_sync(
        &conn,
        &manifest,
        "$batch",
        json!([
        {"queryId":create,"input":{"key":key,"id":"ordinary","title":"Initial"}},
            {"queryId":update,"input":{"key":key,"title":"Final"}}
        ]),
        &session,
    )
    .await?;
    assert_eq!(first.response[0]["index"], 0);
    assert_eq!(first.response[1]["result"]["note"][0]["title"], "Final");
    let mut second = query::run_sync(
        &conn,
        &manifest,
        update,
        json!({"key":key,"title":"Later"}),
        &session,
    )
    .await?;
    assert!(
        first.committed_revision.as_ref().unwrap().1
            < second.committed_revision.as_ref().unwrap().1
    );
    let committed = second.committed_revision.clone();
    let failed = query::run_sync(
        &conn,
        &manifest,
        "$batch",
        json!([
            {"queryId":update,"input":{"key":key,"title":"Rollback"}},
            {"queryId":delete,"input":{"key":"01900000-0000-7000-8000-000000000999"}}
        ]),
        &session,
    )
    .await;
    assert!(failed.is_err());
    let mut rows = conn.query("select title from notes", ()).await?;
    assert_eq!(rows.next().await?.unwrap().get::<String>(0)?, "Later");
    let sessions: ConnectedSessions =
        std::collections::HashMap::from([("origin".into(), SyncSession::new())]);
    let server = SyncServer::new(&db.context);
    server
        .calculate_deltas(&conn, &mut second, &sessions, "test", Some("origin"))
        .await?;
    server
        .calculate_deltas(&conn, &mut first, &sessions, "test", Some("origin"))
        .await?;
    let response = first.response.clone();
    server
        .calculate_deltas(&conn, &mut first, &sessions, "test", Some("origin"))
        .await?;
    assert_eq!(first.response, response);
    assert_eq!(second.committed_revision, committed);
    assert!(first.response["serverRevision"].as_i64() < second.response["serverRevision"].as_i64());
    assert_eq!(
        first.response["sync"]["data"][0]["rows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let mut removed =
        query::run_sync(&conn, &manifest, delete, json!({"key":key}), &session).await?;
    server
        .calculate_deltas(&conn, &mut removed, &sessions, "test", Some("origin"))
        .await?;
    assert_eq!(
        removed.response["sync"]["data"][0]["headers"],
        json!(["key", "_pyre_removed"])
    );
    assert_eq!(
        removed.response["sync"]["data"][0]["rows"],
        json!([[key, true]])
    );
    let many = (0..=pyre::server::sync::MAX_LIVE_SYNC_FANOUT_RECIPIENTS)
        .map(|index| (format!("peer-{index}"), SyncSession::new()))
        .collect();
    let capped = server
        .calculate_deltas(&conn, &mut removed, &many, "test", None)
        .await?;
    assert!(capped
        .iter()
        .all(|message| message.message.type_ == "invalidate"));
    Ok(())
}

#[tokio::test]
async fn generated_uuid_creates_validate_manifest_identity_and_cardinality_in_both_modes(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
record Note {
    key Id.Uuid @id
    body String
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(&db.context, "", true)?;
    let create = query_by_operation(&manifest, "insert");
    assert_eq!(
        create.generated_edit.as_ref().unwrap().create_id.as_deref(),
        Some("key")
    );
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    for sync in [false, true] {
        for invalid in [
            "01900000-0000-4000-8000-000000000001",
            "01900000-0000-7000-0000-000000000001",
            "01900000-0000-7000-C000-000000000001",
            "01900000-0000-7000-8000-00000000000A",
            "01900000000070008000000000000001",
            "",
            "not-a-uuid",
        ] {
            let input = json!({"key": invalid, "body": "invalid"});
            let result = if sync {
                query::run_sync(&conn, &manifest, &create.id, input, &session).await
            } else {
                query::run(&conn, &manifest, &create.id, input, &session).await
            };
            assert!(result.is_err(), "accepted {invalid}");
        }
        let id = if sync {
            "01900000-0000-7000-b000-000000000002"
        } else {
            "01900000-0000-7000-8000-000000000001"
        };
        let input = json!({"key": id, "body": "created"});
        let result = if sync {
            query::run_sync(&conn, &manifest, &create.id, input, &session).await?
        } else {
            query::run(&conn, &manifest, &create.id, input, &session).await?
        };
        assert_eq!(result.response["note"][0]["key"], id);
        for operation in ["update", "delete"] {
            let metadata = query_by_operation(&manifest, operation);
            let input = if operation == "update" {
                json!({"key": "01900000-0000-7000-8000-000000000099", "body": "missing"})
            } else {
                json!({"key": "01900000-0000-7000-8000-000000000099"})
            };
            let result = if sync {
                query::run_sync(&conn, &manifest, &metadata.id, input, &session).await
            } else {
                query::run(&conn, &manifest, &metadata.id, input, &session).await
            };
            assert!(result.is_err(), "zero-row {operation} must reject");
        }
    }
    let count = conn
        .query("select count(*) from notes", ())
        .await?
        .next()
        .await?
        .unwrap()
        .get::<i64>(0)?;
    assert_eq!(count, 2);
    Ok(())
}

#[tokio::test]
async fn native_mixed_writes_authorize_removals_from_original_visibility(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
record Note {
    key Id.Uuid @id
    body String
    @allow(query) { body != "hidden" }
    @allow(insert, update, delete) { True }
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(
        &db.context,
        r#"
transaction ChangeAndDelete($key: Note.key, $body: String) {
    update changed: note {
        @where { key == $key }
        body = $body
        key
    }
    delete removed: note {
        @where { key == $key }
        key
    }
}
"#,
        false,
    )?;
    let id = "01900000-0000-7000-8000-000000000001";
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let sessions = ConnectedSessions::from([("reader".into(), SyncSession::new())]);
    for (initial, intermediate, expected) in
        [("hidden", "visible", false), ("visible", "hidden", true)]
    {
        conn.execute(
            "insert into notes (key, body) values (?, ?)",
            libsql::params![id, initial],
        )
        .await?;
        let mut result = query::run_sync(
            &conn,
            &manifest,
            &only_query(&manifest).id,
            json!({"key": id, "body": intermediate}),
            &session,
        )
        .await?;
        let messages = SyncServer::new(&db.context)
            .calculate_deltas(&conn, &mut result, &sessions, "main", None)
            .await?;
        assert_eq!(messages.len(), 1);
        assert_eq!(!messages[0].message.data.is_empty(), expected);
        if expected {
            assert_eq!(
                messages[0].message.data[0].headers,
                vec!["key", "_pyre_removed"]
            );
            assert_eq!(
                messages[0].message.data[0].rows,
                vec![vec![json!(id), json!(true)]]
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn run_insert_roundtrips_nested_zero_field_union() -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
type VoteHandState
   = HandLowered
   | HandRaised

type EventPayload
   = PlayerVoteHandStateChanged {
        authorParticipantId Participant.id
        voteId String
        state VoteHandState
     }

record Participant {
    id Id.Int @id
    @public
}

record Event {
    id Id.Int @id
    payload EventPayload
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(
        &db.context,
        r#"
insert CreateEvent($payload: EventPayload) {
    event {
        payload = $payload
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let payload = json!({
        "_type": "PlayerVoteHandStateChanged",
        "authorParticipantId": 1,
        "voteId": "vote-1",
        "state": { "_type": "HandRaised" }
    });

    let result = query::run(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({ "payload": payload.clone() }),
        &session,
    )
    .await?;

    assert_eq!(result.response["event"][0]["payload"], payload);
    Ok(())
}

#[tokio::test]
async fn run_query_accepts_uuid_record_id_parameter() -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
record ClocktowerGame {
    @public
    id Id.Uuid @id
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let id = "ab47fc00-f638-4ffd-8b08-4773181d6c3f";
    let manifest = manifest_for(
        &db.context,
        r#"
query ClocktowerGameKeystone($id: ClocktowerGame.id) {
    clocktowerGame {
        @where { id == $id }
        id
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let result = query::run(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({ "id": id }),
        &session,
    )
    .await?;

    assert!(result.response["clocktowerGame"].is_array());
    Ok(())
}

fn query_by_operation<'a>(manifest: &'a Manifest, operation: &str) -> &'a QueryManifest {
    manifest
        .queries
        .values()
        .find(|query| query.operation == operation)
        .expect("query should exist for operation")
}

fn query_by_input_type<'a>(
    manifest: &'a Manifest,
    input_name: &str,
    input_type: &str,
) -> &'a QueryManifest {
    manifest
        .queries
        .values()
        .find(|query| {
            query
                .input_schema
                .get(input_name)
                .is_some_and(|schema| schema.type_ == input_type)
        })
        .expect("query should have an input with the expected type")
}

fn query_by_input_names<'a>(manifest: &'a Manifest, names: &[&str]) -> &'a QueryManifest {
    manifest
        .queries
        .values()
        .find(|query| {
            query.input_schema.len() == names.len()
                && names
                    .iter()
                    .all(|name| query.input_schema.contains_key(*name))
        })
        .expect("query should have the expected input fields")
}

fn query_by_operation_and_input_names<'a>(
    manifest: &'a Manifest,
    operation: &str,
    names: &[&str],
) -> &'a QueryManifest {
    manifest
        .queries
        .values()
        .find(|query| {
            query.operation == operation
                && query.input_schema.len() == names.len()
                && names
                    .iter()
                    .all(|name| query.input_schema.contains_key(*name))
        })
        .expect("query should have the expected operation and inputs")
}

fn query_by_input_signature<'a>(
    manifest: &'a Manifest,
    names: &[&str],
    typed_name: &str,
    typed_value: &str,
) -> &'a QueryManifest {
    manifest
        .queries
        .values()
        .find(|query| {
            query.input_schema.len() == names.len()
                && query
                    .input_schema
                    .get(typed_name)
                    .is_some_and(|schema| schema.type_ == typed_value)
                && names
                    .iter()
                    .all(|name| query.input_schema.contains_key(*name))
        })
        .expect("query should have the expected typed input fields")
}

fn query_by_nullable_input<'a>(
    manifest: &'a Manifest,
    name: &str,
    type_: &str,
    nullable: bool,
) -> &'a QueryManifest {
    manifest
        .queries
        .values()
        .find(|query| {
            query.input_schema.len() == 1
                && query
                    .input_schema
                    .get(name)
                    .is_some_and(|schema| schema.type_ == type_ && schema.nullable == nullable)
        })
        .expect("query should have the expected nullable input")
}

#[tokio::test]
async fn generated_manifest_distinguishes_bool_from_unit_enum(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
type Status
    = Running
    | Stopped

record Game {
    @public
    id Id.Int @id
    isAdmin Bool
    status Status
}
"#,
    )
    .await?;
    let manifest = manifest_for(
        &db.context,
        r#"
insert CreateGame($isAdmin: Bool, $status: Status) {
    game {
        isAdmin = $isAdmin
        status = $status
    }
}
"#,
        false,
    )?;
    let query = only_query(&manifest);
    assert!(!query.input_schema["isAdmin"].is_enum);
    assert!(query.input_schema["isAdmin"].enum_variants.is_empty());
    assert!(query.input_schema["status"].is_enum);
    assert_eq!(
        query.input_schema["status"].enum_variants,
        vec!["Running", "Stopped"]
    );

    Ok(())
}

fn generated_rust_server(
    context: &pyre::typecheck::Context,
    query_source: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let query_list = pyre::parser::parse_query("query.pyre", query_source).map_err(|error| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{error:?}"))
    })?;
    let mut files = Vec::new();
    pyre::generate::server::rust::generate_queries(
        context,
        &query_list,
        Path::new("rust"),
        &mut files,
    );

    files
        .into_iter()
        .find(|file| file.path == Path::new("rust/server.rs"))
        .map(|file| file.contents)
        .ok_or_else(|| "generated Rust server file is missing".into())
}

#[test]
fn generated_rust_boxes_inline_enum_cycles() {
    let mut schema = ast::Schema::default();
    parser::run(
        "schema.pyre",
        r#"
@syncable(false)
type Predicate
    = Alive
    | Self
    | Not { predicate Predicate }
    | Maybe { next Predicate? }
    | Old @retired
type Expression = Literal | At { moment HistoricalMoment }
type HistoricalMoment = BeforeOccurrence { expression Json<Expression> }
type Rule = Body { rules List<Rule>, indexed Dict<Rule>, condition Predicate }
"#,
        &mut schema,
    )
    .expect("schema parses");
    let database = ast::Database {
        schemas: vec![schema],
    };
    let context = typecheck::check_schema(&database).expect("schema typechecks");
    let mut files = vec![];
    let rust = Path::new("rust");
    pyre::generate::server::rust::generate_queries(
        &context,
        &ast::QueryList { queries: vec![] },
        rust,
        &mut files,
    );
    pyre::generate::server::rust::generate_schema(&context, &database, rust, &mut files);
    let generated = |path: &str| {
        &files
            .iter()
            .find(|file| file.path == rust.join(path))
            .unwrap()
            .contents
    };
    let server = generated("server.rs");
    for expected in [
        "#[serde(rename = \"Self\")]\n    Self_,",
        "predicate: Box<Predicate>",
        "next: Option<Box<Predicate>>",
        "predicate: Box<_PyreWrite_Predicate>",
        "moment: HistoricalMoment",
        "expression: Box<Expression>",
        "rules: Vec<Rule>",
        "indexed: std::collections::HashMap<String, Rule>",
        "condition: Predicate",
    ] {
        assert!(server.contains(expected), "missing {expected}:\n{server}");
    }
    let seed = generated("seed.rs");
    for expected in [
        "#[serde(rename = \"Self\")]\n    Self_,",
        "predicate: Box<SeedPredicate>",
        "next: SeedField<Box<SeedPredicate>>",
        "expression: Box<SeedExpression>",
        "rules: Vec<SeedRule>",
    ] {
        assert!(seed.contains(expected), "missing {expected}:\n{seed}");
    }
}

#[test]
fn generated_rust_preserves_nested_identity_types() {
    let mut schema = ast::Schema::default();
    parser::run("schema.pyre", r#"
@syncable(false)
type Origin
    = Owned { ownerEntityId Entity.id, portraitAssetId Entity.id?, active Json<List<Entity.id>>, byName Json<Dict<Entity.id?>>, legacy Legacy.id }

record Entity {
    @public
    id Id.Uuid @id
    origin Origin
    active Json<List<Entity.id>>
}
record Legacy {
    @public
    id Id.Int @id
}
"#, &mut schema).expect("schema parses");
    let database = ast::Database {
        schemas: vec![schema],
    };
    let context = typecheck::check_schema(&database).expect("schema typechecks");
    let mut queries = ast::QueryList { queries: vec![] };
    pyre::generated_queries::append_generated_crud_queries(&mut queries, &context);
    typecheck::check_queries(&queries, &context).expect("CRUD typechecks");
    let mut files = vec![];
    pyre::generate::server::rust::generate_queries(
        &context,
        &queries,
        Path::new("rust"),
        &mut files,
    );
    pyre::generate::server::rust::generate_schema(
        &context,
        &database,
        Path::new("rust"),
        &mut files,
    );
    let server = &files
        .iter()
        .find(|file| file.path == Path::new("rust/server.rs"))
        .unwrap()
        .contents;
    for expected in [
        "owner_entity_id: String",
        "portrait_asset_id: Option<String>",
        "active: Vec<String>",
        "by_name: std::collections::HashMap<String, Option<String>>",
        "legacy: i64",
        "pub active: Vec<String>",
    ] {
        assert!(server.contains(expected), "missing {expected}:\n{server}");
    }
    let seed = &files
        .iter()
        .find(|file| file.path == Path::new("rust/seed.rs"))
        .unwrap()
        .contents;
    assert!(seed.contains("owner_entity_id: String"));
    assert!(seed.contains("active: Vec<String>"));
    let source = "update Save($active: Json<List<Entity.id>>) { entity { active = $active } }";
    let explicit_queries = parser::parse_query("query.pyre", source).unwrap();
    typecheck::check_queries(&explicit_queries, &context).expect("explicit references typecheck");
    let wrong_kind =
        parser::parse_query("query.pyre", &source.replace("Entity.id", "Legacy.id")).unwrap();
    assert!(typecheck::check_queries(&wrong_kind, &context).is_err());
    let explicit = generated_rust_server(&context, source).unwrap();
    assert!(explicit.contains("pub active: Vec<String>"));
    assert_eq!(
        typecheck::resolve_query_param_type(&context, "Json<Dict<Entity.id?>>"),
        "Json<Dict<Id.Uuid<Entity>?>>"
    );
}

#[test]
fn unresolved_nested_references_report_source_diagnostics() {
    for reference in ["Missing.id", "Entity.missing", "Entity.title"] {
        for declaration in [
            format!("type Origin = Owned {{ owner Json<List<{reference}>> }}"),
            format!(
                "record Holder {{\n @public\n id Id.Uuid @id\n owner Json<Dict<{reference}?>>\n }}"
            ),
        ] {
            let source = format!(
                "record Entity {{\n @public\n id Id.Uuid @id\n title String\n }}\n{declaration}"
            );
            let mut schema = ast::Schema::default();
            parser::run("schema.pyre", &source, &mut schema).unwrap();
            let errors = typecheck::check_schema(&ast::Database {
                schemas: vec![schema],
            })
            .expect_err("invalid nested references must fail schema checking");
            let error = errors
                .iter()
                .find(|error| {
                    matches!(
                        error.error_type,
                        pyre::error::ErrorType::ForeignKeyToUnknownTable { .. }
                            | pyre::error::ErrorType::ForeignKeyToUnknownField { .. }
                            | pyre::error::ErrorType::ForeignKeyToNonIdField { .. }
                    )
                })
                .expect("reference diagnostic");
            assert!(!error.locations[0].primary.is_empty());
            let rendered = pyre::error::format_error(&source, error, false);
            assert!(rendered.contains("schema.pyre"), "{rendered}");
            assert!(
                rendered.contains(reference.split('.').next().unwrap()),
                "{rendered}"
            );
        }
    }

    let mut schema = ast::Schema::default();
    parser::run(
        "schema.pyre",
        "record Entity {\n @public\n id Id.Uuid @id\n }",
        &mut schema,
    )
    .unwrap();
    let context = typecheck::check_schema(&ast::Database {
        schemas: vec![schema],
    })
    .unwrap();
    for reference in ["Missing.id", "Entity.missing"] {
        let source = format!("query Bad($ids: Json<List<{reference}>>) {{ entity {{ id }} }}");
        let queries = parser::parse_query("query.pyre", &source).unwrap();
        let errors = typecheck::check_queries(&queries, &context)
            .err()
            .expect("invalid query reference");
        let error = errors
            .iter()
            .find(|error| {
                matches!(
                    error.error_type,
                    pyre::error::ErrorType::ForeignKeyToUnknownTable { .. }
                        | pyre::error::ErrorType::ForeignKeyToUnknownField { .. }
                )
            })
            .expect("query reference diagnostic");
        assert!(!error.locations[0].primary.is_empty());
    }
}

#[test]
fn generated_rust_crud_omits_immutable_update_input_but_returns_field() {
    let mut schema = ast::Schema::default();
    parser::run(
        "schema.pyre",
        r#"
@syncable(false)
record Document {
    @public
    id      Int @id
    ownerId Int @immutable
    title   String
}
"#,
        &mut schema,
    )
    .expect("schema parses");
    let context = typecheck::check_schema(&ast::Database {
        schemas: vec![schema],
    })
    .expect("schema typechecks");
    let mut query_list = ast::QueryList { queries: vec![] };
    pyre::generated_queries::append_generated_crud_queries(&mut query_list, &context);
    typecheck::check_queries(&query_list, &context).expect("CRUD typechecks");
    let mut files = Vec::new();
    pyre::generate::server::rust::generate_queries(
        &context,
        &query_list,
        Path::new("rust"),
        &mut files,
    );
    let generated = files
        .into_iter()
        .find(|file| file.path == Path::new("rust/server.rs"))
        .expect("generated Rust server")
        .contents;
    let create = generated
        .split("pub mod document_create {")
        .nth(1)
        .and_then(|rest| rest.split("pub type DocumentCreateInput").next())
        .expect("document_create module");
    let update = generated
        .split("pub mod document_update {")
        .nth(1)
        .and_then(|rest| rest.split("pub type DocumentUpdateInput").next())
        .expect("document_update module");
    let update_input = update
        .split("impl Input")
        .next()
        .expect("update Input struct");

    assert!(create.contains("#[serde(rename = \"ownerId\")]"));
    assert!(create.contains("pub owner_id: i64"));
    assert!(!update_input.contains("owner_id"));
    assert!(update.contains("pub owner_id: i64"));
    assert!(generated.contains("pub type DocumentCreateOutput = document_create::Output;"));
    assert!(generated.contains("pub type DocumentUpdateOutput = document_update::Output;"));
}

fn compile_and_run_generated_rust(
    server: &str,
    responses: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let src_dir = temp_dir.path().join("src");
    fs::create_dir(&src_dir)?;
    fs::write(
        temp_dir.path().join("Cargo.toml"),
        r#"
[package]
name = "pyre-generated-rust-test"
version = "0.0.0"
edition = "2021"

[dependencies]
serde = { version = "1.0.203", features = ["derive"] }
serde_json = "1.0.117"
serde_path_to_error = "0.1.20"
"#,
    )?;
    fs::write(src_dir.join("server.rs"), server)?;
    fs::write(
        src_dir.join("main.rs"),
        r#"
mod server;

fn main() {
    use std::convert::TryFrom;

    let game_running = server::create_clocktower_game::Input {
        status: server::ClocktowerGameStatus::ClocktowerRunning,
    };
    assert_eq!(
        game_running.into_json(),
        serde_json::json!({ "status": { "_type": "ClocktowerRunning" } })
    );
    let game_stopped = server::create_clocktower_game::Input {
        status: server::ClocktowerGameStatus::ClocktowerStopped,
    };
    assert_eq!(
        game_stopped.into_json(),
        serde_json::json!({ "status": { "_type": "ClocktowerStopped" } })
    );
    let participant_approved = server::create_clocktower_participant::Input {
        status: server::ClocktowerParticipantStatus::ClocktowerParticipantApproved,
    };
    assert_eq!(
        participant_approved.into_json(),
        serde_json::json!({ "status": { "_type": "ClocktowerParticipantApproved" } })
    );
    let participant_rejected = server::create_clocktower_participant::Input {
        status: server::ClocktowerParticipantStatus::ClocktowerParticipantRejected,
    };
    assert_eq!(
        participant_rejected.into_json(),
        serde_json::json!({ "status": { "_type": "ClocktowerParticipantRejected" } })
    );
    let scene_hidden = server::create_scene::Input {
        visibility: server::Visibility::Hidden,
    };
    assert_eq!(
        scene_hidden.into_json(),
        serde_json::json!({ "visibility": { "_type": "Hidden" } })
    );
    let scene_users = server::create_scene::Input {
        visibility: server::Visibility::Users { user_id: 7 },
    };
    assert_eq!(
        scene_users.into_json(),
        serde_json::json!({ "visibility": { "_type": "Users", "userId": 7 } })
    );
    let task_create = server::create_task::Input {
        action: server::Action::Create { title: "draft".to_string() },
    };
    assert_eq!(
        task_create.into_json(),
        serde_json::json!({ "action": { "_type": "Create", "title": "draft" } })
    );
    let task_delete = server::create_task::Input {
        action: server::Action::Delete { id: 7 },
    };
    assert_eq!(
        task_delete.into_json(),
        serde_json::json!({ "action": { "_type": "Delete", "id": 7 } })
    );
    let message = server::create_message::Input {
        envelope: server::Envelope::Wrapped {
            detail: server::Detail::Note { message: None },
        },
    };
    assert_eq!(
        message.into_json(),
        serde_json::json!({
            "envelope": { "_type": "Wrapped", "detail": { "_type": "Note", "message": null } }
        })
    );
    let archive = server::create_archive::Input {
        actions: vec![
            server::Action::Create { title: "first".to_string() },
            server::Action::Delete { id: 3 },
        ],
        actions_by_name: std::collections::HashMap::from([
            ("draft".to_string(), server::Action::Create { title: "second".to_string() }),
            ("removed".to_string(), server::Action::Delete { id: 4 }),
        ]),
    };
    assert_eq!(
        archive.into_json(),
        serde_json::json!({
            "actions": [
                { "_type": "Create", "title": "first" },
                { "_type": "Delete", "id": 3 }
            ],
            "actionsByName": {
                "draft": { "_type": "Create", "title": "second" },
                "removed": { "_type": "Delete", "id": 4 }
            }
        })
    );
    let update_task = server::update_task::Input {
        id: 1,
        action: server::Action::Delete { id: 9 },
    };
    assert_eq!(
        update_task.into_json(),
        serde_json::json!({ "id": 1, "action": { "_type": "Delete", "id": 9 } })
    );
    let delete_task = server::delete_task::Input { id: 2 };
    assert_eq!(delete_task.into_json(), serde_json::json!({ "id": 2 }));
    let event_seconds = server::create_event::Input {
        starts_at: server::DateTime::UnixSeconds(123),
    };
    assert_eq!(event_seconds.into_json(), serde_json::json!({ "startsAt": 123 }));
    let event_text = server::create_event::Input {
        starts_at: server::DateTime::Text("2026-01-02T03:04:05Z".to_string()),
    };
    assert_eq!(
        event_text.into_json(),
        serde_json::json!({ "startsAt": "2026-01-02T03:04:05Z" })
    );
    let uuid_game = server::get_uuid_game::Input {
        id: "00000000-0000-0000-0000-000000000001".to_string(),
    };
    assert_eq!(
        uuid_game.into_json(),
        serde_json::json!({ "id": "00000000-0000-0000-0000-000000000001" })
    );
    let delete_game = server::delete_clocktower_game::Input { game_id: 2 };
    assert_eq!(delete_game.into_json(), serde_json::json!({ "gameId": 2 }));
    let nullable_game = server::create_nullable_game::Input {
        status: Some(server::ClocktowerGameStatus::ClocktowerRunning),
    };
    assert_eq!(
        nullable_game.into_json(),
        serde_json::json!({ "status": { "_type": "ClocktowerRunning" } })
    );
    let nullable_game = server::create_nullable_game::Input { status: None };
    assert_eq!(nullable_game.into_json(), serde_json::json!({ "status": null }));
    let update_game = server::update_clocktower_game::Input {
        id: 1,
        status: server::ClocktowerGameStatus::ClocktowerStopped,
    };
    assert_eq!(
        update_game.into_json(),
        serde_json::json!({ "id": 1, "status": { "_type": "ClocktowerStopped" } })
    );
    let replace_task: server::ReplaceTaskInput = server::replace_task::Input {
        id: 1,
        action: server::Action::Create { title: "replacement".to_string() },
    };
    assert_eq!(
        replace_task.into_json(),
        serde_json::json!({
            "id": 1,
            "action": { "_type": "Create", "title": "replacement" }
        })
    );
    assert_eq!(server::query_ids::REPLACE_TASK, server::replace_task::ID);

    let responses: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
        &std::fs::read_to_string(std::env::args().nth(1).expect("response path"))
            .expect("read responses"),
    )
    .expect("parse responses");
    let response = |name| responses.get(name).cloned().expect("named response");
    let game_running = server::create_clocktower_game::Output::try_from(response("game_running"))
        .expect("generated running game output decodes");
    assert!(matches!(
        &game_running.clocktower_game[0].status,
        server::ClocktowerGameStatus::ClocktowerRunning
    ));
    let game_stopped = server::create_clocktower_game::Output::try_from(response("game_stopped"))
        .expect("generated stopped game output decodes");
    assert!(matches!(
        &game_stopped.clocktower_game[0].status,
        server::ClocktowerGameStatus::ClocktowerStopped
    ));
    let participant_approved =
        server::create_clocktower_participant::Output::try_from(response("participant_approved"))
            .expect("generated approved participant output decodes");
    assert!(matches!(
        &participant_approved.clocktower_participant[0].status,
        server::ClocktowerParticipantStatus::ClocktowerParticipantApproved
    ));
    let participant_rejected =
        server::create_clocktower_participant::Output::try_from(response("participant_rejected"))
            .expect("generated rejected participant output decodes");
    assert!(matches!(
        &participant_rejected.clocktower_participant[0].status,
        server::ClocktowerParticipantStatus::ClocktowerParticipantRejected
    ));
    let scene_hidden = server::create_scene::Output::try_from(response("scene_hidden"))
        .expect("generated hidden scene output decodes");
    assert!(matches!(
        &scene_hidden.scene[0].visibility,
        server::Visibility::Hidden
    ));
    let scene_users = server::create_scene::Output::try_from(response("scene_users"))
        .expect("generated users scene output decodes");
    match &scene_users.scene[0].visibility {
        server::Visibility::Users { user_id } => assert_eq!(*user_id, 7),
        _ => panic!("generated users scene output decoded the wrong variant"),
    }
    let task_create = server::create_task::Output::try_from(response("task_create"))
        .expect("generated create task output decodes");
    match &task_create.task[0].action {
        server::Action::Create { title } => assert_eq!(title, "draft"),
        _ => panic!("generated create task output decoded the wrong variant"),
    }
    let task_delete = server::create_task::Output::try_from(response("task_delete"))
        .expect("generated delete task output decodes");
    match &task_delete.task[0].action {
        server::Action::Delete { id } => assert_eq!(*id, 7),
        _ => panic!("generated delete task output decoded the wrong variant"),
    }
    let message = server::create_message::Output::try_from(response("message_null"))
        .expect("generated message output decodes");
    match &message.message[0].envelope {
        server::Envelope::Wrapped {
            detail: server::Detail::Note { message },
        } => assert_eq!(message, &None),
        _ => panic!("generated message output decoded the wrong nested variant"),
    }
    let archive = server::create_archive::Output::try_from(response("archive"))
        .expect("generated archive output decodes");
    assert!(matches!(
        &archive.archive[0].actions[..],
        [server::Action::Create { title }, server::Action::Delete { id: 3 }] if title == "first"
    ));
    match &archive.archive[0].actions_by_name["draft"] {
        server::Action::Create { title } => assert_eq!(title, "second"),
        _ => panic!("generated archive dictionary decoded the wrong variant"),
    }
    let updated_task = server::update_task::Output::try_from(response("task_updated"))
        .expect("generated updated task output decodes");
    assert!(matches!(
        &updated_task.task[0].action,
        server::Action::Delete { id: 9 }
    ));
    let deleted_task = server::delete_task::Output::try_from(response("task_deleted"))
        .expect("generated deleted task output decodes");
    assert!(matches!(
        &deleted_task.task[0].action,
        server::Action::Delete { id: 7 }
    ));
    let listed_games = server::list_clocktower_games::Output::try_from(response("games_listed"))
        .expect("generated game query output decodes");
    assert!(matches!(
        &listed_games.clocktower_game[..],
        [
            server::list_clocktower_games::ClocktowerGame { status: server::ClocktowerGameStatus::ClocktowerRunning },
            server::list_clocktower_games::ClocktowerGame { status: server::ClocktowerGameStatus::ClocktowerStopped },
            server::list_clocktower_games::ClocktowerGame { status: server::ClocktowerGameStatus::ClocktowerRunning }
        ]
    ));
    let updated_game = server::update_clocktower_game::Output::try_from(response("game_updated"))
        .expect("generated unit enum update output decodes");
    assert!(matches!(
        &updated_game.clocktower_game[0].status,
        server::ClocktowerGameStatus::ClocktowerStopped
    ));
    let event = server::create_event::Output::try_from(response("event_seconds"))
        .expect("generated event output decodes");
    assert!(matches!(
        &event.event[0].starts_at,
        server::DateTime::UnixSeconds(123)
    ));
    let uuid_game = server::get_uuid_game::Output::try_from(response("uuid_game"))
        .expect("generated UUID game output decodes");
    assert_eq!(uuid_game.uuid_game[0].id, "00000000-0000-0000-0000-000000000001");
    let event_text = server::create_event::Output::try_from(response("event_text"))
        .expect("generated text event output decodes");
    assert!(matches!(
        &event_text.event[0].starts_at,
        server::DateTime::UnixSeconds(1767323045)
    ));
    let deleted_game = server::delete_clocktower_game::Output::try_from(response("game_deleted"))
        .expect("generated unit enum delete output decodes");
    assert!(matches!(
        &deleted_game.clocktower_game[0].status,
        server::ClocktowerGameStatus::ClocktowerStopped
    ));
    let nullable_game = server::create_nullable_game::Output::try_from(response("nullable_game_running"))
        .expect("generated nullable unit enum output decodes");
    assert!(matches!(
        &nullable_game.nullable_game[0].status,
        Some(server::ClocktowerGameStatus::ClocktowerRunning)
    ));
    let nullable_game = server::create_nullable_game::Output::try_from(response("nullable_game_null"))
        .expect("generated null unit enum output decodes");
    assert!(nullable_game.nullable_game[0].status.is_none());
    let replaced: server::ReplaceTaskOutput =
        server::replace_task::Output::try_from(response("task_replaced"))
            .expect("generated transaction output decodes");
    assert!(matches!(
        &replaced.changed_task[0].action,
        server::Action::Create { title } if title == "replacement"
    ));
    assert!(matches!(
        &replaced.created_task[0].action,
        server::Action::Create { title } if title == "replacement"
    ));
    assert!(matches!(
        &replaced.removed_task[0].action,
        server::Action::Create { title } if title == "replacement"
    ));
}
"#,
    )?;
    fs::write(
        temp_dir.path().join("responses.json"),
        serde_json::to_string(responses)?,
    )?;

    let output = Command::new("cargo")
        .args(["run", "--offline", "--quiet", "--manifest-path"])
        .arg(temp_dir.path().join("Cargo.toml"))
        .arg("--")
        .arg(temp_dir.path().join("responses.json"))
        .output()?;
    if output.status.success() {
        return Ok(());
    }

    Err(std::io::Error::other(format!(
        "generated Rust client failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    ))
    .into())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "_type")]
enum ClocktowerGameStatus {
    ClocktowerRunning,
    ClocktowerStopped,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "_type")]
enum ClocktowerParticipantStatus {
    ClocktowerParticipantApproved,
    ClocktowerParticipantRejected,
}

#[derive(Serialize)]
struct ClocktowerGameCreateInput {
    status: ClocktowerGameStatus,
}

#[derive(Serialize)]
struct ClocktowerParticipantCreateInput {
    status: ClocktowerParticipantStatus,
}

#[derive(Deserialize)]
struct ClocktowerGame {
    status: ClocktowerGameStatus,
}

#[derive(Deserialize)]
struct ClocktowerParticipant {
    status: ClocktowerParticipantStatus,
}

#[derive(Deserialize)]
struct ClocktowerGameCreateOutput {
    #[serde(rename = "clocktowerGame")]
    clocktower_game: Vec<ClocktowerGame>,
}

#[derive(Deserialize)]
struct ClocktowerParticipantCreateOutput {
    #[serde(rename = "clocktowerParticipant")]
    clocktower_participant: Vec<ClocktowerParticipant>,
}

#[tokio::test]
async fn run_mutations_roundtrip_tagged_union_variants() -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
type ClocktowerGameStatus
    = ClocktowerRunning
    | ClocktowerStopped

type ClocktowerParticipantStatus
    = ClocktowerParticipantApproved
    | ClocktowerParticipantRejected

type Visibility
    = Hidden
    | Users { userId Int }

type Action
    = Create { title String }
    | Delete { id Int }

type Detail
    = Note { message String? }

type Envelope
    = Wrapped { detail Detail }

record ClocktowerGame {
    @public
    id Id.Int @id
    status ClocktowerGameStatus
}

record ClocktowerParticipant {
    @public
    id Id.Int @id
    status ClocktowerParticipantStatus
}

record Scene {
    @public
    id Id.Int @id
    visibility Visibility
}

record Task {
    @public
    id Id.Int @id
    action Action
}

record Message {
    @public
    id Id.Int @id
    envelope Envelope
}

record Archive {
    @public
    id Id.Int @id
    actions Json<List<Action>>
    actionsByName Json<Dict<Action>>
}

record Event {
    @public
    id Id.Int @id
    startsAt DateTime
}

record UuidGame {
    @public
    id Id.Uuid @id
}

record NullableGame {
    @public
    id Id.Int @id
    status ClocktowerGameStatus?
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let query_source = r#"
insert CreateClocktowerGame($status: ClocktowerGameStatus) {
    clocktowerGame {
        status = $status
    }
}

insert CreateClocktowerParticipant($status: ClocktowerParticipantStatus) {
    clocktowerParticipant {
        status = $status
    }
}

query ListClocktowerGames {
    clocktowerGame {
        status
    }
}

update UpdateClocktowerGame($id: ClocktowerGame.id, $status: ClocktowerGameStatus) {
    clocktowerGame {
        @where { id == $id }
        status = $status
    }
}

insert CreateScene($visibility: Visibility) {
    scene {
        visibility = $visibility
    }
}

insert CreateTask($action: Action) {
    task {
        action = $action
    }
}

insert CreateMessage($envelope: Envelope) {
    message {
        envelope = $envelope
    }
}

insert CreateArchive($actions: Json<List<Action>>, $actionsByName: Json<Dict<Action>>) {
    archive {
        actions = $actions
        actionsByName = $actionsByName
    }
}

update UpdateTask($id: Task.id, $action: Action) {
    task {
        @where { id == $id }
        action = $action
    }
}

delete DeleteTask($id: Task.id) {
    task {
        @where { id == $id }
        action
    }
}

insert CreateEvent($startsAt: DateTime) {
    event {
        startsAt = $startsAt
    }
}

query GetUuidGame($id: UuidGame.id) {
    uuidGame {
        @where { id == $id }
        id
    }
}

delete DeleteClocktowerGame($gameId: ClocktowerGame.id) {
    clocktowerGame {
        @where { id == $gameId }
        status
    }
}

insert CreateNullableGame($status: ClocktowerGameStatus?) {
    nullableGame {
        status = $status
    }
}

transaction ReplaceTask($id: Task.id, $action: Action) {
    update changedTask: task {
        @where { id == $id }
        action = $action
        id
    }
    insert createdTask: task {
        action = $action
        id
    }
    delete removedTask: task {
        @where { id == $id }
        id
        action
    }
}
"#;
    let manifest = manifest_for(&db.context, query_source, false)?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let mut responses = serde_json::Map::new();

    for (name, status, tag) in [
        (
            "game_running",
            ClocktowerGameStatus::ClocktowerRunning,
            "ClocktowerRunning",
        ),
        (
            "game_stopped",
            ClocktowerGameStatus::ClocktowerStopped,
            "ClocktowerStopped",
        ),
    ] {
        let input = serde_json::to_value(ClocktowerGameCreateInput {
            status: status.clone(),
        })?;
        assert_eq!(input["status"]["_type"], json!(tag));
        let result = query::run(
            &conn,
            &manifest,
            &query_by_nullable_input(&manifest, "status", "ClocktowerGameStatus", false).id,
            input,
            &session,
        )
        .await?;
        let output: ClocktowerGameCreateOutput = serde_json::from_value(result.response.clone())?;
        assert_eq!(output.clocktower_game[0].status, status);
        responses.insert(name.to_string(), result.response);
    }

    let mut rows = conn
        .query("select status from clocktowerGames order by id", ())
        .await?;
    let mut stored_game_statuses = Vec::new();
    while let Some(row) = rows.next().await? {
        stored_game_statuses.push(row.get::<String>(0)?);
    }
    assert_eq!(
        stored_game_statuses,
        vec!["ClocktowerRunning", "ClocktowerStopped"]
    );

    for invalid_status in [
        json!({}),
        json!({ "_type": 1 }),
        json!({ "_type": "Unknown" }),
    ] {
        assert!(
            query::run(
                &conn,
                &manifest,
                &query_by_nullable_input(&manifest, "status", "ClocktowerGameStatus", false).id,
                json!({ "status": invalid_status }),
                &session,
            )
            .await
            .is_err(),
            "invalid enum input should be rejected"
        );
    }

    let legacy_result = query::run(
        &conn,
        &manifest,
        &query_by_nullable_input(&manifest, "status", "ClocktowerGameStatus", false).id,
        json!({ "status": "ClocktowerRunning" }),
        &session,
    )
    .await?;
    assert_eq!(
        legacy_result.response["clocktowerGame"][0]["status"],
        json!({ "_type": "ClocktowerRunning" })
    );

    let result = query::run(
        &conn,
        &manifest,
        &query_by_input_names(&manifest, &[]).id,
        json!({}),
        &session,
    )
    .await?;
    let listed_game_response = result.response;

    let result = query::run(
        &conn,
        &manifest,
        &query_by_input_signature(
            &manifest,
            &["id", "status"],
            "status",
            "ClocktowerGameStatus",
        )
        .id,
        json!({ "id": 1, "status": { "_type": "ClocktowerStopped" } }),
        &session,
    )
    .await?;
    let updated_game_response = result.response;

    for (name, status, tag) in [
        (
            "participant_approved",
            ClocktowerParticipantStatus::ClocktowerParticipantApproved,
            "ClocktowerParticipantApproved",
        ),
        (
            "participant_rejected",
            ClocktowerParticipantStatus::ClocktowerParticipantRejected,
            "ClocktowerParticipantRejected",
        ),
    ] {
        let input = serde_json::to_value(ClocktowerParticipantCreateInput {
            status: status.clone(),
        })?;
        assert_eq!(input["status"]["_type"], json!(tag));
        let result = query::run(
            &conn,
            &manifest,
            &query_by_input_type(&manifest, "status", "ClocktowerParticipantStatus").id,
            input,
            &session,
        )
        .await?;
        let output: ClocktowerParticipantCreateOutput =
            serde_json::from_value(result.response.clone())?;
        assert_eq!(output.clocktower_participant[0].status, status);
        responses.insert(name.to_string(), result.response);
    }

    let mut rows = conn
        .query("select status from clocktowerParticipants order by id", ())
        .await?;
    let mut stored_statuses = Vec::new();
    while let Some(row) = rows.next().await? {
        stored_statuses.push(row.get::<String>(0)?);
    }
    assert_eq!(
        stored_statuses,
        vec![
            "ClocktowerParticipantApproved",
            "ClocktowerParticipantRejected"
        ]
    );

    for (name, visibility) in [
        ("scene_hidden", json!({ "_type": "Hidden" })),
        ("scene_users", json!({ "_type": "Users", "userId": 7 })),
    ] {
        let result = query::run(
            &conn,
            &manifest,
            &query_by_input_type(&manifest, "visibility", "Visibility").id,
            json!({ "visibility": visibility.clone() }),
            &session,
        )
        .await?;
        assert_eq!(result.response["scene"][0]["visibility"], visibility);
        responses.insert(name.to_string(), result.response);
    }

    for (name, action) in [
        (
            "task_create",
            json!({ "_type": "Create", "title": "draft" }),
        ),
        ("task_delete", json!({ "_type": "Delete", "id": 7 })),
    ] {
        let result = query::run(
            &conn,
            &manifest,
            &query_by_input_names(&manifest, &["action"]).id,
            json!({ "action": action.clone() }),
            &session,
        )
        .await?;
        assert_eq!(result.response["task"][0]["action"], action);
        responses.insert(name.to_string(), result.response);
    }

    let envelope = json!({
        "_type": "Wrapped",
        "detail": { "_type": "Note", "message": null }
    });
    let result = query::run(
        &conn,
        &manifest,
        &query_by_input_type(&manifest, "envelope", "Envelope").id,
        json!({ "envelope": envelope.clone() }),
        &session,
    )
    .await?;
    assert_eq!(result.response["message"][0]["envelope"], envelope);
    responses.insert("message_null".to_string(), result.response);

    let result = query::run(
        &conn,
        &manifest,
        &query_by_input_type(&manifest, "startsAt", "DateTime").id,
        json!({ "startsAt": "2026-01-02T03:04:05Z" }),
        &session,
    )
    .await?;
    responses.insert("event_text".to_string(), result.response);

    let actions = json!([
        { "_type": "Create", "title": "first" },
        { "_type": "Delete", "id": 3 }
    ]);
    let actions_by_name = json!({
        "draft": { "_type": "Create", "title": "second" },
        "removed": { "_type": "Delete", "id": 4 }
    });
    let result = query::run(
        &conn,
        &manifest,
        &query_by_input_type(&manifest, "actions", "Json<List<Action>>").id,
        json!({ "actions": actions.clone(), "actionsByName": actions_by_name.clone() }),
        &session,
    )
    .await?;
    assert_eq!(result.response["archive"][0]["actions"], actions);
    assert_eq!(
        result.response["archive"][0]["actionsByName"],
        actions_by_name
    );
    responses.insert("archive".to_string(), result.response);

    let result = query::run(
        &conn,
        &manifest,
        &query_by_input_names(&manifest, &["gameId"]).id,
        json!({ "gameId": 2 }),
        &session,
    )
    .await?;
    responses.insert("game_deleted".to_string(), result.response);

    for (name, status) in [
        (
            "nullable_game_running",
            json!({ "_type": "ClocktowerRunning" }),
        ),
        ("nullable_game_null", serde_json::Value::Null),
    ] {
        let result = query::run(
            &conn,
            &manifest,
            &query_by_nullable_input(&manifest, "status", "ClocktowerGameStatus", true).id,
            json!({ "status": status }),
            &session,
        )
        .await?;
        responses.insert(name.to_string(), result.response);
    }

    let updated_action = json!({ "_type": "Delete", "id": 9 });
    let result = query::run(
        &conn,
        &manifest,
        &query_by_operation_and_input_names(&manifest, "update", &["id", "action"]).id,
        json!({ "id": 1, "action": updated_action.clone() }),
        &session,
    )
    .await?;
    assert_eq!(result.response["task"][0]["action"], updated_action);
    responses.insert("task_updated".to_string(), result.response);

    let result = query::run(
        &conn,
        &manifest,
        &query_by_input_signature(&manifest, &["id"], "id", "Id.Int<Task>").id,
        json!({ "id": 2 }),
        &session,
    )
    .await?;
    assert_eq!(
        result.response["task"][0]["action"],
        json!({ "_type": "Delete", "id": 7 })
    );
    responses.insert("task_deleted".to_string(), result.response);

    responses.insert("games_listed".to_string(), listed_game_response);
    responses.insert("game_updated".to_string(), updated_game_response);

    let result = query::run(
        &conn,
        &manifest,
        &query_by_input_type(&manifest, "startsAt", "DateTime").id,
        json!({ "startsAt": 123 }),
        &session,
    )
    .await?;
    responses.insert("event_seconds".to_string(), result.response);

    let uuid = "00000000-0000-0000-0000-000000000001";
    conn.execute(
        "insert into uuidGames (id) values (?)",
        libsql::params![uuid],
    )
    .await?;
    let result = query::run(
        &conn,
        &manifest,
        &query_by_input_type(&manifest, "id", "Id.Uuid<UuidGame>").id,
        json!({ "id": uuid }),
        &session,
    )
    .await?;
    responses.insert("uuid_game".to_string(), result.response);

    let replacement_action = json!({ "_type": "Create", "title": "replacement" });
    let transaction = query_by_operation(&manifest, "transaction");
    let result = query::run(
        &conn,
        &manifest,
        &transaction.id,
        json!({ "id": 1, "action": replacement_action.clone() }),
        &session,
    )
    .await?;
    assert_eq!(
        result.response["changedTask"][0]["action"],
        replacement_action
    );
    assert_eq!(
        result.response["createdTask"][0]["action"],
        replacement_action
    );
    assert_eq!(
        result.response["removedTask"][0]["action"],
        replacement_action
    );
    responses.insert("task_replaced".to_string(), result.response);

    compile_and_run_generated_rust(
        &generated_rust_server(&db.context, query_source)?,
        &responses,
    )?;

    Ok(())
}

#[tokio::test]
async fn run_query_binds_tagged_enum_session_values() -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
type Role
    = Admin
    | Member

session {
    role Role
}

record Note {
    id Id.Int @id
    role Role
    body String
    @allow(*) { role == Session.role }
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    conn.execute_batch(
        "insert into notes (id, role, body) values (1, 'Admin', 'one'), (2, 'Member', 'two');",
    )
    .await?;
    let manifest = manifest_for(
        &db.context,
        r#"
query ListNotes {
    note {
        id
    }
}

update UpdateNote($id: Note.id, $body: String) {
    note {
        @where { id == $id }
        body = $body
    }
}

delete DeleteNote($id: Note.id) {
    note {
        @where { id == $id }
        id
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(
        json!({ "role": { "_type": "Admin" } }),
        &manifest.session_schema,
    )?;
    assert_eq!(session.sql_args()["session_role"], json!("Admin"));

    let result = query::run(
        &conn,
        &manifest,
        &query_by_input_names(&manifest, &[]).id,
        json!({}),
        &session,
    )
    .await?;
    assert_eq!(result.response["note"], json!([{ "id": 1 }]));

    query::run(
        &conn,
        &manifest,
        &query_by_operation(&manifest, "update").id,
        json!({ "id": 1, "body": "updated" }),
        &session,
    )
    .await?;
    let mut rows = conn
        .query("select body from notes where id = 1", ())
        .await?;
    assert_eq!(
        rows.next()
            .await?
            .expect("admin note exists")
            .get::<String>(0)?,
        "updated"
    );
    query::run(
        &conn,
        &manifest,
        &query_by_operation(&manifest, "delete").id,
        json!({ "id": 1 }),
        &session,
    )
    .await?;

    let member_session = PyreSession::new(
        json!({ "role": { "_type": "Member" } }),
        &manifest.session_schema,
    )?;
    let result = query::run(
        &conn,
        &manifest,
        &query_by_input_names(&manifest, &[]).id,
        json!({}),
        &member_session,
    )
    .await?;
    assert_eq!(result.response["note"], json!([{ "id": 2 }]));
    assert!(PyreSession::new(
        json!({ "role": { "_type": "Unknown" } }),
        &manifest.session_schema,
    )
    .is_err());

    Ok(())
}

#[tokio::test]
async fn run_query_binds_tagged_union_session_paths() -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
type SessionScope
    = Workspace {
        id Int
    }
    | Account {
        accountId Int
    }

session {
    scope SessionScope
}

record Resource {
    id Id.Int @id
    workspaceId Int
    @allow(query) { workspaceId == Session.scope.Workspace.id }
    @allow(insert, update, delete) { False }
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    conn.execute_batch("insert into resources (id, workspaceId) values (1, 7), (2, 8);")
        .await?;
    let manifest = manifest_for(
        &db.context,
        r#"
query ListResources {
    resource {
        id
    }
}
"#,
        false,
    )?;
    let query_manifest = only_query(&manifest);
    assert_eq!(query_manifest.session_args, vec!["scope", "scope__id"]);
    assert!(manifest.session_schema["scope"]
        .tagged_union_variants
        .contains_key("Workspace"));

    let workspace_session = PyreSession::new(
        json!({ "scope": { "_type": "Workspace", "id": 7 } }),
        &manifest.session_schema,
    )?;
    assert_eq!(
        workspace_session.sql_args()["session_scope"],
        json!("Workspace")
    );
    assert_eq!(workspace_session.sql_args()["session_scope__id"], json!(7));
    let result = query::run(
        &conn,
        &manifest,
        &query_manifest.id,
        json!({}),
        &workspace_session,
    )
    .await?;
    assert_eq!(result.response["resource"], json!([{ "id": 1 }]));

    let account_session = PyreSession::new(
        json!({ "scope": { "_type": "Account", "accountId": 7 } }),
        &manifest.session_schema,
    )?;
    assert_eq!(
        account_session.sql_args()["session_scope"],
        json!("Account")
    );
    assert_eq!(account_session.sql_args()["session_scope__id"], json!(null));
    let result = query::run(
        &conn,
        &manifest,
        &query_manifest.id,
        json!({}),
        &account_session,
    )
    .await?;
    assert_eq!(result.response["resource"], json!([]));

    assert!(PyreSession::new(
        json!({ "scope": { "_type": "Workspace" } }),
        &manifest.session_schema,
    )
    .is_err());
    assert!(PyreSession::new(
        json!({ "scope": { "_type": "Unknown", "id": 7 } }),
        &manifest.session_schema,
    )
    .is_err());

    Ok(())
}

#[tokio::test]
async fn run_query_binds_recursive_tagged_union_session_paths(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
type SessionScope
    = Leaf {
        id Int
    }
    | Next {
        next SessionScope?
    }

session {
    root SessionScope
}

record Resource {
    id Id.Int @id
    workspaceId Int
    @allow(query) { workspaceId == Session.root.Next.next.Leaf.id }
    @allow(insert, update, delete) { False }
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    conn.execute_batch("insert into resources (id, workspaceId) values (1, 7);")
        .await?;
    let manifest = manifest_for(
        &db.context,
        "query ListResources { resource { id } }",
        false,
    )?;
    let query_manifest = only_query(&manifest);
    assert!(manifest.session_schema["root"]
        .tagged_union_types
        .contains_key("SessionScope"));

    let session = PyreSession::new(
        json!({
            "root": {
                "_type": "Next",
                "next": { "_type": "Leaf", "id": 7 }
            }
        }),
        &manifest.session_schema,
    )?;
    assert_eq!(session.sql_args()["session_root__next__id"], json!(7));
    let result = query::run(&conn, &manifest, &query_manifest.id, json!({}), &session).await?;
    assert_eq!(result.response["resource"], json!([{ "id": 1 }]));

    let inactive = PyreSession::new(
        json!({ "root": { "_type": "Leaf", "id": 7 } }),
        &manifest.session_schema,
    )?;
    let result = query::run(&conn, &manifest, &query_manifest.id, json!({}), &inactive).await?;
    assert_eq!(result.response["resource"], json!([]));

    Ok(())
}

#[tokio::test]
async fn generated_update_roundtrips_omittable_unit_enum_input(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
type Status
    = Running
    | Stopped

record Game {
    @public
    id Id.Int @id
    status Status?
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    conn.execute_batch("insert into games (id, status) values (1, 'Running');")
        .await?;
    let manifest = manifest_for(
        &db.context,
        r#"
query ListGames {
    game {
        id
        status
    }
}
"#,
        true,
    )?;
    let update = query_by_operation(&manifest, "update");
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;

    query::run(&conn, &manifest, &update.id, json!({ "id": 1 }), &session).await?;
    let mut rows = conn
        .query("select status from games where id = 1", ())
        .await?;
    assert_eq!(
        rows.next().await?.expect("game exists").get::<String>(0)?,
        "Running"
    );

    query::run(
        &conn,
        &manifest,
        &update.id,
        json!({ "id": 1, "status": { "_type": "Stopped" } }),
        &session,
    )
    .await?;
    let mut rows = conn
        .query("select status from games where id = 1", ())
        .await?;
    assert_eq!(
        rows.next().await?.expect("game exists").get::<String>(0)?,
        "Stopped"
    );

    query::run(
        &conn,
        &manifest,
        &update.id,
        json!({ "id": 1, "status": null }),
        &session,
    )
    .await?;
    let mut rows = conn
        .query("select status from games where id = 1", ())
        .await?;
    assert!(rows
        .next()
        .await?
        .expect("game exists")
        .get::<Option<String>>(0)?
        .is_none());

    Ok(())
}

#[tokio::test]
async fn run_mutation_roundtrips_recursive_union_json_payloads(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
type Action
    = Create { title String }
    | Delete { id Int }

type Tree
    = Leaf { action Action }
    | Branch { children Json<List<Tree>>, actions Json<Dict<Action>> }

record TreeDocument {
    @public
    id Id.Int @id
    tree Tree
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(
        &db.context,
        r#"
insert CreateTreeDocument($tree: Tree) {
    treeDocument {
        tree = $tree
    }
}
"#,
        false,
    )?;
    let tree = json!({
        "_type": "Branch",
        "children": [{
            "_type": "Leaf",
            "action": { "_type": "Create", "title": "child" }
        }],
        "actions": {
            "deleted": { "_type": "Delete", "id": 7 }
        }
    });
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let result = query::run(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({ "tree": tree.clone() }),
        &session,
    )
    .await?;
    assert_eq!(result.response["treeDocument"][0]["tree"], tree);

    Ok(())
}

#[tokio::test]
async fn run_select_query_formats_response() -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
record Note {
    id Int @id
    body String
    updatedAt Int
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    conn.execute_batch("insert into notes (id, body, updatedAt) values (1, 'one', 10);")
        .await?;
    let manifest = manifest_for(
        &db.context,
        r#"
query GetNotes {
    note {
        id
        body
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let result = query::run(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({}),
        &session,
    )
    .await?;

    assert_eq!(result.response["note"][0]["id"], json!(1));
    assert_eq!(result.response["note"][0]["body"], json!("one"));
    assert!(result.affected_rows.is_empty());

    Ok(())
}

#[tokio::test]
async fn run_insert_mutation_returns_result_and_extracts_affected_rows_in_sync_mode(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
record Note {
    id Id.Uuid @id
    body String
    updatedAt Int
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(
        &db.context,
        r#"
insert CreateNote($id: Note.id, $body: String) {
    note {
        id = $id
        body = $body
        updatedAt = 10
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let result = query::run_sync(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({ "id": "01900000-0000-7000-8000-000000000001", "body": "one" }),
        &session,
    )
    .await?;

    assert_eq!(
        result.response["note"][0]["id"],
        json!("01900000-0000-7000-8000-000000000001")
    );
    assert_eq!(result.response["note"][0]["body"], json!("one"));
    assert_eq!(result.affected_rows.len(), 1);
    assert_eq!(result.affected_rows[0].table_name, "notes");
    assert_eq!(result.affected_rows[0].rows.len(), 1);

    Ok(())
}

#[tokio::test]
async fn run_transaction_returns_all_steps_and_aggregates_affected_rows(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
record Note {
    id Id.Uuid @id
    body String
    updatedAt Int
    @public
}
record Counter {
    id Id.Uuid @id
    value Int
    updatedAt Int
    @public
}
record Pending {
    id Id.Uuid @id
    updatedAt Int
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    conn.execute_batch(
        "insert into counters (id, value, updatedAt) values ('01900000-0000-7000-8000-000000000001', 0, 10);\n\
         insert into pendings (id, updatedAt) values ('01900000-0000-7000-8000-000000000001', 10);",
    )
    .await?;
    let manifest = manifest_for(
        &db.context,
        r#"
transaction Apply($id: Note.id, $counterId: Counter.id, $pendingId: Pending.id, $body: String, $value: Int) {
    insert created: note {
        id = $id
        body = $body
        updatedAt = 10
    }
    update changed: counter {
        @where { id == $counterId }
        value = $value
        id
    }
    delete removed: pending {
        @where { id == $pendingId }
        id
    }
}
"#,
        false,
    )?;
    let transaction = only_query(&manifest);
    assert_eq!(transaction.operation, "transaction");
    query::validate_remote_manifest(&manifest)?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let result = query::run_sync(
        &conn,
        &manifest,
        &transaction.id,
        json!({ "id": "01900000-0000-7000-8000-000000000001", "counterId": "01900000-0000-7000-8000-000000000001", "pendingId": "01900000-0000-7000-8000-000000000001", "body": "one", "value": 2 }),
        &session,
    )
    .await?;

    assert_eq!(result.response["created"][0]["body"], json!("one"));
    assert_eq!(result.response["changed"][0]["value"], json!(2));
    assert_eq!(
        result.response["removed"][0]["id"],
        json!("01900000-0000-7000-8000-000000000001")
    );
    assert_eq!(result.affected_rows.len(), 4);
    assert_eq!(result.affected_rows[0].table_name, "notes");
    assert_eq!(result.affected_rows[1].table_name, "counters");
    assert_eq!(result.affected_rows[2].table_name, "counters");
    assert_eq!(result.affected_rows[3].table_name, "pendings");
    Ok(())
}

#[tokio::test]
async fn run_transaction_preserves_aliases_zero_rows_and_shared_session_permissions(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
session {
    userId Int
}

record Note {
    id Int @id
    ownerId Int
    body String
    updatedAt Int
    @allow(*) { ownerId == Session.userId }
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    conn.execute_batch(
        "insert into notes (id, ownerId, body, updatedAt) values (1, 7, 'old', 10);\n\
         insert into notes (id, ownerId, body, updatedAt) values (2, 8, 'private', 10);",
    )
    .await?;
    let manifest = manifest_for(
        &db.context,
        r#"
transaction ChangeNotes($body: String) {
    update changed: note {
        @where { id == 1 }
        body = $body
        id
    }
    delete denied: note {
        @where { id == 2 }
        id
    }
    insert created: note {
        ownerId = Session.userId
        body = $body
        updatedAt = 10
        id
    }
}
"#,
        false,
    )?;
    let transaction = only_query(&manifest);
    assert_eq!(transaction.session_args, vec!["userId"]);
    let session = PyreSession::new(json!({ "userId": 7 }), &manifest.session_schema)?;
    let result = query::run(
        &conn,
        &manifest,
        &transaction.id,
        json!({ "body": "changed" }),
        &session,
    )
    .await?;

    assert_eq!(result.response["changed"][0]["body"], json!("changed"));
    assert_eq!(result.response["denied"], json!([]));
    assert_eq!(result.response["created"][0]["ownerId"], json!(7));
    let mut rows = conn
        .query("select body from notes where id = 2", ())
        .await?;
    assert_eq!(
        rows.next()
            .await?
            .expect("denied row should remain")
            .get::<String>(0)?,
        "private"
    );
    Ok(())
}

#[tokio::test]
async fn run_transaction_rolls_back_on_late_unique_constraint_failure(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
record Note {
    id Int @id
    body String @unique
    updatedAt Int
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    conn.execute(
        "insert into notes (id, body, updatedAt) values (1, 'taken', 10)",
        (),
    )
    .await?;
    let manifest = manifest_for(
        &db.context,
        r#"
transaction CreateNotes {
    insert first: note {
        body = "one"
        updatedAt = 10
        id
    }
    insert duplicate: note {
        body = "taken"
        updatedAt = 10
        id
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;

    query::run(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({}),
        &session,
    )
    .await
    .expect_err("duplicate insert should fail the transaction");
    let mut rows = conn.query("select body from notes order by id", ()).await?;
    let row = rows.next().await?.expect("original row should remain");
    assert_eq!(row.get::<String>(0)?, "taken");
    assert!(rows.next().await?.is_none());
    Ok(())
}

#[tokio::test]
async fn failed_nested_transaction_rolls_back_without_sync_publication(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
record Parent {
    id Id.Uuid @id
    name String
    updatedAt Int
    children @link(Child.parentId)
    @public
}

record Child {
    id Id.Uuid @id
    parentId Parent.id
    slug String @unique
    updatedAt Int
    parent @link(parentId, Parent.id)
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    conn.execute_batch(
        "insert into parents (id, name, updatedAt) values ('01900000-0000-7000-8000-000000000001', 'baseline', 10);\n\
         insert into children (id, parentId, slug, updatedAt) values ('01900000-0000-7000-8000-000000000001', '01900000-0000-7000-8000-000000000001', 'taken', 10);",
    )
    .await?;
    let manifest = manifest_for(
        &db.context,
        r#"
transaction CreateParents($firstId: Parent.id, $secondId: Parent.id, $firstChildId: Child.id, $secondChildId: Child.id) {
    insert first: parent {
        id = $firstId
        name = "first"
        updatedAt = 10
        children {
            id = $firstChildId
            slug = "ok"
            updatedAt = 10
        }
    }
    insert second: parent {
        id = $secondId
        name = "second"
        updatedAt = 10
        children {
            id = $secondChildId
            slug = "taken"
            updatedAt = 10
        }
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let connected_sessions = ConnectedSessions::from([("client".to_string(), SyncSession::new())]);

    let messages = match query::run_sync(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({ "firstId": "01900000-0000-7000-8000-000000000002", "firstChildId": "01900000-0000-7000-8000-000000000002", "secondId": "01900000-0000-7000-8000-000000000003", "secondChildId": "01900000-0000-7000-8000-000000000003" }),
        &session,
    )
    .await
    {
        Ok(mut result) => {
            SyncServer::new(&db.context)
                .calculate_deltas(&conn, &mut result, &connected_sessions, "main", None)
                .await?
        }
        Err(_) => Vec::new(),
    };

    assert!(messages.is_empty());
    let mut rows = conn
        .query("select name from parents order by id", ())
        .await?;
    assert_eq!(
        rows.next()
            .await?
            .expect("baseline parent")
            .get::<String>(0)?,
        "baseline"
    );
    assert!(rows.next().await?.is_none());
    let mut rows = conn
        .query("select slug from children order by id", ())
        .await?;
    assert_eq!(
        rows.next()
            .await?
            .expect("baseline child")
            .get::<String>(0)?,
        "taken"
    );
    assert!(rows.next().await?.is_none());
    let mut rows = conn
        .query("select server_revision from _pyre_sync where id = 1", ())
        .await?;
    assert_eq!(rows.next().await?.expect("sync row").get::<i64>(0)?, 0);
    Ok(())
}

#[tokio::test]
async fn run_nested_insert_is_atomic() -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(&helpers::schema::full_schema()).await?;
    let conn = db.db.connect()?;
    let query_source = r#"
insert CreateUserWithPost($name: String, $status: Status) {
    user {
        name = $name
        status = $status
        posts {
            title = "First Post"
            content = "Body"
        }
    }
}
"#;
    let manifest = manifest_for(&db.context, query_source, false)?;
    let query_id = only_query(&manifest).id.clone();
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;

    let result = query::run(
        &conn,
        &manifest,
        &query_id,
        json!({ "name": "Alice", "status": { "_type": "Active" } }),
        &session,
    )
    .await?;

    assert_eq!(result.response["user"][0]["name"], json!("Alice"));
    let mut rows = conn
        .query("select count(*) from posts where title = 'First Post'", ())
        .await?;
    assert_eq!(rows.next().await?.expect("count row").get::<i64>(0)?, 1);

    let remote_error = query::validate_remote_manifest(&manifest)
        .expect_err("nested inserts should be rejected for remote libSQL");
    assert!(remote_error.to_string().contains(&query_id));
    assert!(remote_error.to_string().contains("nested inserts"));

    Ok(())
}

#[tokio::test]
async fn run_nested_insert_rolls_back_parent_after_child_failure(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(&helpers::schema::full_schema()).await?;
    let conn = db.db.connect()?;
    let query_source = r#"
insert CreateUserWithPost($name: String, $status: Status) {
    user {
        name = $name
        status = $status
        posts {
            title = "First Post"
            content = "Body"
        }
    }
}
"#;
    let mut manifest = manifest_for(&db.context, query_source, false)?;
    let query_id = only_query(&manifest).id.clone();
    let mutation = manifest
        .queries
        .get_mut(&query_id)
        .expect("nested insert manifest");
    let child_insert = mutation
        .sql
        .iter_mut()
        .find(|statement| statement.sql.trim_start().starts_with("insert into posts"))
        .expect("generated child insert");
    child_insert.sql = "insert into missing_nested_insert_table values (1)".to_string();
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;

    query::run(
        &conn,
        &manifest,
        &query_id,
        json!({ "name": "Alice", "status": { "_type": "Active" } }),
        &session,
    )
    .await
    .expect_err("child insert should fail");

    let mut rows = conn.query("select count(*) from users", ()).await?;
    assert_eq!(rows.next().await?.expect("count row").get::<i64>(0)?, 0);

    Ok(())
}

#[tokio::test]
async fn run_query_applies_json_and_session_args() -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
session {
    userId Int
}

record Note {
    id Int @id
    ownerId Int
    attrs Json
    updatedAt Int
    @allow(*) { ownerId == Session.userId }
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(
        &db.context,
        r#"
insert CreateNote($attrs: Json) {
    note {
        ownerId = Session.userId
        attrs = $attrs
        updatedAt = 10
        id
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({ "userId": 7 }), &manifest.session_schema)?;
    let result = query::run_sync(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({ "attrs": { "theme": "forest" } }),
        &session,
    )
    .await?;

    assert_eq!(result.affected_rows[0].rows.len(), 1);
    let mut rows = conn
        .query("select json(attrs) from notes where ownerId = 7", ())
        .await?;
    let row = rows.next().await?.expect("inserted row should exist");
    let attrs = serde_json::from_str::<serde_json::Value>(&row.get::<String>(0)?)?;
    assert_eq!(attrs, json!({ "theme": "forest" }));

    Ok(())
}

#[tokio::test]
async fn generated_update_respects_omitted_vs_null_optional_args(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
record Note {
    id Int @id
    body String?
    updatedAt Int
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    conn.execute_batch("insert into notes (id, body, updatedAt) values (1, 'old', 10);")
        .await?;
    let manifest = manifest_for(
        &db.context,
        r#"
query GetNotes {
    note {
        id
        body
    }
}
"#,
        true,
    )?;
    let update = query_by_operation(&manifest, "update");
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;

    query::run(&conn, &manifest, &update.id, json!({ "id": 1 }), &session).await?;
    let after_omitted = query::run(
        &conn,
        &manifest,
        &query_by_operation(&manifest, "query").id,
        json!({}),
        &session,
    )
    .await?;
    assert_eq!(after_omitted.response["note"][0]["body"], json!("old"));

    query::run(
        &conn,
        &manifest,
        &update.id,
        json!({ "id": 1, "body": null }),
        &session,
    )
    .await?;
    let after_null = query::run(
        &conn,
        &manifest,
        &query_by_operation(&manifest, "query").id,
        json!({}),
        &session,
    )
    .await?;
    assert_eq!(after_null.response["note"][0]["body"], json!(null));

    Ok(())
}

#[tokio::test]
async fn run_query_reports_unknown_and_invalid_input() -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
record Note {
    id Int @id
    body String
    updatedAt Int
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(
        &db.context,
        r#"
query GetNote($id: Int) {
    note {
        @where { id == $id }
        id
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;

    let unknown = query::run(&conn, &manifest, "missing", json!({}), &session)
        .await
        .expect_err("unknown query should fail");
    assert_eq!(unknown.to_string(), "unknown query: missing");

    let invalid = query::run(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({ "id": "nope" }),
        &session,
    )
    .await
    .expect_err("invalid input should fail");
    assert_eq!(
        invalid.to_string(),
        "invalid input: input field 'id' must be Int"
    );

    Ok(())
}

#[tokio::test]
async fn run_query_reports_invalid_session() -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
session {
    userId Int
}

record Note {
    id Int @id
    ownerId Int
    body String
    updatedAt Int
    @allow(query) { ownerId == Session.userId }
    @allow(insert, update, delete) { False }
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(
        &db.context,
        r#"
query GetNotes {
    note {
        id
        body
    }
}
"#,
        false,
    )?;
    let empty_schema = Default::default();
    let session = PyreSession::new(json!({}), &empty_schema)?;

    let err = query::run(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({}),
        &session,
    )
    .await
    .expect_err("missing session arg should fail");

    assert_eq!(
        err.to_string(),
        "invalid session: missing session field 'userId'"
    );

    Ok(())
}

#[tokio::test]
async fn run_query_handles_parameter_names_with_shared_prefixes(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
record Note {
    id Int @id
    id2 Int
    body String
    updatedAt Int
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    conn.execute_batch("insert into notes (id, id2, body, updatedAt) values (1, 2, 'one', 10);")
        .await?;
    let manifest = manifest_for(
        &db.context,
        r#"
query GetNote($id: Int, $id2: Int) {
    note {
        @where { id == $id && id2 == $id2 }
        id
        id2
        body
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;

    let result = query::run(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({ "id": 1, "id2": 2 }),
        &session,
    )
    .await?;

    assert_eq!(result.response["note"][0]["body"], json!("one"));

    Ok(())
}

#[tokio::test]
async fn run_delete_mutation_extracts_affected_rows_in_sync_mode(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
record Note {
    id Id.Uuid @id
    body String
    updatedAt Int
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    conn.execute_batch("insert into notes (id, body, updatedAt) values ('01900000-0000-7000-8000-000000000001', 'one', 10);")
        .await?;
    let manifest = manifest_for(
        &db.context,
        r#"
delete DeleteNote($id: Note.id) {
    note {
        @where { id == $id }
        id
        body
        updatedAt
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let result = query::run_sync(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({ "id": "01900000-0000-7000-8000-000000000001" }),
        &session,
    )
    .await?;

    assert_eq!(result.affected_rows.len(), 1);
    assert_eq!(result.affected_rows[0].table_name, "notes");
    assert_eq!(
        result.affected_rows[0].rows[0][0],
        json!("01900000-0000-7000-8000-000000000001")
    );
    let mut rows = conn.query("select count(*) from notes", ()).await?;
    let row = rows.next().await?.expect("count row should exist");
    assert_eq!(row.get::<i64>(0)?, 0);

    Ok(())
}

#[tokio::test]
async fn generated_crud_create_and_delete_run_through_manifest_runtime(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
record Note {
    id Int @id
    body String
    updatedAt DateTime @default(now)
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(
        &db.context,
        r#"
query GetNotes {
    note {
        id
        body
    }
}
"#,
        true,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let create = query_by_operation(&manifest, "insert");
    let delete = query_by_operation(&manifest, "delete");

    let created = query::run(
        &conn,
        &manifest,
        &create.id,
        json!({ "body": "generated" }),
        &session,
    )
    .await?;
    assert_eq!(created.response["note"][0]["body"], json!("generated"));
    assert!(created.affected_rows.is_empty());

    let deleted = query::run_sync(
        &conn,
        &manifest,
        &delete.id,
        json!({ "id": created.response["note"][0]["id"] }),
        &session,
    )
    .await?;
    assert_eq!(deleted.affected_rows.len(), 1);
    let remaining = query::run(
        &conn,
        &manifest,
        &query_by_operation(&manifest, "query").id,
        json!({}),
        &session,
    )
    .await?;
    assert_eq!(remaining.response["note"], json!([]));

    Ok(())
}

#[tokio::test]
async fn generated_crud_runtime_excludes_immutable_update_inputs(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
record Document {
    id      Int @id
    ownerId Int @immutable
    title   String
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(&db.context, "", true)?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let create = query_by_operation(&manifest, "insert");
    let update = query_by_operation(&manifest, "update");

    assert!(create.input_schema.contains_key("ownerId"));
    assert!(!update.input_schema.contains_key("ownerId"));
    assert!(!update.optional_input_args.contains(&"ownerId".to_string()));

    let created = query::run(
        &conn,
        &manifest,
        &create.id,
        json!({ "ownerId": 7, "title": "draft" }),
        &session,
    )
    .await?;
    let id = created.response["document"][0]["id"].clone();
    assert_eq!(created.response["document"][0]["ownerId"], json!(7));

    let updated = query::run(
        &conn,
        &manifest,
        &update.id,
        json!({ "id": id, "title": "published" }),
        &session,
    )
    .await?;
    assert_eq!(updated.response["document"][0]["ownerId"], json!(7));
    assert_eq!(updated.response["document"][0]["title"], json!("published"));

    let error = query::run(
        &conn,
        &manifest,
        &update.id,
        json!({ "id": id, "ownerId": 9 }),
        &session,
    )
    .await
    .expect_err("immutable update input should be unknown");
    assert!(error.to_string().contains("unknown input field 'ownerId'"));

    Ok(())
}

#[tokio::test]
async fn generated_crud_creates_and_returns_immutable_tagged_union(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
type ActionState
   = Open { startedAt String }
   | Completed { completedAt String }

record Action {
    @public
    id    Int @id
    state ActionState @immutable
    title String
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(&db.context, "", true)?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let create = query_by_operation(&manifest, "insert");
    let update = query_by_operation(&manifest, "update");

    assert!(create.input_schema.contains_key("state"));
    assert_eq!(create.json_input_args, vec!["state"]);
    assert!(!update.input_schema.contains_key("state"));
    assert!(!update.json_input_args.contains(&"state".to_string()));

    let created = query::run_sync(
        &conn,
        &manifest,
        &create.id,
        json!({
            "state": { "_type": "Open", "startedAt": "now" },
            "title": "first"
        }),
        &session,
    )
    .await?;
    assert_eq!(
        created.response["action"][0]["state"],
        json!({ "_type": "Open", "startedAt": "now" })
    );

    let mut rows = conn
        .query("select state, state__startedAt from actions", ())
        .await?;
    let row = rows.next().await?.expect("created action exists");
    assert_eq!(row.get::<String>(0)?, "Open");
    assert_eq!(row.get::<String>(1)?, "now");
    Ok(())
}

#[tokio::test]
async fn nested_insert_populates_immutable_parent_foreign_key(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
record Parent {
    @public
    id       Id.Int @id
    name     String
    children @link(Child.parentId)
}

record Child {
    @public
    id       Int @id
    parentId Parent.id @immutable
    body     String
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(
        &db.context,
        r#"
insert CreateParent($name: String, $body: String) {
    parent {
        name = $name
        children {
            body = $body
        }
        id
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let inserted = query::run_sync(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({ "name": "parent", "body": "child" }),
        &session,
    )
    .await?;
    let parent_id = inserted.response["parent"][0]["id"]
        .as_i64()
        .expect("parent id is returned");

    let mut rows = conn
        .query("select parentId, body from children", ())
        .await?;
    let row = rows.next().await?.expect("nested child exists");
    assert_eq!(row.get::<i64>(0)?, parent_id);
    assert_eq!(row.get::<String>(1)?, "child");
    Ok(())
}

#[tokio::test]
async fn generated_crud_create_enforces_insert_permission() -> Result<(), Box<dyn std::error::Error>>
{
    let db = TestDatabase::new(
        r#"
@syncable(false)
session {
    userId Int
}

record Note {
    id Int @id
    ownerId Int
    body String
    @allow(query, insert, update, delete) { ownerId == Session.userId }
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(&db.context, "", true)?;
    let session = PyreSession::new(json!({ "userId": 1 }), &manifest.session_schema)?;
    let create = query_by_operation(&manifest, "insert");

    query::run(
        &conn,
        &manifest,
        &create.id,
        json!({ "ownerId": 2, "body": "denied" }),
        &session,
    )
    .await
    .expect_err("denied generated create must reject rather than succeed with zero rows");

    let mut rows = conn.query("select count(*) from notes", ()).await?;
    let row = rows.next().await?.expect("count row should exist");
    assert_eq!(row.get::<i64>(0)?, 0);
    Ok(())
}

#[tokio::test]
async fn run_insert_mutation_binds_repeated_json_union_parameter(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
type Visibility
   = Hidden
   | Everyone
   | Users {
        userId   Int
        metadata Json<Dict<String>>
     }

record Scene {
    id Int @id
    visibility Visibility
    updatedAt Int
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(
        &db.context,
        r#"
insert CreateScene($visibility: Visibility) {
    scene {
        visibility = $visibility
        updatedAt = 10
        id
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    assert_eq!(only_query(&manifest).json_input_args, vec!["visibility"]);

    let result = query::run(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({
            "visibility": {
                "_type": "Users",
                "userId": 42,
                "metadata": { "source": "import" }
            }
        }),
        &session,
    )
    .await?;

    assert_eq!(result.response["scene"][0]["id"], json!(1));

    let mut rows = conn
        .query(
            "select visibility, visibility__userId, visibility__metadata from scenes",
            (),
        )
        .await?;
    let row = rows.next().await?.expect("scene row should exist");
    assert_eq!(row.get::<String>(0)?, "Users");
    assert_eq!(row.get::<i64>(1)?, 42);
    assert_eq!(row.get::<String>(2)?, r#"{"source":"import"}"#);

    Ok(())
}

#[tokio::test]
async fn literal_union_insert_binds_null_for_omitted_nullable_fields(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
type Lifecycle
   = Running
   | Finished {
        reason  String
        metadata Json<Dict<String>>?
     }

record Session {
    @public
    id        Int @id
    lifecycle Lifecycle
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(
        &db.context,
        r#"
insert CreateSession {
    session {
        lifecycle = Finished {
            reason = "done"
        }
        id
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;

    let result = query::run(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({}),
        &session,
    )
    .await?;

    assert_eq!(
        result.response["session"][0]["lifecycle"]["_type"],
        "Finished"
    );
    assert_eq!(result.response["session"][0]["lifecycle"]["reason"], "done");
    let mut rows = conn
        .query("select lifecycle__metadata from sessions", ())
        .await?;
    let row = rows.next().await?.expect("session row should exist");
    assert!(matches!(row.get_value(0)?, libsql::Value::Null));

    Ok(())
}

#[tokio::test]
async fn nullable_typed_json_null_roundtrips_and_matches_predicates(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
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
    .await?;
    let conn = db.db.connect()?;
    let session = PyreSession::new(
        json!({}),
        &manifest_for(&db.context, "", true)?.session_schema,
    )?;
    let id = "7f4d3a18-8b6c-4e2f-a901-5c7d9e3b2f60";

    let insert_manifest = manifest_for(
        &db.context,
        r#"
insert SeedLifecycle($id: ClocktowerLifecycle.id, $end: Json<Ended>?) {
    clocktowerLifecycle {
        id = $id
        end = $end
        status = "running"
    }
}
"#,
        false,
    )?;
    query::run(
        &conn,
        &insert_manifest,
        &only_query(&insert_manifest).id,
        json!({ "id": id, "end": null }),
        &session,
    )
    .await?;

    let mut storage_rows = conn
        .query("select typeof(\"end\") from clocktowerLifecycles", ())
        .await?;
    let storage_row = storage_rows
        .next()
        .await?
        .expect("inserted row should exist");
    assert_eq!(storage_row.get::<String>(0)?, "null");

    let read_manifest = manifest_for(
        &db.context,
        r#"
query GetLifecycles {
    clocktowerLifecycle {
        id
        end
        status
    }
}
"#,
        false,
    )?;
    let read = query::run(
        &conn,
        &read_manifest,
        &only_query(&read_manifest).id,
        json!({}),
        &session,
    )
    .await?;
    assert_eq!(
        read.response["clocktowerLifecycle"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(read.response["clocktowerLifecycle"][0]["end"].is_null());

    let filtered_manifest = manifest_for(
        &db.context,
        r#"
query GetNullLifecycles {
    clocktowerLifecycle {
        @where { end == null }
        id
    }
}
"#,
        false,
    )?;
    assert!(only_query(&filtered_manifest).sql[0]
        .sql
        .contains(".\"end\" is null"));
    let filtered = query::run(
        &conn,
        &filtered_manifest,
        &only_query(&filtered_manifest).id,
        json!({}),
        &session,
    )
    .await?;
    assert_eq!(
        filtered.response["clocktowerLifecycle"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let update_manifest = manifest_for(
        &db.context,
        r#"
update EndLifecycle {
    clocktowerLifecycle {
        @where { end == null }
        status = "ended"
        id
    }
}
"#,
        false,
    )?;
    let updated = query::run_sync(
        &conn,
        &update_manifest,
        &only_query(&update_manifest).id,
        json!({}),
        &session,
    )
    .await?;
    assert_eq!(updated.affected_rows.len(), 2);
    assert!(updated.affected_rows[0]
        .headers
        .contains(&"_pyre_preimage".into()));
    assert_eq!(updated.affected_rows[0].rows.len(), 1);

    let mut status_rows = conn
        .query("select status from clocktowerLifecycles where id = ?", [id])
        .await?;
    let status_row = status_rows.next().await?.expect("updated row should exist");
    assert_eq!(status_row.get::<String>(0)?, "ended");

    Ok(())
}

#[tokio::test]
async fn generated_crud_reuses_shared_tagged_union_columns(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
type ActionState
   = Open {
        startedAt String?
     }
   | Ongoing
   | Completed {
        startedAt   String?
        completedAt String
     }

record Action {
    @public
    id    Int @id
    state ActionState
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    let manifest = manifest_for(&db.context, "", true)?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let create = query_by_operation(&manifest, "insert");
    let update = query_by_operation(&manifest, "update");

    assert_eq!(create.json_input_args, vec!["state"]);
    assert_eq!(update.json_input_args, vec!["state"]);
    assert!(!create.sql[0]
        .sql
        .contains("state__startedAt, state__startedAt"));
    assert_eq!(update.sql[0].sql.matches("state__startedAt =").count(), 1);

    let created = query::run_sync(
        &conn,
        &manifest,
        &create.id,
        json!({ "state": { "_type": "Open", "startedAt": "first" } }),
        &session,
    )
    .await?;
    assert_eq!(created.affected_rows.len(), 1);
    assert_eq!(
        created.affected_rows[0]
            .headers
            .iter()
            .filter(|header| header.as_str() == "state__startedAt")
            .count(),
        1
    );

    query::run(
        &conn,
        &manifest,
        &update.id,
        json!({
            "id": 1,
            "state": {
                "_type": "Completed",
                "startedAt": "first",
                "completedAt": "second"
            }
        }),
        &session,
    )
    .await?;

    let mut rows = conn
        .query(
            "select state, state__startedAt, state__completedAt from actions",
            (),
        )
        .await?;
    let row = rows.next().await?.expect("action row should exist");
    assert_eq!(row.get::<String>(0)?, "Completed");
    assert_eq!(row.get::<String>(1)?, "first");
    assert_eq!(row.get::<String>(2)?, "second");

    Ok(())
}

#[tokio::test]
async fn run_multi_top_level_query_formats_all_response_keys(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = TestDatabase::new(
        r#"
@syncable(false)
record User {
    id Int @id
    name String
    updatedAt Int
    @public
}

record Note {
    id Int @id
    body String
    updatedAt Int
    @public
}
"#,
    )
    .await?;
    let conn = db.db.connect()?;
    conn.execute_batch(
        "insert into users (id, name, updatedAt) values (1, 'Ada', 10); insert into notes (id, body, updatedAt) values (1, 'one', 10);",
    )
    .await?;
    let manifest = manifest_for(
        &db.context,
        r#"
query Dashboard {
    user {
        id
        name
    }
    note {
        id
        body
    }
}
"#,
        false,
    )?;
    let session = PyreSession::new(json!({}), &manifest.session_schema)?;
    let result = query::run(
        &conn,
        &manifest,
        &only_query(&manifest).id,
        json!({}),
        &session,
    )
    .await?;

    assert_eq!(result.response["user"][0]["name"], json!("Ada"));
    assert_eq!(result.response["note"][0]["body"], json!("one"));

    Ok(())
}

#[cfg(feature = "filesystem")]
#[test]
fn manifest_load_reads_generated_manifest_file() -> Result<(), Box<dyn std::error::Error>> {
    let manifest = Manifest {
        schema_fingerprints: Default::default(),
        version: 1,
        session_schema: Default::default(),
        queries: Default::default(),
    };
    let dir = tempfile::TempDir::new()?;
    let path = dir.path().join("manifest.json");
    std::fs::write(&path, serde_json::to_string(&manifest)?)?;

    let loaded = Manifest::load(&path)?;

    assert_eq!(loaded.version, 1);
    assert!(loaded.queries.is_empty());

    Ok(())
}
#[test]
fn generated_manifest_validates_integer_session_foreign_keys() {
    let mut schema = ast::Schema::default();
    parser::run(
        "schema.pyre",
        r#"
@syncable(false)
session {
    userId User.id
}

record User {
    @public
    id Id.Int @id
}

record Item {
    id Int @id
    ownerId User.id
    @allow(query) { ownerId == Session.userId }
    @allow(insert, update, delete) { False }
}
"#,
        &mut schema,
    )
    .unwrap();
    let database = ast::Database {
        schemas: vec![schema],
    };
    let context = typecheck::check_schema(&database).unwrap();
    let mut files = Vec::new();
    pyre::generate::manifest::generate_schema(&context, &mut files);
    let manifest: Manifest = serde_json::from_str(
        &files
            .iter()
            .find(|file| file.path.ends_with("manifest.json"))
            .expect("generated manifest")
            .contents,
    )
    .unwrap();

    assert!(manifest.session_schema["userId"]
        .type_
        .starts_with("Id.Int"));
    assert!(PyreSession::new(json!({ "userId": 7 }), &manifest.session_schema).is_ok());
    assert!(PyreSession::new(json!({ "userId": 7.5 }), &manifest.session_schema).is_err());
}
