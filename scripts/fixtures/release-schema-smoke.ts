// Copied into the tarball consumer by release-smoke.mjs. All @pyre imports must
// resolve there, never to workspace sources. The CLI is extracted from an archive.
import assert from "node:assert/strict";
import { copyFileSync, mkdirSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createClient } from "@libsql/client";
import { init } from "@pyre/server/wasm";
import { inspectDatabasePolicy } from "@pyre/server/schema";

const [cli, expectedVersion] = process.argv.slice(2);
assert.ok(cli && expectedVersion, "Usage: verify.ts <extracted-cli> <release-version>");
const consumer = resolve("..");
for (const entry of ["@pyre/core", "@pyre/server/schema", "@pyre/server/wasm", "@pyre/client"]) {
    const resolved = realpathSync(fileURLToPath(import.meta.resolve(entry)));
    assert.ok(
        resolved.startsWith(join(consumer, "node_modules") + "/"),
        `${entry} escaped the installed tarball consumer: ${resolved}`,
    );
}

function run(...args: string[]) {
    const result = Bun.spawnSync([cli, ...args], { stdout: "pipe", stderr: "pipe" });
    assert.equal(
        result.exitCode, 0,
        `packed CLI ${args.join(" ")} failed:\n${new TextDecoder().decode(result.stdout)}\n${new TextDecoder().decode(result.stderr)}`,
    );
    return new TextDecoder().decode(result.stdout).trim();
}

function write(path: string, source: string) {
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, source);
}

assert.equal(run("--version"), `pyre ${expectedVersion}`);
write("pyre/session.pyre", `session {
    userId Main.SessionUser.id?
    access Access?
    isAdmin Bool
}\n`);
const main = `@syncable(false)
type Access = Member { owners Json<Dict<Other.NestedOwner.id?>> } | Guest
record Principal { @public
    id Id.Uuid @id
}
record SessionUser { @public
    id Id.Int @id
}
record Unused { @public
    id Id.Uuid @id
}\n`;
write("pyre/schema/Main/schema.pyre", main);
write("pyre/schema/Other/schema.pyre", `record NestedOwner { @public
    id Id.Uuid @id
}\n`);
// Use the default synced mode here, unlike the query-only native regression.
const baselineSource = `type State = Current | Legacy
record Note {
    @public
    id Id.Uuid @id
    owner Main.Principal.id
    title String
    state State
}\n`;
const appPath = "pyre/schema/App/schema.pyre";
write(appPath, baselineSource);

async function generate(name: string) {
    run("generate");
    const path = `clients/${name}/databases.ts`;
    mkdirSync(dirname(path), { recursive: true });
    copyFileSync("pyre/generated/typescript/databases.ts", path);
    // Execute the actual generated module against the installed server runtime.
    return (await import(resolve(path))).databases.App;
}

const baseline = await generate("baseline");
run("migration", "create", "root", "--namespace", "App");
run("migration", "check", "--namespace", "App");
run("db", "init", "app.db", "--namespace", "App");
await init();
const open = () => createClient({ url: "file:app.db" });
const rowSql = "select rowid as row_id, * from notes order by id";
const physicalSql = "select type, name, sql from sqlite_master where tbl_name = 'notes' and sql is not null order by type, name";
const owner = "01900000-0000-7000-8000-000000000001";
const notes = [
    { id: "01900000-0000-7000-8000-000000000011", owner, title: "keep me", state: "Current" },
    { id: "01900000-0000-7000-8000-000000000012", owner, title: "historical", state: "Legacy" },
];
let originalRows;
let originalPhysical;
let originalSync;
{
    const db = open();
    try {
        assert.equal(await inspectDatabasePolicy(db, "App"), "preserved");
        assert.equal(await baseline.ensureDatabase(db), "up-to-date");
        // Use the packaged seed implementation so synced clocks and revisions
        // are populated through the supported application path.
        const { seed } = await import("@pyre/server");
        const result = await seed(db, { notes }, { namespace: "App" });
        assert.equal(result.kind, "success", JSON.stringify(result));
        originalRows = (await db.execute(rowSql)).rows;
        assert.deepEqual(
            originalRows.map(({ id, owner, title, state }) => ({ id, owner, title, state })),
            notes,
            "the populated upgrade fixture must actually contain both active and historical rows",
        );
        originalPhysical = (await db.execute(physicalSql)).rows;
        originalSync = (await db.execute("select * from _pyre_sync")).rows;
    } finally {
        db.close();
    }
}
write("fixtures.json", JSON.stringify({ notes }));

async function check(accepted: typeof baseline[], rejected: typeof baseline[] = []) {
    // New connection on every phase; both acceptance and rejection must be read-only.
    const before = readFileSync("app.db");
    const db = open();
    try {
        assert.equal(await inspectDatabasePolicy(db, "App"), "preserved");
        for (let i = 0; i < 2; i++) {
            for (const helper of accepted) {
                assert.equal(await helper.ensureDatabase(db), "up-to-date");
            }
            for (const helper of rejected) {
                await assert.rejects(() => helper.ensureDatabase(db), /finalized migrations/i);
            }
        }
        assert.deepEqual((await db.execute(rowSql)).rows, originalRows, "rows and rowids changed");
        assert.deepEqual((await db.execute(physicalSql)).rows, originalPhysical, "metadata-only change altered physical schema");
        assert.deepEqual((await db.execute("select * from _pyre_sync")).rows, originalSync, "metadata-only change altered sync lineage");
    } finally {
        db.close();
    }
    assert.deepEqual(readFileSync("app.db"), before, "startup checks mutated the preserved database");
}

await check([baseline]);
write("pyre/schema/Main/schema.pyre", main.replace(
    "record Unused { @public\n    id Id.Uuid",
    "record Unused { @public\n    id Id.Int",
) + "\nrecord AnotherUnused { @public\n id Id.Int @id\n}\n");
const unrelated = await generate("unrelated");
await check([baseline, unrelated]);

const permissionSource = baselineSource.replace("@public", "@allow(*) { Session.isAdmin == True }");
write(appPath, permissionSource);
const permission = await generate("permission");
await check([baseline, unrelated], [permission]);
run("migration", "create", "permissions", "--draft", "--namespace", "App");
run("migration", "check", "permissions", "--fixtures", "fixtures.json", "--namespace", "App");
run("migration", "finalize", "permissions", "--namespace", "App");
// Merely finalizing an artifact must not make an unmigrated target compatible.
await check([baseline], [permission]);
run("migrate", "app.db", "--namespace", "App");
run("db", "audit", "app.db");
await check([permission], [baseline, unrelated]);

write(appPath, permissionSource.replace("| Legacy", "| Legacy @retired"));
const retired = await generate("retired");
await check([permission], [retired]);
run("migration", "create", "retirement", "--draft", "--namespace", "App");
run("migration", "check", "retirement", "--fixtures", "fixtures.json", "--namespace", "App");
run("migration", "finalize", "retirement", "--namespace", "App");
await check([permission], [retired]);
run("migrate", "app.db", "--namespace", "App");
run("db", "audit", "app.db");
await check([retired], [baseline, permission]);
const migrated = readFileSync("app.db");
run("migrate", "app.db", "--namespace", "App");
assert.deepEqual(readFileSync("app.db"), migrated, "replaying applied migrations must be idempotent");
await check([retired], [permission]);
console.log("Packed CLI/generated-helper/preserved-schema upgrade round trip passed");
