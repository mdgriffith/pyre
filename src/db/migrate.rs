use crate::ast;
use crate::ast::diff;
use crate::db::diff as db_diff;
use crate::db::introspect;
use crate::error;
use crate::generate::sql::to_sql::SqlAndParams;
use crate::parser;
use crate::typecheck;

pub const MIGRATION_TABLE: &str = "_pyre_migrations";

pub const SYNC_TABLE: &str = "_pyre_sync";

pub const LIST_MIGRATIONS: &str = "select name from _pyre_migrations";

//
//
// Creating tables

pub const CREATE_MIGRATION_TABLE: &str = "create table if not exists _pyre_migrations (
    id integer not null primary key autoincrement,
    created_at integer not null default (unixepoch()),
    name text not null,
    finished_at integer,
    error text,
    sql text not null,
    schema text,
    schema_namespace text
)";

pub const CREATE_EXTERNAL_IDENTITIES_TABLE: &str =
    "create table if not exists _pyre_external_identities (
    namespace text not null,
    record_name text not null,
    field_name text not null,
    identity_kind text not null check (identity_kind in ('Id.Int', 'Id.Uuid')),
    primary key (namespace, record_name, field_name)
)";

/// Upsert required identities and prune obsolete entries in the schema transaction.
pub fn external_identity_sql(identities: &[ast::ExternalIdentity]) -> Vec<SqlAndParams> {
    let mut sql = vec![SqlAndParams::Sql(CREATE_EXTERNAL_IDENTITIES_TABLE.into())];
    for identity in identities {
        sql.push(SqlAndParams::SqlWithParams {
            sql: "insert into _pyre_external_identities (namespace, record_name, field_name, identity_kind) values (?, ?, ?, ?) on conflict (namespace, record_name, field_name) do update set identity_kind = excluded.identity_kind where identity_kind != excluded.identity_kind".into(),
            args: vec![identity.namespace.clone(), identity.record.clone(), identity.field.clone(),
                match identity.kind { ast::IdentityKind::Int => "Id.Int", ast::IdentityKind::Uuid => "Id.Uuid" }.into()],
        });
    }
    // One transient JSON parameter avoids SQLite's bind-variable limit. The
    // persisted representation remains one relational row per identity.
    sql.push(SqlAndParams::SqlWithParams {
        sql: "delete from _pyre_external_identities where (namespace, record_name, field_name) not in (select json_extract(value, '$.namespace'), json_extract(value, '$.record'), json_extract(value, '$.field') from json_each(?))".into(),
        args: vec![serde_json::to_string(identities).expect("identity definitions serialize")],
    });
    sql
}

/// Upgrade internal storage without changing user tables. Call inside a transaction.
#[cfg(feature = "database")]
pub async fn ensure_metadata_storage(conn: &libsql::Connection) -> Result<(), libsql::Error> {
    conn.execute(CREATE_MIGRATION_TABLE, ()).await?;
    let mut columns = conn.query("select name from pragma_table_info('_pyre_migrations') where name = 'schema_namespace'", ()).await?;
    if columns.next().await?.is_none() {
        conn.execute(
            "alter table _pyre_migrations add column schema_namespace text",
            (),
        )
        .await?;
    }
    conn.execute(CREATE_EXTERNAL_IDENTITIES_TABLE, ()).await?;
    Ok(())
}

pub fn record_namespace_sql(namespace: &str) -> SqlAndParams {
    SqlAndParams::SqlWithParams {
        sql: "update _pyre_migrations set schema_namespace = ? where id = (select id from _pyre_migrations where finished_at is not null and error is null and schema is not null order by id desc limit 1)".into(),
        args: vec![namespace.into()],
    }
}

pub const CREATE_SYNC_TABLE: &str = "create table if not exists _pyre_sync (
    id integer not null primary key check (id = 1),
    database_epoch text not null,
    server_revision integer not null default 0 check (server_revision >= 0)
)";

pub const INSERT_SYNC_STATE_ROW: &str =
    "insert into _pyre_sync (id, database_epoch, server_revision) values (1, lower(hex(randomblob(16))), 0) on conflict(id) do nothing";

pub const INSERT_MIGRATION_ERROR: &str =
    "insert into _pyre_migrations (name, sql, error) values (?, ?, ?)";

pub const INSERT_MIGRATION_SUCCESS: &str =
    "insert into _pyre_migrations (name, sql, finished_at) values (?, ?, unixepoch())";

pub const INSERT_MIGRATION_SUCCESS_WITH_SCHEMA: &str =
    "insert into _pyre_migrations (name, sql, schema, finished_at) values (?, ?, ?, unixepoch())";

pub fn internal_setup_sql() -> Vec<SqlAndParams> {
    vec![
        SqlAndParams::Sql(CREATE_MIGRATION_TABLE.to_string()),
        SqlAndParams::Sql(CREATE_EXTERNAL_IDENTITIES_TABLE.to_string()),
        SqlAndParams::Sql(CREATE_SYNC_TABLE.to_string()),
        SqlAndParams::Sql(INSERT_SYNC_STATE_ROW.to_string()),
    ]
}

pub fn quoted_internal_setup_sql() -> Vec<SqlAndParams> {
    internal_setup_sql()
        .into_iter()
        .map(|statement| match statement {
            SqlAndParams::Sql(sql) => SqlAndParams::Sql(quote_internal_table_names(&sql)),
            SqlAndParams::SqlWithParams { sql, args } => SqlAndParams::SqlWithParams {
                sql: quote_internal_table_names(&sql),
                args,
            },
        })
        .collect()
}

fn quote_internal_table_names(sql: &str) -> String {
    sql.replace(MIGRATION_TABLE, &crate::ext::string::quote(MIGRATION_TABLE))
        .replace(SYNC_TABLE, &crate::ext::string::quote(SYNC_TABLE))
}

/// Result type for dynamic migrations (used in WASM)
/// Contains SQL statements to execute and markers for success/failure
#[derive(serde::Serialize)]
pub struct MigrationSql {
    pub sql: Vec<SqlAndParams>,
    pub mark_success: SqlAndParams,
    pub mark_failure: SqlAndParams,
    pub external_identities: Vec<ast::ExternalIdentity>,
}

/// Dynamic migration approach - generates SQL from schema source without file operations.
/// This is used in WASM environments where file system access is not available.
///
/// Takes introspection results and a schema source string, parses and typechecks the schema,
/// diffs it against the recorded schema, and generates SQL migration statements.
pub fn migrate_dynamic(
    name: String,
    introspection: &introspect::Introspection,
    new_schema_source: &str,
    schema_filepath: &str,
) -> Result<MigrationSql, Vec<error::Error>> {
    migrate_dynamic_for_schema(
        name,
        introspection,
        new_schema_source,
        schema_filepath,
        ast::DEFAULT_SCHEMANAME,
    )
}

pub(crate) fn migrate_dynamic_for_schema(
    name: String,
    introspection: &introspect::Introspection,
    new_schema_source: &str,
    schema_filepath: &str,
    schema_name: &str,
) -> Result<MigrationSql, Vec<error::Error>> {
    migrate_dynamic_with_external_identities(
        name,
        introspection,
        new_schema_source,
        schema_filepath,
        schema_name,
        &[],
    )
}

/// Plan a physical migration using separately supplied identity definitions.
/// The caller must persist those definitions and the namespace atomically with
/// the schema-bearing success record (see `external_identity_sql`).
pub fn migrate_dynamic_with_external_identities(
    name: String,
    introspection: &introspect::Introspection,
    new_schema_source: &str,
    schema_filepath: &str,
    schema_name: &str,
    identities: &[ast::ExternalIdentity],
) -> Result<MigrationSql, Vec<error::Error>> {
    // Parse the schema source into a Schema
    let mut new_schema = ast::Schema {
        namespace: schema_name.to_string(),
        ..ast::Schema::default()
    };
    let parse_result = parser::run(schema_filepath, new_schema_source, &mut new_schema);
    if let Err(e) = parse_result {
        return match parser::convert_parsing_error(e) {
            Some(error) => Err(vec![error]),
            None => Err(vec![error::Error {
                error_type: error::ErrorType::ParsingError(error::ParsingErrorDetails {
                    expecting: error::Expecting::PyreFile,
                }),
                filepath: schema_filepath.to_string(),
                locations: vec![],
            }]),
        };
    }
    // Create a Database from the parsed Schema
    let mut new_database = ast::Database {
        schemas: vec![new_schema],
    };
    ast::resolve_id_brands(&mut new_database);
    let new_schema_clone = new_database.schemas[0].clone();

    // Typecheck the new schema
    let new_context = typecheck::check_schema_with_external_identities(&new_database, identities)?;
    let (_, required_identities) =
        crate::generate::to_string::standalone_schema(&new_context, &new_schema_clone);

    // Get the recorded schema from introspection
    let (db_recorded_schema, _db_recorded_context) = match &introspection.schema {
        introspect::SchemaResult::FailedToParse { errors, .. } => {
            return Err(errors.clone());
        }
        introspect::SchemaResult::FailedToTypecheck { errors, .. } => {
            return Err(errors.clone());
        }
        introspect::SchemaResult::Success { schema, context } => (schema, context),
    };

    // Diff the schemas and check for errors
    let schema_diff = diff_stored_schema(&new_context, db_recorded_schema, &new_schema_clone);

    let errors = diff::to_errors(schema_diff);
    if !errors.is_empty() {
        return Err(errors);
    }

    // Generate the SQL from the diff
    // Relationships belong to the recorded schema, not the physical layout.
    // mark_success persists the current schema even when no DDL is needed.
    let db_diff = db_diff::physical_diff(&new_context, &new_schema_clone, &introspection);

    let primary_key_errors: Vec<_> = db_diff.modified_records.iter().flat_map(|record| {
        record.changes.iter().filter_map(move |change| match change {
            db_diff::RecordChange::ModifiedField { name, changes } if changes.primary_key_changed.is_some() || changes.type_changed.is_some() => Some(error::Error {
                error_type: error::ErrorType::InvalidTypeUsage {
                    message: format!("The physical primary key or column type of {}.{} differs from the schema. This requires an explicit table-rebuild migration; preserve identity and existing sequence values.", record.name, name),
                },
                filepath: schema_filepath.to_string(),
                locations: vec![],
            }),
            _ => None,
        })
    }).collect();
    if !primary_key_errors.is_empty() {
        return Err(primary_key_errors);
    }

    if db_diff::is_empty(&db_diff) {
        return Ok(MigrationSql {
            external_identities: required_identities,
            sql: vec![],
            mark_success: SqlAndParams::SqlWithParams {
                sql: INSERT_MIGRATION_SUCCESS_WITH_SCHEMA.to_string(),
                args: vec![
                    name.to_string(),
                    "".to_string(),
                    new_schema_source.to_string(),
                ],
            },
            mark_failure: SqlAndParams::SqlWithParams {
                sql: INSERT_MIGRATION_ERROR.to_string(),
                args: vec![name.to_string(), "".to_string()],
            },
        });
    }

    // Generate SQL statements from the diff
    let mut sql = db_diff::to_sql::to_sql(&db_diff);

    let sql_executed = String::new();

    sql.splice(0..0, internal_setup_sql());

    Ok(MigrationSql {
        external_identities: required_identities,
        sql,
        mark_success: SqlAndParams::SqlWithParams {
            sql: INSERT_MIGRATION_SUCCESS_WITH_SCHEMA.to_string(),
            args: vec![
                name.to_string(),
                sql_executed.clone(),
                new_schema_source.to_string(),
            ],
        },
        mark_failure: SqlAndParams::SqlWithParams {
            sql: INSERT_MIGRATION_ERROR.to_string(),
            args: vec![name.to_string(), sql_executed.clone()],
        },
    })
}

/// File-based migration approach - executes pre-written SQL migration files.
/// This is used in CLI environments where migration files are stored on disk.
///
/// Takes a list of migration files (name and SQL content) and executes them,
/// skipping migrations that have already been run.
///
/// The caller is responsible for:
/// - Reading migration files from disk
/// - Providing database connection
/// - Executing the SQL statements
///
/// This function provides the core logic for determining which migrations to run
/// and generating the SQL for recording migrations and schema.
pub struct FileBasedMigrationPlan {
    /// Migrations that should be executed (name, sql_content)
    pub migrations_to_run: Vec<(String, String)>,
    /// Schema string to insert
    pub schema_string: String,
}

/// Serialize schema text for one namespace. External identity definitions must
/// be stored separately; `standalone_schema` returns both artifacts.
pub fn schema_to_storage_string(context: &typecheck::Context, schema: &ast::Schema) -> String {
    crate::generate::to_string::standalone_schema_to_string(context, schema)
}

/// Older snapshots stored external foreign keys as their SQLite scalar type.
/// Restore that lost annotation for the logical diff only; callers must still
/// validate the physical database diff before applying an automatic migration.
pub fn diff_stored_schema(
    context: &typecheck::Context,
    stored: &ast::Schema,
    current: &ast::Schema,
) -> diff::SchemaDiff {
    let mut stored = stored.clone();
    for definition in stored
        .files
        .iter_mut()
        .flat_map(|file| &mut file.definitions)
    {
        let ast::Definition::Record { name, fields, .. } = definition else {
            continue;
        };
        let Some(record) = context
            .tables
            .values()
            .find(|table| table.schema == current.namespace && table.record.name == *name)
        else {
            continue;
        };
        for field in fields {
            let ast::Field::Column(old) = field else {
                continue;
            };
            let Some(new) = ast::collect_columns(&record.record.fields)
                .into_iter()
                .find(|column| column.name == old.name)
            else {
                continue;
            };
            let ast::ColumnType::ForeignKey {
                schema,
                table,
                field,
                ..
            } = &new.type_
            else {
                continue;
            };
            let external =
                context.tables.values().any(|target| {
                    target.record.name == *table
                        && target.schema != current.namespace
                        && schema
                            .as_ref()
                            .map_or(true, |schema| target.schema == *schema)
                }) || typecheck::external_identity(context, schema.as_deref(), table, field)
                    .is_some();
            let resolved = typecheck::resolve_query_param_column_type(context, &new.type_);
            if external
                && matches!(
                    (&old.type_, resolved),
                    (ast::ColumnType::String, ast::ColumnType::IdUuid { .. })
                        | (ast::ColumnType::Int, ast::ColumnType::IdInt { .. })
                )
            {
                old.type_ = new.type_.clone();
            }
        }
    }
    diff::diff_schema(&stored, current)
}

/// Plan file-based migrations by determining which migration files need to be executed.
/// Returns a plan that can be executed by the caller using their database connection.
pub fn plan_file_based_migrations(
    migration_files: &[(String, String)],
    migration_state: &introspect::MigrationState,
    context: &typecheck::Context,
    schema: &ast::Schema,
) -> FileBasedMigrationPlan {
    // Determine which migrations need to be run
    let migrations_to_run: Vec<(String, String)> = match migration_state {
        introspect::MigrationState::NoMigrationTable => {
            // Run all migrations if no migration table exists
            migration_files.to_vec()
        }
        introspect::MigrationState::MigrationTable { migrations } => {
            // Filter out migrations that have already been run
            migration_files
                .iter()
                .filter(|(name, _)| !migrations.iter().any(|m| m.name == *name))
                .cloned()
                .collect()
        }
    };

    // Generate schema string
    let schema_string = schema_to_storage_string(context, schema);

    FileBasedMigrationPlan {
        migrations_to_run,
        schema_string,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_schema_round_trips_relational_permissions_and_branded_ids() {
        let mut schema = ast::Schema::default();
        parser::run(
            "schema.pyre",
            r#"
@syncable(false)

session {
    principalId Principal.id?
    isAdmin Bool
}

type MemberRole = GM | GamePlayer | Observer
type MemberAdmission = Pending | Admitted | Removed
type GameDatabaseDestination
    = LocalDestination { key String }
    | TursoDestination { organization String, group String, name String }

record Principal {
    @allow(*) { Session.isAdmin == True }
    @timestamps
    id Id.Uuid @id
    members @link(Member.principalId)
}

record Game {
    @allow(*) { Session.isAdmin == True }
    @timestamps
    id Id.Uuid @id
    destination GameDatabaseDestination @immutable
    members @link(Member.gameId)
}

record Member {
    @allow(query) {
        Or(principalId == Session.principalId, Session.isAdmin == True,)
    }
    @allow(insert, delete) { Session.isAdmin == True }
    @allow(update) {
        And(
            Session.isAdmin == True,
            Or(
                Session.principalId == null,
                exists game.members {
                    And(principalId == Session.principalId, role == GM, admission == Admitted,)
                },
            ),
        )
    }
    @timestamps
    @unique(gameId asc, principalId asc)
    @index(gameId asc, joinedAt desc)
    id Id.Int @id
    gameId Game.id @immutable
    principalId Principal.id @immutable
    role MemberRole
    admission MemberAdmission
    joinedAt DateTime @default(now)
    principal @link(principalId, Principal.id)
    game @link(gameId, Game.id)
}
"#,
            &mut schema,
        )
        .expect("source schema should parse");
        let mut database = ast::Database {
            schemas: vec![schema],
        };
        ast::resolve_id_brands(&mut database);
        let context = typecheck::check_schema(&database).expect("source schema should typecheck");
        let source = schema_to_storage_string(&context, &database.schemas[0]);
        let introspection = introspect::from_raw(introspect::IntrospectionRaw {
            schema_namespace: Some(database.schemas[0].namespace.clone()),
            external_identities: vec![],
            tables: vec![],
            migration_state: introspect::MigrationState::MigrationTable { migrations: vec![] },
            schema_source: source.clone(),
            links: vec![],
        });
        match introspection.schema {
            introspect::SchemaResult::Success { schema, context } => {
                assert_eq!(schema.sync_mode, ast::SyncMode::QueryOnly);
                assert_eq!(schema_to_storage_string(&context, &schema), source);
            }
            other => panic!("stored schema should reload: {other:?}\n{source}"),
        }
    }

    #[test]
    fn stored_schema_preserves_external_identity_reference_and_metadata() {
        let mut app = ast::Schema {
            namespace: "App".to_string(),
            ..ast::Schema::default()
        };
        parser::run(
            "pyre/schema/App/schema.pyre",
            "record Post {\n    @public\n    id Id.Uuid @id\n    userId Auth.User.id\n}\n",
            &mut app,
        )
        .expect("App schema should parse");

        let mut auth = ast::Schema {
            namespace: "Auth".to_string(),
            ..ast::Schema::default()
        };
        parser::run(
            "pyre/schema/Auth/schema.pyre",
            "record User {\n    @public\n    id Id.Uuid @id\n}\n",
            &mut auth,
        )
        .expect("Auth schema should parse");

        let mut database = ast::Database {
            schemas: vec![app, auth],
        };
        ast::resolve_id_brands(&mut database);
        let context =
            crate::typecheck::check_schema(&database).expect("project schema should typecheck");

        let source = schema_to_storage_string(&context, &database.schemas[0]);
        assert!(
            source.contains("userId Auth.User.id"),
            "stored schema: {source}"
        );
        assert!(!source.contains("@schemaSnapshot"));
        let (_, identities) =
            crate::generate::to_string::standalone_schema(&context, &database.schemas[0]);

        let introspection = introspect::from_raw(introspect::IntrospectionRaw {
            schema_namespace: Some("App".into()),
            external_identities: identities,
            tables: vec![],
            migration_state: introspect::MigrationState::MigrationTable { migrations: vec![] },
            schema_source: source,
            links: vec![],
        });
        match introspection.schema {
            introspect::SchemaResult::Success { schema, context } => {
                assert_eq!(schema.namespace, "App");
                assert_eq!(context.tables.len(), 1);
                assert_eq!(
                    typecheck::resolve_query_param_type(&context, "Auth.User.id"),
                    "Id.Uuid<User>"
                );
            }
            other => panic!("stored schema should typecheck: {other:?}"),
        }
    }
}
