//! Release-boundary regression: execute real generated clients, not handwritten
//! facsimiles, against independently authored finalized migration artifacts.
//! Run after building server WASM and installing Bun workspace dependencies, as CI
//! does. Both runtimes are mandatory: missing prerequisites must not skip this gate.
#![cfg(all(feature = "database", feature = "filesystem", feature = "json"))]

use pyre::{ast, db::bundle, parser, typecheck};
use std::{fs, path::Path, process::Command};

const CASES: &[&str] = &[
    "baseline",
    "unused_added",
    "unused_changed",
    "referenced_changed",
    "permission_changed",
    "retirement_changed",
];

fn parse(namespace: &str, source: &str) -> ast::Schema {
    let mut schema = ast::Schema {
        namespace: namespace.into(),
        ..Default::default()
    };
    parser::run("schema.pyre", source, &mut schema).unwrap();
    schema
}

fn project(case: &str) -> (ast::Database, typecheck::Context) {
    // Dependencies occur in records, the shared session, and an imported union's
    // nested JSON container. The registry also contains genuinely unused records.
    let principal_kind = if case == "referenced_changed" {
        "Id.Int"
    } else {
        "Id.Uuid"
    };
    let unused_kind = if case == "unused_changed" {
        "Id.Int"
    } else {
        "Id.Uuid"
    };
    let extra = if case == "unused_added" {
        "record AnotherUnused { @public\n id Id.Int @id\n }"
    } else {
        ""
    };
    let main = parse(
        "Main",
        &format!(
            r#"
@syncable(false)
session {{
    userId Main.SessionUser.id?
    access Access?
    isAdmin Bool
}}
type Access = Member {{ owners Json<Dict<Other.NestedOwner.id?>> }} | Guest
record Principal {{ @public
    id {principal_kind} @id
}}
record SessionUser {{ @public
    id Id.Int @id
}}
record Unused {{ @public
    id {unused_kind} @id
}}
{extra}
"#
        ),
    );
    let other = parse(
        "Other",
        "record NestedOwner { @public\n id Id.Uuid @id\n }\n",
    );
    let permission = if case == "permission_changed" {
        "@allow(query, insert, update, delete) { Session.isAdmin == True }"
    } else {
        "@public"
    };
    let lifecycle = if case == "retirement_changed" {
        "@retired"
    } else {
        ""
    };
    let app = parse(
        "App",
        &format!(
            r#"
@syncable(false)
type State = Current | Legacy {lifecycle}
record Note {{
    {permission}
    id Id.Int @id
    owner Main.Principal.id
    title String
    state State
}}
"#
        ),
    );
    let database = ast::Database {
        schemas: vec![main, other, app],
    };
    let context = typecheck::check_schema(&database).expect("project typechecks");
    (database, context)
}

async fn fixtures(root: &Path) {
    let mut baseline_fingerprint = None;
    let mut baseline_bundle = None;
    for case in CASES {
        let directory = root.join(case);
        fs::create_dir_all(&directory).unwrap();
        let (database, context) = project(case);
        let app = database.schemas.last().unwrap();
        let (source, identities) = pyre::generate::to_string::standalone_schema(&context, app);
        assert_eq!(
            identities
                .iter()
                .map(|id| (id.namespace.as_str(), id.record.as_str()))
                .collect::<Vec<_>>(),
            [
                ("Main", "Principal"),
                ("Main", "SessionUser"),
                ("Other", "NestedOwner")
            ],
            "dependency closure must exclude unused records and include nested/session references"
        );

        // Use the real authoring pipeline, including SQL generation and replay
        // checks. Neither generated helper supplies the expected bundle metadata.
        let empty = bundle::History::new("App", []).unwrap();
        let draft = bundle::author::create_draft(&empty, source, identities, None)
            .await
            .unwrap();
        let (bundle, _) = draft.draft.candidate(&empty).unwrap();
        bundle::author::check(&empty, Some(&bundle), None)
            .await
            .unwrap();
        let fingerprint = bundle.runtime_fingerprint().unwrap();
        if *case == "baseline" {
            baseline_fingerprint = Some(fingerprint.clone());
            baseline_bundle = Some(bundle.clone());
        } else if case.starts_with("unused_") {
            assert_eq!(Some(&fingerprint), baseline_fingerprint.as_ref());
        } else {
            assert_ne!(Some(&fingerprint), baseline_fingerprint.as_ref());
        }
        fs::write(
            directory.join("bundle.json"),
            serde_json::to_vec(&wire_bundle(&bundle)).unwrap(),
        )
        .unwrap();
        let mut files = Vec::new();
        pyre::generate::server::rust::generate_schema(&context, &database, &directory, &mut files);
        pyre::generate::typescript::targets::server::generate_schema(
            &context, &database, &directory, &mut files,
        );
        for file in files {
            fs::write(file.path, file.contents).unwrap();
        }
    }

    // Exercise upgrades from the SAME finalized root, not just fresh databases
    // whose contracts happen to match. These are deliberately metadata-only
    // migrations: physical schema comparison alone cannot enforce the contract.
    let baseline = baseline_bundle.unwrap();
    for case in ["permission_changed", "retirement_changed"] {
        let (database, context) = project(case);
        let (source, identities) = pyre::generate::to_string::standalone_schema(
            &context,
            database.schemas.last().unwrap(),
        );
        let history = bundle::History::new("App", [baseline.clone()]).unwrap();
        let draft = bundle::author::create_draft(&history, source, identities, None)
            .await
            .unwrap();
        assert!(!draft.requires_manual_sql);
        let (successor, _) = draft.draft.candidate(&history).unwrap();
        assert!(
            successor
                .migration_sql()
                .lines()
                .all(|line| line.trim().is_empty() || line.trim_start().starts_with("--")),
            "metadata-only successor must not contain executable SQL: {}",
            successor.migration_sql()
        );
        let populated = serde_json::value::RawValue::from_string(
            serde_json::json!({"notes": [
                {"id": 1, "owner": "01900000-0000-7000-8000-000000000001", "title": "keep me", "state": "Current"},
                {"id": 2, "owner": "01900000-0000-7000-8000-000000000001", "title": "historical", "state": "Legacy"}
            ]})
            .to_string(),
        )
        .unwrap();
        bundle::author::check(&history, Some(&successor), Some(&populated))
            .await
            .unwrap();
        fs::write(
            root.join(case).join("history.json"),
            serde_json::to_vec(&[wire_bundle(&baseline), wire_bundle(&successor)]).unwrap(),
        )
        .unwrap();
    }
}

fn wire_bundle(bundle: &bundle::Bundle) -> serde_json::Value {
    serde_json::json!({
        "manifest": String::from_utf8(bundle.manifest_json()).unwrap(),
        "files": bundle.files(),
    })
}

fn run(command: &mut Command, description: &str) {
    let output = command.output().expect(description);
    assert!(
        output.status.success(),
        "{description}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn actual_generated_rust_helpers_accept_only_matching_finalized_contracts() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let temp = tempfile::tempdir().unwrap();
    fixtures(temp.path()).await;
    fs::write(
        temp.path().join("Cargo.toml"),
        format!(
            r#"[package]
name = "generated-schema-contract"
version = "0.0.0"
edition = "2021"

[[bin]]
name = "verify"
path = "verify.rs"

[dependencies]
pyre = {{ path = {root:?} }}
libsql = "0.9.11"
serde_json = "1.0.117"
tokio = {{ version = "1.38.0", features = ["macros", "rt-multi-thread"] }}
"#
        ),
    )
    .unwrap();
    fs::copy(root.join("Cargo.lock"), temp.path().join("Cargo.lock")).unwrap();
    fs::write(
        temp.path().join("verify.rs"),
        include_str!("fixtures/generated_schema_contract/verify.rs"),
    )
    .unwrap();
    run(
        Command::new("cargo")
            .args(["run", "--offline", "--quiet", "--bin", "verify"])
            .env("CARGO_TARGET_DIR", root.join("target"))
            .current_dir(temp.path()),
        "actual generated Rust preserved-schema round trip",
    );
}

#[tokio::test]
async fn actual_generated_typescript_helpers_accept_only_matching_finalized_contracts() {
    // Keep the fixture under the workspace so Bun resolves the actual workspace
    // runtime and libSQL packages. Missing Bun/WASM is a failure, not a skipped gate.
    let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    fixtures(temp.path()).await;
    fs::write(
        temp.path().join("verify.ts"),
        include_str!("fixtures/generated_schema_contract/verify.ts"),
    )
    .unwrap();
    run(
        Command::new("bun")
            .args(["run", "verify.ts"])
            .current_dir(temp.path()),
        "actual generated TypeScript preserved-schema round trip",
    );
}
